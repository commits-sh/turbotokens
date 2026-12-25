//! A file can disappear from one directory and reappear in another.
//! Retry discovery and aggregation together, never just the missing path.
use crate::live::snapshot::Stamp;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use turbotokens_core::Result;

type Directory = (PathBuf, Option<Stamp>);

#[derive(Default)]
pub struct Listing {
    directories: Mutex<Vec<Directory>>,
    pub retry: bool,
}

fn stamp(path: &Path) -> Option<Stamp> {
    Stamp::from_metadata(&fs::metadata(path).ok()?).ok()
}

impl Listing {
    // Remember absent roots too, e.g. the first archive created during a report.
    pub fn watch(&self, dir: &Path) {
        if !self.retry {
            let before = stamp(dir);
            self.directories
                .lock()
                .unwrap()
                .push((dir.to_owned(), before));
        }
    }

    pub fn collect(&self, dir: &Path, files: &mut Vec<PathBuf>) {
        super::collect_tracked(dir, "jsonl", files, Some(self));
    }

    // Readers check the files themselves. Only check directory entries here,
    // without walking again or statting each file on an unchanged tree.
    fn changed(self) -> bool {
        let dirs = self.directories.into_inner().unwrap();
        let changed = |chunk: &[Directory]| chunk.iter().any(|(dir, before)| stamp(dir) != *before);
        if dirs.len() < 128 {
            return changed(&dirs);
        }
        // Keep large directory trees parallel just like the discovery walk.
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        std::thread::scope(|scope| {
            let checks = dirs
                .chunks(dirs.len().div_ceil(workers))
                .map(|chunk| scope.spawn(move || changed(chunk)))
                .collect::<Vec<_>>();
            checks.into_iter().any(|check| check.join().unwrap())
        })
    }
}

/// The boolean returned by the reader says whether all listed files were
/// read consistently. Drop the first aggregation before opening the next.
pub fn report<T>(mut read: impl FnMut(&Listing) -> Result<(T, bool)>) -> Result<T> {
    let listing = Listing::default();
    let (value, complete) = read(&listing)?;
    if complete && !listing.changed() {
        return Ok(value);
    }
    drop(value);
    read(&Listing {
        retry: true,
        ..Listing::default()
    })
    .map(|(value, _)| value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_test_support::Fixture;

    #[test]
    fn relists_only_on_change_and_at_most_once() {
        let f = Fixture::new();
        let dir = f.create_dir_all("sessions/nested");
        for change in [false, true] {
            let mut calls = 0;
            let files = report(|listing| {
                calls += 1;
                let mut files = Vec::new();
                listing.collect(f.root(), &mut files);
                if change {
                    // Replace the directory so coarse mtime resolution cannot
                    // mask the mutation on a fast filesystem.
                    fs::rename(&dir, f.path(format!("old{calls}"))).unwrap();
                    fs::create_dir(&dir).unwrap();
                    fs::write(dir.join(format!("{calls}.jsonl")), "").unwrap();
                }
                Ok((files, true))
            })
            .unwrap();
            assert_eq!(calls, if change { 2 } else { 1 });
            assert_eq!(files.len(), usize::from(change));
        }
    }
}
