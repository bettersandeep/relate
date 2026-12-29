//! Composable morsel aggregate sink (ADR-0730).
//!
//! Subsumes and retires bespoke `agg_fold/one_hop.rs` and `agg_fold/path.rs`
//! by composing an aggregate sink directly with `morsel_pipeline` and batched
//! property extraction via `ctx.graph.node_prop_batch` (`PropStore::point_batch`).

use std::collections::BTreeMap;

use indexmap::IndexMap;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, Result, Value};
use relate_ir::PathPattern;
use relate_names::{PropKeyId, RelTypeId};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::group_key::GroupKey;
use crate::hash_seed::IdMap;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::rel_variable_row_bound;
use crate::row::Row;

use super::agg_fold::{
    finish_folded_rows, fold_agg_projection, note_path_bindings, FoldedReturn, Rank,
};
use super::degree_count::{AggGroupMode, DegreeAggTarget, MorselAggDegreePlan};
use super::kernels::matcher::{self, Chain};
use super::match_folds::FoldCtx;
use super::morsel_agg_single_node::{
    boxed_distinct_seat_bytes, feed_aggs, finish_single_node, finish_single_rel_type, land_general,
    land_single_key, land_single_node, FeedCtx,
};
use super::morsel_agg_types::{
    classify_agg, classify_key, finish_accum_row, push_finished_group_rows, AggAccum, AggSpec,
    KeySpec, SingleScalarIndex,
};
use super::morsel_pipeline::MorselChunk;
use super::morsel_pipeline_sink::MorselSink;
use super::pushdown::flatten_and_owned;

pub(super) enum SinkStorage {
    Ungrouped {
        accs: Vec<AggAccum>,
    },
    SingleNode {
        slot: usize,
        needs_post_merge: bool,
        groups: IdMap<NodeId, Vec<AggAccum>>,
        node_order: Vec<NodeId>,
    },
    SingleRelType {
        slot: usize,
        groups: IdMap<Option<RelTypeId>, Vec<AggAccum>>,
        type_order: Vec<Option<RelTypeId>>,
    },
    General {
        groups: IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>,
        scalar_idx: Option<SingleScalarIndex>,
    },
}

fn single_node_key_slot(key_specs: &[KeySpec], agg_specs: &[AggSpec]) -> Option<(usize, bool)> {
    if key_specs.is_empty() {
        return None;
    }
    let first_slot = match key_specs[0] {
        KeySpec::Node(s) | KeySpec::NodeProp(s, _) => s,
        KeySpec::Rel(_) | KeySpec::RelType(_) => return None,
    };
    let mut has_node = false;
    for key in key_specs {
        match key {
            KeySpec::Node(s) if *s == first_slot => {
                has_node = true;
            }
            KeySpec::NodeProp(s, _) if *s == first_slot => {}
            _ => return None,
        }
    }
    if has_node {
        Some((first_slot, false))
    } else if agg_specs.iter().all(|agg| !agg.is_distinct()) {
        Some((first_slot, true))
    } else {
        None
    }
}

pub(super) struct AggregateSink<'a> {
    pub(super) graph: &'a ExecGraph<'a>,
    chain: &'a Chain<'a>,
    params: &'a BTreeMap<String, Value>,
    pub(super) key_specs: Vec<KeySpec>,
    pub(super) agg_specs: Vec<AggSpec>,
    pub(super) storage: SinkStorage,
    bound_nodes: Vec<Option<NodeId>>,
    scratch_keys: Vec<Vec<Option<Value>>>,
    scratch_aggs: Vec<Vec<Option<Value>>>,
    scratch_rel_types: Vec<Vec<Option<RelTypeId>>>,
    pub(super) scratch_bytes: u64,
    _charge: WorkspaceCharge,
    pub(super) group_retained: RetainedTotal,
    pub(super) group_charge: WorkspaceCharge,
    /// The bindings of the head `MATCH` this sink folded: what PROFILE
    /// reports as the clause's rows when the fold answers it (#1580). A
    /// parallel run's workers each count their own and the coordinator
    /// merges them.
    pub(super) bindings: u64,
}

