//! The group path: [`aggregate_ex`] builds the groups (explicit `GROUP BY`
//! keys or the implicit non-aggregating projection items), folds each one,
//! and parks its `ORDER BY` keys and HAVING predicate — plus the `*`
//! key desugaring both paths share.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use relate_core::{Result, Value};
use relate_ir::{Expr, Projection};
use relate_names::SmallName;

use crate::eval::{eval, eval_row_invariant, is_agg_expr};
use crate::overlay::ExecGraph;
use crate::row::{Row, RowNames};

use super::super::classification::WhereMode;
use super::super::order::{park_order_keys, OrderKeys};
use super::super::scope::{has_duplicate_names, visible_keys_excluding};
use super::super::stream::RowStream;
use super::bill::{GroupBill, InputBill};
use super::eval::{agg_eval, AggScope};
use super::key::KeyTuple;
use super::seed::{base_role, ItemRole, SeedStore, Taken};
use super::stream::discover;
use super::table::{GroupTable, Landing};

/// How a keyless aggregating `WITH` (no explicit `GROUP BY` and no
/// non-aggregating key items) behaves over an empty input:
/// - [`Self::Identity`]: emit the single phantom identity row (top-level
///   queries and `CALL` subqueries).
/// - [`Self::Drop`]: emit zero rows (expression subqueries `COLLECT` /
///   `COUNT` / `EXISTS` with at least one outer non-value binding, where
///   outer bindings act as implicit grouping keys without being rewritten
///   onto `WITH` items or hashed per row).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EmptyKeylessAgg {
    #[default]
    Identity,
    Drop,
}

/// The implicit grouping key expressions of a projection with no explicit
/// `GROUP BY`: every non-aggregating projection item (`*` included).
fn implicit_key_exprs(items: &[Projection]) -> impl Iterator<Item = &Expr> {
    items
        .iter()
        .filter(|p| !is_agg_expr(&p.expr))
        .map(|p| &p.expr)
}

/// Whether an implicit-grouping projection (`group_by == None`) has no
/// grouping keys — the one keyless-aggregation predicate shared by
/// [`Aggregation::open`], `ProjectionClass::group_subclauses`, and the
/// `MATCH`-fold guard in `match_arm`.
pub(crate) fn is_implicitly_keyless(items: &[Projection]) -> bool {
    implicit_key_exprs(items).next().is_none()
}

/// ADR-0453's one WHERE split, one mode: an aggregating path whose WHERE
/// carries aggregate calls takes it as HAVING — evaluated once per group
/// through [`agg_eval`] (aggregate calls fold the group, non-aggregate
/// leaves read the projected row), a group's predicate value parks under
/// its hidden column and the finish tail drops the paged rows whose value
/// is not true; false and null drop, a non-boolean value is the typed
/// rejection live raises (22N01) rather than a silent drop, and a
/// predicate evaluation error aborts the statement — the same
/// convert-or-raise policy the ordinary WHERE positions read
/// (ADR-0458 §7, [`crate::eval::predicate_value_holds`]), applied where
/// the filter runs. Every other
/// WHERE form — any WHERE on a non-aggregating path included — stays the
/// plain post-merge filter: the projection applies it to the emitted
/// rows, not the group, and the aggregation retains only what it reads
/// in the seed, so an emitted row still carries the grouping keys the
/// predicate names (`GROUP BY a.p WHERE a.p > 0`).
/// The projection's per-group subclause state, bundled to keep
/// [`aggregate_ex`] under the argument-count lint.
pub(crate) struct GroupSubclauses<'a> {
    /// The projection's `ORDER BY` key list with its per-key alias-scope
    /// decision. The group is the only place a key's aggregate calls can be
    /// answered, so each output row parks them through [`park_order_keys`]
    /// for the sort to read back.
    pub order: &'a OrderKeys<'a>,
    /// The clause's one trailing WHERE, as the one value ADR-0453's
    /// split decides — the HAVING plan or the plain predicate; the seed
    /// keeps what either reads ([`WhereMode::predicate`]).
    pub where_mode: Option<&'a WhereMode<'a>>,
    /// ADR-0453: an importing subquery's scope row — the seed the phantom
    /// keyless group over an emptied input uses, so a non-aggregate leaf
    /// naming an import (`sum(y) + tax` with no rows left) reads the
    /// import's value instead of null. `None` at every other scope. A
    /// [`Cow`]: the merge paths borrow the row they were handed, and a
    /// streamed `MATCH` fold owns its snapshot — the fold outlives the
    /// clause loop's working scope, whose bindings the borrow would
    /// otherwise pin.
    pub import_scope: Option<std::borrow::Cow<'a, Row>>,
    /// The star-excluded VALUE bindings — the projection class's own
    /// set, empty when nothing is excluded.
    pub star_excluded: &'a HashSet<String>,
    /// Whether a keyless aggregation over an empty input emits the phantom
    /// identity row ([`EmptyKeylessAgg::Identity`]) or zero rows
    /// ([`EmptyKeylessAgg::Drop`], for aggregating `WITH` inside an
    /// expression subquery with outer non-value bindings).
    pub empty_keyless_agg: EmptyKeylessAgg,
}

