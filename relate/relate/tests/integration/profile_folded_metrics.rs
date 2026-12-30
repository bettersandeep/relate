//! PROFILE metric attribution for folded `MATCH` + `WITH`/`RETURN` aggregates
//! and fused multi-`MATCH` WCOJ runs: every executed operator carries
//! `ClauseMetrics` (no silent `None` gaps that render as `-` in `--mode table`
//! or break `--mode speedscope`), while elapsed time, store reads, and retained
//! output memory are never double-counted.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_executed_node, find_executed_nodes_where, metrics, plan};
use common::rows::has_notification;
use relate::{ClauseMetrics, PlanNode, QueryResult, Value};
use relate_model::wire::{plan_keys, NotificationKind};

/// Assert every executed operator in the PROFILE plan tree carries metrics
/// (skipping display-only fused breakdown steps and batched subquery bodies,
/// which `find_executed_nodes_where` filters via `executed_children()`).
fn assert_every_executed_operator_has_metrics(tree: &PlanNode) {
    let missing = find_executed_nodes_where(tree, |node| metrics(node).is_none());
    assert!(
        missing.is_empty(),
        "executed operators carry no PROFILE metrics: {missing:#?} in {tree:#?}",
    );
}

/// Assert an operator's `Rows` states `expected` (ADR-0866): `None` is "the
/// engine did not count", `Some(0)` is "counted, and there were none" — the
/// two are never interchangeable.
fn assert_rows(m: &ClauseMetrics, expected: Option<u64>, label: &str) {
    assert_eq!(m.rows, expected, "{label}: {m:?}");
}

/// Assert the retained-row memory invariant: non-empty outputs charge bytes,
/// empty outputs retain nothing. An uncounted operator makes no claim either
/// way, so it is not judged here.
fn assert_retained_memory(m: &ClauseMetrics, label: &str) {
    match m.rows {
        Some(0) => assert_eq!(m.memory_bytes, 0, "{label}: {m:?}"),
        Some(_) => assert!(
            m.memory_bytes > 0,
            "retained output rows carry memory bytes: {label}: {m:?}"
        ),
        None => {}
    }
}

/// Run `query` plain and under `PROFILE`, assert row parity, row count, and
/// complete executed-operator metrics, returning the profiled result for
/// operator-specific assertions.
fn profiled_matches_plain(
    conn: &mut relate::Connection,
    query: &str,
    params: &BTreeMap<String, Value>,
    expected_len: usize,
) -> QueryResult {
    let plain = conn.query_with_params(query, params.clone()).unwrap();
    let profiled = conn
        .query_with_params(&format!("PROFILE {query}"), params.clone())
        .unwrap();
    assert_eq!(profiled.rows, plain.rows, "PROFILE changed rows: {query}");
    assert_eq!(profiled.rows.len(), expected_len, "row count: {query}");
    assert_every_executed_operator_has_metrics(plan(&profiled));
    profiled
}

fn seed_people_and_projects(conn: &mut relate::Connection) {
    conn.query(
        "CREATE (a:Person {name: 'Ada'}), (g:Person {name: 'Grace'}), \
         (r:Project {name: 'relate'}), (s:Project {name: 'solo'}), \
         (a)-[:WORKS_ON]->(r), (g)-[:WORKS_ON]->(r), (a)-[:WORKS_ON]->(s)",
    )
    .unwrap();
}

