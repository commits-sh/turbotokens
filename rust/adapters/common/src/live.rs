//! Agent-agnostic machinery for `turbotokens live`: token/cost bookkeeping, the
//! terminal dashboard, edge-triggered threshold alerts, and a Prometheus text
//! metrics endpoint. Each agent adapter owns its log parsing and feeds this
//! module plain [`LiveEvent`]s.

mod feed;
mod insights;
mod on_write;
pub use insights::safe_label as safe_model_label;
pub use on_write::WriteWake;
pub mod snapshot;
pub use feed::{Feed, Frame, run_feed};

use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    net::TcpListener,
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
use turbotokens_core::{
    Color, TimestampMs, TokenUsageRaw, cli::SharedArgs, color, escape_terminal_text,
    fast::FxHashMap, format_currency, format_number, format_rfc3339_millis, json_float,
    terminal_width, truncate_to_width, utc_now,
};

/// Window for the trailing burn rate and for counting active sessions.
pub const ACTIVITY_WINDOW: Duration = Duration::from_secs(300);
const MAX_MODELS: usize = 5;
const MAX_SESSIONS: usize = 8;
const MAX_RECENT_EVENTS: usize = 10;
const DASHBOARD_CLOCK_TICK: Duration = Duration::from_secs(1);
const METRICS_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// One accepted usage line, ready to serialize or render.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveEvent {
    pub timestamp_ms: i64,
    pub date: String,
    pub project: Arc<str>,
    pub session_id: Arc<str>,
    pub model: Option<String>,
    pub usage: TokenUsageRaw,
    pub cost: f64,
    /// Stable live source name used by the CLI.
    pub agent: &'static str,
}

impl LiveEvent {
    pub fn total_tokens(&self) -> u64 {
        total_tokens(self.usage)
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "type": "usage",
            "timestamp": format_rfc3339_millis(TimestampMs::from_millis(self.timestamp_ms)),
            "agent": self.agent,
            "project": self.project.as_ref(),
            "sessionId": self.session_id.as_ref(),
            "model": self.model,
            "inputTokens": self.usage.input_tokens,
            "outputTokens": self.usage.output_tokens,
            "cacheCreationTokens": self.usage.cache_creation_token_count(),
            "cacheReadTokens": self.usage.cache_read_input_tokens,
            "totalTokens": self.total_tokens(),
            "cost": json_float(self.cost),
        })
    }
}

pub fn total_tokens(usage: TokenUsageRaw) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_creation_token_count())
        .saturating_add(usage.cache_read_input_tokens)
}

// Only a receipt can confirm a zero charge. An estimated zero alone
// never establishes whether the provider charged for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Charge {
    Other,
    RecordedZero,
    Missing,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost: f64,
    /// A zero estimate can be a free model or a missing rate.
    pub zero_cost_tokens: u64,
    /// Subset of zero_cost_tokens explicitly billed at zero.
    pub zero_charge_tokens: u64,
    /// A missing charge can belong to a request with no tokens.
    pub unpriced_rows: u64,
}

impl TokenTotals {
    fn add_event(&mut self, event: &LiveEvent, charge: Charge) {
        self.add(event.usage, event.cost);
        match charge {
            Charge::RecordedZero => {
                self.zero_charge_tokens =
                    self.zero_charge_tokens.saturating_add(event.total_tokens());
            }
            Charge::Missing => self.unpriced_rows = self.unpriced_rows.saturating_add(1),
            Charge::Other => {}
        }
    }

    fn write_cost(&self, value: &mut serde_json::Value) {
        value["cost"] = json_float(self.cost);
        for (key, count) in [
            ("zeroCostTokens", self.zero_cost_tokens),
            ("zeroChargeTokens", self.zero_charge_tokens),
            ("unpricedRows", self.unpriced_rows),
        ] {
            if count > 0 {
                value[key] = json!(count);
            }
        }
    }

    pub fn add(&mut self, usage: TokenUsageRaw, cost: f64) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(usage.cache_creation_token_count());
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(usage.cache_read_input_tokens);
        self.cost += cost;
        if cost == 0.0 {
            self.zero_cost_tokens = self.zero_cost_tokens.saturating_add(total_tokens(usage));
        }
    }

    pub fn subtract(&mut self, usage: TokenUsageRaw, cost: f64) {
        self.input_tokens = self.input_tokens.saturating_sub(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_sub(usage.output_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_sub(usage.cache_creation_token_count());
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_sub(usage.cache_read_input_tokens);
        if cost == 0.0 {
            self.zero_cost_tokens = self.zero_cost_tokens.saturating_sub(total_tokens(usage));
        }
        // Avoid a rounding remainder after the last priced row is retracted.
        self.cost = if self.total() == self.zero_cost_tokens {
            0.0
        } else {
            (self.cost - cost).max(0.0)
        };
    }

    pub fn total(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_creation_tokens)
            .saturating_add(self.cache_read_tokens)
    }
}

#[derive(Debug, Default)]
pub struct SessionStats {
    pub project: Arc<str>,
    pub models: Vec<String>,
    pub totals: TokenTotals,
    pub last_activity_ms: i64,
}

/// Resident per-day/per-model/per-session totals every live loop maintains.
#[derive(Debug, Default)]
pub struct LiveBook {
    pub today: String,
    pub today_totals: TokenTotals,
    pub model_totals: FxHashMap<String, TokenTotals>,
    pub sessions: FxHashMap<(Arc<str>, Arc<str>), SessionStats>,
    pub recent: VecDeque<LiveEvent>,
    insights: Option<insights::Window>,
}

impl LiveBook {
    pub fn new(today: String) -> Self {
        Self {
            today,
            ..Self::default()
        }
    }

    pub fn enable_insights(&mut self) {
        self.insights = Some(insights::Window::default());
    }

    pub fn reset(&mut self) {
        let old_revision = self.insights.as_ref().map(|w| w.revision);
        *self = Self::new(std::mem::take(&mut self.today));
        if let Some(old) = old_revision {
            let window = self.insights.get_or_insert_default();
            window.revision = old.wrapping_add(1);
        }
    }

    pub fn add_contribution(&mut self, event: &LiveEvent) {
        self.add_with_time(event, true);
    }

