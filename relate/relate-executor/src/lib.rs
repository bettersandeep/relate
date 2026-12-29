// The sealed adjacency tier (ADR-0551): compressed chunks, versioned
// tombstones, and the delta merge beside the live store.
mod adjacency;
// The compile-time builtin-call gate over a planned statement.
mod call_gate;
mod catalog_meta;
// The terminal batch consumer (ADR-0682): private module, root re-exports
// only (one public path).
mod consumer;
mod csv;
mod ctx;
mod metrics;
mod recency;
// The one tiered distinct set under every DISTINCT site (LABS-852).
mod distinct_set;
#[cfg(test)]
mod distinct_set_tests;
mod effect;
mod eval;
// The eval-side pattern-walk engine (pattern comprehensions, pattern
// predicates, expression shortest paths): a pattern-walk client like the
// exec walkers, hoisted out of the eval tree so `eval` stays the
// expression core strictly below `pattern_walk` — private module,
// `pub(crate)` items, one public path per item at `crate::eval_walk::…`.
mod eval_walk;
mod exec;
// The frontier rung's decline vocabulary (ADR-0478, ADR-0516): private
// module, root re-exports only (one public path).
mod frontier_decline;
// The shared fulltext inverted-corpus data model (ADR-0778, ADR-0781): private
// module at the crate root so `graph` and `exec::fulltext` both import
// downward without `graph` ever depending on `exec`.
mod fulltext_corpus;
mod function_registry;
mod graph;
mod graph_type;
mod graph_type_visualize;
mod group_key;
#[cfg(test)]
mod group_key_tests;
#[cfg(test)]
mod value_equality_laws_tests;
// The hasher seam: the Fx alias and the one process-wide seeded state.
mod hash_seed;
mod memory;
mod overlay;
mod props;
// The pattern-walk vocabulary both walk engines share (LABS-668): private
// module, `pub(crate)` items — nothing re-exported at the root.
mod pattern_walk;
// The cached physical execution plan (ADR-0914): private module, root re-exports
// only (one public path).
mod physical;
// The diagnostic pattern-engine switch (ADR-0519): private module with a
// root re-export only (one public path) — the store's service bundle
// (`graph/services`) holds the field, the `relate` crate's open path
// resolves the variable and installs it, and the kernel rungs read it
// back through `Graph::pattern_engine`.
mod pattern_engine;
mod query_engine;
// Private module with a root re-export only (one public path): internal
// callers use `crate::procedure_gate::…`, external consumers use the root
// re-export below.
mod procedure_gate;
mod workspace;
// Private module with root re-exports only (one public path): internal
// callers already use `crate::procedure_registry::…`, external consumers
// use the root re-exports below.
mod procedure_registry;
mod pull_identity;
mod redo;
// The compact row schema (LABS-668's hoist, finished at the crate root):
// private module, `pub`/`pub(crate)` items — every consumer, both walk
// engines included, imports downward from `crate::row`, the one public
// path per item.
mod row;
mod served;
// The relationship-uniqueness set in its boundary form (LABS-1116, the
// set-type migration LABS-822 deferred): the type threaded through every
// used-set signature — `Matched`, the walk-entry and probe-predicate
// parameters, the GPM state carry. Hoisted to the crate root beside
// `row` (LABS-668's precedent): the workspace meter and both walk
// engines import downward from here, no module importing up. Its hasher
// policy (engine-generated ids, so the id policy) is `hash_seed`'s.
pub(crate) type UsedSet = hash_seed::IdSet<relate_core::RelId>;
mod shortest;
mod show_catalog;
mod spatial;
mod store;
#[cfg(test)]
mod test_support;
// The tiered word-set utility (ADR-0522): the tier mechanics ADR-0507
// built for the distinct set — one key class's words, inline then
// promoted — freed of DISTINCT semantics so raw-key executor-internal
// consumers (the pattern walker, frontier dedup) can hold it;
// `distinct_set` delegates its word storage to it. Private module,
// `pub(crate)` items.
mod tiered_set;
#[cfg(test)]
mod tiered_set_tests;
// The stored vector-index option schema (stellar round 3, std-6): the
// key table, the storable-metric narrowing, and the one parse the CREATE
// validation and the stored read share — split from the similarity
// kernels in `vector_similarity` so the two concerns stop sharing a file.
mod vector_config;
mod vector_popcount;
mod vector_rabitq;
mod vector_similarity;

