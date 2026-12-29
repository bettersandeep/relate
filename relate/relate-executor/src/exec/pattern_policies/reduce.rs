//! The reduce tail: what a row that passed a match's checks becomes —
//! the tail-as-one-state-model [`MatchTail`], the reduce spec bundle
//! [`MatchReduce`], the per-row [`reduce_row`] tail every complete
//! candidate runs (the reduce's deferred inline predicates, its WHERE,
//! then its projection), its sink [`ReduceSink`], the stream fold
//! [`RowFold`] and its driver [`fold_rows`], and the matched-rows payload
//! [`Matched`] they produce. The pattern_policies directory's reduce
//! member (REL8-4008: split out of the policy home, whose budget the
//! reduce machinery dominated).

use crate::UsedSet;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use crate::eval::candidate_passes;
use crate::exec::order_basis::OrderBasis;
use crate::overlay::ExecGraph;
use crate::row::Row;
use relate_core::{Result, Value};
use relate_ir::{Expr, PathPattern};

use super::super::aggregate::Aggregation;
use super::super::fold::RowFold;
use super::super::match_cap::MatchCap;
use super::super::ordered_source::is_window_scan_of;
use super::super::sink::{finish_match_row, SinkProjection};

/// What a row that passed the reduce's checks becomes.
#[derive(Clone, Copy)]
pub(crate) enum ReduceSink<'a> {
    /// The filter-only reduce `match_clause` builds when a cap rides a
    /// `WHERE`-bearing walk without a sink projection (LABS-853): the
    /// clause filter runs once, in the sink, ahead of the cap's count.
    Filter,
    /// The projected row is stored.
    Project(&'a SinkProjection<'a>),
    /// The streamed-aggregation sink: the raw row is offered to the fold
    /// and not returned, so the clause collects nothing.
    Fold(&'a dyn RowFold),
}

impl<'a> ReduceSink<'a> {
    /// The sink a clause's projection and fold select; a fold excludes a
    /// projection (the consumer folds the raw row).
    pub(crate) fn select(
        projection: Option<&'a SinkProjection<'a>>,
        fold: Option<&'a dyn RowFold>,
    ) -> Self {
        match (fold, projection) {
            (Some(fold), _) => Self::Fold(fold),
            (None, Some(projection)) => Self::Project(projection),
            (None, None) => Self::Filter,
        }
    }

    /// Whether this sink takes rows irrevocably: a fold consumes each raw
    /// row and returns nothing, so a consumer that could still hand rows
    /// back — a later run's decline, the walker's re-offer — must park
    /// them instead of emitting. Derived from [`Self::fold`], the one
    /// extraction of the `Fold` payload.
    pub(crate) fn irrevocable(&self) -> bool {
        self.fold().is_some()
    }

    /// The folding sink this reduce ends in, if any — the one extraction
    /// of the `Fold` payload, [`Self::irrevocable`] and
    /// [`MatchReduce::fold`] derived through it.
    pub(crate) fn fold(&self) -> Option<&'a dyn RowFold> {
        match self {
            Self::Fold(fold) => Some(*fold),
            Self::Filter | Self::Project(_) => None,
        }
    }
}

/// What the last pattern of a `MATCH` evaluates before a row is stored
/// — the plain spec bundle `reduce_row` reads (moved from `expand`, the
/// home every consumer already reaches).
#[derive(Clone, Copy)]
pub(crate) struct MatchReduce<'a> {
    pub sink: ReduceSink<'a>,
    pub patterns: &'a [PathPattern],
    pub where_clause: Option<&'a Expr>,
    pub params: &'a BTreeMap<String, Value>,
    /// The clause walks exactly one input row, so its one pattern's
    /// start-node scan is the clause's whole stream — the fact that lets an
    /// ordered window stop that scan ([`MatchTail::window_basis`]). The
    /// pattern-shape half of the question is answered there from
    /// `patterns` and `where_clause`.
    pub single_input: bool,
}

impl<'a> MatchReduce<'a> {
    /// The folding sink attached to this reduce, if any.
    pub(crate) fn fold(&self) -> Option<&'a dyn RowFold> {
        self.sink.fold()
    }

    /// Split a folding reduce into its [`RowFold`] and a [`ReduceSink::Filter`]
    /// copy so callers that buffer rows before committing to a fold can still
    /// run the same inline/`WHERE` filter inside the loop. Returns `None` for
    /// non-folding sinks (`Filter`, `Project`) so a sink projection is never
    /// silently dropped.
    pub(crate) fn defer_fold(&self) -> Option<(&'a dyn RowFold, Self)> {
        let fold = self.fold()?;
        Some((
            fold,
            Self {
                sink: ReduceSink::Filter,
                ..*self
            },
        ))
    }
}

