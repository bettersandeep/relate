//! DISTINCT and row-limit caps for MATCH expansion.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use relate_core::{Result, Value};
use relate_ir::{
    BindingKinds, Clause, Direction, Expr, NodePattern, OrderItem, PathPattern, Projection,
    RelPattern,
};
use relate_names::{NamedToken, RelTypeId, SmallName};

use crate::distinct_set::DistinctSet;
use crate::eval::{eval, is_agg_expr, page_bounds_are_row_invariant, row_stable, var_prop};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates_capped, Capped};
use crate::row::Row;

use super::order::resolve_page_bounds;
use super::order::window_capacity;
use super::scope::is_shadowed_by_projection;
use super::sink::SinkProjection;

/// Stop MATCH once `RETURN/WITH DISTINCT … LIMIT n` has enough distinct keys.
/// OpenCypher does not specify which rows `LIMIT` keeps without `ORDER BY`.
pub(crate) struct DistinctLimitCap<'a> {
    items: &'a [Projection],
    params: &'a BTreeMap<String, Value>,
    seen: DistinctSet,
    want: usize,
}

impl DistinctLimitCap<'_> {
    fn full(&self) -> bool {
        self.seen.len() >= self.want
    }

    pub(crate) fn offer(&mut self, graph: &ExecGraph<'_>, row: &Row) -> Result<()> {
        if self.full() {
            return Ok(());
        }
        // The arity-1 keying (a one-column row is its value's key) lives in
        // `DistinctSet::insert_row` alone.
        let mut vals = Vec::with_capacity(self.items.len());
        for p in self.items {
            vals.push(eval(graph, row, &p.expr, self.params)?);
        }
        self.seen.insert_row(&vals)?;
        Ok(())
    }
}

/// The RETURN/WITH suffix fields every MATCH cap gate reads: the first
/// clause of the suffix, destructured once (`distinct_limit_cap`,
/// `ordered_limit_cap`, and `plain_limit_cap` each apply only their own
/// shape gates on top of this one parse — and the frontier matcher arm's
/// answer-shape decoder, exec/kernels/frontier_match.rs, reads the same parse).
pub(crate) struct ReturnWithSuffix<'a> {
    pub(crate) distinct: bool,
    /// CIP-236: an explicit GROUP BY changes what the clause projects
    /// (grouped rows, not one row per match), so a per-match cap no
    /// longer describes the output — every cap declines it.
    pub(crate) group_by: &'a relate_ir::GroupBy,
    pub(crate) items: &'a [Projection],
    pub(crate) order: &'a [OrderItem],
    pub(crate) skip: Option<&'a Expr>,
    pub(crate) limit: Option<&'a Expr>,
    pub(crate) where_clause: Option<&'a Expr>,
}

/// The first suffix clause as a `RETURN` or `WITH` (`None` for anything
/// else): the one parse every cap constructor reads its shape from.
pub(crate) fn return_with_suffix(clause: &Clause) -> Option<ReturnWithSuffix<'_>> {
    match clause {
        Clause::Return {
            distinct,
            group_by,
            items,
            order,
            skip,
            limit,
        } => Some(ReturnWithSuffix {
            distinct: *distinct,
            group_by,
            items,
            order,
            skip: skip.as_ref(),
            limit: limit.as_ref(),
            where_clause: None,
        }),
        Clause::With {
            distinct,
            group_by,
            items,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => Some(ReturnWithSuffix {
            distinct: *distinct,
            group_by,
            items,
            order,
            skip: skip.as_ref(),
            limit: limit.as_ref(),
            where_clause: where_clause.as_ref(),
        }),
        _ => None,
    }
}

