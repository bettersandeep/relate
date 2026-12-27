use relate_ir::BinaryOp;
use relate_names::PropKeyId;

#[cfg(feature = "test-hooks")]
use super::build_counter::BuildCounter;
use super::*;

#[derive(Debug, Default)]
pub(super) struct BuiltPropPair {
    /// Property value → ids that have carried it for this pair.
    pub(super) postings: super::pair_postings::PairPostings,
    /// Ids whose **current** version carries a value the pair cannot post
    /// (a NaN, alone or inside a list or map). A walk of `postings` misses
    /// them, so the aggregate reads decline while this is non-empty;
    /// seeks are unaffected (a NaN equals nothing). Pruned on the
    /// remove-then-post drain, so an overwrite with a postable value
    /// stops declining.
    pub(super) unposted: super::unposted::UnpostedMark,
    /// Ids written since `postings` was last brought current for this pair.
    pub(super) dirty: HashSet<NodeId>,
}

/// Lazily materialized equality postings for one `(class, key)` pair
/// (ADR-0063): the postings are a **superset** of true matches — stale ids
/// from overwritten/deleted versions are filtered by the seek's residual
/// snapshot re-verification (ADR-0018). A pair exists only after an
/// equality seek materialized it; writes to unmaterialized pairs cost
/// nothing, writes after materialization dirty-mark the entity. A node
/// pair's class is a label id; a relationship pair's class is a type id
/// (ADR-0185); the ids share `NodeId`'s/`RelId`'s `i64` shape.
#[derive(Debug, Default)]
pub(super) enum PropPairIndex {
    #[default]
    Unbuilt,
    Built(Box<BuiltPropPair>),
}

impl PropPairIndex {
    pub(super) fn is_built(&self) -> bool {
        matches!(self, Self::Built(_))
    }

    pub(super) fn built_mut(&mut self) -> Option<&mut BuiltPropPair> {
        match self {
            Self::Built(built) => Some(built),
            Self::Unbuilt => None,
        }
    }
}

/// Uncharged, lazily built cross-statement query caches on a [`Graph`]: each
/// map builds its slot on the first committed read, tracks invalidation via
/// [`super::dirty_span::DirtySpan`], sits outside `Graph::used_bytes`
/// (ADR-0042) and per-statement memory meters, and drops wholesale on
/// [`IndexCaches::clear`] (rebuild, reopen, restore, aborted write).
#[derive(Debug, Default)]
pub(super) struct IndexCaches {
    /// `(label_id, key_id)` → the 1-bit companion for vector SEARCH (ADR-0424,
    /// `graph/vector_companion`).
    pub(super) vector_companions:
        CoreMap<(LabelId, PropKeyId), Arc<super::vector_companion::VectorCompanionSlot>>,
    /// `(entity kind, labels/types, properties, analyzer)` → immutable
    /// inverted corpus for fulltext SEARCH and procedures (ADR-0781,
    /// `graph/fulltext_corpus_cache`). Default SipHash `DashMap` rather than
    /// `CoreMap` because the key carries user-chosen label/property names
    /// (ADR-0355).
    pub(super) fulltext_corpora: dashmap::DashMap<
        crate::fulltext_corpus::FulltextCorpusKey,
        Arc<super::fulltext_corpus_cache::FulltextCorpusSlot>,
    >,
}

impl IndexCaches {
    fn clear(&self) {
        self.vector_companions.clear();
        self.fulltext_corpora.clear();
    }
}

