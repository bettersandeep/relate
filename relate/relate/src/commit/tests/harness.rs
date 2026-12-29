//! Shared commit-test harness: the fault-injecting VFS wrapper and the
//! connection/commit helpers the themed test modules build on.

use super::super::*;
use crate::{Database, OpenOptions, Value};
use relate_storage::{Vfs, VfsFile, VfsMeta, VfsOpen, Wal};
use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

pub(super) struct FaultVfs {
    inner: Arc<dyn Vfs>,
    pub(super) short_write: Arc<AtomicBool>,
    pub(super) failed_barrier: Arc<AtomicBool>,
    pub(super) failed_rotate: Arc<AtomicBool>,
}

struct FaultFile {
    inner: Box<dyn VfsFile>,
    short_write: Arc<AtomicBool>,
    failed_barrier: Arc<AtomicBool>,
}

impl VfsFile for FaultFile {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        if self.short_write.swap(false, Ordering::SeqCst) {
            self.inner.write_all(&bytes[..2])?;
            return Err(Error::io("short WAL frame write"));
        }
        self.inner.write_all(bytes)
    }
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<()> {
        self.inner.read_exact(bytes)
    }
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.inner.seek(pos)
    }
    fn sync_all(&mut self) -> Result<()> {
        self.inner.sync_all()
    }
    fn durability_barrier(&mut self) -> Result<()> {
        self.inner.durability_barrier()?;
        if self.failed_barrier.swap(false, Ordering::SeqCst) {
            Err(Error::io("barrier failed after publication"))
        } else {
            Ok(())
        }
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
}

impl Vfs for FaultVfs {
    fn durable(&self) -> bool {
        self.inner.durable()
    }
    fn create_dir_all(&self, p: &str) -> Result<()> {
        self.inner.create_dir_all(p)
    }
    fn create_dir_all_for_atomic(&self, p: &str) -> Result<()> {
        self.inner.create_dir_all_for_atomic(p)
    }
    fn list_dir(&self, p: &str) -> Result<Vec<String>> {
        self.inner.list_dir(p)
    }
    fn exists(&self, p: &str) -> Result<bool> {
        self.inner.exists(p)
    }
    fn metadata(&self, p: &str) -> Result<VfsMeta> {
        self.inner.metadata(p)
    }
    fn open(&self, p: &str, opts: VfsOpen) -> Result<Box<dyn VfsFile>> {
        if opts.truncate && self.failed_rotate.swap(false, Ordering::SeqCst) {
            return Err(Error::io("injected new WAL segment failure"));
        }
        let inner = self.inner.open(p, opts)?;
        if opts.is_log_writer() {
            Ok(Box::new(FaultFile {
                inner,
                short_write: Arc::clone(&self.short_write),
                failed_barrier: Arc::clone(&self.failed_barrier),
            }))
        } else {
            Ok(inner)
        }
    }
    fn remove_file(&self, p: &str) -> Result<()> {
        self.inner.remove_file(p)
    }
    fn remove_dir_all(&self, p: &str) -> Result<()> {
        self.inner.remove_dir_all(p)
    }
    fn rename(&self, a: &str, b: &str) -> Result<()> {
        self.inner.rename(a, b)
    }
    fn sync_dir(&self, p: &str) -> Result<()> {
        self.inner.sync_dir(p)
    }
}

/// A `Connection` built by hand for tests that probe internals
/// (`shared` must stay alive while the connection is used).
pub(super) fn raw_connection(shared: &Arc<Shared>) -> crate::Connection {
    crate::connection::fresh(Arc::clone(shared), relate_core::ListedNamespace::Neo4j)
}

/// The number of racing sides the ADR-0439 race helpers drive.
pub(super) const SIDES: usize = 2;

/// The shared ADR-0439 race fixture: a fresh in-memory database already
/// carrying the `person_email` uniqueness constraint. Each race test seeds
/// its own nodes on top.
pub(super) fn person_email_db() -> Arc<Database> {
    let db = Arc::new(Database::open(":memory:").unwrap());
    db.connect()
        .unwrap()
        .query("CREATE CONSTRAINT person_email FOR (n:Person) REQUIRE n.email IS UNIQUE")
        .unwrap();
    db
}

/// One `MATCH … RETURN count(…)` scalar on a fresh connection.
pub(super) fn count(db: &Database, query: &str) -> i64 {
    let mut c = db.connect().unwrap();
    match c.query(query).unwrap().rows[0][0] {
        Value::Int(n) => n,
        _ => panic!("expected an integer count"),
    }
}

/// Every sample's `field` is positive — the timing tests' one spelling of
/// the all-samples assertion, never a per-field copy-paste. The field
/// name in the failure message is derived from the one `field` token
/// (never hand-echoed beside the accessor), and an empty sample set
/// fails loudly: a clock that never sampled proves nothing.
macro_rules! assert_all_samples {
    ($buf:expr, $why:expr, $field:ident) => {{
        let buf = $buf;
        assert!(
            !buf.samples.is_empty(),
            "{why}: the timing clock took at least one sample",
            why = $why
        );
        assert!(
            buf.samples.iter().all(|s| s.$field > 0),
            "{why}: every sample's {field} is positive",
            why = $why,
            field = stringify!($field)
        );
    }};
}
pub(super) use assert_all_samples;

