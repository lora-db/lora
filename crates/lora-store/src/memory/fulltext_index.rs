//! In-memory inverted index for `CREATE FULLTEXT INDEX`.
//!
//! Each catalog-registered fulltext index owns a [`FulltextIndex`]
//! holding:
//!
//!   * the label / rel-type set it covers (`labels`, any-of semantics),
//!   * the property set it covers (`properties`, any-of semantics),
//!   * a posting list `term → entity_id → term_frequency`,
//!   * a per-entity reverse map `entity_id → set<term>` so re-indexing
//!     on update can drop the old contribution without rescanning the
//!     full posting list.
//!
//! Tokenisation is delegated to [`standard_analyzer`] which is a tiny
//! Lucene-style "standard" analyzer:
//!   * lowercase,
//!   * ASCII-fold: strip diacritics and map letters without a
//!     decomposition (`ø` → `o`, `æ` → `ae`, `ß` → `ss`), so `Sonar`
//!     matches `Sónar` and `Oya*` matches `Øyafestivalen`. Indexing and
//!     querying share the analyzer, so folded and accented queries match
//!     the same documents,
//!   * split on Unicode non-alphanumeric characters (punctuation,
//!     whitespace, control chars),
//!   * drop empty fragments.
//!
//! Queries AND their terms; a term ending in `*` matches every indexed
//! term with that prefix.
//!
//! Maintenance is synchronous: every property set / unset on a covered
//! `(entity, property)` triggers a re-index call through the secondary
//! index maintenance path (`secondary_index_maintenance.rs`). The
//! `fulltext.eventually_consistent` OPTION parses but is currently a
//! no-op — we always apply changes inline.

use std::collections::{BTreeMap, HashMap};

use std::sync::Arc;

use super::cow::{route, top_slot, CowMap, CowOrdMap, FastHashMap, TOP_SLOTS};
use super::id_map::CowIdMap;

use super::StoredIndexEntity;

/// Partition size of the term postings and leaf size of the per-entity
/// term lists. Reindexing an entity touches one partition per term and a
/// staged write copies each: a quarter of the defaults cut that copying
/// (and the old copies' drop) without slowing queries.
const TERM_PART: usize = 64;
const ENTITY_LEAF: usize = 112;

/// An entity's terms, in term order, each ended by a [`TERM_END`]. Packed
/// into one string: a term is mostly shorter than a pointer to it, and a
/// build on every core would contend for the reference counts of common
/// terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EntityTerms(Arc<str>);

/// In no term: terms are runs of letters and digits.
const TERM_END: char = '\0';

impl EntityTerms {
    /// `packed` is a scratch buffer.
    fn new<'a>(terms: impl Iterator<Item = &'a str>, packed: &mut String) -> Self {
        packed.clear();
        for term in terms {
            debug_assert!(!term.contains(TERM_END));
            packed.push_str(term);
            packed.push(TERM_END);
        }
        Self(Arc::from(packed.as_str()))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.split_terminator(TERM_END)
    }

    pub(super) fn packed_len(&self) -> usize {
        self.0.len()
    }
}

pub(super) type TermCounts = BTreeMap<String, u32>;
pub(super) type PropertyTermCounts = BTreeMap<String, TermCounts>;

/// Split `text` into the lowercase, ASCII-folded tokens used by both
/// indexing and query parsing. Mirrors Lucene's "standard" analyzer plus
/// an ASCII-folding filter: alphanumeric runs are tokens; everything
/// else is a separator.
pub fn standard_analyzer(text: &str) -> Vec<String> {
    analyze(text, false).into_iter().map(|(t, _)| t).collect()
}

/// Tokenise, optionally keeping a trailing `*` on a token as a prefix
/// marker (query side). Returns `(token, is_prefix)`.
fn analyze(text: &str, keep_prefix_marker: bool) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for_each_token(text, keep_prefix_marker, &mut buf, |token, prefix| {
        out.push((token.to_owned(), prefix))
    });
    out
}

