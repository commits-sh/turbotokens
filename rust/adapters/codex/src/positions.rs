//! Fingerprints alone merge independent sessions with the same per-turn
//! counts and clock. Cumulative counters distinguish advances within a
//! session, and the native opening metadata distinguishes independent runs.
//! Keep last-only and headerless copies attached to a matching contribution.
use std::{
    collections::{BTreeMap, VecDeque, hash_map::Entry},
    hash::{Hash, Hasher},
    num::NonZeroI64,
};

use crate::{
    CodexServiceTier,
    fast::{FxHashMap, FxHashSet},
    merge_codex_service_tiers,
};
use rustc_hash::FxHasher;
use serde_json::Value;

#[derive(Clone, Copy, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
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
    ambiguous: bool,
}

impl<V> Aliases<V> {
    fn new(first: Origin) -> Self {
        let mut aliases = Self {
            openings: FxHashMap::default(),
            owners: FxHashMap::default(),
            extra: FxHashMap::default(),
            ambiguous: false,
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
        self.ambiguous = true;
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

    // An unmatched ID can replace an owner along any alternating path.
    // Only those owners can trade places across equally valid matchings.
    fn interchangeable(&self, first: u64) -> Vec<FxHashSet<u64>> {
        let mut groups: Vec<FxHashSet<u64>> = Vec::new();
        if self.extra.is_empty()
            || self.openings.len() == 1 + self.extra.len()
            || self.openings.values().all(|times| times.len() == 1)
        {
            return groups;
        }
        let matched = |id: &u64| *id == first || self.extra.contains_key(id);
        for &root in self.openings.keys().filter(|id| !matched(id)) {
            let mut reachable = FxHashSet::default();
            let mut queue = vec![root];
            reachable.insert(root);
            while let Some(id) = queue.pop() {
                for time in &self.openings[&id] {
                    if let Some(owner) = self.owners[time]
                        && reachable.insert(owner)
                    {
                        queue.push(owner);
                    }
                }
            }
            for index in (0..groups.len()).rev() {
                if !reachable.is_disjoint(&groups[index]) {
                    reachable.extend(groups.swap_remove(index));
                }
            }
            groups.push(reachable);
        }
        groups.retain(|ids| ids.iter().filter(|id| matched(id)).count() > 1);
        groups
    }
}

type Tier = Option<CodexServiceTier>;
// None is the first contribution. Additional matched IDs own the other slots.
type Owner = Option<u64>;

struct Assigned<V> {
    value: V,
    tier: Tier,
}

impl<V> Assigned<V> {
    fn set_tier(&mut self, tier: Tier, changed: &mut impl FnMut(&mut V, Tier)) {
        if self.tier != tier {
            self.tier = tier;
            changed(&mut self.value, tier);
        }
    }
}

struct Contributions<V> {
    first: Assigned<V>,
    origin: Option<Origin>,
    aliases: Option<Box<Aliases<Assigned<V>>>>,
}

impl<V> Contributions<V> {
    fn new(position: Position, first: Assigned<V>) -> Self {
        Self {
            first,
            origin: position.origin,
            aliases: None,
        }
    }

    fn record(
        &mut self,
        origin: Option<Origin>,
        create: impl FnOnce() -> Assigned<V>,
    ) -> (Owner, bool) {
        let Some(incoming) = origin else {
            return (None, false);
        };
        let first = *self.origin.get_or_insert(incoming);
        if incoming == first {
            return (None, false);
        }
        let aliases = self
            .aliases
            .get_or_insert_with(|| Box::new(Aliases::new(first)));
        if let Some(id) = aliases.extend(first.id, incoming) {
            aliases.extra.insert(id, create());
            return (Some(id), true);
        }
        (self.owner(Some(incoming)), false)
    }

    fn contains(&self, origin: Origin) -> bool {
        self.origin == Some(origin)
            || self.aliases.as_ref().is_some_and(|a| {
                a.openings
                    .get(&origin.id)
                    .is_some_and(|times| times.contains(&origin.opened_ms))
            })
    }

    fn owner(&self, origin: Option<Origin>) -> Owner {
        let origin = origin?;
        let aliases = self.aliases.as_ref()?;
        if self.origin.is_some_and(|first| first.id == origin.id) {
            return None;
        }
        if aliases.extra.contains_key(&origin.id) {
            return Some(origin.id);
        }
        aliases
            .owners
            .get(&origin.opened_ms)
            .copied()
            .flatten()
            .filter(|id| aliases.extra.contains_key(id))
    }

    fn get_mut(&mut self, owner: Owner) -> &mut Assigned<V> {
        owner
            .and_then(|id| self.aliases.as_mut()?.extra.get_mut(&id))
            .unwrap_or(&mut self.first)
    }

    fn iter(&self) -> impl Iterator<Item = &V> {
        std::iter::once(&self.first)
            .chain(
                self.aliases
                    .iter()
                    .flat_map(|aliases| aliases.extra.values()),
            )
            .map(|assigned| &assigned.value)
    }
}

// Most fingerprints occur once. Only retain separate evidence after seeing
// a different position, a different origin or a partial copy.
#[derive(Default)]
struct TierEvidence {
    // Explicit observations never move across counter positions.
    full: FxHashMap<u64, FxHashMap<Option<Origin>, CodexServiceTier>>,
    // A last-only tier can move when a better match becomes available.
    partial: FxHashMap<Option<Origin>, (CodexServiceTier, u64)>,
}

struct Overlap<V> {
    counters: BTreeMap<u64, Contributions<V>>,
    earliest: FxHashMap<Origin, u64>,
    tiers: TierEvidence,
}

impl<V> Overlap<V> {
    fn observe(&mut self, position: Position, tier: Tier) {
        if position.counter != 0
            && let Some(origin) = position.origin
        {
            let first = self.earliest.entry(origin).or_insert(position.counter);
            *first = (*first).min(position.counter);
        }
        let Some(tier) = tier else { return };
        let current = if position.counter == 0 {
            &mut self
                .tiers
                .partial
                .entry(position.origin)
                .or_insert((tier, 0))
                .0
        } else {
            self.tiers
                .full
                .entry(position.counter)
                .or_default()
                .entry(position.origin)
                .or_insert(tier)
        };
        *current = current.merge(tier);
    }

    // A last-only row can enrich one known position, never add another.
    fn counter(&self, first: u64, position: Position) -> u64 {
        if position.counter != 0 {
            return position.counter;
        }
        if let Some(origin) = position.origin
            && let Some(&counter) = self.earliest.get(&origin)
        {
            return counter;
        }
        self.counters
            .first_key_value()
            .map_or(first, |(n, _)| first.min(*n))
    }

    // A new origin can separate two records that initially looked like a
    // single request. Resolve from the original evidence to undo earlier
    // tier merges. Only revisit the active counter and any displaced copy.
    fn reconcile(
        &mut self,
        first: &mut (u64, Contributions<V>),
        counter: u64,
        changed: &mut impl FnMut(&mut V, Tier),
    ) {
        if self.tiers.full.is_empty() && self.tiers.partial.is_empty() {
            return;
        }
        let mut displaced = Vec::new();
        if !self.tiers.partial.is_empty() {
            let fallback = self.counter(first.0, Position::default());
            for (origin, (_, old)) in &mut self.tiers.partial {
                let target = origin
                    .and_then(|o| self.earliest.get(&o).copied())
                    .unwrap_or(fallback);
                if *old != target {
                    if *old != 0 {
                        displaced.push(*old);
                    }
                    *old = target;
                }
            }
            displaced.sort_unstable();
            displaced.dedup();
        }
        for n in std::iter::once(counter).chain(displaced) {
            let group = if n == first.0 {
                &mut first.1
            } else {
                self.counters.get_mut(&n).unwrap()
            };
            let full = self
                .tiers
                .full
                .get(&n)
                .into_iter()
                .flat_map(|rows| rows.iter());
            let partial = self
                .tiers
                .partial
                .iter()
                .filter_map(|(origin, (tier, target))| (*target == n).then_some((origin, tier)));
            let mut resolved = FxHashMap::default();
            let evidence = full.chain(partial);
            for (&origin, &tier) in evidence.clone() {
                let exact = n != 0 && origin.is_some_and(|origin| group.contains(origin));
                // Anonymous metadata cannot choose between independent runs.
                if !exact && group.aliases.as_ref().is_some_and(|a| !a.extra.is_empty()) {
                    continue;
                }
                let owner = group.owner(origin);
                // A recorded tier on a matching copy outranks a default
                // even if the copy carries less session metadata.
                let rank = (tier.recorded(), tier.recorded() && exact);
                let (known, current) = resolved.entry(owner).or_insert((rank, None));
                if rank > *known {
                    *known = rank;
                    *current = None;
                }
                if rank == *known {
                    *current = merge_codex_service_tiers(*current, Some(tier));
                }
            }
            // If several matches are still possible, apply the conservative
            // tier only across the interchangeable owners. A proven pair
            // elsewhere in the same millisecond keeps its own rate.
            if let (Some(aliases), Some(first)) = (&group.aliases, group.origin) {
                for ids in aliases.interchangeable(first.id) {
                    let mut known = FxHashSet::default();
                    let mut fallback = None;
                    let mut tier = None;
                    for (&origin, &observed) in evidence.clone() {
                        if let Some(origin) = origin
                            && ids.contains(&origin.id)
                            && group.contains(origin)
                        {
                            if observed.recorded() {
                                known.insert(origin.id);
                            } else {
                                fallback = merge_codex_service_tiers(fallback, Some(observed));
                            }
                            tier = merge_codex_service_tiers(tier, Some(observed));
                        }
                    }
                    if known.len() < ids.len() && tier == Some(CodexServiceTier::Fast) {
                        // A single priority setting cannot upgrade every
                        // possible owner, but their defaults still apply.
                        tier = fallback;
                    }
                    for id in ids {
                        let owner = (id != first.id).then_some(id);
                        resolved.insert(owner, ((true, true), tier));
                    }
                }
            }
            let tier = |owner| resolved.get(&owner).and_then(|(_, tier)| *tier);
            group.first.set_tier(tier(None), changed);
            if let Some(aliases) = &mut group.aliases {
                for (&id, value) in &mut aliases.extra {
                    value.set_tier(tier(Some(id)), changed);
                }
            }
        }
    }
}

pub(super) struct Positions<K, V> {
    first: FxHashMap<K, (u64, Contributions<V>)>,
    overlaps: FxHashMap<K, Overlap<V>>,
}

impl<K, V> Default for Positions<K, V> {
    fn default() -> Self {
        Self {
            first: FxHashMap::default(),
            overlaps: FxHashMap::default(),
        }
    }
}

impl<K: Eq + Hash + Clone, V> Positions<K, V> {
    pub(super) fn record(
        &mut self,
        key: K,
        position: Position,
        tier: Tier,
        create: impl FnOnce() -> V,
        mut changed: impl FnMut(&mut V, Tier),
    ) -> (&mut V, bool, Tier) {
        let create = || Assigned {
            value: create(),
            tier,
        };
        let slot = match self.first.entry(key) {
            Entry::Vacant(slot) => {
                let (_, values) =
                    slot.insert((position.counter, Contributions::new(position, create())));
                return (&mut values.first.value, true, tier);
            }
            Entry::Occupied(slot) => slot,
        };
        let previous = Position {
            counter: slot.get().0,
            origin: slot.get().1.origin,
        };
        if previous == position && !self.overlaps.contains_key(slot.key()) {
            let retained = &mut slot.into_mut().1.first;
            retained.set_tier(merge_codex_service_tiers(retained.tier, tier), &mut changed);
            return (&mut retained.value, false, retained.tier);
        }
        let overlap = self.overlaps.entry(slot.key().clone()).or_insert_with(|| {
            let mut overlap = Overlap {
                counters: BTreeMap::new(),
                earliest: FxHashMap::default(),
                tiers: TierEvidence::default(),
            };
            overlap.observe(previous, slot.get().1.first.tier);
            overlap
        });
        let first = slot.into_mut();
        overlap.observe(position, tier);
        let counter = overlap.counter(first.0, position);
        let (owner, added) = if position.counter == 0 {
            let group = if counter == first.0 {
                &first.1
            } else {
                &overlap.counters[&counter]
            };
            (group.owner(position.origin), false)
        } else if first.0 == 0 {
            first.0 = counter;
            first.1.origin = position.origin;
            (None, false)
        } else if first.0 == counter {
            first.1.record(position.origin, create)
        } else {
            match overlap.counters.entry(counter) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(Contributions::new(position, create()));
                    (None, true)
                }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    slot.into_mut().record(position.origin, create)
                }
            }
        };
        // A newly observed, disjoint ID and opening already carry their
        // own tier. Repricing is only needed for competing evidence.
        let assigned = if first.0 == counter {
            &first.1
        } else {
            &overlap.counters[&counter]
        };
        let independent = added
            && overlap.tiers.partial.is_empty()
            && assigned.aliases.as_ref().is_none_or(|a| !a.ambiguous)
            && overlap
                .tiers
                .full
                .get(&counter)
                .is_none_or(|rows| !rows.contains_key(&None));
        if !independent {
            overlap.reconcile(first, counter, &mut changed);
        }
        let group = if first.0 == counter {
            &mut first.1
        } else {
            overlap.counters.get_mut(&counter).unwrap()
        };
        let retained = group.get_mut(owner);
        (&mut retained.value, added, retained.tier)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.first
            .iter()
            .map(|(key, (_, values))| (key, values))
            .chain(self.overlaps.iter().flat_map(|(key, overlap)| {
                overlap.counters.values().map(move |values| (key, values))
            }))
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
                if entries
                    .record("request", position, None, || (), |_, _| {})
                    .1
                {
                    added += 1;
                }
                assert!(
                    !entries
                        .record("request", position, None, || (), |_, _| {})
                        .1
                );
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

