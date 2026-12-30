//! The nullable ordered top-k lowering (ADR-1083): `MATCH (n:L) [WHERE …]
//! RETURN … ORDER BY n.k [ASC|DESC] [SKIP s] [LIMIT l]` over a declared
//! RANGE index on `(L, k)` becomes an ordered index arm and a null-scan arm
//! under a lazy `Concat` — nulls sort last ascending and first descending, so
//! arm order alone is the sort. Every fact comes from the schema snapshot and
//! never live data (property defaults, which a cached plan cannot know of, are
//! an open-time fact); whether the index can answer
//! at run time is the open-time decision
//! ([`super::plan::PhysicalPlan::open`]).

use relate_ir::{Expr, NodePattern, OrderItem};
use relate_names::{NamedToken, PropKeyId, SmallName, Token};

use super::plan::PhysicalOp;
use crate::eval::bytecode::NodeBytecode;
use crate::eval::ValueScope;
use crate::graph::{Extremum, SchemaSnapshot};
use crate::redo::IndexKindSpec;

/// Whether `(label, prop_key)` is covered by a declared node RANGE index or an
/// index-backed constraint (range by construction). The kind comes from the
/// schema's index details, so a TEXT, POINT or other row over the same pair
/// does not count.
pub(super) fn schema_has_range_index(schema: &SchemaSnapshot, label: &str, prop_key: &str) -> bool {
    schema.indexes.iter().any(|idx| {
        let detail = schema.show.data.index_details.get(&idx.name);
        let (bare, _) = IndexKindSpec::from_legacy_property(&idx.property);
        idx.label == label
            && bare == prop_key
            && IndexKindSpec::resolve(detail, &idx.property) == IndexKindSpec::Range
            && detail
                .is_none_or(|d| !d.relationship && d.labels.len() <= 1 && d.properties.len() <= 1)
    }) || schema.constraints.iter().any(|c| {
        !c.relationship
            && c.is_index_backed()
            && c.label == label
            && c.properties.len() == 1
            && c.properties[0] == prop_key
    })
}

/// The one node variable's ordered key: `ORDER BY n.k` with a resolved key
/// token. Any other key shape (alias, expression, another variable) declines.
fn ordered_key(item: &OrderItem, node_var: &SmallName) -> Option<NamedToken<PropKeyId>> {
    let Expr::Property {
        expr: inner,
        key,
        key_id,
    } = &item.expr
    else {
        return None;
    };
    let Expr::Variable(v) = inner.as_ref() else {
        return None;
    };
    if v != node_var || !matches!(key_id, Token::Id(_)) {
        return None;
    }
    Some((key.clone(), *key_id))
}

/// Everything [`ordered_topk_scan`] needs from the surrounding match.
pub(super) struct OrderedShape<'a> {
    pub(super) node: &'a NodePattern,
    pub(super) label: &'a str,
    pub(super) order: &'a OrderItem,
    pub(super) entries: Vec<(NamedToken<PropKeyId>, &'a Expr)>,
    pub(super) conjuncts: Vec<&'a Expr>,
}

/// The `Concat` of the ordered index arm and the null arm, residual filters
/// on both; `None` for any shape the class does not cover.
pub(super) fn ordered_topk_scan(
    shape: OrderedShape<'_>,
    schema: &SchemaSnapshot,
) -> Option<PhysicalOp> {
    let OrderedShape {
        node,
        label,
        order,
        entries,
        conjuncts,
    } = shape;
    let node_var = node.variable.as_ref()?;
    if node.force_scan {
        return None;
    }
    let key_token = ordered_key(order, node_var)?;
    let key_text = key_token.0.to_string();
    if !schema_has_range_index(schema, label, &key_text) {
        return None;
    }

    // Residuals: the bytecode takes every inline entry and each conjunct it
    // can express; a conjunct it declines runs through the general evaluator.
    let mut compiled: Vec<&Expr> = Vec::new();
    let mut general: Vec<&Expr> = Vec::new();
    for c in conjuncts {
        if NodeBytecode::compile_entries_and_exprs_in_scope(
            Some(node_var),
            Vec::new(),
            vec![c],
            ValueScope::none(),
        )
        .is_some()
        {
            compiled.push(c);
        } else {
            general.push(c);
        }
    }
    let residual_code = if entries.is_empty() && compiled.is_empty() {
        None
    } else {
        Some(NodeBytecode::compile_entries_and_exprs_in_scope(
            Some(node_var),
            entries,
            compiled,
            ValueScope::none(),
        )?)
    };
    let bindings = super::compile::slot_bindings(Some(node_var));
    let residual = |input: PhysicalOp| -> PhysicalOp {
        let mut op = input;
        if let Some(code) = &residual_code {
            op = PhysicalOp::Filter {
                input: Box::new(op),
                slot: 0,
                predicate: code.clone(),
            };
        }
        for expr in &general {
            op = PhysicalOp::FilterExpr {
                input: Box::new(op),
                expr: (*expr).clone(),
                bindings: bindings.clone(),
            };
        }
        op
    };

    let direction = if order.ascending {
        Extremum::Min
    } else {
        Extremum::Max
    };
    let ordered_arm = residual(PhysicalOp::OrderedIndexScan {
        label: label.into(),
        key: key_text.into_boxed_str(),
        direction,
        out_slot: 0,
        walk: 0,
    });
    let null_arm = residual(PhysicalOp::Filter {
        input: Box::new(PhysicalOp::NodeScan {
            label: Some(label.into()),
            out_slot: 0,
        }),
        slot: 0,
        predicate: NodeBytecode::from_null(key_token, true)?,
    });
    let arms = if order.ascending {
        [ordered_arm, null_arm]
    } else {
        [null_arm, ordered_arm]
    };
    Some(PhysicalOp::Concat {
        arms: Box::new(arms),
    })
}
