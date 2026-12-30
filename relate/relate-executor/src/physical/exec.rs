//! Physical plan execution engine (ADR-0914).

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};

use super::plan::{row_from_slots, OpenedWalks, PhysicalOp, PhysicalPlan, SlotValue};
use crate::consumer::{BatchFlow, SinkStep, StreamSink, BATCH_ROWS};
use crate::ctx::ExecCtx;
use crate::exec::profile_tick::profile_tick;
use crate::exec::QueryResult;
use crate::graph::QueryStats;
use crate::metrics::{PlanMetricsSink, PlanMetricsSite};
use crate::overlay::ExecGraph;

/// Exclusive terminal mode for physical-plan read execution.
pub(crate) enum PhysicalTerminal<'a, 'b> {
    Materialize,
    Stream(&'a mut StreamSink<'b>),
    Profile(&'a dyn PlanMetricsSink),
}

/// Execute a read-only physical plan over `view` (inside the caller's
/// `begin_statement_entry` / `finish_statement` boundary).
pub(crate) fn execute_physical_read(
    view: &ExecGraph<'_>,
    plan: &PhysicalPlan,
    walks: &OpenedWalks<'_>,
    params: &BTreeMap<String, Value>,
    terminal: PhysicalTerminal<'_, '_>,
) -> Result<QueryResult> {
    debug_assert!(view.has_no_pending_writes());
    for name in plan.pattern_prop_params.iter() {
        let val = params
            .get(name.as_ref())
            .ok_or_else(|| Error::parameters_missing([name.as_ref()]))?;
        crate::props::check_property_value(val)?;
    }

    match terminal {
        PhysicalTerminal::Stream(sink) => {
            let flush_at = sink.flush_threshold();
            let mut columns_sent = false;
            let mut batch = Vec::new();
            let mut matched_rows = 0u64;
            let mut on_row = |row: Vec<Value>| -> Result<BatchFlow> {
                batch.push(row);
                if batch.len() >= flush_at {
                    view.check_cancelled()?;
                    let chunk = std::mem::take(&mut batch);
                    view.check_result_expansion(&chunk)?;
                    if !columns_sent {
                        sink.columns(&plan.columns)?;
                        columns_sent = true;
                    }
                    match sink.batch_step(chunk)? {
                        SinkStep::Continue => {}
                        SinkStep::CapReached => return Ok(BatchFlow::Stop),
                        SinkStep::Cancelled => return Err(Error::cancelled()),
                    }
                }
                Ok(BatchFlow::Continue)
            };
            emit_rows(
                walks.root(),
                view,
                walks,
                params,
                &mut on_row,
                &mut matched_rows,
            )?;
            if !columns_sent {
                sink.columns(&plan.columns)?;
            }
            if !batch.is_empty() {
                view.check_cancelled()?;
                view.check_result_expansion(&batch)?;
                if matches!(sink.batch_step(batch)?, SinkStep::Cancelled) {
                    return Err(Error::cancelled());
                }
            }
            Ok(QueryResult::new(
                plan.columns.to_vec(),
                Vec::new(),
                QueryStats::default(),
            ))
        }
        PhysicalTerminal::Materialize | PhysicalTerminal::Profile(_) => {
            let profiling = match terminal {
                PhysicalTerminal::Profile(sink) => {
                    let site = PlanMetricsSite::at(sink, 1, 0);
                    Some((site, profile_tick(view, site)))
                }
                PhysicalTerminal::Materialize | PhysicalTerminal::Stream(_) => None,
            };
            let mut matched_rows = 0u64;
            let mut rows = Vec::new();
            let mut retained = view.retain_bytes(0)?;
            let mut on_row = |row: Vec<Value>| -> Result<BatchFlow> {
                retained.add_row(view, &row)?;
                rows.push(row);
                Ok(BatchFlow::Continue)
            };
            emit_rows(
                walks.root(),
                view,
                walks,
                params,
                &mut on_row,
                &mut matched_rows,
            )?;
            if let Some((site, tick)) = profiling {
                tick.record_folded_values(Some(matched_rows), plan.return_clause, &rows);
                site.sink
                    .record_statement_memos(view.construct_memo_record());
            }
            Ok(QueryResult::new(
                plan.columns.to_vec(),
                rows,
                QueryStats::default(),
            ))
        }
    }
}

fn emit_rows(
    op: &PhysicalOp,
    view: &ExecGraph<'_>,
    walks: &OpenedWalks,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
    matched_rows: &mut u64,
) -> Result<BatchFlow> {
    match op {
        PhysicalOp::ConstantProject { items } => {
            let mut row = Vec::with_capacity(items.len());
            for item in items.iter() {
                row.push(item.eval(view, params, &[])?);
            }
            on_row(row)
        }
        PhysicalOp::Project {
            input,
            items,
            slot_count,
        } => {
            const STACK_SLOTS: usize = 8;
            let count = *slot_count as usize;
            let mut on_slot = |f: &[SlotValue]| -> Result<BatchFlow> {
                *matched_rows = matched_rows.saturating_add(1);
                let mut row = Vec::with_capacity(items.len());
                for item in items.iter() {
                    row.push(item.eval(view, params, f)?);
                }
                on_row(row)
            };
            if count <= STACK_SLOTS {
                let mut frame = [const { SlotValue::Empty }; STACK_SLOTS];
                emit_slots(
                    input,
                    view,
                    walks,
                    params,
                    &mut frame[..count],
                    &mut on_slot,
                )
            } else {
                let mut frame = vec![SlotValue::Empty; count];
                emit_slots(input, view, walks, params, &mut frame, &mut on_slot)
            }
        }
        PhysicalOp::Limit { input, skip, limit } => {
            let Some((skip, limit)) =
                super::plan::PageBound::resolve_page(skip, limit.as_ref(), params)?
            else {
                return Ok(BatchFlow::Stop);
            };
            let mut skipped = 0;
            let mut taken = 0;
            let mut on_inner = |row: Vec<Value>| -> Result<BatchFlow> {
                if skipped < skip {
                    skipped += 1;
                    return Ok(BatchFlow::Continue);
                }
                taken += 1;
                let flow = on_row(row)?;
                if limit.is_some_and(|lim| taken >= lim) {
                    return Ok(BatchFlow::Stop);
                }
                Ok(flow)
            };
            emit_rows(input, view, walks, params, &mut on_inner, matched_rows)
        }
        _ => Err(Error::internal(
            "physical execution expects root operator producing rows",
        )),
    }
}

fn emit_slots(
    op: &PhysicalOp,
    view: &ExecGraph<'_>,
    walks: &OpenedWalks,
    params: &BTreeMap<String, Value>,
    frame: &mut [SlotValue],
    on_slot: &mut dyn FnMut(&[SlotValue]) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    match op {
        PhysicalOp::NodeScan { label, out_slot } => {
            scan_nodes(view, label.as_deref(), *out_slot, frame, on_slot)
        }
        PhysicalOp::NodeIndexSeek {
            label,
            key,
            lookup,
            out_slot,
        } => {
            let val = lookup.resolve(params)?;
            if matches!(val, Value::Null) || matches!(val, Value::Float(f) if f.is_nan()) {
                return Ok(BatchFlow::Continue);
            }
            debug_assert!(view.has_no_pending_writes());
            let node_ids = crate::ctx::phase_seek(|| {
                Ok(view.base().lookup_single_prop_at(
                    label.as_ref(),
                    key.as_ref(),
                    &val,
                    view.snapshot_ts(),
                ))
            })?;
            for id in node_ids {
                view.cancel_tick()?;
                frame[*out_slot as usize] = SlotValue::Node(id);
                if matches!(on_slot(frame)?, BatchFlow::Stop) {
                    return Ok(BatchFlow::Stop);
                }
            }
            Ok(BatchFlow::Continue)
        }
        PhysicalOp::Filter {
            input,
            slot,
            predicate,
        } => {
            let ctx = ExecCtx::new(view, params);
            let mut prepared = predicate.prepare(ctx)?;
            let mut on_inner = |f: &[SlotValue]| -> Result<BatchFlow> {
                let SlotValue::Node(nid) = f[*slot as usize] else {
                    return Ok(BatchFlow::Continue);
                };
                if prepared.admits(ctx, nid)? {
                    on_slot(f)
                } else {
                    Ok(BatchFlow::Continue)
                }
            };
            emit_slots(input, view, walks, params, frame, &mut on_inner)
        }
        PhysicalOp::FilterExpr {
            input,
            expr,
            bindings,
        } => {
            let mut on_inner = |f: &[SlotValue]| -> Result<BatchFlow> {
                let row = row_from_slots(view, bindings, f)?;
                if crate::eval::predicate_holds(view, &row, expr, params)? {
                    on_slot(f)
                } else {
                    Ok(BatchFlow::Continue)
                }
            };
            emit_slots(input, view, walks, params, frame, &mut on_inner)
        }
        PhysicalOp::Concat { arms } => {
            for arm in arms.iter() {
                if matches!(
                    emit_slots(arm, view, walks, params, frame, on_slot)?,
                    BatchFlow::Stop
                ) {
                    return Ok(BatchFlow::Stop);
                }
            }
            Ok(BatchFlow::Continue)
        }
        PhysicalOp::OrderedIndexScan { walk, out_slot, .. } => {
            ordered_index_scan(view, walks, *walk, *out_slot, frame, on_slot)
        }
        PhysicalOp::TopK {
            input,
            slot,
            key,
            ascending,
            skip,
            limit,
        } => exec_topk(
            view,
            walks,
            params,
            frame,
            TopKSpec {
                input,
                slot: *slot,
                key,
                ascending: *ascending,
                skip,
                limit: limit.as_ref(),
            },
            on_slot,
        ),
        _ => Err(Error::internal(
            "physical slot execution unexpected input operator",
        )),
    }
}

/// Stream a declared range index's ids in key order, one bounded chunk at a
/// time: a `Stop` from the consumer ends the walk before the next chunk is
/// read. The walk was built at statement open ([`PhysicalPlan::open`]), so
/// an arm that opens late (a `DESC` index arm behind the null arm) finds it
/// ready; the index's read is recorded here, at the first chunk fetch, so an
/// arm that never opens leaves no read behind.
fn ordered_index_scan(
    view: &ExecGraph<'_>,
    walks: &OpenedWalks,
    walk: u16,
    out_slot: u16,
    frame: &mut [SlotValue],
    on_slot: &mut dyn FnMut(&[SlotValue]) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    debug_assert!(view.has_no_pending_writes());
    let Some(mut walk) = walks.take(walk) else {
        return Err(Error::internal(
            "an ordered physical scan opened twice or without its walk",
        ));
    };
    view.base().record_walk_read(&walk);
    while let Some(ids) = view
        .base()
        .next_ordered_chunk_at(&mut walk, BATCH_ROWS)
        .into_next()?
    {
        view.cancel_tick()?;
        crate::ctx::count_node_reads(ids.len() as u64);
        for id in ids {
            frame[out_slot as usize] = SlotValue::Node(id);
            if matches!(on_slot(frame)?, BatchFlow::Stop) {
                return Ok(BatchFlow::Stop);
            }
        }
    }
    Ok(BatchFlow::Continue)
}

fn scan_nodes(
    view: &ExecGraph<'_>,
    label: Option<&str>,
    out_slot: u16,
    frame: &mut [SlotValue],
    on_slot: &mut dyn FnMut(&[SlotValue]) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    use std::ops::ControlFlow;
    let mut flow = BatchFlow::Continue;
    let mut emit_chunk = |chunk: &[relate_core::NodeId]| -> Result<ControlFlow<()>> {
        let mut touched = 0u64;
        for &id in chunk {
            touched += 1;
            frame[out_slot as usize] = SlotValue::Node(id);
            if matches!(on_slot(frame)?, BatchFlow::Stop) {
                flow = BatchFlow::Stop;
                break;
            }
        }
        crate::ctx::count_node_reads(touched);
        Ok(match flow {
            BatchFlow::Continue => ControlFlow::Continue(()),
            BatchFlow::Stop => ControlFlow::Break(()),
        })
    };
    match label {
        Some(lbl) => {
            let lid = view.base().label_id(lbl);
            let range = crate::graph::LabelIdRange {
                min: None,
                max: None,
                direction: crate::graph::Extremum::Min,
            };
            view.for_each_label_chunk_in_bounds(lid, lbl, range, BATCH_ROWS, &mut emit_chunk)?;
        }
        None => {
            view.for_each_node_chunk(BATCH_ROWS, &mut emit_chunk)?;
        }
    }
    Ok(flow)
}

struct TopKSpec<'a> {
    input: &'a PhysicalOp,
    slot: u16,
    key: &'a relate_names::NamedToken<relate_names::PropKeyId>,
    ascending: bool,
    skip: &'a super::plan::PageBound,
    limit: Option<&'a super::plan::PageBound>,
}

