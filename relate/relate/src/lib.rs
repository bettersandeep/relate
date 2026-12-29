//! Embedded Relate: OpenCypher on an in-memory property graph.

mod binding;
mod checkpoint;
mod clone;
mod commit;
mod commit_timing;
mod committed;
mod connection;
mod engines;
mod execute_options;
mod explain;
mod export;
mod follow;
#[cfg(test)]
mod fsm_model_tests;
mod gate;
#[cfg(not(target_arch = "wasm32"))]
mod info;
mod notifications;
mod ontology;
mod open;
mod open_config;
mod open_mode;
mod phase_timing;
mod plan_bytes;
mod plan_cache;
mod plan_coherence;
mod plan_footprint;
mod plan_grade;
mod plan_node;
mod procedures;
mod profile;
mod publish;
mod query_worker;
mod resize;
mod result;
mod shared;
mod statement_notifications;
mod stats;
#[doc(hidden)]
pub mod test_opts;
#[cfg(test)]
mod tests;
mod token_budget;
mod token_changes;
pub(crate) mod tx_registry;
mod typed_value;

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

pub use plan_node::{
    ChildRole, ClauseMetrics, FusedChild, FusedChildMetrics, PlanArtifacts, PlanEstimate, PlanNode,
    PlanWarning,
};
pub use relate_core::{
    node_element_id, parse_node_element_id, parse_rel_element_id, rel_element_id,
};
pub use relate_storage::{
    cypher_to_value, plan_value_to_cypher, value_to_cypher, MarkdownBodyProperties,
    SnapshotCodecKind, WalRecord, MAX_PLAN_WIRE_DEPTH,
};

/// The folder codec seam (ADR-0834): the
/// [`FolderCodec`](folder_codec::FolderCodec) trait an open's
/// [`OpenOptions::folder_codec`] carries and the
/// [`CodecInfo`](folder_codec::CodecInfo) it declares, the
/// [`FolderCodecError`](folder_codec::FolderCodecError) its calls fail
/// with, the exchange types a codec reads and answers with (its inputs,
/// answers and recorded state among them, ADR-0877), the
/// [`CodecProvider`](folder_codec::CodecProvider) a host resolves a
/// store's named codec through and the process-wide
/// [`set_codec_provider`](folder_codec::set_codec_provider) that installs
/// it, and the value vocabulary their property maps are spelled in — so a
/// codec is written against `relate` alone.
pub mod folder_codec;

