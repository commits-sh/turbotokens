use std::{
    fs,
    hash::{Hash, Hasher},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use jiff::tz::TimeZone as JiffTimeZone;
use memchr::memmem;
use rustc_hash::FxHasher;

use turbotokens_adapter_common::{
    live::{ByteCursor, total_tokens},
    read_files_parallel,
};
use turbotokens_core::{PricingMap, format_date_tz, log_level, parse_tz, utc_now};

use crate::{
    cli::{CostMode, SharedArgs},
    daily::{
        DailyDedupOutcome, DailyLoadedEntry, DailyRawEntry, DateInterner,
        finish_daily_raw_entry_owned, push_deduped_daily_entry, scan_daily_line,
    },
    fast::{FxHashMap, FxHashSet, SmallIndexVec},
    paths::{extract_project, extract_session_parts, usage_files},
};

/// A verified byte position, any unfinished line and the file's labels.
#[derive(Debug, Default)]
pub(crate) struct FileCursor {
    pub(crate) bytes: ByteCursor,
    project: Arc<str>,
    session_id: Arc<str>,
    stamp: Option<FileStamp>,
    prefix_hash: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    changed: Option<u64>,
}

impl FileStamp {
    fn new(_path: &Path, metadata: &fs::Metadata) -> Self {
        Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (metadata.dev(), metadata.ino())
            },
            #[cfg(unix)]
            changed: {
                use std::os::unix::fs::MetadataExt;
                (metadata.ctime(), metadata.ctime_nsec())
            },
            #[cfg(windows)]
            changed: crate::windows_change_time::change_time(_path),
        }
    }

    fn can_reuse(&self) -> bool {
        #[cfg(windows)]
        if self.changed.is_none() {
            return false;
        }
        self.modified.is_some()
    }

    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if self.identity != other.identity {
            return false;
        }
        self.created == other.created
    }
}

impl FileCursor {
    fn position(&self) -> u64 {
        self.bytes.position()
    }
}

/// Outcome of one accepted usage line. The entry snapshot remains stable even
/// when another line in the same feed replaces its deduplicated index.
pub(crate) enum WatchOutcome {
    /// Existing history changed. Consumers rebuild from the current index;
    /// reseeded records are not new stream activity.
    Reset,
    Added {
        index: usize,
        entry: Box<DailyLoadedEntry>,
        session_id: Arc<str>,
        historical: bool,
    },
    Replaced {
        index: usize,
        previous: Box<DailyLoadedEntry>,
        entry: Box<DailyLoadedEntry>,
        session_id: Arc<str>,
        previous_session_id: Arc<str>,
        historical: bool,
    },
}

#[derive(Default)]
struct KnownUsage {
    occurrences: usize,
    // A restored file can replay multiple revisions of one response, even
    // after we saw it truncated to zero. Keep the high-water mark across resets.
    peak_tokens: u64,
}

/// Incremental index over the JSONL logs: per-file cursors, partial-line
/// tails, append-only reads, and the message/request dedup map. Both the live
/// tail and the resident daemon index build on top of this machinery.
pub(crate) struct WatchIndex {
    pub(crate) wake: turbotokens_adapter_common::live::WriteWake,
    tz: Option<JiffTimeZone>,
    mode: CostMode,
    pricing: Option<PricingMap>,
    single_thread: bool,
    pub(crate) cursors: FxHashMap<PathBuf, FileCursor>,
    known_paths: FxHashSet<PathBuf>,
    /// Files present before live accounting began but unavailable on the
    /// initial read. Their first successful scan must not spike the burn rate.
    pending_seeds: FxHashSet<PathBuf>,
    deduped_indexes: FxHashMap<u64, SmallIndexVec>,
    pub(crate) deduped: Vec<DailyLoadedEntry>,
    deduped_sessions: Vec<Arc<str>>,
    // Retain compact occurrence fingerprints across reindexes. A truncate can
    // be observed while the file is empty, then restore old records as appends.
    // Counting occurrences also preserves distinct records without message IDs.
    known_usage: FxHashMap<u64, KnownUsage>,
    current_occurrences: FxHashMap<u64, usize>,
}

