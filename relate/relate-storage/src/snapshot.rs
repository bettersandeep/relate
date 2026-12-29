//! Id-window Parquet shards (ADR-0022).
//!
//! Always compiled: `ShardPart` and the small VFS helpers used by both the
//! Parquet and JSON codecs. The Parquet shard writer/reader and its sizing
//! helpers live in `native` behind one cfg — `arrow`/`parquet` don't build
//! on wasm32 and are optional elsewhere (ADR-0105).

use relate_core::{Error, Result};
use relate_engine_api::SnapshotGraph;
use serde::{Deserialize, Serialize};

use crate::vfs::{atomic_write, read_to_vec, VfsOpen};
use crate::StoreTarget;

#[cfg(parquet_codec)]
pub(crate) use native::{
    checkpoint_at, load_with_checkpoint_lsn, snapshot_data_bytes, sweep_orphans,
};
#[cfg(not(parquet_codec))]
pub(crate) use unavailable::{
    checkpoint_at, load_with_checkpoint_lsn, snapshot_data_bytes, sweep_orphans,
};

// ADR-0086, per metadata object. The one home of the bound.
pub(crate) const MAX_JSON_OBJECT: u64 = 16 * 1024 * 1024;

/// The manifest object name: the one size-bounded JSON metadata object the
/// generic object helpers special-case. Read, write, and accounting paths
/// all resolve the policy through [`bounded_read_for`] so the special case
/// is stated once.
pub(crate) const MANIFEST_JSON: &str = "manifest.json";

/// The directory of the immutable ontology document objects
/// `ontology/<128-bit-hex>.json` (ADR-0120 §5). Only the Parquet codec
/// references the family by directory (the JSON codec inlines the
/// document), so the name is dead without it.
#[cfg_attr(not(parquet_codec), allow(dead_code))]
pub(crate) const ONTOLOGY_DIR: &str = "ontology";

/// Whether `name` is exactly one ontology document object,
/// `ontology/<32 lowercase hex>.json` (ADR-0120 §5). The one recognizer the
/// bounded-read class, the deletion allowlist and the orphan sweep share.
pub(crate) fn is_ontology_object_name(name: &str) -> bool {
    let Some(file) = name.strip_prefix("ontology/") else {
        return false;
    };
    let Some(hex) = file.strip_suffix(".json") else {
        return false;
    };
    crate::vfs::is_lower_hex_32(hex)
}

/// What one snapshot load decodes, named instead of positional (ADR-0120,
/// ADR-0127 Decision 2): the graph, the checkpoint LSN (0 when the store
/// has no manifest yet), the ontology document the snapshot carries
/// (`None` when the store holds none), the version marker the codec
/// loader classified, and the open-time action the load deferred. Both
/// codecs and the no-parquet stub return it.
pub(crate) struct LoadedSnapshot<G: SnapshotGraph> {
    pub(crate) graph: G,
    pub(crate) checkpoint_lsn: u64,
    pub(crate) ontology: Option<String>,
    pub(crate) marker: crate::version::SnapshotMarker,
    /// The open-time action the codec's load deferred (ADR-0406 §5):
    /// computed from what the load picked up, but only the writable
    /// open — after the dirty-WAL guard proved no WAL deltas pending —
    /// may run it; a read-only open never does. `None` for every codec
    /// that defers nothing and every unchanged store.
    pub(crate) deferred: Option<DeferredOpenAction>,
    /// The store's committed schema (ADR-0649), extracted by the load
    /// and applied by the facade's open tail — `None` for every store
    /// whose format defines no committed schema files (all classic
    /// codecs) and every markdown vault without a reserved ontology
    /// file.
    pub(crate) committed: Option<CommittedSchema>,
    /// The codec key of every node a folder store's load installed
    /// (ADR-0837), for the facade's open tail to name a loaded element
    /// the way the files do — `None` for every other codec.
    pub(crate) folder_keys: Option<crate::FolderKeys>,
}

impl<G: SnapshotGraph> LoadedSnapshot<G> {
    /// The empty-store load every codec's no-snapshot path returns (no
    /// manifest / no `graph.json` object): a default graph, no ontology
    /// document, a current marker, and the checkpoint LSN the caller's one
    /// metadata read already reported (0 when the store has no manifest
    /// yet).
    pub(crate) fn empty(checkpoint_lsn: u64) -> Self {
        Self::loaded(
            G::default(),
            checkpoint_lsn,
            None,
            crate::version::SnapshotMarker::Current,
        )
    }

