//! Physical plan and composable physical operators (ADR-0914).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Error, NodeId, Result, Value};
use relate_names::{NamedToken, PropKeyId};

use crate::eval::bytecode::NodeBytecode;
use crate::graph::{OrderedPostedWalk, OrderedWalkStart};
use crate::overlay::ExecGraph;
use crate::row::Row;

/// An integer slot value in a physical operator's execution frame.
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code)]
pub(crate) enum SlotValue {
    #[default]
    Empty,
    Node(NodeId),
    Value(Value),
}

/// A resolved or parameter-bound index lookup key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LookupKey {
    Literal(Value),
    Param(Box<str>),
}

impl LookupKey {
    pub(crate) fn resolve(&self, params: &BTreeMap<String, Value>) -> Result<Value> {
        match self {
            Self::Literal(val) => Ok(val.clone()),
            Self::Param(name) => params
                .get(name.as_ref())
                .cloned()
                .ok_or_else(|| Error::parameters_missing([name.as_ref()])),
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Literal(v) => usize::try_from(v.logical_bytes()).unwrap_or(usize::MAX),
                Self::Param(p) => p.len(),
            }
    }
}

/// A `SKIP`/`LIMIT` bound: a non-negative literal, or a parameter resolved
/// and validated at open (the interpreter's `skip_limit_count`, so literal and
/// parameter errors match).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PageBound {
    Const(usize),
    Param(Box<str>),
}

impl PageBound {
    pub(crate) fn resolve(&self, params: &BTreeMap<String, Value>) -> Result<usize> {
        match self {
            Self::Const(n) => Ok(*n),
            Self::Param(name) => {
                let val = params
                    .get(name.as_ref())
                    .ok_or_else(|| Error::parameters_missing([name.as_ref()]))?;
                crate::exec::order::skip_limit_count(val)
            }
        }
    }

    /// Resolve and validate `skip` then `limit` in interpreter order, returning
    /// `Ok(None)` when `LIMIT 0` short-circuits the page.
    pub(crate) fn resolve_page(
        skip: &Self,
        limit: Option<&Self>,
        params: &BTreeMap<String, Value>,
    ) -> Result<Option<(usize, Option<usize>)>> {
        let skip = skip.resolve(params)?;
        let limit = limit.map(|b| b.resolve(params)).transpose()?;
        if limit == Some(0) {
            return Ok(None);
        }
        Ok(Some((skip, limit)))
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Const(_) => 0,
                Self::Param(p) => p.len(),
            }
    }
}

/// A projected physical expression evaluated over a slot frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PhysicalExpr {
    Literal(Value),
    Param(Box<str>),
    NodeProp {
        slot: u16,
        key: NamedToken<PropKeyId>,
    },
    NodeId(u16),
    ElementId(u16),
    Labels(u16),
    NodeSlot(u16),
    General {
        expr: relate_ir::Expr,
        bindings: Box<[(Box<str>, u16)]>,
    },
}

#[inline]
fn frame_node(frame: &[SlotValue], slot: u16) -> Option<NodeId> {
    match frame.get(slot as usize) {
        Some(SlotValue::Node(nid)) => Some(*nid),
        _ => None,
    }
}

/// The evaluator row a general expression reads: each binding's slot value
/// under its variable name. A binding whose slot is out of range or unset is
/// a plan defect, never a null.
pub(crate) fn row_from_slots(
    view: &ExecGraph<'_>,
    bindings: &[(Box<str>, u16)],
    frame: &[SlotValue],
) -> Result<Row> {
    let mut row = Row::new();
    for (name, slot) in bindings {
        let val = match frame.get(usize::from(*slot)) {
            Some(SlotValue::Node(nid)) => view.node_value(*nid),
            Some(SlotValue::Value(v)) => v.clone(),
            Some(SlotValue::Empty) | None => {
                return Err(Error::internal(format!(
                    "physical plan binds `{name}` to slot {slot}, which holds no value"
                )))
            }
        };
        row.insert_name(name.as_ref(), val);
    }
    Ok(row)
}