/// Sync a dynamic [`WorkspaceCharge`] with its [`RetainedTotal`] only when the
/// retained byte total has changed.
#[inline]
pub(super) fn sync_group_charge(
    retained: &RetainedTotal,
    charge: &mut WorkspaceCharge,
) -> Result<()> {
    let total = retained.total();
    if total != charge.bytes() {
        charge.resize_with(|| total)?;
    }
    Ok(())
}

/// Amortizes [`sync_group_charge`] across `BATCH_ROWS` group updates during
/// bulk group-map construction, with a mandatory [`Self::flush`] at the end.
#[derive(Default)]
pub(super) struct GroupChargeCadence {
    since_sync: usize,
}

impl GroupChargeCadence {
    #[inline]
    pub(super) fn tick(
        &mut self,
        retained: &RetainedTotal,
        charge: &mut WorkspaceCharge,
    ) -> Result<()> {
        self.since_sync += 1;
        if self.since_sync >= BATCH_ROWS {
            self.since_sync = 0;
            sync_group_charge(retained, charge)?;
        }
        Ok(())
    }

    #[inline]
    pub(super) fn flush(
        &mut self,
        retained: &RetainedTotal,
        charge: &mut WorkspaceCharge,
    ) -> Result<()> {
        self.since_sync = 0;
        sync_group_charge(retained, charge)
    }
}

#[inline]
fn checked_count(count: u128) -> Result<(u64, i64)> {
    let overflow = || relate_core::Error::semantic("count overflow");
    let tally = u64::try_from(count).map_err(|_| overflow())?;
    let delta = i64::try_from(tally).map_err(|_| overflow())?;
    Ok((tally, delta))
}

#[inline]
fn add_count_to_accs(accs: &mut [AggAccum], delta: i64) -> Result<()> {
    for acc in accs {
        acc.add_count(delta)?;
    }
    Ok(())
}

/// Record `count` folded bindings: the test counter and a sink's own
/// `tally`, which PROFILE reports as the head `MATCH`'s rows. A free function
/// over the field so a caller that holds other borrows of its sink can use it.
fn note_bindings(tally: &mut u64, count: u64) {
    note_path_bindings(count);
    *tally = tally.saturating_add(count);
}