/// The tokens of `text` in order, each with whether a `*` ended it (only
/// with `keep_prefix_marker`), spelled in `buf`: a caller tokenising many
/// texts keeps one buffer and allocates nothing per token.
fn for_each_token(
    text: &str,
    keep_prefix_marker: bool,
    buf: &mut String,
    mut emit: impl FnMut(&str, bool),
) {
    buf.clear();
    for ch in text.chars() {
        if ch.is_ascii() {
            // Most text: no case table, no decomposition.
            if ch.is_ascii_alphanumeric() {
                buf.push(ch.to_ascii_lowercase());
                continue;
            }
        } else if ch.is_alphanumeric() {
            for low in ch.to_lowercase() {
                push_folded(buf, low);
            }
            continue;
        }
        if !buf.is_empty() {
            emit(buf, keep_prefix_marker && ch == '*');
            buf.clear();
        }
    }
    if !buf.is_empty() {
        emit(buf, false);
        buf.clear();
    }
}

/// Append `ch` to `buf` with diacritics removed. Canonical decomposition
/// splits `ó` into `o` + a combining accent, which is dropped; letters
/// that have no decomposition but a conventional ASCII spelling are
/// mapped explicitly. Anything else (CJK, Cyrillic, ...) passes through.
fn push_folded(buf: &mut String, ch: char) {
    if ch.is_ascii() {
        buf.push(ch);
        return;
    }
    let mapped = match ch {
        'ø' => Some("o"),
        'æ' => Some("ae"),
        'œ' => Some("oe"),
        'ß' => Some("ss"),
        'đ' | 'ð' => Some("d"),
        'ł' => Some("l"),
        'þ' => Some("th"),
        'ı' => Some("i"),
        'ħ' => Some("h"),
        _ => None,
    };
    if let Some(s) = mapped {
        buf.push_str(s);
        return;
    }
    unicode_normalization::char::decompose_canonical(ch, |c| {
        // Combining diacritical marks.
        if !('\u{0300}'..='\u{036f}').contains(&c) {
            buf.push(c);
        }
    });
}

/// Registry of fulltext indexes for either nodes or relationships.
#[derive(Debug, Default, Clone)]
pub(super) struct FulltextRegistry {
    by_name: HashMap<String, FulltextIndex>,
}

impl FulltextRegistry {
    pub(super) fn register(&mut self, name: String, labels: Vec<String>, properties: Vec<String>) {
        let entry = FulltextIndex::new(labels, properties);
        self.by_name.insert(name, entry);
    }

    pub(super) fn deregister(&mut self, name: &str) {
        self.by_name.remove(name);
    }

    pub(super) fn get(&self, name: &str) -> Option<&FulltextIndex> {
        self.by_name.get(name)
    }

    pub(super) fn get_mut(&mut self, name: &str) -> Option<&mut FulltextIndex> {
        self.by_name.get_mut(name)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &FulltextIndex)> {
        self.by_name.iter()
    }

    pub(super) fn by_name(&self) -> impl Iterator<Item = (&String, &FulltextIndex)> {
        self.by_name.iter()
    }

    pub(super) fn by_name_mut(&mut self) -> impl Iterator<Item = (&String, &mut FulltextIndex)> {
        self.by_name.iter_mut()
    }

