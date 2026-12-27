//! LABS-351 / LABS-370: the graph's degree statistics — the
//! (label, rel-type) out-degree and in-degree histograms, max out/in degree,
//! and exact second moments (`∑ d^2`) (the estimate family: the high-water
//! buckets, their bump/rebucket/unbucket seams, the retained-structure
//! recount's histogram share, and the wholesale rebuild that republishes the
//! degree-statistics set and the exact two-hop Markov-2 table). The exact
//! count state — the bundle the counting operator answers from — lives in its
//! own sibling `count_state.rs`. The `Graph` struct (graph/mod.rs) keeps the
//! fields; the seams live in these files as `impl Graph` blocks.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use relate_core::NodeId;
use relate_names::RelTypeId;
use relate_planner::{DegreeDir, DegreeMoments, DirectionalDegreeStats};

use super::count_state::{CountDelta, LabelMutation};
use super::id_vec::IdReadGuard;
use super::shard;
use super::two_hop_stats::TwoHopTable;
use super::Graph;
use crate::adjacency::{ArenaReadGuard, TypedAdj};

/// Per-direction degree statistics for one `(label, rel_type)` pair:
/// log2-bucketed degree histogram, maximum observed degree, and exact 2nd
/// moment `∑ d^2`. High-water across deletes; exact after wholesale rebuild.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DirDegreeStats {
    pub(super) buckets: [u64; Graph::DEGREE_BUCKETS],
    pub(super) max_degree: u64,
    pub(super) sum_sq: u128,
}

impl DirDegreeStats {
    /// Incrementally advance one node from `before` to `after` edges on this
    /// `(label, rel_type, dir)`.
    fn bump(&mut self, before: u64, after: u64) {
        self.max_degree = self.max_degree.max(after);
        let sq_before = u128::from(before).saturating_mul(u128::from(before));
        let sq_after = u128::from(after).saturating_mul(u128::from(after));
        self.sum_sq = self
            .sum_sq
            .saturating_add(sq_after.saturating_sub(sq_before));
        let new = Graph::degree_bucket(after);
        let old = (before > 0).then(|| Graph::degree_bucket(before));
        if old.is_some_and(|old| old == new) {
            return;
        }
        if let Some(old) = old {
            self.buckets[old] = self.buckets[old].saturating_sub(1);
        }
        self.buckets[new] = self.buckets[new].saturating_add(1);
    }

    /// Record a whole node with `degree` edges (used by label add and rebuild).
    fn record_node(&mut self, degree: u64) {
        let bucket = Graph::degree_bucket(degree);
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
        self.max_degree = self.max_degree.max(degree);
        let sq = u128::from(degree).saturating_mul(u128::from(degree));
        self.sum_sq = self.sum_sq.saturating_add(sq);
    }

    /// Release a node with `degree` edges when a label is removed (saturating).
    fn release_node(&mut self, degree: u64) {
        let bucket = Graph::degree_bucket(degree);
        self.buckets[bucket] = self.buckets[bucket].saturating_sub(1);
        let sq = u128::from(degree).saturating_mul(u128::from(degree));
        self.sum_sq = self.sum_sq.saturating_sub(sq);
    }

    /// Merge a shard's partial stats into this entry.
    fn merge(&mut self, part: &DirDegreeStats) {
        for (sum, count) in self.buckets.iter_mut().zip(part.buckets) {
            *sum = sum.saturating_add(count);
        }
        self.max_degree = self.max_degree.max(part.max_degree);
        self.sum_sq = self.sum_sq.saturating_add(part.sum_sq);
    }
}

/// Both directional degree distributions for one `(label, rel_type)` pair.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DegreeEntry {
    pub(super) out: DirDegreeStats,
    pub(super) r#in: DirDegreeStats,
}

impl DegreeEntry {
    pub(super) fn dir(&self, dir: DegreeDir) -> &DirDegreeStats {
        match dir {
            DegreeDir::Out => &self.out,
            DegreeDir::In => &self.r#in,
        }
    }

    fn dir_mut(&mut self, dir: DegreeDir) -> &mut DirDegreeStats {
        match dir {
            DegreeDir::Out => &mut self.out,
            DegreeDir::In => &mut self.r#in,
        }
    }

    fn merge(&mut self, part: &DegreeEntry) {
        self.out.merge(&part.out);
        self.r#in.merge(&part.r#in);
    }
}

