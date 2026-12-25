//! The installed executable is the contract. Use a synthetic HOME and an
//! explicit config so the host's agents and pricing overrides cannot leak in.
use serde_json::{Value, json};
use std::{fmt::Write, process::Command};
use turbotokens_test_support::Fixture;

fn run(f: &Fixture, args: &[&str]) -> String {
    run_with_stderr(f, args).0
}

fn run_with_stderr(f: &Fixture, args: &[&str]) -> (String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_turbotokens"));
    cmd.env_clear();
    for name in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "TMPDIR",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    for (key, path) in [
        ("OPENROUTER_USAGE_DIR", "receipts"),
        ("T3CODE_STATE_DB", "statev2.sqlite"),
        ("GROK_BOT_USAGE_CSV", "usage.csv"),
    ] {
        let source = f.path(path);
        if source.exists() {
            cmd.env(key, source);
        }
    }
    let result = cmd
        .current_dir(f.root())
        .env("HOME", f.root())
        .env("USERPROFILE", f.root())
        .env("CLAUDE_CONFIG_DIR", f.root())
        .env("NO_COLOR", "1")
        .env("TZ", "UTC")
        .env("COLUMNS", "120")
        .args(args)
        .args(["--offline", "--timezone", "UTC", "--config", "config.json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stderr = String::from_utf8(result.stderr).unwrap();
    if args.contains(&"--no-cost") {
        assert!(
            !stderr.contains("pricing") && !stderr.contains("Partial cost"),
            "{stderr}"
        );
    }
    assert!(!stderr.contains("Missing embedded pricing"), "{stderr}");
    (String::from_utf8(result.stdout).unwrap(), stderr)
}

fn fixture() -> Fixture {
    let f = Fixture::new();
    let _ = f.write_file("config.json", "{}");
    let date = "2026-12-12T10:00:00Z";
    let id = "22222222-3333-4444-8555-666666666666";
    let claude = json!({"timestamp":date,"sessionId":id,"requestId":"req","costUSD":0.015,
        "message":{"id":"msg","model":"sample-model","usage":{"input_tokens":20,
        "output_tokens":50,"cache_read_input_tokens":60,"cache_creation_input_tokens":10}}});
    let _ = f.write_file(
        format!("projects/private-project/{id}.jsonl"),
        format!("{claude}\n"),
    );
    let db = sqlite::open(f.path("statev2.sqlite")).unwrap();
    let link = json!({"driver":"claudeAgent","nativeThreadRef":{"strength":"strong","driver":"claudeAgent","nativeId":id}});
    db.execute(format!(
        "CREATE TABLE orchestration_v2_projection_provider_threads(payload_json TEXT);
        INSERT INTO orchestration_v2_projection_provider_threads VALUES ('{link}');"
    ))
    .unwrap();
    let _ = f.write_file("usage.csv", "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost\n2026-12-12,bot.chat,150,100,200,20,370,$0.25\n");
    let row = json!({"schema":"commits.openrouter.v1","source":"codie","timestamp":date,
        "generation":"c".repeat(64),"requestedModel":"demo/plan","model":"demo/served",
        "inputTokens":50,"cacheReadTokens":40,"cacheCreationTokens":10,"outputTokens":30,
        "reasoningTokens":15,"totalTokens":130,"costUsd":0.125,"byok":false,
        "latencyMs":900,"firstTokenMs":180,"finish":"stop"});
    let _ = f.write_file("receipts/2026-12-12.jsonl", format!("{row}\n{row}\n"));
    f
}

#[test]
fn direct_reports_keep_their_cli_contract_across_periods() {
    let f = fixture();
    let mut tables = String::new();
    for (agent, total) in [("openrouter", 130), ("grokbot", 370), ("t3code", 140)] {
        for kind in ["daily", "weekly", "monthly", "session"] {
            if kind == "session" && agent != "openrouter" {
                continue;
            }
            let text = run(&f, &[agent, kind, "--json"]);
            assert!(!text.contains("private-project"));
            let report: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                report["totals"]["totalTokens"], total,
                "{agent} {kind}: {text}"
            );
            if kind == "weekly" {
                assert_eq!(report["weekly"][0]["week"], "2026-12-07", "{agent}");
            }
            match agent {
                "openrouter" => {
                    assert_eq!(report["billing"]["recordedCostUsd"], 0.125);
                    assert_eq!(report["generations"]["servedModelChanged"], 1);
                    assert_eq!(report["generations"]["latencyMs"]["p95"], 900);
                }
                "grokbot" => assert_eq!(report["export"]["dayOnlyRecords"], 1),
                "t3code" => assert_eq!(report["providers"]["claude"]["totalTokens"], 140),
                _ => unreachable!(),
            }
            let table = run(&f, &[agent, kind]);
            assert!(!table.contains("private-project"));
            writeln!(tables, "{agent} {kind}\n{}", table.trim_end()).unwrap();
        }
        let no_cost = run(&f, &[agent, "daily", "--json", "--no-cost"]).to_lowercase();
        assert!(
            !no_cost.contains("cost") && !no_cost.contains("billing"),
            "{no_cost}"
        );
    }
    insta::assert_snapshot!("native_source_tables", tables);
}

#[test]
fn combined_total_uses_provider_sessions_once_and_preserves_receipts() {
    let f = fixture();
    for kind in ["daily", "weekly", "monthly", "session"] {
        let text = run(&f, &[kind, "--json", "--by-agent"]);
        let report: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["totals"]["totalTokens"], 640, "{text}");
        assert!(!text.contains("t3code"));
        assert!(text.contains("grokbot") && text.contains("openrouter"));
    }
}