    /// A codec's loaded snapshot with nothing deferred and no committed
    /// schema (every classic codec): the one spelling of the six-field
    /// literal those loaders share.
    pub(crate) fn loaded(
        graph: G,
        checkpoint_lsn: u64,
        ontology: Option<String>,
        marker: crate::version::SnapshotMarker,
    ) -> Self {
        Self {
            graph,
            checkpoint_lsn,
            ontology,
            marker,
            deferred: None,
            committed: None,
            folder_keys: None,
        }
    }
}

/// A file-based store's committed schema (ADR-0649): the
/// engine-read, user-owned, version-controlled schema files the
/// store's format defines, extracted and validated by the codec's
/// load and carried to the facade's open tail. The carrier is the
/// reusable half of the mechanism: the markdown codec produces one
/// from the vault's reserved ontology file, and any future
/// file-based store that defines committed schema files produces one
/// through the same type — the extraction is the codec's own, the
/// application is one shared path in the facade. The codec's load
/// never applies it: the schema text mirror's open-time verification
/// (ADR-0481 §4) compares the checkpointed state, so a committed
/// change must land after it, applied the way WAL-replayed catalog
/// DDL is applied.
#[doc(hidden)]
pub struct CommittedSchema {
    /// The ontology document, canonical JSON: the store's document
    /// state at runtime — `db.ontology.get` serves it, and set/drop
    /// refuse while it is present.
    pub document: String,
    /// The document's graph type (ADR-0226's conversion), installed as
    /// the store's current graph type — trusted the way a
    /// checkpointed current graph type is, its validate-first scan
    /// remaining `db.ontology.apply`'s on-demand check.
    pub graph_type: relate_engine_api::graph_type::GraphTypeSpec,
    /// The document's extension-envelope indexes (ADR-0649 §5).
    pub indexes: Vec<CommittedIndex>,
}

/// One committed index: the catalog row's identity plus the typed
/// detail and options the theater carries. **Producer contract**:
/// `detail.labels` holds exactly one label and `detail.properties`
/// exactly one property (the catalog row's invariant); the markdown
/// extraction refuses every other shape at the open, and the
/// facade's application re-checks the boundary with a typed refusal —
/// a future producer that misses it fails the open, never panics it.
#[doc(hidden)]
pub struct CommittedIndex {
    pub name: String,
    pub detail: relate_engine_api::redo::IndexDetailSpec,
    /// The evaluated options map, in the engine's value model —
    /// encoded through the one `props_json` home at application.
    pub options: std::collections::BTreeMap<String, relate_core::Value>,
}

/// One codec-owned open-time step over the opened store — the payload
/// a [`DeferredOpenAction`] carries.
type DeferredStep = Box<dyn FnOnce(&StoreTarget) -> Result<()>>;

/// A codec load's deferred open-time action, carried codec-neutrally:
/// the codec that defers one (only the markdown codec today,
/// ADR-0406 §5's edit-while-closed re-baseline) owns the action's
/// meaning and constructs it; the open path runs it without naming a
/// codec, so this contract and the classic codecs' loaders never
/// reference a codec module's types.
pub(crate) struct DeferredOpenAction {
    run: DeferredStep,
}

impl DeferredOpenAction {
    /// Wrap one codec-owned open-time action; the writable open's
    /// post-guard step runs it exactly once.
    pub(crate) fn new(run: impl FnOnce(&StoreTarget) -> Result<()> + 'static) -> Self {
        Self { run: Box::new(run) }
    }

    /// Run the action against the opened store.
    pub(crate) fn run(self, target: &StoreTarget) -> Result<()> {
        (self.run)(target)
    }
}

/// The load-tail commit-timestamp floor, the one home of the policy
/// every codec's load applies: a snapshot that loaded rows but
/// recorded no commit timestamp gets 1, so the first in-session write
/// timestamps above the snapshot it replays.
pub(crate) fn ensure_commit_ts(graph: &dyn relate_engine_api::GraphImport, loaded: usize) {
    if graph.commit_ts() == 0 && loaded > 0 {
        graph.set_commit_ts(1);
    }
}