    /// File modification times are a fallback for report grouping. They
    /// cannot establish when a turn took place.
    pub fn add_with_time(&mut self, event: &LiveEvent, timed: bool) {
        self.add_record(event, timed, Charge::Other);
    }

    fn add_record(&mut self, event: &LiveEvent, timed: bool, charge: Charge) {
        if timed && let Some(window) = self.insights.as_mut() {
            window.add(event, charge);
        }
        if event.date == self.today {
            self.today_totals.add_event(event, charge);
            if let Some(model) = &event.model {
                self.model_totals
                    .entry(model.clone())
                    .or_default()
                    .add_event(event, charge);
            }
        }
        let session = self
            .sessions
            .entry((Arc::clone(&event.project), Arc::clone(&event.session_id)))
            .or_default();
        session.project = Arc::clone(&event.project);
        session.totals.add_event(event, charge);
        if timed {
            session.last_activity_ms = session.last_activity_ms.max(event.timestamp_ms);
        }
        if let Some(model) = &event.model
            && !session.models.contains(model)
        {
            session.models.push(model.clone());
        }
    }

    // A changed cumulative balance supplies activity information only for
    // its observed growth. The full balance is already in the reporting day.
    fn observe_counter_growth(&mut self, event: &LiveEvent) {
        if let Some(window) = self.insights.as_mut() {
            window.add(event, Charge::Other);
        }
        if let Some(session) = self
            .sessions
            .get_mut(&(event.project.clone(), event.session_id.clone()))
        {
            session.last_activity_ms = session.last_activity_ms.max(event.timestamp_ms);
        }
    }

    pub fn subtract_contribution(&mut self, event: &LiveEvent) {
        self.subtract_with_time(event, true);
    }

    pub fn subtract_with_time(&mut self, event: &LiveEvent, timed: bool) {
        if timed && let Some(window) = self.insights.as_mut() {
            window.subtract(event);
        }
        if event.date == self.today {
            self.today_totals.subtract(event.usage, event.cost);
            if let Some(model) = &event.model
                && let Some(totals) = self.model_totals.get_mut(model)
            {
                totals.subtract(event.usage, event.cost);
            }
        }
        if let Some(session) = self
            .sessions
            .get_mut(&(Arc::clone(&event.project), Arc::clone(&event.session_id)))
        {
            session.totals.subtract(event.usage, event.cost);
        }
    }

    pub fn push_recent(&mut self, event: LiveEvent) {
        self.recent.push_back(event);
        while self.recent.len() > MAX_RECENT_EVENTS {
            self.recent.pop_front();
        }
    }

    /// Sessions with activity inside the trailing [`ACTIVITY_WINDOW`].
    pub fn sessions_active(&self) -> u64 {
        let now = utc_now().as_millis();
        self.sessions
            .values()
            .filter(|session| {
                (0..ACTIVITY_WINDOW.as_millis() as i64)
                    .contains(&now.saturating_sub(session.last_activity_ms))
            })
            .count() as u64
    }

    pub fn session_views(&self) -> Vec<SessionView> {
        let mut sessions = self
            .sessions
            .iter()
            .filter(|(_, stats)| stats.last_activity_ms > 0)
            .map(|((_, session_id), stats)| SessionView {
                project: stats.project.to_string(),
                session_id: session_id.to_string(),
                models: stats.models.clone(),
                totals: stats.totals.clone(),
                last_activity_ms: stats.last_activity_ms,
            })
            .collect::<Vec<_>>();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.last_activity_ms));
        sessions
    }
}

/// Trailing five-minute token burn. The caller decides when a contribution is
/// "live" (seeded history must not count toward the rate).
#[derive(Debug, Default)]
pub struct Burn {
    window: VecDeque<(Instant, u64, Option<Box<str>>)>,
}

impl Burn {
    /// Late file sync or clock skew must not look like new inference. This
    /// guard affects the arrival rate only, never the accounting totals.
    pub fn record(&mut self, timestamp_ms: i64, tokens: u64) {
        self.record_keyed(timestamp_ms, tokens, None);
    }

    pub fn record_keyed(&mut self, timestamp_ms: i64, tokens: u64, key: Option<&str>) {
        if tokens > 0 && (0..=90_000).contains(&utc_now().as_millis().saturating_sub(timestamp_ms))
        {
            self.window
                .push_back((Instant::now(), tokens, key.map(Into::into)));
        }
    }

    /// A late identity can connect previously independent usage records.
    /// Remove only their duplicate arrivals. Never subtract unrelated work,
    /// or seeded history that was never recorded in this window.
    pub fn retract(&mut self, aliases: &[String], mut tokens: u64) {
        self.prune();
        for (_, count, key) in self.window.iter_mut().rev() {
            if tokens == 0 {
                break;
            }
            if let Some(key) = key
                && aliases.iter().any(|alias| alias == key.as_ref())
            {
                let duplicate = tokens.min(*count);
                *count -= duplicate;
                tokens -= duplicate;
            }
        }
        self.window.retain(|(_, count, _)| *count > 0);
    }

    #[cfg(test)]
    fn push(&mut self, tokens: u64) {
        self.record(utc_now().as_millis(), tokens);
    }

    /// Tokens per minute over the trailing five-minute window.
    pub fn rate(&mut self) -> f64 {
        self.prune();
        let tokens = self.window.iter().map(|(_, tokens, _)| tokens).sum::<u64>();
        let elapsed = self
            .window
            .front()
            .map(|(when, _, _)| when.elapsed().as_secs())
            .unwrap_or(0)
            .max(60);
        tokens as f64 / (elapsed as f64 / 60.0)
    }

    /// The trailing five-minute window as a sparkline: `buckets` equal time
    /// slots, oldest first, token sums normalized against the fullest bucket.
    pub fn sparkline(&mut self, buckets: usize) -> String {
        const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        self.prune();
        if buckets == 0 {
            return String::new();
        }
        let now = Instant::now();
        let window = ACTIVITY_WINDOW.as_secs_f64();
        let mut sums = vec![0u64; buckets];
        for (when, tokens, _) in &self.window {
            let age = now.duration_since(*when).as_secs_f64().min(window);
            let slot = (((window - age) / window) * buckets as f64) as usize;
            sums[slot.min(buckets - 1)] += tokens;
        }
        let max = sums.iter().copied().max().unwrap_or(0).max(1);
        sums.iter()
            .map(|sum| LEVELS[(sum * 7 / max) as usize])
            .collect()
    }