/// Direction-free `TopK` entry: total order by `Value::order_by_cmp` then
/// ascending `NodeId`.
struct TopKEntry {
    key: Value,
    id: relate_core::NodeId,
}

impl TopKEntry {
    fn byte_size(&self) -> u64 {
        self.key
            .logical_bytes()
            .saturating_add(std::mem::size_of::<Self>() as u64)
    }

    fn cmp_dir(&self, other: &Self, ascending: bool) -> std::cmp::Ordering {
        match self.key.order_by_cmp(&other.key) {
            std::cmp::Ordering::Equal => self.id.cmp(&other.id),
            ord if ascending => ord,
            ord => ord.reverse(),
        }
    }
}

impl PartialEq for TopKEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for TopKEntry {}

impl PartialOrd for TopKEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopKEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.cmp_dir(other, true)
    }
}

/// Descending wrapper over [`TopKEntry`]: reverses key order while keeping
/// ascending `NodeId` tie-breaks, so `BinaryHeap::peek` is always the worst
/// retained entry for `DESC`.
struct DescEntry(TopKEntry);

impl PartialEq for DescEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for DescEntry {}

impl PartialOrd for DescEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DescEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp_dir(&other.0, false)
    }
}

enum TopKAccumulator {
    BoundedAsc {
        heap: std::collections::BinaryHeap<TopKEntry>,
        cap: usize,
    },
    BoundedDesc {
        heap: std::collections::BinaryHeap<DescEntry>,
        cap: usize,
    },
    All {
        entries: Vec<TopKEntry>,
        ascending: bool,
    },
}

