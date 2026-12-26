//! `turbotokens limits` — plan-limit / quota tracking for subscription agents.
//!
//! Reads OAuth credentials from the agents' own credential files and queries the
//! same usage endpoints their UIs use. Credentials are never printed, logged, or
//! written anywhere; they only leave the process inside the `Authorization`
//! header of the matching provider request.

use std::{
    borrow::Cow,
    env,
    ffi::OsStr,
    fs,
    io::{ErrorKind, Read},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Color, Context as _, MILLIS_PER_MINUTE, Result, TimestampMs,
    cli::{LimitsArgs, LimitsScope, SharedArgs},
    cli_error, color, format_minute, format_remaining_time, format_rfc3339_millis, home,
    parse_ts_timestamp, print_json_or_jq, utc_now, wants_json,
};

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const GEMINI_QUOTA_URL: &str = "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota";
const ANTIGRAVITY_USAGE_TIMEOUT: Duration = Duration::from_secs(20);
const ANTIGRAVITY_USAGE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const ANTIGRAVITY_MAX_STDOUT_BYTES: u64 = 1024 * 1024;
const ANTIGRAVITY_MAX_STDERR_BYTES: u64 = 16 * 1024;
const ANTIGRAVITY_MAX_ERROR_DETAIL_CHARS: usize = 200;
const MILLIS_PER_HOUR: i64 = 3_600_000;
const MILLIS_PER_DAY: i64 = 86_400_000;

/// One plan-limit window (e.g. the 5-hour or weekly window) for an agent.
#[derive(Debug, Default)]
struct WindowLimit {
    /// The window's name in the provider's API response.
    name: Cow<'static, str>,
    label: String,
    utilization_percent: f64,
    resets_at: Option<TimestampMs>,
    window_local_tokens: Option<u64>,
    window_local_cost_usd: Option<f64>,
    estimated_remaining_tokens: Option<u64>,
    estimated_remaining_cost_usd: Option<f64>,
}

#[derive(Debug)]
struct AgentLimits {
    agent: &'static str,
    title: &'static str,
    plan: Option<String>,
    windows: Vec<WindowLimit>,
}

enum AgentOutcome {
    Available(AgentLimits),
    Unavailable {
        agent: &'static str,
        title: &'static str,
        reason: String,
    },
}

impl AgentOutcome {
    fn unavailable(agent: &'static str, title: &'static str, reason: impl Into<String>) -> Self {
        Self::Unavailable {
            agent,
            title,
            reason: reason.into(),
        }
    }

    fn agent(&self) -> &'static str {
        match self {
            Self::Available(limits) => limits.agent,
            Self::Unavailable { agent, .. } => agent,
        }
    }
}

pub(super) fn run(args: &LimitsArgs) -> Result<()> {
    let now = utc_now();
    let mut outcomes = Vec::new();
    if matches!(args.scope, LimitsScope::All | LimitsScope::Claude) {
        outcomes.push(claude_limits());
    }
    if matches!(args.scope, LimitsScope::All | LimitsScope::Codex) {
        outcomes.push(codex_limits());
    }
    if matches!(args.scope, LimitsScope::All | LimitsScope::Gemini) {
        let outcome = gemini_limits();
        if args.scope == LimitsScope::Gemini || matches!(outcome, AgentOutcome::Available(_)) {
            outcomes.push(outcome);
        }
    }
    if matches!(args.scope, LimitsScope::All | LimitsScope::Antigravity) {
        let outcome = antigravity_limits(args);
        if args.scope == LimitsScope::Antigravity || matches!(outcome, AgentOutcome::Available(_)) {
            outcomes.push(outcome);
        }
    }

    if wants_json(&args.shared) {
        print_json_or_jq(
            report_json(&outcomes, now),
            args.shared.jq.as_deref(),
            false,
        )?;
    } else {
        print_text_report(&outcomes, &args.shared, now);
    }

    if outcomes
        .iter()
        .all(|outcome| matches!(outcome, AgentOutcome::Unavailable { .. }))
    {
        let agents = outcomes
            .iter()
            .map(|outcome| outcome.agent())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(cli_error(format!(
            "plan limits are not available for any of: {agents} (see above)"
        )));
    }
    Ok(())
}

// --- Claude Code -----------------------------------------------------------

#[derive(Deserialize)]
struct ClaudeCredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<ClaudeOauthCredentials>,
}

#[derive(Deserialize)]
struct ClaudeOauthCredentials {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
}

/// `GET https://api.anthropic.com/api/oauth/usage` response: per-window
/// utilization percentage (0-100) and an RFC 3339 reset timestamp.
#[derive(Deserialize)]
struct ClaudeUsageResponse {
    five_hour: Option<ClaudeUsageWindow>,
    seven_day: Option<ClaudeUsageWindow>,
    seven_day_opus: Option<ClaudeUsageWindow>,
}

#[derive(Deserialize)]
struct ClaudeUsageWindow {
    utilization: Option<f64>,
    resets_at: Option<String>,
}