    /// Indexes covering at least one of the supplied labels. Callers
    /// pass the labels of the entity being mutated to find every index
    /// that needs to see the update.
    pub(super) fn indexes_for_labels<'a, I>(
        &'a self,
        labels: I,
    ) -> impl Iterator<Item = (&'a String, &'a FulltextIndex)>
    where
        I: IntoIterator<Item = &'a str>,
        I::IntoIter: Clone,
    {
        let labels = labels.into_iter();
        self.by_name
            .iter()
            .filter(move |(_, idx)| idx.covers_any_label(labels.clone()))
    }

    /// Mutable iterator for maintenance writes. Same matching rule as
    /// [`Self::indexes_for_labels`].
    pub(super) fn indexes_for_labels_mut<'a, I>(
        &'a mut self,
        labels: I,
    ) -> impl Iterator<Item = (&'a String, &'a mut FulltextIndex)>
    where
        I: IntoIterator<Item = &'a str>,
        I::IntoIter: Clone,
    {
        let labels = labels.into_iter();
        self.by_name
            .iter_mut()
            .filter(move |(_, idx)| idx.covers_any_label(labels.clone()))
    }

    /// Whether any index in this registry holds `entity_id`.
    pub(super) fn indexes_entity(&self, entity_id: u64) -> bool {
        self.by_name
            .values()
            .any(|index| index.entity_terms.contains_key(&entity_id))
    }

    pub(super) fn remove_entity_everywhere(&mut self, entity_id: u64) {
        for index in self.by_name.values_mut() {
            index.remove_entity(entity_id);
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct FulltextIndex {
    pub labels: Vec<String>,
    pub properties: Vec<String>,
    /// `term → entity → term_frequency`. Term frequency is the count of
    /// tokens for the entity across all covered properties.
    /// Keys are `Arc<str>`, so copying a partition for a write bumps
    /// refcounts instead of reallocating term strings.
    pub(super) postings: CowOrdMap<Arc<str>, CowIdMap<u32>, TERM_PART>,
    /// `entity → set<term>` reverse map so re-indexing can remove the
    /// stale contribution before adding the new one.
    pub(super) entity_terms: CowMap<u64, EntityTerms, ENTITY_LEAF>,
}

impl FulltextIndex {
    fn new(labels: Vec<String>, properties: Vec<String>) -> Self {
        Self {
            labels,
            properties,
            postings: CowOrdMap::default(),
            entity_terms: CowMap::default(),
        }
    }

    /// An index of the entities `chunks` hold, which must come in
    /// ascending entity order with each entity once. The same index
    /// [`Self::reindex_entity`] builds entity by entity, without a walk of
    /// the term map per term of each entity: the distinct terms are sorted
    /// once, each chunk files its postings under their terms' ranks by
    /// counting, and both maps are filled in order. Every step but the
    /// joins runs on every core when the build allows.
    pub(super) fn from_chunks(
        labels: Vec<String>,
        properties: Vec<String>,
        chunks: Vec<TokenisedChunk>,
    ) -> Self {
        let mut index = Self::new(labels, properties);
        debug_assert!(chunks
            .iter()
            .flat_map(|chunk| chunk.entities.iter().map(|(id, _)| *id))
            .is_sorted_by(|a, b| a < b));
        let (terms, ranks) = rank_terms(&chunks);
        if terms.is_empty() {
            return index;
        }

        // Each term's posting list: the chunks are read in entity order,
        // so its entities are appended in id order.
        const TERMS: usize = 1 << 10;
        let filed: Vec<FiledChunk> =
            par_map_range(chunks.len(), |at| FiledChunk::new(&chunks[at], &ranks[at]));
        let lists: Vec<Vec<CowIdMap<u32>>> = par_map_range(terms.len().div_ceil(TERMS), |block| {
            let first = block * TERMS;
            let end = (first + TERMS).min(terms.len());
            let mut lists = Vec::new();
            lists.resize_with(end - first, CowIdMap::default);
            for (chunk, filed) in chunks.iter().zip(&filed) {
                let from = filed.runs.partition_point(|run| (run.0 as usize) < first);
                for run in from..filed.runs.len() {
                    let rank = filed.runs[run].0 as usize;
                    if rank >= end {
                        break;
                    }
                    let list: &mut CowIdMap<u32> = &mut lists[rank - first];
                    for (entity, tf) in filed.postings(run) {
                        list.insert(chunk.entities[*entity as usize].0, *tf);
                    }
                }
            }
            lists
        });
        drop(filed);

        // Each entity's terms, in term order as `reindex_entity` files
        // them: first by chunk, split by the slot the entity takes in the
        // map, then the map by slot.
        type Held = Vec<(u64, u64, EntityTerms)>;
        let held: Vec<Vec<Held>> = par_map_range(chunks.len(), |at| {
            let (chunk, ranks) = (&chunks[at], &ranks[at]);
            let mut slots: Vec<Held> = Vec::new();
            slots.resize_with(TOP_SLOTS, || {
                Vec::with_capacity(chunk.entities.len().div_ceil(TOP_SLOTS))
            });
            let mut mine: Vec<u32> = Vec::new();
            let mut packed = String::new();
            let mut from = 0;
            for (id, end) in &chunk.entities {
                mine.clear();
                mine.extend(
                    chunk.counts[from..*end as usize]
                        .iter()
                        .map(|(term, _)| ranks[*term as usize]),
                );
                mine.sort_unstable();
                let held =
                    EntityTerms::new(mine.iter().map(|rank| &*terms[*rank as usize]), &mut packed);
                let route = route(id);
                slots[top_slot(route)].push((route, *id, held));
                from = *end as usize;
            }
            slots
        });
        drop((chunks, ranks));
        let mut by_slot: Vec<Vec<Held>> = Vec::new();
        by_slot.resize_with(TOP_SLOTS, || Vec::with_capacity(held.len()));
        for chunk in held {
            for (slot, part) in chunk.into_iter().enumerate() {
                by_slot[slot].push(part);
            }
        }
        index.entity_terms = CowMap::from_slots(par_map_vec(by_slot, |slot, parts| {
            let mut entries: Held = Vec::with_capacity(parts.iter().map(Vec::len).sum());
            for part in parts {
                entries.extend(part);
            }
            entries.sort_unstable_by_key(|(route, ..)| *route);
            (slot, CowMap::from_routed(entries))
        }));
        index.postings = CowOrdMap::from_sorted(terms.into_iter().zip(lists.into_iter().flatten()));
        index
    }

    pub(super) fn property_is_covered(&self, property: &str) -> bool {
        self.properties.iter().any(|p| p == property)
    }

    pub(super) fn covers_any_label<'a>(&self, labels: impl IntoIterator<Item = &'a str>) -> bool {
        labels
            .into_iter()
            .any(|label| self.labels.iter().any(|wanted| wanted == label))
    }

    /// Replace this entity's contribution with `terms`. `terms` is the
    /// full set of (term, count) pairs derived from the union of all
    /// covered properties of the entity at its current state. Pass an
    /// empty iterator to drop the entity entirely.
    pub(super) fn reindex_entity(&mut self, entity_id: u64, terms: TermCounts) {
        // Drop old contribution.
        if let Some(old_terms) = self.entity_terms.remove(&entity_id) {
            self.drop_postings(entity_id, &old_terms);
        }
        if terms.is_empty() {
            return;
        }
        let held = EntityTerms::new(terms.keys().map(String::as_str), &mut String::new());
        for (term, tf) in terms {
            if let Some(list) = self.postings.get_mut(term.as_str()) {
                list.insert(entity_id, tf);
            } else {
                self.postings
                    .get_or_insert_with(Arc::from(term), CowIdMap::default)
                    .insert(entity_id, tf);
            }
        }
        self.entity_terms.insert(entity_id, held);
    }

    pub(super) fn remove_entity(&mut self, entity_id: u64) {
        if let Some(terms) = self.entity_terms.remove(&entity_id) {
            self.drop_postings(entity_id, &terms);
        }
    }

    /// Take `entity_id` out of the posting lists of `terms`.
    fn drop_postings(&mut self, entity_id: u64, terms: &EntityTerms) {
        for term in terms.iter() {
            let emptied = self.postings.get_mut(term).is_some_and(|bucket| {
                bucket.remove(&entity_id);
                bucket.is_empty()
            });
            if emptied {
                self.postings.remove(term);
            }
        }
    }

    /// Run a query against the index. Tokenises with the standard
    /// analyzer and returns `(entity_id, score)` for entities that
    /// contain *all* query terms (AND semantics). Score is the sum of
    /// term frequencies across the matched terms; ties broken by
    /// entity id ascending.
    ///
    /// With `limit`, only the best `limit` matches are ranked and
    /// returned: the rest are never sorted or handed to the caller, so a
    /// broad prefix (`a*` over millions of titles) costs one compact
    /// `(id, tf)` pair per match, not a row each.
    pub(super) fn query(&self, query_text: &str, limit: Option<usize>) -> Vec<(u64, f64)> {
        let tokens = analyze(query_text, true);
        if tokens.is_empty() || limit == Some(0) {
            return Vec::new();
        }
        // Resolve each query term to a posting list. A prefix term merges
        // the postings of every indexed term starting with it.
        let mut merged: Vec<Vec<(u64, u32)>> = Vec::new();
        let mut exact: Vec<&CowIdMap<u32>> = Vec::with_capacity(tokens.len());
        for (token, prefix) in &tokens {
            if *prefix {
                // Posting lists iterate in no particular order: gather,
                // sort and sum runs into one id-ordered list.
                let prefix = token.clone();
                let mut hits: Vec<(u64, u32)> = Vec::new();
                for (_, posting) in self
                    .postings
                    .range(
                        std::ops::Bound::Included(Arc::from(token.as_str())),
                        std::ops::Bound::Unbounded,
                    )
                    .take_while(|(term, _)| term.starts_with(prefix.as_str()))
                {
                    hits.extend(posting.iter().map(|(id, tf)| (*id, *tf)));
                }
                if hits.is_empty() {
                    return Vec::new();
                }
                hits.sort_unstable_by_key(|(id, _)| *id);
                hits.dedup_by(|(id, tf), (kept_id, kept_tf)| {
                    let same = id == kept_id;
                    if same {
                        *kept_tf = kept_tf.saturating_add(*tf);
                    }
                    same
                });
                hits.shrink_to_fit();
                merged.push(hits);
                continue;
            }
            match self.postings.get(token.as_str()) {
                Some(p) => exact.push(p),
                None => return Vec::new(), // term not present → AND fails
            }
        }
        // Find the smallest posting list to seed the intersection.
        let mut posting_iter: Vec<Posting<'_>> = exact.into_iter().map(Posting::Index).collect();
        posting_iter.extend(merged.iter().map(|m| Posting::Merged(m)));
        posting_iter.sort_by_key(|p| p.len());

        let Some(seed) = posting_iter.first() else {
            return Vec::new();
        };
        let mut results: Vec<(u64, u32)> = seed.iter().collect();
        // Intersect with the rest, summing TF as we go.
        for posting in posting_iter.iter().skip(1) {
            results.retain_mut(|(id, acc)| match posting.get(id) {
                Some(tf) => {
                    *acc = acc.saturating_add(*tf);
                    true
                }
                None => false,
            });
            if results.is_empty() {
                return Vec::new();
            }
        }
        // Descending score, ascending id for ties.
        let order = |a: &(u64, u32), b: &(u64, u32)| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0));
        if let Some(k) = limit {
            if k < results.len() {
                results.select_nth_unstable_by(k - 1, order);
                results.truncate(k);
            }
        }
        results.sort_unstable_by(order);
        results
            .into_iter()
            .map(|(id, tf)| (id, tf as f64))
            .collect()
    }
}