    fn prune(&mut self) {
        let cutoff = Instant::now() - ACTIVITY_WINDOW;
        while self
            .window
            .front()
            .is_some_and(|(when, _, _)| *when < cutoff)
        {
            self.window.pop_front();
        }
    }
}

/// Display name for a model id: drops the `claude-` vendor prefix and a
/// trailing `-YYYYMMDD` date stamp, keeps everything else.
pub fn short_model(model: &str) -> &str {
    let name = model.strip_prefix("claude-").unwrap_or(model);
    match name.rsplit_once('-') {
        Some((base, suffix))
            if suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            base
        }
        _ => name,
    }
}

/// Compact burn-rate label: 842 → "842", 18,400 → "18.4k", 2,300,000 → "2.3M".
pub fn format_rate(rate: f64) -> String {
    if rate < 1_000.0 {
        format!("{rate:.0}")
    } else if rate < 1_000_000.0 {
        format!("{:.1}k", rate / 1_000.0)
    } else {
        format!("{:.1}M", rate / 1_000_000.0)
    }
}

/// Read position of one watched file: `offset` bytes were consumed as complete
/// lines, `tail` holds the bytes after the last newline seen so far.
#[derive(Clone, Debug, Default)]
pub struct ByteCursor {
    pub offset: u64,
    pub tail: Vec<u8>,
}

impl ByteCursor {
    pub fn position(&self) -> u64 {
        self.offset + self.tail.len() as u64
    }

    /// Appends `bytes` and calls `line` for each newline-terminated line; the
    /// unterminated tail is carried into the next feed.
    pub fn feed(&mut self, bytes: &[u8], mut line: impl FnMut(&[u8])) {
        // Borrow complete lines directly. Copying the full seed into each
        // cursor would leave every file's capacity resident after startup.
        let end = self.position() + bytes.len() as u64;
        let mut start = 0;
        for newline in memchr::memchr_iter(b'\n', bytes) {
            let part = &bytes[start..newline];
            if self.tail.is_empty() {
                line(part);
            } else {
                self.tail.extend_from_slice(part);
                line(&self.tail);
                self.tail.clear();
                // A single large unfinished response must not pin its buffer.
                if self.tail.capacity() > 16 * 1024 {
                    self.tail = Vec::new();
                }
            }
            start = newline + 1;
        }
        self.tail.extend_from_slice(&bytes[start..]);
        self.offset = end - self.tail.len() as u64;
    }
}