pub use call_gate::validate_function_calls;
pub use catalog_meta::{DeprecatedBy, DeprecationForm};
pub use consumer::{replay_rows, BatchFlow, RowConsumer, StreamSink, BATCH_ROWS};
pub use csv::{
    parse_load_csv_max_bytes, require_load_csv_max_bytes, CsvPolicy, CsvRemote, RemoteFailure,
    DEFAULT_LOAD_CSV_MAX_BYTES, LOAD_CSV_MAX_BYTES_CEILING,
};
pub use ctx::BatchCommit;
pub use effect::StatementEffect;
pub use exec::bulk::{
    analyze_bulk_write, BulkCursor, BulkTargets, BulkWrite, DEFAULT_BATCH_BUDGET,
    DEFAULT_BATCH_THRESHOLD,
};
pub use exec::ddl_options::{
    committed_catalog_ops, resolve_committed_index_options, CommittedIndexFact,
};
pub use exec::graph_stats::{GraphStats, SpatialRows, StringRows, StringStart};
pub use exec::implicit_keys::implicit_key_constraint_ops;
pub use exec::procedures::{check_explicit_arity, check_implicit_passing_mode};
pub use exec::{
    catalog_create_statements, ddl_notifications::ddl_notifications, deferred_existence_owed,
    execute, execute_read_at, execute_read_streaming_at, graph_type_violation,
    validate_deferred_existence, ExecRequest, GradeProbe, GraphTypeViolation, QueryResult,
    ReadAdmission,
};
pub use frontier_decline::{FrontierDecline, FrontierDeclineReason, FrontierRunDecline};
pub use function_registry::builtin_function_deprecation;
pub use graph::constraint_keys::admission::{ConstraintAdmission, SlotPosition};
pub use graph::{
    AppliedTokenChanges, CheckpointTheater, ContainsCount, DatabaseEntry, DetachedPin,
    EntityTotals, Graph, PinHandle, Procedure, QueryStats, SchemaSnapshot, SnapshotPin, TokenSet,
};
pub use graph::{RangeIndexGroup, StringIndex};
// The experimental property-store seam (ADR-0665): a columnar store installed
// with `Graph::attach_prop_store` implements this trait. Doc-hidden — an
// evaluation seam, not a stable public API.
#[doc(hidden)]
pub use graph::{PropFold, PropStore, PublishedRow};
// The experimental columnar store (ADR-0665) behind the default-off
// `vortex-store` gate (ADR-0703): the store, and the one call that builds it
// from a graph and attaches it. Doc-hidden — an evaluation seam, not a stable
// public API.
#[cfg(feature = "vortex-store")]
#[doc(hidden)]
pub use graph::attach_vortex_store;
#[cfg(feature = "vortex-store")]
#[doc(hidden)]
pub use graph::VortexStore;
pub use metrics::{
    BatchFacts, ClauseMetricsRecord, CombineProfile, CombineSourceRecord, CombineSourceScan,
    ExpandIntoCounters, FrontierCounters, FulltextScanCounters, HashJoinCounters, InTxBatches,
    KernelRung, MemoCounters, PhaseTimes, PlanMetricsSink, StartReason, StatementMemoRecord,
    StoreReads, VectorScanCounters, WalkStart,
};
// One public path (the graph module stays private): the whole-graph
// index-rebuild count the facade's reopen tests read to pin the
// empty-replay rebuild skip (LABS-1112). Test seam behind `test-hooks`,
// never in a shipped build.
// Work between cancellation polls (the P5 verification gate): the largest
// gaps the batched hop reader left between polls, and the bounds the engine's
// own constants promise. Test seam behind `test-hooks`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use graph::take_index_rebuilds;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use overlay::poll_gap::{
    cancel_after_relationships, poll_gaps, take_relationships_read_after_cancel, PollGaps,
};
// The vector companion's served-search count (ADR-0424), read by the facade's
// differential test to prove the companion side of the comparison ran.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use graph::take_vector_companion_serves;
// The companion's exactly rescored row count (ADR-0801), read by the facade's
// test to prove the scan stops after the overfetch window. The counter lives
// with its writer in the scan module; only the reader is exported.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use exec::vector::take_vector_companion_reranked_rows;
// The exact vector scan's parallel-engagement count (ADR-0879), read by the
// facade's and executor's tests to prove a large population takes the morsel
// pool instead of the serial per-id loop.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use exec::vector::take_vector_parallel_scans;
// The filter-first engagement count, read by the facade's differential
// tests to prove a filtered search took the pre-filtered pass (or, under
// the deny-list override, provably did not).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use exec::vector::{
    take_vector_filter_first_parallel_scans, take_vector_filter_first_scans,
    take_vector_identity_narrowed_scans,
};
// The filter-first plan-time eligibility gate (ADR-0894): the static half
// of the engagement gate the plan tree's `filter-first: eligible` marker
// reads; runtime engagement is PROFILE's `VectorScanFilterFirst` counter.
pub use exec::vector::filter_first_plan_eligible;
// The filter-first companion engagement count (ADR-0893), read by the
// facade's differential tests to prove a filtered companion search served
// its sweep from the survivor mask (or, under the deny-list override,
// provably did not).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use exec::vector::take_vector_filter_first_companion_scans;
// The graph-level fulltext corpus cache's build and serve counts (ADR-0781),
// read by integration tests to pin cross-statement caching and selective
// write-dirt invalidation without wall-clock.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use graph::{take_fulltext_corpus_builds, take_fulltext_corpus_serves};
// The parallel corpus build's count (ADR-0832), read by integration tests
// to pin that a large-population cold build takes the parallel path.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use exec::fulltext::take_fulltext_parallel_corpus_builds;
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use exec::ordered_source::{
    with_nullable_first_page_disabled, with_nullable_first_page_enabled,
};
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use vector_config::set_vector_companion_labels_for_tests;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use vector_config::set_vector_filter_first_denied_labels_for_tests;
// The adjacency side the `test-hooks` sealed-chunk count takes — the storage
// open tests' wiring surface across the crate boundary.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use graph::Side;
pub use query_engine::InMemoryQueryEngine;
// Research-only (speed-of-light kernels), quarantined behind the
// non-default `research` cargo feature (ADR-0476): the re-export (and the
// modules themselves) compile only under that feature.
#[cfg(feature = "research")]
#[doc(hidden)]
pub use graph::sol;

