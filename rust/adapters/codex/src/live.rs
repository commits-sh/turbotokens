use std::{
    borrow::Cow,
    cell::{OnceCell, RefCell},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use jiff::tz::TimeZone as JiffTimeZone;
use serde_json::json;

use turbotokens_adapter_common::live::{
    Alert, AlertState, AlertThresholds, Burn, ByteCursor, Dashboard, DashboardView, LiveBook,
    LiveEvent, LiveMetrics, LiveOutput, MetricsServer, TokenTotals, TotalsStream, detect_output,
    map_stream_result, write_human_line, write_json_line,
};

use crate::{
    PricingMap, Result, TokenUsageRaw,
    cli::{AgentReportKind, CodexSpeed, CostMode, LiveArgs, SharedArgs},
    format_date_tz, json_float, log_level, non_cached_input_tokens, parse_ts_timestamp, parse_tz,
    utc_now,
};

use super::parser::{
    CodexBaseline, CodexLineKind, CodexReplayState, Opening, add_codex_exec_event,
    add_codex_exec_event_from_value, codex_line_usage_kind, codex_session_id,
    file_modified_timestamp, visit_codex_session_entry,
};
use super::paths::{
    CodexUsageFileGroup, CodexUsageSource, codex_usage_sources, collect_deduped_codex_usage_files,
};
use super::positions::{Origin, Position};
use super::replay::{CodexReplayPlan, CodexSessionMetadata, HeaderCache, HeaderTracker};
use super::types::{CodexLogEntry, CodexSessionLogEntry};
use super::{
    CodexModelUsage, CodexServiceTier, CodexSpeedPolicy, CodexTokenUsageEvent,
    aggregate::{CodexEventKey, add_model_usage, codex_event_key},
    calculate_codex_model_cost, resolve_codex_speed,
};

const WEBHOOK_TIMEOUT_SECONDS: u64 = 5;

/// Streams Codex token usage as it is appended to the session JSONL logs,
/// either as NDJSON events (`--json`), one human-readable line per event
/// (piped stdout), or an in-place terminal dashboard (TTY). Mirrors the Claude
/// live loop, including threshold alerts and the Prometheus endpoint.
pub fn run_live(args: &LiveArgs) -> Result<()> {
    let shared = &args.shared;
    let sources = codex_usage_sources()?;
    let mut state = CodexLiveState::new(
        shared,
        AlertThresholds {
            cost: args.alert_cost,
            tokens: args.alert_tokens,
        },
    );
    state.totals_only = args.totals;
    state.wake = turbotokens_adapter_common::live::WriteWake::new(args.on_write);
    if args.insights {
        state.book.enable_insights();
        state.insights = true;
    }
    let output_mode = detect_output(shared.json);
    let metrics_server = match &args.serve {
        Some(addr) => Some(MetricsServer::start(addr)?),
        None => None,
    };

    // Seed from the existing logs, then only appended bytes are scanned.
    let mut events = Vec::new();
    state.scan_sources(&sources, shared.single_thread, &mut events);
    state.wake.arm();
    state.live = true;

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut dashboard = Dashboard::default();
    let mut totals = TotalsStream::new("codex", shared.no_cost);
    let startup = if args.totals {
        totals.write(&mut out, &state.book, &mut state.burn)
    } else {
        emit_startup(
            output_mode,
            shared,
            &mut state,
            &sources,
            args.interval_ms,
            &events,
            &mut dashboard,
            &mut out,
        )
    };
    if !map_stream_result(startup)? {
        return Ok(());
    }
    deliver_alerts(
        output_mode,
        &state.check_alerts(),
        args.webhook.as_deref(),
        &mut state,
        &mut out,
    )?;
    update_metrics(&metrics_server, &mut state);

    let interval = Duration::from_millis(args.interval_ms);
    let mut scan_cost = Duration::ZERO;
    loop {
        state.wake.wait(interval, scan_cost);
        let started = Instant::now();
        state.refresh_today();
        events.clear();
        let sources = codex_usage_sources()?;
        state.scan_sources(&sources, shared.single_thread, &mut events);
        state.wake.arm();
        scan_cost = started.elapsed();
        deliver_alerts(
            output_mode,
            &state.check_alerts(),
            args.webhook.as_deref(),
            &mut state,
            &mut out,
        )?;
        let tick = if args.totals {
            totals.write(&mut out, &state.book, &mut state.burn)
        } else {
            emit_tick(
                output_mode,
                shared,
                &mut state,
                &sources,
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

/// Fires the delivery side of freshly-triggered alerts: an optional webhook
/// POST plus the mode-appropriate visible line.
fn deliver_alerts(
    output_mode: LiveOutput,
    alerts: &[Alert],
    webhook: Option<&str>,
    state: &mut CodexLiveState,
    out: &mut impl Write,
) -> Result<()> {
    for alert in alerts {
        if let Some(url) = webhook {
            post_webhook(url, &alert.to_json());
        }
        match output_mode {
            // NDJSON stays machine-clean on stdout; alerts go to stderr.
            LiveOutput::Json => eprintln!("{}", alert.to_json()),
            LiveOutput::Human => {
                map_stream_result(writeln!(out, "{}", alert.banner()).and_then(|()| out.flush()))?;
            }
            LiveOutput::Dashboard => state.alert_banner = Some(alert.banner()),
        }
    }
    Ok(())
}

/// POSTs the alert payload with a short timeout; a failing webhook must never
/// take the live loop down.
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

fn update_metrics(server: &Option<MetricsServer>, state: &mut CodexLiveState) {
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
    state: &mut CodexLiveState,
    sources: &[CodexUsageSource],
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
            dashboard.render(shared, &state.dashboard_view(sources, interval_ms), out)?;
        }
    }
    out.flush()
}

#[allow(clippy::too_many_arguments)]
fn emit_tick(
    output_mode: LiveOutput,
    shared: &SharedArgs,
    state: &mut CodexLiveState,
    sources: &[CodexUsageSource],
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
                dashboard.render(shared, &state.dashboard_view(sources, interval_ms), out)?;
            }
        }
    }
    out.flush()
}

/// Per-file tail state: the byte cursor plus the running parser context a
/// token_count delta is resolved against.
/// Resolve parent usage at most once per scan, only when a newly
/// encountered session identifies itself as a fork. Normal polls need no
/// metadata pass over the contents of unchanged logs.
#[derive(Default)]
struct LiveScan<'a> {
    live: bool,
    groups: &'a [CodexUsageFileGroup],
    single_thread: bool,
    replay: OnceCell<CodexReplayPlan>,
    replay_headers: RefCell<HeaderCache>,
}

type ParsedEvent = (
    CodexTokenUsageEvent,
    Option<Position>,
    bool,
    Option<Box<Opening>>,
);

// A notification can split a replay burst after its first row. Keep only that
// row until the next usage, session boundary or quiet scan. Resolve the parent
// at that point too, in case it arrived after the child's header.
struct ForkStart {
    header: CodexSessionMetadata,
    first: Option<(std::time::Instant, ParsedEvent)>,
}

impl ForkStart {
    const PAUSE: Duration =
        Duration::from_millis(super::parser::CODEX_REWRITTEN_BURST_PAUSE_MS as u64);

    fn expired(&self) -> bool {
        self.first
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() >= Self::PAUSE)
    }

    fn resolve(
        self,
        scan: &LiveScan<'_>,
        path: &Path,
        fork: &mut CodexReplayState<'static>,
        parsed: &mut Vec<ParsedEvent>,
    ) {
        *fork = scan.fork(&self.header);
        if let Some((_, row)) = self.first
            && !fork.skip(path, &row.0)
        {
            parsed.push(row);
        }
    }
}

impl LiveScan<'_> {
    fn plan(&self) -> &CodexReplayPlan {
        self.replay.get_or_init(|| {
            CodexReplayPlan::new(
                self.groups
                    .iter()
                    .map(|group| (group.dir.as_path(), group.files.as_slice())),
                self.single_thread,
            )
            .with_cache(&mut self.replay_headers.borrow_mut())
        })
    }

    fn fork(&self, header: &CodexSessionMetadata) -> CodexReplayState<'static> {
        CodexReplayState::for_session(self.plan(), header, |prefix| Cow::Owned(prefix.to_vec()))
    }
}

#[derive(Default)]
struct CodexFileState {
    file_id: usize,
    cursor: ByteCursor,
    session_id: String,
    logical_session_id: Option<String>,
    headers: HeaderTracker,
    origin: Option<Origin>,
    fork: CodexReplayState<'static>,
    fork_start: Option<Box<ForkStart>>,
    project: Arc<str>,
    previous_totals: Option<CodexBaseline>,
    current_model: Option<String>,
    current_model_is_fallback: bool,
    current_service_tier: Option<CodexServiceTier>,
    fallback_timestamp: String,
    identity: Option<FileIdentity>,
    /// Accounting survives rewinding the physical file. Remember only usage
    /// metadata, never transcript text. A replay must not move the cumulative
    /// baseline backwards before the first genuinely new observation.
    seen_counters: crate::fast::FxHashSet<CounterCheckpoint>,
    seen_headless: crate::fast::FxHashMap<HeadlessCheckpoint, u64>,
    replay_headless: crate::fast::FxHashMap<HeadlessCheckpoint, u64>,
    replaying: bool,
}

// Resolved models can change while replaying metadata. They are not a stable
// request identity; preserve identical-record multiplicity using raw counts.
type HeadlessCheckpoint = (String, [u64; 5]);

#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    created: Option<std::time::SystemTime>,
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

#[derive(Hash, PartialEq, Eq)]
struct CounterCheckpoint {
    timestamp: String,
    cumulative: bool,
    total: [u64; 5],
}

impl CounterCheckpoint {
    fn from_entry(entry: &CodexSessionLogEntry<'_>) -> Option<Self> {
        if entry.entry_type.as_deref() != Some("event_msg") {
            return None;
        }
        let payload = entry.payload.as_ref()?;
        if payload.payload_type.as_deref() != Some("token_count") {
            return None;
        }
        let info = payload.info.as_ref()?;
        let usage = info.total_token_usage.or(info.last_token_usage)?;
        let timestamp = match entry.timestamp.as_ref()? {
            super::types::CodexTimestamp::String(value) => value.trim().to_string(),
            super::types::CodexTimestamp::Number(value) => value.to_string(),
        };
        Some(Self {
            timestamp,
            cumulative: info.total_token_usage.is_some(),
            total: [
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.output_tokens,
                usage.reasoning_output_tokens,
                usage.total_tokens,
            ],
        })
    }
}

