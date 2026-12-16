//! Weighted k-shortest loopless paths procedure (`apoc.algo.kShortestPaths`,
//! ADR-0934) via Yen's algorithm over the shared binary-heap Dijkstra search
//! in [`super::dijkstra`].

use std::cmp::Ordering as CmpOrdering;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use relate_core::tokens::{workspace_accounting, WorkspaceCharge};
use relate_core::{Error, NodeId, RelId, Result, Value};
use rustc_hash::FxHashSet;

use super::dijkstra::{
    edge_weight, materialize_path_row, parse_common_args, parse_rel_filters, run_dijkstra,
    OrderedCost, SearchExclusions, WeightedPath,
};
use crate::overlay::ExecGraph;

const PROC: &str = "apoc.algo.kShortestPaths";
const MAX_K: usize = 64;

/// Candidate path in Yen's min-heap `B`, ordered by `(weight, discovery_seq)`
/// so equal-weight ties break deterministically by discovery order.
struct Candidate {
    cost: OrderedCost,
    seq: u64,
    path: WeightedPath,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cost == other.cost && self.seq == other.seq
    }
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.cost
            .cmp(&other.cost)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

fn parse_k(val: Option<&Value>) -> Result<usize> {
    match val {
        Some(Value::Int(i)) if (1..=MAX_K as i64).contains(i) => Ok(*i as usize),
        Some(Value::Int(i)) => Err(Error::argument_error(format!(
            "{PROC}: k must be between 1 and {MAX_K}, got {i}"
        ))),
        _ => Err(Error::argument_error(format!(
            "{PROC}: k must be an INTEGER between 1 and {MAX_K}"
        ))),
    }
}

fn path_bytes(p: &WeightedPath) -> u64 {
    let nodes_b = (p.nodes.len() as u64).saturating_mul(8);
    let rels_b = (p.rels.len() as u64).saturating_mul(8);
    nodes_b.saturating_add(rels_b).saturating_add(64)
}