// Research-only heap-census harness (same quarantine, ADR-0476): the
// census example in relate-query-latency names `HeapCensus`; the nested
// types are re-exported so every public census field has a public type.
#[cfg(feature = "research")]
#[doc(hidden)]
pub use graph::census::{AdjacencyCensus, DeclaredCensus, HeapCensus};
pub use graph_type::GraphTypeSpec;
#[cfg(feature = "research")]
#[doc(hidden)]
pub use memory::ChainCensus;
// The dense-span seed the group admission walk carries (ADR-0617 family):
// workspace-internal — the write-local commit path threads it, deliberately
// not advertised API beyond the workspace.
#[doc(hidden)]
pub use memory::DenseSpans;
// The return of the admission entry points (`Graph::estimate_redo_delta` and
// its `_with` variant): the same workspace-internal path as `DenseSpans`, so
// the entry points' documented return type is nameable beside it.
#[doc(hidden)]
pub use memory::RedoDelta;
pub use overlay::{ExecGraph, ScratchCheckpoint, StatementMark, TxMetadata, WriteScratch};
// The diagnostic switch's typed value (ADR-0519): re-exported for the
// `relate` crate's open path (the resolver and the installer below),
// the one public path — deliberately not advertised API beyond it.
pub use pattern_engine::PatternEngine;
pub use physical::{try_compile_physical, PhysicalPlan};
// The ADR-0395 budget constant: workspace-internal (the `relate`
// integration twin crosses the real budget with it), deliberately not
// advertised API — the budget is a fixed contract, not a knob (ADR-0395:
// "never ambient configuration").
#[doc(hidden)]
pub use overlay::NESTED_EVAL_BUDGET;
// The re-arrival rule's work budget (the ADR-0395 fixed-constant family,
// ADR-0516): workspace-internal (the PROFILE fixtures calibrate the budget
// fraction against it), deliberately not advertised API — a fixed
// contract, not a knob.
#[doc(hidden)]
pub use metrics::REARRIVAL_WORK_BUDGET;
// The ADR-0463 default per-allocation expression cap: workspace-internal
// (tests and the engine-default resolver read it), deliberately not
// advertised API. The operator knob lives on the open options, not here.
#[doc(hidden)]
pub use memory::EXPRESSION_BUDGET_BYTES;
// The ADR-0657 default shared memo budget (whole MiB): read by the engine's
// open-time resolver, deliberately not advertised API.
/// The statement's one write-attempt fact (ADR-0402 Decision 2): the plan
/// walk over [`call_writes_store`]'s effect question and the planner's
/// clause table — the READ access-mode gate's (ADR-0742) key, exported
/// from the exec module that owns it.
pub use exec::plan_mutates_store;
#[doc(hidden)]
pub use memory::DEFAULT_MEMO_BUDGET_MIB;
pub use procedure_gate::{procedure_preview_feature, GatedCapability, GATED_CAPABILITIES};
pub use procedure_registry::{
    builtin_procedure_deprecation, builtin_procedure_signature, call_is_write,
    is_ontology_procedure, is_ontology_store_op, is_ontology_write_procedure, is_void_procedure,
    kind_matches_proc_type, proc_argument_type_detail, ProcSignature, BUILTIN_PROCEDURE_SIGNATURES,
    CHECKPOINT_PROCEDURE,
};
pub use redo::{
    legacy_property_encoding, props_from_json, split_legacy_property_encoding, IndexDetailSpec,
    IndexFacts, IndexKindSpec, OntologyOp, PullKind, RedoOp, MAX_ONTOLOGY_SPEC_BYTES,
};
#[doc(hidden)]
pub use workspace::{result_rows_bytes, ResultRowsMeter};

/// Whether an `IN TRANSACTIONS` body takes the batch pass (ADR-0669,
/// narrowed by ADR-0748: a body mixing graph reads with graph writes,
/// or carrying a procedure call, runs per row for Neo4j parity): one
/// clause-engine pass per batch instead of one nested invocation per
/// row. Plan-time over the body's IR, so the plan node renders the
/// execution strategy in its details.
pub use exec::call::in_tx_strategy::batch_pass_admission;