impl<'a> GroupSubclauses<'a> {
    /// The expressions the subclauses contribute to a seed or a
    /// discovery pass — the ORDER BY keys, then the trailing WHERE's
    /// predicate whichever arm it takes — one chain every caller reads
    /// instead of each rebuilding it from the mode's halves.
    pub(super) fn where_exprs(&self) -> impl Iterator<Item = &'a Expr> + '_ {
        self.order
            .exprs()
            .chain(self.where_mode.map(WhereMode::predicate))
    }

    /// The test construction: no trailing WHERE, no import scope,
    /// nothing star-excluded — the defaults every hand-built group in
    /// the test modules runs with, the empty exclusion set being the
    /// one shared [`empty_name_set`](super::super::scope::empty_name_set),
    /// so a new field lands here once instead of in every test module's
    /// literal.
    #[cfg(test)]
    pub(crate) fn bare(order: &'a OrderKeys<'a>) -> Self {
        Self {
            order,
            where_mode: None,
            import_scope: None,
            star_excluded: super::super::scope::empty_name_set(),
            empty_keyless_agg: EmptyKeylessAgg::Identity,
        }
    }
}
/// One aggregating projection, fed a row at a time: [`Self::open`] does the
/// plan setup, [`Self::offer`] folds one row into its group, and
/// [`Self::finish`] emits the group rows (`ORDER BY` keys and the HAVING
/// predicate's value parked, every group kept — the finish tail pages and
/// filters). The graph is passed per call, as the accumulators take it.
pub(crate) struct Aggregation<'a> {
    items: &'a [Projection],
    params: &'a BTreeMap<String, Value>,
    /// The subclause bundle, held whole — the ORDER BY keys, the
    /// trailing WHERE's mode and the import scope are declared once, in
    /// [`GroupSubclauses`], and read through it.
    subclauses: GroupSubclauses<'a>,
    key_exprs: Vec<Cow<'a, Expr>>,
    /// How each projection item is answered at the finish (a kept key
    /// value, the folded sites, or the seed row) — decided once at plan
    /// time.
    roles: Vec<ItemRole>,
    /// The groups: key index, seeds (the first-row columns the finish
    /// reads), and accumulator columns — see [`GroupTable`] for the
    /// per-group layout and what each group costs.
    groups: GroupTable<'a>,
    /// ADR-0463 (LABS-781): the group table is one retaining container.
    /// Each landed group grows one running total enforced at the per-value
    /// cap, so a high-cardinality key set refuses at ~the cap while the
    /// groups land. A row that joins an existing group adds nothing: the
    /// group keeps constant-size accumulators, never its rows. (A
    /// retaining aggregate — `collect`, a percentile, a DISTINCT call —
    /// charges its operands to the same total as they settle.)
    bill: GroupBill,
    /// The input vector's bill, released row by row as payloads move into
    /// the group table; inert when workspace accounting is off.
    input: InputBill,
}

