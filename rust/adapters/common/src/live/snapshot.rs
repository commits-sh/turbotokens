//! Reconcile sources which expose replacement snapshots. A refreshed export
//! describes all included rows. It is never a bag of additional usage.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use super::{Burn, Charge, Feed, Frame, LiveBook, LiveEvent, TokenTotals, run_feed};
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
        Self::from_metadata(&fs::metadata(path)?)
    }

    /// Capture the open file's identity, even if its path is replaced later.
    pub fn from_metadata(meta: &fs::Metadata) -> std::io::Result<Self> {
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
    dependency: bool,
}

impl SourceFile {
    pub fn file(path: PathBuf) -> Result<Self> {
        let stamp = Stamp::read(&path)?;
        Ok(Self {
            path,
            stamp,
            wal: None,
            dependency: false,
        })
    }
    /// A dependency can invalidate a snapshot without contributing usage.
    pub fn as_dependency(mut self) -> Self {
        self.dependency = true;
        self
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
    /// Entries carry receipts. A missing charge and a confirmed zero differ.
    const RECORDED_CHARGES: bool = false;
    /// A logical balance can move between records as an export is revised.
    fn group(event: &LiveEvent) -> Arc<str> {
        event.session_id.clone()
    }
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
    rows: HashMap<String, (LiveEvent, Clock, Charge)>,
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
            // Include charge status in snapshot equality. A corrected receipt
            // can change from missing to zero without moving tokens or cost.
            let charge = match (R::RECORDED_CHARGES, entry.data.cost_usd) {
                (true, Some(0.0)) => Charge::RecordedZero,
                (true, None) => Charge::Missing,
                _ => Charge::Other,
            };
            let mut usage = entry.data.message.usage;
            // Claude can expose both cache lifetimes and their sum. Delta
            // accounting must operate on a single effective write bucket.
            usage.cache_creation_input_tokens = usage.cache_creation_token_count();
            usage.cache_creation = None;
            usage.output_tokens = usage.output_tokens.saturating_add(entry.extra_total_tokens);
            let event = LiveEvent {
                timestamp_ms: if clock == Clock::FileDay {
                    0
                } else {
                    entry.timestamp.as_millis()
                },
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
            growth_limit
                .entry(R::group(&event))
                .or_default()
                .add(event.usage, event.cost);
            ordered.push(key.clone());
            if rows.insert(key, (event, clock, charge)).is_some() {
                return Err(turbotokens_core::cli_error(
                    "Duplicate local usage record identifier.",
                ));
            }
        }
        self.files = files;
        if !seed && !rollover && self.rows == rows {
            return Ok(());
        }
        // A better source can replace a provisional estimate, e.g. a Muse
        // child replacing its parent's attribution. Reconcile the logical
        // balance before emitting per-record differences.
        let mut imported = std::collections::HashSet::new();
        let mut net = HashMap::new();
        let mut corrections = Vec::new();
        for (id, prev) in &self.session_high {
            let current = growth_limit.get(id);
            let removed = prev
                .total()
                .saturating_sub(current.map_or(0, TokenTotals::total));
            if removed > 0 {
                self.burn.retract(&[id.to_string()], removed);
            }
            if let Some(current) = current
                && !self.counter_deltas.is_empty()
                && current != prev
            {
                corrections.push((id.clone(), prev.clone()));
            }
        }
        self.session_high
            .retain(|k, _| growth_limit.contains_key(k));
        for (id, total) in &mut growth_limit {
            if !self.session_high.contains_key(id) {
                imported.insert(id.clone());
            }
            let prev = self.session_high.entry(id.clone()).or_default();
            net.insert(id.clone(), total.total().saturating_sub(prev.total()));
            diff(&mut total.input_tokens, &mut prev.input_tokens);
            diff(&mut total.output_tokens, &mut prev.output_tokens);
            diff(&mut total.cache_read_tokens, &mut prev.cache_read_tokens);
            diff(
                &mut total.cache_creation_tokens,
                &mut prev.cache_creation_tokens,
            );
            let cost = total.cost;
            total.cost = (cost - prev.cost).max(0.0);
            prev.cost = cost;
        }
        self.book.today = today;
        self.book.reset();
        let now = utc_now().as_millis();
        self.counter_deltas.retain(|e| {
            e.total_tokens() > 0
                && e.timestamp_ms > now - 300_000
                && growth_limit.contains_key(&e.session_id)
        });
        let old_count = self.counter_deltas.len();
        for key in &ordered {
            let (row, clock, charge) = &rows[key];
            self.book.add_record(row, *clock == Clock::Turn, *charge);
            let mut delta = row.clone();
            let group = R::group(row);
            let prev = self.high.entry(key.clone()).or_default();
            if !self.rows.contains_key(key) && !imported.contains(&group) {
                *prev = TokenTotals::default();
            }
            growth(&mut delta, prev);
            cap(
                &mut delta,
                growth_limit.get_mut(&group).unwrap(),
                net.get_mut(&group).unwrap(),
            );
            let mut label = None;
            let mut timed = false;
            match clock {
                Clock::Turn => timed = true,
                Clock::FileDay => label = Some("fileDay"),
                Clock::DateOnly => label = Some("date"),
                Clock::Counter(last_seen) => {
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
                    .record_keyed(delta.timestamp_ms, delta.total_tokens(), Some(&group));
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
        for (id, before) in corrections {
            correct_counter_growth(
                &mut self.counter_deltas[..old_count],
                &id,
                &before,
                &self.session_high[&id],
                &growth_limit[&id],
            );
        }
        self.counter_deltas.retain(|e| e.total_tokens() > 0);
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
            files: self.files.iter().filter(|f| !f.dependency).count(),
            time_labels: &self.time_labels,
            stale: self.reported_failure,
        })
    }
}

/// Track all four disjoint token buckets. A correction becomes the next baseline.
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
    high.cost = cost;
}

