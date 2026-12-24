//! Identity-safe WAL-first reset staging, rollback and cleanup.
//!
//! Plan admission and the locking order live here; the [`transaction`]
//! module owns what happens once both identities are locked — staging each
//! move behind an fsync barrier, rolling back deterministically, and never
//! rolling back an unproven namespace state.
#[cfg(windows)]
use super::identity::direct_wal;
use super::identity::{
    check_locked_role, is_same_dir, lstat_exists, overlap, preflight_role, resolve_identity_path,
    scan_nested_databases, validate_reset_overlap, write_locked_role, DirectoryRole, NestedScanOp,
    Overlap, RoleCheck, WalExemption,
};
use super::identity::{reject_reset_alias, reset_request_path, verify_reset_identity};
use super::LOCK_MARKER;
use crate::vfs::NativeVfs;
use relate_core::file_identity::{self, FileIdentity};
use relate_core::{Error, Result};
use std::path::{Path, PathBuf};

mod transaction;

/// The test seam for the exclusive-rename primitive (the swap-refusal
/// tests call it directly) — cfg(test)-gated, so the primitive's own
/// visibility stays module-internal. The primitive itself is host
/// plumbing in the VFS layer (`vfs::host::host_rename_noreplace`);
/// the never-replace policy that calls it stays in the transaction.
#[cfg(test)]
pub(super) fn rename_reset_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    crate::vfs::host::host_rename_noreplace(from, to)
}
use transaction::ResetTransaction;
pub(crate) use transaction::{MoveKind, ResetStage};
// The tombstone-name mark's only consumer besides `reset_tombstone`
// itself is the tests' no-residue sweep.
#[cfg(test)]
pub(crate) use transaction::RESET_TOMBSTONE_MARK;

// `staged` is also the test seam for pausing between namespace moves and
// injecting a pre-deletion failure. It runs with both old identities locked.
pub(crate) fn reset_native_with(
    path: &Path,
    wal_override: Option<&Path>,
    staged: impl FnMut(MoveKind) -> Result<()>,
) -> Result<()> {
    reset_native_with_barrier(path, wal_override, staged, |_, _| Ok(()))
}

// The barrier seam simulates an fsync failure immediately before each real
// sync. A failed barrier is conservatively treated like an indeterminate sync:
// no rollback or deletion is safe without a proven namespace state.
pub(super) fn reset_native_with_barrier(
    path: &Path,
    wal_override: Option<&Path>,
    mut staged: impl FnMut(MoveKind) -> Result<()>,
    mut barrier: impl FnMut(ResetStage, &Path) -> Result<()>,
) -> Result<()> {
    let plan = ResetPlan::preflight(path, wal_override)?;
    let mut reset = ResetTransaction::new(plan, &mut barrier)?;
    let result = reset.stage(&mut staged, &mut barrier);
    match result {
        Ok(()) => reset.cleanup(),
        Err(failure) => Err(reset.rollback(failure)),
    }
}

enum ResetDirLease {
    Held(std::fs::File),
    #[cfg(any(windows, test))]
    Released,
}

impl Drop for ResetDirLease {
    fn drop(&mut self) {
        match self {
            Self::Held(lease) => {
                let _ = crate::file_lock::unlock(lease);
            }
            #[cfg(any(windows, test))]
            Self::Released => {}
        }
    }
}

struct LockedResetDir {
    path: PathBuf,
    parent: PathBuf,
    lease: ResetDirLease,
    identity: FileIdentity,
}

impl LockedResetDir {
    fn from_target(target: LockedTarget) -> Result<Self> {
        let parent = target
            .path
            .parent()
            .ok_or_else(|| Error::storage("cannot reset a filesystem root"))?
            .to_path_buf();
        Ok(Self {
            identity: file_identity::of_path(&target.path)?,
            path: target.path,
            parent,
            lease: ResetDirLease::Held(target.file),
        })
    }

    fn held_lease(&self) -> Result<&std::fs::File> {
        match &self.lease {
            ResetDirLease::Held(file) => Ok(file),
            #[cfg(any(windows, test))]
            ResetDirLease::Released => Err(Error::storage("reset lease already released")),
        }
    }

    #[cfg(any(windows, test))]
    fn release_lease(&mut self) {
        self.lease = ResetDirLease::Released;
    }

