//! The run harness: lower Cypher with the product front-end and execute it at a pinned snapshot.
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::thread::LocalKey;

use relate_core::tokens::{with_installed_ledger, workspace_meter, TokenLedger};
use relate_core::{CapacityKind, Error, Result, Value};
use relate_front::parse_and_lower;
use relate_ir::Query;
use relate_planner::{plan, plan_with_tokens, LogicalPlan, NoPatternStats};

use crate::graph::Graph;
use crate::metrics::{ClauseMetricsRecord, PlanMetricsSink, StatementMemoRecord};
use crate::overlay::ExecGraph;
use crate::pattern_engine::PatternEngine;

use super::super::{
    execute, execute_read_at, execute_read_streaming_at, ExecRequest, QueryResult, ReadAdmission,
};
use crate::consumer::StreamSink;

/// Parse a statement into the flat clause list the statement-shape
/// recognizers take, against the statement's opening stage (one unbound
/// seed row).
pub(crate) fn clauses_of(cypher: &str) -> Vec<relate_ir::Clause> {
    let q = parse_and_lower(cypher).unwrap();
    q.parts.into_iter().flat_map(|p| p.clauses).collect()
}

/// The one `RowConsumer` test double the streamed-read tests share: the
/// result columns, the batch count, and the row count — a consumer that
/// counts what a streamed read emitted and never stops early.
#[derive(Default)]
pub(crate) struct CountingConsumer {
    pub(crate) columns: Vec<String>,
    pub(crate) batches: usize,
    pub(crate) rows: usize,
}

impl crate::consumer::RowConsumer for CountingConsumer {
    fn columns(&mut self, columns: &[String]) -> Result<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn batch(&mut self, rows: Vec<Vec<Value>>) -> Result<crate::consumer::BatchFlow> {
        self.batches += 1;
        self.rows += rows.len();
        Ok(crate::consumer::BatchFlow::Continue)
    }
}

/// Run an already-lowered `Query` (tests that hand-build or rewrite IR —
/// e.g. the REPEATABLE ELEMENTS unbounded-cap parity test, whose spellings
/// the parser itself rejects) through the same execute path as
/// [`exec_cypher`].
pub(crate) fn exec_lowered(g: &Graph, q: Query, cypher: &str) -> QueryResult {
    try_exec_lowered(g, q, cypher, &BTreeMap::new()).unwrap()
}

/// The fallible form of [`exec_lowered`]: parse/lowering, planning, and
/// execution errors propagate instead of unwrapping, so tests can assert a
/// query's error message whichever phase raises it.
fn try_exec_lowered(
    g: &Graph,
    q: Query,
    cypher: &str,
    params: &BTreeMap<String, Value>,
) -> Result<QueryResult> {
    run_planned(g, &plan(q, &mut |_| false)?, cypher, params, None)
}