impl PhysicalExpr {
    pub(crate) fn eval(
        &self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        frame: &[SlotValue],
    ) -> Result<Value> {
        match self {
            Self::Literal(val) => Ok(val.clone()),
            Self::Param(name) => params
                .get(name.as_ref())
                .cloned()
                .ok_or_else(|| Error::parameters_missing([name.as_ref()])),
            Self::NodeProp { slot, key } => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                Ok(view.node_prop_resolved(nid, key).unwrap_or(Value::Null))
            }
            Self::NodeId(slot) => Ok(frame_node(frame, *slot).map_or(Value::Null, Value::Int)),
            Self::ElementId(slot) => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                let eid = relate_core::node_element_id(nid, view.namespace()).ok_or_else(|| {
                    Error::execution("elements of this namespace have no element ids")
                })?;
                Ok(Value::String(eid.into()))
            }
            Self::Labels(slot) => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                let Some(labels) = view.node_labels(nid) else {
                    return Ok(Value::Null);
                };
                Ok(Value::string_list(labels))
            }
            Self::NodeSlot(slot) => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                Ok(view.node_value(nid))
            }
            Self::General { expr, bindings } => {
                let row = row_from_slots(view, bindings, frame)?;
                crate::eval::eval(view, &row, expr, params)
            }
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Literal(v) => usize::try_from(v.logical_bytes()).unwrap_or(usize::MAX),
                Self::Param(p) => p.len(),
                Self::NodeProp { key, .. } => key.0.with_str(|text| text.len()),
                Self::NodeId(_) | Self::ElementId(_) | Self::Labels(_) | Self::NodeSlot(_) => 0,
                Self::General { bindings, .. } => bindings
                    .iter()
                    .map(|(b, _)| b.len() + std::mem::size_of::<(Box<str>, u16)>())
                    .sum::<usize>(),
            }
    }
}

/// Range-bound conjuncts on `(var, key_name)` resolved against `$params` at
/// statement open time to bound an [`PhysicalOp::OrderedIndexScan`] walk.
#[derive(Debug)]
pub(crate) struct OrderedWindow {
    pub(crate) var: relate_names::SmallName,
    pub(crate) key_name: relate_names::SmallName,
    pub(crate) conjuncts: Box<[relate_ir::Expr]>,
}

impl OrderedWindow {
    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.var.with_str(str::len)
            + self.key_name.with_str(str::len)
            + self.conjuncts.len() * std::mem::size_of::<relate_ir::Expr>()
    }
}

/// A resolved or parameter-bound `IN` list for [`PhysicalOp::NodeIndexMultiSeek`]
/// (ADR-1083 S4). Never caches parameter values.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LookupList {
    Literal(Box<[Value]>),
    Param(Box<str>),
}

/// Outcome of resolving a [`LookupList`] against statement parameters.
#[derive(Debug, PartialEq)]
pub(crate) enum ResolvedLookup<'a> {
    /// A list whose elements can all be probed via identity-keyed equality.
    Values(&'a [Value]),
    /// Missing parameter or non-list value (null, scalar, map): Cypher's
    /// general `IN` evaluator must run to preserve exact answers and errors.
    NotAList,
    /// List contains an element whose equality class is wider than identity
    /// (e.g. a named-zone DST `DateTime`), so the general evaluator must run.
    Unprobeable,
}

