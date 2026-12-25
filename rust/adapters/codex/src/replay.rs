use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::OnceLock,
    thread,
};

use serde_json::Value;
use turbotokens_adapter_common::live::snapshot::{SourceFile, Stamp};

use crate::{CodexRawUsage, TimestampMs};

use super::cache::Log;
use super::parser::{CopyStarts, ReadMode, codex_value_timestamp, visit_timed_file};
use super::positions::Origin;

pub(super) struct CodexReplayPlan {
    pub(super) home_tiers: super::speed::HomeTiers,
    files: Vec<(PathBuf, PathBuf)>,
    snapshots: HashMap<PathBuf, OnceLock<Snapshot>>,
    persistent: bool,
    single_thread: bool,
    parents: OnceLock<HashMap<String, Copies>>,
    anonymous: OnceLock<Box<CopyStarts>>,
}

// Retain only native IDs and offsets across live scans. Parent usage and
// the fork-time bound are resolved again for each new fork.
type Segments = Vec<(String, u64)>;

struct Snapshot {
    segments: Segments,
    verified: Option<u64>,
    modified: Option<std::time::SystemTime>,
}

impl Snapshot {
    fn from_log(log: &Log) -> Self {
        Self {
            segments: segments(log.headers()),
            verified: log.verified,
            modified: log.modified,
        }
    }
}

pub(super) type HeaderCache = HashMap<PathBuf, (Stamp, Segments)>;

#[derive(Default)]
struct Copies {
    segments: Vec<Parent>,
    starts: OnceLock<Box<CopyStarts>>,
}

struct Parent {
    file: usize,
    offset: u64,
}

