//! Comprehensive differential parity, overlay, MVCC tombstone, cancellation,
//! tight-pool fallback, and `PROFILE` parity tests for general `O(|E|)`
//! parallel acyclic-chain count DP (`exec::chain_dp`).

use std::collections::BTreeMap;

use relate_core::tokens::{
    with_installed_ledger, workspace_meter, TokenLedger, CHARGE_QUANTUM_BYTES,
};
use relate_core::{with_query_threads, CancelToken, Error, Value};
use relate_front::parse_and_lower;
use relate_ir::{Clause, MatchMode};
use relate_planner::plan;

use crate::exec::chain_dp::{chain_dp_engagements, try_chain_dp_count, with_chain_dp_disabled};
use crate::exec::kernels::count_entry::CountEntry;
use crate::exec::match_folds::FoldCtx;
use crate::exec::parallel_budget::with_min_parallel_work_units;
use crate::exec::test_support::{
    commit_scratch, exec_autocommit, exec_cypher, exec_write, profiled, profiled_params,
    try_exec_cypher_params, walk_only, write_scratch, Builder, TestPool,
};
use crate::exec::{execute, ExecRequest};
use crate::graph::Graph;
use crate::metrics::ClauseMetricsRecord;
use crate::overlay::ExecGraph;
use crate::row::Row;

/// Build an LSQB `q01`-shape 7-hop skewed-tip fixture:
/// `(Country)<-[:IS_PART_OF]-(City)<-[:IS_LOCATED_IN]-(Person)<-[:HAS_MEMBER]-(Forum)
///  -[:CONTAINER_OF]->(Post)<-[:REPLY_OF]-(Comment)-[:HAS_TAG]->(Tag)-[:HAS_TYPE]->(TagClass)`
///
/// Includes a skewed hub tip (few Countries/Cities -> many Persons/Forums/Posts/Comments)
/// plus property attributes (`score`, `tier`) on every layer for `NodeBytecode` filtering.
fn lsqb_skewed_fixture() -> Graph {
    let b = Builder::new();

    let countries: Vec<_> = (0..4_i64)
        .map(|i| {
            b.prop_node(
                &format!("co{i}"),
                &["Country"],
                &[("num", Value::Int(i)), ("tier", Value::Int(i % 2))],
            )
        })
        .collect();
    let cities: Vec<_> = (0..16_i64)
        .map(|i| {
            b.prop_node(
                &format!("ci{i}"),
                &["City"],
                &[("num", Value::Int(i)), ("score", Value::Int(i % 5))],
            )
        })
        .collect();
    let persons: Vec<_> = (0..64_i64)
        .map(|i| {
            b.prop_node(
                &format!("pe{i}"),
                &["Person"],
                &[("num", Value::Int(i)), ("score", Value::Int(i % 7))],
            )
        })
        .collect();
    let forums: Vec<_> = (0..120_i64)
        .map(|i| {
            b.prop_node(
                &format!("fo{i}"),
                &["Forum"],
                &[("num", Value::Int(i)), ("score", Value::Int(i % 4))],
            )
        })
        .collect();
    let posts: Vec<_> = (0..240_i64)
        .map(|i| {
            b.prop_node(
                &format!("po{i}"),
                &["Post"],
                &[("num", Value::Int(i)), ("score", Value::Int(i % 6))],
            )
        })
        .collect();
    let comments: Vec<_> = (0..360_i64)
        .map(|i| {
            b.prop_node(
                &format!("cm{i}"),
                &["Comment"],
                &[("num", Value::Int(i)), ("score", Value::Int(i % 5))],
            )
        })
        .collect();
    let tags: Vec<_> = (0..32_i64)
        .map(|i| {
            b.prop_node(
                &format!("tg{i}"),
                &["Tag"],
                &[("num", Value::Int(i)), ("score", Value::Int(i % 3))],
            )
        })
        .collect();
    let tag_classes: Vec<_> = (0..8_i64)
        .map(|i| {
            b.prop_node(
                &format!("tc{i}"),
                &["TagClass"],
                &[("num", Value::Int(i)), ("tier", Value::Int(i % 2))],
            )
        })
        .collect();

    // Skewed Country <- City: country 0 owns 10 cities, others share remaining 6
    for (i, &ci) in cities.iter().enumerate() {
        let co = if i < 10 {
            countries[0]
        } else {
            countries[1 + (i % (countries.len() - 1))]
        };
        b.rel(ci, co, "IS_PART_OF", &[]);
    }
    // City <- Person
    for (i, &pe) in persons.iter().enumerate() {
        let ci = if i < 32 {
            cities[i % 4]
        } else {
            cities[i % cities.len()]
        };
        b.rel(pe, ci, "IS_LOCATED_IN", &[]);
    }
    // Person <- Forum (many-to-many)
    for (i, &fo) in forums.iter().enumerate() {
        b.rel(fo, persons[i % persons.len()], "HAS_MEMBER", &[]);
        b.rel(fo, persons[(i * 3 + 1) % persons.len()], "HAS_MEMBER", &[]);
    }
    // Forum -> Post
    for (i, &po) in posts.iter().enumerate() {
        b.rel(forums[i % forums.len()], po, "CONTAINER_OF", &[]);
        if i % 4 == 0 {
            b.rel(forums[(i + 5) % forums.len()], po, "CONTAINER_OF", &[]);
        }
    }
    // Post <- Comment
    for (i, &cm) in comments.iter().enumerate() {
        b.rel(cm, posts[i % posts.len()], "REPLY_OF", &[]);
    }
    // Comment -> Tag
    for (i, &cm) in comments.iter().enumerate() {
        b.rel(cm, tags[i % tags.len()], "HAS_TAG", &[]);
        if i % 2 == 0 {
            b.rel(cm, tags[(i * 5 + 3) % tags.len()], "HAS_TAG", &[]);
        }
    }
    // Tag -> TagClass
    for (i, &tg) in tags.iter().enumerate() {
        b.rel(tg, tag_classes[i % tag_classes.len()], "HAS_TYPE", &[]);
    }

    b.done()
}

