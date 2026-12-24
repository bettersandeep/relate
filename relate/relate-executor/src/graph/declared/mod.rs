//! `CREATE TEXT INDEX`, `CREATE RANGE INDEX`, and `CREATE POINT INDEX`
//! access methods. Each structure exists only for a catalog pair and is
//! built on create, on startup (`rebuild_indexes`), and incrementally on
//! later writes. A seek with no matching index returns `None` so the
//! caller scans the label and evaluates the predicate.

use std::collections::HashSet;

use relate_core::{NodeId, Value};

use crate::redo::{IndexDetailSpec, IndexKindSpec};

use super::index_postings::PairVersion;
use super::index_reads::{carry_reads, pair_stats, restore_reads, CountedIndex, IndexReadStats};
use super::*;
use relate_names::PropKeyId;

mod aggregate;
mod joint;
mod order;
mod ordered_walk;
mod point;
mod seek;
mod text;

pub(super) use order::RangeIndex;
pub use order::StringIndex;
pub(in crate::graph) use order::{order_key, OrderKey};
pub(crate) use order::{Extremum, SpatialSeek, StringSeek};
#[cfg(test)]
pub(crate) use ordered_walk::WalkOutcome;
pub(crate) use ordered_walk::{OrderedPostedWalk, OrderedWalkStart};
pub(crate) use point::spatial_holds;
pub(super) use point::PointIndex;
pub(crate) use point::NEAREST_MAX_K;
/// Profile-only: the bench harness drives the point backend directly
/// (the R-tree vs. grid comparison of record lives there).
#[cfg(test)]
pub(super) use point::{point_insert, spatial_ids};
pub(crate) use text::trigram_count;
pub(super) use text::GramIndex;

/// The read counters of every declared index, by kind, held across a rebuild
/// ([`Graph::carry_declared_reads`]).
pub(super) struct CarriedReads {
    gram: Vec<((LabelId, PropKeyId), IndexReadStats)>,
    range: Vec<((LabelId, PropKeyId), IndexReadStats)>,
    point: Vec<((LabelId, PropKeyId), IndexReadStats)>,
}

/// The executor-side store one covered pair's index kind keeps: the one
/// mapping from a kind to what its create materializes and its drop retires,
/// so the two per-kind switches cannot drift apart.
#[derive(Clone, Copy)]
enum PairBacking {
    Gram,
    Range,
    Point,
    /// The binary companion (ADR-0424).
    Vector,
}

impl PairBacking {
    /// The backing a covered pair's kind keeps — the one home of the kind
    /// vocabulary's create/retire pairing. `None` for the kinds that cover no
    /// pair; `covered_pairs` never yields those.
    fn of(kind: IndexKindSpec) -> Option<Self> {
        match kind {
            IndexKindSpec::Text => Some(PairBacking::Gram),
            IndexKindSpec::Range => Some(PairBacking::Range),
            IndexKindSpec::Point => Some(PairBacking::Point),
            IndexKindSpec::Vector => Some(PairBacking::Vector),
            IndexKindSpec::Fulltext | IndexKindSpec::Lookup => None,
        }
    }

    /// The read counter of the index this kind keeps over `pair` (ADR-0957);
    /// `None` for a vector index, whose cache answers by scan and has no
    /// per-lookup read, and for a pair not built.
    fn read_stats(
        self,
        graph: &Graph,
        pair: &(relate_names::LabelId, relate_names::PropKeyId),
    ) -> Option<IndexReadStats> {
        match self {
            PairBacking::Gram => pair_stats(&graph.indexes.gram_pairs, pair),
            PairBacking::Range => pair_stats(&graph.indexes.range_pairs, pair),
            PairBacking::Point => pair_stats(&graph.indexes.point_pairs, pair),
            PairBacking::Vector => None,
        }
    }