#[test]
fn a_charge_without_tokens_survives_unified_and_dashboard_reports() {
    let f = fixture();
    // The other fixtures are all on the 12th. This is the only receipt on the 13th.
    let write = |charge: Option<f64>| {
        let row = json!({"schema":"commits.openrouter.v1","source":"codie",
            "timestamp":"2026-12-13T15:00:00Z","generation":"d".repeat(64),
            "model":"demo/served","requestedModel":"demo/served","inputTokens":0,
            "cacheReadTokens":0,"cacheCreationTokens":0,"outputTokens":0,"reasoningTokens":0,
            "totalTokens":0,"costUsd":charge,"latencyMs":100,"finish":"error"});
        let _ = f.write_file("receipts/2026-12-13.jsonl", format!("{row}\n"));
    };
    let day = |args: &[&str]| {
        let window = ["--since", "20261213", "--until", "20261213"];
        run_with_stderr(&f, &[args, &window].concat())
    };

    write(Some(0.10));
    for args in [&["openrouter", "daily", "--json"][..], &["daily", "--json"]] {
        let (out, warnings) = day(args);
        assert!(!warnings.contains("Partial cost"));
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["totals"]["totalTokens"], 0);
        assert_eq!(report["totals"]["totalCost"], 0.10);
        assert_eq!(report["daily"][0]["totalCost"], 0.10);
    }
    let (html, _) = day(&["dashboard", "--out", "-"]);
    let body = html.split_once(r#"id="report-data">"#).unwrap().1;
    let report: Value = serde_json::from_str(body.split_once("</script>").unwrap().0).unwrap();
    let agent = &report["daily"][0]["agents"][0];
    assert_eq!(agent["agent"], "openrouter");
    assert_eq!(agent["totalTokens"], 0);
    assert_eq!(agent["totalCost"], 0.10);
    assert_eq!(agent["modelBreakdowns"][0]["cost"], 0.10);

    let (tokens_only, _) = day(&["daily", "--json", "--no-cost"]);
    assert_eq!(
        serde_json::from_str::<Value>(&tokens_only).unwrap()["daily"],
        json!([])
    );
    for charge in [Some(0.0), None] {
        write(charge);
        let (out, warnings) = day(&["daily", "--json"]);
        assert_eq!(
            warnings.contains("Partial cost for openrouter."),
            charge.is_none()
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["daily"],
            json!([])
        );
    }
}

