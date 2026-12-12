use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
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
    PricingMap, Result, TimestampMs, TokenUsageRaw,
    cli::{CostMode, LiveArgs, SharedArgs},
    format_date_tz, json_float, log_level, parse_tz, utc_now,
};

use super::{
    loader::deduplicate_events,
    parser::{
        AntigravityUsageEvent, DEFAULT_MODEL, DbModelResolver, TranscriptUsageLine,
        calculate_antigravity_cost, event_to_loaded, file_modified_timestamp,
        infer_provider_for_model, is_unresolved_model_name, parse_sqlite_file,
        parse_transcript_line,
    },
    paths::{
        conversation_db_paths, data_dirs, sibling_db_path_for_transcript, transcript_paths,
        transcript_session_id,
    },
};

const WEBHOOK_TIMEOUT_SECONDS: u64 = 5;

type TokenSignature = [u64; 4];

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

#[derive(Default)]
struct SessionTranscriptDedup {
    seen_step_keys: HashSet<String>,
    seen_anonymous: HashMap<(i64, TokenSignature), usize>,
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
    file_anonymous: HashMap<(i64, TokenSignature), usize>,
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
                if !is_unresolved_model_name(&resolved) {
                    self.last_model = Some(resolved.clone());
                }
                return resolved;
            }
        }
        if let Some(previous) = self.last_model.as_deref() {
            return previous.to_string();
        }
        line_model.unwrap_or(DEFAULT_MODEL).to_string()
    }
}

struct DbFileState {
    session_id: String,
    stamp: DbStamp,
    seen_anonymous: HashMap<(i64, TokenSignature), usize>,
}

struct AntigravityLiveState {
    tz: Option<jiff::tz::TimeZone>,
    mode: CostMode,
    pricing: PricingMap,
    transcript_cursors: HashMap<PathBuf, TranscriptFileState>,
    /// Per-session transcript deduplication state shared across all discovered
    /// Antigravity roots (for example active + `.gemini/antigravity-backup`).
    session_dedup: HashMap<String, SessionTranscriptDedup>,
    /// Sessions that have emitted token-bearing events from `transcript.jsonl`.
    /// Their sibling SQLite `.db` files are skipped to prevent double-counting.
    transcript_sessions: HashSet<String>,
    db_states: HashMap<PathBuf, DbFileState>,
    seen_db_identities: HashSet<String>,
    /// Counts of `[input, cache_create, cache_read, total_output]` emitted from
    /// `.db` files per session so a transcript flushing later never duplicates
    /// an already-emitted DB turn.
    db_emitted_signatures: HashMap<String, HashMap<TokenSignature, usize>>,
    accepted: Vec<LiveEvent>,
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
            session_dedup: HashMap::new(),
            transcript_sessions: HashSet::new(),
            db_states: HashMap::new(),
            seen_db_identities: HashSet::new(),
            db_emitted_signatures: HashMap::new(),
            accepted: Vec::new(),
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
        let mut parsed_db_events: Vec<(PathBuf, Vec<AntigravityUsageEvent>)> = Vec::new();
        for db_path in dbs {
            let session_id = db_session_id(db_path);
            if self.transcript_sessions.contains(&session_id) {
                continue;
            }
            let Some(stamp) = DbStamp::from_path(db_path) else {
                continue;
            };
            let Ok(db_events) = parse_sqlite_file(db_path) else {
                continue;
            };
            self.db_states.insert(
                db_path.clone(),
                DbFileState {
                    session_id,
                    stamp,
                    seen_anonymous: HashMap::new(),
                },
            );
            parsed_db_events.push((db_path.clone(), db_events));
        }
        // Deduplicate across all seeded databases just like `loader::load_entries`,
        // plus high-water-mark anonymous rows per session so active + backup DB
        // copies never double-count identical anonymous turns.
        let mut combined = Vec::new();
        let mut dbs_by_session: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut session_anon_high_water: HashMap<String, HashMap<(i64, TokenSignature), usize>> =
            HashMap::new();
        for (db_path, db_events) in parsed_db_events {
            let session_id = db_session_id(&db_path);
            dbs_by_session
                .entry(session_id.clone())
                .or_default()
                .push(db_path);
            let mut file_anon_counts: HashMap<(i64, TokenSignature), usize> = HashMap::new();
            let high_water = session_anon_high_water.entry(session_id).or_default();
            for event in db_events {
                if event.identities.is_empty() {
                    let sig: TokenSignature = [
                        event.input_tokens,
                        event.cache_creation_tokens,
                        event.cache_read_tokens,
                        event.total_output_tokens,
                    ];
                    let key = (event.timestamp.as_millis(), sig);
                    let count = file_anon_counts.entry(key).or_default();
                    *count += 1;
                    let seen = high_water.entry(key).or_default();
                    if *count <= *seen {
                        continue;
                    }
                    *seen = *count;
                }
                combined.push(event);
            }
        }
        let mut deduped = deduplicate_events(combined);
        deduped.sort_by_key(|event| event.timestamp);
        for event in deduped {
            if let Some(db_paths) = dbs_by_session.get(&event.session_id).cloned() {
                self.accept_db_event(&db_paths, event, events);
            }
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
        let mut parsed_lines: Vec<(String, String, TranscriptUsageLine)> = Vec::new();
        {
            let file = self
                .transcript_cursors
                .entry(path.to_path_buf())
                .or_insert_with(|| TranscriptFileState::new(path));
            let dedup = self
                .session_dedup
                .entry(file.session_id.clone())
                .or_default();
            let fallback_timestamp = file.fallback_timestamp;
            let mut raw_lines = Vec::new();
            file.cursor.feed(bytes, |line| {
                if let Some(parsed) = parse_transcript_line(line, fallback_timestamp) {
                    raw_lines.push(parsed);
                }
            });
            for usage in raw_lines {
                let sig: TokenSignature = [
                    usage.input_tokens,
                    usage.cache_creation_tokens,
                    usage.cache_read_tokens,
                    usage.output_tokens,
                ];
                let is_duplicate = if let Some(key) = transcript_dedup_key(&usage) {
                    !dedup.seen_step_keys.insert(key)
                } else {
                    let anon_key = (usage.timestamp.as_millis(), sig);
                    let file_count = file.file_anonymous.entry(anon_key).or_default();
                    *file_count += 1;
                    let session_seen = dedup.seen_anonymous.entry(anon_key).or_default();
                    if *file_count <= *session_seen {
                        true
                    } else {
                        *session_seen = *file_count;
                        false
                    }
                };
                if is_duplicate {
                    continue;
                }
                let model = file.resolve_model(path, usage.model.as_deref());
                parsed_lines.push((file.session_id.clone(), model, usage));
            }
        }
        for (session_id, model, usage_line) in parsed_lines {
            self.accept_transcript_event(session_id, model, usage_line, events);
        }
    }

