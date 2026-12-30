//! The commit check (ADR-0837 §1): the codec judges the pending writes'
//! delta, and the host reads and guards only the files it names.

use std::sync::atomic::{AtomicUsize, Ordering};

use relate_core::tokens::WorkspaceCharge;
use relate_core::{CancelToken, Node, Relationship};
use relate_engine_api::RedoOp;

use super::*;
use crate::{FolderTouch, PendingWrites};

/// The pending writes over `ids`: the live nodes, every relationship at
/// them, and the ids the graph no longer holds.
fn writes(graph: &Graph, ids: &[i64]) -> (Vec<Node>, Vec<Relationship>, Vec<i64>) {
    let (live, deleted): (Vec<i64>, Vec<i64>) = ids
        .iter()
        .partition(|id| graph.node_at(**id, u64::MAX).is_some());
    let nodes = live
        .iter()
        .map(|id| graph.node_at(*id, u64::MAX).unwrap())
        .collect();
    let rels = graph
        .all_rel_ids_at(u64::MAX)
        .into_iter()
        .map(|id| graph.rel_at(id, u64::MAX).unwrap())
        .filter(|rel| live.contains(&rel.start) || live.contains(&rel.end))
        .collect();
    (nodes, rels, deleted)
}

fn check(target: &StoreTarget, graph: &Graph, ids: &[i64]) -> relate_core::Result<()> {
    let (nodes, rels, deleted) = writes(graph, ids);
    crate::check_folder_commit(
        target,
        &PendingWrites {
            nodes: &nodes,
            rels: &rels,
            deleted: &deleted,
        },
        &CancelToken::new(),
        &mut WorkspaceCharge::empty(),
    )
}

fn changed_on_disk(err: Error) {
    assert!(
        err.to_string().contains(
            "folder codec 'lines': the folder changed on disk while the database was open"
        ),
        "{err}"
    );
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn the_check_judges_the_delta_and_writes_nothing() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let tap = Tap::new(Arc::clone(&vfs));
    let codec = Arc::new(LineCodec::new());
    let target = on_vfs(tap.clone(), codec.clone());
    let graph = open(&target);
    crate::checkpoint(&target, &graph, None).unwrap();
    tap.take_published();
    tap.opened.clear();

    let ada = id_of(&graph, "Ada");
    check(&target, &graph, &[ada]).unwrap();
    let call = codec.checks().pop().unwrap();
    assert!(call.paths.is_empty() && call.files.is_empty());
    assert_eq!(call.delta.nodes.len(), 1);
    assert_eq!(call.delta.nodes[0].key.as_deref(), Some("ada"));
    assert_eq!(call.delta.rels.len(), 1, "the KNOWS at Ada");
    assert_eq!(
        call.delta
            .endpoints
            .iter()
            .map(|end| end.key.as_str())
            .collect::<Vec<_>>(),
        ["grace"]
    );
    assert!(
        tap.opened
            .reads_of("")
            .iter()
            .all(|path| !path.ends_with(".fake")),
        "no codec file is read: {:?}",
        tap.opened.reads_of("")
    );

    graph.begin_write().unwrap();
    graph.set_property_node(ada, "age", Value::Int(36)).unwrap();
    graph.commit_write();
    match check(&target, &graph, &[ada]).unwrap_err() {
        Error::CodecRefused { codec, error } => {
            assert_eq!(codec, "lines");
            assert_eq!(
                error.kind,
                relate_model::folder_codec::CodecErrorKind::Unsupported
            );
        }
        other => panic!("a typed refusal, got {other:?}"),
    }
    assert!(tap.take_published().is_empty(), "the check writes nothing");
    assert_eq!(text(&*vfs, "a.fake"), A);
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn a_deleted_node_reaches_the_codec_by_key() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let codec = Arc::new(LineCodec::new());
    let target = on_vfs(Arc::clone(&vfs), codec.clone());
    let graph = open(&target);
    let lin = id_of(&graph, "Lin");
    graph.begin_write().unwrap();
    graph.delete_node(lin, true).unwrap();
    graph.commit_write();
    let unkeyed = 9_999;
    check(&target, &graph, &[lin, unkeyed]).unwrap();
    let delta = codec.checks().pop().unwrap().delta;
    assert!(delta.nodes.is_empty());
    assert_eq!(
        delta
            .deleted
            .iter()
            .map(|node| (node.id, node.key.as_str()))
            .collect::<Vec<_>>(),
        [(lin, "lin")],
        "a node the folder never held carries no key and is left out"
    );
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn need_reads_and_guards_only_the_named_files() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let tap = Tap::new(Arc::clone(&vfs));
    let codec = Arc::new(LineCodec::new().needing(|_, asked| {
        asked
            .is_empty()
            .then(|| vec!["a.fake".to_string(), "absent.fake".to_string()])
    }));
    let target = on_vfs(tap.clone(), codec.clone());
    let graph = open(&target);
    crate::checkpoint(&target, &graph, None).unwrap();
    tap.opened.clear();

    let ada = id_of(&graph, "Ada");
    check(&target, &graph, &[ada]).unwrap();
    let calls = codec.checks();
    let last = calls.last().unwrap();
    assert_eq!(last.paths, ["a.fake", "absent.fake"]);
    assert_eq!(last.files, ["a.fake"], "an absent path carries no file");
    assert_eq!(tap.opened.read_opens("a.fake"), 1);
    assert_eq!(
        tap.opened.read_opens("sub/b.fake"),
        0,
        "an unnamed file stays unread"
    );

    atomic_write(&*vfs, "sub/b.fake", b"node grace Person Edited\n").unwrap();
    check(&target, &graph, &[ada]).expect("an edit to an unnamed file is not the check's");
    atomic_write(&*vfs, "a.fake", b"node ada Person Edited\n").unwrap();
    changed_on_disk(check(&target, &graph, &[ada]).unwrap_err());
}

