//! Weighted shortest-path procedure (`apoc.algo.dijkstra`) over live CSR
//! adjacency slices, respecting MVCC snapshot visibility, write-scratch
//! overlays, `CancelToken`, and `WorkspaceCharge` memory accounting.

use std::cmp::Ordering as CmpOrdering;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use relate_core::tokens::{workspace_accounting, WorkspaceCharge};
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
        self.0.total_cmp(&other.0).is_eq()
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

pub(super) fn parse_rel_filters(graph: &ExecGraph<'_>, spec: &str) -> Vec<HopFilter> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return vec![HopFilter {
            dir: Direction::Both,
            types: graph.rel_types::<&str>(&[]),
        }];
    }
    let mut filters = Vec::new();
    for raw_part in trimmed.split('|') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let (dir, type_str) = if let Some(rest) = part.strip_prefix('<') {
            if let Some(inner) = rest.strip_suffix('>') {
                (Direction::Both, inner.trim())
            } else {
                (Direction::Incoming, rest.trim())
            }
        } else if let Some(rest) = part.strip_suffix('>') {
            (Direction::Outgoing, rest.trim())
        } else {
            (Direction::Both, part)
        };
        let names: Vec<String> = if type_str.is_empty() {
            Vec::new()
        } else {
            vec![type_str.to_string()]
        };
        filters.push(HopFilter {
            dir,
            types: graph.rel_types(&names),
        });
    }
    if filters.is_empty() {
        filters.push(HopFilter {
            dir: Direction::Both,
            types: graph.rel_types::<&str>(&[]),
        });
    }
    filters
}

fn parse_optional_default_weight(proc_name: &str, val: Option<&Value>) -> Result<Option<f64>> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Int(i)) => {
            let w = *i as f64;
            if w < 0.0 {
                return Err(Error::argument_error(format!(
                    "{proc_name}: defaultWeight must be non-negative"
                )));
            }
            Ok(Some(w))
        }
        Some(Value::Float(f)) => {
            if f.is_nan() {
                // APOC treats NaN defaultWeight as "skip edges missing the weight property".
                return Ok(None);
            }
            if !f.is_finite() || *f < 0.0 {
                return Err(Error::argument_error(format!(
                    "{proc_name}: defaultWeight must be a finite non-negative number"
                )));
            }
            Ok(Some(*f))
        }
        Some(_) => Err(Error::argument_error(format!(
            "{proc_name}: defaultWeight must be a number or null"
        ))),
    }
}

pub(super) fn edge_weight(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    rid: RelId,
    weight_prop: &str,
    default_weight: Option<f64>,
) -> Result<Option<f64>> {
    let raw = if weight_prop.is_empty() {
        None
    } else {
        graph.rel_prop(rid, weight_prop)
    };
    match raw {
        None | Some(Value::Null) => Ok(default_weight),
        Some(Value::Int(i)) => {
            let w = i as f64;
            if w < 0.0 {
                return Err(Error::argument_error(format!(
                    "{proc_name}: negative edge weight {w} on property '{weight_prop}'"
                )));
            }
            Ok(Some(w))
        }
        Some(Value::Float(f)) => {
            if !f.is_finite() || f < 0.0 {
                return Err(Error::argument_error(format!(
                    "{proc_name}: invalid edge weight {f} on property '{weight_prop}' (must be finite and non-negative)"
                )));
            }
            Ok(Some(f))
        }
        Some(_) => Err(Error::argument_error(format!(
            "{proc_name}: edge property '{weight_prop}' must be numeric"
        ))),
    }
}

fn state_bytes(dist_len: usize, prev_len: usize, heap_len: usize) -> u64 {
    let dist_b = (dist_len as u64).saturating_mul(24);
    let prev_b = (prev_len as u64).saturating_mul(32);
    let heap_b = (heap_len as u64).saturating_mul(16);
    dist_b.saturating_add(prev_b).saturating_add(heap_b)
}

/// Shared parsed arguments for `apoc.algo.dijkstra` and `apoc.algo.kShortestPaths`.
pub(super) struct CommonAlgoArgs<'a> {
    pub(super) start_id: NodeId,
    pub(super) end_id: NodeId,
    pub(super) rel_spec: &'a str,
    pub(super) weight_prop: &'a str,
    pub(super) default_weight: Option<f64>,
}

