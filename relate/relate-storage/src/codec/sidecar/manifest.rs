//! The sidecar manifest (ADR-0406 §5, ADR-0834 §2): one home for the
//! wire types and the bounded read/write; the one typed probe every
//! "is this a sidecar store, and whose" question consults lives in
//! [`probe`].
//!
//! The manifest is the host's record — the checkpoint envelope, the
//! guard stats, the stable-id maps — plus the codec it names
//! ([`SidecarCodec`], a supplied codec's identity inside it) and the
//! codec's own state, flattened inline (the markdown codec's learned
//! schema, body configuration and embeddings; nothing for most
//! codecs). The on-disk JSON is one flat object either way.

use std::collections::BTreeMap;

use relate_core::{Error, Result};
use relate_engine_api::CheckpointTheater;
use relate_model::folder_codec::{is_codec_name, CodecInfo, CodecState};
use serde::{Deserialize, Serialize};

use super::super::catalog;
use super::super::folder::FolderFiles;
use super::layout::{legacy_sidecar_error, LegacySidecarRepair, SidecarSpelling, MANIFEST};
use crate::codec::SnapshotCodecKind;
use crate::vfs::{atomic_write, Vfs};
use crate::StoreTarget;

mod probe;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use probe::probe_manifest_at;
pub(in crate::codec) use probe::probe_sidecar;
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::codec) use probe::sidecar_kind_at_either;
use probe::sidecar_past_bound;
pub(crate) use probe::{has_store_files, sidecar_evidence, ManifestProbe, Unparseable};

// The sidecar's metadata bound is its own ceiling (ADR-0648): the
// sidecar is engine-authored state whose size scales with the store
// (per-file stats and ids), so it rides `MAX_SIDECAR` below —
// not the untrusted-input class's ADR-0086 ceiling — at every check
// site, spelled through this one home beside the checks, never a
// mirrored second constant.

/// The sidecar's own bound (ADR-0648). The sidecar is the one metadata
/// object whose size legitimately scales with user data — per-file
/// stats, node ids and relationship identities for every guarded file
/// — so the untrusted-input class ceiling (`snapshot::MAX_JSON_OBJECT`,
/// ADR-0086's 16 MiB) would cap the store itself at roughly 45k files.
/// The sidecar is engine-authored state: the engine wrote it, and
/// refusing to read what it wrote is a scale bug, not a safety win.
/// Untrusted-input reads (classic manifests, ontology documents, schema
/// mirrors) keep ADR-0086's ceiling untouched.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_SIDECAR: u64 = 256 * 1024 * 1024;
// A browser tab cannot afford a quarter-gigabyte sidecar parse; wasm
// keeps the ADR-0086 ceiling.
#[cfg(target_arch = "wasm32")]
pub(crate) const MAX_SIDECAR: u64 = crate::snapshot::MAX_JSON_OBJECT;

/// A folder codec's identity as its store's sidecar records it
/// (ADR-0834 §2): a folder store reopens only with the codec of this
/// name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FolderIdentity {
    pub(crate) name: String,
    pub(crate) version: String,
}

/// The codec that wrote a sidecar: the markdown codec, or another folder
/// codec with its identity — one typed value over the manifest's flat
/// `codec`, `codec_name` and `codec_version` keys, so a folder sidecar
/// without its identity never parses. A markdown sidecar is written as
/// `codec: markdown` alone, its identity derived on read; one that also
/// names a codec reads only when the name is `markdown` (its version
/// ignored), and is rewritten without either key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CodecRecord", into = "CodecRecord")]
pub(crate) enum SidecarCodec {
    Markdown,
    Folder(FolderIdentity),
}

impl SidecarCodec {
    /// The identity a sidecar records for the codec `info` declares
    /// (ADR-0877): the codec named `markdown` as `codec: markdown` alone —
    /// its identity is derived on read, so a markdown sidecar carries no
    /// key an older engine did not write — every other with its name and
    /// version.
    pub(crate) fn of(info: &CodecInfo) -> Self {
        match Self::kind_of(info) {
            SnapshotCodecKind::Markdown => SidecarCodec::Markdown,
            _ => SidecarCodec::Folder(FolderIdentity {
                name: info.name.clone(),
                version: info.version.clone(),
            }),
        }
    }