fn diff(value: &mut u64, high: &mut u64) {
    let n = *value;
    *value = n.saturating_sub(*high);
    *high = n;
}

fn cap(delta: &mut LiveEvent, budget: &mut TokenTotals, net: &mut u64) {
    let mut take = |n: &mut u64, left: &mut u64| {
        *n = (*n).min(*left).min(*net);
        *left -= *n;
        *net -= *n;
    };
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

// A writer can replace recent input with a cache hit, or revise the charge
// after the fact. Change the observed buckets in place, preserving their age.
// Only genuinely new tokens consume the growth budget in cap().
fn correct_counter_growth(
    events: &mut [LiveEvent],
    session: &str,
    before: &TokenTotals,
    after: &TokenTotals,
    unused: &TokenTotals,
) {
    fn buckets(t: &TokenTotals) -> [u64; 4] {
        [
            t.input_tokens,
            t.output_tokens,
            t.cache_read_tokens,
            t.cache_creation_tokens,
        ]
    }
    let mut removed = before.total().saturating_sub(after.total());
    let mut reductions = buckets(before);
    for (n, new) in reductions.iter_mut().zip(buckets(after)) {
        *n = n.saturating_sub(new);
    }
    let mut increases = buckets(unused);
    let mut discount = (before.cost - after.cost).max(0.);
    let mut surcharge = if before.total() == after.total() {
        (after.cost - before.cost).max(0.)
    } else {
        0.
    };
    let matching = |e: &&mut LiveEvent| e.session_id.as_ref() == session;
    for event in events.iter_mut().rev().filter(matching) {
        let u = &mut event.usage;
        let mut counts = [
            &mut u.input_tokens,
            &mut u.output_tokens,
            &mut u.cache_read_input_tokens,
            &mut u.cache_creation_input_tokens,
        ];
        let mut shifted = 0;
        for (n, left) in counts.iter_mut().zip(&mut reductions) {
            let cut = (**n).min(*left);
            **n -= cut;
            *left -= cut;
            let deleted = cut.min(removed);
            removed -= deleted;
            shifted += cut - deleted;
        }
        for (n, left) in counts.into_iter().zip(&mut increases) {
            let moved = shifted.min(*left);
            *n += moved;
            *left -= moved;
            shifted -= moved;
        }
        let refund = event.cost.min(discount);
        event.cost -= refund;
        discount -= refund;
        if event.total_tokens() > 0 {
            event.cost += std::mem::take(&mut surcharge);
        }
    }
    // The correction may target a different bucket from the original
    // increment. Never leave more recent growth than the revised balance.
    if removed > 0 {
        for event in events.iter_mut().rev().filter(matching) {
            let u = &mut event.usage;
            for n in [
                &mut u.input_tokens,
                &mut u.output_tokens,
                &mut u.cache_read_input_tokens,
                &mut u.cache_creation_input_tokens,
            ] {
                let cut = (*n).min(removed);
                *n -= cut;
                removed -= cut;
            }
            if removed == 0 {
                break;
            }
        }
    }
}