    /// Build the pair's store now (a `CREATE` or a reopen rebuild). The
    /// vector caches build lazily on the first SEARCH over the pair, so
    /// their create has nothing to post.
    fn materialize(self, graph: &Graph, label: &str, property: &str) {
        match self {
            PairBacking::Gram => graph.materialize_text_index(label, property),
            PairBacking::Range => graph.materialize_range_index(label, property),
            PairBacking::Point => graph.materialize_point_index(label, property),
            PairBacking::Vector => {}
        }
    }

    /// Retire the pair's store with its last covering index. The companion
    /// is keyed on the pair directly, not on the catalog: leaving it would
    /// keep dirty-marking a pair no index reads and hand a re-created index
    /// a slot of the old dimension, which the serve gate declines forever.
    fn retire(self, graph: &Graph, pair: (LabelId, PropKeyId)) {
        match self {
            PairBacking::Gram => {
                graph.indexes.gram_pairs.remove(&pair);
            }
            PairBacking::Range => {
                graph.indexes.range_pairs.remove(&pair);
            }
            PairBacking::Point => {
                graph.indexes.point_pairs.remove(&pair);
            }
            PairBacking::Vector => {
                graph.indexes.caches.vector_companions.remove(&pair);
            }
        }
    }
}

/// One declared index's postings for a `(label, property)` pair. The
/// graph wiring below is written once against this trait.
pub(super) trait DrainState: Default {
    fn dirty_mut(&mut self) -> &mut HashSet<NodeId>;
    /// Post one version's value for `id`. A value of another type posts
    /// nothing.
    fn insert(&mut self, id: NodeId, value: &Value);
    /// Drop every posting of `id`.
    fn remove_node(&mut self, id: NodeId);
    /// Reconcile per-node trust state after a re-post — [`Self::insert`]
    /// sees every version, so a set that must reflect the current
    /// committed value corrects here from the LIVE value: `Some` when
    /// the live version carries the pair's value, `None` when it does
    /// not (the node contributes nothing at the latest state). The
    /// default is nothing to do.
    fn reconcile_live(&mut self, _id: NodeId, _live: Option<&Value>) {}
    /// Finalize a full local build (create, reopen rebuild) before the
    /// pair is published: a seek never observes an unsealed pair. The
    /// default is nothing to do.
    fn seal(&mut self) {}
}

impl Graph {
    /// The read counter of the declared index over one node `(label,
    /// property)` pair, by kind (ADR-0957), or of the fulltext index `name`
    /// (a fulltext index may cover several labels or types, so it is keyed
    /// by name and the other arguments do not apply). `None` when no such
    /// counter is published (a lookup or vector index, a relationship or
    /// composite index, or a pair not built yet): the caller renders the
    /// index as never read.
    pub(crate) fn index_read_stats(
        &self,
        name: &str,
        kind: IndexKindSpec,
        relationship: bool,
        labels: &[String],
        properties: &[String],
    ) -> Option<IndexReadStats> {
        if kind == IndexKindSpec::Fulltext {
            return self.fulltext_read_stats(name);
        }
        // The pair maps are node pairs: a relationship index has no counter
        // here, and must never read a same-named node index's.
        let ([label], [property], false) = (labels, properties, relationship) else {
            return None;
        };
        let pair = (
            self.interner.label_id(label)?,
            self.interner.key_id(property)?,
        );
        PairBacking::of(kind)?.read_stats(self, &pair)
    }

    pub(super) fn declared_dirty(&self, lid: LabelId, kid: PropKeyId, id: NodeId) {
        Self::mark_dirty(&self.indexes.gram_pairs, lid, kid, id);
        Self::mark_dirty(&self.indexes.range_pairs, lid, kid, id);
        Self::mark_dirty(&self.indexes.point_pairs, lid, kid, id);
    }

    fn mark_dirty<St: DrainState, K: Eq + std::hash::Hash + Copy>(
        pairs: &CoreMap<(K, PropKeyId), St>,
        lid: K,
        kid: PropKeyId,
        id: NodeId,
    ) {
        if let Some(mut st) = pairs.get_mut(&(lid, kid)) {
            st.dirty_mut().insert(id);
        }
    }

