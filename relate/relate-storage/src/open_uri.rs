//! The arms of [`parse_filesystem_uri`](crate::parse_filesystem_uri) —
//! the `.rl` single-file bundle open and the native-directory open — plus
//! the bytes form of the bundle open ([`open_bundle_bytes_vfs`], ADR-0835) —
//! kept out of the crate root so the entry point stays the two-arm
//! dispatch it is. Both bundle entries carry the open's mode (or, for the
//! bytes form, its fixed read-only construction) and codec
//! configuration; the native arm owns the pre-lease phase sequence
//! (ADR-0623, ADR-0738) and the lease. The native arms are native-only;
//! the bytes arm and the shared bundle target tail compile on every
//! target (ADR-0836).

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use relate_core::Result;

use crate::{
    assemble_target, codec, install_config, BundleVfs, SnapshotCodecKind, StoreBacking,
    StoreContainer, StoreTarget, Vfs, DEFAULT_VFS_WAL_PREFIX,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::{NativeVfs, OpenMode};

/// The pre-create codec-configuration gate: a bundle this open will
/// create resolves [`SnapshotCodecKind::created`], so a markdown-only
/// codec configuration is decidable — and refused — before the create
/// materializes the bundle, the same pre-create contract the native arm's
/// pre-lease refusal upholds. An existing bundle keeps the
/// post-resolution install: its store, not this decision, names the codec.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_bundle_pre_lease(
    requested: Option<SnapshotCodecKind>,
    config: Option<&crate::CodecOpenConfig>,
) -> Result<()> {
    codec::open_config::ensure_pre_lease(config, Some(SnapshotCodecKind::created(requested)))
}

/// The bundle arm's own precondition, beside its every other rule: a
/// bundle open never carries a caller-supplied WAL directory. One home for
/// the refusal, shared by the path arm and the bytes arm.
fn reject_bundle_wal_dir(wal_dir: Option<PathBuf>) -> Result<()> {
    if wal_dir.is_some() {
        return Err(relate_core::Error::storage(
            "wal_dir is not supported for .rl single-file databases",
        ));
    }
    Ok(())
}

/// The bundle store-target tail both bundle arms run once the VFS exists:
/// the created-codec base, the store's own evidence resolving the codec,
/// and the codec-configuration install. No native lease stands behind a
/// bundle; the installer's own refusal covers a mismatched configuration
/// (a created-exclusive bundle is removed by the publish path's cleanup).
pub(crate) fn bundle_store_target(
    bundle: Arc<BundleVfs>,
    requested: Option<SnapshotCodecKind>,
    config: Option<crate::CodecOpenConfig>,
) -> Result<StoreTarget> {
    let vfs: Arc<dyn Vfs> = Arc::clone(&bundle) as Arc<dyn Vfs>;
    let wal_vfs = Arc::clone(&vfs);
    let mut target = assemble_target(
        StoreBacking {
            vfs,
            wal_vfs,
            wal_prefix: DEFAULT_VFS_WAL_PREFIX.into(),
            container: StoreContainer::Bundle(bundle),
            wal_native: None,
        },
        SnapshotCodecKind::created(requested),
    );
    let codec = codec::resolve_codec(&target, requested)?;
    target.settle_codec(codec);
    install_config(target, config)
}

/// The `.rl` single-file arm: the pre-create codec-configuration gate,
/// the mode's bundle open, and the target install. No native lease
/// stands behind a bundle. The gate and the open share one `match` on
/// the mode — a mode's gate condition and its open belong together, not
/// bridged by a bool a new mode could desynchronize.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_bundle_uri(
    path: &Path,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<crate::CodecOpenConfig>,
) -> Result<StoreTarget> {
    // The bundle arm's own precondition, beside its every other rule: a
    // bundle open never carries a caller-supplied WAL directory.
    reject_bundle_wal_dir(wal_dir)?;
    // The `.rl` sidecar import (ADR-0719 decision 8) belongs to the
    // writable adopting passes — the adopt-or-create open and ADR-0890's
    // existing-only open — which the mode predicate owns. Read once,
    // here, before every open: the sidecar validates BEFORE the open, so
    // a refused one leaves no bundle the open would otherwise have
    // created. A read-only open leaves the sidecar for the next writable
    // one, and a create-exclusive open is a publish whose own carry
    // decides the destination's file.
    let sidecar = if mode.adopts_existing() {
        crate::store_config::BundleSidecar::read(path)?
    } else {
        None
    };
    let bundle = match mode {
        OpenMode::CreateExclusive => {
            ensure_bundle_pre_lease(requested, config.as_ref())?;
            BundleVfs::open_create_exclusive(path)?
        }
        // The same emptiness fact `open_or_create` initializes on: a
        // missing or zero-length host file is a create.
        OpenMode::OpenOrCreate => {
            if BundleVfs::open_would_initialize(path)? {
                ensure_bundle_pre_lease(requested, config.as_ref())?;
            }
            BundleVfs::open_or_create(path)?
        }
        OpenMode::ReadOnly => BundleVfs::open_read_only(path)?,
        // A writable open of a store that must be there (ADR-0890):
        // never initializes — a missing or zero-length host file fails
        // inside `open_existing` (store-not-found / the load's own
        // invalid-store-file refusal), so the pre-create gate above has
        // no create to gate.
        OpenMode::OpenExisting => BundleVfs::open_existing(path)?,
    };
    let target = bundle_store_target(Arc::new(bundle), requested, config)?;
    // Last, under the bundle's exclusive lock, before the load reads the
    // config: the validated sidecar becomes the in-band copy.
    if let Some(sidecar) = sidecar {
        sidecar.apply(&*target.vfs)?;
    }
    Ok(target)
}

