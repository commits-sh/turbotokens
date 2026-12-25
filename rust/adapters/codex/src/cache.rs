//! File-local inputs to replay, never resolved totals. A copy, a fork parent,
//! or the home's configured tier can change without touching this file.

use std::{
    fs::{self, File},
    hash::{DefaultHasher, Hasher},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use turbotokens_core::cache_dir::{
    CacheRoot, cache_root_from_env,
    codec::{Reader, Writer},
    metadata_stamp, resume_prefix, scanned_stamp, verified_stamp, write_cache_file,
};

use super::{
    parser::{CodexLineKind, ExecRow, SessionRow, codex_line_usage_kind},
    replay::{CodexSessionMetadata, HeaderTracker},
};

use crate::{CodexRawUsage, CodexServiceTier};

pub(super) enum Record<'a> {
    Header(&'a CodexSessionMetadata),
    Session(SessionRow),
    Exec(ExecRow),
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Log {
    // Encode counters as they arrive. Replay decodes one at a time, so
    // even a cache hit never needs a Vec<Record> or a second JSON buffer.
    #[serde(skip)]
    rows: Writer,
    #[serde(skip)]
    pub(super) modified: Option<std::time::SystemTime>,
    #[serde(skip)]
    pub(super) verified: Option<u64>,
    // Source offset and byte position in the packed stream.
    index: Vec<(u64, usize, CodexSessionMetadata)>,
    // The checkpoint stops before an unterminated fragment. Its rows are
    // valid on exact hits but must be discarded before reading an append.
    complete_bytes: usize,
    offset: u64,
    prefix_hash: u64,
    headers: HeaderTracker,
}

#[derive(Serialize, Deserialize)]
struct Cached {
    size: u64,
    stamp: u64,
    log: Log,
}

fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = DefaultHasher::new();
    hash.write(bytes);
    hash.finish()
}

pub(super) fn file_key(path: &Path) -> u64 {
    fingerprint(path.as_os_str().as_encoded_bytes())
}

fn cache_path(path: &Path) -> Option<PathBuf> {
    let CacheRoot::Dir(root) = cache_root_from_env() else {
        return None;
    };
    // Change the schema directory or filename version whenever the saved
    // projection or its interpretation changes.
    let key = file_key(path);
    Some(
        root.join("parse-v1/codex")
            .join(format!("rows-v2-{key:016x}.bin")),
    )
}

impl Cached {
    fn read(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        let (data, checksum) = bytes.split_at(bytes.len().checked_sub(8)?);
        if fingerprint(data).to_le_bytes() != checksum {
            return None;
        }
        let (body, length) = data.split_at(data.len().checked_sub(8)?);
        let len = usize::try_from(u64::from_le_bytes(length.try_into().ok()?)).ok()?;
        let end = body.len().checked_sub(len)?;
        let mut cached: Self = serde_json::from_slice(&body[end..]).ok()?;
        if cached.log.offset > cached.size
            || cached.log.complete_bytes > end
            || cached.log.index.iter().any(|(_, pos, _)| *pos >= end)
        {
            return None;
        }
        let mut bytes = bytes;
        bytes.truncate(end);
        cached.log.rows = Writer::from_vec(bytes);
        Some(cached)
    }

    // The small JSON footer holds the source stamp, append checkpoint
    // and header index. The checksum covers it and every packed record.
    fn save(&mut self, path: &Path) {
        if let Ok(footer) = serde_json::to_vec(self) {
            let rows = &mut self.log.rows;
            let end = rows.bytes().len();
            rows.push_bytes(&footer);
            rows.push_u64(footer.len() as u64);
            rows.push_u64(fingerprint(rows.bytes()));
            write_cache_file(path, rows.bytes());
            rows.truncate(end);
        }
    }
}

// Counter records dominate large logs. Their tag encodes the two optional
// usage fields. Headless rows always carry a single normalized usage.
const HEADER: u8 = 0;
const MODEL: u8 = 1;
const TIER: u8 = 2;
const EXEC: u8 = 3;
const COUNT: u8 = 4;
const REPEAT_COUNT: u8 = 8;

fn write_usage(rows: &mut Writer, usage: CodexRawUsage) {
    rows.push_u64(usage.input_tokens);
    rows.push_u64(usage.cached_input_tokens);
    rows.push_u64(usage.output_tokens);
    rows.push_u64(usage.reasoning_output_tokens);
    rows.push_u64(usage.total_tokens);
}

fn read_usage(rows: &mut Reader<'_>) -> Option<CodexRawUsage> {
    Some(CodexRawUsage {
        input_tokens: rows.read_u64()?,
        cached_input_tokens: rows.read_u64()?,
        output_tokens: rows.read_u64()?,
        reasoning_output_tokens: rows.read_u64()?,
        total_tokens: rows.read_u64()?,
    })
}

fn read_count(tag: u8, rows: &mut Reader<'_>) -> Option<SessionRow> {
    Some(SessionRow::Count {
        timestamp: rows.read_str()?,
        model: rows.read_opt_str()?,
        last: if tag & 1 != 0 {
            Some(read_usage(rows)?)
        } else {
            None
        },
        total: if tag & 2 != 0 {
            Some(read_usage(rows)?)
        } else {
            None
        },
    })
}

impl Log {
    // Another consumer of this report has already verified the source.
    // Only reuse that exact projection. An intervening cache publication
    // or eviction falls back to ordinary validation.
    pub(super) fn reopen(
        path: &Path,
        stamp: u64,
        modified: Option<std::time::SystemTime>,
    ) -> Option<Self> {
        let mut cached = Cached::read(&cache_path(path)?)?;
        if cached.stamp != stamp {
            return None;
        }
        cached.log.modified = modified;
        cached.log.verified = Some(stamp);
        Some(cached.log)
    }

    pub(super) fn load(path: &Path, persistent: bool) -> Self {
        let cache = if persistent { cache_path(path) } else { None };
        Self::load_with_cache(path, cache.as_deref(), || File::open(path))
    }

    fn load_with_cache(
        path: &Path,
        cache: Option<&Path>,
        open: impl FnOnce() -> io::Result<File>,
    ) -> Self {
        Self::load_from(path, cache, open, Cached::read)
    }

    fn load_from(
        path: &Path,
        cache: Option<&Path>,
        open: impl FnOnce() -> io::Result<File>,
        read_cache: impl FnOnce(&Path) -> Option<Cached>,
    ) -> Self {
        let stamp = |m: &fs::Metadata| Some((m.len(), metadata_stamp(path, m)?));
        let metadata = cache.and_then(|_| fs::metadata(path).ok());
        let before = metadata.as_ref().and_then(stamp);
        let cached = before.and_then(|_| read_cache(cache?));
        let mut prefix = None;
        if let Some(mut old) = cached {
            if before.is_some_and(|(size, key)| {
                size == old.size && verified_stamp(path, key) == Some(old.stamp)
            }) && fs::metadata(path).ok().as_ref().and_then(stamp) == before
            {
                old.log.verified = Some(old.stamp);
                old.log.modified = metadata.and_then(|m| m.modified().ok());
                return old.log;
            }
            if before.is_some_and(|(size, _)| size > old.size) {
                prefix = Some(old.log);
            }
        }
        let Ok(file) = open() else {
            return Self::default();
        };
        let mut reader = BufReader::with_capacity(128 * 1024, file);
        let mut hash = before.map(|_| DefaultHasher::new());
        let mut log = Self::default();
        if let Some(mut old) = prefix {
            match resume_prefix(&mut reader, old.offset, old.prefix_hash) {
                Ok(Some(verified)) => {
                    hash = Some(verified);
                    old.rows.truncate(old.complete_bytes);
                    old.index.retain(|(_, pos, _)| *pos < old.complete_bytes);
                    log = old;
                }
                Ok(None) => {}
                Err(_) => return Self::load(path, false),
            }
        }
        // Capture the length and fallback date together. Do not consume
        // a later append with the earlier day, even on a cache miss.
        let snapshot = reader.get_ref().metadata().ok();
        let remaining = snapshot
            .as_ref()
            .map_or(u64::MAX, |m| m.len().saturating_sub(log.offset));
        log.modified = snapshot.and_then(|m| m.modified().ok());
        let mut source = io::Read::take(&mut reader, remaining);
        // Never publish a partial read or associate rows with a racing write.
        if let Ok(read) = log.scan(&mut source, hash.as_mut())
            && let (Some(cache), Some((size, key))) = (cache, before)
            && read == size
            && reader.get_ref().metadata().ok().as_ref().and_then(stamp) == before
            && fs::metadata(path).ok().as_ref().and_then(stamp) == before
        {
            let mut cached = Cached {
                size,
                stamp: scanned_stamp(key, hash.as_ref().map_or(0, Hasher::finish)),
                log,
            };
            cached.log.verified = Some(cached.stamp);
            cached.save(cache);
            return cached.log;
        }
        log
    }

    fn scan(
        &mut self,
        reader: &mut impl BufRead,
        mut hash: Option<&mut DefaultHasher>,
    ) -> io::Result<u64> {
        let mut line = Vec::new();
        let mut previous_count: Option<std::ops::Range<usize>> = None;
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)? as u64;
            if n == 0 {
                break;
            }
            if line.last() != Some(&b'\n') {
                let previous = self.headers.clone();
                self.push(&line);
                self.headers = previous;
                self.prefix_hash = hash.as_deref().map_or(0, Hasher::finish);
                if let Some(hash) = hash {
                    hash.write(&line);
                }
                return Ok(self.offset + n);
            }
            if let Some(hash) = &mut hash {
                hash.write(&line);
            }
            let start = self.rows.bytes().len();
            self.push(&line);
            let bytes = self.rows.bytes();
            if let Some(tag) = bytes.get(start) {
                // Preserve every occurrence, even for identical last-only
                // deltas. A repeat never crosses a header or append boundary.
                if !(COUNT..REPEAT_COUNT).contains(tag) {
                    previous_count = None;
                } else if previous_count
                    .as_ref()
                    .is_some_and(|previous| bytes[previous.clone()] == bytes[start..])
                {
                    self.rows.truncate(start);
                    self.rows.push_u8(REPEAT_COUNT);
                } else {
                    previous_count = Some(start..bytes.len());
                }
            }
            self.offset += n;
            self.complete_bytes = self.rows.bytes().len();
        }
        self.prefix_hash = hash.as_deref().map_or(0, Hasher::finish);
        Ok(self.offset)
    }

    fn push(&mut self, line: &[u8]) {
        if let Some(header) = self.headers.header(line) {
            let identified = header.session_id.is_some();
            self.index
                .push((self.offset, self.rows.bytes().len(), header));
            self.rows.push_u8(HEADER);
            self.rows.push_u32((self.index.len() - 1) as u32);
            if identified {
                return;
            }
        }
        match codex_line_usage_kind(line) {
            Some(CodexLineKind::Session) => {
                if let Ok(value) = serde_json::from_slice(line)
                    && let Some(row) = SessionRow::from_entry(&value)
                {
                    match row {
                        SessionRow::Model(model) => {
                            self.rows.push_u8(MODEL);
                            self.rows.push_str(&model);
                        }
                        SessionRow::Tier(tier) => {
                            self.rows.push_u8(TIER);
                            self.rows.push_opt_bool(tier.map(CodexServiceTier::is_fast));
                        }
                        SessionRow::Count {
                            timestamp,
                            model,
                            last,
                            total,
                        } => {
                            self.rows.push_u8(
                                COUNT | u8::from(last.is_some()) | (u8::from(total.is_some()) << 1),
                            );
                            self.rows.push_str(&timestamp);
                            self.rows.push_opt_str(model.as_deref());
                            for usage in [last, total].into_iter().flatten() {
                                write_usage(&mut self.rows, usage);
                            }
                        }
                    }
                }
            }
            Some(CodexLineKind::Headless) => {
                if let Some(row) = ExecRow::parse(line) {
                    self.rows.push_u8(EXEC);
                    write_usage(&mut self.rows, row.usage);
                    self.rows.push_opt_str(row.model.as_deref());
                    self.rows.push_opt_str(row.event_time.as_deref());
                    self.rows.push_opt_str(row.model_time.as_deref());
                }
            }
            None => {}
        }
    }

    pub(super) fn rows_at_offset(&self, offset: u64) -> impl Iterator<Item = Record<'_>> {
        let bytes = self.rows.bytes();
        let start = if offset == 0 {
            0
        } else {
            self.index
                .iter()
                .find(|(at, _, _)| *at == offset)
                .map_or(bytes.len(), |(_, pos, _)| *pos)
        };
        let mut rows = Reader::new(&bytes[start..]);
        let mut previous_count = None;
        std::iter::from_fn(move || {
            let tag = rows.read_u8()?;
            Some(match tag {
                HEADER => Record::Header(&self.index.get(rows.read_u32()? as usize)?.2),
                MODEL => Record::Session(SessionRow::Model(rows.read_str()?)),
                TIER => Record::Session(SessionRow::Tier(rows.read_opt_bool()?.map(|fast| {
                    if fast {
                        CodexServiceTier::Fast
                    } else {
                        CodexServiceTier::Standard
                    }
                }))),
                EXEC => Record::Exec(ExecRow {
                    usage: read_usage(&mut rows)?,
                    model: rows.read_opt_str()?,
                    event_time: rows.read_opt_str()?,
                    model_time: rows.read_opt_str()?,
                }),
                COUNT..=7 => {
                    previous_count = Some((tag, rows.remaining()));
                    Record::Session(read_count(tag, &mut rows)?)
                }
                REPEAT_COUNT => {
                    let (tag, payload) = previous_count?;
                    Record::Session(read_count(tag, &mut Reader::new(payload))?)
                }
                _ => return None,
            })
        })
    }

    pub(super) fn headers(&self) -> impl Iterator<Item = (u64, &CodexSessionMetadata)> {
        self.index.iter().map(|(at, _, header)| (*at, header))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek as _, Write as _};
    use turbotokens_test_support::fs_fixture;

    const CONTEXT: &str =
        r#"{"type":"turn_context","payload":{"model":"gpt-5","instructions":"private-text"}}"#;
    const COUNT: &str = r#"{"type":"event_msg","timestamp":"2026-12-10T00:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":123}}}}"#;

    #[test]
    fn packed_repeats_preserve_multiplicity_at_headers_and_appends() {
        let count = COUNT.replace("total_token_usage", "last_token_usage");
        let run = format!("{count}\n").repeat(4);
        let header = r#"{"type":"session_meta","payload":{"id":"another"}}"#;
        let fixture = fs_fixture!({"log.jsonl": format!("{run}{header}\n{run}{count}")});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let read = || Log::load_with_cache(&path, Some(&cache), || File::open(&path));
        let first = read();
        assert_eq!(first.rows_at_offset(0).count(), 10);
        assert!(first.rows.bytes().len() < 3 * 70 + 16);
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "\n{count}"
        )
        .unwrap();
        for log in [read(), read()] {
            assert_eq!(log.rows_at_offset(0).count(), 11);
            let mut segment = log.rows_at_offset(run.len() as u64);
            assert!(matches!(segment.next(), Some(Record::Header(_))));
            let mut seen = 0;
            for row in segment {
                let Record::Session(SessionRow::Count {
                    last: Some(usage),
                    total: None,
                    ..
                }) = row
                else {
                    panic!("expected a last-only count")
                };
                assert_eq!(usage.input_tokens, 123);
                seen += 1;
            }
            assert_eq!(seen, 6);
        }
    }

    #[test]
    fn hits_without_opening_even_with_an_unterminated_record_and_recovers_from_corruption() {
        let fixture = fs_fixture!({"log.jsonl": format!("{CONTEXT}\n{COUNT}")});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let read = || Log::load_with_cache(&path, Some(&cache), || File::open(&path));
        let first = read();
        assert_eq!(first.rows_at_offset(0).count(), 2);
        let mut bytes = fs::read(&cache).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private-text"));
        let hit = Log::load_with_cache(&path, Some(&cache), || panic!("opened unchanged log"));
        assert_eq!(hit.complete_bytes, 1 + 4 + "gpt-5".len());
        assert_eq!(first.rows, hit.rows);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&hit).unwrap()
        );
        bytes[8] ^= 1;
        fs::write(&cache, &bytes).unwrap();
        assert!(Cached::read(&cache).is_none());
        assert_eq!(read().rows_at_offset(0).count(), 2);
        assert!(Cached::read(&cache).is_some());
    }

    #[test]
    fn timestamp_less_rows_use_the_same_snapshot_as_their_fallback_day() {
        use std::time::{Duration, UNIX_EPOCH};
        const ROW: &str = r#"{"usage":{"input_tokens":100},"model":"gpt-5"}"#;
        for replace in [false, true] {
            let fixture = fs_fixture!({"log.jsonl": format!("{ROW}\n")});
            let path = fixture.path("log.jsonl");
            let cache = fixture.path("cache/result");
            let day = |n: u64| UNIX_EPOCH + Duration::from_secs(1_700_000_000 + n * 86400);
            let set_day = |n| {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(day(n))
                    .unwrap()
            };
            set_day(0);
            let open = || File::open(&path);
            let _ = Log::load_with_cache(&path, Some(&cache), open);
            let old = Log::load_with_cache(&path, Some(&cache), open);
            let raced = Log::load_from(&path, Some(&cache), open, |cache| {
                let cached = Cached::read(cache).unwrap();
                if replace {
                    let temp = fixture.path("new");
                    fs::write(&temp, format!("{ROW}\n{ROW}\n")).unwrap();
                    fs::rename(temp, &path).unwrap();
                } else {
                    writeln!(
                        fs::OpenOptions::new().append(true).open(&path).unwrap(),
                        "{ROW}"
                    )
                    .unwrap();
                }
                set_day(1);
                Some(cached)
            });
            assert_eq!(old.modified, Some(day(0)));
            assert_eq!(old.rows_at_offset(0).count(), 1);
            assert_eq!(raced.modified, Some(day(1)));
            assert_eq!(raced.rows_at_offset(0).count(), 2);
        }
    }

    #[test]
    fn a_racing_write_does_not_publish_mismatched_metadata() {
        let fixture = fs_fixture!({"log.jsonl": COUNT});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let log = Log::load_with_cache(&path, Some(&cache), || {
            let file = File::open(&path)?;
            fs::write(&path, format!("{COUNT}\n{COUNT}"))?;
            Ok(file)
        });
        assert_eq!(log.rows_at_offset(0).count(), 2);
        assert!(!cache.exists());
    }

    #[test]
    fn resumes_before_the_fragment_and_retains_inherited_header_state() {
        let child = r#"{"type":"session_meta","payload":{"id":"child","forked_from_id":"parent"}}"#;
        let parent = r#"{"type":"session_meta","payload":{"id":"parent"}}"#;
        let prefix = format!("{child}\n{CONTEXT}\n");
        let fixture = fs_fixture!({"log.jsonl": format!("{prefix}{parent}")});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let read = || Log::load_with_cache(&path, Some(&cache), || File::open(&path));
        let old = read();
        assert_eq!(old.offset, prefix.len() as u64);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "\n{COUNT}\n{parent}").unwrap();
        drop(file);
        let mut reader = BufReader::with_capacity(17, File::open(&path).unwrap());
        assert!(
            resume_prefix(&mut reader, old.offset, old.prefix_hash)
                .unwrap()
                .is_some()
        );
        assert_eq!(reader.stream_position().unwrap(), old.offset);
        let grown = read();
        assert_eq!(grown.headers().count(), 2);
        assert_eq!(grown.rows_at_offset(0).count(), 4);
        assert_eq!(grown.rows, Log::load(&path, false).rows);
    }

    #[test]
    fn rejects_edited_middle_on_growth_even_with_identical_boundaries() {
        let pad = " ".repeat(150_000);
        let fixture = fs_fixture!({"log.jsonl": format!("{pad}\n{COUNT}\n{pad}\n")});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let read = || Log::load_with_cache(&path, Some(&cache), || File::open(&path));
        let old = read();
        fs::write(
            &path,
            format!("{pad}\n{}\n{pad}\n{COUNT}\n", COUNT.replace("123", "456")),
        )
        .unwrap();
        let mut file = BufReader::new(File::open(&path).unwrap());
        assert!(
            resume_prefix(&mut file, old.offset, old.prefix_hash)
                .unwrap()
                .is_none()
        );
        let grown = read();
        assert_eq!(grown.rows_at_offset(0).count(), 2);
        assert_eq!(grown.rows, Log::load(&path, false).rows);
    }
}
