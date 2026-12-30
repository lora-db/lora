//! Building a hash property index over existing records on every core.
//!
//! The records are read once. Each value leaves a 16-byte note: what it is
//! kept under (its digest, or a small value itself), the entity and the
//! scope. The notes are split by the trie slot their value takes at the
//! root of the index ([`top_slot`]), so each slot is then built on its own
//! and the slots are grafted together ([`CowMap::from_slots`]).
//!
//! A record is read again only where its note does not settle the value:
//! once per repeated value, to keep the value itself, and once per holder
//! of a repeated string, list or byte string, because two values can share
//! a digest. The index is the one inserting the entities one by one in id
//! order builds.

use std::sync::Arc;

use rayon::prelude::*;

use super::cow::{route, top_slot, CowMap, FastHashMap, TOP_SLOTS};
use super::id_set::IdSet;
use super::property_index::{
    or_unlabelled, EntityValues, Probe, PropertyIndexKey, PropertyIndexState, PropertyValueBuckets,
    BUILD_RANGE,
};
use crate::scratch::ScratchVec;
use crate::ValueRef;

/// How a [`Note`]'s `bits` stand for its value.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
enum Kind {
    /// The digest of a value with a heap image, kept in the digest tier.
    Digest,
    /// The hash of a value kept exact that does not fit in `bits`.
    Hashed,
    Null,
    Bool,
    Int,
    Float,
}

/// One value of one entity in one scope.
#[derive(Clone, Copy)]
struct Note {
    bits: u64,
    /// The entity, from the start of its range.
    offset: u16,
    kind: Kind,
    slot: u8,
    /// A position in its range's scopes.
    scope: u32,
}

const _: () = assert!(std::mem::size_of::<Note>() == 16);
const _: () = assert!(BUILD_RANGE <= 1 << 16 && TOP_SLOTS <= 1 << 8);

impl Note {
    fn new(probe: &Probe<'_>, offset: u16, scope: u32) -> Self {
        let (kind, bits, route) = match probe.digest() {
            Some(digest) => (Kind::Digest, digest, route(&digest)),
            None => {
                let key = probe.key();
                let hash = route(&*key);
                let (kind, bits) = match &*key {
                    PropertyIndexKey::Null => (Kind::Null, 0),
                    PropertyIndexKey::Bool(v) => (Kind::Bool, u64::from(*v)),
                    PropertyIndexKey::Int(v) => (Kind::Int, *v as u64),
                    PropertyIndexKey::Float(bits) => (Kind::Float, *bits),
                    _ => (Kind::Hashed, hash),
                };
                (kind, bits, hash)
            }
        };
        Self {
            bits,
            offset,
            kind,
            slot: top_slot(route) as u8,
            scope,
        }
    }

    /// The value, when `bits` hold all of it.
    fn key(kind: Kind, bits: u64) -> Option<PropertyIndexKey> {
        match kind {
            Kind::Digest | Kind::Hashed => None,
            Kind::Null => Some(PropertyIndexKey::Null),
            Kind::Bool => Some(PropertyIndexKey::Bool(bits != 0)),
            Kind::Int => Some(PropertyIndexKey::Int(bits as i64)),
            Kind::Float => Some(PropertyIndexKey::Float(bits)),
        }
    }
}

/// The notes of one id range, grouped by scope and then slot, in id order
/// within a group.
struct Range<'a> {
    start: u64,
    scopes: Vec<&'a str>,
    notes: ScratchVec<Note>,
    /// Where group `scope * TOP_SLOTS + slot` starts, and the end.
    groups: Vec<u32>,
}