impl ReturnWithSuffix<'_> {
    /// Whether the clause yields one row per source row (before any `DISTINCT`):
    /// no explicit `GROUP BY`, no `ORDER BY`, no `SKIP`/`LIMIT`, and no
    /// aggregate projection items.
    pub(super) fn row_preserving(&self) -> bool {
        !self.group_by.is_explicit()
            && self.order.is_empty()
            && self.skip.is_none()
            && self.limit.is_none()
            && !self.items.iter().any(|p| is_agg_expr(&p.expr))
    }

    /// Whether the clause carries a `*` or aggregate item — grouped
    /// output, not one row per match, which no per-match cap describes
    /// (CIP-236, the `group_by` note's rule for the inferred form).
    fn star_or_aggregate(&self) -> bool {
        self.items
            .iter()
            .any(|p| matches!(p.expr, Expr::Star) || is_agg_expr(&p.expr))
    }

    /// Whether the suffix's clause outputs one row per matched row — the
    /// per-match caps' shared fact: no explicit GROUP BY (grouped rows,
    /// CIP-236), no following WHERE (its filter re-filters rows the walk
    /// would have to produce whole), and no `*` or aggregate item
    /// (grouped output again). [`Self::pages_one_row_per_match`] and
    /// [`distinct_limit_cap`] both read this; each keeps only its own
    /// `DISTINCT` polarity and its own `ORDER BY`/`SKIP` gates.
    fn one_row_per_match(&self) -> bool {
        self.group_by.is_infer() && self.where_clause.is_none() && !self.star_or_aggregate()
    }

    /// Whether the suffix pages one match per row without deduplication:
    /// `!self.distinct && self.one_row_per_match()`. Both [`row_limit_want`]
    /// and [`eager_page_suffix`] share this static predicate; each adds only
    /// its own `ORDER BY`, `LIMIT`, or row-invariance gates.
    fn pages_one_row_per_match(&self) -> bool {
        !self.distinct && self.one_row_per_match()
    }

    fn row_invariant_limit_page(&self) -> bool {
        self.limit.is_some() && page_bounds_are_row_invariant(self.skip, self.limit)
    }

    /// The row count the suffix's `SKIP s LIMIT n` truncates the clause's
    /// output to (`s + n`): the want both row-limit caps share. `None`
    /// when the suffix carries no `LIMIT`, either bound is not row-invariant
    /// (a `rand()` bound resolved ahead of the projection would be evaluated
    /// twice and could keep fewer rows than the projection's own resolution
    /// pages), or the add overflows. Both bounds resolve through the one
    /// paging spelling ([`resolve_page_bounds`]; a missing `SKIP` defaults to
    /// 0), so the cap's bound errors are the projection's own.
    /// `distinct_limit_cap` reaches this only after declining any `SKIP`, so
    /// its want there is the bare `LIMIT` count.
    pub(crate) fn skip_limit_want(
        &self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
    ) -> Result<Option<usize>> {
        if !self.row_invariant_limit_page() {
            return Ok(None);
        }
        let bounds = resolve_page_bounds(graph, params, self.skip, self.limit)?;
        Ok(window_capacity(bounds.skip, bounds.limit))
    }
}

pub(crate) fn distinct_limit_cap<'a>(
    suffix: &'a [Clause],
    graph: &ExecGraph<'_>,
    params: &'a BTreeMap<String, Value>,
) -> Result<Option<DistinctLimitCap<'a>>> {
    let Some(clause) = suffix.first() else {
        return Ok(None);
    };
    let Some(s) = return_with_suffix(clause) else {
        return Ok(None);
    };
    if !s.distinct
        || !s.one_row_per_match()
        || !s.order.is_empty()
        || s.skip.is_some()
        || !s.items.iter().all(|p| row_stable(&p.expr))
    {
        return Ok(None);
    }
    let Some(want) = s.skip_limit_want(graph, params)? else {
        return Ok(None);
    };
    Ok(Some(DistinctLimitCap {
        items: s.items,
        params,
        seen: DistinctSet::default(),
        want,
    }))
}