pub(super) fn parse_common_args<'a>(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    args: &'a BTreeMap<String, Value>,
) -> Result<Option<CommonAlgoArgs<'a>>> {
    let start_id = match args.get("startNode") {
        Some(Value::Node(n)) => n.id,
        Some(Value::Null) | None => return Ok(None),
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{proc_name}: startNode must be a NODE"
            )))
        }
    };
    let end_id = match args.get("endNode") {
        Some(Value::Node(n)) => n.id,
        Some(Value::Null) | None => return Ok(None),
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{proc_name}: endNode must be a NODE"
            )))
        }
    };
    if !graph.node_exists(start_id) || !graph.node_exists(end_id) {
        return Ok(None);
    }

    let rel_spec = match args.get("relTypesAndDirections") {
        Some(Value::String(s)) => s.as_ref(),
        Some(Value::Null) | None => "",
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{proc_name}: relTypesAndDirections must be a STRING"
            )))
        }
    };
    let weight_prop = match args.get("weightPropertyName") {
        Some(Value::String(s)) => s.as_ref(),
        Some(Value::Null) | None => "",
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{proc_name}: weightPropertyName must be a STRING"
            )))
        }
    };
    let default_weight = parse_optional_default_weight(proc_name, args.get("defaultWeight"))?;
    Ok(Some(CommonAlgoArgs {
        start_id,
        end_id,
        rel_spec,
        weight_prop,
        default_weight,
    }))
}

/// Optional node/edge exclusions for Yen's spur searches (no graph mutation).
pub(super) struct SearchExclusions<'a> {
    pub(super) nodes: &'a FxHashSet<NodeId>,
    pub(super) edges: &'a FxHashSet<(NodeId, RelId)>,
}

/// One weighted path discovered by [`run_dijkstra`].
#[derive(Clone, Debug)]
pub(super) struct WeightedPath {
    pub(super) nodes: Vec<NodeId>,
    pub(super) rels: Vec<RelId>,
    pub(super) weight: f64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_dijkstra(
    proc_name: &str,
    graph: &ExecGraph<'_>,
    start_id: NodeId,
    end_id: NodeId,
    filters: &[HopFilter],
    weight_prop: &str,
    default_weight: Option<f64>,
    exclusions: Option<&SearchExclusions<'_>>,
    charge: &mut WorkspaceCharge,
    base_bytes: u64,
) -> Result<Option<WeightedPath>> {
    let account = workspace_accounting();
    let mut dist: FxHashMap<NodeId, f64> = FxHashMap::default();
    let mut prev: FxHashMap<NodeId, (NodeId, RelId)> = FxHashMap::default();
    let mut heap: BinaryHeap<Reverse<(OrderedCost, NodeId)>> = BinaryHeap::new();

    dist.insert(start_id, 0.0);
    heap.push(Reverse((OrderedCost(0.0), start_id)));
    if account {
        charge.resize(base_bytes.saturating_add(state_bytes(
            dist.len(),
            prev.len(),
            heap.len(),
        )))?;
    }

    let mut found_cost: Option<f64> = None;
    let mut expansions: usize = 0;
    let mut insertions: usize = 0;

    while let Some(Reverse((OrderedCost(cost), u))) = heap.pop() {
        graph.cancel_tick()?;
        if let Some(&best) = dist.get(&u) {
            if cost > best {
                continue;
            }
        }
        if u == end_id {
            found_cost = Some(cost);
            break;
        }
        for filter in filters {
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
                let Some(w) = edge_weight(proc_name, graph, rid, weight_prop, default_weight)?
                else {
                    return Ok(());
                };
                let next_cost = cost + w;
                if !next_cost.is_finite() {
                    return Err(Error::argument_error(format!(
                        "{proc_name}: path weight overflowed f64"
                    )));
                }
                let improved = match dist.get(&peer) {
                    Some(&cur) => next_cost < cur,
                    None => true,
                };
                if improved {
                    dist.insert(peer, next_cost);
                    prev.insert(peer, (u, rid));
                    heap.push(Reverse((OrderedCost(next_cost), peer)));
                    insertions += 1;
                    if account && (insertions & 0x3f) == 0 {
                        charge.resize(base_bytes.saturating_add(state_bytes(
                            dist.len(),
                            prev.len(),
                            heap.len(),
                        )))?;
                    }
                }
                Ok(())
            })?;
        }
    }
    if account {
        charge.resize(base_bytes.saturating_add(state_bytes(
            dist.len(),
            prev.len(),
            heap.len(),
        )))?;
    }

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
    node_ids: &[NodeId],
    rel_ids: &[RelId],
    weight: f64,
) -> Result<BTreeMap<String, Value>> {
    let mut nodes = Vec::with_capacity(node_ids.len());
    for &nid in node_ids {
        let Some(node) = graph.node(nid) else {
            return Err(Error::internal(format!(
                "{proc_name}: reached node missing from graph snapshot"
            )));
        };
        nodes.push(node);
    }
    let mut rels = Vec::with_capacity(rel_ids.len());
    for &rid in rel_ids {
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
        ("weight".into(), Value::Float(weight)),
    ]))
}