/// All lazily maintained index state of a [`Graph`] (ADR-0063 lazy
/// postings, ADR-0185 relationship pairs): the label index, the equality
/// and declared pair maps, the interned `*`/empty-label sentinel ids, the
/// label-posting reclamation candidates (ADR-0595), the committed index
/// memory charge, and the uncharged cross-statement [`IndexCaches`].
/// Bundled so `Graph`'s fields name what the graph is, and the index
/// lifecycle lives beside the index code.
#[derive(Debug)]
pub(super) struct Indexes {
    pub(super) label_index: CoreMap<LabelId, super::label_set::LabelSet>,
    /// `(label_id, key_id)` → lazily materialized equality postings
    /// (ADR-0063 contract applied to equality seeks). A pair exists only
    /// after an equality seek built it; writes after the build dirty-mark.
    pub(super) prop_pairs: CoreMap<(LabelId, PropKeyId), PropPairIndex>,
    /// `(rel_type_id, key_id)` → lazily materialized equality postings, the
    /// relationship twin of `prop_pairs` (ADR-0185).
    pub(super) rel_prop_pairs: CoreMap<(relate_names::RelTypeId, PropKeyId), PropPairIndex>,
    /// `(label_id, key_id)` → trigram postings for a `CREATE TEXT INDEX`.
    pub(super) gram_pairs: CoreMap<(LabelId, PropKeyId), GramIndex>,
    /// `(label_id, key_id)` → ordered postings for a `CREATE RANGE INDEX`.
    pub(super) range_pairs: CoreMap<(LabelId, PropKeyId), RangeIndex>,
    /// `(label_id, key_id)` → spatial postings for a `CREATE POINT INDEX`.
    pub(super) point_pairs: CoreMap<(LabelId, PropKeyId), PointIndex>,
    /// Interned id of the `*` any-label bucket used when a seek has no label.
    pub(super) star_label_id: LabelId,
    /// Interned id of the empty-string bucket for label-less nodes.
    pub(super) empty_label_id: LabelId,
    /// Label-posting reclamation candidates (ADR-0595, `graph/label_reclaim.rs`):
    /// `pending` holds the current apply's removals; `deferred` holds up to
    /// `MAX_DEFERRED_SUSPECTS` pinned candidates keyed by unlock `xmax`,
    /// falling back to checkpoint GC above the cap.
    pub(super) label_suspects: Mutex<super::label_reclaim::LabelSuspects>,
    /// Per-key value statistics, lazy per label (`graph/key_stats`).
    pub(super) key_stats: super::key_stats::KeyStatsState,
    /// Committed [`crate::memory::IndexCharge`]. Rebuilt when `index_details`
    /// changes so each node write clones an `Arc` instead of rescanning the
    /// catalog.
    pub(super) charge_cache: Mutex<Arc<crate::memory::IndexCharge>>,
    /// Uncharged cross-statement query caches (vector companion, fulltext
    /// corpus).
    pub(super) caches: IndexCaches,
    /// Fulltext index name -> the reads it has served (ADR-0957). Keyed by
    /// name, not shape: an index may cover several labels or types, and a
    /// corpus is shared by shape, not by index. Outside [`Indexes::clear`] and the
    /// caches, so a rebuild keeps the history; `DROP INDEX` removes the entry.
    /// Default SipHash `DashMap`: the key is a user-chosen name (ADR-0355).
    pub(super) fulltext_reads: dashmap::DashMap<String, super::index_reads::IndexReads>,
    /// ADR-1061: skip building declared-index reverse maps (`by_node` /
    /// `eq_by_node`) on fixed read-only opens (`ReadOnly` / `Ephemeral`).
    pub(super) omit_reverse_maps: std::sync::atomic::AtomicBool,
}