struct LiveContribution {
    headless_file: Option<usize>,
    index: usize,
}

struct CodexLiveState {
    wake: turbotokens_adapter_common::live::WriteWake,
    tz: Option<JiffTimeZone>,
    totals_only: bool,
    sources_by_event: crate::positions::Positions<CodexEventKey, LiveContribution>,
    speed: CodexSpeedPolicy,
    home_tiers: super::speed::HomeTiers,
    pricing: Option<PricingMap>,
    cursors: crate::fast::FxHashMap<PathBuf, CodexFileState>,
    replay_headers: HeaderCache,
    provisional: Vec<(Box<Opening>, Option<String>)>,
    insights: bool,
    /// Every accepted event, kept so the "today" bucket can be rebuilt at
    /// midnight in the configured timezone.
    accepted: Vec<LiveEvent>,
    book: LiveBook,
    burn: Burn,
    alert_state: AlertState,
    /// Latest alert banner shown as a dashboard row; sticky once fired.
    alert_banner: Option<String>,
    /// False while seeding from existing logs: historical entries must not
    /// count toward the live burn rate.
    live: bool,
}

impl CodexLiveState {
    fn new(shared: &SharedArgs, thresholds: AlertThresholds) -> Self {
        let tz = parse_tz(shared.timezone.as_deref());
        let pricing = if shared.mode == CostMode::Display {
            None
        } else {
            Some(PricingMap::load_with_overrides(
                shared.offline,
                log_level() != Some(0),
                shared.pricing_overrides.iter(),
            ))
        };
        let today = format_date_tz(utc_now(), tz.as_ref());
        Self {
            replay_headers: HeaderCache::default(),
            provisional: Vec::new(),
            insights: false,
            tz,
            wake: Default::default(),
            totals_only: false,
            sources_by_event: crate::positions::Positions::default(),
            speed: resolve_codex_speed(CodexSpeed::Auto),
            home_tiers: super::speed::HomeTiers::load(),
            pricing,
            cursors: crate::fast::FxHashMap::default(),
            accepted: Vec::new(),
            book: LiveBook::new(today),
            burn: Burn::default(),
            alert_state: AlertState::new(thresholds),
            alert_banner: None,
            live: false,
        }
    }

    fn scan_sources(
        &mut self,
        sources: &[CodexUsageSource],
        single_thread: bool,
        events: &mut Vec<LiveEvent>,
    ) {
        let groups = collect_deduped_codex_usage_files(sources);
        let scan = LiveScan {
            live: self.live,
            groups: &groups,
            single_thread,
            replay: OnceCell::new(),
            replay_headers: RefCell::new(std::mem::take(&mut self.replay_headers)),
        };
        let discovered = self.live
            && !self.provisional.is_empty()
            && groups
                .iter()
                .flat_map(|group| &group.files)
                .any(|path| !self.cursors.contains_key(path));
        if !discovered || !self.restore_copies(&scan, events) {
            self.read_groups(&scan, events);
        }
        self.replay_headers = scan.replay_headers.into_inner();
    }

    fn read_groups(&mut self, scan: &LiveScan<'_>, events: &mut Vec<LiveEvent>) {
        for group in scan.groups {
            for path in &group.files {
                if let Ok(metadata) = fs::metadata(path) {
                    self.poll_scan_file(scan, &group.dir, path, &metadata, events);
                }
            }
        }
    }

    // A fragment may be the only available copy when the stream starts.
    // Only a newly discovered log with an exact match *after* an earlier
    // counter can change that payment. Never replay a prefix into the rate.
    fn restore_copies(&mut self, scan: &LiveScan<'_>, events: &mut Vec<LiveEvent>) -> bool {
        if !self
            .provisional
            .iter()
            .any(|(key, id)| key.context(scan.plan(), id.as_deref()).is_some())
        {
            return false;
        }
        let mut fresh = Self::new(
            &SharedArgs {
                mode: CostMode::Display,
                offline: true,
                ..SharedArgs::default()
            },
            AlertThresholds::default(),
        );
        fresh.book.today.clone_from(&self.book.today);
        if self.insights {
            fresh.book.enable_insights();
        }
        fresh.totals_only = true;
        fresh.tz.clone_from(&self.tz);
        fresh.speed = self.speed;
        fresh.pricing = self.pricing.take();
        fresh.read_groups(scan, &mut Vec::new());
        self.pricing = fresh.pricing;
        // A missing, truncated or replaced input cannot invalidate usage
        // the stream has already observed.
        if !self.cursors.iter().all(|(path, old)| {
            fresh.cursors.get(path).is_some_and(|new| {
                old.identity == new.identity && new.cursor.position() >= old.cursor.position()
            })
        }) {
            return false;
        }
        let total = |rows: &[LiveEvent]| {
            rows.iter()
                .fold(0u64, |sum, event| sum.saturating_add(event.total_tokens()))
        };
        let Some(mut added) = total(&fresh.accepted).checked_sub(total(&self.accepted)) else {
            return false;
        };
        // Reassigning usage to a model is not a new turn. Match multiplicity
        // before budgeting for a prefix that had been charged in one piece.
        let key = |row: &LiveEvent| (row.timestamp_ms, row.total_tokens());
        let mut paid = crate::fast::FxHashMap::<_, usize>::default();
        for row in &self.accepted {
            *paid.entry(key(row)).or_default() += 1;
        }
        // New turns take the budget first, so a replayed prefix cannot crowd
        // them out of the events and the rate. Older rows only fill what
        // remains. A row is replayed when it does not follow everything
        // already paid for its logical session (timestamps rise within one
        // session). A session also inherits the latest paid row it repeats:
        // a headerless copy cannot name its session, but its rows reappear in
        // the full log. A session that repeats nothing paid is new.
        let logical = |files: &crate::fast::FxHashMap<PathBuf, CodexFileState>| {
            files
                .values()
                .map(|file| {
                    let id = file.logical_session_id.as_ref().unwrap_or(&file.session_id);
                    (file.session_id.clone(), id.clone())
                })
                .collect::<crate::fast::FxHashMap<_, _>>()
        };
        let (paid_ids, fresh_ids) = (logical(&self.cursors), logical(&fresh.cursors));
        let fresh_id = |row: &LiveEvent| {
            fresh_ids
                .get(row.session_id.as_ref())
                .map_or(row.session_id.as_ref(), String::as_str)
                .to_owned()
        };
        let mut frontiers = crate::fast::FxHashMap::<String, i64>::default();
        let mut advance = |id: String, at: i64| {
            let latest = frontiers.entry(id).or_insert(at);
            *latest = (*latest).max(at);
        };
        for row in &self.accepted {
            let id = paid_ids
                .get(row.session_id.as_ref())
                .map_or(row.session_id.as_ref(), String::as_str);
            advance(id.to_owned(), row.timestamp_ms);
        }
        let mut arrivals = Vec::new();
        for row in &fresh.accepted {
            if let Some(count) = paid.get_mut(&key(row))
                && *count > 0
            {
                *count -= 1;
                advance(fresh_id(row), row.timestamp_ms);
            } else {
                arrivals.push(row);
            }
        }
        // A paid row can match nothing when a copy's first cumulative
        // counter folded in usage the full log spreads over earlier turns.
        // The session whose rows up to that time add up to the paid counter
        // is the one the copy had paid for, up to that time.
        let unmatched = paid
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        if !unmatched.is_empty() {
            let mut sessions = crate::fast::FxHashMap::<String, Vec<(i64, u64)>>::default();
            for row in &fresh.accepted {
                sessions
                    .entry(fresh_id(row))
                    .or_default()
                    .push((row.timestamp_ms, row.total_tokens()));
            }
            for (id, mut rows) in sessions {
                rows.sort_unstable();
                let mut sum = 0u64;
                let prefix = rows
                    .iter()
                    .map(|&(at, tokens)| {
                        sum = sum.saturating_add(tokens);
                        (at, sum)
                    })
                    .collect::<Vec<_>>();
                for &(at, tokens) in &unmatched {
                    let end = prefix.partition_point(|&(row_at, _)| row_at <= at);
                    if end > 0 && prefix[end - 1].1 == tokens {
                        advance(id.clone(), at);
                    }
                }
            }
        }
        let replayed = |row: &LiveEvent| {
            frontiers
                .get(&fresh_id(row))
                .is_some_and(|&latest| row.timestamp_ms <= latest)
        };
        arrivals.sort_by_key(|row| (replayed(row), row.timestamp_ms));
        for row in arrivals {
            let tokens = row.total_tokens();
            if tokens <= added {
                added -= tokens;
                self.burn.record(row.timestamp_ms, tokens);
                if !self.totals_only {
                    events.push(row.clone());
                }
            }
        }
        self.provisional = fresh.provisional;
        self.book = fresh.book;
        self.cursors = fresh.cursors;
        self.accepted = fresh.accepted;
        self.sources_by_event = fresh.sources_by_event;
        true
    }

    fn feed_scan_bytes(
        &mut self,
        scan: &LiveScan<'_>,
        dir: &Path,
        path: &Path,
        bytes: &[u8],
        events: &mut Vec<LiveEvent>,
    ) {
        let mut parsed = Vec::new();
        let next_id = self.cursors.len();
        let (project, file_id) = {
            let file = self
                .cursors
                .entry(path.to_path_buf())
                .or_insert_with(|| codex_file_state(dir, path, next_id));
            feed_file(file, path, scan, bytes, &mut parsed);
            (Arc::clone(&file.project), file.file_id)
        };
        let home_tier = self.home_tiers.for_directory(dir);
        for (mut event, position, timed, opening) in parsed {
            event.service_tier = event.service_tier.or(home_tier);
            let before = self.accepted.len();
            self.accept_event(event, position, timed, &project, file_id, events);
            if let Some(start) = opening
                && self.accepted.len() != before
            {
                self.provisional
                    .push((start, self.cursors[path].logical_session_id.clone()));
            }
        }
    }

