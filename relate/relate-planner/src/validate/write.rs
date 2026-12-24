//! The 42I25 write-classification family: the per-clause answer
//! ([`first_write_by`]), its unbatched refinement
//! ([`first_unbatched_write`]), and the walk-owned facts the
//! composition rule threads — [`WriteHistory`] (the chain's accumulated
//! fact) and [`ClausePosition`] (one clause's position and the history
//! reaching it). Split from the clause-validation walk so the family has
//! one home beside the classification it refines.

use std::ops::ControlFlow;

use relate_core::{Error, ErrorKind, HasSpan, Result, Span};
use relate_ir::{Clause, ClauseVisitor, Query, WalkDescent};

/// Whether the enclosing validation walk has already run the full-tree
/// subquery-expression write sweep (`query_contains_write`) over an outer
/// `EXISTS`/`COUNT`/`COLLECT` body. Threading this state keeps nested
/// expression subqueries linear instead of re-walking every descendant body
/// per nesting level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubqueryWriteGate {
    /// Outside any expression subquery: the next subquery expression must
    /// run the full-tree write sweep over its body.
    Pending,
    /// Already inside a validated expression subquery whose entire subtree
    /// passed the write sweep: nested subquery expressions only need the
    /// O(1)-per-level `FINISH` check.
    Verified,
}

/// The subquery-expression admission's two refusal message bodies —
/// private to this battery: it is their only raiser (one home, one
/// spelling), and the rendered text is pinned contract (ADR-0003's
/// message immutability rule).
const FINISH_IN_SUBQUERY_EXPRESSION_MESSAGE: &str =
    "FINISH is not allowed in a subquery expression";
const WRITES_IN_SUBQUERY_EXPRESSION_MESSAGE: &str =
    "writes are not allowed in subquery expressions";

/// The first unbatched write clause encountered in source order, carrying its
/// canonical Cypher keyword and optional source span for 42I25 diagnostics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteSite {
    clause: &'static str,
    span: Option<Span>,
}

impl WriteSite {
    /// Build the 42I25 `WriteBeforeCallInTransactions` compile-time error
    /// naming this write clause, stating the two remedies, and attaching its
    /// source span when available (ADR-0921).
    pub(crate) fn write_before_call_in_transactions(self) -> Error {
        Error::syntax(format!(
            "WriteBeforeCallInTransactions: {} writes before CALL {{ ... }} IN TRANSACTIONS: \
             run it as a separate statement first, or move it inside the subquery",
            self.clause
        ))
        .at_option(self.span)
    }
}

/// Which of the module's two write readings a clause walk applies.
#[derive(Clone, Copy)]
enum WriteReading {
    /// Conservative access reading (`clause_mutates_store`, descending into
    /// batched `CALL { … } IN TRANSACTIONS` bodies).
    AnyWrite,
    /// 42I25 composition reading (`clause_writes_store`, skipping batched
    /// `CALL { … } IN TRANSACTIONS` bodies at every depth).
    Unbatched,
}

impl WriteReading {
    fn mutates(self, clause: &Clause) -> bool {
        match self {
            Self::AnyWrite => crate::clause_mutates_store(clause),
            Self::Unbatched => crate::clause_kind::clause_writes_store(clause),
        }
    }

    fn skips_batched(self) -> bool {
        match self {
            Self::AnyWrite => false,
            Self::Unbatched => true,
        }
    }
}

struct FirstWriteVisitor<'f, F> {
    is_write_procedure: &'f mut F,
    reading: WriteReading,
}

impl<'a, F: FnMut(&str) -> bool> ClauseVisitor<'a, WriteSite> for FirstWriteVisitor<'_, F> {
    fn on_clause(&mut self, clause: &'a Clause, _nested: bool) -> ControlFlow<WriteSite> {
        if self.reading.mutates(clause)
            || matches!(clause, Clause::Call { name, .. }
                if crate::clause_kind::procedure_call_writes(name, self.is_write_procedure))
        {
            return ControlFlow::Break(WriteSite {
                clause: crate::clause_kind::ir_clause_keyword(clause),
                span: clause.span(),
            });
        }
        ControlFlow::Continue(())
    }

    fn skips_nested_query(&self, clause: &'a Clause) -> bool {
        self.reading.skips_batched() && crate::clause_kind::clause_is_in_transactions(clause)
    }

    fn descent(&self) -> WalkDescent {
        match self.reading {
            // 42I25 (`WriteBeforeCallInTransactions`) inspects statement
            // clauses and nested clause bodies (`CALL`, `WHEN`/`ELSE`,
            // `FOREACH`); expression subqueries cannot write at all
            // (`reject_subquery_expression_body` rejects them), so descending
            // into expressions only re-walks nested `EXISTS`/`COUNT`/`COLLECT`
            // bodies quadratically.
            WriteReading::Unbatched => WalkDescent::ClauseSlots,
            WriteReading::AnyWrite => WalkDescent::WholeTree,
        }
    }
}

/// First writing clause in `c` (source order) under `reading` and
/// `is_write_procedure`, descending nested bodies (`CALL { … }`, `WHEN`/`ELSE`,
/// `FOREACH`).
fn first_write_by(
    c: &Clause,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    reading: WriteReading,
) -> Option<WriteSite> {
    let mut visitor = FirstWriteVisitor {
        is_write_procedure,
        reading,
    };
    relate_ir::walk_clauses_with(std::slice::from_ref(c), &mut visitor).break_value()
}

