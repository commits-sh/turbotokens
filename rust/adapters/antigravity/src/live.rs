use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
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
    format_date_tz, json_float, log_level, parse_tz, utc_now,
};

use super::{
    loader::{AnonymousHistory, EventIndex, deduplicate_events},
    parser::{
        AntigravityUsageEvent, DEFAULT_MODEL, DbModelResolver, TranscriptKeys, event_to_loaded,
        file_modified_timestamp, is_unresolved_model_name, parse_sqlite_file,
        parse_transcript_line, placeholder_fallback, transcript_event,
    },
    paths::{
        conversation_db_paths, data_dirs, sibling_db_path_for_transcript, transcript_paths,
        transcript_session_id,
    },
};

const WEBHOOK_TIMEOUT_SECONDS: u64 = 5;

type TokenSignature = [u64; 4];

struct DbAlias {
    key: String,
    // A counter-only match is provisional. Do not union unrelated strong
    // IDs when an enriched copy of the same step arrives later.
    pending: Option<AntigravityUsageEvent>,
}

fn signature(event: &AntigravityUsageEvent) -> TokenSignature {
    [
        event.input_tokens,
        event.cache_creation_tokens,
        event.cache_read_tokens,
        event.total_output_tokens,
    ]
}

/// Streams Antigravity (`agy`) token usage in real time by tailing
/// `brain/*/.system_generated/logs/transcript.jsonl` incrementally across all
/// discovered Antigravity roots while seeding and polling SQLite conversation
/// `.db` files for conversations that do not emit token-bearing transcripts.
pub fn run_live(args: &LiveArgs) -> Result<()> {
    let shared = &args.shared;
    let mut state = AntigravityLiveState::new(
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
    let initial_transcripts = transcript_paths()?;
    let initial_dbs = conversation_db_paths()?;
    state.seed(&initial_transcripts, &initial_dbs, &mut events);
    state.live = true;

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut dashboard = Dashboard::default();
    let mut totals = TotalsStream::new("antigravity", shared.no_cost);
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
        let transcripts = transcript_paths()?;
        let dbs = conversation_db_paths()?;
        state.poll_all(&transcripts, &dbs, &mut events);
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
    state: &mut AntigravityLiveState,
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

fn update_metrics(server: &Option<MetricsServer>, state: &mut AntigravityLiveState) {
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
    state: &mut AntigravityLiveState,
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
    state: &mut AntigravityLiveState,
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
struct DbStamp {
    db_modified: Option<SystemTime>,
    db_len: u64,
    wal_modified: Option<SystemTime>,
    wal_len: u64,
}

impl DbStamp {
    fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let wal_path = wal_path_for_db(path);
        let wal_meta = fs::metadata(&wal_path).ok();
        Some(Self {
            db_modified: meta.modified().ok(),
            db_len: meta.len(),
            wal_modified: wal_meta.as_ref().and_then(|meta| meta.modified().ok()),
            wal_len: wal_meta.map(|meta| meta.len()).unwrap_or(0),
        })
    }
}

fn wal_path_for_db(path: &Path) -> PathBuf {
    let mut raw = OsString::from(path.as_os_str());
    raw.push("-wal");
    PathBuf::from(raw)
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

struct TranscriptFileState {
    cursor: ByteCursor,
    identity: Option<FileIdentity>,
    session_id: String,
    fallback_timestamp: TimestampMs,
    last_model: Option<String>,
    db_resolver: Option<DbModelResolver>,
    db_resolver_stamp: Option<DbStamp>,
    /// Multiplicity of each anonymous `(timestamp_ms, signature)` key read from
    /// this file since byte 0 (reset on truncation or atomic replacement).
    file_anonymous: HashMap<String, usize>,
}

impl TranscriptFileState {
    fn new(path: &Path) -> Self {
        let identity = fs::metadata(path)
            .ok()
            .as_ref()
            .map(FileIdentity::from_metadata);
        Self {
            cursor: ByteCursor::default(),
            identity,
            session_id: transcript_session_id(path),
            fallback_timestamp: file_modified_timestamp(path),
            last_model: None,
            db_resolver: None,
            db_resolver_stamp: None,
            file_anonymous: HashMap::new(),
        }
    }

    fn resolve_model(&mut self, transcript_path: &Path, line_model: Option<&str>) -> String {
        if let Some(model) = line_model
            && !is_unresolved_model_name(model)
        {
            self.last_model = Some(model.to_string());
            return model.to_string();
        }
        // When a line omits `model` (for example a `CHECKPOINT` turn), prefer the
        // most recently observed concrete turn model over the DB's session-wide
        // fallback so multi-model sessions attribute checkpoints accurately.
        if line_model.is_none()
            && let Some(previous) = self.last_model.as_deref()
        {
            return previous.to_string();
        }
        // Try the sibling SQLite DB's dynamic model map / concrete model when
        // the transcript carries a placeholder or no earlier concrete model exists.
        if let Some(db_path) = sibling_db_path_for_transcript(transcript_path) {
            let stamp = DbStamp::from_path(&db_path);
            if self.db_resolver_stamp != stamp
                && let Some(resolver) = DbModelResolver::from_db(&db_path)
            {
                self.db_resolver = Some(resolver);
                self.db_resolver_stamp = stamp;
            }
            if let Some(resolved) = self
                .db_resolver
                .as_ref()
                .and_then(|resolver| resolver.resolve(line_model))
            {
                self.last_model = Some(resolved.clone());
                return resolved;
            }
        }
        let model = line_model
            .and_then(placeholder_fallback)
            .unwrap_or_else(|| line_model.unwrap_or(DEFAULT_MODEL).to_string());
        self.last_model = Some(model.clone());
        model
    }
}

struct AntigravityLiveState {
    tz: Option<jiff::tz::TimeZone>,
    mode: CostMode,
    pricing: PricingMap,
    transcript_cursors: HashMap<PathBuf, TranscriptFileState>,
    /// Per-session transcript deduplication state shared across all discovered
    /// Antigravity roots (for example active + `.gemini/antigravity-backup`).
    transcript_keys: TranscriptKeys,
    /// Sessions that have emitted token-bearing events from `transcript.jsonl`.
    /// Their sibling SQLite `.db` files are skipped to prevent double-counting.
    transcript_sessions: HashSet<String>,
    db_states: HashMap<PathBuf, DbStamp>,
    db_history: AnonymousHistory,
    index: EventIndex,
    /// Database aliases pending a transcript. A bare count cannot distinguish
    /// two responses with identical usage, or remember a late backup's step.
    db_aliases: HashMap<String, HashMap<TokenSignature, Vec<DbAlias>>>,
    anonymous_db_id: usize,
    book: LiveBook,
    burn: Burn,
    alert_state: AlertState,
    alert_banner: Option<String>,
    live: bool,
}

impl AntigravityLiveState {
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
            transcript_cursors: HashMap::new(),
            transcript_keys: TranscriptKeys::default(),
            transcript_sessions: HashSet::new(),
            db_states: HashMap::new(),
            db_history: AnonymousHistory::default(),
            index: EventIndex::default(),
            db_aliases: HashMap::new(),
            anonymous_db_id: 0,
            book: LiveBook::new(today),
            burn: Burn::default(),
            alert_state: AlertState::new(thresholds),
            alert_banner: None,
            live: false,
        }
    }

    fn seed(&mut self, transcripts: &[PathBuf], dbs: &[PathBuf], events: &mut Vec<LiveEvent>) {
        // Seed transcripts first so conversations with token-bearing transcripts
        // are claimed before we touch SQLite `.db` files.
        for path in transcripts {
            if let Ok(bytes) = fs::read(path) {
                self.feed_transcript_bytes(path, &bytes, events);
            }
        }
        // Seed remaining DB-only conversations (and older conversations whose
        // transcripts predate inline token counts).
        let mut combined = Vec::new();
        for db_path in dbs {
            if self.transcript_sessions.contains(&db_session_id(db_path)) {
                continue;
            }
            if let Some(stamp) = DbStamp::from_path(db_path)
                && let Ok(mut rows) = parse_sqlite_file(db_path)
            {
                self.db_states.insert(db_path.clone(), stamp);
                self.db_history.filter_file(&mut rows);
                combined.extend(rows);
            }
        }
        let mut deduped = deduplicate_events(combined);
        deduped.sort_by_key(|event| event.timestamp);
        for event in deduped {
            self.accept_db_event(event, events);
        }
    }

    fn poll_all(&mut self, transcripts: &[PathBuf], dbs: &[PathBuf], events: &mut Vec<LiveEvent>) {
        let active_transcripts: HashSet<&Path> = transcripts.iter().map(PathBuf::as_path).collect();
        self.transcript_cursors
            .retain(|path, _| active_transcripts.contains(path.as_path()));
        let active_dbs: HashSet<&Path> = dbs.iter().map(PathBuf::as_path).collect();
        self.db_states
            .retain(|path, _| active_dbs.contains(path.as_path()));

        for path in transcripts {
            let Ok(metadata) = fs::metadata(path) else {
                continue;
            };
            self.poll_transcript_file(path, &metadata, events);
        }
        for db_path in dbs {
            self.poll_db_file(db_path, events);
        }
    }

    fn poll_transcript_file(
        &mut self,
        path: &Path,
        metadata: &fs::Metadata,
        events: &mut Vec<LiveEvent>,
    ) {
        let size = metadata.len();
        let identity = FileIdentity::from_metadata(metadata);
        let position = self
            .transcript_cursors
            .get(path)
            .map(|file| file.cursor.position());
        let replaced = self.transcript_cursors.get(path).is_some_and(|file| {
            file.identity
                .as_ref()
                .is_some_and(|previous| previous != &identity)
        });
        match position {
            None => {
                if let Ok(bytes) = fs::read(path) {
                    self.feed_transcript_bytes(path, &bytes, events);
                    if let Some(file) = self.transcript_cursors.get_mut(path) {
                        file.identity = Some(identity);
                    }
                }
            }
            Some(position) if replaced || size < position => {
                if let Ok(bytes) = fs::read(path) {
                    if let Some(file) = self.transcript_cursors.get_mut(path) {
                        file.cursor = ByteCursor::default();
                        file.identity = Some(identity);
                        file.file_anonymous.clear();
                    }
                    self.feed_transcript_bytes(path, &bytes, events);
                }
            }
            Some(position) if size > position => {
                if let Some(bytes) = read_appended(path, position) {
                    self.feed_transcript_bytes(path, &bytes, events);
                }
            }
            _ => {}
        }
    }

    fn feed_transcript_bytes(&mut self, path: &Path, bytes: &[u8], events: &mut Vec<LiveEvent>) {
        let file = self
            .transcript_cursors
            .entry(path.to_path_buf())
            .or_insert_with(|| TranscriptFileState::new(path));
        let fallback_timestamp = file.fallback_timestamp;
        let mut raw_lines = Vec::new();
        file.cursor.feed(bytes, |line| {
            if let Some(parsed) = parse_transcript_line(line, fallback_timestamp) {
                raw_lines.push(parsed);
            }
        });
        let mut parsed = Vec::new();
        for usage in raw_lines {
            let model = file.resolve_model(path, usage.model.as_deref());
            parsed.push(transcript_event(
                &file.session_id,
                model,
                usage,
                &mut self.transcript_keys,
                &mut file.file_anonymous,
            ));
        }
        for event in parsed {
            self.transcript_sessions.insert(event.session_id.clone());
            self.accept_transcript(event, events);
        }
    }

    fn accept_transcript(&mut self, mut event: AntigravityUsageEvent, events: &mut Vec<LiveEvent>) {
        let sig = signature(&event);
        let Some(aliases) = self
            .db_aliases
            .get_mut(&event.session_id)
            .and_then(|session| session.get_mut(&sig))
        else {
            self.record_event(event, events);
            return;
        };
        // Reserve exact identities first. An anonymous step provisionally
        // matched to this DB row may actually belong to a different response.
        let exact = self.index.contains(&event);
        let identified = event
            .identities
            .iter()
            .any(|id| id.starts_with("response:"));
        let mut displaced = None;
        for alias in aliases.iter_mut() {
            if let Some(pending) = &alias.pending {
                if event.identities.contains(&pending.identities[0]) {
                    if !identified {
                        return;
                    }
                    alias.pending = None;
                } else if let Some(db) = self.index.by_key(&alias.key)
                    && db.identities.iter().any(|id| event.identities.contains(id))
                {
                    displaced = alias.pending.take();
                }
            }
        }
        if !exact
            && let Some(i) = aliases.iter().position(|alias| {
                alias.pending.is_none()
                    && (!identified || alias.key.starts_with("db-anon:"))
                    && self.index.by_key(&alias.key).is_some_and(|row| {
                        signature(row) == sig
                            && !row
                                .identities
                                .iter()
                                .any(|id| id.starts_with("transcript-"))
                    })
            })
        {
            if !identified && !aliases[i].key.starts_with("db-anon:") {
                aliases[i].pending = Some(event);
                return;
            }
            event.identities.push(aliases.swap_remove(i).key);
        }
        self.record_event(event, events);
        if let Some(other) = displaced {
            self.accept_transcript(other, events);
        }
    }

    fn poll_db_file(&mut self, db_path: &Path, events: &mut Vec<LiveEvent>) {
        let session_id = db_session_id(db_path);
        if self.transcript_sessions.contains(&session_id) {
            return;
        }
        let Some(stamp) = DbStamp::from_path(db_path) else {
            return;
        };
        if self.db_states.get(db_path) == Some(&stamp) {
            return;
        }
        let Ok(mut rows) = parse_sqlite_file(db_path) else {
            return;
        };
        self.db_states.insert(db_path.to_path_buf(), stamp);
        self.db_history.filter_file(&mut rows);
        let mut deduped = deduplicate_events(rows);
        deduped.sort_by_key(|event| event.timestamp);
        for event in deduped {
            self.accept_db_event(event, events);
        }
    }

    fn accept_db_event(&mut self, mut event: AntigravityUsageEvent, events: &mut Vec<LiveEvent>) {
        if event.identities.is_empty() {
            self.anonymous_db_id += 1;
            event
                .identities
                .push(format!("db-anon:{}", self.anonymous_db_id));
        }
        let key = event.identities[0].clone();
        let old = self.index.by_key(&key).map(signature);
        self.record_event(event, events);
        if let Some(winner) = self.index.by_key(&key)
            && old != Some(signature(winner))
        {
            self.db_aliases
                .entry(winner.session_id.clone())
                .or_default()
                .entry(signature(winner))
                .or_default()
                .push(DbAlias { key, pending: None });
        }
    }

    fn to_live(&self, event: AntigravityUsageEvent) -> LiveEvent {
        let loaded = event_to_loaded(event, self.tz.as_ref(), self.mode, &self.pricing);
        let mut usage = loaded.data.message.usage;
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
            agent: "antigravity",
        }
    }

    fn record_event(&mut self, event: AntigravityUsageEvent, events: &mut Vec<LiveEvent>) {
        let mut previous = Vec::new();
        let Some(winner) = self.index.insert(event, &mut previous).cloned() else {
            return;
        };
        let keys = self.live.then(|| winner.identities.clone());
        let timed = winner.timestamp_rank != 0;
        let row = self.to_live(winner);
        let mut delta = row.clone();
        let merged = previous.len() > 1;
        let mut replaced = 0u64;
        for old in previous {
            let was_timed = old.timestamp_rank != 0;
            let old = self.to_live(old);
            replaced = replaced.saturating_add(old.total_tokens());
            self.book.subtract_with_time(&old, was_timed);
            delta.usage.input_tokens = delta
                .usage
                .input_tokens
                .saturating_sub(old.usage.input_tokens);
            delta.usage.output_tokens = delta
                .usage
                .output_tokens
                .saturating_sub(old.usage.output_tokens);
            delta.usage.cache_creation_input_tokens = delta
                .usage
                .cache_creation_input_tokens
                .saturating_sub(old.usage.cache_creation_token_count());
            delta.usage.cache_read_input_tokens = delta
                .usage
                .cache_read_input_tokens
                .saturating_sub(old.usage.cache_read_input_tokens);
            delta.cost = (delta.cost - old.cost).max(0.0);
        }
        self.book.add_with_time(&row, timed);
        // A bridge between earlier rows can retract usage. Such a correction
        // is visible through replacement totals and cannot be an unsigned delta.
        if merged {
            if let Some(keys) = keys {
                self.burn
                    .retract(&keys, replaced.saturating_sub(row.total_tokens()));
            }
            return;
        }
        if delta.total_tokens() == 0 {
            return;
        }
        if let Some(keys) = keys
            && timed
        {
            self.burn.record_keyed(
                delta.timestamp_ms,
                delta.total_tokens(),
                keys.first().map(String::as_str),
            );
        }
        if timed {
            self.book.push_recent(delta.clone());
        }
        events.push(delta);
    }

    fn files_watched(&self) -> usize {
        self.transcript_cursors.len() + self.db_states.len()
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
        let mut today_totals = TokenTotals::default();
        let mut model_totals = crate::fast::FxHashMap::<String, TokenTotals>::default();
        for raw in self.index.events() {
            if format_date_tz(raw.timestamp, self.tz.as_ref()) != today {
                continue;
            }
            let event = self.to_live(raw.clone());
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
            "agent": "antigravity",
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

fn db_session_id(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use turbotokens_test_support::{Fixture, fs_fixture};

    use super::*;
    use crate::parser::test_support::{UsageFixture, create_database, metadata_blob};

    fn live_state() -> AntigravityLiveState {
        let mut state = AntigravityLiveState::new(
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

    fn planner_line(
        step: u64,
        ts: &str,
        model: Option<&str>,
        input: u64,
        cache_read: u64,
        output: u64,
    ) -> String {
        let model_field = model
            .map(|m| format!(r#","model":"{m}""#))
            .unwrap_or_default();
        format!(
            r#"{{"step_index":{step},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"{ts}"{model_field},"input_tokens":{input},"cache_read_tokens":{cache_read},"output_tokens":{output}}}"#
        )
    }

    fn checkpoint_line(
        step: u64,
        ts: &str,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> String {
        format!(
            r#"{{"step_index":{step},"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"{ts}","input_tokens":{input},"cache_read_tokens":{cache_read},"cache_write_tokens":{cache_write},"output_tokens":{output}}}"#
        )
    }

    #[test]
    fn growing_response_with_an_enriched_mirror_only_emits_growth() {
        let path = Path::new("/synthetic/brain/s/.system_generated/logs/transcript.jsonl");
        let row = |id: Option<&str>, out: u64| {
            format!(
                "{}\n",
                json!({
                    "type":"PLANNER_RESPONSE", "step_index":1, "response_id":id,
                    "created_at":"2026-12-08T03:00:00Z", "model":"gemini-4-neon",
                    "input_tokens":100, "output_tokens":out
                })
            )
        };
        for first in [None, Some("one")] {
            let mut state = live_state();
            let mut events = Vec::new();
            for (id, out) in [
                (first, 20),
                (Some("one"), 20),
                (None, 20),
                (Some("one"), 50),
                (Some("one"), 20),
                (Some("two"), 20),
            ] {
                state.feed_transcript_bytes(path, row(id, out).as_bytes(), &mut events);
            }
            assert_eq!(
                events
                    .iter()
                    .map(LiveEvent::total_tokens)
                    .collect::<Vec<_>>(),
                [120, 30, 120]
            );
            assert_eq!(state.book.today_totals.total(), 270);
            assert_eq!(state.book.model_totals["gemini-4-neon"].total(), 270);
        }
    }

    #[test]
    fn merging_corrected_weak_rows_is_independent_of_import_order() {
        let path = Path::new("/synthetic/brain/s/.system_generated/logs/transcript.jsonl");
        let rows = [(None, 20), (Some("one"), 20), (Some("one"), 50), (None, 50)];
        for a in 0..4 {
            for b in (0..4).filter(|&i| i != a) {
                for c in (0..4).filter(|&i| i != a && i != b) {
                    let order = [a, b, c, 6 - a - b - c];
                    let mut state = live_state();
                    let stamp = crate::format_rfc3339_millis(utc_now());
                    state.book.today = stamp[..10].to_string();
                    state.live = true;
                    for i in order {
                        let (id, out) = rows[i];
                        let row = json!({"type":"PLANNER_RESPONSE","step_index":1,
                            "created_at":stamp,"model":"gemini-4-neon",
                            "response_id":id,"input_tokens":100,"output_tokens":out});
                        state.feed_transcript_bytes(
                            path,
                            format!("{row}\n").as_bytes(),
                            &mut vec![],
                        );
                    }
                    assert_eq!(state.book.today_totals.total(), 150, "order {order:?}");
                    assert_eq!(state.burn.rate(), 150.0, "order {order:?}");
                    assert_eq!(state.index.events().count(), 1);
                }
            }
        }
    }

    #[test]
    fn sqlite_aliases_survive_late_mirrors_and_never_hide_distinct_ids() {
        let root = Fixture::new();
        let active = root.path("brain/race/.system_generated/logs/transcript.jsonl");
        let backup = root.path("mirror/brain/race/.system_generated/logs/transcript.jsonl");
        let row = |step: u32, id: Option<&str>| {
            let value = json!({"step_index":step,"response_id":id,"type":"PLANNER_RESPONSE",
                "created_at":"2026-12-08T03:00:00Z","model":"gemini-4-neon",
                "input_tokens":100,"output_tokens":20});
            format!("{value}\n")
        };
        for response_id in [None, Some("one")] {
            let db = root.path(if response_id.is_some() {
                "known/race.db"
            } else {
                "anonymous/race.db"
            });
            create_database(
                &db,
                &[(
                    1,
                    metadata_blob(
                        Some("gemini-4-neon"),
                        Some(UsageFixture {
                            input_tokens: 100,
                            total_output_tokens: 20,
                            visible_output_tokens: 20,
                            response_id,
                            ..UsageFixture::default()
                        }),
                        Some((1_796_698_800, 0)),
                        &[],
                    ),
                )],
                &[],
                &[],
            );
            let batch = [row(2, None), row(1, Some("one")), row(2, Some("two"))];
            for a in 0..3 {
                for b in (0..3).filter(|&b| b != a) {
                    let mut state = live_state();
                    let mut events = vec![];
                    state.seed(&[], std::slice::from_ref(&db), &mut events);
                    for i in [a, b, 3 - a - b] {
                        state.feed_transcript_bytes(&active, batch[i].as_bytes(), &mut events);
                    }
                    assert_eq!(
                        state.book.today_totals.total(),
                        240,
                        "seed {response_id:?} {a} {b}"
                    );
                }
            }
            for order in [
                [None, None],
                [Some("one"), Some("two")],
                [Some("two"), Some("one")],
            ] {
                let mut state = live_state();
                let mut events = vec![];
                state.seed(&[], std::slice::from_ref(&db), &mut events);
                state.live = true;
                for (n, id) in order.iter().enumerate() {
                    let step = if *id == Some("two") { 2 } else { 1 };
                    let line = row(step, *id);
                    state.feed_transcript_bytes(
                        if n == 0 { &active } else { &backup },
                        line.as_bytes(),
                        &mut events,
                    );
                }
                let expected = if order[0].is_some() { 240 } else { 120 };
                assert_eq!(
                    state.book.today_totals.total(),
                    expected,
                    "{response_id:?} {order:?}"
                );
                assert_eq!(
                    events.iter().map(LiveEvent::total_tokens).sum::<u64>(),
                    expected
                );
            }
        }
    }

    #[test]
    fn undated_copy_gets_a_report_day_but_cannot_create_live_activity() {
        let fixture = Fixture::new();
        let row = r#"{"type":"PLANNER_RESPONSE","input_tokens":100,"output_tokens":20}"#;
        let mut state = live_state();
        state.live = true;
        let mut events = Vec::new();
        for root in ["a", "b"] {
            let path = fixture.write_file(
                format!("{root}/brain/anon/.system_generated/logs/transcript.jsonl"),
                format!("{row}\n"),
            );
            state.feed_transcript_bytes(&path, format!("{row}\n").as_bytes(), &mut events);
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total_tokens(), 120);
        assert_eq!(state.book.sessions_active(), 0);
        assert_eq!(state.burn.rate(), 0.0);
    }

    #[test]
    fn seeds_transcripts_and_tails_appended_planner_and_checkpoint_lines() {
        let fixture = fs_fixture!({
            "brain/session-a/.system_generated/logs/transcript.jsonl": format!(
                "{}\n{}\n",
                r#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","created_at":"2026-12-08T02:00:00Z","content":"hi"}"#,
                planner_line(1, "2026-12-08T02:00:01Z", Some("gemini-4-neon-xhigh"), 1_000, 0, 200),
            ),
        });
        let path = fixture.path("brain/session-a/.system_generated/logs/transcript.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();

        state.seed(std::slice::from_ref(&path), &[], &mut events);
        state.live = true;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].agent, "antigravity");
        assert_eq!(events[0].project.as_ref(), "antigravity");
        assert_eq!(events[0].session_id.as_ref(), "session-a");
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(events[0].usage.input_tokens, 1_000);
        assert_eq!(events[0].usage.output_tokens, 200);
        assert!(events[0].cost > 0.0);
        assert_eq!(state.snapshot_json()["agent"], "antigravity");
        assert_eq!(state.snapshot_json()["totalTokens"], 1_200);

        // Append a partial CHECKPOINT line, then finish it with a newline.
        let ckpt = checkpoint_line(5, "2026-12-08T02:01:00Z", 500, 1_200, 100, 300);
        let split = ckpt.len() / 2;
        {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&ckpt.as_bytes()[..split]).unwrap();
        }
        events.clear();
        state.poll_all(std::slice::from_ref(&path), &[], &mut events);
        assert!(events.is_empty());

        {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(file, "{}", &ckpt[split..]).unwrap();
        }
        state.poll_all(std::slice::from_ref(&path), &[], &mut events);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(events[0].usage.input_tokens, 500);
        assert_eq!(events[0].usage.cache_read_input_tokens, 1_200);
        assert_eq!(events[0].usage.cache_creation_input_tokens, 100);
        assert_eq!(events[0].usage.output_tokens, 300);
        assert_eq!(state.book.today_totals.total(), 1_200 + 2_100);
    }

    #[test]
    fn deduplicates_conversations_that_have_both_transcript_and_sqlite_db() {
        let fixture = Fixture::new();
        let transcript =
            fixture.path("brain/shared-session/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(
            &transcript,
            format!(
                "{}\n",
                planner_line(
                    1,
                    "2026-12-08T03:00:00Z",
                    Some("gemini-4-neon-xhigh"),
                    400,
                    500,
                    200
                )
            ),
        )
        .unwrap();

        let shared_db = fixture.path("conversations/shared-session.db");
        create_database(
            &shared_db,
            &[(
                1,
                metadata_blob(
                    Some("gemini-4-neon-xhigh"),
                    Some(UsageFixture {
                        input_tokens: 400,
                        total_output_tokens: 200,
                        cache_read_tokens: 500,
                        visible_output_tokens: 150,
                        reasoning_tokens: 50,
                        response_id: Some("resp-shared"),
                        ..UsageFixture::default()
                    }),
                    Some((1_796_698_800, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );

        let db_only = fixture.path("conversations/db-only-session.db");
        create_database(
            &db_only,
            &[(
                1,
                metadata_blob(
                    Some("Gemini 3.8 Flash"),
                    Some(UsageFixture {
                        input_tokens: 1_000,
                        total_output_tokens: 300,
                        visible_output_tokens: 250,
                        reasoning_tokens: 50,
                        response_id: Some("resp-db-only"),
                        ..UsageFixture::default()
                    }),
                    Some((1_796_698_805, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );

        let mut state = live_state();
        let mut events = Vec::new();
        let transcripts = vec![transcript.clone()];
        let dbs = vec![shared_db.clone(), db_only.clone()];
        state.seed(&transcripts, &dbs, &mut events);
        state.live = true;

        // Exactly 2 events: 1 from shared-session transcript + 1 from db-only-session DB.
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].session_id.as_ref(), "shared-session");
        assert_eq!(events[1].session_id.as_ref(), "db-only-session");
        assert_eq!(events[1].model.as_deref(), Some("gemini-3.8-flash"));
        assert_eq!(events[1].usage.output_tokens, 300);

        // Subsequent poll with no file changes emits nothing.
        events.clear();
        state.poll_all(&transcripts, &dbs, &mut events);
        assert!(events.is_empty());

        // Inserting a second row into db-only-session.db emits only the new row.
        let conn = sqlite::open(&db_only).unwrap();
        let blob = metadata_blob(
            Some("Gemini 3.8 Flash"),
            Some(UsageFixture {
                input_tokens: 200,
                total_output_tokens: 50,
                visible_output_tokens: 50,
                response_id: Some("resp-db-only-2"),
                ..UsageFixture::default()
            }),
            Some((1_796_698_810, 0)),
            &[],
        );
        let mut stmt = conn
            .prepare("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)")
            .unwrap();
        stmt.bind((1, 2_i64)).unwrap();
        stmt.bind((2, blob.as_slice())).unwrap();
        stmt.next().unwrap();
        drop(stmt);
        drop(conn);

        state.poll_all(&transcripts, &dbs, &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id.as_ref(), "db-only-session");
        assert_eq!(events[0].usage.input_tokens, 200);
        assert_eq!(events[0].usage.output_tokens, 50);
    }

    #[test]
    fn explicit_ids_use_their_own_labels_and_only_missing_fields_inherit() {
        let fixture = Fixture::new();
        let db = fixture.path("conversations/s.db");
        create_database(
            &db,
            &[(
                1,
                metadata_blob(
                    Some("Gemini 4 Carbon (High)"),
                    Some(UsageFixture {
                        model_id: Some(1532),
                        ..UsageFixture::default()
                    }),
                    None,
                    &[],
                ),
            )],
            &[],
            &[],
        );
        let path = fixture.path("brain/s/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines = [
            planner_line(
                1,
                "2026-12-08T03:00:00Z",
                Some("MODEL_PLACEHOLDER_M532 (High)"),
                100,
                0,
                0,
            ),
            checkpoint_line(2, "2026-12-08T03:01:00Z", 10, 0, 0, 0),
            planner_line(
                3,
                "2026-12-08T03:02:00Z",
                Some("MODEL_PLACEHOLDER_M536"),
                200,
                0,
                0,
            ),
            checkpoint_line(4, "2026-12-08T03:03:00Z", 20, 0, 0, 0),
        ];
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(std::slice::from_ref(&path), &[db], &mut events);
        let expected = [
            "gemini-4-carbon",
            "gemini-4-carbon",
            "model_placeholder_m536",
            "model_placeholder_m536",
        ];
        assert_eq!(
            events
                .iter()
                .map(|e| e.model.as_deref().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        let history =
            crate::parser::parse_transcript_file(&path, &mut TranscriptKeys::default()).unwrap();
        assert_eq!(
            history.iter().map(|e| e.model.as_str()).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn resolves_unknown_placeholder_and_missing_model_from_sibling_db_dynamic_map() {
        let fixture = Fixture::new();
        let db_path = fixture.path("conversations/placeholder-session.db");
        create_database(
            &db_path,
            &[(
                1,
                metadata_blob(
                    Some("Gemini 4 Argon (High)"),
                    Some(UsageFixture {
                        model_id: Some(1_999),
                        input_tokens: 100,
                        total_output_tokens: 50,
                        visible_output_tokens: 50,
                        response_id: Some("resp-1"),
                        ..UsageFixture::default()
                    }),
                    Some((1_796_698_800, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );

        let transcript =
            fixture.path("brain/placeholder-session/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                planner_line(
                    1,
                    "2026-12-08T03:00:00Z",
                    Some("model_placeholder_m999"),
                    100,
                    0,
                    50
                ),
                checkpoint_line(2, "2026-12-08T03:00:10Z", 20, 100, 0, 10),
            ),
        )
        .unwrap();

        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(&[transcript], &[db_path], &mut events);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-argon"));
        assert_eq!(events[1].model.as_deref(), Some("gemini-4-argon"));
        assert!(events[0].cost > 0.0);
    }

    #[test]
    fn avoids_double_count_when_db_seeds_before_transcript_receives_same_turn() {
        let fixture = Fixture::new();
        let db_path = fixture.path("conversations/race-session.db");
        create_database(
            &db_path,
            &[(
                1,
                metadata_blob(
                    Some("gemini-4-neon"),
                    Some(UsageFixture {
                        input_tokens: 500,
                        total_output_tokens: 100,
                        cache_read_tokens: 200,
                        visible_output_tokens: 80,
                        reasoning_tokens: 20,
                        response_id: Some("resp-race"),
                        ..UsageFixture::default()
                    }),
                    Some((1_796_698_800, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        let transcript = fixture.path("brain/race-session/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        // Initially transcript has only a non-token header line.
        fs::write(
            &transcript,
            "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\"}\n",
        )
        .unwrap();

        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(
            std::slice::from_ref(&transcript),
            std::slice::from_ref(&db_path),
            &mut events,
        );
        state.live = true;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total_tokens(), 800);

        // Now transcript flushes turn 1 (same token signature) AND turn 2 (new).
        {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(
                file,
                "{}",
                planner_line(
                    1,
                    "2026-12-08T03:00:00Z",
                    Some("gemini-4-neon"),
                    500,
                    200,
                    100
                )
            )
            .unwrap();
            writeln!(
                file,
                "{}",
                planner_line(
                    2,
                    "2026-12-08T03:00:05Z",
                    Some("gemini-4-neon"),
                    300,
                    700,
                    50
                )
            )
            .unwrap();
        }
        events.clear();
        state.poll_all(&[transcript], &[db_path], &mut events);

        // Only turn 2 is emitted; turn 1 was already accounted from DB.
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total_tokens(), 1_050);
    }

    #[test]
    fn fires_threshold_alert_once_on_antigravity_live() {
        let mut state = live_state();
        state.alert_state = AlertState::new(AlertThresholds {
            cost: None,
            tokens: Some(1_000),
        });
        let mut events = Vec::new();
        state.feed_transcript_bytes(
            Path::new("/tmp/agy/brain/session-a/.system_generated/logs/transcript.jsonl"),
            format!(
                "{}\n",
                planner_line(
                    1,
                    "2026-12-08T04:00:00Z",
                    Some("gemini-3.8-flash"),
                    900,
                    0,
                    200
                )
            )
            .as_bytes(),
            &mut events,
        );

        let fired = state.check_alerts();
        assert_eq!(fired.len(), 1);
        assert_eq!(
            fired[0].metric,
            turbotokens_adapter_common::live::AlertMetric::Tokens
        );
        assert_eq!(fired[0].value, 1_100.0);
        assert!(state.check_alerts().is_empty());
    }

    #[test]
    fn deduplicates_active_and_backup_transcripts_by_session_id() {
        let fixture = Fixture::new();
        let active = fixture.path("active/brain/shared-s/.system_generated/logs/transcript.jsonl");
        let backup = fixture.path("backup/brain/shared-s/.system_generated/logs/transcript.jsonl");
        let content = format!(
            "{}\n{}\n",
            planner_line(
                1,
                "2026-12-08T03:00:00Z",
                Some("gemini-4-neon"),
                400,
                0,
                100
            ),
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-08T03:00:05Z","model":"gemini-4-neon","input_tokens":50,"output_tokens":10}"#,
        );
        fs::create_dir_all(active.parent().unwrap()).unwrap();
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&active, &content).unwrap();
        fs::write(&backup, &content).unwrap();

        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(&[active.clone(), backup.clone()], &[], &mut events);
        assert_eq!(events.len(), 2);

        // Appending a new turn to active and mirroring it to backup emits it once.
        let extra = format!(
            "{}\n",
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-08T03:00:10Z","model":"gemini-4-neon","input_tokens":20,"output_tokens":5}"#
        );
        {
            let mut f = fs::OpenOptions::new().append(true).open(&active).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
        }
        {
            let mut f = fs::OpenOptions::new().append(true).open(&backup).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
        }
        events.clear();
        state.poll_all(&[active, backup], &[], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 20);
    }

    #[test]
    fn checkpoint_prefers_last_model_over_db_fallback_and_keeps_cached_resolver_on_corrupt_db() {
        let fixture = Fixture::new();
        let db_path = fixture.path("conversations/multi-model.db");
        create_database(
            &db_path,
            &[(
                1,
                metadata_blob(
                    Some("Gemini 4 Argon (High)"),
                    Some(UsageFixture {
                        model_id: Some(1_999),
                        input_tokens: 100,
                        total_output_tokens: 50,
                        visible_output_tokens: 50,
                        response_id: Some("resp-argon"),
                        ..UsageFixture::default()
                    }),
                    Some((1_796_698_800, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );

        let transcript = fixture.path("brain/multi-model/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n{}\n",
                planner_line(
                    1,
                    "2026-12-08T03:00:00Z",
                    Some("model_placeholder_m999"),
                    100,
                    0,
                    50
                ),
                planner_line(
                    2,
                    "2026-12-08T03:00:05Z",
                    Some("gemini-4-neon-xhigh"),
                    200,
                    0,
                    40
                ),
                checkpoint_line(3, "2026-12-08T03:00:10Z", 50, 300, 0, 20),
            ),
        )
        .unwrap();

        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(
            std::slice::from_ref(&transcript),
            std::slice::from_ref(&db_path),
            &mut events,
        );

        assert_eq!(events.len(), 3);
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-argon"));
        assert_eq!(events[1].model.as_deref(), Some("gemini-4-neon"));
        // CHECKPOINT must inherit turn 2's `gemini-4-neon`, NOT DB's `gemini-4-argon`.
        assert_eq!(events[2].model.as_deref(), Some("gemini-4-neon"));

        // Corrupt the DB (simulating transient SQLITE_BUSY/unreadable file) and append
        // another placeholder line: the previously cached resolver must remain intact.
        fs::write(&db_path, "temporarily unreadable sqlite bytes").unwrap();
        {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(
                f,
                "{}",
                planner_line(
                    4,
                    "2026-12-08T03:00:20Z",
                    Some("model_placeholder_m999"),
                    120,
                    0,
                    30
                )
            )
            .unwrap();
        }
        events.clear();
        state.poll_all(&[transcript], &[db_path], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model.as_deref(), Some("gemini-4-argon"));
    }

    #[test]
    fn prunes_deleted_files_and_detects_atomic_transcript_replacement() {
        let fixture = Fixture::new();
        let transcript =
            fixture.path("brain/replace-session/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let line1 = planner_line(1, "2026-12-08T03:00:00Z", Some("gemini-4-neon"), 100, 0, 20);
        fs::write(&transcript, format!("{line1}\n")).unwrap();

        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(std::slice::from_ref(&transcript), &[], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(state.files_watched(), 1);

        // Atomically replace transcript with a same-length (or larger) new inode
        // containing line 1 + a new line 2.
        let line2 = planner_line(2, "2026-12-08T03:00:05Z", Some("gemini-4-neon"), 300, 0, 40);
        let staging = fixture.path("brain/replace-session/.system_generated/logs/transcript.tmp");
        fs::write(&staging, format!("{line1}\n{line2}\n")).unwrap();
        fs::rename(&staging, &transcript).unwrap();

        events.clear();
        state.poll_all(std::slice::from_ref(&transcript), &[], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 300);

        // Deleting the transcript removes it from watched files on next poll.
        fs::remove_file(&transcript).unwrap();
        events.clear();
        state.poll_all(&[], &[], &mut events);
        assert_eq!(state.files_watched(), 0);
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

    #[test]
    fn seed_records_anonymous_db_counts_across_all_roots_and_dedups_transcript_message_id() {
        let fixture = Fixture::new();
        let db1 = fixture.path("root1/conversations/anon-db.db");
        let db2 = fixture.path("root2/conversations/anon-db.db");
        let blob = metadata_blob(
            Some("gemini-4-neon"),
            Some(UsageFixture {
                input_tokens: 150,
                total_output_tokens: 30,
                visible_output_tokens: 30,
                ..UsageFixture::default()
            }),
            Some((1_796_698_800, 0)),
            &[],
        );
        create_database(&db1, &[(1, blob.clone())], &[], &[]);
        create_database(&db2, &[(1, blob)], &[], &[]);

        let mut state = live_state();
        let mut events = Vec::new();
        state.seed(&[], std::slice::from_ref(&db1), &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 150);
        // A backup appearing after startup and the original disappearing and
        // returning must not replay a single turn.
        events.clear();
        state.poll_all(&[], std::slice::from_ref(&db2), &mut events);
        state.poll_all(&[], &[], &mut events);
        state.poll_all(&[], &[db1.clone(), db2.clone()], &mut events);
        assert!(events.is_empty());
        // Touch db2 so its stamp changes. Only the actual new turn is emitted.
        let conn = sqlite::open(&db2).unwrap();
        let extra_blob = metadata_blob(
            Some("gemini-4-neon"),
            Some(UsageFixture {
                input_tokens: 250,
                total_output_tokens: 40,
                visible_output_tokens: 40,
                ..UsageFixture::default()
            }),
            Some((1_796_698_810, 0)),
            &[],
        );
        let mut stmt = conn
            .prepare("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)")
            .unwrap();
        stmt.bind((1, 2_i64)).unwrap();
        stmt.bind((2, extra_blob.as_slice())).unwrap();
        stmt.next().unwrap();
        drop(stmt);
        drop(conn);

        events.clear();
        state.poll_all(&[], &[db1, db2], &mut events);
        // Only the newly inserted 250-token row is emitted; the seeded 150-token row is not re-emitted.
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 250);

        // A transcript from a renamed copy must not add an already
        // counted database response, even if the copy is incomplete.
        let same = metadata_blob(
            Some("gemini-4-neon"),
            Some(UsageFixture {
                response_id: Some("shared-resp-99"),
                input_tokens: 12,
                total_output_tokens: 6,
                visible_output_tokens: 6,
                ..UsageFixture::default()
            }),
            Some((1_796_698_810, 0)),
            &[],
        );
        let db = fixture.path("copy/conversations/from-db.db");
        create_database(&db, &[(1, same)], &[], &[]);
        state.poll_all(&[], &[db], &mut events);
        events.clear();
        state.feed_transcript_bytes(
            Path::new("/tmp/agy/brain/id-session/.system_generated/logs/transcript.jsonl"),
            br#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-08T04:00:00Z","model":"gemini-4-neon","response_id":"shared-resp-99","input_tokens":10,"output_tokens":5}"#,
            &mut events,
        );
        // Note: feed_transcript_bytes requires a trailing newline for complete lines.
        state.feed_transcript_bytes(
            Path::new("/tmp/agy/brain/id-session/.system_generated/logs/transcript.jsonl"),
            b"\n",
            &mut events,
        );
        assert!(events.is_empty());
    }
}
