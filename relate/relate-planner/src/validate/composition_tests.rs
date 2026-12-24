//! The composition rules this crate owns are pinned here. The
//! `CALL … IN TRANSACTIONS` rule reads the one per-clause write answer
//! ([`crate::clause_mutates_store`]) — the schema DDL commands are
//! writes in the classification (a catalog change persists while moving
//! no ADR-0309 counter); in practice they die earlier, at the standalone
//! rule pinned below, so the write-before pin rides a plain write. The `USE` rule is positional, not
//! write-dependent (a `USE` after any preceding clause is misplaced). The
//! third write-predicate consumer, the expression-subquery rejection in
//! `expr_check`, is pinned end to end in the facade's
//! `relate/tests/namespace.rs`.

use relate_front::parse_and_lower;
use relate_ir::{Clause, Expr};

use crate::rejection;

/// The conclude rule's CE text — the planner-crate spelling of the one
/// production text (`chain.rs`'s `CONCLUDE_REFUSAL`) and the facade
/// suite's `MUST_CONCLUDE_SUFFIX` (a test-target boundary: the facade's
/// test common is not importable here, and production constants are not
/// a test's to import).
const MUST_CONCLUDE: &str =
    "InvalidClauseComposition: query must conclude with RETURN, FINISH, an update, or a unit subquery";

/// The `USE` placement rule is positional: any clause ahead of it — write or
/// read — makes it misplaced. (An earlier revision asked the write predicate
/// here; the rule no longer reads write history, so the test pins the
/// positional answer with a non-writing preceding clause.)
///
/// The `USE` clause is inserted by hand because the front-end's own placement
/// gate refuses a misplaced `USE` during lowering — for every statement the
/// product admits, that gate answers first. This planner arm is the backstop
/// for a plan that reached the planner some other way.
#[test]
fn use_after_a_preceding_clause_is_rejected() {
    let mut query = parse_and_lower("MATCH (n) RETURN n").expect("the statement lowers");
    let [part] = query.parts.as_mut_slice() else {
        panic!("expected one part");
    };
    part.clauses.insert(
        1,
        Clause::Use {
            graph: Expr::String("neo4j".to_string()),
        },
    );
    let error = crate::part_error(&query);
    assert!(
        error.contains("InvalidPlacementOfUseClause: USE must be the first clause"),
        "unexpected error: {error}"
    );
}

/// A write cannot precede `CALL { … } IN TRANSACTIONS`; the rule asks
/// "did a write run before the batched subquery?" and rides a plain
/// write head — the catalog DDL heads that once served here die earlier,
/// at the standalone rule below.
#[test]
fn write_before_call_in_transactions_is_rejected() {
    let cases = [
        (
            "CREATE (n:Boxed)\nCALL { CREATE (m:Other) } IN TRANSACTIONS OF 1 ROWS",
            "CREATE",
            "CREATE (n:Boxed)",
        ),
        (
            "MATCH (n)\nSET n.v = 1\nWITH n\nCALL (n) { SET n.w = 2 } IN TRANSACTIONS OF 1 ROW",
            "SET",
            "SET n.v = 1",
        ),
        (
            "MATCH (n)\nMERGE (n)-[:R]->(:B)\nCALL () { CREATE (:C) } IN TRANSACTIONS",
            "MERGE",
            "MERGE (n)-[:R]->(:B)",
        ),
        (
            "MATCH (n)\nDETACH DELETE n\nCALL () { CREATE (:C) } IN TRANSACTIONS",
            "DELETE",
            "DETACH DELETE n",
        ),
        (
            "MATCH (n)\nREMOVE n.v\nCALL () { CREATE (:C) } IN TRANSACTIONS",
            "REMOVE",
            "REMOVE n.v",
        ),
        (
            "FOREACH (i IN [1] | CREATE (:A))\nCALL () { CREATE (:C) } IN TRANSACTIONS",
            "FOREACH",
            "FOREACH (i IN [1] | CREATE (:A))",
        ),
        (
            "CALL () {\n  MERGE (:Seed {id: 1})\n}\nCALL () { CREATE (:C) } IN TRANSACTIONS",
            "MERGE",
            "MERGE (:Seed {id: 1})",
        ),
        (
            "CREATE (a:A)\nSET a.x = 1\nCALL () { CREATE (:C) } IN TRANSACTIONS",
            "CREATE",
            "CREATE (a:A)",
        ),
    ];
    for (cypher, keyword, expected_slice) in cases {
        let query = crate::query_of(cypher);
        let err = crate::plan(query, &mut |_| false).expect_err(cypher);
        let text = err.to_string();
        assert!(
            text.contains("WriteBeforeCallInTransactions:")
                && text.contains(&format!(
                    "{keyword} writes before CALL {{ ... }} IN TRANSACTIONS"
                ))
                && text.contains("separate statement first")
                && text.contains("move it inside the subquery"),
            "{cypher}: unexpected error: {text}"
        );
        let span = err
            .span()
            .unwrap_or_else(|| panic!("{cypher}: expected located span, got {err:?}"));
        assert_eq!(
            &cypher[span.start() as usize..span.end() as usize],
            expected_slice,
            "{cypher}: wrong span slice"
        );
    }
}

