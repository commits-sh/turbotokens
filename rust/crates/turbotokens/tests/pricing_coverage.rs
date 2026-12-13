use std::process::Command;

use serde_json::{Value, json};
use turbotokens_test_support::fs_fixture;

#[test]
fn monthly_publication_guard_requires_same_history_and_prices_before_output() {
    let fixture = fs_fixture!({
        "projects/demo/test.jsonl": concat!(
            r#"{"timestamp":"2026-01-02T00:00:00Z","sessionId":"s","requestId":"r","version":"2.1.0","costUSD":2.0,"message":{"id":"a","model":"fixture","usage":{"input_tokens":100,"output_tokens":10}}}"#, "\n",
            r#"{"timestamp":"2026-02-02T00:00:00Z","sessionId":"s","requestId":"q","version":"2.1.0","costUSD":4.0,"message":{"id":"b","model":"fixture","usage":{"input_tokens":200,"output_tokens":20}}}"#, "\n"
        ),
        "config.json": "{}",
    });
    let previous = fixture.path("prior.json");
    let run = |guard: bool, extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_turbotokens"));
        cmd.current_dir(fixture.root())
            .env_clear()
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("CLAUDE_CONFIG_DIR", fixture.root())
            .args([
                "monthly",
                "--json",
                "--by-agent",
                "--offline",
                "--timezone",
                "UTC",
                "--config",
                "config.json",
            ])
            .args(extra);
        if guard {
            cmd.env("TURBOTOKENS_PREVIOUS_MONTHLY", &previous);
        }
        cmd.output().unwrap()
    };
    let first = run(false, &[]);
    assert!(first.status.success(), "{:?}", first.stderr);
    let report: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(report["totals"]["totalTokens"], 330);
    std::fs::write(&previous, &first.stdout).unwrap();
    let same = run(true, &[]);
    assert!(
        same.status.success(),
        "{}",
        String::from_utf8_lossy(&same.stderr)
    );
    assert_eq!(same.stdout, first.stdout);
    let reject = |args: &[&str]| {
        let rejected = run(true, args);
        assert!(!rejected.status.success(), "{args:?}");
        assert!(rejected.stdout.is_empty());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("TURBOTOKENS_PREVIOUS_MONTHLY"));
    };
    reject(&["--since", "20260201"]);
    let mut repriced = report.clone();
    repriced["monthly"][0]["agents"][0]["modelBreakdowns"][0]["cost"] = json!(1.0);
    std::fs::write(&previous, repriced.to_string()).unwrap();
    reject(&[]);
    reject(&["--sections", "daily,monthly"]);
    assert_eq!(
        std::fs::read_to_string(&previous).unwrap(),
        repriced.to_string()
    );
    let mut missing = report.clone();
    missing["monthly"][0]["agents"][0]["agent"] = json!("missing-agent");
    std::fs::write(&previous, missing.to_string()).unwrap();
    reject(&[]);
    let mut inconsistent = report.clone();
    inconsistent["monthly"][0]["modelBreakdowns"][0]["cost"] = json!(39.0);
    std::fs::write(&previous, inconsistent.to_string()).unwrap();
    reject(&[]);
    let mut incomplete = report.clone();
    incomplete["monthly"][0]["agents"][0]["modelBreakdowns"] = json!([]);
    std::fs::write(&previous, incomplete.to_string()).unwrap();
    reject(&[]);

    // New months also need validation even when their net effect is positive.
    std::fs::write(&previous, &first.stdout).unwrap();
    std::fs::write(fixture.path("projects/demo/extra.jsonl"), concat!(
        r#"{"timestamp":"2026-03-02T00:00:00Z","sessionId":"s","requestId":"r3","version":"2.1.0","costUSD":-1.0,"message":{"id":"c","model":"fixture","usage":{"input_tokens":100,"output_tokens":10}}}"#, "\n",
        r#"{"timestamp":"2026-04-02T00:00:00Z","sessionId":"s","requestId":"r4","version":"2.1.0","costUSD":2.0,"message":{"id":"d","model":"fixture","usage":{"input_tokens":100,"output_tokens":10}}}"#, "\n"
    )).unwrap();
    reject(&[]);
    std::fs::write(&previous, "{}").unwrap();
    reject(&[]);
}