impl LookupList {
    /// Borrow the resolved list elements when the operand is a list whose
    /// members can be served by identity-keyed equality lookups.
    pub(crate) fn resolve<'a>(&'a self, params: &'a BTreeMap<String, Value>) -> ResolvedLookup<'a> {
        let slice = match self {
            Self::Literal(vals) => vals.as_ref(),
            Self::Param(name) => match params.get(name.as_ref()) {
                Some(Value::List(xs)) => xs.as_slice(),
                _ => return ResolvedLookup::NotAList,
            },
        };
        if slice
            .iter()
            .any(crate::group_key::identity_narrower_than_eq)
        {
            return ResolvedLookup::Unprobeable;
        }
        ResolvedLookup::Values(slice)
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Literal(vals) => {
                    vals.len() * std::mem::size_of::<Value>()
                        + vals
                            .iter()
                            .map(|v| usize::try_from(v.logical_bytes()).unwrap_or(usize::MAX))
                            .sum::<usize>()
                }
                Self::Param(p) => p.len(),
            }
    }
}

/// An ungrouped physical aggregate item (ADR-0499 O(1) memory, ADR-1083 S6).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PhysicalAgg {
    Count(PhysicalExpr),
    Min(PhysicalExpr),
    Max(PhysicalExpr),
}

impl PhysicalAgg {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Count(e) | Self::Min(e) | Self::Max(e) => e.estimated_bytes(),
            }
    }
}

/// Open-time posting-count budget for [`PhysicalOp::NodeIndexMultiSeek`]
/// (ADR-1083 S4). Stored directly on the seek operator and evaluated once in
/// [`PhysicalOp::open_arm`] under [`PhysicalOp::ChooseAccess`] so the seek
/// triple `(label, key, lookup)` is never duplicated and the choice is never
/// re-decided at execution time.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MultiSeekBudget {
    /// Unordered `n.k IN <list>` vs label scan: selective quarter of the label
    /// (`label_rows / 4`, floor 16).
    Unordered,
    /// Ordered `n.k IN <list>` under `ORDER BY n.k [ASC|DESC]` vs
    /// `OrderedIndexScan`: floor 64, and when `LIMIT` is present, bounded by
    /// `2 * (skip + limit)` clamped to `[64, max(label_rows, 64)]`.
    Ordered {
        skip: PageBound,
        limit: Option<PageBound>,
    },
}

impl MultiSeekBudget {
    fn cap(&self, params: &BTreeMap<String, Value>, label_rows: usize) -> Option<usize> {
        match self {
            Self::Unordered => Some((label_rows / 4).max(16)),
            Self::Ordered { skip, limit } => {
                let skip_n = skip.resolve(params).ok()?;
                let limit_n = match limit {
                    Some(b) => Some(b.resolve(params).ok()?),
                    None => None,
                };
                Some(match limit_n {
                    Some(lim) => skip_n
                        .saturating_add(lim)
                        .saturating_mul(2)
                        .max(64)
                        .min(label_rows.max(64)),
                    None => (label_rows / 4).max(64),
                })
            }
        }
    }

    pub(crate) fn admits(
        &self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        label: &str,
        key: &str,
        lookup: &LookupList,
    ) -> bool {
        if !view.has_no_pending_writes() || view.has_property_defaults() {
            return false;
        }
        let ResolvedLookup::Values(vals) = lookup.resolve(params) else {
            return false;
        };
        if vals.is_empty() {
            return true;
        }
        let label_rows = view.base().pattern_label_rows(label) as usize;
        let Some(cap) = self.cap(params, label_rows) else {
            return false;
        };
        view.lookup_range_in_cardinality_capped(&[label], key, vals, cap)
            .is_some()
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Unordered => 0,
                Self::Ordered { skip, limit } => {
                    skip.estimated_bytes() + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
            }
    }
}

/// One output-column sort key for grouped counts (`IndexGroupCount` / `GroupCount`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GroupOrderCol {
    pub(crate) col_idx: usize,
    pub(crate) ascending: bool,
}

