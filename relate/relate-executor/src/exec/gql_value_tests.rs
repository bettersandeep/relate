use std::collections::BTreeMap;

use relate_core::tokens::with_installed_ledger;
use relate_core::Value;
use relate_front::parse_and_lower;
use relate_ir::{BinaryOp, Expr};
use relate_names::{SmallName, Token};
use relate_planner::{plan, plan_with_tokens, NoPatternStats};

use crate::consumer::StreamSink;
use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, SelectionMask};
use crate::eval::ValueScope;
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::batch::{take_batch_engagements, with_batch_disabled};
use super::kernels::{take_kernel_engagements, with_kernels_disabled};
use super::test_support::{
    batches_ledger, commit_scratch, exec_cypher, exec_cypher_resolved, exec_write, write_scratch,
    Builder, CountingConsumer,
};

/// The people fixture over the canonical builder: four `Person` nodes
/// with `name`/`age`/`score`, and a `KNOWS` chain off Alice — the graph
/// the predicate, star and hop tests read. The Cypher-created shape
/// (the end-to-end write path) is the integration suite's subject, not
/// this unit fixture's.
fn seeded_graph() -> Graph {
    let builder = Builder::new();
    let alice = builder.prop_node(
        "Alice",
        &["Person"],
        &[
            ("name", Value::String("Alice".into())),
            ("age", Value::Int(40)),
            ("score", Value::Int(90)),
        ],
    );
    let bob = builder.prop_node(
        "Bob",
        &["Person"],
        &[
            ("name", Value::String("Bob".into())),
            ("age", Value::Int(25)),
            ("score", Value::Int(50)),
        ],
    );
    let carol = builder.prop_node(
        "Carol",
        &["Person"],
        &[
            ("name", Value::String("Carol".into())),
            ("age", Value::Int(35)),
            ("score", Value::Int(70)),
        ],
    );
    let dave = builder.prop_node(
        "Dave",
        &["Person"],
        &[
            ("name", Value::String("Dave".into())),
            ("age", Value::Int(19)),
            ("score", Value::Int(95)),
        ],
    );
    builder.rel(alice, carol, "KNOWS", &[]);
    builder.rel(alice, bob, "KNOWS", &[]);
    builder.rel(carol, dave, "KNOWS", &[]);
    builder.done()
}

/// The module's one run-and-assert recipe: execute `cypher` over `g` and
/// assert its rows, handing the result back for the column assertions
/// the rule under test also pins.
fn assert_rows(g: &Graph, cypher: &str, expected: Vec<Vec<Value>>) -> super::QueryResult {
    let r = exec_cypher(g, cypher);
    assert_eq!(r.rows, expected, "{cypher}");
    r
}