impl<'a> Range<'a> {
    fn read<I, S>(
        start: u64,
        ids: impl Fn(std::ops::Range<u64>) -> I,
        entry: impl Fn(u64) -> Option<(S, ValueRef<'a>)>,
    ) -> Self
    where
        I: Iterator<Item = u64>,
        S: IntoIterator<Item = &'a str>,
    {
        let mut scopes: Vec<&'a str> = Vec::new();
        let mut numbers: FastHashMap<&'a str, u32> = FastHashMap::default();
        let mut last = 0u32;
        // Untouched pages of it cost nothing.
        let mut read = ScratchVec::with_capacity(BUILD_RANGE as usize);
        for id in ids(start..start + BUILD_RANGE) {
            let Some((of, value)) = entry(id) else {
                continue;
            };
            let Some(probe) = Probe::of_ref(value) else {
                continue;
            };
            let note = Note::new(&probe, (id - start) as u16, 0);
            for scope in or_unlabelled(of) {
                // Neighbours mostly share their scope, and its name.
                if !scopes
                    .get(last as usize)
                    .is_some_and(|name| std::ptr::eq(*name, scope))
                {
                    last = *numbers.entry(scope).or_insert_with(|| {
                        scopes.push(scope);
                        (scopes.len() - 1) as u32
                    });
                }
                read.push(Note {
                    scope: last,
                    ..note
                });
            }
        }

        let group = |note: &Note| note.scope as usize * TOP_SLOTS + note.slot as usize;
        let mut groups = vec![0u32; scopes.len() * TOP_SLOTS + 1];
        for note in read.as_slice() {
            groups[group(note) + 1] += 1;
        }
        for at in 1..groups.len() {
            groups[at] += groups[at - 1];
        }
        let mut next = groups.clone();
        let mut notes = ScratchVec::with_capacity(read.len());
        if let Some(&any) = read.as_slice().first() {
            for _ in 0..read.len() {
                notes.push(any);
            }
        }
        let placed = notes.as_mut_slice();
        for note in read.as_slice() {
            let at = &mut next[group(note)];
            placed[*at as usize] = *note;
            *at += 1;
        }
        Self {
            start,
            scopes,
            notes,
            groups,
        }
    }

    fn scope_len(&self, scope: usize) -> usize {
        let at = scope * TOP_SLOTS;
        (self.groups[at + TOP_SLOTS] - self.groups[at]) as usize
    }

    /// The notes of `scope` in `slots`, each with its entity.
    fn notes(
        &self,
        scope: usize,
        slots: &std::ops::Range<usize>,
    ) -> impl Iterator<Item = (u64, &Note)> {
        let at = scope * TOP_SLOTS;
        let (from, to) = (self.groups[at + slots.start], self.groups[at + slots.end]);
        self.notes.as_slice()[from as usize..to as usize]
            .iter()
            .map(|note| (self.start + u64::from(note.offset), note))
    }
}

/// Fewest values in a scope for which its slots are built apart.
const SPLIT_MIN: usize = 1 << 14;

impl PropertyIndexState {
    /// [`Self::insert_bulk`] into a fresh state, on every core (see the
    /// module docs). `slots` bounds the entity ids, `ids` lists those in a
    /// range of [`BUILD_RANGE`], and `entry` reads an entity's scopes and
    /// `key` value.
    pub(super) fn build_parallel<'a, I, S>(
        key: &str,
        slots: u64,
        ids: impl Fn(std::ops::Range<u64>) -> I + Sync,
        entry: impl Fn(u64) -> Option<(S, ValueRef<'a>)> + Sync,
        records: &(dyn EntityValues + Sync),
    ) -> Self
    where
        I: Iterator<Item = u64>,
        S: IntoIterator<Item = &'a str>,
    {
        let ranges: Vec<Range<'a>> = (0..slots.div_ceil(BUILD_RANGE))
            .into_par_iter()
            .map(|at| Range::read(at * BUILD_RANGE, &ids, &entry))
            .collect();

        // Each scope's `(range, number in that range)`s, in id order.
        let mut by_scope: FastHashMap<&'a str, Vec<(usize, usize)>> = FastHashMap::default();
        for (at, range) in ranges.iter().enumerate() {
            for (number, scope) in range.scopes.iter().enumerate() {
                by_scope.entry(scope).or_default().push((at, number));
            }
        }
        let by_scope: Vec<(&'a str, Vec<(usize, usize)>)> = by_scope.into_iter().collect();
        let mut tasks: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
        for (scope, (_, held)) in by_scope.iter().enumerate() {
            let values: usize = held
                .iter()
                .map(|&(range, number)| ranges[range].scope_len(number))
                .sum();
            if values >= SPLIT_MIN {
                tasks.extend((0..TOP_SLOTS).map(|slot| (scope, slot..slot + 1)));
            } else {
                tasks.push((scope, 0..TOP_SLOTS));
            }
        }
        let built: Vec<(usize, usize, PropertyValueBuckets)> = tasks
            .into_par_iter()
            .with_max_len(1)
            .map(|(scope, slots)| {
                let notes = || {
                    by_scope[scope]
                        .1
                        .iter()
                        .flat_map(|&(range, number)| ranges[range].notes(number, &slots))
                };
                (scope, slots.start, build_buckets(key, notes, records))
            })
            .collect();

        let mut parts: Vec<Vec<(usize, PropertyValueBuckets)>> = Vec::new();
        parts.resize_with(by_scope.len(), Vec::new);
        for (scope, slot, buckets) in built {
            parts[scope].push((slot, buckets));
        }
        let mut state = Self::default();
        for ((scope, _), mut parts) in by_scope.into_iter().zip(parts) {
            let buckets = if parts.len() == 1 {
                parts.pop().expect("one part").1
            } else {
                let (exact, single): (Vec<_>, Vec<_>) = parts
                    .into_iter()
                    .map(|(slot, buckets)| ((slot, buckets.exact), (slot, buckets.single)))
                    .unzip();
                PropertyValueBuckets {
                    exact: CowMap::from_slots(exact),
                    single: CowMap::from_slots(single),
                }
            };
            Self::scope_mut(&mut state.scoped_values, scope).insert(Arc::from(key), buckets);
        }
        state
    }
}

/// The buckets of the values `notes` hold (which come in id order).
fn build_buckets<'n, I: Iterator<Item = (u64, &'n Note)>>(
    key: &str,
    notes: impl Fn() -> I,
    records: &(dyn EntityValues + Sync),
) -> PropertyValueBuckets {
    // `(route, digest, id)` of the digest tier's values, and how many
    // entities hold each other value.
    let mut digests: Vec<(u64, u64, u64)> = Vec::new();
    let mut kept: FastHashMap<(u8, u64), u32> = FastHashMap::default();
    let mut groups: Vec<(Kind, u64, u32)> = Vec::new();
    for (id, note) in notes() {
        if note.kind == Kind::Digest {
            digests.push((route(&note.bits), note.bits, id));
        } else {
            let group = *kept.entry((note.kind as u8, note.bits)).or_insert_with(|| {
                groups.push((note.kind, note.bits, 0));
                (groups.len() - 1) as u32
            });
            groups[group as usize].2 += 1;
        }
    }

    let mut exact: Vec<(u64, PropertyIndexKey, IdSet)> = Vec::new();
    // Entities whose values share a digest (or a hash) but are not equal,
    // inserted one by one at the end.
    let mut collided: Vec<u64> = Vec::new();
    // The value `ids` hold, if it is one value.
    let shared = |ids: &[u64]| -> Option<PropertyIndexKey> {
        let value = records.value(*ids.first()?, key)?;
        ids[1..]
            .iter()
            .all(|&id| records.get(id, key).is_some_and(|v| value.matches(v)))
            .then_some(value)
    };

    // The digest tier: equal digests are neighbours once sorted.
    digests.sort_unstable();
    let mut ids: Vec<u64> = Vec::new();
    let mut repeats = false;
    for run in digests.chunk_by(|a, b| a.1 == b.1).filter(|r| r.len() > 1) {
        repeats = true;
        ids.clear();
        ids.extend(run.iter().map(|(_, _, id)| *id));
        match shared(&ids) {
            Some(value) => exact.push((route(&value), value, IdSet::from_ascending(&ids))),
            None => collided.extend_from_slice(&ids),
        }
    }
    let single = if repeats {
        let mut alone = Vec::new();
        for run in digests.chunk_by(|a, b| a.1 == b.1) {
            if let [only] = run {
                alone.push(*only);
            }
        }
        CowMap::from_routed(alone)
    } else {
        CowMap::from_routed(digests)
    };

    // The rest: their holders filed under each value by counting.
    if !groups.is_empty() {
        let mut starts = Vec::with_capacity(groups.len() + 1);
        let mut end = 0usize;
        for (_, _, count) in &groups {
            starts.push(end);
            end += *count as usize;
        }
        starts.push(end);
        let mut next = starts.clone();
        let mut filed = vec![0u64; end];
        for (id, note) in notes().filter(|(_, note)| note.kind != Kind::Digest) {
            let at = &mut next[kept[&(note.kind as u8, note.bits)] as usize];
            filed[*at] = id;
            *at += 1;
        }
        for (at, (kind, bits, _)) in groups.iter().enumerate() {
            let ids = &filed[starts[at]..starts[at + 1]];
            match Note::key(*kind, *bits).or_else(|| shared(ids)) {
                Some(value) => exact.push((route(&value), value, IdSet::from_ascending(ids))),
                None => collided.extend_from_slice(ids),
            }
        }
    }
    exact.sort_unstable_by_key(|(route, ..)| *route);

    let mut buckets = PropertyValueBuckets {
        exact: CowMap::from_routed(exact),
        single,
    };
    collided.sort_unstable();
    for id in collided {
        if let Some(value) = records.value(id, key) {
            let probe = Probe::Key(value);
            buckets.insert(id, &probe, &|other| {
                records.get(other, key).is_some_and(|v| probe.matches(v))
            });
        }
    }
    buckets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PropertyValue;

    struct Values(Vec<PropertyValue>);

    impl EntityValues for Values {
        fn get(&self, id: u64, _: &str) -> Option<ValueRef<'_>> {
            self.0.get(id as usize).map(ValueRef::from)
        }
    }

