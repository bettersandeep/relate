//! Ordered top-k lowering (ADR-1083 S0 + S2 + S4):
//! `MATCH (n:L) [WHERE …] RETURN … ORDER BY n.k [ASC|DESC] [SKIP s] [LIMIT l]`.
//!
//! - When `WHERE` (or an inline property entry) guarantees `n.k IS NOT NULL`
//!   (including `NOT (n.k IS NULL)`), sort elision emits a single
//!   `OrderedIndexScan` with optional open-resolved `OrderedWindow` bounds —
//!   no `Concat` and no null scan arm.
//! - Otherwise, nullable ordered top-k emits `Concat[ordered_arm, null_arm]`
//!   (ASC) or `Concat[null_arm, ordered_arm]` (DESC).
//! - When `WHERE` includes `n.k IN <list|$param>` on the ordered key, an
//!   ordered `NodeIndexMultiSeek` pipeline is placed ahead of the
//!   `OrderedIndexScan`/`Concat` pipeline in a root `ChooseAccess` chain,
//!   priced once at open time by bounded cardinality (ADR-1083 S4).
//! - When a declared node RANGE index covers `(L, k)` and `USING SCAN` is not
//!   set, compile time wraps the preferred index pipeline(s) and the scan +
//!   `TopK` fallback in `ChooseAccess`, resolved at open time with zero cloning.
//! - When `USING SCAN` is set or no RANGE index covers `(L, k)`, compile time
//!   prunes the index alternative and emits `Project(TopK(NodeScan))` directly.

use relate_ir::{rejects_null_property, Expr, NodePattern, OrderItem};
use relate_names::{NamedToken, PropKeyId, SmallName, Token};

use super::compile::{schema_has_range_index, CompiledResiduals};
use super::compile_in::{build_in_seek_arm, find_in_list, InSeekSpec};
use super::plan::{MultiSeekBudget, OrderedWindow, PageBound, PhysicalExpr, PhysicalOp};
use crate::eval::bytecode::NodeBytecode;
use crate::graph::{Extremum, SchemaSnapshot};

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

/// Everything [`compile_ordered_root`] needs from the surrounding match.
pub(super) struct OrderedShape<'a> {
    pub(super) node: &'a NodePattern,
    pub(super) label: Option<&'a str>,
    pub(super) order: &'a OrderItem,
    pub(super) entries: Vec<(NamedToken<PropKeyId>, &'a Expr)>,
    pub(super) conjuncts: Vec<&'a Expr>,
    pub(super) phys_items: Box<[PhysicalExpr]>,
    pub(super) skip: PageBound,
    pub(super) limit: Option<PageBound>,
}

/// Build the physical root for an `ORDER BY n.k [ASC|DESC] [SKIP s] [LIMIT l]`
/// query: either `Project(TopK(NodeScan))` directly (when `USING SCAN` is set
/// or no RANGE index covers `(L, k)`), or a root `ChooseAccess` chain pairing
/// optional `NodeIndexMultiSeek`, `OrderedIndexScan | Concat`, and `TopK`.
pub(super) fn compile_ordered_root(
    shape: OrderedShape<'_>,
    schema: &SchemaSnapshot,
) -> Option<PhysicalOp> {
    let OrderedShape {
        node,
        label,
        order,
        entries,
        conjuncts,
        phys_items,
        skip,
        limit,
    } = shape;
    let node_var = node.variable.as_ref()?;
    let key_token = ordered_key(order, node_var)?;
    let key_text = key_token.0.to_string();

    let non_null = entries
        .iter()
        .any(|(k, v)| k.0 == key_token.0 && !matches!(v, Expr::Null))
        || conjuncts
            .iter()
            .any(|c| rejects_null_property(c, node_var, &key_token.0));

    let window_conjuncts: Vec<Expr> = conjuncts.iter().map(|c| (*c).clone()).collect();
    let residual = CompiledResiduals::compile(node_var, &entries, &conjuncts, true)?;

    let label_box: Option<Box<str>> = label.map(Box::from);
    let fallback = PhysicalOp::Project {
        input: Box::new(PhysicalOp::TopK {
            input: Box::new(residual.apply(PhysicalOp::NodeScan {
                label: label_box,
                direction: Extremum::Min,
                out_slot: 0,
            })),
            slot: 0,
            key: key_token.clone(),
            ascending: order.ascending,
            skip: skip.clone(),
            limit: limit.clone(),
        }),
        items: phys_items.clone(),
        slot_count: 1,
    };

    let Some(lbl) =
        label.filter(|lbl| !node.force_scan && schema_has_range_index(schema, lbl, &key_text))
    else {
        // Without a covering RANGE index, only bounded top-k (`LIMIT`) lowers
        // to `TopK`; an unbounded unindexed sort stays on the general sort.
        return limit.is_some().then_some(fallback);
    };

    let direction = if order.ascending {
        Extremum::Min
    } else {
        Extremum::Max
    };
    let window = (!window_conjuncts.is_empty()).then(|| {
        Box::new(OrderedWindow {
            var: node_var.clone(),
            key_name: key_token.0.clone(),
            conjuncts: window_conjuncts.into_boxed_slice(),
        })
    });
    let ordered_arm = residual.apply(PhysicalOp::OrderedIndexScan {
        label: lbl.into(),
        key: key_text.as_str().into(),
        direction,
        out_slot: 0,
        walk: 0,
        window,
    });
    let ordered_source = if non_null {
        // ADR-0853 sort elision: non-null guard eliminates the null scan arm.
        ordered_arm
    } else {
        let null_arm = residual.apply(PhysicalOp::Filter {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some(lbl.into()),
                direction: Extremum::Min,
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
        PhysicalOp::Concat {
            arms: Box::new(arms),
        }
    };

    let ordered_root = super::compile::project_and_page(
        ordered_source,
        phys_items.clone(),
        skip.clone(),
        limit.clone(),
    );
    let ordered_or_topk = PhysicalOp::ChooseAccess {
        preferred: Box::new(ordered_root),
        fallback: Box::new(fallback),
    };

    if let Some((in_idx, prop, lookup)) =
        find_in_list(&conjuncts, node_var, |p| p == key_text.as_str())
    {
        let seek_arm = build_in_seek_arm(InSeekSpec {
            label: lbl,
            node_var,
            entries: &entries,
            conjuncts: &conjuncts,
            in_idx,
            key: prop,
            lookup,
            ordered: Some(direction),
            budget: MultiSeekBudget::Ordered {
                skip: skip.clone(),
                limit: limit.clone(),
            },
        })?;
        let seek_root = super::compile::project_and_page(seek_arm, phys_items, skip, limit);
        return Some(PhysicalOp::ChooseAccess {
            preferred: Box::new(seek_root),
            fallback: Box::new(ordered_or_topk),
        });
    }

    Some(ordered_or_topk)
}
