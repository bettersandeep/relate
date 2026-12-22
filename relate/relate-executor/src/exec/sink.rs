//! The match sink's projection: a following `RETURN`/`WITH` the last pattern
//! of a `MATCH` evaluates per path, keeping only the projected row. Split
//! from `project.rs` (the order family's precedent): the sink is the
//! projection's sibling concern — it decides whether the clause can finish in
//! the walk at all — while the ordinary `RETURN`/`WITH` is the merge paths and
//! `project_rows` in `project.rs`, the plan in `classification.rs`, and the
//! landing container, the DISTINCT pass and the tail in `post_merge.rs`.

use std::collections::{BTreeMap, HashSet};

use relate_core::{Result, Value};
use relate_ir::Clause;

use crate::csv::row_with_position_keys;
use crate::eval::{eval, expr_within, is_agg_expr, ClosedSlot};
use crate::overlay::{is_internal_column, ExecGraph};
use crate::row::{Row, RowNames};

use super::classification::{pages_eagerly, ProjectionFields};
use super::expr_safety::cannot_fail_on;
use super::order::{parked_values, OrderKeys};
use super::order_basis::{nearest_basis, order_basis_of, OrderBasis};
use super::scope::{
    has_duplicate_names, is_star_item, projection_names, reads_incoming_only, shadowed_names,
};

/// A following `RETURN`/`WITH` the match sink can evaluate per path.
///
/// Eager `SKIP`/`LIMIT` (no `ORDER BY`, `DISTINCT`, or `WITH` filter) stays
/// on the ordinary projection so a later row's error is not raised (CIP-27).
pub(crate) struct SinkProjection<'a> {
    fields: ProjectionFields<'a>,
    /// The clause's `ORDER BY` keys, parked per row by
    /// [`finish_match_row`]. The sink declines an explicit `GROUP BY` and an
    /// aggregate item, so it only ever sees the implicit-grouping decision.
    order: OrderKeys<'a>,
    /// Row schemas and order-key scope facts derived once from `fields`/`order`.
    analysis: OrderAnalysis,
    /// One run-owned slot per projected item, in item order, each holding
    /// its item's expression: a closed item evaluates once and every row
    /// clones the answer (ADR-0768).
    slots: Vec<ClosedSlot<'a>>,
}

/// Row schemas and order-clause scope analysis derived once when constructing
/// [`SinkProjection`].
struct OrderAnalysis {
    names: RowNames,
    /// Shared schema for the projected items alone, used as the `ORDER BY`
    /// evaluation scope when `keys_read_projected_only` holds.
    item_row_names: RowNames,
    /// Whether every order key reads only the incoming row's bindings.
    keys_read_incoming: bool,
    /// Whether every order key only references projected item aliases (or
    /// `ORDER BY` is absent).
    keys_read_projected_only: bool,
    /// The order the clause's first key names, when a candidate stream of
    /// that order can stop a full window.
    basis: Option<OrderBasis>,
}

impl OrderAnalysis {
    fn derive(fields: &ProjectionFields<'_>, item_names: &[String], order: &OrderKeys<'_>) -> Self {
        let items = fields.items;
        let order_items = fields.order;
        let item_row_names = RowNames::new(item_names);
        if order.is_empty() {
            return Self {
                names: item_row_names.clone(),
                item_row_names,
                keys_read_projected_only: true,
                keys_read_incoming: false,
                basis: None,
            };
        }
        let mut names = item_names.to_vec();
        debug_assert_eq!(names.len(), items.len());
        for index in 0..order.len() {
            names.push(order.name(index).to_string());
        }
        let item_name_set: HashSet<String> = item_names.iter().cloned().collect();
        let keys_read_projected_only = order.all_keys_within(&item_name_set);
        // A name an item rebinds to something else shadows the incoming row's
        // binding; an item that passes the variable through under its own
        // name (`RETURN n`) rebinds it to the same value, so a key reading
        // it reads what the incoming row holds.
        let shadowed = shadowed_names(items);
        let keys_read_incoming = order
            .exprs()
            .all(|expr| reads_incoming_only(expr, &shadowed));
        // Only when every item and the key read nothing but that node (or a
        // literal): the scan stops reading rows past the page, so an
        // expression that could raise on one of them must keep the full scan.
        let mut basis =
            order_basis_of(order_items, items, &shadowed).or_else(|| nearest_basis(fields));
        if let (
            Some(OrderBasis::Property {
                first_page,
                direction: crate::graph::Extremum::Min,
                ..
            }),
            Some(limit),
        ) = (&mut basis, fields.limit)
        {
            if order_items.len() == 1
                && !fields.distinct
                && fields.skip.is_none()
                && fields.where_clause.is_none()
                && limit.is_seek_const()
            {
                *first_page = Some(Box::new(limit.clone()));
            }
        }
        Self {
            names: RowNames::new(&names),
            item_row_names,
            keys_read_projected_only,
            keys_read_incoming,
            basis,
        }
    }
}