/// A query term's posting list: straight from the index, or the
/// id-ordered union built for a prefix term.
enum Posting<'a> {
    Index(&'a CowIdMap<u32>),
    Merged(&'a [(u64, u32)]),
}

impl Posting<'_> {
    fn len(&self) -> usize {
        match self {
            Posting::Index(p) => p.len(),
            Posting::Merged(p) => p.len(),
        }
    }

    fn get(&self, id: &u64) -> Option<&u32> {
        match self {
            Posting::Index(p) => p.get(id),
            Posting::Merged(p) => p
                .binary_search_by_key(id, |(entry, _)| *entry)
                .ok()
                .map(|at| &p[at].1),
        }
    }

    fn iter(&self) -> Box<dyn Iterator<Item = (u64, u32)> + '_> {
        match self {
            Posting::Index(p) => Box::new(p.iter().map(|(id, tf)| (*id, *tf))),
            Posting::Merged(p) => Box::new(p.iter().copied()),
        }
    }
}

/// Tokenise `value` and produce per-term frequencies for indexing.
pub(super) fn tokenize_to_term_counts(value: &str) -> TermCounts {
    let mut out = TermCounts::new();
    for tok in standard_analyzer(value) {
        *out.entry(tok).or_insert(0) += 1;
    }
    out
}