    /// The snapshot codec kind a store served by the codec `info`
    /// declares is: a markdown vault for the codec named `markdown`, a
    /// folder store for every other.
    pub(crate) fn kind_of(info: &CodecInfo) -> SnapshotCodecKind {
        if info.name == SnapshotCodecKind::Markdown.as_str() {
            SnapshotCodecKind::Markdown
        } else {
            SnapshotCodecKind::Folder
        }
    }

    /// The snapshot codec this sidecar names.
    pub(crate) fn kind(&self) -> SnapshotCodecKind {
        match self {
            SidecarCodec::Markdown => SnapshotCodecKind::Markdown,
            SidecarCodec::Folder(_) => SnapshotCodecKind::Folder,
        }
    }
}

/// The codec keys as they sit on disk — the [`SidecarCodec`] wire form,
/// and the one shape the probe classifies a sidecar's codec by.
#[derive(Clone, Serialize, Deserialize)]
struct CodecRecord {
    #[serde(default)]
    codec: Option<SnapshotCodecKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codec_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codec_version: Option<String>,
}

/// What a sidecar's codec keys name — the one decode of the
/// `codec`/`codec_name`/`codec_version` triple, which the probe's
/// classification and the [`SidecarCodec`] serde adaptor both read: a
/// folder-store codec (a supplied one with its identity), another codec,
/// or nothing a sidecar can carry.
enum CodecKeys {
    Member(SidecarCodec),
    Other(SnapshotCodecKind),
    Unnamed,
}

impl From<CodecRecord> for CodecKeys {
    fn from(record: CodecRecord) -> Self {
        match (record.codec, record.codec_name, record.codec_version) {
            (Some(SnapshotCodecKind::Markdown), name, _)
                if name
                    .as_deref()
                    .is_none_or(|name| name == SnapshotCodecKind::Markdown.as_str()) =>
            {
                CodecKeys::Member(SidecarCodec::Markdown)
            }
            (Some(SnapshotCodecKind::Folder), Some(name), Some(version))
                if is_codec_name(&name) =>
            {
                CodecKeys::Member(SidecarCodec::Folder(FolderIdentity { name, version }))
            }
            (Some(kind), ..) if !kind.is_folder_store() => CodecKeys::Other(kind),
            _ => CodecKeys::Unnamed,
        }
    }
}

impl TryFrom<CodecRecord> for SidecarCodec {
    type Error = String;

    fn try_from(record: CodecRecord) -> std::result::Result<Self, String> {
        let described = format!(
            "the sidecar's codec keys do not name a folder-store codec: codec {:?}, \
             codec_name {:?}, codec_version {:?}",
            record.codec, record.codec_name, record.codec_version
        );
        match CodecKeys::from(record) {
            CodecKeys::Member(codec) => Ok(codec),
            CodecKeys::Other(_) | CodecKeys::Unnamed => Err(described),
        }
    }
}

impl From<SidecarCodec> for CodecRecord {
    fn from(codec: SidecarCodec) -> Self {
        let kind = Some(codec.kind());
        match codec {
            SidecarCodec::Markdown => CodecRecord {
                codec: kind,
                codec_name: None,
                codec_version: None,
            },
            SidecarCodec::Folder(FolderIdentity { name, version }) => CodecRecord {
                codec: kind,
                codec_name: Some(name),
                codec_version: Some(version),
            },
        }
    }
}