impl<'a> Aggregation<'a> {
    /// Plan setup. `group_by` (ADR-0993) carries the clause's grouping policy:
    /// `GroupBy::Infer` derives keys from the non-aggregating projection items,
    /// `GroupBy::ExplicitEmpty` is the empty grouping set (`GROUP BY ()`: one
    /// global group), and `GroupBy::ExplicitKeys` names the explicit keys.
    /// `rows` supplies the first-row shape for the `*` key desugar and the held
    /// input vector to bill (`aggregate_ex` passes the feed's probe; a streamed
    /// fold passes none).
    pub(crate) fn open(
        graph: &ExecGraph<'_>,
        rows: &[Row],
        items: &'a [Projection],
        group_by: &'a relate_ir::GroupBy,
        params: &'a BTreeMap<String, Value>,
        subclauses: GroupSubclauses<'a>,
    ) -> Result<Self> {
        // The grouping strategy is loop-invariant: decide once whether the
        // key comes from the explicit `group_by` expressions or from the
        // inferred non-aggregating projection items.
        let key_exprs = desugar_star_keys_over(
            graph,
            match group_by {
                relate_ir::GroupBy::ExplicitEmpty => Vec::new(),
                relate_ir::GroupBy::ExplicitKeys(keys) => keys.iter().map(Cow::Borrowed).collect(),
                relate_ir::GroupBy::Infer => implicit_key_exprs(items).map(Cow::Borrowed).collect(),
            },
            rows,
            subclauses.star_excluded,
        );
        // One row for an empty input only when there are no grouping keys
        // at all: implicit grouping over an all-aggregate projection, an
        // explicit empty grouping set (`GROUP BY ()`), or an explicit empty
        // `ALL` (which lowers to no keys). An explicit non-empty key set
        // has no group to emit for an empty input, so it yields zero rows --
        // emitting the phantom global group there would invent a row with
        // no key values. A `*` item counts as a key: it carries every
        // in-scope variable (ADR-0198).
        let keyless = key_exprs.is_empty();
        // The aggregate calls the projection evaluates — items, ORDER BY
        // keys, HAVING — found once, so every group streams its input
        // through constant-size accumulators instead of retaining its rows.
        let accs = discover(
            graph,
            items
                .iter()
                .filter(|item| base_role(item) == Some(ItemRole::Aggregate))
                .map(|item| &item.expr),
            subclauses.where_exprs(),
            params,
        )?;
        // The input vector stays allocated until the fold finishes. Bill it
        // up front, then hand each row's payload to the group map as it
        // moves. A generated feed holds no input vector: nothing to bill,
        // nothing to release row by row.
        let input = InputBill::open(rows)?;
        // What a group keeps of its first row (see `seed`). The plain
        // WHERE is evaluated after emission, against the emitted row — the
        // seed keeps what it reads so the row still carries the grouping
        // keys it names.
        let (seeds, roles) = SeedStore::planned(
            items,
            &key_exprs,
            subclauses.where_exprs().chain(accs.seed_reads()),
        );
        let mut this = Self {
            items,
            params,
            subclauses,
            key_exprs,
            roles,
            groups: GroupTable::new(seeds, accs),
            bill: GroupBill::open(graph)?,
            input,
        };
        // A keyless aggregation has exactly one group whose key is the
        // empty set: seed it here, through the same charge sequence a row
        // landing pays, and every input row lands in it — the empty input
        // keeps the seed as its phantom group (the ADR-0453 import scope's
        // stand-in) and no post-loop insertion is needed. When
        // `empty_keyless_agg` is `Drop` (an expression subquery's
        // aggregating `WITH` with outer bindings), skip the pre-seeded
        // group so 0 input rows emit 0 output rows while >= 1 input rows
        // still land into a single keyless group without hashing outer
        // variables.
        if keyless && this.subclauses.empty_keyless_agg == EmptyKeylessAgg::Identity {
            this.groups.open_keyless(graph, &mut this.bill)?;
        }
        Ok(this)
    }

