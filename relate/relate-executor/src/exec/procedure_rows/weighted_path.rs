//! Shared weighted-path search kit for `apoc.algo.dijkstra` (ADR-0823) and
//! `apoc.algo.kShortestPaths` (ADR-0934): argument parsing, relationship-type
//! filter parsing, binary-heap Dijkstra with optional node/edge exclusions,
//! workspace-budget charging, and `PATH` row materialization.

use std::cmp::Ordering as CmpOrdering;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Error, NodeId, Path, RelId, Result, Value};
use relate_ir::Direction;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::overlay::ExecGraph;
use crate::store::RelTypes;

/// Total-ordered finite non-negative `f64` wrapper for binary-heap Dijkstra.
#[derive(Clone, Copy, Debug)]
pub(super) struct OrderedCost(pub(super) f64);

impl PartialEq for OrderedCost {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for OrderedCost {}

impl PartialOrd for OrderedCost {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedCost {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.0.total_cmp(&other.0)
    }
}

/// One parsed arm of APOC's `relTypesAndDirections` filter string
/// (e.g. `"ROAD>"`, `"<RAIL"`, `"KNOWS"`, `""`, or `"ROAD>|RAIL<"`).
pub(super) struct HopFilter {
    dir: Direction,
    types: RelTypes,
}

impl HopFilter {
    /// Unfiltered fallback: any relationship type in either direction.
    fn any(graph: &ExecGraph<'_>) -> Self {
        Self {
            dir: Direction::Both,
            types: graph.rel_types::<&str>(&[]),
        }
    }
}

pub(super) fn parse_rel_filters(graph: &ExecGraph<'_>, spec: &str) -> Vec<HopFilter> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return vec![HopFilter::any(graph)];
    }
    let mut filters = Vec::new();
    for raw_part in trimmed.split('|') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let (dir, name) = if let Some(rest) = part.strip_prefix('<') {
            let rest = rest.trim();
            if let Some(inner) = rest.strip_suffix('>') {
                (Direction::Both, inner.trim())
            } else {
                (Direction::Incoming, rest)
            }
        } else if let Some(rest) = part.strip_suffix('>') {
            (Direction::Outgoing, rest.trim())
        } else {
            (Direction::Both, part)
        };
        let types = if name.is_empty() {
            graph.rel_types::<&str>(&[])
        } else {
            graph.rel_types(&[name])
        };
        filters.push(HopFilter { dir, types });
    }
    if filters.is_empty() {
        filters.push(HopFilter::any(graph));
    }
    filters
}

/// Parse one numeric weight (`Int` or `Float`), rejecting negative, non-finite,
/// and non-numeric values with a consistent argument error.
fn parse_non_negative_number(proc_name: &str, val: &Value, subject: &str) -> Result<f64> {
    match val {
        Value::Int(i) => {
            let w = *i as f64;
            if w < 0.0 {
                return Err(Error::argument_error(format!(
                    "{proc_name}: {subject} must be non-negative (got {w})"
                )));
            }
            Ok(w)
        }
        Value::Float(f) => {
            if !f.is_finite() || *f < 0.0 {
                return Err(Error::argument_error(format!(
                    "{proc_name}: {subject} must be finite and non-negative (got {f})"
                )));
            }
            Ok(*f)
        }
        _ => Err(Error::argument_error(format!(
            "{proc_name}: {subject} must be numeric"
        ))),
    }
}

fn parse_optional_default_weight(proc_name: &str, val: Option<&Value>) -> Result<Option<f64>> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Float(f)) if f.is_nan() => Ok(None),
        Some(v) => Ok(Some(parse_non_negative_number(
            proc_name,
            v,
            "defaultWeight",
        )?)),
    }
}

pub(super) fn edge_weight(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    rid: RelId,
    weight_prop: Option<&str>,
    default_weight: Option<f64>,
) -> Result<Option<f64>> {
    let raw = weight_prop.and_then(|prop| graph.rel_prop(rid, prop));
    match raw {
        None | Some(Value::Null) => Ok(default_weight),
        Some(v) => {
            let prop = weight_prop.expect("rel_prop only returns Some when weight_prop is Some");
            Ok(Some(parse_non_negative_number(
                proc_name,
                &v,
                &format!("edge property '{prop}'"),
            )?))
        }
    }
}

/// Extract one procedure argument: `Some(T)` when present and matching,
/// `None` when absent or `Null`, or a typed argument error otherwise.
fn typed_arg<'a, T>(
    proc_name: &str,
    args: &'a BTreeMap<String, Value>,
    key: &str,
    expected: &str,
    extract: impl FnOnce(&'a Value) -> Option<T>,
) -> Result<Option<T>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => extract(v).map(Some).ok_or_else(|| {
            Error::argument_error(format!("{proc_name}: {key} must be a {expected}"))
        }),
    }
}