/// Assert exact parity across:
/// - `chain_dp` serial (`threads = 1`)
/// - `chain_dp` parallel (`threads = 4`, lowered threshold)
/// - `chain_dp` disabled (`morsel_both_end_count` / `morsel_count` / walker)
fn assert_dp_parity(graph: &Graph, cypher: &str, expect_dp_engaged: bool) {
    let baseline = with_chain_dp_disabled(|| with_query_threads(1, || exec_cypher(graph, cypher)));

    let before_serial = chain_dp_engagements();
    let dp_serial = with_query_threads(1, || exec_cypher(graph, cypher));
    let engaged_serial = chain_dp_engagements() > before_serial;

    let before_par = chain_dp_engagements();
    let dp_parallel =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(graph, cypher)));
    let engaged_par = chain_dp_engagements() > before_par;

    assert_eq!(
        dp_serial.rows, baseline.rows,
        "DP serial vs baseline mismatch for: {cypher}"
    );
    assert_eq!(
        dp_parallel.rows, baseline.rows,
        "DP parallel vs baseline mismatch for: {cypher}"
    );
    assert_eq!(
        engaged_serial, expect_dp_engaged,
        "unexpected serial DP engagement for: {cypher}"
    );
    assert_eq!(
        engaged_par, expect_dp_engaged,
        "unexpected parallel DP engagement for: {cypher}"
    );
}

#[test]
fn five_and_seven_hop_lsqb_skewed_chains_parity_and_engagement() {
    let graph = lsqb_skewed_fixture();

    // 5-hop LSQB q01 prefix
    let q5 = "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post)<-[:REPLY_OF]-(:Comment) RETURN count(*) AS c";
    assert_dp_parity(&graph, q5, true);

    // 7-hop full LSQB q01 shape
    let q7 = "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post)<-[:REPLY_OF]-(:Comment)-[:HAS_TAG]->(:Tag)-[:HAS_TYPE]->(:TagClass) RETURN count(*) AS c";
    assert_dp_parity(&graph, q7, true);

    // Confirm non-trivial count > 0
    let res = exec_cypher(&graph, q7);
    let Value::Int(count) = res.rows[0][0] else {
        panic!("expected integer count");
    };
    assert!(count > 0, "expected positive 7-hop count, got {count}");
}