impl WatchIndex {
    pub(crate) fn new(shared: &SharedArgs) -> Self {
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
        Self {
            tz,
            mode: shared.mode,
            pricing,
            single_thread: shared.single_thread,
            wake: Default::default(),
            cursors: FxHashMap::default(),
            known_paths: FxHashSet::default(),
            pending_seeds: FxHashSet::default(),
            deduped_indexes: FxHashMap::default(),
            deduped: Vec::new(),
            deduped_sessions: Vec::new(),
            known_usage: FxHashMap::default(),
            current_occurrences: FxHashMap::default(),
        }
    }

    /// Today's date in the configured timezone.
    pub(crate) fn today(&self) -> String {
        format_date_tz(utc_now(), self.tz.as_ref())
    }

    /// Seed from the existing logs: parallel reads feed the same per-chunk
    /// handler the poller uses for appended bytes. Returns the files seen.
    pub(crate) fn seed(
        &mut self,
        paths: &[PathBuf],
        single_thread: bool,
        sink: &mut impl FnMut(WatchOutcome),
    ) -> Vec<PathBuf> {
        let files = usage_files(paths, None);
        self.seed_files(&files, single_thread, sink);
        files
    }

    fn seed_files(
        &mut self,
        files: &[PathBuf],
        single_thread: bool,
        sink: &mut impl FnMut(WatchOutcome),
    ) {
        let contents = read_files_parallel(files, single_thread, read_snapshot);
        for (file, snapshot) in files.iter().zip(contents) {
            if let Some(snapshot) = snapshot {
                self.apply_snapshot(file, snapshot, sink);
            } else {
                self.pending_seeds.insert(file.clone());
            }
        }
    }

    /// Unchanged files need only metadata. Verify the consumed prefix before
    /// accepting appends; changed or removed history rebuilds global dedup so
    /// another file's duplicate can become the surviving entry.
    pub(crate) fn poll_paths(&mut self, paths: &[PathBuf], sink: &mut impl FnMut(WatchOutcome)) {
        let files = usage_files(paths, None);
        let present: FxHashSet<_> = files.iter().collect();
        let mut reset = self.cursors.keys().any(|path| !present.contains(path))
            || files
                .iter()
                .any(|path| self.known_paths.contains(path) && !self.cursors.contains_key(path));
        let mut outcomes = Vec::new();
        if !reset {
            for file in &files {
                if self.poll_file(file, &mut |outcome| outcomes.push(outcome)) {
                    reset = true;
                    break;
                }
            }
        }
        if reset {
            let snapshots = read_files_parallel(&files, self.single_thread, read_snapshot);
            if self.rebuild(&files, snapshots) {
                // Discard append outcomes from the previous index generation.
                sink(WatchOutcome::Reset);
                return;
            }
        }
        for outcome in outcomes {
            sink(outcome);
        }
    }

    fn rebuild(&mut self, files: &[PathBuf], snapshots: Vec<Option<FileSnapshot>>) -> bool {
        // Keep the previous contributions until every surviving file has a
        // coherent snapshot. An active writer or read failure retries next poll.
        let Some(snapshots) = snapshots.into_iter().collect::<Option<Vec<_>>>() else {
            return false;
        };
        self.cursors.clear();
        self.deduped_indexes.clear();
        self.deduped.clear();
        self.deduped_sessions.clear();
        self.current_occurrences.clear();
        for (file, snapshot) in files.iter().zip(snapshots) {
            self.apply_snapshot(file, snapshot, &mut |_| {});
        }
        true
    }

    pub(crate) fn entries_with_sessions(
        &self,
    ) -> impl Iterator<Item = (&DailyLoadedEntry, &Arc<str>)> {
        self.deduped.iter().zip(&self.deduped_sessions)
    }

