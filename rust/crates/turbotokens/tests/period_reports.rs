use std::{fs, process::Command};

use serde_json::{Value, json};
use turbotokens_test_support::fs_fixture;

fn line(id: &str, date: &str, output: u64) -> String {
    json!({
        "timestamp": format!("{date}T00:10:00.000Z"), "sessionId": "session",
        "requestId": id, "version": "2.0.0", "costUSD": 0.123,
        "message": {"id": id, "model": "claude-sonnet-4", "usage": {
            "input_tokens": 20, "output_tokens": output,
            "cache_creation_input_tokens": 4, "cache_read_input_tokens": 8
        }}
    })
    .to_string()
}

#[test]
fn weekly_and_monthly_share_days_without_caching_filters_or_stale_totals() {
    let first = line("a", "2026-01-31", 10);
    let second = line("b", "2026-02-01", 20);
    let fixture = fs_fixture!({
        "projects/demo/one.jsonl": format!("{first}\n{first}\n{second}\n"),
        "config.json": "{}",
    });
    let run = |args: &[&str], cache: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .current_dir(fixture.root())
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("CLAUDE_CONFIG_DIR", fixture.root())
            .env("TURBOTOKENS_CACHE_DIR", fixture.path("cache"))
            .env("TURBOTOKENS_CACHE", cache)
            .arg("claude")
            .args(args)
            .args(["--config", "config.json", "--offline", "--json"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    let check = |args: &[&str], expected: u64| {
        let uncached = run(args, "off");
        assert_eq!(run(args, "on"), uncached);
        assert_eq!(run(args, "on"), uncached);
        let value: Value = serde_json::from_slice(&uncached).unwrap();
        assert_eq!(value["totals"]["totalTokens"], expected);
        value
    };
    let monthly = ["monthly", "--timezone", "UTC"];
    let weekly = ["weekly", "--timezone", "UTC"];
    assert_eq!(check(&monthly, 94)["monthly"].as_array().unwrap().len(), 2);
    assert_eq!(check(&weekly, 94)["weekly"].as_array().unwrap().len(), 2);
    assert_eq!(
        check(
            &["weekly", "--timezone", "UTC", "--start-of-week", "monday"],
            94
        )["weekly"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    check(&["monthly", "--timezone", "UTC", "--since", "20260201"], 52);
    check(&["weekly", "--timezone", "UTC", "--until", "20260131"], 42);
    assert_eq!(
        check(&["monthly", "--timezone", "America/Los_Angeles"], 94)["monthly"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    check(
        &[
            "monthly",
            "--timezone",
            "UTC",
            "--mode",
            "display",
            "--order",
            "desc",
        ],
        94,
    );
    let path = fixture.path("projects/demo/one.jsonl");
    let growth = line("b", "2026-02-01", 120);
    fs::write(&path, format!("{first}\n{second}\n{growth}\n")).unwrap();
    check(&weekly, 194);
    check(&monthly, 194);
    fs::write(&path, format!("{first}\n")).unwrap();
    check(&weekly, 42);
    fs::remove_file(path).unwrap();
    check(&monthly, 0);
}

#[test]
fn codex_auto_uses_the_root_default_when_the_turn_has_no_recorded_tier() {
    let context = json!({"type": "turn_context", "payload": {"model": "gpt-6.3-astra"}});
    let event = json!({
        "type": "event_msg", "timestamp": "2026-12-12T00:02:00Z",
        "payload": {"type": "token_count", "info": {"total_token_usage": {
            "input_tokens": 100000, "cached_input_tokens": 20000,
            "output_tokens": 10000, "reasoning_output_tokens": 2000, "total_tokens": 110000
        }}}
    });
    let fixture = fs_fixture!({
        "codex/sessions/rollout-test.jsonl": format!("{context}\n{event}\n"),
        "config.json": "{}",
    });
    let run = |config: &str, speed: &str| {
        fs::write(fixture.path("codex/config.toml"), config).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .current_dir(fixture.root())
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("CODEX_HOME", fixture.path("codex"))
            .args([
                "codex",
                "monthly",
                "--offline",
                "--json",
                "--config",
                "config.json",
                "--timezone",
                "UTC",
                "--speed",
                speed,
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["totals"]["totalTokens"], 110000);
        report["totals"]["costUSD"].as_f64().unwrap()
    };
    let root = "service_tier = 'priority'";
    let nested = "[profiles.demo]\nservice_tier = 'priority'";
    let standard = run(root, "standard");
    let fast = run(nested, "fast");
    assert!(standard > 0.0 && fast > standard);
    assert_eq!(run(root, "auto"), fast);
    assert_eq!(run(nested, "auto"), standard);
}

#[test]
fn antigravity_daily_includes_a_transcript_mirrored_before_sqlite_is_ready() {
    let row = json!({
        "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
        "created_at": "2026-12-12T23:00:00Z", "model": "gemini-4-neon",
        "input_tokens": 100, "cache_read_tokens": 80, "output_tokens": 17
    });
    let fixture = fs_fixture!({
        "active/brain/demo/.system_generated/logs/transcript.jsonl": format!("{row}\n{row}\n"),
        "backup/brain/demo/.system_generated/logs/transcript.jsonl": format!("{row}\n"),
        "config.json": "{}",
    });
    let run = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
        .current_dir(fixture.root())
        .env("HOME", fixture.root())
        .env("USERPROFILE", fixture.root())
        .env("ANTIGRAVITY_DATA_DIR", "active,backup")
        .args([
            "antigravity",
            "daily",
            "--config",
            "config.json",
            "--offline",
            "--timezone",
            "UTC",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["daily"][0]["date"], "2026-12-12");
    assert_eq!(report["totals"]["inputTokens"], 100);
    assert_eq!(report["totals"]["outputTokens"], 17);
    assert_eq!(report["totals"]["cacheReadTokens"], 80);
    assert_eq!(report["totals"]["totalTokens"], 197);
}
