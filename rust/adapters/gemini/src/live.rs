use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime},
};

use serde_json::json;

use turbotokens_adapter_common::live::{
    Alert, AlertState, AlertThresholds, Burn, ByteCursor, Dashboard, DashboardView, LiveBook,
    LiveEvent, LiveMetrics, LiveOutput, MetricsServer, TokenTotals, TotalsStream, detect_output,
    map_stream_result, read_appended, write_human_line, write_json_line,
};

use crate::{
    PricingMap, Result, TimestampMs,
    cli::{CostMode, LiveArgs, SharedArgs},
    format_date_tz, format_rfc3339_millis, json_float, log_level, parse_tz, utc_now,
};

use super::{
    parser::{
        GeminiJsonlCursorState, GeminiUsageEvent, JsonParseOutcome, event_to_loaded,
        file_modified_timestamp, parse_json_content,
    },
    paths::{data_dirs, discover_log_files},
};

const WEBHOOK_TIMEOUT_SECONDS: u64 = 5;

type TokenSignature = [u64; 4];

/// Streams Gemini CLI token usage from discovered `session-*.json` (whole-file
/// rewritten per turn) and `session-*.jsonl` (append-only) files under
/// `GEMINI_DATA_DIR`, `GEMINI_CLI_HOME`, and `~/.gemini/tmp`.
pub fn run_live(args: &LiveArgs) -> Result<()> {
    let shared = &args.shared;
    let mut state = GeminiLiveState::new(
        shared,
        AlertThresholds {
            cost: args.alert_cost,
            tokens: args.alert_tokens,
        },
    );
    if args.insights {
        state.book.enable_insights();
    }
    let output_mode = detect_output(shared.json);
    let metrics_server = match &args.serve {
        Some(addr) => Some(MetricsServer::start(addr)?),
        None => None,
    };

    let mut events = Vec::new();
    let initial_files = discover_log_files()?;
    state.poll_all(&initial_files, &mut events);
    state.live = true;

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut dashboard = Dashboard::default();
    let mut totals = TotalsStream::new("gemini", shared.no_cost);
    let dirs = data_dirs();
    let startup = if args.totals {
        totals.write(&mut out, &state.book, &mut state.burn)
    } else {
        emit_startup(
            output_mode,
            shared,
            &mut state,
            &dirs,
            args.interval_ms,
            &events,
            &mut dashboard,
            &mut out,
        )
    };
    if !map_stream_result(startup)? {
        return Ok(());
    }
    if !deliver_alerts(
        output_mode,
        &state.check_alerts(),
        args.webhook.as_deref(),
        &mut state,
        &mut out,
    )? {
        return Ok(());
    }
    update_metrics(&metrics_server, &mut state);

    let interval = Duration::from_millis(args.interval_ms);
    loop {
        thread::sleep(interval);
        state.refresh_today();
        events.clear();
        let files = discover_log_files()?;
        state.poll_all(&files, &mut events);
        if !deliver_alerts(
            output_mode,
            &state.check_alerts(),
            args.webhook.as_deref(),
            &mut state,
            &mut out,
        )? {
            return Ok(());
        }
        let tick = if args.totals {
            totals.write(&mut out, &state.book, &mut state.burn)
        } else {
            emit_tick(
                output_mode,
                shared,
                &mut state,
                &dirs,
                args.interval_ms,
                &events,
                &mut dashboard,
                &mut out,
            )
        };
        if !map_stream_result(tick)? {
            return Ok(());
        }
        update_metrics(&metrics_server, &mut state);
    }
}

fn deliver_alerts(
    output_mode: LiveOutput,
    alerts: &[Alert],
    webhook: Option<&str>,
    state: &mut GeminiLiveState,
    out: &mut impl Write,
) -> Result<bool> {
    for alert in alerts {
        if let Some(url) = webhook {
            post_webhook(url, &alert.to_json());
        }
        match output_mode {
            LiveOutput::Json => eprintln!("{}", alert.to_json()),
            LiveOutput::Human => {
                if !map_stream_result(
                    writeln!(out, "{}", alert.banner()).and_then(|()| out.flush()),
                )? {
                    return Ok(false);
                }
            }
            LiveOutput::Dashboard => state.alert_banner = Some(alert.banner()),
        }
    }
    Ok(true)
}

fn post_webhook(url: &str, body: &serde_json::Value) {
    let result = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(WEBHOOK_TIMEOUT_SECONDS)))
        .build()
        .new_agent()
        .post(url)
        .header("Content-Type", "application/json")
        .send(body.to_string());
    if let Err(error) = result {
        eprintln!("turbotokens live: webhook POST to {url} failed: {error}");
    }
}

