//! The eager clause boundary's visibility set (ADR-0793). One batch is
//! `BATCH_ROWS` rows, so every wrap statement below drives `N` rows
//! past a batch split, and every MERGE key wraps the whole input
//! (`x % N + 1`): the last row of batch 1 reads a key only batch 2
//! writes.

use super::batch_tail::BATCH_ROWS;
// `N`: every wrap statement's driving length, two rows past the batch
// bound, so the first batch ends before the keys its tail reads.
use super::test_support::{
    autocommit_int, batches_ledger, count_of, exec_autocommit, PAST_BATCH_ROWS as N, STREAMED_ROWS,
};
use crate::graph::Graph;
use crate::test_support::assert_pool_refusal;

/// The reported repro: the MERGE's batch-1 reach into CREATE's pending
/// batch 2 created a duplicate — `N + 1` nodes for `N` distinct keys,
/// and under a composite NODE KEY a constraint failure. The boundary
/// lands every CREATE batch first: one node per key, no failure.
#[test]
fn the_reported_create_then_merge_repro_yields_one_node_per_key() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE CONSTRAINT r_key FOR (n:R) REQUIRE (n.x, n.y) IS NODE KEY",
    )
    .unwrap();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:R {{x: x, y: 'k'}}) \
             MERGE (:R {{x: x % {N} + 1, y: 'k'}})"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:R) RETURN count(*) AS c").unwrap()),
        N as i64
    );
}

/// A row-mapping `WITH` between the write and the reader: the pass
/// projection streams as a mapped batch source over the write barrier,
/// so the boundary's predicate must see through the mapping layer —
/// a `WITH` that hides the barrier's pending writes would reintroduce
/// the exact divergence this suite pins (a duplicate boundary key
/// where the eager answer has none).
#[test]
fn a_row_mapping_with_between_write_and_reader_still_drains() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:M {{x: x}}) \
             WITH x AS y MERGE (:M {{x: y % {N} + 1}})"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:M) RETURN count(*) AS c").unwrap()),
        N as i64
    );
}

/// MERGE-then-MERGE: the node count self-heals through match-first,
/// but the `ON CREATE SET` effects diverge — the second MERGE's batch 1
/// reaches into the first's pending batch 2, creates that node itself,
/// and the first MERGE's row for it then matches instead of creating,
/// so its `ON CREATE SET` never fires. Eager, the first MERGE's
/// effects cover every node and the second's `ON CREATE SET` never
/// fires at all.
#[test]
fn merge_then_merge_on_create_effects_land_in_the_eager_order() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x \
             MERGE (a:L {{x: x}}) ON CREATE SET a.a = 1 \
             MERGE (b:L {{x: x % {N} + 1}}) ON CREATE SET b.b = 1"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:L) RETURN count(*) AS c").unwrap()),
        N as i64
    );
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:L {a: 1}) RETURN count(*) AS c").unwrap()),
        N as i64
    );
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:L {b: 1}) RETURN count(*) AS c").unwrap()),
        0
    );
}

/// SET-then-MERGE: the MERGE matched a property the SET had not
/// settled when its batch 1 ran — it created its own node for the key,
/// and the SET's batch 2 then settled the same key on the original
/// node. Eager, the settled property matches exactly one node.
#[test]
fn set_then_merge_matches_the_settled_property() {
    let g = Graph::default();
    let last = N - 1;
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (n:S {{x: x}}) SET n.k = x \
             MERGE (:S {{k: {last}}})"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:S) RETURN count(*) AS c").unwrap()),
        N as i64
    );
    assert_eq!(
        count_of(
            &exec_autocommit(
                &g,
                &format!("MATCH (n:S {{k: {last}}}) RETURN count(*) AS c")
            )
            .unwrap()
        ),
        1
    );
}

