//! PROFILE plan-shape assertions and syntactic perturbation tests for
//! index-backed extrema and distinct count queries (ADR-0611, ADR-1019).
//!
//! Confirms that `PROFILE` on both guarded `min`/`max` and `count(DISTINCT)`
//! executes accurately and that syntactic perturbations (inline `WHERE` vs
//! clause `WHERE`, `$param` vs literal, `AND` order) land on the same
//! plan shape (`EagerAggregation` over `NodeByLabelScan`).

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node, plan};
use common::rows::index_read_count;
use relate::Value;

#[test]
fn guarded_min_max_profile_plan_shape_and_perturbations() {
    let mut conn = connection();
    conn.query("CREATE RANGE INDEX item_val FOR (n:Item) ON (n.val)")
        .unwrap();

    conn.query("UNWIND range(1, 100) AS i CREATE (:Item {val: i}), (:Item {val: null})")
        .unwrap();

    let expected = vec![vec![Value::Int(1), Value::Int(100)]];

    // Confirm ordinary execution exercises the RANGE index (2 endpoint reads per
    // query) across clause WHERE, inline WHERE, bounded range, AND order, and $param.
    for query in [
        "MATCH (n:Item) WHERE n.val IS NOT NULL RETURN min(n.val), max(n.val)",
        "MATCH (n:Item WHERE n.val IS NOT NULL) RETURN min(n.val), max(n.val)",
    ] {
        let before = index_read_count(&mut conn, "item_val");
        let res = conn.query(query).expect(query);
        let after = index_read_count(&mut conn, "item_val");
        assert_eq!(res.rows, expected, "{query}");
        assert_eq!(
            after - before,
            2,
            "{query}: expected 2 RANGE index endpoint reads"
        );
    }

    // Perturbations: clause WHERE, inline WHERE
    let q_clause = "PROFILE MATCH (n:Item) WHERE n.val IS NOT NULL RETURN min(n.val), max(n.val)";
    let q_inline = "PROFILE MATCH (n:Item WHERE n.val IS NOT NULL) RETURN min(n.val), max(n.val)";

    let res_clause = conn.query(q_clause).expect("clause WHERE PROFILE");
    let res_inline = conn.query(q_inline).expect("inline WHERE PROFILE");

    assert_eq!(res_clause.rows, expected, "clause WHERE rows");
    assert_eq!(res_inline.rows, expected, "inline WHERE rows");

    let tree_clause = plan(&res_clause);
    let tree_inline = plan(&res_inline);

    assert_eq!(tree_clause.operator, "EagerAggregation");
    assert_eq!(tree_inline.operator, "EagerAggregation");
    assert!(find_node(tree_clause, "NodeByLabelScan").is_some());
    assert!(find_node(tree_inline, "NodeByLabelScan").is_some());

    // Bounded range with IS NOT NULL guard: literal, parameter, AND order
    let expected_bounded = vec![vec![Value::Int(10), Value::Int(100)]];
    let q_bound1 = "PROFILE MATCH (n:Item) WHERE n.val IS NOT NULL AND n.val >= 10 RETURN min(n.val), max(n.val)";
    let q_bound2 = "PROFILE MATCH (n:Item) WHERE n.val >= 10 AND n.val IS NOT NULL RETURN min(n.val), max(n.val)";
    let q_bound_inline = "PROFILE MATCH (n:Item WHERE n.val IS NOT NULL AND n.val >= 10) RETURN min(n.val), max(n.val)";

    let res1 = conn.query(q_bound1).expect("bound 1 PROFILE");
    let res2 = conn.query(q_bound2).expect("bound 2 PROFILE");
    let res_b_inline = conn.query(q_bound_inline).expect("bound inline PROFILE");

    assert_eq!(res1.rows, expected_bounded, "bound 1 rows");
    assert_eq!(res2.rows, expected_bounded, "bound 2 rows");
    assert_eq!(res_b_inline.rows, expected_bounded, "bound inline rows");

    let mut params = BTreeMap::new();
    params.insert("lo".to_string(), Value::Int(10));
    let q_param = "PROFILE MATCH (n:Item) WHERE n.val IS NOT NULL AND n.val >= $lo RETURN min(n.val), max(n.val)";
    let res_param = conn
        .query_with_params(q_param, params)
        .expect("param bound PROFILE");
    assert_eq!(res_param.rows, expected_bounded, "param bound rows");

    let leaf_op = &plan(&res1).children[0].operator;
    for r in [&res1, &res2, &res_b_inline, &res_param] {
        let t = plan(r);
        assert_eq!(t.operator, "EagerAggregation");
        assert_eq!(
            &t.children[0].operator, leaf_op,
            "perturbations must land on the same leaf operator"
        );
    }
}

