//! A fulltext `SEARCH` restricted to a known id set — a pre-bound node, or an
//! inner `WHERE id(n) IN ...` / `n IN $nodes` — probes those ids' postings
//! instead of enumerating every posting of the query's terms and widening a
//! ranked window (the vector scan's identity allowlist, applied to the BM25
//! scan). The restriction changes the work, never the answer: every shape is
//! compared id for id and score bit for score bit with the unrestricted
//! ranking of the whole label, narrowed in the test by the same id set.
//!
//! Every test keys its data on its own label so concurrently running tests
//! cannot read each other's rows.

use std::collections::{BTreeMap, HashSet};

use relate::{PreviewFeature, Value};

use crate::common;
use common::plan::{plan, tree_metric};

type Answer = Vec<(i64, u64)>;

fn query_param(q: &str) -> BTreeMap<String, Value> {
    common::values::params(&[("q", Value::String(q.into()))])
}

/// 64 documents with varied term frequencies over two indexed fields, plus
/// a few carriers of an unrelated label with the same text.
fn store(label: &str) -> relate::Connection {
    let mut c = common::fixtures::gated_connection(&[PreviewFeature::HybridSearch]);
    c.query(&format!(
        "CREATE FULLTEXT INDEX ft_{label} FOR (n:{label}) ON EACH [n.t, n.u]"
    ))
    .unwrap();
    c.query(&format!(
        "UNWIND range(1, 64) AS i CREATE (:{label} {{i: i, \
           t: CASE WHEN i % 16 = 0 THEN 'common common rare' \
                   WHEN i % 8 = 0 THEN 'common rare' \
                   WHEN i % 5 = 0 THEN 'rare words only' \
                   ELSE 'common' END, \
           u: CASE WHEN i % 3 = 0 THEN 'common extra' ELSE 'nothing' END}})"
    ))
    .unwrap();
    c.query(&format!(
        "UNWIND range(1, 8) AS i CREATE (:{label}Other {{i: i, t: 'common rare', u: 'common'}})"
    ))
    .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    c
}

fn node_id(c: &mut relate::Connection, label: &str, i: i64) -> i64 {
    common::rows::column_ints(
        c,
        &format!("MATCH (n:{label} {{i: {i}}}) RETURN id(n) AS id"),
    )[0]
}

/// The unrestricted ranking of the whole label for `query` — the oracle:
/// no allowlist, no pre-bound identity, the pre-existing windowed scan.
fn ranked(c: &mut relate::Connection, label: &str, query: &str) -> Answer {
    common::vector::answer(
        c,
        &format!(
            "MATCH (n:{label}) SEARCH n IN (FULLTEXT INDEX ft_{label} FOR $q LIMIT 100000) \
             SCORE AS s RETURN id(n) AS id, s"
        ),
        &query_param(query),
    )
}

fn narrowed(oracle: &Answer, allowed: &[i64], skip: usize, limit: usize) -> Answer {
    let allowed: HashSet<i64> = allowed.iter().copied().collect();
    oracle
        .iter()
        .filter(|(id, _)| allowed.contains(id))
        .skip(skip)
        .take(limit)
        .copied()
        .collect()
}

fn inner_where(label: &str, filter: &str, limit: usize) -> String {
    format!(
        "MATCH (n:{label}) SEARCH n IN (FULLTEXT INDEX ft_{label} FOR $q WHERE {filter} \
         LIMIT {limit}) SCORE AS s RETURN id(n) AS id, s"
    )
}

fn pre_bound(label: &str, bound: &str, window: &str, filter: &str) -> String {
    format!(
        "MATCH (n:{label}) WHERE {bound} WITH n MATCH (n:{label}) \
         SEARCH n IN (FULLTEXT INDEX ft_{label} FOR $q {filter} {window}) \
         SCORE AS s RETURN id(n) AS id, s"
    )
}

/// The scan work a PROFILE'd statement reported, summed over its operators.
fn postings_read(
    c: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, Value>,
) -> u64 {
    let result = common::rows::run_with_params(c, &format!("PROFILE {statement}"), params);
    tree_metric(plan(&result), |m| m.fulltext_scan.postings_read)
}

const QUERIES: [&str; 9] = [
    "common",
    "rare",
    "common rare",
    "common AND rare",
    "common -rare",
    "t:common AND u:extra",
    "\"common rare\"",
    "comm*",
    "comon~1",
];