/// Produce rows for `CALL apoc.algo.dijkstra(startNode, endNode, relTypesAndDirections, weightPropertyName [, defaultWeight]) YIELD path, weight`.
pub(super) fn dijkstra_rows(
    graph: &ExecGraph<'_>,
    args: &BTreeMap<String, Value>,
) -> Result<Vec<BTreeMap<String, Value>>> {
    const PROC: &str = "apoc.algo.dijkstra";
    let Some(common) = parse_common_args(PROC, graph, args)? else {
        return Ok(Vec::new());
    };
    if common.start_id == common.end_id {
        if !graph.node_exists(common.start_id) {
            return Ok(Vec::new());
        }
        return Ok(vec![materialize_path_row(
            PROC,
            graph,
            &[common.start_id],
            &[],
            0.0,
        )?]);
    }

    let filters = parse_rel_filters(graph, common.rel_spec);
    let mut charge = WorkspaceCharge::empty();
    let Some(found) = run_dijkstra(
        PROC,
        graph,
        common.start_id,
        common.end_id,
        &filters,
        common.weight_prop,
        common.default_weight,
        None,
        &mut charge,
        0,
    )?
    else {
        return Ok(Vec::new());
    };

    Ok(vec![materialize_path_row(
        PROC,
        graph,
        &found.nodes,
        &found.rels,
        found.weight,
    )?])
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use relate_core::Value;

    use crate::exec::test_support::{exec_autocommit, exec_cypher, Builder};

    fn weighted_graph() -> crate::graph::Graph {
        let b = Builder::new();
        let a = b.prop_node("a", &["City"], &[("name", Value::String("A".into()))]);
        let m = b.prop_node("m", &["City"], &[("name", Value::String("M".into()))]);
        let c = b.prop_node("c", &["City"], &[("name", Value::String("C".into()))]);
        let d = b.prop_node("d", &["City"], &[("name", Value::String("D".into()))]);
        // Direct expensive road A -> C (cost 10), cheaper 2-hop road A -> M -> C (1.5 + 2.0 = 3.5)
        b.rel(a, c, "ROAD", &[("cost", Value::Float(10.0))]);
        b.rel(a, m, "ROAD", &[("cost", Value::Float(1.5))]);
        b.rel(m, c, "ROAD", &[("cost", Value::Int(2))]);
        // Unweighted rail edge A -> C
        b.rel(a, c, "RAIL", &[]);
        // Reverse-only edge D -> A (cost 4.0)
        b.rel(d, a, "ROAD", &[("cost", Value::Float(4.0))]);
        b.done()
    }

    #[test]
    fn dijkstra_directed_reverse_undirected_and_default_weight() {
        let g = weighted_graph();

        // Directed: 2-hop path (3.5) beats direct edge (10.0)
        let r = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'C'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>', 'cost') YIELD path, weight \
             RETURN [n IN nodes(path) | n.name] AS names, weight",
        );
        assert_eq!(
            r.rows,
            vec![vec![
                Value::List(Arc::new(vec![
                    Value::String("A".into()),
                    Value::String("M".into()),
                    Value::String("C".into()),
                ])),
                Value::Float(3.5),
            ]]
        );

        // Multi-type with defaultWeight: unweighted RAIL edge takes 1.0 and beats ROAD (3.5)
        let r_def = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'C'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>|RAIL>', 'cost', 1.0) YIELD path, weight \
             RETURN length(path) AS hops, weight",
        );
        assert_eq!(r_def.rows, vec![vec![Value::Int(1), Value::Float(1.0)]]);

        // Unreachable in forward direction (A -> D has no outgoing path)
        let r_unreach = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'D'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>', 'cost') YIELD path, weight \
             RETURN weight",
        );
        assert!(r_unreach.rows.is_empty());

        // Reverse direction (<ROAD) reaches D from A via D -> A (cost 4.0)
        let r_rev = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'D'}) \
             CALL apoc.algo.dijkstra(s, t, '<ROAD', 'cost') YIELD weight \
             RETURN weight",
        );
        assert_eq!(r_rev.rows, vec![vec![Value::Float(4.0)]]);

        // Same start and end yields 0.0 weight and 0-length path
        let r_same = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}) \
             CALL apoc.algo.dijkstra(s, s, 'ROAD>', 'cost') YIELD path, weight \
             RETURN length(path) AS hops, weight",
        );
        assert_eq!(r_same.rows, vec![vec![Value::Int(0), Value::Float(0.0)]]);
    }

    #[test]
    fn dijkstra_rejects_negative_edge_weight() {
        let b = Builder::new();
        let a = b.prop_node("a", &["City"], &[("name", Value::String("A".into()))]);
        let c = b.prop_node("c", &["City"], &[("name", Value::String("C".into()))]);
        b.rel(a, c, "ROAD", &[("cost", Value::Float(-1.0))]);
        let g = b.done();

        let Err(err) = exec_autocommit(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'C'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>', 'cost') YIELD weight RETURN weight",
        ) else {
            panic!("expected negative edge weight error");
        };
        assert!(
            err.to_string().contains("must be finite and non-negative"),
            "unexpected error: {err}"
        );
    }
}
