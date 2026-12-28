//! The ORDER BY family of the projection: the parked-key model
//! ([`OrderKeys`], [`park_order_keys`], [`unpark_order_keys`]), the sort
//! entry point and its top-k selection, the paging stages, and the
//! SKIP/LIMIT bound resolution — split from `project.rs` (LABS-781's
//! stellar round: the order family is the projection's sibling concern,
//! not a section of it).

use std::cell::RefCell;
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, HashSet};

use relate_core::{Error, Result, Value};
use relate_ir::{Expr, Projection};
use relate_names::SmallName;

use crate::eval::{eval, is_agg_expr};
use crate::overlay::ExecGraph;
use crate::row::{Row, RowRung, SchemaKey};

use super::scope::is_star_item;
use super::scope::{projection_names, projects_name, result_column};

/// Whether an `ORDER BY` key must read the projected row even when its
/// expression is verbatim a projection item.
///
/// Every key is evaluated against the projected row (see
/// [`park_order_keys`]); this decision names the shapes that may not fall
/// back to the item they match: a bare variable naming a projected column is
/// a reference to that column, a key with an aggregate call folds the group,
/// and an explicit `GROUP BY` (including `GROUP BY ALL`) establishes the
/// alias scope for every key (`GroupByAcceptance [73]`). Every other key
/// keeps the deprecated implicit-grouping resolution — one that is exactly a
/// projection item expression is answered from that item
/// (`ProjectionSubclauseDeprecation`).
fn order_key_alias_scoped(expr: &Expr, items: &[Projection], scope: KeyScope) -> bool {
    scope.explicit_grouping()
        || is_agg_expr(expr)
        || matches!(expr, Expr::Variable(name) if projects_name(items, name))
}

/// A `__` column-name prefix no column of the scope starts with, so a
/// parked sort key can never overwrite — or be read back as — a user
/// alias. The `__` namespace is where internal columns live, and a user
/// alias is allowed to spell one (`AS __ord0`).
fn uncolliding_parked_prefix(graph: &ExecGraph<'_>, columns: &[String]) -> String {
    graph.uncolliding_prefix("__ord", columns.iter().map(String::as_str))
}

/// One projection's `ORDER BY` keys, each with its resolved scope decision
/// and the parked column it is written under. Every projection path parks its
/// keys at projection time — through [`park_order_keys`] for the ordinary
/// path, [`parked_values`] for the sink and `park_values` for the fold — so
/// the one sort entry point reads them back instead of re-evaluating
/// anything.
pub(crate) struct OrderKeys<'a> {
    plan: Vec<KeyPlan<'a>>,
    park_cache: RefCell<Option<(SchemaKey, RowRung)>>,
}

/// One key's row-independent plan: the key itself, the projected column it
/// may answer from, and the parked column its value is written under — one
/// entry per key, never index-aligned companions.
struct KeyPlan<'a> {
    key: &'a relate_ir::OrderItem,
    /// The projected column a verbatim, non-alias-scoped key answers from;
    /// `None` means the key is evaluated. Resolved once here.
    verbatim: Option<String>,
    /// How a failed evaluation of this key answers. Decided once here; the
    /// one row-dependent arm, [`KeyFailure::NullWhileUnreadable`], settles
    /// null-vs-raise against the scope row when a failure reaches it.
    failure: KeyFailure,
    parked: String,
}

/// The projection-shape facts the key plan reads — the reachable
/// combinations of the alias-scope rule and the aggregating fact, so the
/// degenerate shape (an explicit `GROUP BY` on a projection that does not
/// aggregate, the `GROUP BY`'s presence being a disjunct of the
/// aggregating fact) is unrepresentable and no call site spells positional
/// bools. Derived once on the fields' own side,
/// `ProjectionFields::key_scope`.
#[derive(Clone, Copy)]
pub(crate) enum KeyScope {
    /// A non-aggregating projection: the deprecated implicit-grouping
    /// resolution's keys sort null only while a name they read is
    /// unbound in the scope row.
    Plain,
    /// An aggregating projection without an explicit `GROUP BY`.
    ImplicitAggregate,
    /// An explicit `GROUP BY` — which makes the projection aggregating
    /// and establishes the alias scope for every key (`GroupByAcceptance`
    /// [73]).
    Grouped,
}

impl KeyScope {
    /// Whether an explicit `GROUP BY` establishes the alias scope for
    /// every key.
    fn explicit_grouping(self) -> bool {
        matches!(self, Self::Grouped)
    }