    /// Values whose notes read as one value but are not: kept apart, as
    /// inserting them one by one keeps them.
    #[test]
    fn values_sharing_a_digest_are_told_apart_by_their_records() {
        let string = |s: &str| PropertyValue::String(s.into());
        let date = |day| {
            PropertyValue::Date(crate::LoraDate {
                year: 2026,
                month: 1,
                day,
            })
        };
        let values = Values(vec![
            string("a"),
            string("b"),
            string("a"),
            string("alone"),
            date(1),
            date(2),
            date(1),
            PropertyValue::Int(4),
            PropertyValue::Float(4.0),
        ]);
        let mut serial = PropertyValueBuckets::default();
        let mut notes = Vec::new();
        for (id, value) in values.0.iter().enumerate() {
            let probe = Probe::of(value).unwrap();
            serial.insert(id as u64, &probe, &|other| {
                values.get(other, "k").is_some_and(|v| probe.matches(v))
            });
            let mut note = Note::new(&probe, id as u16, 0);
            match id {
                0..=2 => note.bits = 7,
                4..=6 => note.bits = 9,
                _ => {}
            }
            notes.push((id as u64, note));
        }
        let built = build_buckets("k", || notes.iter().map(|(id, n)| (*id, n)), &values);
        assert!(serial == built);
        assert_eq!(built.single.len(), 2, "`b` and `alone`");
        assert_eq!(built.exact.len(), 5, "`a`, two dates, 4 and 4.0");
    }
}
