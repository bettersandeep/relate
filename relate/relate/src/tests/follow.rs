//! WAL follow (ADR-0137): catch up from new frames, reload across a gap.

use std::fs;
use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};

use crate::test_opts::{count, following, latest_wal_segment, wait_count, writable};
use crate::{Database, Error, FollowGapPolicy, OpenOptions, Value};

#[test]
fn follow_applies_commits_and_keeps_an_open_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();

    let follower = Database::open_with(uri, following()).unwrap();
    assert_eq!(count(&follower, "Seed"), 1);
    let mut held = follower.connect().unwrap();
    held.begin().unwrap();

    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Later)")
        .unwrap();
    wait_count(&follower, "Later", 1);
    assert_eq!(
        held.query("MATCH (n:Later) RETURN count(n)").unwrap().rows[0][0],
        Value::Int(0)
    );
    held.rollback().unwrap();
}

#[test]
fn follow_caught_up_through_checkpoint_does_not_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Next)").unwrap();
    wait_count(&follower, "Next", 1);
    let reloads = follower.follow_reloads();
    writer.checkpoint().unwrap();
    thread::sleep(Duration::from_millis(200));
    assert_eq!(follower.follow_reloads(), reloads);
    assert_eq!(count(&follower, "Next"), 1);
}

#[test]
fn follow_behind_recycle_reloads_from_the_snapshot() {
    // The parked-gap scenario the shared helper walks, with no extra
    // writer-side state to carry: only the fresh-follower comparison below.
    let (dir, follower) = park_gap_and_reload(
        |_| {},
        |follower| {
            assert_eq!(count(follower, "Missed"), 0);
        },
    );
    let uri = dir.path().join("db");
    let fresh = Database::open_with(uri.to_str().unwrap(), following()).unwrap();
    assert_eq!(count(&fresh, "Missed"), count(&follower, "Missed"));
}

/// The parked-gap-reload scenario the carry test walks: open a writer with
/// one seeded checkpoint, let a follower catch up, park the follower, run
/// the writer's `write` plus a checkpoint while the follower sees nothing,
/// assert the follower still holds its stale state (`stale`), then resume it
/// and wait for the checkpoint-only `Missed` node — proof the reload
/// installed the snapshot. Returns the follower for the carried-state
/// assertion.
fn park_gap_and_reload(
    write: impl FnOnce(&Database),
    stale: impl FnOnce(&Database),
) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Seed", 1);

    follower.park_follow();
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Missed)")
        .unwrap();
    write(&writer);
    writer.checkpoint().unwrap();
    // The parked follower saw neither record, so the reload is the only path
    // that can carry the writer's state across.
    stale(&follower);

    follower.resume_follow();
    // `Missed` exists only in the checkpoint, so observing it proves the
    // reload installed the snapshot.
    wait_count(&follower, "Missed", 1);
    assert!(follower.follow_reloads() >= 1);
    assert!(
        !follower.needs_reopen(),
        "the default reload policy installs the snapshot itself"
    );
    (dir, follower)
}

fn yielding() -> OpenOptions {
    OpenOptions {
        follow_gap: FollowGapPolicy::Yield,
        ..following()
    }
}

#[test]
fn follow_gap_yield_does_not_reload_and_refuses_queries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, yielding()).unwrap();
    wait_count(&follower, "Seed", 1);
    let reloads = follower.follow_reloads();

    follower.park_follow();
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Missed)")
        .unwrap();
    writer.checkpoint().unwrap();
    assert_eq!(count(&follower, "Missed"), 0);
    follower.resume_follow();

    let start = Instant::now();
    while !follower.needs_reopen() {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "yield did not latch follow-gap"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(follower.follow_reloads(), reloads);
    let err = match follower.connect() {
        Err(err) => err,
        Ok(_) => panic!("a yielded follower still accepted a connection"),
    };
    match err {
        Error::ResourceLimit {
            name: Error::FOLLOW_GAP,
            retryable: true,
            ..
        } => {}
        other => panic!("expected retryable follow-gap, got {other}"),
    }
}

