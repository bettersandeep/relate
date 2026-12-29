//! The store-committed config file (ADR-0719): `relate.yaml` at the
//! root of any directory store, or in-band inside a `.rl` bundle — the
//! store's client contract, user-owned and committed, which the engine
//! reads and never edits (a `.rl` bundle's in-band copy changes only by
//! a carry or by [`BundleSidecar`]). Read once at the top of
//! every fresh load
//! ([`crate::open::load_with_checkpoint_lsn`]), beside the codec's
//! snapshot rather than inside it, so both halves reach their owners:
//! the preview declaration travels out to the facade's resolution
//! union, and the `folder:` namespace's ontology locator and exclude
//! patterns thread into the folder stores' committed-ontology discovery
//! (ADR-0837 §2) and walk (ADR-0804, ADR-0877).
//!
//! The file deserializes into one typed raw model ([`RawConfig`]) —
//! the model's fields are the format's key vocabulary, and serde's
//! `deny_unknown_fields` refuses any other key at either level, naming
//! the known ones. Structural refusals name the file through [`file_error`]:
//! an unknown format version, an unknown key, a wrong value type, or a
//! locator that escapes the root; unknown preview feature names are ignored
//! with warnings carried on [`StoreConfig::preview`] (ADR-0931).
//!
//! The `folder.codec` key names the folder codec the store opens with —
//! a name, or a name with a version requirement and a SHA-256 pin
//! ([`DeclaredCodec`]); the facade resolves it when an open supplies no
//! codec, and refuses a requested snapshot codec it does not open as. It
//! has no `markdown:` alias.
//!
//! Semantics are codec-scoped where the concept is: the `folder:`
//! namespace (`folder.ontology`, `folder.exclude`; the `markdown:`
//! namespace's `ontology` and `exclude` are their aliases) is consulted
//! only by the codecs whose durable form is the files themselves — the
//! markdown vault and the folder store — and is inert on every other
//! codec, which stores its ontology in its own WAL and snapshot
//! (ADR-0120). Inert is scoped to known keys: every section's
//! shape validates on every store, so a typo refuses on any codec, never
//! silently no-ops.

use relate_core::{ParsedPreview, PreviewFeatures, PreviewSource, STORE_CONFIG_FILE};
use relate_model::folder_codec::{is_codec_name, CodecPin};
use serde::Deserialize;

use crate::vfs::Vfs;
use crate::{Error, Result, SnapshotCodecKind, StoreTarget};

/// The config format version this engine reads (ADR-0719 decision 2,
/// ADR-1079): the file format's own forward compatibility, never an engine
/// pin. Omitting `version` defaults to this value.
const FORMAT_VERSION: u64 = 1;

fn default_format_version() -> u64 {
    FORMAT_VERSION
}

/// The store's client contract as the file declared it (ADR-0719, ADR-0931):
/// the preview declaration (enabled listed features plus any unknown-name
/// warnings), the committed ontology file's locator (ADR-0837 §2), and the
/// paths a folder store's walk never admits (ADR-0804, ADR-0877). The
/// fields are private so consumers union and probe without re-validating.
/// A root carrying no `relate.yaml` reads as [`Default`].
#[derive(Debug, Default)]
pub struct StoreConfig {
    preview: ParsedPreview,
    ontology: Option<String>,
    /// The paths a folder store's walk never admits (ADR-0804, ADR-0877:
    /// `folder.exclude`, or its `markdown.exclude` alias) —
    /// the file's declared contract, as canonical root-relative patterns
    /// validated whole by the one reader. The load's own read of this
    /// value resolves the open's effective set (a folder store's list
    /// verbatim; a Follow session keeps the set it opened with); the
    /// facade applies the one codec gate at the row it installs. Empty
    /// when neither key is present or the list empty.
    exclude: Vec<String>,
    codec: Option<DeclaredCodec>,
    mcp_store_info: bool,
}

/// The folder codec a store names (`folder.codec`): the codec's name and
/// the pin the codec an open resolves must meet. A store names a codec;
/// it never supplies one — the host resolves the name to a codec it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredCodec {
    name: String,
    pin: CodecPin,
}

