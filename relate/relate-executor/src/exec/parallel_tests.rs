//! Differential parity, PROFILE counter parity, cancellation, and uncommitted
//! write safety tests for Wave 6A parallel morsel-driven execution.

use std::collections::BTreeMap;

use relate_core::tokens::{
    with_installed_ledger, workspace_meter, TokenLedger, CHARGE_QUANTUM_BYTES,
};
use relate_core::{with_query_threads, CancelToken, Error, Value};
use relate_front::parse_and_lower;
use relate_planner::plan;

use crate::exec::parallel_budget::with_min_parallel_work_units;
use crate::exec::test_support::{
    commit_scratch, exec_cypher, exec_write, profiled, write_scratch, Builder, TestPool,
};
use crate::exec::{execute, ExecRequest};
use crate::graph::Graph;
use crate::metrics::ClauseMetricsRecord;
use crate::overlay::ExecGraph;

/// Build a 5,000-hub fixture covering `AllNodes`, `Ids`, `LabelUnion`
/// (`:Post|Comment`), 3-hop chains, cycles (`ExpandInto`), N-arm optional
/// stars, and 64-lane MS-BFS distinct folds.
fn parallel_fixture() -> Graph {
    let b = Builder::new();

    // Small target pools for star leaves and chain endpoints
    let tags: Vec<_> = (0..8)
        .map(|i| b.prop_node(&format!("t{i}"), &["Tag"], &[("id", Value::Int(i))]))
        .collect();
    let persons: Vec<_> = (0..12)
        .map(|i| b.prop_node(&format!("p{i}"), &["Person"], &[("id", Value::Int(i))]))
        .collect();
    let cities: Vec<_> = (0..6)
        .map(|i| b.prop_node(&format!("c{i}"), &["City"], &[("id", Value::Int(i))]))
        .collect();

    // 4,600 :Post / :Comment / :Post:Comment hubs (exceeds 4096 for Ids, AllNodes, LabelUnion)
    let mut hubs = Vec::with_capacity(4600);
    for i in 0..4600_i64 {
        let labels: &[&str] = match i % 5 {
            0 => &["Post", "Comment"], // overlap for LabelUnion dedup verification
            1 | 2 => &["Post"],
            _ => &["Comment"],
        };
        let n = b.prop_node(
            &format!("m{i}"),
            labels,
            &[("id", Value::Int(i)), ("score", Value::Int(i % 10))],
        );
        hubs.push(n);
    }

    // Wire star arms + chain edges
    for (idx, &m) in hubs.iter().enumerate() {
        let t = tags[idx % tags.len()];
        let p = persons[idx % persons.len()];
        b.rel(m, t, "HAS_TAG", &[]);
        b.rel(m, p, "HAS_CREATOR", &[]);
        if idx % 3 == 0 {
            let p2 = persons[(idx + 1) % persons.len()];
            b.rel(p2, m, "LIKES", &[]);
        }
        if idx % 4 == 0 {
            let t2 = tags[(idx + 3) % tags.len()];
            b.rel(m, t2, "HAS_TAG", &[]);
        }
    }
    for (idx, &p) in persons.iter().enumerate() {
        b.rel(p, cities[idx % cities.len()], "LOCATED_IN", &[]);
    }

    // Add triangles on a subset of hubs for cycle ExpandInto coverage
    for i in (0..600).step_by(3) {
        let a = hubs[i];
        let x = hubs[i + 1];
        let y = hubs[i + 2];
        b.rel(a, x, "LINK", &[]);
        b.rel(x, y, "LINK", &[]);
        b.rel(y, a, "LINK", &[]);
    }

    // Add 350 :Actor nodes with :KNOWS edges (>= 6 chunks of 64 lanes for parallel MS-BFS)
    let actors: Vec<_> = (0..350_i64)
        .map(|i| b.prop_node(&format!("a{i}"), &["Actor"], &[("id", Value::Int(i))]))
        .collect();
    for i in 0..actors.len() {
        b.rel(actors[i], actors[(i + 1) % actors.len()], "KNOWS", &[]);
        if i % 3 == 0 {
            b.rel(actors[i], actors[(i + 7) % actors.len()], "KNOWS", &[]);
        }
    }

    b.done()
}

fn assert_serial_parallel_parity(graph: &Graph, cypher: &str) {
    let serial = with_query_threads(1, || exec_cypher(graph, cypher));
    let parallel =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(graph, cypher)));
    assert_eq!(
        serial.rows, parallel.rows,
        "threads=1 vs threads=4 mismatch for query: {cypher}"
    );
}