impl<'a> AggregateSink<'a> {
    pub(super) fn new(
        graph: &'a ExecGraph<'a>,
        chain: &'a Chain<'a>,
        params: &'a BTreeMap<String, Value>,
        key_specs: Vec<KeySpec>,
        agg_specs: Vec<AggSpec>,
        nslots: usize,
    ) -> Result<Self> {
        let mut group_retained = graph.retain_bytes(0)?;

        let storage = if key_specs.is_empty() {
            group_retained.add_group_landing(
                graph,
                0,
                &[],
                0,
                SeatShape::of::<AggAccum>(agg_specs.len()),
            )?;
            let extra = boxed_distinct_seat_bytes(&agg_specs);
            if extra > 0 {
                group_retained.add_bytes(graph, extra)?;
            }
            SinkStorage::Ungrouped {
                accs: agg_specs.iter().map(AggAccum::new).collect(),
            }
        } else if let Some((slot, needs_post_merge)) = single_node_key_slot(&key_specs, &agg_specs)
        {
            SinkStorage::SingleNode {
                slot,
                needs_post_merge,
                groups: IdMap::default(),
                node_order: Vec::new(),
            }
        } else if let [KeySpec::RelType(slot)] = key_specs.as_slice() {
            SinkStorage::SingleRelType {
                slot: *slot,
                groups: IdMap::default(),
                type_order: Vec::new(),
            }
        } else {
            let scalar_idx = matches!(key_specs.as_slice(), [KeySpec::NodeProp(_, _)])
                .then(SingleScalarIndex::default);
            SinkStorage::General {
                groups: IndexMap::new(),
                scalar_idx,
            }
        };

        let is_single_id = matches!(
            storage,
            SinkStorage::SingleNode { .. } | SinkStorage::SingleRelType { .. }
        );
        let mut buf_bytes: u64 = 0;
        let mut scratch_keys = Vec::with_capacity(key_specs.len());
        for key in &key_specs {
            if !is_single_id && matches!(key, KeySpec::NodeProp(_, _) | KeySpec::RelType(_)) {
                scratch_keys.push(vec![None; BATCH_ROWS]);
                buf_bytes += crate::workspace::value_buffer_bytes(BATCH_ROWS);
            } else {
                scratch_keys.push(Vec::new());
            }
        }

        let mut scratch_aggs = Vec::with_capacity(agg_specs.len());
        for agg in &agg_specs {
            match agg {
                AggSpec::CountNodeProp { .. }
                | AggSpec::SumNodeProp { .. }
                | AggSpec::AvgNodeProp { .. }
                | AggSpec::MinNodeProp { .. }
                | AggSpec::MaxNodeProp { .. }
                | AggSpec::CollectNodeProp { .. } => {
                    scratch_aggs.push(vec![None; BATCH_ROWS]);
                    buf_bytes += crate::workspace::value_buffer_bytes(BATCH_ROWS);
                }
                _ => {
                    scratch_aggs.push(Vec::new());
                }
            }
        }

        let mut scratch_rel_types = Vec::new();
        for slot in key_specs
            .iter()
            .filter_map(|k| match *k {
                KeySpec::RelType(s) => Some(s),
                _ => None,
            })
            .chain(agg_specs.iter().filter_map(|a| match *a {
                AggSpec::CountRelType { slot, .. } => Some(slot),
                _ => None,
            }))
        {
            if scratch_rel_types.is_empty() {
                scratch_rel_types = vec![Vec::new(); chain.hops.len()];
            }
            if scratch_rel_types[slot].is_empty() {
                scratch_rel_types[slot] = vec![None; BATCH_ROWS];
            }
        }

        let _charge = WorkspaceCharge::retain(buf_bytes)?;
        let group_charge = WorkspaceCharge::retain_with(|| group_retained.total())?;

        Ok(Self {
            graph,
            chain,
            params,
            key_specs,
            agg_specs,
            storage,
            bound_nodes: vec![None; nslots],
            scratch_keys,
            scratch_aggs,
            scratch_rel_types,
            scratch_bytes: buf_bytes,
            _charge,
            group_retained,
            group_charge,
            bindings: 0,
        })
    }

    #[inline]
    fn sync_group_charge(&mut self) -> Result<()> {
        sync_group_charge(&self.group_retained, &mut self.group_charge)
    }

    /// Release all owned storage and workspace charges held by this sink
    /// (freeing heap buffers before releasing their charges), returning its
    /// key/aggregate specs so a clean replacement can be constructed without
    /// transient 2x peak charges.
    pub(super) fn into_specs_and_drop(self) -> (Vec<KeySpec>, Vec<AggSpec>) {
        let Self {
            key_specs,
            agg_specs,
            storage,
            scratch_keys,
            scratch_aggs,
            group_charge,
            _charge,
            ..
        } = self;
        drop((storage, scratch_keys, scratch_aggs));
        drop((group_charge, _charge));
        (key_specs, agg_specs)
    }

    pub(super) fn set_bound_nodes(&mut self, bound: Vec<Option<NodeId>>) {
        self.bound_nodes = bound;
    }

    /// Return the property tokens when this sink is `SingleNode` grouped solely
    /// by [`KeySpec::NodeProp`] keys on its grouping slot (`new()` guarantees
    /// `SingleNode` sinks always have non-empty `key_specs`), or `None`
    /// otherwise.
    pub(super) fn node_prop_keys(&self) -> Option<Vec<&relate_names::NamedToken<PropKeyId>>> {
        let SinkStorage::SingleNode { slot, .. } = self.storage else {
            return None;
        };
        self.key_specs
            .iter()
            .map(|k| match k {
                KeySpec::NodeProp(s, prop) if *s == slot => Some(prop),
                _ => None,
            })
            .collect()
    }

