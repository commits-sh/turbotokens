use std::process::Command;

use serde_json::{Value, json};
use turbotokens_test_support::Fixture;

fn command(f: &Fixture) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_turbotokens"));
    c.current_dir(f.root())
        .env_clear()
        .env("HOME", f.root())
        .env("USERPROFILE", f.root())
        .env("XDG_STATE_HOME", f.path("state"))
        .env("TURBOTOKENS_CACHE", "off");
    c
}

fn report(f: &Fixture, args: &[&str], disabled: bool) -> Vec<u8> {
    let mut cmd = command(f);
    if disabled {
        cmd.env("TURBOTOKENS_NO_CLOUD", "1");
    }
    let output = cmd
        .args(args)
        .args(["--json", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn saved_utc_days_are_stable_in_two_zones_and_opt_out_is_byte_identical() {
    let f = Fixture::new();
    let local = report(&f, &["daily", "--by-agent"], false);
    assert!(!f.path("state/turbotokens").exists());
    let snapshot = json!({
        "salt": [0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15],
        "sessions": {
            "abcd": {"source":"Claude","rows":[
                {"day":"2025-04-30","model":"claude-sonnet-4","counts":{"input":12,"cache_read":10,"cache_write":4}},
                {"day":"2025-05-01","model":"claude-sonnet-4","counts":{"output":5}}
            ]},
            "ef01": {"source":"ChatGPT","rows":[
                {"day":"2025-05-01","model":"gpt-5","counts":{"input":8,"output":3}}
            ]}
        }
    });
    let file = f.write_file("state/turbotokens/cloud.json", snapshot.to_string());
    for zone in ["America/Los_Angeles", "Asia/Tokyo"] {
        let bytes = report(&f, &["daily", "--timezone", zone, "--by-agent"], false);
        let data: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["totals"]["totalTokens"], 42);
        assert!(data["totals"]["totalCost"].as_f64().unwrap() > 0.0);
        assert_eq!(data["daily"][0]["period"], "2025-04-30");
        assert_eq!(
            data["daily"][0]["agents"][0]["agent"],
            "Claude Code (cloud)"
        );
        assert_eq!(data["daily"][1]["period"], "2025-05-01");
        assert_eq!(data["daily"][1]["agents"][0]["agent"], "ChatGPT ≈");
    }
    for kind in ["monthly", "weekly", "session", "models"] {
        let bytes = report(&f, &[kind, "--since", "2025-05-01"], false);
        let data: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["totals"]["totalTokens"], 16, "{kind}");
    }
    assert_eq!(
        local,
        report(&f, &["daily", "--by-agent", "--no-cloud"], false)
    );
    assert_eq!(local, report(&f, &["daily", "--by-agent"], true));
    let output = command(&f).args(["cloud", "--forget"]).output().unwrap();
    assert!(output.status.success());
    assert!(!file.exists());
    assert_eq!(local, report(&f, &["daily", "--by-agent"], false));
}
