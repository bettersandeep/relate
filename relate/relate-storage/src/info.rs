//! Cold store-metadata read (ADR-0165): answer "what is in this store?"
//! without opening it — no `Wal::open`, no shard or Parquet load, no WAL
//! replay, and no lock acquisition, so a pre-open diagnostic can peek beside
//! a live writer.

use std::path::Path;
use std::sync::Arc;

use relate_catalog::{ConstraintDef, IndexDef};
use relate_core::{Error, Result};
use relate_engine_api::IndexKindSpec;
use serde::{Deserialize, Serialize};

use crate::vfs::{is_bundle_path, BundleVfs, NativeVfs};
use crate::{
    codec, filesystem_uri_path, is_memory_uri, reject_remote_scheme, wal, Manifest,
    SnapshotCodecKind, StoreContainer, StoreTarget,
};

/// What physical container a store path holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreLayout {
    /// A native filesystem directory.
    NativeDir,
    /// A `.rl` single-file bundle (ADR-0074) with its superblock `VERSION`.
    Bundle { superblock_version: u32 },
}

impl StoreLayout {
    /// Canonical JSON wire spelling for this physical layout.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeDir => "native_dir",
            Self::Bundle { .. } => "bundle",
        }
    }

    /// Bundle superblock version, or `None` for a native directory.
    pub const fn superblock_version(self) -> Option<u32> {
        match self {
            Self::NativeDir => None,
            Self::Bundle { superblock_version } => Some(superblock_version),
        }
    }
}

/// One index entry in the shared store-info JSON model (ADR-0165).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreIndexInfo {
    pub name: String,
    pub label: String,
    pub property: String,
    #[serde(rename = "type")]
    pub kind: String,
}

impl StoreIndexInfo {
    /// Project a catalog [`IndexDef`], decoding any legacy property encoding.
    pub fn from_def(index: &IndexDef) -> Self {
        let (property, kind) = IndexKindSpec::from_legacy_property(&index.property);
        Self {
            name: index.name.clone(),
            label: index.label.clone(),
            property: property.to_string(),
            kind: kind.display_name().to_string(),
        }
    }
}

/// One constraint entry in the shared store-info JSON model (ADR-0165).
/// Separate from [`ConstraintDef`] so `enforced_label` always serializes as
/// explicit `null` in the fixed 7-key wire sequence rather than being omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreConstraintInfo {
    pub name: String,
    pub kind: String,
    pub label: String,
    pub relationship: bool,
    pub properties: Vec<String>,
    pub property_type: Option<String>,
    pub enforced_label: Option<String>,
}

impl StoreConstraintInfo {
    /// Project a catalog [`ConstraintDef`] into the fixed store-info JSON row.
    pub fn from_def(constraint: &ConstraintDef) -> Self {
        Self {
            name: constraint.name.clone(),
            kind: constraint.kind.clone(),
            label: constraint.label.clone(),
            relationship: constraint.relationship,
            properties: constraint.properties.clone(),
            property_type: constraint.property_type.clone(),
            enforced_label: constraint.enforced_label.clone(),
        }
    }
}

/// Typed container classification returned by [`store_info_target`], keeping
/// `:memory:` distinct from caller-supplied VFS stores and on-disk containers.
#[derive(Debug, Clone)]
pub enum TargetStoreInfo {
    /// Native directory or `.rl` bundle with cold container metadata and the
    /// open target's resolved snapshot codec.
    OnDisk {
        info: Box<StoreInfo>,
        codec: SnapshotCodecKind,
    },
    /// Engine-owned private `:memory:` store (no on-disk layout or codec).
    Memory,
    /// Caller-supplied VFS store (`Database::open_vfs`, ADR-0145) with no
    /// native directory or `.rl` bundle container.
    CustomVfs { codec: SnapshotCodecKind },
}

/// Shared structured store-info model for cold reads (`relate info --json`)
/// and live open-store inspection (`Database::live_store_info` / MCP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreInfoReport {
    pub layout: String,
    pub superblock_version: Option<u32>,
    pub codec: Option<String>,
    pub format_version: Option<u32>,
    pub checkpoint_lsn: Option<u64>,
    pub commit_ts: Option<u64>,
    pub total_bytes: Option<u64>,
    pub wal_segments: Option<u32>,
    pub node_count: Option<u64>,
    pub rel_count: Option<u64>,
    pub indexes: Option<Vec<StoreIndexInfo>>,
    pub constraints: Option<Vec<StoreConstraintInfo>>,
}

