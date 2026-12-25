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
    CacheRoot, cache_root_from_env, metadata_stamp, resume_prefix, write_cache_file,
};

use super::{
    parser::{CodexLineKind, ExecRow, SessionRow, codex_line_usage_kind},
    replay::{CodexSessionMetadata, HeaderTracker},
};

#[derive(Serialize, Deserialize)]
pub(super) enum Record {
    Header(u64, CodexSessionMetadata),
    Session(SessionRow),
    Exec(ExecRow),
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Log {
    pub(super) rows: Vec<Record>,
    // The checkpoint stops before an unterminated fragment. Its rows are
    // valid on exact hits but must be discarded before reading an append.
    complete_rows: usize,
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

fn cache_path(path: &Path) -> Option<PathBuf> {
    let CacheRoot::Dir(root) = cache_root_from_env() else {
        return None;
    };
    // Change the schema directory or filename version whenever the saved
    // projection or its interpretation changes.
    let key = fingerprint(path.as_os_str().as_encoded_bytes());
    Some(
        root.join("parse-v1/codex")
            .join(format!("rows-v1-{key:016x}.bin")),
    )
}

impl Cached {
    fn read(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        let (data, checksum) = bytes.split_at(bytes.len().checked_sub(8)?);
        if fingerprint(data).to_le_bytes() != checksum {
            return None;
        }
        let cached: Self = serde_json::from_slice(data).ok()?;
        (cached.log.offset <= cached.size && cached.log.complete_rows <= cached.log.rows.len())
            .then_some(cached)
    }

    fn save(&self, path: &Path) {
        if let Ok(mut bytes) = serde_json::to_vec(self) {
            bytes.extend_from_slice(&fingerprint(&bytes).to_le_bytes());
            write_cache_file(path, &bytes);
        }
    }
}

impl Log {
    pub(super) fn load(path: &Path, persistent: bool) -> Self {
        let cache = if persistent { cache_path(path) } else { None };
        Self::load_with_cache(path, cache.as_deref(), || File::open(path))
    }

    fn load_with_cache(
        path: &Path,
        cache: Option<&Path>,
        open: impl FnOnce() -> io::Result<File>,
    ) -> Self {
        let stamp = |m: &fs::Metadata| Some((m.len(), metadata_stamp(path, m)?));
        let before = cache
            .and_then(|_| fs::metadata(path).ok())
            .as_ref()
            .and_then(stamp);
        let cached = before.and_then(|_| Cached::read(cache?));
        let mut prefix = None;
        if let Some(old) = cached {
            if before == Some((old.size, old.stamp)) {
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
                    old.rows.truncate(old.complete_rows);
                    log = old;
                }
                Ok(None) => {}
                Err(_) => return Self::load(path, false),
            }
        }
        // Never publish a partial read or associate rows with a racing write.
        if let Ok(read) = log.scan(&mut reader, hash)
            && let (Some(cache), Some((size, key))) = (cache, before)
            && read == size
            && reader.get_ref().metadata().ok().as_ref().and_then(stamp) == before
            && fs::metadata(path).ok().as_ref().and_then(stamp) == before
        {
            let cached = Cached {
                size,
                stamp: key,
                log,
            };
            cached.save(cache);
            return cached.log;
        }
        log
    }

    fn scan(
        &mut self,
        reader: &mut impl BufRead,
        mut hash: Option<DefaultHasher>,
    ) -> io::Result<u64> {
        let mut line = Vec::new();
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
                self.prefix_hash = hash.as_ref().map_or(0, Hasher::finish);
                return Ok(self.offset + n);
            }
            if let Some(hash) = &mut hash {
                hash.write(&line);
            }
            self.push(&line);
            self.offset += n;
            self.complete_rows = self.rows.len();
        }
        self.prefix_hash = hash.as_ref().map_or(0, Hasher::finish);
        Ok(self.offset)
    }

    fn push(&mut self, line: &[u8]) {
        if let Some(header) = self.headers.header(line) {
            let identified = header.session_id.is_some();
            self.rows.push(Record::Header(self.offset, header));
            if identified {
                return;
            }
        }
        match codex_line_usage_kind(line) {
            Some(CodexLineKind::Session) => {
                if let Ok(value) = serde_json::from_slice(line)
                    && let Some(row) = SessionRow::from_entry(&value)
                {
                    self.rows.push(Record::Session(row));
                }
            }
            Some(CodexLineKind::Headless) => {
                if let Some(row) = ExecRow::parse(line) {
                    self.rows.push(Record::Exec(row));
                }
            }
            None => {}
        }
    }

    pub(super) fn rows_at_offset(&self, offset: u64) -> &[Record] {
        if offset == 0 {
            return &self.rows;
        }
        self.rows
            .iter()
            .position(|row| matches!(row, Record::Header(at, _) if *at == offset))
            .map_or(&[], |index| &self.rows[index..])
    }

    pub(super) fn headers(&self) -> impl Iterator<Item = (u64, &CodexSessionMetadata)> {
        self.rows.iter().filter_map(|row| match row {
            Record::Header(offset, header) => Some((*offset, header)),
            _ => None,
        })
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
    fn hits_without_opening_even_with_an_unterminated_record_and_recovers_from_corruption() {
        let fixture = fs_fixture!({"log.jsonl": format!("{CONTEXT}\n{COUNT}")});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let read = || Log::load_with_cache(&path, Some(&cache), || File::open(&path));
        let first = read();
        assert_eq!(first.rows.len(), 2);
        let mut bytes = fs::read(&cache).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private-text"));
        let hit = Log::load_with_cache(&path, Some(&cache), || panic!("opened unchanged log"));
        assert_eq!(hit.complete_rows, 1);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&hit).unwrap()
        );
        bytes[8] ^= 1;
        fs::write(&cache, &bytes).unwrap();
        assert!(Cached::read(&cache).is_none());
        assert_eq!(read().rows.len(), 2);
        assert!(Cached::read(&cache).is_some());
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
        assert_eq!(log.rows.len(), 2);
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
        let mut reader = BufReader::with_capacity(17, File::open(&path).unwrap());
        assert!(
            resume_prefix(&mut reader, old.offset, old.prefix_hash)
                .unwrap()
                .is_some()
        );
        assert_eq!(reader.stream_position().unwrap(), old.offset);
        let grown = read();
        assert_eq!(grown.headers().count(), 2);
        assert_eq!(grown.rows.len(), 4);
        assert_eq!(
            serde_json::to_vec(&grown.rows).unwrap(),
            serde_json::to_vec(&Log::load(&path, false).rows).unwrap()
        );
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
        assert_eq!(grown.rows.len(), 2);
        assert_eq!(
            serde_json::to_vec(&grown.rows).unwrap(),
            serde_json::to_vec(&Log::load(&path, false).rows).unwrap()
        );
    }
}