pub(super) fn string_property_term_counts<'a>(
    properties: impl Into<crate::PropsRef<'a>>,
) -> PropertyTermCounts {
    let mut out = PropertyTermCounts::new();
    for (key, value) in properties.into() {
        if let Some(counts) = value_term_counts(value) {
            // A string with no token still has an (empty) entry.
            out.insert(key.to_string(), counts);
        }
    }
    out
}

/// The text terms of one property value: a string's, or those of a
/// list's strings (like Lucene's multi-valued fields; other elements are
/// skipped). Numbers, booleans, temporals, points and vectors are not
/// text.
fn value_term_counts(value: crate::ValueRef<'_>) -> Option<TermCounts> {
    match value {
        crate::ValueRef::String(value) => Some(tokenize_to_term_counts(value)),
        crate::ValueRef::Other(other) => {
            let crate::PropertyValue::List(items) = &*other.get() else {
                return None;
            };
            let mut counts = TermCounts::new();
            for item in items {
                if let crate::PropertyValue::String(text) = item {
                    merge_term_counts(&mut counts, tokenize_to_term_counts(text));
                }
            }
            (!counts.is_empty()).then_some(counts)
        }
        _ => None,
    }
}

/// A run of entities tokenised for [`FulltextIndex::from_chunks`]: the
/// distinct terms met, numbered in that order, and each entity's
/// `(term number, frequency)` pairs.
#[derive(Default)]
pub(super) struct TokenisedChunk {
    terms: Vec<String>,
    /// Each entity with a term, and where its pairs end in `counts`.
    entities: Vec<(u64, u32)>,
    counts: Vec<(u32, u32)>,
}