#[test]
fn profile_folded_with_aggregation_records_every_operator_metrics() {
    let mut conn = connection();
    seed_people_and_projects(&mut conn);

    // Base query from #1482 plus syntactic perturbations (reversed edge,
    // parameter threshold, clause WHERE on MATCH, WITH without WHERE,
    // filtered-to-empty WITH WHERE) — every one must produce the exact same
    // answer as the unprofiled run and stamp PROFILE metrics on every operator.
    let empty = BTreeMap::new();
    let mut params = BTreeMap::new();
    params.insert("min".to_string(), Value::Int(1));

    let cases = [
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people WHERE people > 1 \
             RETURN proj.name AS project, people",
            &empty,
            1usize,
        ),
        (
            "MATCH (proj:Project)<-[:WORKS_ON]-(p:Person) \
             WITH proj, count(p) AS people WHERE people > 1 \
             RETURN proj.name AS project, people",
            &empty,
            1,
        ),
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people WHERE people > $min \
             RETURN proj.name AS project, people",
            &params,
            1,
        ),
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people \
             RETURN proj.name AS project, people ORDER BY project",
            &empty,
            2,
        ),
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             WITH proj, count(p) AS people WHERE people > 99 \
             RETURN proj.name AS project, people",
            &empty,
            0,
        ),
    ];

    for (query, qparams, expected_len) in cases {
        let profiled = profiled_matches_plain(&mut conn, query, qparams, expected_len);
        let tree = plan(&profiled);

        let agg = find_executed_node(tree, "EagerAggregation").expect("EagerAggregation operator");
        let agg_m = metrics(agg).expect("EagerAggregation metrics");
        assert_rows(agg_m, Some(expected_len as u64), query);
        assert_eq!(
            agg_m.db_hits, 0,
            "folded aggregation must not double-count db_hits: {query}"
        );
        assert_retained_memory(agg_m, query);

        let expand = find_executed_node(tree, "Expand").expect("Expand operator");
        let expand_m = metrics(expand).expect("Expand metrics");
        assert!(expand_m.time_ns > 0, "Expand elapsed time: {query}");
        assert!(expand_m.db_hits > 0, "Expand db_hits: {query}");
        assert_eq!(
            expand_m.memory_bytes, 0,
            "folded Expand does not materialize intermediate rows: {query}"
        );
    }
}

#[test]
fn profile_folded_root_return_aggregation_records_every_operator_metrics() {
    let mut conn = connection();
    seed_people_and_projects(&mut conn);
    conn.query("CREATE (x:Node {id: 1})-[:KNOWS]->(y:Node {id: 2})-[:KNOWS]->(z:Node {id: 3})")
        .unwrap();

    let empty = BTreeMap::new();
    let queries = [
        // Grouped root RETURN agg (morsel_agg fold).
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) \
             RETURN proj.name AS project, count(p) AS people ORDER BY project",
            2usize,
        ),
        // Ungrouped root RETURN count (morsel_count / degree_count fold).
        (
            "MATCH (p:Person)-[:WORKS_ON]->(proj:Project) RETURN count(p) AS total",
            1,
        ),
        // Two-hop tally fold.
        (
            "MATCH (a:Node)-[:KNOWS]->(b:Node)-[:KNOWS]->(c:Node) RETURN count(*) AS n",
            1,
        ),
        // Multi-clause optional-star fold (`consumed_after = 2`).
        (
            "MATCH (a:Node) OPTIONAL MATCH (a)-[:KNOWS]->(b:Node) RETURN count(*) AS n",
            1,
        ),
        // Empty-match ungrouped count (still produces 1 row: count = 0).
        (
            "MATCH (a:Missing)-[:WORKS_ON]->(b:Project) RETURN count(a) AS n",
            1,
        ),
        // Empty-match grouped count (0 output rows).
        (
            "MATCH (a:Missing)-[:WORKS_ON]->(b:Project) RETURN b.name, count(a) AS n",
            0,
        ),
    ];

    for (query, expected_len) in queries {
        let profiled = profiled_matches_plain(&mut conn, query, &empty, expected_len);
        let tree = plan(&profiled);

        let root_m = metrics(tree).expect("root EagerAggregation metrics");
        assert_rows(root_m, Some(expected_len as u64), query);
        assert_eq!(root_m.db_hits, 0, "{query}: {root_m:?}");
        assert_retained_memory(root_m, query);
    }
}

#[test]
fn profile_fused_wcoj_records_every_operator_metrics() {
    let mut conn = connection();
    conn.query("CREATE (a:N {id: 1})-[:K]->(b:N {id: 2})-[:K]->(c:N {id: 3})-[:K]->(a)")
        .unwrap();

    let empty = BTreeMap::new();
    let queries = [
        // Fused WCOJ counting fold (`consumed_after = 3`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             RETURN count(*) AS tri",
            1usize,
        ),
        // Fused WCOJ non-count unstreamed (`k = 3`, `try_fused_wcoj_arm`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             RETURN a.id AS a, b.id AS b, c.id AS c ORDER BY a, b, c",
            3,
        ),
        // Fused WCOJ feeding grouped aggregation (`MatchConsumer::Fold`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             RETURN a.id AS a, count(b) AS deg ORDER BY a",
            3,
        ),
        // Fused WCOJ feeding an intermediate WITH (`MatchConsumer::Chain`).
        (
            "MATCH (a:N)-[:K]->(b:N) MATCH (b)-[:K]->(c:N) MATCH (c)-[:K]->(a) \
             WITH a, b, c WHERE a.id >= 2 RETURN a.id AS a ORDER BY a",
            2,
        ),
    ];

    for (query, expected_len) in queries {
        let profiled = profiled_matches_plain(&mut conn, query, &empty, expected_len);
        let tree = plan(&profiled);

        // Verify the WCOJ leaf Expand carries the store work without
        // double-counting across the fused sibling Expand nodes.
        let expand_db_hits: Vec<u64> =
            find_executed_nodes_where(tree, |node| node.operator == "Expand")
                .into_iter()
                .map(|node| metrics(node).expect("Expand metrics").db_hits)
                .collect();
        assert_eq!(expand_db_hits.len(), 3, "three Expand operators: {query}");
        assert_eq!(
            expand_db_hits.iter().copied().filter(|&h| h > 0).count(),
            1,
            "exactly one Expand records the fused WCOJ db_hits: {query}: {expand_db_hits:?}"
        );
    }
}

