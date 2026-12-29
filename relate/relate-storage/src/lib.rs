mod checkpoint;
mod codec;
#[cfg(not(target_arch = "wasm32"))]
mod file_lock;
#[cfg(not(target_arch = "wasm32"))]
mod info;
mod manifest;
#[cfg(not(target_arch = "wasm32"))]
mod native_ownership;
mod open;
mod open_uri;
mod schema_files;
mod snapshot;
mod store_config;
mod version;
mod vfs;
mod wal;

use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use native_ownership::reset_native_with;
#[cfg(not(target_arch = "wasm32"))]
pub use native_ownership::{take_writer_lease, WriterLease};
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use native_ownership::{
    LEGACY_LOCK_MARKER, LEGACY_ROOT_ROLE, LEGACY_WAL_ROLE, LEGACY_WRITER_LEASE, LOCK_MARKER,
    ROOT_ROLE, WAL_ROLE, WRITER_LEASE,
};
use relate_core::{Error, Result};

pub use checkpoint::{
    checkpoint, checkpoint_at, checkpoint_at_image, checkpoint_with_lsn, has_published_snapshot,
    init_empty_wal, published_checkpoint_lsn, snapshot_data_bytes,
};
pub use codec::cut::{CheckpointCut, Rewrite};
pub use codec::folder::check_commit as check_folder_commit;
#[cfg(not(target_arch = "wasm32"))]
pub use codec::folder::recorded_folder_codec;
pub use codec::folder::{
    recorded_codec_name, recorded_implicit_keys, FolderKeys, FolderOpen, FolderTouch, PendingWrites,
};
pub use codec::markdown::recorded_body_properties;
pub use codec::markdown::MarkdownBodyProperties;
pub use codec::open_config::CodecOpenConfig;
pub(crate) use codec::target_codec::TargetCodec;
pub use codec::vortex::shard_object_name;
/// The Vortex shard codec's install hook (ADR-0665), compiled only behind
/// the `vortex-store` feature (ADR-0703).
#[cfg(feature = "vortex-store")]
#[doc(hidden)]
pub use codec::vortex_shard::install as install_vortex_shard_codec;
pub use codec::SnapshotCodecKind;
pub use codec::{check_view_file_name, ViewNameRefusal};
/// The shard-codec install hook the experiment crate calls (ADR-0665),
/// with the encode/decode types its signature names.
#[doc(hidden)]
pub use codec::{install_shard_codec, ShardDecode, ShardEncode};
#[cfg(not(target_arch = "wasm32"))]
pub use info::{
    store_info, store_info_target, store_info_uri, StoreConstraintInfo, StoreIndexInfo, StoreInfo,
    StoreInfoReport, StoreLayout, StoreSnapshot, TargetStoreInfo,
};
pub use manifest::Manifest;
pub use open::{
    load, load_with_wal, open_follower_wal, open_store, open_store_readonly, open_writer_wal,
};
#[doc(hidden)]
pub use open::{
    open_store_for_mode, open_store_for_mode_with_reverse_maps, open_store_notifying,
    open_store_readonly_with_ontology, open_store_with_report, open_writer_wal_notifying,
    OpenAdmission, OpenReport, OpenedStore, ReadonlyStore,
};
/// The preview-feature set type [`StoreConfig::preview`] returns —
/// re-exported so the declaration's type is nameable where the config
/// travels (ADR-0719).
pub use relate_core::PreviewFeatures;
pub use relate_core::{
    cypher_to_value, plan_value_to_cypher, value_to_cypher, MAX_PLAN_WIRE_DEPTH,
};
pub use relate_model::folder_codec::{
    CodecState, DecodeInput, Decoded, EncodeInput, Encoded, FolderCodec,
};
#[cfg(parquet_codec)]
pub use snapshot::native::{window_width, DEFAULT_SHARD_TARGET_BYTES};
pub use snapshot::{CommittedIndex, CommittedSchema, ShardPart};
pub use store_config::carry as carry_committed_files;
/// The publish/clone carry (ADR-0719): the store's committed files —
/// the config file, and into a markdown destination the committed
/// ontology file — read once at the cut and written verbatim into a
/// destination the engine is creating.
#[doc(hidden)]
pub use store_config::CarriedConfig;
pub use store_config::{
    peek_directory_codec_name, peek_directory_config, peek_preflight_config, peek_vfs_config,
    DeclaredCodec, StoreConfig, LOADED_STORE_CONFIG_FILE,
};
/// The typed marker a checkpoint dump reports — nameable at the crate
/// root because the `checkpoint` family above hands it to every caller.
pub use version::PublishedMarker;
pub use vfs::BundleVfs;
#[cfg(not(target_arch = "wasm32"))]
pub use vfs::NativeVfs;
pub use vfs::{
    atomic_write, is_bundle_path, read_to_vec, removal_segments, MemoryVfs, Removal, Vfs,
    VfsEntryKind, VfsFile, VfsMeta, VfsOpen, BUNDLE_EXTENSION, LEGACY_BUNDLE_EXTENSION,
};
#[doc(hidden)]
pub use wal::wal_data_bytes;
#[doc(hidden)]
pub use wal::ONTOLOGY_MAGIC;
#[doc(hidden)]
pub use wal::{check_payload_cap, MAGIC, MAX_RECORD_PAYLOAD};
pub use wal::{
    AppendCommitStats, EncodedOps, PayloadTally, TrimmedTail, Wal, WalCatchUp, WalPreflight,
    WalRecord,
};