/// Equality is the publication gate's comparison basis (ADR-0406 §5):
/// the load's re-baselined expectation compares against the sidecar it
/// read as one whole value, so every field the load overwrites
/// participates by construction — `FileStat`'s content-only equality
/// (mtime excluded) carries through the derive.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct SidecarManifest {
    /// The codec that wrote the sidecar — flattened, so the keys stay
    /// the flat `codec` (+ a supplied codec's `codec_name` and
    /// `codec_version`).
    #[serde(flatten)]
    pub(crate) codec: SidecarCodec,
    #[serde(default)]
    pub(crate) checkpoint_lsn: u64,
    #[serde(default)]
    pub(crate) commit_ts: u64,
    #[serde(default)]
    pub(in crate::codec) value_encoding: Option<u64>,
    #[serde(default)]
    pub(in crate::codec) next_node_id: i64,
    #[serde(default)]
    pub(in crate::codec) next_rel_id: i64,
    /// The catalog and graph type, carried by the one wire carrier —
    /// flattened inline, so the sidecar's shape is unchanged.
    #[serde(flatten)]
    pub(in crate::codec) catalog: catalog::CatalogWire,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::manifest::deserialize_checkpoint_theater"
    )]
    pub(in crate::codec) theater: Option<CheckpointTheater>,
    #[serde(default)]
    pub(in crate::codec) read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::codec) ontology: Option<String>,
    /// The codec's own state (ADR-0877: the markdown codec's learned
    /// schema, body configuration and embeddings), its keys flattened
    /// inline beside the host's.
    #[serde(flatten)]
    pub(in crate::codec) state: CodecState,
    /// Whether `files` records the store's own files (`relate.yaml`, the
    /// committed ontology) beside the codec's: every sidecar this engine
    /// writes does. A markdown sidecar an older engine wrote guarded the
    /// node files only, so its dirty-WAL guard ignores the store's own
    /// files until the next sidecar write records them (ADR-0877).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::codec) guards_store_files: bool,
    /// The walk-admission exclusion set this store's last load resolved
    /// (ADR-0804): the canonical `exclude` patterns the load
    /// walked under — engine-authored state, recorded beside the `files`
    /// stats it produced. THE ONE RECORDED-LIST CONSUMER is the cold
    /// byte accounting (`snapshot_data_bytes`); the load and the
    /// dirty-WAL guard read the open's resolved admission set instead,
    /// and the checkpoint's census, plan and the journal each compile
    /// their own session/intent copy (ADR-0804 §3). Empty when the store
    /// declares no list, and unknown to an older engine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(in crate::codec) exclude: Vec<String>,
    /// Every guarded file at the last checkpoint with its length and
    /// crc32 — the dirty-WAL and external-write guard's expectation.
    #[serde(default)]
    pub(in crate::codec) files: BTreeMap<String, FileStat>,
    /// The stable node ids (ADR-0406 §5's WAL-recovery contract), keyed
    /// by the member's node key: restored at load so id-based WAL replay
    /// after a checkpoint addresses the same nodes the writes named.
    #[serde(default)]
    pub(in crate::codec) node_ids: BTreeMap<String, i64>,
    /// The stable relationship ids, keyed by the member's canonical
    /// relationship identity.
    #[serde(default)]
    pub(in crate::codec) rel_ids: BTreeMap<String, i64>,
}

impl SidecarManifest {
    /// An empty sidecar of `codec` — a store's bootstrap skeleton, the
    /// base a first load re-baselines. The marker stays absent on
    /// purpose: the one absent policy at the load gate answers it
    /// (ADR-0747).
    pub(in crate::codec) fn bootstrap(codec: SidecarCodec) -> Self {
        Self {
            codec,
            checkpoint_lsn: 0,
            commit_ts: 0,
            value_encoding: None,
            next_node_id: 0,
            next_rel_id: 0,
            catalog: catalog::CatalogWire::default(),
            theater: None,
            read_only: false,
            ontology: None,
            state: CodecState::default(),
            guards_store_files: false,
            exclude: Vec::new(),
            files: BTreeMap::new(),
            node_ids: BTreeMap::new(),
            rel_ids: BTreeMap::new(),
        }
    }

    /// Refuse a codec's state that names one of the sidecar's own keys
    /// ([`Self::is_host_key`]): the state is flattened beside the host's
    /// fields, so a colliding key would write a sidecar that no longer
    /// reads back as itself — a store unopenable after a successful
    /// checkpoint. Checked where a codec answers with its state, before
    /// anything is written; refused naming the codec and the key.
    pub(in crate::codec) fn admit_state(class: &FolderFiles<'_>, state: &CodecState) -> Result<()> {
        match state.0.keys().find(|key| Self::is_host_key(key)) {
            Some(key) => Err(class.error(format!(
                "the codec's state names '{key}', a key the sidecar manifest records itself; a \
                 codec's state keys must not collide with the host's"
            ))),
            None => Ok(()),
        }
    }

