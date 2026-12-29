//! The open path of [`Database`] (ADR-0371): `open`, `open_read_only`,
//! `open_with_wal_dir`, `open_with`, `open_vfs`, and `open_store` with its
//! resolve_* wiring — split out of lib.rs so that file stays under the
//! 1k-line budget (LABS-392). Inherent methods on `Database`; the public
//! paths are unchanged.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use relate_core::{
    with_load_scope, Error, LoadThreads, OpenTransientTracker, PreviewFeatures, ResolvedPreview,
    Result,
};
use relate_executor::{CsvPolicy, Graph, PatternEngine};
use relate_storage::{
    open_store_for_mode_with_reverse_maps, parse_uri_opening_mode, CodecOpenConfig,
    SnapshotCodecKind, StoreTarget, Vfs, Wal,
};

use super::commit_timing::commit_timing_env;
use super::folder_codec::StoreCodec;
use super::ontology;
use super::open_config::{
    reject_cypherlite_env, resolve_bulk_batch_limits, resolve_checkpoint_interval,
    resolve_codec_and_config, resolve_durability_mode, resolve_expression_memo_budget,
    resolve_expression_memory_limit, resolve_load_csv_dir, resolve_load_csv_max_bytes,
    resolve_load_threads, resolve_max_traversal_depth, resolve_memory_limit,
    resolve_pattern_engine, resolve_preflight_preview, resolve_token_limits,
    resolve_wal_payload_limit, PreflightPreview,
};
use super::shared::{OpenResolved, SharedOpenState};
use super::token_budget;
use super::{
    check_loaded_graph, report_trimmed_tail, CreateMode, Database, DurabilityMode, OpenMode,
    OpenOptions, Shared,
};

/// What the loader selection hands the open: the storage family's
/// read-only carrier — graph, WAL, checkpointed ontology document,
/// and committed schema (ADR-0649 — `None` for every store whose
/// format defines no committed schema files) — under its facade name,
/// marking that it passed the screen below. One shape across the
/// boundary, never a second re-declaration of the same fields.
pub(crate) type ScreenedOpen = relate_storage::ReadonlyStore<Graph>;

/// The one loader selection and screen for a store open — the open
/// path and the Follow-mode reload both load through this, so both
/// policies have one home. `relate_storage::open_store_for_mode` owns
/// the mode-aware dispatch between the non-trimming read-only loader
/// (ADR-0136) and the notifying writable loader (which reports each
/// trimmed torn tail immediately through `report_trimmed_tail`). The
/// typed [`OpenMode`] — the same one the `StoreTarget` was constructed
/// from — decides, so the loader choice cannot disagree with the
/// construction. The screen every consumer of a loaded ontology
/// document owes it runs once on the returned carrier, whichever loader
/// ran: a stored document must parse before it is trusted (a corrupt or
/// hand-crafted record surfaces here rather than at the first procedure
/// that touches it).
pub(crate) fn open_store_screened(
    target: &StoreTarget,
    mode: OpenMode,
    wal_payload_limit: u64,
    admission: &relate_storage::OpenAdmission,
    omit_reverse_maps: bool,
) -> Result<ScreenedOpen> {
    let opened = open_store_for_mode_with_reverse_maps(
        target,
        mode.storage_mode(),
        wal_payload_limit,
        &mut report_trimmed_tail,
        admission,
        omit_reverse_maps,
    )?
    .store;
    ontology::validate_stored_document(opened.ontology.as_deref())?;
    Ok(opened)
}

/// [`open_store_screened`] inside a load scope of `threads`: the load's
/// transient allocations are charged to one fresh tracker, and its peak is
/// returned beside the screened store. The open and the Follow gap reload
/// both load through this; a Follow reload passes the session's frozen
/// markdown exclusion list (`frozen_exclude`, ADR-0804) so the reload
/// walks under the open's resolution — an edited `relate.yaml` takes
/// effect at the next open, never mid-session.
pub(crate) fn open_store_scoped(
    target: &StoreTarget,
    mode: OpenMode,
    wal_payload_limit: u64,
    threads: LoadThreads,
    admission: &relate_storage::OpenAdmission,
    omit_reverse_maps: bool,
) -> Result<(ScreenedOpen, u64)> {
    let tracker = Arc::new(OpenTransientTracker::new());
    let opened = with_load_scope(threads, Arc::clone(&tracker), || {
        open_store_screened(
            target,
            mode,
            wal_payload_limit,
            admission,
            omit_reverse_maps,
        )
    })?;
    Ok((opened, tracker.peak_bytes()))
}

