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
fn forget_rejects_inline_values_without_touching_the_snapshot() {
    let f = Fixture::new();
    let file = f.write_file("state/turbotokens/cloud.json", "preserve");
    for flag in ["--forget=false", "--forget=true", "--forget=", "--forget=0"] {
        let output = command(&f).args(["cloud", flag]).output().unwrap();
        assert!(!output.status.success(), "{flag}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--forget"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "preserve");
    }
}

#[test]
fn forget_does_not_confirm_removal_when_the_state_path_is_inaccessible() {
    let f = Fixture::new();
    // Even an administrator encounters NotADirectory here.
    let _ = f.write_file("state", "file");
    let output = command(&f).args(["cloud", "--forget"]).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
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

#[test]
fn pricing_uses_the_saved_per_request_tier_in_every_unified_report() {
    let f = Fixture::new();
    let snapshot = json!({
        "salt":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15],
        "sessions":{"a":{"source":"ChatGPT","rule":2,"rows":[
            {"day":"2025-05-01","model":"gpt-5.4","counts":{"input":300000}},
            {"day":"2025-05-02","model":"gpt-5.4-pro","counts":{"input":450000},"long_requests":{"input":300000}}
        ]}}
    });
    let _ = f.write_file("state/turbotokens/cloud.json", snapshot.to_string());
    for kind in ["daily", "weekly", "monthly", "session", "models"] {
        let json: Value =
            serde_json::from_slice(&report(&f, &[kind, "--until", "2025-05-01"], false)).unwrap();
        assert_eq!(json["totals"]["totalTokens"], 300_000);
        assert!(
            (json["totals"]["totalCost"].as_f64().unwrap() - 0.75).abs() < 1e-8,
            "{kind}: {json}"
        );
    }
    let daily: Value = serde_json::from_slice(&report(&f, &["daily"], false)).unwrap();
    assert!(
        (daily["totals"]["totalCost"].as_f64().unwrap() - (0.75 + 4.50 + 18.0)).abs() < 1e-8,
        "{daily}"
    );
}

#[test]
fn mixed_device_and_cloud_reports_keep_separate_prices_and_counts() {
    let f = Fixture::new();
    let local_entry = json!({
        "timestamp":"2025-05-01T12:00:00Z","sessionId":"device","requestId":"first",
        "message":{"id":"local","model":"claude-sonnet-4","usage":{"input_tokens":20,"output_tokens":5}}
    });
    let _ = f.write_file(
        ".claude/projects/fixture/log.jsonl",
        format!("{local_entry}\n"),
    );
    let snapshot = json!({
        "salt":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15],
        "sessions":{
            "code":{"source":"Claude","rule":1,"rows":[
                {"day":"2025-05-01","model":"claude-sonnet-4","counts":{"input":20,"output":5}}]},
            "chat":{"source":"ChatGPT","rule":2,"rows":[
                {"day":"2025-05-01","model":"gpt-5.4","counts":{"input":300000}}]}
        }
    });
    let _ = f.write_file("state/turbotokens/cloud.json", snapshot.to_string());
    let parse = |args: &[&str], disabled| -> Value {
        serde_json::from_slice(&report(&f, args, disabled)).unwrap()
    };
    let local = parse(&["daily", "--by-agent"], true);
    assert_eq!(local["totals"]["totalTokens"], 25, "{local}");
    let baseline = local["totals"]["totalCost"].as_f64().unwrap();
    assert!(baseline > 0.0);
    for kind in ["daily", "weekly", "monthly", "session", "models"] {
        let all = parse(&[kind], false);
        assert_eq!(all["totals"]["totalTokens"], 300_050, "{kind}: {all}");
        assert!(
            (all["totals"]["totalCost"].as_f64().unwrap() - (0.75 + 2.0 * baseline)).abs() < 1e-8,
            "{kind}: {all}"
        );
        assert_eq!(
            parse(&[kind, "--no-cloud"], false)["totals"],
            parse(&[kind], true)["totals"]
        );
    }
    let daily = parse(&["daily", "--by-agent"], false);
    assert_eq!(daily["daily"][0]["agents"].as_array().unwrap().len(), 3);
}
