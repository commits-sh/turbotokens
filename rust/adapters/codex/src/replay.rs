use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::OnceLock,
    thread,
};

use serde_json::Value;

use crate::{CodexRawUsage, TimestampMs, parse_ts_timestamp};

use super::parser::{ReadMode, codex_value_timestamp, visit_timed_file};
use super::positions::Origin;

pub(super) struct CodexReplayPlan {
    files: Vec<(PathBuf, PathBuf)>,
    single_thread: bool,
    primary: OnceLock<HashMap<String, Vec<Parent>>>,
    additional: OnceLock<HashMap<String, Vec<Parent>>>,
}

struct Parent {
    file: usize,
    usage: OnceLock<ParentUsage>,
}

#[derive(Default)]
struct ParentUsage {
    timestamps: Vec<Option<TimestampMs>>,
    usage: Vec<CodexRawUsage>,
}

impl CodexReplayPlan {
    pub(super) fn new<'a>(
        groups: impl IntoIterator<Item = (&'a Path, &'a [PathBuf])>,
        single_thread: bool,
    ) -> Self {
        Self {
            files: groups
                .into_iter()
                .flat_map(|(dir, files)| {
                    files.iter().map(move |path| (path.clone(), dir.to_owned()))
                })
                .collect(),
            single_thread,
            primary: OnceLock::new(),
            additional: OnceLock::new(),
        }
    }

    // Resolve a fork by its own header, even when several sessions share a
    // file. A scan with no forks never needs a second metadata pass. Normally
    // the first header suffices; only look for embedded parents on a miss.
    pub(super) fn replay_prefixes(
        &self,
        child: &CodexSessionMetadata,
    ) -> Option<Vec<&[CodexRawUsage]>> {
        let id = child.parent_id.as_deref()?;
        if child.session_id.as_deref() == Some(id) {
            return None;
        }
        let primary = self.primary.get_or_init(|| self.index(false));
        let Some(parents) = primary
            .get(id)
            .or_else(|| self.additional.get_or_init(|| self.index(true)).get(id))
        else {
            // No parent log: try the rewritten-burst heuristic for this child.
            return Some(Vec::new());
        };
        let mut prefixes = Vec::with_capacity(parents.len());
        for parent in parents {
            let stream = parent.usage.get_or_init(|| {
                let (path, dir) = &self.files[parent.file];
                read_parent_usage(dir, path, id)
            });
            // Usage the parent recorded after the fork was never replayed, so it must
            // not mask the child's own events.
            let replay_len = child.timestamp.map_or(stream.usage.len(), |forked_at| {
                stream
                    .timestamps
                    .iter()
                    .position(|timestamp| timestamp.is_some_and(|timestamp| timestamp > forked_at))
                    .unwrap_or(stream.usage.len())
            });
            prefixes.push(&stream.usage[..replay_len]);
        }
        // Do not copy a short history into every live cursor when a longer
        // version already includes it. Keep divergent candidates for the
        // child's actual rows to disambiguate.
        if prefixes.len() > 1
            && let Some(&longest) = prefixes.iter().max_by_key(|prefix| prefix.len())
            && prefixes.iter().all(|prefix| longest.starts_with(prefix))
        {
            prefixes.clear();
            prefixes.push(longest);
        }
        Some(prefixes)
    }

    fn index(&self, all_headers: bool) -> HashMap<String, Vec<Parent>> {
        let read = |files: &[(PathBuf, PathBuf)]| {
            files
                .iter()
                .map(|(path, _)| {
                    session_headers(path, all_headers)
                        .into_iter()
                        .filter_map(|header| header.session_id)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let workers = if self.single_thread {
            1
        } else {
            thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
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
        for (file, sessions) in ids.into_iter().enumerate() {
            for id in sessions {
                let copies: &mut Vec<Parent> =
                    parents.entry(id).or_insert_with(|| Vec::with_capacity(1));
                if copies.last().is_none_or(|previous| previous.file != file) {
                    copies.push(Parent {
                        file,
                        usage: OnceLock::new(),
                    });
                }
            }
        }
        parents
    }
}

fn read_parent_usage(dir: &Path, path: &Path, id: &str) -> ParentUsage {
    // Read untrimmed history, including the parent's own inherited turns.
    // This never follows another fork or re-enters an in-progress OnceLock.
    let mut stream = ParentUsage::default();
    let _ = visit_timed_file(dir, path, ReadMode::Parent(id), |event, _, _| {
        stream.timestamps.push(parse_ts_timestamp(&event.timestamp));
        stream.usage.push(CodexRawUsage {
            input_tokens: event.input_tokens,
            cached_input_tokens: event.cached_input_tokens,
            output_tokens: event.output_tokens,
            reasoning_output_tokens: event.reasoning_output_tokens,
            total_tokens: event.total_tokens,
        });
        Ok(())
    });
    stream
}

#[derive(Default)]
pub(super) struct CodexSessionMetadata {
    pub(super) origin: Option<Origin>,
    pub(super) session_id: Option<String>,
    pub(super) parent_id: Option<String>,
    timestamp: Option<TimestampMs>,
}

pub(super) fn fork_parents(path: &Path) -> Vec<String> {
    session_headers(path, true)
        .into_iter()
        .filter_map(|h| h.parent_id)
        .collect()
}

fn session_headers(path: &Path, all: bool) -> Vec<CodexSessionMetadata> {
    let mut headers = Vec::new();
    let Ok(file) = File::open(path) else {
        return headers;
    };
    let mut reader = if all {
        BufReader::with_capacity(128 * 1024, file)
    } else {
        BufReader::new(file)
    };
    let mut line = Vec::new();
    let mut tracker = HeaderTracker::default();
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n != 0) {
            break;
        }
        if let Some(metadata) = tracker.header(&line) {
            headers.push(metadata);
            if !all {
                break;
            }
        } else if !all && super::parser::has_logged_usage(&line) {
            break;
        }
    }
    headers
}

// A fork can copy its parent's own header (and its ancestors) before
// replaying the history. Only that chain is inherited. An unrelated header
// starts another session even if the previous fork never wrote any usage.
#[derive(Default)]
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