    /// Whether the projection aggregates.
    fn aggregating(self) -> bool {
        matches!(self, Self::ImplicitAggregate | Self::Grouped)
    }
}

/// One key's failure policy — the plan-time half of how a failed
/// evaluation of the key answers; the one row-dependent arm,
/// [`Self::NullWhileUnreadable`], settles null-vs-raise against the scope
/// row when a failure reaches it.
enum KeyFailure {
    /// The statement fails: the key reads only names the projection
    /// outputs, so its evaluation error is the statement failure live
    /// Neo4j raises (22G03).
    Raise,
    /// A null sort key, never a statement failure: the key belongs to an
    /// aggregating context — a key of an aggregating projection reading
    /// outside its grouping scope, where the grouped answer resolves the
    /// read as null (`GroupByAcceptance` [86]), or a key carrying an
    /// aggregate call over a name the projection does not output, whose
    /// fold error is a null key.
    NullOnEvaluation,
    /// The deprecated implicit-grouping resolution: a scalar key of a
    /// non-aggregating projection reading a name the projection does not
    /// output. Its failure sorts null only while a name the key reads is
    /// unbound in the scope row — the one shape the resolution covers, a
    /// value the row cannot supply; once every read name is bound the key
    /// is evaluated like any other, so its error is the statement failure
    /// live Neo4j raises.
    NullWhileUnreadable,
}

impl KeyFailure {
    /// Whether this key's failed evaluation against `scope` is a null sort
    /// key instead of the statement's failure.
    fn sorts_null(&self, expr: &Expr, scope: &Row) -> bool {
        match self {
            Self::Raise => false,
            Self::NullOnEvaluation => true,
            Self::NullWhileUnreadable => reads_name_unbound(expr, scope),
        }
    }
}

/// The failure policy of one key over a scope the projection (or column
/// list) may not cover: [`KeyFailure::Raise`] when every name the key
/// reads is covered; a failed evaluation answering as the grouping
/// scope's null for a key of an aggregating projection, or one carrying
/// an aggregate call, that reads outside; and
/// [`KeyFailure::NullWhileUnreadable`] for a scalar key of a
/// non-aggregating projection.
fn key_failure(expr: &Expr, reads_outside: bool, scope: KeyScope) -> KeyFailure {
    if !reads_outside {
        KeyFailure::Raise
    } else if scope.aggregating() || is_agg_expr(expr) {
        KeyFailure::NullOnEvaluation
    } else {
        KeyFailure::NullWhileUnreadable
    }
}

/// [`reads_name_outside`]'s runtime twin: whether `expr` reads a name the
/// scope row does not bind — the unavailable value the deprecated
/// implicit-grouping resolution sorts as null. The same correlated walk,
/// tested against the row instead of the plan-time column vocabulary.
fn reads_name_unbound(expr: &Expr, row: &Row) -> bool {
    !relate_ir::all_correlated_vars_satisfy(expr, |name| row.contains_key(name))
}

impl<'a> OrderKeys<'a> {
    /// Every key's plan, verbatim resolution included — for callers that
    /// evaluate keys against a projected row. The per-key scope depends only
    /// on the key expressions, the items and the projection's `scope`
    /// shape, never on a row, so the decision is taken once here.
    pub(crate) fn new(
        graph: &ExecGraph<'_>,
        keys: &'a [relate_ir::OrderItem],
        items: &'a [Projection],
        scope: KeyScope,
    ) -> Self {
        Self::over_names(
            graph,
            keys,
            || projection_names(items),
            scope,
            |expr| {
                if order_key_alias_scoped(expr, items, scope) {
                    None
                } else {
                    verbatim_column(items, expr)
                }
            },
        )
    }

    /// The folded-aggregate path's plan: parked names only, no verbatim
    /// table — every key resolves statically from its folded source
    /// column ([`folded_order_names`]) through `park_values`, so the
    /// plan's failure policy is never consulted on this path. The fold
    /// aggregates without a `GROUP BY`, hence the implicit scope.
    pub(crate) fn folded(
        graph: &ExecGraph<'_>,
        keys: impl IntoIterator<Item = &'a relate_ir::OrderItem>,
        items: &'a [Projection],
    ) -> Self {
        Self::over_names(
            graph,
            keys,
            || projection_names(items),
            KeyScope::ImplicitAggregate,
            |_| None,
        )
    }