    /// Populate a `SingleNode` sink from pre-aggregated `(NodeId, count)` pairs,
    /// record the total matched `bindings` once via [`note_bindings`], and mark
    /// the surviving representative nodes as already grouped so
    /// `finish_single_node` emits them directly without post-merge.
    pub(super) fn finish_precounted_single_node(
        &mut self,
        counts: impl IntoIterator<Item = (NodeId, u64)>,
        bindings: u64,
    ) -> Result<()> {
        match &mut self.storage {
            SinkStorage::SingleNode {
                needs_post_merge,
                groups,
                node_order,
                ..
            } => {
                for (node, count) in counts {
                    let (_, delta) = checked_count(u128::from(count))?;
                    let accs = land_single_node(
                        self.graph,
                        &self.agg_specs,
                        groups,
                        node_order,
                        &mut self.group_retained,
                        node,
                    )?;
                    add_count_to_accs(accs, delta)?;
                }
                *needs_post_merge = false;
            }
            SinkStorage::Ungrouped { .. }
            | SinkStorage::SingleRelType { .. }
            | SinkStorage::General { .. } => {
                unreachable!("finish_precounted_single_node only called on SingleNode sinks")
            }
        }
        note_bindings(&mut self.bindings, bindings);
        self.sync_group_charge()
    }

    fn record_node_count(&mut self, node: NodeId, count: u128) -> Result<()> {
        let (bindings, delta) = checked_count(count)?;
        note_bindings(&mut self.bindings, bindings);
        let accs = match &mut self.storage {
            SinkStorage::Ungrouped { accs } => accs.as_mut_slice(),
            SinkStorage::SingleNode {
                groups, node_order, ..
            } => land_single_node(
                self.graph,
                &self.agg_specs,
                groups,
                node_order,
                &mut self.group_retained,
                node,
            )?,
            SinkStorage::SingleRelType { .. } | SinkStorage::General { .. } => {
                unreachable!("record_node_count only called on Ungrouped or SingleNode storage")
            }
        };
        add_count_to_accs(accs, delta)?;
        self.sync_group_charge()
    }

    fn record_chunk_count(&mut self, chunk: &MorselChunk, r: usize, count: u64) -> Result<()> {
        let (bindings, delta) = checked_count(u128::from(count))?;
        note_bindings(&mut self.bindings, bindings);
        let accs = match &mut self.storage {
            SinkStorage::Ungrouped { accs } => accs.as_mut_slice(),
            SinkStorage::SingleNode {
                slot,
                groups,
                node_order,
                ..
            } => land_single_node(
                self.graph,
                &self.agg_specs,
                groups,
                node_order,
                &mut self.group_retained,
                chunk.nodes[*slot][r],
            )?,
            SinkStorage::SingleRelType {
                slot,
                groups,
                type_order,
            } => land_single_key(
                self.graph,
                &self.agg_specs,
                groups,
                type_order,
                &mut self.group_retained,
                self.scratch_rel_types[*slot][r],
            )?,
            SinkStorage::General { groups, scalar_idx } => land_general(
                self.graph,
                &self.key_specs,
                &self.agg_specs,
                &self.scratch_keys,
                groups,
                scalar_idx.as_mut(),
                &mut self.group_retained,
                chunk,
                r,
            )?,
        };
        add_count_to_accs(accs, delta)?;
        self.sync_group_charge()
    }

    fn fetch_key_batches(&mut self, chunk: &MorselChunk) {
        let chunk_len = chunk.len();
        for (slot, buf) in self.scratch_rel_types.iter_mut().enumerate() {
            if !buf.is_empty() {
                self.graph
                    .rel_type_ids_batch(&chunk.rels[slot], &mut buf[..chunk_len]);
            }
        }
        if !matches!(
            self.storage,
            SinkStorage::SingleNode { .. } | SinkStorage::SingleRelType { .. }
        ) {
            for (idx, key) in self.key_specs.iter().enumerate() {
                match key {
                    KeySpec::NodeProp(slot, prop) => {
                        self.graph.node_prop_batch(
                            &chunk.nodes[*slot],
                            prop,
                            &mut self.scratch_keys[idx][0..chunk_len],
                        );
                    }
                    KeySpec::RelType(slot) => {
                        for (dst, &tid) in self.scratch_keys[idx][..chunk_len]
                            .iter_mut()
                            .zip(&self.scratch_rel_types[*slot][..chunk_len])
                        {
                            *dst = tid.map(|id| Value::String(self.graph.rel_type_name(id)));
                        }
                    }
                    KeySpec::Node(_) | KeySpec::Rel(_) => {}
                }
            }
        }
    }

