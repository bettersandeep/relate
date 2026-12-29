//! Small `IN` lists on ordered ID and `RANGE` pages decline the full ordered
//! walk and seek directly (REL8-4139).

use crate::common;

use common::plan::{plan, tree_metric};
use common::rows::{run, run_with_params};
use common::values::{int, params};

/// Small `IN` lists on ordered ID or RANGE pages decline the full ordered walk
/// and seek directly (REL8-4139).
#[test]
fn small_in_lists_decline_ordered_walk_and_seek_directly() {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE RANGE INDEX n_k FOR (n:N) ON (n.k)");
    run(&mut c, "CREATE RANGE INDEX n_s FOR (n:N) ON (n.s)");
    run(
        &mut c,
        "UNWIND range(1, 4096) AS i CREATE (:N {k: i, s: 'val' + toString(i)})",
    );
    // Unindexed oracle with identical properties.
    run(
        &mut c,
        "UNWIND range(1, 4096) AS i CREATE (:PlainN {k: i, s: 'val' + toString(i)})",
    );

    // 1. PROFILE plan-shape assertions for id(n) IN list
    // - id(n) IN [4095, 4093, 4093] ORDER BY id(n) LIMIT 2
    let q1 =
        "MATCH (n:N) WHERE id(n) IN [4095, 4093, 4093] RETURN id(n) AS x ORDER BY id(n) LIMIT 2";
    let q1_oracle = "MATCH (n:N) USING SCAN n:N WHERE id(n) IN [4095, 4093, 4093] RETURN id(n) AS x ORDER BY id(n) LIMIT 2";
    let res1 = run(&mut c, &format!("PROFILE {q1}"));
    assert_eq!(common::rows::first_column_ints(&res1), vec![4093, 4095]);
    assert_eq!(res1.rows, run(&mut c, q1_oracle).rows);
    let r1 = tree_metric(plan(&res1), |m| m.reads.node_reads);
    assert!(r1 <= 2, "{q1}: {r1} node reads, wanted <= 2");

    // - id(n) IN [1, 3] ORDER BY id(n) DESC LIMIT 2
    let q2 = "MATCH (n:N) WHERE id(n) IN [1, 3] RETURN id(n) AS x ORDER BY id(n) DESC LIMIT 2";
    let q2_oracle = "MATCH (n:N) USING SCAN n:N WHERE id(n) IN [1, 3] RETURN id(n) AS x ORDER BY id(n) DESC LIMIT 2";
    let res2 = run(&mut c, &format!("PROFILE {q2}"));
    assert_eq!(common::rows::first_column_ints(&res2), vec![3, 1]);
    assert_eq!(res2.rows, run(&mut c, q2_oracle).rows);
    let r2 = tree_metric(plan(&res2), |m| m.reads.node_reads);
    assert!(r2 <= 2, "{q2}: {r2} node reads, wanted <= 2");

    // - id(n) IN [1, 3] ORDER BY id(n) LIMIT 2
    let q3 = "MATCH (n:N) WHERE id(n) IN [1, 3] RETURN id(n) AS x ORDER BY id(n) LIMIT 2";
    let q3_oracle =
        "MATCH (n:N) USING SCAN n:N WHERE id(n) IN [1, 3] RETURN id(n) AS x ORDER BY id(n) LIMIT 2";
    let res3 = run(&mut c, &format!("PROFILE {q3}"));
    assert_eq!(common::rows::first_column_ints(&res3), vec![1, 3]);
    assert_eq!(res3.rows, run(&mut c, q3_oracle).rows);
    let r3 = tree_metric(plan(&res3), |m| m.reads.node_reads);
    assert!(r3 <= 2, "{q3}: {r3} node reads, wanted <= 2");

    // 2. RANGE index small IN lists
    // - n.k IN [1, 4096] ORDER BY n.k LIMIT 2
    let q4 = "MATCH (n:N) WHERE n.k IN [1, 4096] RETURN n.k ORDER BY n.k LIMIT 2";
    let q4_oracle = "MATCH (n:PlainN) WHERE n.k IN [1, 4096] RETURN n.k ORDER BY n.k LIMIT 2";
    let res4 = run(&mut c, &format!("PROFILE {q4}"));
    assert_eq!(common::rows::first_column_ints(&res4), vec![1, 4096]);
    assert_eq!(res4.rows, run(&mut c, q4_oracle).rows);
    let r4 = tree_metric(plan(&res4), |m| m.reads.node_reads);
    assert!(r4 <= 2, "{q4}: {r4} node reads, wanted <= 2");

    // - n.k IN [1, 4096] ORDER BY n.k DESC LIMIT 2
    let q5 = "MATCH (n:N) WHERE n.k IN [1, 4096] RETURN n.k ORDER BY n.k DESC LIMIT 2";
    let q5_oracle = "MATCH (n:PlainN) WHERE n.k IN [1, 4096] RETURN n.k ORDER BY n.k DESC LIMIT 2";
    let res5 = run(&mut c, &format!("PROFILE {q5}"));
    assert_eq!(common::rows::first_column_ints(&res5), vec![4096, 1]);
    assert_eq!(res5.rows, run(&mut c, q5_oracle).rows);
    let r5 = tree_metric(plan(&res5), |m| m.reads.node_reads);
    assert!(r5 <= 2, "{q5}: {r5} node reads, wanted <= 2");

    // 3. Syntactic perturbations
    // - $param list for id(n)
    let q_param_id = "MATCH (n:N) WHERE id(n) IN $ids RETURN id(n) AS x ORDER BY id(n) LIMIT 2";
    let ids_param = params(&[(
        "ids",
        relate::Value::List(vec![int(4095), int(4093), int(4093)].into()),
    )]);
    let res_param_id = run_with_params(&mut c, &format!("PROFILE {q_param_id}"), ids_param.clone());
    assert_eq!(
        common::rows::first_column_ints(&res_param_id),
        vec![4093, 4095]
    );
    assert_eq!(
        res_param_id.rows,
        run_with_params(
            &mut c,
            &q1_oracle.replace("[4095, 4093, 4093]", "$ids"),
            ids_param
        )
        .rows
    );
    let r_pid = tree_metric(plan(&res_param_id), |m| m.reads.node_reads);
    assert!(r_pid <= 2, "$param id: {r_pid} node reads, wanted <= 2");

    // - $param list for n.k
    let q_param_k = "MATCH (n:N) WHERE n.k IN $ks RETURN n.k ORDER BY n.k LIMIT 2";
    let ks_param = params(&[("ks", relate::Value::List(vec![int(1), int(4096)].into()))]);
    let res_param_k = run_with_params(&mut c, &format!("PROFILE {q_param_k}"), ks_param.clone());
    assert_eq!(common::rows::first_column_ints(&res_param_k), vec![1, 4096]);
    assert_eq!(
        res_param_k.rows,
        run_with_params(&mut c, &q4_oracle.replace("[1, 4096]", "$ks"), ks_param).rows
    );
    let r_pk = tree_metric(plan(&res_param_k), |m| m.reads.node_reads);
    assert!(r_pk <= 2, "$param k: {r_pk} node reads, wanted <= 2");

    // - Inline WHERE
    let q_inline_k = "MATCH (n:N WHERE n.k IN [1, 4096]) RETURN n.k ORDER BY n.k LIMIT 2";
    let res_inline_k = run(&mut c, &format!("PROFILE {q_inline_k}"));
    assert_eq!(
        common::rows::first_column_ints(&res_inline_k),
        vec![1, 4096]
    );
    assert_eq!(
        res_inline_k.rows,
        run(
            &mut c,
            "MATCH (n:PlainN WHERE n.k IN [1, 4096]) RETURN n.k ORDER BY n.k LIMIT 2"
        )
        .rows
    );
    let r_ik = tree_metric(plan(&res_inline_k), |m| m.reads.node_reads);
    assert!(r_ik <= 2, "inline k: {r_ik} node reads, wanted <= 2");

    let q_inline_id = "MATCH (n:N WHERE id(n) IN [1, 3]) RETURN id(n) AS x ORDER BY id(n) LIMIT 2";
    let res_inline_id = run(&mut c, &format!("PROFILE {q_inline_id}"));
    assert_eq!(common::rows::first_column_ints(&res_inline_id), vec![1, 3]);
    assert_eq!(
        res_inline_id.rows,
        run(&mut c, "MATCH (n:N) USING SCAN n:N WHERE id(n) IN [1, 3] RETURN id(n) AS x ORDER BY id(n) LIMIT 2").rows
    );
    let r_iid = tree_metric(plan(&res_inline_id), |m| m.reads.node_reads);
    assert!(r_iid <= 2, "inline id: {r_iid} node reads, wanted <= 2");

    // - String IN list on string RANGE index
    let q_str = "MATCH (n:N) WHERE n.s IN ['val1', 'val4096'] RETURN n.s ORDER BY n.s LIMIT 2";
    let res_str = run(&mut c, &format!("PROFILE {q_str}"));
    assert_eq!(
        common::rows::first_column_strings(&res_str),
        vec!["val1".to_string(), "val4096".to_string()]
    );
    assert_eq!(
        res_str.rows,
        run(
            &mut c,
            "MATCH (n:PlainN) WHERE n.s IN ['val1', 'val4096'] RETURN n.s ORDER BY n.s LIMIT 2"
        )
        .rows
    );
    let r_str = tree_metric(plan(&res_str), |m| m.reads.node_reads);
    assert!(
        r_str <= 2,
        "string in list: {r_str} node reads, wanted <= 2"
    );

    let q_str_desc =
        "MATCH (n:N) WHERE n.s IN ['val1', 'val4096'] RETURN n.s ORDER BY n.s DESC LIMIT 2";
    let res_str_desc = run(&mut c, &format!("PROFILE {q_str_desc}"));
    assert_eq!(
        common::rows::first_column_strings(&res_str_desc),
        vec!["val4096".to_string(), "val1".to_string()]
    );
    assert_eq!(
        res_str_desc.rows,
        run(&mut c, "MATCH (n:PlainN) WHERE n.s IN ['val1', 'val4096'] RETURN n.s ORDER BY n.s DESC LIMIT 2").rows
    );
    let r_str_desc = tree_metric(plan(&res_str_desc), |m| m.reads.node_reads);
    assert!(
        r_str_desc <= 2,
        "string in list desc: {r_str_desc} node reads, wanted <= 2"
    );

    // 4. High-frequency control: n.k IN [0, 1] with 128 nodes each (256 postings > 32)
    // Stays on the ordered walk, reading only <= 2 nodes for LIMIT 2 (NOT 256!).
    run(&mut c, "CREATE RANGE INDEX dense_k FOR (n:Dense) ON (n.k)");
    run(
        &mut c,
        "UNWIND range(1, 128) AS i CREATE (:Dense {k: 0}), (:DensePlain {k: 0})",
    );
    run(
        &mut c,
        "UNWIND range(1, 128) AS i CREATE (:Dense {k: 1}), (:DensePlain {k: 1})",
    );
    let q_dense = "MATCH (n:Dense) WHERE n.k IN [0, 1] RETURN n.k ORDER BY n.k LIMIT 2";
    let q_dense_oracle = "MATCH (n:DensePlain) WHERE n.k IN [0, 1] RETURN n.k ORDER BY n.k LIMIT 2";
    let res_dense = run(&mut c, &format!("PROFILE {q_dense}"));
    assert_eq!(common::rows::first_column_ints(&res_dense), vec![0, 0]);
    assert_eq!(res_dense.rows, run(&mut c, q_dense_oracle).rows);
    let r_dense = tree_metric(plan(&res_dense), |m| m.reads.node_reads);
    assert!(
        r_dense <= 128,
        "high-frequency control: {r_dense} node reads, wanted <= 128 (ordered walk reads key 0 bucket, not all 256)"
    );
}

