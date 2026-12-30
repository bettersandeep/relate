//! The per-clause PROFILE tick and the streamed-generator facts (`UNWIND`,
//! `LOAD CSV`) the clause dispatcher (`dispatch.rs`) reports through it.
//! The parked record every streamed form reports at — with the `CALL { … }
//! IN TRANSACTIONS` batch-facts cell it can carry (REL8-2047) — lives in
//! the PROFILE vocabulary module (`crate::metrics`) beside the site and
//! the record it is built from.

use std::cell::Cell;
use std::rc::Rc;
// `web_time` on wasm32: `std::time::Instant::now()` traps on
// `wasm32-unknown-unknown`, and PROFILE is a user-reachable path in the
// browser build — the clock must read, not panic (the facade uses the
// same shim).
use web_time::Instant;

use relate_core::Result;

use crate::eval::rows_logical_bytes;
use crate::metrics::{ParkedRecord, PlanMetricsSite};
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::ladder_facts::LadderFacts;
use super::profile_chain::{clause_record, ClauseOutputFacts};
use super::{DeltaSnapshot, StageDelta};

/// The PROFILE path's per-clause snapshot: the site's sink and its
/// `(stage, part)` position, plus the arm-start facts the tick owns — the
/// `Instant`, the store-read and phase-time snapshots, and the view whose
/// expression-bytes meter it samples. Owning the site makes the half-states
/// — a tick with no sink to report to, a sink with no position to key it —
/// unrepresentable. Each metric is the delta the clause's arm moved its
/// counter, so the facts ride the executor's existing counters with no
/// second counting mechanism.
pub(crate) struct ProfileTick<'a> {
    /// The statement's PROFILE site, held whole — the sink↔position
    /// pairing stays the site type's invariant, never re-spelled as
    /// parallel flat fields here.
    site: PlanMetricsSite<'a>,
    /// The six-metric snapshot at the arm's start (LABS-369's read kinds,
    /// LABS-448's phase times, LABS-645's zone skips, ADR-0478's frontier
    /// counters, ADR-0463's expression meter, the clock) — the one
    /// snapshot family the streamed stage windows share
    /// (`profile_chain.rs`'s `DeltaSnapshot`); `record` reads its delta.
    start: DeltaSnapshot,
    /// The store-read arm flag's prior value (LABS-805), captured at the
    /// arm and restored by the drop — a pre-armed thread (the test
    /// builds' default) is never disarmed by a profiled clause.
    store_profiling_was_armed: bool,
    /// Owning working-set peak scope on the active `TokenLedger` (ADR-0871);
    /// taken by `record`, or closed automatically on `Drop`.
    working_set_scope: Cell<Option<relate_core::tokens::WorkingSetScope>>,
    /// The view whose expression-built meter the snapshot samples — kept
    /// beside it for `record`'s end-of-arm reading.
    graph: &'a ExecGraph<'a>,
    /// Time a fused producer spent inside this arm and reports itself (a
    /// streamed `UNWIND`'s generator), excluded from this clause's time.
    excluded_ns: u128,
    /// The whole fact a fused consumer took as rows were emitted (a
    /// streamed `MATCH` folds them into its aggregation, or feeds the run
    /// of stages after it): the rows that flowed through, and the run's
    /// window totals — the work the arm's own delta must subtract, so the
    /// head clause's record states its own clause's work and never the
    /// run's (the immediate-downstream rule the stages apply to each
    /// other, applied once more at the arm boundary). The streamed clause
    /// itself holds nothing: its record's memory bytes are zero, stated
    /// at the record — not carried here as data.
    pub(super) streamed: Option<StreamedClause>,
}

/// One streamed clause's PROFILE facts: the rows its consumer took as
/// they were emitted, and the run's window totals the arm's delta
/// subtracts. The absence — a directly fed fold, whose offer-time
/// grouping is the head clause's own work, the established fold
/// semantics — is interpreted once, at the arm's construction site, as
/// the default delta: nothing to subtract.
#[derive(Clone, Copy, Default)]
pub(super) struct StreamedClause {
    /// `None`: the clause's fold could not count the rows it matched.
    pub(super) rows: Option<u64>,
    pub(super) downstream: StageDelta,
}

impl Drop for ProfileTick<'_> {
    /// Disarm the phase stamps (LABS-448) and restore the store-read
    /// counters' prior arm state (LABS-805): the arm is over, so the
    /// next clause's stamps and counter flushes arm with its own tick —
    /// and a non-PROFILEd statement following never pays an `Instant` or
    /// moves a counter. The restore, never an unconditional disarm: a
    /// pre-armed thread (the test builds' default) keeps its state.
    fn drop(&mut self) {
        crate::ctx::disarm_phase_profiling();
        super::restore_store_profiling(self.store_profiling_was_armed);
    }
}

