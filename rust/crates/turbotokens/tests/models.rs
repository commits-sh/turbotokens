use std::process::Command;

use serde_json::{Value, json};
use turbotokens_test_support::Fixture;

fn command(f: &Fixture) -> Command {
    let _ = f.create_dir_all("projects");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_turbotokens"));
    cmd.current_dir(f.root())
        .env_clear()
        .env("HOME", f.root())
        .env("USERPROFILE", f.root())
        .env("CLAUDE_CONFIG_DIR", f.root())
        .env("OPENROUTER_USAGE_DIR", f.path("receipts"))
        .env("TURBOTOKENS_CACHE", "off")
        .args(["models", "--timezone", "UTC", "--offline", "--no-color"]);
    cmd
}

fn report(f: &Fixture, args: &[&str]) -> Value {
    let out = command(f).arg("--json").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn receipt(id: u32, name: &str, input: u64, output: u64, cost: Option<f64>) -> String {
    let name = if name.contains('/') {
        name.to_owned()
    } else {
        format!("vendor/{name}")
    };
    let mut event = json!({
        "schema":"commits.openrouter.v1", "source":"codie",
        "timestamp":"2026-12-12T03:00:00.000Z", "generation":format!("{id:064x}"),
        "requestedModel":"vendor/not-the-served-id", "model":name, "inputTokens":input,
        "cacheReadTokens":0, "cacheCreationTokens":0, "outputTokens":output,
        "reasoningTokens":0, "totalTokens":input+output,"latencyMs":53, "finish":"stop"
    });
    if let Some(price) = cost {
        event["costUsd"] = json!(price);
    }
    format!("{event}\n")
}

fn claude(day: u32, name: &str) -> String {
    let event = json!({
        "timestamp":format!("2026-12-{day}T02:00:00.000Z"),"sessionId":"private-session",
        "requestId":format!("req-{day}-{name}"),"costUSD":0.125,
        "message":{"id":format!("msg-{day}-{name}"),"model":name,"usage":{
            "input_tokens":50,"output_tokens":25,"cache_read_input_tokens":25
        }}
    });
    format!("{event}\n")
}

#[test]
fn match_keeps_global_rank_and_combines_agents_and_days_once() {
    let f = Fixture::new();
    let name = "vendor/gpt-6.3-astra";
    let _ = f.write_file(
        "projects/private-project/chat.jsonl",
        claude(11, name) + &claude(12, name),
    );
    let _ = f.write_file(
        "receipts/2026-12-12.jsonl",
        receipt(1, name, 40, 10, Some(0.25)) + &receipt(2, "other", 500, 20, Some(0.01)),
    );
    let data = report(&f, &["--match", "ASTRA"]);
    assert_eq!(data["modelCount"], 2);
    assert_eq!(data["models"].as_array().unwrap().len(), 1);
    let row = &data["models"][0];
    assert_eq!(row["modelName"], name);
    assert_eq!(row["rank"], 2);
    assert_eq!(row["activeDays"], 2);
    assert_eq!(row["firstSeen"], "2026-12-11");
    assert_eq!(row["lastSeen"], "2026-12-12");
    assert_eq!(row["agents"][0]["agent"], "claude");
    assert_eq!(row["agents"][0]["totalTokens"], 200);
    assert_eq!(row["agents"][1]["agent"], "openrouter");
    assert_eq!(row["agents"][1]["totalTokens"], 50);
    assert_eq!(row["totalTokens"], 250);
    assert_eq!(row["outputTokens"], 60);
    assert_eq!(row["cacheReadShare"], json!(50.0 / 190.0));
    assert_eq!(row["totalCost"], 0.5);
    assert!((row["costPer1KOutput"].as_f64().unwrap() - 500.0 / 60.0).abs() < 1e-10);
    assert_eq!(data["totals"]["totalTokens"], 770);
    assert_eq!(data["matchedTotals"]["totalTokens"], 250);
    assert_eq!(data["unattributed"]["totalTokens"], 0);
    for excluded in [
        "private-session",
        "private-project",
        "not-the-served-id",
        "other",
    ] {
        assert!(!data.to_string().contains(excluded));
    }
    for sort in ["output", "cost"] {
        let data = report(&f, &["--sort", sort, "--order", "asc"]);
        assert_eq!(data["models"][1]["modelName"], name);
        assert_eq!(data["models"][1]["rank"], 1);
    }
    let day = report(&f, &["--until", "2026-12-11"]);
    assert_eq!(day["totals"]["totalTokens"], 100);
    let none = report(&f, &["--match", "none"]);
    assert_eq!(none["models"], json!([]));
    assert_eq!(none["matchedTotals"]["totalTokens"], 0);
    assert_eq!(none["totals"], data["totals"]);
}

#[test]
fn free_unknown_and_fee_only_usage_have_distinct_meanings() {
    let f = Fixture::new();
    let _ = f.write_file(
        "receipts/2026-12-12.jsonl",
        receipt(1, "partial", 100, 40, Some(0.1))
            + &receipt(2, "partial", 0, 20, None)
            + &receipt(3, "free", 0, 12, Some(0.0))
            + &receipt(4, "fee-only", 0, 0, Some(0.00000001))
            + &receipt(5, "fee-missing", 0, 0, None),
    );
    let data = report(&f, &[]);
    let rows = data["models"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["totalCost"], 0.1);
    assert_eq!(rows[0]["costIsPartial"], true);
    assert!(rows[0]["costPer1KOutput"].is_null());
    assert_eq!(rows[1]["costIsPartial"], false);
    assert_eq!(rows[1]["costPer1KOutput"], 0.0);
    assert!(rows[1]["cacheReadShare"].is_null());
    assert_eq!(rows[2]["modelName"], "vendor/fee-missing");
    assert_eq!(rows[2]["costIsPartial"], true);
    assert_eq!(rows[3]["totalCost"], 0.00000001);
    assert!(rows[3]["costPer1KOutput"].is_null());
    let strict = command(&f)
        .env("TURBOTOKENS_REQUIRE_PRICING", "1")
        .arg("--json")
        .output()
        .unwrap();
    assert!(!strict.status.success() && strict.stdout.is_empty());
    let hidden = report(&f, &["--no-cost"]);
    assert_eq!(hidden["modelCount"], 2);
    let text = hidden.to_string().to_lowercase();
    assert!(!text.contains("cost") && !text.contains("fee-"));
}

#[test]
fn search_reaches_models_below_the_public_row_limit() {
    let f = Fixture::new();
    let mut lines = String::new();
    for i in 1..=128 {
        lines.push_str(&receipt(i, &format!("large/{i}"), 100, 0, Some(1.0)));
    }
    lines.push_str(&receipt(129, "gpt-6.2-astra", 1, 1, Some(0.25)));
    lines.push_str(&receipt(130, "gpt-6.3-astra", 1, 0, Some(0.1)));
    let _ = f.write_file("receipts/2026-12-12.jsonl", lines);
    let data = report(&f, &["--match", "astra"]);
    assert_eq!(data["modelCount"], 130);
    assert_eq!(data["models"][0]["rank"], 129);
    assert_eq!(data["models"][1]["rank"], 130);
    assert_eq!(data["matchedTotals"]["totalTokens"], 3);
    let out = command(&f)
        .env("COLUMNS", "42")
        .args(["--match", "astra", "--no-cost"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("#129  vendor/gpt-6.2-astra") && text.contains("#130  vendor/gpt-6.3-astra")
    );
    assert!(!text.contains('$') && !text.contains("large/"));
}

#[test]
fn synthetic_usage_stays_in_the_total_without_a_guessed_model() {
    let f = Fixture::new();
    let _ = f.write_file(
        "projects/a/session.jsonl",
        claude(11, "visible") + &claude(12, "<synthetic>"),
    );
    let data = report(&f, &[]);
    assert_eq!(data["modelCount"], 1);
    assert_eq!(data["unattributed"]["totalTokens"], 100);
    assert_eq!(data["unattributed"]["totalCost"], 0.125);
    assert_eq!(data["totals"]["totalTokens"], 200);
    assert_eq!(data["matchedTotals"]["totalTokens"], 100);
}

#[test]
fn reversing_the_view_preserves_ranks_and_totals_for_decimal_ties() {
    let f = Fixture::new();
    let mut lines = String::new();
    for (day, price) in [(11, 0.1), (12, 0.2), (13, 0.3)] {
        for (name, index) in [("model-a", day), ("model-b", 24 - day)] {
            let mut event: Value = serde_json::from_str(&claude(index, name)).unwrap();
            event["costUSD"] = json!(price);
            lines.push_str(&format!("{event}\n"));
        }
    }
    let _ = f.write_file("projects/demo/usage.jsonl", lines);
    let mut desc = report(&f, &["--sort", "cost"]);
    let asc = report(&f, &["--sort", "cost", "--order", "asc"]);
    assert_eq!(desc["models"][0]["modelName"], "model-a");
    desc["models"].as_array_mut().unwrap().reverse();
    assert_eq!(desc, asc);
}

#[test]
fn large_counts_and_model_suffixes_are_never_clipped() {
    let f = Fixture::new();
    let name = "vendor/0123456789-0123456789-0123456789-0123456789-astra-2";
    let _ = f.write_file(
        "receipts/2026-12-12.jsonl",
        receipt(1, name, 29_434_500_678, 1_234_500_678, Some(340125.45)),
    );
    for columns in ["80", "108", "120"] {
        let out = command(&f)
            .env("COLUMNS", columns)
            .args(["--sort", "output"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        for expected in [name, "30,669,001,356", "1,234,500,678", "$340125.45"] {
            assert!(text.contains(expected), "{columns}: {text}");
        }
    }
}

#[test]
fn cached_child_rechecks_parent_and_copies_on_every_report() {
    let f = Fixture::new();
    let header = |id: &str, parent: Option<&str>| {
        json!({"type":"session_meta","payload":{"id":id, "forked_from_id":parent}}).to_string()
    };
    let usage = |second: u32, input: u32| {
        json!({
            "timestamp":format!("2026-12-11T00:00:{second:02}Z"),
            "type":"event_msg", "payload":{"type":"token_count","info":{
                "model":"gpt-5", "last_token_usage":{"input_tokens":input}
            }}
        })
        .to_string()
    };
    let parent = |input| format!("{}\n{}\n", header("p", None), usage(1, input));
    let child = format!(
        "{}\n{}\n{}",
        header("c", Some("p")),
        usage(6, 100),
        usage(9, 10)
    );
    let _ = f.write_file("codex/sessions/child.jsonl", &child);
    let _ = f.write_file("codex/sessions/parent.jsonl", parent(100));
    let run = |mode: &str| {
        let result = command(&f)
            .env("CODEX_HOME", f.path("codex"))
            .env("TURBOTOKENS_CACHE_DIR", f.path("cache"))
            .env("TURBOTOKENS_CACHE", mode)
            .args(["--json", "--since", "20261210", "--until", "20261212"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    let check = |expected: u64| {
        let full = run("off");
        assert_eq!(run("on"), full);
        assert_eq!(run("on"), full);
        let data: Value = serde_json::from_slice(&full).unwrap();
        assert_eq!(data["totals"]["totalTokens"], expected);
    };
    check(110);
    assert!(f.path("cache/parse-v1/codex").is_dir());
    // A different parent leaves the child's first turn unmatched.
    std::fs::write(f.path("codex/sessions/parent.jsonl"), parent(101)).unwrap();
    check(211);
    // A matching archived copy anchors the replay again. Both distinct
    // parent turns still count, along with the independent ten-token turn.
    let _ = f.write_file("codex/archived_sessions/other.jsonl", parent(100));
    check(211);
    std::fs::remove_file(f.path("codex/sessions/parent.jsonl")).unwrap();
    check(110);
}

#[test]
fn models_seeds_the_session_projection_without_counting_daily_only_wrappers_twice() {
    use std::{
        fs,
        time::{Duration, UNIX_EPOCH},
    };
    let f = Fixture::new();
    let direct = claude(11, "claude-sonnet-4");
    let wrapped: Value = serde_json::from_str(&claude(12, "claude-sonnet-4")).unwrap();
    let _ = f.write_file(
        "projects/demo/chat.jsonl",
        format!("{direct}{}", json!({"data":{"message":wrapped}})),
    );
    let run = |report: &str, cache: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
            .current_dir(f.root())
            .env_clear()
            .env("HOME", f.root())
            .env("USERPROFILE", f.root())
            .env("CLAUDE_CONFIG_DIR", f.root())
            .env("TURBOTOKENS_CACHE_DIR", f.path("cache"))
            .env("TURBOTOKENS_CACHE", cache)
            .args([
                report,
                "--timezone",
                "UTC",
                "--offline",
                "--json",
                "--no-cost",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let models = run("models", "on");
    assert_eq!(models, run("models", "off"));
    assert_eq!(
        serde_json::from_slice::<Value>(&models).unwrap()["totals"]["totalTokens"],
        200
    );

    let folder = f.path("cache/parse-v1/claude");
    let entry = fs::read_dir(&folder)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let sentinel = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&entry)
        .unwrap()
        .set_modified(sentinel)
        .unwrap();
    let sessions = run("session", "on");
    assert_eq!(sessions, run("session", "off"));
    assert_eq!(
        serde_json::from_slice::<Value>(&sessions).unwrap()["totals"]["totalTokens"],
        100
    );
    assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
    assert_eq!(fs::metadata(entry).unwrap().modified().unwrap(), sentinel);
}

fn cached_claude_report(
    f: &Fixture,
    args: &[&str],
    roots: &str,
    aliases: &str,
    cache: &str,
) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_turbotokens"))
        .current_dir(f.root())
        .env_clear()
        .env("HOME", f.root())
        .env("USERPROFILE", f.root())
        .env("CLAUDE_CONFIG_DIR", roots)
        .env("TURBOTOKENS_MODEL_ALIASES", aliases)
        .env("TURBOTOKENS_CACHE_DIR", f.path(cache))
        .args(args)
        .args(["--json", "--offline", "--timezone", "UTC"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn changing_an_alias_can_move_the_winning_duplicate_to_another_day() {
    let f = Fixture::new();
    let entry = |day, model: &str| {
        json!({
            "timestamp":format!("2026-12-{day}T12:00:00Z"), "requestId":"req", "sessionId":"s",
            "message":{"id":"msg","model":model,"usage":{"input_tokens":1000,"output_tokens":2}}
        })
    };
    let _ = f.write_file(
        "projects/demo/a.jsonl",
        format!(
            "{}\n{}\n",
            entry(11, "claude-sonnet-4"),
            entry(12, "private-alpha")
        ),
    );
    for (model, first, second) in [
        ("claude-haiku-4-5", 1002, 0),
        ("claude-opus-4-6", 0, 1002),
        ("claude-haiku-4-5", 1002, 0),
    ] {
        let run = |args: &[&str]| {
            cached_claude_report(&f, args, ".", &format!("private-alpha={model}"), "cache")
        };
        let daily = run(&["claude", "daily", "--until", "20261211"]);
        assert_eq!(daily["totals"]["totalTokens"], first);
        let models = run(&["models", "--since", "20261212", "--until", "20261212"]);
        assert_eq!(models["totals"]["totalTokens"], second);
    }
}

#[test]
fn empty_project_does_not_share_reports_with_all_instances_in_either_order() {
    let f = Fixture::new();
    let mut row: Value = serde_json::from_str(&claude(11, "claude-sonnet-4")).unwrap();
    row["message"]["usage"]["input_tokens"] = json!(51);
    let _ = f.write_file("projects/demo/a.jsonl", row.to_string());
    let empty: (&[&str], u64) = (&["claude", "daily", "--project", ""], 0);
    let all: (&[&str], u64) = (&["claude", "daily", "--instances"], 101);
    for (cache, cases) in [("a", [empty, all]), ("b", [all, empty])] {
        for (args, expected) in cases {
            let data = cached_claude_report(&f, args, ".", "", cache);
            assert_eq!(data["totals"]["totalTokens"], expected);
        }
    }
}

#[cfg(unix)]
#[test]
fn real_and_symlinked_accounts_count_an_idless_message_once() {
    let f = Fixture::new();
    let _ = f.write_file(
        "real/projects/demo/a.jsonl",
        json!({
            "timestamp":"2026-12-11T12:00:00Z",
            "message":{"model":"claude-sonnet-4","usage":{"input_tokens":100,"output_tokens":0}}
        })
        .to_string(),
    );
    let _ = f.write_file(
        ".codex/sessions/one.jsonl",
        json!({"timestamp":"2026-12-11T12:00:01Z", "model":"gpt-5",
               "usage":{"input_tokens":100}})
        .to_string(),
    );
    std::os::unix::fs::symlink(f.path("real"), f.path("alias")).unwrap();
    let reports: &[(&[&str], u64)] = &[
        (&["claude", "daily"], 100),
        (&["claude", "session"], 100),
        (
            &["models", "--since", "20261211", "--until", "20261211"],
            200,
        ),
    ];
    for roots in ["real,alias", "alias,real"] {
        for &(args, expected) in reports {
            let data = cached_claude_report(&f, args, roots, "", "cache");
            assert_eq!(data["totals"]["totalTokens"], expected, "{args:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn project_filter_accepts_either_spelling_without_changing_session_names() {
    let f = Fixture::new();
    let _ = f.write_file(
        "projects/account/projects/demo/alpha.jsonl",
        claude(11, "claude-sonnet-4"),
    );
    for alias in ["first", "second"] {
        std::os::unix::fs::symlink(f.path("projects/account"), f.path(alias)).unwrap();
    }
    let daily = ["claude", "daily", "--project", "demo"];
    for roots in [
        "projects/account,first",
        "first,projects/account",
        "first,second",
        "second,first",
    ] {
        let report = cached_claude_report(&f, &daily, roots, "", "cache");
        assert_eq!(report["totals"]["totalTokens"], 100, "{roots}");
    }
    let _ = f.write_file(
        "projects/account/projects/demo/beta.jsonl",
        claude(12, "claude-sonnet-4"),
    );
    // The spelling below a "projects" folder would name both sessions "demo".
    for alias in ["linked", "x"] {
        let alias = f.path("projects").join(alias);
        std::os::unix::fs::symlink(f.path("projects/account"), alias).unwrap();
    }
    for roots in [
        "first,second",
        "projects/linked,first",
        "projects/x,first",
        "first,projects/linked",
    ] {
        let report = cached_claude_report(&f, &["claude", "session"], roots, "", "cache");
        let mut names: Vec<_> = report["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["sessionId"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["alpha", "beta"], "{roots}");
        assert_eq!(report["totals"]["totalTokens"], 200, "{roots}");
    }
}
