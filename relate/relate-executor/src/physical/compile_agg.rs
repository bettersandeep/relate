//! Physical lowering for single-node aggregates (ADR-1083 S6):
//! - ID-ordered extrema: `MATCH (n[:L]) [WHERE …] RETURN min(id(n)) | max(id(n))`
//!   → `Aggregate(SlotLimit(1, residual(NodeScan { direction: Min | Max })))`.
//! - Single-property ungrouped folds: `MATCH (n:L) [WHERE …] RETURN min(n.k), max(n.k), count(n.k)`
//!   → `ChooseAccess { preferred: Aggregate(SlotLimit(1, OrderedIndexScan)) | IndexFolds, fallback: Aggregate(NodeScan) }`.
//! - Grouped property counts: `MATCH (n:L) RETURN n.k, count(*)` (with optional `ORDER BY` / `SKIP` / `LIMIT`)
//!   → `ChooseAccess { preferred: IndexGroupCount, fallback: GroupCount(NodeScan) }`.

use relate_ir::{AggregateKind, Expr, NodePattern, OrderItem, Projection};
use relate_names::{NamedToken, PropKeyId, SmallName, Token};

use super::compile::{parse_page_bounds, schema_has_range_index, CompiledResiduals};
use super::plan::{
    GroupOrderCol, OrderedWindow, PhysicalAgg, PhysicalExpr, PhysicalOp, PhysicalPlan,
};
use crate::exec::shortcut_common::is_node_count;
use crate::graph::{Extremum, PropFold, SchemaSnapshot};

pub(super) struct AggShape<'a> {
    pub(super) node: &'a NodePattern,
    pub(super) label: Option<&'a str>,
    pub(super) entries: Vec<(NamedToken<PropKeyId>, &'a Expr)>,
    pub(super) conjuncts: Vec<&'a Expr>,
    pub(super) items: &'a [Projection],
    pub(super) order: &'a [OrderItem],
    pub(super) skip: Option<&'a Expr>,
    pub(super) limit: Option<&'a Expr>,
    pub(super) pattern_prop_params: Vec<Box<str>>,
}

/// Unique output column names for `items`; declines on `*` or duplicate names.
fn unique_columns(items: &[Projection]) -> Option<Vec<String>> {
    let mut cols = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        if matches!(it.expr, Expr::Star) {
            return None;
        }
        let name = it.output_name(i);
        if cols.contains(&name) {
            return None;
        }
        cols.push(name);
    }
    Some(cols)
}

/// Recognize `var.key` with a resolved `Token::Id(_)` key token.
fn resolved_prop(expr: &Expr, var: &SmallName) -> Option<NamedToken<PropKeyId>> {
    let Expr::Property {
        expr: inner,
        key,
        key_id,
    } = expr
    else {
        return None;
    };
    if matches!(inner.as_ref(), Expr::Variable(v) if v == var) && matches!(key_id, Token::Id(_)) {
        Some((key.clone(), *key_id))
    } else {
        None
    }
}

/// Recognize `id(var)` (non-distinct).
fn is_id_of(expr: &Expr, var: &SmallName) -> bool {
    let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    else {
        return false;
    };
    let [Expr::Variable(v)] = args.as_slice() else {
        return false;
    };
    name.with_str(|s| s.eq_ignore_ascii_case("id")) && v == var
}

/// Recognize `min(id(var))` or `max(id(var))` (single ungrouped projection).
fn id_extremum(items: &[Projection], var: &SmallName) -> Option<Extremum> {
    let [item] = items else {
        return None;
    };
    let Expr::Function {
        name,
        distinct: false,
        args,
    } = &item.expr
    else {
        return None;
    };
    let dir = match name.with_str(relate_ir::classify_aggregate)? {
        AggregateKind::Min => Extremum::Min,
        AggregateKind::Max => Extremum::Max,
        _ => return None,
    };
    let [arg] = args.as_slice() else {
        return None;
    };
    is_id_of(arg, var).then_some(dir)
}

/// Recognize `min(var.key)` / `max(var.key)` / `count(var.key)` (non-distinct).
fn prop_fold_item(expr: &Expr, var: &SmallName) -> Option<(PropFold, NamedToken<PropKeyId>)> {
    let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    else {
        return None;
    };
    let fold = match name.with_str(relate_ir::classify_aggregate)? {
        AggregateKind::Min => PropFold::Min,
        AggregateKind::Max => PropFold::Max,
        AggregateKind::Count => PropFold::Count,
        _ => return None,
    };
    let [arg] = args.as_slice() else {
        return None;
    };
    Some((fold, resolved_prop(arg, var)?))
}

