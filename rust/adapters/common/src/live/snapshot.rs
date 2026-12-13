//! Reconcile sources which expose replacement snapshots. A refreshed export
//! describes all included rows. It is never a bag of additional usage.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use super::{Burn, Feed, Frame, LiveBook, LiveEvent, TokenTotals, run_feed};
use turbotokens_core::{
    LoadedEntry, PricingMap, Result,
    cli::{LiveArgs, SharedArgs},
    format_date_tz, log_level, parse_tz, utc_now,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub len: u64,
    pub modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        let meta = fs::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            created: meta.created().ok(),
            #[cfg(unix)]
            inode: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    pub fn same_file(&self, old: &Self) -> bool {
        #[cfg(unix)]
        {
            self.inode == old.inode && self.created == old.created
        }
        #[cfg(not(unix))]
        {
            self.created.is_some() && self.created == old.created
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    pub path: PathBuf,
    pub stamp: Stamp,
    wal: Option<Stamp>,
}

impl SourceFile {
    pub fn file(path: PathBuf) -> Result<Self> {
        let stamp = Stamp::read(&path)?;
        Ok(Self {
            path,
            stamp,
            wal: None,
        })
    }
    pub fn sqlite(path: PathBuf) -> Result<Self> {
        let mut base = Self::file(path)?;
        let mut name = base.path.as_os_str().to_owned();
        name.push("-wal");
        base.wal = match Stamp::read(Path::new(&name)) {
            Ok(stamp) => Some(stamp),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        Ok(base)
    }
}

/// Counters are aggregates. An update time can date the observed increase
/// but never the full balance present when the process first attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    Turn,
    DateOnly,
    FileDay,
    Counter(Option<i64>),
}

pub struct Sample {
    pub entry: LoadedEntry,
    pub clock: Clock,
}

pub trait Reader {
    const AGENT: &'static str;
    const LABEL: &'static str;
    const PRICING: bool = false;
    fn files(&mut self) -> Result<Vec<SourceFile>>;
    fn rows(
        &mut self,
        files: &[SourceFile],
        shared: &SharedArgs,
        pricing: &PricingMap,
    ) -> Result<Vec<Sample>>;
}

pub fn run<R: Reader>(args: &LiveArgs, reader: R) -> Result<()> {
    run_feed(args, R::AGENT, R::LABEL, Snapshot::new(args, reader))
}

struct Snapshot<R> {
    reader: R,
    shared: SharedArgs,
    pricing: PricingMap,
    files: Vec<SourceFile>,
    rows: HashMap<String, (LiveEvent, Clock)>,
    high: HashMap<String, TokenTotals>,
    session_high: HashMap<Arc<str>, TokenTotals>,
    started: i64,
    counter_deltas: Vec<LiveEvent>,
    time_labels: Vec<Option<&'static str>>,
    book: LiveBook,
    burn: Burn,
    reported_failure: bool,
}

impl<R: Reader> Snapshot<R> {
    fn new(args: &LiveArgs, reader: R) -> Self {
        let shared = args.shared.clone();
        let pricing = if R::PRICING {
            PricingMap::load_with_overrides(
                shared.offline,
                log_level() != Some(0),
                shared.pricing_overrides.iter(),
            )
        } else {
            PricingMap::default()
        };
        let mut book = LiveBook::new(format_date_tz(
            utc_now(),
            parse_tz(shared.timezone.as_deref()).as_ref(),
        ));
        if args.insights {
            book.enable_insights();
        }
        Self {
            reader,
            shared,
            pricing,
            book,
            files: Vec::new(),
            rows: HashMap::new(),
            high: HashMap::new(),
            session_high: HashMap::new(),
            started: utc_now().as_millis(),
            counter_deltas: Vec::new(),
            time_labels: Vec::new(),
            burn: Burn::default(),
            reported_failure: false,
        }
    }

    fn refresh(&mut self, seed: bool, events: &mut Vec<LiveEvent>) -> Result<()> {
        let files = self.reader.files()?;
        let today = format_date_tz(
            utc_now(),
            parse_tz(self.shared.timezone.as_deref()).as_ref(),
        );
        let rollover = today != self.book.today;
        if !seed && !rollover && files == self.files {
            return Ok(());
        }
        let data = self.reader.rows(&files, &self.shared, &self.pricing)?;
        let mut rows = HashMap::with_capacity(data.len());
        let mut ordered = Vec::with_capacity(data.len());
        let mut growth_limit = HashMap::<Arc<str>, TokenTotals>::new();
        for Sample { entry, clock } in data {
            let mut usage = entry.data.message.usage;
            usage.output_tokens = usage.output_tokens.saturating_add(entry.extra_total_tokens);
            let event = LiveEvent {
                timestamp_ms: entry.timestamp.as_millis(),
                date: entry.date,
                project: entry.project,
                session_id: entry.session_id,
                model: entry.model,
                usage,
                cost: entry.cost,
                agent: R::AGENT,
            };
            let key = entry.data.message.id.ok_or_else(|| {
                turbotokens_core::cli_error("Missing local usage record identifier.")
            })?;
            if matches!(clock, Clock::Counter(_)) {
                growth_limit
                    .entry(event.session_id.clone())
                    .or_default()
                    .add(event.usage, event.cost);
            }
            ordered.push(key.clone());
            if rows.insert(key, (event, clock)).is_some() {
                return Err(turbotokens_core::cli_error(
                    "Duplicate local usage record identifier.",
                ));
            }
        }
        self.files = files;
        if !seed && !rollover && self.rows == rows {
            return Ok(());
        }
        // Historical counters can move from a residual to the proper model
        // after a transaction or schema upgrade. Never report that reallocation
        // as a new inference. Cap all models together at net session growth.
        let mut imported = std::collections::HashSet::new();
        for (id, total) in growth_limit.iter_mut() {
            if !self.session_high.contains_key(id) {
                imported.insert(id.clone());
            }
            let high = self.session_high.entry(id.clone()).or_default();
            diff(&mut total.input_tokens, &mut high.input_tokens);
            diff(&mut total.output_tokens, &mut high.output_tokens);
            diff(&mut total.cache_read_tokens, &mut high.cache_read_tokens);
            diff(
                &mut total.cache_creation_tokens,
                &mut high.cache_creation_tokens,
            );
            let cost = total.cost;
            total.cost = (cost - high.cost).max(0.0);
            high.cost = high.cost.max(cost);
        }
        self.book.today = today;
        self.book.reset();
        let now = utc_now().as_millis();
        self.counter_deltas
            .retain(|e| e.timestamp_ms > now - 300_000 && growth_limit.contains_key(&e.session_id));
        for key in &ordered {
            let (row, clock) = &rows[key];
            self.book.add_with_time(row, *clock == Clock::Turn);
            let mut delta = row.clone();
            let prev = self.high.entry(key.clone()).or_default();
            growth(&mut delta, prev);
            let mut label = None;
            let mut timed = false;
            match clock {
                Clock::Turn => timed = true,
                Clock::FileDay => label = Some("fileDay"),
                Clock::DateOnly => label = Some("date"),
                Clock::Counter(last_seen) => {
                    cap(&mut delta, growth_limit.get_mut(&row.session_id).unwrap());
                    label = Some("sessionStart");
                    let existing =
                        !imported.contains(&row.session_id) || row.timestamp_ms >= self.started;
                    if !seed
                        && existing
                        && let Some(t) = last_seen
                        && *t >= row.timestamp_ms
                    {
                        delta.timestamp_ms = *t;
                        label = Some("lastSeen");
                        timed = true;
                    }
                }
            }
            if seed && timed {
                self.book.push_recent(row.clone());
            }
            if delta.total_tokens() == 0 {
                continue;
            }
            if !seed && timed {
                self.burn
                    .record_keyed(delta.timestamp_ms, delta.total_tokens(), Some(key));
                self.book.push_recent(delta.clone());
                if matches!(clock, Clock::Counter(_))
                    && delta.timestamp_ms > now - 300_000
                    && delta.timestamp_ms <= now
                {
                    self.counter_deltas.push(delta.clone());
                }
            }
            events.push(delta);
            self.time_labels.push(label);
        }
        for delta in &self.counter_deltas {
            self.book.observe_counter_growth(delta);
        }
        self.rows = rows;
        Ok(())
    }
}

impl<R: Reader> Feed for Snapshot<R> {
    fn read(&mut self, seed: bool, events: &mut Vec<LiveEvent>) -> Result<Frame<'_>> {
        self.time_labels.clear();
        match self.refresh(seed, events) {
            Ok(()) => self.reported_failure = false,
            Err(error) if seed => return Err(error),
            Err(_) => {
                if !self.reported_failure {
                    eprintln!(
                        "{} input unavailable or incomplete. Retrying without publishing stale totals.",
                        R::LABEL
                    );
                    self.reported_failure = true;
                }
            }
        }
        Ok(Frame {
            book: &self.book,
            burn: &mut self.burn,
            files: self.files.len(),
            time_labels: &self.time_labels,
            stale: self.reported_failure,
        })
    }
}

/// Use bucket-by-bucket high water marks for cumulative counters. Restoring a
/// deleted file, copying it or writing an older export cannot create a burst.
fn growth(delta: &mut LiveEvent, high: &mut TokenTotals) {
    let u = &mut delta.usage;
    diff(&mut u.input_tokens, &mut high.input_tokens);
    diff(&mut u.output_tokens, &mut high.output_tokens);
    diff(
        &mut u.cache_creation_input_tokens,
        &mut high.cache_creation_tokens,
    );
    diff(&mut u.cache_read_input_tokens, &mut high.cache_read_tokens);
    let cost = delta.cost;
    delta.cost = (cost - high.cost).max(0.);
    high.cost = high.cost.max(cost);
}

fn diff(value: &mut u64, high: &mut u64) {
    let n = *value;
    *value = n.saturating_sub(*high);
    *high = (*high).max(n);
}

fn cap(delta: &mut LiveEvent, budget: &mut TokenTotals) {
    fn take(n: &mut u64, left: &mut u64) {
        *n = (*n).min(*left);
        *left -= *n;
    }
    let u = &mut delta.usage;
    take(&mut u.input_tokens, &mut budget.input_tokens);
    take(&mut u.output_tokens, &mut budget.output_tokens);
    take(
        &mut u.cache_read_input_tokens,
        &mut budget.cache_read_tokens,
    );
    take(
        &mut u.cache_creation_input_tokens,
        &mut budget.cache_creation_tokens,
    );
    delta.cost = delta.cost.min(budget.cost);
    budget.cost -= delta.cost;
}