fn assert_profile_parity(graph: &Graph, cypher: &str) {
    let rec1 = with_query_threads(1, || profiled(graph, cypher));
    let rec4 =
        with_min_parallel_work_units(1, || with_query_threads(4, || profiled(graph, cypher)));

    let ops = |recs: &[ClauseMetricsRecord]| -> Vec<_> {
        recs.iter()
            .map(|r| (r.stage, r.part, r.clause, r.kernel, r.rows))
            .collect()
    };
    assert_eq!(
        ops(&rec1),
        ops(&rec4),
        "operator shape mismatch for: {cypher}"
    );

    let totals = |recs: &[ClauseMetricsRecord]| {
        recs.iter().fold(
            (
                0u64,
                0u64,
                0u64,
                0u64,
                0u64,
                crate::metrics::FrontierCounters::default(),
            ),
            |mut acc, r| {
                acc.0 += r.reads.node_reads;
                acc.1 += r.reads.hops;
                acc.2 += r.reads.neighbor_walks;
                acc.3 += r.expand_into.probes;
                acc.4 += r.expand_into.reversed;
                acc.5 += r.frontier;
                acc
            },
        )
    };
    assert_eq!(
        totals(&rec1),
        totals(&rec4),
        "PROFILE store-read/expand_into/frontier counter mismatch for: {cypher}"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn shared_read_view_guards_pending_writes() {
    let graph = parallel_fixture();
    let read_view = ExecGraph::read(&graph);
    assert!(read_view.shared_read_view().is_some());

    let clean_scratch = write_scratch(&graph);
    let clean_write_view = ExecGraph::write(&graph, &clean_scratch);
    assert!(clean_write_view.shared_read_view().is_some());

    let dirty_scratch = write_scratch(&graph);
    exec_write(&graph, &dirty_scratch, "CREATE (:Post {id: 999999})").unwrap();
    let dirty_write_view = ExecGraph::write(&graph, &dirty_scratch);
    assert!(dirty_write_view.shared_read_view().is_none());
}

#[test]
fn parallel_morsel_count_parity_across_streams_and_shapes() {
    let graph = parallel_fixture();
    let queries = [
        // AllNodes scan + 2-hop chain
        "MATCH (m)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        // Ids scan (label) + property filter + 2-hop chain
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) WHERE m.score >= 5 RETURN count(*)",
        // LabelUnion (:Post|Comment) with overlapping :Post:Comment nodes
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        // 3-hop chain (morsel_both_end_count)
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        // 3-hop cycle (ExpandInto)
        "MATCH (a:Post|Comment)-[:LINK]->(b)-[:LINK]->(c)-[:LINK]->(a) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }
}

#[test]
fn parallel_star_degree_plan_parity() {
    let graph = parallel_fixture();
    let queries = [
        // Required 2-arm star on :Post|Comment
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
        // Required + OPTIONAL MATCH star on :Post|Comment
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) OPTIONAL MATCH (l:Person)-[:LIKES]->(m) RETURN count(*)",
        // Required + OPTIONAL MATCH star with hub property filter
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post)-[:HAS_CREATOR]->(p:Person) WHERE m.score < 4 OPTIONAL MATCH (l:Person)-[:LIKES]->(m) RETURN count(m)",
        // AllNodes hub star
        "MATCH (t:Tag)<-[:HAS_TAG]-(m)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }
}

#[test]
fn parallel_ms_bfs_distinct_fold_parity() {
    let graph = parallel_fixture();
    let queries = [
        // Quantified var-length Shape B
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) RETURN count(DISTINCT a), count(DISTINCT b)",
        // Quantified var-length Shape A
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) WITH DISTINCT a, b RETURN count(*), count(DISTINCT a), count(DISTINCT b)",
        // Fixed-length chain Shape A
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) WITH DISTINCT m, c RETURN count(*), count(DISTINCT m), count(DISTINCT c)",
        // Fixed-length chain Shape B
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(DISTINCT m), count(DISTINCT c)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }
}

#[test]
fn parallel_profile_shape_and_counter_parity() {
    let graph = parallel_fixture();
    let queries = [
        "MATCH (m)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) OPTIONAL MATCH (l:Person)-[:LIKES]->(m) RETURN count(*)",
        "MATCH (a:Post|Comment)-[:LINK]->(b)-[:LINK]->(c)-[:LINK]->(a) RETURN count(*)",
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) RETURN count(DISTINCT a), count(DISTINCT b)",
        "MATCH (m:Post)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) WITH DISTINCT m, c RETURN count(*), count(DISTINCT m), count(DISTINCT c)",
    ];
    for q in queries {
        assert_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_cancellation_propagates_cleanly() {
    let graph = parallel_fixture();
    let token = CancelToken::new();
    token.cancel();
    let view = ExecGraph::read(&graph).with_cancel(Some(&token));
    let params = BTreeMap::new();
    let queries = [
        "MATCH (m)-[:HAS_CREATOR]->(p:Person)-[:LOCATED_IN]->(c:City) RETURN count(*)",
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
        "MATCH (a:Actor)-[:KNOWS*1..2]->(b:Actor) RETURN count(DISTINCT a), count(DISTINCT b)",
    ];
    for q in queries {
        let ir = parse_and_lower(q).unwrap();
        let logical = plan(ir, &mut |_| false).unwrap();
        let req = ExecRequest::new(&logical, &params, q);
        let outcome =
            with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)));
        assert!(
            matches!(outcome, Err(Error::Cancelled)),
            "expected Cancelled for {q}"
        );
    }
}