    /// Every key's plan over a row scope's real column vocabulary — the
    /// catalog ordering path (`SHOW … YIELD … ORDER BY`): the rows are
    /// their own scope (a `YIELD` key names an output column, so parking
    /// reads the row itself), and the parked prefix's collision guard and
    /// the failure policy are decided by the columns the composed
    /// rows actually carry, never by a projection item list this path
    /// does not have. No verbatim table: with no projection items to
    /// answer from, every key is evaluated against the row — a
    /// non-aggregating scope, so an outside-reading key's failure is
    /// [`KeyFailure::NullWhileUnreadable`] and the row decides it.
    pub(crate) fn over_columns(
        graph: &ExecGraph<'_>,
        keys: &'a [relate_ir::OrderItem],
        columns: Vec<String>,
    ) -> Self {
        Self::over_names(graph, keys, || columns, KeyScope::Plain, |_| None)
    }

    /// The one plan construction every constructor lands in: the scope's
    /// column vocabulary is derived lazily — with no keys nothing is
    /// parked, so the name list, the collision-guarded prefix and the
    /// per-key failure policy are never built (a nested body would
    /// otherwise rebuild them on every pass of every projection it
    /// runs) — then a parked name per key over that vocabulary (the
    /// projected item names for a projection, the row's own columns for
    /// the catalog path), the failure policy the columns and `scope`
    /// decide, and the verbatim column the caller's resolver finds,
    /// resolved in one construction, never patched by position
    /// afterwards — the column-scope path's keys are all evaluated, the
    /// folded path's values are supplied by `park_values`.
    fn over_names(
        graph: &ExecGraph<'_>,
        keys: impl IntoIterator<Item = &'a relate_ir::OrderItem>,
        columns: impl FnOnce() -> Vec<String>,
        scope: KeyScope,
        verbatim: impl Fn(&Expr) -> Option<String>,
    ) -> Self {
        let mut keys = keys.into_iter().peekable();
        if keys.peek().is_none() {
            return Self {
                plan: Vec::new(),
                park_cache: RefCell::new(None),
            };
        }
        let columns = columns();
        let prefix = uncolliding_parked_prefix(graph, &columns);
        Self {
            plan: keys
                .enumerate()
                .map(|(index, key)| KeyPlan {
                    key,
                    verbatim: verbatim(&key.expr),
                    failure: key_failure(&key.expr, reads_name_outside(&key.expr, &columns), scope),
                    parked: format!("{prefix}{index}"),
                })
                .collect(),
            park_cache: RefCell::new(None),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.plan.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.plan.is_empty()
    }

    /// Every key expression a [`park_order_keys`] closure can be handed —
    /// the discovery pass reads the aggregate calls out of exactly these.
    pub(crate) fn exprs(&self) -> impl Iterator<Item = &'a Expr> + '_ {
        self.plan.iter().map(|planned| &planned.key.expr)
    }

    /// Whether every key can be evaluated against a scope row containing only
    /// `allowed` (the projected item aliases): either the key resolves
    /// verbatim from a projected column, or it is non-scope-bearing and every
    /// variable it reads is in `allowed`.
    pub(crate) fn all_keys_within(&self, allowed: &HashSet<String>) -> bool {
        self.plan.iter().all(|planned| {
            planned.verbatim.is_some()
                || (!planned.key.expr.any(&mut relate_ir::Expr::is_scope_bearing)
                    && crate::eval::expr_within(&planned.key.expr, allowed))
        })
    }

    fn iter(&self) -> impl Iterator<Item = &relate_ir::OrderItem> {
        self.plan.iter().map(|planned| planned.key)
    }

    /// The parked column of key `index`.
    pub(crate) fn name(&self, index: usize) -> &str {
        &self.plan[index].parked
    }

    /// Key `index`'s value against `scope`: the verbatim item's column, or
    /// the evaluated expression. The one key policy [`park_order_keys`] and
    /// [`parked_values`] share. A verbatim key's column is a projection
    /// output the scope row carries by contract, so a miss is a bug, not a
    /// reason to sort on a re-evaluated value.
    ///
    /// A key in the deprecated implicit-grouping resolution — one that
    /// reads a name the projection does not output — sorts null only while
    /// a name it reads is unbound in the scope row, the value the row
    /// cannot supply; once every read name is bound the key is evaluated
    /// like any other, so its error is the statement failure live Neo4j
    /// raises. A key that reads only projected columns is alias-scoped, so
    /// a failed evaluation is the statement failure live Neo4j raises
    /// (22G03, e.g. a property access on a projected integer alias under
    /// an explicit `GROUP BY`).
    fn value<F>(&self, index: usize, scope: &Row, key_value: &F) -> Result<Value>
    where
        F: Fn(&Expr, &Row) -> Result<Value>,
    {
        let plan = &self.plan[index];
        if let Some(name) = &plan.verbatim {
            return Ok(result_column(scope, name).clone());
        }
        match key_value(&plan.key.expr, scope) {
            Ok(value) => Ok(value),
            Err(_) if plan.failure.sorts_null(&plan.key.expr, scope) => Ok(Value::Null),
            Err(e) => Err(e),
        }
    }
}

/// Park every `ORDER BY` key of `keys` on `projected`, the row the
/// projection produced, so the later sort reads the values back.
///
/// The projected row is the one evaluation scope: every key resolves names
/// there, so a name the projection re-binds denotes the projected value. The
/// one short-circuit is the deprecated implicit-grouping resolution — a key
/// that is not alias-scoped and whose expression is exactly one of the items
/// verbatim is answered from that item, whose value was computed against the
/// incoming row (`ProjectionSubclauseDeprecation`: `ORDER BY a.p` beside
/// `a.p AS k` keeps the incoming `a.p`, while `ORDER BY n + 2` beside
/// `n.num AS n` reads the projected `n`, as the TCK pins).
///
/// `key_value` evaluates one key against the projected row; a deprecated
/// key's failure sorts null only while the row does not bind a name the
/// key reads, while a bound row's failure — like an alias-scoped key's —
/// propagates ([`OrderKeys::value`]).
pub(crate) fn park_order_keys(
    keys: &OrderKeys<'_>,
    projected: &mut Row,
    key_value: impl Fn(&Expr, &Row) -> Result<Value>,
) -> Result<()> {
    let parked = parked_values(keys, projected, key_value)?;
    park_values(keys, projected, parked);
    Ok(())
}

/// Every key's parked value against `scope`, computed together and returned
/// in key order — the value half of [`park_order_keys`], for a caller that
/// builds the result row's values directly instead of parking onto a scratch
/// row. Evaluating all keys before any is written keeps a later key from
/// reading a parked column an earlier one wrote.
pub(crate) fn parked_values(
    keys: &OrderKeys<'_>,
    scope: &Row,
    key_value: impl Fn(&Expr, &Row) -> Result<Value>,
) -> Result<Vec<Value>> {
    (0..keys.len())
        .map(|index| keys.value(index, scope, &key_value))
        .collect()
}

/// Write each key's resolved value under its parked column. Caches the
/// extended [`RowRung`] for the last seen input schema so uniform batches
/// stamp values in O(1) without per-row string allocations or
/// `RowSchema::appended` locks.
pub(crate) fn park_values(keys: &OrderKeys<'_>, row: &mut Row, parked: Vec<Value>) {
    if keys.is_empty() {
        return;
    }
    debug_assert_eq!(parked.len(), keys.len());
    {
        let cache = keys.park_cache.borrow();
        if let Some((input, rung)) = cache.as_ref() {
            if input.is(row) {
                row.stamp(rung, parked);
                return;
            }
        }
    }
    let all_fresh = (0..keys.len()).all(|index| !row.contains_key(keys.name(index)));
    if all_fresh {
        let input = row.schema_key();
        let rung = RowRung::past(row, (0..keys.len()).map(|index| Some(keys.name(index))));
        row.stamp(&rung, parked);
        *keys.park_cache.borrow_mut() = Some((input, rung));
        return;
    }
    for (index, value) in parked.into_iter().enumerate() {
        row.insert_name(keys.name(index), value);
    }
}

/// Remove the parked `ORDER BY` columns from every row once the sort has
/// consumed them. Tail-parked keys truncate in O(1) and share one target
/// `Arc<RowSchema>` across the batch.
pub(crate) fn unpark_order_keys(keys: &OrderKeys<'_>, rows: &mut [Row]) {
    if keys.is_empty() || rows.is_empty() {
        return;
    }
    Row::retain_by_name_batch(rows, |name| {
        !(0..keys.len()).any(|index| keys.name(index) == name)
    });
}

/// The projected column a key whose expression is exactly `expr` answers
/// from, if any — the documented verbatim resolution for a non-alias-scoped
/// key.
fn verbatim_column(items: &[Projection], expr: &Expr) -> Option<String> {
    items.iter().enumerate().find_map(|(index, item)| {
        (!is_star_item(item) && item.expr == *expr).then(|| item.output_name(index))
    })
}

/// Whether `expr` reads a name no column of the scope carries — for a
/// projection, the item names; for the catalog path, the row's own
/// columns — the deprecated implicit-grouping resolution whose
/// unbindable key sorts null. Comprehension- and reduce-bound
/// identifiers are excluded, and a subquery body contributes only the
/// names it correlates on ([`relate_ir::all_correlated_vars_satisfy`]):
/// a name its own pattern binds is the body's, so a pattern
/// comprehension over a projected column fails the statement instead of
/// sorting null.
fn reads_name_outside(expr: &Expr, columns: &[String]) -> bool {
    !relate_ir::all_correlated_vars_satisfy(expr, |name| {
        columns.iter().any(|column| column == name)
    })
}

/// The resolved ORDER BY of a folded shape: each key's projection item
/// and that item's output name, the pair both consumers actually read
/// (the fold's item lookup and the column rewrite) — so the caller never
/// indexes back into the slice with an unchecked position.
pub(crate) fn folded_order_names<'a>(
    order: &'a [relate_ir::OrderItem],
    items: &'a [Projection],
) -> Option<Vec<(&'a relate_ir::OrderItem, String)>> {
    order
        .iter()
        .map(|key| {
            items
                .iter()
                .enumerate()
                .position(|(index, item)| {
                    !is_star_item(item)
                        && (item.expr == key.expr
                            || matches!(&key.expr, Expr::Variable(name)
                        if name == item.output_name(index).as_str()))
                })
                .map(|item| (key, items[item].output_name(item)))
        })
        .collect()
}