    fn release_before_containing_rename(&mut self) {
        #[cfg(windows)]
        self.release_lease();
    }
}

/// One locked reset target under its exclusive lease, carrying the role
/// decision its under-lease check made — never a separately-tracked bool
/// to keep consistent with an unwrap.
struct LockedTarget {
    path: PathBuf,
    file: std::fs::File,
    new_role: bool,
}

/// The resolved reset inputs: both identities, their existence, and the
/// direct-WAL layout fact, before any marker can be created.
struct ResetTargets {
    requested: PathBuf,
    wal_input: PathBuf,
    root_identity: PathBuf,
    wal_identity: PathBuf,
    root_exists: bool,
    wal_exists: bool,
}

impl ResetTargets {
    fn resolve(path: &Path, wal_override: Option<&Path>) -> Result<Self> {
        reject_reset_alias(path)?;
        let wal_input = wal_override
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.join(crate::codec::SnapshotCodecKind::Json.wal_dir()));
        // Validate before lock_directory can create even the marker. In
        // particular, locking an ancestor WAL is not ownership of its siblings.
        let root_identity = resolve_identity_path(path)?;
        let wal_identity = resolve_identity_path(&wal_input)?;
        validate_reset_overlap(&root_identity, &wal_identity)?;
        // Do not create anything on a reset of an absent path. Lock the same
        // identities as open before moving either root or overridden WAL.
        let root_exists = lstat_exists(path)?;
        let wal_exists = lstat_exists(&wal_input)?;
        // Windows has no durable directory rename barrier, so an external WAL
        // reset fails closed there. Refuse before preflight reads or locks
        // either marker: a live owner's marker lock would otherwise surface
        // this refusal as raw lock contention instead of the typed Storage
        // error, and no marker may be created for a reset that cannot run.
        #[cfg(windows)]
        let direct = direct_wal(&root_identity, &wal_identity)?;
        #[cfg(windows)]
        if wal_exists && !direct {
            return Err(Error::storage(
            "external WAL reset requires a durable directory rename barrier unavailable on Windows",
        ));
        }
        Ok(Self {
            requested: path.to_path_buf(),
            wal_input,
            root_identity,
            wal_identity,
            root_exists,
            wal_exists,
        })
    }
}

/// A reset must not manufacture a role for an ambiguous old directory, nor
/// delete a tree containing another owner: validate both identities and every
/// recursively deleted tree before lock_directory can create either marker.
fn preflight_target_roles(targets: &ResetTargets) -> Result<()> {
    if targets.root_exists {
        preflight_role(&targets.root_identity, RoleCheck::reset_ordinary_root())?;
    }
    if targets.wal_exists && targets.wal_identity != targets.root_identity {
        preflight_role(
            &targets.wal_identity,
            RoleCheck::Wal {
                newly_created: false,
            },
        )?;
    }
    // Refuse legacy nested owners before lock_directory could create a new
    // root marker. Repeat under the root lease below to cover new entries.
    if targets.root_exists {
        scan_nested_databases(
            &targets.root_identity,
            WalExemption::VerifyByPreflight(&targets.wal_identity),
            NestedScanOp::Reset,
        )?;
    }
    // A WAL the root does not contain is also recursively deleted. Check
    // before creating even a missing root marker or WAL marker, then repeat
    // under both leases; a root-contained WAL is covered by the root's own
    // scan above.
    if targets.wal_exists
        && overlap(&targets.root_identity, &targets.wal_identity)? != Overlap::RootContainsWal
    {
        scan_nested_databases(
            &targets.wal_identity,
            WalExemption::Unset,
            NestedScanOp::Reset,
        )?;
    }
    reject_reset_alias(&targets.requested)
}

enum ResetPlanKind {
    None {
        _held_wal: Option<LockedResetDir>,
    },
    Root {
        root: LockedResetDir,
        contained_wal: Option<LockedResetDir>,
    },
    Wal {
        wal: LockedResetDir,
        contained_root: Option<LockedResetDir>,
    },
    WalThenRoot {
        wal: LockedResetDir,
        root: LockedResetDir,
    },
}

impl ResetPlanKind {
    fn requested_root_dir(&self) -> Option<&LockedResetDir> {
        match self {
            Self::Root { root, .. }
            | Self::WalThenRoot { root, .. }
            | Self::Wal {
                contained_root: Some(root),
                ..
            } => Some(root),
            Self::None { .. }
            | Self::Wal {
                contained_root: None,
                ..
            } => None,
        }
    }
}