#[test]
fn parallel_uncommitted_writes_stay_serial_and_exact() {
    let graph = parallel_fixture();
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (t:Tag {id: 't0'}), (p:Person {id: 'p0'}) CREATE (m:Post {id: 'm_new', score: 9})-[:HAS_TAG]->(t), (m)-[:HAS_CREATOR]->(p)",
    )
    .unwrap();
    let view = ExecGraph::write(&graph, &scratch);
    let params = BTreeMap::new();
    let q = "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)";
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, q);

    let serial = with_query_threads(1, || execute(&view, &req)).unwrap();
    let parallel = with_query_threads(4, || execute(&view, &req)).unwrap();
    assert_eq!(serial.rows, parallel.rows);

    // Must include the uncommitted +1 hub compared to the committed snapshot.
    let committed = exec_cypher(&graph, q);
    let Value::Int(base_n) = committed.rows[0][0] else {
        panic!("expected int");
    };
    let Value::Int(overlay_n) = parallel.rows[0][0] else {
        panic!("expected int");
    };
    assert_eq!(overlay_n, base_n + 1);
}

#[test]
fn multi_hop_parallel_fanout_below_4096_starts_matches_serial_and_profile() {
    // 256 :User nodes with dense 3-hop cycles + 3-hop chains.
    let b = Builder::new();
    let users: Vec<_> = (0..256_i64)
        .map(|i| b.prop_node(&format!("u{i}"), &["User"], &[("id", Value::Int(i))]))
        .collect();
    for i in 0..users.len() {
        for off in [1usize, 2, 3, 5, 8] {
            b.rel(users[i], users[(i + off) % users.len()], "FRIEND", &[]);
        }
    }
    let graph = b.done();

    let queries = [
        // 3-hop chain (morsel_both_end_count + adaptive chunking)
        "MATCH (a:User)-[:FRIEND]->(b:User)-[:FRIEND]->(c:User)-[:FRIEND]->(d:User) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
        assert_profile_parity(&graph, q);
    }

    // 3-hop cycle: parallel WCOJ (worker-local CsrCache) AND parallel ExpandInto
    // (when WCOJ is disabled) both match serial results and PROFILE shape.
    let cycle =
        "MATCH (a:User)-[:FRIEND]->(b:User)-[:FRIEND]->(c:User)-[:FRIEND]->(a) RETURN count(*)";
    assert_serial_parallel_parity(&graph, cycle);
    assert_wcoj_profile_parity(&graph, cycle);
    crate::exec::join::intersect::with_wcoj_disabled(|| {
        assert_serial_parallel_parity(&graph, cycle);
        assert_profile_parity(&graph, cycle);
    });
}

fn assert_wcoj_profile_parity(graph: &Graph, cypher: &str) {
    let rec1 = with_query_threads(1, || profiled(graph, cypher));
    let rec4 =
        with_min_parallel_work_units(1, || with_query_threads(4, || profiled(graph, cypher)));

    let ops = |recs: &[ClauseMetricsRecord]| -> Vec<_> {
        recs.iter()
            .map(|r| (r.stage, r.part, r.clause, r.kernel, r.rows))
            .collect()
    };
    assert_eq!(
        ops(&rec1),
        ops(&rec4),
        "WCOJ PROFILE operator shape mismatch: {cypher}"
    );
    let node_reads1: u64 = rec1.iter().map(|r| r.reads.node_reads).sum();
    let node_reads4: u64 = rec4.iter().map(|r| r.reads.node_reads).sum();
    assert_eq!(
        node_reads1, node_reads4,
        "WCOJ PROFILE node_reads mismatch: {cypher}"
    );
    let walks1: u64 = rec1.iter().map(|r| r.reads.neighbor_walks).sum();
    let walks4: u64 = rec4.iter().map(|r| r.reads.neighbor_walks).sum();
    assert!(
        walks1 > 0,
        "expected serial WCOJ neighbor_walks > 0: {cypher}"
    );
    assert!(
        walks4 >= walks1,
        "expected parallel WCOJ neighbor_walks ({walks4}) >= serial ({walks1}): {cypher}"
    );
}

