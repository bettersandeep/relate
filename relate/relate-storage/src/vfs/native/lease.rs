//! Lease, locking, and identity half of the Native VFS (ADR-0072/0136).
//!
//! Everything that opens, locks, or verifies a host file by inode identity
//! lives here: the shared/exclusive marker locks behind open and reset, the
//! writer lease, and the one regular-file open primitive (ADR-0161) every
//! lock taker shares. The entry-shape classifiers
//! ([`native_entry_kind`](super::native_entry_kind)/[`plain_entry`](super::plain_entry)/
//! [`regular_handle`](super::regular_handle)) and the write-surface half
//! stay in `native.rs` — the lowest module every consumer shares
//! (the no-1k-line rule, LABS-311).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use crate::file_lock::LockMode;
use relate_core::file_identity::{self, nofollow};
use relate_core::{Error, Result};

use super::NativeVfs;
use super::{native_entry_kind, regular_handle, NativeEntryKind};

/// The marker read window: every marker read — this module's locked
/// admission reader and the marker adoption's lock-free torn probe —
/// reads at most this many bytes, so a corrupt marker can never make an
/// open read it whole; a role plus a tail is foreign, not a match.
pub(crate) const MARKER_READ_WINDOW: u64 = 128;

/// Keep both identities alive for every cloned Native VFS and WAL handle.
///
/// Writable opens also hold the exclusive `.relate.writer` lease
/// (ADR-0136, ADR-0738), the same [`crate::WriterLease`] a later `promote`
/// takes. Read-only opens leave `writer` empty. `Database::open` moves it onto
/// the engine handle so `demote` can drop it without closing the store.
pub(crate) struct NativeLease {
    writer: Mutex<Option<crate::WriterLease>>,
    root: File,
    wal: Option<File>,
}

impl NativeLease {
    pub(crate) fn new(root: File, wal: Option<File>, writer: Option<crate::WriterLease>) -> Self {
        Self {
            writer: Mutex::new(writer),
            root,
            wal,
        }
    }

    /// The locked root marker's owning handle — the `LeaseBuild`
    /// precedent: held for its lock, read through this accessor, never a
    /// crate-visible field. Production holds the lock for the handle's
    /// lifetime; the marker readers are tests (and future under-lease
    /// checks), so the accessor carries the same test-seam allowance
    /// [`Self::lock_regular_file`] does.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn root_file(&self) -> &File {
        &self.root
    }

    /// The locked WAL marker's owning handle; `None` when the WAL
    /// directory is the root.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn wal_file(&self) -> Option<&File> {
        self.wal.as_ref()
    }

    /// Hand the writer lease to the caller once. A second call is `None`.
    pub(crate) fn take_writer(&self) -> Option<crate::WriterLease> {
        self.writer
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
    }
}

// Temporary preflight locks need the same explicit unlock as long-lived
// leases: closing a descriptor alone can delay immediate reacquisition on macOS.
pub(crate) struct PreflightLease(File);

impl std::ops::Deref for PreflightLease {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for PreflightLease {
    fn drop(&mut self) {
        let _ = crate::file_lock::unlock(&self.0);
    }
}

impl Drop for NativeLease {
    fn drop(&mut self) {
        // An explicit unlock finishes the ownership handoff before the last
        // lease returns from Drop. On macOS, closing the descriptor alone can
        // leave a concurrent immediate reopen seeing EWOULDBLOCK briefly.
        // Release the writer lease first so a waiting writer can proceed once
        // the shared identity locks drop.
        drop(
            self.writer
                .get_mut()
                .unwrap_or_else(|err| err.into_inner())
                .take(),
        );
        for file in [self.wal.as_ref(), Some(&self.root)].into_iter().flatten() {
            let _ = crate::file_lock::unlock(file);
        }
    }
}

/// How [`NativeVfs::open_regular_file`] admits the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenAdmit {
    /// Open an existing regular file; never create.
    Existing,
    /// Create when missing; adopt the existing file otherwise.
    OpenOrCreate,
    /// Create exclusively (ADR-0161): an existing entry fails with a
    /// destination-already-exists storage error instead of being adopted.
    CreateExclusive,
}

