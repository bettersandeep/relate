//! Physical execution of aggregate operators (ADR-1083 S6):
//! `Aggregate`, `IndexFolds`, `IndexGroupCount`, and `GroupCount`.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_names::{NamedToken, PropKeyId};

use super::exec::{emit_rows, emit_slots};
use super::plan::{
    GroupOrderCol, OpenedWalks, OrderedWindow, PageBound, PhysicalAgg, PhysicalOp, SlotValue,
};
use crate::consumer::BatchFlow;
use crate::exec::catalog::count_value;
use crate::exec::pushdown::RangeWindow;
use crate::exec::shortcut_common::CountedGroups;
use crate::graph::{CountProbe, PropFold};
use crate::overlay::{ExecGraph, RetainedTotal};

enum AggState {
    Count(u64),
    Min(Option<Value>),
    Max(Option<Value>),
}

impl AggState {
    fn from_agg(agg: &PhysicalAgg) -> Self {
        match agg {
            PhysicalAgg::Count(_) => Self::Count(0),
            PhysicalAgg::Min(_) => Self::Min(None),
            PhysicalAgg::Max(_) => Self::Max(None),
        }
    }

    fn update(
        &mut self,
        agg: &PhysicalAgg,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        frame: &[SlotValue],
    ) -> Result<()> {
        match (self, agg) {
            (Self::Count(n), PhysicalAgg::Count(expr)) => {
                if !matches!(expr.eval(view, params, frame)?, Value::Null) {
                    *n = n.saturating_add(1);
                }
            }
            (Self::Min(slot), PhysicalAgg::Min(expr)) => {
                let val = expr.eval(view, params, frame)?;
                if !matches!(val, Value::Null)
                    && slot
                        .as_ref()
                        .is_none_or(|cur| val.order_by_cmp(cur).is_lt())
                {
                    *slot = Some(val);
                }
            }
            (Self::Max(slot), PhysicalAgg::Max(expr)) => {
                let val = expr.eval(view, params, frame)?;
                if !matches!(val, Value::Null)
                    && slot
                        .as_ref()
                        .is_none_or(|cur| val.order_by_cmp(cur).is_gt())
                {
                    *slot = Some(val);
                }
            }
            _ => {
                return Err(Error::internal(
                    "physical aggregate state drifted from its descriptor",
                ));
            }
        }
        Ok(())
    }

    fn finish(self) -> Value {
        match self {
            Self::Count(n) => count_value(n),
            Self::Min(v) | Self::Max(v) => v.unwrap_or(Value::Null),
        }
    }
}

/// Streaming ungrouped aggregate over a slot-producing input (ADR-0499 O(1)
/// memory). Emits exactly one row.
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_aggregate(
    input: &PhysicalOp,
    aggs: &[PhysicalAgg],
    slot_count: u16,
    view: &ExecGraph<'_>,
    walks: &OpenedWalks<'_>,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
    matched_rows: &mut u64,
) -> Result<BatchFlow> {
    const STACK_SLOTS: usize = 8;
    let count = slot_count as usize;
    let mut states: Vec<AggState> = aggs.iter().map(AggState::from_agg).collect();
    let mut on_slot = |f: &[SlotValue]| -> Result<BatchFlow> {
        *matched_rows = matched_rows.saturating_add(1);
        for (state, agg) in states.iter_mut().zip(aggs.iter()) {
            state.update(agg, view, params, f)?;
        }
        Ok(BatchFlow::Continue)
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
        )?;
    } else {
        let mut frame = vec![SlotValue::Empty; count];
        emit_slots(input, view, walks, params, &mut frame, &mut on_slot)?;
    }
    let row = states.into_iter().map(AggState::finish).collect();
    on_row(row)
}