/// Shared parsed arguments for `apoc.algo.dijkstra` and `apoc.algo.kShortestPaths`.
///
/// `parse_common_args` verifies that both endpoints exist in the snapshot and
/// returns `Ok(None)` when either endpoint is `Null`/missing or absent from
/// `graph`, so downstream search routines assume live endpoints.
pub(super) struct CommonAlgoArgs<'a> {
    pub(super) start_id: NodeId,
    pub(super) end_id: NodeId,
    pub(super) filters: Vec<HopFilter>,
    pub(super) weight_prop: Option<&'a str>,
    pub(super) default_weight: Option<f64>,
}

pub(super) fn parse_common_args<'a>(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    args: &'a BTreeMap<String, Value>,
) -> Result<Option<CommonAlgoArgs<'a>>> {
    let Some(start_id) = typed_arg(proc_name, args, "startNode", "NODE", |v| match v {
        Value::Node(n) => Some(n.id),
        _ => None,
    })?
    else {
        return Ok(None);
    };
    let Some(end_id) = typed_arg(proc_name, args, "endNode", "NODE", |v| match v {
        Value::Node(n) => Some(n.id),
        _ => None,
    })?
    else {
        return Ok(None);
    };
    if !graph.node_exists(start_id) || !graph.node_exists(end_id) {
        return Ok(None);
    }

    let rel_spec = typed_arg(
        proc_name,
        args,
        "relTypesAndDirections",
        "STRING",
        |v| match v {
            Value::String(s) => Some(s.as_ref()),
            _ => None,
        },
    )?;
    let weight_prop = typed_arg(
        proc_name,
        args,
        "weightPropertyName",
        "STRING",
        |v| match v {
            Value::String(s) if !s.is_empty() => Some(s.as_ref()),
            Value::String(_) => None,
            _ => None,
        },
    )?;
    let default_weight = parse_optional_default_weight(proc_name, args.get("defaultWeight"))?;
    let filters = parse_rel_filters(graph, rel_spec.unwrap_or(""));
    Ok(Some(CommonAlgoArgs {
        start_id,
        end_id,
        filters,
        weight_prop,
        default_weight,
    }))
}

/// Optional node/edge exclusions for Yen's spur searches (no graph mutation).
pub(super) struct SearchExclusions<'a> {
    pub(super) nodes: &'a FxHashSet<NodeId>,
    pub(super) edges: &'a FxHashSet<(NodeId, RelId)>,
}

/// Per-call search inputs for [`run_dijkstra`]: source node, optional Yen
/// exclusions, and the workspace-memory charge state.
pub(super) struct SearchRequest<'a> {
    pub(super) start_id: NodeId,
    pub(super) exclusions: Option<&'a SearchExclusions<'a>>,
    pub(super) charge: &'a mut WorkspaceCharge,
    pub(super) base_bytes: u64,
}

/// One weighted path discovered by [`run_dijkstra`].
#[derive(Clone, Debug)]
pub(super) struct WeightedPath {
    pub(super) nodes: Vec<NodeId>,
    pub(super) rels: Vec<RelId>,
    pub(super) weight: f64,
}

impl WeightedPath {
    /// Approximate retained workspace bytes for one path stored in Yen's
    /// accepted/candidate sets (accounts for the path's node/rel `Vec`s plus a
    /// duplicate `Vec<RelId>` dedup key in `seen_candidates` and struct
    /// overhead).
    pub(super) fn charged_bytes(&self) -> u64 {
        let nodes_b = (self.nodes.len() as u64).saturating_mul(8);
        let rels_b = (self.rels.len() as u64).saturating_mul(16);
        nodes_b.saturating_add(rels_b).saturating_add(96)
    }
}

fn state_bytes(dist_len: usize, prev_len: usize, heap_len: usize) -> u64 {
    let dist_b = (dist_len as u64).saturating_mul(24);
    let prev_b = (prev_len as u64).saturating_mul(32);
    let heap_b = (heap_len as u64).saturating_mul(24);
    dist_b.saturating_add(prev_b).saturating_add(heap_b)
}

fn charge_dijkstra_state(
    charge: &mut WorkspaceCharge,
    base_bytes: u64,
    dist_len: usize,
    prev_len: usize,
    heap_len: usize,
) -> Result<()> {
    charge.resize_with(|| base_bytes.saturating_add(state_bytes(dist_len, prev_len, heap_len)))
}

