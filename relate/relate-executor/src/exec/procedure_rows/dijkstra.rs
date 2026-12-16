//! Weighted shortest-path procedure (`apoc.algo.dijkstra`, ADR-0823) over the
//! shared weighted-path search kit in [`super::weighted_path`].

use std::collections::BTreeMap;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Result, Value};

use super::weighted_path::{materialize_path_row, parse_common_args, run_dijkstra, SearchRequest};
use crate::overlay::ExecGraph;

/// Produce rows for `CALL apoc.algo.dijkstra(startNode, endNode, relTypesAndDirections, weightPropertyName [, defaultWeight]) YIELD path, weight`.
pub(super) fn dijkstra_rows(
    graph: &ExecGraph<'_>,
    args: &BTreeMap<String, Value>,
) -> Result<Vec<BTreeMap<String, Value>>> {
    const PROC: &str = "apoc.algo.dijkstra";
    let Some(common) = parse_common_args(PROC, graph, args)? else {
        return Ok(Vec::new());
    };
    let mut charge = WorkspaceCharge::empty();
    let Some(found) = run_dijkstra(
        PROC,
        graph,
        &common,
        SearchRequest {
            start_id: common.start_id,
            exclusions: None,
            charge: &mut charge,
            base_bytes: 0,
        },
    )?
    else {
        return Ok(Vec::new());
    };

    Ok(vec![materialize_path_row(PROC, graph, &found)?])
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