/// The `.rl` bytes arm (ADR-0835), in the two halves the engine sequences
/// like the path open's peek → install → parse order: this is the
/// container half — the in-memory bundle VFS, no host file, no lock, no
/// filesystem touch. The bytes are unvalidated input and are treated
/// exactly as a host file's bytes are: superblock selection, catalog
/// validation, and ownership checks all refuse a malformed container. The
/// bytes form is read-only by construction; a writable store comes from
/// cloning the bytes into a destination.
pub(crate) fn open_bundle_bytes_vfs(
    bytes: &[u8],
    wal_dir: Option<PathBuf>,
) -> Result<Arc<BundleVfs>> {
    reject_bundle_wal_dir(wal_dir)?;
    Ok(Arc::new(BundleVfs::open_read_only_bytes(
        bytes.to_vec().into_boxed_slice(),
    )?))
}

/// Rebase a caller-supplied WAL directory that spells the legacy engine
/// directory onto the adopted spelling: a pre-rename
/// `<root>/.cypherlite/wal` layout meant "the engine's WAL directory",
/// and that directory follows the adoption. Taken verbatim before the
/// rename, the caller's WAL would strand both ways — a fresh vault born
/// carrying both spellings, a legacy vault's WAL renamed away from
/// under the lease pointing at it.
#[cfg(not(target_arch = "wasm32"))]
fn rebase_legacy_wal_dir(root: &Path, wal_dir: PathBuf) -> PathBuf {
    let legacy = root.join(codec::sidecar::LEGACY_ENGINE_DIR);
    match wal_dir.strip_prefix(&legacy) {
        Ok(under) => root.join(codec::sidecar::ENGINE_DIR).join(under),
        Err(_) => wal_dir,
    }
}

/// Admit a never-bootstrapped native directory as a read-only markdown vault
/// with zero disk mutations: no lease, no sidecar, and an empty in-memory WAL
/// so `open_store_readonly` loads the `.md` tree directly. Returns `Ok(None)`
/// whenever the path is missing, non-directory, carries bootstrap/ownership
/// markers, carries classic store evidence, or lacks vault evidence on an
/// unrequested open — letting the normal read-only path produce its exact
/// existing errors.
#[cfg(not(target_arch = "wasm32"))]
fn try_open_unbootstrapped_readonly_markdown(
    path: &Path,
    requested: Option<SnapshotCodecKind>,
) -> Result<Option<StoreTarget>> {
    let evidence_required = match requested {
        Some(SnapshotCodecKind::Markdown) => false,
        Some(_) => return Ok(None),
        None => true,
    };
    if !path.is_dir()
        || crate::native_ownership::has_bootstrap_markers(path)?
        || codec::has_classic_store_evidence_at(path)?
    {
        return Ok(None);
    }
    let dir = crate::native_ownership::resolve_readonly_root(path)?;
    let vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::new(dir.clone()));
    let mut target =
        crate::on_vfs_with_empty_memory_wal(vfs, Some(dir), SnapshotCodecKind::Markdown)?;
    if evidence_required && !codec::folder::has_unbootstrapped_evidence(&target)? {
        return Ok(None);
    }
    let codec = codec::resolve_codec(&target, Some(SnapshotCodecKind::Markdown))?;
    target.settle_codec(codec);
    Ok(Some(target))
}

/// The read-only native pre-lease phase: first refuses an un-adopted legacy
/// markdown sidecar (ADR-0623 pin order), then admits an unbootstrapped
/// markdown vault directly into memory without taking a lease when no
/// explicit WAL directory was requested. Returning `Ok(None)` falls through
/// to the standard leased read-only path (bootstrapped stores and existing
/// error paths).
#[cfg(not(target_arch = "wasm32"))]
fn try_open_readonly_native(
    path: &Path,
    wal_dir: Option<&Path>,
    requested: Option<SnapshotCodecKind>,
) -> Result<Option<StoreTarget>> {
    crate::native_ownership::refuse_unadopted_legacy(path)?;
    if wal_dir.is_some() {
        return Ok(None);
    }
    try_open_unbootstrapped_readonly_markdown(path, requested)
}