impl CodexReplayPlan {
    pub(super) fn new<'a>(
        groups: impl IntoIterator<Item = (&'a Path, &'a [PathBuf])>,
        single_thread: bool,
    ) -> Self {
        let files: Vec<_> = groups
            .into_iter()
            .flat_map(|(dir, files)| files.iter().map(move |path| (path.clone(), dir.to_owned())))
            .collect();
        Self {
            snapshots: files
                .iter()
                .map(|(path, _)| (path.clone(), OnceLock::new()))
                .collect(),
            persistent: true,
            home_tiers: super::speed::HomeTiers::load(),
            files,
            single_thread,
            parents: OnceLock::new(),
            anonymous: OnceLock::new(),
        }
    }

    pub(super) fn full_report(self) -> Self {
        turbotokens_core::cache_dir::prune_parse_cache(
            "codex",
            "rows-v2",
            &["rows-v1"],
            self.files
                .iter()
                .map(|(path, _)| super::cache::file_key(path)),
        );
        self
    }

    // A file may first be needed by the report or the lazy header index.
    // Serialize that first scan, retain only the IDs and offsets, and let
    // later visits read the packed cache. Never lock across replay lookups.
    pub(super) fn log(&self, path: &Path) -> Log {
        let mut loaded = None;
        let snapshot = self.snapshots[path].get_or_init(|| {
            let log = Log::load(path, self.persistent);
            let snapshot = Snapshot::from_log(&log);
            loaded = Some(log);
            snapshot
        });
        loaded
            .or_else(|| Log::reopen(path, snapshot.verified?, snapshot.modified))
            .unwrap_or_else(|| Log::load(path, self.persistent))
    }

    // Only matching session IDs need to reconstruct the context of a
    // partial copy. Headerless openings have to match across all files.
    pub(super) fn copy_starts(&self, id: Option<&str>) -> Option<&CopyStarts> {
        if self.files.len() < 2 {
            return None;
        }
        let Some(id) = id else {
            return Some(self.anonymous.get_or_init(|| {
                Box::new(CopyStarts::collect(
                    self,
                    self.files
                        .iter()
                        .map(|(path, dir)| (path.as_path(), dir.as_path(), 0)),
                    None,
                ))
            }));
        };
        let parents = self.parents.get_or_init(|| self.index(None)).get(id)?;
        if parents.segments.len() < 2 {
            return None;
        }
        Some(parents.starts.get_or_init(|| {
            let sources = parents.segments.iter().map(|parent| {
                let (path, dir) = &self.files[parent.file];
                (path.as_path(), dir.as_path(), parent.offset)
            });
            Box::new(CopyStarts::collect(self, sources, Some(id)))
        }))
    }

    // LiveScan creates a plan only when a newly discovered fork or copy needs it.
    pub(super) fn with_cache(mut self, cache: &mut HeaderCache) -> Self {
        self.persistent = false;
        self.parents.get_or_init(|| self.index(Some(cache)));
        self
    }

    // An ordinary report never needs a metadata pass. On the first fork,
    // index every logical segment: a short standalone copy must not hide a
    // longer version after another session in the same or a different file.
    pub(super) fn replay_prefixes(
        &self,
        child: &CodexSessionMetadata,
    ) -> Option<Vec<Vec<CodexRawUsage>>> {
        let id = child.parent_id.as_deref()?;
        if child.session_id.as_deref() == Some(id) {
            return None;
        }
        let index = self.parents.get_or_init(|| self.index(None));
        let Some(parents) = index.get(id) else {
            // No parent log: try the rewritten-burst heuristic for this child.
            return Some(Vec::new());
        };
        let mut prefixes: Vec<Vec<CodexRawUsage>> = Vec::with_capacity(parents.segments.len());
        for parent in &parents.segments {
            let (path, dir) = &self.files[parent.file];
            let prefix = read_parent_usage(self, dir, path, id, parent.offset, child.timestamp_ms);
            // Only divergent prefixes can disambiguate the child's replay.
            if prefixes
                .iter()
                .any(|p| p.starts_with(&prefix))
            {
                continue;
            }
            prefixes.retain(|p| !prefix.starts_with(p));
            prefixes.push(prefix);
        }
        Some(prefixes)
    }

    fn index(&self, mut cache: Option<&mut HeaderCache>) -> HashMap<String, Copies> {
        let old = cache.as_deref();
        let read = |files: &[(PathBuf, PathBuf)]| {
            files
                .iter()
                .map(|(path, _)| {
                    if let Some(old) = old {
                        // Live scans retain their lightweight header-only index.
                        file_segments(path, old)
                    } else {
                        let snapshot = self.snapshots[path]
                            .get_or_init(|| Snapshot::from_log(&Log::load(path, self.persistent)));
                        (None, snapshot.segments.clone())
                    }
                })
                .collect::<Vec<_>>()
        };
        let workers = if self.single_thread {
            1
        } else {
            thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
                .min(4)
                .min(self.files.len())
        };
        let ids = if workers <= 1 {
            read(&self.files)
        } else {
            let chunk_size = self.files.len().div_ceil(workers);
            thread::scope(|scope| {
                self.files
                    .chunks(chunk_size)
                    .map(|chunk| scope.spawn(move || read(chunk)))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .flat_map(|handle| {
                        handle
                            .join()
                            .expect("codex replay metadata worker panicked")
                    })
                    .collect()
            })
        };
        let mut parents = HashMap::new();
        if let Some(cache) = cache.as_deref_mut() {
            cache.clear();
        }
        for (file, (stamp, segments)) in ids.into_iter().enumerate() {
            if let (Some(cache), Some(stamp)) = (cache.as_deref_mut(), stamp) {
                cache.insert(self.files[file].0.clone(), (stamp, segments.clone()));
            }
            for (id, offset) in segments {
                parents
                    .entry(id)
                    .or_insert_with(Copies::default)
                    .segments
                    .push(Parent { file, offset });
            }
        }
        parents
    }
}

fn file_segments(path: &Path, cache: &HeaderCache) -> (Option<Stamp>, Segments) {
    let stamp = SourceFile::file(path.to_owned()).ok().map(|f| f.stamp);
    if let Some((previous, segments)) = cache.get(path)
        && stamp.as_ref() == Some(previous)
    {
        return (stamp, segments.clone());
    }
    let Ok(headers) = session_headers(path) else {
        // Do not cache a transient open or read failure as an empty file.
        return (None, Vec::new());
    };
    (
        stamp,
        segments(headers.iter().map(|(offset, header)| (*offset, header))),
    )
}

fn segments<'a>(headers: impl Iterator<Item = (u64, &'a CodexSessionMetadata)>) -> Segments {
    let mut segments = Segments::new();
    for (offset, header) in headers {
        if let Some(id) = &header.session_id
            && segments.last().is_none_or(|(prev, _)| prev != id)
        {
            segments.push((id.clone(), offset));
        }
    }
    segments
}