impl DeclaredCodec {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn pin(&self) -> &CodecPin {
        &self.pin
    }

    /// The built-in snapshot codec the name names — `markdown`, the one
    /// built-in folder codec — resolved without a provider; `None` for a
    /// codec the host's provider resolves.
    pub fn builtin(&self) -> Option<SnapshotCodecKind> {
        SnapshotCodecKind::builtin_named(&self.name)
    }
}

impl StoreConfig {
    /// The store's parsed preview declaration — enabled listed features plus any
    /// unknown-name warnings (ADR-0719, ADR-0931). Empty when absent or empty.
    pub fn preview(&self) -> &ParsedPreview {
        &self.preview
    }

    /// The committed-ontology locator (ADR-0837 §2: `folder.ontology`,
    /// or its `markdown.ontology` alias), canonical
    /// root-relative form — the spelling the VFS opens, so it compares
    /// equal to a fixed spelling naming the same file. `None` when neither
    /// key is present; consulted by the markdown and folder codecs only.
    pub(crate) fn ontology(&self) -> Option<&str> {
        self.ontology.as_deref()
    }

    /// The file's declared `exclude` patterns (ADR-0804, ADR-0877) — the
    /// raw contract the load's own read resolves the effective set from
    /// (folder stores verbatim; a Follow session freezes its own); the
    /// facade gates the codec at the row it installs.
    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }

    /// The folder codec the store names; `None` when `folder.codec` is
    /// absent.
    pub fn codec(&self) -> Option<&DeclaredCodec> {
        self.codec.as_ref()
    }

    /// Whether `relate.yaml` enables MCP live store-info exposure
    /// (`mcp.store_info`, ADR-1078). Defaults to `false`.
    pub fn mcp_store_info(&self) -> bool {
        self.mcp_store_info
    }

    /// The one codec-scoping decision (ADR-0804, ADR-0877): the declared
    /// list a folder store's open admits under, empty on every other
    /// codec — where the list is inert. The ONE site whose answer is
    /// observable consults this method (the facade's `SHOW SETTINGS`
    /// install); every other carrier — the checkpoint cut, the publish
    /// path — threads the declared list ungated, where it rides inertly
    /// for the other codecs exactly the way the cut's `rewrite` field
    /// rides for non-Parquet ones (a folder store's checkpoint is the
    /// list's only reader).
    pub fn exclude_for(&self, codec: SnapshotCodecKind) -> Vec<String> {
        if codec.is_folder_store() {
            self.exclude.clone()
        } else {
            Vec::new()
        }
    }
}

/// The file's typed raw model — the one statement of the format's key
/// vocabulary. `deny_unknown_fields` at both levels makes an unknown
/// key a refusal that names the known keys from these fields; a value
/// of the wrong type is serde's typed refusal.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default = "default_format_version")]
    version: u64,
    #[serde(default)]
    preview: Vec<String>,
    #[serde(default)]
    folder: RawFolderKeys,
    #[serde(default)]
    markdown: RawMarkdownKeys,
    #[serde(default)]
    mcp: RawMcpKeys,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawMcpKeys {
    #[serde(default)]
    store_info: bool,
}

/// The folder stores' keys (ADR-0837 §2, ADR-0877): the codec the store
/// names, and the keys the `markdown:` namespace spells too.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawFolderKeys {
    ontology: Option<String>,
    exclude: Option<Vec<String>>,
    codec: Option<serde_json::Value>,
}

/// The `markdown:` namespace: the older spelling a markdown vault
/// declared `folder.ontology` and `folder.exclude` under, their aliases.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawMarkdownKeys {
    ontology: Option<String>,
    exclude: Option<Vec<String>>,
}

/// `folder.codec`'s map form: the name and its optional pin.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPinnedCodec {
    name: String,
    version: Option<String>,
    sha256: Option<String>,
}

/// Every refusal of the file names it through this one wrap — the
/// config reader's and the markdown discovery's own locator refusals
/// alike, so one file's refusals share one prefix and one error class.
pub(crate) fn file_error(reason: impl std::fmt::Display) -> Error {
    named_file_error(STORE_CONFIG_FILE, reason)
}

