//! On-disk parse cache for Claude JSONL usage files.
//!
//! Parsing large JSONL logs dominates report runtime, so each source file gets
//! a sibling cache file holding the timezone/mode/pricing-independent records
//! scanned from its bytes. Repeat runs validate the cache against the file's
//! metadata stamp and verify old bytes before parsing appends. All cache I/O is
//! best-effort: any decode or I/O problem falls back to a full rescan and never
//! fails the report.

use std::{
    fs,
    hash::{DefaultHasher, Hasher},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

use rustc_hash::FxHasher;
use turbotokens_adapter_common::live::snapshot::Stamp;
pub(crate) use turbotokens_core::cache_dir::metadata_stamp;
use turbotokens_core::cache_dir::{
    CacheRoot, cache_root_from_env, resume_prefix, scanned_stamp, verified_stamp, write_cache_file,
};

use crate::{CacheCreationRaw, Speed, TokenUsageRaw};

const MAGIC: &[u8; 4] = b"CCPC";
// Version 3 replaces the mtime-only stamp with file identity/change metadata.
// This also invalidates earlier caches that could omit whitespace-formatted JSON.
// Version 4 invalidates caches that omitted rows whose
// `message.usage.iterations[].model` is null (fixed in 1.1.7, whose unchanged
// version kept serving those omissions from warm caches).
// Version 5 rescans rows previously omitted for non-millisecond fractions.
// Version 6 stores the final fragment for exact hits and a checkpoint before it.
// Version 5 remains usable on exact hits only.
const VERSION: u32 = 6;

const REPORT_MAGIC: &[u8; 4] = b"CCRB";
// Reports are aggregated from cached rows, so they move with VERSION.
const REPORT_VERSION: u32 = 5;
const REPORT_SLOT_COUNT: u64 = 256;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Result of scanning a byte slice for usage records.
///
/// Only complete (newline-terminated) lines feed `entries`/`min_timestamp_ms`;
/// `consumed` marks the offset just past the last newline so a partial trailing
/// line is re-read on the next run. A trailing unterminated line is still
/// scanned into `tail_*` so reports match the historical uncached behavior,
/// but is discarded before parsing an append.
pub(crate) struct ScanResult<R> {
    pub consumed: u64,
    pub min_timestamp_ms: Option<i64>,
    pub entries: Vec<R>,
    pub tail_min_timestamp_ms: Option<i64>,
    pub tail_entries: Vec<R>,
}

impl<R> ScanResult<R> {
    pub fn new() -> Self {
        Self {
            consumed: 0,
            min_timestamp_ms: None,
            entries: Vec::new(),
            tail_min_timestamp_ms: None,
            tail_entries: Vec::new(),
        }
    }
}

impl<R> Default for ScanResult<R> {
    fn default() -> Self {
        Self::new()
    }
}

fn merge_min(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, b) => b,
    }
}

pub(crate) fn prune(files: &[PathBuf]) {
    turbotokens_core::cache_dir::prune_parse_cache(
        "claude",
        "combined",
        &[],
        files.iter().map(|path| file_key(path)),
    );
}

fn file_key(source: &Path) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(source.as_os_str().as_encoded_bytes());
    hasher.finish()
}

fn cache_file_path(root: &Path, kind: &str, source: &Path) -> PathBuf {
    let hash = file_key(source);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(kind.len() + 22);
    name.push_str(kind);
    name.push('-');
    for shift in (0..16).rev() {
        name.push(HEX[((hash >> (shift * 4)) & 0xf) as usize] as char);
    }
    name.push_str(".bin");
    root.join("parse-v1").join("claude").join(name)
}

