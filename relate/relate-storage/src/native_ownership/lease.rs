//! Native root/WAL lease admission: preflight, shared identity locking,
//! `LeaseBuild`, and the exclusive `WriterLease` (ADR-0136, ADR-0161, ADR-0890).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use relate_core::{Error, Result};

use super::identity::{
    accept_readonly_marker, check_locked_role, is_same_dir, markdown_root_shape, preflight_role,
    reject_nested, resolve_identity_path, root_holds_no_store_data, scan_nested_databases,
    write_shared_lease_role, DirectoryRole, NestedScanOp, RoleCheck, RootShape, WalExemption,
};
use super::{reject_incomplete_reset, LOCK_MARKER, WRITER_LEASE};
use crate::vfs::{NativeLease, NativeVfs};

/// The writable adopt-or-create lease (ADR-0136): adopts an existing
/// store or creates a missing one.
pub(crate) fn lease_adopting(
    root: &Path,
    wal: &Path,
) -> Result<(PathBuf, PathBuf, Arc<NativeLease>)> {
    lease_with(root, wal, || {}, LeaseAdmit::AdoptOrCreate)
}

/// The writable existing-only lease (ADR-0890): never creates.
pub(crate) fn lease_existing(
    root: &Path,
    wal: &Path,
) -> Result<(PathBuf, PathBuf, Arc<NativeLease>)> {
    lease_with(root, wal, || {}, LeaseAdmit::ExistingOnly)
}

/// Lease whose root directory must be created by this call (ADR-0161).
pub(crate) fn lease_creating(
    root: &Path,
    wal: &Path,
) -> Result<(PathBuf, PathBuf, Arc<NativeLease>)> {
    reject_nested(root)?;
    NativeVfs::create_private_dir_exclusive(root)?;
    lease_with(root, wal, || {}, LeaseAdmit::AdoptOrCreate)
}

struct PreflightedOpen {
    same: bool,
    root_shape: RootShape,
    root_was_empty: bool,
}

fn preflight_open_roles(root: &Path, wal: &Path) -> Result<PreflightedOpen> {
    reject_nested(root)?;
    let resolved_root = resolve_identity_path(root)?;
    let resolved_wal = resolve_identity_path(wal)?;
    let root_was_empty = !resolved_root.try_exists().map_err(|err| {
        Error::storage(format!(
            "cannot stat store root {}: {err}",
            resolved_root.display()
        ))
    })? || root_holds_no_store_data(&resolved_root)?;
    let same = is_same_dir(&resolved_root, &resolved_wal)?;
    let root_shape = markdown_root_shape(&resolved_root, &resolved_wal);
    preflight_role(
        &resolved_root,
        RoleCheck::Root {
            reset: false,
            direct_wal: same,
            newly_created: false,
            root_shape,
        },
    )?;
    if !same {
        preflight_role(
            &resolved_wal,
            RoleCheck::Wal {
                newly_created: false,
            },
        )?;
    }
    scan_dir_if_present(
        &resolved_root,
        || Ok(WalExemption::VerifyByPreflight(&resolved_wal)),
        NestedScanOp::Open,
    )?;
    Ok(PreflightedOpen {
        same,
        root_shape,
        root_was_empty,
    })
}

