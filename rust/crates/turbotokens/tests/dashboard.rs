use std::{fs, process::Command};

use serde_json::{Value, json};
use turbotokens_test_support::fs_fixture;

fn data(html: &str) -> Value {
    let payload = html.split_once(r#"id="report-data">"#).unwrap().1;
    serde_json::from_str(payload.split_once("</script>").unwrap().0).unwrap()
}

#[test]
fn dashboard_only_embeds_aggregates_and_never_overwrites_files() {
    let model = "claude-opus-5-5";
    let usage = |id: &str, date: &str| {
        json!({
            "timestamp": format!("{date}T00:10:00.000Z"), "sessionId": "private-session",
            "requestId": id, "version": "2.0.0",
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": 20, "output_tokens": 10,
                "cache_creation_input_tokens": 4, "cache_read_input_tokens": 8
            }, "content": [{"type": "text", "text": "private-response"}]}
        })
    };
    let fixture = fs_fixture!({
        ".claude/projects/private-project/file.jsonl":
            format!("{}\n{}\n", usage("secret-id", "2026-01-31"), usage("secret-second", "2026-02-02")),
        "config.json": "{}",
    });
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .current_dir(fixture.root())
            .env_clear()
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("CLAUDE_CONFIG_DIR", fixture.path(".claude"))
            .env("TURBOTOKENS_CACHE_DIR", fixture.path("cache"))
            .args(["dashboard", "--config", "config.json"])
            .args(args)
            .output()
            .unwrap()
    };
    for (args, flag) in [
        (vec!["--since", "20260230"], "--since"),
        (vec!["--until", "2026-13-01"], "--until"),
        (
            vec!["--since", "20260201", "--until", "20260131"],
            "--since",
        ),
        (vec!["--timezone", "UNDEFINED/ZONE"], "--timezone"),
    ] {
        let invalid = run(&args);
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stderr).contains(flag));
        assert!(!fixture.path("turbotokens.html").exists());
    }
    let result = run(&[
        "--since",
        "20260201",
        "--until",
        "20260205",
        "--timezone",
        "UTC",
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let path = fixture.path("turbotokens.html");
    let html = fs::read_to_string(&path).unwrap();
    assert!(!html.contains("private-"));
    assert!(!html.contains("secret-second"));
    assert!(!html.contains(r#"id="sample-data""#));
    let report = data(&html);
    assert_eq!(report["daily"].as_array().unwrap().len(), 1);
    let day = &report["daily"][0];
    assert_eq!(day["period"], "2026-02-02");
    assert_eq!(day["agents"][0]["totalTokens"], 42);
    assert_eq!(day["agents"][0]["modelBreakdowns"][0]["modelName"], model);
    assert!(day["agents"][0]["totalCost"].as_f64().unwrap() > 0.0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    }
    let existing = run(&["--demo"]);
    assert!(!existing.status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), html);

    let stdout = run(&["--out", "-", "--no-cost"]);
    let html = String::from_utf8(stdout.stdout).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    let report = data(&html);
    assert_eq!(report["daily"].as_array().unwrap().len(), 2);
    assert!(!report.to_string().contains("totalCost"));
    assert!(!report.to_string().contains("\"cost\""));

    let empty = run(&["--since", "20260301", "--out", "-"]);
    assert_eq!(
        data(&String::from_utf8(empty.stdout).unwrap())["daily"],
        json!([])
    );
    let demo = run(&["--demo", "--out", "-"]);
    let sample = String::from_utf8(demo.stdout).unwrap();
    assert_eq!(sample, include_str!("../../../../examples/dashboard.html"));
    assert!(data(&sample).is_null());
}