/// Index/columnar-backed ungrouped property folds (`min`/`max`/`count`) over
/// one `(label, key)` with optional pure range window. Falls back to the
/// sibling scan-aggregate arm if the store declines or a concurrent commit
/// closes the exactness window.
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_index_folds(
    label: &str,
    key: &str,
    folds: &[PropFold],
    window: Option<&OrderedWindow>,
    view: &ExecGraph<'_>,
    walks: &OpenedWalks<'_>,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
    matched_rows: &mut u64,
) -> Result<BatchFlow> {
    let ts = view.snapshot_ts();
    let base = view.base();
    let resolved_window = match window {
        Some(w) => {
            let refs: Vec<&relate_ir::Expr> = w.conjuncts.iter().collect();
            match RangeWindow::from_conjuncts(&w.var, &w.key_name, &refs, params) {
                Some(rw) => Some(rw),
                None => return run_fallback(walks, view, params, on_row, matched_rows),
            }
        }
        None => None,
    };

    let row: Option<Vec<Value>> = if let Some(rw) = resolved_window {
        folds
            .iter()
            .map(|fold| {
                let extremum = fold.extremum()?;
                base.range_extremum_in_window_at(label, key, extremum, &rw.lower, &rw.upper, ts)
            })
            .collect()
    } else {
        let labels = [label.to_string()];
        let from_prop_store = if !base.range_serves_key(&labels, key) {
            base.prop_store_folds(&labels, key, folds, ts)
                .filter(|vals| vals.len() == folds.len())
        } else {
            None
        };
        if let Some(vals) = from_prop_store {
            Some(vals)
        } else {
            let mut vals = Vec::with_capacity(folds.len());
            let mut complete = true;
            for fold in folds {
                let val = match fold.extremum() {
                    Some(extremum) => base.range_extremum_at(label, key, extremum, ts),
                    None => {
                        let mut count = 0u64;
                        base.for_each_posted_value_at(label, key, ts, |_| {
                            count += 1;
                            Ok(())
                        })?
                        .map(|()| count_value(count))
                    }
                };
                match val {
                    Some(v) => vals.push(v),
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            complete.then_some(vals)
        }
    };

    let Some(row) = row.filter(|_| view.sees_exact_base_stats()) else {
        return run_fallback(walks, view, params, on_row, matched_rows);
    };
    *matched_rows = matched_rows.saturating_add(1);
    on_row(row)
}

/// Shared ordering, paging, and emission for grouped property counts.
#[allow(clippy::too_many_arguments)]
fn emit_counted_groups(
    groups: CountedGroups,
    count_at: usize,
    order: &[GroupOrderCol],
    skip: usize,
    limit: Option<usize>,
    view: &ExecGraph<'_>,
    retained: &mut RetainedTotal,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for (mut keys, count) in groups.into_entries() {
        keys.insert(count_at, count_value(count));
        retained.add_row(view, &keys)?;
        rows.push(keys);
    }
    if !order.is_empty() {
        rows.sort_by(|a, b| {
            for col in order {
                let ord = a[col.col_idx].order_by_cmp(&b[col.col_idx]);
                if !ord.is_eq() {
                    return if col.ascending { ord } else { ord.reverse() };
                }
            }
            std::cmp::Ordering::Equal
        });
    }
    let iter = rows.into_iter().skip(skip);
    for (emitted, row) in iter.enumerate() {
        if limit.is_some_and(|lim| emitted >= lim) {
            return Ok(BatchFlow::Stop);
        }
        view.cancel_tick()?;
        if matches!(on_row(row)?, BatchFlow::Stop) {
            return Ok(BatchFlow::Stop);
        }
    }
    Ok(BatchFlow::Continue)
}

/// Index/columnar-backed grouped property count with O(1) null-group count in
/// the committed-state window (ADR-0589, ADR-1083 §4).
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_index_group_count(
    label: &str,
    key: &str,
    count_at: usize,
    order: &[GroupOrderCol],
    skip: &PageBound,
    limit: Option<&PageBound>,
    view: &ExecGraph<'_>,
    walks: &OpenedWalks<'_>,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
    matched_rows: &mut u64,
) -> Result<BatchFlow> {
    let Some((skip_n, limit_n)) = PageBound::resolve_page(skip, limit, params)? else {
        return Ok(BatchFlow::Stop);
    };
    let ts = view.snapshot_ts();
    let base = view.base();
    let mut retained = view.retain_bytes(0)?;
    let mut groups = CountedGroups::new();

    let labels = [label.to_string()];
    let mut served = false;
    if !base.range_serves_key(&labels, key) {
        if let Some(pairs) = base.prop_store_grouped_counts(&labels, key, ts) {
            for (value, count) in pairs {
                groups.add_one(view, &mut retained, &value, count)?;
            }
            served = true;
        }
    }
    if !served {
        let Some(()) = base.for_each_posted_value_at(label, key, ts, |value| {
            groups.add_one(view, &mut retained, value, 1)
        })?
        else {
            return run_fallback(walks, view, params, on_row, matched_rows);
        };
    }

    let counted = groups.total_count();
    let Some(total) = base.windowed_stats_count(
        || view.sees_exact_base_stats(),
        CountProbe::Label(label.to_string()),
    ) else {
        return run_fallback(walks, view, params, on_row, matched_rows);
    };
    let Some(nulls) = total.checked_sub(counted) else {
        return run_fallback(walks, view, params, on_row, matched_rows);
    };
    if nulls > 0 {
        groups.add_one(view, &mut retained, &Value::Null, nulls)?;
    }
    if !view.sees_exact_base_stats() {
        return run_fallback(walks, view, params, on_row, matched_rows);
    }
    *matched_rows = matched_rows.saturating_add(total);
    emit_counted_groups(
        groups,
        count_at,
        order,
        skip_n,
        limit_n,
        view,
        &mut retained,
        on_row,
    )
}

/// General scan-based grouped property count (fallback for `IndexGroupCount`
/// and `USING SCAN`).
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_group_count(
    input: &PhysicalOp,
    slot: u16,
    key: &NamedToken<PropKeyId>,
    count_at: usize,
    order: &[GroupOrderCol],
    skip: &PageBound,
    limit: Option<&PageBound>,
    view: &ExecGraph<'_>,
    walks: &OpenedWalks<'_>,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
    matched_rows: &mut u64,
) -> Result<BatchFlow> {
    let Some((skip_n, limit_n)) = PageBound::resolve_page(skip, limit, params)? else {
        return Ok(BatchFlow::Stop);
    };
    let mut retained = view.retain_bytes(0)?;
    let mut groups = CountedGroups::new();
    let mut frame = [SlotValue::Empty];
    let mut on_slot = |f: &[SlotValue]| -> Result<BatchFlow> {
        let SlotValue::Node(nid) = f[slot as usize] else {
            return Ok(BatchFlow::Continue);
        };
        *matched_rows = matched_rows.saturating_add(1);
        let val = view.node_prop_resolved(nid, key).unwrap_or(Value::Null);
        groups.add_one(view, &mut retained, &val, 1)?;
        Ok(BatchFlow::Continue)
    };
    emit_slots(input, view, walks, params, &mut frame, &mut on_slot)?;
    emit_counted_groups(
        groups,
        count_at,
        order,
        skip_n,
        limit_n,
        view,
        &mut retained,
        on_row,
    )
}

fn run_fallback(
    walks: &OpenedWalks<'_>,
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
    matched_rows: &mut u64,
) -> Result<BatchFlow> {
    let Some(fallback) = walks.fallback() else {
        return Err(Error::internal(
            "index aggregate operator declined without a ChooseAccess fallback",
        ));
    };
    emit_rows(fallback, view, walks, params, on_row, matched_rows)
}