pub use binding::{
    binding_error_metadata, classify_wire, execute_wire, execute_wire_text, params_from_json,
    params_from_map, params_from_map_with, params_from_value, plain_param_value, plan_wire_json,
    query_result_row_to_cypher, query_result_to_cypher_rows, query_result_to_wire,
    query_result_to_wire_text, query_result_wire_rows, query_stats_to_wire, run_script_wire,
    run_script_wire_text, timing_stamp_ms, INTERNAL_ERROR_KIND,
};
pub use clone::CloneOptions;
pub use connection::{
    AccessMode, CancelHandle, Connection, Executed, ExecutionFailure, StreamEvent,
};
pub use execute_options::{execute_wire_with_options, execute_wire_with_options_text};
pub use open_mode::{CreateMode, FollowGapPolicy, OpenMode};
pub use relate_core::deadline::{
    Limit as StatementLimit, TimeoutPolicy, DEFAULT_STATEMENT_TIMEOUT_SECS,
};
/// The host's cancel flag for a running statement on the wasm32 build
/// (ADR-0870); see [`Connection::set_cancel_signal`].
#[cfg(target_arch = "wasm32")]
pub use relate_core::CancelSignal;
/// A cooperative cancellation flag for a running query (ADR-0111).
///
/// A transport (or any caller) holds a handle and calls [`CancelToken::cancel`]
/// while the query runs on another thread; the executor checks it at
/// row-production points and in long loops. A cancelled query returns
/// `Error::Cancelled`, whose message is `"query cancelled"`, and the
/// connection it ran on remains usable. Cloning shares the same flag.
///
/// ```
/// use relate::CancelToken;
///
/// let token = CancelToken::new();
/// assert!(!token.is_cancelled());
/// let transport = token.clone();
/// transport.cancel();
/// assert!(token.is_cancelled());
/// ```
pub use relate_core::CancelToken;
pub use relate_core::Namespace;
pub use relate_core::{
    next_depth, parse_expression_memory_limit, parse_memory_limit, parse_positive_memory_limit,
    require_positive_memory_limit, uuid_hyphenated, uuid_parse, value_depth_exceeded,
    ArgumentFault, ArithmeticFailure, CapacityKind, Error, Node, Path, PropertyMap, Relationship,
    Result, Temporal, TruncationCondition, Value, ValueMap, MAX_VALUE_DEPTH,
};
pub use relate_core::{
    require_traversal_depth, traversal_depth_exceeded_message, MAX_TRAVERSAL_DEPTH,
    MAX_TRAVERSAL_DEPTH_CEILING,
};
pub use relate_core::{ExecutionReceipt, TokenEstimate, TokenOutcome};
pub use relate_core::{
    ParsedPreview, PreviewFeature, PreviewFeatures, PreviewSource, PreviewWarning,
};
pub use relate_core::{Position, Span};
/// The engine's one error classification (ADR-0502 §2): the Neo4j status
/// code, the GQLSTATUS, the compile/runtime/internal stage (ADR-0319) and
/// the drivers' transient test for a query-engine [`Error`] — the single
/// source Bolt's FAILURE rendering, HTTP's error envelope, the CLI's
/// exit-code classifier, Python and the C ABI derive from, never a second
/// table.
pub use relate_error::{
    client_message, embedded_message, error_info, log_internal_original, position_echo,
    position_suffix, sanitize_with_column, ErrorInfo, ErrorStage, PositionEcho,
    INTERNAL_ERROR_INFO, INTERNAL_MESSAGE,
};
pub use relate_executor::{
    parse_load_csv_max_bytes, require_load_csv_max_bytes, BatchFlow, CombineProfile,
    CombineSourceRecord, CombineSourceScan, CsvRemote, ExpandIntoCounters, FrontierCounters,
    FrontierDecline, FrontierDeclineReason, FrontierRunDecline, FulltextScanCounters, InTxBatches,
    KernelRung, MemoCounters, PatternEngine, PhaseTimes, Procedure, PullKind, QueryStats,
    RemoteFailure, StartReason, StatementEffect, StoreReads, VectorScanCounters, WalkStart,
    DEFAULT_LOAD_CSV_MAX_BYTES, LOAD_CSV_MAX_BYTES_CEILING,
};
/// The splitter [`run_script_wire`] runs a script through, so an embedder
/// that wants to know which statement failed can split the script the same
/// way and run the statements itself. Comment-only pieces are skipped.
///
/// ```
/// use relate::{execute_wire, split_executable_statements, Database};
///
/// let db = Database::open(":memory:")?;
/// let mut conn = db.connect()?;
/// let script = "CREATE (:A);\nMATCH (x) RETURN y;\nCREATE (:C)";
/// let mut failed = None;
/// for (number, statement) in split_executable_statements(script).iter().enumerate() {
///     if !execute_wire(&mut conn, statement, None)["error"].is_null() {
///         failed = Some((number + 1, statement.clone()));
///         break;
///     }
/// }
/// assert_eq!(failed, Some((2, "MATCH (x) RETURN y".to_string())));
/// # Ok::<(), relate::Error>(())
/// ```
pub use relate_splitter::split_executable_statements;
/// The cold metadata read behind `relate info` (ADR-0165): what a store
/// holds — its layout, snapshot metadata, size and WAL segment count —
/// answered without opening it, so no WAL replay, no shard load and no
/// lock, and a fleet view can list stores beside their writers.
/// [`store_info_uri`] takes a store URI (a `file://` prefix is stripped;
/// `:memory:` and remote schemes are `Error::Storage`), [`store_info`] a
/// path; both return a [`StoreInfo`] whose [`StoreSnapshot`] is the
/// snapshot's [`Manifest`], the codec envelope, or none for a store that
/// has not checkpointed yet. Not available on wasm32 (no filesystem).
///
/// ```
/// use relate::{store_info_uri, Database, StoreLayout, StoreSnapshot};
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("demo");
/// let uri = path.to_str().unwrap();
/// {
///     let db = Database::open(uri)?;
///     db.connect()?.execute("CREATE (:Person {name: 'Ada'})")?;
///     db.checkpoint()?;
/// }
/// // The cold read: the store is not open.
/// let info = store_info_uri(uri)?;
/// assert_eq!(info.layout, StoreLayout::NativeDir);
/// assert!(!matches!(info.snapshot, StoreSnapshot::None));
/// assert!(store_info_uri(":memory:").is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub use relate_storage::{
    store_info, store_info_uri, Manifest, StoreConstraintInfo, StoreIndexInfo, StoreInfo,
    StoreInfoReport, StoreLayout, StoreSnapshot,
};
pub use typed_value::{typed_param_value, typed_response_value, TypedValueError};
// Research-only (speed-of-light kernels), quarantined behind the
// non-default `research` cargo feature (ADR-0476): this re-export and the
// `sol_graph` method on `Database` below compile only under it.
#[cfg(feature = "research")]
#[doc(hidden)]
pub use relate_executor::sol;
// The research-only heap-census harness's result type (same quarantine):
// named by the `heap_census` example through this crate.
#[cfg(feature = "research")]
#[doc(hidden)]
pub use relate_executor::HeapCensus;
// Pre-open preview resolution for CLI preflight gates (`serve --tools`).
#[doc(hidden)]
pub use open_config::preflight_preview_features;
// The ADR-0463 default per-allocation expression cap, for the surfaces that
// render or calibrate against it (`serve --help`, the budget fixtures).
pub use open_config::{
    durability_mode_from_setting, expression_limit_from_setting,
    logical_graph_size_limit_from_setting, max_traversal_depth_from_setting, reject_cypherlite_env,
    workspace_limit_from_setting,
};
/// The inline fast path's panic guard, visible to the crate's own
/// containment proof (`tests/stack.rs`) so the test drives the function
/// production drives (ADR-0504) — test-only, never part of the public
/// surface.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use query_worker::catch_inline_panic;
pub use query_worker::Heartbeat;
#[cfg(not(target_arch = "wasm32"))]
pub use query_worker::QUERY_WORKER_STACK_BYTES;
#[doc(hidden)]
pub use relate_executor::EXPRESSION_BUDGET_BYTES;
// The ADR-0395 re-arrival work budget constant, for the PROFILE fixtures
// that calibrate the frontier budget fraction against it (the fraction's
// single-sourced denominator, never re-spelled by a consumer).
#[doc(hidden)]
pub use relate_executor::REARRIVAL_WORK_BUDGET;
pub use relate_model::bytes_to_base64;
pub use relate_model::mcp_tools::{
    is_reserved_product_mcp_tool_name, RESERVED_PRODUCT_MCP_TOOL_NAMES,
};
/// The query-notification record and vocabulary (ADR-0363), with the three
/// wire serializers re-exported beside it so a consumer imports one crate:
/// [`notification_to_wire_json`], [`notifications_to_wire_json`] and
/// [`notification_to_neo4j_json`]. They remain defined in
/// `relate_model::wire`, the one wire-encoding module every surface
/// shares.
pub use relate_model::wire::{
    error_envelope, notification_to_neo4j_json, notification_to_wire_json,
    notifications_to_wire_json, EstimateProvenance, Notification, NotificationCategory,
    NotificationKind, NotificationSeverity,
};
pub use relate_ontology::{
    parse_tool_type, CatalogWarning, NameAdjustment, OntologyToolCatalog, ParseToolScopeError,
    ParseToolTypeError, ReservedNameCollision, ReservedToolNameError, ResolvedTool, ToolArgError,
    ToolParameter, ToolParameterType, ToolScope, ToolScopeKind, ToolSearchQuery, ToolType,
};
pub use relate_planner::QueryType;
// LABS-1120: the plan-cache outcome rides the result header — the one
// public path for the type (its home module is crate-private).
pub use plan_cache::PlanCacheOutcome;
pub use result::{QueryResult, ResultHeader};
#[cfg(test)]
pub(crate) use shared::ReadPause;
pub(crate) use shared::{
    check_loaded_folder, check_loaded_graph, ensure_writable, report_trimmed_tail, Shared,
};
pub use token_budget::TokenPoolSnapshot;

