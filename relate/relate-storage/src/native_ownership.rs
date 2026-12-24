//! Native root/WAL lease and offline adoption (ADR-0097/0088), plus the
//! native adapter of ADR-0623's engine-directory adoption — the host
//! probes, the writer lease, and the no-replace rename. The shared
//! knowledge (the shape verdict and its classification, both refusal
//! families, the probe/rename error vocabulary) and the
//! caller-supplied-VFS adapter live in `codec::sidecar::adoption`, the
//! folder sidecar's one home for them.

use std::fs;
use std::path::Path;

mod identity;
mod lease;
mod marker_adoption;
mod reset;

use crate::codec::sidecar::EngineEntry;
use crate::vfs::native::{native_entry_kind, NativeEntryKind};
use crate::vfs::NativeVfs;
#[cfg(test)]
use identity::RootShape;
use identity::{
    check_locked_role, direct_wal, preflight_manual_wal, preflight_role, resolve_identity_path,
    scan_nested_databases, write_locked_role, DirectoryRole, NestedScanOp, RoleCheck, WalExemption,
};
pub(crate) use identity::{
    reject_nested, reject_reset_alias, root_holds_no_store_data, verify_reset_identity,
};
pub use identity::{LEGACY_ROOT_ROLE, LEGACY_WAL_ROLE, ROOT_ROLE, WAL_ROLE};
pub(crate) use lease::{
    lease_adopting, lease_creating, lease_existing, lease_readonly, resolve_readonly_root,
};
#[cfg(test)]
use lease::{lease_with, LeaseAdmit, LeaseBuild};
pub use lease::{take_writer_lease, WriterLease};
pub(crate) use marker_adoption::{adopt_legacy_markers, refuse_unadopted_legacy_markers};
use relate_core::file_identity;
use relate_core::{Error, Result};
pub(crate) use reset::reset_native_with;
#[cfg(test)]
use std::path::PathBuf;

pub(crate) const RESET_INCOMPLETE: &str = ".reset-incomplete";

/// Relate-unique per-database ownership marker filename (ADR-0097,
/// ADR-0738).
///
/// Deliberately not the generic `.lock`: unrelated `.lock` files created by
/// other tools (for example pytest's `pytest-0/.lock` in a parent directory)
/// must never be interpreted as a Relate database identity or ancestor.
pub const LOCK_MARKER: &str = ".relate.lock";

/// Exclusive writer lease beside a shared identity marker (ADR-0136,
/// ADR-0738).
///
/// Not a database identity: nested scans still key on the lock-marker
/// spellings and `.rl` bundles. Never unlinked on close.
pub const WRITER_LEASE: &str = ".relate.writer";

/// The pre-rename spelling of [`LOCK_MARKER`], kept only as the name
/// the marker adoption renames away (ADR-0738, superseding ADR-0517
/// §4's on-disk keep of it): an un-adopted store still carries its
/// identity under it, and every presence question about that state
/// consults this spelling beside the adopted one.
pub const LEGACY_LOCK_MARKER: &str = ".cypherlite.lock";
/// The pre-rename spelling of [`WRITER_LEASE`] (ADR-0738): the name the
/// marker adoption renames away, and the lease file a pre-rename
/// binary still locks — the adoption's guard takes it nonblocking.
pub const LEGACY_WRITER_LEASE: &str = ".cypherlite.writer";

/// Both spellings of one marker family's names (ADR-0738) — the one
/// family table the adoption's probes, guard, and refusals consult,
/// beside the name constants it derives from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarkerFamily {
    /// The pre-rename spelling, the name the marker adoption renames
    /// away.
    pub(crate) legacy: &'static str,
    /// The adopted spelling (ADR-0738).
    pub(crate) adopted: &'static str,
}

impl MarkerFamily {
    /// Every ownership marker family a store directory may carry (ADR-0738),
    /// in canonical order (lock, then writer) — the single table shared by
    /// `marker_adoption::classify_families` and [`has_bootstrap_markers`].
    pub(crate) const ALL: [Self; 2] = [LOCK_FAMILY, WRITER_FAMILY];

    /// Both spellings of this family's filename — legacy first, then adopted.
    pub(crate) const fn spellings(self) -> [&'static str; 2] {
        [self.legacy, self.adopted]
    }
}

/// The lock-marker family: [`LOCK_MARKER`] / [`LEGACY_LOCK_MARKER`].
pub(crate) const LOCK_FAMILY: MarkerFamily = MarkerFamily {
    legacy: LEGACY_LOCK_MARKER,
    adopted: LOCK_MARKER,
};
/// The writer-lease family: [`WRITER_LEASE`] / [`LEGACY_WRITER_LEASE`].
pub(crate) const WRITER_FAMILY: MarkerFamily = MarkerFamily {
    legacy: LEGACY_WRITER_LEASE,
    adopted: WRITER_LEASE,
};

