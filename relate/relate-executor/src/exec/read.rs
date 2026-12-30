//! The read-path statement entries (ADR-0094's pinned admission, ADR-0682's
//! batch consumer): [`execute_read_at`] runs a read-only plan at the
//! caller-pinned timestamp; [`execute_read_streaming_at`] is the same run
//! with the statement's batch consumer attached.

use relate_core::{Error, Result};
use relate_ir::Clause;

use crate::consumer::{replay_rows, BatchFlow, SinkStep, StreamSink};
use crate::graph::QueryStats;
use crate::metrics::PlanMetricsSite;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::dispatch::read_parts::{
    execute_part_read_seeded, execute_part_read_streamed, streamable_part,
};
use super::scope::ExecScope;
use super::{begin_statement_entry, finish_statement, walk_statement, QueryResult, ReadAdmission};
use crate::ctx::PartStrategies;

/// Execute a read-only plan at the caller-pinned timestamp in `admission`
/// without repinning. The caller must keep its `Graph::pin_now()` guard alive
/// through this call so version GC cannot discard rows visible at
/// `snapshot_ts`, and must capture `schema` alongside that pin while
/// serializing with graph publication.
///
/// There is deliberately no graph-only wrapper that acquires both itself: the
/// publication read guard lives on the embedded database's `Shared` state, not
/// on a bare `Graph`, so such a wrapper could not capture the pin and schema
/// atomically. Admission must happen under that guard at the caller.
pub fn execute_read_at(admission: &ReadAdmission<'_>) -> Result<QueryResult> {
    execute_read_inner(admission, None)
}

/// [`execute_read_at`] with the statement's batch consumer attached
/// (ADR-0682): a streaming statement's terminal `RETURN` hands each bounded
/// batch to the sink as it is produced (see [`streamable_part`]); every
/// other read shape runs materialized as ever and its result replays
/// through the same sink — columns once, then bounded batches — before the
/// call returns. Either way the returned [`QueryResult`] carries the
/// statement's columns, stats and effect but no rows: the consumer has
/// them. A consumer answering [`BatchFlow::Stop`](crate::BatchFlow) ends
/// the walk and cancels the statement (`Error::Cancelled`).
///
/// A `PROFILE` statement (a plan-metrics sink on the request) never
/// engages the consumer: its rows land in the result as ever, so the
/// profiled run's answer is unchanged.
pub fn execute_read_streaming_at(
    admission: &ReadAdmission<'_>,
    sink: &mut StreamSink<'_>,
) -> Result<QueryResult> {
    execute_read_inner(admission, Some(sink))
}

fn execute_read_inner(
    admission: &ReadAdmission<'_>,
    sink: Option<&mut StreamSink<'_>>,
) -> Result<QueryResult> {
    let view = ExecGraph::read_at(admission.graph, admission.snapshot_ts)
        .with_schema(admission.schema)
        .with_cancel(admission.cancel)
        .with_ontology_document(admission.ontology_document)
        .with_tx_registry(admission.request.tx_registry);
    // A read view carries no scratch, so the resets are vacuous and this
    // prelude is the declared-name seeding — the same one every write entry
    // takes, never a second spelling of it. The write-attempt fact comes from
    // the same canonical plan walk as every write entry, never a hardcoded "a
    // read cannot write": a mutation operator reaching this route is still an
    // attempt (the read-only scratch refuses to apply it), and a read view
    // applies nothing, so its applied count is the zero the admission starts
    // with. ADR-0395: the freshly constructed view carries a zeroed counter,
    // so the read admission's statement gets its own budget. The cancellation
    // check is the prelude's, in every entry's order — a cancelled statement
    // bails before any row flows, and the view it reset is dropped. The
    // admission's request carries no batch-commit sink (a read commits no
    // batches) and the read view carries no transaction clock, so the prelude
    // reads both absences off the request and the graph it already takes.
    let entry = begin_statement_entry(&view, &admission.request)?;
    let plan = admission.request.plan;
    let params = admission.request.params;
    // One terminal decision, before execution: a PROFILE statement keeps the
    // materialized terminal end to end — its result rows feed the epilogue's
    // plan enrichment — so a consumer stays disengaged and the caller replays
    // the rows itself. Every other attached consumer streams.
    let mut stream = sink.filter(|_| admission.request.plan_metrics.is_none());
    // The open-time decision (ADR-1083): a cached physical plan whose ordered
    // index read cannot open on this view declines to the interpreter before
    // any column or row flows.
    let physical = admission
        .request
        .physical
        .and_then(|phys| phys.open(&view, params).map(|walks| (phys, walks)));
    let mut result = if let Some((phys, walks)) = physical {
        let terminal = match (stream.as_deref_mut(), admission.request.plan_metrics) {
            (Some(s), _) => crate::physical::PhysicalTerminal::Stream(s),
            (None, Some(m)) => crate::physical::PhysicalTerminal::Profile(m),
            (None, None) => crate::physical::PhysicalTerminal::Materialize,
        };
        crate::physical::execute_physical_read(&view, phys, &walks, params, terminal)?
    } else {
        let run_part = |part_clauses: &[Clause],
                        part_seeds: Vec<Row>,
                        part_scope: Option<&ExecScope>,
                        site: Option<PlanMetricsSite<'_>>,
                        strategies: PartStrategies<'_>| {
            execute_part_read_seeded(
                &view,
                part_clauses,
                params,
                part_seeds,
                entry.ctx,
                site,
                part_scope,
                Some(strategies),
            )
        };
        // The one terminal-walk seam: the streamed entry answers only when a
        // consumer is attached and the plan's shape streams (its seed row is
        // a copy — the walk's arm owns the entry's root); every other
        // combination runs the stage walk once, here.
        let streamed = match stream.as_deref_mut() {
            Some(sink) => match streamable_part(plan)? {
                Some(part) => Some(execute_part_read_streamed(
                    &view,
                    part,
                    params,
                    vec![entry.root.clone()],
                    entry.ctx,
                    sink,
                )?),
                None => None,
            },
            None => None,
        };
        match streamed {
            Some(streamed) => streamed,
            None => walk_statement(
                &view,
                plan,
                params,
                vec![entry.root],
                admission.request.plan_metrics,
                &run_part,
            )?,
        }
    };
    result.stats = QueryStats::default();
    let mut result = finish_statement(result, &view, entry.attempted)?;
    if let Some(sink) = stream {
        // A shape that did not stream (or a streamed part whose RETURN input
        // could not take the per-batch form) replays its rows.
        if !sink.engaged() {
            replay_result(sink, &mut result)?;
        }
    }
    Ok(result)
}

/// The materialized terminal's consumer delivery (ADR-0682): a statement
/// whose shape does not stream (a `UNION` fold, a breaker, a catalog
/// command) still answers its consumer — the columns once, then the result
/// rows in bounded batches — and the result keeps no second copy. A
/// consumer answering `Stop` cancels the finished statement, the same
/// answer the streaming terminal gives.
fn replay_result(sink: &mut StreamSink<'_>, result: &mut QueryResult) -> Result<()> {
    sink.columns(&result.columns)?;
    let rows = std::mem::take(&mut result.rows);
    let _ = replay_rows(rows, |batch| match sink.batch_step(batch)? {
        SinkStep::Continue => Ok(BatchFlow::Continue),
        SinkStep::CapReached => Ok(BatchFlow::Stop),
        SinkStep::Cancelled => Err(Error::cancelled()),
    })?;
    Ok(())
}