fn verify_requested_root(root: Option<&LockedResetDir>, requested: &Path) -> Result<()> {
    match root {
        Some(root) => transaction::verify_locked_reset_dir(root, requested),
        None => verify_reset_absent_root(requested),
    }
}

struct ResetPlan {
    requested_root: PathBuf,
    kind: ResetPlanKind,
}

impl ResetPlan {
    fn preflight(path: &Path, wal_override: Option<&Path>) -> Result<Self> {
        let targets = ResetTargets::resolve(path, wal_override)?;
        super::adopt_legacy_markers(&targets.root_identity)?;
        super::adopt_legacy_markers(&targets.wal_identity)?;
        preflight_target_roles(&targets)?;
        let locked = lock_reset_targets(&targets)?;
        let kind = plan_reset_kind(locked, wal_override)?;
        Ok(Self {
            requested_root: targets.requested,
            kind,
        })
    }

    fn recheck_requested_root(&self) -> Result<()> {
        verify_requested_root(self.kind.requested_root_dir(), &self.requested_root)
    }
}

/// Lock both identities in open-path order, re-verify each under its lease,
/// re-run every nested-owner scan under the leases, and write the roles of
/// any newly established markers.
/// The locked root and WAL directories, by name — never a positional
/// pair whose slots a consumer could swap.
struct LockedTargets {
    root: Option<LockedResetDir>,
    wal: Option<LockedResetDir>,
}

fn lock_reset_targets(targets: &ResetTargets) -> Result<LockedTargets> {
    let root = lock_and_check_root(targets)?;
    let wal = lock_and_check_wal(targets, root.as_ref())?;
    rescan_under_leases(targets, root.as_ref(), wal.as_ref())?;
    reverify_under_leases(targets, root.as_ref())?;
    write_new_roles(root.as_ref(), wal.as_ref())?;
    Ok(LockedTargets {
        root: root.map(LockedResetDir::from_target).transpose()?,
        wal: wal.map(LockedResetDir::from_target).transpose()?,
    })
}

/// Phase 1-4 for the root: take the exclusive lease (creating the marker
/// only for an existing root), verify the requested identity under it,
/// rescan nested owners under it, and check its role.
fn lock_and_check_root(targets: &ResetTargets) -> Result<Option<LockedTarget>> {
    if !targets.root_exists {
        return Ok(None);
    }
    let (path, file) = NativeVfs::lock_directory(&targets.root_identity, LOCK_MARKER)?;
    verify_reset_identity(&targets.requested, &path, file_identity::of_path(&path)?)?;
    NativeVfs::check_identity(&file, &path.join(LOCK_MARKER))?;
    // Recheck under the root lease before acquiring or creating a WAL marker.
    scan_nested_databases(
        &path,
        WalExemption::VerifyByPreflight(&targets.wal_identity),
        NestedScanOp::Reset,
    )?;
    let new_role = check_locked_role(&path, &file, RoleCheck::reset_ordinary_root())?;
    Ok(Some(LockedTarget {
        path,
        file,
        new_role,
    }))
}

/// Phase 5-7 for the WAL: a WAL aliasing the locked root moves with it and
/// needs no lease of its own; a distinct WAL is locked and role-checked
/// under its own lease.
fn lock_and_check_wal(
    targets: &ResetTargets,
    root: Option<&LockedTarget>,
) -> Result<Option<LockedTarget>> {
    let wal_is_root = match root {
        Some(root) => is_same_dir(&targets.wal_input, &root.path)?,
        None => false,
    };
    if !targets.wal_exists || wal_is_root {
        return Ok(None);
    }
    let (path, file) = NativeVfs::lock_directory(&targets.wal_identity, LOCK_MARKER)?;
    let new_role = check_locked_role(
        &path,
        &file,
        RoleCheck::Wal {
            newly_created: false,
        },
    )?;
    Ok(Some(LockedTarget {
        path,
        file,
        new_role,
    }))
}