#[test]
fn node_bytecode_filters_on_start_interior_and_end_parity() {
    let graph = lsqb_skewed_fixture();

    // Filter on start only (head cannot fold; terminal can fold)
    assert_dp_parity(
        &graph,
        "MATCH (co:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post) WHERE co.tier = 0 RETURN count(*) AS c",
        true,
    );

    // Filter on end only (head can fold; terminal cannot fold)
    assert_dp_parity(
        &graph,
        "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(po:Post) WHERE po.score >= 3 RETURN count(*) AS c",
        true,
    );

    // Filters on start, multiple interior nodes, and end (neither head nor terminal folds)
    assert_dp_parity(
        &graph,
        "MATCH (co:Country)<-[:IS_PART_OF]-(ci:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(fo:Forum)-[:CONTAINER_OF]->(po:Post)<-[:REPLY_OF]-(cm:Comment) WHERE co.tier = 0 AND ci.score < 3 AND pe.score >= 2 AND fo.score <> 1 AND po.score <= 4 AND cm.score > 1 RETURN count(*) AS c",
        true,
    );

    // Interior-only filter (both head and terminal fold!)
    assert_dp_parity(
        &graph,
        "MATCH (:Country)<-[:IS_PART_OF]-(ci:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post) WHERE ci.score >= 1 AND pe.score < 4 RETURN count(*) AS c",
        true,
    );

    // OR / NOT predicates + count(<boundary_var>)
    assert_dp_parity(
        &graph,
        "MATCH (co:Country)<-[:IS_PART_OF]-(ci:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(po:Post) WHERE (ci.score = 0 OR ci.score = 4) AND NOT pe.score = 3 RETURN count(po) AS c",
        true,
    );

    // Parameterized ($param) predicates with OR/NOT + count(<start_var>)
    let q_param = "MATCH (co:Country)<-[:IS_PART_OF]-(ci:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(po:Post) WHERE co.tier = $tier AND (ci.score >= $min_score OR ci.score = 0) AND NOT pe.score = $skip_score RETURN count(co) AS c";
    let params = BTreeMap::from([
        ("tier".to_string(), Value::Int(0)),
        ("min_score".to_string(), Value::Int(2)),
        ("skip_score".to_string(), Value::Int(1)),
    ]);
    let base_p = with_chain_dp_disabled(|| {
        with_query_threads(1, || {
            try_exec_cypher_params(&graph, q_param, &params).unwrap()
        })
    });
    let before = chain_dp_engagements();
    let dp1_p = with_query_threads(1, || {
        try_exec_cypher_params(&graph, q_param, &params).unwrap()
    });
    let dp4_p = with_min_parallel_work_units(1, || {
        with_query_threads(4, || {
            try_exec_cypher_params(&graph, q_param, &params).unwrap()
        })
    });
    assert_eq!(chain_dp_engagements(), before + 2);
    assert_eq!(dp1_p.rows, base_p.rows);
    assert_eq!(dp4_p.rows, base_p.rows);
}

#[test]
fn direction_both_hops_deduped_and_parity() {
    let b = Builder::new();
    let a: Vec<_> = (0..12_i64)
        .map(|i| b.prop_node(&format!("a{i}"), &["A"], &[("id", Value::Int(i))]))
        .collect();
    let m: Vec<_> = (0..16_i64)
        .map(|i| b.prop_node(&format!("m{i}"), &["M"], &[("id", Value::Int(i))]))
        .collect();
    let n: Vec<_> = (0..16_i64)
        .map(|i| b.prop_node(&format!("n{i}"), &["N"], &[("id", Value::Int(i))]))
        .collect();
    let z: Vec<_> = (0..12_i64)
        .map(|i| b.prop_node(&format!("z{i}"), &["Z"], &[("id", Value::Int(i))]))
        .collect();

    for i in 0..12 {
        b.rel(a[i], m[i], "R1", &[]);
        b.rel(m[i], a[(i + 1) % 12], "R1", &[]);
    }
    for i in 0..16 {
        b.rel(m[i], n[i], "R2", &[]);
        b.rel(n[i], m[(i + 3) % 16], "R2", &[]);
        // Self-loop on M via R2 to verify Direction::Both single-visit dedup
        if i % 4 == 0 {
            b.rel(m[i], m[i], "R2", &[]);
        }
    }
    for i in 0..12 {
        b.rel(n[i], z[i], "R3", &[]);
        b.rel(z[i], n[(i + 2) % 12], "R3", &[]);
    }
    let graph = b.done();

    let q = "MATCH (:A)-[:R1]-(:M)-[:R2]-(:N)-[:R3]-(:Z) RETURN count(*) AS c";
    assert_dp_parity(&graph, q, true);

    // Also verify against the reference walker directly
    let actual =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, q)));
    let expected = exec_cypher(&walk_only(graph), q);
    assert_eq!(actual.rows, expected.rows);
}

#[test]
fn empty_intermediate_frontier_returns_zero() {
    let graph = lsqb_skewed_fixture();
    // Impossible filter on an interior node produces empty frontier mid-DP
    let q = "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post) WHERE pe.score = 9999 RETURN count(*) AS c";
    assert_dp_parity(&graph, q, true);
    let res = exec_cypher(&graph, q);
    assert_eq!(res.rows, vec![vec![Value::Int(0)]]);
}