/// Rewrite the ORDER BY onto output columns: each key resolves to its
/// output column through the canonical [`folded_order_names`] (an
/// expression equal to an output item, or a bare reference to an output
/// name), and becomes a reference to that item's column. A key the
/// grouped rows cannot evaluate is `None`.
pub(crate) fn order_on_columns(
    order: &[relate_ir::OrderItem],
    items: &[Projection],
    var: &SmallName,
) -> Option<Vec<relate_ir::OrderItem>> {
    // The rewrite's own precondition, enforced at the boundary: no output
    // column may be named like the pattern's node variable, or a
    // rewritten key resolves against the scan's binding, not the grouped
    // row (the caller no longer has to remember the gate).
    if super::scope::projects_name(items, var) {
        return None;
    }
    Some(
        folded_order_names(order, items)?
            .into_iter()
            .map(|(key, name)| relate_ir::OrderItem {
                expr: Expr::Variable(SmallName::from_name(&name)),
                ascending: key.ascending,
            })
            .collect(),
    )
}

pub(crate) fn cmp_sort_keys(
    keys: &OrderKeys<'_>,
    ka: &[Value],
    ia: usize,
    kb: &[Value],
    ib: usize,
) -> CmpOrdering {
    for (i, o) in keys.iter().enumerate() {
        match ka[i].order_by_cmp(&kb[i]) {
            CmpOrdering::Equal => {}
            ord => return if o.ascending { ord } else { ord.reverse() },
        }
    }
    ia.cmp(&ib)
}