/// Reads the bytes appended to `path` after `position`.
pub fn read_appended(path: &std::path::Path, position: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(position)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum LiveOutput {
    Json,
    Human,
    Dashboard,
}

/// NDJSON events with `--json`, an in-place dashboard on a TTY, and one
/// human-readable line per event on piped stdout.
pub fn detect_output(json: bool) -> LiveOutput {
    if json {
        LiveOutput::Json
    } else if io::stdout().is_terminal() {
        LiveOutput::Dashboard
    } else {
        LiveOutput::Human
    }
}

/// A broken pipe is the natural end of a piped stream (`turbotokens stream |
/// head`); every other I/O error is real.
pub fn map_stream_result(result: io::Result<()>) -> turbotokens_core::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn write_json_line(out: &mut impl Write, value: &serde_json::Value) -> io::Result<()> {
    writeln!(out, "{value}")?;
    out.flush()
}

/// A replacement snapshot for consumers that need accurate totals, including
/// corrections and midnight rollover. No per-event replay or source labels.
pub struct TotalsStream {
    agent: &'static str,
    no_cost: bool,
    last: Option<(Instant, String, TokenTotals, u64)>,
}

const TOTALS_HEARTBEAT: Duration = Duration::from_secs(15);

impl TotalsStream {
    pub fn new(agent: &'static str, no_cost: bool) -> Self {
        Self {
            agent,
            no_cost,
            last: None,
        }
    }

    pub fn write(
        &mut self,
        out: &mut impl Write,
        book: &LiveBook,
        burn: &mut Burn,
    ) -> io::Result<()> {
        let totals = &book.today_totals;
        let revision = book.insights.as_ref().map_or(0, |w| w.revision);
        if let Some((sent, date, previous, last_revision)) = &self.last
            && *last_revision == revision
            && date == &book.today
            && previous == totals
            && sent.elapsed() < TOTALS_HEARTBEAT
        {
            return Ok(());
        }
        let now = utc_now();
        let mut value = json!({
            "type": "totals",
            "agent": self.agent,
            "date": book.today,
            "observedAt": format_rfc3339_millis(now),
            "inputTokens": totals.input_tokens,
            "outputTokens": totals.output_tokens,
            "cacheCreationTokens": totals.cache_creation_tokens,
            "cacheReadTokens": totals.cache_read_tokens,
            "totalTokens": totals.total(),
            "tokensPerMinute": json_float(burn.rate()),
        });
        if !self.no_cost {
            totals.write_cost(&mut value);
        }
        if let Some(window) = &book.insights {
            value["insights"] = window.report(book, now.as_millis(), self.no_cost);
        }
        write_json_line(out, &value)?;
        self.last = Some((Instant::now(), book.today.clone(), totals.clone(), revision));
        Ok(())
    }
}

pub fn write_human_line(out: &mut impl Write, event: &LiveEvent) -> io::Result<()> {
    write_labeled_human_line(out, event, None, false)
}

fn write_labeled_human_line(
    out: &mut impl Write,
    event: &LiveEvent,
    source: Option<&str>,
    no_cost: bool,
) -> io::Result<()> {
    let when = match source {
        Some("date") => event.date.clone(),
        Some("fileDay") => format!("{} (file date)", event.date),
        Some("sessionStart") => format!("{} (session start)", event.date),
        _ => format_rfc3339_millis(TimestampMs::from_millis(event.timestamp_ms)),
    };
    let cost = if no_cost {
        String::new()
    } else {
        format!("  ${:.4}", event.cost)
    };
    writeln!(
        out,
        "{}  {}  {} tok{}  {}/{}",
        when,
        escape_terminal_text(event.model.as_deref().unwrap_or("unknown")),
        format_number(event.total_tokens()),
        cost,
        escape_terminal_text(&event.project),
        escape_terminal_text(&event.session_id),
    )?;
    out.flush()
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AlertThresholds {
    pub cost: Option<f64>,
    pub tokens: Option<u64>,
}

impl AlertThresholds {
    pub fn is_armed(&self) -> bool {
        self.cost.is_some() || self.tokens.is_some()
    }
}

/// Edge-triggered threshold alerts: each threshold fires once per process when
/// today's totals cross it, and re-arms only on restart.
#[derive(Debug, Default)]
pub struct AlertState {
    thresholds: AlertThresholds,
    cost_fired: bool,
    tokens_fired: bool,
}

impl AlertState {
    pub fn new(thresholds: AlertThresholds) -> Self {
        Self {
            thresholds,
            cost_fired: false,
            tokens_fired: false,
        }
    }

    pub fn check(&mut self, date: &str, cost: f64, tokens: u64) -> Vec<Alert> {
        let mut fired = Vec::new();
        if !self.cost_fired
            && let Some(threshold) = self.thresholds.cost
            && cost >= threshold
        {
            self.cost_fired = true;
            fired.push(Alert {
                metric: AlertMetric::Cost,
                threshold,
                value: cost,
                date: date.to_string(),
            });
        }
        if !self.tokens_fired
            && let Some(threshold) = self.thresholds.tokens
            && tokens >= threshold
        {
            self.tokens_fired = true;
            fired.push(Alert {
                metric: AlertMetric::Tokens,
                threshold: threshold as f64,
                value: tokens as f64,
                date: date.to_string(),
            });
        }
        fired
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AlertMetric {
    Cost,
    Tokens,
}

impl AlertMetric {
    pub fn as_str(self) -> &'static str {
        match self {
            AlertMetric::Cost => "cost",
            AlertMetric::Tokens => "tokens",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub metric: AlertMetric,
    pub threshold: f64,
    pub value: f64,
    pub date: String,
}

impl Alert {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "type": "alert",
            "metric": self.metric.as_str(),
            "threshold": json_float(self.threshold),
            "value": json_float(self.value),
            "date": self.date,
        })
    }

    pub fn banner(&self) -> String {
        match self.metric {
            AlertMetric::Cost => format!(
                "⚠ ALERT: today's cost {} crossed the {} threshold ({})",
                format_currency(self.value),
                format_currency(self.threshold),
                self.date,
            ),
            AlertMetric::Tokens => format!(
                "⚠ ALERT: today's tokens {} crossed the {} threshold ({})",
                format_number(self.value as u64),
                format_number(self.threshold as u64),
                self.date,
            ),
        }
    }
}

/// Point-in-time values served at the Prometheus endpoint; every scrape
/// reflects the resident state at that moment.
#[derive(Debug, Default)]
pub struct LiveMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: f64,
    pub tokens_per_minute: f64,
    pub model_tokens: Vec<(String, u64)>,
    pub sessions_active: u64,
    pub files_watched: u64,
}

pub fn render_prometheus(metrics: &LiveMetrics) -> String {
    let mut text = String::new();
    text.push_str("# HELP turbotokens_tokens_total Tokens used today by kind.\n");
    text.push_str("# TYPE turbotokens_tokens_total gauge\n");
    for (kind, value) in [
        ("input", metrics.input_tokens),
        ("output", metrics.output_tokens),
        ("cache_creation", metrics.cache_creation_tokens),
        ("cache_read", metrics.cache_read_tokens),
    ] {
        text.push_str(&format!(
            "turbotokens_tokens_total{{kind=\"{kind}\"}} {value}\n"
        ));
    }
    text.push_str("# HELP turbotokens_cost_usd_total Cost of today's usage in USD.\n");
    text.push_str("# TYPE turbotokens_cost_usd_total gauge\n");
    text.push_str(&format!(
        "turbotokens_cost_usd_total {}\n",
        metrics.cost_usd
    ));
    text.push_str(
        "# HELP turbotokens_tokens_per_minute Token burn rate over the trailing 5 minutes.\n",
    );
    text.push_str("# TYPE turbotokens_tokens_per_minute gauge\n");
    text.push_str(&format!(
        "turbotokens_tokens_per_minute {}\n",
        metrics.tokens_per_minute
    ));
    text.push_str("# HELP turbotokens_model_tokens_total Tokens used today by model.\n");
    text.push_str("# TYPE turbotokens_model_tokens_total gauge\n");
    for (model, tokens) in &metrics.model_tokens {
        text.push_str(&format!(
            "turbotokens_model_tokens_total{{model=\"{}\"}} {tokens}\n",
            escape_label_value(model),
        ));
    }
    text.push_str(
        "# HELP turbotokens_sessions_active Sessions with activity in the last 5 minutes.\n",
    );
    text.push_str("# TYPE turbotokens_sessions_active gauge\n");
    text.push_str(&format!(
        "turbotokens_sessions_active {}\n",
        metrics.sessions_active
    ));
    text.push_str("# HELP turbotokens_files_watched JSONL log files currently tracked.\n");
    text.push_str("# TYPE turbotokens_files_watched gauge\n");
    text.push_str(&format!(
        "turbotokens_files_watched {}\n",
        metrics.files_watched
    ));
    text
}

fn escape_label_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Minimal HTTP/1.1 endpoint serving the latest Prometheus snapshot: one
/// thread, one 200 response per connection, then close. A stalled reader must
/// not hold the only serving thread indefinitely.
pub struct MetricsServer {
    body: Arc<Mutex<String>>,
}

impl MetricsServer {
    pub fn start(addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let body = Arc::new(Mutex::new(String::new()));
        let shared = Arc::clone(&body);
        thread::spawn(move || {
            for connection in listener.incoming() {
                let Ok(mut stream) = connection else {
                    continue;
                };
                let payload = lock_body(&shared).clone();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len(),
                );
                let _ = write_metrics_response(&mut stream, response.as_bytes());
            }
        });
        Ok(Self { body })
    }

    pub fn update(&self, body: String) {
        *lock_body(&self.body) = body;
    }
}