/// The VALUE list and chaining: one clause defines many bindings, a
/// second clause reads the first's names.
#[test]
fn value_lists_chain_across_clauses() {
    let g = Graph::default();
    let r = assert_rows(
        &g,
        "VALUE x = 1, y = 2 RETURN x, y",
        vec![vec![Value::Int(1), Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["x", "y"]);
    assert_rows(
        &g,
        "VALUE x = 1 VALUE y = x + 1 RETURN x, y",
        vec![vec![Value::Int(1), Value::Int(2)]],
    );
}

/// Each UNION arm evaluates its own VALUE definitions: a nondeterministic
/// initializer yields one row per arm, not one shared row.
#[test]
fn union_arms_evaluate_their_own_value_defs() {
    let g = Graph::default();
    let r = exec_cypher(&g, "VALUE x = rand() RETURN x UNION RETURN x");
    assert_eq!(r.rows.len(), 1);
}

/// UNION ALL write parts evaluate their own definitions too: a leading
/// `EXISTS` over an empty graph is false in both write parts, each of
/// which creates the pattern it probes.
#[test]
fn union_all_write_parts_evaluate_per_part() {
    let g = Graph::default();
    let scratch = write_scratch(&g);
    let r = exec_write(
        &g,
        &scratch,
        "VALUE x = EXISTS { (:A)-[:R]->(:B) }
         CREATE (:A)-[:R]->(:B) RETURN x
         UNION ALL
         CREATE (:A)-[:R]->(:B) RETURN x",
    )
    .unwrap();
    assert_eq!(
        r.rows,
        vec![vec![Value::Bool(false)], vec![Value::Bool(false)]]
    );
}

/// Braces isolate a part's definitions: two arms may re-use one name,
/// and an arm sees the stage's definitions beside its own.
#[test]
fn braces_isolate_each_arms_value_defs() {
    let g = Graph::default();
    assert_rows(
        &g,
        "{ VALUE x = 1 RETURN x } UNION { VALUE x = 2 RETURN x }",
        vec![vec![Value::Int(1)], vec![Value::Int(2)]],
    );
    assert_rows(
        &g,
        "VALUE a = 10 { VALUE b = a + 1 RETURN a, b } UNION { VALUE b = a + 2 RETURN a, b }",
        vec![
            vec![Value::Int(10), Value::Int(11)],
            vec![Value::Int(10), Value::Int(12)],
        ],
    );
}

/// A scoped `CALL` body evaluates its definitions per driving row: a
/// nondeterministic initializer answers two distinct values over two
/// rows, and an importing body reads the row's binding.
#[test]
fn call_bodies_evaluate_value_defs_per_row() {
    let g = Graph::default();
    assert_rows(
        &g,
        "UNWIND [1, 2, 3] AS r CALL (r) { VALUE x = r + 1 RETURN x } RETURN r, x ORDER BY r",
        vec![
            vec![Value::Int(1), Value::Int(2)],
            vec![Value::Int(2), Value::Int(3)],
            vec![Value::Int(3), Value::Int(4)],
        ],
    );
    assert_rows(
        &g,
        "UNWIND [1, 2] AS r CALL (r) { VALUE x = rand() RETURN x } RETURN count(DISTINCT x) AS c",
        vec![vec![Value::Int(2)]],
    );
}

/// The star exclusion at the statement's own boundaries: a `RETURN *`
/// drops the VALUE bindings but keeps a `LET`, an explicit item re-adds
/// a name, and a `WITH` boundary drops or keeps names by the same rule.
#[test]
fn star_exclusion_at_return_and_with_boundaries() {
    let g = seeded_graph();

    let r = assert_rows(
        &g,
        "VALUE x = 1 LET y = 2 RETURN *",
        vec![vec![Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["y"]);

    let r = assert_rows(
        &g,
        "VALUE a = 1 LET z = 2 RETURN *, a",
        vec![vec![Value::Int(2), Value::Int(1)]],
    );
    assert_eq!(r.columns, vec!["z", "a"]);

    let r = assert_rows(
        &g,
        "VALUE x = 1 WITH x, 2 AS y RETURN *",
        vec![vec![Value::Int(1), Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["x", "y"]);

    let r = assert_rows(
        &g,
        "VALUE x = 1 WITH x, 2 AS y WITH y RETURN *",
        vec![vec![Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["y"]);

    assert_rows(
        &g,
        "VALUE x = 1 WITH x, 2 AS y WITH y RETURN y, x",
        vec![vec![Value::Int(2), Value::Int(1)]],
    );
}

/// A `MATCH`'s `RETURN *` under a VALUE scope: the exclusion holds
/// through a trailing `WHERE`, an `ORDER BY` key that reads the
/// constant, and a `DISTINCT` pass.
#[test]
fn match_star_keeps_the_exclusion_under_subclauses() {
    let g = seeded_graph();

    let r = exec_cypher(
        &g,
        "VALUE x = 30 MATCH (n:Person) WITH * WHERE n.age > x RETURN *",
    );
    assert_eq!(r.columns, vec!["n"]);
    assert_eq!(r.rows.len(), 2);

    let r = exec_cypher(
        &g,
        "VALUE x = 10 MATCH (n:Person) RETURN * ORDER BY n.age + x LIMIT 1",
    );
    assert_eq!(r.columns, vec!["n"]);
    assert_eq!(r.rows.len(), 1);

    let r = exec_cypher(&g, "VALUE x = 10 MATCH (n:Person) RETURN DISTINCT *");
    assert_eq!(r.columns, vec!["n"]);
    assert_eq!(r.rows.len(), 4);
}

/// Aggregation over a star under a VALUE scope: a count over a
/// nonexistent label still reads the constant, and an aggregating `*`
/// groups by the carried variables with the VALUE bindings excluded
/// from the columns.
#[test]
fn aggregation_over_star_reads_the_value_consts() {
    let g = seeded_graph();

    assert_rows(
        &g,
        "VALUE x = 10 MATCH (n:NonExistent) RETURN count(n) + x AS total",
        vec![vec![Value::Int(10)]],
    );

    let r = exec_cypher(&g, "VALUE x = 10 MATCH (n:Person) RETURN *, count(n) AS c");
    assert_eq!(r.columns, vec!["c", "n"]);
    assert_eq!(r.rows.len(), 4);
}

/// NEXT stages carry the VALUE bindings: the constants stay readable
/// past every stage boundary while `RETURN *` keeps excluding them, and
/// a braced arm's export carries its own names forward.
#[test]
fn next_stages_carry_value_bindings() {
    let g = Graph::default();

    let r = assert_rows(
        &g,
        "VALUE x = 1 RETURN 2 AS a NEXT RETURN *",
        vec![vec![Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["a"]);

    assert_rows(
        &g,
        "VALUE x = 1 RETURN 2 AS a NEXT RETURN a + x AS y",
        vec![vec![Value::Int(3)]],
    );

    let r = assert_rows(
        &g,
        "VALUE x = 1 RETURN x NEXT RETURN *",
        vec![vec![Value::Int(1)]],
    );
    assert_eq!(r.columns, vec!["x"]);

    let r = assert_rows(
        &g,
        "VALUE x = 1 RETURN x NEXT RETURN 2 AS b NEXT RETURN *",
        vec![vec![Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["b"]);

    assert_rows(
        &g,
        "VALUE x = 1 RETURN x NEXT RETURN 2 AS b NEXT RETURN b + x AS y",
        vec![vec![Value::Int(3)]],
    );

    assert_rows(
        &g,
        "{ VALUE x = 1 RETURN x AS a } NEXT RETURN a",
        vec![vec![Value::Int(1)]],
    );
}

/// A `__`-namespaced definition stays projectable by its own name: the
/// reservation governs star expansion, not explicit items.
#[test]
fn internal_named_value_defs_stay_projectable() {
    let g = Graph::default();
    let r = assert_rows(&g, "VALUE __x = 7 RETURN __x", vec![vec![Value::Int(7)]]);
    assert_eq!(r.columns, vec!["__x"]);
}

/// The `CALL` body forms: the `(*)` and `(vars)` imports see the
/// enclosing definitions, the naked and scoped forms shadow the outer
/// name with their own, and a body's `WITH *` excludes what the body
/// defines.
#[test]
fn call_bodies_inherit_and_shadow_value_defs() {
    let g = seeded_graph();

    assert_rows(
        &g,
        "VALUE x = 1 CALL (*) { RETURN x + 1 AS y } RETURN x + y AS z",
        vec![vec![Value::Int(3)]],
    );

    assert_rows(
        &g,
        "VALUE x = 1 CALL (x) { RETURN x + 1 AS y } RETURN x + y AS z",
        vec![vec![Value::Int(3)]],
    );

    assert_rows(
        &g,
        "VALUE x = 1 CALL () { VALUE x = 2 RETURN x AS y } RETURN x, y",
        vec![vec![Value::Int(1), Value::Int(2)]],
    );

    assert_rows(
        &g,
        "VALUE x = 1 CALL { VALUE x = 2 RETURN x AS y } RETURN x, y",
        vec![vec![Value::Int(1), Value::Int(2)]],
    );

    let r = assert_rows(
        &g,
        "CALL () { VALUE x = 1 WITH 2 AS b RETURN * } RETURN *",
        vec![vec![Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["b"]);
}

/// `WHEN` branches run under the driving row's scope: the branch reads
/// the enclosing definitions, its own definitions replace them for the
/// branch body, and each branch evaluates its own.
#[test]
fn when_branches_run_under_the_driving_row_scope() {
    let g = seeded_graph();

    let r = assert_rows(
        &g,
        "VALUE x = 1 WHEN true THEN { WITH 2 AS y RETURN * }",
        vec![vec![Value::Int(2)]],
    );
    assert_eq!(r.columns, vec!["y"]);

    assert_rows(
        &g,
        "VALUE x = 1 WHEN true THEN { UNWIND [1, 2] AS n RETURN count(*) + x AS z }",
        vec![vec![Value::Int(3)]],
    );

    assert_rows(
        &g,
        "WHEN true THEN { VALUE x = 1 RETURN x } ELSE { VALUE x = 2 RETURN x }",
        vec![vec![Value::Int(1)]],
    );
}

/// A `FOREACH` loop variable shadows the definition of the same name for
/// the body: the body's `x` is the loop element, the enclosing `x` and
/// `y` stay readable, and the enclosing `x` survives the loop.
#[test]
fn foreach_shadows_a_value_def_for_its_body() {
    let g = Graph::default();
    let scratch = write_scratch(&g);
    let r = exec_write(
        &g,
        &scratch,
        "VALUE x = 1 VALUE y = 2 FOREACH (x IN [10, 20] | CREATE (:F {v: x + y})) RETURN x",
    )
    .unwrap();
    assert_eq!(r.rows, vec![vec![Value::Int(1)]]);
    commit_scratch(&g, scratch);
    let created = exec_cypher(&g, "MATCH (f:F) RETURN f.v AS v ORDER BY v");
    assert_eq!(
        created.rows,
        vec![vec![Value::Int(12)], vec![Value::Int(22)]]
    );
}

/// A comprehension's element variable shadows the definition of the same
/// name inside its predicate and projection.
#[test]
fn comprehensions_shadow_a_value_def_for_their_element() {
    let g = Graph::default();
    assert_rows(
        &g,
        "VALUE x = 1 RETURN [x IN [2, 3] | x * 10] AS xs, x",
        vec![vec![
            Value::checked_list(vec![Value::Int(20), Value::Int(30)]).unwrap(),
            Value::Int(1),
        ]],
    );
}

/// The expression-subquery bodies with their own shape: an `EXISTS` over
/// an aggregating `WITH`, a bare `WITH *` body, a `COLLECT` reading the
/// outer constant beside its own definition, and a `NEXT` chain inside
/// the body.
#[test]
fn expression_subqueries_evaluate_their_own_value_defs() {
    let g = seeded_graph();

    assert_rows(
        &g,
        "VALUE x = 1 RETURN EXISTS { MATCH (n:NonExistent) WITH count(n) AS c RETURN c + x AS total } AS res",
        vec![vec![Value::Bool(true)]],
    );

    assert_rows(
        &g,
        "VALUE x = 1 RETURN EXISTS { WITH 2 AS y RETURN * } AS res",
        vec![vec![Value::Bool(true)]],
    );

    assert_rows(
        &g,
        "VALUE x = 1 RETURN COLLECT { WITH 2 AS y RETURN y + x AS z } AS cs",
        vec![vec![Value::checked_list(vec![Value::Int(3)]).unwrap()]],
    );

    assert_rows(
        &g,
        "VALUE x = 1 RETURN COLLECT { VALUE y = x + 1 RETURN y } AS cs",
        vec![vec![Value::checked_list(vec![Value::Int(2)]).unwrap()]],
    );

    assert_rows(
        &g,
        "RETURN EXISTS { VALUE x = 1 RETURN 2 AS a NEXT RETURN x + a AS b } AS res",
        vec![vec![Value::Bool(true)]],
    );
}

/// A popped trailing `WITH` in `match_chain` must not leave its star-exclusion
/// advance on the chain's returned scope; a 2-hop distinct-endpoint fold under
/// a `VALUE` constant reaches the scope-aware fixed-chain rung cleanly.
#[test]
fn popped_trailing_with_and_two_hop_distinct_fold_preserve_value_scope() {
    let g = seeded_graph();
    let res = exec_cypher(
        &g,
        "VALUE x = 1 MATCH (a:Person) WHERE a.age >= 30 WITH a.name AS n, x WITH n RETURN * ORDER BY n",
    );
    assert_eq!(res.columns, vec!["n".to_string()]);

    assert_rows(
        &g,
        "VALUE minAge = 30 MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person) WHERE a.age >= minAge RETURN count(DISTINCT c) AS cnt",
        vec![vec![Value::Int(1)]],
    );
}

/// The expression-subquery bodies that read definitions as pattern
/// constants: a `MATCH` inside the body binds its predicate's constant,
/// and the enclosing constant reaches a nested `EXISTS` beside the
/// driving row's own bindings.
#[test]
fn expression_subqueries_read_value_defs_as_pattern_consts() {
    let g = seeded_graph();

    assert_rows(
        &g,
        "RETURN EXISTS { VALUE target = 40 MATCH (n:Person) WHERE n.age = target RETURN n } AS res",
        vec![vec![Value::Bool(true)]],
    );

    assert_rows(
        &g,
        "RETURN EXISTS { VALUE target = 999 MATCH (n:Person) WHERE n.age = target RETURN n } AS res",
        vec![vec![Value::Bool(false)]],
    );

    assert_rows(
        &g,
        "VALUE x = 15 MATCH (n:Person) WITH DISTINCT n WHERE EXISTS { MATCH (m:Person) WHERE m.age = n.age + x } RETURN n.name AS name",
        vec![vec![Value::String("Bob".into())]],
    );
}

/// The ADR-0555 streaming shape under a VALUE scope, parametrized over
/// the terminal's projection spelling: a VALUE-carrying `WITH` streams
/// (each batch re-publishes the scope), and the streamed terminal
/// answers the same rows whether it names its column or reads `*`.
#[test]
fn value_carrying_with_and_terminal_still_stream() {
    let g = Graph::default();
    let params = BTreeMap::new();
    for (cypher, expected_column) in [
        (
            "VALUE x = 5 UNWIND range(1, 3000) AS i WITH i + x AS y RETURN y",
            "y",
        ),
        (
            "VALUE x = 5 UNWIND range(1, 3000) AS i WITH i + x AS y RETURN *",
            "y",
        ),
    ] {
        let planned = plan(parse_and_lower(cypher).unwrap(), &mut |_| false).unwrap();
        let mut consumer = CountingConsumer::default();
        let mut sink = StreamSink::new(&mut consumer);
        let _ =
            super::test_support::run_planned_streaming(&g, &planned, cypher, &params, &mut sink)
                .unwrap();
        assert!(sink.engaged(), "{cypher}");
        assert!(consumer.batches > 1, "{cypher}");
        assert_eq!(consumer.columns, vec![expected_column], "{cypher}");
        assert_eq!(consumer.rows, 3000, "{cypher}");
    }
}

/// The ledger-bounded top-k retention: an `ORDER BY`/`LIMIT` over a
/// VALUE-carrying stream keeps its top-k heap under a tight ledger —
/// the ordered window, never the collected table.
#[test]
fn order_by_limit_keeps_top_k_under_a_tight_ledger() {
    let g = Graph::default();
    let mut ledger = batches_ledger(8, 3);
    with_installed_ledger(&mut ledger, || {
        let bounded = exec_cypher(
            &g,
            "VALUE x = 5 UNWIND range(1, 100000) AS i WITH i + x AS y RETURN y ORDER BY y DESC LIMIT 3",
        );
        assert_eq!(
            bounded.rows,
            vec![
                vec![Value::Int(100005)],
                vec![Value::Int(100004)],
                vec![Value::Int(100003)],
            ]
        );
    });
}

/// The compiler-level proof: a VALUE scope constant compiles into a
/// `NodeBytecode` program whose batch evaluation admits exactly the
/// nodes the constant's comparison selects.
#[test]
fn value_consts_compile_to_node_bytecode() {
    let g = seeded_graph();

    let mut scope = Row::new();
    scope.insert("minAge".to_string(), Value::Int(30));
    let var = SmallName::from_name("n");
    let pred = Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(Expr::Property {
            expr: Box::new(Expr::Variable(var.clone())),
            key: SmallName::from_name("age"),
            key_id: Token::Unresolved,
        }),
        right: Box::new(Expr::Variable(SmallName::from_name("minAge"))),
    };
    let code = NodeBytecode::compile_entries_and_exprs_in_scope(
        Some(&var),
        std::iter::empty(),
        std::iter::once(&pred),
        ValueScope::of_consts(&scope),
    )
    .expect("VALUE scope constant must compile to NodeBytecode");

    let view = ExecGraph::read(&g);
    let params = BTreeMap::new();
    let ctx = ExecCtx::new(&view, &params).with_scope_consts(&scope);
    let mut prepared = code.prepare(ctx).unwrap();
    let nodes = view.all_node_ids();
    let mut mask = SelectionMask::all_set(nodes.len());
    prepared.eval_batch(ctx, &nodes, &mut mask).unwrap();
    assert_eq!(mask.count_ones(nodes.len()), 2);
}

/// The differential half of the batch-chain grid: every `VALUE` spelling
/// (plain, mirrored, `OR`, `NOT`) engages the scan/filter chain and
/// answers exactly what the chain-disabled oracle answers, the literal
/// bound keeping the same batched path.
#[test]
fn batch_chain_engages_for_value_consts() {
    let g = seeded_graph();
    for query in [
        "VALUE minAge = 30 MATCH (n:Person) WHERE n.age > minAge RETURN n.name LIMIT 99",
        "VALUE minAge = 30 MATCH (n:Person) WHERE minAge < n.age RETURN n.name LIMIT 99",
        "VALUE minAge = 30 VALUE minScore = 90 MATCH (n:Person) WHERE n.age > minAge OR n.score >= minScore RETURN count(n.name)",
        "VALUE minAge = 30 MATCH (n:Person) WHERE NOT (n.age <= minAge) RETURN *",
        // The literal bound keeps the same batched path.
        "PROFILE MATCH (n:Person) WHERE n.age > 30 RETURN n.name AS name LIMIT 99",
    ] {
        let _ = take_batch_engagements();
        let fast = exec_cypher_resolved(&g, query);
        assert!(
            take_batch_engagements() > 0,
            "batch chain should engage for: {query}"
        );
        let oracle = with_batch_disabled(|| exec_cypher_resolved(&g, query));
        assert_eq!(fast.columns, oracle.columns, "columns mismatch for: {query}");
        assert_eq!(fast.rows, oracle.rows, "mismatch for: {query}");
    }
}

/// The hop-kernel half of the grid: a VALUE constant on both endpoints
/// of a 2-hop pattern engages the multi-hop kernel and answers the
/// kernels-disabled oracle exactly.
#[test]
fn hop_kernels_engage_for_value_consts() {
    let g = seeded_graph();
    for hop_query in [
        "VALUE minAge = 30 MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age > minAge AND b.age > minAge RETURN a.name AS a, b.name AS b LIMIT 99",
        "VALUE minAge = 30 MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE minAge < a.age AND b.age > minAge RETURN *",
    ] {
        let _ = take_kernel_engagements();
        let fast_hop = exec_cypher_resolved(&g, hop_query);
        assert!(
            take_kernel_engagements() > 0,
            "multi-hop kernel should engage for: {hop_query}"
        );
        let oracle_hop = with_kernels_disabled(|| {
            let planned = plan_with_tokens(
                parse_and_lower(hop_query).unwrap(),
                &mut |_| false,
                &NoPatternStats,
                &g,
            )
            .unwrap();
            super::test_support::run_planned(&g, &planned, hop_query, &BTreeMap::new(), None)
                .unwrap()
        });
        assert_eq!(fast_hop.columns, oracle_hop.columns, "columns mismatch for: {hop_query}");
        assert_eq!(fast_hop.rows, oracle_hop.rows, "mismatch for: {hop_query}");
        assert_eq!(fast_hop.rows.len(), 1);
    }
}

/// A `WHEN` body's re-binding of a name the outer row also carries never
/// reads the outer value as a stale scope constant: the body's own
/// `WITH` wins, on the plain and the hop-kernel paths alike — the four
/// shapes as one table over the resolved-token run, each differing only
/// in its query and its expected rows.
#[test]
fn when_rebinding_does_not_read_stale_outer_scope_consts() {
    let g = seeded_graph();
    let cases = [
        (
            "RETURN 10 AS a NEXT WHEN true THEN { WITH 50 AS a MATCH (n:Person) WHERE a < n.age RETURN n.name AS name LIMIT 10 }",
            Vec::new(),
        ),
        (
            "RETURN 10 AS a NEXT WHEN true THEN { WITH 38 AS a MATCH (n:Person) WHERE a < n.age RETURN n.name AS name LIMIT 10 }",
            vec![vec![Value::String("Alice".into())]],
        ),
        (
            "RETURN 10 AS a NEXT WHEN true THEN { WITH 50 AS a MATCH (x:Person)-[:KNOWS]->(y:Person) WHERE a < x.age RETURN x.name AS x LIMIT 10 }",
            Vec::new(),
        ),
        (
            "VALUE minScore = 60 RETURN 10 AS a NEXT WHEN true THEN { WITH 38 AS a MATCH (n:Person) WHERE a < n.age AND n.score > minScore RETURN n.name AS name LIMIT 10 }",
            vec![vec![Value::String("Alice".into())]],
        ),
    ];
    for (cypher, expected) in cases {
        // [`assert_rows`]'s shape, planned with resolved tokens: the
        // run the id-consuming paths are tested under.
        let r = exec_cypher_resolved(&g, cypher);
        assert_eq!(r.rows, expected, "{cypher}");
    }
}