    /// `(gram entries, dirty ids)` when a text index has materialized this pair.
    #[cfg(test)]
    pub(super) fn gram_pair_state(&self, label: &str, key: &str) -> Option<(usize, usize)> {
        let pk = self.string_pair_id(label, key)?;
        self.indexes
            .gram_pairs
            .get(&pk)
            .map(|st| (st.gram_count(), st.dirty_len()))
    }

    pub(super) fn materialize_detail(&self, detail: &IndexDetailSpec) {
        for (label, property, kind) in detail.covered_pairs() {
            PairBacking::of(kind)
                .expect("covered_pairs yields only kinds with a backing store")
                .materialize(self, label, property);
        }
    }

    pub(super) fn drop_detail(&self, detail: &IndexDetailSpec) {
        let remaining: Vec<IndexDetailSpec> = self
            .theater
            .lock()
            .unwrap()
            .index_details
            .values()
            .cloned()
            .collect();
        // The pairs the catalog still covers, computed once: a pair another
        // index (of the same kind) still covers keeps its postings.
        let surviving: HashSet<(&str, &str, IndexKindSpec)> = remaining
            .iter()
            .flat_map(IndexDetailSpec::covered_pairs)
            .collect();
        for (label, property, kind) in detail.covered_pairs() {
            if surviving.contains(&(label, property, kind)) {
                continue;
            }
            let Some(pk) = self.string_pair_id(label, property) else {
                continue;
            };
            PairBacking::of(kind)
                .expect("covered_pairs yields only kinds with a backing store")
                .retire(self, pk);
        }
    }

    /// Every declared index's counter, taken before a whole-graph index
    /// rebuild clears the pair maps (ADR-0957): the postings are rebuilt, the
    /// history of reads is not, so an aborted write does not zero what an
    /// index has served.
    pub(super) fn carry_declared_reads(&self) -> CarriedReads {
        CarriedReads {
            gram: carry_reads(&self.indexes.gram_pairs),
            range: carry_reads(&self.indexes.range_pairs),
            point: carry_reads(&self.indexes.point_pairs),
        }
    }

    /// Put [`Self::carry_declared_reads`]'s counters back on the rebuilt
    /// pairs; an index the rebuild no longer holds is not restored.
    pub(super) fn restore_declared_reads(&self, carried: CarriedReads) {
        restore_reads(&self.indexes.gram_pairs, carried.gram);
        restore_reads(&self.indexes.range_pairs, carried.range);
        restore_reads(&self.indexes.point_pairs, carried.point);
    }

    pub(super) fn rebuild_declared_indexes(&self) {
        self.indexes.gram_pairs.clear();
        self.indexes.range_pairs.clear();
        self.indexes.point_pairs.clear();
        // One read of the catalog: the postings materialize from it and the
        // fulltext counters reconcile against it.
        let catalog: Vec<(String, IndexDetailSpec)> = self
            .theater
            .lock()
            .unwrap()
            .index_details
            .iter()
            .map(|(name, detail)| (name.clone(), detail.clone()))
            .collect();
        for (_, detail) in &catalog {
            self.materialize_detail(detail);
        }
        self.reconcile_fulltext_reads(&catalog);
    }

    /// Every node RANGE index as `(label, ordered properties)`, read through
    /// the typed catalog details ([`IndexDetailSpec::range_seek_group`]) and
    /// never a re-parse of the rendered `:Label(property)` text: the fact the
    /// plan's `MissingIndex` notification and its seek line test against. A
    /// composite index is one entry; a relationship index has none.
    pub fn range_indexed_node_groups(&self) -> Vec<RangeIndexGroup> {
        self.theater
            .lock()
            .unwrap()
            .index_details
            .values()
            .filter_map(IndexDetailSpec::range_seek_group)
            .map(|(label, props)| RangeIndexGroup::new(label, props))
            .collect()
    }