/// The canonical directory a lock targets: refuse a non-directory with
/// the one refusal both directory lockers share.
fn ensure_directory(path: PathBuf) -> Result<PathBuf> {
    if !fs::metadata(&path)?.is_dir() {
        return Err(Error::storage(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok(path)
}

/// The refusal for a directory whose identity marker is gone: a root
/// that holds no store data yet is simply not a store (the typed
/// store-not-found), while a populated root is damaged — refused with
/// the repair the writable adopt-or-create open performs, never
/// reported as missing.
fn marker_missing_refusal(root: &Path, marker: &str) -> Result<Error> {
    Ok(
        match crate::native_ownership::root_holds_no_store_data(root)? {
            true => crate::store_not_found(root),
            false => Error::storage(format!(
                "store at {} holds store data but is missing its {marker} identity marker; \
             open it writable with create mode 'if_missing' to recreate the marker, \
             or restore it from a backup",
                root.display()
            )),
        },
    )
}

/// A failed open of an existing entry, arbitrated by one metadata
/// re-stat (the exclusive create's arbitration pattern, ADR-0161): an
/// entry that vanished between the resolution and the open is the typed
/// [`Error::StoreNotFound`] refusal — never a create — while a real I/O
/// failure (permissions, a non-regular entry) propagates unchanged. One
/// home for the directory lease and the bundle host.
pub(crate) fn existing_entry_or_not_found(
    error: Error,
    entry: &Path,
    reported: &Path,
    refusal: impl FnOnce(&Path) -> Result<Error>,
) -> Result<Error> {
    match fs::symlink_metadata(entry) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => refusal(reported),
        _ => Ok(error),
    }
}

impl NativeVfs {
    /// Take the exclusive identity lock on `path`'s `marker` (the
    /// admission half: reset and offline adoption). The marker filename
    /// comes from the policy owner — `native_ownership` — at the call
    /// site; this layer never hard-codes which file constitutes the
    /// identity mark.
    pub(crate) fn lock_directory(path: &Path, marker: &str) -> Result<(PathBuf, File)> {
        Self::lock_directory_mode(path, LockMode::Exclusive, marker)
    }

    /// Shared identity lock for a live opener (ADR-0136). Still creates a
    /// missing marker so a writable open can adopt the directory. Reset and
    /// adoption stay on [`Self::lock_directory`], which takes `LOCK_EX`.
    pub(crate) fn lock_directory_shared(path: &Path, marker: &str) -> Result<(PathBuf, File)> {
        Self::lock_directory_mode(path, LockMode::Shared, marker)
    }

    /// Shared identity lock on an existing directory's existing marker
    /// (ADR-0890): no directory and no marker is created — a missing
    /// root or marker is the typed store-not-found refusal, the same
    /// metadata arbitration the bundle host uses to separate a
    /// raced-away entry from a real I/O failure. The live opener's
    /// `LOCK_SH` identity shape of [`Self::lock_directory_shared`],
    /// minus the adopt-a-missing-directory half.
    pub(crate) fn lock_directory_existing(path: &Path, marker: &str) -> Result<(PathBuf, File)> {
        let path = match fs::canonicalize(path) {
            Ok(path) => path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(crate::store_not_found(path))
            }
            Err(e) => return Err(e.into()),
        };
        let path = ensure_directory(path)?;
        // The marker is joined onto the canonical directory, so the locked
        // inode is exactly the one `check_identity` re-verifies against the
        // canonical path the caller receives.
        let marker_path = path.join(marker);
        let file = match Self::lock_file(&marker_path, OpenAdmit::Existing, LockMode::Shared) {
            Ok(file) => file,
            Err(err) => {
                return Err(existing_entry_or_not_found(
                    err,
                    &marker_path,
                    &path,
                    |dir| marker_missing_refusal(dir, marker),
                )?)
            }
        };
        Ok((path, file))
    }

    fn lock_directory_mode(path: &Path, mode: LockMode, marker: &str) -> Result<(PathBuf, File)> {
        Self::create_private_dir_all(path)?;
        let path = ensure_directory(fs::canonicalize(path)?)?;
        // The marker is joined onto the canonical directory, so the locked
        // inode is exactly the one `check_identity` re-verifies against the
        // canonical path the caller receives.
        let file = Self::lock_file(&path.join(marker), OpenAdmit::OpenOrCreate, mode)?;
        Ok((path, file))
    }

    /// Shared lock on an existing marker, opened read-only. Does not create
    /// the file (ADR-0136).
    pub(crate) fn lock_existing_shared_readonly(path: &Path) -> Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        nofollow(&mut opts);
        let file = Self::open_checked_existing(path, &opts)?;
        lock_in_place(&file, LockMode::Shared, path)?;
        Ok(file)
    }

    /// A reset may rename a parent just as an opener creates its own marker.
    /// Refuse a handle that no longer names the path we intend to open.
    pub(crate) fn check_identity(file: &File, path: &Path) -> Result<()> {
        let current = fs::symlink_metadata(path)?;
        if file_identity::of_file(file)? != file_identity::of_path(path)?
            || native_entry_kind(&current) != NativeEntryKind::File
        {
            return Err(Error::storage(format!(
                "storage identity changed while opening {}",
                path.display()
            )));
        }
        Ok(())
    }

    /// Open an existing regular file without truncation or exclusively create it.
    /// Canonicalize supported aliases first; never open a symlink as the final
    /// lock target. The returned file itself owns the OS lock.
    /// Exclusive lock used by bundle preflight tests. Live opens go through
    /// [`Self::lock_directory`] / [`Self::lock_directory_shared`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn lock_regular_file(path: &Path) -> Result<File> {
        Self::lock_file(path, OpenAdmit::OpenOrCreate, LockMode::Exclusive)
    }

    /// Shared so role preflight does not contend with live openers, which
    /// all hold the identity marker shared (ADR-0136). Reset and adoption
    /// take their exclusive lease afterwards.
    pub(crate) fn lock_existing_regular_file(path: &Path) -> Result<PreflightLease> {
        Ok(PreflightLease(Self::lock_file(
            path,
            OpenAdmit::Existing,
            LockMode::Shared,
        )?))
    }

    /// Exclusive lock on the writer lease file beside an already-held
    /// shared identity lock (ADR-0136). Creates the file when it is
    /// missing. The lease filename comes from the policy owner —
    /// `native_ownership::take_writer_lease` — at the call site; this
    /// layer never hard-codes which file the writer lease locks.
    pub(crate) fn lock_writer_lease(dir: &Path, lease: &str) -> Result<File> {
        Self::lock_file(
            &dir.join(lease),
            OpenAdmit::OpenOrCreate,
            LockMode::Exclusive,
        )
    }

    /// Exclusive lock on an existing lease file, never creating it
    /// (ADR-0738): the marker adoption's guard locks the legacy writer
    /// lease exactly when a pre-rename writer still holds it — a missing
    /// file needs no guard, and creating the legacy spelling is what
    /// the adoption exists to remove. Contention is
    /// [`Error::Locked`](relate_core::Error::Locked), the same typed
    /// refusal a second writable open reports. The held lock is the
    /// module's own unlock-on-drop guard — the same temporary-lease
    /// shape `lock_existing_regular_file` returns.
    pub(crate) fn lock_existing_writer_lease(dir: &Path, lease: &str) -> Result<PreflightLease> {
        Ok(PreflightLease(Self::lock_file(
            &dir.join(lease),
            OpenAdmit::Existing,
            LockMode::Exclusive,
        )?))
    }

    fn lock_file(path: &Path, admit: OpenAdmit, mode: LockMode) -> Result<File> {
        take_lock(Self::open_regular_file(path, admit)?, mode, path)
    }

    /// Write `bytes` while `file` holds `LOCK_SH` (ADR-0136).
    ///
    /// A Windows shared `LockFileEx` rejects `WriteFile` on every handle,
    /// including the owner. The write takes a brief exclusive lock and then
    /// restores the shared one. Unix `flock` lets the owner write under
    /// `LOCK_SH`. The write result surfaces only after the shared lock is
    /// back: an early return would hand the lease owner's handle back still
    /// holding the exclusive upgrade.
    pub(crate) fn write_under_shared_lock(file: &File, path: &Path, bytes: &[u8]) -> Result<()> {
        // `path` names the lease only for the Windows lock transition.
        #[cfg(not(windows))]
        {
            let _ = path;
            (&*file).write_all(bytes).and_then(|_| file.sync_all())?;
            Ok(())
        }
        #[cfg(windows)]
        {
            with_exclusive_upgrade(file, path, |file| {
                // `(&*file)` — a fresh `&File` temporary, mutable for the
                // std `impl Write for &File` — the same spelling the Unix
                // arm's write uses; the borrowed `file` itself is not.
                (&*file).write_all(bytes).and_then(|_| file.sync_all())
            })
        }
    }

    /// Replace a non-empty marker's bytes while `file` holds `LOCK_SH`
    /// (ADR-0738): the retype writes a shorter byte string over a longer
    /// one, so the file is truncated to the new length *inside* the same
    /// Windows lock transition [`Self::write_under_shared_lock`] uses —
    /// a shared-locked handle rejects `SetEndOfFile` on Windows just as
    /// it rejects `WriteFile`, so the truncate cannot run beside the
    /// helper, before it. The open path's role writes only ever target
    /// empty markers, so no existing primitive rewrites a non-empty one.
    pub(crate) fn retype_under_shared_lock(file: &File, path: &Path, bytes: &[u8]) -> Result<()> {
        #[cfg(not(windows))]
        {
            let _ = path;
            file.set_len(0)?;
            Self::write_under_shared_lock(file, path, bytes)
        }
        #[cfg(windows)]
        {
            swap_lock(file, LockMode::Shared, LockMode::Exclusive, path)?;
            let retype = file
                .set_len(0)
                .and_then(|_| (&*file).write_all(bytes))
                .and_then(|_| file.sync_all());
            swap_lock(file, LockMode::Exclusive, LockMode::Shared, path)?;
            Self::check_identity(file, path)?;
            retype?;
            Ok(())
        }
    }

    pub(crate) fn read_locked_marker(file: &File, path: &Path) -> Result<Vec<u8>> {
        Self::check_identity(file, path)?;
        let mut handle = file;
        handle.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        handle.take(MARKER_READ_WINDOW).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Open or create `path` as a regular file under `admit`. The
    /// created-vs-adopted distinction lives in this one open primitive:
    /// every caller shares the same `OpenOptions` (read+write, nofollow,
    /// 0600) and the same `AlreadyExists` dispatch instead of carrying a
    /// parallel copy (ADR-0161). The returned file itself owns any OS lock
    /// the caller takes on it.
    pub(crate) fn open_regular_file(path: &Path, admit: OpenAdmit) -> Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        nofollow(&mut opts);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = match admit {
            OpenAdmit::Existing => Self::open_existing_regular(path)?,
            OpenAdmit::OpenOrCreate => match opts.open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Self::open_existing_regular(path)?
                }
                Err(e) => return Err(e.into()),
            },
            // An exclusive create adopts nothing: any `create_new` failure
            // is arbitrated by `symlink_metadata` — if ANYTHING occupies the
            // path (file, directory, or symlink, dangling included; a symlink
            // raced into the create window is one `nofollow`+`create_new`
            // never follows), the refusal is destination-already-exists.
            // Only a genuinely absent path propagates the original I/O error
            // (permissions, a `NotADirectory` parent, …). Matching on
            // `ErrorKind` alone is not portable: Windows fails `create_new`
            // over a directory with `AccessDenied`, not `IsADirectory`, and a
            // generic I/O error here would let publish cleanup
            // `remove_dir_all` a directory this run never created (ADR-0161).
            OpenAdmit::CreateExclusive => match opts.open(path) {
                Ok(file) => file,
                Err(e) => {
                    if fs::symlink_metadata(path).is_ok() {
                        return Err(crate::destination_exists(path));
                    }
                    return Err(e.into());
                }
            },
        };
        regular_handle(&file, path)?;
        Ok(file)
    }

    fn open_existing_regular(path: &Path) -> Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        nofollow(&mut opts);
        Self::open_checked_existing(path, &opts)
    }

    /// Open an existing regular file after refusing a final-component
    /// symlink by pre-checking its metadata.
    pub(crate) fn open_checked_existing(path: &Path, opts: &OpenOptions) -> Result<File> {
        Self::open_checked_existing_inner(path, opts, || {})
    }

    // The callback is a deterministic test seam between inspection and open.
    // Kernel no-follow and post-open handle validation, not the precheck,
    // enforce the identity actually opened.
    fn open_checked_existing_inner(
        path: &Path,
        opts: &OpenOptions,
        before_open: impl FnOnce(),
    ) -> Result<File> {
        let meta = fs::symlink_metadata(path)?;
        if native_entry_kind(&meta) != NativeEntryKind::File {
            return Err(Error::storage(format!(
                "{} is not a regular file (symlinks refused)",
                path.display()
            )));
        }
        before_open();
        let file = opts.open(path)?;
        regular_handle(&file, path)?;
        Ok(file)
    }

    /// Test-only variant of [`Self::open_checked_existing`] that runs
    /// `before_open` after the metadata inspection and before the open, so a
    /// test can race a symlink swap deterministically.
    #[cfg(test)]
    pub(crate) fn open_checked_existing_with<F: FnOnce()>(
        path: &Path,
        opts: &OpenOptions,
        before_open: F,
    ) -> Result<File> {
        Self::open_checked_existing_inner(path, opts, before_open)
    }
}