fn scan_dir_if_present<'a>(
    path: &Path,
    exemption: impl FnOnce() -> Result<WalExemption<'a>>,
    op: NestedScanOp,
) -> Result<()> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => scan_nested_databases(path, exemption()?, op),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn inspect_wal_trees(wal: &Path, root: &Path) -> Result<()> {
    let resolved_wal = resolve_identity_path(wal)?;
    scan_dir_if_present(
        &resolved_wal,
        || {
            if is_same_dir(&resolved_wal, root)? {
                Ok(WalExemption::VerifyByPreflight(&resolved_wal))
            } else {
                Ok(WalExemption::Unset)
            }
        },
        NestedScanOp::Open,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeaseAdmit {
    AdoptOrCreate,
    ExistingOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalOwnership {
    SameAsRoot,
    CreatedNeedsRole,
    CreatedTyped,
    ExistingTyped,
    ExistingNeedsRole,
}

struct WalLeaseEffects<'a> {
    exemption: WalExemption<'a>,
    separate_dir: bool,
    needs_role_write: bool,
}

impl WalOwnership {
    fn effects(self, wal: &Path) -> WalLeaseEffects<'_> {
        match self {
            Self::SameAsRoot => WalLeaseEffects {
                exemption: WalExemption::VerifyByPreflight(wal),
                separate_dir: false,
                needs_role_write: false,
            },
            Self::CreatedNeedsRole => WalLeaseEffects {
                exemption: WalExemption::Owned(wal),
                separate_dir: true,
                needs_role_write: true,
            },
            Self::CreatedTyped | Self::ExistingTyped => WalLeaseEffects {
                exemption: WalExemption::Owned(wal),
                separate_dir: true,
                needs_role_write: false,
            },
            Self::ExistingNeedsRole => WalLeaseEffects {
                exemption: WalExemption::VerifyByPreflight(wal),
                separate_dir: true,
                needs_role_write: false,
            },
        }
    }
}

fn establish_wal_lease(
    root: &Path,
    wal: &Path,
    held: LeaseBuild,
    before_wal_create: impl FnOnce(),
) -> Result<(PathBuf, WalOwnership, LeaseBuild)> {
    inspect_wal_trees(wal, root)?;
    before_wal_create();
    let created_wal = NativeVfs::create_private_dir(wal)?;
    let wal = fs::canonicalize(wal)?;
    let wal_is_root = is_same_dir(&wal, root)?;
    if wal_is_root {
        return Ok((root.to_path_buf(), WalOwnership::SameAsRoot, held));
    }
    if !created_wal {
        preflight_role(
            &wal,
            RoleCheck::Wal {
                newly_created: false,
            },
        )?;
    }
    let (wal, wal_lock) = NativeVfs::lock_directory_shared(&wal, LOCK_MARKER)?;
    NativeVfs::check_identity(&wal_lock, &wal.join(LOCK_MARKER))?;
    let wal_new_role = check_locked_role(
        &wal,
        &wal_lock,
        RoleCheck::Wal {
            newly_created: created_wal,
        },
    )?;
    let ownership = match (created_wal, wal_new_role) {
        (true, true) => WalOwnership::CreatedNeedsRole,
        (true, false) => WalOwnership::CreatedTyped,
        (false, false) => WalOwnership::ExistingTyped,
        (false, true) => WalOwnership::ExistingNeedsRole,
    };
    Ok((wal, ownership, held.with_wal(wal_lock)))
}

pub(super) fn lease_with(
    root: &Path,
    wal: &Path,
    before_wal_create: impl FnOnce(),
    admit: LeaseAdmit,
) -> Result<(PathBuf, PathBuf, Arc<NativeLease>)> {
    let preflighted = preflight_open_roles(root, wal)?;
    let (root, root_lock) = match admit {
        LeaseAdmit::AdoptOrCreate => NativeVfs::lock_directory_shared(root, LOCK_MARKER)?,
        LeaseAdmit::ExistingOnly => {
            if preflighted.root_was_empty {
                return Err(crate::store_not_found(root));
            }
            NativeVfs::lock_directory_existing(root, LOCK_MARKER)?
        }
    };
    let held = LeaseBuild::from_root(root_lock);
    reject_nested(&root)?;
    NativeVfs::check_identity(held.root_file(), &root.join(LOCK_MARKER))?;
    reject_incomplete_reset(&root)?;
    let root_new_role = check_locked_role(
        &root,
        held.root_file(),
        RoleCheck::Root {
            reset: false,
            direct_wal: preflighted.same,
            newly_created: preflighted.root_was_empty,
            root_shape: preflighted.root_shape,
        },
    )?;
    let (wal, wal_ownership, held) = establish_wal_lease(&root, wal, held, before_wal_create)?;
    let wal_effects = wal_ownership.effects(&wal);
    scan_nested_databases(&root, wal_effects.exemption, NestedScanOp::Open)?;
    if wal_effects.separate_dir {
        scan_nested_databases(&wal, WalExemption::Unset, NestedScanOp::Open)?;
    }
    reject_nested(&root)?;
    NativeVfs::check_identity(held.root_file(), &root.join(LOCK_MARKER))?;
    if root_new_role && preflighted.root_was_empty {
        write_shared_lease_role(&root, held.root_file(), DirectoryRole::Root)?;
    }
    if wal_effects.needs_role_write {
        let wal_file = held
            .wal_file()
            .expect("CreatedNeedsRole always holds a separate WAL lock");
        write_shared_lease_role(&wal, wal_file, DirectoryRole::Wal)?;
    }
    let writer = take_writer_lease(&root, &wal)?;
    Ok((root, wal, Arc::new(held.into_writer_lease(writer))))
}

struct HeldIdentity {
    root: std::fs::File,
    wal: Option<std::fs::File>,
}

pub(super) struct LeaseBuild {
    held: Option<HeldIdentity>,
}

impl LeaseBuild {
    pub(super) fn from_root(root: std::fs::File) -> Self {
        Self {
            held: Some(HeldIdentity { root, wal: None }),
        }
    }

    fn held(&self) -> &HeldIdentity {
        self.held
            .as_ref()
            .expect("LeaseBuild holds identity until consumed")
    }

    fn take_held(&mut self) -> HeldIdentity {
        self.held
            .take()
            .expect("LeaseBuild holds identity until consumed")
    }

    pub(super) fn with_wal(mut self, wal: std::fs::File) -> Self {
        let mut held = self.take_held();
        debug_assert!(
            held.wal.is_none(),
            "LeaseBuild attaches a WAL lock at most once"
        );
        held.wal = Some(wal);
        Self { held: Some(held) }
    }

    pub(super) fn root_file(&self) -> &std::fs::File {
        &self.held().root
    }

    pub(super) fn wal_file(&self) -> Option<&std::fs::File> {
        self.held().wal.as_ref()
    }

    pub(super) fn into_writer_lease(mut self, writer: WriterLease) -> NativeLease {
        let held = self.take_held();
        NativeLease::new(held.root, held.wal, Some(writer))
    }

    pub(super) fn into_shared_lease(mut self) -> NativeLease {
        let held = self.take_held();
        NativeLease::new(held.root, held.wal, None)
    }
}

impl Drop for LeaseBuild {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            if let Some(wal) = &held.wal {
                let _ = crate::file_lock::unlock(wal);
            }
            let _ = crate::file_lock::unlock(&held.root);
        }
    }
}