/// Composable physical execution operators over fixed integer slot frames.
#[derive(Debug)]
pub(crate) enum PhysicalOp {
    ConstantProject {
        items: Box<[PhysicalExpr]>,
    },
    NodeIndexSeek {
        label: Box<str>,
        key: Box<str>,
        lookup: LookupKey,
        out_slot: u16,
    },
    /// Declared RANGE index membership seek (`n.k IN [v1, v2, ...]` or
    /// `n.k IN $list`, ADR-1083 S4). Priced once at open time by `budget`
    /// inside [`PhysicalOp::open_arm`] under [`PhysicalOp::ChooseAccess`];
    /// when `ordered` is `Some(direction)`, probes values in
    /// `Value::order_by_cmp` order so output satisfies `ORDER BY n.k`.
    NodeIndexMultiSeek {
        label: Box<str>,
        key: Box<str>,
        lookup: LookupList,
        ordered: Option<crate::graph::Extremum>,
        budget: MultiSeekBudget,
        out_slot: u16,
    },
    /// ID-ordered node scan: forward (`Extremum::Min`) or reverse (`Extremum::Max`).
    NodeScan {
        label: Option<Box<str>>,
        direction: crate::graph::Extremum,
        out_slot: u16,
    },
    /// Stops its slot-producing input after `limit` emitted frames.
    SlotLimit {
        input: Box<PhysicalOp>,
        limit: usize,
    },
    Filter {
        input: Box<PhysicalOp>,
        slot: u16,
        predicate: NodeBytecode,
    },
    Project {
        input: Box<PhysicalOp>,
        items: Box<[PhysicalExpr]>,
        slot_count: u16,
    },
    Limit {
        input: Box<PhysicalOp>,
        skip: PageBound,
        limit: Option<PageBound>,
    },
    /// A declared range index read in key order, one bounded chunk of ids at
    /// a time (ADR-1083). Eligibility is an open-time fact
    /// ([`PhysicalPlan::open`]); the walk is constructed once at open time.
    OrderedIndexScan {
        label: Box<str>,
        key: Box<str>,
        direction: crate::graph::Extremum,
        out_slot: u16,
        /// This scan's place in the walks [`PhysicalPlan::open`] builds.
        walk: u16,
        /// Optional range bounds on `(var, key)` resolved at open time.
        window: Option<Box<OrderedWindow>>,
    },
    /// Arms run in order, each opened only once the previous one is exhausted.
    Concat {
        arms: Box<[PhysicalOp]>,
    },
    /// A residual conjunct the node bytecode cannot express, evaluated by the
    /// general evaluator over the node variable.
    FilterExpr {
        input: Box<PhysicalOp>,
        expr: relate_ir::Expr,
        bindings: Box<[(Box<str>, u16)]>,
    },
    /// Bounded top-k (or full sort when `limit` is `None`) over a node slot's
    /// property key in Cypher `ORDER BY` order, ties by ascending `NodeId`
    /// (ADR-1083 S2). Retains at most `skip + limit` entries charged against
    /// the statement memory budget (ADR-0395).
    TopK {
        input: Box<PhysicalOp>,
        slot: u16,
        key: NamedToken<PropKeyId>,
        ascending: bool,
        skip: PageBound,
        limit: Option<PageBound>,
    },
    /// Open-time access choice (ADR-1083 §1): tries `preferred` at open time
    /// borrowing the cached plan (zero cloning); if ineligible, executes
    /// `fallback` (scan + `TopK` / `Aggregate` / `GroupCount`).
    ChooseAccess {
        preferred: Box<PhysicalOp>,
        fallback: Box<PhysicalOp>,
    },
    /// Streaming ungrouped aggregate over a slot-producing input (ADR-0499,
    /// ADR-1083 S6). Emits exactly one row.
    Aggregate {
        input: Box<PhysicalOp>,
        aggs: Box<[PhysicalAgg]>,
        slot_count: u16,
    },
    /// Index/columnar-backed ungrouped property folds (`min`/`max`/`count`)
    /// over one `(label, key)` (ADR-1083 S6), with optional pure range window.
    IndexFolds {
        label: Box<str>,
        key: Box<str>,
        folds: Box<[crate::graph::PropFold]>,
        window: Option<Box<OrderedWindow>>,
    },
    /// Index/columnar-backed grouped property count with O(1) null-group count
    /// in the committed-state window (ADR-0589, ADR-1083 §4 S6).
    IndexGroupCount {
        label: Box<str>,
        key: Box<str>,
        count_at: usize,
        order: Box<[GroupOrderCol]>,
        skip: PageBound,
        limit: Option<PageBound>,
    },
    /// General scan-based grouped property count over a slot-producing input
    /// (fallback for `IndexGroupCount` and `USING SCAN`).
    GroupCount {
        input: Box<PhysicalOp>,
        slot: u16,
        key: NamedToken<PropKeyId>,
        count_at: usize,
        order: Box<[GroupOrderCol]>,
        skip: PageBound,
        limit: Option<PageBound>,
    },
}

