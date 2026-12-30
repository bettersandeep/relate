//! Ordered top-k lowering (ADR-1083 S0 + S2):
//! `MATCH (n:L) [WHERE …] RETURN … ORDER BY n.k [ASC|DESC] [SKIP s] [LIMIT l]`.
//!
//! - When `WHERE` (or an inline property entry) guarantees `n.k IS NOT NULL`
//!   (including `NOT (n.k IS NULL)`), sort elision emits a single
//!   `OrderedIndexScan` with optional open-resolved `OrderedWindow` bounds —
//!   no `Concat` and no null scan arm.
//! - Otherwise, nullable ordered top-k emits `Concat[ordered_arm, null_arm]`
//!   (ASC) or `Concat[null_arm, ordered_arm]` (DESC).
//! - When a declared node RANGE index covers `(L, k)` and `USING SCAN` is not
//!   set, compile time wraps the preferred index pipeline and the scan + `TopK`
//!   fallback in `ChooseAccess`, resolved at open time with zero cloning.
//! - When `USING SCAN` is set or no RANGE index covers `(L, k)`, compile time
//!   prunes the index alternative and emits `Project(TopK(NodeScan))` directly.

use relate_ir::{rejects_null_property, Expr, NodePattern, OrderItem};
use relate_names::{NamedToken, PropKeyId, SmallName, Token};

use super::plan::{OrderedWindow, PageBound, PhysicalExpr, PhysicalOp};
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

/// Compiled residual filter over slot 0: node bytecode for expressible
/// entries/conjuncts plus general-evaluator `FilterExpr` wrappers for any
/// remaining conjuncts.
struct NodeResidual {
    code: Option<NodeBytecode>,
    general: Vec<Expr>,
    bindings: Box<[(Box<str>, u16)]>,
}

impl NodeResidual {
    fn compile(
        node_var: &SmallName,
        entries: Vec<(NamedToken<PropKeyId>, &Expr)>,
        conjuncts: &[&Expr],
    ) -> Option<Self> {
        let mut compiled: Vec<&Expr> = Vec::new();
        let mut general: Vec<Expr> = Vec::new();
        for &c in conjuncts {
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
                general.push(c.clone());
            }
        }
        let code = if entries.is_empty() && compiled.is_empty() {
            None
        } else {
            Some(NodeBytecode::compile_entries_and_exprs_in_scope(
                Some(node_var),
                entries,
                compiled,
                ValueScope::none(),
            )?)
        };
        Some(Self {
            code,
            general,
            bindings: super::compile::slot_bindings(Some(node_var)),
        })
    }

    fn wrap(&self, mut op: PhysicalOp) -> PhysicalOp {
        if let Some(code) = &self.code {
            op = PhysicalOp::Filter {
                input: Box::new(op),
                slot: 0,
                predicate: code.clone(),
            };
        }
        for expr in &self.general {
            op = PhysicalOp::FilterExpr {
                input: Box::new(op),
                expr: expr.clone(),
                bindings: self.bindings.clone(),
            };
        }
        op
    }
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
/// or no RANGE index covers `(L, k)`), or `ChooseAccess { preferred, fallback }`
/// pairing `Limit(Project(OrderedIndexScan | Concat))` with `Project(TopK)`.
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
    let residual = NodeResidual::compile(node_var, entries, &conjuncts)?;

    let label_box: Option<Box<str>> = label.map(Box::from);
    let fallback = PhysicalOp::Project {
        input: Box::new(PhysicalOp::TopK {
            input: Box::new(residual.wrap(PhysicalOp::NodeScan {
                label: label_box,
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
    let ordered_arm = residual.wrap(PhysicalOp::OrderedIndexScan {
        label: lbl.into(),
        key: key_text.into_boxed_str(),
        direction,
        out_slot: 0,
        walk: 0,
        window,
    });
    let ordered_source = if non_null {
        // ADR-0853 sort elision: non-null guard eliminates the null scan arm.
        ordered_arm
    } else {
        let null_arm = residual.wrap(PhysicalOp::Filter {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some(lbl.into()),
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

    let preferred = super::compile::project_and_page(ordered_source, phys_items, skip, limit);

    Some(PhysicalOp::ChooseAccess {
        preferred: Box::new(preferred),
        fallback: Box::new(fallback),
    })
}