    fn poll_scan_file(
        &mut self,
        scan: &LiveScan<'_>,
        dir: &Path,
        path: &Path,
        metadata: &fs::Metadata,
        events: &mut Vec<LiveEvent>,
    ) {
        let size = metadata.len();
        let identity = FileIdentity::from_metadata(metadata);
        let cursor = self.cursors.get(path);
        let position = cursor.map(|file| file.cursor.position());
        let replaced = cursor.is_some_and(|file| {
            file.identity
                .as_ref()
                .is_some_and(|previous| previous != &identity)
        });
        let rewind = replaced || position.is_some_and(|p| p > size);
        if !rewind && position == Some(size) {
            // The normal interval scan also releases a genuine singleton
            // when the writer goes quiet. No timer or extra file poll.
            if cursor.is_some_and(|file| file.fork_start.as_deref().is_some_and(ForkStart::expired))
            {
                self.feed_scan_bytes(scan, dir, path, &[], events);
            }
            return;
        }
        let Ok(mut handle) = fs::File::open(path) else {
            return;
        };
        // A replacement between enumeration and open belongs to the next
        // poll. Never combine its suffix with the previous generation.
        if handle
            .metadata()
            .is_ok_and(|m| FileIdentity::from_metadata(&m) != identity)
        {
            return;
        }
        #[cfg(target_os = "macos")]
        self.wake.consider(
            path,
            metadata.modified().ok(),
            (identity.device, identity.inode),
        );
        let start = if rewind {
            0
        } else {
            position.unwrap_or_default()
        };
        if start > 0 && handle.seek(SeekFrom::Start(start)).is_err() {
            return;
        }
        if rewind && let Some(file) = self.cursors.get_mut(path) {
            file.cursor = ByteCursor::default();
            file.headers = HeaderTracker::default();
            file.identity = Some(identity);
            file.replaying = true;
            file.replay_headless.clear();
        }

        // Limit this pass to the size at discovery. Even a continuously
        // growing transcript cannot keep another source waiting for EOF.
        let mut remaining = size - start;
        let mut block = vec![0; remaining.min(256 * 1024) as usize];
        if remaining == 0 && position.is_none() {
            self.feed_scan_bytes(scan, dir, path, &[], events);
        }
        while remaining > 0 {
            let n = remaining.min(block.len() as u64) as usize;
            if handle.read_exact(&mut block[..n]).is_err() {
                return;
            }
            self.feed_scan_bytes(scan, dir, path, &block[..n], events);
            remaining -= n as u64;
        }
        if start < size
            && let Some(file) = self.cursors.get_mut(path)
            && file.cursor.tail.is_empty()
        {
            file.replaying = false;
            file.replay_headless.clear();
        }
    }

    /// Maps a parsed token_count event onto the same token split the Codex
    /// report path uses: non-cached input, cached input as cache reads, and
    /// output with reasoning already included.
    fn accept_event(
        &mut self,
        mut event: CodexTokenUsageEvent,
        position: Option<Position>,
        timed: bool,
        project: &Arc<str>,
        file_id: usize,
        events: &mut Vec<LiveEvent>,
    ) {
        let Some(timestamp) = parse_ts_timestamp(&event.timestamp) else {
            return;
        };
        if let Some(model) = &mut event.model
            && let Cow::Owned(name) = crate::model_aliases::resolve_model_name(model)
        {
            *model = name;
        }
        // The live book meters input and output directly. A different
        // total convention on a partial copy cannot change that usage.
        if position.is_some_and(|p| p.counter != 0) {
            event.total_tokens = event.input_tokens.saturating_add(event.output_tokens);
        }
        let key = codex_event_key(
            &event,
            timestamp,
            event.model.as_deref().unwrap_or_default(),
            AgentReportKind::Daily,
        );
        let headless = position.is_none();
        let position = position.unwrap_or_default();
        let next = self.accepted.len();
        let mut corrections = Vec::new();
        let (source, added, selected_tier) = self.sources_by_event.record(
            key,
            position,
            event.service_tier,
            || LiveContribution {
                headless_file: headless.then_some(file_id),
                index: next,
            },
            |record, tier| {
                if record.index < next {
                    corrections.push((record.index, tier));
                }
            },
        );
        // Only headless exec rows can represent repeated equal turns in one
        // file. A session's last-only copy can span multiple logical headers.
        if !headless {
            source.headless_file = None;
        }
        let duplicate = !added && source.headless_file != Some(file_id);
        let tier = if added {
            selected_tier
        } else {
            event.service_tier
        };
        let cost_for =
            |event: &CodexTokenUsageEvent| match (event.model.as_deref(), self.pricing.as_ref()) {
                (Some(model), Some(pricing)) => {
                    let mut request = CodexModelUsage::default();
                    add_model_usage(&mut request, event, model, true);
                    calculate_codex_model_cost(model, &request, pricing, self.speed)
                }
                _ => 0.0,
            };
        for (index, correction) in corrections {
            event.service_tier = correction;
            let cost = cost_for(&event);
            // A copy can supply missing tier metadata. Correct the stored
            // contribution without emitting another record or rate spike.
            let previous = &mut self.accepted[index];
            self.book.subtract_contribution(previous);
            previous.cost = cost;
            self.book.add_with_time(previous, timed);
            let offset = self.accepted.len() - index;
            if let Some(pending) = events.iter_mut().rev().nth(offset - 1) {
                pending.cost = cost;
            }
            if let Some(recent) = self.book.recent.iter_mut().rev().nth(offset - 1) {
                recent.cost = cost;
            }
        }
        if duplicate {
            return;
        }
        event.service_tier = tier;
        let cost = cost_for(&event);
        let usage = TokenUsageRaw {
            input_tokens: non_cached_input_tokens(event.input_tokens, event.cached_input_tokens),
            output_tokens: event.output_tokens,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: event.cached_input_tokens,
            speed: None,
            cache_creation: None,
        };
        let live_event = LiveEvent {
            timestamp_ms: timestamp.as_millis(),
            date: format_date_tz(timestamp, self.tz.as_ref()),
            project: Arc::clone(project),
            session_id: Arc::from(event.session_id.as_str()),
            model: event.model,
            usage,
            cost,
            agent: "codex",
        };
        self.book.add_with_time(&live_event, timed);
        if self.live && timed {
            self.burn
                .record(live_event.timestamp_ms, live_event.total_tokens());
        }
        self.book.push_recent(live_event.clone());
        if !self.totals_only {
            events.push(live_event.clone());
        }
        self.accepted.push(live_event);
    }

    /// Edge-triggered threshold alerts against today's totals.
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
            files_watched: self.cursors.len() as u64,
        }
    }

    fn dashboard_view(
        &mut self,
        sources: &[CodexUsageSource],
        interval_ms: u64,
    ) -> DashboardView<'_> {
        let burn_sparkline = self.burn.sparkline(12);
        let burn_rate = self.burn.rate();
        DashboardView {
            dirs: sources
                .iter()
                .map(|source| source.dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            interval_ms,
            files_watched: self.cursors.len(),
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

    /// Roll the "today" bucket over at midnight in the configured timezone.
    fn refresh_today(&mut self) {
        let today = format_date_tz(utc_now(), self.tz.as_ref());
        if today == self.book.today {
            return;
        }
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
            "agent": "codex",
            "date": self.book.today,
            "files": self.cursors.len(),
            "inputTokens": self.book.today_totals.input_tokens,
            "outputTokens": self.book.today_totals.output_tokens,
            "cacheCreationTokens": self.book.today_totals.cache_creation_tokens,
            "cacheReadTokens": self.book.today_totals.cache_read_tokens,
            "totalTokens": self.book.today_totals.total(),
            "cost": json_float(self.book.today_totals.cost),
        })
    }
}

/// Splits a file into complete lines and runs the session/headless token_count
/// parsers over them, keeping the per-file parser context between feeds.
fn feed_file(
    file: &mut CodexFileState,
    path: &Path,
    scan: &LiveScan<'_>,
    bytes: &[u8],
    parsed: &mut Vec<ParsedEvent>,
) {
    let CodexFileState {
        cursor,
        session_id,
        logical_session_id,
        headers,
        origin,
        fork,
        fork_start,
        previous_totals,
        current_model,
        current_model_is_fallback,
        current_service_tier,
        fallback_timestamp,
        seen_counters,
        seen_headless,
        replay_headless,
        replaying,
        ..
    } = file;
    cursor.feed(bytes, |line| {
        if fork_start
            .as_ref()
            .is_some_and(|start| start.first.is_some())
            && super::parser::has_logged_usage(line)
            && let Some(start) = fork_start.take()
        {
            start.resolve(scan, path, fork, parsed);
        }
        if let Some(header) = headers.header(line)
            && let Some(id) = header.session_id.as_deref()
        {
            if logical_session_id.as_deref() != Some(id) {
                *previous_totals = None;
                *current_model = None;
                *current_model_is_fallback = false;
                *current_service_tier = None;
                seen_counters.clear();
                seen_headless.clear();
                replay_headless.clear();
                if let Some(start) = fork_start.take()
                    && start.first.is_some()
                {
                    start.resolve(scan, path, fork, parsed);
                }
                *fork = CodexReplayState::default();
                if header.parent_id.is_some() && header.parent_id != header.session_id {
                    *origin = header.origin;
                    *logical_session_id = header.session_id.clone();
                    *fork_start = Some(Box::new(ForkStart {
                        header,
                        first: None,
                    }));
                    return;
                }
            }
            *origin = header.origin;
            *logical_session_id = header.session_id;
            return;
        }
        match codex_line_usage_kind(line) {
            Some(CodexLineKind::Session) => {
                if let Ok(value) = serde_json::from_slice::<CodexSessionLogEntry<'_>>(line) {
                    if let Some(checkpoint) = CounterCheckpoint::from_entry(&value)
                        && !seen_counters.insert(checkpoint)
                    {
                        // Replayed token_count rows may carry a model switch.
                        // Restore that metadata without changing the logical
                        // cumulative baseline or emitting the old usage.
                        let mut replay_totals = None;
                        let _ = visit_codex_session_entry(
                            session_id,
                            value,
                            &mut replay_totals,
                            current_model,
                            current_model_is_fallback,
                            current_service_tier,
                            &mut |_, _| Ok(()),
                        );
                        return;
                    }
                    if previous_totals.is_none()
                        && (scan.groups.len() > 1
                            || scan.groups.first().is_some_and(|g| g.files.len() > 1))
                        && let Some(context) = super::parser::opening_context(
                            path,
                            logical_session_id.as_deref(),
                            *origin,
                            &value,
                            || scan.plan(),
                        )
                    {
                        *previous_totals = Some(context.restore(
                            current_model,
                            current_model_is_fallback,
                            current_service_tier,
                        ));
                    }
                    let mut opening = if previous_totals.is_none()
                        && fork_start.is_none()
                        && matches!(fork, CodexReplayState::Done)
                    {
                        Opening::unresolved(*origin, &value)
                    } else {
                        None
                    };
                    let _ = visit_codex_session_entry(
                        session_id,
                        value,
                        previous_totals,
                        current_model,
                        current_model_is_fallback,
                        current_service_tier,
                        &mut |event, position| {
                            let position = Some(Position {
                                counter: position,
                                origin: *origin,
                            });
                            if let Some(start) = fork_start
                                && start.first.is_none()
                            {
                                start.first = Some((
                                    std::time::Instant::now(),
                                    (event, position, true, None),
                                ));
                            } else if !fork.skip(path, &event) {
                                parsed.push((event, position, true, opening.take()));
                            }
                            Ok(())
                        },
                    );
                }
            }
            Some(CodexLineKind::Headless) => {
                let mut accept = |event: CodexTokenUsageEvent, timed: bool| {
                    let key = (
                        event.timestamp.clone(),
                        [
                            event.input_tokens,
                            event.cached_input_tokens,
                            event.output_tokens,
                            event.reasoning_output_tokens,
                            event.total_tokens,
                        ],
                    );
                    let seen = seen_headless.entry(key.clone()).or_default();
                    if *replaying {
                        let occurrence = replay_headless.entry(key).or_default();
                        *occurrence += 1;
                        if *occurrence <= *seen {
                            return Ok(());
                        }
                    }
                    *seen += 1;
                    if let Some(start) = fork_start.take() {
                        start.resolve(scan, path, fork, parsed);
                    }
                    if !fork.skip(path, &event) {
                        parsed.push((event, None, timed, None));
                    }
                    Ok(())
                };
                if let Ok(value) = serde_json::from_slice::<CodexLogEntry<'_>>(line) {
                    let _ = add_codex_exec_event(
                        session_id,
                        &value,
                        fallback_timestamp,
                        current_model,
                        current_model_is_fallback,
                        &mut accept,
                    );
                } else {
                    let _ = add_codex_exec_event_from_value(
                        session_id,
                        line,
                        fallback_timestamp,
                        current_model,
                        current_model_is_fallback,
                        &mut accept,
                    );
                }
            }
            None => {}
        }
    });
    // Startup can land in the middle of a burst too. Older settled files
    // still contribute their singleton to the very first snapshot.
    if let Some(start) = fork_start.as_deref()
        && start.first.is_some()
        && (start.expired()
            || (!scan.live
                && path
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| mtime.elapsed().ok())
                    .is_some_and(|age| age >= ForkStart::PAUSE)))
        && let Some(start) = fork_start.take()
    {
        start.resolve(scan, path, fork, parsed);
    }
}