    fn intern_pair(&self, label: &str, key: &str) -> (LabelId, PropKeyId) {
        (
            self.interner.intern_label(label),
            self.interner.intern_key(key),
        )
    }

    /// `key`'s interned id and the labels among `labels` whose pair for it
    /// exists in `pairs`. `None` when none do (the seek must scan). An empty
    /// pattern label list cannot be served: an index on one label would miss
    /// the others.
    fn indexed_labels<St>(
        &self,
        labels: &[String],
        key: &str,
        pairs: &CoreMap<(LabelId, PropKeyId), St>,
    ) -> Option<(PropKeyId, Vec<LabelId>)> {
        if labels.is_empty() {
            return None;
        }
        let kid = self.interner.key_id(key)?;
        let ids: Vec<LabelId> = labels
            .iter()
            .filter_map(|l| self.interner.label_id(l))
            .filter(|lid| pairs.contains_key(&(*lid, kid)))
            .collect();
        (!ids.is_empty()).then_some((kid, ids))
    }

    /// Feed one node to a pair's [`DrainState`]: drop its earlier
    /// postings (a no-op on a freshly built pair), post every version's
    /// value (the superset contract, ADR-0018), and reconcile the
    /// per-node trust state from the LIVE value the same pass visits —
    /// or from its absence, when no live version carries the pair's
    /// value. The ordered protocol every build and drain path keeps, in
    /// its one home, so a new path cannot post without the reconcile
    /// that keeps the range index's trust marks honest.
    pub(super) fn post_pair_node<St: DrainState>(
        &self,
        st: &mut St,
        id: NodeId,
        lid: LabelId,
        kid: PropKeyId,
    ) {
        st.remove_node(id);
        // The reconcile runs inside the walk (the value reference cannot
        // leave it — the walk's closure is higher-ranked over the value
        // borrow), tracked by a seen flag rather than a held `Option`.
        // Exactly one version is THE live one (the walk's newest-
        // open-ended rule), so exactly one reconcile call decides the
        // marks.
        let mut live_seen = false;
        self.for_each_node_pair_value(id, lid, kid, |value, version| {
            st.insert(id, value);
            if version == PairVersion::Live {
                live_seen = true;
                st.reconcile_live(id, Some(value));
            }
        });
        if !live_seen {
            st.reconcile_live(id, None);
        }
    }

    /// Build one pair from every version of every node in the label index
    /// (a superset; the seek re-checks the snapshot, ADR-0018).
    fn materialize_pair<St: DrainState>(
        &self,
        pairs: &CoreMap<(LabelId, PropKeyId), St>,
        label: &str,
        property: &str,
    ) {
        let (lid, kid) = self.intern_pair(label, property);
        let mut st = St::default();
        for id in self.pair_candidate_ids(lid) {
            self.post_pair_node(&mut st, id, lid, kid);
        }
        // Sealed before publish: a concurrent seek either sees the fully
        // built pair or none of it.
        st.seal();
        pairs.insert((lid, kid), st);
    }

    pub(super) fn materialize_text_index(&self, label: &str, property: &str) {
        self.materialize_pair(&self.indexes.gram_pairs, label, property);
    }

    pub(super) fn materialize_range_index(&self, label: &str, property: &str) {
        self.materialize_pair(&self.indexes.range_pairs, label, property);
    }

    pub(super) fn materialize_point_index(&self, label: &str, property: &str) {
        self.materialize_pair(&self.indexes.point_pairs, label, property);
    }

