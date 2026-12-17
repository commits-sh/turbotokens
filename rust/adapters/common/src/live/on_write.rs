//! A write can end the existing foreground wait early. All data still goes
//! through the normal ordered scan, including file rotation and replay.
use std::{thread, time::Duration};

#[derive(Default)]
pub struct WriteWake {
    #[cfg(target_os = "macos")]
    active: Option<mac::Active>,
}

impl WriteWake {
    pub fn new(enabled: bool) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = enabled;
        Self {
            #[cfg(target_os = "macos")]
            active: enabled.then(mac::Active::default),
        }
    }

    #[cfg(target_os = "macos")]
    pub fn consider(
        &mut self,
        path: &std::path::Path,
        modified: Option<std::time::SystemTime>,
        id: (u64, u64),
    ) {
        if let Some(active) = &mut self.active {
            active.consider(path, modified.unwrap_or(std::time::UNIX_EPOCH), id);
        }
    }

    pub fn arm(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(active) = &mut self.active {
            active.arm();
        }
    }

    pub fn wait(&mut self, interval: Duration, scan_cost: Duration) {
        #[cfg(not(target_os = "macos"))]
        let _ = scan_cost;
        #[cfg(target_os = "macos")]
        if let Some(active) = &mut self.active {
            // Coalesce bursts. With a large history, don't turn continuous
            // writes into continuous inventory scans. Never extend --interval.
            let quiet = (scan_cost.saturating_mul(3)).min(interval);
            if quiet < interval && active.armed() {
                thread::sleep(quiet);
                if active.wait(interval - quiet).is_some() {
                    return;
                }
                thread::sleep(interval - quiet);
                return;
            }
        }
        thread::sleep(interval);
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use rustix::{
        event::kqueue::{Event, EventFilter, EventFlags, VnodeEvents, kevent, kqueue},
        fs::OFlags,
    };
    use std::{
        fs::{File, OpenOptions},
        os::{
            fd::{AsRawFd, OwnedFd},
            unix::fs::{MetadataExt, OpenOptionsExt},
        },
        path::{Path, PathBuf},
        ptr,
        time::{Duration, SystemTime},
    };

    const LIMIT: usize = 16;
    type Identity = (u64, u64);

    #[derive(Default)]
    pub(super) struct Active {
        recent: Vec<(SystemTime, PathBuf, Identity)>,
        changed: bool,
        queue: Option<Queue>,
    }

    // Fields drop in declaration order. The queue must close before its files.
    struct Queue {
        fd: OwnedFd,
        files: Vec<File>,
    }

    impl Active {
        // Called on initial reads and observed changes only. Use metadata
        // already in the index. No extra stat pass over unrelated sessions.
        pub(super) fn consider(&mut self, path: &Path, modified: SystemTime, id: Identity) {
            if let Some(item) = self.recent.iter_mut().find(|item| item.1 == path) {
                self.changed |= item.2 != id;
                item.0 = modified;
                item.2 = id;
            } else {
                if self.recent.len() == LIMIT {
                    if modified <= self.recent[0].0 {
                        return;
                    }
                    self.recent.remove(0);
                }
                self.recent.push((modified, path.to_owned(), id));
                self.changed = true;
            }
            self.recent.sort_unstable_by_key(|entry| entry.0);
        }

        pub(super) fn arm(&mut self) {
            if !self.changed {
                return;
            }
            self.changed = false;
            self.queue = None;
            let Ok(fd) = kqueue() else { return };
            let mut queue = Queue {
                fd,
                files: Vec::new(),
            };
            for (_, path, id) in &self.recent {
                // Refuse substituted paths. Notification failure affects
                // latency only. The original discovery pass is always active.
                let Ok(file) = OpenOptions::new()
                    .read(true)
                    .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
                    .open(path)
                else {
                    continue;
                };
                let Ok(meta) = file.metadata() else { continue };
                if !meta.is_file() || (meta.dev(), meta.ino()) != *id {
                    continue;
                }
                queue.files.push(file);
            }
            let Some(first) = queue.files.first() else {
                return;
            };
            // Watching must not consume the descriptors that normal discovery,
            // parallel reindexing, or a new session will need. Probe for real
            // spare slots (including inherited FDs), then immediately free them.
            let spare = std::thread::available_parallelism().map_or(32, |n| (n.get() + 8).max(32));
            let slots: std::io::Result<Vec<_>> = (0..spare).map(|_| first.try_clone()).collect();
            if slots.is_err() {
                return;
            }
            drop(slots);
            let changes: Vec<_> = queue
                .files
                .iter()
                .map(|file| {
                    Event::new(
                        EventFilter::Vnode {
                            vnode: file.as_raw_fd(),
                            flags: VnodeEvents::WRITE
                                | VnodeEvents::EXTEND
                                | VnodeEvents::DELETE
                                | VnodeEvents::RENAME
                                | VnodeEvents::REVOKE,
                        },
                        EventFlags::ADD | EventFlags::CLEAR,
                        ptr::null_mut(),
                    )
                })
                .collect();
            // SAFETY: only queue.files supplies descriptors, held until after
            // the queue is dropped on every path, including failed registration.
            if unsafe {
                kevent(
                    &queue.fd,
                    &changes,
                    &mut [] as &mut [Event],
                    Some(Duration::ZERO),
                )
            }
            .is_ok()
            {
                self.queue = Some(queue);
            }
        }

        pub(super) fn armed(&self) -> bool {
            self.queue.is_some()
        }

        pub(super) fn wait(&mut self, timeout: Duration) -> Option<usize> {
            let queue = self.queue.as_ref()?;
            let mut events =
                [Event::new(EventFilter::Read(-1), EventFlags::empty(), ptr::null_mut()); LIMIT];
            // SAFETY: this wait registers no descriptors. The same Queue
            // still owns every descriptor registered in arm().
            let count = unsafe { kevent(&queue.fd, &[], &mut events[..], Some(timeout)) };
            let Ok(count) = count else {
                self.queue = None;
                return None;
            };
            for event in &events[..count] {
                if event.flags().contains(EventFlags::ERROR) {
                    self.queue = None;
                    return None;
                }
                if let EventFilter::Vnode { flags, .. } = event.filter()
                    && flags
                        .intersects(VnodeEvents::DELETE | VnodeEvents::RENAME | VnodeEvents::REVOKE)
                {
                    self.changed = true;
                }
            }
            Some(count)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;
        use turbotokens_test_support::Fixture;

        fn observe(active: &mut Active, path: &Path) {
            let meta = path.metadata().unwrap();
            active.consider(path, meta.modified().unwrap(), (meta.dev(), meta.ino()));
        }

        #[test]
        fn wakes_for_held_open_writes_and_rearms_a_replacement() {
            let dir = Fixture::new();
            let path = dir.write_file("active.jsonl", "seed");
            let mut active = Active::default();
            observe(&mut active, &path);
            active.arm();
            assert_eq!(active.wait(Duration::ZERO), Some(0));
            let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
            for _ in 0..2 {
                writer.write_all(b"append").unwrap();
                assert_eq!(active.wait(Duration::from_secs(1)), Some(1));
            }
            let next = dir.write_file("next", "new generation");
            std::fs::rename(next, &path).unwrap();
            assert_eq!(active.wait(Duration::from_secs(1)), Some(1));
            observe(&mut active, &path);
            active.arm();
            writer.write_all(b"old").unwrap();
            assert_eq!(active.wait(Duration::ZERO), Some(0));
            std::fs::write(&path, "updated").unwrap();
            assert_eq!(active.wait(Duration::from_secs(1)), Some(1));
        }

        #[test]
        fn constrained_process_leaves_descriptors_for_reading() {
            // Set the soft limit in a child, never in the parallel test host.
            const CHILD: &str = "TURBOTOKENS_FD_TEST_CHILD";
            if std::env::var_os(CHILD).is_none() {
                let output = std::process::Command::new("/bin/sh")
                    .args(["-c", r#"ulimit -Sn 24 && exec "$1" constrained_process_leaves_descriptors_for_reading"#, "test"])
                    .arg(std::env::current_exe().unwrap())
                    .env(CHILD, "1")
                    .output().unwrap();
                assert!(output.status.success(), "{output:?}");
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
                return;
            }
            let dir = Fixture::new();
            let mut active = Active::default();
            for n in 0..LIMIT {
                observe(&mut active, &dir.write_file(format!("log{n}"), "test"));
            }
            active.arm();
            assert!(!active.armed());
            assert!(dir.root().read_dir().is_ok());
        }

        #[test]
        fn rejects_a_substituted_file_and_bounds_descriptors() {
            let dir = Fixture::new();
            let mut active = Active::default();
            let path = dir.write_file("log", "first");
            observe(&mut active, &path);
            std::fs::rename(dir.write_file("other", "second"), &path).unwrap();
            active.arm();
            assert!(!active.armed());
            for n in 0..LIMIT * 3 {
                observe(&mut active, &dir.write_file(format!("log{n}"), "test"));
            }
            active.arm();
            assert_eq!(active.recent.len(), LIMIT);
            assert!(active.queue.unwrap().files.len() <= LIMIT);
        }
    }
}