fn write_metrics_response(stream: &mut std::net::TcpStream, mut bytes: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + METRICS_WRITE_TIMEOUT;
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "metrics response deadline exceeded",
            ));
        }
        // A partial write must not start a fresh timeout. The one serving
        // thread needs a deadline for the entire response, including retries.
        stream.set_write_timeout(Some(remaining))?;
        match stream.write(bytes) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "metrics connection stopped accepting bytes",
                ));
            }
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn lock_body(body: &Arc<Mutex<String>>) -> MutexGuard<'_, String> {
    body.lock().unwrap_or_else(|error| error.into_inner())
}

/// Everything the dashboard needs for one render, pre-digested by the adapter.
pub struct DashboardView<'a> {
    pub dirs: String,
    pub interval_ms: u64,
    pub files_watched: usize,
    pub today: &'a str,
    pub today_totals: &'a TokenTotals,
    pub burn_rate: f64,
    pub burn_sparkline: String,
    pub models: Vec<(String, TokenTotals)>,
    pub sessions: Vec<SessionView>,
    pub recent: &'a VecDeque<LiveEvent>,
    pub alert_banner: Option<&'a str>,
}

pub struct SessionView {
    pub project: String,
    pub session_id: String,
    pub models: Vec<String>,
    pub totals: TokenTotals,
    pub last_activity_ms: i64,
}

#[derive(Default)]
pub struct Dashboard {
    rendered_lines: usize,
    last_render: Option<Instant>,
}

impl Dashboard {
    /// Redraw at most once per second unless a tick carried new events.
    pub fn should_render(&self, has_events: bool) -> bool {
        has_events
            || self
                .last_render
                .is_none_or(|when| when.elapsed() >= DASHBOARD_CLOCK_TICK)
    }

    pub fn render(
        &mut self,
        shared: &SharedArgs,
        view: &DashboardView,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let width = terminal_width();
        let mut lines = dashboard_lines(shared, view);
        // Keep the line count constant so the in-place redraw never leaves
        // stale rows behind.
        lines.resize(self.rendered_lines.max(lines.len()), String::new());
        if self.rendered_lines > 0 {
            write!(out, "\x1b[{}A", self.rendered_lines)?;
        }
        for line in &lines {
            write!(out, "\x1b[2K{}\r\n", truncate_to_width(line, width))?;
        }
        self.rendered_lines = lines.len();
        self.last_render = Some(Instant::now());
        out.flush()
    }
}

fn dashboard_lines(shared: &SharedArgs, view: &DashboardView) -> Vec<String> {
    let section = |title: &str| color(shared, title, Color::Blue);
    let mut lines = vec![
        color(
            shared,
            format!(
                "turbotokens live — {} files · {} · {}ms",
                view.files_watched,
                escape_terminal_text(&view.dirs),
                view.interval_ms,
            ),
            Color::Blue,
        ),
        String::new(),
        format!(
            "Today ({})   {} tok   {}",
            view.today,
            format_number(view.today_totals.total()),
            format_currency(view.today_totals.cost),
        ),
        format!(
            "{}  {} tok/min (5m)",
            color(shared, &view.burn_sparkline, Color::Green),
            format_rate(view.burn_rate),
        ),
    ];
    if let Some(banner) = view.alert_banner {
        lines.push(color(shared, banner, Color::Red));
    }
    lines.push(String::new());
    lines.push(section("Top models:"));
    let mut models = view
        .models
        .iter()
        .map(|(model, totals)| (model.clone(), totals.clone()))
        .collect::<Vec<_>>();
    models.sort_by_key(|entry| std::cmp::Reverse(entry.1.total()));
    let listed = models.len().min(MAX_MODELS);
    let listed_total = models[..listed]
        .iter()
        .map(|(_, totals)| totals.total())
        .sum::<u64>()
        .max(1);
    for (model, totals) in models.iter().take(listed) {
        let share = totals.total() as f64 / listed_total as f64;
        let filled = ((share * 10.0) as usize).min(10);
        let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
        lines.push(format!(
            "  {:<10}  {:>10} tok  {:>8}  {}  {:.0}%",
            truncate_to_width(&escape_terminal_text(short_model(model)), 10),
            format_number(totals.total()),
            format_currency(totals.cost),
            bar,
            share * 100.0,
        ));
    }
    pad_lines(&mut lines, MAX_MODELS.saturating_sub(listed));
    lines.push(String::new());
    lines.push(section("Active sessions:"));
    let now = utc_now().as_millis();
    for session in view.sessions.iter().take(MAX_SESSIONS) {
        let models = session
            .models
            .iter()
            .map(|model| short_model(model))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "  {:<8} {:<8} {:<18} {:>10} tok  {:>8}  {}",
            truncate_to_width(&escape_terminal_text(&session.project), 8),
            truncate_to_width(&escape_terminal_text(&session.session_id), 8),
            truncate_to_width(&escape_terminal_text(&models), 18),
            format_number(session.totals.total()),
            format_currency(session.totals.cost),
            color(
                shared,
                format!("{:>7}", ago(now.saturating_sub(session.last_activity_ms))),
                Color::Grey,
            ),
        ));
    }
    pad_lines(
        &mut lines,
        MAX_SESSIONS.saturating_sub(view.sessions.len().min(MAX_SESSIONS)),
    );
    lines.push(String::new());
    lines.push(section("Recent events:"));
    for event in view.recent.iter().rev().take(MAX_RECENT_EVENTS) {
        let timestamp = format_rfc3339_millis(TimestampMs::from_millis(event.timestamp_ms));
        lines.push(format!(
            "  {}  {}  {:>10} tok  {}",
            color(
                shared,
                timestamp.get(11..19).unwrap_or(&timestamp),
                Color::Grey
            ),
            color(
                shared,
                format!(
                    "{:<12}",
                    truncate_to_width(
                        &escape_terminal_text(short_model(
                            event.model.as_deref().unwrap_or("unknown")
                        )),
                        12,
                    )
                ),
                Color::Yellow,
            ),
            format_number(event.total_tokens()),
            color(shared, format!("${:.4}", event.cost), Color::Green),
        ));
    }
    pad_lines(
        &mut lines,
        MAX_RECENT_EVENTS.saturating_sub(view.recent.len().min(MAX_RECENT_EVENTS)),
    );
    lines
}