/// Produce rows for `CALL apoc.algo.kShortestPaths(startNode, endNode, relTypesAndDirections, weightPropertyName, k [, defaultWeight]) YIELD path, weight`.
pub(super) fn k_shortest_paths_rows(
    graph: &ExecGraph<'_>,
    args: &BTreeMap<String, Value>,
) -> Result<Vec<BTreeMap<String, Value>>> {
    let k = parse_k(args.get("k"))?;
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
    let account = workspace_accounting();
    let mut charge = WorkspaceCharge::empty();

    let Some(first) = run_dijkstra(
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

    if k == 1 {
        return Ok(vec![materialize_path_row(
            PROC,
            graph,
            &first.nodes,
            &first.rels,
            first.weight,
        )?]);
    }

    let mut retained_bytes: u64 = path_bytes(&first);
    let mut accepted: Vec<WeightedPath> = Vec::with_capacity(k);
    let mut seen_candidates: FxHashSet<Vec<RelId>> = FxHashSet::default();
    seen_candidates.insert(first.rels.clone());
    retained_bytes = retained_bytes.saturating_add(path_bytes(&first));
    accepted.push(first);

    let mut candidates: BinaryHeap<Reverse<Candidate>> = BinaryHeap::new();
    let mut excluded_nodes: FxHashSet<NodeId> = FxHashSet::default();
    let mut excluded_edges: FxHashSet<(NodeId, RelId)> = FxHashSet::default();
    let mut next_seq: u64 = 0;

    if account {
        charge.resize(retained_bytes)?;
    }

    for prev_idx in 0..(k - 1) {
        let prev = accepted[prev_idx].clone();
        let mut root_weight: f64 = 0.0;

        for spur_idx in 0..prev.rels.len() {
            graph.cancel_tick()?;
            if spur_idx > 0 {
                let prev_rid = prev.rels[spur_idx - 1];
                let Some(w) = edge_weight(
                    PROC,
                    graph,
                    prev_rid,
                    common.weight_prop,
                    common.default_weight,
                )?
                else {
                    return Err(Error::internal(format!(
                        "{PROC}: root edge weight vanished during Yen spur search"
                    )));
                };
                root_weight += w;
            }

            let spur_node = prev.nodes[spur_idx];
            let root_nodes = &prev.nodes[..=spur_idx];
            let root_rels = &prev.rels[..spur_idx];

            excluded_nodes.clear();
            excluded_nodes.extend(prev.nodes[..spur_idx].iter().copied());

            excluded_edges.clear();
            for p in &accepted {
                if p.rels.len() > spur_idx
                    && p.nodes[..=spur_idx] == *root_nodes
                    && p.rels[..spur_idx] == *root_rels
                {
                    excluded_edges.insert((spur_node, p.rels[spur_idx]));
                }
            }

            let exclusions = SearchExclusions {
                nodes: &excluded_nodes,
                edges: &excluded_edges,
            };
            let Some(spur) = run_dijkstra(
                PROC,
                graph,
                spur_node,
                common.end_id,
                &filters,
                common.weight_prop,
                common.default_weight,
                Some(&exclusions),
                &mut charge,
                retained_bytes,
            )?
            else {
                continue;
            };

            let total_weight = root_weight + spur.weight;
            if !total_weight.is_finite() {
                return Err(Error::argument_error(format!(
                    "{PROC}: path weight overflowed f64"
                )));
            }

            let mut total_rels = Vec::with_capacity(root_rels.len() + spur.rels.len());
            total_rels.extend_from_slice(root_rels);
            total_rels.extend_from_slice(&spur.rels);

            if seen_candidates.insert(total_rels.clone()) {
                let mut total_nodes = Vec::with_capacity(spur_idx + spur.nodes.len());
                total_nodes.extend_from_slice(&prev.nodes[..spur_idx]);
                total_nodes.extend_from_slice(&spur.nodes);

                let candidate_path = WeightedPath {
                    nodes: total_nodes,
                    rels: total_rels,
                    weight: total_weight,
                };
                retained_bytes =
                    retained_bytes.saturating_add(path_bytes(&candidate_path).saturating_mul(2));
                if account {
                    charge.resize(retained_bytes)?;
                }
                candidates.push(Reverse(Candidate {
                    cost: OrderedCost(total_weight),
                    seq: next_seq,
                    path: candidate_path,
                }));
                next_seq += 1;
            }
        }

        let Some(Reverse(best)) = candidates.pop() else {
            break;
        };
        accepted.push(best.path);
    }

    let mut out = Vec::with_capacity(accepted.len());
    for p in &accepted {
        out.push(materialize_path_row(
            PROC, graph, &p.nodes, &p.rels, p.weight,
        )?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use relate_core::{NodeId, RelId, Value};

    use crate::exec::test_support::{exec_cypher, Builder};

    /// Exhaustive simple-path oracle over directed weighted edges, returning
    /// all loopless paths from `start` to `end` sorted by `(weight, rel_ids)`.
    fn exhaustive_simple_paths(
        edges: &[(usize, usize, f64, usize)],
        start: usize,
        end: usize,
    ) -> Vec<(f64, Vec<usize>)> {
        let mut results = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(start);
        let mut cur_rels = Vec::new();
        fn dfs(
            edges: &[(usize, usize, f64, usize)],
            u: usize,
            end: usize,
            cost: f64,
            visited: &mut HashSet<usize>,
            cur_rels: &mut Vec<usize>,
            results: &mut Vec<(f64, Vec<usize>)>,
        ) {
            if u == end {
                results.push((cost, cur_rels.clone()));
                return;
            }
            for &(src, dst, w, eid) in edges {
                if src == u && visited.insert(dst) {
                    cur_rels.push(eid);
                    dfs(edges, dst, end, cost + w, visited, cur_rels, results);
                    cur_rels.pop();
                    visited.remove(&dst);
                }
            }
        }
        dfs(
            edges,
            start,
            end,
            0.0,
            &mut visited,
            &mut cur_rels,
            &mut results,
        );
        results.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        results
    }

    #[test]
    fn k_shortest_paths_returns_fallback_routes_in_cost_order() {
        let b = Builder::new();
        let a = b.node("a", &["A"]);
        let t = b.node("t", &["T"]);
        let x1 = b.node("x1", &["X"]);
        let x2 = b.node("x2", &["X"]);
        let x3 = b.node("x3", &["X"]);
        b.rel(a, t, "ROAD", &[("w", Value::Int(12))]);
        b.rel(a, x1, "ROAD", &[("w", Value::Int(1))]);
        b.rel(x1, t, "ROAD", &[("w", Value::Int(1))]);
        b.rel(a, x2, "ROAD", &[("w", Value::Int(1))]);
        b.rel(x2, x3, "ROAD", &[("w", Value::Int(1))]);
        b.rel(x3, t, "ROAD", &[("w", Value::Int(1))]);
        let g = b.done();

        let res = exec_cypher(
            &g,
            "MATCH (a:A), (t:T) \
             CALL apoc.algo.kShortestPaths(a, t, 'ROAD>', 'w', 2) \
             YIELD path, weight \
             RETURN length(path) AS hops, weight",
        );
        assert_eq!(
            res.rows,
            vec![
                vec![Value::Int(2), Value::Float(2.0)],
                vec![Value::Int(3), Value::Float(3.0)],
            ]
        );

        let all = exec_cypher(
            &g,
            "MATCH (a:A), (t:T) \
             CALL apoc.algo.kShortestPaths(a, t, 'ROAD>', 'w', 10) \
             YIELD path, weight \
             RETURN length(path) AS hops, weight",
        );
        assert_eq!(
            all.rows,
            vec![
                vec![Value::Int(2), Value::Float(2.0)],
                vec![Value::Int(3), Value::Float(3.0)],
                vec![Value::Int(1), Value::Float(12.0)],
            ]
        );
    }

    #[test]
    fn k_shortest_paths_matches_exhaustive_oracle_with_parallel_edges_cycles_and_ties() {
        // Directed graph with parallel edges, cycles, and equal-weight ties.
        let edges: Vec<(usize, usize, f64, usize)> = vec![
            (0, 1, 1.0, 0),
            (0, 1, 2.0, 1), // parallel edge
            (1, 2, 1.0, 2),
            (1, 2, 1.0, 3), // parallel equal-weight edge
            (2, 0, 0.5, 4), // cycle back to start
            (2, 1, 0.5, 5), // inner cycle
            (0, 2, 3.0, 6),
            (0, 3, 2.0, 7),
            (3, 2, 1.0, 8),
            (3, 1, 0.5, 9),
            (1, 3, 0.5, 10),
            (2, 4, 1.0, 11),
            (3, 4, 2.0, 12),
            (1, 4, 5.0, 13),
        ];
        let g = crate::graph::Graph::default();
        g.begin_write().unwrap();
        let node_ids: Vec<NodeId> = (0..5)
            .map(|i| {
                g.create_node(
                    vec!["N".into()],
                    BTreeMap::from([("id".into(), Value::Int(i as i64))]),
                )
                .unwrap()
            })
            .collect();
        let mut rid_to_eid: BTreeMap<RelId, usize> = BTreeMap::new();
        for &(src, dst, w, eid) in &edges {
            let rid = g
                .create_rel(
                    node_ids[src],
                    node_ids[dst],
                    "R".into(),
                    BTreeMap::from([("w".into(), Value::Float(w))]),
                )
                .unwrap();
            rid_to_eid.insert(rid, eid);
        }
        g.commit_write();

        let oracle = exhaustive_simple_paths(&edges, 0, 4);
        for k in [1_usize, 3, 10, 64] {
            let res = exec_cypher(
                &g,
                &format!(
                    "MATCH (s:N {{id: 0}}), (t:N {{id: 4}}) \
                     CALL apoc.algo.kShortestPaths(s, t, 'R>', 'w', {k}) \
                     YIELD path, weight \
                     RETURN path, weight"
                ),
            );
            let want_len = k.min(oracle.len());
            assert_eq!(res.rows.len(), want_len, "k={k}");
            let mut seen_rel_seqs: HashSet<Vec<usize>> = HashSet::new();
            for (idx, row) in res.rows.iter().enumerate() {
                let Value::Path(p) = &row[0] else {
                    panic!("expected Path");
                };
                let Value::Float(w) = row[1] else {
                    panic!("expected Float");
                };
                // Cost matches the idx-th cheapest simple path in the oracle.
                assert!(
                    (w - oracle[idx].0).abs() < 1e-9,
                    "k={k} idx={idx}: got {w}, want {}",
                    oracle[idx].0
                );
                // Strictly loopless (all nodes distinct).
                let uniq_nodes: HashSet<NodeId> = p.nodes.iter().map(|n| n.id).collect();
                assert_eq!(uniq_nodes.len(), p.nodes.len(), "path must be loopless");
                // Relationship sequence is unique and exists in oracle.
                let seq: Vec<usize> = p.rels.iter().map(|r| rid_to_eid[&r.id]).collect();
                assert!(seen_rel_seqs.insert(seq.clone()), "duplicate rel sequence");
                assert!(
                    oracle
                        .iter()
                        .any(|(ow, oseq)| (ow - w).abs() < 1e-9 && *oseq == seq),
                    "returned path {seq:?} (w={w}) not in oracle"
                );
            }
        }
    }

    #[test]
    fn k_shortest_paths_validates_k_and_handles_edge_cases() {
        let b = Builder::new();
        let a = b.node("a", &["A"]);
        let t = b.node("t", &["T"]);
        b.rel(a, t, "ROAD", &[("w", Value::Int(3))]);
        let g = b.done();

        // start == end returns one zero-hop path with weight 0.0.
        let same = exec_cypher(
            &g,
            "MATCH (a:A) CALL apoc.algo.kShortestPaths(a, a, 'ROAD>', 'w', 5) \
             YIELD path, weight RETURN length(path), weight",
        );
        assert_eq!(same.rows, vec![vec![Value::Int(0), Value::Float(0.0)]]);

        // Unreachable target returns 0 rows.
        let none = exec_cypher(
            &g,
            "MATCH (a:A), (t:T) CALL apoc.algo.kShortestPaths(t, a, 'ROAD>', 'w', 3) \
             YIELD path, weight RETURN weight",
        );
        assert!(none.rows.is_empty());

        // SHOW PROCEDURES lists apoc.algo.kShortestPaths.
        let procs = exec_cypher(
            &g,
            "SHOW PROCEDURES YIELD name WHERE name = 'apoc.algo.kShortestPaths' RETURN name",
        );
        assert_eq!(
            procs.rows,
            vec![vec![Value::String("apoc.algo.kShortestPaths".into())]]
        );

        // Invalid k values fail cleanly.
        for bad_k in ["0", "-1", "65", "'two'"] {
            let err = crate::exec::test_support::try_exec_cypher(
                &g,
                &format!(
                    "MATCH (a:A), (t:T) \
                     CALL apoc.algo.kShortestPaths(a, t, 'ROAD>', 'w', {bad_k}) \
                     YIELD weight RETURN weight"
                ),
            );
            assert!(err.is_err(), "expected error for k={bad_k}");
        }
    }
}