    #[cfg(test)]
    pub(crate) fn feed_bytes(
        &mut self,
        path: &Path,
        bytes: &[u8],
        sink: &mut impl FnMut(WatchOutcome),
    ) {
        let mut cursor = self
            .cursors
            .remove(path)
            .unwrap_or_else(|| file_cursor(path));
        cursor.stamp = None;
        cursor.prefix_hash = None;
        let mut raw = Vec::new();
        let marker = memmem::Finder::new(br#""usage""#);
        cursor.bytes.feed(bytes, |line| {
            scan_daily_line(line, &marker, &mut None, &mut raw)
        });
        self.apply_snapshot(path, FileSnapshot { cursor, raw }, sink);
    }

    /// Finish parsed snapshots in deterministic file order so parallel reads
    /// and single-threaded reads pick the same winner for a duplicate.
    fn apply_snapshot(
        &mut self,
        path: &Path,
        snapshot: FileSnapshot,
        sink: &mut impl FnMut(WatchOutcome),
    ) {
        let FileSnapshot { cursor, raw } = snapshot;
        #[cfg(target_os = "macos")]
        if let Some(stamp) = &cursor.stamp {
            self.wake.consider(path, stamp.modified, stamp.identity);
        }
        let recovered_seed = self.pending_seeds.remove(path);
        let project = Arc::clone(&cursor.project);
        let session_id = Arc::clone(&cursor.session_id);
        self.known_paths.insert(path.to_path_buf());
        self.cursors.insert(path.to_path_buf(), cursor);
        let mut loaded = Vec::new();
        let mut interner = DateInterner::new();
        for entry in raw {
            finish_daily_raw_entry_owned(
                entry,
                &project,
                self.tz.as_ref(),
                self.mode,
                self.pricing.as_ref(),
                &mut interner,
                &mut loaded,
            );
            for entry in loaded.drain(..) {
                let identity = usage_identity(&entry, &session_id);
                match push_deduped_daily_entry(entry, &mut self.deduped_indexes, &mut self.deduped)
                {
                    DailyDedupOutcome::Added(index) => {
                        let current = self.current_occurrences.entry(identity).or_default();
                        *current += 1;
                        let known = self.known_usage.entry(identity).or_default();
                        let historical = recovered_seed || *current <= known.occurrences;
                        known.occurrences = known.occurrences.max(*current);
                        known.peak_tokens = known
                            .peak_tokens
                            .max(total_tokens(self.deduped[index].usage));
                        self.deduped_sessions.push(Arc::clone(&session_id));
                        sink(WatchOutcome::Added {
                            index,
                            entry: Box::new(self.deduped[index].clone()),
                            session_id: Arc::clone(&session_id),
                            historical,
                        });
                    }
                    DailyDedupOutcome::Replaced { index, previous } => {
                        self.current_occurrences.entry(identity).or_insert(1);
                        let known = self.known_usage.entry(identity).or_default();
                        known.occurrences = known.occurrences.max(1);
                        let historical =
                            recovered_seed || total_tokens(previous.usage) < known.peak_tokens;
                        known.peak_tokens = known
                            .peak_tokens
                            .max(total_tokens(self.deduped[index].usage));
                        let previous_session_id = std::mem::replace(
                            &mut self.deduped_sessions[index],
                            Arc::clone(&session_id),
                        );
                        sink(WatchOutcome::Replaced {
                            index,
                            previous,
                            entry: Box::new(self.deduped[index].clone()),
                            session_id: Arc::clone(&session_id),
                            previous_session_id,
                            historical,
                        });
                    }
                    DailyDedupOutcome::Duplicate => {
                        self.current_occurrences.entry(identity).or_insert(1);
                        let known = self.known_usage.entry(identity).or_default();
                        known.occurrences = known.occurrences.max(1);
                    }
                }
            }
        }
    }

    /// Returns true when this change requires rebuilding the whole index.
    fn poll_file(&mut self, path: &Path, sink: &mut impl FnMut(WatchOutcome)) -> bool {
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        let stamp = FileStamp::new(path, &metadata);
        if stamp.can_reuse()
            && self
                .cursors
                .get(path)
                .and_then(|cursor| cursor.stamp.as_ref())
                == Some(&stamp)
        {
            return false;
        }
        match read_change(path, self.cursors.get(path)) {
            Ok(Some(snapshot)) => self.apply_snapshot(path, snapshot, sink),
            Ok(None) => return true,
            Err(_) => {} // Incomplete or concurrently modified. Retry next poll.
        }
        false
    }
}

fn file_cursor(path: &Path) -> FileCursor {
    let (session_id, _) = extract_session_parts(path);
    FileCursor {
        project: Arc::from(extract_project(path)),
        session_id: Arc::from(session_id),
        ..FileCursor::default()
    }
}

/// Workers return parsed usage and the unfinished line, never the transcript.
struct FileSnapshot {
    cursor: FileCursor,
    raw: Vec<DailyRawEntry>,
}

fn read_snapshot(path: &Path) -> Option<FileSnapshot> {
    // A rewrite may briefly cross the opening read. Do not retry permanent
    // errors or wait indefinitely for an active agent to stop writing.
    for _ in 0..3 {
        match read_change(path, None) {
            Ok(snapshot) => return snapshot,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::UnexpectedEof
                ) => {}
            Err(_) => break,
        }
    }
    None
}

