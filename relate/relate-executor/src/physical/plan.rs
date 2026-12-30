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
    NodeScan {
        label: Option<Box<str>>,
        out_slot: u16,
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
    /// ([`PhysicalPlan::open_eligible`]); the walk re-checks it at construction.
    OrderedIndexScan {
        label: Box<str>,
        key: Box<str>,
        direction: crate::graph::Extremum,
        out_slot: u16,
        /// This scan's place in the walks [`PhysicalPlan::open`] builds.
        walk: u16,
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
}

impl PhysicalOp {
    /// Open every ordered index read under this operator (ADR-1083): the
    /// view must be the latest committed state ([`ExecGraph::sees_exact_base_stats`]
    /// — order-map completeness is a statement about it, because the
    /// unpostable mark is live-reconciled), the label must carry no property
    /// defaults (a cached plan cannot know of a default added after it
    /// compiled) and the walk itself must build (the index's order map is
    /// complete over one key family and no commit has landed since). Each
    /// walk is built here, before any row flows, so a decline here is the
    /// interpreter's and a later arm never finds its index gone. `false`
    /// declines the whole plan.
    fn open_walks(&self, view: &ExecGraph<'_>, walks: &mut Vec<Option<OrderedPostedWalk>>) -> bool {
        match self {
            Self::OrderedIndexScan {
                label,
                key,
                direction,
                walk,
                ..
            } => {
                if view.has_property_defaults() || !view.sees_exact_base_stats() {
                    return false;
                }
                let Some(opened) = view.base().ordered_posted_walk_unrecorded(
                    label,
                    key,
                    *direction,
                    view.snapshot_ts(),
                    OrderedWalkStart::Open,
                ) else {
                    return false;
                };
                let at = usize::from(*walk);
                if walks.len() <= at {
                    walks.resize_with(at + 1, || None);
                }
                walks[at] = Some(opened);
                true
            }
            Self::Filter { input, .. }
            | Self::FilterExpr { input, .. }
            | Self::Project { input, .. }
            | Self::Limit { input, .. } => input.open_walks(view, walks),
            Self::Concat { arms } => arms.iter().all(|arm| arm.open_walks(view, walks)),
            Self::ConstantProject { .. } | Self::NodeIndexSeek { .. } | Self::NodeScan { .. } => {
                true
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
                Self::OrderedIndexScan { label, key, .. } => label.len() + key.len(),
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
            }
    }
}

/// The ordered walks a plan opened with it, one per `OrderedIndexScan`: each
/// is taken once by the arm that reads it.
pub(crate) struct OpenedWalks(RefCell<Vec<Option<OrderedPostedWalk>>>);

impl OpenedWalks {
    pub(crate) fn take(&self, walk: u16) -> Option<OrderedPostedWalk> {
        self.0.borrow_mut().get_mut(usize::from(walk))?.take()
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
    /// Open this cached plan on `view` (ADR-1083). `None` sends the
    /// statement to the interpreter before any row or column flows.
    pub(crate) fn open(&self, view: &ExecGraph<'_>) -> Option<OpenedWalks> {
        let mut walks = Vec::new();
        self.root
            .open_walks(view, &mut walks)
            .then(|| OpenedWalks(RefCell::new(walks)))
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
