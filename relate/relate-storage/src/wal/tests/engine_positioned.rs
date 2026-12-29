//! ADR-1076: the WAL writer positions its own writes. A VFS that misplaces
//! a kernel-positioned (`O_APPEND`) write once, as a file system with a stale
//! size does, cannot damage a segment, because no WAL write asks for the
//! end-of-file position; and the open refuses a segment whose length is not
//! the offset the log tracks.

use super::*;
use std::io::SeekFrom;
use std::sync::atomic::{AtomicBool, Ordering};

/// Wraps a [`MemoryVfs`]: while armed, the next frame (three writes) written
/// through an `append` handle lands at offset 0, 4, 8 of the file instead of
/// at its end — the placement recorded from a kernel whose cached size had
/// been reset. A handle that is not `append` is never misplaced.
struct StaleAppendVfs {
    inner: Arc<MemoryVfs>,
    armed: Arc<AtomicBool>,
}

/// The writes of one frame (checksum, length, payload) a stale size misplaces.
const MISPLACED_WRITES_PER_FRAME: u8 = 3;

/// Where an `append` handle's writes land: at the end, or misplaced.
enum Fault {
    Idle,
    Misplacing { left: u8, at: u64 },
}

struct StaleAppendFile {
    inner: Box<dyn VfsFile>,
    vfs: Arc<MemoryVfs>,
    path: String,
    armed: Arc<AtomicBool>,
    fault: Fault,
}