/// [`file_error`] for a file at another spelling — the `.rl` sidecar,
/// named by its host path so the refusal points at the file to fix.
fn named_file_error(file: &str, reason: impl std::fmt::Display) -> Error {
    Error::storage(format!("store config file {file}: {reason}"))
}

/// Read and validate the store's committed config, [`Default`] when the
/// root carries no such file — the file's declared contract, faithful:
/// the reader is codec-blind (shape validation is global; every
/// present file validates whole, naming the file), and the markdown
/// namespace's effective resolution happens at the load's own read and
/// the facade's codec gate, never by
/// mutating this value. The load reads it once per open, inside the
/// open, where a `.rl` bundle's imported in-band copy is already
/// visible — the one read that can be the one read (ADR-0719 decision
/// 8, ADR-0804).
pub(crate) fn read(target: &StoreTarget) -> Result<StoreConfig> {
    peek_vfs_config(&*target.vfs())
}

/// The root's config file — its exact bytes and the validated contract
/// they declare — `None` when the root carries no such file: the one
/// read-and-validate step [`read`] and [`carry`] share.
fn read_root(vfs: &dyn Vfs) -> Result<Option<(Vec<u8>, StoreConfig)>> {
    let Some(bytes) = read_bytes(vfs, STORE_CONFIG_FILE)? else {
        return Ok(None);
    };
    let config = parse(&bytes, STORE_CONFIG_FILE)?;
    Ok(Some((bytes, config)))
}

/// The publish/clone carry (ADR-0719): a source's committed config, read
/// once at the cut — its exact bytes and their parse, a file that no
/// longer parses refusing the read (and the clone) rather than planting a
/// broken contract in a fresh artifact — so the cut's checkpoint is
/// admitted under the very contract the carry plants ([`Self::config`]).
#[derive(Debug)]
pub struct CarriedConfig {
    bytes: Option<Vec<u8>>,
    config: StoreConfig,
}

impl CarriedConfig {
    /// `source`'s committed config as it stands now.
    pub fn read(source: &StoreTarget) -> Result<Self> {
        Ok(match read_root(&*source.vfs())? {
            Some((bytes, config)) => Self {
                bytes: Some(bytes),
                config,
            },
            None => Self {
                bytes: None,
                config: StoreConfig::default(),
            },
        })
    }

    /// The carried config's parse; the default for a source with none.
    pub fn config(&self) -> &StoreConfig {
        &self.config
    }

    /// Plant the carry in `dest` — a store the engine is creating —
    /// whose own open re-resolves it. Two files ride it:
    ///
    /// - the config file, its bytes exactly as [`Self::read`] read them;
    /// - the destination codec's committed-schema carry
    ///   ([`crate::codec::CodecOps::carry_committed_schema`]): into a
    ///   markdown destination, the committed ontology file `source`
    ///   resolves under the carried config, at the same root-relative
    ///   path; every other codec stores its schema in its snapshot,
    ///   where the checkpoint already carried it.
    ///
    /// A source carrying neither file carries nothing.
    pub fn carry(&self, source: &StoreTarget, dest: &StoreTarget) -> Result<()> {
        if let Some(bytes) = &self.bytes {
            crate::vfs::atomic_write(&*dest.vfs(), STORE_CONFIG_FILE, bytes)?;
        }
        (crate::codec::codec_ops(dest.snapshot_codec()).carry_committed_schema)(
            &*source.vfs(),
            dest,
            &self.config,
        )
    }
}

/// `source`'s committed config planted in `dest` in one step:
/// [`CarriedConfig::read`] then [`CarriedConfig::carry`]. A config file
/// that no longer parses refuses the carry.
pub fn carry(source: &StoreTarget, dest: &StoreTarget) -> Result<()> {
    CarriedConfig::read(source)?.carry(source, dest)
}