/// The one pin/schema/admission scaffold every planned run reads: the
/// snapshot pin and its schema snapshot beside the `ReadAdmission` that
/// carries them, handed to `run` while both are alive — built once
/// here, so the materialized entry ([`run_planned`]) and the streamed
/// entry ([`run_planned_streaming`]) — and every test that pins a route
/// through either — never re-spell it beside them.
fn with_planned_admission<T>(
    g: &Graph,
    request: ExecRequest<'_>,
    run: impl FnOnce(&ReadAdmission<'_>) -> Result<T>,
) -> Result<T> {
    let pin = g.pin_now()?;
    let schema = g.schema_snapshot();
    run(&ReadAdmission {
        graph: g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request,
        cancel: None,
        ontology_document: None,
    })
}

/// The canonical run scaffold over an already-planned query, with a
/// plan-metrics sink attached — the one spelling [`try_exec_lowered`]
/// reads with `None` and [`profiled`] with its recorder, so the scaffold
/// (pin, schema, admission) is never re-spelled beside it. The caller
/// plans: plain ([`plan`]) or token-resolved ([`plan_with_tokens`]).
pub(crate) fn run_planned(
    g: &Graph,
    p: &LogicalPlan,
    cypher: &str,
    params: &BTreeMap<String, Value>,
    plan_metrics: Option<&dyn PlanMetricsSink>,
) -> Result<QueryResult> {
    let mut request = ExecRequest::new(p, params, cypher);
    request.plan_metrics = plan_metrics;
    with_planned_admission(g, request, execute_read_at)
}

/// [`run_planned`]'s streaming twin (ADR-0682): the same scaffold over
/// the streamed-read entry — the terminal `RETURN` hands its batches to
/// `sink` instead of landing them. The one spelling the streamed-read
/// tests ride (the plan-grade route pin, the gql-value streamed
/// terminal), so the admission literal is never rebuilt beside them.
pub(crate) fn run_planned_streaming(
    g: &Graph,
    p: &LogicalPlan,
    cypher: &str,
    params: &BTreeMap<String, Value>,
    sink: &mut StreamSink<'_>,
) -> Result<QueryResult> {
    with_planned_admission(g, ExecRequest::new(p, params, cypher), |admission| {
        execute_read_streaming_at(admission, sink)
    })
}

pub(crate) fn exec_cypher(g: &Graph, cypher: &str) -> QueryResult {
    exec_lowered(g, parse_and_lower(cypher).unwrap(), cypher)
}

/// [`exec_cypher`] planned with the store's tokens resolved onto the IR
/// (ADR-0541), the way the facade plans — the run the id-consuming reads
/// are tested under.
pub(crate) fn exec_cypher_resolved(g: &Graph, cypher: &str) -> QueryResult {
    let planned = plan_with_tokens(
        parse_and_lower(cypher).unwrap(),
        &mut |_| false,
        &NoPatternStats,
        g,
    )
    .unwrap();
    run_planned(g, &planned, cypher, &BTreeMap::new(), None).unwrap()
}

/// The fallible form of [`exec_cypher`] (ADR-0175's integer-argument-site
/// tests assert errors raised at plan time and at runtime).
pub(crate) fn try_exec_cypher(g: &Graph, cypher: &str) -> Result<QueryResult> {
    try_exec_cypher_params(g, cypher, &BTreeMap::new())
}

/// [`try_exec_cypher`] with statement parameters.
pub(crate) fn try_exec_cypher_params(
    g: &Graph,
    cypher: &str,
    params: &BTreeMap<String, Value>,
) -> Result<QueryResult> {
    try_exec_lowered(g, parse_and_lower(cypher)?, cypher, params)
}

/// The error message of a run the test expects to fail — the one spelling
/// (`QueryResult` is not `Debug`, so `unwrap_err` does not compile): every
/// error-parity differential (the path fold's, the kernels', the batch
/// chain's, the predicate specialization's) extracts the message through
/// it, never a second local closure.
pub(crate) fn error_of(result: Result<QueryResult>) -> String {
    match result {
        Err(err) => err.to_string(),
        Ok(done) => panic!(
            "the query errors, but it returned a result: {:?}",
            done.rows
        ),
    }
}

/// A ledger with room for `batches` batches of `slots`-wide rows: the
/// inter-clause stream pins' one construction, so a pin's pool states
/// its capacity in the batch unit the pin reasons about — delegating to
/// [`crate::test_support::capped_ledger`] for the byte figure (the one
/// retained-rows walk, never a second spelling of it), so the pool's
/// size and the ledger's capacity stay one fact. The width param is the
/// pin's own: the driving rows a pin counts (`slots`-wide) against the
/// batches it admits.
pub(crate) fn batches_ledger(batches: u64, slots: usize) -> TokenLedger {
    crate::test_support::capped_ledger(
        batches * crate::workspace::retained_rows_bytes(crate::consumer::BATCH_ROWS, slots),
    )
}

/// Two rows past one batch bound: a write suite's driving length, so the
/// first batch ends before the rows its tail depends on — the one
/// declaration every batch-split pin reads.
pub(crate) const PAST_BATCH_ROWS: usize = crate::consumer::BATCH_ROWS + 2;

/// Sixteen batches: a streamed pin's driving length, so a drain holds
/// more than the pin's pool where the stream holds one batch.
pub(crate) const STREAMED_ROWS: usize = 16 * crate::consumer::BATCH_ROWS;

/// Run `f` with the thread-local disable-flag `flag` forced on, restoring
/// it on the way out — including on unwind, so a panicking assertion
/// inside the closure cannot leave the path disabled for every later test
/// on the thread. The one spelling of the A/B differential hook (audit
/// finding B3): every `with_X_disabled` in the layer delegates here, each
/// site keeping only its own flag declaration and engagement counter.
pub(crate) fn with_flag_disabled<R>(
    flag: &'static LocalKey<Cell<bool>>,
    f: impl FnOnce() -> R,
) -> R {
    /// Restores the flag on the way out — including on unwind.
    struct Restore {
        flag: &'static LocalKey<Cell<bool>>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            self.flag.with(|cell| cell.set(false));
        }
    }
    flag.with(|cell| cell.set(true));
    let _restore = Restore { flag };
    f()
}