fn claude_limits() -> AgentOutcome {
    let Some(token) = claude_access_token() else {
        return AgentOutcome::unavailable(
            "claude",
            "Claude Code",
            "no OAuth credentials found (set CLAUDE_CODE_OAUTH_TOKEN or sign in with Claude Code so .credentials.json exists)",
        );
    };
    let user_agent = format!("turbotokens/{}", env!("TURBOTOKENS_VERSION"));
    let authorization = format!("Bearer {token}");
    let body = match crate::http::fetch_json_with_headers(
        CLAUDE_USAGE_URL,
        &[
            ("Authorization", authorization.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("User-Agent", user_agent.as_str()),
            ("Accept", "application/json"),
        ],
    ) {
        Ok(body) => body,
        Err(error) => {
            return AgentOutcome::unavailable(
                "claude",
                "Claude Code",
                fetch_error_reason(CLAUDE_USAGE_URL, &error, "claude"),
            );
        }
    };
    match parse_claude_usage(&body) {
        Ok(limits) => AgentOutcome::Available(limits),
        Err(error) => AgentOutcome::unavailable("claude", "Claude Code", error.to_string()),
    }
}

fn parse_claude_usage(body: &str) -> Result<AgentLimits> {
    let response: ClaudeUsageResponse = serde_json::from_str(body)
        .context("Unexpected response shape from the Claude usage endpoint")?;
    let mut windows = Vec::new();
    for (name, label, window) in [
        ("five_hour", "5-hour window", response.five_hour),
        ("seven_day", "Weekly window", response.seven_day),
        (
            "seven_day_opus",
            "Weekly Opus window",
            response.seven_day_opus,
        ),
    ] {
        let Some(window) = window else {
            continue;
        };
        let Some(utilization) = window.utilization else {
            continue;
        };
        windows.push(WindowLimit {
            name: Cow::Borrowed(name),
            label: label.to_string(),
            utilization_percent: utilization,
            resets_at: window.resets_at.as_deref().and_then(parse_ts_timestamp),
            ..WindowLimit::default()
        });
    }
    if windows.is_empty() {
        return Err(cli_error(
            "the Claude usage endpoint response contained no known windows (five_hour / seven_day); the API shape may have changed",
        ));
    }
    Ok(AgentLimits {
        agent: "claude",
        title: "Claude Code",
        plan: None,
        windows,
    })
}

pub(super) fn claude_access_token() -> Option<String> {
    if let Ok(token) = env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    claude_config_dirs().into_iter().find_map(|dir| {
        let content = fs::read_to_string(dir.join(".credentials.json")).ok()?;
        let file: ClaudeCredentialsFile = serde_json::from_str(&content).ok()?;
        let token = file.claude_ai_oauth?.access_token?;
        (!token.is_empty()).then_some(token)
    })
}

fn claude_config_dirs() -> Vec<PathBuf> {
    if let Ok(paths) = env::var("CLAUDE_CONFIG_DIR") {
        return paths
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    home::home_dir()
        .map(|home| vec![home.join(".config").join("claude"), home.join(".claude")])
        .unwrap_or_default()
}

// --- Codex -----------------------------------------------------------------

pub(super) struct CodexAuth {
    pub(super) access_token: String,
    pub(super) account_id: Option<String>,
}

#[derive(Deserialize)]
struct CodexAuthFile {
    tokens: Option<CodexAuthTokens>,
}

#[derive(Deserialize)]
struct CodexAuthTokens {
    access_token: Option<String>,
    account_id: Option<String>,
}

/// `GET https://chatgpt.com/backend-api/wham/usage` response. The primary
/// window is the 5-hour session limit, the secondary window the weekly one.
#[derive(Deserialize)]
struct CodexUsageResponse {
    plan_type: Option<String>,
    rate_limit: Option<CodexRateLimit>,
}

#[derive(Deserialize)]
struct CodexRateLimit {
    primary_window: Option<CodexRateLimitWindow>,
    secondary_window: Option<CodexRateLimitWindow>,
}

#[derive(Deserialize)]
struct CodexRateLimitWindow {
    used_percent: Option<f64>,
    limit_window_seconds: Option<i64>,
    reset_after_seconds: Option<i64>,
    /// Unix epoch seconds.
    reset_at: Option<i64>,
}

fn codex_limits() -> AgentOutcome {
    let Some(auth) = codex_auth() else {
        return AgentOutcome::unavailable(
            "codex",
            "Codex",
            "no ChatGPT OAuth credentials found (sign in with Codex CLI so ~/.codex/auth.json contains tokens.access_token)",
        );
    };
    let user_agent = format!("turbotokens/{}", env!("TURBOTOKENS_VERSION"));
    let authorization = format!("Bearer {}", auth.access_token);
    let account_id = auth.account_id.unwrap_or_default();
    let mut headers: Vec<(&str, &str)> = vec![
        ("Authorization", authorization.as_str()),
        ("User-Agent", user_agent.as_str()),
        ("Accept", "application/json"),
    ];
    if !account_id.is_empty() {
        headers.push(("ChatGPT-Account-Id", account_id.as_str()));
    }
    let body = match crate::http::fetch_json_with_headers(CODEX_USAGE_URL, &headers) {
        Ok(body) => body,
        Err(error) => {
            return AgentOutcome::unavailable(
                "codex",
                "Codex",
                fetch_error_reason(CODEX_USAGE_URL, &error, "codex"),
            );
        }
    };
    match parse_codex_usage(&body, utc_now()) {
        Ok(limits) => AgentOutcome::Available(limits),
        Err(error) => AgentOutcome::unavailable("codex", "Codex", error.to_string()),
    }
}

fn parse_codex_usage(body: &str, now: TimestampMs) -> Result<AgentLimits> {
    let response: CodexUsageResponse = serde_json::from_str(body)
        .context("Unexpected response shape from the Codex usage endpoint")?;
    let mut windows = Vec::new();
    if let Some(rate_limit) = response.rate_limit {
        for (name, fallback_label, window) in [
            ("primary_window", "5-hour window", rate_limit.primary_window),
            (
                "secondary_window",
                "Weekly window",
                rate_limit.secondary_window,
            ),
        ] {
            if let Some(window) =
                window.and_then(|window| codex_window(name, fallback_label, window, now))
            {
                windows.push(window);
            }
        }
    }
    if windows.is_empty() {
        return Err(cli_error(
            "the Codex usage endpoint response contained no rate_limit windows; the API shape may have changed",
        ));
    }
    Ok(AgentLimits {
        agent: "codex",
        title: "Codex",
        plan: response.plan_type,
        windows,
    })
}

fn codex_window(
    name: &'static str,
    fallback_label: &str,
    window: CodexRateLimitWindow,
    now: TimestampMs,
) -> Option<WindowLimit> {
    let utilization = window.used_percent?;
    let label = match window.limit_window_seconds {
        Some(18_000) => "5-hour window".to_string(),
        Some(604_800) => "Weekly window".to_string(),
        Some(seconds) if seconds > 0 => format!("{}-hour window", seconds / 3_600),
        _ => fallback_label.to_string(),
    };
    let resets_at = window
        .reset_at
        .and_then(TimestampMs::from_unix_seconds)
        .or_else(|| {
            window
                .reset_after_seconds
                .and_then(|seconds| now.checked_add_millis(seconds.saturating_mul(1_000)))
        });
    Some(WindowLimit {
        name: Cow::Borrowed(name),
        label,
        utilization_percent: utilization,
        resets_at,
        ..WindowLimit::default()
    })
}

pub(super) fn codex_auth() -> Option<CodexAuth> {
    codex_homes().into_iter().find_map(|home| {
        let content = fs::read_to_string(home.join("auth.json")).ok()?;
        let file: CodexAuthFile = serde_json::from_str(&content).ok()?;
        let tokens = file.tokens?;
        let access_token = tokens.access_token.filter(|token| !token.is_empty())?;
        Some(CodexAuth {
            access_token,
            account_id: tokens.account_id,
        })
    })
}

fn codex_homes() -> Vec<PathBuf> {
    if let Ok(env_paths) = env::var("CODEX_HOME") {
        return env_paths
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    home::home_dir()
        .map(|home| vec![home.join(".codex")])
        .unwrap_or_default()
}

// --- Gemini CLI ------------------------------------------------------------

enum GeminiCredentialState {
    Token(String),
    Expired,
    Missing,
}

#[derive(Deserialize)]
struct GeminiOAuthCredsFile {
    access_token: Option<String>,
    expiry_date: Option<Value>,
}

fn parse_expiry_millis(value: &Value) -> Option<i64> {
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    #[allow(clippy::cast_possible_truncation)]
    value
        .as_f64()
        .filter(|ms| ms.is_finite() && *ms >= i64::MIN as f64 && *ms <= i64::MAX as f64)
        .map(|ms| ms.round() as i64)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiQuotaResponse {
    buckets: Option<Vec<GeminiQuotaBucket>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiQuotaBucket {
    model_id: Option<String>,
    token_type: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

fn gemini_limits() -> AgentOutcome {
    let token = match gemini_access_token(utc_now()) {
        GeminiCredentialState::Token(token) => token,
        GeminiCredentialState::Expired => {
            return AgentOutcome::unavailable(
                "gemini",
                "Gemini CLI",
                "Gemini OAuth access token expired (run `gemini` once to refresh ~/.gemini/oauth_creds.json)",
            );
        }
        GeminiCredentialState::Missing => {
            return AgentOutcome::unavailable(
                "gemini",
                "Gemini CLI",
                "no Gemini OAuth credentials found (set GEMINI_OAUTH_ACCESS_TOKEN or sign in with Gemini CLI so ~/.gemini/oauth_creds.json exists)",
            );
        }
    };
    let user_agent = format!("turbotokens/{}", env!("TURBOTOKENS_VERSION"));
    let authorization = format!("Bearer {token}");
    let headers: [(&str, &str); 4] = [
        ("Authorization", authorization.as_str()),
        ("Content-Type", "application/json"),
        ("Accept", "application/json"),
        ("User-Agent", user_agent.as_str()),
    ];
    let body = match crate::http::post_json_with_headers(GEMINI_QUOTA_URL, &headers, "{}") {
        Ok(body) => body,
        Err(error) => {
            return AgentOutcome::unavailable(
                "gemini",
                "Gemini CLI",
                fetch_error_reason(GEMINI_QUOTA_URL, &error, "gemini"),
            );
        }
    };
    match parse_gemini_quota(&body) {
        Ok(limits) => AgentOutcome::Available(limits),
        Err(error) => AgentOutcome::unavailable("gemini", "Gemini CLI", error.to_string()),
    }
}

fn gemini_oauth_cred_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(cli_home) = env::var("GEMINI_CLI_HOME") {
        let trimmed = cli_home.trim();
        if !trimmed.is_empty() {
            let cli_home = PathBuf::from(trimmed);
            paths.push(cli_home.join(".gemini").join("oauth_creds.json"));
            paths.push(cli_home.join("oauth_creds.json"));
        }
    }
    if let Some(home) = home::home_dir() {
        paths.push(home.join(".gemini").join("oauth_creds.json"));
    }
    paths
}

fn gemini_access_token(now: TimestampMs) -> GeminiCredentialState {
    if let Ok(token) = env::var("GEMINI_OAUTH_ACCESS_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            return GeminiCredentialState::Token(token.to_string());
        }
    }
    let mut saw_expired = false;
    for path in gemini_oauth_cred_paths() {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(creds) = serde_json::from_str::<GeminiOAuthCredsFile>(&content) else {
            continue;
        };
        let Some(token) = creds.access_token.as_deref().map(str::trim) else {
            continue;
        };
        if token.is_empty() {
            continue;
        }
        if let Some(expiry_ms) = creds.expiry_date.as_ref().and_then(parse_expiry_millis)
            && expiry_ms <= now.as_millis()
        {
            saw_expired = true;
            continue;
        }
        return GeminiCredentialState::Token(token.to_string());
    }
    if saw_expired {
        GeminiCredentialState::Expired
    } else {
        GeminiCredentialState::Missing
    }
}

fn parse_gemini_quota(body: &str) -> Result<AgentLimits> {
    let response: GeminiQuotaResponse = serde_json::from_str(body)
        .context("Unexpected response shape from the Gemini CLI quota endpoint")?;
    let mut windows = Vec::new();
    for (index, bucket) in response.buckets.unwrap_or_default().into_iter().enumerate() {
        let Some(remaining) = bucket
            .remaining_fraction
            .filter(|fraction| fraction.is_finite())
        else {
            continue;
        };
        let utilization_percent = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
        let resets_at = bucket
            .reset_time
            .as_deref()
            .and_then(parse_antigravity_reset_time)
            .filter(|timestamp| timestamp.as_millis() > 0);
        let model_id = bucket
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("gemini")
            .to_string();
        let token_type = bucket
            .token_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("REQUESTS"));
        let label = match token_type {
            Some(kind) => format!("{model_id} ({})", kind.to_ascii_lowercase()),
            None => model_id.clone(),
        };
        let name = if windows.iter().any(|w: &WindowLimit| w.name == model_id) {
            format!("{model_id}-{index}")
        } else {
            model_id
        };
        windows.push(WindowLimit {
            name: Cow::Owned(name),
            label,
            utilization_percent,
            resets_at,
            ..WindowLimit::default()
        });
    }
    if windows.is_empty() {
        return Err(cli_error(
            "the Cloud Code quota endpoint response contained no quota buckets; the API shape may have changed",
        ));
    }
    Ok(AgentLimits {
        agent: "gemini",
        title: "Gemini CLI",
        plan: None,
        windows,
    })
}

// --- Antigravity -----------------------------------------------------------

#[derive(Deserialize)]
struct AntigravityUsageOutput {
    status: Option<String>,
    command: Option<AntigravityUsageCommand>,
}

#[derive(Deserialize)]
struct AntigravityUsageCommand {
    data: Option<AntigravityUsageData>,
}

#[derive(Deserialize)]
struct AntigravityUsageData {
    groups: Option<Vec<AntigravityUsageGroup>>,
}

#[derive(Deserialize)]
struct AntigravityUsageGroup {
    name: Option<String>,
    buckets: Option<Vec<AntigravityUsageBucket>>,
}

#[derive(Deserialize)]
struct AntigravityUsageBucket {
    id: Option<String>,
    name: Option<String>,
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

fn antigravity_limits(args: &LimitsArgs) -> AgentOutcome {
    let body = match fetch_antigravity_usage() {
        Ok(body) => body,
        Err(reason) => return AgentOutcome::unavailable("antigravity", "Antigravity", reason),
    };
    match parse_antigravity_usage(&body) {
        Ok(mut limits) => {
            enrich_antigravity_window_usage(&mut limits, &args.shared, utc_now());
            AgentOutcome::Available(limits)
        }
        Err(error) => AgentOutcome::unavailable("antigravity", "Antigravity", error.to_string()),
    }
}

fn enrich_antigravity_window_usage(
    limits: &mut AgentLimits,
    shared: &SharedArgs,
    now: TimestampMs,
) {
    let needs_correlation = limits.windows.iter().any(|window| {
        window
            .resets_at
            .is_some_and(|reset| reset.as_millis() > now.as_millis())
    });
    if !needs_correlation {
        return;
    }
    let pricing = crate::pricing::PricingMap::load_with_overrides(
        true,
        false,
        shared.pricing_overrides.iter(),
    );
    let loader_shared = SharedArgs {
        json: true,
        offline: true,
        pricing_overrides: shared.pricing_overrides.clone(),
        ..SharedArgs::default()
    };
    if let Ok(entries) = crate::adapter::antigravity::load_entries(&loader_shared, &pricing) {
        correlate_antigravity_window_usage(&mut limits.windows, now, &entries);
    }
}

fn antigravity_window_duration_ms(window: &WindowLimit) -> Option<i64> {
    let lower_name = window.name.to_ascii_lowercase();
    let lower_label = window.label.to_ascii_lowercase();
    if lower_name.contains("weekly") || lower_label.contains("weekly") {
        Some(7 * MILLIS_PER_DAY)
    } else if lower_name.contains("5h")
        || lower_label.contains("5-hour")
        || lower_label.contains("5h")
    {
        Some(5 * MILLIS_PER_HOUR)
    } else {
        None
    }
}

fn antigravity_bucket_matches_model(window: &WindowLimit, model: Option<&str>) -> bool {
    let lower_name = window.name.to_ascii_lowercase();
    let lower_label = window.label.to_ascii_lowercase();
    let normalized = model
        .map(|raw| raw.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let tail = normalized.rsplit('/').next().unwrap_or(&normalized);
    if lower_name.starts_with("3p-")
        || lower_label.contains("claude")
        || lower_label.contains("gpt")
    {
        normalized.contains("claude")
            || normalized.contains("gpt")
            || tail.starts_with("o1")
            || tail.starts_with("o3")
            || tail.starts_with("o4")
            || normalized.contains("openai")
            || normalized.contains("anthropic")
    } else if lower_name.starts_with("gemini-") || lower_label.contains("gemini") {
        normalized.is_empty()
            || normalized.contains("gemini")
            || normalized.contains("gemma")
            || normalized.contains("orchestrator")
            || normalized.contains("learnlm")
            || normalized.contains("google")
    } else {
        true
    }
}

fn correlate_antigravity_window_usage(
    windows: &mut [WindowLimit],
    now: TimestampMs,
    entries: &[crate::LoadedEntry],
) {
    let now_ms = now.as_millis();
    for window in windows {
        let Some(reset_ts) = window.resets_at else {
            continue;
        };
        let reset_ms = reset_ts.as_millis();
        let Some(duration_ms) = antigravity_window_duration_ms(window) else {
            continue;
        };
        if reset_ms <= now_ms {
            continue;
        }
        let start_ms = reset_ms.saturating_sub(duration_ms);
        let mut tokens: u64 = 0;
        let mut cost: f64 = 0.0;
        for entry in entries {
            let ts = entry.timestamp.as_millis();
            if ts < start_ms || ts > now_ms {
                continue;
            }
            let model = entry
                .model
                .as_deref()
                .or(entry.data.message.model.as_deref());
            if !antigravity_bucket_matches_model(window, model) {
                continue;
            }
            let entry_tokens = crate::total_usage_tokens(entry.data.message.usage)
                .saturating_add(entry.extra_total_tokens);
            tokens = tokens.saturating_add(entry_tokens);
            if entry.cost.is_finite() && entry.cost >= 0.0 {
                cost += entry.cost;
            }
        }
        if tokens == 0 {
            continue;
        }
        window.window_local_tokens = Some(tokens);
        window.window_local_cost_usd = Some((cost * 100.0).round() / 100.0);
        if window.utilization_percent >= 100.0 {
            window.estimated_remaining_tokens = Some(0);
            window.estimated_remaining_cost_usd = Some(0.0);
        } else if window.utilization_percent >= 1.0 {
            let ratio = (100.0 - window.utilization_percent) / window.utilization_percent;
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let est_tokens = ((tokens as f64) * ratio).round().max(0.0) as u64;
            let est_cost = ((cost * ratio) * 100.0).round().max(0.0) / 100.0;
            window.estimated_remaining_tokens = Some(est_tokens);
            window.estimated_remaining_cost_usd = Some(est_cost);
        }
    }
}

fn fetch_antigravity_usage() -> std::result::Result<String, String> {
    match run_agy_usage(OsStr::new("agy"), ANTIGRAVITY_USAGE_TIMEOUT) {
        Ok(stdout) => Ok(stdout),
        Err(AgyExecError::NotFound) => {
            if let Some(fallback) = home::home_dir()
                .map(|home| home.join(".local").join("bin").join("agy"))
                .filter(|path| path.is_file())
            {
                run_agy_usage(fallback.as_os_str(), ANTIGRAVITY_USAGE_TIMEOUT)
                    .map_err(AgyExecError::into_reason)
            } else {
                Err(AgyExecError::NotFound.into_reason())
            }
        }
        Err(error) => Err(error.into_reason()),
    }
}

enum AgyExecError {
    NotFound,
    Message(String),
}

impl AgyExecError {
    fn into_reason(self) -> String {
        match self {
            Self::NotFound => {
                "agy CLI not found (install Antigravity CLI so `agy usage --json` is available)"
                    .to_string()
            }
            Self::Message(message) => message,
        }
    }
}

fn run_agy_usage(program: &OsStr, timeout: Duration) -> std::result::Result<String, AgyExecError> {
    let mut command = Command::new(program);
    command
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            AgyExecError::NotFound
        } else {
            AgyExecError::Message(format!("failed to run `agy usage --json`: {error}"))
        }
    })?;

    let stdout_handle = child.stdout.take().map(|pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe
                .take(ANTIGRAVITY_MAX_STDOUT_BYTES)
                .read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe
                .take(ANTIGRAVITY_MAX_STDERR_BYTES)
                .read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child_process_group(&mut child);
                    // Drop reader threads without joining so a grandchild holding an
                    // inherited pipe FD can never defeat the timeout.
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(AgyExecError::Message(format!(
                        "timed out after {}s waiting for `agy usage --json`",
                        timeout.as_secs()
                    )));
                }
                thread::sleep(ANTIGRAVITY_USAGE_POLL_INTERVAL);
            }
            Err(error) => {
                kill_child_process_group(&mut child);
                drop(stdout_handle);
                drop(stderr_handle);
                return Err(AgyExecError::Message(format!(
                    "failed waiting for `agy usage --json`: {error}"
                )));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let detail =
            sanitize_agy_stderr(&stderr).unwrap_or_else(|| format!("exited with {status}"));
        return Err(AgyExecError::Message(format!(
            "`agy usage --json` failed: {detail}"
        )));
    }

    String::from_utf8(stdout).map_err(|error| {
        AgyExecError::Message(format!(
            "`agy usage --json` emitted non-UTF-8 output: {error}"
        ))
    })
}

fn kill_child_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-KILL", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn sanitize_agy_stderr(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let safe_line = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            ![
                "authorization",
                "bearer ",
                "oauth",
                "token",
                "cookie",
                "secret",
                "api_key",
                "apikey",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
        })?;
    let cleaned: String = safe_line
        .chars()
        .filter(|ch| !ch.is_control() || *ch == ' ')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() <= ANTIGRAVITY_MAX_ERROR_DETAIL_CHARS {
        Some(cleaned)
    } else {
        let truncated: String = cleaned
            .chars()
            .take(ANTIGRAVITY_MAX_ERROR_DETAIL_CHARS)
            .collect();
        Some(format!("{truncated}..."))
    }
}