pub(crate) fn profile_tick<'a>(
    graph: &'a ExecGraph<'a>,
    site: PlanMetricsSite<'a>,
) -> ProfileTick<'a> {
    // The clause's clearing boundary (LABS-369): a non-PROFILE statement
    // records walk starts without ever taking one, so the slot must be
    // emptied here, before the clause's arm runs — otherwise the next
    // PROFILE statement's first walking clause would drop its own fresh
    // start and report the earlier statement's walk.
    let _ = super::take_walk_start();
    // The same clearing boundary for the arm-local COMBINE facts
    // (ADR-0897 §9): a non-PROFILE statement's combine records nothing
    // (the append is armed-gated), so the drain is a cheap empty take —
    // and a PROFILE arm never inherits a stray.
    let _ = super::take_combine_profile();
    // The same boundary for the served-index set (ADR-0957).
    let _ = crate::served::take();
    // LABS-448: arm the phase stamps for this arm — the only site that
    // does, so the stamps' `Instant` reads happen exclusively inside a
    // profiled clause arm. LABS-805: arm the store-read counters beside
    // them — the walk tallies' per-run flushes land only while armed —
    // keeping the flag's prior value for the drop's restore.
    crate::ctx::arm_phase_profiling();
    let store_profiling_was_armed = super::arm_store_profiling();
    let working_set_scope = Cell::new(Some(relate_core::tokens::enter_working_set_scope()));
    ProfileTick {
        site,
        start: DeltaSnapshot::now(graph),
        store_profiling_was_armed,
        working_set_scope,
        graph,
        excluded_ns: 0,
        streamed: None,
    }
}

impl ProfileTick<'_> {
    /// Report one clause operator's metrics — rows produced, store
    /// accesses, row-materialization bytes, elapsed — to the sink the
    /// tick carries, at the position the statement-level walker keyed.
    /// `batched` (ADR-0468, LABS-359) says the clause ran the batch
    /// scan/filter/project chain; `zone_skips` (LABS-645) counts the
    /// conjunct-batch evaluations its zone metadata provably replaced
    /// with the correct empty survivor set — the delta of the counter
    /// snapshot the tick took, which only ever increases (the
    /// store-access subtraction's invariant, never a clamp). `frontier`
    /// (ADR-0478) carries the frontier family's run counters — the
    /// delta of the counter snapshot the tick took, the same
    /// subtraction's shape.
    /// `ladder` is the clause's `MATCH` ladder result (LABS-1117); the
    /// tick projects the `batched` flag and the rung from its operator
    /// here — the one projection, so the two facts cannot disagree and a
    /// non-`MATCH` clause's `None` carries both — and the frontier decline
    /// (LABS-1437) from the same value.
    pub(super) fn record(&self, clause: usize, held_rows: &[Row], ladder: Option<LadderFacts>) {
        // The arm's own facts: the one snapshot family's delta (the same
        // `DeltaSnapshot` the streamed stage windows accumulate) — minus a
        // streamed run's window totals, so the head clause's record states
        // its own clause's work and never the run's — minus the time a
        // fused producer reported for itself. A streamed clause holds
        // nothing: zero memory bytes, stated here.
        let mut own = DeltaSnapshot::now(self.graph).since(self.start);
        let (rows, memory_bytes) = match self.streamed {
            Some(StreamedClause { rows, downstream }) => {
                own = own.minus(downstream);
                (rows, 0)
            }
            None => (Some(held_rows.len() as u64), rows_logical_bytes(held_rows)),
        };
        self.record_facts(clause, own, rows, memory_bytes, ladder);
    }

    /// Record a folded multi-clause or single-clause run whose output is
    /// already materialized as `Vec<Vec<Value>>` (physical-plan execution,
    /// ADR-0914, or statistics short-circuit, REL8-4290).
    ///
    /// When `terminal_clause > 0`, clause `0` records `head_rows` (`None` when
    /// bindings were not individually scanned, ADR-0866) with zero retained
    /// memory, and `1..=terminal_clause` are recorded as fused clauses carrying
    /// `out_rows.len()` and their logical bytes. When `terminal_clause == 0`,
    /// clause `0` itself carries `out_rows.len()` and their logical bytes.
    pub(crate) fn record_folded_values(
        self,
        head_rows: Option<u64>,
        terminal_clause: usize,
        out_rows: &[Vec<relate_core::Value>],
    ) {
        let count = out_rows.len() as u64;
        let mem = out_rows
            .iter()
            .flat_map(|row| row.iter())
            .fold(0u64, |acc, v| acc.saturating_add(v.logical_bytes()));
        let own = DeltaSnapshot::now(self.graph).since(self.start);
        if terminal_clause > 0 {
            self.record_facts(0, own, head_rows, 0, None);
            record_fused_clauses(self.site, 1, terminal_clause, Some(count), mem);
        } else {
            self.record_facts(0, own, Some(count), mem, None);
        }
    }

    fn record_facts(
        &self,
        clause: usize,
        mut own: StageDelta,
        rows: Option<u64>,
        memory_bytes: u64,
        ladder: Option<LadderFacts>,
    ) {
        own.time_ns = own.time_ns.saturating_sub(self.excluded_ns);
        let peak_working_set_bytes = self
            .working_set_scope
            .take()
            .map_or(0, relate_core::tokens::WorkingSetScope::finish);
        let mut record = clause_record(
            &self.site,
            clause,
            own,
            ClauseOutputFacts {
                rows,
                memory_bytes,
                peak_working_set_bytes,
            },
            super::take_walk_start(),
            ladder,
        );
        // ADR-0897 §9: the COMBINE facts this arm ran land on its own
        // record, drained here — the one site that stamps them.
        record.combine = super::take_combine_profile();
        // ADR-0957: the indexes this arm's lookups used, named once here.
        record.served_by = self.graph.served_index_texts(&crate::served::take());
        self.site.sink.record_clause(record);
    }
}