    #[test]
    fn ambiguous_priority_settings_retain_the_shared_default() {
        use CodexServiceTier::{Fast, HomeFast, HomeStandard};
        for fallback in [HomeFast, HomeStandard] {
            let mut entries = Positions::default();
            for (id, ms, tier) in [
                (1, 1, Fast),
                (2, 1, HomeFast),
                (2, 2, HomeFast),
                (3, 2, fallback),
            ] {
                entries.record(
                    "request",
                    Position {
                        counter: 130,
                        origin: Some(Origin {
                            id,
                            opened_ms: NonZeroI64::new(ms).unwrap(),
                        }),
                    },
                    Some(tier),
                    || Some(tier),
                    |slot, corrected| *slot = corrected,
                );
            }
            assert_eq!(entries.iter().count(), 2);
            assert!(entries.iter().all(|(_, tier)| *tier == Some(fallback)));
        }
    }

    #[test]
    fn conflicting_aliases_leave_independent_rates_intact() {
        use CodexServiceTier::{Fast, Standard};
        // A1, B1, B2, C2 can cover two sessions in different ways. They
        // disagree on tier, while D3 is independent and always Fast.
        let evidence = [
            (1, 1, Fast),
            (2, 1, Standard),
            (2, 2, Standard),
            (3, 2, Fast),
            (4, 3, Fast),
        ];
        for order in [[0, 1, 2, 3, 4], [3, 0, 2, 1, 4], [4, 1, 3, 0, 2]] {
            let mut entries = Positions::default();
            for i in order {
                let (id, ms, tier) = evidence[i];
                entries.record(
                    "request",
                    Position {
                        counter: 130,
                        origin: Some(Origin {
                            id,
                            opened_ms: NonZeroI64::new(ms).unwrap(),
                        }),
                    },
                    Some(tier),
                    || Some(tier),
                    |slot, corrected| *slot = corrected,
                );
            }
            assert_eq!(entries.iter().count(), 3);
            assert_eq!(
                entries
                    .iter()
                    .filter(|(_, tier)| **tier == Some(Fast))
                    .count(),
                1
            );
            assert_eq!(
                entries
                    .iter()
                    .filter(|(_, tier)| **tier == Some(Standard))
                    .count(),
                2
            );
        }
    }
}
