//! The subclause-expression policy family: which leaves a projection's
//! ORDER BY / WHERE subclauses may read once the projection aggregates —
//! an aggregate item, an explicit `GROUP BY`, or `DISTINCT` (whose items
//! are the grouping keys, ADR-0453) — judged by the one
//! [`projection_aggregates`](super::projection_aggregates) predicate.
//! Split from the grouping-key core (the LABS-311 size gate): the two
//! families share the leaf vocabulary, which stays in the parent. The
//! deep containment a subquery-bearing key needs is the IR's own
//! [`Expr::contains_deep`](relate_ir::Expr::contains_deep).

use std::cell::OnceCell;

use relate_core::{Error, Result};
use relate_ir::{is_agg_call, is_agg_expr, Expr, OrderItem, Projection};

use super::leaves::{collect_scoped_leaves, is_outer_name, leaf_root_name, LeafWalkPolicy};
use super::{grouping_keys, leaf_allowed_as_group, projection_aggregates, Imports};
use crate::binding::Env;
use crate::expr_check::ExprCtx;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionMode {
    Plain,
    Aggregating { drops_row: bool },
}

/// One clause's aggregating-projection facts, built once at the clause
/// boundary and threaded through the subclause checks.
pub(crate) struct SubclauseScope<'a> {
    items: &'a [Projection],
    group_by: Option<&'a [Expr]>,
    imports: &'a Imports,
    outer_names: &'a Env,
    mode: ProjectionMode,
    /// The clause's grouping keys, derived once.
    group_keys: Vec<&'a Expr>,
    /// The projection's output names, derived once.
    names: Vec<String>,
    /// Output names the same clause re-introduces as non-aggregating
    /// constants (mentioning no variable), derived lazily on first
    /// aggregating `ORDER BY` / `WHERE` leaf check so plain projections and
    /// subclause-free clauses never walk nested subquery expressions.
    reintroduced: OnceCell<Vec<String>>,
}

impl<'a> SubclauseScope<'a> {
    pub(crate) fn new(
        items: &'a [Projection],
        group_by: Option<&'a [Expr]>,
        distinct: bool,
        imports: &'a Imports,
        outer_names: &'a Env,
    ) -> Self {
        let mode = if projection_aggregates(items, group_by, distinct) {
            ProjectionMode::Aggregating {
                drops_row: !items.iter().any(|i| matches!(i.expr, Expr::Star)),
            }
        } else {
            ProjectionMode::Plain
        };
        let group_keys = grouping_keys(items, group_by);
        let names = output_names(items);
        Self {
            items,
            group_by,
            imports,
            outer_names,
            mode,
            group_keys,
            names,
            reintroduced: OnceCell::new(),
        }
    }

    fn reintroduced(&self) -> &[String] {
        self.reintroduced
            .get_or_init(|| reintroduced_names(self.items, &self.names))
    }

    /// The one aggregating gate, decided once in the constructor.
    pub(crate) fn aggregating(&self) -> bool {
        matches!(self.mode, ProjectionMode::Aggregating { .. })
    }

    /// Whether `expr` verbatim restates one of the clause's projection
    /// items ([`is_projected_item`]).
    fn restates_item(&self, expr: &Expr) -> bool {
        is_projected_item(self.items, expr)
    }

    /// Whether `expr` verbatim restates one of the clause's grouping keys
    /// (e.g. `ORDER BY a.x + 1` or `WHERE a.x > 0` under explicit
    /// `GROUP BY p, a.x + 1` / `GROUP BY p, a.x > 0`).
    fn restates_grouping_key(&self, expr: &Expr) -> bool {
        self.group_keys.iter().any(|key| **key == *expr)
    }

    /// The aggregating-context leaf discipline for a subclause expression
    /// that does not restate a projection item: once the projection
    /// aggregates, a non-aggregating expression may only read grouping
    /// keys and projected names.
    fn check_subclause_expr(&self, expr: &Expr, context: &str) -> Result<()> {
        match self.mode {
            ProjectionMode::Plain => Ok(()),
            ProjectionMode::Aggregating { .. } if is_agg_expr(expr) => Ok(()),
            ProjectionMode::Aggregating { .. } => check_post_projection_leaves(self, expr, context),
        }
    }

