//! The FOREACH side-effect boundary (dispatch): the body runs for its
//! writes only, and the admitted clause set (the updating clauses) is the
//! front's `validate_foreach_body` rule, applied before lowering — the one
//! home of the rule (`foreach_from_stream` keeps no second copy, which
//! would have to re-spell the classification over the IR clause
//! vocabulary). Everything the body produces — a void CALL's rows, a
//! conditional's merge — is consumed by the boundary by design.
//!
//! List isolation (`list_sees_body_writes`): a list that reads the store
//! under a writing body is evaluated for every row before any body write
//! — pinned across the batch split, for every write clause, nested, for
//! the null/non-list and error forms, and against the pool (the hold
//! refuses past it; a row-local list streams through the barrier).

use relate_core::Value;
use relate_front::parse_and_lower;

use super::foreach::list_sees_body_writes;
use super::test_support::{
    autocommit_int, batches_ledger, clauses_of, count_of, exec_autocommit, exec_cypher_on,
    expect_write_error, write_scratch, PAST_BATCH_ROWS, STREAMED_ROWS,
};
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::test_support::assert_pool_refusal;

/// Neo4j iterates a non-list expression once (as a one-element list) and a
/// null expression zero times — the harness pins both spellings
/// (`FOREACH(v IN 1 | …)` and `FOREACH(v IN <boolean> | …)`).
#[test]
fn a_non_list_expression_iterates_once_and_null_never() {
    let g = Graph::default();
    let scratch = write_scratch(&g);
    let view = ExecGraph::write(&g, &scratch);
    exec_cypher_on(&view, "FOREACH (v IN 1 | CREATE ({property: v}))");
    exec_cypher_on(
        &view,
        "FOREACH (v IN true and false xor true or false = false | CREATE ({property: v}))",
    );
    exec_cypher_on(&view, "FOREACH (v IN null | CREATE ())");
    assert_eq!(
        exec_cypher_on(&view, "MATCH (n) RETURN count(n) AS c").rows,
        vec![vec![Value::Int(2)]]
    );
}

/// The composition is rejected by the front's validate battery before the
/// planner or executor ever see it (`foreach_from_stream` applies no second copy:
/// the rule lives once, over the parser AST it needs).
#[test]
fn a_return_inside_a_foreach_body_fails_closed_at_the_front() {
    let err = parse_and_lower("FOREACH (i IN [1] | RETURN 1)")
        .expect_err("the RETURN guard rejects the body before execution");
    assert_eq!(
        err.to_string(),
        "syntax error: InvalidClauseComposition: invalid FOREACH: invalid use of RETURN inside 'FOREACH'"
    );
}

/// One `:T` node with two `S` edges to `:Z:Fresh` nodes.
fn t_with_two_s() -> Graph {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (t:T), (t)-[:S]->(:Z:Fresh), (t)-[:S]->(:Z:Fresh)",
    )
    .unwrap();
    g
}

/// The reported repro: the second row's pattern comprehension saw the
/// edge the first row's body created — 8 `KNOWS` edges where Neo4j,
/// evaluating every list before any body write, has 6.
#[test]
fn a_pattern_comprehension_list_sees_no_earlier_rows_body_writes() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:Person {name: 'A'}), (b:Person {name: 'B'}), \
         (a)-[:KNOWS]->(b), (b)-[:KNOWS]->(a)",
    )
    .unwrap();
    let result = exec_autocommit(
        &g,
        "MATCH (n1:Person)<-[:KNOWS]-(n2:Person) \
         FOREACH (u7 IN [(n2)-[r6:KNOWS]-(:Person) | 1] | CREATE (n2)-[:KNOWS]->(n1)) \
         WITH count(*) AS rows MATCH ()-[r:KNOWS]->() RETURN rows, count(r) AS knows",
    )
    .unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(2), Value::Int(6)]]);
}

/// List isolation spans batches: an isolation holding only one batch
/// would let batch 2's lists see batch 1's writes. Every row's
/// `COLLECT` is the empty pre-statement answer, so each row creates
/// one node — `PAST_BATCH_ROWS`, never the triangular count a per-row
/// list would see.
#[test]
fn list_isolation_spans_the_batch_split() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {PAST_BATCH_ROWS}) AS i \
             FOREACH (x IN COLLECT {{ MATCH (k:K) RETURN k }} + [1] | CREATE (:K))"
        ),
    )
    .unwrap();
    assert_eq!(
        autocommit_int(&g, "MATCH (k:K) RETURN count(k) AS c"),
        PAST_BATCH_ROWS as i64
    );
}