/// ADR-0703's opt-in, decided and proven buildable in one step: the
/// typed field or the preview row, over the preview set the caller
/// resolved. A requested store on a feature-less build fails closed. The
/// open runs it before the codec resolves
/// ([`install_vortex_codec_if_requested`], over the pre-open sources and
/// the peeked declaration) and again in [`resolve_loaded_preview`] over
/// the full union, whose answer is the attach decision.
fn resolve_vortex(opts: &OpenOptions, preview: PreviewFeatures) -> Result<bool> {
    let requested = opts.vortex_store || preview.enabled(relate_core::PreviewFeature::VortexStore);
    #[cfg(not(feature = "vortex-store"))]
    if requested {
        return Err(Error::storage(
            "vortex property store is not compiled into this build \
             (enable the \"vortex-store\" cargo feature)",
        ));
    }
    Ok(requested)
}

/// ADR-0703's shard codec installs when a source asks for the store —
/// the pre-open sources, or the directory store's own committed
/// declaration (ADR-0719), peeked before the open resolves the store's
/// codec. A build without the feature refuses here, before any lease. A
/// Vortex snapshot format named with no opt-in still fails closed, at the
/// codec's availability check (the registry is process-wide, so an
/// earlier opted-in open in the same process keeps it installed). The
/// peeked config is this preflight's alone: the open's vault admission
/// (ADR-0804) resolves later, inside the load's own read, where a `.rl`
/// bundle's imported in-band copy is visible.
fn install_vortex_codec_if_requested(
    opts: &OpenOptions,
    preflight: &PreflightPreview,
    declared: &relate_storage::StoreConfig,
) -> Result<()> {
    if resolve_vortex(opts, preflight.union_with(declared))? {
        #[cfg(feature = "vortex-store")]
        relate_storage::install_vortex_shard_codec();
    }
    Ok(())
}

struct LoadedPreview {
    resolved: ResolvedPreview,
    vortex_store: bool,
    committed: Option<crate::committed::ResolvedCommitted>,
}

fn resolve_loaded_preview(
    preflight: PreflightPreview,
    config: &relate_storage::StoreConfig,
    opts: &OpenOptions,
    committed: Option<relate_storage::CommittedSchema>,
) -> Result<LoadedPreview> {
    let resolved = preflight.complete(config);
    let union = resolved.features();
    Ok(LoadedPreview {
        resolved,
        vortex_store: resolve_vortex(opts, union)?,
        committed: committed.map(|committed| crate::committed::resolve(committed, union)),
    })
}

/// ADR-0703's re-attach, the reload's degrade form: the same attach, but
/// a refusal returns the note the reload prints instead of the error the
/// open propagates — the open's fail-closed refusal was the opt-in
/// moment; continuity is the reload's own job, and the next reload
/// retries the attach.
pub(crate) fn reattach_resolved_store(graph: &Graph, on: bool) -> Option<String> {
    attach_resolved_store(graph, on).err().map(|error| {
        format!(
            "the experimental Vortex property store could not re-attach \
                 after a reload ({error}); queries continue on the compact records"
        )
    })
}

/// ADR-0703's resolved opt-in attaches the experimental store to a
/// freshly loaded graph — the open's own and every follower reload — so
/// the generic reload never spells the feature. The feature fork lives
/// here alone; the preflight's fail-closed refusal means a non-feature
/// build never reaches a call with the opt-in on. The two callers hold
/// the one stated policy for a refusal: the open propagates it (the
/// opt-in moment fails closed), the follower's reload prints
/// [`reattach_resolved_store`]'s note and continues.
pub(crate) fn attach_resolved_store(graph: &Graph, on: bool) -> Result<()> {
    #[cfg(feature = "vortex-store")]
    if on {
        relate_executor::attach_vortex_store(graph)?;
    }
    #[cfg(not(feature = "vortex-store"))]
    {
        // The loud refusal is `resolve_vortex_store`'s (the preflight);
        // this arm is unreachable with the opt-in on — stated, not
        // assumed, so the pair can never disagree silently.
        debug_assert!(!on);
        let _ = (graph, on);
    }
    Ok(())
}