#[test]
fn overlapping_and_untyped_hops_decline_under_different_relationships_and_engage_under_repeatable()
{
    let b = Builder::new();
    let nodes: Vec<_> = (0..24_i64)
        .map(|i| b.prop_node(&format!("p{i}"), &["Person"], &[("id", Value::Int(i))]))
        .collect();
    for i in 0..nodes.len() {
        b.rel(nodes[i], nodes[(i + 1) % nodes.len()], "KNOWS", &[]);
        b.rel(nodes[i], nodes[(i + 3) % nodes.len()], "KNOWS", &[]);
        if i % 5 == 0 {
            // Self-loop ensures REPEATABLE ELEMENTS != DIFFERENT RELATIONSHIPS
            b.rel(nodes[i], nodes[i], "KNOWS", &[]);
        }
    }
    let graph = b.done();

    // 1. Overlapping rel types under DIFFERENT RELATIONSHIPS -> MUST decline DP
    let q_overlap_diff =
        "MATCH (:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(:Person) RETURN count(*) AS c";
    assert_dp_parity(&graph, q_overlap_diff, false);

    // 2. Untyped hops under DIFFERENT RELATIONSHIPS -> MUST decline DP
    let q_untyped_diff = "MATCH (:Person)-->(:Person)-->(:Person)-->(:Person) RETURN count(*) AS c";
    assert_dp_parity(&graph, q_untyped_diff, false);

    // 3. Overlapping rel types under REPEATABLE ELEMENTS -> MUST engage DP & match walker
    let q_overlap_rep = "MATCH REPEATABLE ELEMENTS (:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(:Person) RETURN count(*) AS c";
    assert_dp_parity(&graph, q_overlap_rep, true);
    let dp_rep = with_min_parallel_work_units(1, || {
        with_query_threads(4, || exec_cypher(&graph, q_overlap_rep))
    });

    // 4. Untyped hops under REPEATABLE ELEMENTS -> MUST engage DP & match walker
    let q_untyped_rep =
        "MATCH REPEATABLE ELEMENTS (:Person)-->(:Person)-->(:Person)-->(:Person) RETURN count(*) AS c";
    assert_dp_parity(&graph, q_untyped_rep, true);
    let dp_untyped = with_min_parallel_work_units(1, || {
        with_query_threads(4, || exec_cypher(&graph, q_untyped_rep))
    });

    let walker_graph = walk_only(graph);
    assert_eq!(dp_rep.rows, exec_cypher(&walker_graph, q_overlap_rep).rows);
    assert_eq!(
        dp_untyped.rows,
        exec_cypher(&walker_graph, q_untyped_rep).rows
    );
}

#[test]
fn uncommitted_write_scratch_overlay_insert_and_delete() {
    let graph = lsqb_skewed_fixture();
    let q = "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post) RETURN count(*) AS c";

    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    let before_overlay = exec_cypher(&graph, q).rows;

    // Apply uncommitted inserts and deletes in a WriteScratch overlay
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (co:Country {num: 0}), (fo:Forum {num: 0})
         CREATE (ci:City {num: 999, score: 1})-[:IS_PART_OF]->(co)
         CREATE (pe:Person {num: 999, score: 2})-[:IS_LOCATED_IN]->(ci)
         CREATE (fo)-[:HAS_MEMBER]->(pe)",
    )
    .unwrap();
    exec_write(
        &graph,
        &scratch,
        "MATCH (po:Post) WHERE po.num < 5 DETACH DELETE po",
    )
    .unwrap();

    let view = ExecGraph::write(&graph, &scratch);
    let baseline =
        with_chain_dp_disabled(|| with_query_threads(1, || execute(&view, &req))).unwrap();
    assert_ne!(baseline.rows, before_overlay);

    let before = chain_dp_engagements();
    let dp_serial = with_query_threads(1, || execute(&view, &req)).unwrap();
    let dp_par =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req))).unwrap();
    assert!(chain_dp_engagements() > before);
    assert_eq!(dp_serial.rows, baseline.rows);
    assert_eq!(dp_par.rows, baseline.rows);

    // Commit and verify post-commit parity as well
    commit_scratch(&graph, scratch);
    assert_dp_parity(&graph, q, true);
}

#[test]
fn committed_delete_and_detach_delete_mvcc_tombstones() {
    let graph = lsqb_skewed_fixture();
    let q = "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post)<-[:REPLY_OF]-(:Comment) RETURN count(*) AS c";
    let before_count = exec_cypher(&graph, q).rows;

    // Delete a subset of relationships and detach-delete a subset of nodes
    exec_autocommit(
        &graph,
        "MATCH (:Forum)-[r:CONTAINER_OF]->(po:Post) WHERE po.num < 20 DELETE r",
    )
    .unwrap();
    exec_autocommit(&graph, "MATCH (ci:City) WHERE ci.num < 3 DETACH DELETE ci").unwrap();

    assert_dp_parity(&graph, q, true);
    let after_count = exec_cypher(&graph, q).rows;
    assert_ne!(before_count, after_count);
}