/// Dense cyclic fixture with 160 vertices, parallel edges, and LSQB
/// q08/q09/q22-style relationships for parallel `EdgeExists` cross-filter
/// and WCOJ count tests.
fn wcoj_and_cross_filter_fixture() -> Graph {
    let b = Builder::new();
    let n = 160usize;
    let people: Vec<_> = (0..n as i64)
        .map(|i| {
            b.prop_node(
                &format!("p{i}"),
                &["Person"],
                &[("id", Value::Int(i)), ("bucket", Value::Int(i % 7))],
            )
        })
        .collect();
    let tags: Vec<_> = (0..12_i64)
        .map(|i| b.prop_node(&format!("tag{i}"), &["Tag"], &[("id", Value::Int(i))]))
        .collect();
    let msgs: Vec<_> = (0..160_i64)
        .map(|i| b.prop_node(&format!("msg{i}"), &["Message"], &[("id", Value::Int(i))]))
        .collect();

    for i in 0..n {
        // Triangles + 4-cycles on :KNOWS
        for off in [1usize, 2, 3, 4] {
            b.rel(people[i], people[(i + off) % n], "KNOWS", &[]);
        }
        // Add parallel :KNOWS edges on every 10th node to stress DifferentRelationships
        if i % 10 == 0 {
            b.rel(people[i], people[(i + 1) % n], "KNOWS", &[]);
        }
        // Wire Message -> Tag and Person -> Message for LSQB q08/q09 cross-filter shapes
        b.rel(msgs[i], tags[i % tags.len()], "HAS_TAG", &[]);
        b.rel(msgs[i], tags[(i + 3) % tags.len()], "HAS_TAG", &[]);
        b.rel(msgs[i], people[i], "HAS_CREATOR", &[]);
        b.rel(msgs[(i + 1) % n], msgs[i], "REPLY_OF", &[]);
        if i % 2 == 0 {
            b.rel(people[i], tags[i % tags.len()], "HAS_INTEREST", &[]);
        }
    }
    b.done()
}

#[test]
fn parallel_cross_filter_edge_exists_parity_and_profile() {
    let graph = wcoj_and_cross_filter_fixture();
    let queries = [
        // LSQB q08-shape: NOT EXISTS cross-slot edge filter on multi-hop chain
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Message)<-[:REPLY_OF]-(c:Message)-[:HAS_TAG]->(t2:Tag) WHERE NOT (c)-[:HAS_TAG]->(t) RETURN count(*)",
        // LSQB q09-shape: NOT EXISTS with undirected KNOWS cross-slot edge filter
        "MATCH (p1:Person)-[:KNOWS]-(p2:Person)-[:KNOWS]-(p3:Person) WHERE p1 <> p3 AND NOT (p1)-[:KNOWS]-(p3) RETURN count(*)",
        // Positive EXISTS cross-slot edge filter
        "MATCH (p1:Person)-[:KNOWS]->(p2:Person)-[:KNOWS]->(p3:Person) WHERE (p1)-[:KNOWS]->(p3) RETURN count(*)",
        // Positive EXISTS with endpoint label check
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Message)-[:HAS_CREATOR]->(p:Person) WHERE (p)-[:HAS_INTEREST]->(t) RETURN count(*)",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
        assert_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_wcoj_count_parity_across_cycles_and_filters() {
    let graph = wcoj_and_cross_filter_fixture();
    let queries = [
        // Directed triangle (Pokec-style)
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Undirected triangle with parallel edges (DifferentRelationships)
        "MATCH (a:Person)-[:KNOWS]-(b:Person)-[:KNOWS]-(c:Person)-[:KNOWS]-(a) RETURN count(*)",
        // 4-cycle (LSQB q22-shape)
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(d:Person), (d)-[:KNOWS]->(a) RETURN count(*)",
        // 4-cycle with NodeBytecode vertex filter
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(d:Person), (d)-[:KNOWS]->(a) WHERE a.bucket < 4 AND c.bucket >= 2 RETURN count(*)",
        // Triangle with multi-variable residual WHERE
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) WHERE a.id < b.id AND b.id < c.id RETURN count(*)",
        // REPEATABLE ELEMENTS mode on parallel-edge triangles
        "MATCH REPEATABLE ELEMENTS (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
    ];

    for q in queries {
        crate::exec::join::intersect::take_wcoj_engagements();
        let serial = with_query_threads(1, || exec_cypher(&graph, q));
        let eng1 = crate::exec::join::intersect::take_wcoj_engagements();
        let parallel =
            with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, q)));
        let eng4 = crate::exec::join::intersect::take_wcoj_engagements();

        assert_eq!(
            serial.rows, parallel.rows,
            "WCOJ threads=1 vs threads=4 mismatch for: {q}"
        );
        assert!(eng1 > 0, "expected serial WCOJ engagement for: {q}");
        assert!(eng4 > 0, "expected parallel WCOJ engagement for: {q}");
        assert_wcoj_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_wcoj_uncommitted_writes_and_cancellation() {
    let graph = wcoj_and_cross_filter_fixture();
    let q =
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)";

    // Cancellation under threads=4
    let token = CancelToken::new();
    token.cancel();
    let cancel_view = ExecGraph::read(&graph).with_cancel(Some(&token));
    let params = BTreeMap::new();
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, q);
    let outcome =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&cancel_view, &req)));
    assert!(matches!(outcome, Err(Error::Cancelled)));

    // Uncommitted write isolation: add an isolated triangle in scratch
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "CREATE (x:Person {id: 9001})-[:KNOWS]->(y:Person {id: 9002})-[:KNOWS]->(z:Person {id: 9003})-[:KNOWS]->(x)",
    )
    .unwrap();
    let write_view = ExecGraph::write(&graph, &scratch);
    let committed = exec_cypher(&graph, q);
    let serial = with_query_threads(1, || execute(&write_view, &req)).unwrap();
    let parallel = with_query_threads(4, || execute(&write_view, &req)).unwrap();
    assert_eq!(serial.rows, parallel.rows);
    let Value::Int(base_n) = committed.rows[0][0] else {
        panic!("expected int");
    };
    let Value::Int(overlay_n) = parallel.rows[0][0] else {
        panic!("expected int");
    };
    assert_eq!(overlay_n, base_n + 3);

    // Uncommitted write overlay on batched `EdgeExists` cross-filter path
    let cf_q = "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person) \
                WHERE NOT (a)-[:KNOWS]->(c) RETURN count(*)";
    let cf_ir = parse_and_lower(cf_q).unwrap();
    let cf_logical = plan(cf_ir, &mut |_| false).unwrap();
    let cf_req = ExecRequest::new(&cf_logical, &params, cf_q);
    let cf_serial = with_query_threads(1, || execute(&write_view, &cf_req)).unwrap();
    let cf_parallel = with_query_threads(4, || execute(&write_view, &cf_req)).unwrap();
    assert_eq!(cf_serial.rows, cf_parallel.rows);
}