fn update_metrics(server: &Option<MetricsServer>, state: &mut GeminiLiveState) {
    if let Some(server) = server {
        server.update(turbotokens_adapter_common::live::render_prometheus(
            &state.live_metrics(),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_startup(
    output_mode: LiveOutput,
    shared: &SharedArgs,
    state: &mut GeminiLiveState,
    dirs: &[PathBuf],
    interval_ms: u64,
    events: &[LiveEvent],
    dashboard: &mut Dashboard,
    out: &mut impl Write,
) -> io::Result<()> {
    match output_mode {
        LiveOutput::Json => {
            write_json_line(out, &state.snapshot_json())?;
            for event in events {
                write_json_line(out, &event.to_json())?;
            }
        }
        LiveOutput::Human => {
            for event in events {
                write_human_line(out, event)?;
            }
        }
        LiveOutput::Dashboard => {
            dashboard.render(shared, &state.dashboard_view(dirs, interval_ms), out)?;
        }
    }
    out.flush()
}

#[allow(clippy::too_many_arguments)]
fn emit_tick(
    output_mode: LiveOutput,
    shared: &SharedArgs,
    state: &mut GeminiLiveState,
    dirs: &[PathBuf],
    interval_ms: u64,
    events: &[LiveEvent],
    dashboard: &mut Dashboard,
    out: &mut impl Write,
) -> io::Result<()> {
    match output_mode {
        LiveOutput::Json => {
            for event in events {
                write_json_line(out, &event.to_json())?;
            }
        }
        LiveOutput::Human => {
            for event in events {
                write_human_line(out, event)?;
            }
        }
        LiveOutput::Dashboard => {
            if dashboard.should_render(!events.is_empty()) {
                dashboard.render(shared, &state.dashboard_view(dirs, interval_ms), out)?;
            }
        }
    }
    out.flush()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    created: Option<SystemTime>,
}

impl FileIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            created: metadata.created().ok(),
        }
    }
}

struct TrackedEvent {
    id: u64,
    event: LiveEvent,
    /// Preserved fallback timestamp for turns without an explicit timestamp in
    /// the source JSON so later file rewrites do not mutate historical dates.
    first_seen_timestamp: TimestampMs,
}

#[derive(Default)]
struct JsonSessionFileState {
    stamp: Option<FileStamp>,
    /// Stable message or `stats:{model}` key -> tracked contribution.
    emitted_by_key: HashMap<String, TrackedEvent>,
    /// Positional anonymous turns (without `id` / `live_key`) -> tracked contribution.
    emitted_anonymous: Vec<TrackedEvent>,
}

struct JsonlSessionFileState {
    cursor: ByteCursor,
    identity: Option<FileIdentity>,
    parser: GeminiJsonlCursorState,
    /// Message ID -> tracked contribution.
    emitted_by_id: HashMap<String, TrackedEvent>,
    /// High-water multiplicity of anonymous turns `(timestamp_ms, signature)`.
    seen_anonymous: HashMap<(i64, TokenSignature), usize>,
    /// Multiplicity read from the current file since byte 0 (cleared on rewind).
    file_anonymous: HashMap<(i64, TokenSignature), usize>,
}

impl JsonlSessionFileState {
    fn new(path: &Path) -> Self {
        let identity = fs::metadata(path)
            .ok()
            .as_ref()
            .map(FileIdentity::from_metadata);
        Self {
            cursor: ByteCursor::default(),
            identity,
            parser: GeminiJsonlCursorState::new(path),
            emitted_by_id: HashMap::new(),
            seen_anonymous: HashMap::new(),
            file_anonymous: HashMap::new(),
        }
    }
}

struct GeminiLiveState {
    tz: Option<jiff::tz::TimeZone>,
    mode: CostMode,
    pricing: PricingMap,
    json_files: HashMap<PathBuf, JsonSessionFileState>,
    jsonl_files: HashMap<PathBuf, JsonlSessionFileState>,
    /// Cached metadata stamps for valid complete non-session `.json` files (such
    /// as `~/.gemini/tmp/<hash>/logs.json`) so they are not re-read every tick.
    ignored_json_stamps: HashMap<PathBuf, FileStamp>,
    next_event_id: u64,
    /// Events dated `>= self.book.today` retained for midnight rollover rebuilds.
    active_events: HashMap<u64, LiveEvent>,
    book: LiveBook,
    burn: Burn,
    alert_state: AlertState,
    alert_banner: Option<String>,
    live: bool,
}

impl GeminiLiveState {
    fn new(shared: &SharedArgs, thresholds: AlertThresholds) -> Self {
        let tz = parse_tz(shared.timezone.as_deref());
        let pricing = PricingMap::load_with_overrides(
            shared.offline,
            log_level() != Some(0),
            shared.pricing_overrides.iter(),
        );
        let today = format_date_tz(utc_now(), tz.as_ref());
        Self {
            tz,
            mode: shared.mode,
            pricing,
            json_files: HashMap::new(),
            jsonl_files: HashMap::new(),
            ignored_json_stamps: HashMap::new(),
            next_event_id: 1,
            active_events: HashMap::new(),
            book: LiveBook::new(today),
            burn: Burn::default(),
            alert_state: AlertState::new(thresholds),
            alert_banner: None,
            live: false,
        }
    }

    fn poll_all(&mut self, files: &[PathBuf], events: &mut Vec<LiveEvent>) {
        let active: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
        self.json_files
            .retain(|path, _| active.contains(path.as_path()));
        self.jsonl_files
            .retain(|path, _| active.contains(path.as_path()));
        self.ignored_json_stamps
            .retain(|path, _| active.contains(path.as_path()));
        for file in files {
            self.poll_path(file, events);
        }
    }

    fn poll_path(&mut self, path: &Path, events: &mut Vec<LiveEvent>) {
        let Ok(metadata) = fs::metadata(path) else {
            return;
        };
        if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
            self.poll_jsonl_file(path, &metadata, events);
        } else {
            self.poll_json_file(path, &metadata, events);
        }
    }

    fn poll_json_file(
        &mut self,
        path: &Path,
        metadata: &fs::Metadata,
        events: &mut Vec<LiveEvent>,
    ) {
        let stamp = FileStamp::from_metadata(metadata);
        if self
            .ignored_json_stamps
            .get(path)
            .is_some_and(|cached| cached == &stamp)
        {
            return;
        }
        if self
            .json_files
            .get(path)
            .is_some_and(|state| state.stamp.as_ref() == Some(&stamp))
        {
            return;
        }
        let Ok(content) = fs::read_to_string(path) else {
            return;
        };
        let fallback_timestamp = file_modified_timestamp(path);
        match parse_json_content(path, &content, fallback_timestamp) {
            JsonParseOutcome::Parsed(parsed) => {
                self.ignored_json_stamps.remove(path);
                self.apply_json_events(path, Some(stamp), parsed, events);
            }
            JsonParseOutcome::NonSession => {
                if let Some(previous) = self.json_files.remove(path) {
                    self.remove_json_file_contributions(previous);
                }
                self.ignored_json_stamps.insert(path.to_path_buf(), stamp);
            }
            // If Gemini CLI is mid-rewrite and JSON is temporarily truncated,
            // keep prior state and leave stamps unchanged so the next tick retries.
            JsonParseOutcome::Incomplete => {}
        }
    }

    fn remove_json_file_contributions(&mut self, state: JsonSessionFileState) {
        for (_, tracked) in state.emitted_by_key {
            self.remove_tracked_event(tracked.id, &tracked.event);
        }
        for tracked in state.emitted_anonymous {
            self.remove_tracked_event(tracked.id, &tracked.event);
        }
    }

    fn apply_json_events(
        &mut self,
        path: &Path,
        stamp: Option<FileStamp>,
        parsed: Vec<GeminiUsageEvent>,
        events: &mut Vec<LiveEvent>,
    ) {
        let mut state = self.json_files.remove(path).unwrap_or_default();
        state.stamp = stamp;

        let mut seen_keys = HashSet::new();
        let mut anon_count = 0usize;
        for mut usage_event in parsed {
            let stable_key = usage_event
                .live_key
                .clone()
                .or_else(|| usage_event.message_id.clone());
            if let Some(key) = stable_key {
                seen_keys.insert(key.clone());
                if !usage_event.has_explicit_timestamp
                    && let Some(existing) = state.emitted_by_key.get(&key)
                {
                    usage_event.timestamp = existing.first_seen_timestamp;
                    usage_event.timestamp_text =
                        format_rfc3339_millis(existing.first_seen_timestamp);
                }
                let first_seen_timestamp = usage_event.timestamp;
                let live_event = self.usage_event_to_live(usage_event);
                if let Some(existing) = state.emitted_by_key.get_mut(&key) {
                    existing.event =
                        self.replace_tracked_event(existing.id, &existing.event, live_event);
                } else {
                    let (id, stored) = self.push_new_event(live_event, events);
                    state.emitted_by_key.insert(
                        key,
                        TrackedEvent {
                            id,
                            event: stored,
                            first_seen_timestamp,
                        },
                    );
                }
            } else {
                let idx = anon_count;
                anon_count += 1;
                if !usage_event.has_explicit_timestamp
                    && let Some(existing) = state.emitted_anonymous.get(idx)
                {
                    usage_event.timestamp = existing.first_seen_timestamp;
                    usage_event.timestamp_text =
                        format_rfc3339_millis(existing.first_seen_timestamp);
                }
                let first_seen_timestamp = usage_event.timestamp;
                let live_event = self.usage_event_to_live(usage_event);
                if let Some(existing) = state.emitted_anonymous.get_mut(idx) {
                    existing.event =
                        self.replace_tracked_event(existing.id, &existing.event, live_event);
                } else {
                    let (id, stored) = self.push_new_event(live_event, events);
                    state.emitted_anonymous.push(TrackedEvent {
                        id,
                        event: stored,
                        first_seen_timestamp,
                    });
                }
            }
        }

        // Subtract contributions for any turns removed by a whole-file shrink or replacement.
        let removed_keys: Vec<String> = state
            .emitted_by_key
            .keys()
            .filter(|key| !seen_keys.contains(*key))
            .cloned()
            .collect();
        for key in removed_keys {
            if let Some(removed) = state.emitted_by_key.remove(&key) {
                self.remove_tracked_event(removed.id, &removed.event);
            }
        }
        if anon_count < state.emitted_anonymous.len() {
            for removed in state.emitted_anonymous.drain(anon_count..) {
                self.remove_tracked_event(removed.id, &removed.event);
            }
        }

        self.json_files.insert(path.to_path_buf(), state);
    }

    fn poll_jsonl_file(
        &mut self,
        path: &Path,
        metadata: &fs::Metadata,
        events: &mut Vec<LiveEvent>,
    ) {
        let size = metadata.len();
        let identity = FileIdentity::from_metadata(metadata);
        let position = self
            .jsonl_files
            .get(path)
            .map(|file| file.cursor.position());
        let replaced = self.jsonl_files.get(path).is_some_and(|file| {
            file.identity
                .as_ref()
                .is_some_and(|previous| previous != &identity)
        });
        match position {
            None => {
                if let Ok(bytes) = fs::read(path) {
                    self.feed_jsonl_bytes(path, &bytes, events);
                    if let Some(file) = self.jsonl_files.get_mut(path) {
                        file.identity = Some(identity);
                    }
                }
            }
            Some(position) if replaced || size < position => {
                if let Ok(bytes) = fs::read(path) {
                    if let Some(file) = self.jsonl_files.get_mut(path) {
                        file.cursor = ByteCursor::default();
                        file.identity = Some(identity);
                        file.parser = GeminiJsonlCursorState::new(path);
                        file.file_anonymous.clear();
                    }
                    self.feed_jsonl_bytes(path, &bytes, events);
                }
            }
            Some(position) if size > position => {
                if let Some(bytes) = read_appended(path, position) {
                    self.feed_jsonl_bytes(path, &bytes, events);
                }
            }
            _ => {}
        }
    }

    fn feed_jsonl_bytes(&mut self, path: &Path, bytes: &[u8], events: &mut Vec<LiveEvent>) {
        let mut parsed = Vec::new();
        {
            let file = self
                .jsonl_files
                .entry(path.to_path_buf())
                .or_insert_with(|| JsonlSessionFileState::new(path));
            let JsonlSessionFileState { cursor, parser, .. } = file;
            cursor.feed(bytes, |line| {
                parsed.extend(parser.parse_line(line));
            });
        }
        let mut state = self
            .jsonl_files
            .remove(path)
            .unwrap_or_else(|| JsonlSessionFileState::new(path));
        for usage_event in parsed {
            let message_id = usage_event.message_id.clone();
            let first_seen_timestamp = usage_event.timestamp;
            let live_event = self.usage_event_to_live(usage_event);
            if let Some(id) = message_id {
                if let Some(existing) = state.emitted_by_id.get_mut(&id) {
                    existing.event =
                        self.replace_tracked_event(existing.id, &existing.event, live_event);
                } else {
                    let (event_id, stored) = self.push_new_event(live_event, events);
                    state.emitted_by_id.insert(
                        id,
                        TrackedEvent {
                            id: event_id,
                            event: stored,
                            first_seen_timestamp,
                        },
                    );
                }
            } else {
                let sig: TokenSignature = [
                    live_event.usage.input_tokens,
                    live_event.usage.cache_creation_input_tokens,
                    live_event.usage.cache_read_input_tokens,
                    live_event.usage.output_tokens,
                ];
                let anon_key = (live_event.timestamp_ms, sig);
                let file_count = state.file_anonymous.entry(anon_key).or_default();
                *file_count += 1;
                let seen = state.seen_anonymous.entry(anon_key).or_default();
                if *file_count > *seen {
                    *seen = *file_count;
                    let _ = self.push_new_event(live_event, events);
                }
            }
        }
        self.jsonl_files.insert(path.to_path_buf(), state);
    }

    fn usage_event_to_live(&self, event: GeminiUsageEvent) -> LiveEvent {
        let loaded = event_to_loaded(event, self.tz.as_ref(), self.mode, &self.pricing);
        let mut usage = loaded.data.message.usage;
        // Fold Gemini thoughts/reasoning into output_tokens so live totalTokens
        // and dashboard burn match report totals without double-counting cached input.
        usage.output_tokens = usage
            .output_tokens
            .saturating_add(loaded.extra_total_tokens);
        LiveEvent {
            timestamp_ms: loaded.timestamp.as_millis(),
            date: loaded.date,
            project: loaded.project,
            session_id: loaded.session_id,
            model: loaded.model,
            usage,
            cost: loaded.cost,
            agent: "gemini",
        }
    }

    fn push_new_event(
        &mut self,
        live_event: LiveEvent,
        events: &mut Vec<LiveEvent>,
    ) -> (u64, LiveEvent) {
        let id = self.next_event_id;
        self.next_event_id = self.next_event_id.saturating_add(1);
        self.book.add_contribution(&live_event);
        if self.live {
            self.burn
                .record(live_event.timestamp_ms, live_event.total_tokens());
        }
        self.book.push_recent(live_event.clone());
        if live_event.date >= self.book.today {
            self.active_events.insert(id, live_event.clone());
        }
        events.push(live_event.clone());
        (id, live_event)
    }

    fn replace_tracked_event(
        &mut self,
        id: u64,
        previous: &LiveEvent,
        replacement: LiveEvent,
    ) -> LiveEvent {
        if previous == &replacement {
            return replacement;
        }
        self.book.subtract_contribution(previous);
        self.book.add_contribution(&replacement);
        if self.live {
            self.burn.record(
                replacement.timestamp_ms,
                replacement
                    .total_tokens()
                    .saturating_sub(previous.total_tokens()),
            );
        }
        if replacement.date >= self.book.today {
            self.active_events.insert(id, replacement.clone());
        } else {
            self.active_events.remove(&id);
        }
        replacement
    }

    fn remove_tracked_event(&mut self, id: u64, previous: &LiveEvent) {
        self.book.subtract_contribution(previous);
        self.active_events.remove(&id);
    }

    fn files_watched(&self) -> usize {
        self.json_files.len() + self.jsonl_files.len()
    }

    fn check_alerts(&mut self) -> Vec<Alert> {
        self.alert_state.check(
            &self.book.today,
            self.book.today_totals.cost,
            self.book.today_totals.total(),
        )
    }

    fn live_metrics(&mut self) -> LiveMetrics {
        LiveMetrics {
            input_tokens: self.book.today_totals.input_tokens,
            output_tokens: self.book.today_totals.output_tokens,
            cache_creation_tokens: self.book.today_totals.cache_creation_tokens,
            cache_read_tokens: self.book.today_totals.cache_read_tokens,
            cost_usd: self.book.today_totals.cost,
            tokens_per_minute: self.burn.rate(),
            model_tokens: self
                .book
                .model_totals
                .iter()
                .map(|(model, totals)| (model.clone(), totals.total()))
                .collect(),
            sessions_active: self.book.sessions_active(),
            files_watched: self.files_watched() as u64,
        }
    }

    fn dashboard_view(&mut self, dirs: &[PathBuf], interval_ms: u64) -> DashboardView<'_> {
        let burn_sparkline = self.burn.sparkline(12);
        let burn_rate = self.burn.rate();
        DashboardView {
            dirs: dirs
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            interval_ms,
            files_watched: self.files_watched(),
            today: &self.book.today,
            today_totals: &self.book.today_totals,
            burn_rate,
            burn_sparkline,
            models: self
                .book
                .model_totals
                .iter()
                .map(|(model, totals)| (model.clone(), totals.clone()))
                .collect(),
            sessions: self.book.session_views(),
            recent: &self.book.recent,
            alert_banner: self.alert_banner.as_deref(),
        }
    }

    fn refresh_today(&mut self) {
        let today = format_date_tz(utc_now(), self.tz.as_ref());
        if today == self.book.today {
            return;
        }
        self.active_events.retain(|_, event| event.date >= today);
        let mut today_totals = TokenTotals::default();
        let mut model_totals = crate::fast::FxHashMap::<String, TokenTotals>::default();
        for event in self.active_events.values() {
            if event.date != today {
                continue;
            }
            today_totals.add(event.usage, event.cost);
            if let Some(model) = &event.model {
                model_totals
                    .entry(model.clone())
                    .or_default()
                    .add(event.usage, event.cost);
            }
        }
        self.book.today = today;
        self.book.today_totals = today_totals;
        self.book.model_totals = model_totals;
    }

    fn snapshot_json(&self) -> serde_json::Value {
        json!({
            "type": "snapshot",
            "agent": "gemini",
            "date": self.book.today,
            "files": self.files_watched(),
            "inputTokens": self.book.today_totals.input_tokens,
            "outputTokens": self.book.today_totals.output_tokens,
            "cacheCreationTokens": self.book.today_totals.cache_creation_tokens,
            "cacheReadTokens": self.book.today_totals.cache_read_tokens,
            "totalTokens": self.book.today_totals.total(),
            "cost": json_float(self.book.today_totals.cost),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use turbotokens_test_support::fs_fixture;

    use super::*;

    fn live_state() -> GeminiLiveState {
        let mut state = GeminiLiveState::new(
            &SharedArgs {
                mode: CostMode::Calculate,
                timezone: Some("UTC".to_string()),
                offline: true,
                ..SharedArgs::default()
            },
            AlertThresholds::default(),
        );
        state.book.today = "2026-12-08".to_string();
        state
    }

    #[test]
    fn emits_only_new_turns_when_whole_file_session_json_grows_without_double_counting_cached() {
        let initial = json!({
            "sessionId": "session-json-1",
            "startTime": "2026-12-08T01:00:00.000Z",
            "messages": [
                {"id": "u1", "type": "user", "content": "hi"},
                {
                    "id": "g1",
                    "type": "gemini",
                    "timestamp": "2026-12-08T01:00:05.000Z",
                    "model": "gemini-3.8-flash",
                    "tokens": {
                        "input": 15_327,
                        "output": 23,
                        "cached": 11_526,
                        "thoughts": 919,
                        "tool": 7,
                        "total": 16_276
                    }
                }
            ]
        });
        let fixture = fs_fixture!({
            "project/chats/session-1.json": initial.to_string(),
        });
        let path = fixture.path("project/chats/session-1.json");
        let mut state = live_state();
        let mut events = Vec::new();

        state.poll_path(&path, &mut events);
        state.live = true;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].agent, "gemini");
        assert_eq!(events[0].project.as_ref(), "gemini");
        assert_eq!(events[0].session_id.as_ref(), "session-json-1");
        assert_eq!(events[0].model.as_deref(), Some("gemini-3.8-flash"));
        // 15_327 - 11_526 + 7 = 3_808 non-cached input, 11_526 cache read, 23 + 919 output.
        assert_eq!(events[0].usage.input_tokens, 3_808);
        assert_eq!(events[0].usage.cache_read_input_tokens, 11_526);
        assert_eq!(events[0].usage.output_tokens, 23 + 919);
        assert_eq!(events[0].total_tokens(), 16_276);
        assert!(events[0].cost > 0.0);
        assert_eq!(state.snapshot_json()["agent"], "gemini");

        // Re-polling unchanged file emits nothing.
        events.clear();
        state.poll_path(&path, &mut events);
        assert!(events.is_empty());

        // Simulate a brief mid-write truncated JSON: state stays intact, nothing emitted.
        fs::write(&path, "{\"sessionId\":\"session-json-1\",\"messages\":[").unwrap();
        state.poll_path(&path, &mut events);
        assert!(events.is_empty());

        // Rewrite whole session file with a second turn appended.
        let grown = json!({
            "sessionId": "session-json-1",
            "startTime": "2026-12-08T01:00:00.000Z",
            "messages": [
                {"id": "u1", "type": "user", "content": "hi"},
                {
                    "id": "g1",
                    "type": "gemini",
                    "timestamp": "2026-12-08T01:00:05.000Z",
                    "model": "gemini-3.8-flash",
                    "tokens": {
                        "input": 15_327,
                        "output": 23,
                        "cached": 11_526,
                        "thoughts": 919,
                        "tool": 7,
                        "total": 16_276
                    }
                },
                {"id": "u2", "type": "user", "content": "next"},
                {
                    "id": "g2",
                    "type": "gemini",
                    "timestamp": "2026-12-08T01:01:00.000Z",
                    "model": "gemini-3.8-flash",
                    "tokens": {
                        "input": 500,
                        "output": 100,
                        "cached": 200,
                        "thoughts": 50,
                        "tool": 0,
                        "total": 650
                    }
                }
            ]
        });
        fs::write(&path, grown.to_string()).unwrap();
        state.poll_path(&path, &mut events);

        // Only turn 2 is emitted; turn 1 is never re-emitted.
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 300);
        assert_eq!(events[0].usage.cache_read_input_tokens, 200);
        assert_eq!(events[0].usage.output_tokens, 150);
        assert_eq!(events[0].total_tokens(), 650);
        assert_eq!(state.book.today_totals.total(), 16_276 + 650);
    }

    #[test]
    fn tracks_whole_file_json_sessions_without_message_ids_positionally() {
        let v1 = json!({
            "sessionId": "anon-json",
            "messages": [
                {
                    "type": "gemini",
                    "timestamp": "2026-12-08T02:00:00.000Z",
                    "model": "gemini-3-flash-preview",
                    "tokens": {"input": 100, "output": 20, "cached": 0, "total": 120}
                }
            ]
        });
        let fixture = fs_fixture!({
            "chats/session-anon.json": v1.to_string(),
        });
        let path = fixture.path("chats/session-anon.json");
        let mut state = live_state();
        let mut events = Vec::new();

        state.poll_path(&path, &mut events);
        state.live = true;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total_tokens(), 120);

        let v2 = json!({
            "sessionId": "anon-json",
            "messages": [
                {
                    "type": "gemini",
                    "timestamp": "2026-12-08T02:00:00.000Z",
                    "model": "gemini-3-flash-preview",
                    "tokens": {"input": 100, "output": 20, "cached": 0, "total": 120}
                },
                {
                    "type": "gemini",
                    "timestamp": "2026-12-08T02:00:10.000Z",
                    "model": "gemini-3-flash-preview",
                    "tokens": {"input": 200, "output": 50, "cached": 50, "total": 250}
                }
            ]
        });
        fs::write(&path, v2.to_string()).unwrap();
        events.clear();
        state.poll_path(&path, &mut events);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 150);
        assert_eq!(events[0].usage.cache_read_input_tokens, 50);
        assert_eq!(events[0].usage.output_tokens, 50);
        assert_eq!(state.book.today_totals.total(), 120 + 250);
    }

    #[test]
    fn tails_jsonl_appends_buffers_partial_lines_and_deduplicates_id_updates() {
        let line1 = r#"{"sessionId":"session-jsonl-1","startTime":"2026-12-08T03:00:00.000Z"}"#;
        let line2 = r#"{"id":"m1","timestamp":"2026-12-08T03:00:05.000Z","type":"gemini","model":"gemini-3.8-flash","tokens":{"input":1000,"output":50,"cached":400,"thoughts":10,"total":1060}}"#;
        let fixture = fs_fixture!({
            "chats/session-1.jsonl": format!("{line1}\n{line2}\n"),
        });
        let path = fixture.path("chats/session-1.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();

        state.poll_path(&path, &mut events);
        state.live = true;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id.as_ref(), "session-jsonl-1");
        assert_eq!(events[0].usage.input_tokens, 600);
        assert_eq!(events[0].usage.cache_read_input_tokens, 400);
        assert_eq!(events[0].usage.output_tokens, 60);
        assert_eq!(state.book.today_totals.total(), 1_060);

        // Append an updated revision for `m1` (finalized output tokens) AND a new turn `m2` split across writes.
        let line2_updated = r#"{"id":"m1","timestamp":"2026-12-08T03:00:06.000Z","type":"gemini","model":"gemini-3.8-flash","tokens":{"input":1000,"output":150,"cached":400,"thoughts":10,"total":1160}}"#;
        let line3 = r#"{"id":"m2","timestamp":"2026-12-08T03:00:15.000Z","type":"gemini","model":"gemini-3.8-flash","tokens":{"input":500,"output":40,"cached":200,"thoughts":0,"total":540}}"#;
        let split = line3.len() / 2;
        {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "{line2_updated}").unwrap();
            file.write_all(&line3.as_bytes()[..split]).unwrap();
        }
        events.clear();
        state.poll_path(&path, &mut events);
        // `m1` update adjusts totals cleanly without emitting a duplicate line; partial `m2` waits.
        assert!(events.is_empty());
        assert_eq!(state.book.today_totals.total(), 1_160);

        {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "{}", &line3[split..]).unwrap();
        }
        state.poll_path(&path, &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 300);
        assert_eq!(events[0].usage.cache_read_input_tokens, 200);
        assert_eq!(events[0].usage.output_tokens, 40);
        assert_eq!(state.book.today_totals.total(), 1_160 + 540);
    }

    #[test]
    fn fires_threshold_alert_once_on_gemini_live() {
        let mut state = live_state();
        state.alert_state = AlertState::new(AlertThresholds {
            cost: None,
            tokens: Some(500),
        });
        let mut events = Vec::new();
        state.feed_jsonl_bytes(
            Path::new("/tmp/gemini/chats/session-alert.jsonl"),
            b"{\"id\":\"m1\",\"timestamp\":\"2026-12-08T04:00:00.000Z\",\"type\":\"gemini\",\"model\":\"gemini-3.8-flash\",\"tokens\":{\"input\":600,\"output\":100,\"cached\":0,\"total\":700}}\n",
            &mut events,
        );

        let fired = state.check_alerts();
        assert_eq!(fired.len(), 1);
        assert_eq!(
            fired[0].metric,
            turbotokens_adapter_common::live::AlertMetric::Tokens
        );
        assert_eq!(fired[0].value, 700.0);
        assert!(state.check_alerts().is_empty());
    }

    #[test]
    fn caches_non_session_json_array_logs_without_counting_as_watched_or_rereading() {
        let fixture = fs_fixture!({
            "project/logs.json": r#"[{"sessionId":"s1","message":"hello","timestamp":"2026-12-08T01:00:00Z"}]"#,
            "project/settings.json": r#"{"theme":"dark","telemetry":false}"#,
        });
        let logs = fixture.path("project/logs.json");
        let settings = fixture.path("project/settings.json");
        let mut state = live_state();
        let mut events = Vec::new();

        state.poll_all(&[logs.clone(), settings.clone()], &mut events);
        assert!(events.is_empty());
        assert_eq!(state.files_watched(), 0);
        assert!(state.ignored_json_stamps.contains_key(&logs));
        assert!(state.ignored_json_stamps.contains_key(&settings));

        // Polling again keeps stamps cached and skips re-parsing; removing files prunes the map.
        state.poll_all(&[logs.clone(), settings.clone()], &mut events);
        assert_eq!(state.ignored_json_stamps.len(), 2);
        state.poll_all(&[], &mut events);
        assert!(state.ignored_json_stamps.is_empty());
    }

    #[test]
    fn tracks_stats_models_by_stable_key_across_new_alphabetically_earlier_models() {
        let v1 = json!({
            "sessionId": "stats-session",
            "timestamp": "2026-12-08T02:00:00.000Z",
            "stats": {
                "models": {
                    "gemini-3-flash-preview": {
                        "tokens": {"input": 1_000, "output": 100, "cached": 200}
                    }
                }
            }
        });
        let fixture = fs_fixture!({
            "chats/session-stats.json": v1.to_string(),
        });
        let path = fixture.path("chats/session-stats.json");
        let mut state = live_state();
        let mut events = Vec::new();

        state.poll_path(&path, &mut events);
        state.live = true;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model.as_deref(), Some("gemini-3-flash-preview"));
        assert_eq!(state.book.today_totals.total(), 1_100);

        // Add `gemini-2.5-pro` (sorts BEFORE `gemini-3-flash-preview`) and grow
        // `gemini-3-flash-preview` simultaneously.
        let v2 = json!({
            "sessionId": "stats-session",
            "timestamp": "2026-12-08T02:01:00.000Z",
            "stats": {
                "models": {
                    "gemini-2.5-pro": {
                        "tokens": {"input": 500, "output": 50, "cached": 0}
                    },
                    "gemini-3-flash-preview": {
                        "tokens": {"input": 1_200, "output": 150, "cached": 200}
                    }
                }
            }
        });
        fs::write(&path, v2.to_string()).unwrap();
        events.clear();
        state.poll_path(&path, &mut events);

        // Only the newly introduced `gemini-2.5-pro` is emitted as a new event;
        // `gemini-3-flash-preview` updates in place in the book.
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(state.book.today_totals.total(), 550 + 1_350);
    }

    #[test]
    fn subtracts_removed_turns_on_json_shrink_and_preserves_fallback_timestamp() {
        let v1 = json!({
            "sessionId": "shrink-session",
            "messages": [
                {
                    "id": "g1",
                    "type": "gemini",
                    "model": "gemini-3.8-flash",
                    "tokens": {"input": 100, "output": 20, "cached": 0, "total": 120}
                },
                {
                    "id": "g2",
                    "type": "gemini",
                    "model": "gemini-3.8-flash",
                    "tokens": {"input": 200, "output": 30, "cached": 0, "total": 230}
                }
            ]
        });
        let fixture = fs_fixture!({
            "chats/session-shrink.json": v1.to_string(),
        });
        let path = fixture.path("chats/session-shrink.json");
        let mut state = live_state();
        let mut events = Vec::new();

        // Set today to match the file's modified date so totals populate cleanly.
        let initial_mtime = file_modified_timestamp(&path);
        state.book.today = format_date_tz(initial_mtime, state.tz.as_ref());

        state.poll_path(&path, &mut events);
        state.live = true;
        assert_eq!(events.len(), 2);
        assert_eq!(state.book.today_totals.total(), 350);
        let original_g1_ts = events[0].timestamp_ms;

        // Rewrite with g2 removed and different length/mtime: g1 keeps original
        // first-seen timestamp and g2 is subtracted cleanly from today_totals.
        let v2 = json!({
            "sessionId": "shrink-session",
            "messages": [
                {
                    "id": "g1",
                    "type": "gemini",
                    "model": "gemini-3.8-flash",
                    "tokens": {"input": 100, "output": 20, "cached": 0, "total": 120}
                }
            ]
        });
        fs::write(&path, v2.to_string()).unwrap();
        events.clear();
        state.poll_path(&path, &mut events);

        assert!(events.is_empty());
        assert_eq!(state.book.today_totals.total(), 120);
        let tracked_g1 = &state.json_files[&path].emitted_by_key["g1"];
        assert_eq!(tracked_g1.event.timestamp_ms, original_g1_ts);

        // Even if the file's fallback mtime jumps to a future day (+24h), g1 must
        // keep its first-seen timestamp and must not disappear from today's totals.
        let future_mtime =
            TimestampMs::from_millis(initial_mtime.as_millis().saturating_add(86_400_000));
        let JsonParseOutcome::Parsed(parsed_future) =
            parse_json_content(&path, &v2.to_string(), future_mtime)
        else {
            panic!("expected parsed json");
        };
        state.apply_json_events(&path, None, parsed_future, &mut events);
        assert!(events.is_empty());
        assert_eq!(state.book.today_totals.total(), 120);
        assert_eq!(
            state.json_files[&path].emitted_by_key["g1"]
                .event
                .timestamp_ms,
            original_g1_ts
        );
    }

    #[test]
    fn handles_jsonl_atomic_replacement_and_anonymous_replay_by_signature() {
        let turn1 = r#"{"timestamp":"2026-12-08T03:00:00.000Z","type":"gemini","model":"gemini-3.8-flash","tokens":{"input":100,"output":20,"cached":0,"total":120}}"#;
        let turn2 = r#"{"timestamp":"2026-12-08T03:00:05.000Z","type":"gemini","model":"gemini-3.8-flash","tokens":{"input":200,"output":40,"cached":0,"total":240}}"#;
        let fixture = fs_fixture!({
            "chats/session-anon.jsonl": format!("{turn1}\n"),
        });
        let path = fixture.path("chats/session-anon.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();

        state.poll_path(&path, &mut events);
        state.live = true;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total_tokens(), 120);

        // Atomically replace with a brand new inode containing ONLY turn2 (different
        // timestamp/tokens, same byte length as turn1!): FileIdentity triggers rewind,
        // and signature-based anonymous dedup emits turn2 instead of skipping it!
        let staging = fixture.path("chats/session-anon.tmp");
        fs::write(&staging, format!("{turn2}\n")).unwrap();
        fs::rename(&staging, &path).unwrap();

        events.clear();
        state.poll_path(&path, &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total_tokens(), 240);

        // Re-replacing with turn1 + turn2 emits nothing (both signatures already seen).
        fs::write(&staging, format!("{turn1}\n{turn2}\n")).unwrap();
        fs::rename(&staging, &path).unwrap();
        events.clear();
        state.poll_path(&path, &mut events);
        assert!(events.is_empty());
    }

    #[test]
    fn deliver_alerts_returns_false_on_broken_pipe() {
        struct BrokenPipeWriter;
        impl io::Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut state = live_state();
        let alert = Alert {
            metric: turbotokens_adapter_common::live::AlertMetric::Tokens,
            date: "2026-12-08".to_string(),
            threshold: 100.0,
            value: 200.0,
        };
        let mut out = BrokenPipeWriter;
        let keep_going =
            deliver_alerts(LiveOutput::Human, &[alert], None, &mut state, &mut out).unwrap();
        assert!(!keep_going);
    }
}