fn push_bounded<T: Ord>(
    heap: &mut std::collections::BinaryHeap<T>,
    cap: usize,
    entry: T,
    entry_bytes: u64,
    evicted_bytes: impl Fn(&T) -> u64,
    view: &ExecGraph<'_>,
    charge: &mut relate_core::tokens::WorkspaceCharge,
) -> Result<()> {
    let full = heap.len() >= cap;
    let evicted = if full {
        let Some(worst) = heap.peek() else {
            return Ok(());
        };
        if !(entry < *worst) {
            return Ok(());
        }
        evicted_bytes(worst)
    } else {
        0
    };
    let net = charge
        .bytes()
        .saturating_add(entry_bytes)
        .saturating_sub(evicted);
    view.check_expression_allocation(net)?;
    charge.resize(net)?;
    if full {
        heap.pop();
    }
    heap.push(entry);
    Ok(())
}

impl TopKAccumulator {
    fn new(limit: Option<usize>, skip: usize, ascending: bool) -> Self {
        match limit {
            Some(lim) if ascending => Self::BoundedAsc {
                heap: std::collections::BinaryHeap::new(),
                cap: skip.saturating_add(lim),
            },
            Some(lim) => Self::BoundedDesc {
                heap: std::collections::BinaryHeap::new(),
                cap: skip.saturating_add(lim),
            },
            None => Self::All {
                entries: Vec::new(),
                ascending,
            },
        }
    }