#[test]
fn parallel_wcoj_and_cross_filter_tombstones_and_disjunctive_labels() {
    let graph = wcoj_and_cross_filter_fixture();
    // Commit node and relationship deletions to exercise MVCC tombstone filtering
    // inside `NodeReadGuard::admits_labels_at` and `RelReadGuard::rel_ends_at`.
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (p:Person) WHERE p.id IN [0, 7, 14] DETACH DELETE p",
    )
    .unwrap();
    commit_scratch(&graph, scratch);

    let scratch2 = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch2,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE a.bucket = 0 AND b.bucket IN [1, 2] DELETE r",
    )
    .unwrap();
    commit_scratch(&graph, scratch2);

    let queries = [
        // Directed triangle over tombstoned graph
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Disjunctive label including a missing label
        "MATCH (a:Person|MissingLabel)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Missing label (zero matches)
        "MATCH (a:MissingLabel)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a) RETURN count(*)",
        // Cross-filter NOT EXISTS over tombstoned graph + disjunctive endpoint label
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person|MissingLabel) WHERE NOT (a)-[:KNOWS]->(c) RETURN count(*)",
        // Cross-filter EXISTS with missing label on endpoint
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person) WHERE EXISTS { (a)-[:KNOWS]->(:MissingLabel) } RETURN count(*)",
    ];

    for q in queries {
        let serial = with_query_threads(1, || exec_cypher(&graph, q));
        let parallel =
            with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, q)));
        assert_eq!(
            serial.rows, parallel.rows,
            "tombstone/label threads=1 vs threads=4 mismatch for: {q}"
        );
    }
}