/// The histogram family's map: per-(label, rel-type) outgoing and incoming
/// degree histograms, max degrees, and exact second moments. A type rather
/// than a bare map so the bucket policy lives with the map it applies to —
/// the one get-or-create ([`Self::slot`], which is where a bump charges its
/// entry) and the one shard merge ([`Self::merge`]) — instead of being
/// re-spelled at every bump and fold site.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DegreeHistograms(HashMap<(relate_names::LabelId, RelTypeId), DegreeEntry>);

impl DegreeHistograms {
    /// One entry's get-or-create. `on_create` runs only when the entry
    /// is minted — the bump sites charge their `used_bytes` entry there,
    /// and the rebuild's folds pass a no-op because its charges are
    /// recomputed wholesale by the caller's `recompute_used`.
    fn slot(
        &mut self,
        key: (relate_names::LabelId, RelTypeId),
        on_create: impl FnOnce(),
    ) -> &mut DegreeEntry {
        match self.0.entry(key) {
            std::collections::hash_map::Entry::Vacant(vacant) => {
                on_create();
                vacant.insert(DegreeEntry::default())
            }
            std::collections::hash_map::Entry::Occupied(occupied) => occupied.into_mut(),
        }
    }

    /// Sum a shard's part into the whole, element-wise.
    fn merge(&mut self, part: DegreeHistograms) {
        for (key, entry) in part.0 {
            let slot = self.slot(key, || {});
            slot.merge(&entry);
        }
    }

    /// Decrement one bucket and second-moment contribution of an entry that
    /// exists — the removal direction, which **never** mints: a label leaving
    /// a node has no histogram of its own to create, and minting one here
    /// would insert an entry without the `HISTOGRAM_ENTRY_BYTES` charge
    /// `slot` owns.
    fn release(&mut self, key: (relate_names::LabelId, RelTypeId), dir: DegreeDir, degree: u64) {
        let entry = self
            .0
            .get_mut(&key)
            .expect("histogram release without its paired bump");
        entry.dir_mut(dir).release_node(degree);
    }
}

