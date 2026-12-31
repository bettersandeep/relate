//! `IN`-list recognition and open-time costed [`PhysicalOp::NodeIndexMultiSeek`]
//! lowering (ADR-1083 S4).
//!
//! Kept in its own sibling beside `compile.rs` and `compile_ordered.rs`.

use std::collections::BTreeMap;

use relate_core::Value;
use relate_ir::{BinaryOp, Expr};
use relate_names::{NamedToken, PropKeyId, SmallName};

use super::compile::{extract_prop_access, schema_has_range_index, CompiledResiduals};
use super::plan::{LookupList, MultiSeekBudget, PhysicalOp};
use crate::graph::{Extremum, SchemaSnapshot};

/// Extract a literal or parameter-bound `IN` list expression. Returns `None`
/// for runtime-evaluated lists (e.g. `range(1, 10)` or list comprehensions) and
/// for literal lists containing a `$param` element (via `seek_value` against an
/// empty parameter map), so those stay on the filter path.
pub(super) fn extract_lookup_list(expr: &Expr) -> Option<LookupList> {
    match expr {
        Expr::Parameter(name) => Some(LookupList::Param(name.as_str().into())),
        Expr::RuntimeValue(Value::List(vals)) => Some(LookupList::Literal(
            vals.as_slice().to_vec().into_boxed_slice(),
        )),
        Expr::List(items) => {
            let empty_params = BTreeMap::new();
            let vals: Vec<Value> = items
                .iter()
                .map(|item| item.seek_value(&empty_params))
                .collect::<Option<Vec<_>>>()?;
            Some(LookupList::Literal(vals.into_boxed_slice()))
        }
        _ => None,
    }
}

/// Match `node_var.prop IN <list|$param>`, returning `(prop_name, LookupList)`.
fn is_var_prop_in_list(expr: &Expr, node_var: &SmallName) -> Option<(String, LookupList)> {
    let Expr::Binary {
        op: BinaryOp::In,
        left,
        right,
    } = expr
    else {
        return None;
    };
    let prop = extract_prop_access(left, node_var)?;
    let lookup = extract_lookup_list(right)?;
    Some((prop, lookup))
}

/// Find the first `node_var.<prop> IN <list|$param>` conjunct satisfying `pred`,
/// returning `(index, prop_name, LookupList)`.
pub(super) fn find_in_list(
    conjuncts: &[&Expr],
    node_var: &SmallName,
    mut pred: impl FnMut(&str) -> bool,
) -> Option<(usize, String, LookupList)> {
    conjuncts.iter().enumerate().find_map(|(idx, c)| {
        let (prop, lookup) = is_var_prop_in_list(c, node_var)?;
        pred(&prop).then_some((idx, prop, lookup))
    })
}

/// All conjuncts except the one at `skip_idx` (consumed by a seek operator).
fn without_index<'a>(skip_idx: usize, conjuncts: &[&'a Expr]) -> Vec<&'a Expr> {
    conjuncts
        .iter()
        .enumerate()
        .filter_map(|(i, c)| (i != skip_idx).then_some(*c))
        .collect()
}

/// Arguments for [`build_in_seek_arm`].
pub(super) struct InSeekSpec<'a> {
    pub(super) label: &'a str,
    pub(super) node_var: &'a SmallName,
    pub(super) entries: &'a [(NamedToken<PropKeyId>, &'a Expr)],
    pub(super) conjuncts: &'a [&'a Expr],
    pub(super) in_idx: usize,
    pub(super) key: String,
    pub(super) lookup: LookupList,
    pub(super) ordered: Option<Extremum>,
    pub(super) budget: MultiSeekBudget,
}

/// Shared preferred-arm builder for both unordered and ordered `IN` lowerings:
/// emits `NodeIndexMultiSeek` wrapped in the remaining residuals.
pub(super) fn build_in_seek_arm(spec: InSeekSpec<'_>) -> Option<PhysicalOp> {
    let remaining = without_index(spec.in_idx, spec.conjuncts);
    let residuals = CompiledResiduals::compile(spec.node_var, spec.entries, &remaining, true)?;
    Some(residuals.apply(PhysicalOp::NodeIndexMultiSeek {
        label: spec.label.into(),
        key: spec.key.into_boxed_str(),
        lookup: spec.lookup,
        ordered: spec.ordered,
        budget: spec.budget,
        out_slot: 0,
    }))
}

/// Build the `(preferred_seek_source, fallback_scan_source)` pair for an
/// unordered single-label `MATCH` with a declared RANGE-indexed
/// `n.k IN <list|$param>` conjunct. The caller wraps each source with
/// `project_and_page` and pairs them under root [`PhysicalOp::ChooseAccess`].
pub(super) fn unordered_in_sources(
    label: &str,
    node_var: Option<&SmallName>,
    entries: &[(NamedToken<PropKeyId>, &Expr)],
    conjuncts: &[&Expr],
    schema: &SchemaSnapshot,
) -> Option<(PhysicalOp, PhysicalOp)> {
    let var = node_var?;
    let (in_idx, prop, lookup) =
        find_in_list(conjuncts, var, |p| schema_has_range_index(schema, label, p))?;
    let fallback_residuals = CompiledResiduals::compile(var, entries, conjuncts, true)?;
    let fallback = fallback_residuals.apply(PhysicalOp::NodeScan {
        label: Some(label.into()),
        direction: Extremum::Min,
        out_slot: 0,
    });
    let preferred = build_in_seek_arm(InSeekSpec {
        label,
        node_var: var,
        entries,
        conjuncts,
        in_idx,
        key: prop,
        lookup,
        ordered: None,
        budget: MultiSeekBudget::Unordered,
    })?;
    Some((preferred, fallback))
}