use checkpoint::Trigger;
use commit_timing::{format_commit_timing, CommitTimingBuf};
use relate_core::ListedNamespace;
/// The redo vocabulary a replicated record carries — the element type of
/// [`Database::apply_replicated`]'s argument, so it needs the public path a
/// public signature requires.
pub use relate_engine_api::RedoOp;
/// Open handle to a Relate database.
pub struct Database {
    inner: Arc<Shared>,
}

impl Drop for Database {
    fn drop(&mut self) {
        // Join before this `Arc` drops. A one-shot checkpoint keeps its own
        // `Arc` until it exits, and a timer that upgraded its `Weak` still
        // owns the store lock until then. Windows enforces that lock per
        // handle, so a reopen in this process has to wait here.
        self.inner.stop_background();
    }
}

/// Stop flag shared by the checkpoint, durability, and follow threads.
pub(crate) struct ThreadStop {
    pub(crate) stop: Mutex<bool>,
    pub(crate) cv: Condvar,
}

impl ThreadStop {
    /// Whether the worker has been told to stop; a poisoned flag counts as
    /// stopped, as the worker loop treats it.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.lock().map_or(true, |stopped| *stopped)
    }
}

/// Park until `interval` elapses or `ctl` is signaled, then run `tick`.
/// wasm has no background threads, so this returns `Ok(None)` there.
pub(crate) fn spawn_interval_worker(
    name: &'static str,
    weak: Weak<Shared>,
    ctl: Arc<ThreadStop>,
    interval: Duration,
    tick: impl Fn(&Shared) + Send + 'static,
) -> Result<Option<JoinHandle<()>>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (name, weak, ctl, interval, tick);
        Ok(None)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || loop {
                let Ok(stop) = ctl.stop.lock() else {
                    break;
                };
                if *stop {
                    break;
                }
                let (guard, _) = match ctl.cv.wait_timeout(stop, interval) {
                    Ok(waited) => waited,
                    Err(err) => err.into_inner(),
                };
                if *guard {
                    break;
                }
                drop(guard);
                let Some(shared) = weak.upgrade() else {
                    break;
                };
                tick(&shared);
            })
            .map(Some)
            .map_err(|err| Error::internal(format!("failed to spawn {name}: {err}")))
    }
}

impl ThreadStop {
    pub(crate) fn new() -> Self {
        Self {
            stop: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn signal(&self) {
        if let Ok(mut stop) = self.stop.lock() {
            *stop = true;
            self.cv.notify_all();
        }
    }
}

/// Seconds between timed checkpoints when the WAL has work (ADR-0041).
pub const DEFAULT_CHECKPOINT_INTERVAL_SECS: u64 = 300;

/// When an acknowledged write becomes durable on persistent storage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DurabilityMode {
    /// Barrier the WAL before acknowledging each group commit.
    #[default]
    Full,
    /// Acknowledge after apply and barrier dirty WAL data about once per second.
    EverySecond,
    /// Acknowledge after apply; only completed checkpoints are durable.
    Snapshot,
}

impl std::fmt::Display for DurabilityMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Full => "full",
            Self::EverySecond => "everysecond",
            Self::Snapshot => "snapshot",
        })
    }
}

