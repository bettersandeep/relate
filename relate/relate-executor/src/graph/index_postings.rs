//! The lazy equality/string postings engine (ADR-0063, ADR-0185): the pair
//! build-and-drain, the per-value postings, and the dirty-mark read seam.
//! A sibling of `index.rs` (the `degree_stats` family precedent), so the
//! parent keeps the index state, the apply seams, and the rebuild
//! orchestration.

use super::declared::DrainState;
use super::index::{BuiltPropPair, PropPairIndex};
use super::pair_postings::PRESIZE_PREFIX;
use super::recheck::RecheckSpec;
use super::*;
use relate_names::PropKeyId;

use crate::group_key::identity_narrower_than_eq;
use crate::hash_seed::seeded_set;

/// How a keyed equality lookup is answered (ADR-0614): a declared
/// RANGE pair (ordered postings, no lazy build) always wins; else the
/// lazy equality postings when the values pass the decline predicate;
/// else the scan. The one three-way decision the id seek, the
/// cardinality, the keyed-lookup arm, and the overlay's scratch-mode
/// flag all read — precedence and the decline in one place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::graph) enum EqualityRoute {
    /// A declared RANGE pair covers the sought key(s).
    Declared,
    /// No declared pair; the values pass the decline predicate.
    Postings,
    /// Neither: the caller scans (ADR-0614's decline).
    Scan,
}

impl EqualityRoute {
    /// Precedence order shared by every equality route decider (ADR-0614):
    /// declared range index first, else lazy postings, else scan.
    pub(in crate::graph) fn choose(declared: bool, postings: bool) -> Self {
        if declared {
            Self::Declared
        } else if postings {
            Self::Postings
        } else {
            Self::Scan
        }
    }
}

/// One walked version's recency — the live/superseded distinction the
/// pair walk hands its consumer alongside the value: named, not a
/// positional `bool` (the `Extremum` precedent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PairVersion {
    /// The newest version with no `xmax` — the current committed value.
    Live,
    /// A version an older statement snapshot may still see.
    Superseded,
}

impl PairVersion {
    /// The classification at one walk position, against
    /// [`Chain::live_index`]'s position — stated once for the pair walk.
    fn at(idx: usize, live_at: Option<usize>) -> Self {
        if Some(idx) == live_at {
            PairVersion::Live
        } else {
            PairVersion::Superseded
        }
    }
}

fn feed_sorted(mut ids: Vec<i64>, st: &mut BuiltPropPair, feed: &impl Fn(i64, &mut BuiltPropPair)) {
    ids.sort_unstable();
    feed_ascending(&ids, st, feed);
}

fn feed_ascending(ids: &[i64], st: &mut BuiltPropPair, feed: &impl Fn(i64, &mut BuiltPropPair)) {
    for &id in ids {
        feed(id, st);
    }
}

fn feed_build(
    mut ids: Vec<i64>,
    st: &mut BuiltPropPair,
    feed: &impl Fn(i64, &mut BuiltPropPair),
    distinct: Option<u64>,
) {
    ids.sort_unstable();
    let total = ids.len();
    let (head, tail) = ids.split_at(PRESIZE_PREFIX.min(total));
    feed_ascending(head, st, feed);
    st.postings.presize(head.len(), total, distinct);
    feed_ascending(tail, st, feed);
}

impl Graph {
    /// `(label, key)` strings → interned pair key, honouring the `*`
    /// any-label bucket. `None` when either side was never interned.
    pub(super) fn string_pair_id(&self, label: &str, key: &str) -> Option<(LabelId, PropKeyId)> {
        let lid = if label == "*" {
            self.indexes.star_label_id
        } else {
            self.interner.label_id(label)?
        };
        let kid = self.interner.key_id(key)?;
        Some((lid, kid))
    }