/// Both spellings of the lock-marker filename — derived from the lock
/// family's one table, the array the structural-safety sites consult:
/// the nested-owner scan (case-insensitively), the ancestor check, and
/// the empty-root admission. A child store not opened since the rename
/// must stay visible to the nested-owner and reset-overlap refusals, so
/// these sites never read the adopted spelling only.
pub(crate) const LOCK_SPELLINGS: [&str; 2] = LOCK_FAMILY.spellings();

/// ADR-0738 + ADR-0623's writable **root** leg, one entry owning the
/// root's sequence (the open path's WAL leg — after the WAL path is
/// resolved — and the reset and offline-adoption entries call
/// [`adopt_legacy_markers`] directly): the markers adopt **first**, so
/// the engine-directory
/// adoption's writer-lease guard finds the adopted spelling and never
/// creates both (a `.relate.writer` beside an un-adopted
/// `.cypherlite.writer` is the both-spellings refusal, and every later
/// open bricks with the hand repair); the engine directory renames
/// **second**, moving the whole tree the WAL markers live in — the
/// open's WAL leg adopts those in place after the WAL path is
/// resolved. The open path calls this once, immediately before the
/// lease; every check that can still refuse the open has spoken, so a
/// refused open never renames the user's directory.
pub(crate) fn adopt_legacy_layout(root: &Path) -> Result<()> {
    adopt_legacy_markers(root)?;
    adopt_legacy_engine_dir(root)
}

/// ADR-0623's read-only leg, run first for every native read-only open
/// (the order the pins assert): read-only cannot adopt, and resolving
/// the store as a fresh classic directory would probe its WAL at the
/// wrong spelling — refuse closed naming the one writable open that
/// adopts it. The one typed legacy presence classifier decides: any
/// present sidecar — markdown, unparseable, or naming another codec —
/// refuses (the adoption renames on the directory's shape, never on
/// content); a legacy `.cypherlite/` without the manifest (a classic
/// store's schema mirror alone) is inert, and the open proceeds. The
/// engine directory's names and every verdict, refusal, and error the
/// two adoptions share belong to the folder sidecar's homes
/// (`codec::sidecar::layout` for the vocabulary,
/// `codec::sidecar::adoption` for the classification); what stays
/// here is the native substrate — the host probes, the writer lease,
/// and the no-replace rename.
pub(crate) fn refuse_unadopted_legacy(root: &Path) -> Result<()> {
    use crate::codec::sidecar::{
        engine_dir_probe_error, legacy_sidecar_error, probe_manifest_at, LegacySidecarRepair,
        ManifestProbe, SidecarSpelling, LEGACY_ENGINE_DIR,
    };
    match probe_manifest_at(root, SidecarSpelling::Legacy) {
        Ok(ManifestProbe::Absent) => Ok(()),
        Ok(_) => Err(legacy_sidecar_error(
            LegacySidecarRepair::AdoptAtNextWritableOpen,
        )),
        Err(err) => Err(engine_dir_probe_error(LEGACY_ENGINE_DIR, &err)),
    }
}

/// One engine-directory entry's shape at a host path — the native
/// adoption's one probe, returning the shared
/// [`crate::codec::sidecar::EngineEntry`] verdict (the adoption
/// module holds the classification's one home): a benign absence is
/// `Absent`, every other error is an error through
/// [`crate::codec::sidecar::engine_dir_probe_error`] (never folded
/// into absence), and a present entry is a directory or something else
/// (a file, an alias).
fn engine_entry(root: &Path, name: &str) -> Result<EngineEntry> {
    match fs::symlink_metadata(root.join(name)) {
        Err(err) if crate::codec::benign_absence(&err) => Ok(EngineEntry::Absent),
        Err(err) => Err(crate::codec::sidecar::engine_dir_probe_error(name, &err)),
        Ok(meta) => Ok(match native_entry_kind(&meta) {
            NativeEntryKind::Dir => EngineEntry::Dir,
            _ => EngineEntry::Other,
        }),
    }
}