impl<'a> SinkProjection<'a> {
    pub(crate) fn fields(&self) -> &ProjectionFields<'a> {
        &self.fields
    }

    fn new(graph: &ExecGraph<'_>, fields: ProjectionFields<'a>, item_names: Vec<String>) -> Self {
        let items = fields.items;
        let order_items = fields.order;
        // The sink declines a `*` item and any repeated resolved name, so the
        // filtered name list aligns with `items` index for index and the
        // output schema opens with the items' columns in that order.
        let order = OrderKeys::new(graph, order_items, items, false);
        let analysis = OrderAnalysis::derive(&fields, &item_names, &order);
        Self {
            fields,
            order,
            analysis,
            slots: items
                .iter()
                .map(|item| ClosedSlot::new(&item.expr))
                .collect(),
        }
    }

    /// The order the clause's first key names, when a candidate stream of
    /// that order can stop a full window.
    pub(crate) fn basis(&self) -> Option<&OrderBasis> {
        self.analysis.basis.as_ref()
    }

    /// Whether a window may key `row` before projecting it: the keys read
    /// the incoming row alone, and every item and key is an expression whose
    /// evaluation cannot fail on this row ([`cannot_fail_on`]), so a row the
    /// window rejects raises exactly what projecting it first would have
    /// raised: nothing.
    pub(crate) fn keys_before_projection(&self, graph: &ExecGraph<'_>, row: &Row) -> bool {
        self.analysis.keys_read_incoming
            && self
                .fields
                .items
                .iter()
                .all(|item| cannot_fail_on(&item.expr, row, graph))
            && self
                .order
                .exprs()
                .all(|expr| cannot_fail_on(expr, row, graph))
    }

    /// Write the order keys' values for `row` into `out`, evaluated against
    /// the incoming bindings: the sort's parked columns in key order, without
    /// the projected scope row [`finish_match_row`] builds for them.
    pub(crate) fn fill_key_values(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        params: &BTreeMap<String, Value>,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        for expr in self.order.exprs() {
            out.push(eval(graph, row, expr, params)?);
        }
        Ok(())
    }

    /// The projected output row for `row` with its already-computed `keys`
    /// parked after the items: what [`finish_match_row`] returns, built only
    /// for a row the window kept.
    pub(crate) fn row_with_keys(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        keys: Vec<Value>,
        params: &BTreeMap<String, Value>,
    ) -> Result<Row> {
        let mut values = self.item_values(graph, row, params)?;
        values.extend(keys);
        Ok(self.assemble(row, values))
    }

    /// The projected items' values for `row` and the `ORDER BY` keys parked
    /// after them. Each item is evaluated once against the incoming row.
    /// Keys read the projected row: the incoming bindings with each item's
    /// value written over its output name; without a key there is no scope
    /// row to build.
    fn items_and_parked(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        params: &BTreeMap<String, Value>,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut values = self.item_values(graph, row, params)?;
        if self.order.is_empty() {
            return Ok((values, Vec::new()));
        }
        let parked = if self.analysis.keys_read_projected_only {
            // The position columns are readable by a key (`ORDER BY
            // linenumber()`) though no item names them; they follow the
            // items in the scope and are cut off again below.
            let scope = row_with_position_keys(&self.analysis.item_row_names, values, row);
            let parked = parked_values(&self.order, &scope, |expr, scope| {
                eval(graph, scope, expr, params)
            })?;
            values = scope.into_values();
            values.truncate(self.item_names().len());
            parked
        } else {
            let mut scope = row.clone();
            for (name, value) in self.item_names().iter().zip(&values) {
                scope.insert(name.clone(), value.clone());
            }
            parked_values(&self.order, &scope, |expr, scope| {
                eval(graph, scope, expr, params)
            })?
        };
        Ok((values, parked))
    }

    /// The one output-row assembly both entry points end in: the items and
    /// parked order keys on the precomputed schema, then the hidden `LOAD CSV`
    /// position columns of the incoming `row` (ADR-0731), so `linenumber()`
    /// and `file()` still answer after the projected `WITH`.
    fn assemble(&self, row: &Row, values: Vec<Value>) -> Row {
        row_with_position_keys(&self.analysis.names, values, row)
    }

    /// The projected items' values for `row`, in item order. The buffer is
    /// reserved to the full output width: `collect::<Result<Vec<_>>>()`
    /// reports a size hint of 0, and the first push of a `Value` would then
    /// allocate four slots, spare ones the ledger does not charge.
    fn item_values(
        &self,
        graph: &ExecGraph<'_>,
        row: &Row,
        params: &BTreeMap<String, Value>,
    ) -> Result<Vec<Value>> {
        let mut values = Vec::with_capacity(self.analysis.names.names().len());
        for slot in &self.slots {
            values.push(slot.eval(graph, row, params)?);
        }
        Ok(values)
    }

    /// The projected items' columns: the output schema's leading
    /// `items.len()` names, in item order — read from `item_row_names`.
    fn item_names(&self) -> &[String] {
        self.analysis.item_row_names.names()
    }

    /// Projected `(item, output_name)` pairs in output column order.
    pub(crate) fn item_pairs(&self) -> impl Iterator<Item = (&relate_ir::Projection, &str)> {
        self.fields.items.iter().zip(
            self.analysis
                .item_row_names
                .names()
                .iter()
                .map(String::as_str),
        )
    }
}