fn open_ordered_scan(
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    label: &str,
    key: &str,
    direction: crate::graph::Extremum,
    window: Option<&OrderedWindow>,
) -> Option<OrderedPostedWalk> {
    if view.has_property_defaults() || !view.sees_exact_base_stats() {
        return None;
    }
    let resolved_window = window.and_then(|w| {
        crate::exec::pushdown::RangeWindow::from_mixed_conjuncts(
            &w.var,
            &w.key_name,
            &w.conjuncts,
            params,
        )
    });
    resolved_window
        .and_then(|rw| {
            view.base().ordered_posted_walk_in_window_unrecorded(
                label,
                key,
                direction,
                view.snapshot_ts(),
                &rw.lower,
                &rw.upper,
            )
        })
        .or_else(|| {
            view.base().ordered_posted_walk_unrecorded(
                label,
                key,
                direction,
                view.snapshot_ts(),
                OrderedWalkStart::Open,
            )
        })
}

impl PhysicalOp {
    /// Open every ordered index read under one concrete operator arm (ADR-1083):
    /// returns the walks opened for that arm, or `None` if any ordered read is
    /// ineligible at open time.
    fn open_arm(
        &self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        walks: &mut Vec<Option<OrderedPostedWalk>>,
    ) -> bool {
        match self {
            Self::OrderedIndexScan {
                label,
                key,
                direction,
                walk,
                window,
                ..
            } => {
                let Some(opened) =
                    open_ordered_scan(view, params, label, key, *direction, window.as_deref())
                else {
                    return false;
                };
                let at = usize::from(*walk);
                if walks.len() <= at {
                    walks.resize_with(at + 1, || None);
                }
                walks[at] = Some(opened);
                true
            }
            Self::ChooseAccess {
                preferred,
                fallback,
            } => {
                let merge = |dst: &mut Vec<Option<OrderedPostedWalk>>,
                             src: Vec<Option<OrderedPostedWalk>>| {
                    if dst.len() < src.len() {
                        dst.resize_with(src.len(), || None);
                    }
                    for (slot, w) in src.into_iter().enumerate() {
                        if w.is_some() {
                            dst[slot] = w;
                        }
                    }
                };
                let mut pref_walks = Vec::new();
                if preferred.open_arm(view, params, &mut pref_walks) {
                    merge(walks, pref_walks);
                    true
                } else {
                    let mut fb_walks = Vec::new();
                    if fallback.open_arm(view, params, &mut fb_walks) {
                        merge(walks, fb_walks);
                        true
                    } else {
                        false
                    }
                }
            }
            Self::Filter { input, .. }
            | Self::FilterExpr { input, .. }
            | Self::Project { input, .. }
            | Self::Limit { input, .. }
            | Self::SlotLimit { input, .. }
            | Self::TopK { input, .. }
            | Self::Aggregate { input, .. }
            | Self::GroupCount { input, .. } => input.open_arm(view, params, walks),
            Self::IndexFolds { window, .. } => {
                if view.has_property_defaults() || !view.sees_exact_base_stats() {
                    return false;
                }
                if let Some(w) = window.as_deref() {
                    let refs: Vec<&relate_ir::Expr> = w.conjuncts.iter().collect();
                    if crate::exec::pushdown::RangeWindow::from_conjuncts(
                        &w.var,
                        &w.key_name,
                        &refs,
                        params,
                    )
                    .is_none()
                    {
                        return false;
                    }
                }
                true
            }
            Self::IndexGroupCount { .. } => {
                !view.has_property_defaults() && view.sees_exact_base_stats()
            }
            Self::Concat { arms } => arms.iter().all(|arm| arm.open_arm(view, params, walks)),
            Self::NodeIndexMultiSeek {
                label,
                key,
                lookup,
                budget,
                ..
            } => budget.admits(view, params, label, key, lookup),
            Self::ConstantProject { .. } | Self::NodeIndexSeek { .. } | Self::NodeScan { .. } => {
                true
            }
        }
    }