#[test]
fn a_missing_charge_never_suggests_downloading_an_unrelated_rate() {
    let f = fixture();
    let _=f.write_file("usage.csv","Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost\n2026-12-12,bot.chat,150,100,200,20,370,Included\n");
    for args in [
        &["grokbot", "daily"][..],
        &["grokbot", "daily", "--no-cost"][..],
    ] {
        let out = run(&f, args);
        assert!(out.contains("370"));
    }
}

#[test]
fn sample_role_comparison_reproduces_the_documented_tradeoff() {
    let f = fixture();
    let _ = f.write_file(
        "receipts/2026-12-12.jsonl",
        include_str!("../../../../examples/fixtures/openrouter/2026-12-12.jsonl"),
    );
    let report: Value = serde_json::from_str(&run(&f, &["openrouter", "daily", "--json"])).unwrap();
    assert_eq!(report["totals"]["totalTokens"], 12_000);
    assert_eq!(report["billing"]["recordedCostUsd"], 0.020);
    assert_eq!(report["billing"]["complete"], false);
    assert_eq!(report["billing"]["unpricedRows"], 1);
    assert_eq!(report["billing"]["zeroChargeRows"], 1);
    let groups = report["generations"]["byRoleAndModel"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    for (role, model, amount, first, elapsed, limit) in [
        ("builder", "sample/quick", None, 250, 1250, 0),
        ("reviewer", "sample/quick", Some(0.003), 200, 1400, 1),
        ("reviewer", "sample/long", Some(0.007), 400, 2200, 0),
    ] {
        let group = groups
            .iter()
            .find(|r| r["role"] == role && r["model"] == model)
            .unwrap();
        assert_eq!(group["count"], 2);
        assert_eq!(group["billing"]["meanCostUsd"], json!(amount));
        assert_eq!(group["firstTokenMs"]["p50"], first);
        assert_eq!(group["latencyMs"]["p95"], elapsed);
        assert_eq!(group["outputLimitReached"], limit);
    }
}

#[test]
fn weekend_charges_stay_together_until_the_next_monday() {
    let f = fixture();
    let sample = include_str!("../../../../examples/fixtures/openrouter/2026-12-12.jsonl");
    for (day, ch) in [("12", "a"), ("13", "b"), ("14", "c")] {
        let mut receipt: Value = serde_json::from_str(sample.lines().next().unwrap()).unwrap();
        receipt["timestamp"] = json!(format!("2026-12-{day}T12:00:00Z"));
        receipt["generation"] = json!(ch.repeat(64));
        let _ = f.write_file(
            format!("receipts/2026-12-{day}.jsonl"),
            format!("{receipt}\n"),
        );
    }
    let value: Value = serde_json::from_str(&run(&f, &["openrouter", "weekly", "--json"])).unwrap();
    let rows = value["weekly"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["week"], "2026-12-07");
    assert_eq!(rows[0]["messageCount"], 2);
    assert_eq!(rows[1]["week"], "2026-12-14");
    assert_eq!(rows[1]["messageCount"], 1);
}

#[test]
fn claude_session_windows_filter_individual_turns_including_the_end_day() {
    let f = Fixture::new();
    let _ = f.write_file("config.json", "{}");
    let turn = |id: &str, time: &str, input: u64| {
        json!({"timestamp":time,"sessionId":"alpha","requestId":id,"costUSD":0.02,
            "message":{"id":id,"model":"sample-model","usage":{"input_tokens":input,"output_tokens":200}}})
    };
    let before = turn("a", "2026-12-19T23:59:59Z", 1800);
    let after = turn("b", "2026-12-20T00:00:01Z", 2800);
    let _ = f.write_file("projects/demo/alpha.jsonl", format!("{before}\n{after}\n"));
    for (flag, date, expected) in [("--until", "20261219", 2000), ("--since", "20261220", 3000)] {
        for command in [
            vec!["claude", "session"],
            vec!["session"],
            vec!["session", "--id", "alpha"],
        ] {
            let mut args = command.clone();
            args.extend([flag, date, "--json"]);
            let report: Value = serde_json::from_str(&run(&f, &args)).unwrap();
            if command.contains(&"--id") {
                assert_eq!(report["totalTokens"], expected);
                assert_eq!(report["entries"].as_array().unwrap().len(), 1);
            } else {
                assert_eq!(report["totals"]["totalTokens"], expected, "{args:?}");
            }
        }
    }
}

#[test]
fn grok_reasoning_appears_in_the_model_agent_day_and_footer() {
    let f = Fixture::new();
    let _ = f.write_file("config.json", "{}");
    let _ = f.write_file("projects/demo/empty.jsonl", "");
    let _ = f.write_file(".grok/sessions/work/g1/events.jsonl", r#"{"ts":"2026-12-25T08:00:00Z","session_id":"g1","type":"turn_started","model_id":"grok-4.5"}"#);
    let _ = f.write_file(".grok/logs/unified.jsonl", r#"{"ts":"2026-12-25T08:00:00Z","sid":"g1","msg":"shell.turn.inference_done","ctx":{"prompt_tokens":1000,"cached_prompt_tokens":400,"completion_tokens":200,"reasoning_tokens":800,"loop_index":1}}"#);
    let report: Value = serde_json::from_str(&run(&f, &["daily", "--json"])).unwrap();
    assert_eq!(report["totals"]["totalTokens"], 2000);
    let table = run(&f, &["daily", "--breakdown"]);
    assert_eq!(table.matches("2,000").count(), 4, "{table}");
}

#[cfg(unix)]
#[test]
fn claude_alias_below_projects_uses_the_real_project_in_either_order() {
    let f = Fixture::new();
    let real = f.create_dir_all("cl");
    let alias = f.create_dir_all("projects").join("linked");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let _ = f.write_file("cl/projects/demo/alpha.jsonl",
        r#"{"timestamp":"2026-12-25T08:00:00Z","message":{"model":"claude-sonnet-4","usage":{"input_tokens":1700,"output_tokens":300}}}"#);
    for (first, second) in [(&alias, &real), (&real, &alias)] {
        let output = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .env_clear()
            .env("HOME", f.root())
            .env(
                "CLAUDE_CONFIG_DIR",
                format!("{},{}", first.display(), second.display()),
            )
            .args([
                "claude",
                "daily",
                "--project",
                "demo",
                "--offline",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["totals"]["totalTokens"], 2000, "{report}");
    }
}

#[test]
fn pi_extra_tokens_without_a_model_reach_the_agent_day_and_footer() {
    let f = Fixture::new();
    let _ = f.write_file("config.json", "{}");
    let _ = f.write_file("projects/demo/empty.jsonl", "");
    let reply = json!({"type":"message","timestamp":"2026-12-25T08:00:00Z",
        "message":{"role":"assistant","usage":{"input":300,"output":100,
            "cacheRead":50,"totalTokens":600}}});
    let _ = f.write_file(".pi/agent/sessions/project/one.jsonl", format!("{reply}\n"));
    let report: Value = serde_json::from_str(&run(&f, &["daily", "--json"])).unwrap();
    assert_eq!(report["totals"]["totalTokens"], 600);
    let table = run(&f, &["daily", "--breakdown"]);
    assert_eq!(table.matches("600").count(), 3, "{table}");
}

#[test]
fn session_id_misses_explain_the_claude_scope_and_preserve_json_null() {
    let f = Fixture::new();
    let _ = f.write_file("config.json", "{}");
    let _ = f.write_file("projects/demo/empty.jsonl", "");
    let (out, message) = run_with_stderr(&f, &["session", "--id", "rollout-beta"]);
    assert!(out.is_empty());
    assert!(message.contains("Claude Code"));
    assert!(message.contains("turbotokens codex session"));
    assert_eq!(
        run(&f, &["session", "--id", "rollout-beta", "--json"]),
        "null\n"
    );
}