fn pad_lines(lines: &mut Vec<String>, count: usize) {
    lines.resize(lines.len() + count, String::new());
}

pub fn ago(elapsed_ms: i64) -> String {
    let seconds = elapsed_ms / 1000;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn fires_each_threshold_once_when_crossed() {
        let mut alerts = AlertState::new(AlertThresholds {
            cost: Some(1.0),
            tokens: Some(100),
        });

        assert!(alerts.check("2026-07-28", 0.5, 50).is_empty());
        let fired = alerts.check("2026-07-28", 1.5, 150);
        assert_eq!(fired.len(), 2);
        assert_eq!(fired[0].metric, AlertMetric::Cost);
        assert_eq!(fired[1].metric, AlertMetric::Tokens);
        // Edge-triggered: staying above the threshold fires nothing more.
        assert!(alerts.check("2026-07-28", 2.0, 200).is_empty());
    }

    #[test]
    fn usage_json_includes_token_counts_and_total() {
        let event = LiveEvent {
            timestamp_ms: 1_785_175_200_000,
            date: "2026-07-27".to_string(),
            project: Arc::from("webapp"),
            session_id: Arc::from("sess-1"),
            model: Some("claude-sonnet-4".to_string()),
            usage: TokenUsageRaw {
                input_tokens: 90,
                output_tokens: 50,
                cache_creation_input_tokens: 10,
                cache_read_input_tokens: 5,
                speed: None,
                cache_creation: None,
            },
            cost: 0.0123,
            agent: "claude",
        };

        assert_eq!(
            event.to_json(),
            json!({
                "type": "usage",
                "timestamp": "2026-07-27T18:00:00.000Z",
                "agent": "claude",
                "project": "webapp",
                "sessionId": "sess-1",
                "model": "claude-sonnet-4",
                "inputTokens": 90,
                "outputTokens": 50,
                "cacheCreationTokens": 10,
                "cacheReadTokens": 5,
                "totalTokens": 155,
                "cost": 0.0123,
            })
        );
    }

    pub(super) fn event_with_control_labels() -> LiveEvent {
        LiveEvent {
            timestamp_ms: 1_785_175_200_000,
            date: "2026-07-27".to_string(),
            project: Arc::from("p\nPROJECT"),
            session_id: Arc::from("s\nSESSION\t"),
            model: Some("m\nMODEL\x1b[2J\x1b]0;X\x07".to_string()),
            usage: TokenUsageRaw {
                input_tokens: 100,
                ..Default::default()
            },
            cost: 0.01,
            agent: "claude",
        }
    }

    #[test]
    fn totals_replace_on_corrections_and_rollover_and_heartbeat_while_idle() {
        let mut out = Vec::new();
        let mut book = LiveBook::new("2026-07-27".into());
        let mut burn = Burn::default();
        let mut stream = TotalsStream::new("claude", false);
        let event = event_with_control_labels();
        book.add_contribution(&event);
        stream.write(&mut out, &book, &mut burn).unwrap();
        stream.write(&mut out, &book, &mut burn).unwrap(); // idle, before heartbeat
        book.subtract_contribution(&event);
        stream.write(&mut out, &book, &mut burn).unwrap();
        book.today = "2026-07-28".to_string();
        stream.write(&mut out, &book, &mut burn).unwrap();
        stream.last.as_mut().unwrap().0 -= TOTALS_HEARTBEAT;
        stream.write(&mut out, &book, &mut burn).unwrap();
        let rows: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&out)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["type"], "totals");
        assert_eq!(rows[0]["agent"], "claude");
        assert_eq!(rows[0]["totalTokens"], 100);
        assert_eq!(rows[0]["cost"], 0.01);
        assert!(rows[0]["observedAt"].as_str().unwrap().ends_with('Z'));
        assert_eq!(rows[0]["tokensPerMinute"].as_f64(), Some(0.0));
        assert_eq!(rows[1]["totalTokens"], 0);
        assert_eq!(rows[2]["date"], "2026-07-28");
        assert_eq!(rows[3]["date"], "2026-07-28");
        for key in ["model", "project", "sessionId", "files"] {
            assert!(rows[0].get(key).is_none());
        }
    }

    #[test]
    fn totals_flag_zero_priced_usage_until_replaced_and_hide_it_in_no_cost_mode() {
        let mut book = LiveBook::new("2026-07-27".into());
        let mut burn = Burn::default();
        let mut event = event_with_control_labels();
        book.add_contribution(&event);
        event.cost = 0.0;
        book.add_contribution(&event);
        let row = |no_cost, book: &LiveBook, burn: &mut Burn| {
            let mut out = Vec::new();
            TotalsStream::new("claude", no_cost)
                .write(&mut out, book, burn)
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&out).unwrap()
        };
        let mixed = row(false, &book, &mut burn);
        assert_eq!(mixed["totalTokens"], 200);
        assert_eq!(mixed["cost"], 0.01);
        assert_eq!(mixed["zeroCostTokens"], 100);
        let hidden = row(true, &book, &mut burn);
        assert!(hidden.get("cost").is_none() && hidden.get("zeroCostTokens").is_none());
        book.subtract_contribution(&event);
        assert!(row(false, &book, &mut burn).get("zeroCostTokens").is_none());
    }

    #[test]
    fn totals_include_rate_and_respect_no_cost() {
        let mut out = Vec::new();
        let mut burn = Burn::default();
        burn.push(50);
        TotalsStream::new("codex", true)
            .write(&mut out, &LiveBook::default(), &mut burn)
            .unwrap();
        let record: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(record["tokensPerMinute"].as_f64(), Some(50.0));
        assert!(record.get("cost").is_none());
    }

    #[test]
    fn human_events_stay_on_one_line_and_json_keeps_original_labels() {
        let event = event_with_control_labels();
        let mut human = Vec::new();
        write_human_line(&mut human, &event).unwrap();
        let human = String::from_utf8(human).unwrap();
        assert_eq!(human.bytes().filter(|byte| *byte == b'\n').count(), 1);
        assert!(human.contains("m\\nMODEL\\u{1b}[2J\\u{1b}]0;X\\u{7}"));
        assert!(human.contains("p\\nPROJECT/s\\nSESSION\\t"));
        assert!(!human.trim_end_matches('\n').chars().any(char::is_control));

        let mut ndjson = Vec::new();
        write_json_line(&mut ndjson, &event.to_json()).unwrap();
        assert_eq!(ndjson.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert!(!ndjson.contains(&0x1b));
        let decoded: serde_json::Value = serde_json::from_slice(&ndjson).unwrap();
        assert_eq!(decoded["model"], event.model.as_deref().unwrap());
        assert_eq!(decoded["project"], event.project.as_ref());
        assert_eq!(decoded["sessionId"], event.session_id.as_ref());
    }

    #[test]
    fn dashboard_escapes_labels_before_layout_and_preserves_its_own_controls() {
        let event = event_with_control_labels();
        let totals = TokenTotals {
            input_tokens: 100,
            cost: 0.01,
            ..Default::default()
        };
        let recent = VecDeque::from([event.clone()]);
        let view = DashboardView {
            dirs: "dir\nnext\x1b[2J\x1b]0;X\x07".to_string(),
            interval_ms: 100,
            files_watched: 1,
            today: "2026-07-27",
            today_totals: &totals,
            burn_rate: 0.0,
            burn_sparkline: "▁▁▁".to_string(),
            models: vec![(event.model.clone().unwrap(), totals.clone())],
            sessions: vec![SessionView {
                project: event.project.to_string(),
                session_id: event.session_id.to_string(),
                models: vec![event.model.unwrap()],
                totals: totals.clone(),
                last_activity_ms: utc_now().as_millis(),
            }],
            recent: &recent,
            alert_banner: None,
        };
        let shared = SharedArgs {
            no_color: true,
            ..Default::default()
        };
        let mut dashboard = Dashboard::default();
        let mut first = Vec::new();
        dashboard.render(&shared, &view, &mut first).unwrap();
        let first = String::from_utf8(first).unwrap();
        assert!(first.contains("dir\\nnext"));
        assert_eq!(
            first.bytes().filter(|byte| *byte == b'\n').count(),
            dashboard.rendered_lines
        );
        assert!(first.lines().all(|line| line.starts_with("\x1b[2K")));
        assert!(!first.contains("\x1b[2J"));
        assert!(!first.contains("\x1b]"));
        assert!(!first.contains('\x07'));

        let mut second = Vec::new();
        dashboard.render(&shared, &view, &mut second).unwrap();
        let second = String::from_utf8(second).unwrap();
        assert!(second.starts_with(&format!("\x1b[{}A", dashboard.rendered_lines)));
        assert_eq!(
            second.bytes().filter(|byte| *byte == b'\n').count(),
            dashboard.rendered_lines
        );
    }

    #[test]
    fn alert_json_matches_the_webhook_payload_shape() {
        let alert = Alert {
            metric: AlertMetric::Tokens,
            threshold: 100.0,
            value: 145.0,
            date: "2026-07-28".to_string(),
        };

        assert_eq!(
            alert.to_json(),
            json!({
                "type": "alert",
                "metric": "tokens",
                "threshold": 100,
                "value": 145,
                "date": "2026-07-28",
            })
        );
    }

    #[test]
    fn renders_prometheus_text_with_all_families() {
        let metrics = LiveMetrics {
            input_tokens: 90,
            output_tokens: 50,
            cache_creation_tokens: 0,
            cache_read_tokens: 10,
            cost_usd: 0.0123,
            tokens_per_minute: 42.5,
            model_tokens: vec![("gpt-\"5\"".to_string(), 150)],
            sessions_active: 2,
            files_watched: 3,
        };

        let text = render_prometheus(&metrics);

        assert!(text.contains("turbotokens_tokens_total{kind=\"input\"} 90\n"));
        assert!(text.contains("turbotokens_tokens_total{kind=\"output\"} 50\n"));
        assert!(text.contains("turbotokens_tokens_total{kind=\"cache_creation\"} 0\n"));
        assert!(text.contains("turbotokens_tokens_total{kind=\"cache_read\"} 10\n"));
        assert!(text.contains("turbotokens_cost_usd_total 0.0123\n"));
        assert!(text.contains("turbotokens_tokens_per_minute 42.5\n"));
        assert!(text.contains("turbotokens_model_tokens_total{model=\"gpt-\\\"5\\\"\"} 150\n"));
        assert!(text.contains("turbotokens_sessions_active 2\n"));
        assert!(text.contains("turbotokens_files_watched 3\n"));
    }

    #[test]
    fn serves_the_latest_snapshot_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let server = MetricsServer::start(&addr.to_string()).unwrap();
        server.update(render_prometheus(&LiveMetrics {
            files_watched: 7,
            ..LiveMetrics::default()
        }));

        let mut response = String::new();
        std::net::TcpStream::connect(addr)
            .unwrap()
            .read_to_string(&mut response)
            .unwrap();

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("turbotokens_files_watched 7\n"));

        server.update(render_prometheus(&LiveMetrics {
            files_watched: 9,
            ..LiveMetrics::default()
        }));
        let mut response = String::new();
        std::net::TcpStream::connect(addr)
            .unwrap()
            .read_to_string(&mut response)
            .unwrap();
        assert!(response.contains("turbotokens_files_watched 9\n"));
    }

    #[test]
    fn a_stalled_metrics_reader_does_not_block_later_scrapes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let server = MetricsServer::start(&addr.to_string()).unwrap();
        server.update("x".repeat(32 * 1024 * 1024));

        let mut stalled = std::net::TcpStream::connect(addr).unwrap();
        stalled
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        // Seeing the first byte proves the server captured the large response.
        // Keep this connection open without draining its receive buffer.
        stalled.read_exact(&mut [0; 1]).unwrap();
        server.update("turbotokens_files_watched 9\n".to_string());

        let mut next = std::net::TcpStream::connect(addr).unwrap();
        next.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut response = String::new();
        next.read_to_string(&mut response).unwrap();
        assert!(response.contains("turbotokens_files_watched 9\n"));
    }

    #[test]
    fn tracks_sessions_active_within_the_activity_window() {
        let mut book = LiveBook::new("2026-07-28".to_string());
        let usage = TokenUsageRaw {
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            speed: None,
            cache_creation: None,
        };
        book.add_contribution(&LiveEvent {
            timestamp_ms: utc_now().as_millis(),
            date: "2026-07-28".to_string(),
            project: Arc::from("proj"),
            session_id: Arc::from("fresh"),
            model: None,
            usage,
            cost: 0.0,
            agent: "claude",
        });
        book.add_contribution(&LiveEvent {
            timestamp_ms: utc_now().as_millis() - ACTIVITY_WINDOW.as_millis() as i64 - 60_000,
            date: "2026-07-28".to_string(),
            project: Arc::from("proj"),
            session_id: Arc::from("stale"),
            model: None,
            usage,
            cost: 0.0,
            agent: "claude",
        });

        assert_eq!(book.sessions_active(), 1);
    }

    #[test]
    fn byte_cursor_retains_only_unfinished_input() {
        let mut cursor = ByteCursor::default();
        let mut file = vec![b'x'; 256 * 1024];
        file.push(b'\n');
        cursor.feed(&file, |line| assert_eq!(line.len(), 256 * 1024));
        assert_eq!(cursor.tail.capacity(), 0);
        let mut result = Vec::new();
        cursor.feed(&file[..file.len() - 1], |_| panic!("partial line"));
        cursor.feed(b"!\n\nab\np", |line| result.push(line.len()));
        assert_eq!(result, [256 * 1024 + 1, 0, 2]);
        assert_eq!(&cursor.tail, b"p");
        assert!(cursor.tail.capacity() < 1024);
        assert_eq!(cursor.position(), (file.len() * 2 + 6) as u64);
    }

    #[test]
    fn byte_cursor_buffers_a_partial_line() {
        let mut cursor = ByteCursor::default();
        let mut lines = Vec::new();
        cursor.feed(b"first\nsec", |line| lines.push(line.to_vec()));
        assert_eq!(lines, vec![b"first".to_vec()]);
        cursor.feed(b"ond\n", |line| lines.push(line.to_vec()));
        assert_eq!(lines, vec![b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(cursor.position(), "first\nsecond\n".len() as u64);
        assert!(cursor.tail.is_empty());
    }

    #[test]
    fn token_totals_add_and_subtract() {
        let mut running = TokenTotals::default();
        running.add(
            TokenUsageRaw {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: 2,
                cache_read_input_tokens: 1,
                speed: None,
                cache_creation: None,
            },
            0.5,
        );
        assert_eq!(running.total(), 18);
        running.subtract(
            TokenUsageRaw {
                input_tokens: 4,
                output_tokens: 1,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                speed: None,
                cache_creation: None,
            },
            0.25,
        );
        assert_eq!(
            running,
            TokenTotals {
                input_tokens: 6,
                output_tokens: 4,
                cache_creation_tokens: 2,
                cache_read_tokens: 1,
                cost: 0.25,
                zero_cost_tokens: 0,
                ..Default::default()
            }
        );
        assert_eq!(running.total(), 13);
    }

    #[test]
    fn shortens_model_ids_for_display() {
        assert_eq!(short_model("claude-sonnet-4-20250514"), "sonnet-4");
        assert_eq!(short_model("claude-opus-4-20250514"), "opus-4");
        assert_eq!(short_model("claude-haiku-4-5-20251001"), "haiku-4-5");
        assert_eq!(short_model("claude-sonnet-4"), "sonnet-4");
        assert_eq!(short_model("gpt-5.3-codex"), "gpt-5.3-codex");
        assert_eq!(short_model("gpt-5.3-codex-fast"), "gpt-5.3-codex-fast");
        assert_eq!(short_model("unknown"), "unknown");
    }

    #[test]
    fn formats_burn_rates_compactly() {
        assert_eq!(format_rate(0.0), "0");
        assert_eq!(format_rate(842.4), "842");
        assert_eq!(format_rate(999.4), "999");
        assert_eq!(format_rate(1_000.0), "1.0k");
        assert_eq!(format_rate(18_400.0), "18.4k");
        assert_eq!(format_rate(2_300_000.0), "2.3M");
    }

    #[test]
    fn late_backfill_and_future_data_cannot_spike_the_current_rate() {
        let now = utc_now().as_millis();
        let mut burn = Burn::default();
        burn.record(now - 91_000, 7000);
        burn.record(now + 600_000, 8000);
        assert_eq!(burn.rate(), 0.0);
        burn.record(now, 300);
        assert_eq!(burn.rate(), 300.0);
    }

    #[test]
    fn sparkline_is_all_flat_when_the_window_is_empty() {
        assert_eq!(Burn::default().sparkline(12), "▁▁▁▁▁▁▁▁▁▁▁▁");
    }

    #[test]
    fn sparkline_marks_a_single_spike_with_the_top_block() {
        let burn = &mut Burn::default();
        burn.push(1_000);

        assert_eq!(burn.sparkline(12), "▁▁▁▁▁▁▁▁▁▁▁█");
    }

    #[test]
    fn sparkline_is_uniform_when_buckets_are_even() {
        let now = Instant::now();
        let slot = ACTIVITY_WINDOW.as_secs_f64() / 12.0;
        let mut burn = Burn::default();
        for bucket in 0..12 {
            let age = Duration::from_secs_f64(
                ACTIVITY_WINDOW.as_secs_f64() - (bucket as f64 + 0.5) * slot,
            );
            burn.window.push_back((now - age, 100, None));
        }

        assert_eq!(burn.sparkline(12), "████████████");
    }

    #[test]
    fn formats_elapsed_activity() {
        assert_eq!(ago(5_000), "5s ago");
        assert_eq!(ago(120_000), "2m ago");
        assert_eq!(ago(7_200_000), "2h ago");
        assert_eq!(ago(172_800_000), "2d ago");
    }
}
