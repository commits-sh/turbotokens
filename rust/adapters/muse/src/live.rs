//! Keep parsed usage records only. In particular, avoid rereading a long
//! session's tool results whenever the agent appends a new line.
use super::{
    loader::combine,
    parser::{MuseSessionFile, append_content, file_modified_timestamp},
    paths::discover_session_files,
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    fs::File,
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::PathBuf,
};
use turbotokens_adapter_common::live::snapshot::{self, Clock, Reader, Sample, SourceFile, Stamp};
use turbotokens_core::{
    PricingMap, Result,
    cli::{LiveArgs, SharedArgs},
};

#[derive(Default)]
struct Sessions {
    cache: HashMap<PathBuf, Cursor>,
}

struct Cursor {
    stamp: Stamp,
    /// Only advance through newline-terminated records.
    offset: u64,
    boundary: u64,
    parsed: MuseSessionFile,
}

// Detect a truncate followed by a larger write between two reads. Keep only
// a checksum of the old boundary, never a copy of the end of a conversation.
fn boundary(file: &mut File, offset: u64) -> std::io::Result<u64> {
    let mut bytes = [0; 512];
    let n = offset.min(bytes.len() as u64) as usize;
    file.seek(SeekFrom::Start(offset - n as u64))?;
    file.read_exact(&mut bytes[..n])?;
    let mut hasher = DefaultHasher::new();
    bytes[..n].hash(&mut hasher);
    Ok(hasher.finish())
}

fn read(file: &SourceFile, previous: Option<Cursor>) -> Result<Cursor> {
    if let Some(cursor) = &previous
        && file.stamp == cursor.stamp
    {
        return Ok(previous.unwrap());
    }
    let mut raw = File::open(&file.path)?;
    let (mut offset, mut parsed) = match previous {
        Some(old)
            if file.stamp.same_file(&old.stamp)
                && file.stamp.len > old.stamp.len
                && boundary(&mut raw, old.offset)? == old.boundary =>
        {
            (old.offset, old.parsed)
        }
        _ => (0, MuseSessionFile::default()),
    };
    raw.seek(SeekFrom::Start(offset))?;
    let mut input = BufReader::with_capacity(128 * 1024, (&mut raw).take(file.stamp.len - offset));
    let mut buf = Vec::with_capacity(128 * 1024);
    loop {
        buf.clear();
        while buf.len() < 128 * 1024 && input.read_until(b'\n', &mut buf)? != 0 {}
        if buf.last() != Some(&b'\n') {
            let end = buf.iter().rposition(|&v| v == b'\n').map_or(0, |i| i + 1);
            buf.truncate(end);
        }
        if buf.is_empty() {
            break;
        }
        append_content(&buf, &file.path, &mut parsed);
        offset += buf.len() as u64;
    }
    let modified = file_modified_timestamp(&file.path);
    for record in parsed.entries.iter_mut().filter(|r| !r.timed) {
        record.timestamp = modified;
    }
    Ok(Cursor {
        stamp: file.stamp.clone(),
        offset,
        boundary: boundary(&mut raw, offset)?,
        parsed,
    })
}

impl Reader for Sessions {
    const AGENT: &'static str = "muse";
    const LABEL: &'static str = "Muse · local sessions";
    const PRICING: bool = true;
    fn files(&mut self) -> Result<Vec<SourceFile>> {
        discover_session_files()
            .into_iter()
            .map(SourceFile::file)
            .collect()
    }
    fn rows(
        &mut self,
        files: &[SourceFile],
        shared: &SharedArgs,
        pricing: &PricingMap,
    ) -> Result<Vec<Sample>> {
        let mut cache = HashMap::with_capacity(files.len());
        let mut parsed = Vec::with_capacity(files.len());
        for file in files {
            let cursor = read(file, self.cache.remove(&file.path))?;
            parsed.push(cursor.parsed.clone());
            cache.insert(file.path.clone(), cursor);
        }
        self.cache = cache;
        Ok(combine(
            parsed,
            shared,
            pricing,
            |mut entry, timed, owner| {
                // Attribute the fallback to its child before that child's own log
                // exists so its eventual arrival can replace the provisional row.
                if let Some(id) = owner {
                    entry.session_id = id.into();
                }
                Sample {
                    entry,
                    clock: if timed { Clock::Turn } else { Clock::FileDay },
                }
            },
        ))
    }
}

pub fn run_live(args: &LiveArgs) -> Result<()> {
    snapshot::run(args, Sessions::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{OpenOptions, write},
        io::Write,
    };
    use turbotokens_test_support::{
        Fixture,
        muse::{self, Usage},
    };

    #[test]
    fn handles_split_lines_and_replacement_without_replaying_old_rows() {
        let tmp = Fixture::new();
        let row = |id| {
            muse::model_completed(
                id,
                "s",
                1800000000000000,
                "lab",
                Usage {
                    input: 100,
                    output: 30,
                    cache_read: 10,
                    cache_write: 20,
                    reasoning: 4,
                },
            )
        };
        let a = row("a");
        let b = row("b");
        let p = tmp.write_file("sessions/s/session.jsonl", format!("{a}\n{}", &b[..58]));
        let f = || SourceFile::file(p.clone()).unwrap();
        let first = read(&f(), None).unwrap();
        assert_eq!(first.parsed.entries.len(), 1);
        let mut tail = OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(tail, "{}", &b[58..]).unwrap();
        let second = read(&f(), Some(first)).unwrap();
        assert_eq!(second.parsed.entries.len(), 2);
        write(&p, format!("{}\n{}\n{}\n", row("c"), row("d"), row("e"))).unwrap();
        let changed = read(&f(), Some(second)).unwrap();
        assert_eq!(changed.parsed.entries.len(), 3);
        assert_eq!(changed.parsed.entries[0].record_id, "c");
    }
}