    fn fetch_batches(&mut self, chunk: &MorselChunk) {
        let chunk_len = chunk.len();
        self.fetch_key_batches(chunk);
        for (idx, agg) in self.agg_specs.iter().enumerate() {
            let (slot, prop) = match agg {
                AggSpec::CountNodeProp { slot, prop, .. }
                | AggSpec::SumNodeProp { slot, prop, .. }
                | AggSpec::AvgNodeProp { slot, prop, .. }
                | AggSpec::MinNodeProp { slot, prop }
                | AggSpec::MaxNodeProp { slot, prop }
                | AggSpec::CollectNodeProp { slot, prop, .. } => (*slot, prop),
                _ => continue,
            };
            self.graph.node_prop_batch(
                &chunk.nodes[slot],
                prop,
                &mut self.scratch_aggs[idx][0..chunk_len],
            );
        }
    }
}

impl DegreeAggTarget for AggregateSink<'_> {
    fn group_mode(&self) -> AggGroupMode {
        match self.storage {
            SinkStorage::Ungrouped { .. } => AggGroupMode::Ungrouped,
            SinkStorage::SingleNode { slot, .. } => AggGroupMode::SingleNode(slot),
            SinkStorage::SingleRelType { .. } | SinkStorage::General { .. } => {
                AggGroupMode::General
            }
        }
    }

    fn key_uses_slot(&self, node_slot: usize, rel_slot: usize) -> bool {
        self.key_specs.iter().any(|k| match *k {
            KeySpec::Node(s) | KeySpec::NodeProp(s, _) => s == node_slot,
            KeySpec::Rel(s) | KeySpec::RelType(s) => s == rel_slot,
        })
    }

    fn fetch_key_batches(&mut self, chunk: &MorselChunk) {
        AggregateSink::fetch_key_batches(self, chunk);
    }

    fn record_node_count(&mut self, node: NodeId, count: u128) -> Result<()> {
        AggregateSink::record_node_count(self, node, count)
    }

    fn record_chunk_count(&mut self, chunk: &MorselChunk, r: usize, count: u64) -> Result<()> {
        AggregateSink::record_chunk_count(self, chunk, r, count)
    }
}

impl MorselSink for AggregateSink<'_> {
    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()> {
        let chunk_len = chunk.len();
        self.fetch_batches(chunk);

        let feed_ctx = FeedCtx {
            graph: self.graph,
            chain: self.chain,
            params: self.params,
            agg_specs: &self.agg_specs,
            scratch_aggs: &self.scratch_aggs,
            scratch_rel_types: &self.scratch_rel_types,
        };

        for r in 0..chunk_len {
            ctx.graph.cancel_tick()?;
            let mut skip = false;
            for (slot, bound) in self.bound_nodes.iter().enumerate() {
                if let Some(target_id) = bound {
                    if chunk.nodes[slot][r] != *target_id {
                        skip = true;
                        break;
                    }
                }
            }
            if skip {
                continue;
            }

            note_bindings(&mut self.bindings, 1);

            let accs = match &mut self.storage {
                SinkStorage::Ungrouped { accs } => accs.as_mut_slice(),
                SinkStorage::SingleNode {
                    slot,
                    groups,
                    node_order,
                    ..
                } => land_single_node(
                    self.graph,
                    &self.agg_specs,
                    groups,
                    node_order,
                    &mut self.group_retained,
                    chunk.nodes[*slot][r],
                )?,
                SinkStorage::SingleRelType {
                    slot,
                    groups,
                    type_order,
                } => land_single_key(
                    self.graph,
                    &self.agg_specs,
                    groups,
                    type_order,
                    &mut self.group_retained,
                    self.scratch_rel_types[*slot][r],
                )?,
                SinkStorage::General { groups, scalar_idx } => land_general(
                    self.graph,
                    &self.key_specs,
                    &self.agg_specs,
                    &self.scratch_keys,
                    groups,
                    scalar_idx.as_mut(),
                    &mut self.group_retained,
                    chunk,
                    r,
                )?,
            };
            feed_aggs(&feed_ctx, chunk, r, accs, &mut self.group_retained)?;
            sync_group_charge(&self.group_retained, &mut self.group_charge)?;
        }
        Ok(())
    }
}

