//! The count-only statistics short-circuit (LABS-370 v1): the shapes it
//! answers from the maintained counts, byte-identical to the scan's
//! answer, and the shapes it declines (the scan stays).

use super::count_stats::count_only_stats_result;
use super::stats_short_circuit::stats_view_serves;
use super::test_support::{
    clauses_of, commit_scratch, exec_autocommit, exec_cypher, exec_cypher_on, exec_write,
    write_scratch,
};
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::row::Row;
use relate_core::Value;
use relate_ir::Clause;
use std::collections::BTreeMap;

/// Pin the decline itself, not a coincidentally-equal accept: parse each
/// declined statement and assert the recognizer returns `Ok(None)` (the
/// scan answers it), so a wrong accept diverges even where the scan's
/// answer happens to match.
fn declines_the_shortcircuit(g: &Graph, cypher: &str) {
    let clauses = clauses_of(cypher);
    let view = ExecGraph::read(g);
    assert!(
        count_only_stats_result(&view, &clauses).unwrap().is_none(),
        "must decline to the scan: {cypher}"
    );
}

fn count_graph() -> Graph {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    let b = g
        .create_node(vec!["B".into(), "C".into()], BTreeMap::new())
        .unwrap();
    g.create_rel(a, b, "R".into(), BTreeMap::new()).unwrap();
    g.create_rel(a, a, "SELF".into(), BTreeMap::new()).unwrap();
    g.commit_write();
    g
}