/// Stop MATCH once `SKIP+LIMIT` visible rows have been produced: the row
/// counter behind both limit caps. `Ordered`'s gate (an `ORDER BY r.ts
/// DESC LIMIT` whose walk order is the stored typed-chunk order,
/// ADR-0035) and `Plain`'s (an un-ordered `LIMIT`, below) construct it.
/// It counts every offered row: a `WHERE`-bearing walk the plain cap
/// rides runs the clause filter in its sink ahead of the count
/// (`match_clause`'s filter-only reduce, LABS-853), so a row the filter
/// drops is never offered.
pub(crate) struct RowLimitCap {
    want: usize,
    produced: usize,
}

impl RowLimitCap {
    fn full(&self) -> bool {
        self.produced >= self.want
    }
}

pub(crate) enum MatchCap<'a> {
    Distinct(DistinctLimitCap<'a>),
    Ordered(RowLimitCap),
    Plain(RowLimitCap),
}

impl MatchCap<'_> {
    pub(crate) fn full(&self) -> bool {
        match self {
            MatchCap::Distinct(c) => c.full(),
            MatchCap::Ordered(c) | MatchCap::Plain(c) => c.full(),
        }
    }

    /// The plain cap's want — the row count the walk halts at — when this
    /// is a plain cap (the ladder's one yielding shape; ordered and
    /// distinct caps never yield, so they answer `None`). The contracted
    /// kernels read it as their rows-mode halt (LABS-990): the same
    /// count, the same prefix-contract-free semantics, spelled at the
    /// kernel's own final collection instead of the walker's sink. Its
    /// WHERE-exactness has a third end beside the two below: the
    /// kernels' compiled admissions are their WHERE (a conjunct outside
    /// the closed vocabulary declines the kernel), so only kept rows
    /// land and the count stays exact without a sink filter.
    pub(crate) fn plain_want(&self) -> Option<usize> {
        match self {
            MatchCap::Plain(c) => Some(c.want),
            MatchCap::Ordered(_) | MatchCap::Distinct(_) => None,
        }
    }

    pub(crate) fn offer(&mut self, graph: &ExecGraph<'_>, row: &Row) -> Result<()> {
        match self {
            MatchCap::Distinct(c) => c.offer(graph, row),
            MatchCap::Ordered(c) | MatchCap::Plain(c) => {
                if !c.full() {
                    c.produced += 1;
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn rel_var_of_ts(expr: &Expr) -> Option<&SmallName> {
    var_prop(expr)
        .filter(|(_, key)| *key == "ts")
        .map(|(var, _)| var)
}

pub(crate) fn order_rel_ts_desc_var<'a>(
    order: &'a [relate_ir::OrderItem],
    items: &'a [Projection],
) -> Option<&'a SmallName> {
    let item = order.first()?;
    if order.len() != 1 || item.ascending {
        return None;
    }
    if let Some(v) = rel_var_of_ts(&item.expr) {
        let shadowed = v.with_str(|name| is_shadowed_by_projection(items, name));
        return (!shadowed).then_some(v);
    }
    if let Expr::Variable(name) = &item.expr {
        for (i, p) in items.iter().enumerate() {
            if name == p.output_name(i).as_str() {
                return rel_var_of_ts(&p.expr);
            }
        }
    }
    None
}

pub(crate) fn ordered_expand_pattern<'a>(
    patterns: &'a [PathPattern],
    rel_var: &SmallName,
) -> Option<(&'a NodePattern, &'a RelPattern, &'a NamedToken<RelTypeId>)> {
    let [p] = patterns else {
        return None;
    };
    let [rp] = p.rels.as_slice() else {
        return None;
    };
    let [ty] = rp.types.as_slice() else {
        return None;
    };
    if rp.quantification.is_var_length()
        || rp.direction == Direction::Both
        || rp.variable.as_ref() != Some(rel_var)
    {
        return None;
    }
    Some((&p.nodes[0], rp, ty))
}

/// Live-data admission for [`ordered_limit_cap`] (REL8-3593 / GitHub #1996):
/// 1. Exactly one entering row resolving to exactly one expansion anchor (via
///    the canonical capped probe at cap = 1, never materializing a full label
///    bucket) — two locally `ts`-DESC adjacency lists do not form one globally
///    ordered stream.
/// 2. Every hop in that anchor's typed adjacency (delta + sealed) carries an
///    integer `ts` — a FLOAT/STRING/DATETIME/missing `ts` is stored as
///    `Hop::ts == None` at the head of `cmp_ts_desc`, which does not match
///    Cypher's `ORDER BY r.ts DESC` order.
fn ordered_stream_upholds(
    graph: &ExecGraph<'_>,
    start_np: &NodePattern,
    rp: &RelPattern,
    ty: &NamedToken<RelTypeId>,
    params: &BTreeMap<String, Value>,
    entering: &[Row],
) -> Result<bool> {
    let [row] = entering else {
        return Ok(false);
    };
    let Some(Capped::Within(anchors)) =
        node_candidates_capped(graph, start_np, row, params, &[], 1)?
    else {
        return Ok(false);
    };
    let [anchor] = anchors.as_slice() else {
        return Ok(false);
    };
    let Some(type_id) = ty.0.with_str(|name| graph.base().rel_type_id(name)) else {
        return Ok(true);
    };
    Ok(graph
        .base()
        .adj_all_ts_present(*anchor, rp.direction, type_id))
}

/// The rows a one-row-per-match `SKIP s LIMIT n` keeps of its input
/// (`s + n`), typed so an empty page is never a `0` sentinel: the row-limit
/// caps halt only on [`PageWant::Keep`]; a streaming run's collector keeps
/// that many rows, and its terminal counts a [`PageWant::Zero`] page's
/// rows without keeping any.
#[derive(Clone, Copy)]
pub(crate) enum PageWant {
    /// No eager page applies: the suffix has no `LIMIT`, `SKIP + LIMIT`
    /// overflows, or the clause is declined by shape (not one-row-per-match,
    /// `DISTINCT`, `ORDER BY`, or non-row-invariant bounds). Every caller
    /// keeps all rows / arms no cap.
    NoPage,
    /// The leading rows the page keeps.
    Keep(NonZeroUsize),
    /// A `LIMIT 0` page: no row is kept.
    Zero,
}

impl PageWant {
    fn of(want: Option<usize>) -> Self {
        match want {
            None => PageWant::NoPage,
            Some(want) => NonZeroUsize::new(want).map_or(PageWant::Zero, PageWant::Keep),
        }
    }
}

/// The want-to-counter tail both row-limit caps share
/// (`ordered_limit_cap`'s and `plain_limit_cap`'s): only a non-empty page
/// arms a counter (`LIMIT 0` has nothing to halt on).
fn cap_for(want: PageWant) -> Option<RowLimitCap> {
    match want {
        PageWant::Keep(want) => Some(RowLimitCap {
            want: want.get(),
            produced: 0,
        }),
        PageWant::NoPage | PageWant::Zero => None,
    }
}

/// The decline vocabulary both row-limit caps share:
/// [`ReturnWithSuffix::pages_one_row_per_match`] (no `DISTINCT`, no explicit
/// `GROUP BY`, no following `WHERE`, no `*` or aggregate), then the want both
/// resolve through [`ReturnWithSuffix::skip_limit_want`]. Each cap function
/// keeps only its own gates on top of this one plumbing and turns the want
/// into its counter through [`cap_for`].
fn row_limit_want(
    suffix: &ReturnWithSuffix<'_>,
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<PageWant> {
    if !suffix.pages_one_row_per_match() {
        return Ok(PageWant::NoPage);
    }
    Ok(PageWant::of(suffix.skip_limit_want(graph, params)?))
}

/// Whether every constraint across `patterns` and every expression in `items`
/// is proven raise-free over the matched element bindings and `params`.
///
/// An ordered LIMIT cap stops traversal early once `LIMIT` rows are produced.
/// If any dropped row would have raised during pattern filtering or projection
/// evaluation (e.g. division by zero or invalid property access), stopping early
/// would silently swallow an error the un-capped query must raise (REL8-3860).
fn ordered_walk_cannot_fail(
    patterns: &[PathPattern],
    items: &[Projection],
    params: &BTreeMap<String, Value>,
) -> bool {
    let kinds = BindingKinds::from_patterns(patterns);
    kinds.patterns_cannot_raise_with_params(patterns, params)
        && kinds.projection_cannot_raise(items, params)
}

pub(crate) fn ordered_limit_cap(
    suffix: &[Clause],
    patterns: &[PathPattern],
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    entering: Option<&[Row]>,
) -> Result<Option<RowLimitCap>> {
    if !graph.sees_exact_base_stats() {
        return Ok(None);
    }
    let Some(clause) = suffix.first() else {
        return Ok(None);
    };
    let Some(s) = return_with_suffix(clause) else {
        return Ok(None);
    };
    let Some(rel_var) = order_rel_ts_desc_var(s.order, s.items) else {
        return Ok(None);
    };
    let Some((start_np, rp, ty)) = ordered_expand_pattern(patterns, rel_var) else {
        return Ok(None);
    };
    if !ordered_walk_cannot_fail(patterns, s.items, params) {
        return Ok(None);
    }
    if let Some(rows) = entering {
        if !ordered_stream_upholds(graph, start_np, rp, ty, params, rows)? {
            return Ok(None);
        }
    }
    Ok(cap_for(row_limit_want(&s, graph, params)?))
}

/// Stop MATCH once an un-ordered `RETURN/WITH … [SKIP s] LIMIT n` has
/// `SKIP+LIMIT` rows. LIMIT without ORDER BY keeps an unspecified prefix
/// — the engine's deterministic enumeration order, exactly the prefix the
/// ordinary projection's own truncation keeps — so halting the walk at
/// `SKIP+LIMIT` reproduces the same rows without enumerating the rest
/// (the QPP/GPM LIMIT pull-in: the walk's `Flow`-style halt, `gpm::emit`;
/// the classic walker's sink already halts on a full cap). A `WHERE` on
/// the MATCH itself does not decline (LABS-853, see [`match_limit_cap`]):
/// the walk's sink filters ahead of the count, so the counter moves only
/// on rows the eager build would keep and the halt still lands on the
/// eager prefix — the walk stops building rider rows the projection
/// would drop. This cap's own gate is the empty `ORDER BY` (ordered
/// truncation is `ordered_limit_cap`'s shape — the top rows of a sort
/// are not the walk's prefix); every other decline is the shared
/// [`row_limit_want`], the want-to-counter tail the shared [`cap_for`].
fn plain_limit_cap(
    suffix: &[Clause],
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<RowLimitCap>> {
    let want = match plain_limit_suffix(suffix) {
        Some(s) => row_limit_want(&s, graph, params)?,
        None => PageWant::NoPage,
    };
    Ok(cap_for(want))
}

/// The one parse of an un-ordered `RETURN/WITH … [SKIP s] LIMIT n` suffix
/// that [`plain_limit_cap`] and [`page_want`] share: the first clause as a
/// `RETURN`/`WITH` with no `ORDER BY`.
fn plain_limit_suffix(suffix: &[Clause]) -> Option<ReturnWithSuffix<'_>> {
    let s = return_with_suffix(suffix.first()?)?;
    s.order.is_empty().then_some(s)
}

/// The suffix whose eager page a streaming run's terminal may take in the
/// clause's place: an un-ordered `LIMIT` page matching
/// [`ReturnWithSuffix::pages_one_row_per_match`] whose bounds every row
/// resolves alike — a `rand()` bound resolved ahead of the projection
/// could keep fewer rows than the projection's own resolution pages.
fn eager_page_suffix(suffix: &[Clause]) -> Option<ReturnWithSuffix<'_>> {
    plain_limit_suffix(suffix)
        .filter(|s| s.pages_one_row_per_match() && s.row_invariant_limit_page())
}

/// Static admission check for [`page_want`], read before any page bounds are
/// evaluated: `true` when `suffix[0]` is an un-ordered, one-row-per-match
/// `LIMIT` clause with row-invariant bounds. At runtime [`page_want`] may
/// still return [`PageWant::NoPage`] if `SKIP + LIMIT` overflows.
pub(crate) fn has_eager_page(suffix: &[Clause]) -> bool {
    eager_page_suffix(suffix).is_some()
}

/// The leading rows the eager page of `suffix[0]` keeps of its input, for
/// a consumer that stops on the count itself instead of through a walk's
/// cap: a streaming run's collector before that clause keeps those rows
/// and drops the rest. [`PageWant::NoPage`] when the suffix has no such
/// page ([`has_eager_page`]) or its `SKIP + LIMIT` overflows.
pub(crate) fn page_want(
    suffix: &[Clause],
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<PageWant> {
    match eager_page_suffix(suffix) {
        Some(s) => Ok(PageWant::of(s.skip_limit_want(graph, params)?)),
        None => Ok(PageWant::NoPage),
    }
}

/// The one fact the clause filter's placement rides: `true` when the
/// walk's sink must run the WHERE — once per row, ahead of any cap's
/// count. The plain cap's count is exact only because this answers the
/// same way [`match_limit_cap`] arms (a `WHERE`-bearing MATCH arms the
/// plain cap and its sink filter together — the two ends of one policy,
/// stated here so they cannot drift). The contracted kernels are the
/// policy's third end, exact without a sink filter: their compiled
/// admissions are their WHERE (a conjunct outside the closed vocabulary
/// declines the kernel), so only kept rows land — see
/// [`MatchCap::plain_want`].
pub(crate) fn sink_filters_clause(
    projection: Option<&SinkProjection<'_>>,
    cap: Option<&MatchCap<'_>>,
    where_clause: Option<&Expr>,
) -> bool {
    projection.is_some() || (cap.is_some() && where_clause.is_some())
}

/// The one cap-arming entry the dispatcher reads, and the one place the
/// MATCH clause's own `WHERE` policy is stated (LABS-853): a
/// `WHERE`-bearing MATCH arms only the plain cap. The plain cap's count
/// stays exact because `match_clause` runs the clause filter in the
/// walk's sink whenever a cap rides a `WHERE` (a filter-only reduce), so
/// only kept rows are offered. The ordered cap's
/// walk-order-equals-sort-order contract (ADR-0035) and the distinct
/// cap's key count have not been verified over a filtered walk, so a
/// `WHERE` declines both.
///
/// `entering` is `Some(rows)` at execution time (`match_arm.rs`) so
/// [`ordered_limit_cap`] verifies the live single-anchor and integer-`ts`
/// invariants before arming; `None` is used only by the conservative
/// pre-execution stage probe (`match_chain.rs`) before entering rows exist.
pub(crate) fn match_limit_cap<'a>(
    suffix: &'a [Clause],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    graph: &ExecGraph<'_>,
    params: &'a BTreeMap<String, Value>,
    entering: Option<&[Row]>,
) -> Result<Option<MatchCap<'a>>> {
    if where_clause.is_some() {
        return Ok(plain_limit_cap(suffix, graph, params)?.map(MatchCap::Plain));
    }
    if let Some(o) = ordered_limit_cap(suffix, patterns, graph, params, entering)? {
        return Ok(Some(MatchCap::Ordered(o)));
    }
    if let Some(p) = plain_limit_cap(suffix, graph, params)? {
        return Ok(Some(MatchCap::Plain(p)));
    }
    Ok(distinct_limit_cap(suffix, graph, params)?.map(MatchCap::Distinct))
}