/// A FOREACH body's reader: the body MERGE read nodes the outer CREATE
/// had not written when the FOREACH's batch 1 ran. The boundary's walk
/// descends FOREACH bodies, so the CREATE settles first and the body's
/// MERGE matches instead of creating.
#[test]
fn a_foreach_body_reader_sees_the_whole_create() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:F {{x: x}}) \
             FOREACH (_ IN [1] | MERGE (:F {{x: x % {N} + 1}}))"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:F) RETURN count(*) AS c").unwrap()),
        N as i64
    );
}

/// A pass projection's graph-reading item: the COUNT subquery evaluates
/// per row as the projection streams, so without the boundary the rows
/// of batch 1 counted only batch 1's writes. Eager, every row counts
/// the whole CREATE — the min is the full population above the cut.
#[test]
fn a_pass_projection_count_subquery_sees_the_whole_create() {
    let g = Graph::default();
    let cut = BATCH_ROWS / 2;
    let result = exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:L {{x: x}}) \
             WITH count {{ MATCH (l:L) WHERE l.x > {cut} RETURN l }} AS c \
             RETURN min(c) AS m"
        ),
    )
    .unwrap();
    assert_eq!(count_of(&result), (N - cut) as i64);
}

/// The control: a MATCH after a write clause already drained its input
/// inside its own arm, so the boundary is behavior-neutral for it —
/// every CREATE node is visible, the full cross product.
#[test]
fn a_match_after_a_write_clause_sees_every_node() {
    let g = Graph::default();
    let result = exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:M {{x: x}}) \
             MATCH (m:M) RETURN count(*) AS c"
        ),
    )
    .unwrap();
    assert_eq!(count_of(&result), (N * N) as i64);
}

/// The streaming non-regression: a reader over a stream with no pending
/// writes keeps streaming — the UNWIND feed into MERGE is a plain
/// produced sequence, so the boundary never drains it and the whole
/// sixteen-batch input answers under a six-batch pool, one MERGE write
/// landing (the constant key matches from row 2). A drain here would
/// hold all sixteen batches and refuse.
#[test]
fn a_reader_over_a_stream_with_no_pending_writes_still_streams() {
    let mut ledger = batches_ledger(6, 1);
    let result = relate_core::tokens::with_installed_ledger(&mut ledger, || {
        let g = Graph::default();
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1, {STREAMED_ROWS}) AS i MERGE (:M {{i: 0}}) RETURN count(*) AS c"
            ),
        )
        .unwrap()
    });
    assert_eq!(count_of(&result), STREAMED_ROWS as i64);
}

/// The eager drain is a declared, charged breaker: a reader over
/// pending writes larger than the workspace pool refuses with the typed
/// resource-limit error — the drain's retained container bills every
/// row it holds, never a silent hold past the cap. The writer's one
/// constant-key MERGE keeps the writes' own charge out of the picture,
/// so the refusal reads the drain alone; the same statement streams on
/// main, where no boundary drains.
#[test]
fn a_reader_over_pending_writes_refuses_past_the_pool() {
    let mut ledger = batches_ledger(10, 1);
    let error = relate_core::tokens::with_installed_ledger(&mut ledger, || {
        let g = Graph::default();
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1, {STREAMED_ROWS}) AS x MERGE (:M {{x: 0}}) \
             MERGE (:M2 {{y: 0}}) RETURN count(*) AS c"
            ),
        )
        .err()
        .expect("the eager drain must refuse past the pool")
    });
    assert_pool_refusal(error);
}

/// One `:T {v: 0}` node — the single entity the conflict pins below drive
/// `N` rows over, so every batch writes and reads the same state.
fn one_t() -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:T {v: 0})").unwrap();
    g
}

/// The reported repro (ADR-0859): a `MERGE` whose key a following `SET`
/// rewrites re-created the node in every later batch — five nodes for
/// 5,000 rows. The `SET` conflicts with the `MERGE`'s pending pattern
/// read, so every `MERGE` batch lands before the first `SET` batch: one
/// node, matched by every row.
#[test]
fn a_merge_then_a_set_of_its_key_creates_one_node() {
    let g = Graph::default();
    assert_eq!(
        autocommit_int(
            &g,
            &format!(
                "UNWIND range(1, {N}) AS x MERGE (m:Zed {{name: 'Heat'}}) \
                 SET m.name = 'a' RETURN count(DISTINCT m) AS d"
            ),
        ),
        1
    );
    assert_eq!(autocommit_int(&g, "MATCH (z:Zed) RETURN count(*) AS c"), 1);
}