impl VfsFile for StaleAppendFile {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        if matches!(self.fault, Fault::Idle) && self.armed.swap(false, Ordering::SeqCst) {
            self.fault = Fault::Misplacing {
                left: MISPLACED_WRITES_PER_FRAME,
                at: 0,
            };
        }
        if let Fault::Misplacing { left, at } = self.fault {
            let mut other = self.vfs.open(&self.path, VfsOpen::read_write())?;
            other.seek(SeekFrom::Start(at))?;
            other.write_all(bytes)?;
            self.fault = if left > 1 {
                Fault::Misplacing {
                    left: left - 1,
                    at: at + u64::try_from(bytes.len()).expect("a write length fits u64"),
                }
            } else {
                Fault::Idle
            };
            return Ok(());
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
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
}

impl Vfs for StaleAppendVfs {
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
        let inner = self.inner.open(path, opts)?;
        if !opts.append {
            return Ok(inner);
        }
        Ok(Box::new(StaleAppendFile {
            inner,
            vfs: Arc::clone(&self.inner),
            path: path.to_string(),
            armed: Arc::clone(&self.armed),
            fault: Fault::Idle,
        }))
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

fn stale_wal() -> (Arc<StaleAppendVfs>, Wal) {
    let vfs = Arc::new(StaleAppendVfs {
        inner: Arc::new(MemoryVfs::new()),
        armed: Arc::new(AtomicBool::new(false)),
    });
    let wal = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    (vfs, wal)
}

#[test]
fn a_misplaced_kernel_append_cannot_damage_a_segment_the_wal_writes() {
    let (vfs, mut wal) = stale_wal();
    append_n(&mut wal, 3);
    vfs.armed.store(true, Ordering::SeqCst);
    append_n(&mut wal, 3);
    wal.sync().unwrap();
    drop(wal);
    let bytes = crate::vfs::read_to_vec(&*vfs.inner, "wal/00000001.log").unwrap();
    assert_eq!(&bytes[..8], MAGIC, "the segment keeps its magic");
    let reopened = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(reopened.replay(0).unwrap().len(), 6, "every frame replays");
}

#[test]
fn a_segment_rotated_while_a_kernel_append_would_misplace_keeps_its_magic() {
    let (vfs, mut wal) = stale_wal();
    append_n(&mut wal, 2);
    wal.rotate().unwrap();
    vfs.armed.store(true, Ordering::SeqCst);
    append_n(&mut wal, 2);
    wal.sync().unwrap();
    drop(wal);
    let bytes = crate::vfs::read_to_vec(&*vfs.inner, "wal/00000002.log").unwrap();
    assert_eq!(&bytes[..8], MAGIC);
    let reopened = Wal::open(Arc::clone(&vfs) as Arc<dyn Vfs>, "wal", 0).unwrap();
    assert_eq!(reopened.replay(0).unwrap().len(), 4);
}

#[test]
fn the_unfixed_append_open_would_have_misplaced_the_frame() {
    // The fixture itself: through `append_create` the armed fault does
    // misplace a frame, so the two tests above prove the WAL's open path,
    // not a fixture that never fires.
    let (vfs, mut wal) = stale_wal();
    append_n(&mut wal, 1);
    drop(wal);
    vfs.armed.store(true, Ordering::SeqCst);
    let mut file = vfs
        .open("wal/00000001.log", VfsOpen::append_create())
        .unwrap();
    file.write_all(&[7; 4]).unwrap();
    file.write_all(&[7; 4]).unwrap();
    file.write_all(&[7; 4]).unwrap();
    let bytes = crate::vfs::read_to_vec(&*vfs.inner, "wal/00000001.log").unwrap();
    assert_eq!(&bytes[..12], &[7; 12], "the magic was overwritten");
}

#[test]
fn opening_a_segment_refuses_a_length_other_than_the_tracked_offset() {
    let vfs = MemoryVfs::new();
    write_magic(&vfs, "00000001.log", MAGIC, true).unwrap();
    let short = open_positioned(&vfs, "00000001.log", 16)
        .err()
        .expect("a segment shorter than the tracked offset is refused");
    assert!(
        short.to_string().contains("is 8 bytes, not the 16"),
        "{short}"
    );
    let long = open_positioned(&vfs, "00000001.log", 4)
        .err()
        .expect("a segment longer than the tracked offset is refused");
    assert!(long.to_string().contains("is 8 bytes, not the 4"), "{long}");
    let mut file = open_positioned(&vfs, "00000001.log", 8).unwrap();
    file.write_all(&[1, 2, 3]).unwrap();
    assert_eq!(
        crate::vfs::read_to_vec(&vfs, "00000001.log").unwrap().len(),
        11
    );
}

#[test]
fn opening_a_missing_segment_is_an_error_not_a_new_empty_file() {
    let vfs = MemoryVfs::new();
    assert!(open_positioned(&vfs, "00000001.log", 0).is_err());
    assert!(
        !vfs.exists("00000001.log").unwrap(),
        "the refused open created nothing"
    );
}

#[test]
fn both_log_writer_opens_are_recognised_as_log_writers() {
    assert!(VfsOpen::append_create().is_log_writer());
    assert!(VfsOpen::write_existing().is_log_writer());
    for other in [
        VfsOpen::create_truncate(),
        VfsOpen::read_only(),
        VfsOpen::read_write(),
        VfsOpen::create_new(),
    ] {
        assert!(!other.is_log_writer());
    }
}

fn reopen_roundtrip(vfs: Arc<dyn Vfs>, prefix: &str) {
    let mut wal = Wal::open(Arc::clone(&vfs), prefix, 0).unwrap();
    append_n(&mut wal, 5);
    wal.rotate().unwrap();
    append_n(&mut wal, 5);
    wal.sync().unwrap();
    drop(wal);
    let mut wal = Wal::open(Arc::clone(&vfs), prefix, 0).unwrap();
    assert_eq!(wal.replay(0).unwrap().len(), 10);
    append_n(&mut wal, 1);
    wal.sync().unwrap();
    drop(wal);
    let wal = Wal::open(vfs, prefix, 5).unwrap();
    assert_eq!(
        wal.replay(5).unwrap().len(),
        6,
        "frames past the checkpoint"
    );
}

#[test]
fn wal_reopen_roundtrips_append_through_rotation_on_the_memory_vfs() {
    reopen_roundtrip(Arc::new(MemoryVfs::new()), "wal");
}

#[test]
fn wal_reopen_roundtrips_append_through_rotation_on_the_native_vfs() {
    let dir = tempfile::tempdir().unwrap();
    reopen_roundtrip(Arc::new(NativeVfs::new(dir.path())), "wal");
}