    /// The bytes the group table has billed to the running total so far
    /// (the charging seam the memory-shape tests read).
    #[cfg(test)]
    pub(crate) fn billed_bytes(&self) -> u64 {
        self.bill.total()
    }

    /// Fold the batch stream into the groups — the aggregation's
    /// batch-consuming entry (ADR-0660): it pulls one bounded batch at a
    /// time and holds only the group table, charged as each row lands
    /// (ADR-0463). Nothing of the input is retained.
    pub(crate) fn consume(
        &mut self,
        graph: &ExecGraph<'_>,
        stream: &mut RowStream<'_>,
    ) -> Result<()> {
        while let Some(batch) = stream.next_batch()? {
            for row in batch {
                self.offer(graph, row)?;
            }
        }
        Ok(())
    }

    /// Whether this aggregation has no grouping keys (scalar aggregation).
    pub(crate) fn is_ungrouped(&self) -> bool {
        self.key_exprs.is_empty()
    }

    /// Whether any `ORDER BY` or `WHERE` (`HAVING`) subclause carries an
    /// aggregate call that must observe every input row.
    pub(crate) fn has_subclause_aggregates(&self) -> bool {
        self.subclauses.where_exprs().any(is_agg_expr)
    }

    /// Projection items folded by this aggregation.
    pub(crate) fn items(&self) -> &[Projection] {
        self.items
    }

    /// Fold one input row into its group.
    pub(crate) fn offer(&mut self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        let Self {
            params,
            key_exprs,
            groups,
            bill,
            input,
            ..
        } = self;
        let params = *params;
        graph.cancel_tick()?;
        // Star-free after the desugar in `open`: one `eval` per key.
        let (key, key_values) = KeyTuple::of(key_exprs.len(), |i| {
            eval(graph, &row, &key_exprs[i], params)
        })?;
        input.release(&row)?;
        // The landing bills what the row adds, ahead of the landing (see
        // [`GroupTable::land`]); the row's own payload is then spent into
        // the accumulators and, for the seed columns, the seed store.
        let landing = groups.land(graph, bill, key, &key_values, &row)?;
        let (group, as_seed) = match landing {
            Landing::Existing { group, as_seed } => (group, as_seed),
            Landing::New { group } => (group, true),
        };
        groups.accs.offer(group, graph, &row, params, bill)?;
        // The seed lands once per group: a new group's first row, or the
        // keyless group's. Every other row is spent once the accumulators
        // have it — dropped before the settle, so what a site kept from it
        // is solely the group's and is charged in full.
        if as_seed {
            groups.seeds.land(key_values, row)?;
        } else {
            drop(row);
        }
        groups.accs.settle(group, graph, bill)
    }