pub(super) fn extract_bound_nodes(chain: &Chain<'_>, row: &Row) -> Option<Vec<Option<NodeId>>> {
    let nslots = chain.hops.len() + 1;
    let mut bound_nodes = vec![None; nslots];
    let mut row_mismatch = false;
    if let Some(var) = chain.start.pattern.variable.as_ref() {
        var.with_str(|s| {
            if let Some(val) = row.get(s) {
                if let Value::Node(n) = val {
                    bound_nodes[0] = Some(n.id);
                } else {
                    row_mismatch = true;
                }
            }
        });
    }
    for (j, hop) in chain.hops.iter().enumerate() {
        if let Some(var) = hop.target.pattern.variable.as_ref() {
            var.with_str(|s| {
                if let Some(val) = row.get(s) {
                    if let Value::Node(n) = val {
                        bound_nodes[j + 1] = Some(n.id);
                    } else {
                        row_mismatch = true;
                    }
                }
            });
        }
    }
    (!row_mismatch).then_some(bound_nodes)
}

fn any_rel_bound(patterns: &[PathPattern], rows: &[Row]) -> bool {
    patterns
        .iter()
        .flat_map(|path| &path.rels)
        .any(|rel| rows.iter().any(|row| rel_variable_row_bound(rel, row)))
}

/// Classify `output_items` into `(key_specs, agg_specs, ranks)` against `chain`.
pub(super) fn classify_output_specs(
    chain: &Chain<'_>,
    output_items: &[relate_ir::Projection],
    allow_rel_type: bool,
) -> Option<(Vec<KeySpec>, Vec<AggSpec>, Vec<Rank>)> {
    let mut key_specs = Vec::new();
    let mut agg_specs = Vec::new();
    let mut ranks = Vec::with_capacity(output_items.len());
    for item in output_items {
        if crate::eval::is_agg_expr(&item.expr) {
            let spec = classify_agg(chain, &item.expr, allow_rel_type)?;
            ranks.push(Rank::Agg(agg_specs.len()));
            agg_specs.push(spec);
        } else {
            let spec = classify_key(chain, &item.expr, allow_rel_type)?;
            ranks.push(Rank::Key(key_specs.len()));
            key_specs.push(spec);
        }
    }
    Some((key_specs, agg_specs, ranks))
}

/// Finalize a populated (or empty-input) [`AggregateSink`] into a [`FoldedReturn`].
pub(super) fn finish_aggregate_sink(
    graph: &ExecGraph<'_>,
    output: &super::agg_fold::FoldOutput<'_>,
    ranks: &[Rank],
    sink: AggregateSink<'_>,
) -> Result<FoldedReturn> {
    let AggregateSink {
        storage,
        mut group_retained,
        mut group_charge,
        key_specs,
        agg_specs,
        bindings,
        ..
    } = sink;

    let out: Vec<Row> = match storage {
        SinkStorage::Ungrouped { accs } => {
            vec![finish_accum_row(output.items, ranks, &[], accs)?]
        }
        SinkStorage::SingleNode {
            needs_post_merge,
            groups,
            node_order,
            ..
        } => {
            let mut rows = Vec::new();
            finish_single_node(
                graph,
                output.items,
                ranks,
                &key_specs,
                agg_specs.len(),
                needs_post_merge,
                groups,
                node_order,
                &mut group_retained,
                &mut group_charge,
                &mut rows,
            )?;
            rows
        }
        SinkStorage::SingleRelType {
            groups, type_order, ..
        } => {
            let mut rows = Vec::new();
            finish_single_rel_type(graph, output.items, ranks, groups, type_order, &mut rows)?;
            rows
        }
        SinkStorage::General { groups, .. } => {
            let mut rows = Vec::new();
            push_finished_group_rows(output.items, ranks, groups.into_values(), &mut rows)?;
            rows
        }
    };

    Ok(finish_folded_rows(graph, output, out)?.matched(bindings))
}

