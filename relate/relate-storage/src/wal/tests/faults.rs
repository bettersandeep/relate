//! The fault-injection fixtures and their recovery tests: a VFS wrapper
//! that injects a partial frame write, an ambiguous barrier or a magic write
//! failure, and one that fails WAL reads. Split from the root test module so
//! neither file approaches the 1k-line boundary; the shared helpers stay
//! there and arrive through the glob.

use super::*;
use std::io::SeekFrom;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct AppendFaultVfs {
    inner: MemoryVfs,
    /// The next write of any file this VFS hands back fails after two bytes.
    fail_next_write: Arc<AtomicBool>,
    fail_barrier: Arc<AtomicBool>,
}
impl AppendFaultVfs {
    fn new() -> Self {
        Self {
            inner: MemoryVfs::new(),
            fail_next_write: Arc::new(AtomicBool::new(false)),
            fail_barrier: Arc::new(AtomicBool::new(false)),
        }
    }
}
struct AppendFaultFile {
    inner: Box<dyn VfsFile>,
    fail_next_write: Arc<AtomicBool>,
    fail_barrier: Arc<AtomicBool>,
}
impl VfsFile for AppendFaultFile {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            self.inner.write_all(&bytes[..bytes.len().min(2)])?;
            return Err(Error::io("injected partial frame write"));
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
        self.inner.sync_all()?;
        if self.fail_barrier.swap(false, Ordering::SeqCst) {
            return Err(Error::io("injected ambiguous barrier"));
        }
        Ok(())
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
}
impl Vfs for AppendFaultVfs {
    fn durable(&self) -> bool {
        true
    }
    fn create_dir_all(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all(path)
    }
    fn create_dir_all_for_atomic(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all(path)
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
        let file = self.inner.open(path, opts)?;
        if opts.write {
            Ok(Box::new(AppendFaultFile {
                inner: file,
                fail_next_write: Arc::clone(&self.fail_next_write),
                fail_barrier: Arc::clone(&self.fail_barrier),
            }))
        } else {
            Ok(file)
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
    fn sync_dir(&self, _path: &str) -> Result<()> {
        Ok(())
    }
}

#[test]
fn partial_append_and_ambiguous_barrier_recover_only_physical_prefix() {
    let assert_uncertain_outcome = |wal: &mut Wal, commit_ts: u64| {
        for error in [
            wal.append_record(commit_ts, &[]).unwrap_err(),
            wal.sync().unwrap_err(),
            wal.rotate().unwrap_err(),
            wal.recycle(1).unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("uncertain WAL outcome"),
                "{error}"
            );
        }
    };
    let vfs = Arc::new(AppendFaultVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    wal.append_commit(1, &[]).unwrap();
    let before = crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log").unwrap();
    vfs.fail_next_write.store(true, Ordering::SeqCst);
    assert!(wal
        .append_record(2, &[])
        .unwrap_err()
        .to_string()
        .contains("partial frame"));
    assert_eq!(wal.lsn, 1);
    let torn = crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log").unwrap();
    assert_uncertain_outcome(&mut wal, 2);
    assert_eq!(
        crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log").unwrap(),
        torn
    );
    assert_eq!(
        crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log")
            .unwrap()
            .len(),
        before.len() + 2
    );
    drop(wal);
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(wal.replay(0).unwrap().len(), 1);
    assert_eq!(
        crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log").unwrap(),
        before
    );
    wal.append_record(2, &[]).unwrap();
    vfs.fail_barrier.store(true, Ordering::SeqCst);
    assert!(wal
        .sync()
        .unwrap_err()
        .to_string()
        .contains("ambiguous barrier"));
    assert_uncertain_outcome(&mut wal, 3);
    drop(wal);
    let wal = Wal::open(vfs, "wal", 0).unwrap();
    assert_eq!(wal.replay(0).unwrap().len(), 2);
}

#[test]
fn failed_rotate_short_magic_recovers_only_verified_highest_segment() {
    let vfs = Arc::new(AppendFaultVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    wal.append_commit(1, &[]).unwrap();
    let previous = crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log").unwrap();
    vfs.fail_next_write.store(true, Ordering::SeqCst);
    assert!(wal
        .rotate()
        .unwrap_err()
        .to_string()
        .contains("partial frame"));
    assert_eq!(wal.active_seg_id(), Some(1));
    assert!(!wal.has_closed_segments());
    assert_eq!(
        crate::vfs::read_to_vec(&vfs.inner, "wal/00000002.log").unwrap(),
        &MAGIC[..2]
    );
    assert!(wal
        .append_commit(2, &[])
        .unwrap_err()
        .to_string()
        .contains("uncertain WAL outcome"));
    drop(wal);
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(
        crate::vfs::read_to_vec(&vfs.inner, "wal/00000001.log").unwrap(),
        previous
    );
    assert_eq!(wal.replay(0).unwrap().len(), 1);
    assert_eq!(wal.append_commit(2, &[]).unwrap(), 2);
    drop(wal);
    assert_eq!(
        Wal::open(vfs, "wal", 0).unwrap().replay(0).unwrap().len(),
        2
    );
}

struct ReadFaultVfs {
    inner: MemoryVfs,
    fail_on: Arc<AtomicUsize>,
    repair_chunks_only: bool,
    fail_rename: AtomicBool,
    fail_append_write_on: AtomicUsize,
    repair_reads: Arc<AtomicUsize>,
    repair_writes: Arc<AtomicUsize>,
    max_repair_write: Arc<AtomicUsize>,
    open_sources: Arc<AtomicUsize>,
}
impl ReadFaultVfs {
    fn new(fail_on: usize, repair_chunks_only: bool) -> Self {
        Self {
            inner: MemoryVfs::new(),
            fail_on: Arc::new(AtomicUsize::new(fail_on)),
            repair_chunks_only,
            fail_rename: AtomicBool::new(false),
            fail_append_write_on: AtomicUsize::new(usize::MAX),
            repair_reads: Arc::new(AtomicUsize::new(0)),
            repair_writes: Arc::new(AtomicUsize::new(0)),
            max_repair_write: Arc::new(AtomicUsize::new(0)),
            open_sources: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Clear every armed fault, leaving the fixture in its clean state.
    fn disarm(&self) {
        self.fail_on.store(usize::MAX, Ordering::Relaxed);
        self.fail_append_write_on
            .store(usize::MAX, Ordering::Relaxed);
        self.fail_rename.store(false, Ordering::Relaxed);
    }
}
struct ReadFaultFile {
    inner: Box<dyn VfsFile>,
    fail_on: Arc<AtomicUsize>,
    reads: usize,
    repair_chunks_only: bool,
    repair_reads: Arc<AtomicUsize>,
    open_sources: Arc<AtomicUsize>,
}
impl Drop for ReadFaultFile {
    fn drop(&mut self) {
        self.open_sources.fetch_sub(1, Ordering::Relaxed);
    }
}
struct RepairWriteFile {
    inner: Box<dyn VfsFile>,
    writes: Arc<AtomicUsize>,
    max_write: Arc<AtomicUsize>,
    fail_on: usize,
}
impl VfsFile for RepairWriteFile {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        let call = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_write.fetch_max(buf.len(), Ordering::Relaxed);
        if call == self.fail_on {
            return Err(Error::io("injected WAL copy write failure"));
        }
        self.inner.write_all(buf)
    }
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        self.inner.read_exact(buf)
    }
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.inner.seek(pos)
    }
    fn sync_all(&mut self) -> Result<()> {
        self.inner.sync_all()
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
}
impl VfsFile for ReadFaultFile {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.inner.write_all(buf)
    }
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        // In repair-chunks-only mode only 64 KiB reads count or fail.
        if self.repair_chunks_only && buf.len() != 64 * 1024 {
            return self.inner.read_exact(buf);
        }
        self.reads += 1;
        if self.repair_chunks_only {
            self.repair_reads.fetch_add(1, Ordering::Relaxed);
        }
        if self.reads == self.fail_on.load(Ordering::Relaxed) {
            return Err(Error::io("injected WAL read failure"));
        }
        self.inner.read_exact(buf)
    }
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.inner.seek(pos)
    }
    fn sync_all(&mut self) -> Result<()> {
        self.inner.sync_all()
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
}
impl Vfs for ReadFaultVfs {
    fn durable(&self) -> bool {
        self.inner.durable()
    }
    fn create_dir_all(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all(path)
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
        if opts.read && !opts.write {
            self.open_sources.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(ReadFaultFile {
                inner,
                fail_on: Arc::clone(&self.fail_on),
                reads: 0,
                repair_chunks_only: self.repair_chunks_only,
                repair_reads: Arc::clone(&self.repair_reads),
                open_sources: Arc::clone(&self.open_sources),
            }))
        } else if opts.create_new {
            Ok(Box::new(RepairWriteFile {
                inner,
                writes: Arc::clone(&self.repair_writes),
                max_write: Arc::clone(&self.max_repair_write),
                fail_on: self.fail_append_write_on.load(Ordering::Relaxed),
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
        assert_eq!(self.open_sources.load(Ordering::Relaxed), 0);
        if self.fail_rename.load(Ordering::Relaxed) {
            return Err(Error::io("injected WAL replacement failure"));
        }
        self.inner.rename(from, to)
    }
    fn sync_dir(&self, path: &str) -> Result<()> {
        self.inner.sync_dir(path)
    }
}

#[test]
fn wal_repair_streams_many_chunks_and_preserves_original_on_io_failure() {
    let vfs = Arc::new(ReadFaultVfs::new(usize::MAX, true));
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    append_n(&mut wal, 20_000); // Intact prefix spans many 64 KiB reads.
    drop(wal);
    let path = "wal/00000001.log";
    write_header(&vfs.inner, path, 12);
    let before = crate::vfs::read_to_vec(&vfs.inner, path).unwrap();

    let assert_open_fails = |needle: &str| {
        assert!(format!(
            "{}",
            Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0)
                .err()
                .unwrap()
        )
        .contains(needle));
        assert_eq!(crate::vfs::read_to_vec(&vfs.inner, path).unwrap(), before);
        assert_eq!(vfs.inner.list_dir("wal").unwrap(), ["00000001.log"]);
    };

    vfs.disarm();
    vfs.fail_on.store(5, Ordering::Relaxed);
    assert_open_fails("injected WAL read failure");

    vfs.disarm();
    vfs.fail_append_write_on.store(5, Ordering::Relaxed);
    vfs.repair_writes.store(0, Ordering::Relaxed);
    assert_open_fails("injected WAL copy write failure");

    vfs.disarm();
    vfs.fail_rename.store(true, Ordering::Relaxed);
    assert_open_fails("injected WAL replacement failure");

    vfs.disarm();
    vfs.repair_reads.store(0, Ordering::Relaxed);
    vfs.repair_writes.store(0, Ordering::Relaxed);
    vfs.max_repair_write.store(0, Ordering::Relaxed);
    let mut repaired = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    let writes = vfs.repair_writes.load(Ordering::Relaxed);
    assert!(
        writes > 8,
        "expected many bounded copy writes, got {writes}"
    );
    // Both `scan_seg` (buffered 64 KiB reads) and `replace_torn_tail`
    // (64 KiB streaming copy) read `writes - 1` full 64 KiB chunks.
    assert_eq!(vfs.repair_reads.load(Ordering::Relaxed), 2 * (writes - 1));
    assert_eq!(vfs.max_repair_write.load(Ordering::Relaxed), 64 * 1024);
    assert_eq!(
        vfs.inner.metadata(path).unwrap().len,
        before.len() as u64 - 8
    );
    assert_eq!(repaired.replay(0).unwrap().len(), 20_000);
    assert_eq!(repaired.append_commit(20_001, &[]).unwrap(), 20_001);
    drop(repaired);
    assert_eq!(
        Wal::open(vfs, "wal", 0).unwrap().replay(0).unwrap().len(),
        20_001
    );
}

#[test]
fn wal_magic_header_and_payload_read_errors_are_not_eof_or_torn_tail() {
    // Read 1 fails the initial magic/buffered read on a single-frame segment.
    let vfs = ReadFaultVfs::new(1, false);
    write_magic(&vfs.inner, "00000001.log", MAGIC, true).unwrap();
    write_frame(
        &vfs.inner,
        "00000001.log",
        br#"{"lsn":1,"commit_ts":1,"ops":[]}"#,
    );
    assert!(
        format!("{}", Wal::open(Arc::new(vfs), "", 0).err().unwrap())
            .contains("injected WAL read failure"),
        "read 1"
    );

    // Read 2 fails the second 64 KiB buffered refill mid-segment, which must
    // propagate as a read error rather than looking like EOF or a torn tail.
    let vfs = ReadFaultVfs::new(2, false);
    write_magic(&vfs.inner, "00000001.log", MAGIC, true).unwrap();
    for i in 1..=2_500u64 {
        let frame = format!(r#"{{"lsn":{i},"commit_ts":{i},"ops":[]}}"#);
        write_frame(&vfs.inner, "00000001.log", frame.as_bytes());
    }
    assert!(
        format!("{}", Wal::open(Arc::new(vfs), "", 0).err().unwrap())
            .contains("injected WAL read failure"),
        "read 2 (buffered refill)"
    );
    // A hinted read must not rescan from zero on a genuine read failure.
    let vfs = Arc::new(ReadFaultVfs::new(usize::MAX, false));
    let payload = br#"{"lsn":1,"commit_ts":1,"ops":[]}"#;
    write_magic(&vfs.inner, "00000001.log", MAGIC, true).unwrap();
    write_frame(&vfs.inner, "00000001.log", payload);
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "", 0).unwrap();
    assert_eq!(wal.records_after(0, 1).unwrap().len(), 1);
    // A read failure on the next frame is propagated even when the scan
    // begins at an otherwise valid cached offset.
    write_frame(
        &vfs.inner,
        "00000001.log",
        br#"{"lsn":2,"commit_ts":2,"ops":[]}"#,
    );
    wal.lsn = 2;
    for fail_on in 1..=2 {
        wal.set_page_hint(Some(super::WalCursor {
            lsn: 1,
            seg_id: 1,
            offset: MAGIC.len() as u64 + 8 + payload.len() as u64,
            commit_ts: 1,
        }));
        vfs.fail_on.store(fail_on, Ordering::Relaxed);
        let err = wal.records_after(1, 1).err().unwrap();
        assert!(
            format!("{err}").contains("injected WAL read failure"),
            "hinted fail_on {fail_on}"
        );
    }
}

/// A barrier failure on a closed segment poisons the WAL, so no later frame
/// can become durable above an unsynced earlier one.
#[test]
fn a_failed_closed_segment_barrier_poisons_the_wal() {
    let vfs = Arc::new(AppendFaultVfs::new());
    let mut wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    wal.append_record(1, &[]).unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(2, &[]).unwrap();
    vfs.fail_barrier.store(true, Ordering::SeqCst);
    let err = wal.sync().unwrap_err();
    assert!(err.to_string().contains("ambiguous barrier"), "{err}");
    let err = wal.append_record(3, &[]).unwrap_err();
    assert!(err.to_string().contains("uncertain WAL outcome"), "{err}");
}