impl Indexes {
    pub(super) fn new(interner: &Interner) -> Self {
        Self {
            label_index: CoreMap::default(),
            prop_pairs: CoreMap::default(),
            rel_prop_pairs: CoreMap::default(),
            gram_pairs: CoreMap::default(),
            range_pairs: CoreMap::default(),
            point_pairs: CoreMap::default(),
            star_label_id: interner.intern_label("*"),
            empty_label_id: interner.intern_label(""),
            label_suspects: Mutex::new(super::label_reclaim::LabelSuspects::default()),
            key_stats: super::key_stats::KeyStatsState::default(),
            charge_cache: Mutex::new(Arc::new(crate::memory::IndexCharge::default())),
            caches: IndexCaches::default(),
            fulltext_reads: dashmap::DashMap::default(),
            omit_reverse_maps: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Drop every lazily built structure (ADR-0063): the next seek or probe
    /// rebuilds from the live graph on demand. `rebuild_indexes` re-fills
    /// the label index and the declared pairs afterwards. The reclamation
    /// candidates drop with them — the wholesale repost that follows adds
    /// back only ids whose visible version carries the label, so no
    /// pending candidate remains actionable.
    fn clear(&self) {
        self.label_index.clear();
        self.label_suspects.lock().unwrap().clear();
        self.prop_pairs.clear();
        self.rel_prop_pairs.clear();
        self.gram_pairs.clear();
        self.range_pairs.clear();
        self.point_pairs.clear();
        self.key_stats.clear();
        self.caches.clear();
    }
}

/// Dirty-mark `id` on `key`'s pair when that pair is already built. An
/// unbuilt pair costs nothing: its build walks the live records. The one
/// spelling of the lazy-posting dirty policy the node and relationship
/// write paths share.
pub(super) fn dirty_mark_built<K: Eq + std::hash::Hash + Copy>(
    pairs: &CoreMap<K, PropPairIndex>,
    key: K,
    id: NodeId,
) {
    if let Some(mut st) = pairs.get_mut(&key) {
        if let Some(built) = st.built_mut() {
            built.dirty.insert(id);
        }
    }
}

impl Graph {
    /// The buckets a live record's label set posts into: a label-less
    /// record posts into the empty-label bucket, a labelled one into
    /// each of its label buckets. The one policy
    /// [`label_index_insert`](Self::label_index_insert), the reclamation
    /// sites ([`suspect_postings`](Self::suspect_postings)) and the fate
    /// predicate ([`label_posting_fate`](Self::label_posting_fate))
    /// consult. The checkpoint GC and commit-time reclaim prunes
    /// ([`label_index_drop_unused_sets`](Self::label_index_drop_unused_sets),
    /// called from [`prune_node_indexes`](Self::prune_node_indexes)) consult
    /// this same helper so the bucket rule lives in one place.
    pub(super) fn label_buckets<'a>(&'a self, labels: &'a [LabelId]) -> &'a [LabelId] {
        if labels.is_empty() {
            std::slice::from_ref(&self.indexes.empty_label_id)
        } else {
            labels
        }
    }

    /// Insert `id` into the label index: the empty-label bucket when it
    /// carries no labels, then one entry per label. The one spelling the
    /// write path ([`index_add`](Self::index_add)) and the wholesale rebuild
    /// ([`rebuild_indexes`](Self::rebuild_indexes)) share.
    fn label_index_insert(&self, id: NodeId, label_ids: &[LabelId]) {
        for &lid in self.label_buckets(label_ids) {
            self.indexes.label_index.entry(lid).or_default().insert(id);
        }
    }

    /// Append `id`'s dying postings as reclamation candidates (ADR-0595):
    /// one per bucket the dying label set posts into —
    /// [`label_buckets`'s](Self::label_buckets) one policy, in the
    /// removal direction. Called from the removal sites (a tombstone, a
    /// label drop, a first label leaving the empty bucket) inside the
    /// apply, so the tail drain decides every posting at the moment it
    /// dies — no probe's walk is needed and no read path mutates index
    /// state. Lock contract: the `label_suspects` shard is taken and
    /// released inside this call; the caller takes it with no `nodes` or
    /// `label_index` guard held, and this call takes neither.
    pub(super) fn suspect_postings(&self, id: NodeId, dying: &[LabelId]) {
        self.key_stats_note_write(dying);
        self.vector_companion_note_write(dying, id, self.read_ts());
        let buckets = self.label_buckets(dying);
        let mut suspects = self.indexes.label_suspects.lock().unwrap();
        for &lid in buckets {
            suspects.insert(lid, id);
        }
    }

    /// Add `id`'s label/equality postings, read straight from the live
    /// record — no `Node` materialization on the bulk path (ADR-0063).
    /// Same visibility rule as `node()`: the version visible at `read_ts`.
    pub(super) fn index_add(&self, id: NodeId) {
        let ts = self.read_ts();
        let Some(vers) = self.nodes.get(&id) else {
            return;
        };
        let Some(v) = visible_version(&vers, ts) else {
            return;
        };
        let live = &v.live;
        self.label_index_insert(id, live.label_ids(&self.interner));
        self.key_stats_note_write(live.label_ids(&self.interner));
        self.vector_companion_note_write(live.label_ids(&self.interner), id, ts);
        // Equality postings are lazy (ADR-0063 contract): dirty-mark only the
        // `(label, key)` pairs already materialized by a seek. A pair nobody
        // seeks costs nothing on the write path.
        for (lid, kid) in self.declared_dirty_pairs(live) {
            dirty_mark_built(&self.indexes.prop_pairs, (lid, kid), id);
            self.declared_dirty(lid, kid, id);
        }
    }

    /// The `(label id, key id)` pairs a live node's declared postings cover:
    /// its labels plus the any-label bucket, crossed with every property key.
    /// The one walk `index_add` and `string_dirty_mark_node` share.
    fn declared_dirty_pairs<'a>(
        &'a self,
        live: &'a LiveNode,
    ) -> impl Iterator<Item = (LabelId, PropKeyId)> + 'a {
        let star = self.indexes.star_label_id;
        live.label_ids(&self.interner)
            .iter()
            .copied()
            .chain(std::iter::once(star))
            .flat_map(move |lid| live.props.iter().map(move |(kid, _)| (lid, kid)))
    }