    /// Repost every dirty node of one pair. The write guard is held across
    /// the whole drain, so a concurrent `declared_dirty` lands either before
    /// the take (reposted here) or after it (kept for the next drain).
    /// Drains the pair's dirty postings and reports whether the pair
    /// exists — the one presence spelling, so a caller asking "is this
    /// pair declared, and current?" never restates the guard beside it.
    fn drain_pair<St: DrainState>(
        &self,
        pairs: &CoreMap<(LabelId, PropKeyId), St>,
        lid: LabelId,
        kid: PropKeyId,
    ) -> bool {
        let Some(mut st) = pairs.get_mut(&(lid, kid)) else {
            return false;
        };
        let ids = std::mem::take(st.dirty_mut());
        for id in ids {
            self.post_pair_node(&mut *st, id, lid, kid);
        }
        true
    }
}

/// Intersect `next` into the accumulator: the first set becomes the
/// accumulator, every later one narrows it. The canonical accumulator fold
/// for every multi-set seek (declared indexes and equality lookups).
pub(super) fn intersect_acc(acc: &mut Option<HashSet<NodeId>>, next: HashSet<NodeId>) {
    *acc = Some(match acc.take() {
        None => next,
        Some(prev) => prev.intersection(&next).copied().collect(),
    });
}

/// Per-kind byte estimate of the lazily built declared index pairs — the
/// research-gated census harness's view (ADR-0476 quarantine). Only
/// the order/by-node arms are counted; the eq-only fallback arms are not.
/// [`Self::text_bytes`] and [`Self::point_bytes`] are per-posting
/// estimates (no byte walk); every printed census row is one of these
/// fields.
#[cfg(feature = "research")]
#[derive(Debug, Default, Clone)]
pub struct DeclaredCensus {
    pub range_pairs: usize,
    pub range_order_keys: u64,
    pub range_posted_ids: u64,
    pub range_bytes: u64,
    pub text_pairs: usize,
    pub text_grams: u64,
    /// 8 bytes per gram posting.
    pub text_bytes: u64,
    pub point_pairs: usize,
    pub point_entries: u64,
    /// 40 bytes per posted point.
    pub point_bytes: u64,
}