impl StoreInfoReport {
    /// Project a cold [`StoreInfo`] read into the fixed 12-key wire shape.
    pub fn from_cold(info: &StoreInfo) -> Self {
        let base = Self {
            layout: info.layout.as_str().to_string(),
            superblock_version: info.layout.superblock_version(),
            codec: None,
            format_version: None,
            checkpoint_lsn: None,
            commit_ts: None,
            total_bytes: Some(info.total_bytes),
            wal_segments: Some(info.wal_segments),
            node_count: None,
            rel_count: None,
            indexes: None,
            constraints: None,
        };
        match &info.snapshot {
            StoreSnapshot::None => base,
            StoreSnapshot::Envelope {
                codec,
                checkpoint_lsn,
                commit_ts,
            } => Self {
                codec: Some(codec.as_str().to_string()),
                checkpoint_lsn: Some(*checkpoint_lsn),
                commit_ts: Some(*commit_ts),
                ..base
            },
            StoreSnapshot::Parquet(manifest) => Self {
                codec: Some(SnapshotCodecKind::Parquet.as_str().to_string()),
                format_version: Some(manifest.format_version),
                checkpoint_lsn: Some(manifest.checkpoint_lsn),
                commit_ts: Some(manifest.commit_ts),
                node_count: Some(manifest.node_parts.iter().map(|p| p.rows).sum()),
                rel_count: Some(manifest.rel_parts.iter().map(|p| p.rows).sum()),
                indexes: Some(
                    manifest
                        .indexes
                        .iter()
                        .map(StoreIndexInfo::from_def)
                        .collect(),
                ),
                constraints: Some(
                    manifest
                        .constraints
                        .iter()
                        .map(StoreConstraintInfo::from_def)
                        .collect(),
                ),
                ..base
            },
        }
    }

    /// Construct the container-level base report for an open store target
    /// before overlaying live graph counts and catalog via [`Self::with_live`].
    pub fn from_target_info(target_info: &TargetStoreInfo) -> Self {
        match target_info {
            TargetStoreInfo::OnDisk { info, codec } => Self {
                codec: Some(codec.as_str().to_string()),
                ..Self::from_cold(info)
            },
            TargetStoreInfo::Memory => Self::virtual_base("memory", None),
            TargetStoreInfo::CustomVfs { codec } => {
                Self::virtual_base("vfs", Some(codec.as_str().to_string()))
            }
        }
    }

    fn virtual_base(layout: &str, codec: Option<String>) -> Self {
        Self {
            layout: layout.to_string(),
            superblock_version: None,
            codec,
            format_version: None,
            checkpoint_lsn: None,
            commit_ts: None,
            total_bytes: None,
            wal_segments: None,
            node_count: None,
            rel_count: None,
            indexes: None,
            constraints: None,
        }
    }

    /// Overlay authoritative live counts and catalog from an open database.
    pub fn with_live(
        mut self,
        node_count: u64,
        rel_count: u64,
        indexes: Vec<StoreIndexInfo>,
        constraints: Vec<StoreConstraintInfo>,
    ) -> Self {
        self.node_count = Some(node_count);
        self.rel_count = Some(rel_count);
        self.indexes = Some(indexes);
        self.constraints = Some(constraints);
        self
    }
}

/// The snapshot metadata a cold read recovers without opening the store.
// The ADR-0165 contract is `Parquet(Manifest)` by value; one cold read
// returns one StoreInfo, so the enum size is not on a hot path.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum StoreSnapshot {
    /// Parquet-codec store: the full selected manifest.
    Parquet(Manifest),
    /// An envelope-only codec store: `manifest.json` holds only the
    /// codec envelope — JSON (ADR-0050) at the store root, Markdown
    /// (ADR-0406) in the `.relate/` sidecar, a pre-rename store's
    /// `.cypherlite/` one included (ADR-0623: the cold read never
    /// adopts, but still projects). Counts live where a cold info read
    /// never goes (`graph.json` for JSON, the vault's node files for
    /// Markdown); the catalog rides the sidecar manifest the projection
    /// already read, unprojected; the codec field says which.
    Envelope {
        /// The envelope-only codec this store records.
        codec: SnapshotCodecKind,
        checkpoint_lsn: u64,
        commit_ts: u64,
    },
    /// No snapshot yet: a fresh store before its first checkpoint has no
    /// `manifest.json`. This is a state to report, not an error — the typed
    /// signal callers match on instead of an error-message substring.
    None,
}

/// Cold-read store metadata: the selected snapshot metadata plus on-disk
/// facts, gathered without opening the store.
#[derive(Debug, Clone)]
pub struct StoreInfo {
    pub layout: StoreLayout,
    pub snapshot: StoreSnapshot,
    /// Recursive directory sum, or the bundle host-file length.
    pub total_bytes: u64,
    /// WAL segments past the checkpoint. Checkpoint recycles every segment
    /// it covers, so each remaining segment may hold commits newer than
    /// `checkpoint_lsn` — a staleness hint, not an exact count. A store
    /// opened with a `wal_dir` override keeps its segments elsewhere; only
    /// the default `wal/` location is counted.
    pub wal_segments: u32,
}