#[test]
fn selective_property_seeks_beat_id_walk_while_dense_ranges_keep_early_stop() {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE RANGE INDEX idx_k FOR (n:N) ON (n.k)");
    run(&mut c, "CREATE RANGE INDEX idx_s FOR (n:N) ON (n.s)");
    run(
        &mut c,
        "UNWIND range(0, 511) AS i CREATE (:N:Tag {k: 511 - i, s: CASE WHEN i >= 510 THEN 'zz_' + toString(i) ELSE 'aa_' + toString(i) END})",
    );

    // Selective comparison, mirrored comparison, empty range, equality, small IN,
    // prefix STARTS WITH, compound WHERE, inline WHERE, multi-label, and DESC order
    // all seek directly instead of walking all 512 nodes in ID order.
    for (q, expected, max_reads) in [
        (
            "PROFILE MATCH (n:N) WHERE n.k < 2 RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        (
            "PROFILE MATCH (n:N) WHERE 2 > n.k RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        (
            "PROFILE MATCH (n:N) WHERE n.k < 2 RETURN n.k AS x ORDER BY id(n) DESC LIMIT 2",
            vec![0, 1],
            2,
        ),
        (
            "PROFILE MATCH (n:N) WHERE n.k < 0 RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![],
            0,
        ),
        (
            "PROFILE MATCH (n:N) WHERE n.k = 0 RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![0],
            1,
        ),
        (
            "PROFILE MATCH (n:N) WHERE n.k IN [0, 1] RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        (
            "PROFILE MATCH (n:N) WHERE n.s STARTS WITH 'zz_' RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        (
            "PROFILE MATCH (n:N) WHERE n.k < 2 AND n.k >= 0 RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        (
            "PROFILE MATCH (n:N WHERE n.k < 2) RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        (
            "PROFILE MATCH (n:N:Tag) WHERE n.k < 2 RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![1, 0],
            2,
        ),
        // Dense range (> 64 matches): stays on the ID walk and stops within the first 64-node chunk.
        (
            "PROFILE MATCH (n:N) WHERE n.k >= 0 RETURN n.k AS x ORDER BY id(n) LIMIT 2",
            vec![511, 510],
            64,
        ),
    ] {
        let r = run(&mut c, q);
        assert_eq!(common::rows::first_column_ints(&r), expected, "{q}");
        let reads = tree_metric(plan(&r), |m| m.reads.node_reads);
        assert!(reads <= max_reads, "{q}: {reads} reads (max {max_reads})");
    }
}

