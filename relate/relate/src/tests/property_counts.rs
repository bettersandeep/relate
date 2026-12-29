//! ADR-0864: the engine's property counts through the real `Connection`.
//! A transaction's writes move them at commit and never before: a rolled-back
//! or conflicting transaction leaves them as they were, and after any
//! committed Cypher workload they equal a walk over the live rows.

use relate_engine_api::GlobalCounts;
use relate_model::EntityKind;

use crate::Database;

/// The counts the engine keeps, for both kinds.
fn counts(db: &Database) -> (GlobalCounts, GlobalCounts) {
    let read = db.inner.read_guard().unwrap();
    let graph: &relate_executor::Graph = db.inner.graph.get(&read);
    (
        graph.property_counts(EntityKind::Node),
        graph.property_counts(EntityKind::Relationship),
    )
}

/// The reference walk over every live row at the commit timestamp.
fn walked(db: &Database) -> (GlobalCounts, GlobalCounts) {
    let read = db.inner.read_guard().unwrap();
    let graph: &relate_executor::Graph = db.inner.graph.get(&read);
    let ts = graph.commit_ts();
    let (mut nodes, mut rels) = (GlobalCounts::default(), GlobalCounts::default());
    for id in graph.all_node_ids_at(ts) {
        if let Some(node) = graph.node_at(id, ts) {
            nodes.observe_row(node.properties().iter());
        }
    }
    for id in graph.all_rel_ids_at(ts) {
        if let Some(rel) = graph.rel_at(id, ts) {
            rels.observe_row(rel.properties().iter());
        }
    }
    (nodes, rels)
}

#[track_caller]
fn assert_equal_a_walk(db: &Database) {
    assert_eq!(counts(db), walked(db), "the counters drifted from a walk");
}

#[test]
fn committed_cypher_writes_keep_the_counts_equal_to_a_walk() {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query("UNWIND range(1, 50) AS i CREATE (:P {age: i, name: 'n' + toString(i)})")
        .unwrap();
    assert_equal_a_walk(&db);
    c.query("MATCH (p:P) WHERE p.age % 2 = 0 SET p.age = 'even', p.tag = [1]")
        .unwrap();
    assert_equal_a_walk(&db);
    c.query("MATCH (p:P) WHERE p.age = 3 REMOVE p.name")
        .unwrap();
    c.query("MATCH (a:P {name: 'n1'}), (b:P {name: 'n5'}) CREATE (a)-[:K {w: 1.5}]->(b)")
        .unwrap();
    c.query("MATCH ()-[k:K]->() SET k.w = 'heavy', k.x = 1")
        .unwrap();
    assert_equal_a_walk(&db);
    c.query("MATCH (p:P) WHERE p.age = 'even' DETACH DELETE p")
        .unwrap();
    assert_equal_a_walk(&db);
    let (nodes, _) = counts(&db);
    assert_eq!(nodes.rows, 25);
}

#[test]
fn a_rolled_back_transaction_leaves_the_counts_unchanged() {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query("UNWIND range(1, 10) AS i CREATE (:P {age: i})")
        .unwrap();
    let before = counts(&db);

    c.begin().unwrap();
    c.query("CREATE (:P {age: 'x', fresh: 1})").unwrap();
    c.query("MATCH (p:P {age: 1}) SET p.age = 'changed'")
        .unwrap();
    c.query("MATCH (p:P {age: 2}) DETACH DELETE p").unwrap();
    // The transaction reads its own writes, but nothing is published.
    assert_eq!(counts(&db), before, "uncommitted writes are not counted");
    c.rollback().unwrap();
    assert_eq!(
        counts(&db),
        before,
        "a rollback leaves the counters as they were"
    );
    assert_equal_a_walk(&db);

    c.begin().unwrap();
    c.query("MATCH (p:P {age: 3}) SET p.age = 'kept'").unwrap();
    c.commit().unwrap();
    assert_ne!(counts(&db), before);
    assert_equal_a_walk(&db);
}

#[test]
fn a_conflicting_transaction_leaves_the_counts_of_the_winner_only() {
    let db = Database::open(":memory:").unwrap();
    let mut setup = db.connect().unwrap();
    setup.query("CREATE (:P {age: 1})").unwrap();
    let mut a = db.connect().unwrap();
    let mut b = db.connect().unwrap();
    a.begin().unwrap();
    b.begin().unwrap();
    a.query("MATCH (p:P) SET p.age = 'a'").unwrap();
    b.query("MATCH (p:P) SET p.age = 'b', p.extra = 1").unwrap();
    a.commit().unwrap();
    let after_winner = counts(&db);
    assert!(
        b.commit().is_err(),
        "the second writer to the same node conflicts"
    );
    assert_eq!(counts(&db), after_winner, "the loser moved nothing");
    assert_equal_a_walk(&db);
    let (nodes, _) = counts(&db);
    assert!(!nodes.keys.contains_key("extra"));
}

/// A reopened store counts the rows it loads and the commits it replays: the
/// counters are never persisted, and equal a walk (and the live store's own
/// counters) after a reopen, with and without a checkpoint in between.
#[test]
fn a_reopened_store_recounts_its_checkpoint_and_its_wal_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let path = path.to_str().unwrap();
    let live = {
        let db = Database::open(path).unwrap();
        let mut c = db.connect().unwrap();
        c.query("UNWIND range(1, 40) AS i CREATE (:P {age: i, s: toString(i)})")
            .unwrap();
        c.query("MATCH (a:P {age: 1}), (b:P {age: 2}) CREATE (a)-[:K {w: 1}]->(b)")
            .unwrap();
        db.checkpoint().unwrap();
        // The tail past the checkpoint: replayed on the next open.
        c.query("MATCH (p:P) WHERE p.age > 30 SET p.age = 'late'")
            .unwrap();
        c.query("MATCH (p:P {age: 5}) DETACH DELETE p").unwrap();
        assert_equal_a_walk(&db);
        counts(&db)
    };
    let reopened = Database::open(path).unwrap();
    assert_equal_a_walk(&reopened);
    assert_eq!(
        counts(&reopened),
        live,
        "the reopened counts are the live ones"
    );
}