/// Physical or virtual container behind a [`StoreTarget`]: one closed
/// discriminator replacing separate root/bundle/private-memory flags so
/// illegal combinations are unrepresentable.
#[derive(Clone)]
pub(crate) enum StoreContainer {
    NativeDir(PathBuf),
    Bundle(#[cfg_attr(target_arch = "wasm32", allow(dead_code))] Arc<BundleVfs>),
    /// The engine built this store's `MemoryVfs` itself (`:memory:`) and no
    /// caller holds a handle to it, so no later open can read it back
    /// (ADR-0105).
    Memory,
    /// Caller-supplied VFS (`Database::open_vfs`, ADR-0145): can be reopened
    /// by its caller, so it is never private memory.
    Vfs,
}

impl std::fmt::Debug for StoreContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NativeDir(root) => f.debug_tuple("NativeDir").field(root).finish(),
            Self::Bundle(_) => f.write_str("Bundle"),
            Self::Memory => f.write_str("Memory"),
            Self::Vfs => f.write_str("Vfs"),
        }
    }
}

/// Parquet snapshot + WAL on a [`Vfs`] (ADR-0072). `:memory:` is `MemoryVfs`.
#[derive(Clone)]
pub struct StoreTarget {
    pub(crate) vfs: Arc<dyn Vfs>,
    wal_vfs: Arc<dyn Vfs>,
    wal_prefix: String,
    container: StoreContainer,
    wal_native: Option<PathBuf>,
    pub(crate) codec: TargetCodec,
}

/// The destination-already-exists storage error (ADR-0161): the typed
/// [`Error::DestinationExists`] refusal, whose one body rendering lives
/// with the variant in `relate_core` (`destination_exists_text`).
// The wasm32 build's bundle opens have no destination-exists admission
// (no host paths), so the helper's native callers are the only ones.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn destination_exists(path: &Path) -> Error {
    Error::DestinationExists {
        verb: None,
        detail: Some(path.display().to_string()),
    }
}

/// The store-not-found refusal (ADR-0890): the typed
/// [`Error::StoreNotFound`] an existing-only open raises for a store
/// that is not there — the twin of [`destination_exists`], whose one
/// body rendering likewise lives with the variant in `relate_core`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn store_not_found(path: &Path) -> Error {
    Error::StoreNotFound {
        detail: Some(path.display().to_string()),
    }
}

/// The read-only open's missing-store text — one home for the
/// `database not found: <path>` refusal the read-only bundle open, the
/// cold store-info read and the bundle host's existing-entry admits
/// share.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn missing_database(path: &Path) -> Error {
    Error::storage(format!("database not found: {}", path.display()))
}

/// `error` with its message rewritten by `f`, keeping its variant and so
/// its display prefix: the free-text messages of a failed storage read,
/// `Storage` and `Io`, are rewritten; every other variant keeps its payload
/// verbatim (ADR-0127 Decision 4). The one primitive under
/// [`storage_context`] and the version module's `with_version_context`:
/// where the context goes is the caller's choice, which variants take it is
/// decided here.
pub(crate) fn map_message(error: Error, f: impl FnOnce(String) -> String) -> Error {
    match error {
        Error::Storage(message) => Error::Storage(f(message)),
        Error::Io(message) => Error::Io(f(message)),
        other => other,
    }
}