    /// Whether `key` is one of the sidecar's own keys, derived from the
    /// manifest's one serde shape — never a hand-kept list beside it: a
    /// bootstrap sidecar whose state holds only `key` must read back as
    /// itself, and does exactly when no host field (named, flattened, or
    /// one an absent optional leaves out of the bytes) consumes or
    /// refuses the key.
    pub(in crate::codec) fn is_host_key(key: &str) -> bool {
        let probe = Self {
            state: CodecState(serde_json::Map::from_iter([(
                key.to_string(),
                serde_json::Value::String("codec state".to_string()),
            )])),
            ..Self::bootstrap(SidecarCodec::Markdown)
        };
        let bytes = serde_json::to_vec(&probe).expect("a sidecar manifest always serializes");
        serde_json::from_slice::<Self>(&bytes).map_or(true, |read| read != probe)
    }

    pub(in crate::codec) fn with_recorded_mtimes(
        mut self,
        vfs: &dyn Vfs,
        paths: impl IntoIterator<Item: AsRef<str>>,
    ) -> Result<Self> {
        for path in paths {
            let path = path.as_ref();
            if let Some(stat) = self.files.get_mut(path) {
                stat.mtime = vfs.metadata(path)?.mtime;
            }
        }
        Ok(self)
    }

    /// The manifest's `value_encoding` resolved into the decode encoding
    /// and the open-report marker — every member's one absent-marker
    /// policy. A store without a sidecar was never written by an older
    /// engine, so its absent marker classifies as the current encoding,
    /// not legacy 1 (the bootstrap skeleton carries it); a present
    /// sidecar with no marker gets the same current-encoding default — a
    /// file without the marker predates the `uuid` tag, which always
    /// stamps 4 (ADR-0747). The policy is `current_for`, the one spelling
    /// of the expected-current fact, the same one classify consults.
    pub(in crate::codec) fn resolve_value_encoding(
        &self,
    ) -> Result<(u64, crate::version::SnapshotMarker)> {
        let has_ontology = self.ontology.is_some();
        crate::version::value_encoding::resolve(
            self.value_encoding,
            crate::version::value_encoding::current_for(has_ontology),
            has_ontology,
        )
    }
}

/// The guard's content digest — the crc32 every [`FileStat`] records
/// and every differ check recomputes.
fn crc(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// The stat-first digest of one guarded file: length (cheap, consulted
/// first) and crc32 of content (consulted on length match).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(in crate::codec) struct FileStat {
    pub(in crate::codec) len: u64,
    pub(in crate::codec) crc: u32,
    /// The entry's modification time when the VFS reports one — the
    /// stat-first half of the ADR-0406 §5 guard (absent on virtual
    /// backends; the crc then proves the file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::codec) mtime: Option<u64>,
}

/// A file's identity is its content digest (length + crc); `mtime` is
/// advisory guard metadata — a fresh write can carry a different mtime
/// with identical content, so it never participates in equality
/// (vault_matches) — only the stat-first guard consults it.
impl PartialEq for FileStat {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.crc == other.crc
    }
}
impl Eq for FileStat {}

impl FileStat {
    /// The stat of `bytes` as the guards record it; the caller fills
    /// `mtime` from the VFS when it reports one.
    pub(in crate::codec) fn of(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            crc: crc(bytes),
            mtime: None,
        }
    }

    /// Does `bytes` differ from this recorded stat? The negation of the
    /// one content-based equality — the predicate the journal's touched
    /// check and the crc fallback of the guards consult.
    pub(in crate::codec) fn differs_from(&self, bytes: &[u8]) -> bool {
        *self != Self::of(bytes)
    }
}

