//! Parallel seed-partitioned GPM pure-count fold (ADR-0791).
//!
//! Answers ungrouped pure-count projections (`count(*)` / `count(node_var)`)
//! over a single selector-free GPM pattern (such as unbounded VLP
//! `MATCH (c:Comment)-[:R*]->(a:Comment) WHERE ... RETURN count(*)`) by
//! partitioning start-node [`GpmState`] chunks across read-only MVCC workers
//! via [`crate::exec::parallel::run_chunks_parallel`], folding each worker's
//! complete states directly into a local `u128` counter with zero intermediate
//! row accumulation (ADR-0555).

use std::cell::Cell;
use std::collections::BTreeMap;

use relate_core::tokens::CHARGE_QUANTUM_BYTES;
use relate_core::{Error, Result, Value};
use relate_ir::{Expr, MatchMode, NodePattern, PathPattern, PatternElement};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::predicate_holds;
use crate::exec::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn};
use crate::exec::catalog::count_value;
use crate::exec::parallel;
use crate::exec::parallel_budget;
use crate::exec::pushdown::{flatten_and_owned, match_scope, Residual};
use crate::exec::shortcut_common::is_node_count;
use crate::overlay::ExecGraph;
use crate::row::Row;
use crate::UsedSet;

use super::{
    complete_state, gpm_start_nodes, reject_static_common_end_nodes, GpmFilters, GpmState,
    MiddleStart, WalkMachine, WalkState,
};

/// Matched prefixes of a middle start held at once: enough to be worth
/// sharing across threads, and a bound on memory whatever the known node's
/// degree. Small under test, so a test crosses a batch boundary.
const MIDDLE_START_BATCH: usize = if cfg!(test) { 64 } else { 16 * 1024 };

/// Add one part's walk count to the running total.
fn add_tally(total: &mut u128, part: u128) -> Result<()> {
    *total = total
        .checked_add(part)
        .ok_or_else(|| Error::execution("count overflow"))?;
    Ok(())
}

fn guaranteed_node_vars(path: &PathPattern) -> Vec<&SmallName> {
    path.elements
        .iter()
        .filter_map(|elem| match elem {
            PatternElement::Node(np) => np.variable.as_ref(),
            _ => None,
        })
        .collect()
}

fn all_items_pure_count(output: &FoldOutput<'_>, path: &PathPattern) -> bool {
    let bound_nodes = guaranteed_node_vars(path);
    output.items.iter().all(|item| {
        matches!(item.expr, Expr::CountStar)
            || bound_nodes.iter().any(|var| is_node_count(&item.expr, var))
    })
}

fn finish_gpm_count(
    graph: &ExecGraph<'_>,
    output: &FoldOutput<'_>,
    total: u128,
) -> Result<FoldedReturn> {
    let total_u64 = u64::try_from(total).map_err(|_| Error::execution("count overflow"))?;
    let val = count_value(total_u64);
    let mut row = Row::new();
    for (idx, item) in output.items.iter().enumerate() {
        row.insert(item.output_name(idx), val.clone());
    }
    // The counted walks are the rows the head `MATCH` matched (#1580).
    Ok(finish_folded_rows(graph, output, vec![row])?.matched(total_u64))
}

/// Walk every state `run_states` hands on, from the element at `start`,
/// under a single [`WalkState`], tallying every complete state that passes
/// `complete_state` and every `MATCH`-level `WHERE` conjunct into a local `u128`
/// counter.
#[allow(clippy::too_many_arguments)]
fn count_gpm_states(
    ctx: ExecCtx<'_>,
    path: &PathPattern,
    entering: &Row,
    match_mode: MatchMode,
    conjuncts: &[Expr],
    residual: &Residual<'_>,
    filters: &GpmFilters<'_>,
    start: usize,
    run_states: impl FnOnce(&mut dyn FnMut(GpmState) -> Result<()>) -> Result<()>,
) -> Result<u128> {
    let walk_state = WalkState::new(path, entering, match_mode, residual);
    let halt = Cell::new(false);
    let gctx = walk_state.gctx(ctx, &halt);
    let mut tally = 0u128;
    let mut sink = |mut state: GpmState| -> Result<()> {
        if !complete_state(&gctx, path, &mut state)? {
            return Ok(());
        }
        for conj in conjuncts {
            if !predicate_holds(ctx.graph, &state.row, conj, ctx.params)? {
                return Ok(());
            }
        }
        tally = tally
            .checked_add(1)
            .ok_or_else(|| Error::execution("count overflow"))?;
        Ok(())
    };
    crate::ctx::phase_walk(|| {
        let mut machine = WalkMachine::new(&gctx, filters, &mut sink);
        run_states(&mut |state| {
            ctx.graph.cancel_tick()?;
            machine.run(start, state)
        })
    })?;
    Ok(tally)
}