#[test]
fn an_inner_id_list_answers_the_narrowed_ranking_for_every_query_shape() {
    let label = "FbInner";
    let mut c = store(label);
    let ids: Vec<i64> = (1..=64).map(|i| node_id(&mut c, label, i)).collect();
    let other = common::rows::column_ints(&mut c, &format!("MATCH (n:{label}Other) RETURN id(n)"));
    let lists: Vec<Vec<i64>> = vec![
        vec![ids[0]],
        vec![ids[63]],
        vec![ids[4], ids[16], ids[39], ids[62]],
        ids.iter().copied().step_by(2).collect(),
        // Members the corpus does not carry: other-label nodes and ids past
        // every node.
        [vec![ids[7], 999_999], other.clone()].concat(),
        other,
        vec![],
    ];
    for query in QUERIES {
        let oracle = ranked(&mut c, label, query);
        for list in &lists {
            for limit in [1usize, 3, 100] {
                let params = common::values::params(&[
                    ("q", Value::String(query.into())),
                    ("ids", common::values::ints(list)),
                ]);
                let got = common::vector::answer(
                    &mut c,
                    &inner_where(label, "id(n) IN $ids", limit),
                    &params,
                );
                assert_eq!(
                    got,
                    narrowed(&oracle, list, 0, limit),
                    "{query} ids {list:?} limit {limit}"
                );
            }
        }
    }
}

#[test]
fn a_pre_bound_node_answers_its_own_ranked_entry_wherever_it_sits_among_ties() {
    let label = "FbBound";
    let mut c = store(label);
    for query in QUERIES {
        let oracle = ranked(&mut c, label, query);
        for i in [1, 2, 31, 32, 33, 63, 64] {
            let id = node_id(&mut c, label, i);
            for (window, skip, limit) in [
                ("LIMIT 1", 0, 1),
                ("LIMIT 5", 0, 5),
                ("LIMIT 0", 0, 0),
                ("SKIP 1 LIMIT 1", 1, 1),
            ] {
                let got = common::vector::answer(
                    &mut c,
                    &pre_bound(label, &format!("n.i = {i}"), window, ""),
                    &query_param(query),
                );
                assert_eq!(
                    got,
                    narrowed(&oracle, &[id], skip, limit),
                    "{query} i={i} {window}"
                );
            }
        }
    }
}

#[test]
fn a_pre_bound_node_that_does_not_match_or_does_not_exist_yields_no_row() {
    let label = "FbNoMatch";
    let mut c = store(label);
    // i = 1 carries only `common`; no `rare`.
    let none = common::vector::answer(
        &mut c,
        &pre_bound(label, "n.i = 1", "LIMIT 1", ""),
        &query_param("rare"),
    );
    assert!(none.is_empty(), "{none:?}");
    let missing = common::vector::answer(
        &mut c,
        &pre_bound(label, "n.i = 9999", "LIMIT 1", ""),
        &query_param("common"),
    );
    assert!(missing.is_empty(), "{missing:?}");
    // A deleted node is neither a candidate nor a stale probe hit.
    let doomed = node_id(&mut c, label, 7);
    c.query(&format!("MATCH (n:{label} {{i: 7}}) DELETE n"))
        .unwrap();
    let ids = common::values::ints(&[doomed, node_id(&mut c, label, 8)]);
    let params = common::values::params(&[("q", Value::String("common".into())), ("ids", ids)]);
    let got = common::vector::answer(&mut c, &inner_where(label, "id(n) IN $ids", 5), &params);
    let live_oracle = ranked(&mut c, label, "common");
    let eight = node_id(&mut c, label, 8);
    assert_eq!(got, narrowed(&live_oracle, &[doomed, eight], 0, 5));
    assert!(got.iter().all(|(id, _)| *id != doomed));
}

#[test]
fn a_pre_bound_node_composes_with_an_inner_id_filter_including_float_ids() {
    let label = "FbCompose";
    let mut c = store(label);
    let oracle = ranked(&mut c, label, "common");
    let id = node_id(&mut c, label, 5);
    let other = node_id(&mut c, label, 6);
    for (filter, allowed) in [
        (format!("WHERE id(n) IN [{id}]"), vec![id]),
        (format!("WHERE id(n) IN [{id}.0]"), vec![id]),
        (format!("WHERE id(n) IN [{other}.0]"), vec![]),
        (format!("WHERE id(n) IN [{other}, {id}.0, 2.5]"), vec![id]),
    ] {
        let got = common::vector::answer(
            &mut c,
            &pre_bound(label, "n.i = 5", "LIMIT 1", &filter),
            &query_param("common"),
        );
        assert_eq!(got, narrowed(&oracle, &allowed, 0, 1), "{filter}");
    }
}