/// Each write clause the body may carry conflicts with a store-reading
/// list: every row sees the pre-statement edges and nodes.
#[test]
fn set_remove_delete_and_merge_bodies_leave_the_lists_unchanged() {
    let g = t_with_two_s();
    exec_autocommit(
        &g,
        "MATCH (t:T) UNWIND [1, 2, 3] AS i \
         FOREACH (z IN [(t)-[:S]->(z) WHERE z.m IS NULL | z] | SET z.m = i)",
    )
    .unwrap();
    let ms = exec_autocommit(
        &g,
        "MATCH (:T)-[:S]->(z) RETURN collect(DISTINCT z.m) AS ms",
    )
    .unwrap();
    assert_eq!(ms.rows, vec![vec![Value::List(vec![Value::Int(3)].into())]]);

    let g = t_with_two_s();
    exec_autocommit(
        &g,
        "MATCH (t:T) UNWIND [1, 2] AS i \
         FOREACH (z IN [(t)-[:S]->(z:Fresh) | z] | REMOVE z:Fresh CREATE (:Hit))",
    )
    .unwrap();
    assert_eq!(autocommit_int(&g, "MATCH (h:Hit) RETURN count(h) AS c"), 4);

    let g = t_with_two_s();
    exec_autocommit(
        &g,
        "MATCH (t:T) UNWIND [1, 2] AS i \
         FOREACH (r IN [(t)-[r:S]->() | r] | DELETE r CREATE (:Del))",
    )
    .unwrap();
    assert_eq!(autocommit_int(&g, "MATCH (d:Del) RETURN count(d) AS c"), 4);
    assert_eq!(
        autocommit_int(&g, "MATCH ()-[s:S]->() RETURN count(s) AS c"),
        0
    );

    let g = t_with_two_s();
    exec_autocommit(
        &g,
        "MATCH (t:T) UNWIND [1, 2] AS i \
         FOREACH (x IN COLLECT { MATCH (k:Mk) RETURN k.n AS n } + [0] | \
         MERGE (:Mk {n: i}) CREATE (:Tick))",
    )
    .unwrap();
    assert_eq!(autocommit_int(&g, "MATCH (k:Tick) RETURN count(k) AS c"), 2);
}

/// The nested forms: an outer list is isolated from its nested body's
/// writes, and an inner list is its own clause's — evaluated per outer
/// pass, so it sees the earlier rows' inner writes (Neo4j's answers).
#[test]
fn nested_foreach_isolates_each_list_from_its_own_body() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:T)").unwrap();
    exec_autocommit(
        &g,
        "MATCH (t:T) UNWIND [1, 2] AS i \
         FOREACH (x IN [(t)-[:S]->(z) | z] + [1] | \
         FOREACH (y IN [1] | CREATE (t)-[:S]->(:Z)))",
    )
    .unwrap();
    assert_eq!(
        autocommit_int(&g, "MATCH ()-[s:S]->() RETURN count(s) AS c"),
        2
    );

    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:T)").unwrap();
    exec_autocommit(
        &g,
        "MATCH (t:T) UNWIND [1, 2] AS i \
         FOREACH (o IN [1] | \
         FOREACH (x IN [(t)-[:S]->(z) | z] + [1] | CREATE (t)-[:S]->(:Z)))",
    )
    .unwrap();
    assert_eq!(
        autocommit_int(&g, "MATCH ()-[s:S]->() RETURN count(s) AS c"),
        3
    );
}

/// An isolated list keeps the iteration rules: a non-list iterates once,
/// null never. Both rows see no `:Q`, so both iterate the `1` once; a
/// second run sees the two and iterates null zero times.
#[test]
fn an_isolated_list_iterates_a_non_list_once_and_null_never() {
    let g = Graph::default();
    let statement = "UNWIND [1, 2] AS i \
         FOREACH (x IN CASE WHEN COUNT { (:Q) } > 0 THEN null ELSE 1 END | CREATE (:Q))";
    exec_autocommit(&g, statement).unwrap();
    assert_eq!(autocommit_int(&g, "MATCH (q:Q) RETURN count(q) AS c"), 2);
    exec_autocommit(&g, statement).unwrap();
    assert_eq!(autocommit_int(&g, "MATCH (q:Q) RETURN count(q) AS c"), 2);
}