/// Resolve each `ORDER BY` item of a grouped count to one of the output columns
/// (by alias/output name or exact item expression), declining on any other
/// expression.
fn resolve_group_order(
    order: &[OrderItem],
    items: &[Projection],
    columns: &[String],
) -> Option<Box<[GroupOrderCol]>> {
    let mut out = Vec::with_capacity(order.len());
    for o in order {
        let col_idx = if let Expr::Variable(v) = &o.expr {
            let name = v.to_string();
            columns.iter().position(|c| *c == name)?
        } else {
            items.iter().position(|it| it.expr == o.expr)?
        };
        out.push(GroupOrderCol {
            col_idx,
            ascending: o.ascending,
        });
    }
    Some(out.into_boxed_slice())
}

fn agg_for_fold(fold: PropFold, key: NamedToken<PropKeyId>) -> PhysicalAgg {
    let expr = PhysicalExpr::NodeProp { slot: 0, key };
    match fold {
        PropFold::Min => PhysicalAgg::Min(expr),
        PropFold::Max => PhysicalAgg::Max(expr),
        PropFold::Count => PhysicalAgg::Count(expr),
    }
}

/// Compile a single-node aggregate shape into a [`PhysicalPlan`].
pub(super) fn compile_agg_plan(
    shape: AggShape<'_>,
    schema: &SchemaSnapshot,
) -> Option<PhysicalPlan> {
    let AggShape {
        node,
        label,
        entries,
        conjuncts,
        items,
        order,
        skip,
        limit,
        pattern_prop_params,
    } = shape;
    let node_var = node.variable.as_ref()?;
    let columns = unique_columns(items)?;
    let label_box: Option<Box<str>> = label.map(Box::from);

    // 1. Single `min(id(n))` or `max(id(n))`: ID-ordered NodeScan -> SlotLimit(1) -> Aggregate.
    if order.is_empty() && skip.is_none() && limit.is_none() {
        if let Some(dir) = id_extremum(items, node_var) {
            let residual = CompiledResiduals::compile(node_var, &entries, &conjuncts, true)?;
            let agg = match dir {
                Extremum::Min => PhysicalAgg::Min(PhysicalExpr::NodeId(0)),
                Extremum::Max => PhysicalAgg::Max(PhysicalExpr::NodeId(0)),
            };
            let root = PhysicalOp::Aggregate {
                input: Box::new(PhysicalOp::SlotLimit {
                    input: Box::new(residual.apply(PhysicalOp::NodeScan {
                        label: label_box,
                        direction: dir,
                        out_slot: 0,
                    })),
                    limit: 1,
                }),
                aggs: Box::new([agg]),
                slot_count: 1,
            };
            return Some(PhysicalPlan {
                columns: columns.into(),
                root,
                return_clause: 1,
                pattern_prop_params: pattern_prop_params.into_boxed_slice(),
            });
        }
    }

    // 2. Grouped property count: `MATCH (n:L) RETURN n.k, count(*)` (either column order)
    //    when a declared RANGE index covers `(L, k)` and `USING SCAN` is not set.
    if entries.is_empty() && conjuncts.is_empty() && items.len() == 2 && !node.force_scan {
        if let Some(lbl) = label {
            let grouped = match (
                resolved_prop(&items[0].expr, node_var),
                resolved_prop(&items[1].expr, node_var),
            ) {
                (Some(key), None) if is_node_count(&items[1].expr, node_var) => Some((1usize, key)),
                (None, Some(key)) if is_node_count(&items[0].expr, node_var) => Some((0usize, key)),
                _ => None,
            };
            if let Some((count_at, key_token)) = grouped {
                let key_text = key_token.0.to_string();
                if !schema_has_range_index(schema, lbl, &key_text) {
                    return None;
                }
                let group_order = resolve_group_order(order, items, &columns)?;
                let (skip_bound, limit_bound) = parse_page_bounds(skip, limit, true)?;
                let fallback = PhysicalOp::GroupCount {
                    input: PhysicalOp::NodeScan {
                        label: Some(lbl.into()),
                        direction: Extremum::Min,
                        out_slot: 0,
                    }
                    .into(),
                    slot: 0,
                    key: key_token,
                    count_at,
                    order: group_order.clone(),
                    skip: skip_bound.clone(),
                    limit: limit_bound.clone(),
                };
                let root = PhysicalOp::ChooseAccess {
                    preferred: Box::new(PhysicalOp::IndexGroupCount {
                        label: lbl.into(),
                        key: key_text.into_boxed_str(),
                        count_at,
                        order: group_order,
                        skip: skip_bound,
                        limit: limit_bound,
                    }),
                    fallback: Box::new(fallback),
                };
                return Some(PhysicalPlan {
                    columns: columns.into(),
                    root,
                    return_clause: 1,
                    pattern_prop_params: pattern_prop_params.into_boxed_slice(),
                });
            }
        }
    }

    // 3. Ungrouped single-property folds: `min(n.k)`, `max(n.k)`, `count(n.k)`
    //    when a declared RANGE index covers `(L, k)` and `USING SCAN` is not set.
    if !order.is_empty() || skip.is_some() || limit.is_some() || node.force_scan {
        return None;
    }
    let lbl = label?;
    let (first_fold, key_token) = prop_fold_item(&items[0].expr, node_var)?;
    let key_text = key_token.0.to_string();
    if !schema_has_range_index(schema, lbl, &key_text) {
        return None;
    }
    let mut folds = Vec::with_capacity(items.len());
    folds.push(first_fold);
    for it in &items[1..] {
        let (fold, k) = prop_fold_item(&it.expr, node_var)?;
        if k.0 != key_token.0 {
            return None;
        }
        folds.push(fold);
    }

    let aggs: Box<[PhysicalAgg]> = folds
        .iter()
        .map(|&f| agg_for_fold(f, key_token.clone()))
        .collect();
    let entries_empty = entries.is_empty();
    let residual = CompiledResiduals::compile(node_var, &entries, &conjuncts, true)?;
    let fallback = PhysicalOp::Aggregate {
        input: Box::new(residual.apply(PhysicalOp::NodeScan {
            label: label_box,
            direction: Extremum::Min,
            out_slot: 0,
        })),
        aggs: aggs.clone(),
        slot_count: 1,
    };

    let all_extrema = folds.iter().all(|f| f.extremum().is_some());

    // 3a. Single `min(n.k)` or `max(n.k)` over a declared RANGE index:
    //     compose `OrderedIndexScan -> residual -> SlotLimit(1) -> Aggregate`.
    if let [single] = folds.as_slice() {
        if let Some(dir) = single.extremum() {
            let window = (!conjuncts.is_empty()).then(|| {
                Box::new(OrderedWindow {
                    var: node_var.clone(),
                    key_name: key_token.0.clone(),
                    conjuncts: conjuncts.iter().map(|c| (*c).clone()).collect(),
                })
            });
            let preferred = PhysicalOp::Aggregate {
                input: Box::new(PhysicalOp::SlotLimit {
                    input: Box::new(residual.apply(PhysicalOp::OrderedIndexScan {
                        label: lbl.into(),
                        key: key_text.into_boxed_str(),
                        direction: dir,
                        out_slot: 0,
                        walk: 0,
                        window,
                    })),
                    limit: 1,
                }),
                aggs,
                slot_count: 1,
            };
            return Some(PhysicalPlan {
                columns: columns.into(),
                root: PhysicalOp::ChooseAccess {
                    preferred: Box::new(preferred),
                    fallback: Box::new(fallback),
                },
                return_clause: 1,
                pattern_prop_params: pattern_prop_params.into_boxed_slice(),
            });
        }
    }

    // 3b. Multi-fold or `count(n.k)`: `IndexFolds` inside `ChooseAccess` when
    //     unfiltered or pure range window on `n.k`.
    if entries_empty {
        let remaining: Vec<Expr> = conjuncts
            .iter()
            .filter(|c| !(all_extrema && relate_ir::is_not_null_guard(c, node_var, &key_token.0)))
            .map(|c| (*c).clone())
            .collect();
        if remaining.is_empty() || all_extrema {
            let window = (!remaining.is_empty()).then(|| {
                Box::new(OrderedWindow {
                    var: node_var.clone(),
                    key_name: key_token.0.clone(),
                    conjuncts: remaining.into_boxed_slice(),
                })
            });
            let preferred = PhysicalOp::IndexFolds {
                label: lbl.into(),
                key: key_text.into_boxed_str(),
                folds: folds.into_boxed_slice(),
                window,
            };
            return Some(PhysicalPlan {
                columns: columns.into(),
                root: PhysicalOp::ChooseAccess {
                    preferred: Box::new(preferred),
                    fallback: Box::new(fallback),
                },
                return_clause: 1,
                pattern_prop_params: pattern_prop_params.into_boxed_slice(),
            });
        }
    }

    None
}