/// ADR-0463: every file the check reads — the store's own and the ones
/// the codec names — grows the commit's workspace charge by its size, and
/// a budget too small for them refuses the check.
#[test]
fn the_check_charges_the_files_it_reads() {
    use relate_core::tokens::{with_installed_ledger, TokenLedger};
    use relate_test_support::peak_pool::FixedPool;

    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    atomic_write(&*vfs, "relate.yaml", b"version: 1\n").unwrap();
    let codec = Arc::new(
        LineCodec::new().needing(|_, asked| asked.is_empty().then(|| vec!["a.fake".to_string()])),
    );
    let target = on_vfs(Arc::clone(&vfs), codec);
    let graph = open(&target);
    crate::checkpoint(&target, &graph, None).unwrap();
    let (nodes, rels, deleted) = writes(&graph, &[id_of(&graph, "Ada")]);
    let pending = PendingWrites {
        nodes: &nodes,
        rels: &rels,
        deleted: &deleted,
    };
    let read = |path: &str| read_to_vec(&*vfs, path).unwrap().len() as u64;
    let files = read("relate.yaml") + read("a.fake");

    let pool = Arc::new(FixedPool::new(64 << 20));
    let mut ledger = TokenLedger::new(
        pool.capacity,
        0,
        std::sync::Arc::<relate_test_support::peak_pool::FixedPool>::clone(&pool),
    );
    with_installed_ledger(&mut ledger, || {
        let mut charge = WorkspaceCharge::empty();
        crate::check_folder_commit(&target, &pending, &CancelToken::new(), &mut charge).unwrap();
        assert_eq!(charge.bytes(), files, "each file read is charged its size");
        drop(charge);
    });

    let pool = Arc::new(FixedPool::new(files - 1));
    let mut ledger = TokenLedger::new(
        pool.capacity,
        0,
        std::sync::Arc::<relate_test_support::peak_pool::FixedPool>::clone(&pool),
    );
    with_installed_ledger(&mut ledger, || {
        let err = crate::check_folder_commit(
            &target,
            &pending,
            &CancelToken::new(),
            &mut WorkspaceCharge::empty(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::ResourceLimit { .. }), "{err:?}");
    });
}