/// The `MATCH` output folded into an [`Aggregation`] as it is emitted, with
/// the count of rows it took (the clause's PROFILE row count).
pub(crate) struct MatchFold<'a> {
    aggregation: RefCell<Aggregation<'a>>,
    basis: Option<OrderBasis>,
    offered: Cell<u64>,
}

impl<'a> MatchFold<'a> {
    pub(crate) fn new(aggregation: Aggregation<'a>) -> Self {
        let basis = (aggregation.is_ungrouped() && !aggregation.has_subclause_aggregates())
            .then(|| crate::exec::order_basis::single_id_extremum(aggregation.items()))
            .flatten();
        Self {
            aggregation: RefCell::new(aggregation),
            basis,
            offered: Cell::new(0),
        }
    }

    /// The aggregation holding every offered row, and how many there were.
    pub(crate) fn into_parts(self) -> (Aggregation<'a>, u64) {
        (self.aggregation.into_inner(), self.offered.get())
    }
}

impl RowFold for MatchFold<'_> {
    fn window_basis(&self) -> Option<OrderBasis> {
        self.basis.clone()
    }

    fn order_saturated(&self) -> bool {
        self.basis.is_some() && self.offered.get() > 0
    }

    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.offered.set(self.offered.get() + 1);
        self.aggregation.borrow_mut().offer(graph, row)
    }
}

/// The matched-rows payload: each surviving row with its used-rel set
/// (the relationship-uniqueness carrier). The one name for this shape,
/// shared by the walk's sinks, the hub join's side bindings, and the
/// shortest-route matcher (LABS-348: it had three private spellings).
pub(crate) type Matched = Vec<(Row, UsedSet)>;

/// The reduce tail as one state model — the reduce bundle
/// ([`MatchReduce`], the checks and projection `reduce_row` runs) and the
/// used-rel carry decision as ONE variant pair, not two independent
/// facts that must stay hand-in-sync: an intermediate pattern (or a
/// plain side, or a probe route) carries its used-set forward and never
/// reduces ([`MatchTail::Carry`]); the last pattern finishes its rows —
/// running the reduce when the clause sink projects here
/// ([`MatchTail::Finish`] with `Some`), dropping the used-set otherwise
/// (`Finish` with `None`). The dead combination — a reduce that also
/// carries — is unrepresentable, and the carry decision has the one
/// [`MatchTail::store_row`] spelling: every consumer routes through it
/// (the classic collector's fused step, the GPM Cap arm, and
/// the materializing sink's whole-set arm). Built where its values are
/// decided — `match_paths`'s last-pattern arm and the plain-side
/// enumeration (match_clause.rs) and `exists_probe::seek`'s probe
/// dispatch — and threaded from there through `match_one_path`'s fork
/// into both engines: the GPM chain (`match_gpm_path`, `mount_rider`,
/// the emit pipeline's Cap arm and the materializing sink) and
/// the classic walk's `CollectSink`. The rider never rides in it: the
/// rider is a separate vocabulary (a cap or a probe, `rider::Rider`)
/// alongside the tail, not a member of it — bundling them would be one
/// struct carrying two independent facts (the parallel-state rule).
#[derive(Clone, Copy)]
pub(crate) enum MatchTail<'a> {
    /// An intermediate pattern's tail: keep the used-set (the next
    /// pattern's uniqueness carrier), no reduce. Also the tail a probe
    /// route carries (`exists_probe::seek`): a probe answers a verdict
    /// through its halt cell, never projects, and no probe consumer
    /// reads the tail — `Carry` is that named fact, the honest spelling
    /// of the probe's tailless ride.
    Carry,
    /// An intermediate shortest-path pattern's tail: the walk starts from
    /// an empty used-set and its result rows carry none — the caller
    /// restores the entering row's set over every returned row, so the
    /// set is never built per row only to be overwritten. No reduce, like
    /// [`MatchTail::Carry`].
    Restore,
    /// The last pattern's tail: the used-set is dropped (finished rows
    /// do not carry it) and the reduce runs when the clause sink
    /// projects here.
    Finish { reduce: Option<&'a MatchReduce<'a>> },
}