    /// Dirty-mark the built string pairs of `id`'s installed live version —
    /// the id-taking shape the other lazy-posting helpers use; the caller has
    /// just installed the version (apply-before-dirty ordering).
    pub(super) fn string_dirty_mark_node(&self, id: NodeId) {
        let vers = self
            .nodes
            .get(&id)
            .expect("string dirty-mark follows an installed node version");
        let live = vers.last().live;
        for (lid, kid) in self.declared_dirty_pairs(live) {
            self.declared_dirty(lid, kid, id);
        }
    }
}

#[cfg(feature = "test-hooks")]
thread_local! {
    /// Whole-graph index rebuilds (`rebuild_indexes`) on this thread. Behind
    /// the off-by-default `test-hooks` feature, unlike the cfg(test)-only
    /// `ADJ_BUILDS` seam in `rebuild.rs`: the facade's reopen tests read it
    /// across the crate boundary to pin that a clean close's open skips the
    /// wholesale rebuild (LABS-1112) — behavior with no other observable
    /// surface.
    static INDEX_REBUILDS: BuildCounter = const { BuildCounter::new() };
}

/// Take this thread's whole-graph index-rebuild count, resetting it.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_index_rebuilds() -> u64 {
    INDEX_REBUILDS.with(BuildCounter::take)
}