#[test]
fn a_named_file_the_load_did_not_read_refuses() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let codec = Arc::new(
        LineCodec::new()
            .needing(|_, asked| asked.is_empty().then(|| vec!["late.fake".to_string()])),
    );
    let target = on_vfs(Arc::clone(&vfs), codec);
    let graph = open(&target);
    let ada = id_of(&graph, "Ada");
    check(&target, &graph, &[ada]).unwrap();
    atomic_write(&*vfs, "late.fake", b"node eve Person Eve\n").unwrap();
    let err = check(&target, &graph, &[ada]).unwrap_err();
    assert!(
        err.to_string().contains(
            "check: the codec needs 'late.fake', which the folder holds but the load did not read"
        ),
        "{err}"
    );
}

#[test]
fn a_store_file_edit_refuses_the_check() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    atomic_write(&*vfs, "relate.yaml", b"version: 1\n").unwrap();
    let target = on_vfs(Arc::clone(&vfs), lines());
    let graph = open(&target);
    let ada = id_of(&graph, "Ada");
    check(&target, &graph, &[ada]).unwrap();
    atomic_write(&*vfs, "relate.yaml", b"version: 1\npreview: []\n").unwrap();
    changed_on_disk(check(&target, &graph, &[ada]).unwrap_err());
    atomic_write(&*vfs, "relate.yaml", b"version: 1\n").unwrap();
    check(&target, &graph, &[ada]).unwrap();
    atomic_write(&*vfs, "ontology.yaml", b"id: late\n").unwrap();
    changed_on_disk(check(&target, &graph, &[ada]).unwrap_err());
}

#[test]
fn need_answers_outside_the_protocol_refuse() {
    let cases: [(&[&[&str]], &str); 5] = [
        (&[&[]], "check: the codec needed no path"),
        (
            &[&["a.fake"], &["a.fake"]],
            "check: the codec needed 'a.fake' again",
        ),
        (
            &[&["relate.yaml"]],
            "check: the needed path 'relate.yaml' is not a plain path inside the folder: it names \
             a store-reserved file",
        ),
        (
            &[&["../up.fake"]],
            "check: the needed path '../up.fake' is not a plain path inside the folder",
        ),
        (
            &[&["1.fake"], &["2.fake"], &["3.fake"], &["4.fake"]],
            "check: the codec still needed files after 4 calls",
        ),
    ];
    for (rounds, needle) in cases {
        let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
        seed(&*vfs);
        let calls = AtomicUsize::new(0);
        let codec = LineCodec::new().needing(move |_, _| {
            rounds
                .get(calls.fetch_add(1, Ordering::SeqCst))
                .map(|paths| paths.iter().map(|path| path.to_string()).collect())
        });
        let target = on_vfs(Arc::clone(&vfs), Arc::new(codec));
        let graph = open(&target);
        let err = check(&target, &graph, &[id_of(&graph, "Ada")]).unwrap_err();
        assert!(err.to_string().contains(needle), "{needle}: {err}");
    }
}

#[test]
fn the_check_stops_on_its_cancellation_while_the_folder_io_is_held() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let target = on_vfs(Arc::clone(&vfs), lines());
    let graph = open(&target);
    let (nodes, rels, deleted) = writes(&graph, &[id_of(&graph, "Ada")]);
    let pending = PendingWrites {
        nodes: &nodes,
        rels: &rels,
        deleted: &deleted,
    };
    let held = target.folder().unwrap().hold_io(None).unwrap();
    let token = CancelToken::new();
    let waiter = std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            crate::check_folder_commit(&target, &pending, &token, &mut WorkspaceCharge::empty())
        });
        token.cancel();
        waiter.join().unwrap()
    });
    assert!(matches!(waiter, Err(Error::Cancelled)), "{waiter:?}");
    drop(held);
    crate::check_folder_commit(
        &target,
        &pending,
        &CancelToken::new(),
        &mut WorkspaceCharge::empty(),
    )
    .expect("the released folder admits the commit");
}