fn codex_file_state(dir: &Path, path: &Path, file_id: usize) -> CodexFileState {
    let session_id = codex_session_id(dir, path);
    let project = session_id
        .rfind('/')
        .map(|index| session_id[..index].to_string())
        .unwrap_or_else(|| "codex".to_string());
    CodexFileState {
        file_id,
        cursor: ByteCursor::default(),
        session_id,
        logical_session_id: None,
        headers: HeaderTracker::default(),
        origin: None,
        fork: CodexReplayState::default(),
        fork_start: None,
        project: Arc::from(project),
        previous_totals: None,
        current_model: None,
        current_model_is_fallback: false,
        current_service_tier: None,
        fallback_timestamp: file_modified_timestamp(path),
        identity: fs::metadata(path)
            .ok()
            .as_ref()
            .map(FileIdentity::from_metadata),
        seen_counters: crate::fast::FxHashSet::default(),
        seen_headless: crate::fast::FxHashMap::default(),
        replay_headless: crate::fast::FxHashMap::default(),
        replaying: false,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use turbotokens_test_support::fs_fixture;

    use super::*;

    impl CodexLiveState {
        fn feed_bytes(
            &mut self,
            dir: &Path,
            path: &Path,
            bytes: &[u8],
            events: &mut Vec<LiveEvent>,
        ) {
            self.feed_scan_bytes(&LiveScan::default(), dir, path, bytes, events);
        }

        fn poll_file(
            &mut self,
            dir: &Path,
            path: &Path,
            metadata: &fs::Metadata,
            events: &mut Vec<LiveEvent>,
        ) {
            self.poll_scan_file(&LiveScan::default(), dir, path, metadata, events);
        }
    }

    fn live_state() -> CodexLiveState {
        let mut state = CodexLiveState::new(
            &SharedArgs {
                mode: CostMode::Calculate,
                timezone: Some("UTC".to_string()),
                offline: true,
                ..SharedArgs::default()
            },
            AlertThresholds::default(),
        );
        // Match the fixed timestamp token_count_line stamps on its entries.
        state.book.today = "2026-07-27".to_string();
        state
    }

    fn token_count_line(input: u64, cached: u64, output: u64, reasoning: u64) -> String {
        format!(
            r#"{{"timestamp":"2026-07-27T18:00:00.000Z","type":"event_msg","payload":{{"type":"token_count","info":{{"model":"gpt-5","last_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"reasoning_output_tokens":{reasoning},"total_tokens":{}}}}}}}}}"#,
            input + output
        )
    }

    #[test]
    fn live_defaults_follow_the_source_directory_and_yield_to_recorded_tiers() {
        let fixture = fs_fixture!({
            "fast/config.toml": "service_tier = 'priority'",
            "standard/config.toml": "service_tier = 'standard'",
        });
        let fast = fixture.path("fast");
        let standard = fixture.path("standard");
        let mut state = live_state();
        state.home_tiers =
            crate::speed::HomeTiers::from_homes(vec![fast.clone(), standard.clone()]);
        state.speed = CodexSpeed::Auto.into();
        let mut pricing = PricingMap::default();
        pricing.load_json(
            r#"{"gpt-5":{"input_cost_per_token":0.000001,
            "output_cost_per_token":0.000002,"cache_read_input_token_cost":0.0000005,
            "provider_specific_entry":{"fast":2}}}"#,
        );
        state.pricing = Some(pricing);
        let mut events = Vec::new();
        let first = session_meta("a", "2026-07-27T17:58:00.001Z");
        let second = session_meta("b", "2026-07-27T17:58:00.002Z");
        let usage = cumulative(120, 20, 10, false);
        let dirs = [fast.join("archived_sessions"), standard.join("sessions")];
        for (dir, header) in dirs.iter().zip([&first, &second]) {
            state.feed_bytes(
                dir,
                &dir.join("rollout.jsonl"),
                format!("{header}{usage}").as_bytes(),
                &mut events,
            );
        }
        assert_eq!(events.len(), 2);
        assert!((state.book.today_totals.cost - 0.00039).abs() < 1e-12);
        let recorded = r#"{"type":"event_msg","timestamp":"2026-07-27T17:59:00Z","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"standard"}}}"#;
        state.feed_bytes(
            &standard,
            &standard.join("copy.jsonl"),
            format!("{first}{recorded}\n{usage}").as_bytes(),
            &mut events,
        );
        assert_eq!(events.len(), 2);
        assert!((state.book.today_totals.cost - 0.00026).abs() < 1e-12);
    }

    #[test]
    fn maps_token_count_lines_like_the_report_path() {
        let dir = Path::new("/tmp/codex/sessions");
        let path = Path::new("/tmp/codex/sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();

        state.feed_bytes(
            dir,
            path,
            format!("{}\n", token_count_line(100, 10, 50, 5)).as_bytes(),
            &mut events,
        );

        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.session_id.as_ref(), "session-a");
        assert_eq!(event.project.as_ref(), "codex");
        assert_eq!(event.model.as_deref(), Some("gpt-5"));
        assert_eq!(event.agent, "codex");
        // input = input - cached, cacheRead = cached, output keeps reasoning.
        assert_eq!(event.usage.input_tokens, 90);
        assert_eq!(event.usage.cache_read_input_tokens, 10);
        assert_eq!(event.usage.output_tokens, 50);
        assert_eq!(event.total_tokens(), 150);
        assert_eq!(state.book.today_totals.total(), 150);
    }

    #[test]
    fn buffers_a_partial_line_until_its_newline_arrives() {
        let dir = Path::new("/tmp/codex/sessions");
        let path = Path::new("/tmp/codex/sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let line = token_count_line(100, 10, 50, 5);
        let split = line.len() / 2;

        state.feed_bytes(dir, path, line.as_bytes()[..split].as_ref(), &mut events);
        assert!(events.is_empty());

        state.feed_bytes(
            dir,
            path,
            format!("{}\n", &line[split..]).as_bytes(),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        let cursor = state.cursors.get(path).unwrap();
        assert_eq!(cursor.cursor.offset as usize, line.len() + 1);
        assert!(cursor.cursor.tail.is_empty());
    }

    #[test]
    fn maps_whitespace_formatted_token_count_lines() {
        let mut state = live_state();
        let mut events = Vec::new();
        let line = token_count_line(100, 10, 50, 5).replace("\":", "\": ");
        state.feed_bytes(
            Path::new("/tmp/codex/sessions"),
            Path::new("/tmp/codex/sessions/session-a.jsonl"),
            format!("{line}\n").as_bytes(),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model.as_deref(), Some("gpt-5"));
        assert_eq!(events[0].usage.input_tokens, 90);
        assert_eq!(events[0].usage.cache_read_input_tokens, 10);
        assert_eq!(events[0].usage.output_tokens, 50);
        assert_eq!(events[0].total_tokens(), 150);
        assert_eq!(state.book.today_totals.total(), 150);
    }

    #[test]
    fn deltas_cumulative_total_token_usage_like_the_report_path() {
        let dir = Path::new("/tmp/codex/sessions");
        let path = Path::new("/tmp/codex/sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let cumulative = |input: u64, output: u64| {
            format!(
                r#"{{"timestamp":"2026-07-27T18:00:00.000Z","type":"event_msg","payload":{{"type":"token_count","info":{{"model":"gpt-5","total_token_usage":{{"input_tokens":{input},"cached_input_tokens":0,"output_tokens":{output},"reasoning_output_tokens":0,"total_tokens":{}}}}}}}}}"#,
                input + output
            )
        };

        state.feed_bytes(
            dir,
            path,
            format!("{}\n{}\n", cumulative(100, 50), cumulative(160, 80)).as_bytes(),
            &mut events,
        );

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].usage.input_tokens, 100);
        assert_eq!(events[1].usage.input_tokens, 60);
        assert_eq!(events[1].usage.output_tokens, 30);
        assert_eq!(state.book.today_totals.total(), 150 + 90);
    }

    #[test]
    fn picks_up_appends_through_poll_file() {
        let fixture = fs_fixture!({
            "sessions/session-a.jsonl": format!("{}\n", token_count_line(100, 10, 50, 5)),
        });
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let metadata = fs::metadata(&path).unwrap();
        state.poll_file(&dir, &path, &metadata, &mut events);
        assert_eq!(events.len(), 1);

        use std::io::Write as _;
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", token_count_line(40, 0, 10, 0)).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        state.poll_file(&dir, &path, &metadata, &mut events);

        assert_eq!(events.len(), 2);
        assert_eq!(events[1].usage.input_tokens, 40);
        assert_eq!(state.book.today_totals.total(), 150 + 50);
    }

    fn cumulative(input: u64, cached: u64, output: u64, reset: bool) -> String {
        let usage = json!({"input_tokens": input, "cached_input_tokens": cached,
            "output_tokens": output, "total_tokens": input + output});
        let mut info = json!({"model": "gpt-5", "total_token_usage": usage});
        if reset {
            info["last_token_usage"] = usage;
        }
        format!(
            "{}\n",
            json!({"type": "event_msg", "timestamp": "2026-07-27T18:00:00.000Z",
            "payload": {"type": "token_count", "info": info}})
        )
    }

    #[test]
    fn same_timestamp_advances_survive_duplicates_and_a_longer_copy() {
        let first = cumulative(120, 20, 10, false);
        let next = cumulative(240, 40, 20, false);
        let fast = r#"{"timestamp":"2026-07-27T17:59:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}"#;
        // A shorter original overlaps a copy that continues in a new file.
        // Both increments have identical times, models and token deltas.
        let extended = format!("{fast}\n{first}{next}{next}");
        let fixture = fs_fixture!({
            "sessions/partial.jsonl": &first,
            "sessions/complete.jsonl": &extended,
        });
        let dir = fixture.path("sessions");
        for single_thread in [true, false] {
            let events = crate::load_codex_events_from_directory(&dir, single_thread).unwrap();
            assert_eq!(events.len(), 2);
            assert!(
                events.iter().all(
                    |e| e.output_tokens == 10 && e.service_tier == Some(CodexServiceTier::Fast)
                )
            );
            let shared = SharedArgs {
                single_thread,
                timezone: Some("UTC".to_string()),
                ..SharedArgs::default()
            };
            let groups =
                crate::aggregate::load_groups_from_directory(&dir, &shared, AgentReportKind::Daily)
                    .unwrap();
            let usage = &groups["2026-07-27"].models["gpt-5"];
            assert_eq!(usage.output_tokens, 20);
            assert_eq!(usage.recorded_fast_usage.output_tokens, 20);
            assert_eq!(usage.total_tokens, 260);
        }

        for short_first in [true, false] {
            let mut state = live_state();
            let mut events = Vec::new();
            let mut logs = [("partial.jsonl", &first), ("complete.jsonl", &extended)];
            if !short_first {
                logs.reverse();
            }
            for (name, bytes) in logs {
                state.feed_bytes(&dir, &dir.join(name), bytes.as_bytes(), &mut events);
            }
            assert_eq!(events.len(), 2);
            assert_eq!(state.book.today_totals.output_tokens, 20);
            assert_eq!(state.book.today_totals.total(), 260);
        }
    }

    fn session_meta(id: &str, start: &str) -> String {
        format!(
            "{}\n",
            json!({"type":"session_meta","timestamp":"2026-07-27T17:58:00Z",
                "payload":{"id":id,"timestamp":start,"cwd":"/same-worktree"}})
        )
    }

    fn check_rollouts(files: [&str; 3], expected: usize, fast: usize) {
        let fixture = fs_fixture!({
            "sessions/a.jsonl": files[0],
            "sessions/b.jsonl": files[1],
            "sessions/c.jsonl": files[2],
        });
        let dir = fixture.path("sessions");
        let output = (expected as u64) * 10;
        for single_thread in [true, false] {
            let events = crate::load_codex_events_from_directory(&dir, single_thread).unwrap();
            assert_eq!(events.len(), expected);
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.service_tier == Some(CodexServiceTier::Fast))
                    .count(),
                fast
            );
            let shared = SharedArgs {
                single_thread,
                timezone: Some("UTC".to_string()),
                ..SharedArgs::default()
            };
            let groups =
                crate::aggregate::load_groups_from_directory(&dir, &shared, AgentReportKind::Daily)
                    .unwrap();
            let usage = &groups["2026-07-27"].models["gpt-5"];
            assert_eq!(usage.output_tokens, output);
            assert_eq!(usage.recorded_fast_usage.output_tokens, fast as u64 * 10);
        }
        let mut state = live_state();
        let mut pricing = PricingMap::default();
        pricing.load_json(
            r#"{"gpt-5":{"input_cost_per_token":0.000001,
            "output_cost_per_token":0.000002, "cache_read_input_token_cost":0.0000005,
            "provider_specific_entry":{"fast":2}}}"#,
        );
        state.pricing = Some(pricing);
        state.speed = CodexSpeed::Auto.into();
        let mut events = Vec::new();
        for (name, contents) in ["a.jsonl", "b.jsonl", "c.jsonl"].into_iter().zip(files) {
            for chunk in contents.as_bytes().chunks(31) {
                state.feed_bytes(&dir, &dir.join(name), chunk, &mut events);
            }
        }
        assert_eq!(events.len(), expected);
        assert_eq!(state.book.today_totals.output_tokens, output);
        // 100 uncached + 20 cached + 10 output at the synthetic rates above.
        let cost = 0.00013 * (expected + fast) as f64;
        assert!((state.book.today_totals.cost - cost).abs() < 1e-12);
        assert!((events.iter().map(|event| event.cost).sum::<f64>() - cost).abs() < 1e-12);
    }

    #[test]
    fn the_active_session_header_applies_to_each_counter() {
        let a = session_meta("a", "2026-07-27T17:58:00.001Z");
        let b = session_meta("b", "2026-07-27T17:58:00.002Z");
        let row = cumulative(120, 20, 10, false);
        let first = format!("{a}{row}");
        let fast = r#"{"timestamp":"2026-07-27T17:59:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}"#;
        for prefix in ["\n", "{}\n", &a] {
            check_rollouts([&first, &format!("{prefix}{b}{row}"), ""], 2, 0);
        }
        check_rollouts([&first, &format!("{b}{a}{row}"), ""], 1, 0);
        check_rollouts([&format!("{a}{fast}\n{row}{b}{row}"), "", ""], 2, 1);
        let earlier = row.replace("18:00:00", "17:59:59");
        check_rollouts([&format!("{fast}\n{earlier}{b}{row}"), "", ""], 2, 1);
    }

    #[test]
    fn copies_cannot_reprice_a_different_session() {
        let a = session_meta("a", "2026-07-27T17:58:00.001Z");
        let b = session_meta("b", "2026-07-27T17:58:00.002Z");
        let alias = session_meta("b", "2026-07-27T17:58:00.001Z");
        let row = cumulative(120, 20, 10, false);
        let last = token_count_line(120, 20, 10, 0);
        let tier = |name| {
            format!(
                "{}\n",
                json!({"timestamp":"2026-07-27T17:59:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":name}}})
            )
        };
        let standard = tier("default");
        let first = format!("{a}{}{row}", tier("priority"));
        let second = format!("{b}{standard}{row}");
        let partial = format!("{a}{}{last}\n{b}{standard}{last}\n", tier("priority"));
        check_rollouts([&partial, "", ""], 1, 0);
        check_rollouts([&partial, &first, &second], 2, 1);
        check_rollouts([&first, &second, &partial], 2, 1);
        for copy in [
            second.clone(),
            format!("{alias}{standard}{row}"),
            format!("{b}{standard}{last}\n"),
            format!("{standard}{row}"),
        ] {
            for order in [
                [0, 1, 2],
                [0, 2, 1],
                [1, 0, 2],
                [1, 2, 0],
                [2, 0, 1],
                [2, 1, 0],
            ] {
                check_rollouts(order.map(|i| [&*first, &*second, &*copy][i]), 2, 1);
            }
        }
    }

    #[test]
    fn resolve_each_fork_against_its_own_parent_segment() {
        let row = cumulative(120, 20, 10, false);
        let next = cumulative(360, 60, 30, false);
        let a = session_meta("a", "2026-07-27T17:58:00.001Z");
        let c = session_meta("c", "2026-07-27T17:58:00.003Z");
        let fork = json!({"type":"session_meta","timestamp":"2026-07-27T18:00:00Z",
            "payload":{"id":"b","forked_from_id":"a","timestamp":"2026-07-27T17:58:00.002Z"}});
        let empty_fork =
            json!({"type":"session_meta","payload":{"id":"c","forked_from_id":"missing"}});
        let parent = format!("{a}{row}");
        let child = format!("{fork}\n{row}{next}");
        let unrelated = format!("{c}{}", cumulative(480, 80, 40, false));
        let earlier = unrelated.replace("18:00:00", "17:59:59");
        let later = cumulative(600, 100, 50, false).replace("18:00:00", "18:00:10");
        for (first, second, expected) in [
            (parent.clone(), format!("{c}{child}"), 30),
            (parent.clone(), format!("{empty_fork}\n{child}"), 30),
            (parent.clone(), format!("{unrelated}{child}"), 70),
            (format!("{unrelated}{parent}"), child.clone(), 70),
            (format!("{parent}{child}"), String::new(), 30),
            // The parent is missing. Only the two turns at the fork instant
            // should match the burst heuristic. Ignore the inherited header.
            (
                format!("{earlier}{fork}\n{a}{row}{next}{later}"),
                String::new(),
                60,
            ),
        ] {
            check_fork_totals([&first, &second, ""], expected);
        }
    }

    #[test]
    fn forks_ignore_preamble_metadata_and_match_overlapping_parent_copies() {
        let a = session_meta("a", "2026-07-27T17:59:15Z");
        let fork = json!({"type":"session_meta","timestamp":"2026-07-27T18:00:00Z",
            "payload":{"id":"b","forked_from_id":"a","timestamp":"2026-07-27T18:00:00Z"}});
        let one = cumulative(120, 20, 10, false);
        let two = cumulative(360, 60, 30, false);
        let three = cumulative(720, 120, 60, false).replace("18:00:00", "18:00:05");
        let short = format!("{a}{}", one.replace("18:00:00", "17:59:30"));
        let full = format!("{short}{}", two.replace("18:00:00", "17:59:50"));
        for before_header in [
            r#"{"type":"turn_context","payload":{"model":"gpt-5"}}"#,
            r#"{"timestamp":"2026-07-27T18:00:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}"#,
            r#"{"timestamp":"2026-07-27T18:00:00Z","type":"event_msg","payload":{"type":"token_count","info":null}}"#,
            &cumulative(0, 0, 0, false),
        ] {
            let child = format!("{fork}\n{before_header}\n{a}{one}{two}");
            check_fork_totals([&short, &child, ""], 30);
        }
        let child = format!("{fork}\n{one}{two}{three}");
        let c = session_meta("c", "2026-07-27T17:59:40Z");
        let embedded = format!("{c}{full}");
        let merged = format!("{short}{embedded}");
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            check_fork_totals(order.map(|i| [&*short, &*full, &*child][i]), 60);
            check_fork_totals(order.map(|i| [&*short, &*embedded, &*child][i]), 60);
            check_fork_totals(order.map(|i| [&*merged, "", &*child][i]), 60);
        }

        // The other parent copy starts with a different turn. Its second
        // delta matches the child's own turn and cannot extend the replay.
        let other = format!(
            "{a}{}{}",
            cumulative(480, 80, 40, false).replace("18:00:00", "17:59:30"),
            cumulative(720, 120, 60, false).replace("18:00:00", "17:59:50"),
        );
        let own = format!("{fork}\n{one}{}", two.replace("18:00:00", "18:00:05"));
        check_fork_totals([&other, &short, &own], 90);
        check_fork_totals([&short, &other, &own], 90);

        // Bound every version at the fork even when a later parent event
        // matches the child's next turn.
        let continued = format!("{short}{}", two.replace("18:00:00", "18:00:10"));
        check_fork_totals([&short, &continued, &own], 50);
    }

    fn unanchored_child() -> String {
        format!(
            "{}\n",
            json!({"type":"session_meta","timestamp":"2026-07-27T18:00:00Z",
            "payload":{"id":"b","forked_from_id":"a","timestamp":"2026-07-27T18:00:00Z"}})
        )
    }

    #[test]
    fn split_fork_burst_matches_batch_before_and_after_delayed_parent() {
        use std::io::Write as _;
        let first = cumulative(1000, 100, 200, false);
        let second = cumulative(3000, 300, 600, false).replace(".000Z", ".010Z");
        let own = cumulative(7000, 700, 1400, false).replace("18:00:00", "18:00:06");
        let parent = format!(
            "{}{}{}",
            session_meta("a", "2026-07-27T17:58:00Z"),
            first.replace("18:00:00", "17:59:00"),
            second.replace("18:00:00", "17:59:10")
        );
        for during_startup in [true, false] {
            let fixture = fs_fixture!({"sessions/b.jsonl": unanchored_child()});
            let dir = fixture.path("sessions");
            let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
            let mut state = live_state();
            let mut events = Vec::new();
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(dir.join("b.jsonl"))
                .unwrap();
            if !during_startup {
                state.scan_sources(&sources, false, &mut events);
                state.live = true;
            }
            for piece in [&first[..], "{}\n", &second[..10], &second[10..]] {
                file.write_all(piece.as_bytes()).unwrap();
                state.scan_sources(&sources, false, &mut events);
                state.live = true;
                assert!(events.is_empty());
                assert_eq!(state.book.today_totals.output_tokens, 0);
            }
            write!(file, "{own}").unwrap();
            let child = format!("{}{first}{second}{own}", unanchored_child());
            for (ancestor, expected) in [("", 800), (parent.as_str(), 1400)] {
                fs::write(dir.join("a.jsonl"), ancestor).unwrap();
                state.scan_sources(&sources, false, &mut events);
                assert_eq!(state.book.today_totals.output_tokens, expected);
                check_fork_totals([ancestor, &child, ""], expected);
            }
        }
    }

    #[test]
    fn fork_without_a_burst_releases_first_usage_on_quiet_scan_or_next_event() {
        use std::io::Write as _;
        let first = cumulative(120, 20, 10, false);
        let second = cumulative(360, 60, 30, false).replace("18:00:00", "18:00:05");
        for quiet in [true, false] {
            let fixture = fs_fixture!({"sessions/b.jsonl": unanchored_child()});
            let dir = fixture.path("sessions");
            let path = dir.join("b.jsonl");
            let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
            let mut state = live_state();
            let mut events = Vec::new();
            state.scan_sources(&sources, true, &mut events);
            state.live = true;
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            write!(file, "{first}").unwrap();
            state.scan_sources(&sources, true, &mut events);
            assert!(events.is_empty());
            if quiet {
                let start = state
                    .cursors
                    .get_mut(&path)
                    .unwrap()
                    .fork_start
                    .as_mut()
                    .unwrap();
                start.first.as_mut().unwrap().0 -= ForkStart::PAUSE;
                state.scan_sources(&sources, true, &mut events);
                assert_eq!(state.book.today_totals.output_tokens, 10);
            }
            write!(file, "{second}").unwrap();
            state.scan_sources(&sources, true, &mut events);
            assert_eq!(state.book.today_totals.output_tokens, 30);
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].usage.output_tokens, 10);
            assert_eq!(events[1].usage.output_tokens, 20);
        }
    }

    #[test]
    fn a_new_fork_finds_parent_segments_appended_between_scans() {
        use std::io::Write as _;
        let parent = session_meta("a", "2026-07-27T17:59:15Z");
        let fork = |id| {
            format!(
                "{}\n",
                json!({"type":"session_meta","timestamp":"2026-07-27T18:00:00Z",
            "payload":{"id":id,"forked_from_id":"a","timestamp":"2026-07-27T18:00:00Z"}})
            )
        };
        let one = cumulative(120, 20, 10, false);
        let two = cumulative(360, 60, 30, false);
        let short = format!("{parent}{}", one.replace("18:00:00", "17:59:30"));
        let full = format!("{short}{}", two.replace("18:00:00", "17:59:50"));
        let fixture = fs_fixture!({"sessions/a.jsonl": &short});
        let dir = fixture.path("sessions");
        let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
        let mut state = live_state();
        let mut events = Vec::new();
        state.scan_sources(&sources, false, &mut events);
        assert!(state.replay_headers.is_empty());
        let own = two.replace("18:00:00", "18:00:05");
        fs::write(dir.join("b.jsonl"), format!("{}{one}{own}", fork("b"))).unwrap();
        state.scan_sources(&sources, false, &mut events);
        assert_eq!(state.book.today_totals.output_tokens, 30);

        // Split the second A header's marker across the index reader's
        // buffer boundary. Its offset is also used to seek to this segment.
        let c = session_meta("c", "2026-07-27T17:59:40Z");
        let padding = 128 * 1024 - short.len() - c.len() - full.find("session_meta").unwrap() - 6;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("a.jsonl"))
            .unwrap();
        write!(file, "{c}{}\n{full}", " ".repeat(padding)).unwrap();
        let three = cumulative(720, 120, 60, false).replace("18:00:00", "18:00:15");
        fs::write(
            dir.join("d.jsonl"),
            format!("{}{one}{two}{three}", fork("d")),
        )
        .unwrap();
        state.scan_sources(&sources, false, &mut events);
        assert_eq!(state.book.today_totals.output_tokens, 80);
        state.scan_sources(&sources, false, &mut events);
        assert_eq!(state.book.today_totals.output_tokens, 80);
    }

    fn check_fork_totals(files: [&str; 3], expected: u64) {
        let fixture = fs_fixture!({
            "sessions/a.jsonl": files[0],
            "sessions/b.jsonl": files[1],
            "sessions/c.jsonl": files[2],
        });
        let dir = fixture.path("sessions");
        let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
        for single_thread in [true, false] {
            let events = crate::load_codex_events_from_directory(&dir, single_thread).unwrap();
            assert_eq!(
                events.iter().map(|e| e.output_tokens).sum::<u64>(),
                expected
            );
            let shared = SharedArgs {
                single_thread,
                timezone: Some("UTC".to_string()),
                ..SharedArgs::default()
            };
            let groups =
                crate::aggregate::load_groups_from_directory(&dir, &shared, AgentReportKind::Daily)
                    .unwrap();
            assert_eq!(groups["2026-07-27"].models["gpt-5"].output_tokens, expected);
            let mut state = live_state();
            let mut events = Vec::new();
            state.scan_sources(&sources, single_thread, &mut events);
            assert_eq!(state.book.today_totals.output_tokens, expected);
        }
    }

    #[test]
    fn independent_session_counters_survive_matching_clocks_and_copies() {
        let a = session_meta("session-a", "2026-07-27T17:58:00.001Z");
        let b = session_meta("session-b", "2026-07-27T17:58:00.002Z");
        let renamed = session_meta("renamed", "2026-07-27T10:58:00.001-07:00");
        let resumed = session_meta("session-b", "2026-07-27T17:58:01.000Z");
        let first = cumulative(120, 20, 10, false);
        let second = cumulative(240, 40, 20, false);
        let rows = format!("{first}{second}");
        let partial = format!("{}\n", token_count_line(120, 20, 10, 0));
        let files = [
            ("a.jsonl", format!("{a}{rows}")),
            ("b.jsonl", format!("{b}{rows}")),
            ("renamed.jsonl", format!("{renamed}{first}")),
            ("resumed.jsonl", format!("{resumed}{rows}")),
            ("legacy.jsonl", rows),
            ("tail.jsonl", partial),
        ];
        let fixture = fs_fixture!({
            "sessions/a.jsonl": &files[0].1,
            "sessions/b.jsonl": &files[1].1,
            "sessions/renamed.jsonl": &files[2].1,
            "sessions/resumed.jsonl": &files[3].1,
            "sessions/legacy.jsonl": &files[4].1,
            "sessions/tail.jsonl": &files[5].1,
        });
        let dir = fixture.path("sessions");
        for single_thread in [true, false] {
            let events = crate::load_codex_events_from_directory(&dir, single_thread).unwrap();
            assert_eq!(events.len(), 4);
            let shared = SharedArgs {
                single_thread,
                timezone: Some("UTC".to_string()),
                ..SharedArgs::default()
            };
            let groups =
                crate::aggregate::load_groups_from_directory(&dir, &shared, AgentReportKind::Daily)
                    .unwrap();
            let group = &groups["2026-07-27"];
            assert_eq!(group.output_tokens, 40);
            assert_eq!(group.total_tokens, 520);
        }

        for reverse in [false, true] {
            let mut state = live_state();
            let mut events = Vec::new();
            let mut logs = files.iter().collect::<Vec<_>>();
            if reverse {
                logs.reverse();
            }
            for (name, bytes) in logs {
                for chunk in bytes.as_bytes().chunks(37) {
                    state.feed_bytes(&dir, &dir.join(name), chunk, &mut events);
                }
            }
            assert_eq!(events.len(), 4);
            assert_eq!(state.book.today_totals.output_tokens, 40);
            assert_eq!(state.book.today_totals.total(), 520);
        }
    }

    #[test]
    fn last_only_copies_enrich_matching_cumulative_rows_in_either_order() {
        let mut full = String::new();
        let mut copy = String::from(
            r#"{"timestamp":"2026-07-27T17:59:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}"#,
        );
        copy.push('\n');
        for n in 1..=3 {
            let mut row = json!({"timestamp": format!("2026-07-27T18:00:0{n}.000Z"),
                "type":"event_msg","payload":{"type":"token_count","info":{
                "model":"gpt-5", "last_token_usage":{"input_tokens":120, "output_tokens":10}
            }}});
            copy.push_str(&format!("{row}\n"));
            row["payload"]["info"]["total_token_usage"] =
                json!({"input_tokens": 120*n, "output_tokens": 10*n});
            full.push_str(&format!("{row}\n"));
        }
        for (a, b) in [(&full, &copy), (&copy, &full)] {
            let fixture = fs_fixture!({"sessions/a.jsonl": a, "sessions/b.jsonl": b});
            let dir = fixture.path("sessions");
            for single_thread in [true, false] {
                let events = crate::load_codex_events_from_directory(&dir, single_thread).unwrap();
                assert_eq!(events.len(), 3);
                assert!(
                    events
                        .iter()
                        .all(|e| e.service_tier == Some(CodexServiceTier::Fast))
                );
                let shared = SharedArgs {
                    single_thread,
                    timezone: Some("UTC".to_string()),
                    ..SharedArgs::default()
                };
                let groups = crate::aggregate::load_groups_from_directory(
                    &dir,
                    &shared,
                    AgentReportKind::Daily,
                )
                .unwrap();
                let usage = &groups["2026-07-27"].models["gpt-5"];
                assert_eq!(usage.output_tokens, 30);
                assert_eq!(usage.recorded_fast_usage.output_tokens, 30);
            }

            for same_file in [false, true] {
                let mut state = live_state();
                let mut events = Vec::new();
                state.feed_bytes(&dir, &dir.join("a.jsonl"), a.as_bytes(), &mut events);
                state.feed_bytes(
                    &dir,
                    &dir.join(if same_file { "a.jsonl" } else { "b.jsonl" }),
                    b.as_bytes(),
                    &mut events,
                );
                assert_eq!(events.len(), 3);
                assert_eq!(state.book.today_totals.output_tokens, 30);
            }
        }
    }

    #[test]
    fn a_partial_copy_read_before_its_full_log_counts_the_session_once() {
        let line = |t: u32, kind: &str, payload: serde_json::Value| {
            format!(
                "{}\n",
                json!({"timestamp": format!("2026-07-27T01:00:0{t}.000Z"), "type": kind, "payload": payload})
            )
        };
        let count = |j: u64| {
            json!({"input_tokens":100*j, "cached_input_tokens":20*j,
            "output_tokens":10*j, "reasoning_output_tokens":2*j, "total_tokens":110*j})
        };
        let head = line(
            0,
            "session_meta",
            json!({"id":"0198a8bb-9167-72e4-b71b-c6c2f03b3ac7",
                "timestamp":"2026-07-27T01:00:00.000Z", "cwd":"/synthetic"}),
        ) + &line(0, "turn_context", json!({"model":"gpt-5"}));
        // Cumulative counters 15, 18, 18 (a repeated counter at a new time) and 21.
        for with_last in [false, true] {
            let rows: Vec<String> = [(1, 15, 15), (2, 18, 3), (3, 18, 3), (4, 21, 3)]
                .into_iter()
                .map(|(t, total, last)| {
                    let mut info = json!({"model":"gpt-5", "total_token_usage": count(total)});
                    if with_last {
                        info["last_token_usage"] = count(last);
                    }
                    line(t, "event_msg", json!({"type":"token_count", "info": info}))
                })
                .collect();
            let full = head.clone() + &rows.concat();
            let copy = head.clone() + &rows[2..].concat();
            let fixture = fs_fixture!({"sessions/a.jsonl": &full, "sessions/b.jsonl": &copy});
            let dir = fixture.path("sessions");
            let shared = SharedArgs {
                timezone: Some("UTC".to_string()),
                ..SharedArgs::default()
            };
            let groups =
                crate::aggregate::load_groups_from_directory(&dir, &shared, AgentReportKind::Daily)
                    .unwrap();
            let report = groups["2026-07-27"].models["gpt-5"].output_tokens;
            assert_eq!(report, 210, "with_last={with_last}");

            for copy_first in [true, false] {
                let order = if copy_first {
                    [("b.jsonl", &copy), ("a.jsonl", &full)]
                } else {
                    [("a.jsonl", &full), ("b.jsonl", &copy)]
                };
                // The stream starts with one file and discovers the other later.
                let fixture = fs_fixture!({"sessions/.keep": ""});
                let dir = fixture.path("sessions");
                let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
                let mut state = live_state();
                let mut events = Vec::new();
                for (name, body) in order {
                    fs::write(dir.join(name), body).unwrap();
                    state.scan_sources(&sources, false, &mut events);
                    state.live = true;
                }
                assert_eq!(
                    state.book.today_totals.output_tokens, report,
                    "with_last={with_last} copy_first={copy_first}"
                );
            }

            // The full log can arrive already holding a new turn. Only that
            // turn is new spend: the replayed prefix must not take its place.
            let mut info = json!({"model":"gpt-5", "total_token_usage": count(24)});
            if with_last {
                info["last_token_usage"] = count(3);
            }
            let grown =
                full.clone() + &line(5, "event_msg", json!({"type":"token_count", "info": info}));
            let fixture = fs_fixture!({"sessions/b.jsonl": &copy});
            let dir = fixture.path("sessions");
            let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
            let mut state = live_state();
            let mut events = Vec::new();
            state.scan_sources(&sources, false, &mut events);
            state.live = true;
            events.clear();
            fs::write(dir.join("a.jsonl"), &grown).unwrap();
            state.scan_sources(&sources, false, &mut events);
            assert_eq!(
                state.book.today_totals.output_tokens, 240,
                "with_last={with_last}"
            );
            let emitted: Vec<(i64, u64)> = events
                .iter()
                .map(|e| (e.timestamp_ms % 60_000 / 1000, e.total_tokens()))
                .collect();
            // The new turn comes first. With last-turn counters the copy never
            // paid for t1, so t1 follows as late history; a cumulative copy's
            // first counter already covered it.
            let expected: &[(i64, u64)] = if with_last {
                &[(5, 330), (1, 1650)]
            } else {
                &[(5, 330)]
            };
            assert_eq!(emitted, expected, "with_last={with_last}");

            // Another session can appear in the same scan with an earlier
            // clock. Its turn is new spend even though older than paid rows.
            let other = line(
                0,
                "session_meta",
                json!({"id":"0198a8bb-9167-72e4-b71b-c6c2f03b3ac8",
                    "timestamp":"2026-07-27T01:00:00.000Z", "cwd":"/synthetic"}),
            ) + &line(0, "turn_context", json!({"model":"gpt-5"}))
                + &line(
                    2,
                    "event_msg",
                    json!({"type":"token_count", "info": {"model":"gpt-5",
                        "total_token_usage": count(5), "last_token_usage": count(5)}}),
                );
            let fixture = fs_fixture!({"sessions/b.jsonl": &copy});
            let dir = fixture.path("sessions");
            let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
            let mut state = live_state();
            let mut events = Vec::new();
            state.scan_sources(&sources, false, &mut events);
            state.live = true;
            events.clear();
            fs::write(dir.join("a.jsonl"), &full).unwrap();
            fs::write(dir.join("c.jsonl"), &other).unwrap();
            state.scan_sources(&sources, false, &mut events);
            assert_eq!(
                state.book.today_totals.output_tokens, 260,
                "with_last={with_last}"
            );
            let emitted: Vec<(i64, u64)> = events
                .iter()
                .map(|e| (e.timestamp_ms % 60_000 / 1000, e.total_tokens()))
                .collect();
            let expected: &[(i64, u64)] = if with_last {
                &[(2, 550), (1, 1650)]
            } else {
                &[(2, 550)]
            };
            assert_eq!(emitted, expected, "other session, with_last={with_last}");

            // A headerless copy cannot name its session. Its full log still
            // repeats the copy's rows, so only that log's prefix is replayed;
            // the unrelated session keeps its place.
            let bare = rows[2..].concat();
            let fixture = fs_fixture!({"sessions/b.jsonl": &bare});
            let dir = fixture.path("sessions");
            let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
            let mut state = live_state();
            let mut events = Vec::new();
            state.scan_sources(&sources, false, &mut events);
            state.live = true;
            events.clear();
            let before = state.book.today_totals.total();
            fs::write(dir.join("a.jsonl"), &full).unwrap();
            fs::write(dir.join("c.jsonl"), &other).unwrap();
            state.scan_sources(&sources, false, &mut events);
            assert_eq!(
                state.book.today_totals.output_tokens, 260,
                "headerless, with_last={with_last}"
            );
            let emitted: Vec<(i64, u64)> = events
                .iter()
                .map(|e| (e.timestamp_ms % 60_000 / 1000, e.total_tokens()))
                .collect();
            assert_eq!(
                emitted.first(),
                Some(&(2, 550)),
                "headerless, with_last={with_last}"
            );
            assert_eq!(
                emitted.iter().map(|(_, tokens)| tokens).sum::<u64>(),
                state.book.today_totals.total() - before,
                "headerless, with_last={with_last}: {emitted:?}"
            );

            // A one-row cumulative copy pays its whole counter at once, so the
            // full log repeats none of its rows. The full log's rows up to the
            // paid time add up to that counter, which marks its prefix; an
            // unrelated session with a row at the same millisecond does not.
            let collide = other
                .replace("3ac8", "3ac9")
                .replace(":02.000Z", ":04.000Z");
            let fixture = fs_fixture!({"sessions/b.jsonl": &rows[3]});
            let dir = fixture.path("sessions");
            let sources = [CodexUsageSource::new_for_test(dir.clone(), dir.clone())];
            let mut state = live_state();
            let mut events = Vec::new();
            state.scan_sources(&sources, false, &mut events);
            state.live = true;
            events.clear();
            let before = state.book.today_totals.total();
            fs::write(dir.join("a.jsonl"), &grown).unwrap();
            fs::write(dir.join("c.jsonl"), &other).unwrap();
            fs::write(dir.join("d.jsonl"), &collide).unwrap();
            state.scan_sources(&sources, false, &mut events);
            assert_eq!(
                state.book.today_totals.output_tokens, 340,
                "one row, with_last={with_last}"
            );
            let emitted: Vec<(i64, u64)> = events
                .iter()
                .map(|e| (e.timestamp_ms % 60_000 / 1000, e.total_tokens()))
                .collect();
            assert_eq!(
                emitted.get(..3),
                Some(&[(2, 550), (4, 550), (5, 330)][..]),
                "one row, with_last={with_last}"
            );
            assert_eq!(
                emitted.iter().map(|(_, tokens)| tokens).sum::<u64>(),
                state.book.today_totals.total() - before,
                "one row, with_last={with_last}: {emitted:?}"
            );
        }
    }

    #[test]
    fn retained_counters_survive_rotation_truncation_and_explicit_resets() {
        let first = cumulative(100, 40, 20, false);
        let second = cumulative(200, 60, 35, false);
        let reset = cumulative(30, 10, 5, true);
        let after_reset = cumulative(40, 12, 8, false);
        let fixture = fs_fixture!({ "sessions/session-a.jsonl": first.clone() });
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let poll = |state: &mut CodexLiveState, events: &mut Vec<LiveEvent>| {
            state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), events);
        };
        poll(&mut state, &mut events);
        assert_eq!(state.book.today_totals.total(), 120);
        // A larger replacement must be read from byte zero, including a new
        // prefix; identical-byte replacements must also remain no-ops.
        for _ in 0..2 {
            let replacement = fixture.path("replacement");
            fs::write(&replacement, format!("{{}}\n{first}{second}")).unwrap();
            fs::rename(&replacement, &path).unwrap();
            poll(&mut state, &mut events);
            assert_eq!(state.book.today_totals.total(), 235);
        }
        fs::write(&path, &second).unwrap();
        poll(&mut state, &mut events);
        assert_eq!(state.book.today_totals.total(), 235);
        let retained = format!("{second}{reset}{after_reset}");
        fs::write(&path, &retained).unwrap();
        poll(&mut state, &mut events);
        assert_eq!(state.book.today_totals.total(), 283);
        // Replaying an earlier, larger cumulative epoch after a reset must
        // not be mistaken for growth of the new epoch.
        let replacement = fixture.path("replacement");
        fs::write(&replacement, format!("{first}{second}{reset}{after_reset}")).unwrap();
        fs::rename(&replacement, &path).unwrap();
        poll(&mut state, &mut events);
        assert_eq!(state.book.today_totals.total(), 283);
        assert_eq!(events.iter().map(LiveEvent::total_tokens).sum::<u64>(), 283);
        assert_eq!(events.len(), 4);
        assert_eq!(state.book.today_totals.input_tokens, 168);
        assert_eq!(state.book.today_totals.cache_read_tokens, 72);
        assert_eq!(state.book.today_totals.output_tokens, 43);
    }

    #[test]
    fn rewind_drops_partial_bytes_but_keeps_accounting_and_later_growth() {
        let first = cumulative(100, 40, 20, false);
        let next = cumulative(200, 60, 35, false);
        let fixture = fs_fixture!({ "sessions/session-a.jsonl": format!("{first}{{\"partial\"") });
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        fs::write(&path, "").unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        // Complete JSON without its newline is still an incomplete record.
        fs::write(&path, format!("{first}{}", next.trim_end())).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(state.book.today_totals.total(), 120);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(state.book.today_totals.total(), 235);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn replay_restores_models_without_rewinding_accounting() {
        let first = cumulative(100, 0, 0, false);
        let second = cumulative(200, 0, 0, false).replace("gpt-5", "gpt-5-mini");
        let context = "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5\"}}\n";
        let history = format!("{context}{first}{second}");
        let fixture = fs_fixture!({"sessions/session-a.jsonl": history.clone()});
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        let replacement = fixture.path("replacement");
        fs::write(&replacement, history).unwrap();
        fs::rename(&replacement, &path).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        let next = cumulative(300, 0, 0, false).replace("\"model\":\"gpt-5\",", "");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(next.as_bytes())
            .unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 3);
        assert_eq!(events[2].model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(events[2].usage.input_tokens, 100);
        assert_eq!(events[2].cost, events[1].cost);
    }

    #[test]
    fn new_logical_session_at_reused_path_starts_a_new_counter() {
        let metadata = |id| format!("{}\n", json!({"type":"session_meta", "payload":{"id":id}}));
        let fixture = fs_fixture!({"sessions/session-a.jsonl": format!("{}{}", metadata("one"), cumulative(100,40,20,false))});
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        let replacement = fixture.path("replacement");
        fs::write(
            &replacement,
            format!("{}{}", metadata("two"), cumulative(30, 10, 5, false)),
        )
        .unwrap();
        fs::rename(&replacement, &path).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 2);
        assert_eq!(state.book.today_totals.total(), 155);
    }

    #[test]
    fn last_usage_only_records_are_not_spent_again_on_replacement() {
        let line = format!("{}\n", token_count_line(100, 40, 20, 0));
        let fixture = fs_fixture!({"sessions/session-a.jsonl": line.clone()});
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        let replacement = fixture.path("replacement");
        fs::write(&replacement, &line).unwrap();
        fs::rename(&replacement, &path).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 1);
        let next = line.replace("18:00:00", "18:00:01");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(next.as_bytes())
            .unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 2);
        assert_eq!(state.book.today_totals.total(), 240);
    }

    #[test]
    fn undated_exec_usage_never_claims_file_modification_as_generation_time() {
        let fixture = fs_fixture!({"sessions/exec.jsonl": "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":4}}\n"});
        let mut state = live_state();
        state.live = true;
        let mut events = Vec::new();
        let path = fixture.path("sessions/exec.jsonl");
        state.poll_file(
            &fixture.path("sessions"),
            &path,
            &fs::metadata(&path).unwrap(),
            &mut events,
        );
        assert_eq!(events[0].total_tokens(), 24);
        assert_eq!(state.burn.rate(), 0.0);
        assert_eq!(state.book.sessions_active(), 0);
    }

    #[test]
    fn headless_replay_preserves_multiplicity_and_counts_later_identical_requests() {
        let line = "{\"type\":\"turn.completed\",\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":40,\"output_tokens\":20}}\n";
        let fixture = fs_fixture!({"sessions/session-a.jsonl": line.repeat(2)});
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 2);
        // Replacement includes one new, otherwise indistinguishable turn.
        let replacement = fixture.path("replacement");
        fs::write(&replacement, line.repeat(3)).unwrap();
        fs::rename(&replacement, &path).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 3);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 4);
        assert_eq!(events.iter().map(LiveEvent::total_tokens).sum::<u64>(), 480);
    }

    #[test]
    fn headless_replay_retains_occurrence_counts_across_aligned_chunks() {
        let line = r#"{"timestamp":"2026-07-27T18:00:00.000Z","type":"turn.completed","model":"gpt-6.3-astra","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20}}"#;
        let chunk = format!("{}{}\n", line, " ".repeat(256 * 1024 - line.len() - 1));
        let fixture = fs_fixture!({"sessions/session-a.jsonl": chunk.repeat(2)});
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 2);
        fs::write(&path, "").unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        fs::write(&path, chunk.repeat(3)).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(state.book.today_totals.total(), 360);
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn headless_replay_identity_does_not_depend_on_an_inferred_model() {
        let first = "{\"timestamp\":\"2026-07-27T18:00:00Z\",\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":0}}\n";
        let second = "{\"timestamp\":\"2026-07-27T18:00:01Z\",\"type\":\"turn.completed\",\"model\":\"gpt-5-mini\",\"usage\":{\"input_tokens\":100,\"output_tokens\":0}}\n";
        let history = format!("{first}{second}");
        let fixture = fs_fixture!({"sessions/session-a.jsonl": history.clone()});
        let dir = fixture.path("sessions");
        let path = fixture.path("sessions/session-a.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        let replacement = fixture.path("replacement");
        fs::write(&replacement, history).unwrap();
        fs::rename(&replacement, &path).unwrap();
        state.poll_file(&dir, &path, &fs::metadata(&path).unwrap(), &mut events);
        assert_eq!(events.len(), 2);
        assert_eq!(state.book.today_totals.total(), 200);
    }

    #[test]
    fn fires_a_token_alert_once_when_todays_totals_cross() {
        let dir = Path::new("/tmp/codex/sessions");
        let path = Path::new("/tmp/codex/sessions/session-a.jsonl");
        let mut state = live_state();
        state.alert_state = AlertState::new(AlertThresholds {
            cost: None,
            tokens: Some(100),
        });
        let mut events = Vec::new();

        state.feed_bytes(
            dir,
            path,
            format!("{}\n", token_count_line(100, 10, 50, 5)).as_bytes(),
            &mut events,
        );

        let fired = state.check_alerts();
        assert_eq!(fired.len(), 1);
        assert_eq!(
            fired[0].metric,
            turbotokens_adapter_common::live::AlertMetric::Tokens
        );
        assert_eq!(fired[0].value, 150.0);
        assert!(state.check_alerts().is_empty());
    }

    #[test]
    fn rolls_today_totals_over_with_the_configured_timezone() {
        let mut state = live_state();
        state.book.today = "1999-01-01".to_string();
        let mut events = Vec::new();
        state.feed_bytes(
            Path::new("/tmp/codex/sessions"),
            Path::new("/tmp/codex/sessions/session-a.jsonl"),
            format!("{}\n", token_count_line(100, 10, 50, 5)).as_bytes(),
            &mut events,
        );
        // The seeded entry is dated 2026-07-27, not the stale "today".
        assert_eq!(state.book.today_totals.total(), 0);

        state.refresh_today();

        assert_ne!(state.book.today, "1999-01-01");
        let expected = if state.book.today == "2026-07-27" {
            150
        } else {
            0
        };
        assert_eq!(state.book.today_totals.total(), expected);
    }
}