impl MatchTail<'_> {
    /// The reduce of a finish tail, if it carries one — the one projection
    /// every `Finish { reduce: … }` reader spells through.
    pub(crate) fn reduce(&self) -> Option<&MatchReduce<'_>> {
        match self {
            MatchTail::Finish { reduce } => reduce.as_deref(),
            MatchTail::Carry | MatchTail::Restore => None,
        }
    }

    /// Whether this tail's reduce sink takes rows irrevocably (a streamed
    /// aggregation fold that consumes each row without materializing it).
    pub(crate) fn is_irrevocable_fold(&self) -> bool {
        self.reduce()
            .is_some_and(|reduce| reduce.sink.irrevocable())
    }

    /// The reduce and fold of a clause whose one pattern's start-node scan is
    /// its whole stream: the part of the early-stop question that is cheap.
    fn single_input_fold(&self) -> Option<(&MatchReduce<'_>, &dyn RowFold)> {
        let reduce = self.reduce()?;
        reduce
            .single_input
            .then(|| reduce.fold().map(|fold| (reduce, fold)))
            .flatten()
    }

    pub(crate) fn page_full(&self) -> bool {
        self.reduce()
            .is_some_and(|reduce| reduce.fold().is_some_and(RowFold::page_full))
    }

    /// Whether this tail's consumer is satisfied and the walk should halt:
    /// either the clause's own cap is full or its folding sink's page is full.
    pub(crate) fn halted(&self, cap: Option<&MatchCap<'_>>) -> bool {
        cap.is_some_and(MatchCap::full) || self.page_full()
    }

    /// Single-input, single-pattern folding sink attached to this tail, if any.
    /// Multi-pattern clauses (`MATCH (c), (a)-[r]->(b)`) fan out across later
    /// patterns, so a single pattern's candidate loop may not stop on window
    /// saturation or claim an O(1) dense `SKIP` jump.
    pub(crate) fn fold(&self) -> Option<&dyn RowFold> {
        self.single_input_fold()
            .and_then(|(reduce, fold)| (reduce.patterns.len() == 1).then_some(fold))
    }

    /// The order of the clause's top-k window, when its start-node scan may
    /// stop early.
    pub(crate) fn window_basis(&self) -> Option<OrderBasis> {
        let (reduce, fold) = self.single_input_fold()?;
        fold.window_basis().filter(|basis| {
            is_window_scan_of(reduce.patterns, reduce.where_clause, basis, reduce.params)
        })
    }

    /// One accepted row into a collector's output — the shared back half
    /// of both cap arms (`CollectSink::offer` for the classic walk, the
    /// GPM `Cap` arm) and the one spelling of the carry decision every
    /// consumer routes through (whole row sets too: the materializing sink's
    /// arms): a carry tail keeps the set, built lazily so the drop arm
    /// never pays for it; a finish tail drops it and the closure never
    /// runs, storing an empty set (`UsedSet::default()`, which allocates
    /// nothing) instead. The halves that differ stay with their arms:
    /// the classic collector meters workspace bytes around this store,
    /// the GPM arm sets the walk's halt cell after it.
    pub(crate) fn store_row(&self, row: Row, set: impl FnOnce() -> UsedSet, out: &mut Matched) {
        out.push((
            row,
            match self {
                MatchTail::Carry => set(),
                MatchTail::Finish { .. } | MatchTail::Restore => UsedSet::default(),
            },
        ));
    }

    /// One complete row through the fused tail step — the one spelling
    /// of the pipeline both engines' collectors read (`CollectSink::offer`
    /// for the classic walk, the GPM `Cap` arm for the GPM walk) and the
    /// GPM materializing tail's whole-set loop reads row by row
    /// (the collecting sink's, cap `None`), so the ordering policy and its
    /// rationale live in one place: the reduce's
    /// checks and projection (`reduce_row`), the cap's count on the
    /// pre-projection row the checks accepted (a Distinct cap evaluates
    /// its RETURN items on the counted row, so the counted row is the
    /// pre-projection one by contract; a row-limit cap riding a
    /// `WHERE`-bearing walk counts behind a filter-only reduce, so a row
    /// the clause filter drops never moves it; a no-reduce tail accepts
    /// every row, so its count runs before the row moves), then
    /// the row to store — the projected row under a reduce, the row
    /// itself (moved, never cloned) without one. `Ok(None)` rejects: the
    /// row failed the tail's checks and the cap never counted it.
    pub(crate) fn finish_row(
        &self,
        graph: &ExecGraph<'_>,
        row: Row,
        cap: Option<&mut MatchCap<'_>>,
    ) -> Result<Option<Row>> {
        // the one spelling of the count, at its one load-bearing
        // position per arm
        let count = |cap: Option<&mut MatchCap<'_>>, row: &Row| -> Result<()> {
            if let Some(cap) = cap {
                cap.offer(graph, row)?;
            }
            Ok(())
        };
        // The cap fact decides the arm once: a capped folding tail counts
        // the pre-projection row the checks accepted (a Distinct cap
        // evaluates its RETURN items on the counted row, so the counted
        // row is the pre-projection one by contract), an uncapped one is
        // the bare reduce, and a reduce-less tail accepts every row, so
        // its count runs before the row moves.
        match (self.reduce(), cap.is_some()) {
            (Some(reduce), true) => {
                let counted = row.clone();
                let Some(stored) = reduce_row(graph, row, Some(reduce))? else {
                    return Ok(None);
                };
                count(cap, &counted)?;
                Ok(Some(stored))
            }
            (Some(reduce), false) => reduce_row(graph, row, Some(reduce)),
            (None, _) => {
                count(cap, &row)?;
                Ok(Some(row))
            }
        }
    }
}