#[test]
fn a_touch_names_every_node_a_commit_writes() {
    let ops = vec![
        RedoOp::CreateNode {
            id: 7,
            labels: Default::default(),
            properties: Default::default(),
        },
        RedoOp::CreateRel {
            id: 3,
            rel_type: "R".into(),
            start: 1,
            end: 2,
            properties: Default::default(),
        },
        RedoOp::DeleteRel { id: 4 },
        RedoOp::DeleteNode { id: 8 },
        RedoOp::OntologyDrop {
            database: "neo4j".into(),
        },
    ];
    let touch = FolderTouch::of(&ops, |id| (id == 4).then_some((5, 6))).unwrap();
    assert_eq!(
        touch.nodes().copied().collect::<Vec<_>>(),
        [1, 2, 5, 6, 7, 8]
    );
}

/// A relationship the ops create names its ends at its creation, so a
/// later write of it in the same ops never asks the state; one the state
/// does not hold refuses rather than dropping the nodes it touches.
#[test]
fn a_touch_refuses_a_relationship_it_cannot_place() {
    let created = RedoOp::CreateRel {
        id: 3,
        rel_type: "R".into(),
        start: 1,
        end: 2,
        properties: Default::default(),
    };
    let touch = FolderTouch::of(&[created, RedoOp::DeleteRel { id: 3 }], |_| None).unwrap();
    assert_eq!(touch.nodes().copied().collect::<Vec<_>>(), [1, 2]);
    let err = FolderTouch::of(&[RedoOp::DeleteRel { id: 4 }], |_| None).unwrap_err();
    assert!(
        err.to_string().contains("relationship 4 is written"),
        "{err}"
    );
}

#[test]
fn the_pending_set_records_and_prunes_at_checkpoint() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let target = on_vfs(Arc::clone(&vfs), lines());
    let graph = open(&target);
    let folder = target.folder().unwrap();
    let ada = id_of(&graph, "Ada");
    let ops = [RedoOp::DeleteNode { id: ada }];
    let touch = FolderTouch::of(&ops, |_| None).unwrap();
    folder.record(&touch, graph.commit_ts() + 1);
    assert_eq!(
        folder
            .pending_with(&FolderTouch::default())
            .into_iter()
            .collect::<Vec<_>>(),
        [ada]
    );
    crate::checkpoint(&target, &graph, None).unwrap();
    assert_eq!(
        folder.pending_with(&FolderTouch::default()).len(),
        1,
        "a write past the checkpoint's cut stays pending"
    );
    set_name(&graph, ada, "Augusta");
    crate::checkpoint(&target, &graph, None).unwrap();
    assert!(folder.pending_with(&FolderTouch::default()).is_empty());
}

/// A codec that panics in its check writes nothing: the folder's I/O is
/// released, not poisoned, and the next commit's check runs.
#[test]
fn a_panicking_check_leaves_later_checks_working() {
    use std::sync::atomic::AtomicBool;

    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    seed(&*vfs);
    let panicked = Arc::new(AtomicBool::new(false));
    let once = Arc::clone(&panicked);
    let codec = LineCodec::new().needing(move |_, _| {
        assert!(
            once.swap(true, Ordering::SeqCst),
            "the codec's first check panics"
        );
        None
    });
    let target = on_vfs(Arc::clone(&vfs), Arc::new(codec));
    let graph = open(&target);
    let ada = id_of(&graph, "Ada");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        check(&target, &graph, &[ada])
    }));
    assert!(outcome.is_err(), "the first check panicked");
    assert!(panicked.load(Ordering::SeqCst));
    check(&target, &graph, &[ada]).expect("a panicking check poisons nothing");
    crate::checkpoint(&target, &graph, None).expect("nor the checkpoint");
}