/// Read-through to the map for the estimate family's lookups (`.get`,
/// `.keys`, `.iter`, `.len`). Immutable on purpose: every *write* has a
/// named home on the type ([`DegreeHistograms::slot`],
/// [`DegreeHistograms::merge`], [`DegreeHistograms::release`]), so a
/// mutable handle to the raw map would let a later site mint an entry
/// the `HISTOGRAM_ENTRY_BYTES` charge never sees.
impl std::ops::Deref for DegreeHistograms {
    type Target = HashMap<(relate_names::LabelId, RelTypeId), DegreeEntry>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Graph {
    /// The histogram's bucket count (LABS-311: one constant, consulted at
    /// every site — the field, the bumps, the rebuild fold, the tail
    /// scan). 21 buckets cover degrees to 2^20 (one million), the
    /// realistic supernode ceiling.
    pub(super) const DEGREE_BUCKETS: usize = 21;
    /// One histogram entry's charge: the (u32, u32) key, the bidirectional
    /// [`DegreeEntry`], and the map's per-entry overhead (the same
    /// floor-estimate style as the adjacency terms). Charged to `used_bytes`
    /// on every entry creation so the incremental capacity accounting tracks
    /// the recount oracle.
    pub(super) const HISTOGRAM_ENTRY_BYTES: u64 =
        (std::mem::size_of::<(u32, u32)>() + std::mem::size_of::<DegreeEntry>() + 48 + 64) as u64;
    /// floor(log2(degree)) for degree >= 1: bucket 0 counts degree-1
    /// nodes, bucket k counts 2^k..2^(k+1)-1. Clamped into the last
    /// bucket above 2^20.
    pub(super) fn degree_bucket(degree: u64) -> usize {
        (degree.max(1).ilog2() as usize).min(Self::DEGREE_BUCKETS - 1)
    }

    /// The histogram family's share of the retained-structure recount
    /// (the `structure_bytes` oracle).
    pub(super) fn degree_stats_structure_bytes(&self) -> u64 {
        let histograms = self.degree_histograms.lock().unwrap();
        (histograms.len() as u64).saturating_mul(Self::HISTOGRAM_ENTRY_BYTES)
    }

    /// The committed degree-histogram map's keys — the estimate's
    /// seed.
    pub(super) fn degree_histogram_keys(&self) -> HashSet<(relate_names::LabelId, RelTypeId)> {
        self.degree_histograms
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect()
    }

    /// Advance both endpoints' degree statistics (out-degree on `start`,
    /// in-degree on `end`) for every label each endpoint carries: called
    /// after a create's adjacency inserts, with `out_before` and `in_before`
    /// the pre-insert degrees on `type_id`. Updates log2 buckets, exact
    /// high-water `max_degree`, and `sum_sq` under one lock acquisition.
    pub(super) fn bump_degree_histograms(
        &self,
        start: NodeId,
        end: NodeId,
        type_id: RelTypeId,
        out_before: u64,
        in_before: u64,
    ) {
        let start_labels = self.live_label_ids(start);
        let end_labels = self.live_label_ids(end);
        if start_labels.is_empty() && end_labels.is_empty() {
            return;
        }
        let out_after = self.out_chunk_len(start, type_id);
        let in_after = self.in_chunk_len(end, type_id);
        let mut histograms = self.degree_histograms.lock().unwrap();
        for label in start_labels {
            let entry = self.histogram_entry(&mut histograms, label, type_id);
            entry.out.bump(out_before, out_after);
        }
        for label in end_labels {
            let entry = self.histogram_entry(&mut histograms, label, type_id);
            entry.r#in.bump(in_before, in_after);
        }
    }

    /// The get-or-create of one histogram entry with its `used_bytes`
    /// entry charge — the one charge policy all histogram bumps share.
    fn histogram_entry<'m>(
        &self,
        histograms: &'m mut DegreeHistograms,
        label: relate_names::LabelId,
        type_id: RelTypeId,
    ) -> &'m mut DegreeEntry {
        histograms.slot((label, type_id), || {
            self.used_bytes
                .fetch_add(Self::HISTOGRAM_ENTRY_BYTES, Ordering::Relaxed);
        })
    }

    /// The node's out-degree and in-degree stats enter the histograms of
    /// every newly added label (each per-type chunk, once per label).
    pub(super) fn rebucket_added_labels(&self, node: NodeId, added_ids: &[relate_names::LabelId]) {
        if added_ids.is_empty() {
            return;
        }
        let out_chunks = self.out_chunks(node);
        let in_chunks = self.in_chunks(node);
        if out_chunks.is_empty() && in_chunks.is_empty() {
            return;
        }
        let mut histograms = self.degree_histograms.lock().unwrap();
        for (type_id, degree) in out_chunks {
            for &label in added_ids {
                let entry = self.histogram_entry(&mut histograms, label, type_id);
                entry.out.record_node(degree);
            }
        }
        for (type_id, degree) in in_chunks {
            for &label in added_ids {
                let entry = self.histogram_entry(&mut histograms, label, type_id);
                entry.r#in.record_node(degree);
            }
        }
    }

    /// A freshly installed node id that still carries adjacency hops (the
    /// hops of an earlier incarnation, however many commits ago it was
    /// deleted: the version slot a delete leaves is reclaimed, so the slot's
    /// presence says nothing about the hops) enters its labels into those
    /// hops' degree histograms. A fresh id has no hops and pays one length
    /// read (`adj_len`: no allocation, no histogram lock). The labels are read
    /// from the installed live version, the read every histogram seam takes.
    pub(super) fn rebucket_labels_over_retained_hops(&self, node: NodeId) {
        if self.adj_len(node, relate_ir::Direction::Both) == 0 {
            return;
        }
        self.rebucket_added_labels(node, &self.live_label_ids(node));
    }

    /// The node's out-degree and in-degree stats leave the histograms of
    /// every actually-removed label (saturating).
    pub(super) fn unbucket_removed_labels(
        &self,
        node: NodeId,
        removed_ids: &[relate_names::LabelId],
    ) {
        if removed_ids.is_empty() {
            return;
        }
        let out_chunks = self.out_chunks(node);
        let in_chunks = self.in_chunks(node);
        if out_chunks.is_empty() && in_chunks.is_empty() {
            return;
        }
        let mut histograms = self.degree_histograms.lock().unwrap();
        for (type_id, degree) in out_chunks {
            for &label in removed_ids {
                histograms.release((label, type_id), DegreeDir::Out, degree);
            }
        }
        for (type_id, degree) in in_chunks {
            for &label in removed_ids {
                histograms.release((label, type_id), DegreeDir::In, degree);
            }
        }
    }

    /// LABS-351: the tail of a (label, rel-type) out-degree distribution —
    /// the conservative floor of the highest observed degree
    /// (2^k for the highest non-empty bucket k), high-water across
    /// deletes. `None` when nothing of that pair was ever written.
    pub fn pattern_degree_tail(&self, label: &str, rel_type: &str) -> Option<u64> {
        let label_id = self.interner.label_id(label)?;
        let type_id = self.interner.rel_type_id(rel_type)?;
        self.pattern_degree_tail_by_id(label_id, type_id)
    }

    /// [`Graph::pattern_degree_tail`] for already-resolved token ids.
    pub fn pattern_degree_tail_by_id(
        &self,
        label_id: relate_names::LabelId,
        type_id: RelTypeId,
    ) -> Option<u64> {
        let histograms = self.degree_histograms.lock().unwrap();
        Self::bucket_tail(&histograms.get(&(label_id, type_id))?.out.buckets)
    }

    /// The incoming twin of [`Graph::pattern_degree_tail`]: log2-bucket floor
    /// of the highest observed in-degree for `(label, rel_type)`.
    pub fn pattern_in_degree_tail(&self, label: &str, rel_type: &str) -> Option<u64> {
        let label_id = self.interner.label_id(label)?;
        let type_id = self.interner.rel_type_id(rel_type)?;
        self.pattern_in_degree_tail_by_id(label_id, type_id)
    }

    /// [`Graph::pattern_in_degree_tail`] for already-resolved token ids.
    pub fn pattern_in_degree_tail_by_id(
        &self,
        label_id: relate_names::LabelId,
        type_id: RelTypeId,
    ) -> Option<u64> {
        let histograms = self.degree_histograms.lock().unwrap();
        Self::bucket_tail(&histograms.get(&(label_id, type_id))?.r#in.buckets)
    }

    /// Maximum observed degree for `(label_id, type_id)` in `dir`. `None` when
    /// no edges in that direction have been recorded for the pair.
    pub fn pattern_max_degree_by_id(
        &self,
        label_id: relate_names::LabelId,
        type_id: RelTypeId,
        dir: DegreeDir,
    ) -> Option<u64> {
        let histograms = self.degree_histograms.lock().unwrap();
        let max_deg = histograms.get(&(label_id, type_id))?.dir(dir).max_degree;
        (max_deg > 0).then_some(max_deg)
    }

    /// Full directional degree summary for `(label_id, type_id, dir)`: exact
    /// live edge count, exact live label population (zero-degree nodes in
    /// denominator), max degree, log2-bucket tail, and exact 2nd moment.
    pub fn pattern_directional_degree_stats_by_id(
        &self,
        label_id: relate_names::LabelId,
        type_id: RelTypeId,
        dir: DegreeDir,
    ) -> DirectionalDegreeStats {
        let (edges, label_rows) = self.side_label_edge_and_node_counts(label_id, type_id, dir);
        let (max_degree, tail, sum_sq) = {
            let histograms = self.degree_histograms.lock().unwrap();
            match histograms.get(&(label_id, type_id)) {
                Some(entry) => {
                    let d = entry.dir(dir);
                    (
                        d.max_degree,
                        Self::bucket_tail(&d.buckets).unwrap_or(0),
                        d.sum_sq,
                    )
                }
                None => (0, 0, 0),
            }
        };
        DirectionalDegreeStats {
            edges,
            label_rows,
            max_degree,
            tail,
            sum_sq,
        }
    }

    /// The floor of the highest observed degree in one histogram (2^k
    /// for the highest non-empty bucket k) — the one bucket-to-degree
    /// reading both tail lookups share. `None` for an empty histogram.
    fn bucket_tail(buckets: &[u64; Self::DEGREE_BUCKETS]) -> Option<u64> {
        buckets
            .iter()
            .rposition(|&count| count > 0)
            .map(|highest| 1u64 << highest)
    }

    /// LABS-991: the highest tail ([`Graph::pattern_degree_tail`]'s floor)
    /// over every labeled node's histogram for the relationship type id.
    /// Nodes without a label sit in no histogram. `None` when no histogram
    /// entry matches.
    pub(crate) fn pattern_type_degree_tail_by_id(&self, type_id: RelTypeId) -> Option<u64> {
        let histograms = self.degree_histograms.lock().unwrap();
        Self::type_tail(&histograms, type_id)
    }

    /// LABS-991: the per-type maxima
    /// ([`Graph::pattern_type_degree_tail_by_id`]) summed over every
    /// distinct type id — each term the same log2-bucket
    /// floor as [`Graph::pattern_degree_tail`], so the sum is an estimate on
    /// that scale, not a strict upper bound. `None` when no histogram entry
    /// has a tail.
    pub(crate) fn pattern_any_degree_tail(&self) -> Option<u64> {
        let histograms = self.degree_histograms.lock().unwrap();
        let mut per_type: HashMap<RelTypeId, u64> = HashMap::new();
        for (&(_, type_id), entry) in histograms.iter() {
            if let Some(tail) = Self::bucket_tail(&entry.out.buckets) {
                let max = per_type.entry(type_id).or_insert(tail);
                *max = (*max).max(tail);
            }
        }
        per_type.into_values().reduce(u64::saturating_add)
    }

    /// The highest tail over every label's histogram for one type id.
    fn type_tail(histograms: &DegreeHistograms, type_id: RelTypeId) -> Option<u64> {
        histograms
            .iter()
            .filter(|(&(_, id), _)| id == type_id)
            .filter_map(|(_, entry)| Self::bucket_tail(&entry.out.buckets))
            .max()
    }

    /// The estimated out-degree moments of one label's (or, for `None`,
    /// every labeled node's) histograms over `type_ids` (`None`: every
    /// type). Each bucket is read at the uniform mean of its degree range
    /// `[2^k, 2^(k+1) - 1]`, so the figures are estimates on the
    /// histogram's own scale, high-water across deletes like the tails.
    pub(crate) fn pattern_degree_moments(
        &self,
        label_id: Option<relate_names::LabelId>,
        type_ids: Option<&[RelTypeId]>,
    ) -> DegreeMoments {
        self.combine_label_moments(self.label_type_sums(label_id, type_ids))
    }

    /// The histogram scan under the one lock: per label, the per-type
    /// degree sums and the squares' sum of the selected histograms.
    fn label_type_sums(
        &self,
        label_id: Option<relate_names::LabelId>,
        type_ids: Option<&[RelTypeId]>,
    ) -> HashMap<relate_names::LabelId, (Vec<u128>, u128)> {
        let mut per_label: HashMap<relate_names::LabelId, (Vec<u128>, u128)> = HashMap::new();
        let histograms = self.degree_histograms.lock().unwrap();
        for (&(label, type_id), entry) in histograms.iter() {
            if !Self::selects(label_id, label) || !Self::selects_type(type_ids, type_id) {
                continue;
            }
            let (sums, sum_sq) = per_label.entry(label).or_default();
            let mut type_sum = 0u128;
            for (bucket, &nodes) in entry.out.buckets.iter().enumerate() {
                let low = 1u128 << bucket;
                let high = (low << 1) - 1;
                let nodes = u128::from(nodes);
                type_sum = type_sum.saturating_add(nodes * ((low + high) / 2));
                *sum_sq =
                    sum_sq.saturating_add(nodes * ((low * low + low * high + high * high) / 3));
            }
            sums.push(type_sum);
        }
        per_label
    }

    /// The lock-free derivation: fold the per-label sums into the moments,
    /// adding each label's cross term over its node count.
    fn combine_label_moments(
        &self,
        per_label: HashMap<relate_names::LabelId, (Vec<u128>, u128)>,
    ) -> DegreeMoments {
        let mut moments = DegreeMoments::default();
        for (label, (sums, sum_sq)) in per_label {
            let sum = sums.iter().fold(0u128, |acc, &s| acc.saturating_add(s));
            let nodes = u128::from(self.label_count_by_id(label));
            let cross_pairs = sum.saturating_mul(sum).saturating_sub(
                sums.iter()
                    .fold(0u128, |acc, &s| acc.saturating_add(s.saturating_mul(s))),
            );
            moments.sum = moments.sum.saturating_add(sum);
            let cross_mean = cross_pairs.checked_div(nodes).unwrap_or(0);
            moments.sum_sq = moments
                .sum_sq
                .saturating_add(sum_sq)
                .saturating_add(cross_mean);
        }
        moments
    }

    /// Every per-label statistics change one label-set mutation makes: the
    /// degree re/unbucket, the incident pair counts, and the exact label
    /// counts. `delta` selects the direction — the one entry point both
    /// label seams call.
    pub(super) fn apply_label_delta_stats(
        &self,
        node: NodeId,
        before: &[relate_names::LabelId],
        labels: &[relate_names::LabelId],
        delta: CountDelta,
    ) {
        match delta {
            CountDelta::Add => self.rebucket_added_labels(node, labels),
            CountDelta::Remove => self.unbucket_removed_labels(node, labels),
        }
        self.apply_incident_pair_counts(node, labels, delta);
        let after = self.live_label_ids(node);
        self.bump_label_counts(LabelMutation {
            before,
            after: &after,
            labels,
            delta,
        });
    }

    /// The degree-stats half of the wholesale rebuild: recomputes both
    /// outgoing and incoming histograms, max degrees, exact 2nd moments, and
    /// the bounded exact two-hop (Markov-2) table in a single parallel pass
    /// over dense `self.nodes` ranges reading directly from the just-built
    /// adjacency (`out_adj`/`in_adj` + `sealed_out`/`sealed_in`). Each worker
    /// returns only the small vocabulary-bounded `DegreeHistograms` and
    /// `TwoHopTable`, eliminating all per-node and per-edge temporary maps.
    pub(super) fn rebuild_degree_stats(&self) {
        let span = self.nodes.span();
        let parts = shard::run_node_ranges(span, |range, include_overflow| {
            self.degree_and_two_hop_range(range, include_overflow)
        });
        let mut histograms = DegreeHistograms::default();
        let mut two_hop = TwoHopTable::new_built();
        for (part_hists, part_two_hop) in parts {
            histograms.merge(part_hists);
            two_hop.merge(part_two_hop);
        }
        *self.degree_histograms.lock().unwrap() = histograms;
        *self.two_hop_stats.lock().unwrap() = two_hop;
    }

    /// One worker's share of the node-range rebuild: walks its assigned dense
    /// slice (plus overflow on the final worker) with one batched read guard
    /// per adjacency store, reusing two small per-worker degree buffers.
    fn degree_and_two_hop_range(
        &self,
        range: std::ops::Range<usize>,
        include_overflow: bool,
    ) -> (DegreeHistograms, TwoHopTable) {
        let out_delta = self.out_adj.read_guard();
        let out_sealed = self.sealed_out.read_guard();
        let in_delta = self.in_adj.read_guard();
        let in_sealed = self.sealed_in.read_guard();
        let mut histograms = DegreeHistograms::default();
        let mut two_hop = TwoHopTable::new_built();
        let mut out_degs: Vec<(RelTypeId, u64)> = Vec::new();
        let mut in_degs: Vec<(RelTypeId, u64)> = Vec::new();

        let mut visit = |node: NodeId, vers: &super::Chain<super::LiveNode>| {
            let Some(ver) = super::live_version(vers) else {
                return;
            };
            Self::fill_side_degrees(&out_delta, &out_sealed, node, &mut out_degs);
            Self::fill_side_degrees(&in_delta, &in_sealed, node, &mut in_degs);
            if out_degs.is_empty() && in_degs.is_empty() {
                return;
            }
            let node_labels = self.interner.label_set_ids(ver.live.labels);
            if !node_labels.is_empty() {
                for &(type_id, degree) in &out_degs {
                    for &label in node_labels {
                        // Uncharged on purpose: the caller's tail runs
                        // `recompute_used`, which retallies entry charges wholesale.
                        let slot = histograms.slot((label, type_id), || {});
                        slot.out.record_node(degree);
                    }
                }
                for &(type_id, degree) in &in_degs {
                    for &label in node_labels {
                        let slot = histograms.slot((label, type_id), || {});
                        slot.r#in.record_node(degree);
                    }
                }
            }
            let _ = two_hop.record_node(node_labels, &in_degs, &out_degs);
        };

        self.nodes.for_each_dense(range, &mut visit);
        if include_overflow {
            self.nodes.for_each_overflow(&mut visit);
        }
        (histograms, two_hop)
    }

    /// Populate `out` with `(type_id, degree)` pairs for `node` across both
    /// delta and sealed adjacency tiers under pre-acquired read guards.
    fn fill_side_degrees(
        delta: &IdReadGuard<'_, TypedAdj>,
        sealed: &ArenaReadGuard<'_>,
        node: NodeId,
        out: &mut Vec<(RelTypeId, u64)>,
    ) {
        out.clear();
        if let Some(adj) = delta.get(&node) {
            for chunk in &adj.chunks {
                let deg = chunk.hops.len() as u64;
                if deg > 0 {
                    out.push((chunk.type_id, deg));
                }
            }
        }
        sealed.for_each_live_entry(node, |type_id, hops| {
            let deg = hops as u64;
            if let Some(existing) = out.iter_mut().find(|(t, _)| *t == type_id) {
                existing.1 += deg;
            } else {
                out.push((type_id, deg));
            }
        });
    }
}