fn require_readonly_marker_dir(path: &Path, role: DirectoryRole) -> Result<()> {
    let noun = match role {
        DirectoryRole::Root => "database",
        DirectoryRole::Wal => "WAL",
    };
    if !path.is_dir() || !path.join(LOCK_MARKER).is_file() {
        return Err(Error::storage(format!(
            "read-only open requires an existing {noun} at {}",
            path.display()
        )));
    }
    Ok(())
}

/// Validate ancestor nesting and resolve the canonical identity path for a
/// read-only root.
pub(crate) fn resolve_readonly_root(path: &Path) -> Result<PathBuf> {
    reject_nested(path)?;
    resolve_identity_path(path)
}

/// Shared identity locks for an existing native database (ADR-0136).
pub(crate) fn lease_readonly(
    root: &Path,
    wal: &Path,
) -> Result<(PathBuf, PathBuf, Arc<NativeLease>)> {
    let root = resolve_readonly_root(root)?;
    require_readonly_marker_dir(&root, DirectoryRole::Root)?;
    reject_incomplete_reset(&root)?;
    let wal = resolve_identity_path(wal)?;
    let same = is_same_dir(&root, &wal)?;
    let root_lock = NativeVfs::lock_existing_shared_readonly(&root.join(LOCK_MARKER))?;
    let mut held = LeaseBuild::from_root(root_lock);
    accept_readonly_marker(&root, held.root_file(), DirectoryRole::Root)?;
    if !same {
        require_readonly_marker_dir(&wal, DirectoryRole::Wal)?;
        let wal_lock = NativeVfs::lock_existing_shared_readonly(&wal.join(LOCK_MARKER))?;
        accept_readonly_marker(&wal, &wal_lock, DirectoryRole::Wal)?;
        held = held.with_wal(wal_lock);
    }
    Ok((root, wal, Arc::new(held.into_shared_lease())))
}

/// The exclusive writer lease, held independently of the shared identity
/// lock a native opener keeps for the life of the process (ADR-0136).
pub struct WriterLease {
    root: std::fs::File,
    wal: Option<std::fs::File>,
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        if let Some(wal) = &self.wal {
            let _ = crate::file_lock::unlock(wal);
        }
        let _ = crate::file_lock::unlock(&self.root);
    }
}

/// Take the exclusive `.relate.writer` lease(s) beside an already-held
/// shared identity lock.
pub fn take_writer_lease(root: &Path, wal: &Path) -> Result<WriterLease> {
    let root_file = NativeVfs::lock_writer_lease(root, WRITER_LEASE)?;
    let wal_file = if is_same_dir(root, wal)? {
        None
    } else {
        match NativeVfs::lock_writer_lease(wal, WRITER_LEASE) {
            Ok(file) => Some(file),
            Err(e) => {
                let _ = crate::file_lock::unlock(&root_file);
                return Err(e);
            }
        }
    };
    Ok(WriterLease {
        root: root_file,
        wal: wal_file,
    })
}
