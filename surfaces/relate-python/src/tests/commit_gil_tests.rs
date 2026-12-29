use super::*;
use relate::{DurabilityMode, OpenOptions, Result};
use relate_storage::{NativeVfs, Vfs, VfsFile, VfsMeta, VfsOpen};
use std::io::SeekFrom;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration as StdDuration;

struct GilProbe {
    entered: mpsc::Sender<()>,
    attached: mpsc::Receiver<()>,
}

// Pass through to a real on-disk store, intercepting only WAL append handles.
struct WalSyncVfs {
    inner: NativeVfs,
    probe: Arc<Mutex<Option<GilProbe>>>,
}

impl Vfs for WalSyncVfs {
    fn durable(&self) -> bool {
        self.inner.durable()
    }
    fn create_dir_all(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all(path)
    }
    fn create_dir_all_for_atomic(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all_for_atomic(path)
    }
    fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        self.inner.list_dir(path)
    }
    fn exists(&self, path: &str) -> Result<bool> {
        self.inner.exists(path)
    }
    fn metadata(&self, path: &str) -> Result<VfsMeta> {
        self.inner.metadata(path)
    }
    fn open(&self, path: &str, opts: VfsOpen) -> Result<Box<dyn VfsFile>> {
        let inner = self.inner.open(path, opts)?;
        if opts.is_log_writer() {
            Ok(Box::new(WalSyncFile {
                inner,
                probe: Arc::clone(&self.probe),
            }))
        } else {
            Ok(inner)
        }
    }
    fn remove_file(&self, path: &str) -> Result<()> {
        self.inner.remove_file(path)
    }
    fn remove_dir_all(&self, path: &str) -> Result<()> {
        self.inner.remove_dir_all(path)
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.inner.rename(from, to)
    }
    fn sync_dir(&self, path: &str) -> Result<()> {
        self.inner.sync_dir(path)
    }
    // The writer lease is the native store's; the wrapper must hand it on
    // so the fixture holds the same exclusive store a real open does.
    #[cfg(not(target_arch = "wasm32"))]
    fn take_writer_lease(&self) -> Option<relate_storage::WriterLease> {
        self.inner.take_writer_lease()
    }
}

struct WalSyncFile {
    inner: Box<dyn VfsFile>,
    probe: Arc<Mutex<Option<GilProbe>>>,
}

impl VfsFile for WalSyncFile {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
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
        let probe = self.probe.lock().unwrap().take();
        if let Some(probe) = probe {
            // Stall WAL sync until the witness attaches. On timeout the
            // receiver drops, so a late acknowledgement cannot succeed.
            probe
                .entered
                .send(())
                .expect("the witness thread outlives the WAL sync");
            let _ = probe.attached.recv_timeout(StdDuration::from_secs(10));
        }
        self.inner.durability_barrier()
    }
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
}

#[test]
fn commit_releases_gil_during_wal_sync() {
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Mutex::new(None));
    let vfs = Arc::new(WalSyncVfs {
        inner: NativeVfs::new(dir.path()),
        probe: Arc::clone(&probe),
    });
    let options = OpenOptions {
        checkpoint_interval: Some(StdDuration::ZERO),
        durability_mode: Some(DurabilityMode::Full),
        ..OpenOptions::default()
    };
    let db = with_py(|py| {
        let path = dir.path().to_str().unwrap().to_owned();
        let origin = Origin::Path {
            path,
            options: options.clone(),
        };
        let engine = Database::open_handles_off_gil(
            py,
            || RelateDatabase::open_vfs(vfs, options),
            RelateDatabase::connect,
        )
        .unwrap();
        let db = Database::from_engine_handles(engine, origin);
        db.begin_transaction(py, false).unwrap();
        db.execute(py, "CREATE (:N)", None, false).unwrap();
        Py::new(py, db).unwrap()
    });

    let (entered, wait_for_sync) = mpsc::channel();
    let (signal_attached, attached) = mpsc::sync_channel(0);
    let worker = thread::spawn(move || {
        wait_for_sync.recv().is_ok() && with_py(|_| signal_attached.send(()).is_ok())
    });
    *probe.lock().unwrap() = Some(GilProbe { entered, attached });
    let bookmark = with_py(|py| {
        db.bind(py)
            .call_method0("commit_transaction")?
            .extract::<Option<String>>()
    });
    // Disarm before dropping the database: teardown must not satisfy the probe.
    drop(probe.lock().unwrap().take());
    let attached_in_sync = worker.join().unwrap();
    with_py(|_| drop(db));
    assert!(bookmark.unwrap().is_some());
    assert!(
        attached_in_sync,
        "another thread could not acquire the GIL during WAL sync"
    );
}