/// Map a `try_lock`/`try_lock_shared` outcome to a typed result: success
/// passes through and lock contention becomes [`Error::Locked`]; every other
/// I/O failure is returned unchanged. fs4 1.x reports contention through the
/// `WouldBlock` variant instead of a platform os-error code. Private to this
/// module: the lock-taking policy is exported as the two operations the
/// backends call — [`take_lock`] and [`probe_lock`] — never as the mapping
/// step or the internal helpers for a backend to hand-roll.
fn map_lock_result(
    result: std::result::Result<(), crate::file_lock::TryLockError>,
    path: &Path,
) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(crate::file_lock::TryLockError::WouldBlock) => {
            Err(Error::Locked(path.display().to_string()))
        }
        Err(crate::file_lock::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Take the `mode` try-lock on a borrowed handle, mapping contention to
/// [`Error::Locked`] — the one home of the lock-taking policy every lock
/// site in the crate consults.
fn lock_in_place(file: &File, mode: LockMode, path: &Path) -> Result<()> {
    map_lock_result(crate::file_lock::try_lock(file, mode, path), path)
}

/// [`lock_in_place`] on an owned handle — shared by the Native lease opens
/// and the `.rl` bundle host lock so the two cannot drift. A failed take
/// acquires nothing, so the handle simply drops on the `?`.
pub(crate) fn take_lock(file: File, mode: LockMode, path: &Path) -> Result<File> {
    lock_in_place(&file, mode, path)?;
    Ok(file)
}

/// Probe the `mode` lock on a borrowed handle and release immediately — the
/// Windows bundle peek's contention probe. The release is load-bearing:
/// the handle lives on after the probe, so a failed unlock fails the probe
/// rather than being silently dropped.
#[cfg(windows)]
pub(crate) fn probe_lock(file: &File, mode: LockMode, path: &Path) -> Result<()> {
    lock_in_place(file, mode, path)?;
    crate::file_lock::unlock(file)?;
    Ok(())
}

/// The Windows exclusive upgrade (ADR-0136): swap the shared lock to
/// exclusive, run the IO step, restore the shared lock, re-verify the
/// handle still names `path`, then surface the step's result — the one
/// choreography every shared-lock write form (the plain write and the
/// truncate-and-write retype) runs. The result surfaces only after the
/// shared lock is back: an early return would hand the lease owner's
/// handle back still holding the exclusive upgrade.
#[cfg(windows)]
fn with_exclusive_upgrade(
    file: &File,
    path: &Path,
    step: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<()> {
    swap_lock(file, LockMode::Shared, LockMode::Exclusive, path)?;
    let result = step(file);
    swap_lock(file, LockMode::Exclusive, LockMode::Shared, path)?;
    // The exclusive upgrade unlocked the marker. A reset can rename the
    // directory in that window; refuse the lease if the handle no longer
    // names `path`.
    NativeVfs::check_identity(file, path)?;
    result?;
    Ok(())
}

/// Swap the handle's lock from `from` to `to`: unlock, take `to`, and on a
/// failed take restore `from`. A failed restore gets its own error — the
/// take's error would hide that the old lock is gone and the handle is
/// lockless. The Windows shared-lock write uses this for its exclusive
/// upgrade and shared restore (ADR-0136).
#[cfg(windows)]
fn swap_lock(file: &File, from: LockMode, to: LockMode, path: &Path) -> Result<()> {
    crate::file_lock::unlock(file)?;
    if let Err(e) = lock_in_place(file, to, path) {
        if let Err(restore) = lock_in_place(file, from, path) {
            return Err(Error::storage(format!(
                "restoring the {from:?} lock on {} failed after a failed {to:?} take: {restore}",
                path.display()
            )));
        }
        return Err(e);
    }
    Ok(())
}