    /// Build the pair from `candidates` on first use, drain the ids written
    /// since it was last current, and hand it to `read` while its guard is
    /// held (ADR-0063, ADR-0185). A built pair with an empty dirty set takes
    /// a shared read guard (`pairs.get`) so concurrent read-only seeks do not
    /// serialize on the shard lock; missing, unbuilt, or dirty pairs fall
    /// back to the write guard (`pairs.entry`). The one committed-side pair
    /// engine for nodes and relationships: the entity seam is the three
    /// closures — `candidates` lists the pair's ids (the label index, or
    /// the whole `rels` map), `feed` posts one candidate's every version
    /// and, where the pair kind keeps a trust mark, reconciles it from the
    /// live version, and `read` consumes the pair under its guard. The two
    /// adapters are `with_prop_pair` (nodes: the label-plus-property walk,
    /// the live-reconciled mark) and `with_rel_prop_pair` (relationships:
    /// the type-plus-payload walk, post-only — its pairs carry no mark).
    ///
    /// Lock order: the pair's write guard is held across the build and the
    /// drain, which take `label_index`, `nodes` or `rels` read guards.
    /// `index_add`/`rel_index_add` take the same guard in the reverse
    /// order: they dirty-mark the pair after the installed version's
    /// `nodes`/`rels` guard is released. Holding the pair guard is what
    /// keeps a concurrent commit's entity out of the gap between the
    /// build's candidate copy and `built = true`: the write side waits,
    /// then finds the pair built and dirty-marks it. The inversion cannot
    /// deadlock while both sides take `nodes`/`rels` as readers: dashmap
    /// 6's shard lock blocks a reader only while a writer holds the shard,
    /// not while one waits, and no `nodes`/`rels` writer waits for a pair
    /// guard while it holds its shard. The `relate` tests
    /// `uniqueness_probes_in_a_transaction_complete_beside_concurrent_commits`
    /// and its relationship twin drive both sides at once.
    pub(super) fn with_pair<R, K: Eq + std::hash::Hash + Copy>(
        &self,
        pairs: &CoreMap<(K, PropKeyId), PropPairIndex>,
        pair: (K, PropKeyId),
        candidates: impl Fn() -> Vec<i64>,
        feed: impl Fn(i64, &mut BuiltPropPair),
        distinct: impl FnOnce() -> Option<u64>,
        read: impl FnOnce(&BuiltPropPair) -> R,
    ) -> R {
        if let Some(entry) = pairs.get(&pair) {
            if let PropPairIndex::Built(built) = &*entry {
                if built.dirty.is_empty() {
                    return read(built);
                }
            }
        }
        let mut entry = pairs.entry(pair).or_default();
        match &mut *entry {
            PropPairIndex::Built(built) => {
                if !built.dirty.is_empty() {
                    let ids: Vec<i64> = std::mem::take(&mut built.dirty).into_iter().collect();
                    feed_sorted(ids, built, &feed);
                }
                read(built)
            }
            slot @ PropPairIndex::Unbuilt => {
                let mut built = BuiltPropPair::default();
                feed_build(candidates(), &mut built, &feed, distinct());
                built.postings.shrink_to_fit();
                let result = read(&built);
                *slot = PropPairIndex::Built(Box::new(built));
                result
            }
        }
    }

    /// Prune `id` from the built pairs of `pairs` (ADR-0063, ADR-0185): for
    /// every (class, key, value) triple a dead version carried that no
    /// remaining version carries, remove `id` from that pair's bucket. Lazy
    /// postings: only built pairs; unbuilt pairs have no stale ids to
    /// remove. The one prune for nodes and relationships; each side's
    /// `triples` closure enumerates its versions' (class, key, value key)
    /// triples.
    pub(super) fn drop_unused_pairs<V, K: Eq + std::hash::Hash + Copy>(
        pairs: &CoreMap<(K, PropKeyId), PropPairIndex>,
        id: i64,
        dead: &[V],
        remaining: &[V],
        triples: impl Fn(&V, &mut dyn FnMut(K, PropKeyId, GroupKey)),
    ) {
        let mut keep = seeded_set();
        for v in remaining {
            triples(v, &mut |class, kid, gk| {
                keep.insert((class, kid, gk));
            });
        }
        for v in dead {
            triples(v, &mut |class, kid, gk| {
                if keep.contains(&(class, kid, gk.clone())) {
                    return;
                }
                if let Some(mut st) = pairs.get_mut(&(class, kid)) {
                    if let Some(built) = st.built_mut() {
                        built.postings.unpost(&gk, id);
                    }
                }
            });
        }
    }

    /// Whether `(lid, kid)` has an equality pair an earlier seek already
    /// built — the lazy pair's own one answer for its readiness, so a
    /// reader outside this module never reaches into the pair map to ask.
    pub(super) fn prop_pair_built(&self, pair: (LabelId, PropKeyId)) -> bool {
        self.indexes
            .prop_pairs
            .get(&pair)
            .is_some_and(|st| st.is_built())
    }