/// `error` with `context`, naming what was being read, put before its
/// message ([`map_message`]).
pub(crate) fn storage_context(error: Error, context: impl std::fmt::Display) -> Error {
    map_message(error, |message| format!("{context}: {message}"))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn join_or_resume<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    match handle.join() {
        Ok(outcome) => outcome,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// How a filesystem URI opens its destination (ADR-0136 read-only,
/// ADR-0161 exclusive create, ADR-0890 existing-only writable). One
/// enum, not two booleans: the meaningless
/// read-only-plus-exclusive-create combination is unrepresentable.
/// Public as the mode [`StoreTarget::from_vfs_with_codec_opening`]
/// threads — the typed twin of the writability bool it replaces, so no
/// call site negates a read-only predicate into it. The older
/// bool-typed wrappers ([`parse_uri_opening_with_config`],
/// [`parse_uri_opening`], [`parse_uri_creating`]) remain their
/// public spellings and map onto this enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Adopt an existing store or create a missing one.
    OpenOrCreate,
    /// Shared locks on an existing store; never creates (ADR-0136).
    ReadOnly,
    /// The destination must not exist; this call creates it (ADR-0161).
    CreateExclusive,
    /// A writable open of a store that must already be there
    /// (ADR-0890): the destination is never created — a missing or
    /// empty store refuses with the typed
    /// [`Error::StoreNotFound`](relate_core::Error::StoreNotFound)
    /// and the lease opens the existing identity marker without a
    /// create.
    OpenExisting,
}

impl OpenMode {
    /// Whether this construction adopts an existing store (and so runs
    /// the writable legacy-layout adoption): `OpenOrCreate` and the
    /// ADR-0890 `OpenExisting`. One predicate, so the adopting sites
    /// never regroup the variants by hand.
    pub(crate) fn adopts_existing(self) -> bool {
        matches!(self, OpenMode::OpenOrCreate | OpenMode::OpenExisting)
    }
}

/// Whether `uri` names the in-memory store: `:memory:` or the empty string
/// — the same classification `parse_uri_opening_mode` applies (ADR-0163 §5). Pure
/// string math, so it is available on every target like [`is_bundle_path`].
///
/// ```
/// use relate_storage::is_memory_uri;
/// assert!(is_memory_uri(":memory:"));
/// assert!(is_memory_uri(""));
/// assert!(!is_memory_uri("./db"));
/// ```
pub fn is_memory_uri(uri: &str) -> bool {
    uri == ":memory:" || uri.is_empty()
}

pub fn parse_uri(uri: &str) -> Result<StoreTarget> {
    parse_uri_with_options(uri, None, None)
}

pub fn parse_uri_with_wal(uri: &str, wal_dir: Option<PathBuf>) -> Result<StoreTarget> {
    parse_uri_with_options(uri, wal_dir, None)
}

pub fn parse_uri_with_options(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
) -> Result<StoreTarget> {
    parse_uri_opening(uri, wal_dir, requested, false)
}

/// [`parse_uri_opening`] plus a codec-specific open-time configuration
/// ([`CodecOpenConfig`], ADR-0460). The configuration installs — or is
/// refused — **before the native lease materializes any state**, so a
/// failed open on a fresh path leaves nothing behind; the markdown
/// vault's body-property configuration is the one cargo today.
pub fn parse_uri_opening_with_config(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    read_only: bool,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    let mode = if read_only {
        OpenMode::ReadOnly
    } else {
        OpenMode::OpenOrCreate
    };
    parse_uri_opening_mode(uri, wal_dir, requested, mode, config)
}

/// [`parse_uri_with_options`] plus a read-only open (ADR-0136).
///
/// `read_only` does not create a missing store and takes shared locks on an
/// existing native directory or `.rl` host file.
pub fn parse_uri_opening(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    read_only: bool,
) -> Result<StoreTarget> {
    parse_uri_opening_with_config(uri, wal_dir, requested, read_only, None)
}

/// [`parse_uri_with_options`] whose destination is created exclusively
/// (ADR-0161).
///
/// The destination must not exist: a `.rl` host file or native directory
/// already there — including one that races into the create window, or a
/// symlinked final component, which is never followed — fails with the
/// typed [`Error::DestinationExists`](relate_core::Error::DestinationExists)
/// refusal instead of being adopted. Ordinary opens keep adopting
/// existing stores.
pub fn parse_uri_creating(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
) -> Result<StoreTarget> {
    parse_uri_creating_with_config(uri, wal_dir, requested, None)
}

/// [`parse_uri_creating`] plus a codec-specific open-time configuration
/// ([`CodecOpenConfig`]): installed — or refused — before the
/// destination's lease or bundle create, so a refused configuration
/// never created the destination it would have been ignored on.
pub fn parse_uri_creating_with_config(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    parse_uri_opening_mode(uri, wal_dir, requested, OpenMode::CreateExclusive, config)
}

/// The bytes form of a `.rl` bundle open (ADR-0835), container half:
/// `bytes` are the exact contents of a `.rl` single-file bundle, parsed
/// into an in-memory bundle VFS — no host file, no lock, no filesystem
/// touch. `wal_dir` is refused exactly as a `.rl` path open refuses it.
/// A malformed container is a typed [`Error::Storage`], never an empty
/// database. The concrete `BundleVfs` keeps the bytes-form provenance in
/// the type; the caller owns the sequencing between this and
/// [`parse_bundle_bytes_with_vfs`]: a store-committed config peeked
/// through the returned VFS may need to act (the Vortex shard-codec
/// install) before the target half resolves the codec.
#[doc(hidden)]
pub fn bundle_bytes_vfs(bytes: &[u8], wal_dir: Option<PathBuf>) -> Result<Arc<BundleVfs>> {
    open_uri::open_bundle_bytes_vfs(bytes, wal_dir)
}

/// The bytes form's target half: the store target over the VFS
/// [`bundle_bytes_vfs`] returned — the same evidence-resolved codec and
/// codec-configuration install the `.rl` path arm runs.
#[doc(hidden)]
pub fn parse_bundle_bytes_with_vfs(
    vfs: Arc<BundleVfs>,
    requested: Option<SnapshotCodecKind>,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    open_uri::bundle_store_target(vfs, requested, config)
}

/// The export destination of a `.rl` publish (ADR-0935): `publish` writes
/// into a fresh writable in-memory bundle VFS — no host file, no lock —
/// and the answer is that bundle's exact `.rl` container image, taken
/// back out of the owned destination by move (the buffer the publish
/// wrote, not a re-read copy). The one seam `Database::export_bundle`
/// crosses, hidden like [`bundle_bytes_vfs`]: a public in-memory
/// constructor and image accessor would name backings (a host file, the
/// read-only bytes form) the export destination can never be.
#[doc(hidden)]
pub fn export_bundle_image(publish: impl FnOnce(Arc<BundleVfs>) -> Result<()>) -> Result<Vec<u8>> {
    BundleVfs::export_bundle_image(publish)
}

/// The one mode-typed open entry: every [`OpenMode`] construction —
/// the adopt-or-create, read-only, exclusive-create and ADR-0890
/// existing-only opens — resolves here, beside a codec-specific
/// open-time configuration ([`CodecOpenConfig`], ADR-0460) that
/// installs — or is refused — **before the native lease materializes
/// any state**, so a failed open on a fresh path leaves nothing
/// behind. The bool-typed wrappers above ([`parse_uri_opening`],
/// [`parse_uri_creating`]) map their one knob onto this entry.
pub fn parse_uri_opening_mode(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    if is_memory_uri(uri) {
        // No lease to protect; the installer's own refusal covers a
        // mismatched configuration. `memory_store_for_mode` establishes
        // the empty in-memory WAL at construction for read-only opens so
        // `open_store_for_mode` dispatches purely on `OpenMode`.
        let store = memory_store_for_mode(SnapshotCodecKind::created(requested), mode)?;
        return install_config(store, config);
    }
    if let Some(codec) = requested {
        codec::check_available(codec)?;
    }
    reject_remote_scheme(uri)?;
    parse_filesystem_uri(uri, wal_dir, requested, mode, config)
}

/// The post-construction install half of the config threading: the
/// [`StoreTarget::with_codec_config`] validator (a mismatch is already
/// impossible where the pre-lease refusal ran).
fn install_config(store: StoreTarget, config: Option<CodecOpenConfig>) -> Result<StoreTarget> {
    match config {
        Some(config) => store.with_codec_config(config),
        None => Ok(store),
    }
}

// wasm32 has no filesystem access; only `:memory:` opens.
#[cfg(target_arch = "wasm32")]
const WASM_FS_UNAVAILABLE: &str = "filesystem URIs are not available in wasm; use :memory:";

#[cfg(target_arch = "wasm32")]
fn parse_filesystem_uri(
    _uri: &str,
    _wal_dir: Option<PathBuf>,
    _requested: Option<SnapshotCodecKind>,
    _mode: OpenMode,
    _config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    Err(Error::storage(WASM_FS_UNAVAILABLE))
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_filesystem_uri(
    uri: &str,
    wal_dir: Option<PathBuf>,
    requested: Option<SnapshotCodecKind>,
    mode: OpenMode,
    config: Option<CodecOpenConfig>,
) -> Result<StoreTarget> {
    let path = PathBuf::from(filesystem_uri_path(uri));
    if is_bundle_path(&path) {
        return open_uri::open_bundle_uri(&path, wal_dir, requested, mode, config);
    }
    open_uri::open_native_uri(&path, wal_dir, requested, mode, config)
}

const DEFAULT_VFS_WAL_PREFIX: &str = "wal";

pub fn memory_store() -> StoreTarget {
    on_vfs(Arc::new(MemoryVfs::new()), SnapshotCodecKind::default()).into_private_memory()
}

/// `:memory:` store with an explicit codec. Fails closed with a `Storage`
/// error when `codec` is not compiled into this build (ADR-0105).
///
/// ```
/// use relate_storage::{memory_store_with_codec, SnapshotCodecKind};
///
/// assert!(memory_store_with_codec(SnapshotCodecKind::Json).is_ok());
/// assert_eq!(
///     memory_store_with_codec(SnapshotCodecKind::Parquet).is_ok(),
///     SnapshotCodecKind::Parquet.is_compiled()
/// );
/// ```
pub fn memory_store_with_codec(codec: SnapshotCodecKind) -> Result<StoreTarget> {
    memory_store_for_mode(codec, OpenMode::OpenOrCreate)
}

fn memory_store_for_mode(codec: SnapshotCodecKind, mode: OpenMode) -> Result<StoreTarget> {
    codec::check_available(codec)?;
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    let target = match mode {
        OpenMode::ReadOnly => readonly_vfs_target(vfs, None, codec)?,
        // A `:memory:` store has no prior destination on disk, so
        // `CreateExclusive` coincides with `OpenOrCreate`.
        OpenMode::OpenOrCreate | OpenMode::CreateExclusive => on_vfs(vfs, codec),
        // `:memory:` is never preexisting (ADR-0890 decision 2): an
        // existing-only open has nothing to find, and the refusal is
        // the typed store-not-found — never a fresh store minted to
        // satisfy the mode.
        OpenMode::OpenExisting => return Err(Error::StoreNotFound { detail: None }),
    };
    Ok(target.into_private_memory())
}

pub(crate) fn on_vfs(vfs: Arc<dyn Vfs>, codec: SnapshotCodecKind) -> StoreTarget {
    let wal_vfs = Arc::clone(&vfs);
    assemble_target(
        StoreBacking {
            vfs,
            wal_vfs,
            wal_prefix: DEFAULT_VFS_WAL_PREFIX.into(),
            container: StoreContainer::Vfs,
            wal_native: None,
        },
        codec,
    )
}

/// Where a target's store and WAL live — every field of a
/// [`StoreTarget`] but the codec and what the codec settles.
pub(crate) struct StoreBacking {
    pub(crate) vfs: Arc<dyn Vfs>,
    pub(crate) wal_vfs: Arc<dyn Vfs>,
    pub(crate) wal_prefix: String,
    pub(crate) container: StoreContainer,
    pub(crate) wal_native: Option<PathBuf>,
}

/// The one target constructor: the backing with `codec` settled
/// through [`StoreTarget::settle_codec`] — every construction site
/// states the codec it opens as, never a placeholder.
pub(crate) fn assemble_target(backing: StoreBacking, codec: SnapshotCodecKind) -> StoreTarget {
    let StoreBacking {
        vfs,
        wal_vfs,
        wal_prefix,
        container,
        wal_native,
    } = backing;
    StoreTarget {
        vfs,
        wal_vfs,
        wal_prefix,
        container,
        wal_native,
        codec: TargetCodec::from_kind(codec),
    }
}

/// Construct a read-only [`StoreTarget`] over `vfs` for `codec`: when the
/// target carries no WAL segments and no published snapshot, and `codec`
/// admits a virtual read-only WAL on this VFS (ADR-0807), attach a fresh empty
/// in-memory WAL so [`open_store_readonly`] loads with zero writes to `vfs`.
/// Otherwise keep `vfs` as the WAL backing so existing segments replay or a
/// durable WAL-less store fails closed per ADR-0136.
fn readonly_vfs_target(
    vfs: Arc<dyn Vfs>,
    native_root: Option<PathBuf>,
    codec: SnapshotCodecKind,
) -> Result<StoreTarget> {
    let container = match native_root {
        Some(dir) => StoreContainer::NativeDir(dir),
        None => StoreContainer::Vfs,
    };
    let wal_vfs = Arc::clone(&vfs);
    let target = assemble_target(
        StoreBacking {
            vfs,
            wal_vfs,
            wal_prefix: DEFAULT_VFS_WAL_PREFIX.into(),
            container,
            wal_native: None,
        },
        codec,
    );
    let (wal_vfs, wal_prefix) = target.wal_vfs();
    let ops = codec::codec_ops(codec);
    let use_virtual_wal = !wal::has_segments(&*wal_vfs, wal_prefix)?
        && !(ops.has_published_snapshot)(&target)?
        && (ops.admits_virtual_readonly_wal)(&target)?;
    if use_virtual_wal {
        let root = target.filesystem_dir().map(Path::to_path_buf);
        return on_vfs_with_empty_memory_wal(target.vfs, root, codec);
    }
    Ok(target)
}

/// Construct a read-only target backed by `vfs` (and optional `native_root`)
/// paired with a fresh empty in-memory WAL so [`open_store_readonly`] loads
/// with zero writes to `vfs`.
pub(crate) fn on_vfs_with_empty_memory_wal(
    vfs: Arc<dyn Vfs>,
    native_root: Option<PathBuf>,
    codec: SnapshotCodecKind,
) -> Result<StoreTarget> {
    let (wal_vfs, wal_prefix) = wal::empty_memory_wal_vfs()?;
    let container = match native_root {
        Some(dir) => StoreContainer::NativeDir(dir),
        None => StoreContainer::Vfs,
    };
    Ok(assemble_target(
        StoreBacking {
            vfs,
            wal_vfs,
            wal_prefix: wal_prefix.into(),
            container,
            wal_native: None,
        },
        codec,
    ))
}

pub fn wal_dir(target: &StoreTarget) -> Option<&Path> {
    target.wal_native.as_deref()
}

#[cfg(target_arch = "wasm32")]
pub fn adopt_native_default_wal(_root: &Path) -> Result<()> {
    Err(Error::storage(WASM_FS_UNAVAILABLE))
}

/// Explicit offline adoption of a legacy Native directory's direct `wal/`.
///
/// Call only after verifying that `root/wal` belongs to `root` and closing
/// both owners. Segment magic cannot distinguish a WAL from an independent
/// legacy root that used root == WAL. Requires a root marker or root snapshot
/// evidence and a physical direct WAL with segment magic; holds both exclusive
/// leases while syncing their stable role markers. No data bytes are moved or
/// replayed. Ordinary open and reset never make this ownership assertion.
/// See ADR-0090 and `docs/api/rust/spec.md`.
#[cfg(not(target_arch = "wasm32"))]
pub fn adopt_native_default_wal(root: &Path) -> Result<()> {
    native_ownership::adopt_default_wal(root)
}

/// Manual because the trait-object fields cannot derive it: the
/// identifying facts only — the codec, and whether a native root
/// stands behind the store.
impl std::fmt::Debug for StoreTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreTarget")
            .field("codec", &self.codec.kind())
            .field("container", &self.container)
            .finish()
    }
}

