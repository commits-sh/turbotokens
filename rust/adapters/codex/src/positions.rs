//! Fingerprints alone merge independent sessions with the same per-turn
//! counts and clock. Cumulative counters distinguish advances within a
//! session, and the native opening metadata distinguishes independent runs.
//! Keep last-only and headerless copies attached to a matching contribution.
use std::{
    collections::hash_map::Entry,
    hash::{Hash, Hasher},
    num::NonZeroI64,
};

use crate::fast::FxHashMap;
use rustc_hash::FxHasher;
use serde_json::Value;

#[derive(Clone, Copy, Hash)]
pub(super) struct Origin {
    id: u64,
    opened_ms: NonZeroI64,
}

impl Origin {
    pub(super) fn from_payload(payload: &Value) -> Option<Self> {
        let id = payload.get("id")?.as_str()?.trim();
        // The outer timestamp belongs to the log record. Use the native
        // session opening time, which stays with a renamed copy.
        let opened_ms = super::parser::codex_value_timestamp(payload.get("timestamp"))?.as_millis();
        if id.is_empty() || opened_ms <= 0 {
            return None;
        }
        let mut hasher = FxHasher::default();
        id.hash(&mut hasher);
        Some(Self {
            id: hasher.finish(),
            opened_ms: NonZeroI64::new(opened_ms)?,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Position {
    pub(super) counter: u64,
    pub(super) origin: Option<Origin>,
}

impl Position {
    fn matches(&mut self, incoming: Self) -> bool {
        // A last-only copy cannot establish a separate counter position.
        if incoming.counter == 0 {
            return true;
        }
        if self.counter == 0 {
            *self = incoming;
            return true;
        }
        if self.counter != incoming.counter {
            return false;
        }
        if let (Some(a), Some(b)) = (self.origin, incoming.origin) {
            return a.id == b.id || a.opened_ms == b.opened_ms;
        }
        // Enrich a headerless copy in place whichever file arrived first.
        self.origin = self.origin.or(incoming.origin);
        true
    }
}

pub(super) struct Positions<K, V> {
    first: FxHashMap<K, (Position, V)>,
    // Only collisions need extra storage. Keep direct lookup by counter
    // even for a long burst of identical advances in one millisecond.
    others: FxHashMap<(K, u64), Vec<(Position, V)>>,
}

impl<K, V> Default for Positions<K, V> {
    fn default() -> Self {
        Self {
            first: FxHashMap::default(),
            others: FxHashMap::default(),
        }
    }
}

impl<K: Eq + Hash + Clone, V> Positions<K, V> {
    pub(super) fn record(
        &mut self,
        key: K,
        position: Position,
        create: impl FnOnce() -> V,
    ) -> (&mut V, bool) {
        match self.first.entry(key) {
            Entry::Vacant(slot) => (&mut slot.insert((position, create())).1, true),
            Entry::Occupied(mut slot) => {
                if slot.get_mut().0.matches(position) {
                    return (&mut slot.into_mut().1, false);
                }
                let bucket = self
                    .others
                    .entry((slot.key().clone(), position.counter))
                    .or_default();
                if let Some(index) = bucket.iter_mut().position(|(p, _)| p.matches(position)) {
                    return (&mut bucket[index].1, false);
                }
                bucket.push((position, create()));
                (&mut bucket.last_mut().unwrap().1, true)
            }
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.first
            .iter()
            .map(|(key, (_, value))| (key, value))
            .chain(
                self.others.iter().flat_map(|((key, _), bucket)| {
                    bucket.iter().map(move |(_, value)| (key, value))
                }),
            )
    }
}
