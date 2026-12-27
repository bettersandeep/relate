//! TEXT index postings (ADR-0207).
//!
//! A string of `C` characters posts its `C - 2` raw width-3 windows and
//! nothing shorter. Each window is a packed `u64`. The node keeps the
//! source `Arc<str>` (shared with the property) so a later removal
//! recomputes those keys instead of storing a second copy of every gram.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use relate_core::{NodeId, Value};

use super::DrainState;

#[derive(Debug, Default)]
pub(crate) struct SortedPostingList(Vec<NodeId>);

impl SortedPostingList {
    fn from_unsorted(mut ids: Vec<NodeId>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self(ids)
    }

    fn insert_one(&mut self, id: NodeId) {
        if let Err(at) = self.0.binary_search(&id) {
            self.0.insert(at, id);
        }
    }

    fn remove_one(&mut self, id: NodeId) {
        if let Ok(at) = self.0.binary_search(&id) {
            self.0.remove(at);
        }
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn as_slice(&self) -> &[NodeId] {
        &self.0
    }

    #[cfg(test)]
    fn holds(&self, id: NodeId) -> bool {
        self.0.binary_search(&id).is_ok()
    }
}

#[derive(Debug)]
enum GramPostings {
    BulkLoading(HashMap<u64, Vec<NodeId>>),
    Sealed(HashMap<u64, SortedPostingList>),
}

impl Default for GramPostings {
    fn default() -> Self {
        Self::BulkLoading(HashMap::new())
    }
}

impl GramPostings {
    #[cfg(any(test, feature = "research"))]
    fn len(&self) -> usize {
        match self {
            Self::BulkLoading(grams) => grams.len(),
            Self::Sealed(grams) => grams.len(),
        }
    }

    #[cfg(test)]
    fn any_holds(&self, id: NodeId) -> bool {
        match self {
            Self::BulkLoading(grams) => grams.values().any(|ids| ids.contains(&id)),
            Self::Sealed(grams) => grams.values().any(|list| list.holds(id)),
        }
    }

    fn insert_id(&mut self, gram: u64, id: NodeId) {
        match self {
            Self::BulkLoading(grams) => {
                grams.entry(gram).or_default().push(id);
            }
            Self::Sealed(grams) => {
                grams.entry(gram).or_default().insert_one(id);
            }
        }
    }

    fn remove_id(&mut self, gram: u64, id: NodeId) {
        match self {
            Self::BulkLoading(grams) => {
                if grams.get_mut(&gram).is_some_and(|ids| {
                    ids.retain(|&existing| existing != id);
                    ids.is_empty()
                }) {
                    grams.remove(&gram);
                }
            }
            Self::Sealed(grams) => {
                if grams.get_mut(&gram).is_some_and(|list| {
                    list.remove_one(id);
                    list.is_empty()
                }) {
                    grams.remove(&gram);
                }
            }
        }
    }