/// Whether a whole expression-subquery body's query contains a write —
/// the subquery-expression admission's write half: every part and `NEXT`
/// stage's clauses under [`WriteReading::AnyWrite`], each clause's nested
/// bodies descended by [`first_write_by`], procedures classified through
/// the caller's registry predicate. The admission battery
/// ([`reject_subquery_expression_body`]) and the namespace gate read
/// this one answer.
pub(crate) fn query_contains_write(
    query: &Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> bool {
    crate::query_any_clause(query, &mut |c| {
        first_write_by(c, is_write_procedure, WriteReading::AnyWrite).is_some()
    })
}

/// The subquery-expression body's one admission — the refusal battery
/// every `EXISTS { … }` / `COUNT { … }` / `COLLECT { … }` body runs: no
/// `FINISH` clause anywhere in the chain (its refusal reports first, the
/// chain-composition gate's order), and no write (the
/// [`query_contains_write`] fold, conservative table and nested-body
/// descent, procedures through the caller's registry predicate — the
/// `call_is_write` closure the facade injects for the planner's
/// compile-time gate, the executor's own spelling at its
/// defense-in-depth seam). The planner's `check_subquery_expression` and
/// the executor's `nested_body` (for hand-built IR that bypasses
/// validation) both call this one battery, so the two layers refuse
/// identically by construction, never by parallel maintenance.
/// The `FINISH` half of [`reject_subquery_expression_body`]: checks only
/// `query`'s own part clauses (no expression descent), used for nested
/// expression subqueries whose enclosing body already passed the full-tree
/// write sweep.
pub(crate) fn reject_subquery_expression_finish(query: &Query) -> Result<()> {
    if crate::query_any_clause(query, &mut |clause| matches!(clause, Clause::Finish)) {
        return Err(Error::syntax(format!(
            "{}: {FINISH_IN_SUBQUERY_EXPRESSION_MESSAGE}",
            ErrorKind::InvalidClauseComposition.as_str()
        )));
    }
    Ok(())
}

pub fn reject_subquery_expression_body(
    query: &Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<()> {
    reject_subquery_expression_finish(query)?;
    if query_contains_write(query, is_write_procedure) {
        return Err(Error::syntax(format!(
            "{}: {WRITES_IN_SUBQUERY_EXPRESSION_MESSAGE}",
            ErrorKind::InvalidClauseComposition.as_str()
        )));
    }
    Ok(())
}

/// First unbatched write site in `clause` outside any `CALL { … } IN TRANSACTIONS`
/// subquery at any depth; `LOAD CSV` is not a store write here.
fn first_unbatched_write(
    clause: &Clause,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Option<WriteSite> {
    first_write_by(clause, is_write_procedure, WriteReading::Unbatched)
}

/// The 42I25 write history of one `NEXT` chain: carries the first unbatched
/// write site encountered across earlier clauses and `NEXT` stages (never
/// replaced by a later write), or `None` when no unbatched write precedes.
#[must_use = "fold the stage's write history into its successor's seed, or name the discard"]
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteHistory(Option<WriteSite>);

impl WriteHistory {
    /// Empty history — no unbatched write precedes this point.
    pub(crate) fn empty() -> Self {
        Self(None)
    }

    /// Combine two histories, keeping the first unbatched write site.
    pub(crate) fn union(self, other: Self) -> Self {
        Self(self.0.or(other.0))
    }

    /// Advance the history past `clause`, recording its first unbatched write
    /// if no earlier site is already held.
    pub(crate) fn after(
        self,
        clause: &Clause,
        is_write_procedure: &mut impl FnMut(&str) -> bool,
    ) -> Self {
        Self(
            self.0
                .or_else(|| first_unbatched_write(clause, is_write_procedure)),
        )
    }

    /// The first preceding unbatched write site, if any.
    pub(crate) fn unbatched_write_behind(self) -> Option<WriteSite> {
        self.0
    }
}

/// One clause's position in the validation walk that checks it: the
/// part's clauses, the clause's index among them, and the 42I25 write
/// history accumulated to that point. The one value the position-reading
/// checks take — the `CALL { … }` subquery checker (its 42I25 rule and
/// `IN TRANSACTIONS` modifier battery) and the `USE` placement rule — so
/// position and history travel together and no checker re-derives the
/// other's half.
#[derive(Clone, Copy)]
pub(crate) struct ClausePosition<'a> {
    pub(crate) clauses: &'a [Clause],
    pub(crate) index: usize,
    pub(crate) write_history: WriteHistory,
}

impl ClausePosition<'_> {
    /// Whether this clause is its part's last *substantive* clause: no
    /// non-routing clause follows it (trailing routing `USE`s do not
    /// count) — the one terminality fact, consumed by the `RETURN`/
    /// `FINISH` terminal check and the `REPORT STATUS` terminality rule
    /// alike, so the two never disagree on a part's shape.
    pub(crate) fn is_terminal(&self) -> bool {
        self.clauses[self.index + 1..]
            .iter()
            .all(crate::clause_kind::clause_is_routing)
    }

    /// Whether only routing clauses precede this clause in its part —
    /// the routing-shape fact in the direction `is_terminal` does not
    /// carry, owned beside it so the two directions of "where does this
    /// clause sit among its part's substantive clauses" never disagree.
    /// The `USE` placement rule reads it.
    pub(crate) fn only_routing_before(&self) -> bool {
        self.clauses[..self.index]
            .iter()
            .all(crate::clause_kind::clause_is_routing)
    }

    /// Whether this clause is its part's only substantive clause (routing
    /// `USE`s do not count) — the part shape the IR `YIELD *` backstop
    /// reads.
    pub(crate) fn is_lone_substantive(&self) -> bool {
        crate::clause_kind::query_clause_count(self.clauses) == 1
    }
}