/// The projection a `MATCH` may finish in its sink, when the next clause
/// is a non-aggregate `RETURN` or `WITH`.
pub(crate) fn sinkable_projection<'c>(
    graph: &ExecGraph<'_>,
    clause: &'c Clause,
) -> Option<SinkProjection<'c>> {
    let fields = ProjectionFields::from_clause(clause)?;
    let ProjectionFields {
        items,
        group_by,
        order,
        where_clause,
        ..
    } = fields;
    if group_by.is_some()
        || items
            .iter()
            .any(|item| is_star_item(item) || is_agg_expr(&item.expr))
        // ADR-0453: an aggregating subclause (ORDER BY key or WHERE
        // predicate) recomputes over a group — the sink parks keys per
        // incoming row, so it declines and the aggregation path answers.
        || order.iter().any(|o| is_agg_expr(&o.expr))
        || where_clause.is_some_and(is_agg_expr)
        || pages_eagerly(&fields)
    {
        return None;
    }
    let item_names = projection_names(items);
    if item_names.iter().any(|n| is_internal_column(n)) || has_duplicate_names(&item_names) {
        return None;
    }
    // A `WITH` filter runs later, on the projected row. When it names a
    // variable the projection does not produce, the ordinary path has to
    // keep that binding (pre-projection scope).
    if let Some(predicate) = where_clause {
        let produced: HashSet<String> = item_names.iter().cloned().collect();
        if !expr_within(predicate, &produced) {
            return None;
        }
    }
    Some(SinkProjection::new(graph, fields, item_names))
}

