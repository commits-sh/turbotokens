//! A matching last-only row cannot prove another counter advance. Attach it
//! to the first contribution for the fingerprint, whether the copy or the
//! full record arrived first. Distinct observed positions still count once
//! each. Only a collision between known positions needs the secondary map.
use std::{collections::hash_map::Entry, hash::Hash};

use crate::fast::FxHashMap;

pub(super) struct Positions<K, V> {
    first: FxHashMap<K, (u64, V)>,
    others: FxHashMap<(K, u64), V>,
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
    /// Position zero denotes a record without a known cumulative total.
    pub(super) fn record(
        &mut self,
        key: K,
        position: u64,
        create: impl FnOnce() -> V,
    ) -> (&mut V, bool) {
        match self.first.entry(key) {
            Entry::Vacant(slot) => (&mut slot.insert((position, create())).1, true),
            Entry::Occupied(mut slot) => {
                let first = &mut slot.get_mut().0;
                if *first == 0 {
                    *first = position;
                }
                if position == 0 || position == *first {
                    return (&mut slot.into_mut().1, false);
                }
                match self.others.entry((slot.key().clone(), position)) {
                    Entry::Vacant(slot) => (slot.insert(create()), true),
                    Entry::Occupied(slot) => (slot.into_mut(), false),
                }
            }
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.first
            .iter()
            .map(|(key, (_, value))| (key, value))
            .chain(self.others.iter().map(|((key, _), value)| (key, value)))
    }
}