/// Read store metadata cold (ADR-0165), for native directories and `.rl`
/// bundles alike. Never opens the store: no `Wal::open`, no shard load, no
/// lock acquisition. A fresh store before its first checkpoint is not a
/// failure: it reports [`StoreSnapshot::None`]. Failures are typed
/// [`Error::Storage`] values, never panics: missing database, corrupt
/// `manifest.json`, and an unreadable `format_version` rejected by the
/// ADR-0127 manifest gate.
///
/// Beside a live writer the bundle path is platform-split: Unix locks are
/// advisory, so the lock-free peek reads beside the writer, but the
/// writer's mandatory whole-file `LockFileEx` lock on Windows forbids even
/// a lock-free read from any other handle, so a writer-held `.rl` bundle
/// fails there with the same typed [`Error::Locked`] a locking open
/// returns (ADR-0136). A native directory reads beside its writer on every
/// platform: the writer locks only its marker files, never `manifest.json`
/// or the shards.
///
/// # Example
/// ```
/// use relate_storage::{checkpoint, parse_uri, store_info, StoreLayout};
///
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("db");
/// let target = parse_uri(db.to_str().unwrap()).unwrap();
/// checkpoint(&target, &relate_executor::Graph::default(), None).unwrap();
///
/// // The live writer still holds its locks; the cold read works beside it.
/// let info = store_info(&db).unwrap();
/// assert_eq!(info.layout, StoreLayout::NativeDir);
/// assert!(info.total_bytes > 0);
/// ```
pub fn store_info(path: &Path) -> Result<StoreInfo> {
    if is_bundle_path(path) {
        bundle_info(path)
    } else {
        native_info(path)
    }
}

/// [`store_info`] from a store URI instead of a path, with the same scheme
/// classification `parse_uri_inner` owns: a `file://` prefix is stripped, a
/// remote scheme (`s3://`, …) is rejected with [`Error::Storage`], and
/// `:memory:` fails with a typed [`Error::Storage`] — an in-memory store has
/// no on-disk layout to describe.
///
/// # Example
/// ```
/// use relate_storage::{checkpoint, parse_uri, store_info_uri, StoreLayout};
///
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("db");
/// let target = parse_uri(db.to_str().unwrap()).unwrap();
/// checkpoint(&target, &relate_executor::Graph::default(), None).unwrap();
///
/// let info = store_info_uri(&format!("file://{}", db.display())).unwrap();
/// assert_eq!(info.layout, StoreLayout::NativeDir);
/// assert!(store_info_uri(":memory:").is_err());
/// assert!(store_info_uri("s3://bucket/db").is_err());
/// ```
pub fn store_info_uri(uri: &str) -> Result<StoreInfo> {
    if is_memory_uri(uri) {
        return Err(Error::storage(
            "store info is not available for a :memory: store (no on-disk store)",
        ));
    }
    reject_remote_scheme(uri)?;
    store_info(Path::new(filesystem_uri_path(uri)))
}

/// Read container and snapshot metadata directly through an already-open
/// [`StoreTarget`], without re-opening or taking extra locks. Classifies
/// native directories, `.rl` bundles, engine-private `:memory:` stores, and
/// caller-supplied VFS stores distinctly.
pub fn store_info_target(target: &StoreTarget) -> Result<TargetStoreInfo> {
    let codec = target.snapshot_codec();
    match target.container() {
        StoreContainer::NativeDir(dir) => {
            let total_bytes = crate::snapshot::dir_bytes_live(dir)?;
            let info = collect(target, StoreLayout::NativeDir, total_bytes)?;
            Ok(TargetStoreInfo::OnDisk {
                info: Box::new(info),
                codec,
            })
        }
        StoreContainer::Bundle(bundle) => {
            let (superblock_version, host_len) = bundle.info()?;
            let info = collect(target, StoreLayout::Bundle { superblock_version }, host_len)?;
            Ok(TargetStoreInfo::OnDisk {
                info: Box::new(info),
                codec,
            })
        }
        StoreContainer::Memory => Ok(TargetStoreInfo::Memory),
        StoreContainer::Vfs => Ok(TargetStoreInfo::CustomVfs { codec }),
    }
}

fn native_info(path: &Path) -> Result<StoreInfo> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            crate::missing_database(path)
        } else {
            Error::from(e)
        }
    })?;
    if !meta.is_dir() {
        return Err(Error::storage(format!(
            "{} is not a database directory",
            path.display()
        )));
    }
    let total_bytes = crate::snapshot::dir_bytes(path)?;
    let target = StoreTarget::from_vfs(Arc::new(NativeVfs::new(path)));
    collect(&target, StoreLayout::NativeDir, total_bytes)
}