/// Scan `path` into raw records, using the on-disk cache when possible.
///
/// Returns the minimum timestamp across all parsed lines and the raw records
/// in file order. `scan` turns bytes into records, `write_entry`/`read_entry`
/// encode and decode a single record for the cache file.
pub(crate) fn cached_scan<R>(
    path: &Path,
    kind: &str,
    scan: impl Fn(&[u8]) -> ScanResult<R>,
    write_entry: impl Fn(&mut Writer, &R),
    read_entry: impl Fn(&mut Reader<'_>) -> Option<R>,
) -> Option<(Option<i64>, Vec<R>)> {
    let CacheRoot::Dir(root) = cache_root_from_env() else {
        return scan_uncached(path, &scan, false);
    };
    let cache_path = cache_file_path(&root, kind, path);
    try_cached_scan(path, &cache_path, &scan, &write_entry, &read_entry)
}

pub(super) fn scan_uncached<R>(
    path: &Path,
    scan: &impl Fn(&[u8]) -> ScanResult<R>,
    retry: bool,
) -> Option<(Option<i64>, Vec<R>)> {
    let mut reader = BufReader::with_capacity(128 * 1024, fs::File::open(path).ok()?);
    let mut entries = Vec::new();
    let before = if retry {
        None
    } else {
        Some(Stamp::from_metadata(&reader.get_ref().metadata().ok()?).ok()?)
    };
    let (read, min) = scan_chunks(&mut reader, scan, &mut entries, None, None).ok()?;
    // On the final attempt keep the rows actually read, even if another
    // append is already in progress. No cache may use this snapshot.
    if let Some(before) = before
        && (read < before.len || Stamp::from_metadata(&fs::metadata(path).ok()?).ok()? != before)
    {
        return None;
    }
    Some((min, entries))
}

// Keep complete lines together for the SIMD scanner. Only an individual
// overlong line can grow the scratch buffer beyond the reader capacity.
// An I/O error discards the entire file and vetoes report publication.
fn scan_chunks<R>(
    reader: &mut impl BufRead,
    scan: &impl Fn(&[u8]) -> ScanResult<R>,
    entries: &mut Vec<R>,
    mut min: Option<i64>,
    mut checkpoint: Option<(&mut DefaultHasher, &mut Prefix)>,
) -> io::Result<(u64, Option<i64>)> {
    let mut read = 0;
    let mut block = Vec::new();
    loop {
        block.clear();
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        // Finish the last line in this block even if it spans several reads.
        let n = bytes.len();
        block.extend_from_slice(bytes);
        reader.consume(n);
        if block.last() != Some(&b'\n') {
            reader.read_until(b'\n', &mut block)?;
        }
        read += block.len() as u64;
        let result = scan(&block);
        min = merge_min(min, result.min_timestamp_ms);
        entries.extend(result.entries);
        if let Some((hash, prefix)) = &mut checkpoint {
            hash.write(&block[..result.consumed as usize]);
            prefix.len += result.consumed as usize;
            prefix.count = entries.len();
            prefix.min_timestamp_ms = min;
            prefix.hash = hash.finish();
            // The exact-hit stamp includes the fragment too. Never use
            // that fragment to resume parsing a growing log.
            hash.write(&block[result.consumed as usize..]);
        }
        entries.extend(result.tail_entries);
        min = merge_min(min, result.tail_min_timestamp_ms);
    }
    Ok((read, min))
}

fn try_cached_scan<R>(
    path: &Path,
    cache_path: &Path,
    scan: &impl Fn(&[u8]) -> ScanResult<R>,
    write_entry: &impl Fn(&mut Writer, &R),
    read_entry: &impl Fn(&mut Reader<'_>) -> Option<R>,
) -> Option<(Option<i64>, Vec<R>)> {
    let stamp_now = || {
        fs::metadata(path)
            .ok()
            .and_then(|m| metadata_stamp(path, &m))
    };
    let metadata = fs::metadata(path).ok()?;
    let size = metadata.len();
    let Some(stamp) = metadata_stamp(path, &metadata) else {
        return scan_uncached(path, scan, false);
    };

    let cached = match read_cache_file(cache_path, read_entry) {
        Some(hit)
            if size == hit.parsed_len
                && verified_stamp(path, stamp) == Some(hit.stamp)
                && stamp_now() == Some(stamp) =>
        {
            return Some((hit.min_timestamp_ms, hit.entries));
        }
        other => other,
    };
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let mut hash = DefaultHasher::new();
    let mut prefix = Prefix {
        len: 0,
        count: 0,
        min_timestamp_ms: None,
        hash: hash.finish(),
    };
    let mut entries = Vec::new();
    if let Some(mut old) = cached
        && size > old.parsed_len
        && let Some(saved) = old.prefix
        && let Some(verified) = resume_prefix(&mut reader, saved.len as u64, saved.hash).ok()?
    {
        hash = verified;
        old.entries.truncate(saved.count);
        entries = old.entries;
        prefix = saved;
    }
    let start = prefix.len;
    let (read, min) = scan_chunks(
        &mut reader,
        scan,
        &mut entries,
        prefix.min_timestamp_ms,
        Some((&mut hash, &mut prefix)),
    )
    .ok()?;
    if start as u64 + read != size
        || reader
            .get_ref()
            .metadata()
            .ok()
            .and_then(|m| metadata_stamp(path, &m))
            != Some(stamp)
        || stamp_now() != Some(stamp)
    {
        // A move may have changed other paths in the listing too. Let the
        // caller rediscover the whole source before retrying.
        return None;
    }

    write_cache_file(
        cache_path,
        &encode_cache(
            size,
            scanned_stamp(stamp, hash.finish()),
            min,
            &entries,
            Some(prefix),
            write_entry,
        ),
    );
    Some((min, entries))
}

struct Prefix {
    len: usize,
    count: usize,
    min_timestamp_ms: Option<i64>,
    hash: u64,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

struct CachedFile<R> {
    prefix: Option<Prefix>,
    parsed_len: u64,
    stamp: u64,
    min_timestamp_ms: Option<i64>,
    entries: Vec<R>,
}

fn encode_cache<R>(
    parsed_len: u64,
    stamp: u64,
    min_timestamp_ms: Option<i64>,
    entries: &[R],
    prefix: Option<Prefix>,
    write_entry: &impl Fn(&mut Writer, &R),
) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.push_bytes(MAGIC);
    writer.push_u32(if prefix.is_some() { VERSION } else { 5 });
    writer.push_u64(parsed_len);
    writer.push_u64(stamp);
    writer.push_i64(min_timestamp_ms.unwrap_or(i64::MIN));
    writer.push_u32(entries.len() as u32);
    for entry in entries {
        write_entry(&mut writer, entry);
    }
    if let Some(prefix) = prefix {
        writer.push_u64(prefix.len as u64);
        writer.push_u32(prefix.count as u32);
        writer.push_i64(prefix.min_timestamp_ms.unwrap_or(i64::MIN));
        writer.push_u64(prefix.hash);
    }
    let mut bytes = writer.into_vec();
    let checksum = fnv1a(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

fn decode_cache<R>(
    bytes: &[u8],
    read_entry: &impl Fn(&mut Reader<'_>) -> Option<R>,
) -> Option<CachedFile<R>> {
    let (payload, checksum) = bytes.split_at(bytes.len().checked_sub(8)?);
    let expected = u64::from_le_bytes(checksum.try_into().ok()?);
    if fnv1a(payload) != expected {
        return None;
    }
    let mut reader = Reader::new(payload);
    if reader.read_bytes(4)? != MAGIC {
        return None;
    }
    let version = reader.read_u32()?;
    if !matches!(version, 5 | VERSION) {
        return None;
    }
    let parsed_len = reader.read_u64()?;
    let stamp = reader.read_u64()?;
    let min_timestamp_ms = match reader.read_i64()? {
        i64::MIN => None,
        value => Some(value),
    };
    let entry_count = reader.read_u32()? as usize;
    let mut entries = Vec::with_capacity(entry_count.min(1 << 20));
    for _ in 0..entry_count {
        entries.push(read_entry(&mut reader)?);
    }
    let prefix = if version == VERSION {
        let len = usize::try_from(reader.read_u64()?).ok()?;
        let count = reader.read_u32()? as usize;
        if len as u64 > parsed_len || count > entries.len() {
            return None;
        }
        let min = reader.read_i64()?;
        Some(Prefix {
            len,
            count,
            min_timestamp_ms: (min != i64::MIN).then_some(min),
            hash: reader.read_u64()?,
        })
    } else {
        None
    };
    reader.finish()?;
    Some(CachedFile {
        prefix,
        parsed_len,
        stamp,
        min_timestamp_ms,
        entries,
    })
}

fn read_cache_file<R>(
    path: &Path,
    read_entry: &impl Fn(&mut Reader<'_>) -> Option<R>,
) -> Option<CachedFile<R>> {
    let bytes = fs::read(path).ok()?;
    decode_cache(&bytes, read_entry)
}

/// Bounded blob store for derived report data (final summary rows).
/// The caller folds every input that affects the report — dataset fingerprint,
/// args, binary build — into `key`. Each kind keeps at most 256 slots; collisions
/// replace older blobs. The checksum covers the full key as well as the payload,
/// and reads require an exact key match so collisions only cause cache misses.
pub(crate) fn read_report_blob(kind: &str, key: u64) -> Option<Vec<u8>> {
    let CacheRoot::Dir(root) = cache_root_from_env() else {
        return None;
    };
    let bytes = fs::read(report_blob_path(&root, kind, key)).ok()?;
    decode_report_blob(&bytes, key).map(<[u8]>::to_vec)
}

fn decode_report_blob(bytes: &[u8], key: u64) -> Option<&[u8]> {
    let (payload, checksum) = bytes.split_at(bytes.len().checked_sub(8)?);
    let expected = u64::from_le_bytes(checksum.try_into().ok()?);
    if fnv1a(payload) != expected {
        return None;
    }
    let mut reader = Reader::new(payload);
    if reader.read_bytes(4)? != REPORT_MAGIC
        || reader.read_u32()? != REPORT_VERSION
        || reader.read_u64()? != key
    {
        return None;
    }
    Some(reader.remaining())
}

pub(crate) fn write_report_blob(kind: &str, key: u64, payload: &[u8]) {
    let CacheRoot::Dir(root) = cache_root_from_env() else {
        return;
    };
    write_cache_file(
        &report_blob_path(&root, kind, key),
        &encode_report_blob(key, payload),
    );
}

fn encode_report_blob(key: u64, payload: &[u8]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.push_bytes(REPORT_MAGIC);
    writer.push_u32(REPORT_VERSION);
    writer.push_u64(key);
    writer.push_bytes(payload);
    let mut bytes = writer.into_vec();
    bytes.extend_from_slice(&fnv1a(&bytes).to_le_bytes());
    bytes
}

fn report_blob_path(root: &Path, kind: &str, key: u64) -> PathBuf {
    root.join("report-v2")
        .join(format!("{kind}-{:02x}.bin", key % REPORT_SLOT_COUNT))
}

pub(crate) use turbotokens_core::cache_dir::codec::{Reader, Writer};

pub(crate) fn write_token_usage(writer: &mut Writer, usage: TokenUsageRaw) {
    writer.push_u64(usage.input_tokens);
    writer.push_u64(usage.output_tokens);
    writer.push_u64(usage.cache_creation_input_tokens);
    writer.push_u64(usage.cache_read_input_tokens);
    writer.push_u8(match usage.speed {
        None => 0,
        Some(Speed::Standard) => 1,
        Some(Speed::Fast) => 2,
    });
    match &usage.cache_creation {
        Some(cache_creation) => {
            writer.push_u8(1);
            writer.push_u64(cache_creation.ephemeral_5m_input_tokens);
            writer.push_u64(cache_creation.ephemeral_1h_input_tokens);
        }
        None => writer.push_u8(0),
    }
}

pub(crate) fn read_token_usage(reader: &mut Reader<'_>) -> Option<TokenUsageRaw> {
    let input_tokens = reader.read_u64()?;
    let output_tokens = reader.read_u64()?;
    let cache_creation_input_tokens = reader.read_u64()?;
    let cache_read_input_tokens = reader.read_u64()?;
    let speed = match reader.read_u8()? {
        0 => None,
        1 => Some(Speed::Standard),
        2 => Some(Speed::Fast),
        _ => return None,
    };
    let cache_creation = match reader.read_u8()? {
        0 => None,
        1 => Some(CacheCreationRaw {
            ephemeral_5m_input_tokens: reader.read_u64()?,
            ephemeral_1h_input_tokens: reader.read_u64()?,
        }),
        _ => return None,
    };
    Some(TokenUsageRaw {
        input_tokens,
        output_tokens,
        cache_creation_input_tokens,
        cache_read_input_tokens,
        speed,
        cache_creation,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use turbotokens_test_support::fs_fixture;

    use super::{
        Reader, ScanResult, Writer, cache_file_path, decode_cache, encode_cache, read_token_usage,
        write_token_usage,
    };
    use crate::TokenUsageRaw;

    fn cached_scan_with_cache_path(
        path: &std::path::Path,
        cache: &std::path::Path,
        scan: &impl Fn(&[u8]) -> ScanResult<String>,
        write: &impl Fn(&mut Writer, &String),
        read: &impl Fn(&mut Reader<'_>) -> Option<String>,
    ) -> (Option<i64>, Vec<String>) {
        super::try_cached_scan(path, cache, scan, write, read).unwrap()
    }

    #[test]
    fn split_lines_and_read_errors_are_not_empty_successes() {
        use std::io::{BufReader, Cursor, Error, Read};
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::other("transient read failure"))
            }
        }
        let bytes = b"one\ntwo\nthree";
        let mut entries = vec![];
        let mut reader = BufReader::with_capacity(3, Cursor::new(bytes));
        super::scan_chunks(&mut reader, &line_scan, &mut entries, None, None).unwrap();
        assert_eq!(entries, ["one", "two", "three"]);
        let mut broken = BufReader::new(Cursor::new(bytes).chain(Broken));
        assert!(super::scan_chunks(&mut broken, &line_scan, &mut vec![], None, None).is_err());
    }

    fn line_scan(bytes: &[u8]) -> ScanResult<String> {
        let mut result = ScanResult::new();
        let mut offset = 0;
        while let Some(newline) = memchr::memchr(b'\n', &bytes[offset..]) {
            result
                .entries
                .push(String::from_utf8_lossy(&bytes[offset..offset + newline]).into_owned());
            offset += newline + 1;
        }
        if offset < bytes.len() {
            result
                .tail_entries
                .push(String::from_utf8_lossy(&bytes[offset..]).into_owned());
        }
        result.consumed = offset as u64;
        result
    }

    #[allow(clippy::ptr_arg)] // matches the generic writer signature over R = String
    fn write_line_entry(writer: &mut Writer, entry: &String) {
        writer.push_str(entry);
    }

    fn read_line_entry(reader: &mut Reader<'_>) -> Option<String> {
        reader.read_str()
    }

    #[test]
    fn scanned_bytes_survive_truncating_the_source_file() {
        let contents = "record\n".repeat(16_384);
        let fixture = fs_fixture!({ "log.jsonl": contents.clone() });
        let path = fixture.path("log.jsonl");
        let mut reader =
            std::io::BufReader::with_capacity(128 * 1024, fs::File::open(&path).unwrap());
        let mut entries = Vec::new();
        super::scan_chunks(
            &mut reader,
            &|bytes| {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(0)
                    .unwrap();
                assert_eq!(bytes, contents.as_bytes());
                line_scan(bytes)
            },
            &mut entries,
            None,
            None,
        )
        .unwrap();
        assert_eq!(entries.len(), 16_384);
        assert_eq!(fs::metadata(path).unwrap().len(), 0);
    }

    #[test]
    fn shrinking_a_log_restarts_discovery_and_keeps_the_complete_prefix() {
        let f = fs_fixture!({"logs/one.jsonl": format!("first\n{}", "ignore\n".repeat(40_000))});
        for cached in [false, true] {
            let path = f.path("logs/one.jsonl");
            fs::write(&path, format!("first\n{}", "ignore\n".repeat(40_000))).unwrap();
            let mut attempts = 0;
            let rows = turbotokens_adapter_common::scan::report(|listing| {
                attempts += 1;
                let mut files = Vec::new();
                listing.collect(&f.path("logs"), &mut files);
                let scan = |bytes: &[u8]| {
                    if attempts == 1 {
                        fs::OpenOptions::new()
                            .write(true)
                            .open(&path)
                            .unwrap()
                            .set_len(6)
                            .unwrap();
                    }
                    line_scan(bytes)
                };
                let read = if cached && !listing.retry {
                    super::try_cached_scan(
                        &files[0],
                        &f.path("cache/result"),
                        &scan,
                        &write_line_entry,
                        &read_line_entry,
                    )
                } else {
                    super::scan_uncached(&files[0], &scan, listing.retry)
                };
                let complete = read.is_some();
                Ok((read, complete))
            })
            .unwrap();
            assert_eq!(attempts, 2);
            assert_eq!(rows.unwrap().1, ["first"]);
        }
    }

    #[test]
    fn roundtrips_cache_payload() {
        let entries = vec!["alpha".to_string(), "bêtà-日本語".to_string()];
        let bytes = encode_cache(42, 123_456_789, Some(99), &entries, None, &write_line_entry);

        let decoded = decode_cache(&bytes, &read_line_entry).expect("payload decodes");

        assert_eq!(decoded.parsed_len, 42);
        assert_eq!(decoded.stamp, 123_456_789);
        assert_eq!(decoded.min_timestamp_ms, Some(99));
        assert_eq!(decoded.entries, entries);
    }

    #[test]
    fn rejects_tampered_cache_payload() {
        let entries = vec!["alpha".to_string()];
        let mut bytes = encode_cache(42, 1, None, &entries, None, &write_line_entry);
        let payload_len = bytes.len() - 8;
        bytes[payload_len - 1] ^= 0xff;

        assert!(decode_cache(&bytes, &read_line_entry).is_none());
        assert!(decode_cache(&bytes[..4], &read_line_entry).is_none());
    }

    #[test]
    fn report_slots_replace_collisions_without_returning_another_key() {
        let fixture = fs_fixture!({ "cache/.keep": "" });
        let root = fixture.path("cache");
        let first_key = 17;
        let second_key = first_key + super::REPORT_SLOT_COUNT;
        let path = super::report_blob_path(&root, "claude-daily", first_key);
        assert_eq!(
            path,
            super::report_blob_path(&root, "claude-daily", second_key)
        );
        assert_ne!(
            path,
            super::report_blob_path(&root, "another-kind", first_key)
        );

        super::write_cache_file(&path, &super::encode_report_blob(first_key, b"first"));
        let first = fs::read(&path).unwrap();
        assert_eq!(
            super::decode_report_blob(&first, first_key),
            Some(&b"first"[..])
        );
        assert!(super::decode_report_blob(&first, second_key).is_none());

        super::write_cache_file(&path, &super::encode_report_blob(second_key, b"second"));
        let second = fs::read(&path).unwrap();
        assert!(super::decode_report_blob(&second, first_key).is_none());
        assert_eq!(
            super::decode_report_blob(&second, second_key),
            Some(&b"second"[..])
        );
    }

    #[test]
    fn report_blobs_reject_corrupt_keys_headers_and_payloads() {
        let key = 17;
        let encoded = super::encode_report_blob(key, b"report rows");
        for len in 0..encoded.len() {
            assert!(super::decode_report_blob(&encoded[..len], key).is_none());
        }
        // Cover magic, version, full key, payload and checksum damage.
        for offset in [0, 4, 8, 16, encoded.len() - 1] {
            let mut corrupt = encoded.clone();
            corrupt[offset] ^= 1;
            assert!(super::decode_report_blob(&corrupt, key).is_none());
        }
        // Even internally checksummed blobs cannot bypass header/key checks.
        for offset in [0, 4, 8] {
            let mut corrupt = encoded.clone();
            corrupt[offset] ^= 1;
            let checksum_offset = corrupt.len() - 8;
            let checksum = super::fnv1a(&corrupt[..checksum_offset]);
            corrupt[checksum_offset..].copy_from_slice(&checksum.to_le_bytes());
            assert!(super::decode_report_blob(&corrupt, key).is_none());
        }
        // The old payload-only format is not accepted in the new directory.
        let mut legacy = b"report rows".to_vec();
        legacy.extend_from_slice(&super::fnv1a(&legacy).to_le_bytes());
        assert!(super::decode_report_blob(&legacy, key).is_none());
    }

    #[test]
    fn report_cache_file_count_is_bounded_across_many_keys() {
        let fixture = fs_fixture!({ "cache/report-v1/legacy.bin": "leave untouched" });
        let root = fixture.path("cache");
        let kinds = ["claude-daily", "another-kind"];
        let key_count = super::REPORT_SLOT_COUNT * 4;
        for kind in kinds {
            for key in 0..key_count {
                let path = super::report_blob_path(&root, kind, key);
                super::write_cache_file(&path, &super::encode_report_blob(key, &key.to_le_bytes()));
                let bytes = fs::read(path).unwrap();
                assert_eq!(
                    super::decode_report_blob(&bytes, key),
                    Some(&key.to_le_bytes()[..])
                );
            }
        }
        let files = fs::read_dir(root.join("report-v2"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), kinds.len() * super::REPORT_SLOT_COUNT as usize);
        assert!(
            files
                .iter()
                .all(|file| file.path().extension().unwrap() == "bin")
        );
        for kind in kinds {
            for key in key_count - super::REPORT_SLOT_COUNT..key_count {
                let bytes = fs::read(super::report_blob_path(&root, kind, key)).unwrap();
                assert_eq!(
                    super::decode_report_blob(&bytes, key),
                    Some(&key.to_le_bytes()[..])
                );
                assert!(
                    super::decode_report_blob(&bytes, key - super::REPORT_SLOT_COUNT).is_none()
                );
            }
        }
        assert_eq!(
            fs::read(root.join("report-v1/legacy.bin")).unwrap(),
            b"leave untouched"
        );
    }

    #[test]
    fn rescans_cache_created_before_whitespace_acceptance() {
        let fixture = fs_fixture!({
            "cache/.keep": "",
            "data/log.jsonl": "one\n",
        });
        let path = fixture.path("data/log.jsonl");
        let cache_path = cache_file_path(&fixture.path("cache"), "test", &path);
        let metadata = fs::metadata(&path).unwrap();
        // Version 1 could cache no entries for a valid whitespace-formatted
        // record. Matching size/mtime must not preserve that missing usage.
        let mut old = encode_cache(
            metadata.len(),
            super::metadata_stamp(&path, &metadata).unwrap(),
            None,
            &[],
            None,
            &write_line_entry,
        );
        old[4..8].copy_from_slice(&1_u32.to_le_bytes());
        let checksum_offset = old.len() - 8;
        let checksum = super::fnv1a(&old[..checksum_offset]);
        old[checksum_offset..].copy_from_slice(&checksum.to_le_bytes());
        super::write_cache_file(&cache_path, &old);

        let result = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &line_scan,
            &write_line_entry,
            &read_line_entry,
        );

        assert_eq!(result.1, ["one"]);
    }

    #[test]
    fn replacing_a_file_with_matching_size_and_mtime_invalidates_parse_cache() {
        let fixture = fs_fixture!({ "cache/.keep": "", "log.jsonl": "old\n" });
        let path = fixture.path("log.jsonl");
        let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let set_time = |path: &std::path::Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(fixed_time))
                .unwrap();
        };
        set_time(&path);
        let cache_path = cache_file_path(&fixture.path("cache"), "test", &path);
        let scan = || {
            cached_scan_with_cache_path(
                &path,
                &cache_path,
                &line_scan,
                &write_line_entry,
                &read_line_entry,
            )
            .1
        };
        assert_eq!(scan(), ["old"]);
        let before = fs::metadata(&path).unwrap();
        let replacement = fixture.path("replacement.tmp");
        fs::write(&replacement, "new\n").unwrap();
        set_time(&replacement);
        fs::rename(&replacement, &path).unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_eq!(scan(), ["new"]);
    }

    #[test]
    fn roundtrips_token_usage_with_all_options() {
        let usages = [
            TokenUsageRaw {
                input_tokens: 1,
                output_tokens: 2,
                cache_creation_input_tokens: 3,
                cache_read_input_tokens: 4,
                speed: None,
                cache_creation: None,
            },
            TokenUsageRaw {
                input_tokens: u64::MAX,
                output_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                speed: Some(crate::Speed::Fast),
                cache_creation: Some(crate::CacheCreationRaw {
                    ephemeral_5m_input_tokens: 10,
                    ephemeral_1h_input_tokens: 20,
                }),
            },
        ];
        for usage in usages {
            let mut writer = Writer::new();
            write_token_usage(&mut writer, usage);
            let bytes = writer.into_vec();
            let mut reader = Reader::new(&bytes);

            let decoded = read_token_usage(&mut reader).expect("usage decodes");

            assert_eq!(decoded.input_tokens, usage.input_tokens);
            assert_eq!(decoded.output_tokens, usage.output_tokens);
            assert_eq!(
                decoded.cache_creation_input_tokens,
                usage.cache_creation_input_tokens
            );
            assert_eq!(
                decoded.cache_read_input_tokens,
                usage.cache_read_input_tokens
            );
            assert_eq!(
                decoded.cache_creation_token_count(),
                usage.cache_creation_token_count()
            );
            assert!(matches!(
                (decoded.speed, usage.speed),
                (None, None)
                    | (Some(crate::Speed::Standard), Some(crate::Speed::Standard))
                    | (Some(crate::Speed::Fast), Some(crate::Speed::Fast))
            ));
        }
    }

    #[test]
    fn reuses_v5_on_exact_hits_but_rescans_growth_without_a_prefix_hash() {
        let fixture = fs_fixture!({"log.jsonl": "first\n"});
        let path = fixture.path("log.jsonl");
        let cache = fixture.path("cache/result");
        let meta = fs::metadata(&path).unwrap();
        let stamp =
            super::verified_stamp(&path, super::metadata_stamp(&path, &meta).unwrap()).unwrap();
        let old = encode_cache(
            meta.len(),
            stamp,
            None,
            &["first".into()],
            None,
            &write_line_entry,
        );
        super::write_cache_file(&cache, &old);
        let hit = cached_scan_with_cache_path(
            &path,
            &cache,
            &|_| panic!("v5 hit"),
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(hit.1, ["first"]);
        fs::write(&path, "other\nnext\n").unwrap();
        let changed = cached_scan_with_cache_path(
            &path,
            &cache,
            &line_scan,
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(changed.1, ["other", "next"]);
    }

    #[test]
    fn rescans_appended_lines_without_duplicating_tail() {
        let fixture = fs_fixture!({
            "cache/.keep": "",
            "data/log.jsonl": "one\ntwo\n",
        });
        let path = fixture.path("data/log.jsonl");
        let cache_path = cache_file_path(&fixture.path("cache"), "test", &path);

        let first = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &line_scan,
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(first.1, ["one", "two"]);

        // Second run is a pure cache hit.
        let second = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &|_| panic!("an unchanged source should be served from cache"),
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(second.1, ["one", "two"]);

        use std::io::Write as _;
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "three").unwrap();
        write!(file, "four").unwrap();
        drop(file);

        // Only complete lines are reusable on growth.
        let third = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &|bytes| {
                assert_eq!(bytes, b"three\nfour");
                line_scan(bytes)
            },
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(third.1, ["one", "two", "three", "four"]);

        let unchanged = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &|_| panic!("unchanged fragment"),
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(unchanged, third);

        // Completing the tail line adds exactly it to the cached entries.
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file).unwrap();
        drop(file);
        let fourth = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &|bytes| {
                assert_eq!(bytes, b"four\n");
                line_scan(bytes)
            },
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(fourth.1, ["one", "two", "three", "four"]);

        // A from-scratch scan of the whole file agrees.
        let content = fs::read(&path).unwrap();
        let mut scanned = line_scan(&content);
        scanned.entries.extend(scanned.tail_entries);
        let fresh = (None, scanned.entries);
        assert_eq!(fourth, fresh);
    }

    #[test]
    fn rescans_when_file_shrinks_or_cache_is_corrupt() {
        let fixture = fs_fixture!({
            "cache/.keep": "",
            "data/log.jsonl": "one\ntwo\n",
        });
        let path = fixture.path("data/log.jsonl");
        let cache_path = cache_file_path(&fixture.path("cache"), "test", &path);

        let first = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &line_scan,
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(first.1, ["one", "two"]);

        fs::write(&path, "solo\n").unwrap();
        let shrunk = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &line_scan,
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(shrunk.1, ["solo"]);

        fs::write(&cache_path, b"garbage").unwrap();
        let corrupt = cached_scan_with_cache_path(
            &path,
            &cache_path,
            &line_scan,
            &write_line_entry,
            &read_line_entry,
        );
        assert_eq!(corrupt.1, ["solo"]);
    }

    #[test]
    fn rescans_when_file_grows_after_rewrite_or_replacement() {
        for replace in [false, true] {
            let fixture = fs_fixture!({
                "cache/.keep": "",
                "data/log.jsonl": "old\n",
            });
            let path = fixture.path("data/log.jsonl");
            let cache_path = cache_file_path(&fixture.path("cache"), "test", &path);
            let first = cached_scan_with_cache_path(
                &path,
                &cache_path,
                &line_scan,
                &write_line_entry,
                &read_line_entry,
            );
            assert_eq!(first.1, ["old"]);

            if replace {
                let replacement = fixture.path("data/replacement.jsonl");
                fs::write(&replacement, "new first\nnew second\n").unwrap();
                fs::rename(replacement, &path).unwrap();
            } else {
                fs::write(&path, "new first\nnew second\n").unwrap();
            }
            let updated = cached_scan_with_cache_path(
                &path,
                &cache_path,
                &line_scan,
                &write_line_entry,
                &read_line_entry,
            );

            assert_eq!(updated.1, ["new first", "new second"], "replace={replace}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_write_does_not_follow_existing_temporary_symlink() {
        let fixture = fs_fixture!({
            "cache/.keep": "",
            "other-file": "keep this content",
        });
        let path = fixture.path("cache/report.bin");
        let temporary = fixture.path(format!("cache/.report.bin.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(fixture.path("other-file"), &temporary).unwrap();

        super::write_cache_file(&path, b"cached report");

        assert_eq!(
            fs::read(fixture.path("other-file")).unwrap(),
            b"keep this content"
        );
        assert!(
            fs::symlink_metadata(&temporary)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cache_write_creates_private_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = fs_fixture!({ "cache/.keep": "" });
        let path = fixture.path("cache/report.bin");

        super::write_cache_file(&path, b"cached report");

        assert_eq!(fs::read(&path).unwrap(), b"cached report");
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