/// Run `cypher` — PROFILEd when a sink is given — through the one
/// plan-and-run spelling the metered and PROFILEd harnesses share.
fn run_cypher_with(
    g: &Graph,
    cypher: &str,
    params: &BTreeMap<String, Value>,
    sink: Option<&dyn PlanMetricsSink>,
) -> QueryResult {
    let planned = plan(parse_and_lower(cypher).unwrap(), &mut |_| false).unwrap();
    run_planned(g, &planned, cypher, params, sink).unwrap()
}

/// Run `cypher` PROFILEd, collecting the clause records the dispatch
/// emits — the one PROFILE harness the exec tests read (the frontier
/// rider's engagement pins, the store-read arm's save/restore pin).
pub(crate) fn profiled(g: &Graph, cypher: &str) -> Vec<ClauseMetricsRecord> {
    profiled_params(g, cypher, &BTreeMap::new())
}

/// Run `cypher` PROFILEd with statement parameters.
pub(crate) fn profiled_params(
    g: &Graph,
    cypher: &str,
    params: &BTreeMap<String, Value>,
) -> Vec<ClauseMetricsRecord> {
    let recorder = super::ClauseRecords(RefCell::new(Vec::new()));
    run_cypher_with(g, cypher, params, Some(&recorder));
    recorder.0.take()
}

/// A PROFILE sink that keeps the clause records and the statement-level
/// memo facts (ADR-0654 §3): the harness the memo PROFILE pins read.
struct MemoSink {
    clauses: RefCell<Vec<ClauseMetricsRecord>>,
    statement: Cell<StatementMemoRecord>,
}

impl PlanMetricsSink for MemoSink {
    fn record_clause(&self, record: ClauseMetricsRecord) {
        self.clauses.borrow_mut().push(record);
    }

    fn record_statement_memos(&self, record: StatementMemoRecord) {
        self.statement.set(record);
    }
}

/// Run `cypher` PROFILEd, returning the rows, the clause records, and the
/// statement-level (constructor) memo record the sink received.
pub(crate) fn profiled_memos(
    g: &Graph,
    cypher: &str,
) -> (
    Vec<Vec<Value>>,
    Vec<ClauseMetricsRecord>,
    StatementMemoRecord,
) {
    let sink = MemoSink {
        clauses: RefCell::new(Vec::new()),
        statement: Cell::new(StatementMemoRecord::default()),
    };
    let result = run_cypher_with(g, cypher, &BTreeMap::new(), Some(&sink));
    (result.rows, sink.clauses.take(), sink.statement.get())
}

/// Run `cypher` under a workspace ledger — PROFILEd when a sink is given —
/// returning the statement's result and the peak workspace bytes charged
/// while it ran: the memory-independence tests' one meter, with and
/// without the PROFILE sink the PROFILE-shape variants read. PROFILE must
/// stream what the plain path streams, so its peak is bounded by the same
/// tests.
fn run_metered_with(
    g: &Graph,
    cypher: &str,
    sink: Option<&dyn PlanMetricsSink>,
) -> (QueryResult, u64) {
    metered_peak(|| run_cypher_with(g, cypher, &BTreeMap::new(), sink))
}