#[test]
fn a_combined_source_keeps_its_ranked_inputs() {
    let label = "FbCombine";
    let mut c = store(label);
    let combine = |bound: &str| {
        format!(
            "MATCH (n:{label}) {bound} SEARCH n IN (COMBINE ( \
               FULLTEXT INDEX ft_{label} FOR 'common' LIMIT 20 WEIGHT 0.5, \
               FULLTEXT INDEX ft_{label} FOR 'rare' LIMIT 20 WEIGHT 0.5) USING WRRF LIMIT 20) \
             SCORE AS s RETURN id(n) AS id, s"
        )
    };
    let fused = common::vector::answer(&mut c, &combine(""), &BTreeMap::new());
    assert!(fused.len() > 3, "{fused:?}");
    // Pre-bound: the row is the unrestricted fusion's row for that node.
    for i in [4, 16, 33, 64] {
        let id = node_id(&mut c, label, i);
        let bound = format!("WHERE n.i = {i} WITH n MATCH (n:{label})");
        let got = common::vector::answer(&mut c, &combine(&bound), &BTreeMap::new());
        assert_eq!(got, narrowed(&fused, &[id], 0, 1), "i={i}");
    }
}

#[test]
fn the_pre_bound_repro_reads_postings_once_not_once_per_widening_pass() {
    let label = "FbRepro";
    let mut c = common::fixtures::connection();
    c.query(&format!(
        "CREATE FULLTEXT INDEX ft_{label} FOR (n:{label}) ON EACH [n.t]"
    ))
    .unwrap();
    c.query(&format!(
        "UNWIND range(1, 4096) AS i CREATE (:{label} {{i: i, t: 'common'}})"
    ))
    .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    let id = node_id(&mut c, label, 4096);
    let oracle = ranked(&mut c, label, "common");
    // Every document ties: the bound node ranks last of 4096.
    assert_eq!(oracle.last().unwrap().0, id);
    // Perturbations of the one shape all land on the same one-posting probe:
    // inline map vs clause WHERE vs `$param`, a literal vs `$param` list, a
    // reversed list, and a float member.
    let by_param = BTreeMap::from([
        ("q".to_string(), Value::String("common".into())),
        ("i".to_string(), Value::Int(4096)),
    ]);
    let shapes = [
        (
            format!(
                "MATCH (n:{label} {{i: 4096}}) WITH n MATCH (n:{label}) SEARCH n IN \
                 (FULLTEXT INDEX ft_{label} FOR $q LIMIT 1) SCORE AS s RETURN id(n) AS id, s"
            ),
            query_param("common"),
        ),
        (
            pre_bound(label, "n.i = 4096", "LIMIT 1", ""),
            query_param("common"),
        ),
        (
            pre_bound(label, "n.i = $i", "LIMIT 1", ""),
            by_param.clone(),
        ),
    ];
    for (statement, params) in shapes {
        let got = common::vector::answer(&mut c, &statement, &params);
        assert_eq!(got, vec![*oracle.last().unwrap()], "{statement}");
        let reads = postings_read(&mut c, &statement, params);
        assert_eq!(reads, 1, "{statement}");
    }
    for (list, expected_reads) in [
        (format!("[{id}]"), 1),
        (format!("[{id}.0]"), 1),
        (format!("[{id}, {}, {}]", id - 1, id - 2), 3),
        (format!("[{}, {}, {id}]", id - 2, id - 1), 3),
    ] {
        let statement = inner_where(label, &format!("id(n) IN {list}"), 5);
        let reads = postings_read(&mut c, &statement, query_param("common"));
        assert_eq!(reads, expected_reads, "{list}");
    }
    // An unrestricted search still reads every posting of its one scan.
    let full = format!(
        "MATCH (n:{label}) SEARCH n IN (FULLTEXT INDEX ft_{label} FOR $q LIMIT 5) \
         SCORE AS s RETURN id(n) AS id, s"
    );
    assert_eq!(postings_read(&mut c, &full, query_param("common")), 4096);
}