#[test]
fn hand_built_unspanned_write_before_call_in_transactions_stays_unlocated() {
    let mut query = crate::query_of("CALL { CREATE (m:Other) } IN TRANSACTIONS OF 1 ROWS");
    query.parts[0].clauses.insert(
        0,
        Clause::Create {
            patterns: Vec::new(),
            span: Default::default(),
        },
    );
    let err = crate::plan(query, &mut |_| false).expect_err("unspanned write must be rejected");
    assert!(err
        .to_string()
        .contains("WriteBeforeCallInTransactions: CREATE"));
    assert_eq!(err.span(), None);
}

/// The same rule across `NEXT` stages: a writing part refuses a batched
/// subquery in a later part (42I25) — the chained statement's parts are
/// one statement, so the writing part precedes the batched part exactly
/// like a write clause does. A chain-level fact, so these pins ride the
/// whole-statement plan, not the part-scoped helper.
#[test]
fn a_writing_next_part_refuses_call_in_transactions_in_a_later_part() {
    for cypher in [
        // The ON ERROR CONTINUE spelling.
        "CREATE (n:Start) WITH n RETURN n \
         NEXT CALL (n) { CREATE (:Made) } IN TRANSACTIONS ON ERROR CONTINUE \
         RETURN count(*) AS c",
        // The bare spelling: the modifier battery is not the rule's.
        "CREATE (n:Start) RETURN n \
         NEXT CALL (n) { CREATE (:Made) } IN TRANSACTIONS \
         RETURN count(*) AS c",
    ] {
        let error = rejection(cypher);
        assert!(
            error.contains("WriteBeforeCallInTransactions"),
            "{cypher}: unexpected error: {error}"
        );
    }
}

/// The refusal is the *unbatched* writes': a batched part's own writes run
/// in its batches' transactions, so nothing behind them counts as a write
/// clause for a later part. The reading half — a later part reading what
/// the statement's own batches committed — is the shape the rule must not
/// over-reach past; the batched half is the same policy's second
/// spelling, pinned with it so the chain fact cannot over-reach past the
/// batches.
#[test]
fn a_batched_part_does_not_refuse_a_later_part() {
    for cypher in [
        // The reading half: a NEXT part reading what the batches
        // committed.
        "UNWIND [1, 2, 3] AS i \
         CALL (i) { CREATE (z:Z {i: i}) } IN TRANSACTIONS OF 1 ROW \
         RETURN count(*) AS _ \
         NEXT MATCH (z:Z) RETURN z.i AS zi",
        // The batched half: the same policy's second spelling, pinned so
        // the chain fact cannot over-reach past the batches.
        "UNWIND [1, 2, 3] AS i \
         CALL (i) { CREATE (z:Z {i: i}) } IN TRANSACTIONS OF 1 ROW \
         RETURN count(*) AS _ \
         NEXT CALL { CREATE (:W) } IN TRANSACTIONS OF 1 ROW \
         RETURN count(*) AS c",
        // A batched subquery nested inside a WHEN arm is also batched and
        // must not taint a later NEXT batched stage.
        "WHEN true THEN { CALL { CREATE (:Z) } IN TRANSACTIONS OF 1 ROW RETURN count(*) AS _ } \
         ELSE { RETURN 0 AS _ } \
         NEXT CALL { CREATE (:W) } IN TRANSACTIONS OF 1 ROW \
         RETURN count(*) AS c",
    ] {
        crate::plan_of(cypher);
    }
}

/// `LOAD CSV` only reads a file: the bulk-load idiom feeds it into
/// `CALL { … } IN TRANSACTIONS` (REL8-1224), while a real write before the
/// same call is still refused.
#[test]
fn load_csv_may_precede_call_in_transactions() {
    crate::plan_of(
        "LOAD CSV FROM 'file:///rows.csv' AS row \
         CALL (row) { CREATE (:X {v: row[0]}) } IN TRANSACTIONS",
    );
    // The same answer below the top level: a body that only reads a file.
    crate::plan_of(
        "CALL { LOAD CSV FROM 'file:///rows.csv' AS row RETURN row } \
         CALL (row) { CREATE (:X {v: row[0]}) } IN TRANSACTIONS",
    );
    let error = rejection(
        "LOAD CSV FROM 'file:///rows.csv' AS row \
         CREATE (:Y) \
         CALL (row) { CREATE (:X {v: row[0]}) } IN TRANSACTIONS",
    );
    assert!(
        error.contains("WriteBeforeCallInTransactions"),
        "unexpected error: {error}"
    );
}