    fn seal(&mut self) {
        if let Self::BulkLoading(grams) = self {
            let sealed = std::mem::take(grams)
                .into_iter()
                .map(|(gram, ids)| (gram, SortedPostingList::from_unsorted(ids)))
                .collect();
            *self = Self::Sealed(sealed);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct GramIndex {
    /// Lookups this index served (ADR-0957).
    reads: super::super::index_reads::IndexReads,
    grams: GramPostings,
    by_node: HashMap<NodeId, Vec<Arc<str>>>,
    dirty: HashSet<NodeId>,
    /// ADR-1061: when true, `by_node` is never populated.
    omit_reverse_maps: bool,
}

impl GramIndex {
    pub(crate) fn reverse_map_len(&self) -> usize {
        self.by_node.len()
    }
    #[cfg(any(test, feature = "research"))]
    pub(super) fn gram_count(&self) -> usize {
        self.grams.len()
    }

    #[cfg(test)]
    pub(super) fn dirty_len(&self) -> usize {
        self.dirty.len()
    }

    #[cfg(test)]
    pub(super) fn any_gram_holds(&self, id: NodeId) -> bool {
        self.grams.any_holds(id)
    }
}

impl DrainState for GramIndex {
    fn dirty_is_empty(&self) -> bool {
        self.dirty.is_empty()
    }
    fn dirty_mut(&mut self) -> &mut HashSet<NodeId> {
        &mut self.dirty
    }
    fn set_omit_reverse_maps(&mut self, omit: bool) {
        self.omit_reverse_maps = omit;
    }
    fn seal(&mut self) {
        self.grams.seal();
    }
    fn insert(&mut self, id: NodeId, value: &Value) {
        if let Value::String(s) = value {
            gram_insert(self, s, id);
        }
    }
    fn remove_node(&mut self, id: NodeId) {
        gram_remove_node(self, id);
    }
}

pub(super) fn gram_remove_node(st: &mut GramIndex, id: NodeId) {
    debug_assert!(
        !st.omit_reverse_maps,
        "gram_remove_node called on a fixed read-only GramIndex without reverse maps"
    );
    let Some(sources) = st.by_node.remove(&id) else {
        return;
    };
    let mut keys = Vec::new();
    for source in &sources {
        keys.extend(trigrams(source));
    }
    keys.sort_unstable();
    keys.dedup();
    for key in keys {
        st.grams.remove_id(key, id);
    }
}

pub(super) fn gram_insert(st: &mut GramIndex, s: &Arc<str>, id: NodeId) {
    let keys = trigrams(s);
    if keys.is_empty() {
        return;
    }
    if !st.omit_reverse_maps {
        let sources = st.by_node.entry(id).or_default();
        if !sources
            .iter()
            .any(|existing| Arc::ptr_eq(existing, s) || existing.as_ref() == s.as_ref())
        {
            sources.push(Arc::clone(s));
        }
    }
    for key in keys {
        st.grams.insert_id(key, id);
    }
}

/// Packed width-3 key. Each Unicode scalar fits in 21 bits, so three of
/// them fit in a `u64` with the top bit clear.
pub(super) fn pack_trigram(a: char, b: char, c: char) -> u64 {
    ((a as u64) << 42) | ((b as u64) << 21) | (c as u64)
}

#[cfg(test)]
fn unpack_trigram(key: u64) -> (char, char, char) {
    let mask = (1u64 << 21) - 1;
    let c = char::from_u32((key & mask) as u32).unwrap();
    let b = char::from_u32(((key >> 21) & mask) as u32).unwrap();
    let a = char::from_u32(((key >> 42) & mask) as u32).unwrap();
    (a, b, c)
}

fn trigrams(s: &str) -> Vec<u64> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 3 {
        return Vec::new();
    }
    chars
        .windows(3)
        .map(|w| pack_trigram(w[0], w[1], w[2]))
        .collect()
}

/// How many trigram postings a string of `char_len` characters contributes.
/// Strings shorter than 3 characters post nothing.
pub(crate) fn trigram_count(char_len: u64) -> u64 {
    char_len.saturating_sub(2)
}

/// Width-3 windows of `needle`, or `None` when the needle is too short to
/// seek. The caller scans in that case. Duplicate windows are dropped so
/// the intersection probes each key once.
pub(super) fn query_grams(needle: &str) -> Option<Vec<u64>> {
    let chars: Vec<char> = needle.chars().collect();
    if chars.len() < 3 {
        return None;
    }
    let mut grams: Vec<u64> = chars
        .windows(3)
        .map(|w| pack_trigram(w[0], w[1], w[2]))
        .collect();
    grams.sort_unstable();
    grams.dedup();
    Some(grams)
}

/// Intersect the posting lists of `grams`, probing from the shortest list.
/// A missing gram matches nothing. Published pairs are always sealed
/// ([`DrainState::seal`] runs before publish), so the lists are sorted.
pub(super) fn intersect_grams(st: &GramIndex, grams: &[u64]) -> HashSet<NodeId> {
    gram_candidates(st, grams).collect()
}

/// The size of [`intersect_grams`]'s answer, counted without building the
/// set — the plan's pricing read, whose memory must not scale with the
/// candidate count.
pub(super) fn count_grams(st: &GramIndex, grams: &[u64]) -> usize {
    gram_candidates(st, grams).count()
}

/// The ids every gram's posting list holds, streamed from the shortest list.
fn gram_candidates<'a>(st: &'a GramIndex, grams: &[u64]) -> impl Iterator<Item = NodeId> + 'a {
    let GramPostings::Sealed(map) = &st.grams else {
        panic!("GramIndex must be sealed before seek");
    };
    let mut lists: Vec<&'a [NodeId]> = grams
        .iter()
        .map(|gram| map.get(gram).map(SortedPostingList::as_slice))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    if let Some(shortest) = lists
        .iter()
        .enumerate()
        .min_by_key(|(_, list)| list.len())
        .map(|(index, _)| index)
    {
        lists.swap(0, shortest);
    }
    let (first, rest): (&'a [NodeId], Vec<&'a [NodeId]>) = match lists.split_first() {
        Some((first, rest)) => (first, rest.to_vec()),
        None => (&[], Vec::new()),
    };
    first
        .iter()
        .copied()
        .filter(move |id| rest.iter().all(|list| list.binary_search(id).is_ok()))
}

impl crate::graph::index_reads::CountedIndex for GramIndex {
    const KIND: crate::redo::IndexKindSpec = crate::redo::IndexKindSpec::Text;

