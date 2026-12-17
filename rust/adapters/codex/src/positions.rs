//! Fingerprints alone merge independent sessions with the same per-turn
//! counts and clock. Cumulative counters distinguish advances within a
//! session, and the native opening metadata distinguishes independent runs.
//! Keep last-only and headerless copies attached to a matching contribution.
use std::{
    collections::{VecDeque, hash_map::Entry},
    hash::{Hash, Hasher},
    num::NonZeroI64,
};

use crate::fast::FxHashMap;
use rustc_hash::FxHasher;
use serde_json::Value;

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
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

// Different copies can rewrite an ID or the opening time. A1, B1, B2
// establish two independent sessions (A1 and B2) even if B1 arrived first.
// Only allocate a graph when two different headers claim the same counter.
struct Aliases<V> {
    openings: FxHashMap<u64, Vec<NonZeroI64>>,
    owners: FxHashMap<NonZeroI64, Option<u64>>,
    extra: FxHashMap<u64, V>,
}

impl<V> Aliases<V> {
    fn new(first: Origin) -> Self {
        let mut aliases = Self {
            openings: FxHashMap::default(),
            owners: FxHashMap::default(),
            extra: FxHashMap::default(),
        };
        aliases.openings.insert(first.id, vec![first.opened_ms]);
        aliases.owners.insert(first.opened_ms, Some(first.id));
        aliases
    }

    // Maintain a maximum matching of native IDs to opening times. One new
    // edge adds at most one pair. Start at each unmatched ID and follow
    // alternating edges until we can assign a previously unused opening.
    // Existing IDs stay matched, so their live contributions never rewind.
    fn extend(&mut self, first_id: u64, incoming: Origin) -> Option<u64> {
        let times = self.openings.entry(incoming.id).or_default();
        if times.contains(&incoming.opened_ms) {
            return None;
        }
        times.push(incoming.opened_ms);
        let owner = self.owners.entry(incoming.opened_ms).or_default();
        let unmatched = |id: &u64| *id != first_id && !self.extra.contains_key(id);
        if owner.is_none() && unmatched(&incoming.id) {
            *owner = Some(incoming.id);
            return Some(incoming.id);
        }
        if self.openings.len().min(self.owners.len()) <= 1 + self.extra.len() {
            return None;
        }
        let mut queue: VecDeque<_> = self.openings.keys().copied().filter(unmatched).collect();
        let mut previous = FxHashMap::default();
        while let Some(id) = queue.pop_front() {
            for &time in &self.openings[&id] {
                if let Some(owner) = self.owners[&time] {
                    if let Entry::Vacant(slot) = previous.entry(owner) {
                        slot.insert((id, time));
                        queue.push_back(owner);
                    }
                } else {
                    let mut pair = (id, time);
                    loop {
                        self.owners.insert(pair.1, Some(pair.0));
                        let Some(&parent) = previous.get(&pair.0) else {
                            return Some(pair.0);
                        };
                        pair = parent;
                    }
                }
            }
        }
        None
    }
}

struct Contributions<V> {
    first: V,
    origin: Option<Origin>,
    aliases: Option<Box<Aliases<V>>>,
}

impl<V> Contributions<V> {
    fn new(position: Position, first: V) -> Self {
        Self {
            first,
            origin: position.origin,
            aliases: None,
        }
    }

    fn record(&mut self, origin: Option<Origin>, create: impl FnOnce() -> V) -> (&mut V, bool) {
        let Some(incoming) = origin else {
            return (&mut self.first, false);
        };
        // The first copy might have been missing a header.
        let first = *self.origin.get_or_insert(incoming);
        if incoming == first {
            return (&mut self.first, false);
        }
        let aliases = self
            .aliases
            .get_or_insert_with(|| Box::new(Aliases::new(first)));
        if let Some(id) = aliases.extend(first.id, incoming) {
            return (aliases.extra.entry(id).or_insert_with(create), true);
        }
        // A duplicate can still supply missing service tier metadata.
        let id = if incoming.id == first.id || aliases.extra.contains_key(&incoming.id) {
            incoming.id
        } else {
            aliases.owners[&incoming.opened_ms].expect("unmatched ID must share a matched time")
        };
        (aliases.extra.get_mut(&id).unwrap_or(&mut self.first), false)
    }

    fn iter(&self) -> impl Iterator<Item = &V> {
        std::iter::once(&self.first).chain(
            self.aliases
                .iter()
                .flat_map(|aliases| aliases.extra.values()),
        )
    }
}

pub(super) struct Positions<K, V> {
    first: FxHashMap<K, (u64, Contributions<V>)>,
    others: FxHashMap<(K, u64), Contributions<V>>,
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
        let slot = match self.first.entry(key) {
            Entry::Vacant(slot) => {
                let (_, values) =
                    slot.insert((position.counter, Contributions::new(position, create())));
                return (&mut values.first, true);
            }
            Entry::Occupied(slot) => slot,
        };
        // A last-only copy cannot establish a separate counter position.
        if position.counter == 0 {
            return (&mut slot.into_mut().1.first, false);
        }
        if slot.get().0 == 0 {
            let (counter, values) = slot.into_mut();
            *counter = position.counter;
            values.origin = position.origin;
            return (&mut values.first, false);
        }
        if slot.get().0 == position.counter {
            return slot.into_mut().1.record(position.origin, create);
        }
        match self.others.entry((slot.key().clone(), position.counter)) {
            Entry::Vacant(slot) => (
                &mut slot.insert(Contributions::new(position, create())).first,
                true,
            ),
            Entry::Occupied(slot) => slot.into_mut().record(position.origin, create),
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.first
            .iter()
            .map(|(key, (_, values))| (key, values))
            .chain(self.others.iter().map(|((key, _), values)| (key, values)))
            .flat_map(|(key, values)| values.iter().map(move |value| (key, value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_orders(edges: &mut [(u64, i64)], offset: usize, expected: usize) {
        if offset < edges.len() {
            for i in offset..edges.len() {
                edges.swap(offset, i);
                check_orders(edges, offset + 1, expected);
                edges.swap(offset, i);
            }
            return;
        }
        let mut entries = Positions::default();
        let mut added = 0;
        for &(id, start) in edges.iter() {
            let origin = Some(Origin {
                id,
                opened_ms: NonZeroI64::new(start).unwrap(),
            });
            // Both the first counter and later identical advances need to
            // retain all the evidence, including copies seen before a match.
            for counter in [130, 260] {
                let position = Position { counter, origin };
                if entries.record("request", position, || ()).1 {
                    added += 1;
                }
                assert!(!entries.record("request", position, || ()).1);
            }
        }
        assert_eq!(added, expected * 2, "{edges:?}");
        assert_eq!(entries.iter().count(), added);
    }

    #[test]
    fn session_evidence_survives_every_copy_order() {
        check_orders(&mut [(1, 1), (2, 1), (2, 2)], 0, 2);
        check_orders(&mut [(1, 1), (2, 1), (3, 1)], 0, 1);
        check_orders(&mut [(1, 1), (1, 2), (1, 3)], 0, 1);
        // Three distinct IDs and three starts, but only two independent pairs.
        check_orders(&mut [(1, 1), (1, 2), (1, 3), (2, 1), (3, 1)], 0, 2);
        // This can require moving two earlier matches to free the third.
        check_orders(&mut [(2, 1), (3, 2), (1, 1), (2, 2), (3, 3)], 0, 3);
    }
}