/// The `Town` fixture the range-count tests share: 100 towns with `pop`
/// 1..=100 behind a range index.
fn seed_towns(conn: &mut relate::Connection) {
    conn.query("UNWIND range(1, 100) AS i CREATE (:Town {pop: i})")
        .unwrap();
    conn.query("CREATE INDEX town_pop FOR (t:Town) ON (t.pop)")
        .unwrap();
}

/// #1580: a range-indexed `count` the 0-hop range-count fold answers from
/// the postings reports the seek's own matched rows — not the one folded
/// row the aggregation returns — so `Rows` can be read against `Estimated
/// Rows` and no `EstimationMiss` is raised for a right estimate.
#[test]
fn profile_folded_range_count_records_the_seeks_matched_rows() {
    let mut conn = connection();
    seed_towns(&mut conn);

    for (predicate, matched) in [("t.pop < 28", 27u64), ("t.pop > 90", 10)] {
        let query = format!("MATCH (t:Town) WHERE {predicate} RETURN count(t) AS n");
        let profiled = profiled_matches_plain(&mut conn, &query, &BTreeMap::new(), 1);
        assert_eq!(
            profiled.rows,
            vec![vec![Value::Int(matched as i64)]],
            "{query}"
        );
        // The range-count fold answers from the index postings, so the
        // operator under the aggregate is the seek.
        let (_, head) = folded_nodes(plan(&profiled));
        assert_eq!(head.operator, "NodeIndexSeekByRange", "{query}");
        assert_folded_rows(&profiled, matched, 1, &query);
    }
}

/// The `EagerAggregation` of a folded statement's plan and its one child,
/// the head `MATCH` operator the aggregate consumed the `RETURN`/`WITH` of.
fn folded_nodes(tree: &PlanNode) -> (&PlanNode, &PlanNode) {
    let agg = find_executed_node(tree, "EagerAggregation").expect("EagerAggregation operator");
    let head = agg
        .children
        .first()
        .expect("the folded aggregate keeps its MATCH operator as the child");
    (agg, head)
}

/// Assert a folded statement reports the head `MATCH`'s own matched rows and
/// the aggregation's output rows, and raises no `EstimationMiss`.
fn assert_folded_rows(profiled: &QueryResult, matched: u64, aggregated: u64, label: &str) {
    let (agg, head) = folded_nodes(plan(profiled));
    assert_rows(
        metrics(head).expect("head metrics"),
        Some(matched),
        &format!("the MATCH reports the rows it matched, not the folded rows: {label}"),
    );
    assert_rows(
        metrics(agg).expect("aggregation metrics"),
        Some(aggregated),
        &format!("the aggregation reports its output rows: {label}"),
    );
    assert!(
        !has_notification(profiled, NotificationKind::EstimationMiss),
        "a right estimate raises no EstimationMiss: {label}: {:?}",
        profiled.notifications()
    );
}