/// The distinct terms of `chunks` in order, and per chunk the rank there
/// of each of its terms.
fn rank_terms(chunks: &[TokenisedChunk]) -> (Vec<Arc<str>>, Vec<Vec<u32>>) {
    // The terms are split by hash, so that each shard finds its distinct
    // ones on its own: per chunk and shard, the chunk's terms in it.
    const SHARDS: usize = 32;
    let split: Vec<Vec<Vec<u32>>> = par_map_range(chunks.len(), |at| {
        let mut shards = vec![Vec::new(); SHARDS];
        for (number, term) in chunks[at].terms.iter().enumerate() {
            shards[route(term.as_str()) as usize % SHARDS].push(number as u32);
        }
        shards
    });
    // Per shard: its distinct terms, and per chunk the position among them
    // of each of the chunk's terms in the shard.
    let shards: Vec<(Vec<&str>, Vec<Vec<u32>>)> = par_map_range(SHARDS, |shard| {
        let mut numbers: FastHashMap<&str, u32> = FastHashMap::default();
        let mut distinct: Vec<&str> = Vec::new();
        let positions = chunks
            .iter()
            .zip(&split)
            .map(|(chunk, split)| {
                split[shard]
                    .iter()
                    .map(|term| {
                        let term = chunk.terms[*term as usize].as_str();
                        *numbers.entry(term).or_insert_with(|| {
                            distinct.push(term);
                            (distinct.len() - 1) as u32
                        })
                    })
                    .collect()
            })
            .collect();
        (distinct, positions)
    });

    let mut starts = Vec::with_capacity(SHARDS);
    let mut distinct: Vec<&str> = Vec::new();
    for (terms, _) in &shards {
        starts.push(distinct.len());
        distinct.extend(terms);
    }
    let mut order: Vec<u32> = (0..distinct.len() as u32).collect();
    par_sort_unstable_by(&mut order, |a, b| {
        distinct[*a as usize].cmp(distinct[*b as usize])
    });
    let mut rank_of = vec![0u32; distinct.len()];
    for (rank, number) in order.iter().enumerate() {
        rank_of[*number as usize] = rank as u32;
    }
    let ranks = par_map_range(chunks.len(), |at| {
        let mut ranks = vec![0u32; chunks[at].terms.len()];
        for (shard, terms) in split[at].iter().enumerate() {
            for (term, position) in terms.iter().zip(&shards[shard].1[at]) {
                ranks[*term as usize] = rank_of[starts[shard] + *position as usize];
            }
        }
        ranks
    });
    let terms = order
        .iter()
        .map(|number| Arc::from(distinct[*number as usize]))
        .collect();
    (terms, ranks)
}

/// A chunk's postings grouped by term, in term order.
struct FiledChunk {
    /// Each term's rank, and where its postings end.
    runs: Vec<(u32, u32)>,
    /// `(position in the chunk's entities, frequency)`, ascending within a
    /// term.
    postings: Vec<(u32, u32)>,
}

impl FiledChunk {
    /// `ranks`: the rank of each of the chunk's terms.
    fn new(chunk: &TokenisedChunk, ranks: &[u32]) -> Self {
        let mut order: Vec<u32> = (0..ranks.len() as u32).collect();
        order.sort_unstable_by_key(|term| ranks[*term as usize]);
        let mut held = vec![0u32; ranks.len()];
        for (term, _) in &chunk.counts {
            held[*term as usize] += 1;
        }
        // Where each term's next posting goes.
        let mut next = vec![0u32; ranks.len()];
        let mut runs = Vec::with_capacity(ranks.len());
        let mut end = 0;
        for &term in &order {
            next[term as usize] = end;
            end += held[term as usize];
            runs.push((ranks[term as usize], end));
        }
        let mut postings = vec![(0, 0); chunk.counts.len()];
        let mut from = 0;
        for (entity, (_, end)) in chunk.entities.iter().enumerate() {
            for (term, tf) in &chunk.counts[from..*end as usize] {
                let at = &mut next[*term as usize];
                postings[*at as usize] = (entity as u32, *tf);
                *at += 1;
            }
            from = *end as usize;
        }
        Self { runs, postings }
    }