    fn consume_db_emitted_signature(&mut self, session_id: &str, sig: &TokenSignature) -> bool {
        let mut matched = false;
        let mut remove_session = false;
        if let Some(session_sigs) = self.db_emitted_signatures.get_mut(session_id) {
            if let Some(count) = session_sigs.get_mut(sig)
                && *count > 0
            {
                *count -= 1;
                matched = true;
                if *count == 0 {
                    session_sigs.remove(sig);
                }
            }
            remove_session = session_sigs.is_empty();
        }
        if remove_session {
            self.db_emitted_signatures.remove(session_id);
        }
        matched
    }

    fn accept_transcript_event(
        &mut self,
        session_id: String,
        model: String,
        line: TranscriptUsageLine,
        events: &mut Vec<LiveEvent>,
    ) {
        self.transcript_sessions.insert(session_id.clone());
        let sig: TokenSignature = [
            line.input_tokens,
            line.cache_creation_tokens,
            line.cache_read_tokens,
            line.output_tokens,
        ];
        if let Some(id) = line.message_id.as_deref() {
            let response_key = format!("response:{id}");
            let provider_key = format!("provider:{id}");
            let message_key = format!("message:{id}");
            if self.seen_db_identities.contains(&response_key)
                || self.seen_db_identities.contains(&provider_key)
                || self.seen_db_identities.contains(&message_key)
            {
                let _ = self.consume_db_emitted_signature(&session_id, &sig);
                return;
            }
            self.seen_db_identities.insert(response_key);
            self.seen_db_identities.insert(provider_key);
            self.seen_db_identities.insert(message_key);
        }
        if self.consume_db_emitted_signature(&session_id, &sig) {
            return;
        }
        let usage = TokenUsageRaw {
            input_tokens: line.input_tokens,
            output_tokens: line.output_tokens,
            cache_creation_input_tokens: line.cache_creation_tokens,
            cache_read_input_tokens: line.cache_read_tokens,
            speed: None,
            cache_creation: None,
        };
        let provider = infer_provider_for_model(&model);
        let cost = calculate_antigravity_cost(
            &model,
            provider,
            usage,
            self.mode,
            &self.pricing,
            line.timestamp,
        );
        let live_event = LiveEvent {
            timestamp_ms: line.timestamp.as_millis(),
            date: format_date_tz(line.timestamp, self.tz.as_ref()),
            project: Arc::from("antigravity"),
            session_id: Arc::from(session_id),
            model: Some(model),
            usage,
            cost,
            agent: "antigravity",
        };
        self.record_live_event(live_event, events);
    }

