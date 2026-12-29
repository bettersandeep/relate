//! ADR-0114 Decision 2: `open_store` loads and validates the snapshot before
//! `Wal::open` may repair a torn tail. A store written by a newer Relate
//! (unsupported Parquet `format_version`, JSON `value_encoding`, or read-only
//! marker) fails open with every WAL segment byte and the WAL listing
//! untouched, however often the open is retried.

use super::*;
use relate_executor::Graph;

fn node(id: i64) -> relate_executor::RedoOp {
    relate_executor::RedoOp::CreateNode {
        id,
        labels: vec!["Person".into()].into(),
        properties: Default::default(),
    }
}

/// A checkpointed store whose active WAL segment holds one post-checkpoint
/// commit plus an incomplete final frame (a torn tail that recovery would
/// otherwise trim). Exercises MemoryVfs, NativeVfs and BundleVfs targets
/// unchanged.
fn checkpointed_store_with_torn_tail(target: &StoreTarget) {
    let (vfs, prefix) = target.wal_vfs();
    let mut wal = Wal::open(Arc::clone(&vfs), prefix, 0).unwrap();
    let graph = Graph::default();
    wal.append_commit(1, &[node(0)]).unwrap();
    graph.apply_redo(vec![node(0)], 1).unwrap();
    checkpoint_with_lsn(target, &graph, wal.lsn, None).unwrap();
    wal.append_commit(2, &[node(1)]).unwrap();
    drop(wal);
    // Fewer bytes than a frame header: an incomplete frame at physical EOF.
    let segment = crate::vfs::virt_join(prefix, "00000001.log");
    let mut file = vfs.open(&segment, vfs::VfsOpen::append_create()).unwrap();
    file.write_all(&[0xDE, 0xAD, 0xBE]).unwrap();
    file.sync_all().unwrap();
}

fn assert_failed_open_preserves_wal(target: &StoreTarget, message: &str) {
    let (vfs, prefix) = target.wal_vfs();
    let before = wal_dir_state(&*vfs, prefix);
    assert!(
        before.iter().any(|(name, _)| name == "00000001.log"),
        "test store must have an active WAL segment"
    );
    for _ in 0..2 {
        let err = open_store::<relate_executor::Graph>(target)
            .err()
            .expect("gated open must fail");
        assert!(matches!(err, Error::Storage(_)), "{err}");
        assert!(err.to_string().contains(message), "{err}");
        assert_eq!(
            wal_dir_state(&*vfs, prefix),
            before,
            "WAL must stay byte-identical"
        );
    }
}

fn json_stores(dir: &std::path::Path) -> Vec<StoreTarget> {
    vec![
        memory_store_with_codec(SnapshotCodecKind::Json).unwrap(),
        parse_uri_with_options(
            dir.join("json-native").to_str().unwrap(),
            None,
            Some(SnapshotCodecKind::Json),
        )
        .unwrap(),
        parse_uri_with_options(
            dir.join("json-bundle.rl").to_str().unwrap(),
            None,
            Some(SnapshotCodecKind::Json),
        )
        .unwrap(),
    ]
}

#[test]
fn json_value_encoding_gate_runs_before_wal_recovery() {
    let dir = tempfile::tempdir().unwrap();
    // The first marker past the registry's declared vocabulary (a new
    // marker never renumbers this test).
    let unreadable = crate::version::value_encoding::BYTES_VERSION + 1;
    for target in json_stores(dir.path()) {
        checkpointed_store_with_torn_tail(&target);
        rewrite_json_object(&target, "graph.json", |v| {
            v["value_encoding"] = serde_json::Value::from(unreadable);
        });
        assert_failed_open_preserves_wal(
            &target,
            &format!("unsupported graph value encoding: {unreadable}"),
        );
    }
}

#[test]
fn json_read_only_gate_runs_before_wal_recovery() {
    let dir = tempfile::tempdir().unwrap();
    for target in json_stores(dir.path()) {
        checkpointed_store_with_torn_tail(&target);
        rewrite_json_object(&target, "graph.json", |v| {
            v["read_only"] = serde_json::Value::from(true);
        });
        assert_failed_open_preserves_wal(&target, "read-only snapshot not supported");
    }
}

#[cfg(parquet_codec)]
fn parquet_stores(dir: &std::path::Path) -> Vec<StoreTarget> {
    vec![
        memory_store(),
        parse_uri(dir.join("parquet-native").to_str().unwrap()).unwrap(),
        parse_uri(dir.join("parquet-bundle.rl").to_str().unwrap()).unwrap(),
    ]
}

#[cfg(parquet_codec)]
fn rewrite_manifest_version(target: &StoreTarget, version: u32) {
    rewrite_json_object(target, "manifest.json", |value| {
        value["format_version"] = serde_json::Value::from(version);
    });
}

#[cfg(parquet_codec)]
#[test]
fn unreadable_parquet_versions_gate_before_wal_recovery() {
    // Every unreadable version — the first past the readable set and a
    // far one — fails the open at the gate, before WAL recovery runs.
    let dir = tempfile::tempdir().unwrap();
    for target in parquet_stores(dir.path()) {
        checkpointed_store_with_torn_tail(&target);
        let first_unreadable = crate::version::manifest::WIDE_ONTOLOGY_VERSION + 1;
        for version in [first_unreadable, 99] {
            rewrite_manifest_version(&target, version);
            assert_failed_open_preserves_wal(
                &target,
                &format!("unsupported snapshot version {version}"),
            );
        }
    }
}