/// Phase 8-10: with both leases held, revalidate the overlap and re-run
/// every nested-owner scan. The locked WAL was verified under its lease, so
/// the root scan exempts its marker without re-deriving the layout fact.
fn rescan_under_leases(
    targets: &ResetTargets,
    root: Option<&LockedTarget>,
    wal: Option<&LockedTarget>,
) -> Result<()> {
    let root_path = root.map(|dir| dir.path.as_path());
    let wal_path = wal.map(|dir| dir.path.as_path());
    // A containing directory takes its nested identity with it. For disjoint
    // paths, stage WAL first while the original root is still locked. Once
    // the root moves, no new owner can ever attach the old WAL. The layout
    // the refusal just validated is the same fact the WAL-scan containment
    // gate below consults — computed once, shared by both.
    let layout = validate_reset_overlap(
        root_path.unwrap_or(&targets.root_identity),
        wal_path.unwrap_or(&targets.wal_identity),
    )?;
    if let Some(root) = root_path {
        let exemption = match wal_path {
            Some(wal) => WalExemption::Owned(wal),
            None => WalExemption::VerifyByPreflight(&targets.wal_identity),
        };
        scan_nested_databases(root, exemption, NestedScanOp::Reset)?;
    }
    if let Some(wal) = wal_path {
        if layout != Overlap::RootContainsWal {
            scan_nested_databases(wal, WalExemption::Unset, NestedScanOp::Reset)?;
        }
    }
    Ok(())
}

/// Phase 11: recheck after acquiring both leases, before writing roles or
/// markers — the requested root must still be the locked tree, or still be
/// absent for an unlocked plan.
fn reverify_under_leases(targets: &ResetTargets, root: Option<&LockedTarget>) -> Result<()> {
    match root {
        Some(root) => {
            verify_reset_identity(
                &targets.requested,
                &root.path,
                file_identity::of_path(&root.path)?,
            )?;
            NativeVfs::check_identity(&root.file, &root.path.join(LOCK_MARKER))
        }
        None => verify_reset_absent_root(&targets.requested),
    }
}

/// Phase 12: write the role of every marker whose under-lease check
/// established a new one — bound to the locked dir it decided about.
///
/// Root before WAL, the reverse of `adopt_default_wal_at`'s order, for a
/// stated reason rather than drift: adoption writes a typed direct WAL
/// first so a crash between the writes leaves a markerless root that is
/// still recognizable beside it. A reset publishes nothing to recognize
/// later — both trees are locked and about to be tombstoned, and a
/// crash between these two writes leaves them in place and half-typed,
/// a pair every ordinary opener refuses fail-closed (ambiguous legacy
/// storage, explicit offline migration), never a wrong adoption. Once
/// staging begins, the durable reset-incomplete marker blocks the old
/// root through the whole move window.
fn write_new_roles(root: Option<&LockedTarget>, wal: Option<&LockedTarget>) -> Result<()> {
    if let Some(root) = root.filter(|root| root.new_role) {
        write_locked_role(&root.path, &root.file, DirectoryRole::Root)?;
    }
    if let Some(wal) = wal.filter(|wal| wal.new_role) {
        write_locked_role(&wal.path, &wal.file, DirectoryRole::Wal)?;
    }
    Ok(())
}

fn plan_reset_kind(locked: LockedTargets, wal_override: Option<&Path>) -> Result<ResetPlanKind> {
    Ok(match (locked.root, locked.wal) {
        (Some(root), Some(wal)) => match overlap(&root.path, &wal.path)? {
            Overlap::WalContainsRoot => ResetPlanKind::Wal {
                wal,
                contained_root: Some(root),
            },
            Overlap::RootContainsWal => ResetPlanKind::Root {
                root,
                contained_wal: Some(wal),
            },
            Overlap::Disjoint => ResetPlanKind::WalThenRoot { wal, root },
        },
        (Some(root), None) => ResetPlanKind::Root {
            root,
            contained_wal: None,
        },
        (None, Some(wal)) if wal_override.is_some() => ResetPlanKind::Wal {
            wal,
            contained_root: None,
        },
        (None, held_wal) => ResetPlanKind::None {
            _held_wal: held_wal,
        },
    })
}

fn verify_reset_absent_root(requested: &Path) -> Result<()> {
    reject_reset_alias(requested)?;
    let requested = reset_request_path(requested);
    match std::fs::symlink_metadata(&requested) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(Error::storage(format!(
            "reset database URI appeared during reset: {}",
            requested.display()
        ))),
        Err(e) => Err(e.into()),
    }
}