impl FromStr for DurabilityMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "everysecond" => Ok(Self::EverySecond),
            "snapshot" => Ok(Self::Snapshot),
            other => Err(Error::semantic(format!(
                "invalid durability mode {other:?}; expected full, everysecond, or snapshot"
            ))),
        }
    }
}

/// Options for [`Database::open_with`].
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// Local WAL directory. Ignored for `:memory:`. Filesystem URIs default
    /// to `<dir>/wal`.
    pub wal_dir: Option<PathBuf>,
    /// Timer period. `None` uses `RELATE_CHECKPOINT_INTERVAL_SECS` (default
    /// 300 when unset or blank; a set value that is not a whole number of
    /// seconds fails the open naming the variable).
    /// `Some(Duration::ZERO)` disables the timer.
    pub checkpoint_interval: Option<Duration>,
    /// Commit durability policy (ADR-0077, ADR-0470). `Some(mode)` wins;
    /// `None` uses `RELATE_DURABILITY_MODE`
    /// (`full`/`everysecond`/`snapshot`), then [`DurabilityMode::default`]
    /// (`Full`). A set variable value that does not parse fails open with
    /// the same semantic error as a bad `--durability-mode` value.
    pub durability_mode: Option<DurabilityMode>,
    /// Live graph + index cap in bytes (ADR-0042). `Some(0)` is unlimited.
    /// `None` uses `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` (`SIZE`: bytes or `mb`/`mib`/`gb`/`gib`)
    /// or unlimited when that variable is unset. A set value that does not
    /// parse fails open with the same semantic error as a bad `--logical-graph-size-limit`.
    pub logical_graph_size_limit: Option<u64>,
    /// Concurrent logical-workspace pool in bytes (ADR-0452). A positive
    /// value turns admission on at that capacity and does not read the
    /// environment. `None` reads `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT`
    /// (`SIZE`: bytes or `mb`/`mib`/`gb`/`gib`); unset or blank leaves
    /// admission off. `Some(0)`, and a zero or unparseable environment
    /// value, fail open. A set `RELATE_TOKEN_ADMISSION` fails open:
    /// the limit is the switch.
    pub concurrent_logical_workspace_limit: Option<u64>,
    /// The per-commit WAL payload cap in bytes (ADR-0650): one commit
    /// record whose serialized form crosses it is refused before any frame
    /// is written, with the message that names the smaller-transaction
    /// forms. Unset keeps the 256 MiB default; the
    /// `RELATE_WAL_PAYLOAD_LIMIT` environment variable is the fallback
    /// when this is `None` (the same `SIZE` grammar as every memory knob).
    /// `Some(0)`, a zero or unparsable value, and a value above the WAL
    /// frame format's 32-bit record-length bound are `Error::Semantic`
    /// naming the source the value came from. Independent of
    /// [`OpenOptions::concurrent_logical_workspace_limit`], which bounds
    /// how many large commits may be in flight — this bounds how large
    /// each may be.
    pub wal_payload_limit: Option<u64>,
    /// The largest explicit traversal hop bound a general enumeration
    /// statement may ask for (ADR-0466, ADR-0843): `*1..N`, `*..N`, and a
    /// group quantifier `{1,N}` above this fail at admission with
    /// `TraversalDepthExceeded`. Trail-or-stricter shortest-path selectors
    /// and `shortestPath()` / `allShortestPaths()` expressions are exempt.
    /// Valid values are 1 through [`MAX_TRAVERSAL_DEPTH_CEILING`] (10000);
    /// 0 and larger values fail open. `None` uses
    /// `RELATE_MAX_TRAVERSAL_DEPTH` (default [`MAX_TRAVERSAL_DEPTH`], 500).
    pub max_traversal_depth: Option<u32>,

    /// Per-allocation expression cap in bytes (ADR-0463). One value an
    /// expression builds may not exceed it. `Some(0)` disables the cap
    /// (the explicit `none` opt-out for known bulk pipelines). `None` uses
    /// `RELATE_EXPRESSION_MEMORY_LIMIT` (`SIZE`: bytes or
    /// `mb`/`mib`/`gb`/`gib`, or `none`) and otherwise the engine default
    /// ([`relate_executor::EXPRESSION_BUDGET_BYTES`]). A set value that
    /// does not parse fails open with a semantic error, like the other
    /// memory-limit knobs.
    pub expression_memory_limit: Option<u64>,
    /// The shared live-bytes budget of the executor's memo tables, in whole
    /// MiB (ADR-0657). `Some(0)` disables the budgeted tables (no table is
    /// allocated and every pure check runs as without a memo); the compiled
    /// regex cache and the `IN`-list membership index stay on. The
    /// node-label memo is a budgeted table too, so it is off at zero. `None` uses `RELATE_EXPRESSION_MEMO_BUDGET`
    /// (a plain non-negative integer of MiB) and otherwise the default,
    /// 16. Each table's ceiling is half the budget. A value that does not
    /// parse, or is too large to express in bytes, fails open naming the
    /// setting, before the store lease. Speed and memory only: every
    /// budget returns the same rows.
    pub expression_memo_budget: Option<u64>,
    /// Opt-in safe mode (LABS-680, ADR-0477): refuse agent-typical
    /// dangerous statement shapes — a new named node without a label, and a
    /// `MATCH` read without `LIMIT` or a reducing aggregate (the exemption is
    /// per item: any `collect()` item refuses even beside a reducing
    /// aggregate, and so does a grouping key such as `n.name` beside
    /// `count(*)`, which returns one row per distinct key). Default `false`;
    /// never auto-detected. A policy, not a database limit.
    pub safe_mode: bool,
    /// The experimental Vortex columnar property store (ADR-0665, the
    /// gate is ADR-0703): `true` attaches the store at this open — point
    /// reads and the equality/aggregate lookups route to it, writes
    /// publish through its delta overlay, answers unchanged. `false`
    /// (the default) keeps the compact records FOR THIS OPEN — the
    /// `RELATE_PREVIEW=vortex-store` row outranks it: with the row set,
    /// every open in the process attaches, whatever this field says.
    /// Served only by a build carrying the `vortex-store` cargo feature —
    /// the opt-in on any other build fails the open closed naming the
    /// feature, never silently ignored.
    pub vortex_store: bool,
    /// The typed preview-feature opt-in (ADR-0719, ADR-0931): an already-resolved
    /// set — each surface parses its own spelling once, at its own boundary,
    /// with [`PreviewFeatures::parse_named`] (returning [`ParsedPreview`], where
    /// unrecognized names warn naming the source and known features and are
    /// ignored while valid names still take effect). Unioned at open with
    /// `RELATE_PREVIEW` and the store-committed `relate.yaml` `preview:` list —
    /// additive only, never a removal. The embedder's choice, and the only
    /// source a wasm host has. The default, [`PreviewFeatures::none`], opts
    /// into nothing.
    pub preview: PreviewFeatures,
    /// Snapshot codec for an empty URI (ADR-0050). `None` uses
    /// `RELATE_SNAPSHOT_FORMAT` or the build's default,
    /// [`SnapshotCodecKind::default`] (Parquet with the `parquet` feature,
    /// JSON otherwise; ADR-0105). Existing directories use the envelope; a
    /// mismatch is an error.
    pub snapshot_codec: Option<relate_storage::SnapshotCodecKind>,
    /// The markdown vault's body-property configuration (ADR-0460):
    /// which properties render as the node file's body — the list's
    /// first entry bare, each subsequent one as a `## <property>`
    /// section. `None` — the default — uses
    /// `RELATE_MARKDOWN_BODY_PROPERTIES` or the sidecar manifest's
    /// recorded configuration; the unconfigured form is ADR-0406's
    /// single `body` property. A set configuration on a store whose
    /// codec is not markdown fails the open instead of being ignored.
    pub markdown_body_properties: Option<relate_storage::MarkdownBodyProperties>,
    /// The folder codec a folder store reads and writes its files through
    /// (ADR-0834): the folder's files decode into the graph at open and a
    /// checkpoint writes the codec's patch back under the copy-on-write
    /// journal. Setting it selects the folder snapshot codec, so
    /// [`OpenOptions::snapshot_codec`] must be `None` or
    /// [`SnapshotCodecKind::Folder`]. A store written by a folder codec
    /// opens only with a codec of the name its sidecar records. `None` —
    /// the default — opens no folder store.
    pub folder_codec: Option<Arc<dyn folder_codec::FolderCodec>>,
    /// Existing directory allowed for local LOAD CSV (ADR-0081). `None` uses
    /// `RELATE_LOAD_CSV_DIR` or denies local files.
    pub load_csv_dir: Option<PathBuf>,
    /// Maximum bytes read per CSV source (ADR-0081). `None` defaults to 8 MiB;
    /// valid overrides are 1 through 64 MiB — an out-of-range `Some(n)` fails
    /// the open naming the field, the sibling knobs' shape. `None` also reads
    /// `RELATE_LOAD_CSV_MAX_BYTES` (the same SIZE grammar as the CLI flag) —
    /// a bad value fails the open naming the variable. Does not enable file
    /// access by itself.
    pub load_csv_max_bytes: Option<u64>,
    /// The `host:port` a serving surface advertises for this store
    /// (ADR-0729): the bound address of the Bolt or HTTP listener the
    /// store is opened for, reported as the `address` column of `SHOW
    /// DATABASES`. `None` — the default, and the embedded engine — reports
    /// a null `address`. Installed once on the store-level bundle at open.
    pub advertised_address: Option<String>,
    /// The host's fetcher for http(s) `LOAD CSV` sources (ADR-0723). `None`
    /// — the default — denies every http(s) source with a message saying
    /// remote sources are not enabled; no environment variable supplies a
    /// fetcher. The fetcher is read under the same
    /// `load_csv_max_bytes` limit as a local file, and setting it enables
    /// neither local files nor anything else: it is independent of
    /// `load_csv_dir`.
    pub load_csv_remote: Option<Arc<dyn CsvRemote>>,
    /// How many threads the open's load phase may use: the snapshot decode,
    /// the adjacency rebuild, and a follower's gap reload. `None` uses
    /// `RELATE_LOAD_THREADS`, then the machine's available parallelism.
    /// `Some(0)`, and a zero, non-integer or non-UTF-8 environment value,
    /// fail open with `Error::Semantic` before the store is leased; a set
    /// pre-rename spelling of the variable fails open like every retired
    /// name (ADR-0517).
    pub load_threads: Option<usize>,
    /// Writable, frozen read-only, a read-only WAL follower, or the
    /// ephemeral turn-into (ADR-0136, ADR-0137, ADR-0500).
    /// [`OpenMode::Follow`] and [`OpenMode::Ephemeral`] are read-only.
    /// Follow is refused for `:memory:` and `.rl`.
    pub mode: OpenMode,
    /// Whether the open may create the store, and whether it may adopt
    /// one (ADR-0890). [`CreateMode::IfMissing`] — the default — is
    /// today's behavior: a writable open adopts an existing store and
    /// creates a missing one. [`CreateMode::MustExist`] never creates:
    /// a missing store fails with the typed
    /// [`Error::StoreNotFound`](relate_core::Error::StoreNotFound) —
    /// never a fresh empty store minted by the refusal — and a
    /// zero-length `.rl` file is refused as an invalid store file, not
    /// initialized. [`CreateMode::MustNotExist`] creates only: an
    /// existing store fails with the typed
    /// [`Error::DestinationExists`](relate_core::Error::DestinationExists),
    /// atomically on both physical forms, so of N concurrent opens
    /// exactly one wins. Only the writable open consults the full
    /// three-way choice; the read-only shapes never create, so they
    /// treat `IfMissing` and `MustExist` as one behavior and refuse
    /// `MustNotExist` as a contradiction. `:memory:` is never
    /// preexisting: `MustExist` is refused as not found, and
    /// `MustNotExist` succeeds.
    pub create: CreateMode,
    /// What a follower does when a checkpoint or trim removes WAL records
    /// it has not applied (ADR-0441). [`FollowGapPolicy::Reload`] loads a
    /// replacement graph beside the live one. [`FollowGapPolicy::Yield`]
    /// latches [`Error::FOLLOW_GAP`] and leaves the new graph to the host.
    pub follow_gap: FollowGapPolicy,
}

