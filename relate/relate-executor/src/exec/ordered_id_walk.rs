//! Chunked id-ordered node walk over either the committed base `IdVec`
//! (unlabeled) or a tiered ordered `LabelSet` (labeled, ADR-0898).

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use relate_core::{NodeId, Result, Value};
use relate_ir::{Expr, NodePattern};

use super::super::order_basis::OrderBasis;
use crate::graph::{Extremum, NodeScanRange};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{extract_id_bounds, IdBounds};
use crate::row::Row;

const ID_WALK_CHUNK: usize = 64;

fn is_descending(direction: Extremum) -> bool {
    matches!(direction, Extremum::Max)
}

fn slice_overflow_chunk(
    ids: &[NodeId],
    pos: usize,
    chunk_size: usize,
) -> (Vec<NodeId>, Option<usize>) {
    let next_end = (pos + chunk_size).min(ids.len());
    let chunk = ids[pos..next_end].to_vec();
    let remaining_pos = (next_end < ids.len()).then_some(next_end);
    (chunk, remaining_pos)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum OverflowState {
    Unloaded,
    Draining { ids: Vec<NodeId>, pos: usize },
}

enum OverflowStep {
    Chunk(Vec<NodeId>),
    LastChunk(Vec<NodeId>),
    Empty,
}

impl OverflowState {
    fn next_chunk(
        &mut self,
        chunk_size: usize,
        load: impl FnOnce() -> Vec<NodeId>,
    ) -> OverflowStep {
        match self {
            Self::Unloaded => {
                let ids = load();
                if ids.is_empty() {
                    return OverflowStep::Empty;
                }
                let (chunk, next_pos) = slice_overflow_chunk(&ids, 0, chunk_size);
                match next_pos {
                    Some(pos) => {
                        *self = Self::Draining { ids, pos };
                        OverflowStep::Chunk(chunk)
                    }
                    None => OverflowStep::LastChunk(chunk),
                }
            }
            Self::Draining { ids, pos } => {
                let (chunk, next_pos) = slice_overflow_chunk(ids, *pos, chunk_size);
                match next_pos {
                    Some(next) => {
                        *pos = next;
                        OverflowStep::Chunk(chunk)
                    }
                    None => OverflowStep::LastChunk(chunk),
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AllNodesPhase {
    OverflowBeforeDense {
        overflow: OverflowState,
        dense_start: usize,
        dense_end: usize,
    },
    Dense {
        start: usize,
        end: usize,
        overflow_after: bool,
    },
    OverflowAfterDense(OverflowState),
    Done,
}

impl AllNodesPhase {
    fn from_range(range: NodeScanRange, direction: Extremum) -> Self {
        let has_dense = range.start < range.end;
        match direction {
            Extremum::Max => {
                if range.include_overflow {
                    Self::OverflowBeforeDense {
                        overflow: OverflowState::Unloaded,
                        dense_start: range.start,
                        dense_end: range.end,
                    }
                } else if has_dense {
                    Self::Dense {
                        start: range.start,
                        end: range.end,
                        overflow_after: false,
                    }
                } else {
                    Self::Done
                }
            }
            Extremum::Min => {
                if has_dense {
                    Self::Dense {
                        start: range.start,
                        end: range.end,
                        overflow_after: range.include_overflow,
                    }
                } else if range.include_overflow {
                    Self::OverflowAfterDense(OverflowState::Unloaded)
                } else {
                    Self::Done
                }
            }
        }
    }

    fn after_overflow_before(dense_start: usize, dense_end: usize) -> Self {
        if dense_start < dense_end {
            Self::Dense {
                start: dense_start,
                end: dense_end,
                overflow_after: false,
            }
        } else {
            Self::Done
        }
    }

    fn after_dense(overflow_after: bool) -> Self {
        if overflow_after {
            Self::OverflowAfterDense(OverflowState::Unloaded)
        } else {
            Self::Done
        }
    }

    fn apply_dense_skip(&mut self, claimed: usize, descending: bool) {
        match self {
            Self::OverflowBeforeDense {
                dense_start,
                dense_end,
                ..
            } => skip_dense_bounds(dense_start, dense_end, claimed, descending),
            Self::Dense {
                start,
                end,
                overflow_after,
            } => {
                skip_dense_bounds(start, end, claimed, descending);
                if *start >= *end {
                    *self = Self::after_dense(*overflow_after);
                }
            }
            Self::OverflowAfterDense(_) | Self::Done => {}
        }
    }

    fn step_chunk(
        &mut self,
        direction: Extremum,
        chunk_size: usize,
        mut load_overflow: impl FnMut() -> Vec<NodeId>,
        mut next_dense: impl FnMut(usize, usize) -> Result<Vec<NodeId>>,
    ) -> Result<Option<Vec<NodeId>>> {
        let descending = is_descending(direction);
        loop {
            match self {
                Self::Done => return Ok(None),
                Self::OverflowBeforeDense {
                    overflow,
                    dense_start,
                    dense_end,
                } => {
                    let (ds, de) = (*dense_start, *dense_end);
                    match overflow.next_chunk(chunk_size, &mut load_overflow) {
                        OverflowStep::Chunk(chunk) => return Ok(Some(chunk)),
                        OverflowStep::LastChunk(chunk) => {
                            *self = Self::after_overflow_before(ds, de);
                            return Ok(Some(chunk));
                        }
                        OverflowStep::Empty => {
                            *self = Self::after_overflow_before(ds, de);
                        }
                    }
                }
                Self::Dense {
                    start,
                    end,
                    overflow_after,
                } => {
                    let (cur_start, cur_end, after) = (*start, *end, *overflow_after);
                    let out = next_dense(cur_start, cur_end)?;
                    let last_idx = out.last().map(|&last| {
                        usize::try_from(last).expect("dense node id slot is non-negative")
                    });
                    let (next_start, next_end) = if descending {
                        (cur_start, last_idx.unwrap_or(cur_start))
                    } else {
                        (
                            last_idx.map_or(cur_end, |idx| idx.saturating_add(1).min(cur_end)),
                            cur_end,
                        )
                    };
                    if next_start < next_end {
                        *start = next_start;
                        *end = next_end;
                    } else {
                        *self = Self::after_dense(after);
                    }
                    if !out.is_empty() {
                        return Ok(Some(out));
                    }
                }
                Self::OverflowAfterDense(overflow) => {
                    match overflow.next_chunk(chunk_size, &mut load_overflow) {
                        OverflowStep::Chunk(chunk) => return Ok(Some(chunk)),
                        OverflowStep::LastChunk(chunk) => {
                            *self = Self::Done;
                            return Ok(Some(chunk));
                        }
                        OverflowStep::Empty => {
                            *self = Self::Done;
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }
}

fn skip_dense_bounds(start: &mut usize, end: &mut usize, claimed: usize, descending: bool) {
    let mut range = NodeScanRange {
        start: *start,
        end: *end,
        include_overflow: false,
    };
    range.skip_leading(claimed, descending);
    *start = range.start;
    *end = range.end;
}

enum IdWalkMode {
    AllNodes {
        phase: AllNodesPhase,
        bounds: IdBounds,
    },
    Label {
        lid: relate_names::LabelId,
        min: Option<i64>,
        max: Option<i64>,
        cursor: Option<NodeId>,
    },
    Empty,
}

pub(crate) struct NodeIdWalk {
    mode: IdWalkMode,
    direction: Extremum,
}

impl NodeIdWalk {
    pub(crate) fn new(span: usize, bounds: Option<IdBounds>, direction: Extremum) -> Self {
        let bounds = bounds.unwrap_or_default();
        let range = bounds.to_scan_range(span);
        Self {
            mode: IdWalkMode::AllNodes {
                phase: AllNodesPhase::from_range(range, direction),
                bounds,
            },
            direction,
        }
    }

    pub(crate) fn for_label(
        lid: Option<relate_names::LabelId>,
        bounds: Option<IdBounds>,
        direction: Extremum,
    ) -> Self {
        let range_pair = bounds.unwrap_or_default().bounds_pair();
        let mode = match (lid, range_pair) {
            (Some(lid), Some((min, max))) => IdWalkMode::Label {
                lid,
                min,
                max,
                cursor: None,
            },
            _ => IdWalkMode::Empty,
        };
        Self { mode, direction }
    }

    pub(super) fn next_chunk(&mut self, graph: &ExecGraph<'_>) -> Result<Option<Vec<NodeId>>> {
        let direction = self.direction;
        let descending = is_descending(direction);
        match &mut self.mode {
            IdWalkMode::Empty => Ok(None),
            IdWalkMode::Label {
                lid,
                min,
                max,
                cursor,
            } => {
                let mut out = Vec::with_capacity(ID_WALK_CHUNK);
                graph.next_label_chunk_ordered(
                    *lid,
                    cursor,
                    crate::graph::LabelIdRange {
                        min: *min,
                        max: *max,
                        direction,
                    },
                    ID_WALK_CHUNK,
                    &mut out,
                )?;
                if out.is_empty() {
                    self.mode = IdWalkMode::Empty;
                    return Ok(None);
                }
                crate::ctx::count_node_reads(out.len() as u64);
                Ok(Some(out))
            }
            IdWalkMode::AllNodes { phase, bounds } => {
                let bounds = *bounds;
                let chunk = phase.step_chunk(
                    direction,
                    ID_WALK_CHUNK,
                    || {
                        if !graph.base().nodes_have_overflow() {
                            return Vec::new();
                        }
                        graph
                            .collect_node_overflow_ordered(descending)
                            .into_iter()
                            .filter(|&id| bounds.contains(id))
                            .collect()
                    },
                    |start, end| {
                        let mut out = Vec::with_capacity(ID_WALK_CHUNK);
                        let range = NodeScanRange {
                            start,
                            end,
                            include_overflow: false,
                        };
                        graph.for_each_node_chunk_in_range_ordered(
                            range,
                            ID_WALK_CHUNK,
                            None,
                            descending,
                            |slice| {
                                out.extend_from_slice(slice);
                                Ok(ControlFlow::Break(()))
                            },
                        )?;
                        Ok(out)
                    },
                )?;
                if let Some(chunk) = &chunk {
                    crate::ctx::count_node_reads(chunk.len() as u64);
                }
                Ok(chunk)
            }
        }
    }

    pub(crate) fn try_skip_dense(
        &mut self,
        graph: &ExecGraph<'_>,
        caps: &super::super::rider::ScanCaps<'_>,
        avail: usize,
    ) {
        let want = caps.dense_skip_budget().min(avail);
        if want == 0 {
            return;
        }
        let descending = is_descending(self.direction);
        match &mut self.mode {
            IdWalkMode::Empty => {}
            IdWalkMode::AllNodes { phase, .. } => {
                let claimed = caps.claim_dense_skip(want);
                phase.apply_dense_skip(claimed, descending);
            }
            IdWalkMode::Label { lid, cursor, .. } => {
                let Some(last_skipped) =
                    graph
                        .base()
                        .label_bucket_nth_id_if_len(*lid, avail, want - 1, self.direction)
                else {
                    return;
                };
                if !graph.sees_exact_base_stats() {
                    return;
                }
                let _ = caps.claim_dense_skip(want);
                if want >= avail {
                    self.mode = IdWalkMode::Empty;
                } else {
                    *cursor = Some(last_skipped);
                }
            }
        }
    }
}

pub(super) fn id_walk_eligible(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    var: &relate_names::SmallName,
) -> bool {
    np.properties.is_none()
        && np.labels_serve_by_name()
        && np.variable.as_ref() == Some(var)
        && row.get_name(var).is_none()
        && graph.sees_exact_base_stats()
}

fn is_small_int_list(expr: &Expr, params: &BTreeMap<String, Value>, max_len: usize) -> bool {
    match expr {
        Expr::List(xs) => xs.len() <= max_len && xs.iter().all(|v| matches!(v, Expr::Int(_))),
        Expr::Parameter(name) => match params.get(name) {
            Some(Value::List(xs)) => {
                xs.len() <= max_len && xs.iter().all(|v| matches!(v, Value::Int(_)))
            }
            _ => false,
        },
        Expr::RuntimeValue(Value::List(xs)) => {
            xs.len() <= max_len && xs.iter().all(|v| matches!(v, Value::Int(_)))
        }
        _ => false,
    }
}

pub(super) fn contains_small_id_in_list(
    var: &relate_names::SmallName,
    conjuncts: &[Expr],
    inline_where: Option<&Expr>,
    params: &BTreeMap<String, Value>,
) -> bool {
    let mut all: Vec<&Expr> = Vec::with_capacity(conjuncts.len() + 1);
    for c in conjuncts {
        super::super::pushdown::and_conjuncts(c, &mut all);
    }
    if let Some(w) = inline_where {
        super::super::pushdown::and_conjuncts(w, &mut all);
    }
    all.into_iter().any(|expr| {
        let Expr::Binary {
            op: relate_ir::BinaryOp::In,
            left,
            right,
        } = expr
        else {
            return false;
        };
        relate_ir::id_call_variable(left) == Some(var)
            && is_small_int_list(right, params, ID_WALK_CHUNK)
    })
}

pub(crate) fn ordered_node_id_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<(NodeIdWalk, Option<usize>)> {
    let OrderBasis::Id {
        var,
        direction,
        extra_vars,
    } = basis
    else {
        return None;
    };
    if !extra_vars.is_empty() || !id_walk_eligible(graph, np, row, var) {
        return None;
    }
    // A short literal or parameter id list fits in one walk chunk even when its
    // members span the label. Let the existing candidate funnel seek and
    // deduplicate them; the sink still owns direction and paging.
    if contains_small_id_in_list(var, conjuncts, np.where_clause.as_ref(), params) {
        return None;
    }
    let bounds = extract_id_bounds(var, conjuncts, np.where_clause.as_ref(), graph, row, params);
    let unfiltered = conjuncts.is_empty() && np.where_clause.is_none();
    if np.labels.is_empty() {
        let exact_avail = unfiltered.then(|| graph.exact_dense_node_span()).flatten();
        Some((
            NodeIdWalk::new(graph.base().node_scan_span(), bounds, *direction),
            exact_avail,
        ))
    } else {
        let lid = graph.base().smallest_interned_pattern_bucket(&np.labels);
        let exact_avail = (unfiltered && np.labels.len() == 1)
            .then(|| lid.and_then(|id| graph.exact_clean_label_count(id)))
            .flatten();
        Some((NodeIdWalk::for_label(lid, bounds, *direction), exact_avail))
    }
}

#[cfg(test)]
#[path = "ordered_id_walk_tests.rs"]
mod tests;