/// Run `cypher` PROFILEd under the same workspace ledger: the result
/// rows and the peak — the PROFILE memory-shape tests' meter.
pub(crate) fn profiled_metered(g: &Graph, cypher: &str) -> (Vec<Vec<Value>>, u64) {
    let recorder = super::ClauseRecords(RefCell::new(Vec::new()));
    let (result, peak) = run_metered_with(g, cypher, Some(&recorder));
    (result.rows, peak)
}

/// Run `cypher` on an existing view through `execute`, so the test can
/// inspect per-view state (e.g. the CSV reader's physical-read count) after
/// the run — the view-bound counterpart of [`exec_cypher`].
pub(crate) fn exec_cypher_on(graph: &ExecGraph<'_>, cypher: &str) -> QueryResult {
    try_exec_cypher_on(graph, cypher).unwrap()
}

/// Run `body` under a roomy workspace ledger, returning its value and
/// the peak workspace bytes charged while it ran: [`run_metered`]'s
/// closure form — the one meter for a run whose shape the caller
/// assembles (the MS-BFS workspace-charge legs' batch and per-seed
/// spellings), so the ledger-install and peak-read scaffolding is
/// never spelled inline.
pub(crate) fn metered_peak<R>(body: impl FnOnce() -> R) -> (R, u64) {
    let mut ledger = crate::test_support::roomy_ledger();
    with_installed_ledger(&mut ledger, || {
        let value = body();
        let (_, peak, _) = workspace_meter().expect("the ledger is installed");
        (value, peak)
    })
}

/// The fallible form of [`exec_cypher_on`].
pub(crate) fn try_exec_cypher_on(graph: &ExecGraph<'_>, cypher: &str) -> Result<QueryResult> {
    let p = plan(parse_and_lower(cypher)?, &mut |_| false)?;
    execute(graph, &ExecRequest::new(&p, &BTreeMap::new(), cypher))
}

/// Order `rows` by their debug form: `Value` carries no total order, the
/// debug form is one, and equal values print equal. The one spelling of the
/// multiset order — [`same_rows`] compares through it and the engine
/// differentials sort the answer they pin against hard-coded rows with it.
pub(crate) fn sort_rows(rows: &mut [Vec<Value>]) {
    rows.sort_by_cached_key(|row| format!("{row:?}"));
}

/// The scan oracle every shortcut suite shares: the statement's `RETURN`
/// gains a `WITH n` stage, a shape no shortcut recognizer takes, so the
/// rewritten statement's answer is the scan's — the differential the
/// shortcut's answer is compared against. Asserts the rewrite applied
/// and the shortcut declines the oracle.
pub(crate) fn with_n_stage(cypher: &str) -> String {
    let pos = cypher
        .rfind(" RETURN ")
        .unwrap_or_else(|| panic!("the oracle rewrite must apply: {cypher}"));
    let mut scan = cypher.to_string();
    scan.insert_str(pos, " WITH n");
    scan
}

/// The multiset row comparison (the kernels' own differential idiom): the
/// columns agree and the rows agree as multisets ([`sort_rows`]). The one
/// spelling — the frontier rider suite and the statement differential
/// compare their answer sets through it.
pub(crate) fn same_rows(a: &QueryResult, b: &QueryResult) -> bool {
    if a.columns != b.columns {
        return false;
    }
    let mut a = a.rows.clone();
    let mut b = b.rows.clone();
    sort_rows(&mut a);
    sort_rows(&mut b);
    a == b
}

/// The single-statement assembler: the statement as written (`matched`
/// plus what follows it) — the one base spelling the pair below and any
/// caller needing one statement alone read.
pub(crate) fn written(matched: &str, rest: &str) -> String {
    format!("{matched} {rest}")
}

/// A clause a `match_chain` never covers (a `SKIP` breaker takes the held
/// vector): one row in, the same row out.
pub(crate) const HELD: &str = "WITH *, 0 AS held SKIP 0";

/// Whether `result` is an expression-memory capacity refusal — the
/// predicate the cap-refusal tests share.
pub(crate) fn refusal<T>(result: Result<T>) -> bool {
    matches!(
        result,
        Err(Error::Capacity {
            kind: CapacityKind::Expression,
            ..
        })
    )
}