impl Graph {
    #[cfg(feature = "research")]
    pub(super) fn declared_index_census(&self) -> DeclaredCensus {
        use std::mem::size_of;

        use crate::memory::{hashset_i64_bytes, vec_heap, OVERHEAD_MAP_ENTRY, OVERHEAD_POSTING};

        let mut c = DeclaredCensus::default();
        for pair in self.indexes.range_pairs.iter() {
            c.range_pairs += 1;
            let st = pair.value();
            for (key, postings) in &st.order {
                c.range_order_keys += 1;
                c.range_bytes += size_of::<order::OrderKey>() as u64
                    + size_of::<order::Postings>() as u64
                    + OVERHEAD_MAP_ENTRY;
                if matches!(key, order::OrderKey::Duration(_)) {
                    c.range_bytes += size_of::<(i64, i64, i128)>() as u64;
                }
                match postings {
                    order::Postings::One(_) => c.range_posted_ids += 1,
                    order::Postings::Many(ids) => {
                        c.range_posted_ids += ids.len() as u64;
                        c.range_bytes +=
                            vec_heap(ids.capacity(), size_of::<relate_core::NodeId>() as u64);
                    }
                }
            }
            for keys in st.by_node.values() {
                c.range_bytes +=
                    OVERHEAD_MAP_ENTRY + size_of::<order::RevKeys<order::OrderKey>>() as u64;
                match keys {
                    order::RevKeys::One(key) => {
                        if matches!(key, order::OrderKey::Duration(_)) {
                            c.range_bytes += size_of::<(i64, i64, i128)>() as u64;
                        }
                    }
                    order::RevKeys::Many(keys) => {
                        c.range_bytes += vec_heap(keys.len(), size_of::<order::OrderKey>() as u64);
                        for key in keys {
                            if matches!(key, order::OrderKey::Duration(_)) {
                                c.range_bytes += size_of::<(i64, i64, i128)>() as u64;
                            }
                        }
                    }
                }
            }
            // The per-id sets are charged by element count: the transient
            // dirty queue, and the retained `unbounded` temporals and
            // `unposted` NaN values — small next to the postings above.
            c.range_bytes +=
                hashset_i64_bytes(st.dirty.len() + st.unbounded.len() + st.unposted.len());
        }
        for pair in self.indexes.gram_pairs.iter() {
            c.text_pairs += 1;
            let grams = pair.value().gram_count() as u64;
            c.text_grams += grams;
            c.text_bytes += grams * OVERHEAD_POSTING;
        }
        for pair in self.indexes.point_pairs.iter() {
            c.point_pairs += 1;
            let entries = pair.value().pt_count() as u64;
            c.point_entries += entries;
            c.point_bytes += entries * 40;
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_remove_drops_only_that_node() {
        let mut st = RangeIndex::default();
        order::insert_order(&mut st, &Value::Int(1), 10);
        order::insert_order(&mut st, &Value::Int(2), 11);
        order::order_remove_node(&mut st, 10);
        assert!(!st
            .order
            .contains_key(&order::order_key(&Value::Int(1)).unwrap()));
        assert!(st
            .order
            .get(&order::order_key(&Value::Int(2)).unwrap())
            .unwrap()
            .contains(11));
    }

    #[test]
    fn string_order_key_shares_the_value_payload() {
        let payload: Arc<str> = "Ada".into();
        let value = Value::String(Arc::clone(&payload));
        let mut st = RangeIndex::default();
        order::insert_order(&mut st, &value, 10);
        order::insert_order(&mut st, &Value::String("Bob".into()), 11);
        let posted = st.by_node[&10].first().unwrap();
        assert!(matches!(posted, order::OrderKey::String(s) if Arc::ptr_eq(s, &payload)));
        assert!(st
            .order
            .keys()
            .any(|k| matches!(k, order::OrderKey::String(s) if Arc::ptr_eq(s, &payload))));
        assert_eq!(order::prefix_ids(&st.order, "A"), HashSet::from([10]));
    }

    #[test]
    fn gram_remove_drops_only_that_node() {
        let mut st = GramIndex::default();
        text::gram_insert(&mut st, &Arc::from("abc"), 10);
        text::gram_insert(&mut st, &Arc::from("zzz"), 11);
        text::gram_remove_node(&mut st, 10);
        assert!(!st.any_gram_holds(10));
        assert!(st.any_gram_holds(11));
    }

    /// `finish_ids` re-checks posted candidates on the raw version (LABS-853):
    /// a tombstoned node, one missing a pattern label, and one whose visible
    /// value fails the seek are each dropped exactly as the eager `node_at`
    /// re-check dropped them — compared against that oracle at both
    /// snapshots.
    #[test]
    fn finish_ids_filters_like_the_eager_node_at_recheck() {
        let g = Graph::default();
        let node = |labels: &[&str], x: i64| {
            g.create_node(
                labels.iter().map(|l| l.to_string()).collect(),
                BTreeMap::from([("x".into(), Value::Int(x))]),
            )
            .unwrap()
        };
        g.begin_write().unwrap();
        let kept = node(&["N", "M"], 5);
        let dead = node(&["N", "M"], 6);
        let unlabeled = node(&["N"], 7);
        let failing = node(&["N", "M"], 8);
        g.commit_write();
        g.materialize_range_index("N", "x");
        let _pin = g.pin_now().unwrap();
        let before = g.commit_ts();
        g.begin_write().unwrap();
        g.delete_node(dead, true).unwrap();
        g.set_property_node(failing, "x", Value::Int(0)).unwrap();
        g.commit_write();
        let after = g.commit_ts();

        let op = crate::eval::ordering_operator(relate_ir::BinaryOp::Gt).unwrap();
        let bound = Value::Int(1);
        let seek = RangeSeek::from_ordering(op, bound.clone());
        let labels = vec!["N".to_string(), "M".to_string()];
        let eager = |ts: u64| {
            let mut ids: Vec<_> = [kept, dead, unlabeled, failing]
                .into_iter()
                .filter(|id| {
                    g.node_at(*id, ts).is_some_and(|n| {
                        Graph::node_carries_labels(&n, &labels)
                            && n.properties()
                                .get("x")
                                .is_some_and(|v| super::range_seek::cmp_holds(v, op, &bound))
                    })
                })
                .collect();
            ids.sort();
            ids
        };
        let lazy = |ts: u64| g.lookup_range_seek(&labels, "x", &seek, ts).unwrap();

        assert_eq!(lazy(before), vec![kept, dead, failing]);
        assert_eq!(lazy(before), eager(before));
        assert_eq!(lazy(after), vec![kept]);
        assert_eq!(lazy(after), eager(after));
        // A pattern label the interner never saw is carried by no node.
        let ghost = vec!["N".to_string(), "Ghost".to_string()];
        assert_eq!(g.lookup_range_seek(&ghost, "x", &seek, after), Some(vec![]));
    }

    #[test]
    fn drop_readonly_reverse_maps_clears_range_and_text_reverse_maps() {
        let g = Graph::default();
        g.begin_write().unwrap();
        let id = g
            .create_node(
                vec!["Person".into()],
                std::collections::BTreeMap::from([
                    ("name".into(), Value::String("alice".into())),
                    ("tags".into(), Value::List(vec![Value::Int(1)].into())),
                ]),
            )
            .unwrap();
        g.commit_write();
        g.materialize_range_index("Person", "name");
        g.materialize_range_index("Person", "tags");
        g.materialize_text_index("Person", "name");

        let name_pair = g.intern_pair("Person", "name");
        let tags_pair = g.intern_pair("Person", "tags");
        assert!(!g
            .indexes
            .range_pairs
            .get(&name_pair)
            .unwrap()
            .by_node
            .is_empty());
        assert!(!g
            .indexes
            .range_pairs
            .get(&tags_pair)
            .unwrap()
            .eq_by_node
            .is_empty());
        assert!(!g
            .indexes
            .gram_pairs
            .get(&name_pair)
            .unwrap()
            .by_node
            .is_empty());

        g.drop_readonly_reverse_maps();

        for entry in g.indexes.range_pairs.iter() {
            assert!(entry.value().by_node.is_empty());
            assert_eq!(entry.value().by_node.capacity(), 0);
            assert!(entry.value().eq_by_node.is_empty());
            assert_eq!(entry.value().eq_by_node.capacity(), 0);
        }
        for entry in g.indexes.gram_pairs.iter() {
            assert!(entry.value().by_node.is_empty());
            assert_eq!(entry.value().by_node.capacity(), 0);
        }
        let ts = g.commit_ts();
        let seek = RangeSeek::from_ordering(
            crate::eval::ordering_operator(relate_ir::BinaryOp::Gte).unwrap(),
            Value::String("a".into()),
        );
        assert_eq!(
            g.lookup_range_seek(&["Person".to_string()], "name", &seek, ts),
            Some(vec![id])
        );
        assert_eq!(
            g.lookup_text_contains(&["Person".to_string()], "name", "lic", ts),
            Some(vec![id])
        );
    }
}

/// One node RANGE index: its label and ordered properties. A composite index
/// is one group of several properties, not several single-property indexes —
/// the store-catalog fact the plan's seek line and `MissingIndex`
/// notification read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeIndexGroup {
    pub label: String,
    pub properties: Vec<String>,
}

impl RangeIndexGroup {
    /// The one construction: `label` and `properties` in index order.
    pub fn new<S: AsRef<str>>(label: &str, properties: impl IntoIterator<Item = S>) -> Self {
        Self {
            label: label.to_string(),
            properties: properties
                .into_iter()
                .map(|p| p.as_ref().to_string())
                .collect(),
        }
    }
}