/// Reserve the row buffer, then sample RSS while those rows are still the
/// live workspace and before the key vector is built.
fn hold_sort_rows(rows: &[Row]) -> Result<relate_core::tokens::WorkspaceCharge> {
    let charge = crate::workspace::charge_row_buffer(rows)?;
    relate_core::tokens::peak_hold(relate_core::tokens::peak_families::SORT);
    Ok(charge)
}

fn hold_sort_keys<'a>(
    keys: impl IntoIterator<Item = &'a [Value]>,
) -> Result<relate_core::tokens::WorkspaceCharge> {
    let charge = relate_core::tokens::WorkspaceCharge::retain_with(|| {
        crate::workspace::sort_key_columns(keys)
    })?;
    relate_core::tokens::peak_hold(relate_core::tokens::peak_families::SORT);
    Ok(charge)
}

/// The parked sort keys of one row, in key order. Every projection path
/// parks them by contract ([`result_column`] asserts it).
pub(crate) fn parked_keys(keys: &OrderKeys<'_>, row: &Row) -> Vec<Value> {
    let mut out = Vec::with_capacity(keys.len());
    fill_parked_keys(keys, row, &mut out);
    out
}

/// Refill `out` with the row's parked keys — the one spelling of the key
/// read, for the caller that owns a buffer across rows and the one that
/// builds a fresh vector. The window refills its comparison scratch here,
/// so a row it rejects costs no allocation.
pub(crate) fn fill_parked_keys(keys: &OrderKeys<'_>, row: &Row, out: &mut Vec<Value>) {
    crate::exec::scope::fill_columns(row, (0..keys.len()).map(|index| keys.name(index)), out);
}