impl Database {
    pub fn connect(&self) -> Result<Connection> {
        self.connect_typed(Namespace::Neo4j)
    }

    /// Connect with a typed session namespace (ADR-0117 §2, ADR-0150): no
    /// name parsing. A hidden namespace (ADR-0830: today
    /// `system_ontologies`) refuses the connect with the ordinary
    /// unknown-database rejection, so it is indistinguishable from an
    /// unknown one.
    ///
    /// ```
    /// # use relate::{Database, Namespace};
    /// let db = Database::open(":memory:").unwrap();
    /// let conn = db.connect_typed(Namespace::System).unwrap();
    /// assert_eq!(conn.namespace(), Namespace::System);
    /// // system_ontologies is hidden (ADR-0830): the connect fails with
    /// // the ordinary rejection.
    /// // `.err().expect` over `unwrap_err`: `Connection` is not `Debug`.
    /// let err = db
    ///     .connect_typed(Namespace::SystemOntologies)
    ///     .err()
    ///     .expect("the hidden namespace must refuse the connect");
    /// assert!(err.to_string().contains("Graph not found: system_ontologies"));
    /// ```
    pub fn connect_typed(&self, namespace: Namespace) -> Result<Connection> {
        // The one entry a namespace reaches without `Namespace::resolve`
        // (ADR-0830: a hidden one fails as unknown).
        self.connect_listed(namespace.require_listed()?)
    }