/// Fixture for Wave 6C-3: `:Forum` / `:Person` moderator-member-knows subgraph
/// (LSQB Q11/Q12), multi-arm `CALL { ... UNION [ALL] ... }` (Q13/Q14), and
/// `:Comment` reply-tree + small cycles (Q17/Q18).
fn wave_6c3_lsqb_fixture() -> Graph {
    let b = Builder::new();

    let persons: Vec<_> = (0..40_i64)
        .map(|i| {
            b.prop_node(
                &format!("p{i}"),
                &["Person"],
                &[("id", Value::Int(i)), ("bucket", Value::Int(i % 5))],
            )
        })
        .collect();
    for i in 0..persons.len() {
        b.rel(
            persons[i],
            persons[(i + 1) % persons.len()],
            "Person_knows_Person",
            &[],
        );
        if i % 3 == 0 {
            b.rel(
                persons[i],
                persons[(i + 4) % persons.len()],
                "Person_knows_Person",
                &[],
            );
        }
    }

    // 120 Forums: some have moderator knowing a member, some do not.
    for f_idx in 0..120_i64 {
        let f = b.prop_node(
            &format!("f{f_idx}"),
            &["Forum"],
            &[("id", Value::Int(f_idx)), ("score", Value::Int(f_idx % 7))],
        );
        let mod_p = persons[(f_idx as usize) % persons.len()];
        b.rel(f, mod_p, "Forum_hasModerator_Person", &[]);
        if f_idx % 2 == 0 {
            // Member known by moderator
            let mem = persons[((f_idx as usize) + 1) % persons.len()];
            b.rel(f, mem, "Forum_hasMember_Person", &[]);
        } else {
            // Member NOT directly known by moderator
            let mem = persons[((f_idx as usize) + 17) % persons.len()];
            b.rel(f, mem, "Forum_hasMember_Person", &[]);
        }
    }

    // 96 Comments arranged as 16 reply trees of depth 3 (6 nodes each) plus
    // a small cycle on one component to exercise DIFFERENT RELATIONSHIPS.
    let mut comments = Vec::with_capacity(96);
    for c_idx in 0..96_i64 {
        comments.push(b.prop_node(
            &format!("c{c_idx}"),
            &["Comment"],
            &[("id", Value::Int(c_idx)), ("len", Value::Int(c_idx % 10))],
        ));
    }
    for tree in 0..16 {
        let base = tree * 6;
        // depth 1 -> root
        b.rel(
            comments[base + 1],
            comments[base],
            "Comment_replyOf_Comment",
            &[],
        );
        b.rel(
            comments[base + 2],
            comments[base],
            "Comment_replyOf_Comment",
            &[],
        );
        // depth 2 -> depth 1
        b.rel(
            comments[base + 3],
            comments[base + 1],
            "Comment_replyOf_Comment",
            &[],
        );
        b.rel(
            comments[base + 4],
            comments[base + 1],
            "Comment_replyOf_Comment",
            &[],
        );
        // depth 3 -> depth 2
        b.rel(
            comments[base + 5],
            comments[base + 3],
            "Comment_replyOf_Comment",
            &[],
        );
    }
    // Small 2-cycle on tree 0 to exercise trail uniqueness in DIFFERENT RELATIONSHIPS
    b.rel(comments[0], comments[1], "Comment_replyOf_Comment", &[]);

    b.done()
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn parallel_zero_hop_exists_count_parity_tombstones_overlay_pool_and_cancel() {
    let graph = wave_6c3_lsqb_fixture();

    let queries = [
        // LSQB Q12 shape: zero-hop scan + multi-hop cycle EXISTS
        "MATCH (f:Forum) \
         WHERE EXISTS { MATCH (f)-[:Forum_hasModerator_Person]->(:Person)-[:Person_knows_Person]-(x:Person)<-[:Forum_hasMember_Person]-(f) } \
         RETURN count(*) AS count",
        // NOT EXISTS negation
        "MATCH (f:Forum) \
         WHERE NOT EXISTS { MATCH (f)-[:Forum_hasModerator_Person]->(:Person)-[:Person_knows_Person]-(x:Person)<-[:Forum_hasMember_Person]-(f) } \
         RETURN count(f) AS count",
        // Inline node WHERE + EXISTS + count(*)
        "MATCH (f:Forum WHERE f.score >= 3) \
         WHERE EXISTS { MATCH (f)-[:Forum_hasModerator_Person]->(:Person)-[:Person_knows_Person]-(x:Person)<-[:Forum_hasMember_Person]-(f) } \
         RETURN count(*) AS count",
        // Plain expression filter + anonymous node
        "MATCH (:Forum) RETURN count(*) AS count",
        "MATCH (f:Forum) WHERE f.score % 2 = 0 RETURN count(*) AS count",
        // Disjunctive labels
        "MATCH (n:Forum|Person) WHERE n.id < 50 RETURN count(n) AS count",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }

    // MVCC tombstones
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (f:Forum) WHERE f.id < 10 DETACH DELETE f",
    )
    .unwrap();
    commit_scratch(&graph, scratch);
    assert_serial_parallel_parity(&graph, queries[0]);
    assert_serial_parallel_parity(&graph, queries[1]);

    // Uncommitted write scratch overlay (must decline to serial and see new forum)
    let pending = write_scratch(&graph);
    exec_write(
        &graph,
        &pending,
        "MATCH (p1:Person {id: 0}), (p2:Person {id: 1}) \
         CREATE (nf:Forum {id: 999, score: 5}) \
         CREATE (nf)-[:Forum_hasModerator_Person]->(p1) \
         CREATE (nf)-[:Forum_hasMember_Person]->(p2)",
    )
    .unwrap();
    let params = BTreeMap::new();
    let ir = parse_and_lower(queries[0]).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, queries[0]);
    let write_view = ExecGraph::write(&graph, &pending);
    let ser = with_query_threads(1, || execute(&write_view, &req)).unwrap();
    let par =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&write_view, &req)))
            .unwrap();
    assert_eq!(ser.rows, par.rows);

    // Tight TokenLedger pool (1 quantum = declines parallel fan-out cleanly, 0 leaked bytes)
    let tight_cap = CHARGE_QUANTUM_BYTES;
    let pool = TestPool::new(tight_cap);
    let mut ledger = TokenLedger::new(tight_cap, 0, pool.clone());
    {
        with_installed_ledger(&mut ledger, || {
            let view = ExecGraph::read(&graph);
            let expected = with_query_threads(1, || execute(&view, &req)).unwrap();
            let actual =
                with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)))
                    .unwrap();
            assert_eq!(actual.rows, expected.rows);
            assert_eq!(workspace_meter().unwrap().0, 0);
        });
    }
    drop(ledger);
    assert_eq!(pool.reserved(), 0);

    // Cancellation propagation
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled_view = ExecGraph::read(&graph).with_cancel(Some(&cancel));
    let err = with_min_parallel_work_units(1, || {
        with_query_threads(4, || execute(&cancelled_view, &req))
    })
    .err()
    .expect("expected Cancelled");
    assert!(
        matches!(err, Error::Cancelled),
        "expected Cancelled, got {err:?}"
    );
}