fn read_parent_usage(
    plan: &CodexReplayPlan,
    dir: &Path,
    path: &Path,
    id: &str,
    offset: u64,
    forked_at: Option<i64>,
) -> Vec<CodexRawUsage> {
    // Read untrimmed history, including the parent's own inherited turns.
    // This never follows another fork or re-enters an in-progress OnceLock.
    let mut stream = Vec::new();
    let _ = visit_timed_file(
        dir,
        path,
        plan,
        ReadMode::Parent {
            id,
            offset,
            through: forked_at,
            starts: None,
        },
        |event, _, _| {
            stream.push(CodexRawUsage {
                input_tokens: event.input_tokens,
                cached_input_tokens: event.cached_input_tokens,
                output_tokens: event.output_tokens,
                reasoning_output_tokens: event.reasoning_output_tokens,
                total_tokens: event.total_tokens,
            });
            Ok(())
        },
    );
    stream
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct CodexSessionMetadata {
    pub(super) origin: Option<Origin>,
    pub(super) session_id: Option<String>,
    pub(super) parent_id: Option<String>,
    timestamp_ms: Option<i64>,
}

pub(super) fn fork_parents(path: &Path) -> Vec<String> {
    Log::load(path, true)
        .headers()
        .filter_map(|(_, h)| h.parent_id.clone())
        .collect()
}

static MARKER: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
    std::sync::LazyLock::new(|| memchr::memmem::Finder::new(br#""session_meta""#));

fn session_headers(path: &Path) -> std::io::Result<Vec<(u64, CodexSessionMetadata)>> {
    let mut headers = Vec::new();
    let mut reader = BufReader::with_capacity(128 * 1024, File::open(path)?);
    let mut line = Vec::new();
    let mut tracker = HeaderTracker::default();
    let mut offset = 0;
    loop {
        // Skip complete non-header rows in bulk. Keep a partial last line
        // intact in case the marker spans a buffer boundary. A pending
        // inherited header still needs the first real usage as a boundary.
        if tracker.inherited.is_none() {
            let bytes = reader.fill_buf()?;
            let stop = MARKER.find(bytes).unwrap_or(bytes.len());
            if let Some(last) = memchr::memrchr(b'\n', &bytes[..stop]) {
                reader.consume(last + 1);
                offset += (last + 1) as u64;
            }
        }
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if let Some(metadata) = tracker.header(&line) {
            headers.push((offset, metadata));
        }
        offset += line.len() as u64;
    }
    Ok(headers)
}

// A fork can copy its parent's own header (and its ancestors) before
// replaying the history. Only that chain is inherited. An unrelated header
// starts another session even if the previous fork never wrote any usage.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct HeaderTracker {
    inherited: Option<String>,
}

impl HeaderTracker {
    pub(super) fn header(&mut self, line: &[u8]) -> Option<CodexSessionMetadata> {
        let Some(metadata) = session_header(line) else {
            if self.inherited.is_some() && super::parser::has_logged_usage(line) {
                self.inherited = None;
            }
            return None;
        };
        let copied = self.inherited.is_some() && self.inherited == metadata.session_id;
        self.inherited = metadata.parent_id.clone();
        (!copied).then_some(metadata)
    }
}

fn session_header(line: &[u8]) -> Option<CodexSessionMetadata> {
    MARKER.find(line)?;
    let value = serde_json::from_slice::<Value>(line).ok()?;
    if value["type"] != "session_meta" {
        return None;
    }
    let payload = &value["payload"];
    Some(CodexSessionMetadata {
        origin: Origin::from_payload(payload),
        timestamp_ms: codex_value_timestamp(value.get("timestamp")).map(TimestampMs::as_millis),
        session_id: payload["id"].as_str().map(str::to_owned),
        parent_id: parent_session_id(payload).map(str::to_owned),
    })
}

fn parent_session_id(payload: &Value) -> Option<&str> {
    payload
        .get("forked_from_id")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .pointer("/source/subagent/thread_spawn/parent_thread_id")
                .and_then(Value::as_str)
        })
        .filter(|id| !id.is_empty())
}