/// The committed config of the directory store at `uri`, read BEFORE the
/// open resolves the store's codec (ADR-0719) — so a preview row that
/// gates a storage representation (the Vortex shard codec, ADR-0703) can
/// be declared by the store itself. A memory URI, a `.rl` bundle (always
/// Parquet), a remote scheme or a missing path reads as the default; the
/// open re-reads the file under its lease, and a refusal here is the same
/// refusal, earlier.
#[doc(hidden)]
pub fn peek_directory_config(uri: &str) -> Result<StoreConfig> {
    Ok(peek_preflight_config(uri)?.unwrap_or_default())
}

/// The codec name the sidecar of the directory store at `uri` records
/// ([`crate::recorded_codec_name`]), peeked before the open like
/// [`peek_directory_config`]; `None` wherever that peek reads the
/// default.
#[doc(hidden)]
pub fn peek_directory_codec_name(uri: &str) -> Result<Option<String>> {
    peek_directory(uri).map_or(Ok(None), |vfs| crate::recorded_codec_name(&vfs))
}

/// Pre-open classification of `uri` shared by [`peek_preflight_config`],
/// [`peek_directory_config`], and [`peek_directory_codec_name`].
enum PeekTarget {
    /// Remote scheme or `.rl` bundle: store config lives inside the bundle or
    /// remote artifact and can only be read at open time.
    Unpeekable,
    /// Memory URI or nonexistent local directory (or any non-bundle path on
    /// `wasm32`, which has no native filesystem directories): cannot carry a
    /// committed directory `relate.yaml`, so pre-open defaults apply.
    MissingOrMemory,
    /// Existing local directory store whose root VFS can be peeked directly.
    #[cfg(not(target_arch = "wasm32"))]
    Directory(crate::vfs::NativeVfs),
}