impl StoreTarget {
    /// Snapshot and WAL on one caller-supplied [`Vfs`] (ADR-0145).
    ///
    /// The WAL prefix is `wal`. There is no native directory, so follow and
    /// `wal_dir` do not apply. The codec is [`SnapshotCodecKind::default`]
    /// (JSON on wasm32), which every build can write.
    pub fn from_vfs(vfs: Arc<dyn Vfs>) -> Self {
        on_vfs(vfs, SnapshotCodecKind::default())
    }

    /// [`from_vfs`](Self::from_vfs) with an explicit codec. A codec this build
    /// cannot write fails before the store is returned.
    ///
    /// The constructor is ADR-0623's writable pass on a caller-supplied
    /// VFS ([`from_vfs_with_codec_opening`](Self::from_vfs_with_codec_opening)
    /// at [`OpenMode::OpenOrCreate`]): a legacy `.cypherlite/` engine
    /// directory is adopted through one [`Vfs::rename`] before the
    /// sidecar is first read, with the same shape classification and
    /// refusals as the native adoption. [`from_vfs`] never adopts — it
    /// cannot fail — so the cold reads keep theirs.
    pub fn from_vfs_with_codec(vfs: Arc<dyn Vfs>, codec: SnapshotCodecKind) -> Result<Self> {
        Self::from_vfs_with_codec_opening(vfs, codec, OpenMode::OpenOrCreate, None)
    }