/// The native-directory arm: the sequenced phases before the lease —
/// the read-only pre-lease phase (legacy sidecar refusal + unbootstrapped
/// vault admission), the codec hint, the pre-lease configuration gate,
/// the legacy-layout adoption, and the WAL-path resolution with its marker
/// legs — then the mode's lease and the store target.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_native_uri(
    path: &Path,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<crate::CodecOpenConfig>,
) -> Result<StoreTarget> {
    // ADR-0623 / ADR-0807 read-only pre-lease phase: refuses an un-adopted
    // legacy markdown sidecar first (the order the pins assert) and admits a
    // never-bootstrapped markdown vault without taking a lease or mutating
    // disk; `install_config` validates any codec config before returning.
    // Writable adoption stays LAST, immediately before the lease, so a
    // refused open never renames the user's directory.
    if mode == OpenMode::ReadOnly {
        if let Some(target) = try_open_readonly_native(path, wal_dir.as_deref(), requested)? {
            return install_config(target, config);
        }
    }
    // One hint decision, derived once: the codec whose evidence this open
    // proves before the lease — `Some(Markdown)` when the open is markdown
    // (requested, or an engine-written sidecar at either spelling says
    // so), otherwise `None`: no evidence, the classic family's shared
    // `wal/` layout. The either-spelling probe is what lets the
    // adoption run last: no check below needs the rename to have
    // happened. The bundle arm does not read the hint at all: a
    // created bundle resolves `SnapshotCodecKind::created(requested)`,
    // so it hands the codec-config gate that proof directly.
    // `resolve_codec` after the lease stays authoritative for every
    // other conflict shape.
    let hint = codec::sidecar::prepare_lease(path, requested)?;
    // The codec-specific open-time configuration installs — or is
    // refused — before the lease below materializes a WAL directory and
    // its role marker, so a refused open on a fresh path leaves nothing
    // behind (the fail-before-lease contract the CSV and memory-limit
    // knobs established).
    codec::open_config::ensure_pre_lease(config.as_ref(), hint.or(requested))?;
    // The last step before the lease (ADR-0623, ADR-0738): every check
    // that can still refuse this open has spoken — now the writable
    // pass adopts the root's legacy layout, markers first then the
    // engine directory (the one sequenced entry), and the lease below
    // locks the adopted layout.
    if mode.adopts_existing() {
        crate::native_ownership::adopt_legacy_layout(path)?;
    }
    // Computed after the adoption, so a caller-supplied WAL path under
    // the legacy engine spelling rebases onto the spelling the store
    // now carries: the pre-rename `<root>/.cypherlite/wal` layout this
    // entry point supported meant "the engine's WAL directory", and
    // that directory follows the adoption — taken verbatim before the
    // rename, it stranded the caller's WAL both ways (a fresh vault was
    // born carrying both spellings; a legacy vault's WAL was renamed
    // away from under the lease pointing at it).
    let wal_path = match wal_dir {
        Some(dir) => rebase_legacy_wal_dir(path, dir),
        // The hint codec's `wal_dir` owns the directory layout for both
        // arms (ADR-0406 §3); no evidence takes the build default's, the
        // classic codecs' shared `wal/`.
        None => path.join(hint.unwrap_or(SnapshotCodecKind::Json).wal_dir()),
    };
    // ADR-0738's post-WAL phase, after the WAL path is resolved (the
    // engine-directory rename above may have just moved the tree the
    // WAL markers live in). The writable adopting passes share the
    // WAL-marker adoption — a cheap no-op re-probe when the WAL is the
    // root the root leg already adopted — which the mode predicate owns,
    // hoisted above the per-mode lease dispatch so "which modes adopt"
    // is stated once. The read-only leg never adopts and refuses closed
    // naming the one writable open that adopts it; the create-exclusive
    // leg keeps its populated-directory refusal.
    if mode.adopts_existing() {
        crate::native_ownership::adopt_legacy_markers(&wal_path)?;
    }
    let (dir, wal, lease) = match mode {
        OpenMode::OpenOrCreate => crate::native_ownership::lease_adopting(path, &wal_path)?,
        OpenMode::OpenExisting => crate::native_ownership::lease_existing(path, &wal_path)?,
        OpenMode::ReadOnly => {
            crate::native_ownership::refuse_unadopted_legacy_markers(path, &wal_path)?;
            crate::native_ownership::lease_readonly(path, &wal_path)?
        }
        OpenMode::CreateExclusive => crate::native_ownership::lease_creating(path, &wal_path)?,
    };
    let vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::with_lease(dir.clone(), Arc::clone(&lease)));
    // The default root/wal can be an alias. Never resolve that alias again
    // after leasing its canonical target, including on WAL open and rotation.
    let wal_vfs: Arc<dyn Vfs> = Arc::new(NativeVfs::with_lease(wal.clone(), lease));
    let mut target = crate::assemble_target(
        crate::StoreBacking {
            vfs,
            wal_vfs,
            wal_prefix: String::new(),
            container: StoreContainer::NativeDir(dir),
            wal_native: Some(wal),
        },
        SnapshotCodecKind::created(requested),
    );
    let codec = codec::resolve_codec(&target, requested)?;
    target.settle_codec(codec);
    install_config(target, config)
}