/// #1580: the range-count fold's seek rows hold across the spellings of the
/// range — either bound, reversed operands, a conjunction, an inline
/// `WHERE`, a `$param`, and the `OR`/`NOT` forms that leave the range fold
/// for a scan — and across the `count(*)` / `WITH` / `sum` / grouped
/// consumers.
#[test]
fn profile_range_count_rows_hold_across_spellings() {
    let mut conn = connection();
    seed_towns(&mut conn);
    let x = common::values::params(&[("x", Value::Int(28))]);
    let cases: [(&str, &str, u64, u64); 12] = [
        (
            "MATCH (t:Town) WHERE t.pop < 28 RETURN count(t) AS n",
            "less than",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop > 90 RETURN count(t) AS n",
            "greater than",
            10,
            1,
        ),
        (
            "MATCH (t:Town) WHERE 28 > t.pop RETURN count(t) AS n",
            "reversed",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop >= 10 AND t.pop < 28 RETURN count(t) AS n",
            "conjunction",
            18,
            1,
        ),
        (
            "MATCH (t:Town WHERE t.pop < 28) RETURN count(t) AS n",
            "inline WHERE",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop < $x RETURN count(t) AS n",
            "$param",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop < 10 OR t.pop > 90 RETURN count(t) AS n",
            "OR",
            19,
            1,
        ),
        (
            "MATCH (t:Town) WHERE NOT t.pop >= 28 RETURN count(t) AS n",
            "NOT",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop < 28 RETURN count(*) AS n",
            "count(*)",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop < 28 WITH count(t) AS n RETURN n",
            "WITH",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop < 28 RETURN sum(t.pop) AS s",
            "sum",
            27,
            1,
        ),
        (
            "MATCH (t:Town) WHERE t.pop < 28 RETURN t.pop % 2 AS k, count(t) AS n",
            "grouped",
            27,
            2,
        ),
    ];
    for (query, label, matched, aggregated) in cases {
        let profiled = profiled_matches_plain(&mut conn, query, &x, aggregated as usize);
        assert_folded_rows(&profiled, matched, aggregated, &format!("{label}: {query}"));
    }
}

/// #1580: the other folds that consume a following `RETURN`/`WITH` report
/// the rows the head `MATCH` matched too — the relationship count, the
/// grouped and `sum` path folds and the distinct count — not the folded
/// rows (1, or the group count) that made a right estimate read as a miss.
#[test]
fn profile_relationship_folds_record_the_matched_bindings() {
    let mut conn = connection();
    conn.query("UNWIND range(1, 200) AS i CREATE (:P {id: i})")
        .unwrap();
    // 40 followers x 5 followees, minus the five self pairs: 195 edges.
    conn.query(
        "MATCH (a:P), (b:P) WHERE a.id <= 40 AND b.id <= 5 AND a.id <> b.id CREATE (a)-[:F]->(b)",
    )
    .unwrap();
    // Unfiltered `MATCH (a:P)-[:F]->(b:P) RETURN count(*)` is answered by the
    // O(1) stats short-circuit under both plain and PROFILE runs (REL8-4290);
    // `WHERE a.id > 0` matches all 195 edges while exercising the folded-match
    // scan path.
    let cases: [(&str, &str, u64, u64); 6] = [
        (
            "MATCH (a:P)-[:F]->(b:P) WHERE a.id > 0 RETURN count(*) AS n",
            "count(*)",
            195,
            1,
        ),
        (
            "MATCH (a:P)-[:F]->(b:P) WHERE a.id > 0 RETURN count(a) AS n",
            "count(a)",
            195,
            1,
        ),
        (
            "MATCH (a:P)-[:F]->(b:P) RETURN b.id AS id, count(a) AS n",
            "grouped count",
            195,
            5,
        ),
        (
            "MATCH (a:P)-[:F]->(b:P) RETURN b.id AS id, sum(a.id) AS s",
            "grouped sum",
            195,
            5,
        ),
        (
            "MATCH (a:P)-[:F]->(b:P) RETURN count(DISTINCT b) AS n",
            "distinct",
            195,
            1,
        ),
        (
            "MATCH (a:P)-[:F]->(b:P) WITH count(a) AS n RETURN n",
            "WITH",
            195,
            1,
        ),
    ];
    for (query, label, matched, aggregated) in cases {
        let profiled =
            profiled_matches_plain(&mut conn, query, &BTreeMap::new(), aggregated as usize);
        assert_folded_rows(&profiled, matched, aggregated, &format!("{label}: {query}"));
    }
}

