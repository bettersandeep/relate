//! A `COUNT { … RETURN … }` body and an `EXISTS { … }` body the pattern
//! probe declines are answered without holding the rows they are only
//! counted by (ADR-0555), and without hiding an error one of those rows
//! raises (ADR-0809 §4).

use crate::common;

use common::fixtures::{connection, reopened_under};
use common::rows::{assert_division_by_zero, err_text, run};
use common::values::params;
use relate::Value;

/// On `K_16` node 0 starts 794,040 trails of one to five hops. Every body
/// here answers under a pool that refuses the same rows collected.
#[test]
fn a_folded_body_never_holds_its_rows() {
    let (_dir, mut conn) = reopened_under(
        2 << 20,
        &[
            "UNWIND range(0, 15) AS i CREATE (:K {id: i})",
            "MATCH (u:K), (v:K) WHERE u.id <> v.id CREATE (u)-[:R]->(v)",
        ],
    );
    for (expr, expected) in [
        (
            "count { MATCH (a)-[:R]->{1,5}(c) RETURN c }",
            Value::Int(794_040),
        ),
        (
            "count { MATCH (a)-[:R*1..5]->(c) RETURN 1 AS x }",
            Value::Int(794_040),
        ),
        (
            "count { MATCH (a)-[:R]->{1,5}(c) RETURN * }",
            Value::Int(794_040),
        ),
        (
            "count { MATCH (a)-[:R]->{1,5}(c) WHERE c.id >= $zero RETURN c.id AS i }",
            Value::Int(794_040),
        ),
        (
            "count { MATCH (a)-[:R]->{1,5}(c) RETURN 1/(c.id + 1) AS x }",
            Value::Int(794_040),
        ),
        (
            "count { MATCH (a)-[:R]->{1,5}(c) WITH c RETURN c }",
            Value::Int(794_040),
        ),
        (
            "count { UNWIND range(1, 800000) AS x RETURN x }",
            Value::Int(800_000),
        ),
        (
            "EXISTS { MATCH (a)-[:R]->(b) MATCH (b)-[:R]->{1,4}(c) }",
            Value::Bool(true),
        ),
        (
            "EXISTS { MATCH (a)-[:R]->(b) MATCH (b)-[:R]->{1,4}(c) RETURN DISTINCT c }",
            Value::Bool(true),
        ),
        (
            "EXISTS { MATCH (a)-[:R]->{1,5}(c) RETURN 1/(c.id + 1) AS x }",
            Value::Bool(true),
        ),
        (
            "EXISTS { MATCH (a)-[:R]->{1,5}(c) WITH c RETURN c }",
            Value::Bool(true),
        ),
        (
            "EXISTS { UNWIND range(1, 800000) AS x RETURN x }",
            Value::Bool(true),
        ),
    ] {
        let query = format!("MATCH (a:K {{id: 0}}) RETURN {expr} AS n");
        let res = conn
            .query_with_params(&query, params(&[("zero", Value::Int(0))]))
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows, vec![vec![expected]], "{query}");
    }
    let held =
        err_text(conn.query(
            "MATCH (a:K {id: 0}) RETURN size(COLLECT { MATCH (a)-[:R]->{1,5}(c) RETURN c })",
        ));
    assert!(
        held.contains("concurrent-logical-workspace-limit"),
        "the pool must be too small for the held rows, got: {held}"
    );
}