#[test]
fn equality_folded_distinct_facet_page_reads_one_representative() {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE RANGE INDEX eq_facet_k FOR (n:N) ON (n.k)");
    run(
        &mut c,
        "UNWIND range(1, 1024) AS i CREATE (:N {i: i, k: i % 16}), (:NPlain {i: i, k: i % 16})",
    );

    // Folded equality (both operand orders and inline map) reads 1 representative.
    for q in [
        "MATCH (n:N) WHERE n.k = 5 RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
        "MATCH (n:N) WHERE 5 = n.k RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
        "MATCH (n:N {k: 5}) RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
    ] {
        let prof = run(&mut c, &format!("PROFILE {q}"));
        let oracle = run(&mut c, &q.replace(":N", ":NPlain"));
        assert_eq!(prof.rows, oracle.rows, "{q}");
        assert_eq!(common::rows::first_column_ints(&prof), vec![5], "{q}");
        let reads = tree_metric(plan(&prof), |m| m.reads.node_reads);
        assert!(reads <= 1, "{q}: expected <= 1 node read, got {reads}");
    }

    // Missing key returns 0 rows with 0 node reads.
    let missing = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k = 99 RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
    );
    assert!(missing.rows.is_empty());
    assert_eq!(tree_metric(plan(&missing), |m| m.reads.node_reads), 0);

    // Residual predicate on another property must decline and answer accurately.
    let residual = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k = 5 AND n.i > 900 RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
    );
    assert_eq!(common::rows::first_column_ints(&residual), vec![5]);
    assert!(
        tree_metric(plan(&residual), |m| m.reads.node_reads) > 1,
        "residual predicate must decline facet read"
    );

    // USING SCAN must decline the facet read.
    let forced = run(
        &mut c,
        "PROFILE MATCH (n:N) USING SCAN n:N WHERE n.k = 5 RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
    );
    assert_eq!(common::rows::first_column_ints(&forced), vec![5]);
    assert!(
        tree_metric(plan(&forced), |m| m.reads.node_reads) > 1,
        "USING SCAN must decline facet read"
    );

    // Deleted representative: deleting the first node of bucket k=5 still returns [5].
    run(&mut c, "MATCH (n:N) WHERE n.i = 5 DELETE n");
    let after_del = run(
        &mut c,
        "PROFILE MATCH (n:N) WHERE n.k = 5 RETURN DISTINCT n.k AS x ORDER BY x LIMIT 2",
    );
    assert_eq!(common::rows::first_column_ints(&after_del), vec![5]);
    assert!(tree_metric(plan(&after_del), |m| m.reads.node_reads) <= 2);
}