#[test]
fn count_only_shapes_answer_from_the_stats() {
    let g = count_graph();
    // Whole-label count.
    let r = exec_cypher(&g, "MATCH (a:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // Pair count, both pattern spellings of the same direction.
    let r = exec_cypher(&g, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    let r = exec_cypher(&g, "MATCH (b:B)<-[:R]-(a:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // count(var) equals count(*): the pattern binds the var every row.
    let r = exec_cypher(&g, "MATCH (a:A)-[r:R]->(b:B) RETURN count(r) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // A never-written pair is a count of zero, not a decline.
    let r = exec_cypher(&g, "MATCH (a:A)-[:NOPE]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    // The un-aliased column keeps the projection's own name.
    let r = exec_cypher(&g, "MATCH (a:A) RETURN count(*)");
    assert_eq!(r.columns[0], "count(*)");
}

/// LABS-851: the whole-population arms — the unlabeled single node, the
/// per-type rel count over unlabeled endpoints, and the total rel count —
/// answer from the statistics, byte-identical to the scan.
#[test]
fn count_only_unlabeled_population_shapes_answer_from_the_stats() {
    let g = count_graph();
    // The unlabeled single node: every live node, the label-less ones
    // included (the graph under test adds one below the fixture's two).
    g.begin_write().unwrap();
    g.create_node(vec![], BTreeMap::new()).unwrap();
    g.commit_write();
    let r = exec_cypher(&g, "MATCH (n) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(3));
    let r = exec_cypher(&g, "MATCH (n) RETURN count(n) AS n");
    assert_eq!(r.rows[0][0], Value::Int(3));
    // One rel type over unlabeled endpoints, both direction spellings.
    let r = exec_cypher(&g, "MATCH ()-[r:R]->() RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    let r = exec_cypher(&g, "MATCH ()<-[r:R]-() RETURN count(r) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // A never-written type is a count of zero, not a decline.
    let r = exec_cypher(&g, "MATCH ()-[r:NOPE]->() RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    // Every type over unlabeled endpoints: the directed total.
    let r = exec_cypher(&g, "MATCH ()-->() RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
    let r = exec_cypher(&g, "MATCH ()-[r]->() RETURN count(r) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
}

/// LABS-851: the whole-population counts stay exact across deletes —
/// the total node count follows node deletes (not label mutations), the
/// rel arms follow rel deletes, and a self-loop's undirected ambiguity
/// never reaches the stats (the undirected shape declines).
#[test]
fn count_only_unlabeled_population_counts_follow_deletes() {
    let g = count_graph();
    g.begin_write().unwrap();
    g.create_node(vec![], BTreeMap::new()).unwrap();
    g.commit_write();
    // A rel delete leaves the per-type and total counts exact.
    exec_autocommit(&g, "MATCH ()-[r:SELF]->() DELETE r").unwrap();
    let r = exec_cypher(&g, "MATCH ()-[r:SELF]->() RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    let r = exec_cypher(&g, "MATCH ()-->() RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // A node delete (detach: the last R goes with it) leaves the node
    // total exact — the label counts and the node total ride the same
    // seam.
    exec_autocommit(&g, "MATCH (a:A) DETACH DELETE a").unwrap();
    let r = exec_cypher(&g, "MATCH (n) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
    let r = exec_cypher(&g, "MATCH ()-->() RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    // A label mutation does not move the node total: the node stays live.
    exec_autocommit(&g, "MATCH (b:B) SET b:D").unwrap();
    let r = exec_cypher(&g, "MATCH (n) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
}

/// LABS-851: the shapes between the arms decline to the scan — an
/// undirected rel (each rel matches twice minus self-loops), one labeled
/// endpoint beside one unlabeled (the (label, type) side counts are not
/// maintained), a type alternation, and a var-length hop.
#[test]
fn count_only_declines_the_shapes_between_the_population_arms() {
    // A self-loop-free graph: the undirected scan is exactly 2× the
    // directed total, so a wrong accept diverges by construction.
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    let b = g.create_node(vec!["B".into()], BTreeMap::new()).unwrap();
    g.create_rel(a, b, "R".into(), BTreeMap::new()).unwrap();
    g.commit_write();
    declines_the_shortcircuit(&g, "MATCH ()--() RETURN count(*) AS n");
    assert_eq!(
        exec_cypher(&g, "MATCH ()--() RETURN count(*) AS n").rows[0][0],
        Value::Int(2)
    );
    // One labeled endpoint: no maintained (label, type) count — decline.
    declines_the_shortcircuit(&g, "MATCH (a:A)-[:R]->() RETURN count(*) AS n");
    assert_eq!(
        exec_cypher(&g, "MATCH (a:A)-[:R]->() RETURN count(*) AS n").rows[0][0],
        Value::Int(1)
    );
    declines_the_shortcircuit(&g, "MATCH ()-[:R]->(b:B) RETURN count(*) AS n");
    // A labeled type alternation and a var-length hop still decline.
    declines_the_shortcircuit(&g, "MATCH (:A)-[r:R|SELF]->(:B) RETURN count(*) AS n");
    declines_the_shortcircuit(&g, "MATCH ()-[*]->() RETURN count(*) AS n");
}

#[test]
fn count_only_declines_the_shapes_the_stats_cannot_answer() {
    let g = count_graph();
    // The multi-label node: the per-label counts cannot answer a
    // label-set intersection — the scan stays. A :B-only node beside a
    // :C-only node makes a wrong accept diverge (the scan answers 0 for
    // `MATCH (b:B:C)`; the single-label stats would answer nonzero).
    g.begin_write().unwrap();
    g.create_node(vec!["B".into()], BTreeMap::new()).unwrap();
    g.create_node(vec!["C".into()], BTreeMap::new()).unwrap();
    g.commit_write();
    declines_the_shortcircuit(&g, "MATCH (b:B:C) RETURN count(*) AS n");
    assert_eq!(
        exec_cypher(&g, "MATCH (b:B:C) RETURN count(*) AS n").rows[0][0],
        Value::Int(1)
    );
    // A WHERE, RETURN DISTINCT, non-identity count(DISTINCT), grouping, SKIP or LIMIT disqualifies.
    declines_the_shortcircuit(&g, "MATCH (a:A) WHERE 1 = 1 RETURN count(*) AS n");
    declines_the_shortcircuit(&g, "MATCH (a:A) RETURN DISTINCT count(*) AS n");
    declines_the_shortcircuit(&g, "MATCH (a:A) RETURN count(DISTINCT a.k) AS n");
    declines_the_shortcircuit(&g, "MATCH (a:A) RETURN count(*) AS n SKIP 1");
    // An undirected rel counts both orientations, which the
    // one-directional pair counts cannot answer; the scan stays (here
    // the reversed orientation's start would need :A, so the scan's
    // answer is 1 either way — the point is the short-circuit declines).
    declines_the_shortcircuit(&g, "MATCH (a:A)-[:R]-(b:B) RETURN count(*) AS n");
}

/// LABS-370 (v1 follow-up, F-1-1): the single-node shape answers from the
/// exact per-label live counts, not the label index's plan-time upper
/// bound — after a delete and a label removal the exact value is the
/// scan's answer and the index overcounts.
#[test]
fn count_only_label_count_is_exact_after_deletes_and_label_removal() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let doomed = g.create_node(vec!["L".into()], BTreeMap::new()).unwrap();
    g.create_node(vec!["L".into(), "M".into()], BTreeMap::new())
        .unwrap();
    g.create_node(vec!["L".into()], BTreeMap::new()).unwrap();
    g.commit_write();
    // One :L deleted, one :L loses no :L (M removed from the multi-label
    // node): the exact live count of :L is 2. The label index keeps the
    // deleted id until checkpoint GC — the upper bound stays 3.
    g.begin_write().unwrap();
    g.delete_node(doomed, true).unwrap();
    g.commit_write();
    exec_autocommit(&g, "MATCH (n:L:M) REMOVE n:M").unwrap();
    let r = exec_cypher(&g, "MATCH (n:L) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
    // The drained :M count is a hard 0, exact.
    let r = exec_cypher(&g, "MATCH (n:M) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
}

/// LABS-370 (v1 follow-up, F-1-2): the base stats cannot see an
/// in-flight transaction's writes — inside the transaction the
/// short-circuit declines and the scan reads its own writes; after the
/// commit the stats answer again.
#[test]
fn count_only_declines_inside_a_transaction_and_reads_its_own_writes() {
    let g = count_graph();
    let scratch = write_scratch(&g);
    exec_write(&g, &scratch, "CREATE (a:A)-[:R]->(b:B)").unwrap();
    // The in-tx view: the scan must see the scratch write (a wrong
    // short-circuit would answer the base's stale 1).
    let view = ExecGraph::write(&g, &scratch);
    let r = exec_cypher_on(&view, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
    let r = exec_cypher_on(&view, "MATCH (a:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
    // Commit: the stats pick the write up and answer again.
    commit_scratch(&g, scratch);
    let r = exec_cypher(&g, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
    let r = exec_cypher(&g, "MATCH (a:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(2));
}

/// LABS-370 (v1 follow-up, F-1-2): a pinned older snapshot declines too —
/// the base stats are only exact for the latest published state (a
/// concurrent `apply_redo` advances them past an older pin).
#[test]
fn count_only_declines_on_a_pinned_older_snapshot() {
    let g = count_graph();
    let stale = ExecGraph::read_at(&g, 0);
    // Nothing is visible at ts 0 — the scan's answer; the stats would
    // answer the current populations.
    let r = exec_cypher_on(&stale, "MATCH (a:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    let r = exec_cypher_on(&stale, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
}

#[test]
fn count_only_stats_follow_deletes_and_label_mutations() {
    let g = count_graph();
    let r = exec_cypher(&g, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // A delete leaves the pair count exactly.
    exec_autocommit(&g, "MATCH (a:A)-[r:R]->(b:B) DELETE r").unwrap();
    let r = exec_cypher(&g, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    // Recreate and move the end node's labels: the counts follow both
    // endpoint sides.
    exec_autocommit(&g, "CREATE (a:A)-[:R]->(b:B)").unwrap();
    let r = exec_cypher(&g, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    exec_autocommit(&g, "MATCH (b:B:C) REMOVE b:C").unwrap();
    let r = exec_cypher(&g, "MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
}

/// LABS-370 round 3 (F-1-3): the short-circuit answers a
/// whole-population count — one unbound seed row, the statement's
/// opening stage. `run_clauses_mode` runs per part with the previous
/// stage's rows (walk_statement → next_seeds → result_seed_rows), so a
/// NEXT/WHEN/ELSE body seeded with N rows must answer N × population
/// (0 when N = 0) — the recognizer declines on anything but the one
/// unbound row, and the normal pipeline answers through the scan.
#[test]
fn count_only_declines_seeded_rows_beyond_one_unbound_seed() {
    let g = count_graph();
    // Round 4, F-4-3: the probe feeds through the real pipeline — front
    // lowering plus `relate_planner::plan` — so the clauses are the
    // shape production sends (whatever the planner does or does not
    // normalize away, the raw front lowering's static `label_expr` mirror
    // included), never a hand-stripped shape no pipeline stage produces.
    let q = relate_front::parse_and_lower("MATCH (a:A) RETURN count(*) AS n").unwrap();
    let planned = relate_planner::plan(q, &mut |_| false).unwrap();
    let clauses: Vec<Clause> = planned
        .parts
        .iter()
        .flat_map(|part| part.clauses.iter())
        .cloned()
        .collect();
    let view = ExecGraph::read(&g);
    // The statement's opening stage: exactly one row, no bindings — the
    // one shape the short-circuit answers.
    assert!(stats_view_serves(&view, &[Row::new()]));
    assert!(count_only_stats_result(&view, &clauses).unwrap().is_some());
    // N = 0: a seeded stage with no rows must answer 0, not the
    // population — decline.
    assert!(!stats_view_serves(&view, &[]));
    // N = 2: the answer would be 2 × population — decline.
    let two = vec![Row::new(), Row::new()];
    assert!(!stats_view_serves(&view, &two));
    // One row that already carries bindings: the count is not
    // whole-population over an unbound scan — decline.
    let bound = vec![Row::from([("x".to_string(), Value::Int(1))])];
    assert!(!stats_view_serves(&view, &bound));
}

/// LABS-370 round 3 (F-1-3): inline pattern predicates the counts never
/// checked — node-level and rel-level WHERE change the scan's row set;
/// the recognizer declines and the scan answers them.
#[test]
fn count_only_declines_inline_pattern_predicates() {
    let g = count_graph();
    // Node-level inline WHERE.
    declines_the_shortcircuit(&g, "MATCH (a:A WHERE a.x > 1) RETURN count(*) AS n");
    let r = exec_cypher(&g, "MATCH (a:A WHERE a.x > 1) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    // Rel-level inline WHERE.
    declines_the_shortcircuit(
        &g,
        "MATCH (a:A)-[r:R WHERE r.x > 1]->(b:B) RETURN count(*) AS n",
    );
    let r = exec_cypher(
        &g,
        "MATCH (a:A)-[r:R WHERE r.x > 1]->(b:B) RETURN count(*) AS n",
    );
    assert_eq!(r.rows[0][0], Value::Int(0));
}

/// LABS-370 round 5 (the rust review's self-loop finding): a self-loop
/// rides both adjacency sides of its own node, so the label mutation's
/// incident walk sees it twice — the (mutated, type, mutated) diagonal
/// pair must be charged once, not once per side, or the pair counts
/// diverge from the scan on the node's label add and remove.
#[test]
fn count_only_self_loop_label_mutation_charges_the_diagonal_once() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    g.create_rel(a, a, "SELF".into(), BTreeMap::new()).unwrap();
    g.commit_write();
    // Add: the one self-loop realizes the (B, SELF, B) diagonal once —
    // the walk charged it once per adjacency side before the fix (2).
    exec_autocommit(&g, "MATCH (a:A) SET a:B").unwrap();
    let r = exec_cypher(&g, "MATCH (x:B)-[:SELF]->(y:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // The off-diagonal crosses are one each, not doubled.
    let r = exec_cypher(&g, "MATCH (x:A)-[:SELF]->(y:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    let r = exec_cypher(&g, "MATCH (x:B)-[:SELF]->(y:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
    // Remove: the same diagonal, drained once on the way down.
    exec_autocommit(&g, "MATCH (a:A:B) REMOVE a:B").unwrap();
    let r = exec_cypher(&g, "MATCH (x:B)-[:SELF]->(y:B) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
    let r = exec_cypher(&g, "MATCH (x:B)-[:SELF]->(y:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(0));
}

/// LABS-370 round 3 (F-1-4): a same-variable (self-loop) pattern
/// `(a:A)-[:SELF]->(a:A)` answered from the (A,SELF,A) pair count would
/// count distinct-endpoint rels the scan's same-variable shape excludes
/// — the recognizer declines and the scan answers.
#[test]
fn count_only_declines_same_variable_self_loop_shapes() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    let a2 = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    g.create_rel(a, a, "SELF".into(), BTreeMap::new()).unwrap();
    // The pair count (A,SELF,A) counts this distinct-endpoint rel too;
    // the scan's same-variable shape does not — the divergence the
    // decline must pin.
    g.create_rel(a, a2, "SELF".into(), BTreeMap::new()).unwrap();
    g.commit_write();
    declines_the_shortcircuit(&g, "MATCH (a:A)-[:SELF]->(a:A) RETURN count(*) AS n");
    // The scan's answer: the same-variable shape counts only the true
    // self-loop (the walker's mid-walk binding on the repeated name), so
    // the scan answers 1 while the pair count (A,SELF,A) — which counts
    // the distinct-endpoint rel too — still answers 2. The decline is
    // what keeps that divergence out of the answer.
    let r = exec_cypher(&g, "MATCH (a:A)-[:SELF]->(a:A) RETURN count(*) AS n");
    assert_eq!(r.rows[0][0], Value::Int(1));
}

fn answers_from_shortcircuit(g: &Graph, cypher: &str, expected: i64) {
    let clauses = clauses_of(cypher);
    let view = ExecGraph::read(g);
    let res = count_only_stats_result(&view, &clauses)
        .unwrap()
        .unwrap_or_else(|| panic!("expected stats short-circuit for: {cypher}"));
    assert_eq!(res.rows[0][0], Value::Int(expected), "{cypher}");
    assert_eq!(
        exec_cypher(g, cypher).rows[0][0],
        Value::Int(expected),
        "full execution parity: {cypher}"
    );
}

#[test]
fn count_distinct_node_identity_answers_from_stats_and_declines_non_identity() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let first = g
        .create_node(
            vec!["N".into()],
            BTreeMap::from([("k".into(), Value::Int(1))]),
        )
        .unwrap();
    for i in 2..=6i64 {
        g.create_node(
            vec!["N".into()],
            BTreeMap::from([("k".into(), Value::Int(i % 2))]),
        )
        .unwrap();
    }
    let last = g
        .create_node(
            vec!["N".into()],
            BTreeMap::from([("k".into(), Value::Int(7))]),
        )
        .unwrap();
    let extra = g.create_node(vec!["M".into()], BTreeMap::new()).unwrap();
    g.create_rel(extra, extra, "R".into(), BTreeMap::new())
        .unwrap();
    g.commit_write();

    // Delete both ends so live count is 5 (label N) and 6 (all nodes).
    g.begin_write().unwrap();
    g.delete_node(first, false).unwrap();
    g.delete_node(last, false).unwrap();
    g.commit_write();

    answers_from_shortcircuit(&g, "MATCH (n:N) RETURN count(DISTINCT n) AS x", 5);
    answers_from_shortcircuit(&g, "MATCH (n:N) RETURN count(DISTINCT id(n)) AS x", 5);
    answers_from_shortcircuit(&g, "MATCH (n) RETURN count(DISTINCT n) AS x", 6);
    answers_from_shortcircuit(&g, "MATCH (n) RETURN count(DISTINCT id(n)) AS x", 6);
    answers_from_shortcircuit(&g, "MATCH (n:NoSuch) RETURN count(DISTINCT n) AS x", 0);

    // Non-identity, filtered, property-map, or joined shapes must decline.
    declines_the_shortcircuit(&g, "MATCH (n:N) RETURN count(DISTINCT n.k) AS x");
    declines_the_shortcircuit(
        &g,
        "MATCH (n:N) WHERE n.k = 1 RETURN count(DISTINCT n) AS x",
    );
    declines_the_shortcircuit(&g, "MATCH (n:N {k: 1}) RETURN count(DISTINCT n) AS x");
    declines_the_shortcircuit(&g, "MATCH (a:M)-[:R]->(b:M) RETURN count(DISTINCT a) AS x");
    declines_the_shortcircuit(
        &g,
        "MATCH (a:M)-[:R]->(b:M) RETURN count(DISTINCT id(a)) AS x",
    );
}

#[test]
fn count_static_rel_type_union_sums_exact_directed_counts() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    let b = g.create_node(vec!["B".into()], BTreeMap::new()).unwrap();
    g.create_rel(a, b, "R".into(), BTreeMap::new()).unwrap();
    g.create_rel(a, a, "R".into(), BTreeMap::new()).unwrap();
    g.create_rel(a, b, "S".into(), BTreeMap::new()).unwrap();
    g.create_rel(a, b, "T".into(), BTreeMap::new()).unwrap();
    g.commit_write();

    // Directed R|S sums R (2, incl. self-loop) + S (1) = 3; T is excluded.
    answers_from_shortcircuit(&g, "MATCH ()-[:R|S]->() RETURN count(*) AS c", 3);
    answers_from_shortcircuit(&g, "MATCH ()<-[:R|S]-() RETURN count(*) AS c", 3);
    // Repeated alternative contributes only once.
    answers_from_shortcircuit(&g, "MATCH ()-[:R|S|R]->() RETURN count(*) AS c", 3);
    answers_from_shortcircuit(&g, "MATCH ()-[:R|R]->() RETURN count(*) AS c", 2);
    // Unknown type in union contributes 0.
    answers_from_shortcircuit(&g, "MATCH ()-[:R|NOPE]->() RETURN count(*) AS c", 2);
    // Bound rel variable still works.
    answers_from_shortcircuit(&g, "MATCH ()-[r:R|S]->() RETURN count(r) AS c", 3);

    // Undirected, repeated endpoint, labeled endpoints, and inline WHERE decline.
    declines_the_shortcircuit(&g, "MATCH ()-[:R|S]-() RETURN count(*) AS c");
    declines_the_shortcircuit(&g, "MATCH (x)-[:R|S]->(x) RETURN count(*) AS c");
    declines_the_shortcircuit(&g, "MATCH (:A)-[:R|S]->(:B) RETURN count(*) AS c");
    declines_the_shortcircuit(
        &g,
        "MATCH ()-[r:R|S WHERE r.x > 0]->() RETURN count(*) AS c",
    );
}