#[test]
fn json_reports_distinguish_unpriced_usage_from_recorded_or_configured_zero() {
    let model = "unpricedfixture987654";
    let record = |id: &str, date: &str, recorded: Option<f64>| {
        let mut row = json!({
            "timestamp": format!("{date}T02:00:00.000Z"), "sessionId": "s",
            "requestId": id, "version": "2.0.0",
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": 1, "output_tokens": 2, "cache_read_input_tokens": 100
            }}
        });
        if let Some(cost) = recorded {
            row["costUSD"] = json!(cost);
        }
        row.to_string()
    };
    let lines = [
        record("a", "2026-01-01", Some(0.0)),
        record("b", "2026-01-02", None),
        record("c", "2026-01-03", None),
    ]
    .join("\n");
    let overrides = json!({"defaults":{"pricingOverrides":{(model):{
        "inputCostPerToken":0.0, "outputCostPerToken":0.0
    }}}});
    let fixture = fs_fixture!({
        "projects/demo/test.jsonl": format!("{lines}\n"),
        "config.json": "{}",
        "free.json": overrides.to_string(),
    });
    let run = |args: &[&str], strict: bool, config: &str| {
        Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .current_dir(fixture.root())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("CLAUDE_CONFIG_DIR", fixture.root())
            .env("TURBOTOKENS_CACHE_DIR", fixture.path("cache"))
            .env(
                "TURBOTOKENS_REQUIRE_PRICING",
                if strict { "1" } else { "0" },
            )
            .args(args)
            .args([
                "--config",
                config,
                "--offline",
                "--json",
                "--timezone",
                "UTC",
            ])
            .output()
            .unwrap()
    };
    for args in [
        &["claude", "daily"][..],
        &["claude", "monthly"],
        &["claude", "session"],
        &["daily", "--by-agent"],
        &["daily", "--sections", "daily,weekly,monthly"],
    ] {
        let result = run(args, false, "config.json");
        let warnings = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{args:?}: {warnings}");
        assert_eq!(warnings.matches(model).count(), 1, "{args:?}: {warnings}");
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["totals"]["totalTokens"], 309);
        assert!(!String::from_utf8_lossy(&result.stdout).contains("missingPricing"));

        // The warm report must still know which models lack prices.
        let blocked = run(args, true, "config.json");
        assert!(!blocked.status.success(), "{args:?}");
        assert!(blocked.stdout.is_empty());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains(model));
    }
    for (args, config, tokens) in [
        (
            &["claude", "daily", "--until", "20260101"][..],
            "config.json",
            103,
        ),
        (
            &["claude", "daily", "--mode", "display"],
            "config.json",
            309,
        ),
        (&["claude", "daily", "--no-cost"], "config.json", 309),
        (&["claude", "daily"], "free.json", 309),
    ] {
        let result = run(args, true, config);
        let warnings = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{args:?}: {warnings}");
        assert!(!warnings.contains(model), "{warnings}");
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["totals"]["totalTokens"], tokens);
    }
}

#[test]
fn codex_and_combined_reports_check_the_same_unpriced_tokens_before_jq() {
    let fixture = fs_fixture!({
        ".codex/sessions/rollout-demo.jsonl": concat!(
            r#"{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{"id":"demo"}}"#, "\n",
            r#"{"type":"turn_context","payload":{"model":"codexfixture987654"}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-01-01T00:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":50,"output_tokens":10,"total_tokens":110}}}}"#, "\n"
        ),
        "config.json": "{}",
    });
    for args in [&["codex", "daily"][..], &["daily"]] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_turbotokens"));
        cmd.current_dir(fixture.root())
            .env_clear()
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("CODEX_HOME", fixture.path(".codex"))
            .args(args)
            .args(["--config", "config.json", "--offline", "--timezone", "UTC"]);
        let result = cmd.arg("--json").output().unwrap();
        let warnings = String::from_utf8(result.stderr).unwrap();
        assert!(result.status.success(), "{args:?}: {warnings}");
        assert_eq!(
            warnings.matches("codexfixture987654").count(),
            1,
            "{warnings}"
        );
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["totals"]["totalTokens"], 110);
        let blocked = cmd
            .env("TURBOTOKENS_REQUIRE_PRICING", "1")
            .args(["--jq", ".totals"])
            .output()
            .unwrap();
        assert!(!blocked.status.success());
        assert!(blocked.stdout.is_empty());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("TURBOTOKENS_REQUIRE_PRICING"));
    }
}

#[test]
fn hidden_claude_usage_retains_pricing_flags_without_changing_json() {
    let fixture = fs_fixture!({
        "projects/demo/test.jsonl": concat!(
            r#"{"timestamp":"2026-01-02T00:00:00Z","sessionId":"s","requestId":"r","version":"2.1.0","costUSD":0.06,"message":{"id":"a","model":"fixture","usage":{"input_tokens":100,"output_tokens":10}}}"#, "\n",
            r#"{"timestamp":"2026-01-02T00:01:00Z","sessionId":"s","requestId":"q","version":"2.1.0","message":{"id":"b","model":"<synthetic>","usage":{"input_tokens":100,"output_tokens":10}}}"#, "\n"
        ),
        "config.json": "{}",
    });
    for args in [
        &["claude", "daily"][..],
        &["claude", "session"],
        &["monthly", "--by-agent"],
    ] {
        let run = |strict: bool| {
            Command::new(env!("CARGO_BIN_EXE_turbotokens"))
                .current_dir(fixture.root())
                .env_clear()
                .env("HOME", fixture.root())
                .env("USERPROFILE", fixture.root())
                .env("CLAUDE_CONFIG_DIR", fixture.root())
                .env("TURBOTOKENS_CACHE_DIR", fixture.path("cache"))
                .env(
                    "TURBOTOKENS_REQUIRE_PRICING",
                    if strict { "1" } else { "0" },
                )
                .args(args)
                .args(["--offline", "--json", "--config", "config.json"])
                .output()
                .unwrap()
        };
        let first = run(false);
        assert!(first.status.success(), "{args:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&first.stdout).unwrap()["totals"]["totalTokens"],
            220
        );
        let text = String::from_utf8(first.stdout).unwrap();
        assert!(!text.contains("unpricedUnattributed") && !text.contains("<synthetic>"));
        let strict = run(true);
        assert!(
            !strict.status.success() && strict.stdout.is_empty(),
            "{args:?}"
        );
        assert!(String::from_utf8_lossy(&strict.stderr).contains("<synthetic>"));
    }
}