    fn postings(&self, run: usize) -> &[(u32, u32)] {
        let from = run.checked_sub(1).map_or(0, |last| self.runs[last].1);
        &self.postings[from as usize..self.runs[run].1 as usize]
    }
}

/// Tokenises entities into a [`TokenisedChunk`]. A term is spelled once
/// per chunk, not once per occurrence.
#[derive(Default)]
pub(super) struct ChunkTokeniser {
    chunk: TokenisedChunk,
    numbers: FastHashMap<String, u32>,
    /// The current entity's term numbers, one per token.
    tokens: Vec<u32>,
    buf: String,
}

impl ChunkTokeniser {
    /// Add the covered text of the current entity: its `selected`
    /// properties' strings, and the strings of their lists (see
    /// [`string_property_term_counts`]).
    pub(super) fn add_selected<'a>(
        &mut self,
        properties: impl Into<crate::PropsRef<'a>>,
        selected: &[String],
    ) {
        let properties = properties.into();
        for property in selected {
            match properties.get(property) {
                Some(crate::ValueRef::String(text)) => self.add_text(text),
                Some(crate::ValueRef::Other(other)) => {
                    if let crate::PropertyValue::List(items) = &*other.get() {
                        for item in items {
                            if let crate::PropertyValue::String(text) = item {
                                self.add_text(text);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn add_text(&mut self, text: &str) {
        let Self {
            chunk,
            numbers,
            tokens,
            buf,
        } = self;
        for_each_token(text, false, buf, |token, _| {
            let number = match numbers.get(token) {
                Some(number) => *number,
                None => {
                    let number = chunk.terms.len() as u32;
                    chunk.terms.push(token.to_owned());
                    numbers.insert(token.to_owned(), number);
                    number
                }
            };
            tokens.push(number);
        });
    }

    /// Close the current entity as `id`. One without a token is left out,
    /// as an entity without terms is of the index.
    pub(super) fn end_entity(&mut self, id: u64) {
        if self.tokens.is_empty() {
            return;
        }
        self.tokens.sort_unstable();
        let mut at = 0;
        while at < self.tokens.len() {
            let term = self.tokens[at];
            let run = self.tokens[at..].partition_point(|other| *other == term);
            self.chunk.counts.push((term, run as u32));
            at += run;
        }
        self.tokens.clear();
        self.chunk
            .entities
            .push((id, self.chunk.counts.len() as u32));
    }

    pub(super) fn finish(self) -> TokenisedChunk {
        self.chunk
    }
}

/// `items` sorted by `compare`, on every core when the build allows.
fn par_sort_unstable_by<T: Send>(
    items: &mut [T],
    compare: impl Fn(&T, &T) -> std::cmp::Ordering + Sync,
) {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;
        items.par_sort_unstable_by(compare);
    }
    #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
    items.sort_unstable_by(compare);
}

/// `make(i, items[i])` for each item, on every core when the build allows.
fn par_map_vec<I: Send, T: Send>(items: Vec<I>, make: impl Fn(usize, I) -> T + Sync) -> Vec<T> {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;
        items
            .into_par_iter()
            .enumerate()
            .map(|(at, item)| make(at, item))
            .collect()
    }
    #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
    items
        .into_iter()
        .enumerate()
        .map(|(at, item)| make(at, item))
        .collect()
}

/// `make(0), make(1), .. make(len - 1)`, on every core when the build
/// allows.
fn par_map_range<T: Send>(len: usize, make: impl Fn(usize) -> T + Sync) -> Vec<T> {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;
        (0..len).into_par_iter().map(&make).collect()
    }
    #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
    (0..len).map(make).collect()
}

pub(super) fn term_counts_for_properties<'a>(
    properties: impl Into<crate::PropsRef<'a>>,
    selected_properties: &[String],
) -> TermCounts {
    let by_property = string_property_term_counts(properties);
    term_counts_for_selected_properties(&by_property, selected_properties)
}

pub(super) fn term_counts_for_selected_properties(
    by_property: &PropertyTermCounts,
    selected_properties: &[String],
) -> TermCounts {
    let mut out = TermCounts::new();
    for property in selected_properties {
        if let Some(counts) = by_property.get(property) {
            merge_term_counts(&mut out, counts.clone());
        }
    }
    out
}

/// Merge `more` into `into`, summing counts.
pub(super) fn merge_term_counts(into: &mut TermCounts, more: TermCounts) {
    for (k, v) in more {
        *into.entry(k).or_insert(0) += v;
    }
}

/// Identifier for a fulltext registry, by entity scope.
#[allow(dead_code)]
pub(super) fn registry_for_entity_kind(entity: StoredIndexEntity) -> &'static str {
    match entity {
        StoredIndexEntity::Node => "node",
        StoredIndexEntity::Relationship => "relationship",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzer_lowercases_and_splits_on_punct() {
        assert_eq!(
            standard_analyzer("Hello, World! 42"),
            vec!["hello", "world", "42"]
        );
    }

    #[test]
    fn analyzer_collapses_runs() {
        assert_eq!(standard_analyzer("a   b\tc\n d"), vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn reindex_replaces_old_contribution() {
        let mut idx = FulltextIndex::new(vec!["L".into()], vec!["p".into()]);
        idx.reindex_entity(1, tokenize_to_term_counts("foo bar"));
        idx.reindex_entity(1, tokenize_to_term_counts("baz"));
        // The old terms should not return entity 1 anymore.
        let r = idx.query("foo", None);
        assert!(r.is_empty(), "expected empty after reindex, got {r:?}");
        let r = idx.query("baz", None);
        assert_eq!(r, vec![(1, 1.0)]);
    }

    /// An entity's packed terms give back each term, those with the same
    /// start and those outside ASCII included.
    #[test]
    fn packed_terms_give_back_each_term() {
        let mut idx = FulltextIndex::new(vec!["L".into()], vec!["p".into()]);
        idx.reindex_entity(1, tokenize_to_term_counts("ab a\0b 東京 a ab\u{2126}"));
        let terms = idx.entity_terms.get(&1).expect("indexed");
        let terms: Vec<&str> = terms.iter().collect();
        assert_eq!(terms, ["a", "ab", "abω", "b", "東京"]);
        assert_eq!(idx.postings.iter().count(), terms.len());
        idx.remove_entity(1);
        assert_eq!(idx.postings.iter().count(), 0);
        assert!(EntityTerms::new([].into_iter(), &mut String::new())
            .iter()
            .next()
            .is_none());
    }

    #[test]
    fn query_intersects_terms() {
        let mut idx = FulltextIndex::new(vec!["L".into()], vec!["p".into()]);
        idx.reindex_entity(1, tokenize_to_term_counts("alpha beta gamma"));
        idx.reindex_entity(2, tokenize_to_term_counts("alpha gamma delta"));
        let r = idx.query("alpha beta", None);
        assert_eq!(r, vec![(1, 2.0)], "only entity 1 has both terms");
    }

    #[test]
    fn query_returns_empty_for_unknown_term() {
        let mut idx = FulltextIndex::new(vec!["L".into()], vec!["p".into()]);
        idx.reindex_entity(1, tokenize_to_term_counts("alpha"));
        assert!(idx.query("zeta", None).is_empty());
    }

    #[test]
    fn query_limit_keeps_the_best_in_order() {
        let mut idx = FulltextIndex::new(vec!["L".into()], vec!["p".into()]);
        idx.reindex_entity(5, tokenize_to_term_counts("night"));
        idx.reindex_entity(3, tokenize_to_term_counts("night nights"));
        idx.reindex_entity(9, tokenize_to_term_counts("nightfall"));
        idx.reindex_entity(1, tokenize_to_term_counts("nightly"));
        idx.reindex_entity(7, tokenize_to_term_counts("day"));
        let all = idx.query("nigh*", None);
        assert_eq!(all, vec![(3, 2.0), (1, 1.0), (5, 1.0), (9, 1.0)]);
        for k in 1..=5 {
            let top = idx.query("nigh*", Some(k));
            assert_eq!(top, all[..k.min(all.len())], "limit {k}");
        }
        assert!(idx.query("nigh*", Some(0)).is_empty());
    }

    #[test]
    fn query_intersects_a_prefix_with_an_exact_term() {
        let mut idx = FulltextIndex::new(vec!["L".into()], vec!["p".into()]);
        idx.reindex_entity(1, tokenize_to_term_counts("love song"));
        idx.reindex_entity(2, tokenize_to_term_counts("lovely song"));
        idx.reindex_entity(3, tokenize_to_term_counts("love story"));
        assert_eq!(idx.query("lov* song", None), vec![(1, 2.0), (2, 2.0)]);
        assert_eq!(idx.query("song lov*", Some(1)), vec![(1, 2.0)]);
    }
}