/// Composable morsel aggregate fold entry point.
pub(crate) fn try_fold_morsel_agg(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    let (graph, rows, params) = (ctx.graph, ctx.rows, ctx.params);
    let (patterns, where_clause, suffix) = (ctx.patterns, ctx.where_clause, ctx.tail);

    if crate::exec::hash_join_cross::cross_clause_hash_join_eligible_and_pays(
        graph,
        rows,
        patterns,
        where_clause,
        params,
    ) {
        return Ok(None);
    }

    let Some(output) = fold_agg_projection(suffix, params) else {
        return Ok(None);
    };

    if super::ordered_source::yields_to_node_id_extremum(
        graph,
        rows,
        patterns,
        where_clause,
        params,
        output.items,
    ) {
        return Ok(None);
    }

    if any_rel_bound(patterns, rows) {
        return Ok(None);
    }

    if patterns.iter().any(|p| p.has_path_name()) {
        return Ok(None);
    }

    // Unroll fixed-length quantified (`[:T*k]` / `->{k}` / `(()-[:T]->()){k}`)
    // before varlen/GPM diversion; leave `DISTINCT` aggregates over quantified
    // hops to `FrontierNfa` (O(V+E) BFS over `(node, state)` cells).
    let single_pattern = match patterns {
        [p] => {
            let has_distinct = output
                .items
                .iter()
                .any(|i| matches!(i.expr, relate_ir::Expr::Function { distinct: true, .. }));
            let quantified = p
                .elements
                .iter()
                .any(|e| matches!(e, relate_ir::PatternElement::Quantified(_)));
            if quantified && (has_distinct || super::kernels::kernels_stood_down(graph.base())) {
                None
            } else {
                matcher::chain_spelling(patterns).first().cloned()
            }
        }
        [_, _] => super::kernels::matcher::merge_two_one_hop_patterns(patterns),
        _ => None,
    };

    let has_unexpanded_varlen = |p: &PathPattern| {
        p.rels.iter().any(|r| r.quantification.is_var_length())
            || p.elements
                .iter()
                .any(|e| matches!(e, relate_ir::PatternElement::Quantified(_)))
    };
    let still_varlen = match &single_pattern {
        Some(p) => has_unexpanded_varlen(p),
        None => patterns.iter().any(has_unexpanded_varlen),
    };
    if still_varlen {
        if let Some(folded) = super::gpm::try_fold_gpm_parallel_count(
            graph,
            rows,
            patterns,
            where_clause,
            ctx.match_mode,
            &output,
            params,
        )? {
            return Ok(Some(folded));
        }
        return super::morsel_agg_varlen::try_fold_bounded_varlen(ctx, &output);
    }

    if patterns.len() == 2
        && patterns
            .iter()
            .all(|p| p.rels.is_empty() && p.nodes.len() == 1)
    {
        let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
        return super::morsel_agg_zero_hop_cartesian::try_fold_zero_hop_cartesian_count(
            graph,
            rows,
            (&patterns[0], &patterns[1]),
            &conjuncts,
            &output,
            params,
        );
    }

    let Some(path) = single_pattern else {
        return Ok(None);
    };
    let is_comma = patterns.len() == 2;
    let hop_count = path.rels.len();

    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    if hop_count == 0 {
        return super::morsel_agg_zero_hop::try_fold_zero_hop(
            graph, rows, &path, &conjuncts, &output, params,
        );
    }
    let direct_chain = matcher::compile_chain_in_scope(&path, &conjuncts, ctx.value_scope);
    let driving_split = if direct_chain.is_some() {
        None
    } else {
        super::morsel_agg_driving::split_driving_start_eqs(&path, &conjuncts, ctx.value_scope, rows)
    };
    let chain = match (direct_chain, driving_split.as_ref()) {
        (Some(chain), _) => chain,
        (None, Some(split)) => {
            let Some(chain) = super::morsel_agg_driving::compile_chain_or_split(
                &path,
                &conjuncts,
                Some(split),
                ctx.value_scope,
            ) else {
                return Ok(None);
            };
            chain
        }
        (None, None) => return Ok(None),
    };
    // Cyclic `k >= 3` chains (e.g. triangles `(a)-[:R]->(b)-[:R]->(c)-[:R]->(a)`)
    // belong to WCOJ Leapfrog Triejoin (`WcojIntersect`), not `morsel_agg`.
    if hop_count >= 3 && chain.hops.iter().any(|h| h.expand_into.is_some()) {
        return Ok(None);
    }

    if super::morsel_agg_driving::has_bound_hop_exists(&chain, rows) {
        return Ok(None);
    }

    let Some((key_specs, agg_specs, ranks)) =
        classify_output_specs(&chain, output.items, !graph.has_write_overlay())
    else {
        return Ok(None);
    };

    // Merged comma patterns only take Count aggregates; non-count aggregates
    // stay on the hub-join / pivot matcher.
    if is_comma && !agg_specs.iter().all(AggSpec::is_count) {
        return Ok(None);
    }

    // Standalone single-pattern ungrouped `k >= 2` pure-count chains belong to
    // `morsel_pipeline_count`, which layers `TwoHopDegreePlan` + `chain_dp` +
    // `BothEndDegreePlan` + `HeadHopDegreePlan` (including 2-hop tail-to-head
    // flip) + `TerminalHopCount` + parallel morsel count. Comma-spelled chains
    // (`is_comma`) stay here because `CountEntry` only opens single patterns.
    let exec_ctx = ExecCtx::new(graph, params).with_value_scope(ctx.value_scope);
    if !is_comma
        && !super::kernels::kernels_stood_down(graph.base())
        && key_specs.is_empty()
        && agg_specs.len() == 1
        && agg_specs[0].is_pure_count()
        && (hop_count > 2
            || (hop_count == 2 && rows.len() == 1 && rows[0].is_empty() && !output.has_order()))
    {
        return Ok(None);
    }

    let nslots = chain.hops.len() + 1;
    let mut sink = AggregateSink::new(graph, &chain, params, key_specs, agg_specs, nslots)?;

    if rows.is_empty() {
        return Ok(Some(finish_aggregate_sink(graph, &output, &ranks, sink)?));
    }

    let top_k_done = if driving_split.is_none()
        && rows.len() == 1
        && rows[0].is_empty()
        && matches!(sink.storage, SinkStorage::SingleNode { .. })
        && sink.agg_specs.iter().all(AggSpec::is_pure_count)
    {
        if let Some(top_k) = output.single_order_item_top_k(graph)? {
            if matches!(ranks.get(top_k.item), Some(Rank::Agg(idx)) if sink.agg_specs[*idx].is_pure_count())
            {
                let bound_slots = vec![false; nslots];
                if let Some(MorselAggDegreePlan::OneHop {
                    anchor_slot,
                    anchor_target,
                    proven,
                }) = MorselAggDegreePlan::prove(exec_ctx, &chain, &sink, &bound_slots)
                {
                    let compiled_slice = std::slice::from_ref(&path);
                    let scope = super::pushdown::match_scope(graph, &rows[0], compiled_slice);
                    let residual = super::pushdown::Residual::complete(&conjuncts, &scope);
                    let uniqueness = super::morsel_agg_single_node::single_node_key_uniqueness(
                        graph,
                        anchor_slot,
                        &anchor_target.pattern.labels,
                        &sink.key_specs,
                    );
                    super::morsel_agg_top_k::try_run_one_hop_degree_top_k(
                        exec_ctx,
                        anchor_target,
                        &proven,
                        &residual,
                        &uniqueness,
                        top_k,
                        &mut sink,
                    )?
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    let sink = if top_k_done {
        sink
    } else {
        let Some(sink) = super::morsel_agg_driving::run_driving_rows(
            exec_ctx,
            &chain,
            &path,
            &conjuncts,
            driving_split.as_ref(),
            rows,
            sink,
        )?
        else {
            return Ok(None);
        };
        sink
    };

    Ok(Some(finish_aggregate_sink(graph, &output, &ranks, sink)?))
}