/// Which reader reads a sidecar — the one role that decides both which
/// sidecar it accepts and how it answers a legacy-spelling sidecar
/// (ADR-0623):
///
/// - [`Self::Member`]: the load's reader for one family member, whose
///   words every refusal speaks; a legacy sidecar refuses with the
///   reachable repair — resolving it would open a split-brain store,
///   reads at `.cypherlite/` and writes at `.relate/`.
/// - [`Self::Core`]: the codec-neutral projection of the adopted
///   sidecar, whichever member wrote it; a legacy sidecar refuses like
///   the load's reader.
/// - [`Self::Cold`]: the cold read, codec-neutral, accepting a legacy
///   sidecar — a cold read never adopts, but an un-adopted store still
///   deserves its envelope.
///
/// Every other legacy shape (unparseable, another codec) refuses
/// identically whatever the role.
#[derive(Clone, Copy)]
enum ManifestRead<'a> {
    Member(&'a FolderFiles<'a>),
    Core,
    Cold,
}

impl ManifestRead<'_> {
    /// Whether the role reads a legacy-spelling sidecar instead of
    /// refusing it.
    fn accepts_legacy(self) -> bool {
        matches!(self, ManifestRead::Cold)
    }

    /// The reader's refusal, in the member's words when it reads for
    /// one.
    fn error(self, message: String) -> Error {
        match self {
            ManifestRead::Member(class) => class.error(message),
            ManifestRead::Core | ManifestRead::Cold => Error::storage(message),
        }
    }

    /// What the reader expects, as its refusals name it.
    fn expected(self) -> String {
        match self {
            ManifestRead::Member(class) => class.kind().to_string(),
            ManifestRead::Core | ManifestRead::Cold => "a folder-store codec".to_string(),
        }
    }

    /// A sidecar that names another codec than the expected one — the
    /// one refusal, shared by both spellings.
    fn other(self, other: SnapshotCodecKind) -> Error {
        let expected = self.expected();
        self.error(format!(
            "sidecar manifest names codec {other}, not {expected}"
        ))
    }

    /// A sidecar whose codec keys do not classify (it does not parse,
    /// or names no codec) — the one refusal, naming the probe's cause.
    fn unparseable(self, cause: Unparseable) -> Error {
        let expected = self.expected();
        self.error(format!(
            "sidecar manifest names no codec or does not parse ({cause}), not {expected}"
        ))
    }

    /// A sidecar whose codec keys name the expected member but whose
    /// whole manifest does not parse — the parser's own words kept.
    fn malformed(self, error: serde_json::Error) -> Error {
        let expected = self.expected();
        self.error(format!(
            "sidecar manifest names {expected} but does not parse: {error}"
        ))
    }

    /// The member's typed manifest from a classified sidecar.
    fn admit(self, codec: SidecarCodec, bytes: &[u8]) -> Result<SidecarManifest> {
        if let ManifestRead::Member(class) = self {
            if codec.kind() != class.kind() {
                return Err(self.other(codec.kind()));
            }
        }
        serde_json::from_slice(bytes).map_err(|e| self.malformed(e))
    }
}

/// The reachable legacy-sidecar repair for this store (ADR-0623): a
/// native root adopts at its next writable open; a caller-supplied VFS
/// has no folder rename every backend can perform, so its owner does
/// it — or constructs the store writable once, which adopts through
/// the backend's own `Vfs::rename`.
fn legacy_repair_for(target: &StoreTarget) -> LegacySidecarRepair {
    if target.filesystem_dir().is_some() {
        LegacySidecarRepair::AdoptAtNextWritableOpen
    } else {
        LegacySidecarRepair::CallerRenames
    }
}

/// A sidecar a reader resolved: the typed manifest and the length of
/// the bytes it parsed from — the sidecar's own size, which the byte
/// accounting counts without a second stat.
pub(crate) struct ResolvedSidecar {
    pub(crate) manifest: SidecarManifest,
    pub(crate) len: u64,
}