    /// Build `(label_id, key_id)` from the label index on first use, drain
    /// the ids written since the pair was last current, and hand the pair to
    /// `read` while its write guard is held (ADR-0063) — the node adapter of
    /// [`Self::with_pair`], whose lock order applies here. `equality_postings`
    /// and `equality_postings_len` both read through this, so a bucket's
    /// contents and its size cannot drift.
    pub(super) fn with_prop_pair<R>(
        &self,
        lid: LabelId,
        kid: PropKeyId,
        read: impl FnOnce(&BuiltPropPair) -> R,
    ) -> R {
        self.with_pair(
            &self.indexes.prop_pairs,
            (lid, kid),
            || self.pair_candidate_ids(lid),
            // The node pairs' feed is the declared pairs' one protocol
            // (`post_pair_node`): post every version, and on THE live
            // version restate `unposted` from it alone — a superseded NaN
            // must not poison the pair, the live NaN still declines, and a
            // live version carrying no value clears whatever a stale one
            // marked.
            |id, st| self.post_pair_node(st, id, lid, kid),
            || self.published_distinct(lid, kid),
            read,
        )
    }

    /// The guard preamble `equality_postings` and `equality_postings_len`
    /// share: the interned `(label, key)` pair plus `value`'s
    /// property-index key. `None` when the label or key was never interned
    /// or `value` contains a NaN.
    fn equality_pair_key(
        &self,
        label: &str,
        key: &str,
        value: &Value,
    ) -> Option<(LabelId, PropKeyId, GroupKey)> {
        let gk = GroupKey::for_property_index(value)?;
        let (lid, kid) = self.string_pair_id(label, key)?;
        Some((lid, kid, gk))
    }

    /// Equality postings for `(label, key) = value` from the lazily built
    /// pair (ADR-0063 superset: every version of every candidate), for the
    /// constraint uniqueness probe (ADR-0172 §3). Unlike `lookup_nodes_at`
    /// it does not require a range index on the pair: a node constraint's
    /// backing index materializes seek postings (LABS-328), but relationship
    /// constraints have no backing-index postings at all, so this lazy pair
    /// is the one probe both entity kinds share. Empty when the label or key
    /// was never interned or `value` contains a NaN. Callers re-verify every
    /// id.
    pub(crate) fn equality_postings(&self, label: &str, key: &str, value: &Value) -> Vec<NodeId> {
        let Some((lid, kid, gk)) = self.equality_pair_key(label, key, value) else {
            return Vec::new();
        };
        self.with_prop_pair(lid, kid, |st| st.postings.ids(&gk).to_vec())
    }

    /// The size of the `(label, key) = value` equality bucket from the same
    /// lazily built pair `equality_postings` reads, counted in place
    /// (ADR-0184). Empty when the label or key was never interned or
    /// `value` contains a NaN.
    pub(crate) fn equality_postings_len(&self, label: &str, key: &str, value: &Value) -> usize {
        let Some((lid, kid, gk)) = self.equality_pair_key(label, key, value) else {
            return 0;
        };
        self.with_prop_pair(lid, kid, |st| st.postings.ids(&gk).len())
    }