/// The one `ORDER BY` application. Every projection path parks its keys at
/// projection time (see [`park_order_keys`]), so this reads them back and
/// never evaluates an expression. `top_k` asks for the first `top_k` rows
/// only — the `LIMIT` selection. A zero page never reaches here: the
/// caller answers it before any container is opened
/// ([`PageBounds::answers_nothing`], read by `project_rows`).
pub(crate) fn sort_rows_by_parked_keys(
    keys: &OrderKeys<'_>,
    rows: &mut Vec<Row>,
    top_k: Option<std::num::NonZeroUsize>,
) -> Result<()> {
    // A clause with no order keys has nothing to *sort*, so the sort's
    // precondition is its own and every caller can gate on its shape
    // alone — but the `LIMIT` selection is not the sort's: it applies
    // whatever the keys are, so a keyless caller asking for `top_k` still
    // gets its first `top_k` rows.
    if keys.is_empty() && top_k.is_none() {
        return Ok(());
    }
    match top_k {
        Some(keep) if keep.get() < rows.len() => {
            *rows = take_parked_top_k(keys, std::mem::take(rows), keep)?;
            Ok(())
        }
        _ => sort_all_rows(keys, rows),
    }
}

/// The ordered window's capacity — `skip + limit` entries — or `None` when
/// there is no `LIMIT` (a `SKIP`-only window is unbounded) or the sum
/// overflows (an overflowing window is unlimited). The one derivation of a
/// window's size: the clause's
/// [`super::classification::ProjectionClass::window_keep`] masks it for the shapes that take no
/// window, and every consumer reads the answer.
pub(crate) fn window_capacity(skip_n: usize, limit_n: Option<usize>) -> Option<usize> {
    limit_n.and_then(|limit_n| skip_n.checked_add(limit_n))
}

/// The full sort behind [`sort_rows_by_parked_keys`]'s unsorted case.
fn sort_all_rows(keys: &OrderKeys<'_>, rows: &mut [Row]) -> Result<()> {
    let _rows = hold_sort_rows(rows)?;
    let mut keyed: Vec<(Vec<Value>, usize)> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (parked_keys(keys, row), index))
        .collect();
    let _keys = hold_sort_keys(keyed.iter().map(|(keys, _)| keys.as_slice()))?;
    keyed.sort_by(|a, b| cmp_sort_keys(keys, &a.0, a.1, &b.0, b.1));
    let mut slot: Vec<Option<Row>> = rows
        .iter_mut()
        .map(|row| Some(std::mem::take(row)))
        .collect();
    for (dest, (_, src)) in keyed.into_iter().enumerate() {
        rows[dest] = slot[src].take().expect("row");
    }
    Ok(())
}

fn take_parked_top_k(
    keys: &OrderKeys<'_>,
    rows: Vec<Row>,
    keep: std::num::NonZeroUsize,
) -> Result<Vec<Row>> {
    let mut rows_charge = hold_sort_rows(&rows)?;
    let mut keyed: Vec<(Vec<Value>, usize, Row)> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let row_keys = parked_keys(keys, &row);
            (row_keys, index, row)
        })
        .collect();
    let mut keys_charge = hold_sort_keys(keyed.iter().map(|(keys, _, _)| keys.as_slice()))?;
    keyed.select_nth_unstable_by(keep.get() - 1, |a, b| {
        cmp_sort_keys(keys, &a.0, a.1, &b.0, b.1)
    });
    keyed.truncate(keep.get());
    keyed.sort_by(|a, b| cmp_sort_keys(keys, &a.0, a.1, &b.0, b.1));
    rows_charge
        .resize_with(|| crate::workspace::row_refs_bytes(keyed.iter().map(|(_, _, row)| row)))?;
    keys_charge.resize_with(|| {
        crate::workspace::sort_key_columns(keyed.iter().map(|(keys, _, _)| keys.as_slice()))
    })?;
    drop(keys_charge);
    drop(rows_charge);
    Ok(keyed.into_iter().map(|(_, _, row)| row).collect())
}

/// A running page over one stream — the per-row twin of
/// [`page`]'s whole-table cut: the `SKIP`/`LIMIT` counters a landing shape
/// consumes one row at a time, so no container re-spells the bounds pair.
pub(crate) struct PageCursor {
    skip_left: usize,
    limit_left: Option<usize>,
}