    /// The one per-key validation of a projection's ORDER BY.
    /// `check_projected` type-checks the key over the order-key
    /// environment, where a projected alias shadows the incoming name.
    ///
    /// - A key that does not restate a projection item passes the
    ///   aggregating-context leaf discipline, then `check_projected`.
    /// - A key that restates an item with no explicit `GROUP BY` (plain,
    ///   DISTINCT or aggregating projection) is that item's own value,
    ///   already checked over the incoming scope: a projected alias
    ///   shadowing one of its variables must not re-type it (`RETURN
    ///   c1.title AS t, 1 AS c1 ORDER BY c1.title`, live Neo4j 2026.10.1),
    ///   so `check_projected` is skipped.
    /// - Under an explicit `GROUP BY` (`GROUP BY ALL` included) a restated
    ///   key is still a column for the leaf discipline, but its names
    ///   resolve over the projected row (`b AS a … GROUP BY ALL ORDER BY
    ///   a.p` is a type error), so `check_projected` runs.
    pub(crate) fn check_order_key(
        &self,
        expr: &Expr,
        check_projected: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.restates_item(expr) {
            if self.group_by.is_some() {
                check_projected()?;
            }
            return Ok(());
        }
        self.check_subclause_expr(expr, "ORDER BY")?;
        check_projected()
    }

    /// The incoming names an aggregating projection drops from its row:
    /// neither a projected output name, a bare-variable grouping key, nor
    /// a per-row constant (an import or a VALUE constant — the clause's
    /// own `imports`). Empty for a non-aggregating or a `*` projection,
    /// whose subclauses read the full incoming scope. A subquery-expression
    /// body in this clause's ORDER BY / WHERE re-evaluates over the
    /// projected row, so these names are free for its own pattern to
    /// declare.
    ///
    /// Under grouping (an aggregate item or a `GROUP BY`), a bare-variable
    /// grouping key stays bound whatever its alias (`a AS x`, or `GROUP BY
    /// a`): the same rule [`leaf_allowed_in_subclause`] applies to the
    /// subclause's own leaves (`WHERE a.p > 0`), and the grouped row still
    /// carries the key, so a body's `(a)` correlates on it and a group
    /// variable `a` there is refused. A plain `DISTINCT a AS x` row carries
    /// only `x`, so `a` is dropped.
    fn row_dropped(&self) -> Vec<String> {
        match self.mode {
            ProjectionMode::Plain | ProjectionMode::Aggregating { drops_row: false } => {
                return Vec::new();
            }
            ProjectionMode::Aggregating { drops_row: true } => {}
        }
        self.outer_names
            .keys()
            // an import stays in the order env as a per-row constant, so it
            // is never dropped
            .filter(|name| {
                !self.names.contains(name)
                    && !self.imports.contains(*name)
                    && !self.is_bare_variable_key(name)
            })
            .cloned()
            .collect()
    }

    fn is_bare_variable_key(&self, name: &str) -> bool {
        let groups =
            self.group_by.is_some() || self.items.iter().any(|item| is_agg_expr(&item.expr));
        groups
            && self
                .group_keys
                .iter()
                .any(|key| matches!(key, Expr::Variable(v) if *v == *name))
    }

    /// [`Self::row_dropped`] for one subclause expression `expr`. Under
    /// implicit grouping, `expr` containing a grouping key that holds a
    /// subquery expression reads that key's value, evaluated over the
    /// incoming row (`WITH COUNT { RETURN a } > 0 AS b, sum(a.p) AS s
    /// WHERE COUNT { RETURN a } > 0`), so such an `expr` drops nothing.
    fn row_dropped_for(&self, expr: &Expr) -> Vec<String> {
        if self.group_by.is_none()
            && self.group_keys.iter().any(|key| {
                key.any(&mut |node| node.subquery_body().is_some()) && subexpr_contains(expr, key)
            })
        {
            return Vec::new();
        }
        self.row_dropped()
    }