    fn push(
        &mut self,
        entry: TopKEntry,
        view: &ExecGraph<'_>,
        charge: &mut relate_core::tokens::WorkspaceCharge,
    ) -> Result<()> {
        let bytes = entry.byte_size();
        match self {
            Self::BoundedAsc { heap, cap } => {
                push_bounded(heap, *cap, entry, bytes, TopKEntry::byte_size, view, charge)
            }
            Self::BoundedDesc { heap, cap } => push_bounded(
                heap,
                *cap,
                DescEntry(entry),
                bytes,
                |d| d.0.byte_size(),
                view,
                charge,
            ),
            Self::All { entries, .. } => {
                let net = charge.bytes().saturating_add(bytes);
                view.check_expression_allocation(net)?;
                charge.resize(net)?;
                entries.push(entry);
                Ok(())
            }
        }
    }

    fn finish(self) -> Vec<TopKEntry> {
        match self {
            Self::BoundedAsc { heap, .. } => heap.into_sorted_vec(),
            Self::BoundedDesc { heap, .. } => {
                heap.into_sorted_vec().into_iter().map(|d| d.0).collect()
            }
            Self::All {
                mut entries,
                ascending,
            } => {
                entries.sort_by(|a, b| a.cmp_dir(b, ascending));
                entries
            }
        }
    }
}