#[test]
fn relationship_allowlist_probes_live_ids_and_preserves_ties() {
    let mut c = common::fixtures::gated_connection(&[PreviewFeature::HybridSearch]);
    c.query("UNWIND range(1, 64) AS i CREATE ()-[:FtMsg {t: 'common text'}]->()")
        .unwrap();
    c.query("CREATE FULLTEXT INDEX ft_msg FOR ()-[r:FtMsg]-() ON EACH [r.t]")
        .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    let statement = |filter: &str| {
        format!(
            "MATCH ()-[r:FtMsg]->() SEARCH r IN (FULLTEXT INDEX ft_msg FOR $q {filter} LIMIT 64) \
         SCORE AS s RETURN id(r) AS id, s"
        )
    };
    let params = query_param("common");
    let before = common::rows::answer_bits(&mut c, &statement(""), &params);
    assert_eq!(before.len(), 64);
    let deleted = before[5].0;
    c.query(&format!(
        "MATCH ()-[r:FtMsg]->() WHERE id(r) = {deleted} DELETE r"
    ))
    .unwrap();
    let oracle = common::rows::answer_bits(&mut c, &statement(""), &params);
    assert_eq!(oracle.len(), 63);
    let (a, b) = (oracle[7].0, oracle[62].0);
    for ids in [vec![b], vec![b, deleted, a, b], vec![deleted, 9000]] {
        let stmt = statement(&format!("WHERE id(r) IN {ids:?}"));
        let expected = narrowed(&oracle, &ids, 0, 64);
        assert_eq!(common::rows::answer_bits(&mut c, &stmt, &params), expected);
        assert_eq!(
            postings_read(&mut c, &stmt, params.clone()),
            expected.len() as u64
        );
    }
}

/// The vector twin: the same shapes against a vector index over the same
/// nodes return the same entity set (the scores differ, the membership
/// semantics do not).
#[test]
fn the_vector_twin_answers_the_same_membership() {
    let label = "FbTwin";
    let mut c = store(label);
    c.query(&format!(
        "CREATE VECTOR INDEX vi_{label} FOR (n:{label}) ON (n.emb) \
         OPTIONS {{indexConfig: {{`vector.dimensions`: 2, \
         `vector.similarity_function`: 'cosine', `vector.quantization.type`: 'none'}}}}"
    ))
    .unwrap();
    c.query(&format!(
        "MATCH (n:{label}) SET n.emb = vector([toFloat(n.i), 1.0], 2, FLOAT32)"
    ))
    .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    // `common` is carried by every document the bound ids below name.
    let ids: Vec<i64> = [1, 2, 4, 7, 11, 13]
        .iter()
        .map(|&i| node_id(&mut c, label, i))
        .collect();
    let members = |c: &mut relate::Connection, statement: &str| -> Vec<i64> {
        let params = common::values::params(&[
            ("q", Value::String("common".into())),
            ("v", common::values::floats(&[1.0, 1.0])),
            ("ids", common::values::ints(&ids)),
        ]);
        let mut found: Vec<i64> = common::vector::answer(c, statement, &params)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        found.sort_unstable();
        found
    };
    let shape = |source: &str, tail: &str| -> String {
        format!("MATCH (n:{label}) {tail} SEARCH n IN ({source}) SCORE AS s RETURN id(n) AS id, s")
    };
    let fulltext =
        |window: &str, filter: &str| format!("FULLTEXT INDEX ft_{label} FOR $q {filter} {window}");
    let vector =
        |window: &str, filter: &str| format!("VECTOR INDEX vi_{label} FOR $v {filter} {window}");
    for (window, filter, tail) in [
        ("LIMIT 6", "WHERE id(n) IN $ids", String::new()),
        ("LIMIT 2", "WHERE id(n) IN $ids", String::new()),
        (
            "LIMIT 1",
            "",
            format!("WHERE n.i = 11 WITH n MATCH (n:{label})"),
        ),
        (
            "LIMIT 1",
            "",
            format!("WHERE n.i = 5 WITH n MATCH (n:{label})"),
        ),
        (
            "LIMIT 0",
            "",
            format!("WHERE n.i = 4 WITH n MATCH (n:{label})"),
        ),
    ] {
        let want_ft = members(&mut c, &shape(&fulltext(window, filter), &tail));
        let want_vec = members(&mut c, &shape(&vector(window, filter), &tail));
        if filter.is_empty() {
            // A pre-bound entity: the verdict is the membership of one node.
            // The vector index ranks every carrier, so it keeps the node; the
            // fulltext index keeps it only when the node matches the query
            // (`i = 5` carries no `common`): the sole divergence.
            assert!(want_vec.len() <= 1 && want_ft.len() <= 1, "{window}");
            assert!(
                want_ft.is_empty() || want_ft == want_vec,
                "{window} {tail}: {want_ft:?} vs {want_vec:?}"
            );
        } else if window == "LIMIT 6" {
            assert_eq!(want_ft, want_vec, "{window} {filter}");
        } else {
            assert_eq!(want_ft.len(), want_vec.len(), "{window} {filter}");
            assert!(want_ft.iter().all(|id| ids.contains(id)));
        }
    }
}