/// The persisted object families the store directory grammar recognizes
/// (ADR-0086/ADR-0089 shard objects, ADR-0120 §5 ontology documents, the
/// manifest). The bounded-read policy here and the Parquet codec's
/// deletion allowlist and orphan sweeps all classify through
/// [`object_name`], so a new family forces a decision at every consumer.
#[derive(Debug)]
pub(crate) enum ObjectName {
    /// The `manifest.json` metadata object.
    Manifest,
    /// An immutable `ontology/<128-bit-hex>.json` document object.
    Ontology,
    /// A text-mirror file under the schema mirror's directory
    /// (`schema_files::SCHEMA_DIR`, ADR-0481): written only by the
    /// checkpoint tail, read only by the open-time drift guard — both
    /// through the schema-mirror size class of
    /// [`bounded_read_for`].
    SchemaMirror,
    /// A retired pre-shard monolith object (`nodes.parquet`, …).
    LegacyShard,
    /// The Vortex codec's payload manifest (`graph.vortex.json`,
    /// ADR-0665) — bounded JSON metadata like the shared envelope.
    VortexMeta,
    /// A Vortex codec shard object (`nodes-…/rels-….vortex`), its name
    /// validated by the codec's own grammar.
    VortexShard,
    /// A v3 shard object, parsed.
    #[cfg(parquet_codec)]
    Shard(native::ShardName),
}

/// Classify a store object name into its family; `None` is no known
/// family. The one name grammar the bounded-read policy, the deletion
/// allowlist and the orphan sweeps share.
pub(crate) fn object_name(name: &str) -> Option<ObjectName> {
    if name == MANIFEST_JSON {
        return Some(ObjectName::Manifest);
    }
    if is_ontology_object_name(name) {
        return Some(ObjectName::Ontology);
    }
    if crate::schema_files::MirrorFile::is_contract_path(name) {
        return Some(ObjectName::SchemaMirror);
    }
    if Kind::ALL
        .into_iter()
        .any(|kind| kind.legacy_names().contains(&name))
    {
        return Some(ObjectName::LegacyShard);
    }
    #[cfg(parquet_codec)]
    if let Some(shard) = native::ShardName::parse(name) {
        return Some(ObjectName::Shard(shard));
    }
    if name == crate::codec::GRAPH_VORTEX_META {
        return Some(ObjectName::VortexMeta);
    }
    if crate::codec::vortex::parse_shard_name(name) {
        return Some(ObjectName::VortexShard);
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShardPart {
    pub path: String,
    pub id_lo: i64,
    pub id_hi: i64,
    pub rows: u64,
    pub bytes: u64,
}

/// Shard kind: the node/rel vocabulary (directories, legacy monolith
/// object names) shared by the codec probe here and the Parquet writer in
/// `native` — compiled unconditionally so the probe does not depend on the
/// Parquet codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Node,
    Rel,
}

impl Kind {
    pub(crate) const ALL: [Kind; 2] = [Kind::Node, Kind::Rel];

    /// The model's name of this kind, for a graph's statistics request.
    #[cfg(parquet_codec)]
    pub(crate) fn entity(self) -> relate_model::EntityKind {
        match self {
            Self::Node => relate_model::EntityKind::Node,
            Self::Rel => relate_model::EntityKind::Relationship,
        }
    }

    pub(crate) fn dir(self) -> &'static str {
        match self {
            Self::Node => "nodes",
            Self::Rel => "relationships",
        }
    }

    /// Pre-shard monolith object names for this kind (object + its `.tmp`),
    /// retired when the kind's first sharded manifest publishes. The one
    /// home of the legacy vocabulary: the codec probe, the retirement
    /// producer, and the deletion allowlist all draw on it.
    pub(crate) fn legacy_names(self) -> [&'static str; 2] {
        match self {
            Self::Node => ["nodes.parquet", "nodes.parquet.tmp"],
            Self::Rel => ["relationships.parquet", "relationships.parquet.tmp"],
        }
    }
}
/// Read one required object, failing with `missing {name}` when it is
/// absent.
pub(crate) fn get_object(target: &StoreTarget, name: &str) -> Result<Vec<u8>> {
    get_object_opt(target, name)?.ok_or_else(|| Error::storage(format!("missing {name}")))
}
/// Size class for [`read_bounded_object`]: each persisted object family has
/// its own ceiling and diagnostic wording.
pub(crate) struct BoundedRead {
    max_len: u64,
    too_large: fn(&str) -> Error,
    changed: fn(&str) -> Error,
}