#[test]
fn unsupported_snapshot_without_wal_never_creates_wal_dir() {
    let dir = tempfile::tempdir().unwrap();
    // The first marker past the registry's declared vocabulary — derived,
    // never hand-written beside its own expectation.
    let unreadable = crate::version::value_encoding::BYTES_VERSION + 1;
    let root = dir.path().join("db");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("graph.json"),
        format!(
            "{{\"value_encoding\":{unreadable},\"nodes\":[],\"relationships\":[],\"next_node_id\":0,\"next_rel_id\":0}}"
        ),
    )
    .unwrap();
    let wal = root.join("wal");
    // A bare target without the ownership lease: parse_uri would create the
    // WAL directory itself, which is exactly what this test must not mask.
    let target = crate::assemble_target(
        crate::StoreBacking {
            vfs: Arc::new(NativeVfs::new(&root)),
            wal_vfs: Arc::new(NativeVfs::new(&wal)),
            wal_prefix: String::new(),
            container: crate::StoreContainer::NativeDir(root.clone()),
            wal_native: Some(wal.clone()),
        },
        SnapshotCodecKind::Json,
    );
    let err = open_store::<relate_executor::Graph>(&target)
        .err()
        .expect("gated open must fail");
    assert!(matches!(err, Error::Storage(_)), "{err}");
    assert!(
        err.to_string()
            .contains(&format!("unsupported graph value encoding: {unreadable}")),
        "{err}"
    );
    assert!(!wal.exists(), "failed open must not create the WAL dir");
    assert!(!wal.join("00000001.log").exists());
}

#[test]
fn fresh_stores_open_and_write_wal_magic() {
    let memory = memory_store();
    open_store::<relate_executor::Graph>(&memory).unwrap();
    let segment = vfs::read_to_vec(&*memory.vfs, "wal/00000001.log").unwrap();
    assert!(segment.starts_with(MAGIC), ":memory: segment magic");

    let dir = tempfile::tempdir().unwrap();
    let native = parse_uri(dir.path().join("db").to_str().unwrap()).unwrap();
    open_store::<relate_executor::Graph>(&native).unwrap();
    let segment = std::fs::read(dir.path().join("db/wal/00000001.log")).unwrap();
    assert!(segment.starts_with(MAGIC), "native segment magic");

    let bundle_path = dir.path().join("fresh.rl");
    let bundle = parse_uri(bundle_path.to_str().unwrap()).unwrap();
    open_store::<relate_executor::Graph>(&bundle).unwrap();
    let segment = vfs::read_to_vec(&*bundle.vfs, "wal/00000001.log").unwrap();
    assert!(segment.starts_with(MAGIC), "bundle segment magic");
}

#[test]
fn caller_supplied_memory_vfs_opens_classic_codec_readonly_without_wal() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let target = StoreTarget::from_vfs_with_codec_opening(
        Arc::clone(&vfs),
        SnapshotCodecKind::Json,
        OpenMode::ReadOnly,
        None,
    )
    .unwrap();
    assert!(target.wal_is_memory());

    let (graph, wal) = open_store_readonly::<relate_executor::Graph>(&target).unwrap();
    assert_eq!(graph.live_node_count(), 0);
    assert_eq!(wal.lsn, 0);
    assert!(
        vfs.list_dir("").unwrap().is_empty(),
        "read-only classic open over MemoryVfs must not mutate the caller's VFS"
    );
}

/// A fully checkpointed store whose WAL has no segment (copied or restored
/// without the empty trailing one) opens read-only with its checkpointed
/// graph and creates nothing; a writable open recreates the segment.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn checkpointed_store_without_a_wal_segment_opens_readonly_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::new(dir.path().to_path_buf()));
    let target = StoreTarget::from_vfs_with_codec_opening(
        Arc::clone(&vfs),
        SnapshotCodecKind::Json,
        OpenMode::OpenOrCreate,
        None,
    )
    .unwrap();
    let (vfs_wal, prefix) = target.wal_vfs();
    let mut wal = Wal::open(Arc::clone(&vfs_wal), prefix, 0).unwrap();
    let graph = Graph::default();
    wal.append_commit(1, &[node(0)]).unwrap();
    graph.apply_redo(vec![node(0)], 1).unwrap();
    checkpoint_with_lsn(&target, &graph, wal.lsn, None).unwrap();
    drop(wal);
    for name in vfs_wal.list_dir(prefix).unwrap() {
        if name.ends_with(".log") {
            std::fs::remove_file(dir.path().join(prefix).join(&name)).unwrap();
        }
    }
    let before = wal_dir_state(&*vfs_wal, prefix);

    let ro = StoreTarget::from_vfs_with_codec_opening(
        Arc::clone(&vfs),
        SnapshotCodecKind::Json,
        OpenMode::ReadOnly,
        None,
    )
    .unwrap();
    let (graph, _wal) =
        open_store_readonly::<Graph>(&ro).expect("a checkpointed store opens read-only");
    assert_eq!(graph.live_node_count(), 1);
    assert_eq!(
        wal_dir_state(&*vfs_wal, prefix),
        before,
        "read-only open created a file"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn caller_supplied_durable_vfs_refuses_classic_codec_readonly_without_checkpoint_or_wal() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::new(dir.path().to_path_buf()));
    let target = StoreTarget::from_vfs_with_codec_opening(
        Arc::clone(&vfs),
        SnapshotCodecKind::Json,
        OpenMode::ReadOnly,
        None,
    )
    .unwrap();
    assert!(!target.wal_is_memory());

    let err = open_store_readonly::<relate_executor::Graph>(&target)
        .err()
        .expect(
            "durable classic VFS with neither checkpoint nor WAL still fails closed (ADR-0884 §2)",
        );
    assert!(
        err.to_string()
            .contains("read-only open requires an existing WAL"),
        "{err}"
    );
}
