use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    thread,
};

use serde_json::Value;

use crate::{CodexRawUsage, TimestampMs, chunk_file_indexes_by_size, parse_ts_timestamp};

use super::parser::{codex_value_timestamp, visit_codex_session_file};
use super::positions::Origin;

pub(super) struct CodexReplayPlan {
    parent_by_child: HashMap<PathBuf, ParentReplay>,
    usage_by_parent: HashMap<PathBuf, ParentUsage>,
}

struct ParentReplay {
    /// `None` when the referenced parent log is not part of the scanned files.
    path: Option<PathBuf>,
    forked_at: Option<TimestampMs>,
}

struct ParentUsage {
    timestamps: Vec<Option<TimestampMs>>,
    usage: Vec<CodexRawUsage>,
}

impl CodexReplayPlan {
    pub(super) fn new<'a>(
        groups: impl IntoIterator<Item = (&'a Path, &'a [PathBuf])>,
        single_thread: bool,
    ) -> Self {
        let files = groups
            .into_iter()
            .flat_map(|(sessions_dir, files)| {
                files.iter().map(move |path| (path.clone(), sessions_dir))
            })
            .collect::<Vec<_>>();
        let metadata = read_session_metadata(&files, single_thread);
        // The same session can be reachable from more than one source directory,
        // so keep the first file and stay independent of source ordering.
        let mut files_by_session_id = HashMap::new();
        for ((path, _), metadata) in files.iter().zip(&metadata) {
            if let Some(session_id) = metadata.session_id.as_deref() {
                files_by_session_id.entry(session_id).or_insert(path);
            }
        }
        let parent_by_child = files
            .iter()
            .zip(&metadata)
            .filter_map(|((child, _), metadata)| {
                let parent_id = metadata.parent_id.as_deref()?;
                let path = files_by_session_id
                    .get(parent_id)
                    // A session listing itself as its own parent would match its
                    // whole stream and drop every event it recorded.
                    .filter(|parent| **parent != child)
                    .map(|parent| (*parent).clone());
                Some((
                    child.clone(),
                    ParentReplay {
                        path,
                        forked_at: metadata.timestamp,
                    },
                ))
            })
            .collect::<HashMap<_, _>>();
        let parent_paths = parent_by_child
            .values()
            .filter_map(|parent| parent.path.clone())
            .collect::<HashSet<_>>();
        let parents = files
            .iter()
            .filter(|(path, _)| parent_paths.contains(path))
            .cloned()
            .collect::<Vec<_>>();

        Self {
            parent_by_child,
            usage_by_parent: read_parent_usage(&parents, single_thread),
        }
    }

    /// Usage history that `child` replayed from the session it forked from.
    ///
    /// Returns `None` for sessions that are not forks. Forked sessions whose
    /// parent log is unavailable return an empty slice, which tells the parser
    /// to fall back to the rewritten-second heuristic.
    pub(super) fn replay_prefix(&self, child: &Path) -> Option<&[CodexRawUsage]> {
        let parent = self.parent_by_child.get(child)?;
        let Some(stream) = parent
            .path
            .as_ref()
            .and_then(|path| self.usage_by_parent.get(path))
        else {
            return Some(&[]);
        };
        // Usage the parent recorded after the fork was never replayed, so it must
        // not mask the child's own events.
        let replay_len = parent.forked_at.map_or(stream.usage.len(), |forked_at| {
            stream
                .timestamps
                .iter()
                .position(|timestamp| timestamp.is_some_and(|timestamp| timestamp > forked_at))
                .unwrap_or(stream.usage.len())
        });
        Some(&stream.usage[..replay_len])
    }
}

fn replay_worker_count(files: usize, single_thread: bool) -> usize {
    if single_thread || files <= 1 {
        return 1;
    }
    thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(files)
}

fn read_session_metadata(
    files: &[(PathBuf, &Path)],
    single_thread: bool,
) -> Vec<CodexSessionMetadata> {
    let worker_count = replay_worker_count(files.len(), single_thread);
    if worker_count <= 1 {
        return files
            .iter()
            .map(|(path, _)| read_codex_session_metadata(path))
            .collect();
    }
    // Most files cost one open plus one line. Split by count instead of by
    // size, and keep chunks in order so duplicate session ids resolve the same
    // way as the single-threaded pass.
    let chunk_size = files.len().div_ceil(worker_count);
    thread::scope(|scope| {
        files
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(|| {
                    chunk
                        .iter()
                        .map(|(path, _)| read_codex_session_metadata(path))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .expect("codex replay metadata worker panicked")
            })
            .collect()
    })
}

fn read_parent_usage(
    parents: &[(PathBuf, &Path)],
    single_thread: bool,
) -> HashMap<PathBuf, ParentUsage> {
    if parents.is_empty() {
        return HashMap::new();
    }
    let worker_count = replay_worker_count(parents.len(), single_thread);
    let paths = parents
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let chunks = chunk_file_indexes_by_size(&paths, worker_count);
    thread::scope(|scope| {
        chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .into_iter()
                        .map(|index| {
                            let (path, sessions_dir) = &parents[index];
                            let (timestamps, usage) = read_usage_events(sessions_dir, path)
                                .into_iter()
                                .map(|(timestamp, usage)| (parse_ts_timestamp(&timestamp), usage))
                                .unzip();
                            (path.clone(), ParentUsage { timestamps, usage })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|handle| handle.join().expect("codex replay worker panicked"))
            .collect()
    })
}

fn read_usage_events(sessions_dir: &Path, path: &Path) -> Vec<(String, CodexRawUsage)> {
    let mut usage = Vec::new();
    let _ = visit_codex_session_file(sessions_dir, path, None, |event, _| {
        usage.push((
            event.timestamp,
            CodexRawUsage {
                input_tokens: event.input_tokens,
                cached_input_tokens: event.cached_input_tokens,
                output_tokens: event.output_tokens,
                reasoning_output_tokens: event.reasoning_output_tokens,
                total_tokens: event.total_tokens,
            },
        ));
        Ok(())
    });
    usage
}

#[derive(Default)]
pub(super) struct CodexSessionMetadata {
    pub(super) origin: Option<Origin>,
    pub(super) session_id: Option<String>,
    pub(super) parent_id: Option<String>,
    timestamp: Option<TimestampMs>,
}

pub(super) fn fork_parent(path: &Path) -> Option<String> {
    read_codex_session_metadata(path).parent_id
}

fn read_codex_session_metadata(path: &Path) -> CodexSessionMetadata {
    let Ok(file) = File::open(path) else {
        return CodexSessionMetadata::default();
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n != 0) {
            break;
        }
        if let Some(metadata) = session_header(&line) {
            return metadata;
        }
        // Skip unrelated prologue lines, without rescanning headerless usage logs.
        if super::parser::codex_line_usage_kind(&line).is_some() {
            break;
        }
    }
    CodexSessionMetadata::default()
}

pub(super) fn session_header(line: &[u8]) -> Option<CodexSessionMetadata> {
    static MARKER: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(br#""session_meta""#));
    MARKER.find(line)?;
    let value = serde_json::from_slice::<Value>(line).ok()?;
    if value["type"] != "session_meta" {
        return None;
    }
    let payload = &value["payload"];
    Some(CodexSessionMetadata {
        origin: Origin::from_payload(payload),
        timestamp: codex_value_timestamp(value.get("timestamp")),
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