impl BoundedRead {
    /// The class's over-bound refusal for `name` — the one construction of
    /// the too-large error, shared by the length checks and the writers
    /// that refuse before serializing, so a writer's refusal is the
    /// checker's by construction, never a re-derived copy.
    fn too_large_error(&self, name: &str) -> Error {
        (self.too_large)(name)
    }

    /// The class's changed-length refusal for `name`: the file's length
    /// moved between the bounded read's two observations. The same named,
    /// documented spelling for the sibling fn-pointer field, so neither
    /// field is invoked through the raw pointer.
    fn changed_error(&self, name: &str) -> Error {
        (self.changed)(name)
    }

    /// The class's one length proof: `len` past the class's ceiling is
    /// its too-large refusal for `name` — consulted by every bounded
    /// read's observations, and by a caller holding untrusted bytes a
    /// walk already read whole.
    pub(crate) fn check_len(&self, name: &str, len: u64) -> Result<()> {
        if len > self.max_len {
            return Err(self.too_large_error(name));
        }
        Ok(())
    }
}

pub(crate) const JSON_META: BoundedRead = BoundedRead {
    max_len: MAX_JSON_OBJECT,
    too_large: |name| {
        Error::storage(format!(
            "{name} exceeds 16 MiB (16777216 bytes) metadata limit"
        ))
    },
    changed: |name| Error::storage(format!("{name} changed length during read")),
};

/// Ontology documents share the ADR-0086 object envelope (ADR-0120 §3:
/// 16 MiB, checked before the commit is written).
pub(crate) const ONTOLOGY_DOC: BoundedRead = BoundedRead {
    max_len: MAX_JSON_OBJECT,
    too_large: |name| {
        Error::storage(format!(
            "{name} exceeds 16 MiB (16777216 bytes) ontology document limit"
        ))
    },
    changed: |name| Error::storage(format!("{name} changed length during read")),
};

/// The store-committed config file (ADR-0719): a three-key contract
/// document is bytes-to-KiB scale, so 64 KiB is orders past any
/// legitimate file — a past-bound file is a plant, never config.
pub(crate) const STORE_CONFIG: BoundedRead = BoundedRead {
    max_len: 64 * 1024,
    too_large: |name| {
        Error::storage(format!(
            "{name} exceeds 64 KiB (65536 bytes) store config limit"
        ))
    },
    changed: |name| Error::storage(format!("{name} changed length during read")),
};

/// The schema text mirror's files (ADR-0481): untrusted at open — a
/// planted file's declared size is never trusted for an allocation, so
/// the guard's mirror reads ride the same metadata-then-handle length
/// proof as the manifest and ontology objects. The cap sits in the same
/// 16 MiB class as the ontology mirror's authoritative twin
/// (ADR-0120 §3): the ontology document is the largest payload the
/// mirror ever carries and is already capped at 16 MiB before the commit
/// writes it, and the graph-type and catalog-DDL renders are orders of
/// magnitude smaller — a mirror file past the bound is a plant, never
/// legitimate state. The messages are noun phrases rather than sentences
/// naming the file: every read and write of a mirror object goes through
/// the `schema_files` module's file-naming context wrapper, which
/// contributes the file as the message's subject.
const SCHEMA_MIRROR: BoundedRead = BoundedRead {
    max_len: MAX_JSON_OBJECT,
    too_large: |_name| Error::storage("over the 16 MiB (16777216 bytes) schema mirror limit"),
    changed: |_name| Error::storage("changed length during read"),
};