fn classify_peek_target(uri: &str) -> PeekTarget {
    match crate::local_uri_path(uri) {
        Err(_) => PeekTarget::Unpeekable,
        Ok(None) => PeekTarget::MissingOrMemory,
        Ok(Some(path)) => {
            let path = std::path::Path::new(path);
            if crate::is_bundle_path(path) {
                return PeekTarget::Unpeekable;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if path.is_dir() {
                return PeekTarget::Directory(crate::vfs::NativeVfs::new(path));
            }
            PeekTarget::MissingOrMemory
        }
    }
}

/// Pre-open store configuration peek for `uri`: returns `Ok(None)` when `uri`
/// names a `.rl` bundle or a remote scheme (both may carry store config that
/// only open reads), `Ok(Some(config))` for an existing directory store, and
/// `Ok(Some(StoreConfig::default()))` for memory URIs or nonexistent local
/// paths (which cannot carry a committed `relate.yaml`).
#[doc(hidden)]
pub fn peek_preflight_config(uri: &str) -> Result<Option<StoreConfig>> {
    match classify_peek_target(uri) {
        PeekTarget::Unpeekable => Ok(None),
        PeekTarget::MissingOrMemory => Ok(Some(StoreConfig::default())),
        #[cfg(not(target_arch = "wasm32"))]
        PeekTarget::Directory(vfs) => peek_vfs_config(&vfs).map(Some),
    }
}

/// The directory store at `uri`, `None` where [`peek_directory_codec_name`]
/// has no native directory sidecar to inspect.
#[cfg(not(target_arch = "wasm32"))]
fn peek_directory(uri: &str) -> Option<crate::vfs::NativeVfs> {
    match classify_peek_target(uri) {
        PeekTarget::Directory(vfs) => Some(vfs),
        PeekTarget::Unpeekable | PeekTarget::MissingOrMemory => None,
    }
}

#[cfg(target_arch = "wasm32")]
fn peek_directory(_uri: &str) -> Option<crate::vfs::MemoryVfs> {
    None
}

/// [`peek_directory_config`] for a caller-supplied VFS root.
#[doc(hidden)]
pub fn peek_vfs_config(vfs: &dyn Vfs) -> Result<StoreConfig> {
    Ok(read_root(vfs)?.map_or_else(StoreConfig::default, |(_, config)| config))
}

/// The spelling a consumed `.rl` sidecar is renamed to (ADR-0719
/// decision 8), so the next open does not import it again.
pub const LOADED_STORE_CONFIG_FILE: &str = "relate.loaded.yaml";

/// The `.rl` sidecar import (ADR-0719 decision 8): a bundle's config
/// lives in-band, where no editor reaches it, so a `relate.yaml` beside
/// the bundle's host file is the edit. A writable open reads and
/// validates it whole BEFORE the bundle opens ([`Self::read`] — a refusal
/// names the file and changes nothing, not even creating a missing
/// bundle), then applies it under the bundle's exclusive lock, before
/// the config read, so the open resolves the imported contract
/// ([`Self::apply`]): the in-band copy becomes durable first — a file
/// with no YAML content clears it — and only then is the host file
/// renamed to [`LOADED_STORE_CONFIG_FILE`]. A crash between the two
/// steps leaves the sidecar in place, and the next open imports the
/// same bytes again. (A bundle inside a directory store's root never
/// gets here: the open refuses it as nested under that store's
/// identity, so a store's own `relate.yaml` is never consumed as a
/// sidecar.)
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct BundleSidecar {
    host: crate::vfs::NativeVfs,
    /// The validated file's exact bytes, as read.
    bytes: Vec<u8>,
    /// Whether the file holds no YAML content — the clear spelling.
    clears: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl BundleSidecar {
    /// Read and validate the sidecar beside `bundle_path`, `None` when
    /// there is none.
    pub(crate) fn read(bundle_path: &std::path::Path) -> Result<Option<Self>> {
        let host_dir = bundle_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let host = crate::vfs::NativeVfs::new(host_dir);
        let label = host_dir.join(STORE_CONFIG_FILE).display().to_string();
        let Some(bytes) = read_bytes(&host, &label)? else {
            return Ok(None);
        };
        let clears = declared_config(&bytes, &label)?.is_none();
        Ok(Some(Self {
            host,
            bytes,
            clears,
        }))
    }

    /// Make the sidecar the bundle's own copy, then mark it consumed. A
    /// host file edited since [`Self::read`] is left in place for the
    /// next writable open to import, never renamed as if it had landed.
    pub(crate) fn apply(self, bundle: &dyn Vfs) -> Result<()> {
        if self.clears {
            if bundle.exists(STORE_CONFIG_FILE)? {
                bundle.remove_file(STORE_CONFIG_FILE)?;
            }
        } else {
            crate::vfs::atomic_write(bundle, STORE_CONFIG_FILE, &self.bytes)?;
        }
        if !self.host.exists(STORE_CONFIG_FILE)? {
            return Ok(());
        }
        // Consume in one step, then confirm: the rename moves whatever the
        // host file holds now, so the renamed copy is compared with the
        // bytes that landed — an edit that raced in since `read` is
        // renamed back, for the next writable open to import. A renamed
        // copy that cannot be read back (an edit past the bound raced in)
        // is restored the same way: nothing is ever left marked consumed
        // unless it is the bytes that landed.
        self.host
            .rename(STORE_CONFIG_FILE, LOADED_STORE_CONFIG_FILE)?;
        let consumed = crate::snapshot::read_bounded_vfs_path(
            &self.host,
            LOADED_STORE_CONFIG_FILE,
            &crate::snapshot::STORE_CONFIG,
        );
        if consumed.as_deref().ok() != Some(self.bytes.as_slice()) {
            self.host
                .rename(LOADED_STORE_CONFIG_FILE, STORE_CONFIG_FILE)?;
        }
        self.host.sync_dir("")
    }
}

/// The file's exact bytes — the bounded read of [`STORE_CONFIG_FILE`]
/// on `vfs`, `None` when it carries no such file. `label` is only how a
/// refusal names the file (the sidecar's host path); the path read is
/// always [`STORE_CONFIG_FILE`] at `vfs`'s root.
fn read_bytes(vfs: &dyn Vfs, label: &str) -> Result<Option<Vec<u8>>> {
    if !vfs.exists(STORE_CONFIG_FILE)? {
        return Ok(None);
    }
    crate::snapshot::read_bounded_vfs_path(vfs, STORE_CONFIG_FILE, &crate::snapshot::STORE_CONFIG)
        .map(Some)
        .map_err(|e| named_file_error(label, e))
}

/// The one parse: deserialize the raw model, then resolve its two
/// typed values; `file` names the file in a refusal.
fn parse(bytes: &[u8], file: &str) -> Result<StoreConfig> {
    Ok(declared_config(bytes, file)?.unwrap_or_default())
}

/// The contract the bytes declare, validated — `None` when the file holds
/// no YAML content at all: the one typed answer every reader of the file
/// branches on (the default contract at a root, the clear as a sidecar).
fn declared_config(bytes: &[u8], file: &str) -> Result<Option<StoreConfig>> {
    declared(bytes, file)?
        .map(|document| config_of(document, file))
        .transpose()
}

/// The document the bytes declare — the frontmatter grammar's
/// restricted YAML 1.2 (JSON is a subset) — or `None` when the file holds
/// no YAML content at all (empty, blank, or comments only). The grammar
/// answers that, and every reader of the file branches on its one
/// answer: a content-free file declares the default contract at a store
/// root and clears a bundle's copy as a sidecar.
fn declared(bytes: &[u8], file: &str) -> Result<Option<serde_json::Value>> {
    let text = std::str::from_utf8(bytes).map_err(|e| named_file_error(file, e))?;
    match relate_markdown::parse_yaml_document(text).map_err(|e| named_file_error(file, e))? {
        relate_markdown::YamlDocument::Value(document) => Ok(Some(document)),
        relate_markdown::YamlDocument::Blank | relate_markdown::YamlDocument::CommentsOnly => {
            Ok(None)
        }
    }
}

/// The declared document as the store's contract: the raw model, then
/// its typed values (the leniently parsed preview declaration plus the
/// fail-closed ontology locator, exclusion patterns, and folder codec).
fn config_of(document: serde_json::Value, file: &str) -> Result<StoreConfig> {
    let raw = raw_config(document, file)?;
    Ok(StoreConfig {
        preview: PreviewFeatures::from_names(
            PreviewSource::Config,
            file,
            raw.preview.iter().map(String::as_str),
        ),
        ontology: ontology_locator(&raw).map_err(|reason| named_file_error(file, reason))?,
        exclude: exclude_patterns(&raw).map_err(|reason| named_file_error(file, reason))?,
        codec: declared_codec(&raw).map_err(|reason| named_file_error(file, reason))?,
        mcp_store_info: raw.mcp.store_info,
    })
}

/// `folder.codec`: a name, or a map of the name and its pin.
fn declared_codec(raw: &RawConfig) -> std::result::Result<Option<DeclaredCodec>, String> {
    let Some(value) = &raw.folder.codec else {
        return Ok(None);
    };
    let (name, pin) = match value {
        serde_json::Value::String(name) => (name.clone(), CodecPin::default()),
        serde_json::Value::Object(_) => {
            let pinned =
                RawPinnedCodec::deserialize(value).map_err(|e| format!("folder.codec: {e}"))?;
            let pin = CodecPin::parse(pinned.version.as_deref(), pinned.sha256.as_deref())
                .map_err(|reason| format!("folder.codec {reason}"))?;
            (pinned.name, pin)
        }
        _ => {
            return Err(
                "folder.codec must be a codec name or a map of name, version and sha256"
                    .to_string(),
            )
        }
    };
    if !is_codec_name(&name) {
        return Err(format!(
            "folder.codec name {name:?} must be 1 to 64 characters of A-Z, a-z, 0-9, '.', '_' \
             and '-'"
        ));
    }
    match SnapshotCodecKind::builtin_named(&name) {
        None => {}
        Some(SnapshotCodecKind::Markdown) if name == SnapshotCodecKind::Markdown.as_str() => {
            if !pin.is_empty() {
                return Err(
                    "folder.codec markdown is the built-in codec; it takes no version or sha256 pin"
                        .to_string(),
                );
            }
        }
        Some(kind) => {
            return Err(format!(
                "folder.codec {name:?} spells the built-in snapshot codec '{kind}'; the one \
                 built-in folder codec is 'markdown'"
            ))
        }
    }
    Ok(Some(DeclaredCodec { name, pin }))
}

/// The one exclusion list the two spellings declare (ADR-0877):
/// `folder.exclude`, or its `markdown.exclude` alias; both declaring
/// different lists is a refusal.
fn exclude_patterns(raw: &RawConfig) -> std::result::Result<Vec<String>, String> {
    let patterns = reconcile_alias(
        "exclude pattern",
        raw.folder.exclude.as_deref(),
        raw.markdown.exclude.as_deref(),
        |what, patterns: &[String]| {
            patterns
                .iter()
                .map(|pattern| canonical_root_relative(what, pattern))
                .collect::<std::result::Result<Vec<_>, _>>()
        },
        |_, _| {
            "the folder.exclude list and its markdown.exclude alias declare different patterns; \
             a store has one exclusion list — keep one"
                .to_string()
        },
    )?;
    Ok(patterns.unwrap_or_default())
}

/// The one locator the two spellings declare (ADR-0837 §2):
/// `folder.ontology`, or its `markdown.ontology` alias; both naming
/// different files is a refusal naming both.
fn ontology_locator(raw: &RawConfig) -> std::result::Result<Option<String>, String> {
    reconcile_alias(
        "ontology locator",
        raw.folder.ontology.as_deref(),
        raw.markdown.ontology.as_deref(),
        canonical_root_relative,
        |top, alias| {
            format!(
                "the folder.ontology locator names '{top}' and its markdown.ontology alias names \
                 '{alias}'; a store's committed ontology is one document — keep one"
            )
        },
    )
}

/// One folder-store fact the `folder:` namespace and its `markdown:`
/// alias both spell (ADR-0837 §2, ADR-0877) — the one reconciliation
/// every such key runs: each declared spelling (`folder`, `alias`) is
/// canonicalized under its own key name (`folder.<what>`,
/// `markdown.<what>`), then the one value they declare; both declaring
/// different values is refused through `conflict`, which words the key's
/// own refusal.
fn reconcile_alias<S: ?Sized, T: PartialEq>(
    what: &str,
    folder: Option<&S>,
    alias: Option<&S>,
    canonical: impl Fn(&str, &S) -> std::result::Result<T, String>,
    conflict: impl FnOnce(&T, &T) -> String,
) -> std::result::Result<Option<T>, String> {
    let spelled = |value: Option<&S>, name: &str| {
        value
            .map(|value| canonical(&format!("{name}.{what}"), value))
            .transpose()
    };
    let folder = spelled(folder, "folder")?;
    let alias = spelled(alias, "markdown")?;
    match (folder, alias) {
        (Some(folder), Some(alias)) if folder != alias => Err(conflict(&folder, &alias)),
        (folder, alias) => Ok(folder.or(alias)),
    }
}

/// The document as the raw model: deserialized with unknown keys
/// refused, and the format version checked.
fn raw_config(value: serde_json::Value, file: &str) -> Result<RawConfig> {
    let raw: RawConfig = serde_json::from_value(value).map_err(|e| named_file_error(file, e))?;
    if raw.version != FORMAT_VERSION {
        return Err(named_file_error(
            file,
            format!(
                "format version {} is not one this engine reads \
                 (this engine reads version {FORMAT_VERSION})",
                raw.version
            ),
        ));
    }
    Ok(raw)
}

/// The one canonicalization shell both folder-store keys share — the
/// locator's and the exclude pattern's (ADR-0804): the VFS's
/// root-relative segment policy (`.` and empty segments skipped; `..`,
/// backslashes, absolute paths and drive prefixes refused), so
/// `./ontology.yaml` and `ontology.yaml` are one file and `./inbox/`
/// and `inbox` are one pattern; the glob metacharacters (`*`, `?`) are
/// ordinary segment bytes to the policy and pass through untouched.
/// Refused (naming which key and which spelling) when the value is
/// empty or escapes the root.
fn canonical_root_relative(what: &str, path: &str) -> std::result::Result<String, String> {
    match crate::vfs::root_relative_segments(path) {
        Ok(segments) if !segments.is_empty() => Ok(segments.join("/")),
        _ => Err(format!(
            "the {what} {path:?} must be a non-empty path relative \
             to the store root, without .. segments, backslashes or a drive prefix"
        )),
    }
}

#[cfg(test)]
mod tests;