/// The preflight-resolved open knobs, in one named carrier: the validated
/// LOAD CSV policy, the memory limit, the traversal-depth admission limit
/// (LABS-610), the commit durability policy (ADR-0470), the store's
/// resolved preview set (ADR-0371), the diagnostic pattern-engine switch
/// (ADR-0519), the requested snapshot codec, the
/// markdown vault's body-property configuration (ADR-0460), the
/// checkpoint interval, the bulk-batch limits, the token limits and the
/// per-record WAL payload cap (ADR-0650), and the load thread count
/// (ADR-0664).
/// [`Database::open_preflight`] resolves every knob before a store
/// directory is leased, so every environment-driven failure precedes the
/// store load. [`Database::open_store`] installs the rest; the snapshot
/// codec and the body properties are spent earlier, when `open_with` /
/// `open_vfs` build the `StoreTarget`.
struct OpenKnobs {
    csv_policy: CsvPolicy,
    logical_graph_size_limit: u64,
    max_traversal_depth: u32,

    expression_memory_limit: Option<u64>,
    /// Whole MiB (ADR-0657).
    expression_memo_budget: u64,
    durability_mode: DurabilityMode,
    preview: PreflightPreview,
    pattern_engine: PatternEngine,
    keep_readonly_reverse_maps: bool,
    snapshot_codec: Option<SnapshotCodecKind>,
    /// The resolved codec-specific open-time configuration (ADR-0460) —
    /// the spent form; the option→config conversion happens once, in the
    /// preflight below.
    codec_config: Option<CodecOpenConfig>,
    checkpoint_interval: std::time::Duration,
    /// `(threshold, budget)` of the bulk-batch commit path.
    bulk_batch_limits: (u64, u64),
    wal_payload_limit: u64,
    token_limits: token_budget::TokenLimits,
    load_threads: LoadThreads,
}

impl OpenKnobs {
    /// Select the folder codec the store names; a requested snapshot
    /// codec must be the one it opens as.
    fn name_store_codec(
        &mut self,
        opts: &OpenOptions,
        declared: &relate_storage::StoreConfig,
        recorded: impl FnOnce() -> Result<Option<String>>,
    ) -> Result<()> {
        match crate::folder_codec::resolve_store_codec(
            opts.folder_codec.as_ref(),
            self.snapshot_codec,
            declared.codec(),
            recorded,
        )? {
            StoreCodec::Unnamed => {}
            StoreCodec::Builtin(kind) => self.snapshot_codec = Some(kind),
            StoreCodec::Resolved(codec) => {
                if let Some(config) = &self.codec_config {
                    return Err(config.mismatch_error(SnapshotCodecKind::Folder));
                }
                self.snapshot_codec = Some(SnapshotCodecKind::Folder);
                self.codec_config = Some(CodecOpenConfig::Folder(relate_storage::FolderOpen::new(
                    codec,
                )));
            }
        }
        Ok(())
    }
}

impl Database {
    /// Open `:memory:`, a filesystem path, or `file://…`.
    /// Paths ending in `.rl` — or the legacy v0.16 `.cl` — are a single-file
    /// bundle (ADR-0074, ADR-0517 §5); other paths are a Native directory.
    /// Always loads the snapshot then replays the WAL (`MemoryVfs` for
    /// `:memory:`).
    pub fn open(uri: &str) -> Result<Self> {
        Self::open_with(uri, OpenOptions::default())
    }

    /// Load an existing store once and refuse writes and checkpoints (ADR-0136).
    /// A missing store is not created.
    pub fn open_read_only(uri: &str) -> Result<Self> {
        Self::open_with(uri, OpenOptions::with_mode(OpenMode::ReadOnly))
    }

    /// Load an existing store once **into memory** and release the source
    /// (LABS-903): the snapshot is loaded and the WAL replayed as a
    /// read-only open does, then the `.rl` host file or store directory is
    /// closed and unlocked — the running store is `:memory:`-shaped, and
    /// the source can be deleted or opened writable by someone else
    /// immediately. Writes and checkpoints are refused (there is nothing to
    /// write back to). A missing store is not created.
    pub fn open_ephemeral(uri: &str) -> Result<Self> {
        Self::open_with(uri, OpenOptions::with_mode(OpenMode::Ephemeral))
    }

    /// The peak transient memory, in bytes, of the load that built this
    /// handle's graph: the most the snapshot decode and the adjacency
    /// rebuild held at once beyond the graph they produced. `0` for an
    /// empty `:memory:` store, which loads nothing. A `Follow` handle
    /// replaces it with the peak of each gap reload.
    ///
    /// ```
    /// use relate::Database;
    ///
    /// let db = Database::open(":memory:")?;
    /// assert_eq!(db.open_peak_transient_bytes(), 0);
    /// # Ok::<(), relate::Error>(())
    /// ```
    pub fn open_peak_transient_bytes(&self) -> u64 {
        self.inner.open_peak_transient_bytes.load(Ordering::Relaxed)
    }