/// The size class of an object name: the manifest is bounded JSON metadata
/// (ADR-0086), an `ontology/<128-bit-hex>.json` object is a bounded
/// ontology document (ADR-0120 §5), a `.relate/schema/` mirror file
/// is bounded by the schema-mirror class (ADR-0481); every other object
/// is unbounded payload. The one lookup the read, write, and
/// byte-accounting paths all consult.
pub(crate) fn bounded_read_for(name: &str) -> Option<&'static BoundedRead> {
    match object_name(name) {
        Some(ObjectName::Manifest) => Some(&JSON_META),
        Some(ObjectName::Ontology) => Some(&ONTOLOGY_DOC),
        Some(ObjectName::SchemaMirror) => Some(&SCHEMA_MIRROR),
        Some(ObjectName::LegacyShard) | None => None,
        #[cfg(parquet_codec)]
        Some(ObjectName::Shard(_)) => None,
        Some(ObjectName::VortexMeta) => Some(&JSON_META),
        // The Parquet sibling's 1 GiB shard class (native's
        // `PARQUET_SHARD`): a shard is the one object family whose size
        // the writer itself sizes, and a plant past the bound aborts the
        // open before its bytes are allocated — never the process.
        Some(ObjectName::VortexShard) => Some(&VORTEX_SHARD),
    }
}

/// The Vortex codec's shard objects (ADR-0665): the same 1 GiB ceiling
/// the Parquet sibling holds its shards to — a sparse multi-GiB plant
/// fails the open at the length proof, before any allocation.
const VORTEX_SHARD: BoundedRead = BoundedRead {
    // The Parquet sibling's ceiling (codec::parquet::MAX_FILE, 1 GiB)
    // spelled locally: that constant is feature-gated and this class is
    // not — the twins stay in step by review, not by import.
    max_len: 1 << 30,
    too_large: |name| {
        Error::storage(format!(
            "vortex shard {name} exceeds 1 GiB ({} bytes)",
            1 << 30
        ))
    },
    changed: |name| Error::storage(format!("vortex shard {name} changed length during read")),
};

/// Enforce an object's size class on a known length (no I/O).
pub(crate) fn check_bounded_len(name: &str, len: u64) -> Result<()> {
    if let Some(kind) = bounded_read_for(name) {
        kind.check_len(name, len)?;
    }
    Ok(())
}

/// The one size-accounting policy for the codecs that sum whole objects:
/// each named object's length is proven against its size class (bounded
/// JSON metadata on the metadata and the opened handle; the large payload
/// objects from metadata alone) and the sum is overflow-checked. A codec's
/// `snapshot_data_bytes` passes its object list; only the list differs.
/// The Parquet codec keeps its own richer accounting (id-window parts, the
/// selected pull-identity map, orphan exclusion) — this helper is the
/// policy for the codecs whose store is a fixed object list.
pub(crate) fn sum_object_bytes(target: &StoreTarget, names: &[&str]) -> Result<u64> {
    let mut sum = 0u64;
    for &name in names {
        if !target.vfs.exists(name)? {
            continue;
        }
        let len = match bounded_read_for(name) {
            Some(kind) => checked_object_len(&*target.vfs, name, kind)?.0,
            None => target.vfs.metadata(name)?.len,
        };
        sum = sum
            .checked_add(len)
            .ok_or_else(|| Error::storage("snapshot size overflows u64"))?;
    }
    Ok(sum)
}

/// The one recursive native-directory byte sum — the store-size accounting
/// every codec's on-disk measurement and the cold info read share:
/// iterative (no recursion depth), symlink-aware (`symlink_metadata`, so a
/// link is never followed into a larger tree), files only, and
/// overflow-checked. A read failure propagates — a store's size is never
/// fabricated.
// The native-directory store-size accounting: the wasm32 build has no
// host directory to measure.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn dir_bytes(root: &std::path::Path) -> Result<u64> {
    dir_bytes_with(root, false)
}

/// Live open-store variant of [`dir_bytes`]: tolerates `ErrorKind::NotFound`
/// on descendant entries removed concurrently by checkpoint or compaction while
/// still failing if the store root itself is missing or another I/O error
/// occurs.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn dir_bytes_live(root: &std::path::Path) -> Result<u64> {
    dir_bytes_with(root, true)
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn dir_bytes_with(root: &std::path::Path, tolerate_vanished: bool) -> Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let is_root = dir == root;
        let read_dir = match std::fs::read_dir(&dir) {
            Ok(iter) => iter,
            Err(e) if tolerate_vanished && !is_root && e.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(e) => return Err(Error::storage(format!("{}: {e}", dir.display()))),
        };
        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if tolerate_vanished && e.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(e) => return Err(Error::storage(format!("{}: {e}", dir.display()))),
            };
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if tolerate_vanished && e.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(e) => return Err(Error::storage(format!("{}: {e}", path.display()))),
            };
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() {
                total = total
                    .checked_add(meta.len())
                    .ok_or_else(|| Error::storage("store size overflow"))?;
            }
        }
    }
    Ok(total)
}