#[test]
fn follow_apply_failure_yields_without_reloading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, yielding()).unwrap();
    wait_count(&follower, "Seed", 1);
    let reloads = follower.follow_reloads();
    follower.park_follow();
    writer.connect().unwrap().execute("CREATE (:A)").unwrap();
    writer.connect().unwrap().execute("CREATE (:B)").unwrap();
    follower.fail_follow_apply_on(2);
    follower.resume_follow();

    let start = Instant::now();
    while !follower.needs_reopen() {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "a torn apply did not yield"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(follower.follow_reloads(), reloads);
    let err = match follower.connect() {
        Err(err) => err,
        Ok(_) => panic!("a yielded follower still accepted a connection"),
    };
    assert!(
        matches!(
            err,
            Error::ResourceLimit {
                name: Error::FOLLOW_GAP,
                retryable: true,
                ..
            }
        ),
        "{err}"
    );
}

/// A valid ontology document for the gap-reload test (the shape
/// `tests/ontology_store.rs` uses).
const ONTOLOGY_DOC: &str = concat!(
    "{\"schema\":\"https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json\",",
    "\"id\":\"twin\",\"version\":\"1\",\"name\":\"Twin\",",
    "\"nodes\":{\"Person\":{\"label\":\"Person\",\"properties\":{",
    "\"id\":{\"type\":\"STRING\",\"key\":true}}}},",
    "\"relationships\":{}}"
);

/// ADR-0120 §1: the checkpoint's ontology document is store-level durable
/// state, so the gap reload must install it — a follower parked across a
/// writer's `db.ontology.set` + checkpoint would otherwise serve the stale
/// (absent) document until the next such write. (A databases-catalog
/// sibling once pinned the same carry through an `ALTER DATABASE` to a
/// differing language; the one-version contract, ADR-0584, made that
/// divergence unobservable — the one admitted value equals the fixed
/// default — so this document carry is the pin.)
#[test]
fn follow_gap_reload_keeps_the_checkpoint_ontology_document() {
    let (_dir, follower) = park_gap_and_reload(
        |writer| {
            writer
                .commit_ontology_set(ONTOLOGY_DOC.to_string())
                .unwrap();
        },
        |follower| {
            assert_eq!(
                follower.ontology_document().unwrap(),
                None,
                "the parked follower must still hold the stale document"
            );
        },
    );
    assert_eq!(
        follower.ontology_document().unwrap(),
        Some(ONTOLOGY_DOC.to_string()),
        "the reload discarded the checkpoint's ontology document"
    );
}

#[test]
fn follow_truncation_reloads_without_trimming() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    writer.connect().unwrap().execute("CREATE (:Tail)").unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Tail", 1);
    follower.park_follow();
    writer.leak_without_checkpoint();

    let segment = latest_wal_segment(&path);
    let before = fs::metadata(&segment).unwrap().len();
    assert!(before > 8);
    let file = fs::OpenOptions::new().write(true).open(&segment).unwrap();
    file.set_len(relate_storage::MAGIC.len() as u64).unwrap();
    drop(file);
    let truncated = fs::metadata(&segment).unwrap().len();

    follower.resume_follow();
    wait_count(&follower, "Tail", 0);
    assert!(follower.follow_reloads() >= 1);
    assert_eq!(fs::metadata(&segment).unwrap().len(), truncated);
    let mut bytes = Vec::new();
    fs::File::open(&segment)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes.len() as u64, truncated);
}

#[test]
fn follow_pinned_snapshot_reports_reload_stall_then_catches_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Seed", 1);
    follower.park_follow();
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Missed)")
        .unwrap();
    writer.checkpoint().unwrap();
    let mut pinned = follower.connect().unwrap();
    pinned.begin().unwrap();
    follower.resume_follow();

    let start = Instant::now();
    let mut message = String::new();
    while start.elapsed() < Duration::from_secs(2) {
        match follower.connect() {
            Err(err) => {
                message = err.to_string();
                if message.contains("snapshot pin") {
                    break;
                }
            }
            Ok(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(
        message.contains("snapshot pin"),
        "stall was not reported: {message}"
    );
    pinned.rollback().unwrap();
    let start = Instant::now();
    while follower.connect().is_err() {
        if start.elapsed() > Duration::from_secs(2) {
            panic!("stall error was not cleared");
        }
        thread::sleep(Duration::from_millis(20));
    }
    wait_count(&follower, "Missed", 1);
}

#[test]
fn follow_trimmed_tail_reloads_instead_of_applying_regrowth() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    writer.connect().unwrap().execute("CREATE (:Tail)").unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Tail", 1);
    follower.park_follow();
    writer.leak_without_checkpoint();

    let segment = latest_wal_segment(&path);
    let mut bytes = fs::read(&segment).unwrap();
    let magic = relate_storage::MAGIC.len();
    assert!(bytes.len() > magic);
    bytes.truncate(magic + 4);
    fs::write(&segment, &bytes).unwrap();

    let writer = Database::open_with(uri, writable()).unwrap();
    assert_eq!(
        fs::metadata(&segment).unwrap().len(),
        magic as u64,
        "recovery must leave the trimmed segment at the intact prefix"
    );
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:After)")
        .unwrap();
    assert_eq!(
        fs::metadata(&segment).unwrap().len(),
        magic as u64,
        "appends after a trim must use a new segment"
    );

    follower.resume_follow();
    wait_count(&follower, "After", 1);
    assert_eq!(count(&follower, "Tail"), 0);
    assert!(follower.follow_reloads() >= 1);
}