#[test]
fn parallel_call_union_arms_parity_error_overlay_and_cancel() {
    let graph = wave_6c3_lsqb_fixture();

    let queries = [
        // Uncorrelated CALL { ... UNION ... } with dedup across 3 arms
        "CALL { \
           MATCH (p:Person) WHERE p.bucket = 0 RETURN p.id AS id \
           UNION \
           MATCH (p:Person) WHERE p.bucket IN [0, 1] RETURN p.id AS id \
           UNION \
           MATCH (p:Person) WHERE p.bucket = 2 RETURN p.id AS id \
         } RETURN count(*) AS c",
        // Uncorrelated CALL { ... UNION ALL ... } preserving duplicates and order
        "CALL { \
           MATCH (p:Person) WHERE p.bucket = 0 RETURN p.id AS id ORDER BY id \
           UNION ALL \
           MATCH (p:Person) WHERE p.bucket = 1 RETURN p.id AS id ORDER BY id \
         } RETURN id",
        // Scoped empty import CALL () { ... UNION ... } with reordered columns
        "CALL () { \
           MATCH (f:Forum) WHERE f.score = 0 RETURN f.id AS a, f.score AS b \
           UNION \
           MATCH (f:Forum) WHERE f.score = 1 RETURN f.score AS b, f.id AS a \
         } RETURN count(*) AS c",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }

    // Error propagation from a failing arm
    let err_q = "CALL { \
                   MATCH (p:Person) WHERE p.bucket = 0 RETURN p.id AS x \
                   UNION ALL \
                   MATCH (p:Person) WHERE p.bucket = 1 RETURN 1 / 0 AS x \
                 } RETURN count(*) AS c";
    let params = BTreeMap::new();
    let err_ir = parse_and_lower(err_q).unwrap();
    let err_logical = plan(err_ir, &mut |_| false).unwrap();
    let err_req = ExecRequest::new(&err_logical, &params, err_q);
    let view = ExecGraph::read(&graph);
    let ser_err = with_query_threads(1, || execute(&view, &err_req))
        .err()
        .expect("expected error in serial UNION arm");
    let par_err =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &err_req)))
            .err()
            .expect("expected error in parallel UNION arm");
    assert_eq!(ser_err.to_string(), par_err.to_string());

    // Uncommitted write scratch overlay sees pending writes
    let pending = write_scratch(&graph);
    exec_write(&graph, &pending, "CREATE (:Person {id: 999, bucket: 0})").unwrap();
    let u_ir = parse_and_lower(queries[0]).unwrap();
    let u_logical = plan(u_ir, &mut |_| false).unwrap();
    let u_req = ExecRequest::new(&u_logical, &params, queries[0]);
    let write_view = ExecGraph::write(&graph, &pending);
    let ser = with_query_threads(1, || execute(&write_view, &u_req)).unwrap();
    let par =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&write_view, &u_req)))
            .unwrap();
    assert_eq!(ser.rows, par.rows);

    // Cancellation propagation
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled_view = ExecGraph::read(&graph).with_cancel(Some(&cancel));
    let err = with_min_parallel_work_units(1, || {
        with_query_threads(4, || execute(&cancelled_view, &u_req))
    })
    .err()
    .expect("expected Cancelled");
    assert!(
        matches!(err, Error::Cancelled),
        "expected Cancelled, got {err:?}"
    );
}

#[test]
fn parallel_vlp_gpm_and_frontier_walk_count_parity_overlay_and_cancel() {
    let graph = wave_6c3_lsqb_fixture();

    let queries = [
        // LSQB Q17/Q18 shape: multi-seed unbounded VLP (DIFFERENT RELATIONSHIPS)
        "MATCH (c:Comment)-[:Comment_replyOf_Comment*]->(a:Comment) RETURN count(*) AS c",
        // Unbounded VLP with WHERE predicate and count(var)
        "MATCH (c:Comment)-[:Comment_replyOf_Comment*]->(a:Comment) WHERE c.id <> a.id RETURN count(c) AS c",
        // Bounded VLP with 0-hop lower bound
        "MATCH (c:Comment)-[:Comment_replyOf_Comment*0..2]->(a:Comment) RETURN count(*) AS c",
        // Bounded REPEATABLE ELEMENTS walk-count (frontier_count parallel seed loop)
        "MATCH REPEATABLE ELEMENTS (c:Comment)-[:Comment_replyOf_Comment*1..3]->(a:Comment) RETURN count(*) AS c",
        // Filtered target in frontier walk-count
        "MATCH REPEATABLE ELEMENTS (c:Comment)-[:Comment_replyOf_Comment*1..3]->(a:Comment) WHERE a.len < 5 RETURN count(*) AS c",
    ];
    for q in queries {
        assert_serial_parallel_parity(&graph, q);
    }

    // MVCC tombstones
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (c:Comment) WHERE c.id IN [1, 7, 13] DETACH DELETE c",
    )
    .unwrap();
    commit_scratch(&graph, scratch);
    assert_serial_parallel_parity(&graph, queries[0]);
    assert_serial_parallel_parity(&graph, queries[3]);

    // Uncommitted write scratch overlay
    let pending = write_scratch(&graph);
    exec_write(
        &graph,
        &pending,
        "MATCH (a:Comment {id: 0}) CREATE (nc:Comment {id: 500, len: 1})-[:Comment_replyOf_Comment]->(a)",
    )
    .unwrap();
    let params = BTreeMap::new();
    let ir = parse_and_lower(queries[0]).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, queries[0]);
    let write_view = ExecGraph::write(&graph, &pending);
    let ser = with_query_threads(1, || execute(&write_view, &req)).unwrap();
    let par =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&write_view, &req)))
            .unwrap();
    assert_eq!(ser.rows, par.rows);

    // Cancellation propagation
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled_view = ExecGraph::read(&graph).with_cancel(Some(&cancel));
    let err = with_min_parallel_work_units(1, || {
        with_query_threads(4, || execute(&cancelled_view, &req))
    })
    .err()
    .expect("expected Cancelled");
    assert!(
        matches!(err, Error::Cancelled),
        "expected Cancelled, got {err:?}"
    );
}