/// A grammar-ending DDL command is standalone whichever AST carries it
/// (`clause_kind::clause_is_ddl_command`'s family — schema DDL plus
/// `ALTER DATABASE`): its grammar ends at its own `OPTIONS`/EOF, so every
/// continuation is rejected — `WITH`, `RETURN` and `FINISH` alike (live
/// 2026.10.1, probed 2026-11-08; the front end's own scope check owns the
/// `SET` form). The SHOW commands project rows and compose freely; their
/// acceptance is pinned in `relate/relate/tests/integration/ddl_result_shape.rs`.
/// `ALTER DATABASE` is a family member by grammar (live rejects every
/// continuation) but cannot serve as this pin's head: the front end's
/// own administration gate answers first with its unsupported-command
/// rejection, so the planner rule is its backstop.
#[test]
fn a_grammar_ending_ddl_command_is_standalone() {
    for cypher in [
        "CREATE CONSTRAINT c FOR (n:L) REQUIRE n.p IS UNIQUE WITH 1 AS x",
        "CREATE CONSTRAINT c FOR (n:L) REQUIRE n.p IS UNIQUE RETURN 1",
        "CREATE CONSTRAINT c FOR (n:L) REQUIRE n.p IS UNIQUE FINISH",
        "CREATE INDEX i FOR (n:L) ON (n.p) WITH 1 AS x",
    ] {
        let err = rejection(cypher);
        assert!(
            err.contains(
                "InvalidClauseComposition: schema and database-alteration commands must be standalone clauses"
            ),
            "{cypher}: {err}"
        );
    }
}

/// REL8-2594: a query's own conclusion may not be a result-returning
/// `CALL { … }` — live Neo4j refuses the shape with its cannot-conclude
/// error ("Query cannot conclude with CALL … a unit subquery call …").
/// The rule is scoped to the conclusions live judges: the statement's
/// final clause (the finding's two repros, scope-less and importing; a
/// final `NEXT` part; the last `UNION` arm — the query's last written
/// clause) and a `WHEN` arm body's (the arm-class round's probes).
#[test]
fn a_result_returning_call_subquery_cannot_conclude_a_part() {
    for cypher in [
        "CALL () { MATCH (g:Genre) RETURN g.name AS k }",
        "MATCH (a:Person) CALL (a) { MATCH (a)-[:KNOWS]->(b) RETURN b.name AS k }",
        "MATCH (n) RETURN 1 AS a NEXT CALL () { RETURN 2 AS b }",
        "CALL { RETURN 1 AS c } NEXT RETURN 1",
        "CALL () { RETURN 1 AS c } NEXT RETURN 1",
        "CALL () { RETURN 1 AS a } UNION ALL CALL () { RETURN 2 AS a }",
        "WHEN true THEN { CALL () { RETURN 1 AS x } }",
    ] {
        let error = rejection(cypher);
        assert!(
            error.contains(MUST_CONCLUDE),
            "{cypher}: unexpected error: {error}"
        );
    }
}

/// The positions upstream's acceptance corpus pins as legal — the
/// narrow rule's boundary controls (correctness/AggregationAndGrouping's
/// ordered-skip scenario, this suite's sibling in the harness): an
/// exporting `OPTIONAL CALL` may end a `UNION` arm another arm's
/// `RETURN` follows, and a nested exporting call may end a `CALL { … }`
/// body. Those, the unit subquery call (a body with no exporting
/// `RETURN` — an update tail, a void or lone-yield call tail), the
/// procedure call, and every `CALL { … }` another clause follows all
/// plan. So does the batched spelling, whatever its body — ADR-0210 §2
/// gives the concluding `… IN TRANSACTIONS` call its own projection
/// semantics, which this rule deliberately does not touch.
#[test]
fn unit_batched_and_followed_call_forms_stay_legal_conclusions() {
    for cypher in [
        "CALL () { CREATE (:X) }",
        "CALL { CREATE (:X) } NEXT RETURN 1",
        "CALL { RETURN 1 AS c } RETURN 1",
        "MATCH (n) CALL (n) { CREATE (:X) }",
        "CALL () { MATCH (n) CREATE (:X) }",
        "CALL () { MATCH (g:Genre) RETURN g.name AS k } RETURN k",
        "CALL () { MATCH (n) CALL () { RETURN 1 AS x } } RETURN 1 AS z",
        "OPTIONAL CALL () { MATCH (n:A) WITH n ORDER BY n.name ASC SKIP 1 \
         RETURN collect(n) AS data } \
         UNION ALL \
         WITH * WHERE false CALL () { MATCH (n:A) RETURN collect(n) AS data } RETURN *",
        "CALL { MATCH (n) RETURN n } IN TRANSACTIONS",
        "UNWIND [1, 2, 3] AS x CALL { WITH x RETURN x + 1 AS y } IN TRANSACTIONS OF 2 ROWS",
    ] {
        crate::plan_of(cypher);
    }
}