// FxHasher writes are sensitive to chunk boundaries. Always start at byte
// zero and use the same block size, including when verifying an old prefix.
const BLOCK_BYTES: usize = 256 * 1024;

/// Verify the complete old prefix while scanning only newly appended bytes.
/// A different prefix requires a global dedup rebuild (Ok(None)). A failed
/// read must leave the cursor and counts untouched so it can be retried.
fn read_change(path: &Path, old: Option<&FileCursor>) -> io::Result<Option<FileSnapshot>> {
    let file = fs::File::open(path)?;
    let before = FileStamp::new(path, &file.metadata()?);
    read_open_prefix(path, old, file, before)
}

fn read_open_prefix(
    path: &Path,
    old: Option<&FileCursor>,
    mut file: fs::File,
    before: FileStamp,
) -> io::Result<Option<FileSnapshot>> {
    let position = old.map_or(0, FileCursor::position);
    if position > before.size
        || old.is_some_and(|cursor| {
            cursor
                .stamp
                .as_ref()
                .is_none_or(|stamp| !stamp.same_file(&before))
        })
    {
        return Ok(None);
    }

    let mut cursor = file_cursor(path);
    if let Some(old) = old {
        cursor.bytes = old.bytes.clone();
    }
    let marker = memmem::Finder::new(br#""usage""#);
    let mut raw = Vec::new();
    let mut buffer = vec![0; before.size.min(BLOCK_BYTES as u64) as usize];
    let mut hash = FxHasher::default();
    let mut start = 0;
    while start < before.size {
        let len = (before.size - start).min(BLOCK_BYTES as u64) as usize;
        let block = &mut buffer[..len];
        file.read_exact(block)?;
        let end = start + len as u64;
        if start < position && position <= end {
            let mut prefix = hash.clone();
            prefix.write(&block[..(position - start) as usize]);
            if old.and_then(|c| c.prefix_hash) != Some(prefix.finish()) {
                return Ok(None);
            }
        }
        hash.write(block);
        if end > position {
            let skip = position.saturating_sub(start) as usize;
            cursor.bytes.feed(&block[skip..], |line| {
                scan_daily_line(line, &marker, &mut None, &mut raw)
            });
        }
        start = end;
    }
    let after = FileStamp::new(path, &fs::metadata(path)?);
    if before != after {
        // A growing file is common at startup. Verify the entire opening
        // prefix a second time. Keep the old byte limit so the next tick
        // consumes exactly the pending suffix, including a partial line.
        if after.size <= before.size || !before.same_file(&after) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut verify = fs::File::open(path)?;
        let mut remaining = before.size;
        let mut check = FxHasher::default();
        while remaining > 0 {
            let len = remaining.min(BLOCK_BYTES as u64) as usize;
            verify.read_exact(&mut buffer[..len])?;
            check.write(&buffer[..len]);
            remaining -= len as u64;
        }
        let latest = FileStamp::new(path, &fs::metadata(path)?);
        if check.finish() != hash.finish()
            || !before.same_file(&latest)
            || latest.size < before.size
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
    }
    cursor.stamp = Some(before);
    cursor.prefix_hash = Some(hash.finish());
    Ok(Some(FileSnapshot { cursor, raw }))
}

fn usage_identity(entry: &DailyLoadedEntry, session_id: &str) -> u64 {
    let mut hasher = FxHasher::default();
    if let Some(message_id) = &entry.message_id {
        0u8.hash(&mut hasher);
        message_id.hash(&mut hasher);
        entry.request_id.hash(&mut hasher);
    } else {
        1u8.hash(&mut hasher);
        entry.timestamp_ms.hash(&mut hasher);
        entry.project.hash(&mut hasher);
        session_id.hash(&mut hasher);
        entry.model.hash(&mut hasher);
        entry.usage.input_tokens.hash(&mut hasher);
        entry.usage.output_tokens.hash(&mut hasher);
        entry.usage.cache_creation_token_count().hash(&mut hasher);
        entry.usage.cache_read_input_tokens.hash(&mut hasher);
        entry.cost.to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_test_support::fs_fixture;

    fn shared() -> SharedArgs {
        SharedArgs {
            mode: CostMode::Display,
            timezone: Some("UTC".to_string()),
            ..SharedArgs::default()
        }
    }

    fn line(id: &str, output: u64) -> String {
        serde_json::json!({
            "timestamp": "2026-07-27T18:00:00.000Z", "requestId": format!("req-{id}"),
            "message": {"id": id, "model": "claude-sonnet-4", "usage": {
                "input_tokens": 100, "output_tokens": output,
            }},
        })
        .to_string()
            + "\n"
    }

    #[test]
    fn growth_during_seed_keeps_history_and_consumes_the_suffix_once() {
        use std::io::Write;
        let first = line("one", 7);
        let next = line("two", 14);
        let split = next.len() / 2;
        let prefix = format!("{}\n{first}{}", " ".repeat(BLOCK_BYTES), &next[..split]);
        let fixture = fs_fixture!({"projects/p/history.jsonl": &prefix});
        let path = fixture.path("projects/p/history.jsonl");
        let file = fs::File::open(&path).unwrap();
        let before = FileStamp::new(&path, &file.metadata().unwrap());
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&next.as_bytes()[split..])
            .unwrap();
        let seed = read_open_prefix(&path, None, file, before)
            .unwrap()
            .unwrap();
        assert_eq!(seed.raw.len(), 1);
        assert_eq!(seed.raw[0].usage.output_tokens, 7);
        assert_eq!(seed.cursor.position(), prefix.len() as u64);
        let appended = read_change(&path, Some(&seed.cursor)).unwrap().unwrap();
        assert_eq!(appended.raw.len(), 1);
        assert_eq!(appended.raw[0].usage.output_tokens, 14);
        assert!(
            read_change(&path, Some(&appended.cursor))
                .unwrap()
                .unwrap()
                .raw
                .is_empty()
        );
    }

    #[test]
    fn failed_seed_is_historical_but_later_growth_is_live() {
        let fixture = fs_fixture!({"projects/p/other": ""});
        let path = fixture.path("projects/p/history.jsonl");
        let mut index = WatchIndex::new(&shared());
        index.seed_files(std::slice::from_ref(&path), true, &mut |_| {
            panic!("no data")
        });
        fs::write(&path, line("one", 7)).unwrap();
        let mut historical = Vec::new();
        let mut accept = |outcome| match outcome {
            WatchOutcome::Added {
                historical: old, ..
            } => historical.push(old),
            _ => panic!("unexpected replay"),
        };
        index.poll_file(&path, &mut accept);
        fs::write(&path, line("one", 7) + &line("two", 14)).unwrap();
        index.poll_file(&path, &mut accept);
        assert_eq!(historical, [true, false]);
        assert_eq!(index.deduped.len(), 2);
    }

    #[test]
    fn append_verification_handles_block_edges_and_rechecks_old_blocks() {
        for adjustment in [-1, 0, 1] {
            let first = line("one", 7);
            let next = line("two", 14);
            let size = (2 * BLOCK_BYTES).checked_add_signed(adjustment).unwrap();
            let mut content = format!("{}\n{}", " ".repeat(size - first.len() - 1), first);
            let fixture = fs_fixture!({"projects/p/history.jsonl": &content});
            let path = fixture.path("projects/p/history.jsonl");
            let snapshot = read_snapshot(&path).unwrap();
            assert_eq!(snapshot.raw.len(), 1);
            assert_eq!(snapshot.cursor.position(), size as u64);

            // The new line ends in another block and includes a large prefix.
            content.push_str(&" ".repeat(BLOCK_BYTES + 2));
            content.push_str(&next);
            fs::write(&path, &content).unwrap();
            let change = read_change(&path, Some(&snapshot.cursor)).unwrap().unwrap();
            assert_eq!(change.raw.len(), 1);
            assert_eq!(change.raw[0].usage.output_tokens, 14);
            assert!(change.cursor.bytes.tail.capacity() < 1024);
            assert_eq!(
                change.cursor.prefix_hash,
                read_snapshot(&path).unwrap().cursor.prefix_hash
            );

            content.replace_range(..1, "X");
            content.push_str(&line("three", 21));
            fs::write(&path, content).unwrap();
            assert!(read_change(&path, Some(&change.cursor)).unwrap().is_none());
        }
    }

    #[test]
    fn incomplete_usage_line_crosses_blocks_and_separate_writes() {
        let first = line("one", 7);
        let split = first.len() / 2;
        let prefix = format!("{}\n", " ".repeat(BLOCK_BYTES - 4));
        let fixture =
            fs_fixture!({"projects/p/history.jsonl": format!("{prefix}{}", &first[..split])});
        let path = fixture.path("projects/p/history.jsonl");
        let snapshot = read_snapshot(&path).unwrap();
        assert!(snapshot.raw.is_empty());
        assert_eq!(snapshot.cursor.bytes.tail, first.as_bytes()[..split]);
        fs::write(&path, format!("{prefix}{first}")).unwrap();
        let change = read_change(&path, Some(&snapshot.cursor)).unwrap().unwrap();
        assert_eq!(change.raw.len(), 1);
        assert!(change.cursor.bytes.tail.is_empty());
        assert_eq!(
            change.cursor.position(),
            (prefix.len() + first.len()) as u64
        );
    }

    #[test]
    fn verifies_partial_line_bytes_before_accepting_an_append() {
        let record = line("msg-1", 20);
        let split = record.len() / 2;
        let fixture = fs_fixture!({
            "projects/proj-a/session.jsonl": &record[..split],
        });
        let paths = [fixture.root().to_path_buf()];
        let mut index = WatchIndex::new(&shared());
        index.seed(&paths, true, &mut |_| {});
        assert!(index.deduped.is_empty());
        let path = fixture.path("projects/proj-a/session.jsonl");
        fs::write(&path, &record).unwrap();
        let mut outcomes = Vec::new();
        index.poll_paths(&paths, &mut |outcome| outcomes.push(outcome));
        assert!(matches!(outcomes.as_slice(), [WatchOutcome::Added { .. }]));
        assert_eq!(index.deduped.len(), 1);
        assert_eq!(index.deduped[0].usage.output_tokens, 20);
        assert!(index.cursors[&path].bytes.tail.is_empty());
    }

    #[test]
    fn reset_discards_append_outcomes_from_the_previous_index() {
        let initial = line("msg-1", 20);
        let fixture = fs_fixture!({
            "projects/proj-a/a.jsonl": initial.clone(),
            "projects/proj-a/z.jsonl": line("msg-2", 30),
        });
        let paths = [fixture.root().to_path_buf()];
        let mut index = WatchIndex::new(&shared());
        index.seed(&paths, true, &mut |_| {});
        fs::write(
            fixture.path("projects/proj-a/a.jsonl"),
            format!("{initial}{}", line("msg-3", 40)),
        )
        .unwrap();
        let rewritten = fixture.path("projects/proj-a/z.jsonl");
        fs::write(&rewritten, line("msg-4", 50)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&rewritten)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        let mut outcomes = Vec::new();
        index.poll_paths(&paths, &mut |outcome| outcomes.push(outcome));
        assert!(matches!(outcomes.as_slice(), [WatchOutcome::Reset]));
        assert_eq!(index.deduped.len(), 3);
        assert_eq!(
            index
                .deduped
                .iter()
                .map(|entry| entry.usage.output_tokens)
                .sum::<u64>(),
            110
        );
    }

    #[test]
    fn failed_rebuild_keeps_prior_contributions_until_all_snapshots_are_ready() {
        let fixture = fs_fixture!({
            "projects/proj-a/a.jsonl": line("msg-1", 20),
            "projects/proj-a/b.jsonl": line("msg-2", 30),
        });
        let mut index = WatchIndex::new(&shared());
        let files = index.seed(&[fixture.root().to_path_buf()], true, &mut |_| {});
        let original_hash = index.cursors[&files[0]].prefix_hash;
        fs::write(&files[0], line("msg-3", 80)).unwrap();
        // Model read_snapshot rejecting the second file while its writer is
        // changing it. Installing only the first snapshot would lose usage.
        assert!(!index.rebuild(&files, vec![read_snapshot(&files[0]), None]));
        assert_eq!(index.cursors.len(), 2);
        assert_eq!(index.cursors[&files[0]].prefix_hash, original_hash);
        assert_eq!(
            index
                .deduped
                .iter()
                .map(|entry| entry.usage.output_tokens)
                .sum::<u64>(),
            50
        );
        let snapshots = files.iter().map(|file| read_snapshot(file)).collect();
        assert!(index.rebuild(&files, snapshots));
        assert_eq!(index.deduped.len(), 2);
        assert_eq!(
            index
                .deduped
                .iter()
                .map(|entry| entry.usage.output_tokens)
                .sum::<u64>(),
            110
        );
    }

    #[cfg(unix)]
    #[test]
    fn detects_atomic_replacement_with_preserved_size_and_mtime() {
        let initial = line("msg-1", 20);
        let replacement = line("msg-2", 40);
        assert_eq!(initial.len(), replacement.len());
        let fixture = fs_fixture!({
            "projects/proj-a/session.jsonl": initial,
        });
        let paths = [fixture.root().to_path_buf()];
        let path = fixture.path("projects/proj-a/session.jsonl");
        let original_mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let mut index = WatchIndex::new(&shared());
        index.seed(&paths, true, &mut |_| {});
        let staged = fixture.path("replacement.tmp");
        fs::write(&staged, replacement).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original_mtime))
            .unwrap();
        fs::rename(staged, &path).unwrap();
        let mut outcomes = Vec::new();
        index.poll_paths(&paths, &mut |outcome| outcomes.push(outcome));
        assert!(matches!(outcomes.as_slice(), [WatchOutcome::Reset]));
        assert_eq!(index.deduped.len(), 1);
        assert_eq!(index.deduped[0].usage.output_tokens, 40);
    }

    #[cfg(unix)]
    #[test]
    fn detects_in_place_rewrite_with_preserved_size_and_mtime() {
        use std::os::unix::fs::MetadataExt;

        let initial = line("msg-1", 20);
        let replacement = line("msg-2", 40);
        assert_eq!(initial.len(), replacement.len());
        let fixture = fs_fixture!({
            "projects/proj-a/session.jsonl": initial,
        });
        let paths = [fixture.root().to_path_buf()];
        let path = fixture.path("projects/proj-a/session.jsonl");
        let original = fs::metadata(&path).unwrap();
        let mut index = WatchIndex::new(&shared());
        index.seed(&paths, true, &mut |_| {});
        fs::write(&path, replacement).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original.modified().unwrap()))
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), original.ino());
        let mut outcomes = Vec::new();
        index.poll_paths(&paths, &mut |outcome| outcomes.push(outcome));
        assert!(matches!(outcomes.as_slice(), [WatchOutcome::Reset]));
        assert_eq!(index.deduped.len(), 1);
        assert_eq!(index.deduped[0].usage.output_tokens, 40);
    }
}