/// Whether a failed exclusive rename is the platform's "no such
/// primitive here" answer — the one class the adoption falls back to a
/// plain rename on, read from how the host helper actually reports it:
/// `ErrorKind::Unsupported`, its documented signal, constructed on
/// targets without the syscall and decoded from `ENOSYS` where the
/// kernel has none. `ENOTSUP`/`EOPNOTSUPP` — a filesystem's "no
/// `RENAME_NOREPLACE` here" answer to this one call — stay
/// `Uncategorized` in std's decode on this toolchain, so the errno is
/// matched directly. Everything else stays a failure: `EEXIST`
/// (decoded `AlreadyExists`) is a genuinely occupied destination, the
/// strict primitive's answer for a raced-in `.relate/`, and `EINVAL`
/// (decoded `InvalidInput`) is indistinguishable from a real argument
/// error — both fail the adoption closed.
#[cfg(unix)]
fn exclusive_rename_unsupported(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    // Compared as a value, never an or-pattern over the constants:
    // Linux defines ENOTSUP and EOPNOTSUPP to the same errno (95), and
    // an or-pattern over equal constants is an unreachable-pattern
    // warning the lint lane fails on.
    match err.raw_os_error() {
        Some(code) => code == libc::ENOTSUP || code == libc::EOPNOTSUPP,
        None => false,
    }
}

/// The non-unix arm: the platform's exclusive rename (Windows
/// `MoveFileW`) always exists, so the unsupported class cannot occur.
#[cfg(not(unix))]
fn exclusive_rename_unsupported(_: &std::io::Error) -> bool {
    false
}

/// The adoption's one directory rename (ADR-0623): the host's
/// exclusive-rename primitive, falling back to a plain rename exactly
/// when the primitive reports the unsupported class — without it, a
/// writable open of a legacy `.cypherlite/` store could not adopt at
/// all on platforms without the syscall. The fallback is safe here and
/// only here: the caller holds the root's exclusive writer lease
/// across the classification and this rename, and the classification
/// returns `Proceed` only with the adopted spelling proven `Absent`
/// under that lease — destination absence is the guard, the
/// no-replace property belt-and-braces. The primitive's other caller,
/// the reset rollback, has no such guarantee and keeps strict
/// no-replace.
fn adopt_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    match crate::vfs::host::host_rename_noreplace(from, to) {
        Ok(()) => Ok(()),
        Err(err) if exclusive_rename_unsupported(&err) => std::fs::rename(from, to),
        Err(err) => Err(err),
    }
}

/// Adopt a legacy engine directory (ADR-0623): the writable open's
/// rename of `<root>/{LEGACY_ENGINE_DIR}` to `<root>/{ENGINE_DIR}` —
/// one rename of the whole tree, no dual-read path — through the one
/// shape verdict and the one refusals the caller-supplied-VFS adoption
/// shares (`codec::sidecar::adoption`). A store carrying both
/// directories refuses closed with the hand repair; a store carrying
/// neither is fresh and untouched. Sequenced by
/// [`adopt_legacy_layout`], the one entry owning the order: this runs
/// second, after the marker adoption, immediately before the lease —
/// every check that can still refuse the open has already spoken, so a
/// refused open never renames the user's directory.
// shortcut: the rename is not parent-dir-fsynced — a crash inside the
// window leaves the legacy name, and the next writable open re-adopts.
pub(crate) fn adopt_legacy_engine_dir(root: &Path) -> Result<()> {
    use crate::codec::sidecar::{adoption_refusal, adoption_rename_error, AdoptionVerdict};
    use crate::codec::sidecar::{ENGINE_DIR, LEGACY_ENGINE_DIR};
    // Hold the root's exclusive writer lease across the classification
    // as well as the rename: a live writable opener of the same store
    // never has its engine directory moved underneath it, a concurrent
    // open that cannot take the lease refuses here — with the store
    // untouched — instead of mutating first and failing at the lease
    // below, and no second open can interleave its own adoption between
    // these probes and this rename. The lease's file lives at the root,
    // outside both spellings, so the rename moves nothing it locks.
    // `wal == root`: the adoption runs before the WAL directory is
    // known, and the root lease alone is what a concurrent writable
    // open of this store must take first.
    // The cheap existence pre-check stays outside the lease: a fresh
    // store takes no lease here at all (creating the writer-lease file
    // in an empty root trips the lease preflight's ambiguity refusal),
    // and an absent legacy directory decides nothing else.
    if matches!(engine_entry(root, LEGACY_ENGINE_DIR)?, EngineEntry::Absent) {
        return Ok(());
    }
    let _lease = take_writer_lease(root, root)?;
    // The lease lives to the end of this function: a probe or rename
    // failure below returns through its drop, and success drops it
    // after the rename and before the open's own lease runs.
    match EngineEntry::adoption(
        engine_entry(root, LEGACY_ENGINE_DIR)?,
        engine_entry(root, ENGINE_DIR)?,
    ) {
        AdoptionVerdict::Nothing => Ok(()),
        // The one folder rename: exclusive where the platform has the
        // primitive, plain where it does not (`adopt_rename` — the
        // lease plus the classification's proven absence is the guard,
        // so the no-replace property is belt-and-braces here). A
        // `.relate/` that appears after the probes still fails the
        // adoption wherever the primitive exists, and the plain rename
        // of a directory onto an existing nonempty one fails with it.
        AdoptionVerdict::Proceed => {
            adopt_rename(&root.join(LEGACY_ENGINE_DIR), &root.join(ENGINE_DIR))
                .map_err(adoption_rename_error)
        }
        AdoptionVerdict::Refuse(refusal) => Err(adoption_refusal(refusal)),
    }
}