/// The per-row reduce tail every complete candidate runs, in the order
/// the materializing path applies it: the reduce's deferred inline
/// predicates, then its WHERE, then the projection. `None` rejects the
/// row; `Some` returns the row to keep — the projected row under a
/// reduce, the row itself without one (a pass-through clone, cheap:
/// every `Value` payload is `Arc`-shared). The one spelling of this
/// tail: the collecting sink loops it, the cap rider's Cap
/// arm (exec/gpm/emit.rs) calls it, the walk's own sink
/// `CollectSink::offer` (exec/expand.rs) fuses its offered rows through
/// it — its cap's count reading the pre-projection row after the tail
/// accepted it — and the frontier family's rider wiring
/// (exec/kernels/frontier_run.rs, ADR-0478) runs its emitted rows
/// through it — so a rider-emitted row is the row the materialized walk
/// would emit by construction, not by hand-maintained copies agreeing.
pub(crate) fn reduce_row(
    graph: &ExecGraph<'_>,
    row: Row,
    reduce: Option<&MatchReduce<'_>>,
) -> Result<Option<Row>> {
    let Some(reduce) = reduce else {
        return Ok(Some(row));
    };
    // the one filter policy — the same candidate_passes the walk's sink
    // and the ordinary MATCH projection consult
    if !candidate_passes(
        graph,
        reduce.patterns,
        reduce.where_clause,
        &row,
        reduce.params,
    )? {
        return Ok(None);
    }
    match reduce.sink {
        ReduceSink::Fold(fold) => {
            fold.offer(graph, row)?;
            Ok(None)
        }
        ReduceSink::Filter => Ok(Some(row)),
        ReduceSink::Project(projection) => Ok(Some(finish_match_row(
            graph,
            &row,
            projection,
            reduce.params,
        )?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_row_carries_a_carry_tails_set() {
        let mut out: Matched = Vec::new();
        MatchTail::Carry.store_row(Row::new(), || UsedSet::from_iter([1, 2]), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, UsedSet::from_iter([1, 2]));
    }

    #[test]
    fn store_row_drops_a_finish_tails_set() {
        // LABS-822: a finish tail drops whatever the producer would
        // carry — the closure never runs and the stored set is empty.
        let mut out: Matched = Vec::new();
        MatchTail::Finish { reduce: None }.store_row(
            Row::new(),
            || UsedSet::from_iter([1, 2]),
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert!(out[0].1.is_empty());
    }

    #[test]
    fn store_row_leaves_a_restore_tails_set_to_the_caller() {
        // The caller restores the entering row's set over every row, so
        // the producer's closure never runs and the stored set is empty.
        let mut out: Matched = Vec::new();
        MatchTail::Restore.store_row(Row::new(), || UsedSet::from_iter([1, 2]), &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].1.is_empty());
    }
}