    /// Run `f` over `ctx` narrowed for the subclause expression `expr`
    /// (an ORDER BY key, SKIP, LIMIT or WHERE): its subquery bodies import
    /// no name [`Self::row_dropped_for`] drops.
    pub(crate) fn with_subclause_ctx<R>(
        &self,
        ctx: ExprCtx<'_>,
        expr: &Expr,
        f: impl FnOnce(ExprCtx<'_>) -> R,
    ) -> R {
        let row_dropped = self.row_dropped_for(expr);
        f(ctx.with_row_dropped(&row_dropped))
    }

    /// Collect every variable/property leaf `expr` reads outside its
    /// aggregate calls against this clause's incoming scope.
    fn collect_leaves(&self, expr: &Expr) -> Result<Vec<Expr>> {
        collect_scoped_leaves(
            expr,
            self.outer_names,
            LeafWalkPolicy::PostProjectionSubclause,
        )
    }
}

/// The aggregating-context gate a projection's `WHERE` (and any other
/// non-ORDER BY subclause expression) passes through (GroupByAcceptance
/// [20], [68], [70], [91], [92]; ADR-0453); ORDER BY keys go through
/// [`SubclauseScope::check_order_key`] instead. Once a projection
/// aggregates — an aggregate item, an explicit `GROUP BY`, or `DISTINCT`,
/// judged by the one [`projection_aggregates`] predicate (a DISTINCT
/// projection's items are its grouping keys) — a non-aggregating
/// expression may only read grouping keys and projected names. An
/// aggregating subclause expression keeps its own discipline
/// ([`check_subclause_agg_leaves`]), and a restated projection item is
/// that column ([`is_projected_item`]), so both are left to their owners.
pub(crate) fn check_aggregating_subclause(
    scope: &SubclauseScope<'_>,
    expr: &Expr,
    context: &str,
) -> Result<()> {
    if scope.restates_item(expr) {
        return Ok(());
    }
    scope.check_subclause_expr(expr, context)
}

/// The post-projection leaf discipline an aggregating projection's ORDER BY
/// and WHERE apply (GroupByAcceptance [20], [68], [70], [91], [92]): every
/// variable/property leaf outside an aggregate call must be
///
/// - verbatim a grouping-key expression (`ORDER BY a.p` under
///   `GROUP BY a.p`, [12]-[14]),
/// - a property of a bare-variable grouping key (`a.p` under `GROUP BY a`,
///   [18]/[22]/[37]), or
/// - a projected output name (an alias, [17]/[76]/[90]).
///
/// Any other reference is inaccessible: Neo4j reports 42N44 for `ORDER BY
/// a.q` beside `GROUP BY a.p`, and for the variables of a complex key
/// (`a.p + 0`, `toInteger(b)`) used outside the key expression itself
/// ([68]/[70]). Under implicit grouping (no `GROUP BY` clause) a complex
/// projected key stays referenceable as a sub-expression of itself —
/// deprecated, but accepted ([67]/[69]).
pub(crate) fn check_post_projection_leaves(
    scope: &SubclauseScope<'_>,
    expr: &Expr,
    context: &str,
) -> Result<()> {
    // A subclause expression that is verbatim one of the clause's grouping
    // keys (e.g. `ORDER BY a.x + 1` under `GROUP BY p, a.x + 1`) reads that
    // key directly — the same exact-key exemption `check_agg_projections_scoped`
    // grants non-aggregating projection items. Compound expressions wrapping a
    // complex key (`(a.p + 0) + 1` under explicit `GROUP BY a.p + 0`) are not
    // verbatim keys and continue into the leaf walk below.
    if scope.restates_grouping_key(expr) {
        return Ok(());
    }
    let leaves = scope.collect_leaves(expr)?;
    for leaf in &leaves {
        // A name absent from the enclosing row scope (an undefined name in
        // ORDER BY/WHERE) is left for the binder's own rejection rather than
        // misreported as a non-projecting variable.
        if leaf_root_name(leaf).is_some_and(|name| !is_outer_name(name, scope.outer_names)) {
            continue;
        }
        if leaf_allowed_in_subclause(leaf, &scope.group_keys, &scope.names, scope.imports) {
            continue;
        }
        // Implicit grouping keeps the deprecated sub-expression resolution:
        // a leaf inside a *complex* key is the key's own value. The key may
        // contain a subquery expression (ProjectionSubclauseDeprecation
        // [51]/[61]), so containment descends into subquery bodies — but a
        // bare subquery-expression key is not a "complex projection item
        // expression" and stays unrecognized ([34]/[48]/[53]).
        if scope.group_by.is_none()
            && scope
                .group_keys
                .iter()
                .filter(|key| key.subquery_body().is_none())
                .any(|key| key.contains_deep(leaf) && expr.contains_deep(key))
        {
            continue;
        }
        return Err(Error::syntax(format!(
            "UndefinedVariable: {context} refers to a non-projecting variable"
        )));
    }
    Ok(())
}

/// Whether `haystack` contains `needle` as itself or as a subexpression —
/// [`Expr::any`] tests the node itself before its descendants, so one
/// pre-order call is the whole answer. Deliberately *not*
/// [`Expr::contains_deep`]: the projected-item decomposition below is a
/// same-scope fact — a projection item's expression and the subclause
/// stand in one clause scope, while a subquery body carries its own — so
/// an inner body's equal sub-expression must not satisfy an outer-scope
/// question it cannot answer.
fn subexpr_contains(haystack: &Expr, needle: &Expr) -> bool {
    haystack.any(&mut |e| e == needle)
}

pub(crate) fn reject_agg_in_pred(expr: &Expr) -> Result<()> {
    if is_agg_expr(expr) {
        return Err(Error::syntax(
            "InvalidAggregation: aggregations are not allowed in WHERE",
        ));
    }
    Ok(())
}

/// The projection's output names, in item order — the one derivation the
/// leaf checks and the filtered name lists read, beside
/// [`is_projected_item`]. The index stays the item's own, so a list
/// filtered over these names keeps every synthetic `column_<idx>` name
/// stable.
pub(crate) fn output_names(items: &[Projection]) -> Vec<String> {
    items
        .iter()
        .enumerate()
        .map(|(i, item)| item.output_name(i))
        .collect()
}

/// Output names the same clause re-introduces as non-aggregating constants
/// (mentioning no row variable) — ADR-0453 ([30]/[32] `sum(c) + y` beside
/// `1 AS y`): a reference to a name the same clause declares as a CONSTANT is
/// the rejected same-clause reference. An item derived from outer variables
/// (`me.age AS age`, ReturnOrderBy6 [2]; `a.p AS a`,
/// ProjectionSubclauseDeprecation [77]/[78]) introduces a grouping key, and its
/// alias stays referenceable. An aggregating item's alias names the projected
/// aggregate — also never a same-clause variable reference ([68]/[75]
/// `ORDER BY s + sum(a.p)` beside `sum(a.p) AS s`).
fn reintroduced_names(items: &[Projection], names: &[String]) -> Vec<String> {
    items
        .iter()
        .zip(names)
        .filter(|(item, _)| {
            !is_agg_expr(&item.expr) && !relate_ir::mentions_any_variable(&item.expr)
        })
        .map(|(_, name)| name.clone())
        .collect()
}

/// ADR-0453: the one leaf-discipline check an aggregating subclause
/// expression passes through. Aggregate calls recompute over the group, so
/// anything inside them is the aggregation's own input; every leaf a
/// subclause expression references *outside* its aggregate calls must be a
/// grouping key or a projected output name (an aggregating item's alias
/// included — `ORDER BY s + sum(a.p)` beside `sum(a.p) AS s` reads the
/// projected `s`). `imports` is the caller's import set — the demoted one
/// for a `WITH`'s aggregating keys (an import stays a per-row constant
/// only while the projection still carries it; the non-aggregating
/// subclauses read the clause's own set off the scope). `context` names
/// the subclause in the rejection.
pub(crate) fn check_subclause_agg_leaves(
    scope: &SubclauseScope<'_>,
    expr: &Expr,
    imports: &Imports,
    context: &str,
) -> Result<()> {
    let leaves = scope.collect_leaves(expr)?;
    let reintroduced = scope.reintroduced();
    for leaf in &leaves {
        if matches!(leaf, Expr::Variable(v) if v.with_str(|t| reintroduced.iter().any(|r| r == t)))
        {
            return Err(same_clause_ref(context));
        }
        // The one leaf predicate ([`leaf_allowed_in_subclause`]: the
        // grouping-key answer, an output name, a star-covered property).
        if !leaf_allowed_in_subclause(leaf, &scope.group_keys, &scope.names, imports)
            // A leaf inside a projection item's *expression* is part of that
            // grouping key: `RETURN me.age + you.age … ORDER BY me.age +
            // you.age + count(*)` (ReturnOrderBy6 [5]) decomposes the
            // projected expression, which Neo4j allows.
            && !scope
                .items
                .iter()
                .any(|item| subexpr_contains(&item.expr, leaf) && subexpr_contains(expr, &item.expr))
        {
            return Err(Error::syntax(format!(
                "UndefinedVariable: {context} refers to a non-projected expression"
            )));
        }
    }
    check_same_clause_refs(scope.items, expr, reintroduced, context)?;
    Ok(())
}

/// The aggregate calls anywhere in `expr`, in pre-order — the one
/// collection through [`is_agg_call`], so the same-clause rules never
/// re-spell the vocabulary match. Aggregate aliases are canonical to their
/// lowered name before the planner sees them
/// (`relate-front`'s `lowered_alias_name`), so the canonical vocabulary is
/// the complete one here.
fn aggregate_calls(expr: &Expr) -> Vec<&Expr> {
    fn walk<'a>(expr: &'a Expr, calls: &mut Vec<&'a Expr>) {
        if is_agg_call(expr) {
            calls.push(expr);
        }
        expr.each_child(&mut |child| walk(child, calls));
    }
    let mut calls = Vec::new();
    walk(expr, &mut calls);
    calls
}