/// The manifest's over-bound refusal (ADR-0086): the canonical too-large
/// error of the manifest size class, for the writer that refuses before
/// serializing — the manifest encoder's bounded sink returns exactly the
/// error the manifest length checks return, without synthesizing an
/// over-bound length to harvest it from. Parquet-only consumer (the
/// native snapshot writer) — the file's not(parquet_codec) dead-code
/// allowance idiom.
#[cfg_attr(not(parquet_codec), allow(dead_code))]
fn manifest_too_large() -> Error {
    JSON_META.too_large_error(MANIFEST_JSON)
}

/// The metadata-then-opened-handle length proof of [`read_bounded_object`],
/// without the read: returns the proven length and the open handle. The VFS
/// is untrusted, so a lying metadata or handle fails before allocation.
pub(crate) fn checked_object_len(
    vfs: &dyn crate::vfs::Vfs,
    name: &str,
    kind: &BoundedRead,
) -> Result<(u64, Box<dyn crate::vfs::VfsFile>)> {
    kind.check_len(
        name,
        vfs.metadata(name)
            .map_err(|e| Error::storage(e.to_string()))?
            .len,
    )?;
    let file = vfs
        .open(name, VfsOpen::read_only())
        .map_err(|e| Error::storage(e.to_string()))?;
    let len = file.len().map_err(|e| Error::storage(e.to_string()))?;
    kind.check_len(name, len)?;
    Ok((len, file))
}

/// The bounded-read class's VFS-level form: the same chain
/// [`read_bounded_object`] runs over a store object — the metadata
/// proof, the opened-handle proof, the exact read, the after-read
/// re-proof — over a bare VFS path, for untrusted input that lives
/// beside the store rather than inside its object space (the vault's
/// committed ontology file, ADR-0649 §4). The one home of the class's
/// defense chain; a caller never re-derives its proof sequence.
pub(crate) fn read_bounded_vfs_path(
    vfs: &dyn crate::vfs::Vfs,
    path: &str,
    kind: &BoundedRead,
) -> Result<Vec<u8>> {
    let (len, mut file) = checked_object_len(vfs, path, kind)?;
    let mut bytes = vec![0; len as usize];
    if !bytes.is_empty() {
        file.read_exact(&mut bytes)
            .map_err(|e| Error::storage(e.to_string()))?;
    }
    // Re-prove after the read: a length grown past the cap is the
    // too-large error, any other change is the changed-length error —
    // the same two refusals the object form gives.
    let after = file.len().map_err(|e| Error::storage(e.to_string()))?;
    kind.check_len(path, after)?;
    if after != len {
        return Err(kind.changed_error(path));
    }
    Ok(bytes)
}

/// Bounded read shared by Parquet shards and metadata objects: prove the
/// declared length from `metadata`, re-prove it on the opened handle, read
/// exactly that many bytes, then require the length did not change. The VFS is
/// untrusted, so a lying metadata or handle must fail before allocation or
/// after the bytes are consumed.
fn read_bounded_object(
    target: &StoreTarget,
    name: &str,
    kind: &BoundedRead,
) -> Result<Option<Vec<u8>>> {
    if !target
        .vfs
        .exists(name)
        .map_err(|e| Error::storage(e.to_string()))?
    {
        return Ok(None);
    }
    // The chain itself is the one home's ([`read_bounded_vfs_path`]):
    // this object form adds only the existence probe that turns the
    // refusal into an `Option` — never a second spelling of the
    // proof sequence the class's defenses exist to keep single.
    read_bounded_vfs_path(&*target.vfs, name, kind).map(Some)
}