fn parse_antigravity_reset_time(raw: &str) -> Option<TimestampMs> {
    let trimmed = raw.trim();
    if let Some(ts) = parse_ts_timestamp(trimmed) {
        return Some(ts);
    }
    // Normalize RFC 3339 fractional seconds with >3 digits (e.g. microseconds/nanoseconds)
    // to 3-digit millisecond precision so `parse_ts_timestamp` accepts them.
    let dot = trimmed.find('.')?;
    let rest = &trimmed[dot + 1..];
    let frac_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if frac_len == 0 {
        return None;
    }
    let suffix = &rest[frac_len..];
    let millis = if frac_len >= 3 {
        &rest[..3]
    } else {
        return None;
    };
    let normalized = format!("{}.{millis}{suffix}", &trimmed[..dot]);
    parse_ts_timestamp(&normalized)
}

fn parse_antigravity_usage(body: &str) -> Result<AgentLimits> {
    let response: AntigravityUsageOutput =
        serde_json::from_str(body).context("Unexpected response shape from `agy usage --json`")?;
    if let Some(status) = response.status.as_deref()
        && !status.eq_ignore_ascii_case("SUCCESS")
    {
        return Err(cli_error(format!(
            "`agy usage --json` returned status '{status}'"
        )));
    }
    let groups = response
        .command
        .and_then(|command| command.data)
        .and_then(|data| data.groups)
        .unwrap_or_default();
    let mut windows = Vec::new();
    for group in groups {
        let group_name = group.name.as_deref();
        for bucket in group.buckets.unwrap_or_default() {
            let Some(remaining) = bucket
                .remaining_fraction
                .filter(|fraction| fraction.is_finite())
            else {
                continue;
            };
            let utilization_percent = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
            let resets_at = bucket
                .reset_time
                .as_deref()
                .and_then(parse_antigravity_reset_time)
                .filter(|timestamp| timestamp.as_millis() > 0);
            let label = antigravity_bucket_label(group_name, &bucket);
            let name = bucket
                .id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    bucket
                        .window
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    bucket
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                })
                .unwrap_or("window")
                .to_string();
            windows.push(WindowLimit {
                name: Cow::Owned(name),
                label,
                utilization_percent,
                resets_at,
                ..WindowLimit::default()
            });
        }
    }
    if windows.is_empty() {
        return Err(cli_error(
            "the `agy usage --json` output contained no quota buckets; the output shape may have changed",
        ));
    }
    Ok(AgentLimits {
        agent: "antigravity",
        title: "Antigravity",
        plan: None,
        windows,
    })
}