#[test]
fn cancel_token_aborts_chain_dp_cleanly() {
    let graph = lsqb_skewed_fixture();
    let q = "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post)<-[:REPLY_OF]-(:Comment) RETURN count(*) AS c";
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    let token = CancelToken::new();
    token.cancel();
    let view = ExecGraph::read(&graph).with_cancel(Some(&token));
    let res = with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)));
    assert!(matches!(res, Err(Error::Cancelled)), "expected Cancelled");
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn u64_weight_overflow_declines_cleanly_without_leaking() {
    // 16-hop REPEATABLE ELEMENTS chain on 17 nodes with 16 parallel edges per
    // hop (256 edges total): total paths = 16^16 = 2^64 > u64::MAX, triggering
    // u64 weight overflow cleanly in both serial and parallel modes.
    let b = Builder::new();
    let nodes: Vec<_> = (0..17_usize)
        .map(|i| b.node(&format!("n{i}"), &[&format!("L{i}")]))
        .collect();
    for i in 0..16 {
        for _ in 0..16 {
            b.rel(nodes[i], nodes[i + 1], "E", &[]);
        }
    }
    let graph = b.done();

    let mut pattern = String::from("MATCH REPEATABLE ELEMENTS (:L0)");
    for i in 1..=16 {
        pattern.push_str(&format!("-[:E]->(:L{i})"));
    }
    pattern.push_str(" RETURN count(*) AS c");

    let ir = parse_and_lower(&pattern).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let clauses = logical.parts[0].clauses.as_slice();
    let Some((
        Clause::Match {
            patterns,
            where_clause,
            ..
        },
        tail,
    )) = clauses.split_first()
    else {
        panic!("expected MATCH clause");
    };

    let cap = 256 * CHARGE_QUANTUM_BYTES;
    let pool = TestPool::new(cap);
    let mut ledger = TokenLedger::new(cap, 0, pool.clone());
    let params = BTreeMap::new();
    let entering = [Row::new()];
    let before = chain_dp_engagements();

    {
        with_installed_ledger(&mut ledger, || {
            let view = ExecGraph::read(&graph);
            let fold_ctx = FoldCtx {
                graph: &view,
                rows: &entering,
                clauses,
                params: &params,
                patterns,
                where_clause: where_clause.as_ref(),
                match_mode: MatchMode::RepeatableElements,
                tail,
                value_scope: crate::eval::ValueScope::none(),
            };
            let entry = CountEntry::open_any_mode(&fold_ctx).expect("count entry");
            let contract = entry.chain().expect("chain contract");
            let exec = entry.exec_ctx();

            let serial = with_query_threads(1, || {
                try_chain_dp_count(exec, &entry, &contract, MatchMode::RepeatableElements).unwrap()
            });
            assert_eq!(
                serial, None,
                "serial DP must decline cleanly on u64 overflow"
            );
            assert_eq!(workspace_meter().unwrap().0, 0);

            let parallel = with_min_parallel_work_units(1, || {
                with_query_threads(4, || {
                    try_chain_dp_count(exec, &entry, &contract, MatchMode::RepeatableElements)
                        .unwrap()
                })
            });
            assert_eq!(
                parallel, None,
                "parallel DP must decline cleanly on u64 overflow"
            );
            assert_eq!(workspace_meter().unwrap().0, 0);
        });
    }

    assert_eq!(chain_dp_engagements(), before);
    drop(ledger);
    assert_eq!(pool.reserved(), 0, "zero leaked bytes in pool");
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn tight_token_ledger_declines_dp_and_falls_back_to_streaming_with_zero_leaks() {
    // Build a graph whose node_id_bound is large enough that 2 * span * 8 bytes
    // exceeds the pool cap, while streaming morsel_both_end_count (which only
    // needs ~128 KiB for 3-hop middle stage buffers) still fits comfortably!
    let b = Builder::new();
    let a: Vec<_> = (0..10_i64)
        .map(|i| b.prop_node(&format!("a{i}"), &["A"], &[("id", Value::Int(i))]))
        .collect();
    let m1: Vec<_> = (0..20_i64)
        .map(|i| b.prop_node(&format!("m1_{i}"), &["M1"], &[("id", Value::Int(i))]))
        .collect();
    let m2: Vec<_> = (0..20_i64)
        .map(|i| b.prop_node(&format!("m2_{i}"), &["M2"], &[("id", Value::Int(i))]))
        .collect();
    let z: Vec<_> = (0..10_i64)
        .map(|i| b.prop_node(&format!("z{i}"), &["Z"], &[("id", Value::Int(i))]))
        .collect();
    // Pad node_id_bound to > 40,000 nodes so 2 * span * 8 > 640 KiB
    for i in 0..40_000_i64 {
        b.node(&format!("pad{i}"), &["Pad"]);
    }
    for i in 0..20 {
        b.rel(a[i % 10], m1[i], "R1", &[]);
        b.rel(m1[i], m2[i], "R2", &[]);
        b.rel(m2[i], z[i % 10], "R3", &[]);
    }
    let graph = b.done();

    let q = "MATCH (:A)-[:R1]->(:M1)-[:R2]->(:M2)-[:R3]->(:Z) RETURN count(*) AS c";
    let expected = with_chain_dp_disabled(|| with_query_threads(1, || exec_cypher(&graph, q)));

    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    // 256 KiB cap: too tight for 640+ KiB DP weight arrays, plenty for 1-hop
    // middle morsel_both_end_count (~48 KiB).
    let cap = 64 * CHARGE_QUANTUM_BYTES;
    let pool = TestPool::new(cap);
    let mut ledger = TokenLedger::new(cap, 0, pool.clone());
    let before = chain_dp_engagements();
    {
        with_installed_ledger(&mut ledger, || {
            let view = ExecGraph::read(&graph);
            let res =
                with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)))
                    .unwrap();
            assert_eq!(res.rows, expected.rows);
            assert_eq!(workspace_meter().unwrap().0, 0);
        });
    }
    assert_eq!(
        chain_dp_engagements(),
        before,
        "DP must decline under tight pool and fall back to streaming"
    );
    drop(ledger);
    assert_eq!(pool.reserved(), 0, "zero leaked bytes in pool");
}