    /// The connect both public forms end in: store health, then a fresh
    /// connection in an already-listed session namespace.
    fn connect_listed(&self, namespace: ListedNamespace) -> Result<Connection> {
        self.inner.check_healthy()?;
        Ok(connection::fresh(Arc::clone(&self.inner), namespace))
    }

    /// Connect with a session namespace (ADR-0117 §2): `neo4j` or `system`
    /// (ADR-0116 §1, ADR-0830). Names match case-insensitively; any other
    /// name fails with `DatabaseNotFound` and CE's live text
    /// `Graph not found: <name>` (ADR-0146).
    ///
    /// ```
    /// # use relate::{Database, Namespace};
    /// let db = Database::open(":memory:").unwrap();
    /// let conn = db.connect_namespace("SYSTEM").unwrap();
    /// assert_eq!(conn.namespace(), Namespace::System);
    /// assert!(db.connect_namespace("movies").is_err());
    /// ```
    pub fn connect_namespace(&self, name: &str) -> Result<Connection> {
        self.connect_listed(connection::parse_session_namespace(name)?)
    }

    pub fn checkpoint(&self) -> Result<()> {
        checkpoint::explicit(&self.inner)
    }

    /// The close path's checkpoint shape (ADR-0646): the automatic
    /// trigger — durable stores dump, `:memory:` recycles only
    /// (ADR-0105) — with the no-op skip. A session whose WAL holds
    /// nothing uncheckpointed over an already-published snapshot
    /// writes nothing at all; a session that committed, or replayed a
    /// pending tail, publishes exactly like [`Self::checkpoint`].
    /// Surfaces that checkpoint on exit call this instead of
    /// [`Self::checkpoint`], whose explicit contract is to always
    /// write. A read-only handle succeeds without writing (the
    /// [`Self::checkpoint_if_writable`] shape).
    ///
    /// ```
    /// let dir = tempfile::tempdir().unwrap();
    /// let path = dir.path().join("db");
    /// let db = relate::Database::open(path.to_str().unwrap()).unwrap();
    /// db.connect().unwrap().query("CREATE (:N)").unwrap();
    /// db.checkpoint_if_pending().unwrap(); // publishes the commit
    /// db.checkpoint_if_pending().unwrap(); // nothing pending over the published snapshot: writes nothing
    /// ```
    pub fn checkpoint_if_pending(&self) -> Result<()> {
        self.close_checkpoint_when_writable(Trigger::Close)
    }