/// Record zero-work PROFILE entries for clauses `first..=last` that were
/// folded or fused into the head clause's execution (the head clause itself
/// carries the elapsed time, store reads, phase times, and ladder facts via
/// its `ProfileTick`). Each swallowed clause reports `rows` — `None` when
/// the engine did not count them, which PROFILE renders as an empty Rows
/// (ADR-0866), never a fabricated zero — and only the
/// terminal clause `last` carries `terminal_memory_bytes` so retained output
/// memory is attributed once to the operator whose output enters the rest of
/// the pipeline.
pub(crate) fn record_fused_clauses(
    site: PlanMetricsSite<'_>,
    first: usize,
    last: usize,
    rows: Option<u64>,
    terminal_memory_bytes: u64,
) {
    for clause in first..=last {
        let memory_bytes = if clause == last {
            terminal_memory_bytes
        } else {
            0
        };
        site.sink.record_clause(clause_record(
            &site,
            clause,
            StageDelta::default(),
            ClauseOutputFacts {
                rows,
                memory_bytes,
                peak_working_set_bytes: 0,
            },
            None,
            None,
        ));
    }
}

/// What a streamed generator clause (`UNWIND`, `LOAD CSV`) reports to
/// PROFILE once its consumer drained it. The feed yields one row at a
/// time, so the memory it holds is one row: the row's size is recorded
/// (batch of one × row size), not a retained total. The stats live inside a
/// stream's [`ParkedFacts`], which exist only beside a PROFILE record, so an
/// unprofiled stream never reads a clock, counts a row or walks one.
#[derive(Default)]
struct StreamedStats {
    rows: Cell<u64>,
    /// Logical bytes of one generated row: the in-flight working set.
    row_bytes: Cell<u64>,
    /// Nanoseconds spent generating rows.
    time_ns: Cell<u128>,
}

impl StreamedStats {
    /// Record one generated row: the count, and the first row's size as
    /// the feed's in-flight working set.
    fn note_row(&self, row: &Row) {
        if self.rows.get() == 0 {
            self.row_bytes
                .set(rows_logical_bytes(std::slice::from_ref(row)));
        }
        self.rows.set(self.rows.get() + 1);
    }

    fn timed_step<T>(&self, step: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let out = step();
        self.time_ns
            .set(self.time_ns.get() + started.elapsed().as_nanos());
        out
    }
}

/// Run one generator step under the PROFILE clock — the one timing wrap
/// every streamed producer shares. An unprofiled stream (`None`) runs bare.
pub(super) fn timed<T>(facts: Option<&ParkedFacts<'_>>, step: impl FnOnce() -> T) -> T {
    match facts {
        Some(facts) => facts.stats.timed_step(step),
        None => step(),
    }
}