#[test]
fn profile_parity_serial_vs_parallel() {
    let graph = lsqb_skewed_fixture();
    let queries = [
        "MATCH (:Country)<-[:IS_PART_OF]-(:City)<-[:IS_LOCATED_IN]-(:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(:Post)<-[:REPLY_OF]-(:Comment) RETURN count(*) AS c",
        "MATCH (co:Country)<-[:IS_PART_OF]-(ci:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(fo:Forum)-[:CONTAINER_OF]->(po:Post) WHERE co.tier = 0 AND (ci.score < 3 OR NOT pe.score = 2) RETURN count(po) AS c",
    ];
    let ops = |recs: &[ClauseMetricsRecord]| -> Vec<_> {
        recs.iter()
            .map(|r| {
                (
                    r.stage,
                    r.part,
                    r.clause,
                    r.kernel,
                    r.rows,
                    r.reads.node_reads,
                    r.reads.hops,
                    r.reads.neighbor_walks,
                )
            })
            .collect()
    };
    for q in queries {
        let rec1 = with_query_threads(1, || profiled(&graph, q));
        let rec4 =
            with_min_parallel_work_units(1, || with_query_threads(4, || profiled(&graph, q)));
        assert_eq!(
            ops(&rec1),
            ops(&rec4),
            "PROFILE metrics mismatch between threads=1 and threads=4 for: {q}"
        );
    }

    // Parameterized PROFILE parity
    let q_param = "MATCH (co:Country)<-[:IS_PART_OF]-(ci:City)<-[:IS_LOCATED_IN]-(pe:Person)<-[:HAS_MEMBER]-(:Forum)-[:CONTAINER_OF]->(po:Post) WHERE co.tier = $tier AND ci.score >= $min_score RETURN count(co) AS c";
    let params = BTreeMap::from([
        ("tier".to_string(), Value::Int(0)),
        ("min_score".to_string(), Value::Int(1)),
    ]);
    let rec1 = with_query_threads(1, || profiled_params(&graph, q_param, &params));
    let rec4 = with_min_parallel_work_units(1, || {
        with_query_threads(4, || profiled_params(&graph, q_param, &params))
    });
    assert_eq!(
        ops(&rec1),
        ops(&rec4),
        "parameterized PROFILE metrics mismatch between threads=1 and threads=4"
    );
}