#[test]
fn follow_apply_failure_stays_failed_when_reload_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Seed", 1);
    follower.park_follow();
    writer.connect().unwrap().execute("CREATE (:A)").unwrap();
    writer.connect().unwrap().execute("CREATE (:B)").unwrap();
    follower.fail_follow_apply_on(2);
    follower.fail_next_follow_reload();
    follower.resume_follow();

    let start = Instant::now();
    let mut message = String::new();
    while start.elapsed() < Duration::from_secs(2) {
        match follower.connect() {
            Err(err) => {
                message = err.to_string();
                if message.contains("injected follow reload failure") {
                    break;
                }
            }
            Ok(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
    assert!(
        message.contains("injected follow reload failure"),
        "connect returned {message}"
    );
    thread::sleep(Duration::from_millis(150));
    let again = match follower.connect() {
        Err(err) => err.to_string(),
        Ok(_) => panic!("follower recovered after a failed reload"),
    };
    assert!(
        again.contains("injected follow reload failure"),
        "follower recovered: {again}"
    );
    writer.connect().unwrap().execute("CREATE (:C)").unwrap();
    thread::sleep(Duration::from_millis(150));
    let still = match follower.connect() {
        Err(err) => err.to_string(),
        Ok(_) => panic!("follower applied after poison"),
    };
    assert!(
        still.contains("injected follow reload failure"),
        "follower applied after poison: {still}"
    );
}

/// One failed poll records the failure in the follow health state. The next
/// poll must still apply the pending frames and clear it, with no writer
/// checkpoint to force a reload. Before the fix the apply refused its own
/// stale error forever.
#[test]
fn follow_transient_poll_error_clears_on_the_next_apply() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Seed", 1);
    follower.park_follow();
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Later)")
        .unwrap();
    follower.fail_next_follow_poll();
    follower.resume_follow();

    let start = Instant::now();
    let mut saw_error = false;
    loop {
        // The error can land between `connect` and `query`; either call may
        // report it while the failed poll is the latest one.
        let outcome = follower
            .connect()
            .and_then(|mut conn| conn.query("MATCH (n:Later) RETURN count(n)"));
        match outcome {
            Err(err) => {
                assert!(
                    err.to_string().contains("injected follow poll failure"),
                    "{err}"
                );
                saw_error = true;
            }
            Ok(result) => {
                if result.rows[0][0] == Value::Int(1) {
                    break;
                }
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "follower did not apply after a transient poll error (error seen: {saw_error})"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(follower.follow_reloads(), 0);
    follower.connect().unwrap();
}

#[test]
fn follow_refuses_memory_and_bundle() {
    let err = match Database::open_with(
        ":memory:",
        OpenOptions {
            mode: crate::OpenMode::Follow,
            ..OpenOptions::default()
        },
    ) {
        Err(err) => err,
        Ok(_) => panic!("follow on :memory: opened"),
    };
    assert!(err.to_string().contains("native directory"), "{err}");

    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("g.rl");
    drop(Database::open(bundle.to_str().unwrap()).unwrap());
    let err = match Database::open_with(
        bundle.to_str().unwrap(),
        OpenOptions {
            mode: crate::OpenMode::Follow,
            ..OpenOptions::default()
        },
    ) {
        Err(err) => err,
        Ok(_) => panic!("follow on a bundle opened"),
    };
    assert!(err.to_string().contains("native directory"), "{err}");
}

/// A store with a committed schema (ADR-0649): the reload resolves it
/// under the follow thread's own read guard, which a stored transient
/// follow error does not refuse — the reload that clears that error
/// recovers instead of meeting it.
#[test]
fn a_reload_recovers_past_a_stored_follow_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("ontology.yaml"),
        concat!(
            "schema: https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json\n",
            "id: vault-schema\n",
            "version: \"1\"\n",
            "nodes:\n",
            "  person:\n",
            "    label: Person\n",
            "    properties:\n",
            "      title: { type: STRING, key: true }\n",
            "relationships: {}\n",
        ),
    )
    .unwrap();
    let uri = dir.path().to_str().unwrap();
    let markdown = |options: OpenOptions| OpenOptions {
        snapshot_codec: Some(relate_storage::SnapshotCodecKind::Markdown),
        ..options
    };
    let writer = Database::open_with(uri, markdown(writable())).unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, markdown(following())).unwrap();
    follower.park_follow();
    follower
        .inner
        .record_failure(Error::storage("a transient follow error"));
    crate::follow::reload(&follower.inner).expect("the reload recovers");
    follower.resume_follow();
}