    /// Resolve any root `ChooseAccess` chain and open every ordered walk of
    /// the chosen arm in one step, borrowing the selected root (zero cloning).
    fn open<'a>(
        &'a self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
    ) -> Option<OpenedWalks<'a>> {
        self.open_resolved(view, params, None, false)
    }

    fn open_resolved<'a>(
        &'a self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        fallback_arm: Option<&'a Self>,
        _used_fallback: bool,
    ) -> Option<OpenedWalks<'a>> {
        match self {
            Self::ChooseAccess {
                preferred,
                fallback,
            } => preferred
                .open_resolved(view, params, Some(fallback), _used_fallback)
                .or_else(|| fallback.open_resolved(view, params, fallback_arm, true)),
            _ => {
                let mut walks = Vec::new();
                self.open_arm(view, params, &mut walks)
                    .then(|| OpenedWalks {
                        root: self,
                        fallback: fallback_arm,
                        walks: RefCell::new(walks),
                        #[cfg(test)]
                        used_fallback: _used_fallback,
                    })
            }
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::ConstantProject { items } => {
                    items.iter().map(|it| it.estimated_bytes()).sum::<usize>()
                        + items.len() * std::mem::size_of::<PhysicalExpr>()
                }
                Self::NodeIndexSeek {
                    label, key, lookup, ..
                } => label.len() + key.len() + lookup.estimated_bytes(),
                Self::NodeIndexMultiSeek {
                    label,
                    key,
                    lookup,
                    budget,
                    ..
                } => label.len() + key.len() + lookup.estimated_bytes() + budget.estimated_bytes(),
                Self::NodeScan { label, .. } => label.as_ref().map_or(0, |l| l.len()),
                Self::Filter {
                    input, predicate, ..
                } => input.estimated_bytes() + predicate.estimated_bytes(),
                Self::Project { input, items, .. } => {
                    input.estimated_bytes()
                        + items.iter().map(|it| it.estimated_bytes()).sum::<usize>()
                        + items.len() * std::mem::size_of::<PhysicalExpr>()
                }
                Self::Limit {
                    input, skip, limit, ..
                } => {
                    input.estimated_bytes()
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
                Self::OrderedIndexScan {
                    label, key, window, ..
                } => {
                    label.len()
                        + key.len()
                        + window.as_deref().map_or(0, OrderedWindow::estimated_bytes)
                }
                Self::Concat { arms } => arms
                    .iter()
                    .map(|arm| arm.estimated_bytes() + std::mem::size_of::<PhysicalOp>())
                    .sum::<usize>(),
                Self::FilterExpr {
                    input, bindings, ..
                } => {
                    input.estimated_bytes()
                        + bindings
                            .iter()
                            .map(|(b, _)| b.len() + std::mem::size_of::<(Box<str>, u16)>())
                            .sum::<usize>()
                }
                Self::TopK {
                    input,
                    key,
                    skip,
                    limit,
                    ..
                } => {
                    input.estimated_bytes()
                        + key.0.with_str(str::len)
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
                Self::ChooseAccess {
                    preferred,
                    fallback,
                } => preferred.estimated_bytes() + fallback.estimated_bytes(),
                Self::SlotLimit { input, .. } => input.estimated_bytes(),
                Self::Aggregate { input, aggs, .. } => {
                    input.estimated_bytes()
                        + aggs.iter().map(PhysicalAgg::estimated_bytes).sum::<usize>()
                }
                Self::IndexFolds {
                    label,
                    key,
                    folds,
                    window,
                } => {
                    label.len()
                        + key.len()
                        + folds.len() * std::mem::size_of::<crate::graph::PropFold>()
                        + window.as_deref().map_or(0, OrderedWindow::estimated_bytes)
                }
                Self::IndexGroupCount {
                    label,
                    key,
                    order,
                    skip,
                    limit,
                    ..
                } => {
                    label.len()
                        + key.len()
                        + order.len() * std::mem::size_of::<GroupOrderCol>()
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
                Self::GroupCount {
                    input,
                    key,
                    order,
                    skip,
                    limit,
                    ..
                } => {
                    input.estimated_bytes()
                        + key.0.with_str(str::len)
                        + order.len() * std::mem::size_of::<GroupOrderCol>()
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
            }
    }
}

/// The open-time state for a [`PhysicalPlan`]: the selected root operator, its
/// optional fallback (when `ChooseAccess` picked `preferred`), and its opened
/// ordered walks (zero plan cloning).
pub(crate) struct OpenedWalks<'a> {
    root: &'a PhysicalOp,
    fallback: Option<&'a PhysicalOp>,
    walks: RefCell<Vec<Option<OrderedPostedWalk>>>,
    #[cfg(test)]
    used_fallback: bool,
}

impl<'a> OpenedWalks<'a> {
    pub(crate) fn root(&self) -> &'a PhysicalOp {
        self.root
    }

    pub(crate) fn fallback(&self) -> Option<&'a PhysicalOp> {
        self.fallback
    }

    pub(crate) fn take(&self, walk: u16) -> Option<OrderedPostedWalk> {
        self.walks.borrow_mut().get_mut(usize::from(walk))?.take()
    }

    #[cfg(test)]
    pub(crate) fn used_fallback(&self) -> bool {
        self.used_fallback
    }
}