/// Bounded top-k (or full sort when `limit` is `None`) over a node slot's
/// property value, charging retained state against the statement memory budget
/// (ADR-0395, ADR-1083 S2).
fn exec_topk(
    view: &ExecGraph<'_>,
    walks: &OpenedWalks<'_>,
    params: &BTreeMap<String, Value>,
    frame: &mut [SlotValue],
    spec: TopKSpec<'_>,
    on_slot: &mut dyn FnMut(&[SlotValue]) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    let Some((skip, limit)) = super::plan::PageBound::resolve_page(spec.skip, spec.limit, params)?
    else {
        return Ok(BatchFlow::Stop);
    };

    let mut charge = relate_core::tokens::WorkspaceCharge::empty();
    let mut acc = TopKAccumulator::new(limit, skip, spec.ascending);
    let mut on_inner = |f: &[SlotValue]| -> Result<BatchFlow> {
        let SlotValue::Node(nid) = f[spec.slot as usize] else {
            return Ok(BatchFlow::Continue);
        };
        let entry = TopKEntry {
            key: view
                .node_prop_resolved(nid, spec.key)
                .unwrap_or(Value::Null),
            id: nid,
        };
        acc.push(entry, view, &mut charge)?;
        Ok(BatchFlow::Continue)
    };
    emit_slots(spec.input, view, walks, params, frame, &mut on_inner)?;
    // Honor the workspace calibration peak-hold hook while the retained sort
    // buffer is alive at peak (ADR-0395 / memory-controls calibration).
    relate_core::tokens::peak_hold(relate_core::tokens::peak_families::SORT);
    let sorted = acc.finish();

    for entry in sorted.into_iter().skip(skip) {
        view.cancel_tick()?;
        frame[spec.slot as usize] = SlotValue::Node(entry.id);
        if matches!(on_slot(frame)?, BatchFlow::Stop) {
            return Ok(BatchFlow::Stop);
        }
    }
    Ok(BatchFlow::Continue)
}