#[test]
fn distinct_count_profile_plan_shape_and_perturbations() {
    let mut conn = connection();
    conn.query("CREATE RANGE INDEX item_cat FOR (n:ItemCat) ON (n.cat)")
        .unwrap();

    conn.query("UNWIND range(1, 120) AS i CREATE (:ItemCat {cat: i % 10}), (:ItemCat {cat: null})")
        .unwrap();

    let expected = vec![vec![Value::Int(10)]];

    for query in [
        "MATCH (n:ItemCat) RETURN count(DISTINCT n.cat)",
        "MATCH (n:ItemCat) WHERE n.cat IS NOT NULL RETURN count(DISTINCT n.cat)",
        "MATCH (n:ItemCat WHERE n.cat IS NOT NULL) RETURN count(DISTINCT n.cat)",
    ] {
        let before = index_read_count(&mut conn, "item_cat");
        let res = conn.query(query).expect(query);
        let after = index_read_count(&mut conn, "item_cat");
        assert_eq!(res.rows, expected, "{query}");
        assert!(
            after > before,
            "{query}: expected RANGE index distinct-key read (before={before}, after={after})"
        );
    }

    let q_bare = "PROFILE MATCH (n:ItemCat) RETURN count(DISTINCT n.cat)";
    let q_clause = "PROFILE MATCH (n:ItemCat) WHERE n.cat IS NOT NULL RETURN count(DISTINCT n.cat)";
    let q_inline = "PROFILE MATCH (n:ItemCat WHERE n.cat IS NOT NULL) RETURN count(DISTINCT n.cat)";

    let res_bare = conn.query(q_bare).expect("bare count(DISTINCT)");
    let res_clause = conn.query(q_clause).expect("clause WHERE count(DISTINCT)");
    let res_inline = conn.query(q_inline).expect("inline WHERE count(DISTINCT)");

    assert_eq!(res_bare.rows, expected, "bare rows");
    assert_eq!(res_clause.rows, expected, "clause WHERE rows");
    assert_eq!(res_inline.rows, expected, "inline WHERE rows");

    for r in [&res_bare, &res_clause, &res_inline] {
        let t = plan(r);
        assert_eq!(t.operator, "EagerAggregation");
        assert!(find_node(t, "NodeByLabelScan").is_some());
    }
}

#[test]
fn profile_counting_queries_use_stats_counter_like_plain_runs() {
    let mut conn = connection();
    conn.query(
        "UNWIND range(1, 20) AS i \
         CREATE (a:Account {id: i}), (b:Account {id: i + 100}) \
         CREATE (a)-[:FOLLOWS]->(b)",
    )
    .unwrap();

    // Plain and PROFILE runs must share the O(1) stats short-circuit:
    // zero store node/rel reads on committed state across all perturbations.
    for (query, expected) in [
        ("MATCH ()-[r:FOLLOWS]->() RETURN count(r)", 20i64),
        ("MATCH ()-[r:FOLLOWS]->() RETURN count(*)", 20),
        (
            "MATCH (:Account)-[r:FOLLOWS]->(:Account) RETURN count(r)",
            20,
        ),
        ("MATCH ()<-[r:FOLLOWS]-() RETURN count(r)", 20),
        ("MATCH (n:Account) RETURN count(n)", 40),
    ] {
        let plain = conn.query(query).expect(query);
        let profiled = conn
            .query(&format!("PROFILE {query}"))
            .expect("PROFILE query");
        assert_eq!(plain.rows, vec![vec![Value::Int(expected)]], "{query}");
        assert_eq!(profiled.rows, plain.rows, "PROFILE matches plain: {query}");

        let tree = plan(&profiled);
        let total_hits = common::plan::tree_metric(tree, |n| n.db_hits);
        assert_eq!(
            total_hits, 1,
            "{query}: PROFILE should report 1 O(1) count-store hit, not scan"
        );
    }

    // Inside an open write transaction (overlay present), PROFILE declines
    // the stats counter and reports real store reads.
    conn.begin().unwrap();
    conn.query("CREATE (:Account)-[:FOLLOWS]->(:Account)")
        .unwrap();
    let in_tx = conn
        .query("PROFILE MATCH ()-[r:FOLLOWS]->() RETURN count(r)")
        .unwrap();
    assert_eq!(in_tx.rows, vec![vec![Value::Int(21)]]);
    let in_tx_reads = common::plan::tree_metric(plan(&in_tx), |n| n.db_hits);
    assert!(
        in_tx_reads > 1,
        "open-tx PROFILE must fall back to scanning and report real reads (got {in_tx_reads})"
    );
    conn.rollback().unwrap();
}
