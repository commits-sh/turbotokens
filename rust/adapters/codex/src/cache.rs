//! File-local inputs to replay, never resolved totals. A copy, a fork parent,
//! or the home's configured tier can change without touching this file.

use std::{
    fs::{self, File},
    hash::{DefaultHasher, Hasher},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use turbotokens_adapter_common::live::snapshot::Stamp;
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

// Uncacheable sources still need an identity for repeated reads in one
// report. Include the fallback day separately, since it isn't in the bytes.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Version {
    #[default]
    Unreadable,
    Cached(u64),
    Content(u64),
    // Keep this read in memory if the replay index needs it again.
    InFlight,
    Unstable,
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
    pub(super) version: Version,
    // Source offset and byte position in the packed stream.
    index: Vec<(u64, usize, CodexSessionMetadata)>,
    // The checkpoint stops before an unterminated fragment. Its rows are
    // valid on exact hits but must be discarded before reading an append.
    complete_bytes: usize,
    offset: u64,
    prefix_hash: u64,
    headers: HeaderTracker,
}

// A filesystem may supply enough information to detect an in-flight
// write but no reliable generation for a future cache hit.
#[derive(PartialEq, Eq)]
struct SourceState {
    file: Stamp,
    cache_key: Option<u64>,
}

impl SourceState {
    fn read(path: &Path, file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        Some(Self {
            file: Stamp::from_metadata(&meta).ok()?,
            cache_key: metadata_stamp(path, &meta),
        })
    }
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
    // Only reuse that exact projection. The caller handles eviction.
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
        cached.log.version = Version::Cached(stamp);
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
                old.log.version = Version::Cached(old.stamp);
                old.log.modified = metadata.and_then(|m| m.modified().ok());
                return old.log;
            }
            if before.is_some_and(|(size, _)| size > old.size) {
                prefix = Some(old.log);
            }
        }
        Self::read_source(
            path,
            cache.zip(before),
            prefix,
            open(),
            |file| BufReader::with_capacity(128 * 1024, file),
            |file| SourceState::read(path, file),
        )
    }

    fn read_source(
        path: &Path,
        mut cache: Option<(&Path, (u64, u64))>,
        mut prefix: Option<Self>,
        first: io::Result<File>,
        buffer: impl Fn(File) -> BufReader<File>,
        state: impl Fn(&File) -> Option<SourceState>,
    ) -> Self {
        // The first fill during prefix verification can buffer the *entire*
        // tail. Bracket it and the scan with the same open-file snapshot.
        // Rewrites and replacements invalidate the buffered prefix.
        let mut first = Some(first);
        for _ in 0..3 {
            let Ok(file) = first.take().unwrap_or_else(|| File::open(path)) else {
                return Self::default();
            };
            let snapshot = state(&file);
            let mut reader = buffer(file);
            let mut hash = DefaultHasher::new();
            let mut log = Self::default();
            if let Some(mut old) = prefix.take() {
                match resume_prefix(&mut reader, old.offset, old.prefix_hash) {
                    Ok(Some(verified)) => {
                        hash = verified;
                        old.rows.truncate(old.complete_bytes);
                        old.index.retain(|(_, pos, _)| *pos < old.complete_bytes);
                        log = old;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        cache = None;
                        continue;
                    }
                }
            }
            // A placeholder may report zero or only the hydrated prefix.
            // Read to EOF. Only an exact length is eligible for publication.
            let Ok(read) = log.scan(&mut reader, &mut hash) else {
                return Self::default();
            };
            log.version = Version::Content(hash.finish());
            if let Some(snapshot) = snapshot {
                log.modified = Some(snapshot.file.modified);
                let after = state(reader.get_ref());
                // An archived or growing log is usable only for this report.
                let current = fs::metadata(path).and_then(|m| Stamp::from_metadata(&m));
                let replaced = current.as_ref().is_ok_and(|m| !m.same_file(&snapshot.file));
                // Include growth between the cache lookup and opening the file.
                let grew = cache.is_some_and(|(_, (size, _))| read > size)
                    || current.as_ref().is_ok_and(|m| m.len > snapshot.file.len);
                if current.is_err() || (grew && !replaced) {
                    log.version = Version::InFlight;
                    return log;
                }
                if replaced || after.as_ref() != Some(&snapshot) {
                    cache = None;
                    continue;
                }
                if let Some((cache, (size, stamp))) = cache
                    && read == size
                    && snapshot.file.len == size
                    && snapshot.cache_key == Some(stamp)
                {
                    let mut cached = Cached {
                        size,
                        stamp: scanned_stamp(stamp, hash.finish()),
                        log,
                    };
                    cached.log.version = Version::Cached(cached.stamp);
                    cached.save(cache);
                    return cached.log;
                }
            }
            return log;
        }
        Self {
            version: Version::Unstable,
            ..Self::default()
        }
    }

    /// One read without checking for changes, once every careful retry has
    /// lost. A log that never holds still counts with what is there instead
    /// of failing the whole report. Nothing from it is ever saved.
    pub(super) fn read_moving(path: &Path) -> Self {
        let Ok(file) = File::open(path) else {
            return Self::default();
        };
        let mut log = Self {
            modified: file.metadata().and_then(|m| m.modified()).ok(),
            ..Self::default()
        };
        let mut reader = BufReader::with_capacity(128 * 1024, file);
        if log.scan(&mut reader, &mut DefaultHasher::new()).is_err() {
            return Self::default();
        }
        log.version = Version::InFlight;
        log
    }

    fn scan(&mut self, reader: &mut impl BufRead, hash: &mut DefaultHasher) -> io::Result<u64> {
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
                self.prefix_hash = hash.finish();
                hash.write(&line);
                return Ok(self.offset + n);
            }
            hash.write(&line);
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
        self.prefix_hash = hash.finish();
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

    fn headless(input: u64) -> String {
        format!(r#"{{"usage":{{"input_tokens":{input}}},"model":"gpt-5"}}"#) + "\n"
    }

    fn headless_total(log: &Log) -> u64 {
        log.rows_at_offset(0)
            .map(|row| match row {
                Record::Exec(row) => row.usage.input_tokens,
                _ => panic!("expected headless usage"),
            })
            .sum()
    }

    #[test]
    fn a_log_replaced_on_every_read_still_counts_without_saving() {
        let fixture = fs_fixture!({"log.jsonl": headless(100)});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let meta = path.metadata().unwrap();
        let reads = std::cell::Cell::new(0);
        let log = Log::read_source(
            &path,
            Some((&cache, (meta.len(), metadata_stamp(&path, &meta).unwrap()))),
            None,
            File::open(&path),
            |file| {
                reads.set(reads.get() + 1);
                let mut reader = BufReader::new(file);
                reader.fill_buf().unwrap();
                fs::remove_file(&path).unwrap();
                fs::write(&path, headless(100)).unwrap();
                reader
            },
            |file| SourceState::read(&path, file),
        );
        // The plan repeats the careful reads before it settles for this one.
        assert!(matches!(log.version, Version::Unstable));
        assert_eq!(reads.get(), 3);
        let last = Log::read_moving(&path);
        assert_eq!(headless_total(&last), 100);
        assert!(last.version == Version::InFlight && last.modified.is_some());
        assert!(!cache.exists());
        fs::remove_file(&path).unwrap();
        assert_eq!(headless_total(&Log::read_moving(&path)), 0);
    }

    #[test]
    fn move_or_append_keeps_the_open_log_without_reopening_or_saving() {
        for archive in [true, false] {
            let fixture = fs_fixture!({"log.jsonl": headless(100)});
            let path = fixture.path("log.jsonl");
            let cache = fixture.path("cache/result");
            let meta = path.metadata().unwrap();
            let log = Log::read_source(
                &path,
                Some((&cache, (meta.len(), metadata_stamp(&path, &meta).unwrap()))),
                None,
                File::open(&path),
                |file| {
                    let mut reader = BufReader::new(file);
                    reader.fill_buf().unwrap();
                    if archive {
                        fs::rename(&path, fixture.path("archived.jsonl")).unwrap();
                    } else {
                        fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .unwrap()
                            .write_all(headless(220).as_bytes())
                            .unwrap();
                    }
                    reader
                },
                |file| SourceState::read(&path, file),
            );
            assert_eq!(headless_total(&log), if archive { 100 } else { 320 });
            assert!(log.version == Version::InFlight);
            assert!(!cache.exists());
        }
    }

    #[test]
    fn rewrite_after_prefix_fill_restarts_from_zero_with_the_new_day() {
        use std::time::{Duration, UNIX_EPOCH};
        let day = UNIX_EPOCH + Duration::from_secs(1_796_947_200);
        let tomorrow = day + Duration::from_secs(86400);
        for (replacement, expected, rename) in [
            (headless(500) + &headless(660), 1160, false),
            (headless(555), 555, false),
            (String::new(), 0, false),
            (headless(500) + &headless(660), 1160, true),
        ] {
            for cached in [true, false] {
                let fixture = fs_fixture!({"log.jsonl": headless(100)});
                let path = fixture.path("log.jsonl");
                let cache = fixture.path("cache/result");
                let set_day = |date| {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_modified(date)
                        .unwrap();
                };
                set_day(day);
                let prefix =
                    cached.then(|| Log::load_with_cache(&path, Some(&cache), || File::open(&path)));
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(headless(220).as_bytes())
                    .unwrap();
                set_day(day);
                let meta = path.metadata().unwrap();
                let key = metadata_stamp(&path, &meta).unwrap();
                let fills = std::cell::Cell::new(0);
                let log = Log::read_source(
                    &path,
                    cached.then_some((cache.as_path(), (meta.len(), key))),
                    prefix,
                    File::open(&path),
                    |file| {
                        let mut reader = BufReader::new(file);
                        if fills.get() == 0 {
                            assert_eq!(reader.fill_buf().unwrap().len() as u64, meta.len());
                            if rename {
                                let other = fixture.write_file("replacement", &replacement);
                                fs::rename(other, &path).unwrap();
                            } else {
                                fs::write(&path, &replacement).unwrap();
                            }
                            set_day(tomorrow);
                        }
                        fills.set(fills.get() + 1);
                        reader
                    },
                    |file| SourceState::read(&path, file),
                );
                assert_eq!(headless_total(&log), expected);
                assert_eq!(log.modified, Some(tomorrow));
                assert_eq!(fills.get(), 2);
            }
        }
    }

    #[test]
    fn placeholder_length_never_caps_readable_usage_or_publishes_a_short_entry() {
        let first = headless(100);
        let fixture = fs_fixture!({"log.jsonl": first.clone() + &headless(220)});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        for len in [0, first.len() as u64] {
            for cached in [true, false] {
                let log = Log::read_source(
                    &path,
                    cached.then_some((cache.as_path(), (len, 123))),
                    None,
                    File::open(&path),
                    BufReader::new,
                    |file| {
                        let mut state = SourceState::read(&path, file).unwrap();
                        state.file.len = len;
                        state.cache_key = Some(123);
                        Some(state)
                    },
                );
                assert_eq!(headless_total(&log), 320);
                assert!(!cache.exists());
            }
        }
    }

    #[test]
    fn fork_uses_one_parent_version_across_replacement_eviction_and_uncached_replay() {
        use crate::{parser::visit_codex_session_file, replay::CodexReplayPlan};
        let delta = |second: u8, tokens: u64| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "event_msg", "timestamp": format!("2026-12-11T00:00:{second:02}Z"),
                    "payload": {"type": "token_count", "info": {
                        "last_token_usage": {"input_tokens": tokens}
                    }}
                })
            )
        };
        let short = String::from("{\"type\":\"session_meta\",\"payload\":{\"id\":\"p\"}}\n")
            + &delta(1, 100);
        let long = short.clone() + &delta(2, 200);
        let child = String::from(
            r#"{"type":"session_meta","timestamp":"2026-12-11T00:00:05Z","payload":{"id":"c","forked_from_id":"p"}}"#,
        ) + "\n"
            + &delta(10, 100)
            + &delta(15, 200);
        for (initial, changed) in [(&short, &long), (&long, &short)] {
            for evict in [false, true] {
                let fixture = fs_fixture!({"00.jsonl": initial, "12.jsonl": &child});
                for i in 1..12 {
                    let _ = fixture.write_file(format!("{i:02}.jsonl"), "{}\n");
                }
                let files = crate::paths::collect_codex_usage_files(fixture.root());
                let parent = &files[0];
                let last = &files[12];
                Log::load(parent, true);
                Log::load(last, true);
                writeln!(
                    fs::OpenOptions::new().append(true).open(last).unwrap(),
                    "{{}}"
                )
                .unwrap();
                let plan = CodexReplayPlan::new([(fixture.root(), files.as_slice())], true);
                let mut attempts = 0;
                let total = plan
                    .report(|plan| {
                        attempts += 1;
                        let mut total = 0;
                        for path in &files {
                            if path == last {
                                // Change the parent between billing and replay on
                                // every attempt, even on the final pinned read.
                                fs::write(
                                    parent,
                                    if attempts % 2 == 1 { changed } else { initial },
                                )
                                .unwrap();
                                if evict {
                                    if let Some(cache) = cache_path(parent) {
                                        let _ = fs::remove_file(cache);
                                    }
                                } else {
                                    Log::load(parent, true);
                                }
                            }
                            visit_codex_session_file(fixture.root(), path, plan, |event, _| {
                                total += event.input_tokens;
                                Ok(())
                            })?;
                        }
                        Ok(total)
                    })
                    .unwrap();
                assert_eq!(total, 300);
                assert_eq!(attempts, 3);
            }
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
        assert!(log.version == Version::InFlight);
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