/// The same hazard through a `REMOVE` of the key, of the label, and
/// through a mapping `WITH` between the `MERGE` and the write.
#[test]
fn a_merge_then_a_remove_or_a_mapped_set_creates_one_node() {
    for (statement, check) in [
        (
            "MERGE (m:Y {name: 'h'}) REMOVE m.name",
            "MATCH (n:Y) RETURN count(*) AS c",
        ),
        (
            "MERGE (m:Q {k: 1}) REMOVE m:Q",
            "MATCH (n {k: 1}) RETURN count(*) AS c",
        ),
        (
            "MERGE (m:W {k: 1}) WITH m SET m.k = 2",
            "MATCH (n:W) RETURN count(*) AS c",
        ),
    ] {
        let g = Graph::default();
        exec_autocommit(&g, &format!("UNWIND range(1, {N}) AS x {statement}")).unwrap();
        assert_eq!(autocommit_int(&g, check), 1, "{statement}");
    }
}

/// Write after write: a second write of the same key — here only for the
/// first row — runs after every batch of the first, so its value is the
/// last one.
#[test]
fn a_second_set_of_one_key_lands_after_the_first() {
    let g = one_t();
    exec_autocommit(
        &g,
        &format!(
            "MATCH (t:T) UNWIND range(1, {N}) AS i SET t.v = i \
             FOREACH (_ IN CASE WHEN i = 1 THEN [1] ELSE [] END | SET t.v = -1)"
        ),
    )
    .unwrap();
    assert_eq!(autocommit_int(&g, "MATCH (t:T) RETURN t.v AS v"), -1);
}

/// Read after write: a `RETURN` reading the written key reads it after
/// every batch, so even the first row sees the last write.
#[test]
fn a_read_of_a_written_key_sees_every_batch() {
    let g = one_t();
    assert_eq!(
        autocommit_int(
            &g,
            &format!("MATCH (t:T) UNWIND range(1, {N}) AS i SET t.v = i RETURN t.v AS v LIMIT 1"),
        ),
        N as i64
    );
}

/// A returned entity (no property read, so no drain) is refreshed once
/// the feed is spent: the page streams, and the first row's node carries
/// the last batch's write.
#[test]
fn a_returned_entity_carries_every_batchs_writes() {
    let g = one_t();
    let result = exec_autocommit(
        &g,
        &format!("MATCH (t:T) UNWIND range(1, {N}) AS i SET t.v = i RETURN t LIMIT 1"),
    )
    .unwrap();
    let [row] = result.rows.as_slice() else {
        panic!("one row, got {:?}", result.rows);
    };
    let relate_core::Value::Node(node) = &row[0] else {
        panic!("a node, got {row:?}");
    };
    assert_eq!(
        node.properties().get("v"),
        Some(&relate_core::Value::Int(N as i64))
    );
}

/// A label read after a label write: a drained row's bound node is
/// re-read, so a row pulled in batch 1 sees the label batch 2 set.
#[test]
fn a_label_read_sees_a_label_a_later_batch_set() {
    let g = one_t();
    assert_eq!(
        autocommit_int(
            &g,
            &format!(
                "MATCH (t:T) UNWIND range(1, {N}) AS i \
                 FOREACH (_ IN CASE WHEN i = {N} THEN [1] ELSE [] END | SET t:Last) \
                 RETURN count(CASE WHEN t:Last THEN 1 END) AS c"
            ),
        ),
        N as i64
    );
}