impl PageCursor {
    pub(crate) fn new(bounds: PageBounds) -> Self {
        Self {
            skip_left: bounds.skip,
            limit_left: bounds.limit,
        }
    }

    /// Whether this row takes a slot: the `SKIP` counter first, then one
    /// `LIMIT` slot. The slot is spent even when a later stage (the
    /// trailing `WHERE`) drops the row — the page is cut before it. A spent
    /// page admits nothing (the funnels stop at [`Self::is_exhausted`], and
    /// the guard keeps a stray offer from underflowing the counter).
    pub(crate) fn admit(&mut self) -> bool {
        if self.skip_left > 0 {
            self.skip_left -= 1;
            return false;
        }
        match self.limit_left.as_mut() {
            Some(0) => false,
            Some(left) => {
                *left -= 1;
                true
            }
            None => true,
        }
    }

    /// Whether the `LIMIT` is spent. Derived from [`Self::remaining_slots`].
    pub(crate) fn is_exhausted(&self) -> bool {
        self.remaining_slots() == Some(0)
    }

    /// Remaining rows (`skip_left + limit_left`) needed before the page can be
    /// exhausted, or `None` when the page carries no `LIMIT` or the sum
    /// overflows ([`window_capacity`]). Returns `Some(0)` when
    /// `limit_left == Some(0)` (including `SKIP n LIMIT 0`), which is the
    /// single source of truth for [`Self::is_exhausted`].
    pub(crate) fn remaining_slots(&self) -> Option<usize> {
        match self.limit_left {
            Some(0) => Some(0),
            Some(limit) => window_capacity(self.skip_left, Some(limit)),
            None => None,
        }
    }

    /// Remaining `SKIP` slots eligible for an O(1) dense-scan jump.
    pub(crate) fn skip_left(&self) -> usize {
        self.skip_left
    }

    /// Consume up to `available` leading `SKIP` slots in O(1) when the producer
    /// jumps over a guaranteed-dense span of rows. Returns the count jumped.
    pub(crate) fn jump_skip(&mut self, available: usize) -> usize {
        let jumped = self.skip_left.min(available);
        self.skip_left -= jumped;
        jumped
    }
}

/// The clause's page bounds: how many leading rows `SKIP` drops and how
/// many `LIMIT` keeps. One named pair, so the feed, the merge paths, the
/// window decision and the finish tail all read `bounds.skip` and
/// `bounds.limit` rather than passing a positional tuple between them.
#[derive(Clone, Copy)]
pub(crate) struct PageBounds {
    pub(crate) skip: usize,
    pub(crate) limit: Option<usize>,
}

impl PageBounds {
    /// Whether this page answers nothing at all — a `LIMIT 0`, whatever the
    /// `SKIP`. The one spelling of the empty page: the merge decides it from
    /// here, and the window decision derives its no-window answer from the
    /// same predicate, so the two cannot disagree about which pages are
    /// empty.
    pub(crate) fn answers_nothing(self) -> bool {
        self.limit == Some(0)
    }

    /// The bounded top-k sort window (`skip + limit`), or `None` when no
    /// `LIMIT` is present, `limit == 0`, or the sum overflows. The one
    /// derivation shared by `ProjectionClass::sort_cut` and `agg_fold`.
    pub(crate) fn window(self) -> Option<std::num::NonZeroUsize> {
        window_capacity(self.skip, self.limit).and_then(std::num::NonZeroUsize::new)
    }

    /// Whether this page cuts anything at all — a `SKIP`, a `LIMIT`, or
    /// both. The one spelling of "the clause pages", so no consumer
    /// re-spells the bounds fields.
    pub(crate) fn is_paged(self) -> bool {
        self.skip > 0 || self.limit.is_some()
    }

    /// A skip-only page: everything before `skip` drops, the rest is kept.
    /// The one spelling of the one-sided bounds, so a `SKIP`- or `LIMIT`-
    /// only stage (the catalog's YIELD paging) never re-spells the literal.
    pub(crate) fn skip(skip: usize) -> Self {
        Self { skip, limit: None }
    }

    /// A limit-only page from the start: the first `limit` rows are kept.
    pub(crate) fn limit(limit: usize) -> Self {
        Self {
            skip: 0,
            limit: Some(limit),
        }
    }