    /// [`from_vfs_with_codec`](Self::from_vfs_with_codec) carrying the
    /// open's mode and codec-specific open-time configuration — the
    /// `parse_uri_opening_with_config` shape for a caller-supplied VFS:
    /// the configuration is gated **before** ADR-0623's pre-read step,
    /// so a config-refused construction never reaches the writable
    /// leg's adoption rename — the native leg's fail-before-mutation
    /// order (every refusing check first, the rename last), shared by
    /// both legs. A writable construction adopts a legacy `.cypherlite/`
    /// engine directory; a read-only one refuses an un-adopted legacy
    /// markdown sidecar and leaves the mirror-only legacy shape (a
    /// classic store's schema mirror alone) inert — never renaming,
    /// exactly as the native read-only open behaves; a create-exclusive
    /// construction refuses a VFS that holds any entry at all — the
    /// pool spelling of ADR-0161's exclusive create (ADR-0836) — and
    /// never reaches the adoption. On a read-only open with no WAL
    /// segments and no published snapshot yet, a target whose codec admits a
    /// virtual read-only WAL (non-durable VFS, or an unbootstrapped markdown
    /// vault per ADR-0807) is paired with a fresh empty in-memory WAL so
    /// loading never mutates the caller's VFS, while a bootstrapped store or a
    /// durable classic VFS without a WAL still fails closed per ADR-0136.
    /// `None` configures nothing and gates nothing.
    pub fn from_vfs_with_codec_opening(
        vfs: Arc<dyn Vfs>,
        codec: SnapshotCodecKind,
        mode: OpenMode,
        config: Option<CodecOpenConfig>,
    ) -> Result<Self> {
        codec::check_available(codec)?;
        // The codec-configuration gate runs before the pre-read step:
        // the writable leg's adoption rename is a mutation, and a
        // config-refused construction must leave the caller's tree
        // untouched. The requested codec is the gate's proof — it is
        // the codec this construction resolves, mirroring the native
        // leg's `ensure_pre_lease(hint.or(requested))`.
        codec::open_config::ensure_pre_lease(config.as_ref(), Some(codec))?;
        codec::sidecar::prepare_legacy_engine_dir_vfs(&*vfs, mode)?;
        let target = match mode {
            OpenMode::ReadOnly => readonly_vfs_target(vfs, None, codec)?,
            // The pool spellings of the create modes (ADR-0836,
            // ADR-0890 decision 2): a VFS has no path to refuse, so the
            // mode itself carries the contract — `CreateExclusive`
            // needs an empty pool (the destination-exists refusal the
            // publish paths frame with their verb), `OpenExisting` a
            // pool holding at least one entry (the store-not-found
            // spelling of a missing path). One emptiness probe decides.
            OpenMode::CreateExclusive => {
                if !vfs.list_dir("")?.is_empty() {
                    return Err(Error::DestinationExists {
                        verb: None,
                        detail: None,
                    });
                }
                on_vfs(vfs, codec)
            }
            OpenMode::OpenExisting => {
                if vfs.list_dir("")?.is_empty() {
                    return Err(Error::StoreNotFound { detail: None });
                }
                on_vfs(vfs, codec)
            }
            OpenMode::OpenOrCreate => on_vfs(vfs, codec),
        };
        install_config(target, config)
    }

