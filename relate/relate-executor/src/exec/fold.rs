//! The push-mode row-consumer contract: [`RowFold`], the fold a streaming
//! consumer offers a clause's rows, and [`fold_rows`], its driver — the
//! morsel-chunk / dense-skip / container / page-budget protocol the exec
//! tree's stream consumers implement. Split out of the pattern_policies
//! directory's reduce member (REL8-4008): it is the row-output seam
//! beside `exec/sink.rs`, not the reduce tail's own subject.

use relate_core::Result;

use crate::exec::order_basis::OrderBasis;

use crate::overlay::ExecGraph;
use crate::row::Row;

/// A consumer that takes a `MATCH`'s finished rows one at a time instead of
/// the clause collecting them. Object-safe so [`MatchReduce`] carries it
/// without naming the aggregation's lifetime.
pub(crate) trait RowFold {
    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()>;

    /// The order in which this consumer's answer can stop reading early
    /// (a top-k window's first key or an extremum aggregate's id direction),
    /// when a candidate stream of that order exists — the static half of
    /// [`Self::order_saturated`]. A clause that is one bare node scan binding
    /// the basis variable hands such a consumer to the walker, whose
    /// start-node loop can stop once [`Self::order_saturated`] holds, instead
    /// of to a rung that builds a row for every candidate first.
    fn window_basis(&self) -> Option<OrderBasis> {
        None
    }

    /// Whether this consumer needs no further rows from a stream arriving in
    /// [`Self::window_basis`]'s order (a full top-k window, or an extremum
    /// aggregate after its first visible row). The walk's start-node loop
    /// reads it to stop scanning (`ScanCaps::order_saturated`); the default
    /// never stops it.
    fn order_saturated(&self) -> bool {
        false
    }

    /// Remaining rows needed before [`Self::page_full`] can become `true`, or
    /// `None` when the consumer has no early-stop page bound (an aggregation,
    /// an ordered top-k window, a count-only sink, or an unbounded collector).
    /// This is the single page-budget method implementations override;
    /// [`Self::page_full`] derives from it (`== Some(0)`).
    fn page_bound(&self) -> Option<usize> {
        None
    }

    /// Whether this consumer is a pass-through `Page` or bounded collector
    /// whose `LIMIT` is spent and needs no more rows from the producer.
    /// Derived from [`Self::page_bound`].
    fn page_full(&self) -> bool {
        self.page_bound() == Some(0)
    }

    /// Consume up to `available` leading `SKIP` slots in O(1) when an
    /// unfiltered, guaranteed-dense id-ordered producer jumps ahead of the
    /// stream. Returns the number of rows jumped (default 0).
    fn dense_skip_budget(&self) -> usize {
        0
    }

    fn claim_dense_skip(&self, _available: usize) -> usize {
        0
    }

    /// Consume one [`MorselChunk`] directly without materializing a `Row` for
    /// every candidate (e.g. key-first top-k over a morsel pipeline). Returns
    /// `Ok(true)` when the chunk was consumed, `Ok(false)` to fall back to
    /// per-row [`Self::offer`].
    fn offer_morsel_chunk(
        &self,
        _ctx: crate::ctx::ExecCtx<'_>,
        _chain: &super::kernels::matcher::Chain<'_>,
        _chunk: &super::morsel_pipeline::MorselChunk,
        _columns: &[(String, super::morsel_agg_types::VarSlot)],
        _carry_scope: bool,
    ) -> Result<bool> {
        Ok(false)
    }

    /// A finished container a rung built (the batch chain, the contracted
    /// kernels) offered whole. The default folds it row by row via
    /// [`fold_rows`], uncharged (an aggregation keeps its historical answer:
    /// the container is consumed at once); a consumer that buffers the rows
    /// onward charges the container against the expression cap first, so a
    /// kernel-built container is refused at the cap exactly as the held path
    /// refused it. Folding stops early as soon as [`Self::page_full`] holds,
    /// dropping any unoffered trailing rows in `rows`.
    fn offer_container(&self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<()> {
        fold_rows(self, graph, rows)
    }
}

/// Offer `rows` into `fold` in order, stopping as soon as `fold.page_full()`
/// holds. The one canonical batch-to-fold loop shared by stages, rungs, and
/// deferred frontier replay.
pub(crate) fn fold_rows<F: RowFold + ?Sized>(
    fold: &F,
    graph: &ExecGraph<'_>,
    rows: Vec<Row>,
) -> Result<()> {
    for row in rows {
        if fold.page_full() {
            break;
        }
        fold.offer(graph, row)?;
    }
    Ok(())
}