/// The one manifest reader (ADR-0406 §5, ADR-0623): the spelling
/// resolves first — the adopted sidecar when one is present, else the
/// legacy one — and one match over the resolved probe decides, the
/// [`ManifestRead`] role supplying the accepted member and the legacy
/// outcome. The two spellings differ only where the match says so: an
/// unparseable legacy sidecar, or a parsed one the role refuses,
/// answers the reachable repair.
fn read_manifest_with(
    target: &StoreTarget,
    role: ManifestRead<'_>,
) -> Result<Option<ResolvedSidecar>> {
    let vfs = target.vfs();
    let (spelling, probe) = match probe_sidecar(&*vfs, SidecarSpelling::Adopted)? {
        ManifestProbe::Absent => (
            SidecarSpelling::Legacy,
            probe_sidecar(&*vfs, SidecarSpelling::Legacy)?,
        ),
        adopted => (SidecarSpelling::Adopted, adopted),
    };
    match (probe, spelling) {
        (ManifestProbe::Absent, _) => Ok(None),
        (ManifestProbe::Other(codec), _) => Err(role.other(codec)),
        (ManifestProbe::Unparseable(cause), SidecarSpelling::Adopted) => {
            Err(role.unparseable(cause))
        }
        (ManifestProbe::Sidecar { .. }, SidecarSpelling::Legacy) if !role.accepts_legacy() => {
            Err(legacy_sidecar_error(legacy_repair_for(target)))
        }
        (ManifestProbe::Unparseable(_), SidecarSpelling::Legacy) => {
            Err(legacy_sidecar_error(legacy_repair_for(target)))
        }
        (ManifestProbe::Sidecar { codec, bytes }, _) => Ok(Some(ResolvedSidecar {
            manifest: role.admit(codec, &bytes)?,
            len: bytes.len() as u64,
        })),
    }
}

/// The load's manifest reader for one folder store: the legacy sidecar
/// refuses with the reachable repair (ADR-0623), and a sidecar another
/// codec kind wrote refuses in this store's words.
pub(in crate::codec) fn read_manifest(
    target: &StoreTarget,
    class: &FolderFiles<'_>,
) -> Result<Option<SidecarManifest>> {
    Ok(read_manifest_with(target, ManifestRead::Member(class))?.map(|resolved| resolved.manifest))
}

/// A store's adopted sidecar, whichever codec wrote it (the published
/// LSN, the recorded exclusion set, the recorded folder codec and its
/// state): the legacy sidecar refuses like the load's reader.
pub(crate) fn read_manifest_core(target: &StoreTarget) -> Result<Option<SidecarManifest>> {
    Ok(read_manifest_with(target, ManifestRead::Core)?.map(|resolved| resolved.manifest))
}

/// The resolved exclusion set the sidecar's manifest records (ADR-0804)
/// — the last load's own resolution, the value the storage wrapper's
/// session-less callers (which just loaded under it) pass into their
/// cut. `None` when the store carries no sidecar yet.
pub(crate) fn manifest_exclude(target: &StoreTarget) -> Result<Option<Vec<String>>> {
    Ok(read_manifest_core(target)?.map(|manifest| manifest.exclude))
}

/// The cold read's sidecar projection (ADR-0165, ADR-0623): the
/// codec-neutral reader at either spelling, accepting the legacy
/// sidecar instead of refusing it — a cold read never adopts and never
/// renames, but a pre-rename store still projects its envelope instead
/// of reporting a fresh store — beside the resolved sidecar's byte
/// length, whichever spelling it resolved.
pub(crate) fn read_manifest_cold(target: &StoreTarget) -> Result<Option<ResolvedSidecar>> {
    read_manifest_with(target, ManifestRead::Cold)
}

/// The published checkpoint LSN a sidecar store's adopted sidecar
/// records — the ops table's sidecar row (`None` when the store has no
/// sidecar yet).
pub(crate) fn published_checkpoint_lsn(target: &StoreTarget) -> Result<Option<u64>> {
    Ok(read_manifest_core(target)?.map(|manifest| manifest.checkpoint_lsn))
}

/// Publish `manifest` as the sidecar, under the sidecar's bound,
/// speaking `class`'s refusals.
pub(in crate::codec) fn write_manifest(
    vfs: &dyn Vfs,
    class: &FolderFiles<'_>,
    manifest: &SidecarManifest,
) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| class.error(format!("serializing sidecar manifest: {e}")))?;
    if sidecar_past_bound(bytes.len() as u64) {
        return Err(class.error(format!(
            "{MANIFEST} exceeds {MAX_SIDECAR}-byte sidecar limit"
        )));
    }
    atomic_write(vfs, MANIFEST, &bytes)
}