fn bundle_info(path: &Path) -> Result<StoreInfo> {
    // resolve_bundle_path (HostAdmit::Shared) inside open_peek is the one
    // classification taxonomy for a missing or non-file bundle path; its
    // errors already carry the path. The host file is statted once, inside
    // the peek load. On Windows a writer-held bundle answers the typed
    // `Error::Locked` of open_peek's lock probe — the mandatory whole-file
    // lock admits no reader but its owner.
    let (vfs, superblock_version, host_len) = BundleVfs::open_peek(path)?;
    let target = StoreTarget::from_vfs(Arc::new(vfs));
    collect(
        &target,
        StoreLayout::Bundle { superblock_version },
        host_len,
    )
}

/// The shared tail of a cold read: snapshot metadata, WAL segment count and
/// `StoreInfo` assembly, identical for both layouts. Callers keep only their
/// layout-specific setup (path checks, byte total, target construction).
fn collect(target: &StoreTarget, layout: StoreLayout, total_bytes: u64) -> Result<StoreInfo> {
    let snapshot = read_snapshot(target)?;
    let (wal_vfs, wal_prefix) = target.wal_vfs();
    let wal_segments = wal::segment_count(&*wal_vfs, wal_prefix)?;
    Ok(StoreInfo {
        layout,
        snapshot,
        total_bytes,
        wal_segments,
    })
}

/// The snapshot half of a cold read, routed on the one typed
/// classification: the markdown sidecar probe decides first for both
/// spellings (ADR-0623 — a pre-rename vault still projects its
/// envelope, never a fresh-store `None` and never a rename), and its
/// `Absent` verdict falls through to the root envelope read, whose
/// codec says whether `manifest.json` is a full Parquet manifest or an
/// envelope-only codec store (ADR-0165 Decision 5). No envelope at all
/// is the fresh-store state: [`StoreSnapshot::None`], not an error. A
/// root envelope naming the markdown codec is the never-written state
/// `read_envelope` refuses at its one typed reader — no second
/// handling of that failure lives here.
///
/// The chain is deliberately not `resolve_codec`'s evidence set: this
/// is a projection, not an open — it leases nothing, resolves no
/// codec, and refuses nothing a healthy store could answer, so the
/// mixed-evidence and availability refusals that gate an open have no
/// place here. The one question the two paths genuinely share — is
/// this a markdown store, at either spelling — is the same classifier
/// both consult.
fn read_snapshot(target: &StoreTarget) -> Result<StoreSnapshot> {
    // The codec's one typed sidecar reader owns the bound, the parse,
    // and the codec verdict (ADR-0406 §5) — including the
    // present-but-not-markdown refusal; this reader only projects the
    // manifest into the envelope shape. The cold projection reads the
    // legacy spelling too: a cold read never adopts, and an un-adopted
    // store still deserves its envelope.
    if let Some(sidecar) = codec::sidecar::read_manifest_cold(target)? {
        let manifest = sidecar.manifest;
        return Ok(StoreSnapshot::Envelope {
            codec: manifest.codec.kind(),
            checkpoint_lsn: manifest.checkpoint_lsn,
            commit_ts: manifest.commit_ts,
        });
    }
    let Some(envelope) = codec::read_envelope(target)? else {
        return Ok(StoreSnapshot::None);
    };
    // Parquet is the one manifest-full codec: its manifest is the
    // snapshot, read through the version-gated reader. Every
    // envelope-only codec projects the same envelope fields, so the
    // projection below is codec-independent — and a markdown envelope
    // never reaches it: `read_envelope` refuses it at the one typed
    // reader (the belt arm, LABS-1820).
    if envelope.codec == SnapshotCodecKind::Parquet {
        return parquet_snapshot(target);
    }
    Ok(StoreSnapshot::Envelope {
        codec: envelope.codec,
        checkpoint_lsn: envelope.checkpoint_lsn,
        commit_ts: envelope.commit_ts,
    })
}

/// The real manifest reader, version gate included (ADR-0127) — the cold
/// read must accept and reject exactly what open does.
#[cfg(parquet_codec)]
fn parquet_snapshot(target: &StoreTarget) -> Result<StoreSnapshot> {
    let Some((manifest, _marker)) = crate::snapshot::native::read_manifest(target)? else {
        // The envelope read above just saw manifest.json; a concurrent reset
        // removed it in between. Report, never panic.
        return Err(Error::storage("manifest.json disappeared during read"));
    };
    Ok(StoreSnapshot::Parquet(manifest))
}

/// A Parquet manifest in a build without the codec fails closed, exactly
/// like open does (ADR-0105).
#[cfg(not(parquet_codec))]
fn parquet_snapshot(_: &StoreTarget) -> Result<StoreSnapshot> {
    Err(codec::codec_unavailable(SnapshotCodecKind::Parquet))
}

#[cfg(test)]
mod tests;