/// [`timed`], recording the row the step produced — the one counted-step
/// wrap every producer shares, the generator spine and the completing and
/// mapped streams alike.
pub(super) fn counted(
    facts: Option<&ParkedFacts<'_>>,
    step: impl FnOnce() -> Result<Option<Row>>,
) -> Result<Option<Row>> {
    let out = timed(facts, step);
    if let (Some(facts), Ok(Some(row))) = (facts, out.as_ref()) {
        facts.note_row(row);
    }
    out
}

/// A streamed generator's PROFILE facts: the statistics its generator
/// filled and the PROFILE record its facts are reported at. The stream
/// owns them; a shared handle keeps them reachable after the stream is
/// consumed, so the projection can exclude the generator's time from its
/// own record.
pub(super) struct ParkedFacts<'a> {
    stats: StreamedStats,
    record: ParkedRecord<'a>,
    /// Reported once: the stream reports at drain, stop or error, and the
    /// consumer's close reports again only to read the time it excludes.
    reported: Cell<bool>,
}

impl<'a> ParkedFacts<'a> {
    /// A stream's own facts: fresh stats beside its PROFILE record,
    /// reported once. `None` for a stream with no record: the one spelling
    /// of "this stream reports nothing", so the constructors store the
    /// answer directly and `facts.is_some()` states "this stream has a
    /// clause record".
    pub(super) fn new(record: Option<ParkedRecord<'a>>) -> Option<Rc<Self>> {
        record.map(|record| {
            Rc::new(Self {
                stats: StreamedStats::default(),
                record,
                reported: Cell::new(false),
            })
        })
    }

    /// Record one row the stream produced.
    pub(super) fn note_row(&self, row: &Row) {
        self.stats.note_row(row);
    }

    /// Report the generator's own clause record, once.
    pub(super) fn report(&self) {
        if self.reported.replace(true) {
            return;
        }
        record_streamed_clause(&self.record, &self.stats);
    }
}

/// Close a fused generator after its consumer drained it: the consumer's
/// clock excludes the generator's time, and the clause reports its own.
pub(super) fn finish_parked_feed(
    parked: Option<std::rc::Rc<ParkedFacts<'_>>>,
    tick: Option<&mut ProfileTick<'_>>,
) {
    let Some(parked) = parked else {
        return;
    };
    if let Some(tick) = tick {
        tick.excluded_ns = parked.stats.time_ns.get();
    }
    parked.report();
}

/// Report a streamed generator's PROFILE facts after its consumer drained
/// it: the rows it generated, one row's size as its in-flight memory (it
/// yields one row at a time, so its working set is one row, not the
/// retained total), no expression bytes (no list was built), and the time
/// its generator ran, which the consumer's own record excludes. The
/// record's cell — the `IN TRANSACTIONS` arm's accumulated batch facts
/// (REL8-2047), absent on every other streamed clause — stamps onto the
/// record at this one site.
fn record_streamed_clause(record: &ParkedRecord<'_>, stats: &StreamedStats) {
    let site = &record.site;
    let mut noted = clause_record(
        site,
        record.clause,
        // The generator's own facts are its time alone: it reads no store,
        // builds no expression bytes, walks nothing.
        StageDelta {
            time_ns: stats.time_ns.get(),
            ..StageDelta::default()
        },
        ClauseOutputFacts {
            rows: Some(stats.rows.get()),
            memory_bytes: stats.row_bytes.get(),
            peak_working_set_bytes: 0,
        },
        None,
        None,
    );
    // REL8-2047: the batch facts the arm's loop noted land on its own
    // record — the one clause kind that runs batches, so the stamp has one
    // site, never a parameter every other record constructor passes as
    // zero.
    noted.intx = record.intx_facts();
    site.sink.record_clause(noted);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use relate_core::Value;

    use super::StreamedStats;
    use crate::exec::stream::RowStream;
    use crate::row::Row;

    fn list_row() -> Row {
        let mut row = Row::new();
        row.insert(
            "ts".to_string(),
            Value::List(Arc::new((0..64).map(Value::Int).collect())),
        );
        row
    }

    #[test]
    fn stats_count_every_row_and_measure_the_first() {
        let stats = StreamedStats::default();
        stats.note_row(&list_row());
        stats.note_row(&list_row());
        assert_eq!(stats.rows.get(), 2);
        assert!(stats.row_bytes.get() > 0);
    }

    #[test]
    fn a_stream_without_a_record_carries_no_stats() {
        let mut stream = RowStream::emitting_to_completion(std::iter::once(Ok(list_row())), None);
        assert!(stream.facts().is_none());
        assert_eq!(stream.drain().unwrap().len(), 1);
    }
}