/// A later row's list error fails the whole statement: the isolated
/// lists are all evaluated before the first body runs, and the earlier
/// row's body writes nothing that commits.
#[test]
fn a_later_rows_list_error_fails_the_statement() {
    let g = Graph::default();
    let error = expect_write_error(
        &g,
        "UNWIND [1, 0] AS d FOREACH (x IN COLLECT { MATCH (k:K) RETURN k } + [1 / d] | \
         CREATE (:K))",
    );
    assert!(
        matches!(
            error,
            relate_core::Error::Arithmetic(relate_core::ArithmeticFailure::DivisionByZero)
        ),
        "{error}"
    );
    assert_eq!(autocommit_int(&g, "MATCH (k:K) RETURN count(k) AS c"), 0);
}

/// A list that reads only its own row (a literal, a property, a label)
/// keeps the barrier: sixteen batches answer under a six-batch pool. The
/// body's one constant-key `MERGE` keeps the writes' own charge out of
/// the picture, so a hold here would be the only thing to refuse.
#[test]
fn a_row_local_list_streams_through_the_barrier() {
    for list in ["[i]", "[t.v]", "CASE WHEN t:L THEN [] ELSE [1] END"] {
        let g = Graph::default();
        exec_autocommit(&g, "CREATE (:T {v: 0})").unwrap();
        let mut ledger = batches_ledger(6, 1);
        let result = relate_core::tokens::with_installed_ledger(&mut ledger, || {
            exec_autocommit(
                &g,
                &format!(
                    "MATCH (t:T) UNWIND range(1, {STREAMED_ROWS}) AS i \
                 FOREACH (x IN {list} | MERGE (:M {{i: 0}})) RETURN count(*) AS c"
                ),
            )
        });
        assert_eq!(
            count_of(&result.expect(list)),
            STREAMED_ROWS as i64,
            "{list}"
        );
    }
}

/// The isolating hold is the declared, charged breaker: past the pool it
/// refuses with the typed resource-limit error, never a silent hold. The
/// constant-key `MERGE` writes one node, so the refusal reads the hold.
#[test]
fn an_isolated_list_refuses_past_the_pool() {
    let g = Graph::default();
    let mut ledger = batches_ledger(10, 1);
    let error = relate_core::tokens::with_installed_ledger(&mut ledger, || {
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1, {STREAMED_ROWS}) AS i \
             FOREACH (x IN COLLECT {{ MATCH (k:K) RETURN k }} | MERGE (:K)) \
             RETURN count(*) AS c"
            ),
        )
        .err()
        .expect("the isolating hold must refuse past the pool")
    });
    assert_pool_refusal(error);
}

/// Whether the statement's outermost FOREACH, read from the top-level
/// clause list, must isolate its list.
fn list_isolates(cypher: &str) -> bool {
    let clauses = clauses_of(cypher);
    let Some((list, body)) = clauses.iter().find_map(|clause| match clause {
        relate_ir::Clause::Foreach { list, clauses, .. } => Some((list, clauses)),
        _ => None,
    }) else {
        panic!("{cypher} has no FOREACH");
    };
    list_sees_body_writes(list, body)
}

/// A list that reads the store isolates under any writing body, a nested
/// body's writes included; a row-local or pure list never does, nor an
/// outer list whose inner FOREACH's list reads the store.
#[test]
fn only_a_store_reading_list_under_a_writing_body_isolates() {
    for (statement, isolates) in [
        (
            "MATCH (n) FOREACH (x IN [(n)-[:R]-() | 1] | CREATE (n)-[:R]->())",
            true,
        ),
        (
            "MATCH (n) FOREACH (r IN [(n)-[r:R]-() | r] | DELETE r)",
            true,
        ),
        (
            "MATCH (n) FOREACH (m IN [(n)--(m:L) | m] | REMOVE m:L)",
            true,
        ),
        (
            "MATCH (n) FOREACH (m IN [(n)--(m) | m] | SET m.v = 1)",
            true,
        ),
        (
            "MATCH (n) FOREACH (x IN COLLECT { MATCH (k:K) RETURN k } | MERGE (:K))",
            true,
        ),
        (
            "MATCH (n) FOREACH (x IN [(n)--() | 1] | FOREACH (y IN [1] | CREATE ()))",
            true,
        ),
        ("MATCH (n) FOREACH (x IN [n.v] | SET n.v = x + 1)", false),
        (
            "MATCH (n) FOREACH (x IN CASE WHEN n:L THEN [1] ELSE [] END | SET n:L)",
            false,
        ),
        ("MATCH (n) FOREACH (x IN range(1, 3) | CREATE ())", false),
        (
            "MATCH (n) FOREACH (x IN [1] | FOREACH (y IN [(n)--() | 1] | CREATE ()))",
            false,
        ),
    ] {
        assert_eq!(list_isolates(statement), isolates, "{statement}");
    }
}