/// The one aggregate-call reference rejection the same-clause rules share
/// (ADR-0453): a subclause expression that is verbatim a projection item
/// is that item, not a same-clause reference; otherwise the first
/// aggregate call whose variables reference one of `names` raises
/// `error()`. Each caller derives its own name list and error text.
fn reject_call_referencing(
    items: &[Projection],
    expr: &Expr,
    names: &[String],
    error: impl Fn() -> Error,
) -> Result<()> {
    // A subclause expression that *is* a projection item is that item, not
    // a subclause reference ([20]-[23]: `ORDER BY count(a)` beside
    // `count(a) AS cnt` with `1 AS a` re-introducing `a`).
    if is_projected_item(items, expr) {
        return Ok(());
    }
    for call in aggregate_calls(expr) {
        if call.any(&mut |node| {
            matches!(node, Expr::Variable(v)
                if v.with_str(|text| names.iter().any(|name| name == text)))
        }) {
            return Err(error());
        }
    }
    Ok(())
}

/// The same-clause-reference rejection ([`check_same_clause_refs`] and its
/// leaf loop). One construction: both sites spell the same policy.
fn same_clause_ref(context: &str) -> Error {
    Error::syntax(format!(
        "InvalidAggregation: {context} cannot reference variables declared in the same clause"
    ))
}