    /// Emit the group rows: projected columns, parked `ORDER BY` keys, and
    /// HAVING applied.
    pub(crate) fn finish(self, graph: &ExecGraph<'_>) -> Result<Vec<Row>> {
        let Self {
            items,
            params,
            subclauses,
            roles,
            groups,
            bill,
            input,
            ..
        } = self;
        drop(input);
        let GroupSubclauses {
            order,
            where_mode,
            import_scope,
            star_excluded: _,
            empty_keyless_agg: _,
        } = &subclauses;
        let having = where_mode.and_then(WhereMode::having);
        let mut out = Vec::new();
        // ADR-0463 (LABS-781): the aggregating projection's output
        // container — each emitted group row charges as it lands, ahead of
        // the landing, in its final shape (seed bindings, projected
        // values, aggregate results, parked order keys).
        let mut out_retained = graph.retain_bytes(0)?;
        let GroupTable {
            index,
            mut seeds,
            mut accs,
            ..
        } = groups;
        // Emission order is landing order; the keys are not read again.
        let group_count = index.len();
        drop(index);
        // ADR-0198 ruling 1: a `*` item projects the row's carried
        // variables through alongside the aggregate aliases.
        let has_star = roles.iter().any(|role| matches!(role, ItemRole::Star));
        let item_names: Vec<String> = items
            .iter()
            .enumerate()
            .map(|(i, p)| p.output_name(i))
            .collect();
        let fast_schema =
            (!has_star && !has_duplicate_names(&item_names)).then(|| RowNames::new(&item_names));
        for group in 0..group_count {
            // The group's own first row — narrowed to the columns this
            // finish reads — is the seed every non-aggregate leaf reads;
            // the phantom keyless group over an emptied input has none, so
            // an importing subquery's scope row stands in (ADR-0453) — the
            // imports are per-row constants, present even when the body's
            // rows are gone.
            let Taken {
                row: seed,
                keys: key_values,
            } = seeds.take(group);
            let seed_row = seed.as_ref().or(import_scope.as_deref());
            let folded = accs.finish_group(group, graph, seed.as_ref(), params);
            let mut n =
                if let Some(schema) = fast_schema
                    .as_ref()
                    .filter(|_| seed_row.is_none_or(Row::is_empty))
                {
                    let mut values = Vec::with_capacity(item_names.len());
                    for (p, role) in items.iter().zip(&roles) {
                        let val = match *role {
                            ItemRole::Star => continue,
                            ItemRole::Aggregate => agg_eval(
                                graph,
                                AggScope::of_group(&folded, seed_row),
                                &p.expr,
                                params,
                            )?,
                            ItemRole::Key(slot) => key_values[slot].clone(),
                            ItemRole::Leaf => match seed_row {
                                Some(row) => eval(graph, row, &p.expr, params)?,
                                None => eval_row_invariant(&p.expr, graph, params)?
                                    .unwrap_or(Value::Null),
                            },
                        };
                        values.push(val);
                    }
                    Row::from_names(schema, values)
                } else {
                    let mut n = seed_row.cloned().unwrap_or_default();
                    if has_star {
                        // The variables `*` carries are already in the first-row
                        // seed; keep the internal `__*` names out of the projected
                        // row, the same filter the non-aggregating `*` path applies.
                        n.retain(|name, _| !graph.is_internal_key(name));
                    }
                    for (i, (p, role)) in items.iter().zip(&roles).enumerate() {
                        let val = match *role {
                            ItemRole::Star => continue,
                            ItemRole::Aggregate => agg_eval(
                                graph,
                                AggScope::of_group(&folded, seed_row),
                                &p.expr,
                                params,
                            )?,
                            ItemRole::Key(slot) => key_values[slot].clone(),
                            ItemRole::Leaf => match seed_row {
                                Some(row) => eval(graph, row, &p.expr, params)?,
                                None => eval_row_invariant(&p.expr, graph, params)?
                                    .unwrap_or(Value::Null),
                            },
                        };
                        n.insert_name(&item_names[i], val);
                    }
                    n
                };
            // Park the `ORDER BY` keys beside the projected columns, through
            // the same decision and writer every other projection path uses.
            // A key reads `n`, the projected row, so an aggregate call in it
            // reads this group's resolved value and the deprecated
            // implicit-grouping shapes still answer from their item; a key
            // reading outside the grouping scope orders as null — the
            // grouped answer's null, `GroupByAcceptance` [86] — while a
            // key over names the projection outputs fails the statement
            // on its own error, as live Neo4j raises.
            park_order_keys(order, &mut n, |expr, scope| {
                agg_eval(
                    graph,
                    AggScope::of_group(&folded, Some(scope)),
                    expr,
                    params,
                )
            })?;
            // HAVING (ADR-0453): the aggregating WHERE, answered per group
            // with the same scope an ORDER BY key gets — but not applied
            // here. The clause's grammar pages first (`WITH projection
            // [ORDER BY] [SKIP] [LIMIT] [WHERE]`), so the value parks
            // under its hidden column and the finish tail filters the
            // paged rows on it, the same position the plain trailing
            // WHERE's page filter takes; the emission keeps every group.
            // The parked value keeps its raw form — the tail applies the
            // one predicate policy (ADR-0458 §7: not-true drops, a
            // non-boolean is the typed rejection live raises, 22N01)
            // where the filter runs.
            if let Some(plan) = having {
                let keeps = agg_eval(
                    graph,
                    AggScope::of_group(&folded, Some(&n)),
                    plan.predicate(),
                    params,
                )?;
                n.insert_name(plan.parked(), keeps);
            }
            // The resolved aggregate values are shared with `n` until the
            // folded group lets go; drop it so the output row's landing
            // charge sees the payloads it solely owns.
            drop(folded);
            out_retained.add_row(graph, n.values())?;
            out.push(n);
        }
        drop(bill);
        Ok(out)
    }
}