    fn reads(&self) -> &crate::graph::index_reads::IndexReads {
        &self.reads
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_round_trip_covers_non_bmp() {
        let key = pack_trigram('a', '😀', 'b');
        assert_eq!(unpack_trigram(key), ('a', '😀', 'b'));
    }

    #[test]
    fn abcd_posts_only_width_three() {
        let mut st = GramIndex::default();
        gram_insert(&mut st, &Arc::from("abcd"), 1);
        st.seal();
        let GramPostings::Sealed(grams) = &st.grams else {
            panic!("expected sealed GramIndex");
        };
        let keys: HashSet<u64> = grams.keys().copied().collect();
        assert_eq!(
            keys,
            HashSet::from([pack_trigram('a', 'b', 'c'), pack_trigram('b', 'c', 'd')])
        );
    }

    #[test]
    fn short_string_posts_nothing() {
        let mut st = GramIndex::default();
        gram_insert(&mut st, &Arc::from("ab"), 1);
        let GramPostings::BulkLoading(grams) = &st.grams else {
            panic!("expected BulkLoading GramIndex");
        };
        assert!(grams.is_empty());
        assert!(st.by_node.is_empty());
    }

    #[test]
    fn source_arc_is_shared_with_the_property() {
        let payload: Arc<str> = Arc::from("abcd");
        let mut st = GramIndex::default();
        gram_insert(&mut st, &payload, 1);
        assert!(Arc::ptr_eq(&st.by_node[&1][0], &payload));
    }

    #[test]
    fn second_insert_does_not_duplicate_the_id() {
        let mut st = GramIndex::default();
        let text: Arc<str> = Arc::from("abcd");
        gram_insert(&mut st, &text, 7);
        gram_insert(&mut st, &text, 7);
        st.seal();
        let GramPostings::Sealed(grams) = &st.grams else {
            panic!("expected sealed GramIndex");
        };
        assert!(grams.values().all(|list| list.as_slice() == [7]));
        assert_eq!(st.by_node[&7].len(), 1);
    }

    #[test]
    fn sealed_incremental_insert_and_remove_stay_sorted() {
        let mut st = GramIndex::default();
        gram_insert(&mut st, &Arc::from("abcd"), 10);
        gram_insert(&mut st, &Arc::from("abcd"), 2);
        st.seal();
        st.seal();
        gram_insert(&mut st, &Arc::from("abcd"), 5);
        gram_insert(&mut st, &Arc::from("abcd"), 5);
        assert_eq!(
            intersect_grams(&st, &query_grams("abc").unwrap()),
            HashSet::from([2, 5, 10])
        );
        gram_remove_node(&mut st, 5);
        assert_eq!(
            intersect_grams(&st, &query_grams("abc").unwrap()),
            HashSet::from([2, 10])
        );
    }

    #[test]
    fn query_shorter_than_three_declines() {
        assert!(query_grams("").is_none());
        assert!(query_grams("a").is_none());
        assert!(query_grams("ab").is_none());
        assert_eq!(
            query_grams("abc").unwrap(),
            vec![pack_trigram('a', 'b', 'c')]
        );
        assert_eq!(trigram_count(0), 0);
        assert_eq!(trigram_count(2), 0);
        assert_eq!(trigram_count(10), 8);
    }
}