/// Both folds agree with the rows `COLLECT` holds for the same body, on
/// bodies that match for every, some and none of the outer rows.
#[test]
fn a_folded_body_agrees_with_its_collected_rows() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(0, 5) AS i CREATE (:N {id: i, p: i % 2})",
    );
    run(
        &mut conn,
        "MATCH (u:N), (v:N) WHERE v.id > u.id CREATE (u)-[:E {w: v.id}]->(v)",
    );
    for (body, column) in [
        ("MATCH (a)-[:E]->(c)", "c"),
        ("MATCH (a)-[:E]->(c)", "c.missing AS x"),
        ("MATCH (a)-[:E]->(c)", "DISTINCT c.p AS x"),
        ("MATCH (a)-[:E]->(c)", "a.id + c.id AS x"),
        ("MATCH (a)-[:E]->(c)", "EXISTS { (c)-[:E]->() } AS x"),
        (
            "MATCH (a)-[:E]->(c)",
            "count { MATCH (c)-[:E]->(d) RETURN d } AS x",
        ),
        ("MATCH (a)-[:E]->(c)", "count(c) AS x"),
        ("MATCH (a)-[:E]->(c)", "c.p AS x ORDER BY x"),
        ("MATCH (a)-[:E]->(c)", "c.id AS x SKIP 2"),
        ("MATCH (a)-[:E]->(c)", "c.id AS x LIMIT 2"),
        ("MATCH (a)-[:E]->(b) MATCH (b)-[:E]->(c)", "c"),
        (
            "MATCH (a)-[:E]->(b) MATCH (b)-[:E]->(c) WHERE a.p = c.p",
            "c",
        ),
        ("MATCH (a)-[:E]->(b) OPTIONAL MATCH (b)-[:E]->(c)", "c"),
        ("OPTIONAL MATCH (a)-[:MISSING]->(c)", "c.id AS x"),
        ("MATCH (a)-[:MISSING]->(c)", "1/0 AS x"),
        ("MATCH (a)-[:E]->(b) MATCH (b)-[:MISSING]->(c)", "c"),
        ("MATCH (a)-[:E]->(c) WITH c WHERE c.p = 1", "c.id AS x"),
        ("MATCH (a)-[:E]->(c) WITH DISTINCT c.p AS p", "p"),
        ("MATCH (a)-[:E]->(c) WITH count(c) AS k", "k"),
        (
            "MATCH (a)-[:E]->(c) WITH c ORDER BY c.id LIMIT 1",
            "c.id AS x",
        ),
        ("UNWIND range(1, a.id) AS x", "x"),
        ("UNWIND range(1, a.id) AS x", "10 / x AS y"),
        ("UNWIND [] AS x", "x"),
    ] {
        let body = format!("{body} RETURN {column}");
        let query = format!(
            "MATCH (a:N) RETURN a.id AS id, count {{ {body} }} AS counted, \
             EXISTS {{ {body} }} AS found, size(COLLECT {{ {body} }}) AS held ORDER BY id"
        );
        let res = conn
            .query(&query)
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert_eq!(res.rows.len(), 6, "{query}");
        for row in &res.rows {
            let [_, counted, found, Value::Int(held)] = row.as_slice() else {
                panic!("{query}: {row:?}");
            };
            assert_eq!(counted, &Value::Int(*held), "{query}");
            assert_eq!(found, &Value::Bool(*held > 0), "{query}");
        }
    }
}

/// A row past the first still raises, whichever order the rows were
/// created in: the fold evaluates every expression that can raise, and an
/// `EXISTS` stops early only when none can.
#[test]
fn a_folded_body_raises_in_either_insertion_order() {
    for order in [[1, 0], [0, 1]] {
        let mut conn = connection();
        for k in order {
            run(&mut conn, &format!("CREATE (:X)-[:T]->(:N {{k: {k}}})"));
        }
        for body in [
            "MATCH (n:N) RETURN 1/n.k AS x",
            "MATCH (n:N) RETURN n, 1/n.k AS x",
            "MATCH (n:N) WITH n RETURN 1/n.k AS x",
            "MATCH (x:X) MATCH (x)-[:T]->(n:N) RETURN 1/n.k AS y",
            "MATCH (x:X) MATCH (x)-[:T]->(n:N) WHERE 1/n.k = 1 RETURN n",
            "MATCH (n:N) WITH n, 1/n.k AS x RETURN n",
        ] {
            assert_division_by_zero(&mut conn, &format!("RETURN count {{ {body} }} AS n"));
            assert_division_by_zero(&mut conn, &format!("RETURN EXISTS {{ {body} }} AS n"));
        }
    }
}