#[test]
fn verbatim_lsqb_q01_untyped_hop_engages_chain_dp_and_matches_walker() {
    let b = Builder::new();
    let countries: Vec<_> = (0..3_i64)
        .map(|i| b.node(&format!("co{i}"), &["Country"]))
        .collect();
    let cities: Vec<_> = (0..6_i64)
        .map(|i| b.node(&format!("ci{i}"), &["City"]))
        .collect();
    let persons: Vec<_> = (0..12_i64)
        .map(|i| b.node(&format!("pe{i}"), &["Person"]))
        .collect();
    let forums: Vec<_> = (0..16_i64)
        .map(|i| b.node(&format!("fo{i}"), &["Forum"]))
        .collect();
    let posts: Vec<_> = (0..24_i64)
        .map(|i| b.node(&format!("po{i}"), &["Post"]))
        .collect();
    let comments: Vec<_> = (0..36_i64)
        .map(|i| b.node(&format!("cm{i}"), &["Comment"]))
        .collect();
    let tags: Vec<_> = (0..8_i64)
        .map(|i| b.node(&format!("tg{i}"), &["Tag"]))
        .collect();
    let tag_classes: Vec<_> = (0..4_i64)
        .map(|i| b.node(&format!("tc{i}"), &["TagClass"]))
        .collect();

    for (i, &ci) in cities.iter().enumerate() {
        b.rel(
            ci,
            countries[i % countries.len()],
            "City_isPartOf_Country",
            &[],
        );
    }
    for (i, &pe) in persons.iter().enumerate() {
        b.rel(pe, cities[i % cities.len()], "Person_isLocatedIn_City", &[]);
    }
    for (i, &fo) in forums.iter().enumerate() {
        b.rel(
            fo,
            persons[i % persons.len()],
            "Forum_hasMember_Person",
            &[],
        );
        b.rel(
            fo,
            persons[(i * 3 + 1) % persons.len()],
            "Forum_hasMember_Person",
            &[],
        );
    }
    for (i, &po) in posts.iter().enumerate() {
        b.rel(forums[i % forums.len()], po, "Forum_containerOf_Post", &[]);
    }
    for (i, &cm) in comments.iter().enumerate() {
        b.rel(cm, posts[i % posts.len()], "Comment_replyOf_Post", &[]);
        b.rel(cm, tags[i % tags.len()], "Comment_hasTag_Tag", &[]);
        if i % 2 == 0 {
            b.rel(cm, tags[(i + 3) % tags.len()], "Comment_hasTag_Tag", &[]);
        }
    }
    for (i, &tg) in tags.iter().enumerate() {
        b.rel(
            tg,
            tag_classes[i % tag_classes.len()],
            "Tag_hasType_TagClass",
            &[],
        );
    }
    let graph = b.done();

    // Exact verbatim official LSQB q01 query (note untyped `<-[Comment_replyOf_Post]-`)
    let q01 = "MATCH (:Country)<-[:City_isPartOf_Country]-(:City)<-[:Person_isLocatedIn_City]-(:Person)<-[:Forum_hasMember_Person]-(:Forum)-[:Forum_containerOf_Post]->(:Post)<-[Comment_replyOf_Post]-(:Comment)-[:Comment_hasTag_Tag]->(:Tag)-[:Tag_hasType_TagClass]->(:TagClass) RETURN count(*) AS count";
    assert_dp_parity(&graph, q01, true);

    let actual = exec_cypher(&graph, q01);
    let Value::Int(count) = actual.rows[0][0] else {
        panic!("expected integer count");
    };
    assert!(count > 0, "expected positive verbatim LSQB q01 count");

    // Fully untyped chain across disjoint single-label layers also engages DP
    let q_all_untyped = "MATCH (:Country)<--(:City)<--(:Person)<--(:Forum)-->(:Post)<--(:Comment)-->(:Tag)-->(:TagClass) RETURN count(*) AS count";
    assert_dp_parity(&graph, q_all_untyped, true);

    let walker_graph = walk_only(graph);
    assert_eq!(actual.rows, exec_cypher(&walker_graph, q01).rows);
    assert_eq!(exec_cypher(&walker_graph, q_all_untyped).rows, actual.rows);
}

#[test]
fn multi_label_node_committed_and_uncommitted_declines_chain_dp_soundly() {
    // 1. Committed multi-label node (:Post:Tag) sharing an edge between untyped
    //    `(:Post)<-[r]-(:Comment)` and `(:Comment)-[:HAS_TAG]->(:Tag)`.
    let b = Builder::new();
    let fo = b.node("fo", &["Forum"]);
    let po = b.node("po", &["Post"]);
    let cm = b.node("cm", &["Comment"]);
    let tg = b.node("tg", &["Tag"]);
    b.rel(fo, po, "CONTAINER_OF", &[]);
    b.rel(cm, po, "REPLY_OF", &[]);
    b.rel(cm, tg, "HAS_TAG", &[]);
    let graph = b.done();

    let q = "MATCH (:Forum)-[:CONTAINER_OF]->(:Post)<-[r]-(:Comment)-[:HAS_TAG]->(:Tag) RETURN count(*) AS c";

    // Clean single-label graph: endpoint-label disjointness proves DP sound.
    assert_dp_parity(&graph, q, true);

    // 1a. Uncommitted WriteScratch overlay inserts a multi-label (:Post:Tag)
    //     node with a shared (:Comment)-[:HAS_TAG]->(:Post:Tag) edge.
    //     Under REPEATABLE ELEMENTS that edge would match both `<-[r]-` and
    //     `-[:HAS_TAG]->`; under DIFFERENT RELATIONSHIPS it must NOT!
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (fo:Forum), (cm:Comment)
         CREATE (pt:Post:Tag)
         CREATE (fo)-[:CONTAINER_OF]->(pt)
         CREATE (cm)-[:HAS_TAG]->(pt)",
    )
    .unwrap();

    let view = ExecGraph::write(&graph, &scratch);
    let expected_overlay =
        with_chain_dp_disabled(|| with_query_threads(1, || execute(&view, &req))).unwrap();
    let before = chain_dp_engagements();
    let actual_serial = with_query_threads(1, || execute(&view, &req)).unwrap();
    let actual_par =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req))).unwrap();
    assert_eq!(
        chain_dp_engagements(),
        before,
        "uncommitted scratch overlay must decline endpoint-label DP"
    );
    assert_eq!(actual_serial.rows, expected_overlay.rows);
    assert_eq!(actual_par.rows, expected_overlay.rows);

    // 1b. Commit the multi-label (:Post:Tag) node: DP must STILL decline and
    //     return the exact DIFFERENT RELATIONSHIPS count matching the walker!
    commit_scratch(&graph, scratch);
    assert_dp_parity(&graph, q, false);
    let committed_actual = exec_cypher(&graph, q).rows;
    let q_rep = "MATCH REPEATABLE ELEMENTS (:Forum)-[:CONTAINER_OF]->(:Post)<-[r]-(:Comment)-[:HAS_TAG]->(:Tag) RETURN count(*) AS c";
    let repeatable_count = exec_cypher(&graph, q_rep).rows;
    let walker_expected = exec_cypher(&walk_only(graph), q).rows;
    assert_eq!(committed_actual, walker_expected);
    // 3 edge-distinct paths: (po,tg), (po,pt), (pt,tg); REPEATABLE ELEMENTS adds
    // the 4th path (pt,pt) reusing (cm)-[:HAS_TAG]->(pt).
    assert_eq!(committed_actual, vec![vec![Value::Int(3)]]);
    assert_eq!(repeatable_count, vec![vec![Value::Int(4)]]);

    // 2. Committed multi-label (:Post:Comment) with a self-loop where two
    //    untyped hops could both bind the self-loop.
    let b2 = Builder::new();
    let a = b2.node("a", &["A"]);
    let pc = b2.node("pc", &["Post", "Comment"]);
    let p_only = b2.node("p", &["Post"]);
    let c_only = b2.node("c", &["Comment"]);
    b2.rel(a, pc, "E", &[]);
    b2.rel(pc, pc, "LOOP", &[]);
    b2.rel(a, p_only, "E", &[]);
    b2.rel(c_only, p_only, "E", &[]);
    b2.rel(c_only, pc, "E", &[]);
    let g2 = b2.done();

    let q2 = "MATCH (:A)-->(:Post)<-[r]-(:Comment)-->(:Post) RETURN count(*) AS c";
    assert_dp_parity(&g2, q2, false);
    let actual2 = exec_cypher(&g2, q2).rows;
    let expected2 = exec_cypher(&walk_only(g2), q2).rows;
    assert_eq!(actual2, expected2);
}