    /// In-process WAL (`:memory:`). No timed checkpoint (ADR-0041).
    pub fn wal_is_memory(&self) -> bool {
        !self.wal_vfs.durable()
    }

    /// Both the snapshot VFS and the WAL are durable, so migrate-on-open
    /// may rewrite the store (ADR-0127 Decision 7: `:memory:` never
    /// migrates).
    pub(crate) fn is_fully_durable(&self) -> bool {
        self.vfs.durable() && !self.wal_is_memory()
    }

    /// Filesystem database directory, when this store is a native directory.
    pub fn filesystem_dir(&self) -> Option<&Path> {
        match &self.container {
            StoreContainer::NativeDir(root) => Some(root.as_path()),
            StoreContainer::Bundle(_) | StoreContainer::Memory | StoreContainer::Vfs => None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn container(&self) -> &StoreContainer {
        &self.container
    }

    pub fn vfs(&self) -> Arc<dyn Vfs> {
        Arc::clone(&self.vfs)
    }

    /// Whether nothing outside the engine can read this store back: it is a
    /// `:memory:` store on a `MemoryVfs` the engine built and keeps. Only
    /// such a store may drop WAL rows without a snapshot (ADR-0105); a
    /// caller-supplied VFS can be reopened, so it never is.
    pub fn is_private_memory(&self) -> bool {
        matches!(self.container, StoreContainer::Memory)
    }

    fn into_private_memory(mut self) -> Self {
        self.container = StoreContainer::Memory;
        self
    }
    pub(crate) fn wal_vfs(&self) -> (Arc<dyn Vfs>, &str) {
        (Arc::clone(&self.wal_vfs), self.wal_prefix.as_str())
    }

    /// The directory holding engine state — the codec's
    /// one typed layout fact ([`SnapshotCodecKind::engine_dir`]).
    pub fn engine_dir(&self) -> Option<&'static str> {
        self.codec.kind().engine_dir()
    }

    pub fn snapshot_codec(&self) -> SnapshotCodecKind {
        self.codec.kind()
    }
}

/// The one place a `file://` prefix is stripped: every filesystem-URI caller
/// (open, reset, cold info) shares it. Call only after the remote-scheme
/// check; a bare path passes through unchanged.
fn filesystem_uri_path(uri: &str) -> &str {
    uri.strip_prefix("file://").unwrap_or(uri)
}

/// The local filesystem path for a store URI, with the classification
/// folded in (so no caller re-reads the string): `Ok(None)` for a memory
/// URI, `Ok(Some(path))` for a filesystem path or `file://` URI, `Err` for
/// a remote scheme — the same classification `parse_uri_opening_mode` applies at
/// open. Surface-side sibling files (the auth token, ADR-0232) resolve
/// through here.
pub fn local_uri_path(uri: &str) -> Result<Option<&str>> {
    if is_memory_uri(uri) {
        return Ok(None);
    }
    if let Some(scheme) = remote_scheme(uri) {
        return Err(Error::storage(unsupported_remote_uri(scheme)));
    }
    Ok(Some(filesystem_uri_path(uri)))
}

fn remote_scheme(uri: &str) -> Option<&str> {
    if let Some((scheme, _)) = uri.split_once("://") {
        return valid_scheme(scheme).filter(|s| !s.eq_ignore_ascii_case("file"));
    }
    // A `scheme:/path` typo (single slash) must never fall through to the
    // filesystem branch, where it would create a literal `s3:` directory
    // relative to the process cwd.
    let (head, rest) = uri.split_once(':')?;
    if head.is_empty() || head.contains('/') || head.contains('\\') {
        return None;
    }
    // Windows absolute paths start with a drive letter: a single ASCII alpha
    // character, `:`, then a path separator (`C:\db`, `C:/db`). That is a
    // filesystem path, never a URI scheme — the lib tests open tempdir paths
    // of this shape on the windows-latest CI leg.
    if head.len() == 1 && (rest.starts_with('\\') || rest.starts_with('/')) {
        return None;
    }
    valid_scheme(head).filter(|s| !s.eq_ignore_ascii_case("file"))
}

fn valid_scheme(scheme: &str) -> Option<&str> {
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .then_some(scheme)
}

fn unsupported_remote_uri(scheme: &str) -> String {
    if scheme.eq_ignore_ascii_case("s3") {
        "s3:// is not an engine URI; object storage belongs to clients implementing embedded Relate"
            .into()
    } else {
        format!(
            "unsupported URI scheme {scheme}:// (engine URIs are :memory:, a filesystem path, or file://)"
        )
    }
}

/// The one remote-scheme rejection: every filesystem-URI entry point — open
/// ([`parse_uri_opening_mode`]), reset ([`reset_uri`]) and the cold store-info read
/// ([`crate::store_info_uri`]) — refuses `s3://`-style URIs with the same
/// typed error before touching the filesystem.
fn reject_remote_scheme(uri: &str) -> Result<()> {
    if let Some(scheme) = remote_scheme(uri) {
        return Err(Error::storage(unsupported_remote_uri(scheme)));
    }
    Ok(())
}

/// Delete snapshot files and the WAL for `uri`. No-op for `:memory:`.
///
/// Directory URIs stage the WAL before a separate root in private same-parent
/// tombstones; failed staging either restores both or leaves a fail-closed
/// recovery marker and reports retained data paths. A WAL tree overlapping the
/// root is refused unless it is the direct, physically contained `<root>/wal`.
/// `.rl` URIs unlink the bundle file (ADR-0074).
/// A final-component symlink or Windows reparse-point database URI is refused
/// with `Storage`; reset the physical path explicitly instead.
/// Remote schemes (`s3://`, …) error (ADR-0044).
pub fn reset_uri(uri: &str, wal_override: Option<&Path>) -> Result<()> {
    if is_memory_uri(uri) {
        return Ok(());
    }
    reject_remote_scheme(uri)?;
    reset_filesystem_uri(uri, wal_override)
}

#[cfg(target_arch = "wasm32")]
fn reset_filesystem_uri(_uri: &str, _wal_override: Option<&Path>) -> Result<()> {
    Err(Error::storage(WASM_FS_UNAVAILABLE))
}

#[cfg(not(target_arch = "wasm32"))]
fn reset_filesystem_uri(uri: &str, wal_override: Option<&Path>) -> Result<()> {
    let path = Path::new(filesystem_uri_path(uri));
    // A sidecar store's root is a folder of hand-authored files; the
    // family refuses to reset it rather than deleting it (ADR-0406 §6).
    codec::sidecar::refuse_reset(path)?;
    if is_bundle_path(path) {
        native_ownership::reject_reset_alias(path)?;
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(_) => (),
        }
        let (locked_path, lease) = BundleVfs::lock_host(path, vfs::HostAdmit::Exclusive)?;
        native_ownership::verify_reset_identity(
            path,
            &locked_path,
            relate_core::file_identity::of_file(&lease)?,
        )?;
        NativeVfs::check_identity(&lease, &locked_path)?;
        match std::fs::remove_file(locked_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }
    reset_native_with(path, wal_override, |_| Ok(()))
}

#[cfg(test)]
mod tests;
