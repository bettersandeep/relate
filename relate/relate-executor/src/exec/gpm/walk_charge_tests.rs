//! Workspace charge and peak memory pins for the walk machine (REL8-2741):
//! 1. Group accumulators across repetition levels are retained linearly O(depth)
//!    rather than quadratically O(depth^2), verified by comparing peak workspace
//!    bytes at depth N vs 2N vs 4N on a chain graph.
//! 2. Bounded workspace pool refuses deep/unbounded walks with the typed
//!    CONCURRENT_LOGICAL_WORKSPACE_LIMIT error and releases charge cleanly.

use crate::exec::test_support::{exec_autocommit, exec_cypher, metered_peak, try_exec_cypher};
use crate::graph::Graph;
use crate::test_support::{assert_pool_refusal, capped_ledger};
use relate_core::tokens::{with_installed_ledger, workspace_meter};

fn chain(n: i64) -> Graph {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!("UNWIND range(0, {n}) AS i CREATE (:C {{id: i}})"),
    )
    .unwrap();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(0, {}) AS i \
             MATCH (a:C {{id: i}}), (b:C {{id: i + 1}}) CREATE (a)-[:NEXT_TO]->(b)",
            n - 1
        ),
    )
    .unwrap();
    g
}

#[test]
fn qpp_group_accumulators_peak_memory_scales_linearly_not_quadratically() {
    let n = 25;
    let n2 = 50;
    let n4 = 100;
    let g = chain(n4 + 1);

    let (res_n, peak_n) = metered_peak(|| {
        exec_cypher(
            &g,
            &format!(
                "MATCH (a:C {{id: 0}}) ((x)-[r:NEXT_TO]->(y)){{1,{n}}} (b:C {{id: {n}}}) RETURN count(r)"
            ),
        )
    });
    assert_eq!(res_n.rows, vec![vec![relate_core::Value::Int(1)]]);
    assert!(peak_n > 0, "peak at depth {n} must be non-zero");

    let (res_2n, peak_2n) = metered_peak(|| {
        exec_cypher(
            &g,
            &format!(
                "MATCH (a:C {{id: 0}}) ((x)-[r:NEXT_TO]->(y)){{1,{n2}}} (b:C {{id: {n2}}}) RETURN count(r)"
            ),
        )
    });
    assert_eq!(res_2n.rows, vec![vec![relate_core::Value::Int(1)]]);

    let (res_4n, peak_4n) = metered_peak(|| {
        exec_cypher(
            &g,
            &format!(
                "MATCH (a:C {{id: 0}}) ((x)-[r:NEXT_TO]->(y)){{1,{n4}}} (b:C {{id: {n4}}}) RETURN count(r)"
            ),
        )
    });
    assert_eq!(res_4n.rows, vec![vec![relate_core::Value::Int(1)]]);

    // Under O(depth), doubling depth roughly doubles peak retained bytes (4N is ~4x N).
    // Under O(depth^2) copies, 4N would be ~16x N. We assert strictly bounded < 6x.
    assert!(
        peak_4n < 6 * peak_n,
        "peak_4n ({peak_4n}) must be bounded linearly (< 6 * peak_n = {}), peak_2n={peak_2n}",
        6 * peak_n
    );
}

fn assert_unbounded_walk_refused(statement: &str) {
    let g = chain(100);
    let cap = 4096;
    let mut ledger = capped_ledger(cap);
    with_installed_ledger(&mut ledger, || {
        let err = try_exec_cypher(&g, statement)
            .err()
            .expect("expected workspace limit refusal");
        assert_pool_refusal(err);

        let (current, _, _) = workspace_meter().expect("a ledger is installed");
        assert_eq!(
            current, 0,
            "workspace charge must be cleanly released after refusal"
        );
    });
}

#[test]
fn tight_workspace_limit_refuses_unbounded_var_length_walk() {
    assert_unbounded_walk_refused("MATCH (a:C {id: 0})-[r:NEXT_TO*]->(b:C) RETURN count(*)");
}

#[test]
fn tight_workspace_limit_refuses_unbounded_qpp_walk() {
    assert_unbounded_walk_refused(
        "MATCH (a:C {id: 0}) ((x)-[r:NEXT_TO]->(y)){1,} (b:C) RETURN count(*)",
    );
}

#[test]
fn consecutive_quantified_groups_charge_additively() {
    let g = chain(50);
    let (_, peak_single) = metered_peak(|| {
        exec_cypher(
            &g,
            "MATCH (a:C {id: 0}) ((x)-[r:NEXT_TO]->(y)){1,10} (b:C {id: 10}) RETURN count(r)",
        )
    });
    let (_, peak_both) = metered_peak(|| {
        exec_cypher(
            &g,
            "MATCH (a:C {id: 0}) ((x)-[r:NEXT_TO]->(y)){1,10} (b:C {id: 10}) ((u)-[s:NEXT_TO]->(v)){1,10} (c:C {id: 20}) RETURN count(s)",
        )
    });
    assert!(
        peak_both > peak_single,
        "consecutive quantified groups must charge both live retained states (peak_both={peak_both} > peak_single={peak_single})"
    );
}

#[test]
fn tight_workspace_limit_refuses_consecutive_quantified_groups() {
    assert_unbounded_walk_refused(
        "MATCH (a:C {id: 0}) ((x)-[r:NEXT_TO]->(y)){1,} (b:C) ((u)-[s:NEXT_TO]->(v)){1,} (c:C) RETURN count(*)",
    );
}

#[test]
fn undirected_gpm_walk_over_self_loop_dedups_rel_id() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (a:N {id: 1}) CREATE (a)-[:LOOP]->(a)").unwrap();
    let res1 = exec_cypher(&g, "MATCH (a:N {id: 1})-[r:LOOP]-(b) RETURN count(r)");
    assert_eq!(res1.rows, vec![vec![relate_core::Value::Int(1)]]);

    let res2 = exec_cypher(&g, "MATCH (a:N {id: 1})-[r:LOOP*1..1]-(b) RETURN count(r)");
    assert_eq!(res2.rows, vec![vec![relate_core::Value::Int(1)]]);
}