    /// No page at all — the stage that already paged elsewhere reads this
    /// third state by name, so no consumer re-spells the unpaged literal
    /// (a near-miss `limit: Some(0)` is exactly the empty page
    /// [`Self::answers_nothing`] names).
    pub(crate) fn unpaged() -> Self {
        Self {
            skip: 0,
            limit: None,
        }
    }
}

/// The paging stage: drop the first `bounds.skip` rows, keep at most
/// `bounds.limit`. The DISTINCT stage's row-buffer charge is re-measured by
/// the caller against the shrunken buffer — paging itself owns no workspace
/// state.
pub(crate) fn page(mut rows: Vec<Row>, bounds: PageBounds) -> Vec<Row> {
    drop(rows.drain(..bounds.skip.min(rows.len())));
    if let Some(n) = bounds.limit {
        rows.truncate(n);
    }
    rows
}

/// Resolve the SKIP/LIMIT bounds against the empty row. Every paging site —
/// the eager pre-projection stop, the post-merge stage, and the aggregate
/// fold — resolves through this one spelling, each at its own evaluation
/// position, so CIP-27's error ordering is unchanged.
pub(crate) fn resolve_page_bounds(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    skip: Option<&Expr>,
    limit: Option<&Expr>,
) -> Result<PageBounds> {
    let bound = |expr: Option<&Expr>| -> Result<Option<usize>> {
        expr.map(|expr| resolve_page_bound(graph, params, expr))
            .transpose()
    };
    Ok(PageBounds {
        skip: bound(skip)?.unwrap_or(0),
        limit: bound(limit)?,
    })
}

/// Resolve one `SKIP`/`LIMIT` bound expression against the empty row. The
/// one bound spelling [`resolve_page_bounds`] and the catalog stage
/// interpreter share; the caller applies it through [`page`].
pub(crate) fn resolve_page_bound(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    expr: &Expr,
) -> Result<usize> {
    skip_limit_count(&eval(graph, &Row::new(), expr, params)?)
}

pub(crate) fn skip_limit_count(v: &Value) -> Result<usize> {
    // ADR-0175: every FLOAT value is rejected — including 1.0, NaN and
    // ±Infinity (Neo4j's runtime gate rejects every float, 22N03); no
    // truncation.
    let n = match v {
        Value::Int(i) => *i,
        _ => {
            return Err(Error::invalid_argument_type(
                "SKIP/LIMIT must be an integer",
            ))
        }
    };
    if n < 0 {
        // The shared negative-bound wording; this runtime guard keeps its
        // `Execution` class.
        return Err(Error::execution(relate_core::negative_page_bound_text()));
    }
    // The width boundary the negative guard already spells for the low
    // end: the wasm32 surface's 32-bit `usize` would silently truncate a
    // SKIP/LIMIT at or above 2^32 through `as` (a `SKIP 4294967296`
    // skipping nothing), so the cast is explicit and refused instead.
    usize::try_from(n).map_err(|_| {
        Error::execution("IntegerTooLarge: SKIP/LIMIT exceeds the platform row-index width")
    })
}

#[cfg(test)]
mod tests {
    use super::{PageBounds, PageCursor};

    #[test]
    fn remaining_slots_agrees_with_exhausted_for_skip_with_zero_limit() {
        let cursor = PageCursor::new(PageBounds {
            skip: 5,
            limit: Some(0),
        });
        assert!(cursor.is_exhausted());
        assert_eq!(cursor.remaining_slots(), Some(0));

        let mut paged = PageCursor::new(PageBounds {
            skip: 2,
            limit: Some(1),
        });
        assert_eq!(paged.remaining_slots(), Some(3));
        assert!(!paged.admit());
        assert!(!paged.admit());
        assert!(paged.admit());
        assert!(paged.is_exhausted());
        assert_eq!(paged.remaining_slots(), Some(0));

        let unpaged = PageCursor::new(PageBounds::skip(3));
        assert!(!unpaged.is_exhausted());
        assert_eq!(unpaged.remaining_slots(), None);

        let overflowing = PageCursor::new(PageBounds {
            skip: usize::MAX,
            limit: Some(1),
        });
        assert!(!overflowing.is_exhausted());
        assert_eq!(overflowing.remaining_slots(), None);

        let max_skip_zero_limit = PageCursor::new(PageBounds {
            skip: usize::MAX,
            limit: Some(0),
        });
        assert!(max_skip_zero_limit.is_exhausted());
        assert_eq!(max_skip_zero_limit.remaining_slots(), Some(0));
    }
}