/// The statement differential's pair: the statement as written (matched
/// plus what follows it) and its held twin — a non-passthrough `WITH`
/// barrier (`WITH *, 1 AS __held_barrier`) between the match and the
/// aggregation defeating both pass-through `WITH` elision (ADR-0847) and
/// the fold, so the general path answers. Derived from [`written`]; a
/// barrier elsewhere (between two `MATCH` clauses) is a different shape
/// and stays with its suite.
pub(crate) fn written_and_held(matched: &str, rest: &str) -> (String, String) {
    (
        written(matched, rest),
        format!("{matched} WITH *, 1 AS __held_barrier {rest}"),
    )
}

/// A graph with the pattern engine forced to the per-row walker
/// (`RELATE_PATTERN_ENGINE=walk`'s in-process spelling): the differential
/// tests' walker-only side.
pub(crate) fn walk_only(mut graph: Graph) -> Graph {
    graph.configure_pattern_engine(PatternEngine::Walk);
    graph
}

/// The three-way differential the streaming-fold tests share: `written`
/// (the statement as the planner sees it) must answer like `expected`
/// (the oracle statement — typically the same statement with a barrier
/// clause defeating the stream, but any statement answering the same
/// rows serves) on a graph from `fixture`, and on the walker-only twin
/// of it. `side` names what `written` exercised in the failure message.
/// The answer set may be empty — [`same_rows`] compares unconditionally.
/// The oracle's result is returned, so a guarded caller
/// ([`assert_agrees_with_held`]) asserts the fixture matched without
/// re-running `expected`.
pub(crate) fn assert_written_agrees_with_held(
    fixture: impl Fn() -> Graph,
    side: &str,
    written: &str,
    expected: &str,
) -> QueryResult {
    let auto = fixture();
    let walk = walk_only(fixture());
    let oracle = exec_cypher(&auto, expected);
    let got = exec_cypher(&auto, written);
    assert!(same_rows(&got, &oracle), "{written}: {side} vs expected");
    let walked = exec_cypher(&walk, written);
    assert!(same_rows(&walked, &oracle), "{written}: walk vs expected");
    oracle
}

/// [`assert_written_agrees_with_held`] with the fixture-matches guard
/// folded in: the three ways must agree and the oracle's answer set is
/// non-empty, so an empty differential is a broken fixture, not a pass.
/// `side` names what `written` exercised in the failure message. A suite
/// whose fixture legitimately answers empty reads the unguarded
/// [`assert_written_agrees_with_held`] directly (its comparison admits an
/// empty answer set).
pub(crate) fn assert_agrees_with_held(
    fixture: impl Fn() -> Graph,
    side: &str,
    written: &str,
    expected: &str,
) {
    let oracle = assert_written_agrees_with_held(fixture, side, written, expected);
    assert!(!oracle.rows.is_empty(), "{written}: the fixture matches");
}

/// Run `cypher` under a workspace ledger; the result's rows and the peak
/// workspace bytes charged while it ran (the memory-independence tests'
/// one meter).
pub(crate) fn run_metered(g: &Graph, cypher: &str) -> (Vec<Vec<Value>>, u64) {
    let (result, peak) = run_metered_with(g, cypher, None);
    (result.rows, peak)
}

/// The record for one clause position, found by the field rather than by
/// list order — a streamed run emits its stage records before the
/// dispatcher writes the head clause, so position in the list is not the
/// clause.
pub(crate) fn record_for(records: &[ClauseMetricsRecord], clause: usize) -> &ClauseMetricsRecord {
    records
        .iter()
        .find(|record| record.clause == clause)
        .unwrap_or_else(|| panic!("a record for clause {clause} of {}", records.len()))
}

/// The one record whose `MATCH` clause a rung served — the ladder's own
/// fact (`kernel` is set exactly when a `MATCH` operator ran), found by
/// the field rather than by clause position. The PROFILE-record suites
/// (the rung, the decline reasons) read through it.
pub(crate) fn served(records: &[ClauseMetricsRecord]) -> &ClauseMetricsRecord {
    records
        .iter()
        .find(|record| record.kernel.is_some())
        .unwrap_or_else(|| panic!("a rung served the MATCH clause ({} records)", records.len()))
}