fn antigravity_bucket_label(group_name: Option<&str>, bucket: &AntigravityUsageBucket) -> String {
    let bucket_label = match bucket.window.as_deref().map(str::trim) {
        Some("5h") => "5-hour".to_string(),
        Some("weekly") => "weekly".to_string(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => bucket
            .name
            .as_deref()
            .map(str::trim)
            .map(|name| name.strip_suffix(" Limit Remaining").unwrap_or(name))
            .filter(|name| !name.is_empty())
            .or_else(|| {
                bucket
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
            })
            .unwrap_or("window")
            .to_string(),
    };
    match group_name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(group) => format!("{group} ({bucket_label})"),
        None => bucket_label,
    }
}

/// Turns a transport/HTTP failure into an actionable reason. 401/403 mean the
/// stored OAuth token is stale, so point at the agent's own re-login.
fn fetch_error_reason(url: &str, error: &std::io::Error, agent: &str) -> String {
    let message = error.to_string();
    if message.contains("HTTP 401") || message.contains("HTTP 403") {
        format!(
            "{url} rejected the stored OAuth token ({message}); re-authenticate with `{agent}` to refresh it"
        )
    } else {
        format!("failed to fetch {url}: {message}")
    }
}

// --- Rendering ---------------------------------------------------------------