    fn poll_db_file(&mut self, db_path: &Path, events: &mut Vec<LiveEvent>) {
        let session_id = db_session_id(db_path);
        if self.transcript_sessions.contains(&session_id) {
            return;
        }
        let Some(stamp) = DbStamp::from_path(db_path) else {
            return;
        };
        if self
            .db_states
            .get(db_path)
            .is_some_and(|state| state.stamp == stamp)
        {
            return;
        }
        let Ok(raw_events) = parse_sqlite_file(db_path) else {
            return;
        };
        self.db_states
            .entry(db_path.to_path_buf())
            .and_modify(|state| state.stamp = stamp.clone())
            .or_insert_with(|| DbFileState {
                session_id: session_id.clone(),
                stamp,
                seen_anonymous: HashMap::new(),
            });
        let mut deduped = deduplicate_events(raw_events);
        deduped.sort_by_key(|event| event.timestamp);
        let mut poll_anonymous_counts: HashMap<(i64, TokenSignature), usize> = HashMap::new();
        for event in deduped {
            if !event.identities.is_empty() {
                if event
                    .identities
                    .iter()
                    .any(|id| self.seen_db_identities.contains(id))
                {
                    continue;
                }
                self.accept_db_event(&[db_path.to_path_buf()], event, events);
            } else {
                let sig: TokenSignature = [
                    event.input_tokens,
                    event.cache_creation_tokens,
                    event.cache_read_tokens,
                    event.total_output_tokens,
                ];
                let key = (event.timestamp.as_millis(), sig);
                let occ = poll_anonymous_counts.entry(key).or_default();
                *occ += 1;
                let already_seen = self
                    .db_states
                    .get(db_path)
                    .and_then(|state| state.seen_anonymous.get(&key).copied())
                    .unwrap_or(0);
                if *occ <= already_seen {
                    continue;
                }
                let matching_db_paths: Vec<PathBuf> = self
                    .db_states
                    .iter()
                    .filter(|(_, state)| state.session_id == event.session_id)
                    .map(|(path, _)| path.clone())
                    .collect();
                self.accept_db_event(&matching_db_paths, event, events);
            }
        }
    }

    fn accept_db_event(
        &mut self,
        db_paths: &[PathBuf],
        event: AntigravityUsageEvent,
        events: &mut Vec<LiveEvent>,
    ) {
        if !event.identities.is_empty() {
            if event
                .identities
                .iter()
                .any(|id| self.seen_db_identities.contains(id))
            {
                return;
            }
            for id in &event.identities {
                self.seen_db_identities.insert(id.clone());
            }
        } else {
            let sig: TokenSignature = [
                event.input_tokens,
                event.cache_creation_tokens,
                event.cache_read_tokens,
                event.total_output_tokens,
            ];
            let key = (event.timestamp.as_millis(), sig);
            for db_path in db_paths {
                if let Some(state) = self.db_states.get_mut(db_path) {
                    *state.seen_anonymous.entry(key).or_default() += 1;
                }
            }
        }

        let sig: TokenSignature = [
            event.input_tokens,
            event.cache_creation_tokens,
            event.cache_read_tokens,
            event.total_output_tokens,
        ];
        *self
            .db_emitted_signatures
            .entry(event.session_id.clone())
            .or_default()
            .entry(sig)
            .or_default() += 1;

        let loaded = event_to_loaded(event, self.tz.as_ref(), self.mode, &self.pricing);
        let mut usage = loaded.data.message.usage;
        // Fold reasoning tokens into output_tokens so live totalTokens and burn
        // match transcript lines and report totals.
        usage.output_tokens = usage
            .output_tokens
            .saturating_add(loaded.extra_total_tokens);
        let live_event = LiveEvent {
            timestamp_ms: loaded.timestamp.as_millis(),
            date: loaded.date,
            project: loaded.project,
            session_id: loaded.session_id,
            model: loaded.model,
            usage,
            cost: loaded.cost,
            agent: "antigravity",
        };
        self.record_live_event(live_event, events);
    }

    fn record_live_event(&mut self, live_event: LiveEvent, events: &mut Vec<LiveEvent>) {
        self.book.add_contribution(&live_event);
        if self.live {
            self.burn.push(live_event.total_tokens());
        }
        self.book.push_recent(live_event.clone());
        if live_event.date >= self.book.today {
            self.accepted.push(live_event.clone());
        }
        events.push(live_event);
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
        self.accepted.retain(|event| event.date >= today);
        let mut today_totals = TokenTotals::default();
        let mut model_totals = crate::fast::FxHashMap::<String, TokenTotals>::default();
        for event in &self.accepted {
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

fn transcript_dedup_key(usage: &TranscriptUsageLine) -> Option<String> {
    if let Some(id) = usage.message_id.as_deref() {
        return Some(format!("id:{id}"));
    }
    usage.step_index.map(|step| {
        format!(
            "step:{step}:{}:{}:{}:{}:{}",
            usage.kind,
            usage.input_tokens,
            usage.cache_creation_tokens,
            usage.cache_read_tokens,
            usage.output_tokens
        )
    })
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
        state.seed(&[], &[db1.clone(), db2.clone()], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].usage.input_tokens, 150);
        // Touch db2 so its stamp changes; polling must NOT re-emit the seeded anonymous row.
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

        // Verify seen_db_identities also suppresses a transcript line with matching message_id
        // even if its token counts differ slightly from the DB row.
        state
            .seen_db_identities
            .insert("response:shared-resp-99".to_string());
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