    /// Test hook: the shared engine state, for `commit.rs` group-commit tests
    /// that build a `flush_group` batch by hand. Not part of the public API.
    #[cfg(test)]
    pub(crate) fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.inner)
    }

    /// `wal_dir` overrides the local WAL path for filesystem URIs (default
    /// `<dir>/wal`). Ignored for `:memory:`. `s3://` is rejected (ADR-0044).
    pub fn open_with_wal_dir(uri: &str, wal_dir: Option<PathBuf>) -> Result<Self> {
        Self::open_with(
            uri,
            OpenOptions {
                wal_dir,
                ..Default::default()
            },
        )
    }

    /// Open with WAL directory, checkpoint-timer, and memory-limit overrides
    /// (ADR-0041, ADR-0042), and the create-mode choice of ADR-0890 on
    /// [`OpenOptions::create`].
    pub fn open_with(uri: &str, opts: OpenOptions) -> Result<Self> {
        // Reject an invalid LOAD CSV policy, memory limit, non-UTF-8
        // RELATE_PREVIEW, and markdown body-property spec before
        // parse_uri_opening leases a directory. A failed open must not
        // leave that directory behind.
        let mut knobs = Self::open_preflight(&opts)?;
        // The create mode resolves to the storage construction here,
        // ahead of the parse: the read-only-plus-must-not-exist
        // contradiction refuses before anything is leased (ADR-0890
        // decision 2). `:memory:` is never preexisting, for every
        // mode: the embedder contract is decided here, once — the
        // storage construction's own `OpenExisting` refusal is that
        // public API's contract for its direct callers, not a second
        // copy of this one (the read-only shapes collapse to the plain
        // read-only construction, which would otherwise mint a fresh
        // memory store).
        let storage = opts.resolve_storage_mode()?;
        if opts.create == CreateMode::MustExist && relate_storage::is_memory_uri(uri) {
            return Err(Error::StoreNotFound { detail: None });
        }
        let declared = relate_storage::peek_directory_config(uri)?;
        install_vortex_codec_if_requested(&opts, &knobs.preview, &declared)?;
        knobs.name_store_codec(&opts, &declared, || {
            relate_storage::peek_directory_codec_name(uri)
        })?;
        // The codec-specific configuration rides the parse: the storage
        // layer installs — or refuses — it before the native lease, so
        // a failed open on a fresh path leaves nothing behind.
        let store = parse_uri_opening_mode(
            uri,
            opts.wal_dir.clone(),
            knobs.snapshot_codec,
            storage,
            knobs.codec_config.clone(),
        )?;
        Self::open_store(store, opts, knobs)
    }

    /// Open on a caller-supplied [`Vfs`] (ADR-0145).
    ///
    /// Snapshot and WAL share `vfs` (prefix `wal`). `opts.wal_dir` is ignored.
    /// Follow is rejected because the store has no native directory.
    /// `snapshot_codec: None` uses [`SnapshotCodecKind::default`].
    ///
    /// ADR-0623 runs mode-aware in the construction
    /// ([`StoreTarget::from_vfs_with_codec_opening`]): a writable open
    /// adopts a legacy `.cypherlite/` engine directory on the VFS
    /// through one [`Vfs::rename`](relate_storage::Vfs::rename) before
    /// the store is built; a read-only open never adopts — it refuses a
    /// legacy markdown sidecar closed, naming the one writable pass that
    /// adopts it, and a legacy `.cypherlite/` without the manifest (a
    /// classic store's schema mirror alone) is inert, opened unchanged.
    pub fn open_vfs(vfs: Arc<dyn Vfs>, opts: OpenOptions) -> Result<Self> {
        let (mut knobs, declared) = Self::preflight_and_install_codec(&opts, &*vfs)?;
        knobs.name_store_codec(&opts, &declared, || {
            relate_storage::recorded_codec_name(&*vfs)
        })?;
        // No lease to protect here (the VFS is caller-supplied): the
        // construction itself gates the codec configuration before its
        // pre-read step, so a config-refused open never reaches the
        // writable leg's adoption rename — the native leg's
        // fail-before-mutation order, shared by both legs.
        // The open's (mode, create) pair resolves once into the storage
        // construction: every read-only shape — frozen, follow,
        // ephemeral — is a read-only construction; follow itself is
        // refused below for a store with no native directory. The
        // create mode resolves the same way (ADR-0890): a pool holds
        // no path to refuse, so `MustNotExist` is the empty-pool
        // contract and `MustExist` a pool holding at least one entry.
        let mode = opts.resolve_storage_mode()?;
        let codec = knobs.snapshot_codec.unwrap_or_default();
        let store =
            StoreTarget::from_vfs_with_codec_opening(vfs, codec, mode, knobs.codec_config.clone())?;
        Self::open_store(store, opts, knobs)
    }

    /// Open the store a `.rl` bundle's bytes carry, as an ephemeral
    /// read-only view (ADR-0835): `bytes` are the exact contents of a
    /// `.rl` single-file bundle — a downloaded file, an attachment, an
    /// in-process buffer — parsed in memory with no host file, no lock,
    /// and no filesystem touch. The snapshot loads and any in-bundle WAL
    /// past the checkpoint replays exactly as a `.rl` path open does, and
    /// writes and checkpoints are refused exactly like
    /// [`OpenMode::ReadOnly`]: the open is read-only by construction —
    /// `opts.mode` is not consulted (the mode is ephemeral), and a
    /// durable copy is [`Database::clone_from_bytes`]. Every other
    /// [`OpenOptions`] knob applies, and `opts.wal_dir` is refused like a
    /// `.rl` path's (a bundle embeds its WAL). The bytes are released
    /// once the load completes: the handle holds nothing open, and the
    /// buffer it read is free.
    ///
    /// ```
    /// let dir = tempfile::tempdir().unwrap();
    /// let path = dir.path().join("backup.rl");
    /// let writer = relate::Database::open(path.to_str().unwrap()).unwrap();
    /// writer.connect().unwrap().query("CREATE (:Tracked)").unwrap();
    /// drop(writer);
    /// let bytes = std::fs::read(&path).unwrap();
    /// let db = relate::Database::open_bundle_bytes(&bytes, relate::OpenOptions::default()).unwrap();
    /// assert!(db.is_read_only());
    /// let mut conn = db.connect().unwrap();
    /// let rows = conn.query("MATCH (n:Tracked) RETURN count(n) AS n").unwrap();
    /// assert_eq!(rows.rows[0][0].as_int(), Some(1));
    /// assert!(conn.query("CREATE (:Nope)").is_err());
    /// # Ok::<(), relate::Error>(())
    /// ```
    pub fn open_bundle_bytes(bytes: &[u8], opts: OpenOptions) -> Result<Self> {
        Self::open_bundle_bytes_inner(
            bytes,
            OpenOptions {
                mode: OpenMode::Ephemeral,
                ..opts
            },
        )
    }

    /// The one bytes-open construction: [`Database::open_bundle_bytes`]'s
    /// ephemeral form and [`Database::clone_from_bytes`]'s frozen source
    /// over one path, the mode read from `opts` exactly as `open_with`
    /// reads it. Both grammars are read-only shapes, so the store is
    /// read-only by construction whatever mode chose it — the mode only
    /// decides whether the loaded source is released afterwards.
    pub(crate) fn open_bundle_bytes_inner(bytes: &[u8], opts: OpenOptions) -> Result<Self> {
        // The bytes grammars are read-only shapes, so the create mode
        // validates but never constructs (ADR-0890): `IfMissing` and
        // `MustExist` behave alike — the bundle the bytes carry is the
        // store — and `MustNotExist` is the same contradiction the
        // read-only open refuses, never silently ignored.
        opts.validate_create_mode()?;
        let vfs = relate_storage::bundle_bytes_vfs(bytes, opts.wal_dir.clone())?;
        let (knobs, _) = Self::preflight_and_install_codec(&opts, &*vfs)?;
        // The path open's install-before-resolve order, over the bytes
        // container: the target half's codec resolution consults the shard
        // registry the preamble may just have installed — a vortex bundle
        // on a feature build would otherwise be refused where the path
        // open succeeds.
        let store = relate_storage::parse_bundle_bytes_with_vfs(
            vfs,
            knobs.snapshot_codec,
            knobs.codec_config.clone(),
        )?;
        Self::open_store(store, opts, knobs)
    }

    /// The vfs-backed open preamble `open_vfs` and the bytes arm share:
    /// the fail-before-lease preflight, the store-committed config peeked
    /// through the VFS, and the Vortex shard-codec install the peek's
    /// declaration may require (ADR-0703) — the two arms differ only in
    /// how the store is built. The peeked config comes back for the
    /// folder codec it may name.
    fn preflight_and_install_codec(
        opts: &OpenOptions,
        vfs: &dyn Vfs,
    ) -> Result<(OpenKnobs, relate_storage::StoreConfig)> {
        let knobs = Self::open_preflight(opts)?;
        let declared = relate_storage::peek_vfs_config(vfs)?;
        install_vortex_codec_if_requested(opts, &knobs.preview, &declared)?;
        Ok((knobs, declared))
    }

    /// LOAD CSV root and byte limit from `opts` — the root with
    /// `RELATE_LOAD_CSV_DIR` as its fallback, the cap through
    /// [`resolve_load_csv_max_bytes`] (the typed option, then
    /// `RELATE_LOAD_CSV_MAX_BYTES`; a bad value fails the open naming its
    /// source) — plus the host's remote fetcher when `opts` carries one
    /// (no environment fallback: remote sources are an explicit host act,
    /// ADR-0723). Resolved before any filesystem open so a bad policy does
    /// not create the database directory — the fail-before-lease contract
    /// the preflight below upholds.
    fn load_csv_policy(opts: &OpenOptions) -> Result<CsvPolicy> {
        let root = resolve_load_csv_dir(opts);
        let policy = CsvPolicy::new(root, resolve_load_csv_max_bytes(opts)?)?;
        Ok(match &opts.load_csv_remote {
            Some(remote) => policy.with_remote(Arc::clone(remote)),
            None => policy,
        })
    }

    /// The one fail-before-lease preflight both public entry points run:
    /// the caller-resolved knobs whose invalid values must reject the open
    /// before a store directory is leased or written (the failed-open
    /// invariant the CSV and memory-limit knobs established).
    fn open_preflight(opts: &OpenOptions) -> Result<OpenKnobs> {
        // The product-rename guard (ADR-0517): a still-set CYPHERLITE_* name
        // fails closed before any knob resolves it as unset.
        reject_cypherlite_env()?;
        let preview = resolve_preflight_preview(opts)?;
        let (snapshot_codec, codec_config) = resolve_codec_and_config(opts)?;
        Ok(OpenKnobs {
            csv_policy: Self::load_csv_policy(opts)?,
            logical_graph_size_limit: resolve_memory_limit(opts)?,
            max_traversal_depth: resolve_max_traversal_depth(opts)?,

            expression_memory_limit: resolve_expression_memory_limit(opts)?,
            expression_memo_budget: resolve_expression_memo_budget(opts)?,
            durability_mode: resolve_durability_mode(opts)?,
            preview,
            pattern_engine: resolve_pattern_engine()?,
            keep_readonly_reverse_maps: crate::open_config::resolve_keep_readonly_reverse_maps()?,
            snapshot_codec,
            codec_config,
            checkpoint_interval: resolve_checkpoint_interval(opts)?,
            bulk_batch_limits: resolve_bulk_batch_limits()?,
            wal_payload_limit: resolve_wal_payload_limit(opts)?,
            token_limits: resolve_token_limits(opts)?,
            load_threads: resolve_load_threads(opts)?,
        })
    }

    fn open_store(store: StoreTarget, opts: OpenOptions, knobs: OpenKnobs) -> Result<Self> {
        let follow = opts.mode.follows();
        // ADR-0804: this open is fresh — the load resolves the
        // effective exclusion set from its own one config read (the
        // only read that can be the one read: a `.rl` bundle's
        // in-band config exists only after the open imports it), and
        // the dirty-WAL guard reads the same value the walk admitted.
        let admission = &relate_storage::OpenAdmission::Fresh;
        // LABS-903: an ephemeral open is `OpenMode::Ephemeral` — read-only
        // by construction and never a follower, so the illegal combinations
        // (a writable or following turn-into) are unrepresentable rather
        // than validated here.
        // One writer lease (ADR-0136 / ADR-0440). A writable native open
        // moves it from the VFS onto `Shared` before loading, so `demote`
        // can drop it later. A follow or read-only open has none yet.
        #[cfg(not(target_arch = "wasm32"))]
        let writer_lease = if opts.mode.is_read_only() {
            None
        } else {
            store.vfs().take_writer_lease()
        };
        if let Some(reason) = follow.then(|| follow_refusal(&store)).flatten() {
            return Err(Error::semantic(reason));
        }
        // Every field is named: a new `OpenKnobs` field must be handled here
        // (or explicitly discarded) instead of riding an unnoticed `..`.
        // `snapshot_codec` and `codec_config` were spent before the store
        // existed — they selected the store's codec and installed its
        // open-time configuration in `open_with`/`open_vfs`.
        let OpenKnobs {
            csv_policy,
            logical_graph_size_limit,
            max_traversal_depth,

            expression_memory_limit,
            expression_memo_budget,
            durability_mode,
            preview,
            pattern_engine,
            keep_readonly_reverse_maps,
            snapshot_codec: _,
            codec_config: _,
            checkpoint_interval,
            bulk_batch_limits: (bulk_batch_threshold, bulk_batch_budget),
            wal_payload_limit,
            token_limits,
            load_threads,
        } = knobs;
        let (
            ScreenedOpen {
                mut graph,
                mut wal,
                ontology,
                committed,
                config,
                folder_keys,
            },
            open_peak_transient_bytes,
        ) = open_store_scoped(
            &store,
            opts.mode,
            wal_payload_limit,
            load_threads,
            admission,
            opts.mode.is_fixed_read_only() && !keep_readonly_reverse_maps,
        )?;
        check_loaded_graph(&graph)?;
        graph.configure_load_csv(csv_policy);
        // ADR-0463: the per-allocation expression cap rides the same
        // pre-share store-level bundle as the CSV policy and preview set.
        graph.configure_expression_memory_limit(expression_memory_limit);
        // ADR-0657: the shared memo budget rides the same bundle.
        graph.configure_expression_memo_budget(expression_memo_budget);
        let LoadedPreview {
            resolved: resolved_preview,
            vortex_store,
            committed: resolved_committed,
        } = resolve_loaded_preview(preview, &config, &opts, committed)?;
        graph.configure_preview(resolved_preview.sources());
        // ADR-0804: the markdown vault's resolved exclusion list rides
        // the same pre-share bundle, so every namespace's `SHOW
        // SETTINGS` reports it — the one codec gate
        // ([`StoreConfig::exclude_for`]) applied here, at its
        // one facade site: the install that feeds the setting row.
        graph.configure_markdown_exclude(config.exclude_for(store.snapshot_codec()));
        // ADR-0729: the serving surface's bound address rides the same
        // pre-share bundle, so every namespace's `SHOW DATABASES` reports it.
        graph.configure_advertised_address(opts.advertised_address.clone());
        // ADR-0519: the diagnostic pattern-engine switch rides the same
        // pre-share store-level bundle, so every namespace and session of
        // the store routes alike and a follower keeps it across a reload.
        graph.configure_pattern_engine(pattern_engine);
        // ADR-0703: the resolved opt-in attaches the store on the
        // quiescent, freshly loaded graph (the store's snapshot
        // semantics); the knob reaches a follower's reload the same way
        // (a reload builds a fresh graph and re-attaches there).
        attach_resolved_store(&graph, vortex_store)?;
        // ADR-0120 §2/§4, narrowed by ADR-0719's re-cut: the magic tracks
        // installed document state, not the file's presence. With a
        // committed schema the file is the document's one source, so the
        // re-cut's decided document — never a copy an earlier opted-in
        // open checkpointed — is that state; without one, the loaded
        // document is. It drives the WAL segment magic explicitly (over
        // the scanned active segment's default); no document keeps
        // today's behavior exactly: MDBWAL03. The document stays the
        // sole stored source of truth — no `system_ontologies` graph is
        // derived from it (ADR-0229 §3) — but it still must parse: open
        // surfaces a corrupt or hand-crafted record here instead of
        // deferring the failure to the first procedure that touches it.
        let ontology = crate::committed::installed_document(resolved_committed.as_ref(), ontology);
        wal.set_ontology_held(ontology.is_some());
        let budget = token_budget::TokenBudget::new(token_limits);
        // The knob cluster, stated once: the open path resolves every knob
        // and hands `Shared::new` the whole `OpenResolved` value.
        let resolved = OpenResolved {
            mode: opts.mode,
            durability_mode,
            logical_graph_size_limit,
            max_traversal_depth,
            safe_mode: opts.safe_mode,
            vortex_store,
            preview: resolved_preview,
            budget,
            bulk_batch_threshold,
            bulk_batch_budget,
            wal_payload_limit,
            checkpoint_interval,
            follow_gap: opts.follow_gap,
            load_threads,
            mcp_store_info: config.mcp_store_info(),
        };
        // LABS-903's turn-into, at the seam the memory-first load created:
        // everything above materialized the graph and the replayed WAL into
        // memory from `store` — so an ephemeral open has nothing left to
        // read from it. One named operation releases the source; a
        // `:memory:` open is its own stand-in already (the release is the
        // no-op it never takes). The store's commit gate (ADR-0837) is
        // built over the store the open loaded, before the release.
        let commit_gate = crate::commit::CommitGate::of(&store);
        let (store, wal) = if opts.mode == OpenMode::Ephemeral && store.vfs().durable() {
            release_durable_source(store, wal)?
        } else {
            (store, wal)
        };
        let commit_timing = commit_timing_env();
        let shared = Arc::new(Shared::new(
            graph,
            store,
            wal,
            SharedOpenState {
                resolved,
                ontology,
                commit_timing,
                open_peak_transient_bytes,
                commit_gate,
            },
        )?);
        #[cfg(not(target_arch = "wasm32"))]
        let lease: InstalledLease = writer_lease;
        #[cfg(target_arch = "wasm32")]
        let lease: InstalledLease = ();
        finish_open(&shared, resolved_committed, folder_keys.as_ref(), lease)?;
        Ok(Self { inner: shared })
    }
}