const BAR_WIDTH: usize = 20;

fn utilization_color(percent: f64) -> Color {
    if percent < 50.0 {
        Color::Green
    } else if percent < 80.0 {
        Color::Yellow
    } else {
        Color::Red
    }
}

fn utilization_bar(percent: f64) -> String {
    let clamped = percent.clamp(0.0, 100.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let filled = ((clamped / 100.0) * BAR_WIDTH as f64).round() as usize;
    format!(
        "[{}{}]",
        "█".repeat(filled),
        "░".repeat(BAR_WIDTH - filled.min(BAR_WIDTH))
    )
}

fn print_text_report(outcomes: &[AgentOutcome], shared: &SharedArgs, now: TimestampMs) {
    let mut first = true;
    for outcome in outcomes {
        if !first {
            println!();
        }
        first = false;
        match outcome {
            AgentOutcome::Available(limits) => print_agent_limits(limits, shared, now),
            AgentOutcome::Unavailable { title, reason, .. } => {
                println!("{title}: {reason}");
            }
        }
    }
}

fn print_agent_limits(limits: &AgentLimits, shared: &SharedArgs, now: TimestampMs) {
    let plan = limits
        .plan
        .as_deref()
        .map(|plan| format!(" ({plan} plan)"))
        .unwrap_or_default();
    println!("{} plan limits{plan}", limits.title);
    let label_width = limits
        .windows
        .iter()
        .map(|window| window.label.len())
        .max()
        .unwrap_or(17)
        .max(17);
    for window in &limits.windows {
        println!(
            "  {}",
            window_line_with_width(window, shared, now, label_width)
        );
        if let Some(detail) = window_usage_detail_line(window, shared) {
            println!("    {detail}");
        }
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let value = tokens as f64;
    if tokens >= 1_000_000_000 {
        format!("{:.2}B", value / 1_000_000_000.0)
    } else if tokens >= 1_000_000 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", value / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn window_usage_detail_line(window: &WindowLimit, shared: &SharedArgs) -> Option<String> {
    let local_tokens = window.window_local_tokens?;
    let local_cost = window.window_local_cost_usd.unwrap_or(0.0);
    let mut text = format!(
        "window usage: {} tokens ({} API est.)",
        format_compact_tokens(local_tokens),
        crate::format_currency(local_cost)
    );
    if let (Some(est_tokens), Some(est_cost)) = (
        window.estimated_remaining_tokens,
        window.estimated_remaining_cost_usd,
    ) {
        text.push_str(&format!(
            " · ~{} tokens (~{} API est.) left at current mix",
            format_compact_tokens(est_tokens),
            crate::format_currency(est_cost)
        ));
    }
    Some(color(shared, text, Color::Grey))
}

#[cfg(test)]
fn window_line(window: &WindowLimit, shared: &SharedArgs, now: TimestampMs) -> String {
    window_line_with_width(window, shared, now, 17)
}

fn window_line_with_width(
    window: &WindowLimit,
    shared: &SharedArgs,
    now: TimestampMs,
    label_width: usize,
) -> String {
    let percent = window.utilization_percent;
    let bar = color(shared, utilization_bar(percent), utilization_color(percent));
    let reset = match window.resets_at {
        Some(resets_at) if resets_at.as_millis() > now.as_millis() => {
            let minutes = resets_at.duration_since(now) / MILLIS_PER_MINUTE;
            format!(
                "resets {} ({})",
                format_minute(resets_at, shared.timezone.as_deref()),
                format_remaining_time(minutes)
            )
        }
        Some(resets_at) => format!(
            "reset due since {}",
            format_minute(resets_at, shared.timezone.as_deref())
        ),
        None => "reset time unknown".to_string(),
    };
    format!(
        "{:<width$} {} {:>5.1}% used   {}",
        window.label,
        bar,
        percent,
        reset,
        width = label_width,
    )
}

fn report_json(outcomes: &[AgentOutcome], now: TimestampMs) -> Value {
    json!({
        "agents": outcomes.iter().map(|outcome| outcome_json(outcome, now)).collect::<Vec<_>>(),
    })
}

fn outcome_json(outcome: &AgentOutcome, now: TimestampMs) -> Value {
    match outcome {
        AgentOutcome::Available(limits) => json!({
            "agent": limits.agent,
            "ok": true,
            "error": null,
            "plan": limits.plan,
            "windows": limits.windows.iter().map(|window| window_json(window, now)).collect::<Vec<_>>(),
        }),
        AgentOutcome::Unavailable { agent, reason, .. } => json!({
            "agent": agent,
            "ok": false,
            "error": reason,
            "plan": null,
            "windows": [],
        }),
    }
}

fn window_json(window: &WindowLimit, now: TimestampMs) -> Value {
    let remaining_percent = (100.0 - window.utilization_percent).clamp(0.0, 100.0);
    let mut obj = serde_json::Map::from_iter([
        ("name".to_string(), json!(window.name)),
        ("label".to_string(), json!(window.label)),
        (
            "utilizationPercent".to_string(),
            json!(window.utilization_percent),
        ),
        ("remainingPercent".to_string(), json!(remaining_percent)),
        (
            "resetsAt".to_string(),
            json!(window.resets_at.map(format_rfc3339_millis)),
        ),
        (
            "resetsInSeconds".to_string(),
            json!(
                window
                    .resets_at
                    .filter(|resets_at| resets_at.as_millis() > now.as_millis())
                    .map(|resets_at| resets_at.duration_since(now) / 1_000)
            ),
        ),
    ]);
    if let Some(tokens) = window.window_local_tokens {
        obj.insert("windowLocalTokens".to_string(), json!(tokens));
    }
    if let Some(cost) = window.window_local_cost_usd {
        obj.insert("windowLocalCostUsd".to_string(), json!(cost));
    }
    if let Some(tokens) = window.estimated_remaining_tokens {
        obj.insert("estimatedRemainingTokens".to_string(), json!(tokens));
    }
    if let Some(cost) = window.estimated_remaining_cost_usd {
        obj.insert("estimatedRemainingCostUsd".to_string(), json!(cost));
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};

    use super::*;

    const NOW: i64 = 1_776_700_000_000; // fixed point in time for fixtures

    fn now() -> TimestampMs {
        TimestampMs::from_millis(NOW)
    }

    fn no_color_shared() -> SharedArgs {
        SharedArgs {
            no_color: true,
            timezone: Some("UTC".to_string()),
            ..SharedArgs::default()
        }
    }

    #[test]
    fn parses_claude_usage_response_with_all_windows() {
        let body = r#"{
            "five_hour": { "utilization": 58, "resets_at": "2026-04-14T10:00:00+00:00" },
            "seven_day": { "utilization": 10.5, "resets_at": "2026-04-20T23:00:00.000Z" },
            "seven_day_opus": { "utilization": 3, "resets_at": "2026-04-20T23:00:00Z" }
        }"#;

        let limits = parse_claude_usage(body).unwrap();

        assert_eq!(limits.agent, "claude");
        assert_eq!(limits.windows.len(), 3);
        assert_eq!(limits.windows[0].name, "five_hour");
        assert_eq!(limits.windows[0].utilization_percent, 58.0);
        assert_eq!(
            limits.windows[0].resets_at.map(format_rfc3339_millis),
            Some("2026-04-14T10:00:00.000Z".to_string())
        );
        assert_eq!(limits.windows[1].utilization_percent, 10.5);
        assert_eq!(limits.windows[2].name, "seven_day_opus");
    }

    #[test]
    fn parses_claude_usage_response_without_optional_windows() {
        let body = r#"{
            "five_hour": { "utilization": 0, "resets_at": null },
            "seven_day": null
        }"#;

        let limits = parse_claude_usage(body).unwrap();

        assert_eq!(limits.windows.len(), 1);
        assert_eq!(limits.windows[0].resets_at, None);
    }

    #[test]
    fn rejects_claude_usage_response_without_windows() {
        let error = parse_claude_usage("{}").unwrap_err();
        assert!(error.to_string().contains("no known windows"));

        let error = parse_claude_usage("{\"five_hour\": {\"used\": 42}}").unwrap_err();
        assert!(error.to_string().contains("no known windows"));

        let error = parse_claude_usage("<html>cloudflare</html>").unwrap_err();
        assert!(error.to_string().contains("Unexpected response shape"));
    }

    #[test]
    fn parses_codex_usage_response() {
        let body = r#"{
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": { "used_percent": 42, "limit_window_seconds": 18000, "reset_after_seconds": 0, "reset_at": 1776703600 },
                "secondary_window": { "used_percent": 84, "limit_window_seconds": 604800, "reset_after_seconds": 0, "reset_at": 1777300000 }
            },
            "credits": { "has_credits": true, "unlimited": false, "balance": "9.99" }
        }"#;

        let limits = parse_codex_usage(body, now()).unwrap();

        assert_eq!(limits.agent, "codex");
        assert_eq!(limits.plan.as_deref(), Some("pro"));
        assert_eq!(limits.windows.len(), 2);
        assert_eq!(limits.windows[0].name, "primary_window");
        assert_eq!(limits.windows[0].label, "5-hour window");
        assert_eq!(limits.windows[0].utilization_percent, 42.0);
        assert_eq!(
            limits.windows[0].resets_at,
            TimestampMs::from_unix_seconds(1_776_703_600)
        );
        assert_eq!(limits.windows[1].label, "Weekly window");
    }

    #[test]
    fn codex_window_falls_back_to_reset_after_seconds() {
        let body = r#"{
            "rate_limit": {
                "primary_window": { "used_percent": 12.5, "limit_window_seconds": 18000, "reset_after_seconds": 3600, "reset_at": null },
                "secondary_window": null
            }
        }"#;

        let limits = parse_codex_usage(body, now()).unwrap();

        assert_eq!(limits.windows.len(), 1);
        assert_eq!(
            limits.windows[0].resets_at,
            now().checked_add_millis(3_600_000)
        );
    }

    #[test]
    fn rejects_codex_usage_response_without_windows() {
        let error = parse_codex_usage("{\"plan_type\": \"pro\"}", now()).unwrap_err();
        assert!(error.to_string().contains("no rate_limit windows"));

        let error = parse_codex_usage("not json", now()).unwrap_err();
        assert!(error.to_string().contains("Unexpected response shape"));
    }

    #[test]
    fn reads_claude_token_from_credentials_file() {
        let fixture = fs_fixture!({
            ".credentials.json": r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat-fixture", "refreshToken": "ignored"}}"#,
        });
        let _env = EnvVarsGuard::set_many([
            ("CLAUDE_CODE_OAUTH_TOKEN", None),
            (
                "CLAUDE_CONFIG_DIR",
                Some(fixture.root().as_os_str().to_os_string()),
            ),
        ]);

        assert_eq!(claude_access_token().as_deref(), Some("sk-ant-oat-fixture"));
    }

    #[test]
    fn claude_env_token_wins_over_credentials_file() {
        let fixture = fs_fixture!({
            ".credentials.json": r#"{"claudeAiOauth": {"accessToken": "from-file"}}"#,
        });
        let _env = EnvVarsGuard::set_many([
            ("CLAUDE_CODE_OAUTH_TOKEN", Some("from-env".into())),
            (
                "CLAUDE_CONFIG_DIR",
                Some(fixture.root().as_os_str().to_os_string()),
            ),
        ]);

        assert_eq!(claude_access_token().as_deref(), Some("from-env"));
    }

    #[test]
    fn claude_token_is_none_without_credentials() {
        let fixture = fs_fixture!({});
        let _env = EnvVarsGuard::set_many([
            ("CLAUDE_CODE_OAUTH_TOKEN", None),
            (
                "CLAUDE_CONFIG_DIR",
                Some(fixture.root().as_os_str().to_os_string()),
            ),
        ]);

        assert_eq!(claude_access_token(), None);
    }

    #[test]
    fn reads_codex_auth_from_auth_json() {
        let fixture = fs_fixture!({
            "auth.json": r#"{"tokens": {"access_token": "codex-fixture-token", "account_id": "acct-123"}, "OPENAI_API_KEY": null}"#,
        });
        let _env = EnvVarsGuard::set_many([(
            "CODEX_HOME",
            Some(fixture.root().as_os_str().to_os_string()),
        )]);

        let auth = codex_auth().unwrap();
        assert_eq!(auth.access_token, "codex-fixture-token");
        assert_eq!(auth.account_id.as_deref(), Some("acct-123"));
    }

    #[test]
    fn codex_auth_is_none_for_api_key_only_login() {
        let fixture = fs_fixture!({
            "auth.json": r#"{"OPENAI_API_KEY": "sk-fixture"}"#,
        });
        let _env = EnvVarsGuard::set_many([(
            "CODEX_HOME",
            Some(fixture.root().as_os_str().to_os_string()),
        )]);

        assert!(codex_auth().is_none());
    }

    #[test]
    fn window_line_renders_bar_percentage_and_reset() {
        let window = WindowLimit {
            name: Cow::Borrowed("five_hour"),
            label: "5-hour window".to_string(),
            utilization_percent: 58.0,
            resets_at: now().checked_add_millis(83 * MILLIS_PER_MINUTE),
            ..WindowLimit::default()
        };

        let line = window_line(&window, &no_color_shared(), now());

        assert!(line.contains("5-hour window"));
        assert!(line.contains("58.0% used"));
        assert!(line.contains("1h 23m left"));
        assert!(line.contains("[████████████░░░░░░░░]"), "line: {line}");
        assert!(!line.contains('\x1b'));
    }

    #[test]
    fn json_report_carries_all_fields_and_errors() {
        let outcomes = vec![
            AgentOutcome::Available(AgentLimits {
                agent: "claude",
                title: "Claude Code",
                plan: None,
                windows: vec![WindowLimit {
                    name: Cow::Borrowed("five_hour"),
                    label: "5-hour window".to_string(),
                    utilization_percent: 58.0,
                    resets_at: now().checked_add_millis(3_600_000),
                    ..WindowLimit::default()
                }],
            }),
            AgentOutcome::unavailable("codex", "Codex", "no credentials"),
        ];

        let report = report_json(&outcomes, now());

        let claude = &report["agents"][0];
        assert_eq!(claude["agent"], json!("claude"));
        assert_eq!(claude["ok"], json!(true));
        assert_eq!(claude["error"], Value::Null);
        assert_eq!(claude["windows"][0]["utilizationPercent"], json!(58.0));
        assert_eq!(claude["windows"][0]["resetsInSeconds"], json!(3600));
        assert_eq!(
            claude["windows"][0]["resetsAt"],
            json!(format_rfc3339_millis(
                now().checked_add_millis(3_600_000).unwrap()
            ))
        );

        let codex = &report["agents"][1];
        assert_eq!(codex["ok"], json!(false));
        assert_eq!(codex["error"], json!("no credentials"));
        assert_eq!(codex["windows"], json!([]));
    }

    #[test]
    fn utilization_colors_follow_thresholds() {
        assert_eq!(utilization_color(49.9), Color::Green);
        assert_eq!(utilization_color(50.0), Color::Yellow);
        assert_eq!(utilization_color(80.0), Color::Red);
        assert_eq!(utilization_bar(0.0), "[░░░░░░░░░░░░░░░░░░░░]");
        assert_eq!(utilization_bar(100.0), "[████████████████████]");
    }

    #[test]
    fn parses_antigravity_usage_response_and_ignores_epoch_zero_reset() {
        let body = r#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.75,
                                    "reset_time": "2026-12-14T02:10:56Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.5,
                                    "reset_time": "2026-12-07T07:10:56Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 1.0,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        let limits = parse_antigravity_usage(body).unwrap();

        assert_eq!(limits.agent, "antigravity");
        assert_eq!(limits.title, "Antigravity");
        assert_eq!(limits.windows.len(), 3);
        assert_eq!(limits.windows[0].name, "gemini-weekly");
        assert_eq!(limits.windows[0].label, "Gemini Models (weekly)");
        assert!((limits.windows[0].utilization_percent - 25.0).abs() < 1e-9);
        assert_eq!(
            limits.windows[0].resets_at.map(format_rfc3339_millis),
            Some("2026-12-14T02:10:56.000Z".to_string())
        );
        assert_eq!(limits.windows[1].name, "gemini-5h");
        assert_eq!(limits.windows[1].label, "Gemini Models (5-hour)");
        assert!((limits.windows[1].utilization_percent - 50.0).abs() < 1e-9);
        assert_eq!(limits.windows[2].name, "3p-weekly");
        assert_eq!(limits.windows[2].label, "Claude and GPT models (weekly)");
        assert!((limits.windows[2].utilization_percent - 0.0).abs() < 1e-9);
        assert_eq!(limits.windows[2].resets_at, None);
    }

    #[test]
    fn rejects_invalid_or_empty_antigravity_usage_response() {
        let error = parse_antigravity_usage(r#"{"status":"ERROR"}"#).unwrap_err();
        assert!(error.to_string().contains("ERROR"));

        let error =
            parse_antigravity_usage(r#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#)
                .unwrap_err();
        assert!(error.to_string().contains("no quota buckets"));

        let error = parse_antigravity_usage("not json").unwrap_err();
        assert!(error.to_string().contains("Unexpected response shape"));
    }

    #[test]
    fn missing_agy_binary_fails_gracefully_as_not_found() {
        let result = run_agy_usage(
            OsStr::new("/nonexistent/turbotokens-missing-agy"),
            Duration::from_millis(200),
        );
        assert!(matches!(result, Err(AgyExecError::NotFound)));
    }

    #[test]
    fn parses_gemini_quota_response_and_handles_token_types() {
        let body = r#"{
            "buckets": [
                {
                    "modelId": "gemini-2.5-pro",
                    "tokenType": "REQUESTS",
                    "remainingFraction": 0.85,
                    "resetTime": "2026-12-09T00:00:00Z"
                },
                {
                    "modelId": "gemini-2.5-pro",
                    "tokenType": "TOKENS",
                    "remainingFraction": 0.6,
                    "resetTime": "1970-01-01T00:00:00Z"
                }
            ]
        }"#;
        let limits = parse_gemini_quota(body).unwrap();
        assert_eq!(limits.agent, "gemini");
        assert_eq!(limits.title, "Gemini CLI");
        assert_eq!(limits.windows.len(), 2);
        assert_eq!(limits.windows[0].name, "gemini-2.5-pro");
        assert_eq!(limits.windows[0].label, "gemini-2.5-pro");
        assert!((limits.windows[0].utilization_percent - 15.0).abs() < 1e-9);
        assert!(limits.windows[0].resets_at.is_some());
        assert_eq!(limits.windows[1].name, "gemini-2.5-pro-1");
        assert_eq!(limits.windows[1].label, "gemini-2.5-pro (tokens)");
        assert!((limits.windows[1].utilization_percent - 40.0).abs() < 1e-9);
        assert_eq!(limits.windows[1].resets_at, None);

        assert!(parse_gemini_quota(r#"{"buckets":[]}"#).is_err());
    }

    #[test]
    fn gemini_credentials_resolve_env_file_expiry_and_missing() {
        let now_ts = now();
        let valid_expiry = now_ts.as_millis() + 300_000;
        let expired = now_ts.as_millis() - 5_000;
        let fixture = fs_fixture!({
            ".gemini/oauth_creds.json": &format!(r#"{{"access_token":"gem-file","expiry_date":{valid_expiry}}}"#),
        });
        {
            let _guard = EnvVarsGuard::set_many([
                ("GEMINI_OAUTH_ACCESS_TOKEN", None),
                (
                    "GEMINI_CLI_HOME",
                    Some(fixture.root().as_os_str().to_os_string()),
                ),
                ("HOME", Some(fixture.root().as_os_str().to_os_string())),
                (
                    "USERPROFILE",
                    Some(fixture.root().as_os_str().to_os_string()),
                ),
            ]);
            assert!(matches!(
                gemini_access_token(now_ts),
                GeminiCredentialState::Token(ref t) if t == "gem-file"
            ));
        }

        let expired_float = format!("{expired}.0");
        let expired_fixture = fs_fixture!({
            ".gemini/oauth_creds.json": &format!(r#"{{"access_token":"gem-old","expiry_date":{expired_float}}}"#),
        });
        {
            let _guard2 = EnvVarsGuard::set_many([
                ("GEMINI_OAUTH_ACCESS_TOKEN", None),
                (
                    "GEMINI_CLI_HOME",
                    Some(expired_fixture.root().as_os_str().to_os_string()),
                ),
                (
                    "HOME",
                    Some(expired_fixture.root().as_os_str().to_os_string()),
                ),
                (
                    "USERPROFILE",
                    Some(expired_fixture.root().as_os_str().to_os_string()),
                ),
            ]);
            assert!(matches!(
                gemini_access_token(now_ts),
                GeminiCredentialState::Expired
            ));
        }

        {
            let _guard3 = EnvVarsGuard::set_many([(
                "GEMINI_OAUTH_ACCESS_TOKEN",
                Some(std::ffi::OsString::from("gem-env")),
            )]);
            assert!(matches!(
                gemini_access_token(now_ts),
                GeminiCredentialState::Token(ref t) if t == "gem-env"
            ));
        }
    }

    fn loaded_entry(ts_ms: i64, model: &str, tokens: u64, cost: f64) -> crate::LoadedEntry {
        crate::LoadedEntry {
            data: crate::UsageEntry {
                session_id: Some("sess".to_string()),
                timestamp: "2026-12-07T00:00:00Z".to_string(),
                version: None,
                message: crate::UsageMessage {
                    usage: crate::TokenUsageRaw {
                        input_tokens: tokens,
                        ..crate::TokenUsageRaw::default()
                    },
                    model: Some(model.to_string()),
                    id: None,
                },
                cost_usd: Some(cost),
                request_id: None,
                is_api_error_message: None,
                is_sidechain: None,
            },
            timestamp: TimestampMs::from_millis(ts_ms),
            date: "2026-12-07".to_string(),
            project: std::sync::Arc::from("proj"),
            session_id: std::sync::Arc::from("sess"),
            project_path: std::sync::Arc::from("/tmp/proj"),
            cost,
            extra_total_tokens: 0,
            credits: None,
            message_count: None,
            model: Some(model.to_string()),
            usage_limit_reset_time: None,
            missing_pricing_model: None,
        }
    }

    #[test]
    fn correlates_antigravity_window_usage_by_family_and_estimates_remaining() {
        let now_ts = now();
        let week_reset = now_ts.checked_add_millis(5 * MILLIS_PER_DAY).unwrap();
        let fiveh_reset = now_ts.checked_add_millis(4 * MILLIS_PER_HOUR).unwrap();
        let mut windows = vec![
            WindowLimit {
                name: Cow::Borrowed("gemini-weekly"),
                label: "Gemini Models (weekly)".to_string(),
                utilization_percent: 10.0,
                resets_at: Some(week_reset),
                ..WindowLimit::default()
            },
            WindowLimit {
                name: Cow::Borrowed("gemini-5h"),
                label: "Gemini Models (5-hour)".to_string(),
                utilization_percent: 0.5, // sub-1%: should omit extrapolated remaining estimate
                resets_at: Some(fiveh_reset),
                ..WindowLimit::default()
            },
            WindowLimit {
                name: Cow::Borrowed("3p-weekly"),
                label: "Claude and GPT models (weekly)".to_string(),
                utilization_percent: 100.0,
                resets_at: Some(week_reset),
                ..WindowLimit::default()
            },
        ];
        let entries = vec![
            loaded_entry(
                now_ts.as_millis() - MILLIS_PER_HOUR / 2,
                "gemini-4-neon",
                100_000_000,
                40.0,
            ),
            loaded_entry(
                now_ts.as_millis() - 24 * MILLIS_PER_HOUR,
                "orchestrator-carbon",
                50_000_000,
                20.0,
            ),
            loaded_entry(
                now_ts.as_millis() - 10 * MILLIS_PER_DAY,
                "gemini-4-neon",
                999_000_000,
                999.0,
            ),
            loaded_entry(
                now_ts.as_millis() - MILLIS_PER_HOUR,
                "claude-opus-5-5",
                10_000_000,
                15.0,
            ),
        ];

        correlate_antigravity_window_usage(&mut windows, now_ts, &entries);

        // Weekly Gemini sums both in-window Gemini/Orchestrator entries, excluding old + Claude entries.
        assert_eq!(windows[0].window_local_tokens, Some(150_000_000));
        assert_eq!(windows[0].window_local_cost_usd, Some(60.0));
        assert_eq!(windows[0].estimated_remaining_tokens, Some(1_350_000_000));
        assert_eq!(windows[0].estimated_remaining_cost_usd, Some(540.0));

        // 5-hour Gemini sees only the 30-min-old entry and skips noisy extrapolation under 1% utilization.
        assert_eq!(windows[1].window_local_tokens, Some(100_000_000));
        assert_eq!(windows[1].estimated_remaining_tokens, None);

        // 3p weekly matches Claude entry only and reports 0 remaining when at 100%.
        assert_eq!(windows[2].window_local_tokens, Some(10_000_000));
        assert_eq!(windows[2].estimated_remaining_tokens, Some(0));
        assert_eq!(windows[2].estimated_remaining_cost_usd, Some(0.0));

        let detail = window_usage_detail_line(&windows[0], &no_color_shared()).unwrap();
        assert!(detail.contains("150.0M tokens"));
        assert!(detail.contains("$60.00 API est."));
        assert!(detail.contains("1.35B tokens"));
        assert!(detail.contains("$540.00 API est."));

        let json = window_json(&windows[0], now_ts);
        assert_eq!(json["remainingPercent"], json!(90.0));
        assert_eq!(json["windowLocalTokens"], json!(150_000_000));
        assert_eq!(json["estimatedRemainingTokens"], json!(1_350_000_000));
    }
}
