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
    let item = &day["agents"][0]["modelBreakdowns"][0];
    assert_eq!(item["modelName"], model);
    assert!(item.get("missingPricing").is_none());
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

#[test]
fn dashboard_tracks_recorded_charge_gaps_per_day_agent_and_model() {
    fn find<'a>(rows: &'a Value, key: &str, name: &str) -> &'a Value {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row[key] == name)
            .unwrap()
    }
    let receipt = |id: char, day: &str, model: &str, cost: Option<f64>| {
        json!({
            "schema": "commits.openrouter.v1", "source": "codie",
            "timestamp": format!("{day}T12:00:00Z"), "generation": id.to_string().repeat(64),
            "model": model, "requestedModel": model, "costUsd": cost,
            "inputTokens": 2, "cacheReadTokens": 0, "cacheCreationTokens": 0,
            "outputTokens": 1, "reasoningTokens": 0, "totalTokens": 3,
            "latencyMs": 300, "finish": "stop"
        })
        .to_string()
    };
    let first = "2026-01-01";
    let second = "2026-01-02";
    let third = "2026-01-03";
    let empty = |day: &str, id, name: &str| {
        let mut value: Value = serde_json::from_str(&receipt(id, day, name, None)).unwrap();
        for key in ["inputTokens", "outputTokens", "totalTokens"] {
            value[key] = json!(0);
        }
        value.to_string()
    };
    let fixture = fs_fixture!({
        "config.json": "{}",
        "private-receipts/2026-01-01.jsonl": [
            receipt('a', first, "openai/gpt-4o", Some(0.125)),
            receipt('b', first, "openai/gpt-4o", None),
            receipt('c', first, "sample/free", Some(0.0)),
            receipt('d', second, "openai/gpt-4o", Some(0.0)),
            receipt('e', second, "sample/paid", Some(0.25)),
            empty(second, 'f', "sample/mixed-fee"),
            empty(third, '1', "sample/solo-fee"),
        ].join("\n") + "\n",
        "private-export.csv": concat!(
            "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost\n",
            "2026-01-01,bot.chat,2,2,0,1,3,$0.00\n",
            "2026-01-02,bot.chat,2,2,0,1,3,Included\n",
            "2026-01-02,bot.chat,2,2,0,1,3,$0.25\n",
            "2026-01-02,bot.other,2,2,0,1,3,Unknown\n"
        ),
    });
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .current_dir(fixture.root())
            .env_clear()
            .env("HOME", fixture.root())
            .env("USERPROFILE", fixture.root())
            .env("OPENROUTER_USAGE_DIR", fixture.path("private-receipts"))
            .env("GROK_BOT_USAGE_CSV", fixture.path("private-export.csv"))
            .env(
                "TURBOTOKENS_MODEL_ALIASES",
                "openai/gpt-4o=shared,bot.chat=shared",
            )
            .args(args)
            .args(["--timezone", "UTC", "--config", "config.json"])
            .output()
            .unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{stderr}");
        assert!(!stderr.contains("Missing embedded pricing"), "{stderr}");
        assert_eq!(
            stderr.contains("Partial cost"),
            !args.contains(&"--no-cost")
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let report = data(&run(&["dashboard", "--out", "-"]));
    assert!(!report.to_string().contains("private-"));
    assert!(!report.to_string().contains(&"a".repeat(64)));
    assert_eq!(report["daily"].as_array().unwrap().len(), 3);
    for (day, agent, model, cost, missing) in [
        (first, "openrouter", "shared", 0.125, true),
        (first, "openrouter", "sample/free", 0.0, false),
        (first, "grokbot", "shared", 0.0, false),
        (second, "openrouter", "shared", 0.0, false),
        (second, "openrouter", "sample/paid", 0.25, false),
        (second, "grokbot", "shared", 0.25, true),
        (second, "grokbot", "bot.other", 0.0, true),
        (second, "openrouter", "sample/mixed-fee", 0.0, true),
        (third, "openrouter", "sample/solo-fee", 0.0, true),
    ] {
        let row = find(&report["daily"], "period", day);
        let group = find(&row["agents"], "agent", agent);
        let item = find(&group["modelBreakdowns"], "modelName", model);
        assert_eq!(item["cost"], cost);
        assert_eq!(item["missingPricing"], missing, "{day} {agent} {model}");
    }
    let tokens = data(&run(&["dashboard", "--out", "-", "--no-cost"]));
    let text = tokens.to_string();
    assert!(!text.contains("mixed-fee") && !text.contains("solo-fee"));
    for day in tokens["daily"].as_array().unwrap() {
        for agent in day["agents"].as_array().unwrap() {
            assert!(
                agent["modelBreakdowns"]
                    .as_array()
                    .unwrap()
                    .windows(2)
                    .all(|pair| pair[0]["modelName"].as_str() <= pair[1]["modelName"].as_str())
            );
        }
    }
    assert!(
        !text.contains("missingPricing")
            && !text.contains("totalCost")
            && !text.contains("\"cost\"")
    );
    let json = run(&["daily", "--offline", "--json", "--by-agent"]);
    assert!(!json.contains("missingPricing"));
    let daily: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(daily["daily"].as_array().unwrap().len(), 2);
    assert_eq!(daily["totals"]["totalCost"], 0.625);
    assert_eq!(daily["totals"]["totalTokens"], 27);
}