#[test]
fn parallel_hub_row_edge_span_split_parity_profile_and_fallbacks() {
    let b = Builder::new();
    let hub = b.prop_node("hub", &["Seed", "Mid"], &[("id", Value::Int(0))]);
    let small = b.prop_node("small", &["Seed"], &[("id", Value::Int(1))]);
    let end = b.prop_node("end", &["End"], &[("id", Value::Int(9999))]);
    // Self-loop on hub + parallel edges + >= 16 * BATCH_ROWS (16384) first-hop edges.
    b.rel(hub, hub, "E", &[]);
    b.rel(hub, end, "F", &[]);
    for i in 0..17_000usize {
        let mid = b.prop_node(&format!("m{i}"), &["Mid"], &[("id", Value::Int(i as i64))]);
        b.rel(hub, mid, "E", &[]);
        if i % 500 == 0 {
            b.rel(hub, mid, "E", &[]);
        }
        b.rel(mid, end, "F", &[]);
        if i < 10 {
            b.rel(small, mid, "E", &[]);
        }
    }
    let graph = b.done();
    let q = "MATCH (a:Seed)-[:E]->(b:Mid)-[:F]->(c:End) WHERE a <> c RETURN count(*) AS n";

    crate::exec::morsel_pipeline_count::take_hub_split_count();
    let serial = with_query_threads(1, || exec_cypher(&graph, q));
    assert_eq!(
        crate::exec::morsel_pipeline_count::take_hub_split_count(),
        0
    );

    let parallel = with_query_threads(4, || exec_cypher(&graph, q));
    assert!(
        crate::exec::morsel_pipeline_count::take_hub_split_count() > 0,
        "expected hub-row edge-span split to engage on 4 threads"
    );
    assert_eq!(serial.rows, parallel.rows);
    assert_profile_parity(&graph, q);

    // Undirected first hop with self-loops and parallel edges.
    let q_undir = "MATCH (a:Seed)-[:E]-(b:Mid)-[:F]->(c:End) WHERE a <> c RETURN count(*) AS n";
    assert_serial_parallel_parity(&graph, q_undir);

    // Pending write overlay stays off the parallel hub-split path and preserves parity.
    let pending = write_scratch(&graph);
    exec_write(
        &graph,
        &pending,
        "CREATE (:Seed {id: 100})-[:E]->(:Mid {id: -1})-[:F]->(:End {id: -2})",
    )
    .unwrap();
    let params = BTreeMap::new();
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let req = ExecRequest::new(&logical, &params, q);
    let write_view = ExecGraph::write(&graph, &pending);
    assert!(!write_view.has_no_pending_writes());
    crate::exec::morsel_pipeline_count::take_hub_split_count();
    let ser_w = with_query_threads(1, || execute(&write_view, &req)).unwrap();
    let par_w = with_query_threads(4, || execute(&write_view, &req)).unwrap();
    assert_eq!(
        crate::exec::morsel_pipeline_count::take_hub_split_count(),
        0
    );
    assert_eq!(ser_w.rows, par_w.rows);
    assert_ne!(ser_w.rows, serial.rows);

    // Tombstone delete + MVCC visibility parity.
    let del = write_scratch(&graph);
    exec_write(
        &graph,
        &del,
        "MATCH (m:Mid) WHERE m.id < 100 DETACH DELETE m",
    )
    .unwrap();
    commit_scratch(&graph, del);
    assert_serial_parallel_parity(&graph, q);

    // Pre-cancellation propagates Error::Cancelled cleanly.
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled = ExecGraph::read(&graph).with_cancel(Some(&cancel));
    let err = with_query_threads(4, || execute(&cancelled, &req))
        .err()
        .expect("expected Cancelled");
    assert!(matches!(err, Error::Cancelled), "got {err:?}");
}