/// ADR-0453 (AggregationsInSubclauses [24]-[33]): an aggregation
/// sub-expression of a subclause may not reference a variable the SAME
/// clause re-introduces — `WITH 1 AS a, … ORDER BY sum(a)` is ambiguous
/// between the incoming `a` and the new one. A pass-through item (`a`,
/// `a AS a`) re-binds nothing, and an aggregation call that is verbatim a
/// projection item is that item, not a subclause reference ([20]-[23]).
fn check_same_clause_refs(
    items: &[Projection],
    expr: &Expr,
    reintroduced: &[String],
    context: &str,
) -> Result<()> {
    reject_call_referencing(items, expr, reintroduced, || same_clause_ref(context))
}

/// Whether `expr` is verbatim one of the clause's projected items — the
/// restated-projection exemption the ORDER BY checks share (a subclause may
/// restate a projected expression, and under DISTINCT that restatement
/// resolves against the projected expressions). The `RETURN *` / `WITH *`
/// item lowers to `Expr::Star`, a marker that no value expression being
/// checked can equal, so the star needs no separate arm here.
pub(crate) fn is_projected_item(items: &[Projection], expr: &Expr) -> bool {
    items.iter().any(|item| item.expr == *expr)
}

/// ADR-0453's ORDER BY aggregation gate: aggregation in an ORDER BY key
/// is legal only when the clause aggregates ([`SubclauseScope`]'s one
/// gate), and each aggregating key then passes the same-clause shadowing
/// check and the leaf discipline — `imports` is the caller's set: the
/// demoted one for a `WITH` (an import stays a per-row constant only
/// while the projection still carries it), the clause's own for a
/// `RETURN`.
pub(crate) fn reject_order_by_agg(
    scope: &SubclauseScope<'_>,
    order: &[OrderItem],
    imports: &Imports,
) -> Result<()> {
    let order_has_agg = order.iter().any(|o| is_agg_expr(&o.expr));
    if order_has_agg && !scope.aggregating() {
        return Err(Error::syntax(
            "InvalidAggregation: aggregation functions are not allowed in ORDER BY when clause has no aggregation",
        ));
    }
    for o in order {
        if !is_agg_expr(&o.expr) {
            continue;
        }
        reject_shadowed_aggregate_argument(scope, &o.expr)?;
        check_subclause_agg_leaves(scope, &o.expr, imports, "ORDER BY aggregation")?;
    }
    Ok(())
}