#[test]
fn undirected_both_hop_endpoint_disjointness_soundness() {
    // Disjoint undirected + directed untyped chain:
    //   hop 0 (Both):     (:A, :B) or (:B, :A)
    //   hop 1 (Outgoing): (:B, :C)
    //   hop 2 (Outgoing): (:C, :D)
    // On a single-label graph, every orientation pair is disjoint -> DP engages.
    let b = Builder::new();
    let a = b.node("a", &["A"]);
    let b_node = b.node("b", &["B"]);
    let c = b.node("c", &["C"]);
    let d = b.node("d", &["D"]);
    b.rel(b_node, a, "E", &[]);
    b.rel(a, b_node, "E", &[]);
    b.rel(b_node, c, "E", &[]);
    b.rel(c, d, "E", &[]);
    let graph = b.done();

    let q_disjoint = "MATCH (:A)-[r1]-(:B)-[r2]->(:C)-[r3]->(:D) RETURN count(*) AS c";
    assert_dp_parity(&graph, q_disjoint, true);
    let expected_disjoint = exec_cypher(&graph, q_disjoint).rows;
    assert_eq!(expected_disjoint, vec![vec![Value::Int(2)]]);

    // Overlapping reverse orientation on Both hop:
    //   hop 0 (Both):     (:A, :B) or (:B, :A)
    //   hop 1 (Outgoing): (:B, :A)  <-- collides with hop 0's (:B, :A) orientation!
    // MUST decline DP and match walker!
    let b_rev = Builder::new();
    let a1 = b_rev.node("a1", &["A"]);
    let b1 = b_rev.node("b1", &["B"]);
    let c1 = b_rev.node("c1", &["C"]);
    b_rev.rel(b1, a1, "E", &[]);
    b_rev.rel(a1, c1, "E", &[]);
    let g_rev = b_rev.done();

    let q_overlap = "MATCH (:A)-[r1]-(:B)-[r2]->(:A)-[r3]->(:C) RETURN count(*) AS c";
    assert_dp_parity(&g_rev, q_overlap, false);
    let actual_overlap = exec_cypher(&g_rev, q_overlap).rows;
    let walker_overlap = exec_cypher(&walk_only(g_rev), q_overlap).rows;
    assert_eq!(actual_overlap, walker_overlap);
    assert_eq!(actual_overlap, vec![vec![Value::Int(0)]]);

    // Multi-label node (:A:C) breaks q_disjoint's (:B, :A) vs (:B, :C) proof:
    // MUST decline DP and match walker!
    exec_autocommit(
        &graph,
        "MATCH (b:B), (d:D)
         CREATE (ac:A:C)
         CREATE (b)-[:E]->(ac)
         CREATE (ac)-[:E]->(d)",
    )
    .unwrap();
    assert_dp_parity(&graph, q_disjoint, false);
    let actual_ml = exec_cypher(&graph, q_disjoint).rows;
    let walker_ml = exec_cypher(&walk_only(graph), q_disjoint).rows;
    assert_eq!(actual_ml, walker_ml);
}