#[test]
fn follow_newly_interned_rel_type_is_atomic_with_cached_plan() {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let query = "MATCH (p:Project {id: $project})-[:HAS_MEMORY]->(m:MemoryEntry)
                 OPTIONAL MATCH (m)-[:ABOUT]->(t:Topic)
                 OPTIONAL MATCH (m)-[:CONCERNS]->(c:Component)
                 OPTIONAL MATCH (m)-[:SUPERSEDES]->(previous:MemoryEntry)
                 RETURN p.generation AS generation, m.id AS id, m.lifecycleStatus AS status,
                        t.id AS topic, c.id AS component, previous.id AS previous
                 ORDER BY id LIMIT 100";

    for _ in 0..8 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let uri = path.to_str().unwrap();
        let writer = Database::open_with(uri, writable()).unwrap();
        let mut wconn = writer.connect().unwrap();
        wconn
            .execute(
                "CREATE (p:Project {id: 'fixture-primary', generation: 0})
                 CREATE (te:Topic {id: 'topic-even'}), (to:Topic {id: 'topic-odd'})
                 CREATE (ce:Component {id: 'component-even'}), (co:Component {id: 'component-odd'})
                 CREATE (v0:MemoryEntry {id: 'version-0', lifecycleStatus: 'active'})
                 CREATE (p)-[:HAS_MEMORY]->(v0)
                 CREATE (v0)-[:ABOUT]->(te)
                 CREATE (v0)-[:CONCERNS]->(ce)",
            )
            .unwrap();
        writer.checkpoint().unwrap();

        let follower = Arc::new(Database::open_with(uri, following()).unwrap());
        let mut params = BTreeMap::new();
        params.insert("project".into(), Value::String("fixture-primary".into()));

        let mut warmup = follower.connect().unwrap();
        let initial = warmup.query_with_params(query, params.clone()).unwrap();
        assert_eq!(initial.rows.len(), 1);
        assert_eq!(initial.rows[0][0], Value::Int(0));
        assert_eq!(initial.rows[0][5], Value::Null);

        let saw_gen1 = Arc::new(AtomicBool::new(false));
        let reader_db = Arc::clone(&follower);
        let reader_flag = Arc::clone(&saw_gen1);
        let reader_params = params.clone();
        let reader = thread::spawn(move || {
            let mut conn = reader_db.connect().unwrap();
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(3) {
                let res = conn
                    .query_with_params(query, reader_params.clone())
                    .unwrap();
                let gen = res.rows[0][0].clone();
                if gen == Value::Int(0) {
                    assert_eq!(res.rows.len(), 1);
                } else {
                    assert_eq!(gen, Value::Int(1));
                    assert_eq!(res.rows.len(), 2);
                    assert_eq!(res.rows[0][1], Value::String("version-0".into()));
                    assert_eq!(res.rows[0][2], Value::String("superseded".into()));
                    assert_eq!(res.rows[0][5], Value::Null);
                    assert_eq!(res.rows[1][1], Value::String("version-1".into()));
                    assert_eq!(res.rows[1][2], Value::String("active".into()));
                    assert_eq!(
                        res.rows[1][5],
                        Value::String("version-0".into()),
                        "generation 1 visible with null predecessor"
                    );
                    reader_flag.store(true, Ordering::Release);
                    return;
                }
            }
            panic!("follower never observed generation 1");
        });

        thread::sleep(Duration::from_millis(5));
        wconn.begin().unwrap();
        wconn
            .execute(
                "MATCH (p:Project {id: 'fixture-primary'})-[:HAS_MEMORY]->(v0:MemoryEntry {id: 'version-0'})
                 MATCH (to:Topic {id: 'topic-odd'}), (co:Component {id: 'component-odd'})
                 SET p.generation = 1, v0.lifecycleStatus = 'superseded'
                 CREATE (v1:MemoryEntry {id: 'version-1', lifecycleStatus: 'active'})
                 CREATE (p)-[:HAS_MEMORY]->(v1)
                 CREATE (v1)-[:ABOUT]->(to)
                 CREATE (v1)-[:CONCERNS]->(co)
                 CREATE (v1)-[:SUPERSEDES]->(v0)",
            )
            .unwrap();
        wconn.commit().unwrap();
        reader.join().unwrap();
        assert!(saw_gen1.load(Ordering::Acquire));
    }
}