impl Graph {
    /// Rebuild the indexes from the live versions. Adjacency is left as it
    /// is: writes and replayed redo keep it current, and
    /// `Graph::finish_restore` builds it after a checkpoint load. The open
    /// flow's single post-replay site owns this rebuild — exactly once per
    /// open, after the graph is final (snapshot plus replayed tail).
    /// ADR-1061: configure whether declared-index materialisation omits
    /// reverse maps (`by_node` / `eq_by_node`) on a fixed read-only open.
    pub fn set_omit_index_reverse_maps(&self, omit: bool) {
        self.indexes
            .omit_reverse_maps
            .store(omit, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn omits_index_reverse_maps(&self) -> bool {
        self.indexes
            .omit_reverse_maps
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Total entries currently held across all declared `RANGE` and `TEXT`
    /// index reverse maps (ADR-1061 diagnostic / differential test probe).
    #[doc(hidden)]
    pub fn declared_reverse_map_entries(&self) -> usize {
        let range: usize = self
            .indexes
            .range_pairs
            .iter()
            .map(|p| p.value().reverse_map_len())
            .sum();
        let gram: usize = self
            .indexes
            .gram_pairs
            .iter()
            .map(|p| p.value().reverse_map_len())
            .sum();
        range + gram
    }

    pub fn rebuild_indexes(&self) {
        #[cfg(feature = "test-hooks")]
        INDEX_REBUILDS.with(BuildCounter::bump);
        // Equality and string postings are both lazy (ADR-0063), and
        // relationship equality pairs are lazy the same way (ADR-0185):
        // drop them; the next seek rebuilds from the live graph on demand.
        let carried_reads = self.carry_declared_reads();
        self.indexes.clear();
        let ts = self.commit_ts();
        // The label index needs only the interned label ids the live row
        // already carries: one walk over the store, no node and property map
        // per row (the open's dominant allocation churn, REL8-3327).
        self.nodes.for_each(|id, vers| {
            if let Some(v) = visible_version(vers, ts) {
                self.label_index_insert(id, v.live.label_ids(&self.interner));
            }
        });
        // ADR-0439: the committed constraint-key map rebuilds wholesale from
        // the live graph on open, checkpoint restore, and abort - like
        // `label_counts`, and with replay-installed duplicates carried
        // forward. Track its delta so a clean `finish_restore` ->
        // `rebuild_indexes` pair can adjust `used_bytes` in O(1) without a
        // redundant second full-graph `recompute_used` walk.
        let ck_before = self.constraint_keys_structure_bytes();
        self.rebuild_constraint_keys();
        let ck_after = self.constraint_keys_structure_bytes();
        // Equality, prefix, trigram, and point postings follow catalog
        // indexes. `rebuild_declared_indexes` refills the pairs named by
        // TEXT / RANGE / POINT; anything else stays a scan.
        self.rebuild_declared_indexes();
        self.restore_declared_reads(carried_reads);
        // Checkpoint restore installs `index_details` without going through
        // `apply_redo`, so `refresh_index_charge` ensures the charge cache is
        // up to date.
        let charge_before = self.index_charge();
        self.refresh_index_charge();
        let charge_after = self.index_charge();
        if self.used_bytes_current.swap(false, Ordering::AcqRel)
            && charge_before.as_ref() == charge_after.as_ref()
        {
            self.charge(ck_after as i64 - ck_before as i64);
        } else {
            self.recompute_used();
        }
    }

    pub(super) fn label_index_drop_unused_sets(
        &self,
        id: NodeId,
        labels: &super::reclaim::LabelSetPrune,
    ) {
        if labels.dead.iter().all(|s| labels.remaining.contains(s)) {
            return;
        }
        let kept_buckets: HashSet<LabelId> = labels
            .remaining
            .iter()
            .flat_map(|&s| self.label_buckets(self.interner.label_set_ids(s)))
            .copied()
            .collect();
        for &dead_set in &labels.dead {
            if labels.remaining.contains(&dead_set) {
                continue;
            }
            for &lid in self.label_buckets(self.interner.label_set_ids(dead_set)) {
                if !kept_buckets.contains(&lid) {
                    if let Some(mut set) = self.indexes.label_index.get_mut(&lid) {
                        set.remove(&id);
                    }
                }
            }
        }
    }

    pub(super) fn prune_node_indexes(&self, id: NodeId, prune: super::reclaim::NodePrune) {
        match prune {
            super::reclaim::NodePrune::Labels(labels) => {
                self.label_index_drop_unused_sets(id, &labels);
            }
            super::reclaim::NodePrune::Props {
                labels,
                dead,
                remaining,
            } => {
                self.label_index_drop_unused_sets(id, &labels);
                let mut keep_props = HashSet::new();
                for n in &remaining {
                    collect_prop_index_keys(n, &mut keep_props);
                }
                let mut drop_props = HashSet::new();
                for n in &dead {
                    collect_prop_index_keys(n, &mut drop_props);
                }
                // The pair-side prune shares `drop_unused_pairs` with the
                // relationship twin; the string (label, key) triples resolve to
                // interned ids here through `string_pair_id`, the one pair-id
                // resolver (`*` bucket included).
                let drop_props: Vec<(String, String, GroupKey)> = drop_props.into_iter().collect();
                let keep_props: Vec<(String, String, GroupKey)> = keep_props.into_iter().collect();
                Self::drop_unused_pairs(
                    &self.indexes.prop_pairs,
                    id,
                    &drop_props,
                    &keep_props,
                    |(label, key, gk), f| {
                        let Some((lid, kid)) = self.string_pair_id(label, key) else {
                            return;
                        };
                        f(lid, kid, gk.clone());
                    },
                );
            }
        }
    }
}

fn collect_prop_index_keys(n: &Node, props: &mut HashSet<(String, String, GroupKey)>) {
    for (k, v) in n.properties() {
        if let Some(gk) = GroupKey::for_property_index(v) {
            for l in n.labels() {
                props.insert((l.clone(), k.clone(), gk.clone()));
            }
            props.insert(("*".into(), k.clone(), gk));
        }
    }
}

impl Graph {
    /// Nodes stored under `label`. `0` when the label is absent.
    /// The label index can hold stale ids, so this is an upper bound used
    /// only to compare pattern costs — the same label-index estimate as
    /// [`Self::label_count`], which owns the one implementation, so this
    /// pattern-stats spelling delegates to it.
    pub fn pattern_label_rows(&self, label: &str) -> u64 {
        self.label_count(label)
    }

    /// Equality hits for a RANGE index on `(label, property)`. `None` when
    /// that index does not exist.
    pub fn pattern_equality_rows(&self, label: &str, property: &str, value: &Value) -> Option<u64> {
        let lid = self.interner.label_id(label)?;
        let kid = self.interner.key_id(property)?;
        self.pattern_equality_rows_by_id(lid, kid, value)
    }

    /// [`Graph::pattern_equality_rows`] for already-resolved token ids.
    pub fn pattern_equality_rows_by_id(
        &self,
        lid: LabelId,
        kid: PropKeyId,
        value: &Value,
    ) -> Option<u64> {
        let count = self.range_equality_count(lid, kid, value)?;
        Some(count as u64)
    }

    /// Range-window hits for one comparison predicate on a RANGE index
    /// over `(label, property)` (ADR-0486): the posting-length count the
    /// one [`Graph::range_seek_cardinality`] answers — the same count the
    /// executor's seek cardinality reads, so the ladder's price and the
    /// runtime seek cannot drift, and the decline conditions are exactly
    /// the seek's (no index on the pair, no order key on the bound, or
    /// unbounded temporal postings). `op` is one of the four comparison
    /// ops — the planner's recognizer gates the domain, `=` is
    /// [`Graph::pattern_equality_rows`]'s. The count is an upper bound,
    /// not snapshot-filtered. `None` is not zero hits.
    pub fn pattern_range_rows(
        &self,
        label: &str,
        property: &str,
        op: BinaryOp,
        bound: &Value,
    ) -> Option<u64> {
        // The cheap decline first, the `pattern_equality_rows` way: the
        // pair's index existence answers "cannot serve" before the
        // seek's owned forms are built — the ladder prices every
        // comparison conjunct once per row, and the common no-index
        // case must pay no label String and no bound clone for its
        // `None`. This is `indexed_labels`' own pair predicate
        // (interner ids, `range_pairs` membership) spelled at the
        // front; the bound's `order_key` gate stays the count's, where
        // the built seek already carries it.
        let lid = self.interner.label_id(label)?;
        let kid = self.interner.key_id(property)?;
        if !self.indexes.range_pairs.contains_key(&(lid, kid)) {
            return None;
        }
        let seek = RangeSeek::cmp(op, bound.clone())?;
        self.range_seek_cardinality(&[label.to_string()], property, &seek)
            .map(|count| count as u64)
    }

    /// Record a DDL-named graph catalog name in the namespace its entity
    /// kind selects (ADR-0363 decision 5): `names` are node labels when
    /// `relationship` is false, relationship types when true. This is the
    /// committed twin of the write overlay's scratch facts: an index or
    /// constraint DDL records its subject through the same catalog sets, so
    /// a name a transaction mentions stays known after COMMIT publishes it.
    /// Monotone like the data-write feeds: a later drop never removes a name.
    pub(crate) fn record_schema_names(
        &self,
        relationship: bool,
        names: impl IntoIterator<Item = String>,
    ) {
        let mut catalog = self.catalog.lock().unwrap();
        for name in names {
            catalog.record_schema_name(relationship, name);
        }
    }

    /// Whether the store catalog knows `label` — the same label set
    /// `Graph::create_node` / `Graph::add_labels` record on first sight and
    /// the restore paths (checkpoint rows, WAL redo) record on reload. The
    /// catalog never removes a label, so a miss proves the label has never
    /// existed in this store (no false positive for the plan-time warning);
    /// a hit can outlive the last node carrying it.
    pub(crate) fn has_label(&self, label: &str) -> bool {
        self.catalog.lock().unwrap().labels.contains(label)
    }

    /// Whether the store catalog knows relationship type `rel_type` — the
    /// one rel-type set `Graph::create_rel` / the restore paths record.
    /// The same monotone contract as [`Graph::has_label`]: a miss proves
    /// the type has never existed, a hit may outlive the last relationship.
    pub(crate) fn has_rel_type(&self, rel_type: &str) -> bool {
        self.catalog.lock().unwrap().rel_types.contains(rel_type)
    }

    /// Whether property key `key` has ever been interned by this store —
    /// a **superset** of the keys `db.propertyKeys` reports.
    ///
    /// Every stored property key is interned: `CompactProps::from_parts`
    /// interns each key a CREATE/SET/MERGE writes, and the checkpoint
    /// restore and WAL redo paths build their properties through the same
    /// interner. A key the store has never held is therefore absent, and a
    /// miss is a true miss. The converse is not true — labels, relationship
    /// types and the internal relationship `ts` key share the table, and a
    /// key removed from every entity stays interned — so a hit can only
    /// suppress a warning, never invent one. That one-sided guarantee is
    /// what plan-time unknown-key diagnostics need: never warn about a key
    /// the store holds, at the cost of a false negative for a stale name.
    pub(crate) fn has_property_key(&self, key: &str) -> bool {
        self.interner.key_id(key).is_some()
    }
}

#[cfg(test)]
mod tests;