pub(crate) fn adopt_default_wal(root: &Path) -> Result<()> {
    reject_nested(root)?;
    let root = resolve_identity_path(root)?;
    adopt_default_wal_at(&root)
}

/// Whether `root` carries any engine-owned bootstrap or ownership marker
/// (either spelling of each marker family, the current or legacy engine
/// directory, or an incomplete-reset sentinel). Checked by lstat so a
/// symlinked marker still counts as present.
pub(crate) fn has_bootstrap_markers(root: &Path) -> Result<bool> {
    use crate::codec::sidecar::SidecarSpelling;
    for name in MarkerFamily::ALL
        .into_iter()
        .flat_map(MarkerFamily::spellings)
        .chain(SidecarSpelling::ALL.map(SidecarSpelling::engine_dir))
        .chain([RESET_INCOMPLETE])
    {
        if identity::lstat_exists(&root.join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn adopt_default_wal_at(root: &Path) -> Result<()> {
    let wal = root.join(crate::codec::SnapshotCodecKind::Json.wal_dir());
    let root_meta = fs::metadata(root)?;
    if !root_meta.is_dir() || !direct_wal(root, &wal)? {
        return Err(Error::storage(format!(
            "offline adoption requires a physical direct WAL at {}",
            wal.display()
        )));
    }
    let root_identity = file_identity::of_path(root)?;
    let wal_identity = file_identity::of_path(&wal)?;
    preflight_role(root, RoleCheck::reset_ordinary_root())?;
    preflight_manual_wal(&wal, None)?;
    reject_incomplete_reset(root)?;
    scan_nested_databases(root, WalExemption::Owned(&wal), NestedScanOp::Adopt)?;
    // ADR-0738, after every read-only preflight has spoken and
    // immediately before the first marker is created: adopt the legacy
    // marker spelling — this offline adoption creates markers, and
    // creating the adopted spelling beside an un-adopted legacy one
    // would leave the store refusing every later open. The preflights
    // above read the markerless shape a legacy store presents at the
    // adopted spelling, which is exactly what they admit (an evidenced
    // root, an untyped direct WAL); the under-lease checks below then
    // see the adopted, typed markers. The root and its direct WAL are
    // both adopted, the two directories the steps below lock.
    adopt_legacy_markers(root)?;
    adopt_legacy_markers(&wal)?;

    // Both identity inodes are stable. Creating an absent marker does not
    // assert its role: revalidate under both leases before writing bytes.
    let (locked_root, root_file) = NativeVfs::lock_directory(root, LOCK_MARKER)?;
    if root_identity != file_identity::of_path(&locked_root)? {
        return Err(Error::storage(
            "database root changed during offline adoption",
        ));
    }
    reject_nested(&locked_root)?;
    NativeVfs::check_identity(&root_file, &locked_root.join(LOCK_MARKER))?;
    reject_incomplete_reset(&locked_root)?;
    let root_new_role =
        check_locked_role(&locked_root, &root_file, RoleCheck::reset_ordinary_root())?;
    let (locked_wal, wal_file) = NativeVfs::lock_directory(&wal, LOCK_MARKER)?;
    if wal_identity != file_identity::of_path(&locked_wal)?
        || !direct_wal(&locked_root, &locked_wal)?
    {
        return Err(Error::storage("WAL changed during offline adoption"));
    }
    let wal_new_role = preflight_manual_wal(&locked_wal, Some(&wal_file))?;
    scan_nested_databases(
        &locked_root,
        WalExemption::Owned(&locked_wal),
        NestedScanOp::Adopt,
    )?;
    // Write WAL first: if the root sync fails, a typed direct WAL is still
    // recognizable by a markerless root. Neither data tree is moved.
    if wal_new_role {
        write_locked_role(&locked_wal, &wal_file, DirectoryRole::Wal)?;
    }
    if root_new_role {
        write_locked_role(&locked_root, &root_file, DirectoryRole::Root)?;
    }
    // Explicitly unlock before the handles close: on macOS a close-only release
    // can delay immediate reacquisition of the same inode by a later opener
    // (same discipline as NativeLease/PreflightLease).
    let _ = crate::file_lock::unlock(&wal_file);
    let _ = crate::file_lock::unlock(&root_file);
    Ok(())
}

fn reject_incomplete_reset(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root.join(RESET_INCOMPLETE)) {
        Ok(_) => {
            return Err(Error::storage(
                "reset incomplete; recover the old WAL before opening",
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