    /// Whether the lazy equality postings can answer a keyed equality
    /// lookup's values — a pattern map's or an `IN` list's (ADR-0614):
    /// no value's identity is narrower than its `=` class — a named-zone
    /// datetime, bare or nested, whose DST fall-back halves are `=`-equal
    /// but key apart, so an identity bucket would miss a partner the scan
    /// finds. The route deciders ([`Self::map_equality_route`],
    /// [`Self::values_equality_route`]) read this one predicate, so
    /// every route declines the same values by construction.
    /// Emptiness is each caller's own invariant — the map form always
    /// carries a first entry, and an empty `IN` list is the serve's
    /// empty answer — so the predicate states only what it decides. A
    /// NaN has no property-index key at all: the serve answers it
    /// empty (a NaN equals nothing), never by decline.
    pub(in crate::graph) fn values_postings_serve<'a>(
        values: impl IntoIterator<Item = &'a Value>,
    ) -> bool {
        !values.into_iter().any(identity_narrower_than_eq)
    }

    /// Whether an equality lookup can be answered from the lazy postings
    /// (ADR-0614): the labels are non-empty (the pair engine keys on
    /// interned labels; the label-less shape scans), and no sought value
    /// has an identity narrower than its `=` class.
    pub(in crate::graph) fn equality_postings_serve<'a>(
        labels: &[String],
        values: impl IntoIterator<Item = &'a Value>,
    ) -> bool {
        !labels.is_empty() && Self::values_postings_serve(values)
    }

    /// The route for a keyed equality lookup over a property map
    /// (ADR-0614). The map form's own invariant is a non-empty map —
    /// an empty one has no pair to seek and never routes to the
    /// postings. Read by the keyed-lookup arm
    /// (`Graph::node_candidates`) and the overlay's scratch-mode
    /// decision (`Graph::equality_served_by_index`).
    pub(in crate::graph) fn map_equality_route(
        &self,
        labels: &[String],
        props: &BTreeMap<String, Value>,
    ) -> EqualityRoute {
        EqualityRoute::choose(
            self.range_serves_equality(labels, props),
            !props.is_empty() && Self::equality_postings_serve(labels, props.values()),
        )
    }

    /// The route for a single-key `=`/`IN` seek (ADR-0614). Read by the
    /// WHERE-form id seek; the cardinality's postings arm is `None`
    /// (ADR-0614 §6: the lazy bucket has no count-without-build).
    pub(in crate::graph) fn values_equality_route(
        &self,
        labels: &[String],
        key: &str,
        values: &[Value],
    ) -> EqualityRoute {
        EqualityRoute::choose(
            self.range_serves_key(labels, key),
            Self::equality_postings_serve(labels, values),
        )
    }

    /// Whether the lazy pair a Postings-route serve of `(labels, key)`
    /// would stream is already built — the warm/cold fact ADR-0665's
    /// store ordering reads: the pre-built store side-file preempts a
    /// COLD pair (the one-time O(label) build is the cost the store
    /// avoids), but a WARM pair's probe is cheaper than the side-file
    /// seek, so the engine arm keeps it. An uninterned pair is cold by
    /// definition (nothing answers either way).
    pub(in crate::graph) fn postings_pair_ready(&self, labels: &[String], key: &str) -> bool {
        self.smallest_serve_pair(labels, key)
            .is_some_and(|pair| self.prop_pair_built(pair))
    }

    /// The interned `(label, key)` pair a postings serve streams: the
    /// first property (a `BTreeMap`, so the choice is deterministic),
    /// on the pattern label with the smallest label-index bucket — the
    /// one shared shortest-bucket choice the scan tail also reads
    /// ([`Graph::smallest_interned_bucket`]), fail-closed on an
    /// uninterned label or key alike: no node carries either, so the
    /// serve answers empty, exactly what a scan against no bucket finds.
    fn smallest_serve_pair(&self, labels: &[String], key: &str) -> Option<(LabelId, PropKeyId)> {
        let kid = self.interner.key_id(key)?;
        let lid = self.smallest_interned_bucket(labels)?;
        Some((lid, kid))
    }

    /// The keyed lookup `labels × props` served from the lazy equality
    /// postings (ADR-0614) — call on [`EqualityRoute::Postings`]; the
    /// route owns the decline. The identity bucket of the smallest
    /// interned `(label, key)` pair, streamed under the pair's guard
    /// (the lock order the declared arm's capped serve already uses)
    /// through the shared re-check walk, so the capped path never
    /// materializes the id set — the ADR-0063 superset contract, a
    /// stale posting costs a read, never a wrong answer. With `cap`
    /// the walk stops at the first `cap + 1` matches
    /// ([`Graph::lookup_nodes_upto_at`]'s contract). A value with no
    /// property-index key (a NaN) or an uninterned name matches
    /// nothing: the empty answer, as the scan would give.
    pub(in crate::graph) fn equality_postings_upto(
        &self,
        labels: &[String],
        props: &BTreeMap<String, Value>,
        ts: u64,
        cap: Option<usize>,
    ) -> Vec<NodeId> {
        // The map form's own invariant: a keyed lookup carries a first
        // entry to seek (the route never sends an empty map here).
        let Some((key, value)) = props.first_key_value() else {
            return Vec::new();
        };
        let Some(gk) = GroupKey::for_equality_probe(value) else {
            return Vec::new();
        };
        let Some((lid, kid)) = self.smallest_serve_pair(labels, key) else {
            return Vec::new();
        };
        let mut walk = RecheckSpec {
            labels,
            props,
            ts,
            cap,
        }
        .walk(self);
        self.postings_equality_each(lid, kid, &gk, |id| walk.visit(id));
        walk.finish()
    }

    /// Visit each candidate id in `(lid, kid)`'s lazy equality posting bucket
    /// for `gk`, stopping early when `visit` returns `Break(())`.
    pub(super) fn postings_equality_each(
        &self,
        lid: LabelId,
        kid: PropKeyId,
        gk: &GroupKey,
        mut visit: impl FnMut(NodeId) -> std::ops::ControlFlow<()>,
    ) {
        self.with_prop_pair(lid, kid, |st| {
            for &id in st.postings.ids(gk) {
                if visit(id).is_break() {
                    break;
                }
            }
        });
    }

    /// The single-key `=`/`IN` serve from the lazy equality postings
    /// (ADR-0614) — call on [`EqualityRoute::Postings`]; the route owns
    /// the decline. Each value's identity bucket on the smallest
    /// interned `(label, key)` pair, unioned, then re-verified through
    /// the declared seek family's snapshot filter — so a WHERE-form
    /// runtime seek answers exactly what the declared index's equality
    /// serve would. A NaN value contributes nothing (it equals
    /// nothing); an uninterned name answers empty.
    pub(in crate::graph) fn equality_postings_values(
        &self,
        labels: &[String],
        key: &str,
        values: &super::EqualityValues,
        ts: u64,
    ) -> Vec<NodeId> {
        let keys: Vec<GroupKey> = values.posted_keys().collect();
        if keys.is_empty() {
            return Vec::new();
        }
        let Some((lid, kid)) = self.smallest_serve_pair(labels, key) else {
            return Vec::new();
        };
        let mut acc: HashSet<NodeId> = HashSet::new();
        self.with_prop_pair(lid, kid, |st| {
            for gk in &keys {
                acc.extend(st.postings.ids(gk));
            }
        });
        self.finish_ids(acc, labels, key, ts, |v| values.matches(v))
    }

    /// Candidate ids of a `(label, key)` pair: the label index (the
    /// canonical bucket copy, uncapped), or every node for the `*`
    /// bucket.
    pub(super) fn pair_candidate_ids(&self, lid: LabelId) -> Vec<NodeId> {
        if lid == self.indexes.star_label_id {
            return self.nodes.keys();
        }
        self.label_index_copy(lid, usize::MAX).0
    }

    /// The value of `kid` on every version of `id` that carries `lid` (any
    /// label for the `*` bucket), each handed to `f` with whether it is
    /// THE live version (the newest with no `xmax`, [`Chain::live`]'s
    /// rule — a shadowed open-ended version is superseded).
    /// Every pair build and drain walks versions here, so all declared
    /// and equality postings share one superset contract (ADR-0018): the
    /// seek re-checks the snapshot. The [`PairVersion`] flag is the one
    /// pass's way out for per-node trust state that must reflect the
    /// current committed value (the range index's `unposted`): a second
    /// nodes-map read to recover it would walk what this already visited.
    pub(super) fn for_each_node_pair_value(
        &self,
        id: NodeId,
        lid: LabelId,
        kid: PropKeyId,
        mut f: impl FnMut(&Value, PairVersion),
    ) {
        let Some(vers) = self.nodes.get(&id) else {
            return;
        };
        let star = lid == self.indexes.star_label_id;
        // THE live version is the newest open-ended one —
        // [`Chain::live_index`]'s one statement of the rule, consulted
        // by position so the walk keeps its oldest-to-newest order: the
        // point drain's per-id posting is last-writer-wins, so a value
        // posted by a superseded version must not come after the live
        // one's.
        let live_at = vers.live_index();
        for (idx, v) in vers.iter().enumerate() {
            if !star && !v.live.has_label(&self.interner, lid) {
                continue;
            }
            if let Some(val) = v.live.props.view().get(kid) {
                f(&val.to_owned(), PairVersion::at(idx, live_at));
            }
        }
    }
}

/// The equality pair as a [`DrainState`], so the node feed runs the one
/// post/reconcile protocol (`Graph::post_pair_node`) the declared pairs
/// run. Its posting policy is the lazy superset: `remove_node` does not
/// unpost (stale versions' buckets are pruned by `drop_unused_pairs`),
/// it only drops the trust mark the reconcile restates.
impl DrainState for BuiltPropPair {
    fn dirty_is_empty(&self) -> bool {
        self.dirty.is_empty()
    }
    fn dirty_mut(&mut self) -> &mut HashSet<NodeId> {
        &mut self.dirty
    }
    fn insert(&mut self, id: NodeId, value: &Value) {
        if let Some(gk) = GroupKey::for_property_index(value) {
            self.postings.post(&gk, id);
        }
    }
    fn remove_node(&mut self, id: NodeId) {
        self.unposted.clear(id);
    }
    fn reconcile_live(&mut self, id: NodeId, live: Option<&Value>) {
        let unpostable = live.is_some_and(|v| GroupKey::for_property_index(v).is_none());
        self.unposted.restate(id, unpostable);
    }
}

#[cfg(test)]
mod tests;
