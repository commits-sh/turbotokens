use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use turbotokens_adapter_all::cloud::{self, Day, Ledger, Session, Source};

use super::Rows;
use crate::{Result, cli_error};

#[derive(Default)]
pub(super) struct Progress {
    pub event_sequence: Option<u64>,
    pub usage_sequence: Option<u64>,
    pub message_keys: super::claude::MessageKeys,
    pub message_counts: super::claude::MessageCounts,
    pub message_positions: super::claude::MessagePositions,
    pub fragment_positions: BTreeMap<u64, Vec<u64>>,
    pub mixed_positions: super::claude::MixedPositions,
    pub result_sequences: super::claude::ResultSequences,
    pub listed_sequence: Option<u64>,
}

// The list can lead the event endpoint. Preserve its high-water marks
// separately so a failed download never rewrites the reporting snapshot.
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingListings {
    salt: [u8; 16],
    sequences: BTreeMap<String, u64>,
}

pub(super) struct State {
    pending: PendingListings,
    pub ledger: Ledger,
    file: PathBuf,
    _lock: File,
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn lock(file: &Path) -> Result<File> {
    let guard = private_file()
        .create(true)
        .truncate(false)
        .open(file.with_extension("lock"))?;
    guard
        .try_lock()
        .map_err(|_| cli_error("Another cloud scan is in progress."))?;
    // On interruption the last committed snapshot is still intact.
    remove(&file.with_extension("tmp"))?;
    Ok(guard)
}

pub(super) fn forget(file: &Path) -> Result<()> {
    // Missing state is fine. Permission and path errors must reach the CLI.
    if let Some(parent) = file.parent()
        && parent.try_exists()?
    {
        let _guard = lock(file)?;
        remove(&file.with_extension("pending"))?;
        remove(file)?;
    }
    Ok(())
}

// Both files live under the same exclusive lock. A crash leaves either
// the previous complete file or a temporary file cleaned up by lock().
fn replace(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut next = private_file().create_new(true).open(&tmp)?;
    next.write_all(&serde_json::to_vec(data)?)?;
    next.sync_all()?;
    drop(next);
    fs::rename(tmp, path)?;
    Ok(())
}

impl State {
    pub fn open(file: PathBuf) -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(file.parent().unwrap())?;
        let guard = lock(&file)?;
        let pending: Option<PendingListings> = match fs::read(file.with_extension("pending")) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(|_| {
                cli_error(
                    "Invalid cloud listing state. Run turbotokens cloud --forget to remove it.",
                )
            })?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let ledger = if let Some(saved) = cloud::read(&file)? {
            saved
        } else {
            // A first scan can stop before it saves even one session.
            let mut salt = [0; 16];
            if let Some(markers) = &pending {
                salt = markers.salt;
            } else {
                SystemRandom::new()
                    .fill(&mut salt)
                    .map_err(|_| cli_error("Cannot create cloud state salt."))?;
            }
            Ledger {
                salt,
                sessions: Default::default(),
            }
        };
        let pending = pending
            .filter(|p| p.salt == ledger.salt)
            .unwrap_or_else(|| PendingListings {
                salt: ledger.salt,
                sequences: BTreeMap::new(),
            });
        let mut state = Self {
            ledger,
            pending,
            file,
            _lock: guard,
        };
        // A previous process may have exited between committing a session
        // and clearing the completed marker.
        state.clear_completed_listings()?;
        Ok(state)
    }

    pub fn unread_sequence(&self, key: &str) -> Option<u64> {
        self.pending.sequences.get(key).copied()
    }

    pub fn remember_listings<'a>(
        &mut self,
        listings: impl Iterator<Item = (&'a str, u64)>,
    ) -> Result<()> {
        let mut changed = false;
        for (key, sequence) in listings {
            let prior = self
                .ledger
                .sessions
                .get(key)
                .and_then(|s| s.listed_sequence);
            if Some(sequence) > self.unread_sequence(key).max(prior) {
                self.pending.sequences.insert(key.to_owned(), sequence);
                changed = true;
            }
        }
        if changed {
            replace(&self.file.with_extension("pending"), &self.pending)?;
        }
        Ok(())
    }

    pub fn clear_completed_listings(&mut self) -> Result<()> {
        let before = self.pending.sequences.len();
        self.pending.sequences.retain(|key, n| {
            self.ledger
                .sessions
                .get(key)
                .and_then(|s| s.listed_sequence)
                < Some(*n)
        });
        if self.pending.sequences.len() == before {
            return Ok(());
        }
        let path = self.file.with_extension("pending");
        if self.pending.sequences.is_empty() {
            remove(&path)?;
            return Ok(());
        }
        replace(&path, &self.pending)
    }

    fn hash(&self, values: &[&str]) -> digest::Digest {
        let mut ctx = digest::Context::new(&digest::SHA256);
        ctx.update(&self.ledger.salt);
        for value in values {
            ctx.update(&[0]);
            ctx.update(value.as_bytes());
        }
        ctx.finish()
    }

    pub fn message_key(&self, session: &str, id: &str) -> u64 {
        let hash = self.hash(&[session, "claude-message", id]);
        u64::from_be_bytes(hash.as_ref()[..8].try_into().unwrap())
    }

    pub fn has_counts(&self, key: &str) -> bool {
        self.ledger
            .sessions
            .get(key)
            .is_some_and(|s| !s.rows.is_empty())
    }

    pub fn pending(
        &self,
        source: Source,
        account: &str,
        id: &str,
        stamp: Option<&str>,
    ) -> Option<(String, Option<u64>)> {
        let key: String = self
            .hash(&[source.label(), account, id])
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // Revisit snapshots saved before per-call tier counts were recorded,
        // without changing the provider's counting rule.
        let revision = stamp.map(|s| {
            u64::from_be_bytes(
                self.hash(&[&key, "tiers-v1", s]).as_ref()[..8]
                    .try_into()
                    .unwrap(),
            )
        });
        if self.ledger.sessions.get(&key).is_some_and(|old| {
            old.rule > source.rule()
                || (old.rule == source.rule()
                    && revision.is_some()
                    && old.revision == revision
                    && self.unread_sequence(&key).is_none())
        }) {
            return None;
        }
        Some((key, revision))
    }

    pub fn commit(
        &mut self,
        source: Source,
        key: String,
        revision: Option<u64>,
        progress: Progress,
        rows: Rows,
    ) -> Result<()> {
        let rows = rows
            .into_iter()
            .map(|((day, model), usage)| Day { day, model, usage })
            .collect();
        self.ledger.sessions.insert(
            key,
            Session {
                source,
                rule: source.rule(),
                revision,
                event_sequence: progress.event_sequence,
                usage_sequence: progress.usage_sequence,
                message_keys: progress.message_keys,
                message_counts: progress.message_counts,
                message_positions: progress.message_positions,
                fragment_positions: progress.fragment_positions,
                mixed_positions: progress.mixed_positions,
                result_sequences: progress.result_sequences,
                listed_sequence: progress.listed_sequence,
                rows,
            },
        );
        replace(&self.file, &self.ledger)
    }
}
