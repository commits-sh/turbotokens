use std::{
    env, fs,
    io::{self, IsTerminal as _, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::json;

mod chat_import;
mod completions;
mod daemon;
mod daemon_client;
#[cfg(unix)]
mod daemon_paths;
pub(crate) mod dashboard;
mod doctor;
mod heatmap;
mod import;
mod limits;
mod visual;
mod wrapped;

// Used by the daily report's daemon fast path once wired in; the export is
// part of the daemon's public-to-the-crate surface.
pub(crate) use daemon_client::try_daily_from_daemon;

use crate::pricing::PricingMap;
use crate::{
    BucketKind, Color, Context, DEFAULT_RECENT_DAYS, DEFAULT_SESSION_DURATION_HOURS,
    MILLIS_PER_DAY, MILLIS_PER_MINUTE, Result, SessionAccumulator, TimestampMs, block_json,
    calculate_burn_rate,
    cli::{
        BlocksArgs, ChatImportArgs, CompletionsArgs, CostSource, DaemonArgs, DailyArgs,
        HeatmapArgs, ImportArgs, LimitsArgs, LiveAgent, LiveArgs, SessionArgs, SharedArgs,
        SortOrder, StatuslineArgs, VisualBurnRate, WeekDay, WrappedArgs,
    },
    color,
    fast::FxHashMap,
    filter_and_sort_summaries, filter_blocks_by_date, format_currency, format_date, format_number,
    format_remaining_time, format_rfc3339_millis, group_project_output, identify_session_blocks,
    load_daily_summaries, load_entries, print_active_block_detail, print_blocks_table,
    print_json_or_jq, print_usage_json, print_usage_table, session_summary_json, sort_blocks,
    sort_summaries, summarize_summaries_by_bucket, summary_json, total_usage_tokens, totals_json,
    utc_now, wants_json,
};

pub(crate) fn run_daily(args: DailyArgs) -> Result<()> {
    if !args.watch {
        return render_daily_once(&args);
    }
    watch_loop(|| render_daily_once(&args))
}

/// Re-renders a report in place once a second, redrawn from the top-left of
/// the screen so updated rows simply paint over the old frame.
fn watch_loop(render: impl Fn() -> Result<()>) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err(crate::cli_error("--watch requires a terminal"));
    }
    loop {
        let mut out = io::stdout().lock();
        write!(out, "\x1b[H\x1b[2J")?;
        out.flush()?;
        drop(out);
        render()?;
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn render_daily_once(args: &DailyArgs) -> Result<()> {
    let shared = args.shared.clone();
    // A running daemon serves the same rows in under a millisecond; any
    // incompatibility or error falls back to the direct load path.
    let group_by_project = args.instances || args.project.is_some();
    let mut rows = match try_daily_from_daemon(&shared, args.project.as_deref(), group_by_project) {
        Some(rows) => rows,
        None => load_daily_summaries(&shared, args.project.as_deref(), group_by_project)?,
    };
    filter_and_sort_summaries(&mut rows, &shared, |row| {
        row.date.as_deref().unwrap_or_default()
    });

    if wants_json(&shared) {
        let output = if args.instances && rows.iter().any(|row| row.project.is_some()) {
            json!({
                "projects": group_project_output(&rows),
                "totals": totals_json(&rows),
            })
        } else {
            json!({
                "daily": rows.iter().map(summary_json).collect::<Vec<_>>(),
                "totals": totals_json(&rows),
            })
        };
        return print_usage_json(output, &rows, &shared);
    }

    print_usage_table(
        "Claude Code Token Usage Report - Daily",
        "Date",
        &rows,
        &shared,
        args.instances,
        args.project_aliases.as_deref(),
    )?;
    Ok(())
}

pub(crate) fn run_bucket(
    shared: SharedArgs,
    kind: BucketKind,
    start_of_week: WeekDay,
) -> Result<()> {
    let mut daily = crate::adapter::claude::load_period_days(&shared)?;
    filter_and_sort_summaries(&mut daily, &shared, |row| {
        row.date.as_deref().unwrap_or_default()
    });

    let mut buckets = summarize_summaries_by_bucket(&daily, kind, start_of_week);
    sort_summaries(&mut buckets, &shared.order, |row| match kind {
        BucketKind::Monthly => row.month.as_deref().unwrap_or_default(),
        BucketKind::Weekly => row.week.as_deref().unwrap_or_default(),
    });

    if wants_json(&shared) {
        let key = match kind {
            BucketKind::Monthly => "monthly",
            BucketKind::Weekly => "weekly",
        };
        let output = json!({
            key: buckets.iter().map(summary_json).collect::<Vec<_>>(),
            "totals": totals_json(&buckets),
        });
        return print_usage_json(output, &buckets, &shared);
    }

    let (title, col) = match kind {
        BucketKind::Monthly => ("Claude Code Token Usage Report - Monthly", "Month"),
        BucketKind::Weekly => ("Claude Code Token Usage Report - Weekly", "Week"),
    };
    print_usage_table(title, col, &buckets, &shared, false, None)?;
    Ok(())
}

pub(crate) fn run_session(args: SessionArgs) -> Result<()> {
    let shared = args.shared.clone();
    if let Some(id) = args.id {
        return run_session_id(&id, &shared);
    }

    let mut session_shared = shared.clone();
    session_shared.order = SortOrder::Desc;
    let entries = load_entries(&session_shared, None)?;
    let mut grouped = Vec::<SessionAccumulator>::new();
    let mut group_indexes = FxHashMap::<(Arc<str>, Arc<str>), usize>::default();
    for entry in &entries {
        let key = (
            Arc::clone(&entry.project_path),
            Arc::clone(&entry.session_id),
        );
        let index = *group_indexes.entry(key).or_insert_with(|| {
            let index = grouped.len();
            grouped.push(SessionAccumulator::default());
            index
        });
        grouped[index].add_entry(entry);
    }

    let mut rows = Vec::with_capacity(grouped.len());
    for group in grouped {
        rows.push(group.into_summary()?);
    }
    if session_shared.since.is_some() || session_shared.until.is_some() {
        rows.retain(|row| {
            let date = row
                .last_activity
                .as_deref()
                .unwrap_or_default()
                .replace('-', "");
            session_shared
                .since
                .as_ref()
                .is_none_or(|since| &date >= since)
                && session_shared
                    .until
                    .as_ref()
                    .is_none_or(|until| &date <= until)
        });
    }
    rows.retain(|row| {
        row.input_tokens + row.output_tokens + row.cache_creation_tokens + row.cache_read_tokens > 0
    });
    rows.sort_by(|a, b| match session_shared.order {
        SortOrder::Asc => a.total_cost.total_cmp(&b.total_cost),
        SortOrder::Desc => b.total_cost.total_cmp(&a.total_cost),
    });

    if wants_json(&session_shared) {
        let output = json!({
            "sessions": rows.iter().map(session_summary_json).collect::<Vec<_>>(),
            "totals": totals_json(&rows),
        });
        return print_usage_json(output, &rows, &session_shared);
    }

    print_usage_table(
        "Claude Code Token Usage Report - By Session",
        "Session",
        &rows,
        &session_shared,
        false,
        None,
    )?;
    Ok(())
}

fn run_session_id(id: &str, shared: &SharedArgs) -> Result<()> {
    let entries = load_entries(shared, None)?;
    let mut session_entries = entries
        .into_iter()
        .filter(|entry| {
            entry.data.session_id.as_deref() == Some(id) || entry.session_id.as_ref() == id
        })
        .collect::<Vec<_>>();
    session_entries.sort_by_key(|entry| entry.timestamp);

    if session_entries.is_empty() {
        if wants_json(shared) {
            println!("null");
        } else {
            eprintln!("No session found with ID: {id}");
        }
        return Ok(());
    }

    let total_cost = session_entries.iter().map(|entry| entry.cost).sum::<f64>();
    crate::check_report_pricing(
        session_entries
            .iter()
            .filter_map(|entry| entry.missing_pricing_model.as_deref()),
        shared,
    )?;
    let total_tokens = session_entries
        .iter()
        .map(|entry| total_usage_tokens(entry.data.message.usage))
        .sum::<u64>();

    if wants_json(shared) {
        let output = json!({
            "sessionId": id,
            "totalCost": total_cost,
            "totalTokens": total_tokens,
            "entries": session_entries.iter().map(|entry| json!({
                "timestamp": entry.data.timestamp,
                "inputTokens": entry.data.message.usage.input_tokens,
                "outputTokens": entry.data.message.usage.output_tokens,
                "cacheCreationTokens": entry.data.message.usage.cache_creation_input_tokens,
                "cacheReadTokens": entry.data.message.usage.cache_read_input_tokens,
                "model": entry.data.message.model.as_deref().unwrap_or("unknown"),
                "costUSD": entry.data.cost_usd.unwrap_or(0.0),
            })).collect::<Vec<_>>(),
        });
        print_json_or_jq(output, shared.jq.as_deref(), shared.no_cost)?;
        return Ok(());
    }

    println!("Claude Code Session Usage - {id}");
    if !shared.no_cost {
        println!("Total Cost: {}", format_currency(total_cost));
    }
    println!("Total Tokens: {}", format_number(total_tokens));
    println!("Total Entries: {}", session_entries.len());
    Ok(())
}

pub(crate) fn run_blocks(args: BlocksArgs) -> Result<()> {
    if args.session_length <= 0.0 {
        return Err(crate::cli_error("Session length must be a positive number"));
    }
    if !args.watch {
        return render_blocks_once(&args);
    }
    watch_loop(|| render_blocks_once(&args))
}

fn render_blocks_once(args: &BlocksArgs) -> Result<()> {
    let shared = args.shared.clone();
    let entries = load_entries(&shared, None)?;
    let mut blocks = identify_session_blocks(entries, args.session_length);
    filter_blocks_by_date(&mut blocks, &shared);
    sort_blocks(&mut blocks, &shared.order);

    if args.recent {
        let cutoff = utc_now()
            .checked_sub_millis(DEFAULT_RECENT_DAYS * MILLIS_PER_DAY)
            .unwrap_or(TimestampMs::UNIX_EPOCH);
        blocks.retain(|block| block.start_time >= cutoff || block.is_active);
    }

    if args.active {
        blocks.retain(|block| block.is_active);
    }

    let max_tokens = blocks
        .iter()
        .filter(|block| !block.is_gap && !block.is_active)
        .map(|block| block.token_counts.total())
        .max()
        .unwrap_or(0);

    if wants_json(&shared) {
        let output = json!({
            "blocks": blocks.iter().map(|block| block_json(block, args.token_limit.as_deref(), max_tokens)).collect::<Vec<_>>(),
        });
        print_json_or_jq(output, shared.jq.as_deref(), shared.no_cost)?;
        return Ok(());
    }

    if args.active && blocks.is_empty() {
        println!("No active session block found.");
        return Ok(());
    }
    if args.active && blocks.len() == 1 {
        print_active_block_detail(&blocks[0], args.token_limit.as_deref(), max_tokens, &shared);
        return Ok(());
    }
    print_blocks_table(&blocks, args.token_limit.as_deref(), max_tokens, &shared)?;
    Ok(())
}

/// The dashboard and totals feed include the selected day in their data.
/// Refuse a bad window before reading logs or writing a mislabeled export.
pub(crate) fn validate_report_window(shared: &SharedArgs) -> Result<()> {
    let tz = crate::parse_tz(shared.timezone.as_deref());
    if let Some(name) = &shared.timezone
        && tz.is_none()
    {
        return Err(crate::cli_error(format!(
            "Unknown --timezone '{name}'. Use UTC or an IANA time zone such as America/Chicago."
        )));
    }
    let (start, end) = crate::date_range_bounds_ms(
        shared.since.as_deref(),
        shared.until.as_deref(),
        tz.as_ref(),
    );
    for (flag, value, parsed) in [
        ("--since", &shared.since, start),
        ("--until", &shared.until, end),
    ] {
        if let Some(date) = value
            && parsed.is_none()
        {
            return Err(crate::cli_error(format!(
                "Invalid {flag} date '{date}'. Use a calendar date in YYYYMMDD or YYYY-MM-DD format."
            )));
        }
    }
    if matches!((start, end), (Some(a), Some(b)) if a >= b) {
        return Err(crate::cli_error("--since must be on or before --until."));
    }
    Ok(())
}

pub(crate) fn run_live(args: LiveArgs) -> Result<()> {
    if args.totals {
        validate_report_window(&args.shared)?;
    }
    match args.agent {
        LiveAgent::Claude => crate::adapter::claude::run_live(&args),
        LiveAgent::Codex => crate::adapter::codex::run_live(&args),
        LiveAgent::Grok => crate::adapter::grok::run_live(&args),
        LiveAgent::Antigravity => crate::adapter::antigravity::run_live(&args),
        LiveAgent::GrokBot => crate::adapter::grokbot::run_live(&args),
        LiveAgent::OpenRouter => crate::adapter::openrouter::run_live(&args),
        LiveAgent::Muse => crate::adapter::muse::run_live(&args),
        LiveAgent::Hermes => crate::adapter::hermes::run_live(&args),
        LiveAgent::T3Code => crate::adapter::t3code::run_live(&args),
        LiveAgent::Gemini => crate::adapter::gemini::run_live(&args),
    }
}

pub(crate) fn run_daemon(args: DaemonArgs) -> Result<()> {
    daemon::run(args)
}

pub(crate) fn run_doctor(shared: SharedArgs) -> Result<()> {
    doctor::run(&shared)
}

pub(crate) fn run_limits(args: LimitsArgs) -> Result<()> {
    limits::run(&args)
}

pub(crate) fn run_import(args: ImportArgs) -> Result<()> {
    import::run(&args)
}

pub(crate) fn run_chat_import(args: ChatImportArgs) -> Result<()> {
    chat_import::run(&args)
}

pub(crate) fn run_heatmap(args: HeatmapArgs) -> Result<()> {
    heatmap::run(&args)
}

pub(crate) fn run_wrapped(args: WrappedArgs) -> Result<()> {
    wrapped::run(&args)
}

pub(crate) fn run_completions(args: CompletionsArgs) -> Result<()> {
    completions::run(args)
}

pub(crate) fn run_statusline(args: StatuslineArgs) -> Result<()> {
    if args.context_low_threshold >= args.context_medium_threshold {
        return Err(crate::cli_error(format!(
            "Context low threshold ({}) must be less than medium threshold ({})",
            args.context_low_threshold, args.context_medium_threshold
        )));
    }

    let mut stdin = String::new();
    io::stdin().read_to_string(&mut stdin)?;
    if stdin.trim().is_empty() {
        return Err(crate::cli_error("❌ No input provided"));
    }

    let hook: StatuslineHook =
        serde_json::from_str(stdin.trim()).context("Invalid input format")?;
    let shared = SharedArgs {
        offline: args.offline && !args.no_offline,
        ..SharedArgs::default()
    };
    let cache_path = (args.cache && !args.no_cache)
        .then(|| statusline_cache_path(&hook.session_id))
        .flatten();
    let current_mtime = if hook.transcript_path.is_empty() {
        0
    } else {
        transcript_mtime_ms(Path::new(&hook.transcript_path)).unwrap_or_default()
    };
    let initial_cache = cache_path.as_deref().and_then(read_statusline_cache);

    if let Some(cache) = initial_cache.as_ref()
        && let Some(output) =
            cached_statusline_output(cache, current_mtime, now_millis(), args.refresh_interval)
    {
        println!("{output}");
        return Ok(());
    }

    if let Some(path) = cache_path.as_deref() {
        mark_statusline_cache_updating(path, &hook, current_mtime, initial_cache.as_ref());
    }

    let statusline_result = render_statusline(&hook, &args, &shared);
    match statusline_result {
        Ok(statusline) => {
            println!("{statusline}");
            if let Some(path) = cache_path.as_deref() {
                write_statusline_cache(
                    path,
                    StatuslineCache::completed(&hook, statusline, current_mtime, now_millis()),
                );
            }
        }
        Err(error) => {
            if let Some(cache) = initial_cache
                .as_ref()
                .filter(|cache| !cache.last_output.is_empty())
            {
                println!("{}", cache.last_output);
            } else {
                println!("❌ Error generating status");
            }
            if let Some(path) = cache_path.as_deref() {
                release_statusline_cache(path);
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Resolve the model label shown in the statusline.
///
/// Looks up the model's `display_name` in the user-configured alias map and
/// returns the matching short label when present. Long identifiers such as AWS
/// Bedrock inference profile ARNs can therefore be displayed as a concise name.
/// Falls back to the original `display_name` when no alias matches.
fn resolve_model_label<'a>(
    aliases: &'a std::collections::HashMap<String, String>,
    display_name: &'a str,
) -> &'a str {
    aliases
        .get(display_name)
        .map(String::as_str)
        .unwrap_or(display_name)
}

/// Format the model segment of the statusline.
///
/// Appends the reasoning effort level reported by Claude Code (e.g.
/// `Fable 5 (high)`) when present. Claude Code omits the `effort` field for
/// models without the effort parameter, so the segment falls back to the bare
/// model label in that case.
fn format_model_segment(model_label: &str, effort: Option<&HookEffort>) -> String {
    match effort {
        Some(effort) if !effort.level.is_empty() => format!("{model_label} ({})", effort.level),
        _ => model_label.to_string(),
    }
}

fn render_statusline(
    hook: &StatuslineHook,
    args: &StatuslineArgs,
    shared: &SharedArgs,
) -> Result<String> {
    let (session_cost, matched_agent) = match args.cost_source {
        CostSource::Cc => (hook.cost.as_ref().map(|cost| cost.total_cost_usd), None),
        CostSource::Turbotokens => match resolve_session_cost_and_agent(&hook.session_id, shared) {
            Ok((cost, agent)) => (Some(cost), agent),
            Err(_) => (None, None),
        },
        CostSource::Auto => {
            if let Some(cost) = hook.cost.as_ref().map(|cost| cost.total_cost_usd) {
                (Some(cost), None)
            } else {
                match resolve_session_cost_and_agent(&hook.session_id, shared) {
                    Ok((cost, agent)) => (Some(cost), agent),
                    Err(_) => (None, None),
                }
            }
        }
        CostSource::Both => (None, None),
    };

    let (turbotokens_cost, both_agent) = if args.cost_source == CostSource::Both {
        match resolve_session_cost_and_agent(&hook.session_id, shared) {
            Ok((cost, agent)) => (Some(cost), agent),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };
    let cc_cost = if args.cost_source == CostSource::Both {
        hook.cost.as_ref().map(|cost| cost.total_cost_usd)
    } else {
        None
    };

    let default_agent = match args.default_agent {
        Some(LiveAgent::Antigravity) => Some(StatuslineAgent::Antigravity),
        Some(LiveAgent::Gemini) => Some(StatuslineAgent::Gemini),
        _ => None,
    };
    let agent = infer_statusline_agent(hook, matched_agent.or(both_agent), default_agent);
    let today_shared = statusline_today_shared(args, shared, utc_now());
    let (today_cost, blocks) = load_statusline_today_and_blocks(agent, args, shared, &today_shared);
    let active_block = blocks.iter().find(|block| block.is_active && !block.is_gap);
    let (block_info, burn_rate_info) = if let Some(block) = active_block {
        let remaining = block.end_time.duration_since(utc_now()) / MILLIS_PER_MINUTE;
        let mut burn = String::new();
        if let Some(rate) = calculate_burn_rate(block) {
            let mut segments = vec![format!("{}/hr", format_currency(rate.cost_per_hour))];
            let status = if rate.tokens_per_minute_for_indicator < 2000.0 {
                ("🟢", "Normal")
            } else if rate.tokens_per_minute_for_indicator < 5000.0 {
                ("⚠️", "Moderate")
            } else {
                ("🚨", "High")
            };
            if matches!(
                args.visual_burn_rate,
                VisualBurnRate::Emoji | VisualBurnRate::EmojiText
            ) {
                segments.push(status.0.to_string());
            }
            if matches!(
                args.visual_burn_rate,
                VisualBurnRate::Text | VisualBurnRate::EmojiText
            ) {
                segments.push(format!("({})", status.1));
            }
            burn = format!(" | 🔥 {}", segments.join(" "));
        }
        (
            format!(
                "{} block ({})",
                format_currency(block.cost_usd),
                format_remaining_time(remaining)
            ),
            burn,
        )
    } else {
        ("No active block".to_string(), String::new())
    };

    let context_info = hook
        .context_window
        .as_ref()
        .and_then(|context| format_hook_context(context, hook.model.id.as_deref(), args, shared))
        .or_else(|| {
            calculate_context_tokens_from_transcript(
                Path::new(&hook.transcript_path),
                hook.model.id.as_deref(),
                shared.offline,
                shared,
            )
            .map(|context| {
                format_statusline_context(
                    context.total_input_tokens,
                    context.context_window_size,
                    args,
                    shared,
                )
            })
        });

    let session_display = if args.cost_source == CostSource::Both {
        format!(
            "({} cc / {} turbotokens)",
            cc_cost
                .map(format_currency)
                .unwrap_or_else(|| "N/A".to_string()),
            turbotokens_cost
                .map(format_currency)
                .unwrap_or_else(|| "N/A".to_string())
        )
    } else {
        session_cost
            .map(format_currency)
            .unwrap_or_else(|| "N/A".to_string())
    };

    let model_label = resolve_model_label(&args.model_label_aliases, hook.model.display_label());
    let model_segment = format_model_segment(model_label, hook.effort.as_ref());

    Ok(format!(
        "🤖 {} | 💰 {} session / {} today / {}{} | 🧠 {}",
        model_segment,
        session_display,
        format_currency(today_cost),
        block_info,
        burn_rate_info,
        context_info.unwrap_or_else(|| "N/A".to_string())
    ))
}

fn statusline_today_shared(
    args: &StatuslineArgs,
    shared: &SharedArgs,
    now: TimestampMs,
) -> SharedArgs {
    let today = format_date(now, args.timezone.as_deref()).replace('-', "");
    SharedArgs {
        since: Some(today.clone()),
        until: Some(today),
        offline: shared.offline,
        pricing_overrides: shared.pricing_overrides.clone(),
        timezone: args.timezone.clone(),
        ..SharedArgs::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatuslineAgent {
    Claude,
    Antigravity,
    Gemini,
}

fn is_valid_session_id(session_id: &str) -> bool {
    if session_id.is_empty() || session_id.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(session_id).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn is_antigravity_transcript_path(transcript_path: &str) -> bool {
    if transcript_path.is_empty() {
        return false;
    }
    let normalized = transcript_path.replace('\\', "/").to_ascii_lowercase();
    normalized.contains("/.system_generated/logs/transcript.jsonl")
        || normalized.contains("/antigravity/")
        || normalized.contains("/antigravity-cli/")
        || (normalized.contains("/brain/") && normalized.ends_with("/transcript.jsonl"))
}

fn is_gemini_model_hint(model: &HookModel) -> bool {
    [model.id.as_deref(), model.display_name.as_deref()]
        .into_iter()
        .flatten()
        .any(|raw| {
            let lower = raw.trim().to_ascii_lowercase();
            lower.starts_with("gemini-")
                || lower.starts_with("gemini ")
                || lower.starts_with("gemma-")
                || lower.starts_with("gemma ")
                || lower.starts_with("google/gemini")
                || lower.starts_with("google/gemma")
                || lower.starts_with("vertex_ai/gemini")
                || lower.starts_with("gemini/")
                || lower.starts_with("model_placeholder_m")
        })
}

fn infer_statusline_agent(
    hook: &StatuslineHook,
    matched_agent: Option<StatuslineAgent>,
    default_agent: Option<StatuslineAgent>,
) -> StatuslineAgent {
    if let Some(agent) = matched_agent {
        return agent;
    }
    if hook.agent_state.is_some() || is_antigravity_transcript_path(&hook.transcript_path) {
        return StatuslineAgent::Antigravity;
    }
    if is_gemini_model_hint(&hook.model) {
        return StatuslineAgent::Gemini;
    }
    default_agent.unwrap_or(StatuslineAgent::Claude)
}

fn load_statusline_today_and_blocks(
    agent: StatuslineAgent,
    args: &StatuslineArgs,
    shared: &SharedArgs,
    today_shared: &SharedArgs,
) -> (f64, Vec<crate::blocks::SessionBlock>) {
    let today_yyyymmdd = today_shared.since.as_deref().unwrap_or_default();
    match agent {
        StatuslineAgent::Claude => {
            let today_cost = load_entries(today_shared, None)
                .map(|entries| {
                    entries
                        .iter()
                        .filter(|entry| entry.date.replace('-', "") == today_yyyymmdd)
                        .map(|entry| entry.cost)
                        .sum::<f64>()
                })
                .unwrap_or(0.0);
            let blocks = load_entries(shared, None)
                .map(|entries| identify_session_blocks(entries, DEFAULT_SESSION_DURATION_HOURS))
                .unwrap_or_default();
            (today_cost, blocks)
        }
        StatuslineAgent::Antigravity => {
            let pricing = PricingMap::load_with_overrides(
                shared.offline,
                false,
                shared.pricing_overrides.iter(),
            );
            let agent_shared = SharedArgs {
                offline: shared.offline,
                pricing_overrides: shared.pricing_overrides.clone(),
                timezone: args.timezone.clone(),
                ..SharedArgs::default()
            };
            let entries =
                crate::adapter::antigravity::load_statusline_entries(&agent_shared, &pricing)
                    .unwrap_or_default();
            let today_cost = entries
                .iter()
                .filter(|entry| entry.date.replace('-', "") == today_yyyymmdd)
                .map(|entry| entry.cost)
                .sum::<f64>();
            let blocks = identify_session_blocks(entries, DEFAULT_SESSION_DURATION_HOURS);
            (today_cost, blocks)
        }
        StatuslineAgent::Gemini => {
            let pricing = PricingMap::load_with_overrides(
                shared.offline,
                false,
                shared.pricing_overrides.iter(),
            );
            let agent_shared = SharedArgs {
                offline: shared.offline,
                pricing_overrides: shared.pricing_overrides.clone(),
                timezone: args.timezone.clone(),
                ..SharedArgs::default()
            };
            let entries =
                crate::adapter::gemini::load_entries(&agent_shared, &pricing).unwrap_or_default();
            let today_cost = entries
                .iter()
                .filter(|entry| entry.date.replace('-', "") == today_yyyymmdd)
                .map(|entry| entry.cost)
                .sum::<f64>();
            let blocks = identify_session_blocks(entries, DEFAULT_SESSION_DURATION_HOURS);
            (today_cost, blocks)
        }
    }
}

#[cfg(test)]
fn calculate_session_cost(session_id: &str, shared: &SharedArgs) -> Result<f64> {
    resolve_session_cost_and_agent(session_id, shared).map(|(cost, _)| cost)
}

fn resolve_session_cost_and_agent(
    session_id: &str,
    shared: &SharedArgs,
) -> Result<(f64, Option<StatuslineAgent>)> {
    let session_id = session_id.trim();
    if !is_valid_session_id(session_id) {
        return Err(crate::cli_error("Invalid session ID"));
    }
    let claude_result = load_entries(shared, None);
    if let Ok(entries) = &claude_result {
        let mut matched = false;
        let mut total = 0.0;
        for entry in entries {
            if entry.data.session_id.as_deref() == Some(session_id)
                || entry.session_id.as_ref() == session_id
            {
                matched = true;
                total += entry.cost;
            }
        }
        if matched {
            return Ok((total, Some(StatuslineAgent::Claude)));
        }
    }

    // Only pay for Antigravity / Gemini lookup when Claude Code has no matching session.
    let pricing =
        PricingMap::load_with_overrides(shared.offline, false, shared.pricing_overrides.iter());
    if let Ok(entries) =
        crate::adapter::antigravity::load_session_entries(session_id, shared, &pricing)
        && !entries.is_empty()
    {
        return Ok((
            entries.iter().map(|entry| entry.cost).sum(),
            Some(StatuslineAgent::Antigravity),
        ));
    }
    if let Ok(entries) = crate::adapter::gemini::load_entries(shared, &pricing) {
        let mut matched = false;
        let mut total = 0.0;
        for entry in entries {
            if entry.data.session_id.as_deref() == Some(session_id)
                || entry.session_id.as_ref() == session_id
            {
                matched = true;
                total += entry.cost;
            }
        }
        if matched {
            return Ok((total, Some(StatuslineAgent::Gemini)));
        }
    }

    claude_result.map(|_| (0.0, None))
}

fn clamp_context_percentage(value: f64) -> Option<u64> {
    if !value.is_finite() {
        return None;
    }
    Some(value.clamp(0.0, 100.0).round() as u64)
}

fn lookup_context_limit(model_id: Option<&str>, offline: bool, shared: &SharedArgs) -> Option<u64> {
    model_id
        .filter(|model_id| !model_id.is_empty())
        .and_then(|model_id| {
            PricingMap::load_with_overrides(offline, false, shared.pricing_overrides.iter())
                .context_limit(model_id)
        })
}

fn format_hook_context(
    context: &HookContext,
    model_id: Option<&str>,
    args: &StatuslineArgs,
    shared: &SharedArgs,
) -> Option<String> {
    if let Some(total_input_tokens) = context.total_input_tokens {
        let context_window_size = context
            .context_window_size
            .or_else(|| lookup_context_limit(model_id, shared.offline, shared))
            .unwrap_or(200_000);
        return Some(format_statusline_context(
            total_input_tokens,
            context_window_size,
            args,
            shared,
        ));
    }
    let raw_percentage = context.used_percentage?;
    let percentage = clamp_context_percentage(raw_percentage)?;
    let context_color = statusline_context_color(percentage, args);
    let colored_pct = color(shared, format!("{percentage}%"), context_color);
    if let Some(window_size) = context.context_window_size.filter(|size| *size > 0) {
        let clamped_ratio = raw_percentage.clamp(0.0, 100.0) / 100.0;
        let estimated_tokens = ((window_size as f64) * clamped_ratio).round() as u64;
        Some(format!(
            "{} ({colored_pct})",
            format_number(estimated_tokens)
        ))
    } else {
        Some(colored_pct)
    }
}

fn format_statusline_context(
    input_tokens: u64,
    context_limit: u64,
    args: &StatuslineArgs,
    shared: &SharedArgs,
) -> String {
    let percentage = if context_limit == 0 {
        0
    } else {
        ((input_tokens as f64 / context_limit as f64) * 100.0).round() as u64
    };
    let context_color = statusline_context_color(percentage, args);
    format!(
        "{} ({})",
        format_number(input_tokens),
        color(shared, format!("{percentage}%"), context_color)
    )
}

fn statusline_context_color(percentage: u64, args: &StatuslineArgs) -> Color {
    if percentage < u64::from(args.context_low_threshold) {
        Color::Green
    } else if percentage < u64::from(args.context_medium_threshold) {
        Color::Yellow
    } else {
        Color::Red
    }
}

/// Context usage is always from the most recent assistant message, which
/// lives near the end of the transcript. Read a tail window first and only
/// fall back to a full read when nothing matches — transcripts grow to tens
/// of megabytes, and statusline runs on every prompt render.
const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;

#[derive(Debug, Deserialize)]
struct TranscriptContextLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    message: Option<TranscriptContextMessage>,
    model: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TranscriptContextMessage {
    usage: Option<TranscriptContextUsage>,
}

#[derive(Debug, Deserialize)]
struct TranscriptContextUsage {
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedTranscriptContext {
    total_input_tokens: u64,
    context_window_size: u64,
}

fn latest_context_usage(content: &[u8]) -> Option<(u64, Option<String>)> {
    let assistant_marker = memchr::memmem::Finder::new(br#""type":"assistant""#);
    let usage_marker = memchr::memmem::Finder::new(br#""usage":{"#);
    let planner_marker = memchr::memmem::Finder::new(br#""PLANNER_RESPONSE""#);
    let checkpoint_marker = memchr::memmem::Finder::new(br#""CHECKPOINT""#);
    let input_tokens_marker = memchr::memmem::Finder::new(br#""input_tokens""#);
    let cache_read_marker = memchr::memmem::Finder::new(br#""cache_read"#);
    let cache_write_marker = memchr::memmem::Finder::new(br#""cache_write"#);
    let cache_creation_marker = memchr::memmem::Finder::new(br#""cache_creation"#);
    let model_marker = memchr::memmem::Finder::new(br#""model""#);

    let mut pending_antigravity_tokens: Option<u64> = None;

    for line in crate::fast::byte_lines(content).rev() {
        if let Some(tokens) = pending_antigravity_tokens {
            if (planner_marker.find(line).is_some() || checkpoint_marker.find(line).is_some())
                && model_marker.find(line).is_some()
                && let Ok(parsed) = serde_json::from_slice::<TranscriptContextLine>(line)
                && matches!(
                    parsed.kind.as_deref(),
                    Some("PLANNER_RESPONSE" | "CHECKPOINT")
                )
                && let Some(model) = parsed.model.filter(|model| !model.trim().is_empty())
            {
                return Some((tokens, Some(model)));
            }
            continue;
        }
        let is_claude_candidate =
            assistant_marker.find(line).is_some() && usage_marker.find(line).is_some();
        let is_antigravity_candidate = (planner_marker.find(line).is_some()
            || checkpoint_marker.find(line).is_some())
            && (input_tokens_marker.find(line).is_some()
                || cache_read_marker.find(line).is_some()
                || cache_write_marker.find(line).is_some()
                || cache_creation_marker.find(line).is_some());
        if !is_claude_candidate && !is_antigravity_candidate {
            continue;
        }
        let Ok(line) = serde_json::from_slice::<TranscriptContextLine>(line) else {
            continue;
        };
        match line.kind.as_deref() {
            Some("assistant") => {
                let Some(usage) = line.message.and_then(|message| message.usage) else {
                    continue;
                };
                let Some(input_tokens) = usage.input_tokens else {
                    continue;
                };
                return Some((
                    input_tokens
                        .saturating_add(usage.cache_creation_input_tokens.unwrap_or_default())
                        .saturating_add(usage.cache_read_input_tokens.unwrap_or_default()),
                    None,
                ));
            }
            Some("PLANNER_RESPONSE" | "CHECKPOINT") => {
                let has_tokens = line.input_tokens.is_some()
                    || line.cache_read_tokens.is_some()
                    || line.cache_read_input_tokens.is_some()
                    || line.cache_write_tokens.is_some()
                    || line.cache_creation_input_tokens.is_some()
                    || line.cache_creation_tokens.is_some();
                if !has_tokens {
                    continue;
                }
                let input = line.input_tokens.unwrap_or_default();
                let cache_read = line
                    .cache_read_tokens
                    .or(line.cache_read_input_tokens)
                    .unwrap_or_default();
                let cache_write = line
                    .cache_write_tokens
                    .or(line.cache_creation_input_tokens)
                    .or(line.cache_creation_tokens)
                    .unwrap_or_default();
                let total = input.saturating_add(cache_read).saturating_add(cache_write);
                let model = line.model.filter(|model| !model.trim().is_empty());
                if model.is_some() {
                    return Some((total, model));
                }
                pending_antigravity_tokens = Some(total);
            }
            _ => {}
        }
    }
    pending_antigravity_tokens.map(|tokens| (tokens, None))
}

fn calculate_context_tokens_from_transcript(
    path: &Path,
    model_id: Option<&str>,
    offline: bool,
    shared: &SharedArgs,
) -> Option<ResolvedTranscriptContext> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let (total_input_tokens, transcript_model) = read_tail(path, TRANSCRIPT_TAIL_BYTES)
        .and_then(|tail| latest_context_usage(&tail))
        .or_else(|| latest_context_usage(&fs::read(path).ok()?))?;
    let effective_model = model_id
        .filter(|id| !id.is_empty())
        .or(transcript_model.as_deref());
    let context_window_size =
        lookup_context_limit(effective_model, offline, shared).unwrap_or(200_000);
    Some(ResolvedTranscriptContext {
        total_input_tokens,
        context_window_size,
    })
}

/// Reads the last `tail_bytes` of `path`, starting at the first newline so
/// the slice begins on a line boundary.
fn read_tail(path: &Path, tail_bytes: u64) -> Option<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > tail_bytes {
        file.seek(SeekFrom::Start(len - tail_bytes)).ok()?;
    }
    let mut bytes = Vec::new();
    Read::read_to_end(&mut file, &mut bytes).ok()?;
    if len > tail_bytes
        && let Some(newline) = memchr::memchr(b'\n', &bytes)
    {
        bytes.drain(..=newline);
    }
    Some(bytes)
}

#[derive(Debug, Deserialize, Serialize)]
struct StatuslineCache {
    date: String,
    #[serde(rename = "lastOutput")]
    last_output: String,
    #[serde(rename = "lastUpdateTime")]
    last_update_time: u64,
    #[serde(rename = "transcriptPath")]
    transcript_path: String,
    #[serde(rename = "transcriptMtime")]
    transcript_mtime: u64,
    #[serde(rename = "isUpdating", default)]
    is_updating: bool,
    pid: Option<u32>,
}

impl StatuslineCache {
    fn completed(
        hook: &StatuslineHook,
        last_output: String,
        transcript_mtime: u64,
        last_update_time: u64,
    ) -> Self {
        Self {
            date: format_cache_date(last_update_time),
            last_output,
            last_update_time,
            transcript_path: hook.transcript_path.clone(),
            transcript_mtime,
            is_updating: false,
            pid: None,
        }
    }

    fn updating(hook: &StatuslineHook, transcript_mtime: u64, previous: Option<&Self>) -> Self {
        let now = now_millis();
        Self {
            date: format_cache_date(now),
            last_output: previous
                .map(|cache| cache.last_output.clone())
                .unwrap_or_default(),
            last_update_time: previous
                .map(|cache| cache.last_update_time)
                .unwrap_or_default(),
            transcript_path: hook.transcript_path.clone(),
            transcript_mtime,
            is_updating: true,
            pid: Some(std::process::id()),
        }
    }
}

fn cached_statusline_output(
    cache: &StatuslineCache,
    current_mtime: u64,
    now: u64,
    refresh_interval: u64,
) -> Option<&str> {
    if cache.last_output.is_empty() {
        return None;
    }
    let expired =
        now.saturating_sub(cache.last_update_time) >= refresh_interval.saturating_mul(1000);
    let file_modified = cache.transcript_mtime != current_mtime;
    if expired || file_modified {
        if cache.is_updating && cache.pid.is_some_and(process_is_alive) {
            return Some(cache.last_output.as_str());
        }
        return None;
    }
    Some(cache.last_output.as_str())
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn process_is_alive(pid: u32) -> bool {
    pid == std::process::id()
}

fn statusline_cache_path(session_id: &str) -> Option<PathBuf> {
    let trimmed = session_id.trim();
    if !is_valid_session_id(trimmed) {
        return None;
    }
    Some(
        env::temp_dir()
            .join("turbotokens-semaphore")
            .join(format!("{trimmed}.lock")),
    )
}

fn read_statusline_cache(path: &Path) -> Option<StatuslineCache> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_statusline_cache(path: &Path, cache: StatuslineCache) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = fs::write(path, bytes);
    }
}

fn mark_statusline_cache_updating(
    path: &Path,
    hook: &StatuslineHook,
    transcript_mtime: u64,
    previous: Option<&StatuslineCache>,
) {
    write_statusline_cache(
        path,
        StatuslineCache::updating(hook, transcript_mtime, previous),
    );
}

fn release_statusline_cache(path: &Path) {
    if let Some(mut cache) = read_statusline_cache(path) {
        cache.is_updating = false;
        cache.pid = None;
        write_statusline_cache(path, cache);
    }
}

fn transcript_mtime_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn format_cache_date(millis: u64) -> String {
    format_rfc3339_millis(TimestampMs::from_millis(millis.min(i64::MAX as u64) as i64))
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct StatuslineHook {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    session_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    transcript_path: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    model: HookModel,
    cost: Option<HookCost>,
    context_window: Option<HookContext>,
    effort: Option<HookEffort>,
    #[serde(default)]
    agent_state: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct HookModel {
    id: Option<String>,
    display_name: Option<String>,
}

impl HookModel {
    fn display_label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .or_else(|| self.id.as_deref().filter(|id| !id.is_empty()))
            .unwrap_or("unknown")
    }
}

#[derive(Debug, Deserialize)]
struct HookEffort {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    level: String,
}

#[derive(Debug, Deserialize)]
struct HookCost {
    total_cost_usd: f64,
}

#[derive(Debug, Deserialize)]
struct HookContext {
    total_input_tokens: Option<u64>,
    context_window_size: Option<u64>,
    used_percentage: Option<f64>,
}

#[cfg(test)]
mod tests {
    use turbotokens_test_support::fs_fixture;

    use super::*;

    #[test]
    fn calculates_context_tokens_from_latest_assistant_transcript_line() {
        let fixture = fs_fixture!({
            "transcript.jsonl": [
                r#"{"type":"assistant","message":{"usage":{"input_tokens":1000,"output_tokens":999}}}"#,
                r#"not json"#,
                r#"{"type":"assistant","message":{"usage":{"input_tokens":2000,"cache_creation_input_tokens":100,"cache_read_input_tokens":50,"output_tokens":888}}}"#,
            ]
            .join("\n"),
        });

        let context = calculate_context_tokens_from_transcript(
            &fixture.path("transcript.jsonl"),
            None,
            true,
            &SharedArgs::default(),
        )
        .unwrap();

        assert_eq!(context.total_input_tokens, 2150);
        assert_eq!(context.context_window_size, 200_000);
    }

    #[test]
    fn uses_model_context_limit_for_transcript_context_tokens() {
        let fixture = fs_fixture!({
            "transcript.jsonl": r#"{"type":"assistant","message":{"usage":{"input_tokens":1000}}}"#,
        });

        let mut shared = SharedArgs::default();
        shared.pricing_overrides.insert(
            "test-model-context-limit".to_string(),
            turbotokens_cli::PricingOverride {
                max_input_tokens: Some(1_500_000),
                ..Default::default()
            },
        );

        let context = calculate_context_tokens_from_transcript(
            &fixture.path("transcript.jsonl"),
            Some("test-model-context-limit"),
            true,
            &shared,
        )
        .unwrap();

        assert_eq!(context.total_input_tokens, 1000);
        assert_eq!(context.context_window_size, 1_500_000);
    }

    #[test]
    fn colors_statusline_context_percentage_by_threshold() {
        let shared = SharedArgs {
            color: true,
            ..SharedArgs::default()
        };
        let args = StatuslineArgs::default();

        assert!(matches!(statusline_context_color(60, &args), Color::Yellow));
        assert!(format_statusline_context(120_000, 200_000, &args, &shared).contains("60%"));
    }

    #[test]
    fn builds_statusline_today_filter_from_timezone() {
        let args = StatuslineArgs {
            timezone: Some("Asia/Tokyo".to_string()),
            ..StatuslineArgs::default()
        };
        let mut shared = SharedArgs {
            offline: true,
            ..SharedArgs::default()
        };
        shared.pricing_overrides.insert(
            "statusline-model".to_string(),
            turbotokens_cli::PricingOverride {
                input_cost_per_token: Some(1e-6),
                ..Default::default()
            },
        );
        let now = TimestampMs::from_millis(1_779_380_820_000);

        let today_shared = statusline_today_shared(&args, &shared, now);

        assert_eq!(today_shared.since.as_deref(), Some("20260522"));
        assert_eq!(today_shared.until.as_deref(), Some("20260522"));
        assert_eq!(today_shared.timezone.as_deref(), Some("Asia/Tokyo"));
        assert!(
            today_shared
                .pricing_overrides
                .contains_key("statusline-model")
        );
    }

    #[test]
    fn reuses_statusline_cache_while_fresh_and_transcript_unchanged() {
        let cache = StatuslineCache {
            date: "2026-01-01T00:00:00.000Z".to_string(),
            last_output: "cached status".to_string(),
            last_update_time: 10_000,
            transcript_path: "/tmp/transcript.jsonl".to_string(),
            transcript_mtime: 123,
            is_updating: false,
            pid: None,
        };

        assert_eq!(
            cached_statusline_output(&cache, 123, 10_500, 1),
            Some("cached status")
        );
    }

    #[test]
    fn invalidates_statusline_cache_when_transcript_changes() {
        let cache = StatuslineCache {
            date: "2026-01-01T00:00:00.000Z".to_string(),
            last_output: "cached status".to_string(),
            last_update_time: 10_000,
            transcript_path: "/tmp/transcript.jsonl".to_string(),
            transcript_mtime: 123,
            is_updating: false,
            pid: None,
        };

        assert_eq!(cached_statusline_output(&cache, 456, 10_500, 1), None);
    }

    #[test]
    fn returns_stale_statusline_cache_while_live_process_is_updating() {
        let cache = StatuslineCache {
            date: "2026-01-01T00:00:00.000Z".to_string(),
            last_output: "stale status".to_string(),
            last_update_time: 10_000,
            transcript_path: "/tmp/transcript.jsonl".to_string(),
            transcript_mtime: 123,
            is_updating: true,
            pid: Some(std::process::id()),
        };

        assert_eq!(
            cached_statusline_output(&cache, 456, 20_000, 1),
            Some("stale status")
        );
    }

    #[test]
    fn resolves_model_label_from_alias_map() {
        let mut aliases = std::collections::HashMap::new();
        aliases.insert(
            "arn:aws:bedrock:ap-northeast-1:012345678910:application-inference-profile/abcde12345"
                .to_string(),
            "claude-opus-4-6".to_string(),
        );

        assert_eq!(
            resolve_model_label(
                &aliases,
                "arn:aws:bedrock:ap-northeast-1:012345678910:application-inference-profile/abcde12345"
            ),
            "claude-opus-4-6"
        );
    }

    #[test]
    fn falls_back_to_display_name_when_no_alias_matches() {
        let aliases = std::collections::HashMap::new();

        assert_eq!(resolve_model_label(&aliases, "Opus 4.1"), "Opus 4.1");
    }

    #[test]
    fn appends_effort_level_to_model_segment() {
        let effort = HookEffort {
            level: "high".to_string(),
        };

        assert_eq!(
            format_model_segment("Fable 5", Some(&effort)),
            "Fable 5 (high)"
        );
    }

    #[test]
    fn omits_effort_from_model_segment_when_absent_or_empty() {
        let empty = HookEffort {
            level: String::new(),
        };

        assert_eq!(format_model_segment("Fable 5", None), "Fable 5");
        assert_eq!(format_model_segment("Fable 5", Some(&empty)), "Fable 5");
    }

    #[test]
    fn parses_statusline_hook_with_and_without_effort() {
        let with_effort: StatuslineHook = serde_json::from_str(
            r#"{
                "session_id": "session",
                "transcript_path": "/tmp/transcript.jsonl",
                "model": {"id": "claude-fable-5", "display_name": "Fable 5"},
                "effort": {"level": "xhigh"}
            }"#,
        )
        .unwrap();
        let without_effort: StatuslineHook = serde_json::from_str(
            r#"{
                "session_id": "session",
                "transcript_path": "/tmp/transcript.jsonl",
                "model": {"id": "claude-sonnet-4-20250514", "display_name": "Sonnet 4"}
            }"#,
        )
        .unwrap();

        assert_eq!(
            with_effort.effort.map(|effort| effort.level).as_deref(),
            Some("xhigh")
        );
        assert!(without_effort.effort.is_none());
    }

    #[test]
    fn parses_and_renders_antigravity_statusline_with_used_percentage_and_no_transcript() {
        let hook: StatuslineHook = serde_json::from_str(
            r#"{
                "model": {"id": "gemini-4-neon-xhigh"},
                "context_window": {"used_percentage": 62.4, "context_window_size": 1000000},
                "agent_state": "thinking"
            }"#,
        )
        .unwrap();

        assert!(hook.session_id.is_empty());
        assert!(hook.transcript_path.is_empty());
        assert_eq!(hook.model.display_label(), "gemini-4-neon-xhigh");
        assert_eq!(hook.agent_state.as_deref(), Some("thinking"));

        let args = StatuslineArgs::default();
        let shared = SharedArgs {
            offline: true,
            no_color: true,
            ..SharedArgs::default()
        };
        let rendered_context = format_hook_context(
            hook.context_window.as_ref().unwrap(),
            hook.model.id.as_deref(),
            &args,
            &shared,
        )
        .unwrap();
        assert_eq!(rendered_context, "624,000 (62%)");

        // Percentage-only context without context_window_size renders cleanly and clamps.
        let pct_only = HookContext {
            total_input_tokens: None,
            context_window_size: None,
            used_percentage: Some(42.6),
        };
        assert_eq!(
            format_hook_context(&pct_only, None, &args, &shared).as_deref(),
            Some("43%")
        );
        let over_100 = HookContext {
            total_input_tokens: None,
            context_window_size: None,
            used_percentage: Some(180.0),
        };
        assert_eq!(
            format_hook_context(&over_100, None, &args, &shared).as_deref(),
            Some("100%")
        );
        let negative = HookContext {
            total_input_tokens: None,
            context_window_size: None,
            used_percentage: Some(-5.0),
        };
        assert_eq!(
            format_hook_context(&negative, None, &args, &shared).as_deref(),
            Some("0%")
        );
        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bad = HookContext {
                total_input_tokens: None,
                context_window_size: Some(1_000_000),
                used_percentage: Some(non_finite),
            };
            assert_eq!(format_hook_context(&bad, None, &args, &shared), None);
        }

        // Model display falls back to "unknown" when both display_name and id are missing.
        let minimal: StatuslineHook = serde_json::from_str("{}").unwrap();
        assert_eq!(minimal.model.display_label(), "unknown");
    }

    #[test]
    fn extracts_context_tokens_from_antigravity_transcript_planner_and_checkpoint_lines() {
        let fixture = fs_fixture!({
            "transcript.jsonl": [
                r#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","content":"hi"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","model":"gemini-4-neon-xhigh","input_tokens":10000,"cache_read_tokens":5000,"output_tokens":300}"#,
                r#"{"step_index":2,"source":"SYSTEM","type":"CHECKPOINT","input_tokens":2000,"cache_read_tokens":15000,"cache_write_tokens":500,"output_tokens":400}"#,
            ]
            .join("\n"),
        });

        let context = calculate_context_tokens_from_transcript(
            &fixture.path("transcript.jsonl"),
            Some("gemini-4-neon-xhigh"),
            true,
            &SharedArgs::default(),
        )
        .unwrap();

        assert_eq!(context.total_input_tokens, 17_500);
        assert_eq!(context.context_window_size, 1_048_576);

        // Also supports `cache_creation_input_tokens` on PLANNER_RESPONSE lines.
        let fixture2 = fs_fixture!({
            "transcript2.jsonl": r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-3.8-flash","input_tokens":4000,"cache_read_tokens":1000,"cache_creation_input_tokens":250,"output_tokens":100}"#,
        });
        let context2 = calculate_context_tokens_from_transcript(
            &fixture2.path("transcript2.jsonl"),
            None,
            true,
            &SharedArgs::default(),
        )
        .unwrap();
        assert_eq!(context2.total_input_tokens, 5_250);
        assert_eq!(context2.context_window_size, 1_048_576);

        // Carries earlier PLANNER_RESPONSE model across a model-less CHECKPOINT
        // and supports the `cache_creation_tokens` alias.
        let fixture3 = fs_fixture!({
            "transcript3.jsonl": [
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-xhigh","input_tokens":8000,"output_tokens":200}"#,
                r#"{"step_index":2,"type":"CHECKPOINT","input_tokens":1000,"cache_read_tokens":9000,"cache_creation_tokens":300,"output_tokens":100}"#,
            ]
            .join("\n"),
        });
        let context3 = calculate_context_tokens_from_transcript(
            &fixture3.path("transcript3.jsonl"),
            None,
            true,
            &SharedArgs::default(),
        )
        .unwrap();
        assert_eq!(context3.total_input_tokens, 10_300);
        assert_eq!(context3.context_window_size, 1_048_576);
    }

    #[test]
    fn parses_statusline_hook_with_explicit_null_fields() {
        let hook: StatuslineHook = serde_json::from_str(
            r#"{
                "session_id": null,
                "transcript_path": null,
                "model": null,
                "cost": null,
                "context_window": null,
                "effort": {"level": null},
                "agent_state": null
            }"#,
        )
        .unwrap();

        assert!(hook.session_id.is_empty());
        assert!(hook.transcript_path.is_empty());
        assert_eq!(hook.model.display_label(), "unknown");
        assert!(hook.cost.is_none());
        assert!(hook.context_window.is_none());
        assert_eq!(hook.effort.as_ref().map(|e| e.level.as_str()), Some(""));
        assert!(hook.agent_state.is_none());
    }

    #[test]
    fn rejects_empty_and_path_traversal_session_ids_in_cache_and_cost() {
        let shared = SharedArgs {
            offline: true,
            ..SharedArgs::default()
        };
        for invalid in [
            "",
            "   ",
            ".",
            "..",
            "../outside",
            "/tmp/target",
            "a/b",
            r"a\b",
            "bad\0id",
        ] {
            assert_eq!(
                statusline_cache_path(invalid),
                None,
                "expected statusline_cache_path({invalid:?}) == None"
            );
            assert!(
                calculate_session_cost(invalid, &shared).is_err(),
                "expected calculate_session_cost({invalid:?}) to fail"
            );
        }
        assert!(statusline_cache_path("agy-session-123").is_some());
    }

    #[test]
    fn renders_antigravity_and_gemini_today_cost_from_matching_agent_entries() {
        use std::ffi::OsString;
        use turbotokens_test_support::EnvVarsGuard;

        let now = utc_now();
        let now_rfc3339 = format_rfc3339_millis(now);
        let fixture = fs_fixture!({
            "claude/projects/placeholder.txt": "",
            "antigravity/brain/agy-today-1/.system_generated/logs/transcript.jsonl": format!(
                r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"{now_rfc3339}","model":"gemini-4-neon","input_tokens":1000000,"cache_read_tokens":0,"output_tokens":0}}"#
            ),
            "antigravity/brain/agy-today-2/.system_generated/logs/transcript.jsonl": format!(
                r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"{now_rfc3339}","model":"gemini-4-neon","input_tokens":1000000,"cache_read_tokens":0,"output_tokens":0}}"#
            ),
            "gemini/project/chats/session-gem-today.json": format!(
                r#"{{"sessionId":"gem-today-1","startTime":"{now_rfc3339}","messages":[{{"id":"m1","type":"gemini","timestamp":"{now_rfc3339}","model":"gemini-4-neon","tokens":{{"input":1000000,"output":0,"cached":0,"total":1000000}}}}]}}"#
            ),
        });
        let _guard = EnvVarsGuard::set_many([
            (
                "CLAUDE_CONFIG_DIR",
                Some(OsString::from(fixture.path("claude"))),
            ),
            (
                "ANTIGRAVITY_DATA_DIR",
                Some(OsString::from(fixture.path("antigravity"))),
            ),
            (
                "GEMINI_DATA_DIR",
                Some(OsString::from(fixture.path("gemini"))),
            ),
        ]);
        let args = StatuslineArgs {
            timezone: Some("UTC".to_string()),
            ..StatuslineArgs::default()
        };
        let shared = SharedArgs {
            offline: true,
            no_color: true,
            timezone: Some("UTC".to_string()),
            ..SharedArgs::default()
        };

        let agy_hook: StatuslineHook = serde_json::from_str(
            r#"{
                "session_id": "agy-today-1",
                "model": {"id": "gemini-4-neon"},
                "context_window": {"used_percentage": 25.0},
                "agent_state": "idle"
            }"#,
        )
        .unwrap();
        let agy_line = render_statusline(&agy_hook, &args, &shared).unwrap();
        // Both Antigravity sessions contribute to today's total (today_cost == 2 * session_cost),
        // never $0.00 today from an empty Claude directory.
        assert!(
            !agy_line.contains("$0.00 today"),
            "Antigravity today_cost must not be $0.00: {agy_line}"
        );
        assert!(
            !agy_line.contains("No active block"),
            "Antigravity statusline should compute an active block from Antigravity entries: {agy_line}"
        );
        let agy_session_cost = calculate_session_cost("agy-today-1", &shared).unwrap();
        let expected_agy_today = format_currency(agy_session_cost * 2.0);
        assert!(
            agy_line.contains(&format!("{expected_agy_today} today")),
            "expected {expected_agy_today} today in {agy_line}"
        );

        let gem_hook: StatuslineHook = serde_json::from_str(
            r#"{
                "session_id": "gem-today-1",
                "model": {"id": "gemini-4-neon"}
            }"#,
        )
        .unwrap();
        let gem_line = render_statusline(&gem_hook, &args, &shared).unwrap();
        let gem_session_cost = calculate_session_cost("gem-today-1", &shared).unwrap();
        let expected_gem_today = format_currency(gem_session_cost);
        assert!(
            gem_line.contains(&format!("{expected_gem_today} today")),
            "expected {expected_gem_today} today in {gem_line}"
        );
    }

    #[test]
    fn falls_back_to_antigravity_and_gemini_session_cost_when_claude_has_no_match() {
        use std::ffi::OsString;
        use turbotokens_test_support::EnvVarsGuard;

        let fixture = fs_fixture!({
            "claude/projects/placeholder.txt": "",
            "antigravity/brain/agy-sess-1/.system_generated/logs/transcript.jsonl":
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-08T02:00:00Z","model":"gemini-3.8-flash","input_tokens":1000000,"cache_read_tokens":0,"output_tokens":0}"#,
            "gemini/project/chats/session-gem-1.json":
                r#"{"sessionId":"gem-sess-1","startTime":"2026-12-08T02:00:00.000Z","messages":[{"id":"m1","type":"gemini","timestamp":"2026-12-08T02:00:01.000Z","model":"gemini-3.8-flash","tokens":{"input":1000000,"output":0,"cached":0,"total":1000000}}]}"#,
        });
        let _guard = EnvVarsGuard::set_many([
            (
                "CLAUDE_CONFIG_DIR",
                Some(OsString::from(fixture.path("claude"))),
            ),
            (
                "ANTIGRAVITY_DATA_DIR",
                Some(OsString::from(fixture.path("antigravity"))),
            ),
            (
                "GEMINI_DATA_DIR",
                Some(OsString::from(fixture.path("gemini"))),
            ),
        ]);
        let shared = SharedArgs {
            offline: true,
            ..SharedArgs::default()
        };

        let agy_cost = calculate_session_cost("agy-sess-1", &shared).unwrap();
        assert!((agy_cost - 0.75).abs() < 1e-9, "agy_cost={agy_cost}");

        let gem_cost = calculate_session_cost("gem-sess-1", &shared).unwrap();
        assert!((gem_cost - 0.75).abs() < 1e-9, "gem_cost={gem_cost}");

        assert!(calculate_session_cost("", &shared).is_err());
    }
}