/// Write after read: a pending read of the key — a `CREATE`'s property
/// value, an expanding `UNWIND`'s list — evaluates before any batch of
/// the `SET` that rewrites it.
#[test]
fn a_pending_read_of_a_key_runs_before_its_write() {
    let g = one_t();
    exec_autocommit(
        &g,
        &format!("MATCH (m:T) UNWIND range(1, {N}) AS i CREATE (:Log {{val: m.v}}) SET m.v = i"),
    )
    .unwrap();
    assert_eq!(
        autocommit_int(&g, "MATCH (l:Log) WHERE l.val <> 0 RETURN count(*) AS c"),
        0
    );
    let g = one_t();
    assert_eq!(
        autocommit_int(
            &g,
            &format!(
                "MATCH (m:T) UNWIND range(1, {N}) AS i UNWIND [m.v] AS old \
                 SET m.v = i RETURN max(old) AS o"
            ),
        ),
        0
    );
}

/// The streaming non-regression for writes that do not conflict: a
/// `MERGE` into a `SET` of a key it never matches on, and two `SET`s of
/// different keys, keep streaming — sixteen batches answer under a
/// ten-batch pool (two stacked barriers hold a few batches each) that a
/// drain overruns ([`a_conflicting_write_refuses_past_the_pool`]). Each
/// `SET` removes an absent key, so the writes themselves cost nothing and
/// the pool reads the stream alone.
#[test]
fn writes_of_disjoint_names_keep_streaming() {
    for statement in [
        format!(
            "UNWIND range(1, {STREAMED_ROWS}) AS i MERGE (n:P {{id: 0}}) \
             SET n.absent = null RETURN count(*) AS c"
        ),
        format!(
            "MATCH (t:T) UNWIND range(1, {STREAMED_ROWS}) AS i SET t.a = null \
             SET t.b = null RETURN count(*) AS c"
        ),
    ] {
        let g = one_t();
        let mut ledger = batches_ledger(10, 1);
        let result = relate_core::tokens::with_installed_ledger(&mut ledger, || {
            exec_autocommit(&g, &statement)
        });
        let result = result.unwrap_or_else(|error| panic!("{statement}: {error}"));
        assert_eq!(count_of(&result), STREAMED_ROWS as i64, "{statement}");
    }
}

/// The conflicting counterpart refuses under the same pool: the drain
/// is the declared, charged breaker, never a silent hold.
#[test]
fn a_conflicting_write_refuses_past_the_pool() {
    let g = Graph::default();
    let mut ledger = batches_ledger(10, 1);
    let error = relate_core::tokens::with_installed_ledger(&mut ledger, || {
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1, {STREAMED_ROWS}) AS i MERGE (n:P {{id: 0}}) \
             SET n.id = null RETURN count(*) AS c"
            ),
        )
        .err()
        .expect("the eager drain must refuse past the pool")
    });
    assert_pool_refusal(error);
}

/// A clause that reads nothing the writes touch takes the rows without a
/// boundary drain — a paging or grouping `WITH` lands them, an `UNWIND`
/// drains them in its own arm — and still settles the carried node once
/// the writes are spent: the label a later batch set is on the row.
#[test]
fn a_consumer_without_a_conflict_carries_the_state_every_batch_left() {
    for tail in [
        "WITH t LIMIT 1",
        "WITH t, count(*) AS c",
        "WITH *, count(*) AS c",
        "UNWIND [1] AS k",
    ] {
        let g = one_t();
        let result = exec_autocommit(
            &g,
            &format!(
                "MATCH (t:T) UNWIND range(1, {N}) AS i \
                 FOREACH (_ IN CASE WHEN i = {N} THEN [1] ELSE [] END | SET t:Last) \
                 {tail} RETURN t:Last AS l"
            ),
        )
        .unwrap();
        assert!(!result.rows.is_empty(), "{tail}");
        assert!(
            result
                .rows
                .iter()
                .all(|row| row == &[relate_core::Value::Bool(true)]),
            "{tail}: {:?}",
            result
                .rows
                .iter()
                .filter(|row| row[0] != relate_core::Value::Bool(true))
                .count()
        );
    }
}