/// Try to answer a single-pattern GPM ungrouped pure-count `MATCH` in parallel
/// by partitioning start-node [`GpmState`] chunks across read-only MVCC workers.
///
/// Declines (`Ok(None)`) when:
/// - parallel execution is unavailable (`query_threads <= 1`, pending writes,
///   nested worker, or `wasm32`),
/// - `rows` is not a single driving row,
/// - `patterns` is not a single selector-free non-shortest GPM pattern, or
/// - any projection item is not `count(*)` or `count(<top-level node var>)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_fold_gpm_parallel_count(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    match_mode: MatchMode,
    output: &FoldOutput<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<FoldedReturn>> {
    if !parallel::can_run_parallel(graph) {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    let [path] = patterns else {
        return Ok(None);
    };
    if !path.needs_gpm()
        || path.selector.is_some()
        || path.is_shortest_path_function
        || path.elements.is_empty()
    {
        return Ok(None);
    }
    if !all_items_pure_count(output, path) {
        return Ok(None);
    }

    let anonymous = NodePattern::anonymous();
    let (start, first) = match path.elements.first() {
        Some(PatternElement::Node(node)) => (1, node),
        _ => (0, &anonymous),
    };
    let configured = graph.query_threads();
    let est_seeds = usize::try_from(parallel_budget::seed_node_count(graph.base(), first))
        .unwrap_or(usize::MAX);
    if parallel_budget::gpm_seed_budget(est_seeds)
        .decide(est_seeds, configured)
        .is_none()
    {
        return Ok(None);
    }

    reject_static_common_end_nodes(path)?;
    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    let scope = match_scope(graph, entering, patterns);
    let residual = Residual::complete(&conjuncts, &scope);

    let exec_ctx = ExecCtx::new(graph, params);
    let filters = GpmFilters::resolve(graph, path);
    let used = UsedSet::default();
    // Count the walks of a list of matched starts, shared across the query
    // threads when there is enough work.
    let count_from = |start: usize, states: &[GpmState]| -> Result<u128> {
        let shared = parallel::run_chunks_parallel(
            exec_ctx,
            states,
            parallel_budget::gpm_seed_budget(states.len()),
            CHARGE_QUANTUM_BYTES,
            0u128,
            |worker_ctx, source| {
                let worker_filters = GpmFilters::resolve(worker_ctx.graph, path);
                count_gpm_states(
                    worker_ctx,
                    path,
                    entering,
                    match_mode,
                    &conjuncts,
                    &residual,
                    &worker_filters,
                    start,
                    |walk| {
                        source.for_each_chunk(worker_ctx.graph, |chunk| {
                            chunk.iter().try_for_each(|state| walk(state.clone()))
                        })
                    },
                )
            },
            add_tally,
        )?;
        if let Some(total) = shared {
            return Ok(total);
        }
        count_gpm_states(
            exec_ctx,
            path,
            entering,
            match_mode,
            &conjuncts,
            &residual,
            &filters,
            start,
            |walk| states.iter().try_for_each(|state| walk(state.clone())),
        )
    };

    let total = match MiddleStart::choose(graph, path, &filters, entering, params, &residual) {
        // A cheaper known node behind a fixed prefix: its matched prefixes
        // are the starts, shared out a bounded batch at a time, since one
        // node can have any number of them.
        Some(middle) => {
            let walk_state = WalkState::new(path, entering, match_mode, &residual);
            let halt = Cell::new(false);
            let gctx = walk_state.gctx(exec_ctx, &halt);
            let start = middle.continue_at();
            let mut total = 0u128;
            let mut batch: Vec<GpmState> = Vec::new();
            crate::ctx::phase_walk(|| {
                middle.for_each_state(&gctx, &residual, entering, &used, &mut |state| {
                    batch.push(state);
                    if batch.len() == MIDDLE_START_BATCH {
                        add_tally(&mut total, count_from(start, &batch)?)?;
                        batch.clear();
                    }
                    Ok(())
                })
            })?;
            add_tally(&mut total, count_from(start, &batch)?)?;
            total
        }
        None => {
            let states = gpm_start_nodes(
                graph,
                first,
                entering,
                &used,
                params,
                &residual,
                path.elements.len() <= start,
            )?;
            count_from(start, &states)?
        }
    };

    Ok(Some(finish_gpm_count(graph, output, total)?))
}

#[cfg(test)]
mod tests {
    use crate::exec::parallel_budget::with_min_parallel_work_units;
    use crate::exec::test_support::{exec_autocommit, profiled, record_for};
    use crate::graph::Graph;

    /// The parallel GPM count reports the walks it counted as the head
    /// `MATCH`'s rows, not the one folded count row (#1580): a path graph of
    /// 300 nodes has 299 + 298 walks of one or two hops.
    #[test]
    fn the_parallel_walk_count_reports_the_matched_rows() {
        let g = Graph::default();
        exec_autocommit(&g, "UNWIND range(1, 300) AS i CREATE (:P {id: i})").unwrap();
        exec_autocommit(
            &g,
            "MATCH (a:P), (b:P) WHERE b.id = a.id + 1 CREATE (a)-[:F]->(b)",
        )
        .unwrap();
        for query in [
            "MATCH (a:P)-[:F*1..2]->(b:P) RETURN count(*) AS n",
            "MATCH (a:P)((x)-[:F]->(y)){1,2}(b:P) RETURN count(*) AS n",
        ] {
            let records = with_min_parallel_work_units(1, || {
                relate_core::with_query_threads(4, || profiled(&g, query))
            });
            assert_eq!(
                record_for(&records, 0).rows,
                Some(597),
                "the MATCH reports the walks it counted: {query}"
            );
            assert_eq!(record_for(&records, 1).rows, Some(1), "{query}");
        }
    }

    /// A middle start counts the same walks on one thread and on several,
    /// with one hub whose prefixes fill several batches and with many
    /// middle nodes, and with no match at all.
    #[test]
    fn a_middle_start_counts_the_same_on_every_thread_count() {
        let g = Graph::default();
        for statement in [
            "CREATE INDEX hub_id FOR (h:Hub) ON (h.id)",
            "UNWIND range(1, 1000) AS i CREATE (:P {id: i})",
            "UNWIND range(1, 40) AS i CREATE (:Hub {id: i})-[:OUT]->(:Leaf)-[:OUT]->(:Leaf)",
            "MATCH (p:P), (h:Hub) WHERE p.id <= 300 AND h.id = 1 CREATE (p)-[:IN]->(h)",
            "MATCH (p:P), (h:Hub) WHERE p.id > 300 AND p.id <= 400 AND h.id = p.id % 39 + 2 CREATE (p)-[:IN]->(h)",
        ] {
            exec_autocommit(&g, statement).unwrap();
        }
        for (query, want) in [
            ("MATCH (p:P)-[:IN]->(h:Hub {id: 1})-[:OUT*1..2]->(l) RETURN count(*) AS n", 600),
            ("MATCH (p:P)-[:IN]->(h:Hub)-[:OUT*1..2]->(l) RETURN count(*) AS n", 800),
            ("MATCH (p:P)-[:IN]->(h:Hub {id: 1})-[:OUT*1..2]->(l) WHERE p.id > 290 RETURN count(*) AS n", 20),
            ("MATCH (p:P)-[:IN]->(h:Hub {id: 99})-[:OUT*1..2]->(l) RETURN count(*) AS n", 0),
        ] {
            for threads in [1, 4] {
                let records = with_min_parallel_work_units(1, || {
                    relate_core::with_query_threads(threads, || profiled(&g, query))
                });
                let head = record_for(&records, 0);
                assert_eq!(head.rows, Some(want), "{threads} threads: {query}");
                assert_eq!(
                    head.start.map(|start| start.element),
                    Some(1),
                    "{threads} threads start in the middle: {query}"
                );
            }
        }
    }
}