/// The loop over [`Aggregation`]: open over the stream's own shape, fold its
/// batches, and answer the group rows.
pub(crate) fn aggregate_ex<'a>(
    graph: &ExecGraph<'_>,
    mut stream: RowStream<'a>,
    items: &'a [Projection],
    group_by: &'a relate_ir::GroupBy,
    params: &'a BTreeMap<String, Value>,
    subclauses: GroupSubclauses<'a>,
) -> Result<Vec<Row>> {
    // The shape (a `*` key's expansion, the held input vector's bill) is
    // read from the rows already in hand before the walk starts; a produced
    // source has none, and a `*` key never reaches it (a star aggregation
    // takes no folded feed).
    let mut aggregation =
        Aggregation::open(graph, stream.probe(), items, group_by, params, subclauses)?;
    aggregation.consume(graph, &mut stream)?;
    aggregation.finish(graph)
}

/// ADR-0198 ruling 1: desugar a `*` key ONCE, before the row loop, into
/// one `Expr::Variable` key per visible column of the FIRST row, sorted
/// by name so the key does not depend on column insertion order (the
/// same expansion the non-aggregating projection path does), with the
/// star-excluded VALUE bindings dropped from the carried keys — the
/// class's own exclusion set, empty when nothing is excluded. Pipeline
/// rows carry a uniform scope per clause, so every row in one
/// aggregation input has the same visible column set -- the positional
/// key vector already relies on that homogeneity. Expanding here keeps
/// the hot loop on the plain `eval` path: no per-key Star arm, no
/// per-row collect+sort. Empty input has no first row to expand from;
/// the unexpanded `*` then only keeps `keyless` false (a star key means
/// keys exist), and the row loop never runs.
pub(crate) fn desugar_star_keys_over<'a>(
    graph: &ExecGraph<'_>,
    key_exprs: Vec<Cow<'a, Expr>>,
    rows: &[Row],
    star_excluded: &HashSet<String>,
) -> Vec<Cow<'a, Expr>> {
    let Some(first) = rows.first() else {
        return key_exprs;
    };
    if !key_exprs.iter().any(|k| matches!(&**k, Expr::Star)) {
        return key_exprs;
    }
    let mut carried = visible_keys_excluding(graph, first, star_excluded);
    carried.sort();
    // Row keys (String) enter the IR's name domain at construction.
    let star_keys: Vec<Expr> = carried
        .into_iter()
        .map(|name| Expr::Variable(SmallName::from_name(&name)))
        .collect();
    let mut expanded = Vec::with_capacity(key_exprs.len() + star_keys.len());
    for k in key_exprs {
        if matches!(&*k, Expr::Star) {
            expanded.extend(star_keys.iter().cloned().map(Cow::Owned));
        } else {
            expanded.push(k);
        }
    }
    expanded
}
