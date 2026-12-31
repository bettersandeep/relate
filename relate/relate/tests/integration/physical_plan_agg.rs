//! S6 (ADR-1083) end-to-end differential and persistence tests for physical
//! aggregates: ID-ordered `min/max(id(n))`, indexed `min/max/count(n.k)`,
//! bounded range extrema, and `IndexGroupCount` with O(1) null-group count,
//! verified with `physical-plan` on vs off across WAL tails and checkpoint
//! reopens.

use std::collections::BTreeMap;

use crate::common;
use relate::{Database, OpenOptions, PreviewFeature, Value};
use tempfile::TempDir;

fn open_with_preview(dir: &std::path::Path, physical_on: bool) -> Database {
    let uri = dir.to_str().expect("utf8 path");
    let opts = if physical_on {
        common::fixtures::preview_options(&[PreviewFeature::PhysicalPlan])
    } else {
        OpenOptions::default()
    };
    Database::open_with(uri, opts).expect("open")
}

fn run_rows(db: &Database, q: &str, params: &BTreeMap<String, Value>) -> Vec<Vec<Value>> {
    let mut conn = db.connect().expect("connect");
    conn.query_with_params(q, params.clone()).expect(q).rows
}

fn sorted_rows(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by(|a, b| {
        for (x, y) in a.iter().zip(b.iter()) {
            let ord = x.order_by_cmp(y);
            if !ord.is_eq() {
                return ord;
            }
        }
        a.len().cmp(&b.len())
    });
    rows
}

fn assert_parity_suite(dir: &std::path::Path) {
    let mut params = BTreeMap::new();
    params.insert("lo".to_string(), Value::Int(10));
    params.insert("hi".to_string(), Value::Int(30));
    params.insert("s".to_string(), Value::Int(1));
    params.insert("l".to_string(), Value::Int(4));

    let queries: &[(&str, bool)] = &[
        ("MATCH (n:Item) RETURN min(id(n)) AS x", false),
        ("MATCH (n:Item) RETURN max(id(n)) AS x", false),
        ("MATCH (n) RETURN min(id(n)) AS x", false),
        ("MATCH (n) RETURN max(id(n)) AS x", false),
        (
            "MATCH (n:Item) WHERE n.k >= $lo RETURN min(id(n)) AS x",
            false,
        ),
        (
            "MATCH (n:Item) WHERE n.k <= $hi RETURN max(id(n)) AS x",
            false,
        ),
        ("MATCH (n:Item) RETURN min(n.k) AS lo", false),
        ("MATCH (n:Item) RETURN max(n.k) AS hi", false),
        ("MATCH (n:Item) RETURN count(n.k) AS c", false),
        (
            "MATCH (n:Item) RETURN min(n.k) AS lo, max(n.k) AS hi, count(n.k) AS c",
            false,
        ),
        (
            "MATCH (n:Item) WHERE n.k IS NOT NULL RETURN min(n.k), max(n.k)",
            false,
        ),
        (
            "MATCH (n:Item) WHERE NOT (n.k IS NULL) RETURN min(n.k), max(n.k)",
            false,
        ),
        (
            "MATCH (n:Item) WHERE n.k >= $lo AND n.k <= $hi RETURN min(n.k), max(n.k)",
            false,
        ),
        ("MATCH (n:Item) WHERE n.tag = 'even' RETURN min(n.k)", false),
        ("MATCH (n:Item) RETURN n.k, count(*)", true),
        ("MATCH (n:Item) RETURN count(n) AS c, n.k AS k", true),
        (
            "MATCH (n:Item) RETURN n.k AS k, count(*) AS c ORDER BY c DESC, k ASC SKIP $s LIMIT $l",
            false,
        ),
        (
            "MATCH (n:Item) USING SCAN n:Item RETURN n.k, count(*)",
            true,
        ),
        (
            "MATCH (n:Item) USING SCAN n:Item RETURN min(n.k), max(n.k), count(n.k)",
            false,
        ),
    ];

    let on_results: Vec<Vec<Vec<Value>>> = {
        let db_on = open_with_preview(dir, true);
        queries
            .iter()
            .map(|&(q, _)| run_rows(&db_on, q, &params))
            .collect()
    };
    let off_results: Vec<Vec<Vec<Value>>> = {
        let db_off = open_with_preview(dir, false);
        queries
            .iter()
            .map(|&(q, _)| run_rows(&db_off, q, &params))
            .collect()
    };
    for ((&(q, unordered), on), off) in queries.iter().zip(on_results).zip(off_results) {
        if unordered {
            assert_eq!(sorted_rows(on), sorted_rows(off), "mismatch on `{q}`");
        } else {
            assert_eq!(on, off, "mismatch on `{q}`");
        }
    }
}

#[test]
fn aggregates_answer_identically_across_checkpoint_and_wal_reopen() {
    let dir = TempDir::new().unwrap();
    let uri = dir.path().to_str().unwrap();
    {
        let db = Database::open(uri).unwrap();
        let mut c = db.connect().unwrap();
        c.query("CREATE RANGE INDEX item_k FOR (n:Item) ON (n.k)")
            .unwrap();
        c.query(
            "UNWIND range(1, 50) AS i CREATE (:Item {k: (i * 3) % 40, tag: CASE WHEN i % 2 = 0 THEN 'even' ELSE 'odd' END})",
        )
        .unwrap();
        c.query("UNWIND range(1, 8) AS i CREATE (:Item {tag: 'null'})")
            .unwrap();
        db.checkpoint().unwrap();
        // Leave a WAL tail past the checkpoint: inserts, overwrites, deletes.
        c.query("MATCH (n:Item) WHERE n.k = 3 SET n.k = 39")
            .unwrap();
        c.query("MATCH (n:Item) WHERE n.k = 6 DELETE n").unwrap();
        c.query("CREATE (:Item {k: 15, tag: 'even'}), (:Item {tag: 'null'})")
            .unwrap();
    }
    assert_parity_suite(dir.path());

    // Checkpoint again and reopen cleanly.
    {
        let db = Database::open(uri).unwrap();
        db.checkpoint().unwrap();
    }
    assert_parity_suite(dir.path());
}
