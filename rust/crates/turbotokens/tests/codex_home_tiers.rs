use std::{fs, process::Command};

use serde_json::{Value, json};
use turbotokens_test_support::Fixture;

fn rollout(id: &str, tier: Option<&str>, second: u8) -> String {
    let mut rows = vec![
        json!({"type":"session_meta","timestamp":"2026-12-12T00:00:00Z","payload":{"id":id}}),
        json!({"type":"turn_context","payload":{"model":"gpt-6.3-astra"}}),
    ];
    if let Some(tier) = tier {
        rows.push(
            json!({"type":"event_msg", "timestamp":"2026-12-12T00:00:01Z",
            "payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":tier}}}),
        );
    }
    rows.push(
        json!({"type":"event_msg", "timestamp":format!("2026-12-12T00:02:{second:02}Z"),
        "payload":{"type":"token_count","info":{"total_token_usage":{
            "input_tokens":100000, "cached_input_tokens":20000, "output_tokens":10000,
            "reasoning_output_tokens":2000, "total_tokens":110000}}}}),
    );
    rows.into_iter().map(|row| format!("{row}\n")).collect()
}

fn read(fixture: &Fixture, homes: &str, speed: &str) -> (u64, f64) {
    let out = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
        .current_dir(fixture.root())
        .env("HOME", fixture.root())
        .env("USERPROFILE", fixture.root())
        .env("CODEX_HOME", homes)
        .args([
            "codex",
            "monthly",
            "--speed",
            speed,
            "--config",
            "empty.json",
            "--offline",
            "--timezone",
            "UTC",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let totals = &report["totals"];
    (
        totals["totalTokens"].as_u64().unwrap(),
        totals["costUSD"].as_f64().unwrap(),
    )
}

#[test]
fn auto_prices_each_home_before_combining_the_month() {
    let fixture = Fixture::new();
    let _ = fixture.write_file("empty.json", "{}");
    let _ = fixture.write_file("fast/config.toml", "service_tier = 'priority'");
    let standard_file =
        fixture.write_file("standard/sessions/rollout-a.jsonl", rollout("a", None, 2));
    let standard = read(&fixture, "standard", "auto");
    assert_eq!(standard.0, 110000);
    assert!(standard.1 > 0.0);
    assert_eq!(read(&fixture, "standard,fast", "auto"), standard);
    let fast_file = fixture.write_file(
        "fast/archived_sessions/rollout-b.jsonl",
        rollout("b", None, 3),
    );
    let fast = read(&fixture, "fast", "auto");
    assert!(fast.1 > standard.1);
    for homes in ["standard,fast", "fast,standard"] {
        let mixed = read(&fixture, homes, "auto");
        assert_eq!(mixed.0, 220000);
        assert!((mixed.1 - (standard.1 + fast.1)).abs() < 1e-9);
        assert_eq!(
            read(&fixture, homes, "standard"),
            (220000, standard.1 * 2.0)
        );
        assert_eq!(read(&fixture, homes, "fast"), (220000, fast.1 * 2.0));
    }
    // Copies disagreeing only about defaults take the lower tier. Explicit
    // evidence from either copy takes precedence in either directory order.
    fs::write(&fast_file, rollout("a", None, 2)).unwrap();
    for homes in ["standard,fast", "fast,standard"] {
        assert_eq!(read(&fixture, homes, "auto"), standard);
    }
    // The fast home's copy has a more complete session header. That adds
    // identity information without providing any evidence about its tier.
    let with_start = |tier| {
        rollout("a", tier, 2).replace(
            r#""id":"a""#,
            r#""id":"a","timestamp":"2026-12-12T00:00:00Z""#,
        )
    };
    fs::write(&fast_file, with_start(None)).unwrap();
    for homes in ["standard,fast", "fast,standard"] {
        assert_eq!(read(&fixture, homes, "auto"), standard);
    }
    fs::write(&standard_file, rollout("a", Some("priority"), 2)).unwrap();
    assert_eq!(read(&fixture, "fast,standard", "auto"), fast);
    fs::write(&standard_file, rollout("a", None, 2)).unwrap();
    fs::write(&fast_file, rollout("a", Some("priority"), 2)).unwrap();
    for homes in ["standard,fast", "fast,standard"] {
        assert_eq!(read(&fixture, homes, "auto"), fast);
    }
    fs::write(&standard_file, rollout("a", Some("standard"), 2)).unwrap();
    assert_eq!(read(&fixture, "fast,standard", "auto"), standard);
}