/// ADR-0453's WHERE twin of [`reject_order_by_agg`]: after an aggregating
/// (or DISTINCT) `WITH`, a WHERE predicate may aggregate — HAVING
/// semantics, recomputed per group; any other WHERE keeps the
/// InvalidAggregation rejection. An aggregating predicate reads the
/// demoted import set; a non-aggregating one passes the scope's leaf
/// discipline over its own import set (an enclosing import stays a
/// per-row constant for the non-aggregating subclauses even when this
/// projection drops the name).
pub(crate) fn check_where_subclause(
    scope: &SubclauseScope<'_>,
    demoted_imports: &Imports,
    w: &Expr,
) -> Result<()> {
    if is_agg_expr(w) {
        if !scope.aggregating() {
            return reject_agg_in_pred(w);
        }
        check_subclause_agg_leaves(scope, w, demoted_imports, "WHERE aggregation")
    } else {
        check_aggregating_subclause(scope, w, "WHERE")
    }
}

/// An ORDER BY aggregation whose argument names another item's *aggregate*
/// output (`RETURN sum(a) AS a … ORDER BY sum(a) + 1`) reads a projected
/// aggregate as its own input — Neo4j rejects the same-clause shadowing with
/// 42001 SyntaxError. Only variables inside the aggregate calls are tested:
/// a projected aggregate referenced elsewhere in the key (`ORDER BY a + 1`)
/// is an ordinary read of that column.
fn reject_shadowed_aggregate_argument(scope: &SubclauseScope<'_>, expr: &Expr) -> Result<()> {
    // A subclause expression that *is* a projection item is that item, not a
    // same-clause reference (`RETURN sum(a) AS a ORDER BY sum(a)` is legal;
    // live 2026.10 rejects only an aggregate embedded in a larger key).
    let aggregate_aliases: Vec<String> = scope
        .items
        .iter()
        .zip(&scope.names)
        .filter(|(item, _)| is_agg_expr(&item.expr))
        .map(|(_, name)| name.clone())
        .collect();
    reject_call_referencing(scope.items, expr, &aggregate_aliases, || {
        Error::syntax(
            "InvalidAggregation: ORDER BY aggregation references an aggregate \
             projected in the same clause",
        )
    })
}

/// The subclause leaf predicate — [`leaf_allowed_as_group`]'s grouping-key
/// answer (an exact key, a `*` key over a variable or a single-hop property
/// leaf, a CALL-subquery import, a property of a bare-variable key) plus
/// the one delta a subclause's own row adds: a leaf resolves through a
/// projected output name (an alias — GroupByAcceptance [17]/[76]/[90]).
/// A leaf whose shape names no resolvable base (a chained property
/// `a.p.q`) stays admitted only by the exact-key arm — it fails closed,
/// never by default.
fn leaf_allowed_in_subclause(
    leaf: &Expr,
    group_keys: &[&Expr],
    output_names: &[String],
    imports: &Imports,
) -> bool {
    if leaf_allowed_as_group(leaf, group_keys, imports) {
        return true;
    }
    let Some(base) = leaf_root_name(leaf) else {
        return false;
    };
    base.with_str(|text| output_names.iter().any(|name| name == text))
}

#[cfg(test)]
mod projection_mode_tests {
    use super::*;
    use crate::binding::Binding;
    use relate_names::SmallName;

    #[test]
    fn subclause_scope_mode_reflects_aggregation_and_star() {
        let mut outer = Env::new();
        outer.insert("a".to_string(), Binding::Value);
        let imports = Imports::new();

        let plain_items = [Projection {
            expr: Expr::Variable(SmallName::from_name("a")),
            alias: None,
            source_text: None,
        }];
        let plain = SubclauseScope::new(&plain_items, None, false, &imports, &outer);
        assert_eq!(plain.mode, ProjectionMode::Plain);
        assert!(!plain.aggregating());
        assert!(plain.row_dropped().is_empty());

        let distinct = SubclauseScope::new(&plain_items, None, true, &imports, &outer);
        assert_eq!(
            distinct.mode,
            ProjectionMode::Aggregating { drops_row: true }
        );
        assert!(distinct.aggregating());

        let star_items = [Projection {
            expr: Expr::Star,
            alias: None,
            source_text: None,
        }];
        let distinct_star = SubclauseScope::new(&star_items, None, true, &imports, &outer);
        assert_eq!(
            distinct_star.mode,
            ProjectionMode::Aggregating { drops_row: false }
        );
        assert!(distinct_star.row_dropped().is_empty());
    }
}