/// The variable-length, quantified and shortest-path folds report the rows the
/// head `MATCH` matched too — the walk count, the trail-depth count and the
/// shortest-path aggregates — not the folded row or the group count that made
/// a right estimate read as an `EstimationMiss`. A 200-node path graph
/// (`(i)-[:F]->(i+1)`) puts every count far from 1: 199 + 198 two-hop
/// walks, and 199 + 198 + 197 trails over three depths.
#[test]
fn profile_variable_length_and_shortest_folds_record_the_matched_rows() {
    let mut conn = connection();
    conn.query("UNWIND range(1, 200) AS i CREATE (:P {id: i})")
        .unwrap();
    conn.query("MATCH (a:P), (b:P) WHERE b.id = a.id + 1 CREATE (a)-[:F]->(b)")
        .unwrap();
    // (query, label, matched rows, aggregated rows)
    let cases: [(&str, &str, u64, u64); 7] = [
        (
            "MATCH (a:P)-[:F*1..2]->(b:P) RETURN count(*) AS n",
            "variable-length count",
            397,
            1,
        ),
        (
            "MATCH (a:P)((x)-[:F]->(y)){1,2}(b:P) RETURN count(*) AS n",
            "quantified count",
            397,
            1,
        ),
        (
            "MATCH (a:P {id: 1})-[:F*1..2]->(b:P) RETURN count(*) AS n",
            "bound variable-length count",
            2,
            1,
        ),
        (
            "MATCH p = (a:P)-[:F*1..3]->(b:P) RETURN length(p) AS d, count(*) AS n ORDER BY d",
            "trail-depth count",
            594,
            3,
        ),
        (
            "MATCH p = (a:P)-[:F*1..3]->(b:P) WHERE a.id > 1000 RETURN length(p) AS d, count(*) AS n",
            "trail-depth count, no trail",
            0,
            0,
        ),
        (
            "MATCH p = allShortestPaths((a:P {id: 1})-[:F*..3]->(b:P)) WHERE b.id <> 1 \
             RETURN count(*) AS n",
            "shortest-path count",
            3,
            1,
        ),
        (
            "MATCH p = allShortestPaths((a:P)-[:F*..3]->(b:P)) \
             WHERE a.id <= 10 AND a.id <> b.id RETURN count(*) AS n",
            "shortest-path count from ten starts",
            30,
            1,
        ),
    ];
    for (query, label, matched, aggregated) in cases {
        let profiled =
            profiled_matches_plain(&mut conn, query, &BTreeMap::new(), aggregated as usize);
        assert_folded_rows(&profiled, matched, aggregated, &format!("{label}: {query}"));
    }
}

/// The boolean existence probe stops at the first match, so it has no count
/// of the rows its `MATCH` matched: the operator's `Rows` is left empty
/// (ADR-0866) rather than reporting the folded row (1) as a count, and a right
/// estimate is not judged against it: no `EstimationMiss`, no ratio. The
/// operator still reports its time and reads. (The multi-source reachability
/// fold, the other fold with no tally, is pinned beside its own tests in
/// `ms_bfs_distinct_tests.rs`: it does not engage on this fixture's graph.)
#[test]
fn profile_folds_without_a_tally_leave_the_match_rows_empty() {
    let mut conn = connection();
    conn.query("UNWIND range(1, 200) AS i CREATE (:P {id: i})")
        .unwrap();
    conn.query("MATCH (a:P), (b:P) WHERE b.id = a.id + 1 CREATE (a)-[:F]->(b)")
        .unwrap();
    let cases = [
        (
            "MATCH (a:P)-[:F]->(b:P) RETURN count(DISTINCT b) > 0 AS any",
            "boolean existence probe",
            Value::Bool(true),
        ),
        (
            "MATCH (a:P)-[:F*1..2]->(b:P) RETURN count(DISTINCT b) > 0 AS any",
            "boolean existence probe, variable length",
            Value::Bool(true),
        ),
    ];
    for (query, label, answer) in cases {
        let profiled = profiled_matches_plain(&mut conn, query, &BTreeMap::new(), 1);
        assert_eq!(profiled.rows, vec![vec![answer]], "{label}: {query}");
        let (agg, head) = folded_nodes(plan(&profiled));
        let head_metrics = metrics(head).expect("the operator still carries its metrics");
        assert_rows(
            head_metrics,
            None,
            &format!("the uncounted MATCH leaves Rows empty, not the folded row: {label}: {query}"),
        );
        assert!(
            common::plan::wire_arg(head, plan_keys::ROWS).is_none(),
            "an uncounted Rows is absent from the plan args: {label}"
        );
        assert_rows(metrics(agg).expect("aggregation metrics"), Some(1), label);
        assert!(
            !has_notification(&profiled, NotificationKind::EstimationMiss),
            "no estimation judgement without a measurement: {label}: {:?}",
            profiled.notifications()
        );
    }
}