/// Spawn `n` threads that all wait on one barrier, then each connects and
/// runs one `CREATE (:Person {name: 'p<i>'})`; joins with panic propagation.
pub(super) fn spawn_person_create_storm(db: &Arc<Database>, n: usize) {
    use std::sync::Barrier;
    let barrier = Arc::new(Barrier::new(n));
    let mut hs = Vec::new();
    for i in 0..n {
        let db = Arc::clone(db);
        let barrier = Arc::clone(&barrier);
        hs.push(std::thread::spawn(move || {
            barrier.wait();
            let mut c = db.connect().unwrap();
            c.query(&format!("CREATE (n:Person {{name: 'p{i}'}})"))
                .unwrap();
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
}

pub(super) fn install_fault_wal(shared: &Shared) -> Arc<FaultVfs> {
    let fault = Arc::new(FaultVfs {
        inner: shared.store.vfs(),
        short_write: Arc::new(AtomicBool::new(false)),
        failed_barrier: Arc::new(AtomicBool::new(false)),
        failed_rotate: Arc::new(AtomicBool::new(false)),
    });
    let wal = Wal::open(Arc::clone(&fault) as Arc<dyn Vfs>, "wal", 0).unwrap();
    *shared.wal.lock().unwrap() = wal;
    fault
}

pub(super) fn node_op(id: i64) -> RedoOp {
    RedoOp::CreateNode {
        id,
        labels: Arc::new(vec!["N".into()]),
        properties: relate_core::PropertyMap::share(BTreeMap::new()),
    }
}

pub(super) fn slot(
    id: i64,
    txn_id: u64,
    snapshot_ts: u64,
    waiter: &Arc<CommitWaiter>,
) -> CommitSlot {
    slot_with_ops(vec![node_op(id)], txn_id, snapshot_ts, waiter)
}

/// A slot carrying exactly `ops` — the one spelling of the slot's
/// construction policy (`slot` is its single-node-op case).
pub(super) fn slot_with_ops(
    ops: Vec<RedoOp>,
    txn_id: u64,
    snapshot_ts: u64,
    waiter: &Arc<CommitWaiter>,
) -> CommitSlot {
    CommitSlot::for_test(ops, txn_id, snapshot_ts, Arc::clone(waiter))
}

/// A batch position as a slot's node id: batches are a handful of slots, so
/// the conversion cannot fail, and a failure is a broken test, not a wrap.
pub(super) fn node_id(index: usize) -> i64 {
    i64::try_from(index).expect("a test batch index fits a node id")
}

/// A batch position as a commit timestamp / snapshot offset (see [`node_id`]).
pub(super) fn ordinal(index: usize) -> u64 {
    u64::try_from(index).expect("a test batch index fits a timestamp")
}

/// The probe-positioned bounded store of the once-per-group rung tests
/// (REL8-1785): commit `base_ops` on an unlimited probe, measure the one
/// true cost of `crossing` (a single-slot group), drop the probe, and
/// reopen a store bounded at the base plus the crossing plus half the
/// crossing's cost of slack — headroom for exactly one charge of the
/// crossed rung, never two. The returned store has `base_ops` committed.
pub(super) fn bounded_crossing_store(
    base_ops: Vec<RedoOp>,
    crossing: RedoOp,
) -> (Database, Arc<Shared>) {
    let probe = Database::open(":memory:").unwrap();
    let probe_shared = probe.shared();
    try_wal_commit(
        &probe_shared,
        0,
        1,
        AdmittedRedo::unchecked(base_ops.clone()),
        CommitTiming::default(),
        None,
    )
    .unwrap();
    let base = probe.memory_usage().unwrap().0;
    let waiter = CommitWaiter::new();
    flush_group(
        &probe_shared,
        vec![slot_with_ops(vec![crossing], 2, 1, &waiter)],
    )
    .unwrap();
    waiter.wait().unwrap();
    let cost = probe.memory_usage().unwrap().0 - base;
    drop(probe_shared);
    drop(probe);
    let limit = base + cost + cost / 2;
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            logical_graph_size_limit: Some(limit),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let shared = db.shared();
    try_wal_commit(
        &shared,
        0,
        1,
        AdmittedRedo::unchecked(base_ops),
        CommitTiming::default(),
        None,
    )
    .unwrap();
    (db, shared)
}

/// The two-slot batch of `Uncertain`-labelled creates the uncertain-WAL
/// fault tests flush, one waiter per slot.
pub(super) fn uncertain_batch(waiters: &[Arc<CommitWaiter>]) -> Vec<CommitSlot> {
    waiters
        .iter()
        .enumerate()
        .map(|(i, waiter)| {
            let op = RedoOp::CreateNode {
                id: node_id(i) + 1,
                labels: Arc::new(vec!["Uncertain".into()]),
                properties: relate_core::PropertyMap::share(BTreeMap::new()),
            };
            slot_with_ops(vec![op], ordinal(i) + 2, 1, waiter)
        })
        .collect()
}

pub(super) fn untimed_file_db(path: &str) -> Database {
    Database::open_with(
        path,
        OpenOptions {
            checkpoint_interval: Some(Duration::ZERO),
            ..OpenOptions::default()
        },
    )
    .unwrap()
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Phase {
    Sync,
    Apply,
    Rotate,
}