    /// Research-only (speed-of-light kernels), quarantined behind the
    /// non-default `research` cargo feature (ADR-0476): the `neo4j`
    /// namespace's live graph, for the hand-written kernels in
    /// [`sol`](crate::sol). The handle must be quiescent (no concurrent
    /// writes) while the caller holds the reference. Present only when
    /// this crate is built with `--features research`.
    #[cfg(feature = "research")]
    #[doc(hidden)]
    pub fn sol_graph(&self) -> &relate_executor::Graph {
        // SAFETY: the method's documented contract is that the handle is
        // quiescent for as long as the reference lives — no concurrent
        // writes, and no follower reload (`replace`). The signature cannot
        // carry a guard (public, doc-hidden, research feature only), so
        // this is the cell's one unchecked read.
        unsafe { self.inner.graph.get_unguarded() }
    }

    /// ADR-0703: whether this open attached the experimental Vortex
    /// property store — the opt-in resolved at open (the typed field or
    /// the `vortex-store` preview row), served only by a feature build.
    /// The CLI's store-info note is the reader; doc-hidden like the seam
    /// it asks.
    #[doc(hidden)]
    pub fn vortex_store_attached(&self) -> bool {
        // The executor's predicate is compiled unconditionally (the
        // attach cell exists in every build) and answers false wherever
        // nothing attached — no second feature-gated path for one
        // boolean.
        let read = self.inner.diagnostic_read_guard();
        self.inner.graph.get(&read).has_attached_prop_store()
    }

    /// Checkpoint when this handle can write. A read-only or follow handle
    /// succeeds without writing (ADR-0136). [`Self::checkpoint`] still
    /// returns the read-only error.
    pub fn checkpoint_if_writable(&self) -> Result<()> {
        self.close_checkpoint_when_writable(Trigger::Explicit)
    }

    /// The read-only-succeeds-without-writing gate's one home (ADR-0136):
    /// both close-shaped checkpoints delegate through here, so the
    /// no-op policy for a read-only handle cannot drift between them.
    /// The mode is the typed [`Trigger`], never an erased fn pointer.
    fn close_checkpoint_when_writable(&self, trigger: Trigger) -> Result<()> {
        if self.is_read_only() {
            Ok(())
        } else {
            checkpoint::writable(&self.inner, trigger)
        }
    }

    /// Bytes of the latest Parquet snapshot (`manifest.json` + parts). WAL excluded.
    pub fn snapshot_data_bytes(&self) -> Result<u64> {
        let _read = self.inner.read_guard()?;
        relate_storage::snapshot_data_bytes(&self.inner.store)
    }

    /// Live graph + index logical bytes and the configured cap (ADR-0042).
    /// `None` limit means unlimited.
    ///
    /// A poisoned/fenced handle is a typed error rather than an apparent
    /// empty, unlimited graph (ADR-0099).
    pub fn memory_usage(&self) -> Result<(u64, Option<u64>)> {
        let _read = self.inner.read_guard()?;
        Ok((self.inner.total_used_bytes(&_read), self.inner.size_limit()))
    }

    /// Tokens reserved in the process pool. `None` when admission is off.
    /// This does not take the publication guard: the counter is atomic, and
    /// a sampler must be able to read it while the handle is busy.
    pub fn token_pool(&self) -> Option<TokenPoolSnapshot> {
        self.inner.resolved.budget.snapshot()
    }

    /// Invoke `hook` on the query thread when a reservation crosses from the
    /// admission ceiling into the tail. One call per crossing. Admission off
    /// leaves the hook unset.
    pub fn on_token_ceiling(&self, hook: impl Fn(TokenPoolSnapshot) + Send + Sync + 'static) {
        self.inner.resolved.budget.on_ceiling(hook);
    }

    /// Register a TCK / user procedure visible to subsequent queries.
    pub fn register_procedure(&self, proc: Procedure) -> Result<()> {
        let read = self.inner.read_guard()?;
        self.inner.graph.get(&read).register_procedure(proc);
        Ok(())
    }

    #[doc(hidden)]
    pub fn enable_commit_timing(&self) {
        self.inner.timing_on.store(true, Ordering::Relaxed);
    }