/// Evaluate `projection` against `row` and keep only those values, plus the
/// order keys the later sort reads. `row` itself is not retained.
pub(crate) fn finish_match_row(
    graph: &ExecGraph<'_>,
    row: &Row,
    projection: &SinkProjection<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Row> {
    let (mut values, parked) = projection.items_and_parked(graph, row, params)?;
    values.extend(parked);
    Ok(projection.assemble(row, values))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use relate_front::parse_and_lower;
    use relate_ir::Query;

    use crate::exec::test_support::exec_cypher;
    use crate::graph::Graph;
    use crate::row::interned_schema_calls;

    use super::*;

    /// The sink projection the statement's trailing `RETURN` clause
    /// yields — the shape the match sink finishes each row with. The
    /// tests' queries declare `n` through a leading `WITH null AS n`
    /// (the row-injection pattern binds `n` only at runtime, and the
    /// front end resolves every projection item against the statement's
    /// own scope), so the `RETURN` is selected, not assumed first.
    fn projection_of(query: &Query) -> SinkProjection<'_> {
        let g = Graph::default();
        let ret = query.parts[0]
            .clauses
            .last()
            .expect("the statement ends in its RETURN");
        sinkable_projection(&ExecGraph::read(&g), ret).expect("the RETURN clause is sinkable")
    }

    /// A row binding `n` to a map with the given properties.
    fn row_with_n(props: &[(&str, Value)]) -> Row {
        let map = props
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect();
        let mut row = Row::new();
        row.insert("n".to_string(), Value::Map(Arc::new(map)));
        row
    }

    fn finish(cypher: &str, row: &Row) -> Row {
        let query = parse_and_lower(cypher).unwrap();
        let projection = projection_of(&query);
        let graph = Graph::default();
        let view = ExecGraph::read(&graph);
        finish_match_row(&view, row, &projection, &BTreeMap::new()).unwrap()
    }

    fn text(s: &str) -> Value {
        Value::String(Arc::from(s))
    }

    #[test]
    fn every_item_evaluates_against_the_incoming_row() {
        // The output column `age` already exists on the incoming row; the
        // item must read the incoming `n.age`, never the column it writes.
        let mut row = row_with_n(&[("age", Value::Int(3))]);
        row.insert("age".to_string(), Value::Int(99));
        let row = finish(
            "WITH null AS n RETURN n.age + 1 AS age, n.age AS other",
            &row,
        );
        assert_eq!(row.values(), [Value::Int(4), Value::Int(3)]);
    }

    #[test]
    fn an_alias_shadows_the_incoming_binding_of_that_name() {
        let row = finish(
            "WITH null AS n RETURN n.name AS n",
            &row_with_n(&[("name", text("x"))]),
        );
        assert_eq!(row.values(), [text("x")]);
        assert_eq!(row.get("n"), Some(&text("x")));
    }

    #[test]
    fn an_order_key_reads_bindings_outside_the_projection() {
        // `n` is not a projected column, so the key needs the scope row.
        let row = finish(
            "WITH null AS n RETURN n.name AS name ORDER BY n.age",
            &row_with_n(&[("name", text("x")), ("age", Value::Int(7))]),
        );
        assert_eq!(row.values(), [text("x"), Value::Int(7)]);
        assert_eq!(row.get("__ord0"), Some(&Value::Int(7)));
    }

    #[test]
    fn an_order_key_naming_a_projected_column_reads_that_column() {
        // `age` is a bare variable naming a projected column, so the key is
        // alias-scoped: it reads the projected value, not the item.
        let row = finish(
            "WITH null AS n RETURN n.age AS age ORDER BY age",
            &row_with_n(&[("age", Value::Int(3))]),
        );
        assert_eq!(row.values(), [Value::Int(3), Value::Int(3)]);
        assert_eq!(row.get("__ord0"), Some(&Value::Int(3)));
    }

    #[test]
    fn a_verbatim_order_key_reads_the_projected_column() {
        // `ORDER BY n.age` is verbatim the item, so the implicit-grouping
        // resolution answers it from that item's column.
        let row = finish(
            "WITH null AS n RETURN n.age AS k ORDER BY n.age",
            &row_with_n(&[("age", Value::Int(3))]),
        );
        assert_eq!(row.values(), [Value::Int(3), Value::Int(3)]);
    }

    /// Finish `cypher`'s sink row `times` times, asserting every result,
    /// and report how many schemas those runs interned.
    fn interning_rows(cypher: &str, times: usize) -> usize {
        let query = parse_and_lower(cypher).unwrap();
        let projection = projection_of(&query);
        let graph = Graph::default();
        let view = ExecGraph::read(&graph);
        let row = row_with_n(&[("a", Value::Int(1)), ("b", Value::Int(2))]);
        let before = interned_schema_calls();
        for _ in 0..times {
            let out = finish_match_row(&view, &row, &projection, &BTreeMap::new()).unwrap();
            assert_eq!(out.values(), [Value::Int(1), Value::Int(2)]);
        }
        interned_schema_calls() - before
    }

    /// A one-column keyless row reserves one slot. The value buffer must
    /// not take the four-slot first allocation of an unhinted collect.
    #[test]
    fn a_keyless_one_column_row_reserves_its_column_count() {
        let row = finish(
            "WITH null AS n RETURN n.a AS a",
            &row_with_n(&[("a", Value::Int(1))]),
        );
        assert_eq!(row.values().len(), 1);
        assert_eq!(row.values_capacity(), 1);
        let wide = finish(
            "WITH null AS n RETURN n.a AS a, n.b AS b",
            &row_with_n(&[("a", Value::Int(1)), ("b", Value::Int(2))]),
        );
        assert_eq!(wide.values_capacity(), 2);
    }

    /// An ordered row reserves the projected columns plus the parked key.
    #[test]
    fn an_ordered_projection_row_reserves_its_columns_and_key() {
        let row = finish(
            "WITH null AS n RETURN n.a AS a ORDER BY n.b",
            &row_with_n(&[("a", Value::Int(1)), ("b", Value::Int(2))]),
        );
        assert_eq!(row.values().len(), 2);
        assert_eq!(row.values_capacity(), 2);
    }

    /// The projection path's output schema is the sink's, built once: a row
    /// finished a thousand times must not intern a schema even once. (The
    /// previous per-row `insert` into a cloned input row interned one per
    /// new-name item — two per row for this query.)
    #[test]
    fn a_keyless_projection_row_interns_no_schema() {
        assert_eq!(
            interning_rows("WITH null AS n RETURN n.a AS a, n.b AS b", 1_000),
            0,
            "a keyless projection row interns a schema per row"
        );
    }

    /// The `ORDER BY` path builds a scope row whose schema extends the
    /// incoming row's. The schema's append-link cache (REL8-2242) serves
    /// every row after the first, so a thousand rows intern the schema
    /// at most once — it was once per row per new-name item.
    #[test]
    fn an_ordered_projection_row_interns_its_scope_schema_once() {
        let interned = interning_rows("WITH null AS n RETURN n.a AS a ORDER BY n.b", 1_000);
        assert!(
            interned <= 1,
            "the ordered scope row's schema is served by the append link, interned {interned}"
        );
    }

    #[test]
    fn an_ordered_projection_reading_only_projected_aliases_interns_no_schema() {
        let query =
            parse_and_lower("WITH null AS n RETURN n.a AS a, n.b AS b ORDER BY a, b").unwrap();
        let projection = projection_of(&query);
        assert!(projection.analysis.keys_read_projected_only);
        let graph = Graph::default();
        let view = ExecGraph::read(&graph);
        let row = row_with_n(&[("a", Value::Int(1)), ("b", Value::Int(2))]);
        let before = interned_schema_calls();
        for _ in 0..1_000 {
            let out = finish_match_row(&view, &row, &projection, &BTreeMap::new()).unwrap();
            assert_eq!(
                out.values(),
                [Value::Int(1), Value::Int(2), Value::Int(1), Value::Int(2)]
            );
        }
        assert_eq!(
            interned_schema_calls() - before,
            0,
            "projected-only ORDER BY must not intern schemas per row"
        );
    }

    /// `n.name` and `` n.`name` `` are two distinct columns — Neo4j
    /// (probed live 2026.10) names an unaliased property access by its
    /// verbatim source text, so the two spellings never share one output
    /// name: the projection is a plain two-column projection (sinkable
    /// like any other), and the end-to-end answer carries both columns
    /// with their verbatim names. Only an exact-text duplicate conflicts,
    /// and the front-end's ColumnNameConflict check rejects that before
    /// the sink ever sees it — so the old decline premise ("one resolved
    /// column name twice") no longer arises from the grammar.
    #[test]
    fn two_spellings_of_one_property_are_two_columns() {
        let query = parse_and_lower("WITH null AS n RETURN n.name, n.`name`").unwrap();
        let g = Graph::default();
        assert!(
            sinkable_projection(&ExecGraph::read(&g), query.parts[0].clauses.last().unwrap())
                .is_some(),
            "two verbatim names are two columns: an ordinary sinkable projection"
        );

        // The end-to-end answer keeps both columns, verbatim names
        // included — the Neo4j parity pin for the naming rule.
        let graph = Graph::default();
        graph.begin_write().unwrap();
        graph
            .create_node(
                vec!["A".to_string()],
                BTreeMap::from([("name".to_string(), text("x"))]),
            )
            .unwrap();
        graph.commit_write();
        let result = exec_cypher(&graph, "MATCH (n:A) RETURN n.name, n.`name`");
        assert_eq!(result.columns, ["n.name", "n.`name`"]);
        assert_eq!(result.rows.len(), 1);
    }
}
