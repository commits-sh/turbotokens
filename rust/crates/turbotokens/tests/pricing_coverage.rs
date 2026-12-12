use std::process::Command;

use serde_json::{Value, json};
use turbotokens_test_support::fs_fixture;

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