/// An immutable, cacheable physical execution plan (ADR-0914).
#[derive(Debug)]
pub struct PhysicalPlan {
    pub columns: Arc<[String]>,
    pub(crate) root: PhysicalOp,
    /// Clause index of the terminal `RETURN` inside the compiled single part
    /// (`0` for `[RETURN]`, `1` for `[MATCH, RETURN]`), stamped at compile time
    /// for `PROFILE` narration.
    pub(crate) return_clause: usize,
    /// Parameters referenced inside inline node pattern property maps
    /// (`MATCH (n:L {p: $x})`) that must satisfy [`crate::props::check_property_value`]
    /// at execution entry (LABS-668).
    pub(crate) pattern_prop_params: Box<[Box<str>]>,
}

impl PhysicalPlan {
    /// Open this cached plan on `view` with `params` (ADR-1083). `None` sends
    /// the statement to the interpreter before any row or column flows.
    pub(crate) fn open<'a>(
        &'a self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
    ) -> Option<OpenedWalks<'a>> {
        self.root.open(view, params)
    }

    pub fn estimated_bytes(&self) -> usize {
        let col_bytes = self
            .columns
            .iter()
            .map(|c| c.len() + std::mem::size_of::<String>())
            .sum::<usize>();
        let param_bytes = self
            .pattern_prop_params
            .iter()
            .map(|p| p.len() + std::mem::size_of::<Box<str>>())
            .sum::<usize>();
        std::mem::size_of::<Self>() + col_bytes + param_bytes + self.root.estimated_bytes()
    }
}