/// Why `store` cannot be opened as a WAL follower, if it cannot — the one
/// refusal of the follow combination, in the order the open checks it: a
/// follower needs a native directory, then a bootstrapped store with a WAL.
fn follow_refusal(store: &StoreTarget) -> Option<&'static str> {
    if store.filesystem_dir().is_none() {
        Some("live freshness (WAL follow) is only supported for native directory databases")
    } else if store.wal_is_memory() {
        Some("live freshness (WAL follow) requires a bootstrapped store with a WAL")
    } else {
        None
    }
}

/// The writer lease a writable open installs on `Shared`: the platform's
/// lease where the filesystem layer keeps one, the unit carrier where it has
/// none (wasm). Kept a named type so [`finish_open`] has one signature on
/// both targets.
#[cfg(not(target_arch = "wasm32"))]
type InstalledLease = Option<relate_storage::WriterLease>;
#[cfg(target_arch = "wasm32")]
type InstalledLease = ();

/// The open tail, everything after [`Shared::new`]: the committed schema's
/// apply, the folder store's load check over the keys its load returned,
/// the token table's baseline drain, the writer-lease install and the
/// three background-thread starts. One
/// named step, so `open_store` reads resolve → open → build → finish and
/// the constructor stops growing per feature. The lease carrier is
/// [`InstalledLease`] — empty on wasm, where there is no filesystem lease to
/// install. Its last step arms a writable handle's persist-on-drop: a
/// refused tail leaves the store as it found it, the handle's drop taking
/// no checkpoint of a state the open never finished.
fn finish_open(
    shared: &Arc<Shared>,
    committed: Option<crate::committed::ResolvedCommitted>,
    folder_keys: Option<&relate_storage::FolderKeys>,
    _writer_lease: InstalledLease,
) -> Result<()> {
    // The store-schema install (ADR-0649, ADR-0406 §2, ADR-0837): applied
    // after the schema mirror verification (inside the load above) and
    // after the WAL replay, through the replay path's own redo machinery —
    // never inside the load, where the mirror's checkpointed-state
    // comparison would read a file edit as drift. The document half
    // arrives already decided; the committed-source flag mirrors the store's
    // schema once it applied (the reload's own call, same shape).
    // No other thread reaches the store before this open returns (the
    // follow thread and timers start below); the read guard is the cell's
    // witness all the same, so the cell has one access rule.
    let read = shared.lock_read()?;
    crate::committed::apply_store_schema(
        shared.graph.get(&read),
        &shared.store,
        committed.as_ref(),
        folder_keys,
    )?;
    crate::ontology::set_committed_source(shared, committed.is_some());
    // ADR-0687: the state this open installed — the WAL replay and the
    // committed schema above — is the token table's baseline, not a change:
    // no plan can predate the open, so the mutation sites' reports are
    // drained and discarded rather than read as fresh DDL by the first
    // commit's publish.
    drop(shared.graph.get(&read).take_applied_token_changes());
    drop(read);
    // Each start_* helper is the same gate `Database::promote` / `demote`
    // later reuse (ADR-0440): a writable open starts the timers, a follow
    // open starts the follow thread, and a `ReadOnly` open — writable nor
    // following — starts nothing.
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(lease) = _writer_lease {
        *shared.writer_lease.lock()? = Some(lease);
    }
    crate::shared::start_writer_timers(shared)?;
    crate::shared::start_follow_thread(shared)?;
    shared.persist_on_drop.store(
        !shared.resolved.mode.is_read_only(),
        std::sync::atomic::Ordering::Release,
    );
    Ok(())
}

/// LABS-903's turn-into, one named operation: release a loaded durable
/// source and hand the store and WAL a single shared `:memory:`-shaped
/// stand-in — the same one-VFS shape `:memory:` opens with, so every
/// holder reads the same in-process store afterwards. The source (the
/// `.rl` host file or the store directory) is closed and unlocked the
/// moment it drops: nothing holds it open, and another process can open
/// it writable immediately.
fn release_durable_source(store: StoreTarget, mut wal: Wal) -> Result<(StoreTarget, Wal)> {
    let released = relate_storage::memory_store_with_codec(store.snapshot_codec())?;
    wal.release_source()?;
    Ok((released, wal))
}