/// The one Option-returning object read, shared by [`get_object`] and the
/// manifest stamp of the read-only open (ADR-0136): `None` when the object
/// is absent — one read, no exists-then-get pair — with the bounded-read
/// class of [`bounded_read_for`] enforced for metadata objects.
pub(crate) fn get_object_opt(target: &StoreTarget, name: &str) -> Result<Option<Vec<u8>>> {
    // The codec resolver also uses get_object; metadata objects must be
    // bounded on both the metadata and the opened handle, even when the VFS
    // lies.
    if let Some(kind) = bounded_read_for(name) {
        return read_bounded_object(target, name, kind);
    }
    if !target
        .vfs
        .exists(name)
        .map_err(|e| Error::storage(e.to_string()))?
    {
        return Ok(None);
    }
    read_to_vec(&*target.vfs, name)
        .map(Some)
        .map_err(|e| Error::storage(e.to_string()))
}

/// Existence probe that propagates VFS errors: on a load path an IO failure
/// must fail the open, not read as "object absent".
pub(crate) fn object_exists(target: &StoreTarget, name: &str) -> Result<bool> {
    target
        .vfs
        .exists(name)
        .map_err(|e| Error::storage(e.to_string()))
}

/// The Parquet object families' path-level evidence — the path-level
/// twin of [`has_parquet_store_files`]: a retired pre-shard monolith
/// object, or a shard directory. Kept its own named probe so the
/// family's existence vocabulary stays separate from the envelope and
/// `graph.json` evidence beside it, like the VFS-level resolver's.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn has_parquet_store_files_at(path: &std::path::Path) -> Result<bool> {
    use crate::codec::stat_evidence;
    for kind in Kind::ALL {
        if stat_evidence(&path.join(kind.legacy_names()[0]))?.is_some()
            || stat_evidence(&path.join(kind.dir()))?.is_some_and(|meta| meta.is_dir())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn has_parquet_store_files(target: &StoreTarget) -> Result<bool> {
    for kind in Kind::ALL {
        if object_exists(target, kind.legacy_names()[0])? {
            return Ok(true);
        }
    }
    for kind in Kind::ALL {
        match target.vfs.metadata(kind.dir()) {
            Ok(meta) => {
                if meta.is_dir() {
                    return Ok(true);
                }
            }
            // Absent is not a Parquet store; a metadata failure on an
            // object that does exist surfaces verbatim instead of reading
            // as absent — probed through the one exists-probe policy
            // ([`object_exists`]), like the legacy-name probes above.
            Err(e) => {
                if object_exists(target, kind.dir())? {
                    return Err(e);
                }
            }
        }
    }
    Ok(false)
}
pub(crate) fn put_object(target: &StoreTarget, name: &str, bytes: &[u8]) -> Result<()> {
    check_bounded_len(name, bytes.len() as u64)?;
    atomic_write(&*target.vfs, name, bytes)
}

// arrow/parquet don't build on wasm32 and are optional elsewhere (ADR-0105),
// so the whole Parquet shard writer/reader lives in the `native` directory
// module behind this cfg; everything above is always compiled.
#[cfg(parquet_codec)]
pub(crate) mod native;

// Without the Parquet codec the matches in `lib.rs` stay cfg-free. Every
// `StoreTarget` constructor rejects a Parquet codec that is not compiled in
// (`codec::check_available`), so these stubs are unreachable backstops.
#[cfg(not(parquet_codec))]
mod unavailable {
    use super::*;
    use crate::codec::codec_unavailable;
    use crate::SnapshotCodecKind;

    pub fn checkpoint_at(
        _: &StoreTarget,
        _: &crate::codec::cut::CheckpointCut<'_>,
    ) -> Result<crate::version::PublishedMarker> {
        Err(codec_unavailable(SnapshotCodecKind::Parquet))
    }

    pub fn load_with_checkpoint_lsn<G: SnapshotGraph>(
        _: &StoreTarget,
    ) -> Result<LoadedSnapshot<G>> {
        Err(codec_unavailable(SnapshotCodecKind::Parquet))
    }

    pub fn snapshot_data_bytes(_: &StoreTarget) -> Result<u64> {
        Err(codec_unavailable(SnapshotCodecKind::Parquet))
    }

    pub fn sweep_orphans(_: &StoreTarget) -> Result<()> {
        Err(codec_unavailable(SnapshotCodecKind::Parquet))
    }
}