pub(super) fn run_dijkstra(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    common: &CommonAlgoArgs<'_>,
    req: SearchRequest<'_>,
) -> Result<Option<WeightedPath>> {
    let start_id = req.start_id;
    let end_id = common.end_id;
    let exclusions = req.exclusions;
    let charge = req.charge;
    let base_bytes = req.base_bytes;

    let mut dist: FxHashMap<NodeId, f64> = FxHashMap::default();
    let mut prev: FxHashMap<NodeId, (NodeId, RelId)> = FxHashMap::default();
    let mut heap: BinaryHeap<Reverse<(OrderedCost, NodeId)>> = BinaryHeap::new();

    dist.insert(start_id, 0.0);
    heap.push(Reverse((OrderedCost(0.0), start_id)));
    charge_dijkstra_state(charge, base_bytes, dist.len(), prev.len(), heap.len())?;

    let mut found_cost: Option<f64> = None;
    let mut expansions: usize = 0;

    while let Some(Reverse((OrderedCost(cost_u), u))) = heap.pop() {
        graph.cancel_tick()?;
        if let Some(&best_u) = dist.get(&u) {
            if cost_u > best_u {
                continue;
            }
        }
        if u == end_id {
            found_cost = Some(cost_u);
            break;
        }
        for filter in &common.filters {
            graph.try_for_each_neighbor_resolved(u, filter.dir, &filter.types, |rid| {
                expansions += 1;
                if (expansions & 0xff) == 0 {
                    graph.cancel_tick()?;
                }
                if exclusions.is_some_and(|ex| ex.edges.contains(&(u, rid))) {
                    return Ok(());
                }
                let Some((src, dst)) = graph.rel_ends(rid) else {
                    return Ok(());
                };
                let peer = if src == u { dst } else { src };
                if peer == u || exclusions.is_some_and(|ex| ex.nodes.contains(&peer)) {
                    return Ok(());
                }
                let Some(w) = edge_weight(
                    proc_name,
                    graph,
                    rid,
                    common.weight_prop,
                    common.default_weight,
                )?
                else {
                    return Ok(());
                };
                let next_cost = cost_u + w;
                if !next_cost.is_finite() {
                    return Err(Error::argument_error(format!(
                        "{proc_name}: path weight overflowed f64"
                    )));
                }
                let is_better = dist.get(&peer).is_none_or(|&best_v| next_cost < best_v);
                if is_better {
                    dist.insert(peer, next_cost);
                    prev.insert(peer, (u, rid));
                    heap.push(Reverse((OrderedCost(next_cost), peer)));
                    if (expansions & 0x3f) == 0 {
                        charge_dijkstra_state(
                            charge,
                            base_bytes,
                            dist.len(),
                            prev.len(),
                            heap.len(),
                        )?;
                    }
                }
                Ok(())
            })?;
        }
    }
    charge_dijkstra_state(charge, base_bytes, dist.len(), prev.len(), heap.len())?;

    let Some(weight) = found_cost else {
        return Ok(None);
    };

    let mut nodes = Vec::new();
    let mut rels = Vec::new();
    let mut cur = end_id;
    nodes.push(cur);
    while cur != start_id {
        let Some(&(p_node, p_rel)) = prev.get(&cur) else {
            return Err(Error::internal(format!(
                "{proc_name}: missing predecessor during path reconstruction"
            )));
        };
        rels.push(p_rel);
        nodes.push(p_node);
        cur = p_node;
    }
    nodes.reverse();
    rels.reverse();

    Ok(Some(WeightedPath {
        nodes,
        rels,
        weight,
    }))
}

pub(super) fn materialize_path_row(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    found: &WeightedPath,
) -> Result<BTreeMap<String, Value>> {
    let mut nodes = Vec::with_capacity(found.nodes.len());
    for &nid in &found.nodes {
        let Some(node) = graph.node(nid) else {
            return Err(Error::internal(format!(
                "{proc_name}: reached node missing from graph snapshot"
            )));
        };
        nodes.push(node);
    }
    let mut rels = Vec::with_capacity(found.rels.len());
    for &rid in &found.rels {
        let Some(rel) = graph.rel(rid) else {
            return Err(Error::internal(format!(
                "{proc_name}: reached relationship missing from graph snapshot"
            )));
        };
        rels.push(rel);
    }
    let path = Value::from_path(Path { nodes, rels });
    Ok(BTreeMap::from([
        ("path".into(), path),
        ("weight".into(), Value::Float(found.weight)),
    ]))
}