#[test]
fn follow_gap_reload_between_admission_and_pin_replans_against_new_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer
        .connect()
        .unwrap()
        .execute("CREATE (:Alpha {name: 'a'}), (:Beta {name: 'b'})")
        .unwrap();
    writer.checkpoint().unwrap();

    let follower = Database::open_with(uri, following()).unwrap();
    let query = "MATCH (n:Alpha) RETURN n.name AS name ORDER BY name";
    let mut reader = follower.connect().unwrap();
    assert_eq!(
        reader.query(query).unwrap().rows,
        vec![vec![Value::String("a".into())]]
    );

    let out = reader
        .run_with_between_admit_and_pin(query, std::collections::BTreeMap::new(), || {
            follower.park_follow();
            writer
                .connect()
                .unwrap()
                .execute("CREATE (:Alpha {name: 'a2'}), (:Gamma {name: 'g'})")
                .unwrap();
            writer.checkpoint().unwrap();
            follower.resume_follow();
            wait_count(&follower, "Gamma", 1);
            assert!(follower.follow_reloads() >= 1);
        })
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Value::String("a".into())],
            vec![Value::String("a2".into())],
        ]
    );
}

/// The doc-hidden diagnostic probes (`vortex_store_attached`,
/// `declared_reverse_map_entries`) read the live engine through the
/// `GraphCell`; a follower reload replaces that engine under the exclusive
/// publication lock. Hammering both probes from reader threads across
/// several gap reloads must neither panic nor ever answer with anything but
/// the one value both engines agree on.
#[test]
fn diagnostic_probes_stay_consistent_across_follower_gap_reloads() {
    use relate_core::atomic64::AtomicU64;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    const READERS: usize = 3;
    const RELOADS: u64 = 3;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = path.to_str().unwrap();
    let writer = Database::open_with(uri, writable()).unwrap();
    writer.connect().unwrap().execute("CREATE (:Seed)").unwrap();
    writer.checkpoint().unwrap();
    let follower = Database::open_with(uri, following()).unwrap();
    wait_count(&follower, "Seed", 1);
    let entries = follower.declared_reverse_map_entries();
    let attached = follower.vortex_store_attached();

    let done = Arc::new(AtomicBool::new(false));
    let probes = Arc::new(AtomicU64::new(0));
    let start = Arc::new(Barrier::new(READERS + 1));
    thread::scope(|scope| {
        for _ in 0..READERS {
            let (follower, done, probes, start) = (&follower, &done, &probes, &start);
            scope.spawn(move || {
                start.wait();
                while !done.load(Ordering::Acquire) {
                    assert_eq!(follower.vortex_store_attached(), attached);
                    assert_eq!(follower.declared_reverse_map_entries(), entries);
                    probes.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        start.wait();
        for round in 1..=RELOADS {
            follower.park_follow();
            writer
                .connect()
                .unwrap()
                .execute("CREATE (:Missed)")
                .unwrap();
            writer.checkpoint().unwrap();
            follower.resume_follow();
            wait_count(&follower, "Missed", round as i64);
            assert!(follower.follow_reloads() >= round);
        }
        done.store(true, Ordering::Release);
    });
    assert!(probes.load(Ordering::Relaxed) > 0, "the probes never ran");
}