    /// Drop samples so graph load is not mixed with a later workload.
    /// No-op unless `RELATE_COMMIT_TIMING=1`.
    #[doc(hidden)]
    pub fn clear_commit_timing(&self) {
        if let Ok(mut buf) = self.inner.timing.lock() {
            *buf = CommitTimingBuf::default();
        }
    }

    /// Histogram of commit steps (encode+write, `sync_all`, `apply_redo`, lock waits).
    /// Empty unless `RELATE_COMMIT_TIMING=1`.
    #[doc(hidden)]
    pub fn commit_timing_report(&self) -> String {
        self.inner.timing_dumped.store(true, Ordering::Relaxed);
        match self.inner.timing.lock() {
            Ok(buf) => format_commit_timing(&buf),
            Err(_) => String::new(),
        }
    }

    /// Whether this handle is read-only right now. A `ReadOnly` open
    /// always is. A `Follow` or `Writable` open is, after [`Self::demote`],
    /// until [`Self::promote`] takes the writer lease again (ADR-0440).
    pub fn is_read_only(&self) -> bool {
        self.inner.write_role.is_read_only()
    }

    /// Total entries currently held across all declared `RANGE` and `TEXT`
    /// index reverse maps (ADR-1061 diagnostic / differential test probe).
    #[doc(hidden)]
    pub fn declared_reverse_map_entries(&self) -> usize {
        let read = self.inner.diagnostic_read_guard();
        self.inner.graph.get(&read).declared_reverse_map_entries()
    }

    /// Whether this handle was opened [`OpenMode::Follow`] (ADR-0440).
    /// A `Writable` open is already the writer and `promote` on it is a
    /// no-op; after `demote` that same handle can `promote` again. A
    /// `ReadOnly` open can never become writable.
    pub fn is_follower(&self) -> bool {
        self.inner.resolved.mode.follows()
    }

    /// Whether this handle was opened in safe mode (LABS-680, ADR-0477):
    /// the opt-in policy that refuses agent-typical dangerous statement
    /// shapes. Fixed for the life of the handle, like the open mode. Never
    /// auto-detected; `false` unless `OpenOptions::safe_mode` (or the CLI's
    /// `--safe` / `RELATE_SAFE_MODE=1`) asked for it.
    pub fn is_safe_mode(&self) -> bool {
        self.inner.resolved.safe_mode
    }

    /// Preview features enabled on this database handle (resolved once at open
    /// as the union of `RELATE_PREVIEW`, `relate.yaml`, and
    /// `OpenOptions::preview`).
    ///
    /// ```
    /// use relate::{Database, OpenOptions, PreviewFeature, PreviewFeatures};
    ///
    /// let db = Database::open_with(
    ///     ":memory:",
    ///     OpenOptions {
    ///         preview: PreviewFeatures::none().with_feature(PreviewFeature::Ontology),
    ///         ..Default::default()
    ///     },
    /// )
    /// .unwrap();
    /// assert!(db.preview_features().enabled(PreviewFeature::Ontology));
    /// ```
    pub fn preview_features(&self) -> PreviewFeatures {
        self.inner.resolved.preview.features()
    }

    /// Warnings recorded for unrecognized preview feature names from `RELATE_PREVIEW` and `relate.yaml` (ADR-0931).
    pub fn preview_warnings(&self) -> &[PreviewWarning] {
        self.inner.resolved.preview.warnings()
    }

    /// Whether `relate.yaml` enabled MCP live store-info exposure
    /// (`mcp.store_info`, ADR-1078) when this database opened. Defaults to `false`.
    pub fn mcp_store_info_enabled(&self) -> bool {
        self.inner.resolved.mcp_store_info
    }

    /// Whether a [`FollowGapPolicy::Yield`] follower has hit a gap or a torn
    /// apply and is waiting for the host to drop this engine and open
    /// another (ADR-0441). New queries fail with a retryable
    /// [`Error::FOLLOW_GAP`] until that happens. [`FollowGapPolicy::Reload`]
    /// never sets this: it installs the replacement graph itself.
    pub fn needs_reopen(&self) -> bool {
        self.inner.needs_reopen()
    }

    /// Drop without checkpointing (simulates a crash after WAL fsync).
    pub fn leak_without_checkpoint(self) {
        self.inner.persist_on_drop.store(false, Ordering::Release);
        // Keep the WAL until the last Connection is gone, but never leak the
        // ownership lease indefinitely in this crash-simulation hook.
        drop(self);
    }

    /// Replica write path: validate redo IDs and complete named label-existence
    /// enforcement metadata, append to this WAL, then `apply_redo`. It takes
    /// the source `commit_ts` and its redo, and assigns a new LSN — the
    /// source's own LSN is not part of what this path consumes, so it is not
    /// part of the call: a caller cannot state one, fabricated or not. Keeps
    /// the graph IDs. Created IDs and relationship endpoints outside
    /// `0..i64::MAX` return `Error::Storage` without appending. On a
    /// folder store whose codec checks commits (ADR-0837) the record
    /// applies unchecked — its source admitted it — and the nodes it
    /// writes join the writes the next local commit's check judges.
    pub fn apply_replicated(&self, commit_ts: u64, ops: Vec<RedoOp>) -> Result<u64> {
        commit::commit_replicated(&self.inner, commit_ts, ops)
    }
}
