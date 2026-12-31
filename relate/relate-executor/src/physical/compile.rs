//! Physical plan compilation from LogicalPlan AST (ADR-0914).

use relate_core::Value;
use relate_ir::{BinaryOp, Clause, Expr, PatternElement};
use relate_names::{NamedToken, PropKeyId, SmallName};
use relate_planner::LogicalPlan;

use super::compile_ordered::{compile_ordered_root, OrderedShape};
use super::plan::{LookupKey, PageBound, PhysicalExpr, PhysicalOp, PhysicalPlan};
use crate::eval::bytecode::NodeBytecode;
use crate::eval::ValueScope;
use crate::graph::{Graph, SchemaSnapshot};
use crate::redo::IndexKindSpec;

/// Attempt to lower a logical plan into an immutable cached physical execution plan.
/// Returns `None` cleanly for any unsupported shape, falling back to the existing
/// interpreter.
pub fn try_compile_physical(
    plan: &LogicalPlan,
    _graph: &Graph,
    schema: &SchemaSnapshot,
) -> Option<PhysicalPlan> {
    if crate::exec::plan_mutates_store(plan)
        || plan.next.is_some()
        || !plan.value_defs.is_empty()
        || !plan.union_all.is_empty()
        || plan.parts.len() != 1
        || plan.use_target.is_some()
    {
        return None;
    }
    let part = &plan.parts[0];
    if !part.value_defs.is_empty() {
        return None;
    }

    match part.clauses.as_slice() {
        [ret @ Clause::Return { .. }] => compile_case_a(ret),
        [Clause::Match {
            optional,
            patterns,
            where_clause,
            search,
            ..
        }, ret @ Clause::Return { .. }] => {
            if *optional || search.is_some() {
                return None;
            }
            compile_case_b(patterns, where_clause.as_ref(), ret, schema)
        }
        _ => None,
    }
}

fn compile_case_a(ret: &Clause) -> Option<PhysicalPlan> {
    let Clause::Return {
        distinct,
        group_by,
        items,
        order,
        skip,
        limit,
    } = ret
    else {
        return None;
    };
    if *distinct || group_by.is_explicit() || !order.is_empty() || items.is_empty() {
        return None;
    }
    let (skip_cnt, limit_cnt) = parse_page_bounds(skip.as_ref(), limit.as_ref(), false)?;
    let mut phys_items = Vec::with_capacity(items.len());
    let mut columns = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        if matches!(it.expr, Expr::Star) || crate::eval::is_agg_expr(&it.expr) {
            return None;
        }
        let name = it.output_name(i);
        if columns.contains(&name) {
            return None;
        }
        columns.push(name);
        phys_items.push(lower_constant_expr(&it.expr)?);
    }
    let mut root = PhysicalOp::ConstantProject {
        items: phys_items.into_boxed_slice(),
    };
    if skip_cnt != PageBound::Const(0) || limit_cnt.is_some() {
        root = PhysicalOp::Limit {
            input: Box::new(root),
            skip: skip_cnt,
            limit: limit_cnt,
        };
    }
    Some(PhysicalPlan {
        columns: columns.into(),
        root,
        return_clause: 0,
        pattern_prop_params: Box::new([]),
    })
}

fn compile_case_b(
    patterns: &[relate_ir::PathPattern],
    match_where: Option<&Expr>,
    ret: &Clause,
    schema: &SchemaSnapshot,
) -> Option<PhysicalPlan> {
    let Clause::Return {
        distinct,
        group_by,
        items,
        order,
        skip,
        limit,
    } = ret
    else {
        return None;
    };
    if *distinct || group_by.is_explicit() || items.is_empty() || patterns.len() != 1 {
        return None;
    }
    let pat = &patterns[0];
    if pat.variable.is_some()
        || pat.subpath_variable.is_some()
        || pat.length_variable.is_some()
        || pat.where_clause.is_some()
        || pat.has_path_level_gpm()
        || !pat.rels.is_empty()
        || pat.nodes.len() != 1
    {
        return None;
    }
    if !pat.elements.is_empty()
        && (pat.elements.len() != 1 || !matches!(&pat.elements[0], PatternElement::Node(_)))
    {
        return None;
    }

    let node = &pat.nodes[0];
    if !node.labels_serve_by_name() || node.labels.len() > 1 {
        return None;
    }
    let label_box: Option<Box<str>> = node
        .labels
        .first()
        .map(|l| l.0.to_string().into_boxed_str());
    let node_var = node.variable.as_ref();

    let PatternProps {
        mut entries,
        params: pattern_prop_params,
    } = extract_pattern_props(node)?;

    // Collect WHERE conjuncts from node.where_clause and match_where
    let mut where_conjuncts: Vec<&Expr> = Vec::new();
    if let Some(w) = &node.where_clause {
        collect_conjuncts(w, &mut where_conjuncts);
    }
    if let Some(w) = match_where {
        collect_conjuncts(w, &mut where_conjuncts);
    }

    if items.iter().any(|it| crate::eval::is_agg_expr(&it.expr)) {
        return super::compile_agg::compile_agg_plan(
            super::compile_agg::AggShape {
                node,
                label: label_box.as_deref(),
                entries,
                conjuncts: where_conjuncts,
                items,
                order,
                skip: skip.as_ref(),
                limit: limit.as_ref(),
                pattern_prop_params,
            },
            schema,
        );
    }

    if order.len() > 1 {
        return None;
    }
    let ordered = order.first();
    let (skip_cnt, limit_cnt) =
        parse_page_bounds(skip.as_ref(), limit.as_ref(), ordered.is_some())?;

    if let Some(order_item) = ordered {
        let (columns, phys_items) = compile_node_projections(items, node_var)?;
        let root = compile_ordered_root(
            OrderedShape {
                node,
                label: label_box.as_deref(),
                order: order_item,
                entries,
                conjuncts: where_conjuncts,
                phys_items,
                skip: skip_cnt,
                limit: limit_cnt,
            },
            schema,
        )?;
        return Some(PhysicalPlan {
            columns: columns.into(),
            root,
            return_clause: 1,
            pattern_prop_params: pattern_prop_params.into_boxed_slice(),
        });
    }

    // `USING SCAN` names the label scan: it prunes every index alternative.
    let indexable_label = label_box.as_deref().filter(|_| !node.force_scan);
    let indexed_seek = indexable_label.and_then(|lbl| {
        select_indexed_seek(lbl, node_var, &mut entries, &mut where_conjuncts, schema)
    });

    if indexed_seek.is_none() {
        if let Some((seek_src, scan_src)) = indexable_label.and_then(|lbl| {
            super::compile_in::unordered_in_sources(
                lbl,
                node_var,
                &entries,
                &where_conjuncts,
                schema,
            )
        }) {
            let (columns, phys_items) = compile_node_projections(items, node_var)?;
            let preferred = project_and_page(
                seek_src,
                phys_items.clone(),
                skip_cnt.clone(),
                limit_cnt.clone(),
            );
            let fallback = project_and_page(scan_src, phys_items, skip_cnt, limit_cnt);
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

    let base_op = if let Some((lbl, key, lookup)) = indexed_seek {
        PhysicalOp::NodeIndexSeek {
            label: lbl,
            key,
            lookup,
            out_slot: 0,
        }
    } else {
        PhysicalOp::NodeScan {
            label: label_box,
            direction: crate::graph::Extremum::Min,
            out_slot: 0,
        }
    };

    let filtered_op = if let Some(var) = node_var {
        CompiledResiduals::compile(var, &entries, &where_conjuncts, false)?.apply(base_op)
    } else if entries.is_empty() && where_conjuncts.is_empty() {
        base_op
    } else {
        let code = NodeBytecode::compile_entries_and_exprs_in_scope(
            None,
            entries,
            where_conjuncts,
            ValueScope::none(),
        )?;
        PhysicalOp::Filter {
            input: Box::new(base_op),
            slot: 0,
            predicate: code,
        }
    };

    finish_node_plan(
        filtered_op,
        items,
        node_var,
        skip_cnt,
        limit_cnt,
        pattern_prop_params,
    )
}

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

type SlotBindings = Box<[(Box<str>, u16)]>;

/// Pre-compiled residual filter chain (`NodeBytecode` plus an optional single
/// general `FilterExpr` when `allow_general` is true and a conjunct cannot
/// lower to bytecode). Compiled once and applied to one or more sibling arms
/// without re-compiling per arm.
pub(super) struct CompiledResiduals {
    bytecode: Option<NodeBytecode>,
    general: Option<(Expr, SlotBindings)>,
}

impl CompiledResiduals {
    pub(super) fn compile(
        node_var: &SmallName,
        entries: &[(NamedToken<PropKeyId>, &Expr)],
        conjuncts: &[&Expr],
        allow_general: bool,
    ) -> Option<Self> {
        if entries.is_empty() && conjuncts.is_empty() {
            return Some(Self {
                bytecode: None,
                general: None,
            });
        }
        // Fast path: compile the whole residual set in one pass.
        if let Some(code) = NodeBytecode::compile_entries_and_exprs_in_scope(
            Some(node_var),
            entries.to_vec(),
            conjuncts.to_vec(),
            ValueScope::none(),
        ) {
            return Some(Self {
                bytecode: Some(code),
                general: None,
            });
        }
        if !allow_general {
            return None;
        }
        // Fallback: keep pattern entries on bytecode (declining if they cannot
        // compile) and run the WHERE conjuncts as a single `FilterExpr` (one
        // operator, one binding table, one row build).
        let bytecode = if entries.is_empty() {
            None
        } else {
            Some(NodeBytecode::compile_entries_and_exprs_in_scope(
                Some(node_var),
                entries.to_vec(),
                Vec::new(),
                ValueScope::none(),
            )?)
        };
        let bindings = slot_bindings(Some(node_var));
        let general =
            Expr::conjunction(conjuncts.iter().copied().cloned()).map(|expr| (expr, bindings));
        Some(Self { bytecode, general })
    }

    pub(super) fn apply(&self, mut op: PhysicalOp) -> PhysicalOp {
        if let Some(code) = &self.bytecode {
            op = PhysicalOp::Filter {
                input: Box::new(op),
                slot: 0,
                predicate: code.clone(),
            };
        }
        if let Some((expr, bindings)) = &self.general {
            op = PhysicalOp::FilterExpr {
                input: Box::new(op),
                expr: expr.clone(),
                bindings: bindings.clone(),
            };
        }
        op
    }
}

/// Compile non-aggregate `RETURN` items over a single node slot.
fn compile_node_projections(
    items: &[relate_ir::Projection],
    node_var: Option<&SmallName>,
) -> Option<(Vec<String>, Box<[PhysicalExpr]>)> {
    let mut phys_items = Vec::with_capacity(items.len());
    let mut columns = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        if matches!(it.expr, Expr::Star) || crate::eval::is_agg_expr(&it.expr) {
            return None;
        }
        let name = it.output_name(i);
        if columns.contains(&name) {
            return None;
        }
        columns.push(name);
        phys_items.push(lower_node_expr(&it.expr, node_var));
    }
    Some((columns, phys_items.into_boxed_slice()))
}

/// Wrap a node-slot source in `Project` (1 slot) and an optional `Limit` when
/// paging is non-trivial.
pub(super) fn project_and_page(
    source: PhysicalOp,
    items: Box<[PhysicalExpr]>,
    skip: PageBound,
    limit: Option<PageBound>,
) -> PhysicalOp {
    let mut root = PhysicalOp::Project {
        input: Box::new(source),
        items,
        slot_count: 1,
    };
    if skip != PageBound::Const(0) || limit.is_some() {
        root = PhysicalOp::Limit {
            input: Box::new(root),
            skip,
            limit,
        };
    }
    root
}

/// The projection and paging every node-scan shape shares, over its row source.
fn finish_node_plan(
    filtered_op: PhysicalOp,
    items: &[relate_ir::Projection],
    node_var: Option<&SmallName>,
    skip_cnt: PageBound,
    limit_cnt: Option<PageBound>,
    pattern_prop_params: Vec<Box<str>>,
) -> Option<PhysicalPlan> {
    let (columns, phys_items) = compile_node_projections(items, node_var)?;
    let root = project_and_page(filtered_op, phys_items, skip_cnt, limit_cnt);

    Some(PhysicalPlan {
        columns: columns.into(),
        root,
        return_clause: 1,
        pattern_prop_params: pattern_prop_params.into_boxed_slice(),
    })
}

struct PatternProps<'a> {
    entries: Vec<(NamedToken<PropKeyId>, &'a Expr)>,
    params: Vec<Box<str>>,
}

/// Extract inline node pattern property entries, enforcing the canonical
/// pattern-property policy (LABS-668 / ADR-0327): literals are validated
/// statically, parameters are recorded for entry-time `check_property_value`,
/// and any other expression declines to the general evaluator.
fn extract_pattern_props(node: &relate_ir::NodePattern) -> Option<PatternProps<'_>> {
    let mut entries = Vec::new();
    let mut params: Vec<Box<str>> = Vec::new();
    if let Some(props) = &node.properties {
        let Expr::Map(kvs) = props else {
            return None;
        };
        for (k, v) in kvs {
            match v {
                Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String(_) => {}
                Expr::RuntimeValue(val) => {
                    crate::props::check_property_value(val).ok()?;
                }
                Expr::Parameter(name) => {
                    if !params.iter().any(|p| p.as_ref() == name.as_str()) {
                        params.push(name.as_str().into());
                    }
                }
                _ => return None,
            }
            entries.push((relate_ir::pattern_prop_key(&node.prop_keys, k), v));
        }
    }
    Some(PatternProps { entries, params })
}

#[derive(Clone, Copy)]
enum SeekSource {
    PropEntry(usize),
    WhereConjunct(usize),
}

struct SeekCandidate {
    rank: (bool, bool),
    src: SeekSource,
    key: Box<str>,
    lookup: LookupKey,
}

/// Rank all single-property equality seek candidates in one pass: declared DDL
/// indexes outrank undeclared (lazy-postings) equalities, and inline property
/// entries break ties ahead of `WHERE` conjuncts.
fn select_indexed_seek(
    lbl: &str,
    node_var: Option<&SmallName>,
    prop_entries: &mut Vec<(NamedToken<PropKeyId>, &Expr)>,
    where_conjuncts: &mut Vec<&Expr>,
    schema: &SchemaSnapshot,
) -> Option<(Box<str>, Box<str>, LookupKey)> {
    let mut best: Option<SeekCandidate> = None;
    let mut consider = |cand: SeekCandidate| {
        if best.as_ref().is_none_or(|b| cand.rank > b.rank) {
            best = Some(cand);
        }
    };

    for (idx, (k, v)) in prop_entries.iter().enumerate() {
        let Some(lookup) = extract_lookup_key(v) else {
            continue;
        };
        let declared =
            k.0.with_str(|prop| schema_has_range_index(schema, lbl, prop));
        consider(SeekCandidate {
            rank: (declared, true),
            src: SeekSource::PropEntry(idx),
            key: k.0.to_string().into_boxed_str(),
            lookup,
        });
    }

    if let Some(var) = node_var {
        for (idx, c) in where_conjuncts.iter().enumerate() {
            let Some((prop, lookup)) = is_var_prop_equality(c, var) else {
                continue;
            };
            let declared = schema_has_range_index(schema, lbl, &prop);
            consider(SeekCandidate {
                rank: (declared, false),
                src: SeekSource::WhereConjunct(idx),
                key: prop.into_boxed_str(),
                lookup,
            });
        }
    }

    let SeekCandidate {
        src, key, lookup, ..
    } = best?;
    match src {
        SeekSource::PropEntry(idx) => {
            prop_entries.remove(idx);
        }
        SeekSource::WhereConjunct(idx) => {
            where_conjuncts.remove(idx);
        }
    }
    Some((lbl.into(), key, lookup))
}

/// Literal `SKIP`/`LIMIT` bounds, plus `$param` bounds when `allow_params`
/// (the ordered shape, whose bounds resolve and validate at open).
pub(super) fn parse_page_bounds(
    skip: Option<&Expr>,
    limit: Option<&Expr>,
    allow_params: bool,
) -> Option<(PageBound, Option<PageBound>)> {
    let parse_bound = |e: Option<&Expr>| -> Option<Option<PageBound>> {
        match e {
            None => Some(None),
            // The interpreter's own width and sign validation: a literal it
            // would refuse stays with the interpreter, which words the error.
            Some(Expr::Int(i) | Expr::RuntimeValue(Value::Int(i))) => Some(Some(PageBound::Const(
                crate::exec::order::skip_limit_count(&Value::Int(*i)).ok()?,
            ))),
            Some(Expr::Parameter(name)) if allow_params => {
                Some(Some(PageBound::Param(name.as_str().into())))
            }
            _ => None,
        }
    };
    let skip_cnt = parse_bound(skip)?.unwrap_or(PageBound::Const(0));
    let limit_cnt = parse_bound(limit)?;
    Some((skip_cnt, limit_cnt))
}

fn collect_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            collect_conjuncts(left, out);
            collect_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

fn is_var_prop_equality(expr: &Expr, node_var: &SmallName) -> Option<(String, LookupKey)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = expr
    else {
        return None;
    };
    extract_prop_access(left, node_var)
        .zip(extract_lookup_key(right))
        .or_else(|| extract_prop_access(right, node_var).zip(extract_lookup_key(left)))
}

pub(super) fn extract_prop_access(expr: &Expr, node_var: &SmallName) -> Option<String> {
    if let Expr::Property {
        expr: inner, key, ..
    } = expr
    {
        if let Expr::Variable(v) = inner.as_ref() {
            if v == node_var {
                return Some(key.to_string());
            }
        }
    }
    None
}

fn extract_lookup_key(expr: &Expr) -> Option<LookupKey> {
    match expr {
        Expr::RuntimeValue(val) => Some(LookupKey::Literal(val.clone())),
        Expr::Null => Some(LookupKey::Literal(Value::Null)),
        Expr::Bool(b) => Some(LookupKey::Literal(Value::Bool(*b))),
        Expr::Int(i) => Some(LookupKey::Literal(Value::Int(*i))),
        Expr::Float(f) => Some(LookupKey::Literal(Value::Float(*f))),
        Expr::String(s) => Some(LookupKey::Literal(Value::String(s.as_str().into()))),
        Expr::Parameter(name) => Some(LookupKey::Param(name.as_str().into())),
        _ => None,
    }
}

fn lower_constant_expr(expr: &Expr) -> Option<PhysicalExpr> {
    match expr {
        Expr::RuntimeValue(val) => Some(PhysicalExpr::Literal(val.clone())),
        Expr::Null => Some(PhysicalExpr::Literal(Value::Null)),
        Expr::Bool(b) => Some(PhysicalExpr::Literal(Value::Bool(*b))),
        Expr::Int(i) => Some(PhysicalExpr::Literal(Value::Int(*i))),
        Expr::Float(f) => Some(PhysicalExpr::Literal(Value::Float(*f))),
        Expr::String(s) => Some(PhysicalExpr::Literal(Value::String(s.as_str().into()))),
        Expr::Parameter(name) => Some(PhysicalExpr::Param(name.as_str().into())),
        other => Some(PhysicalExpr::General {
            expr: other.clone(),
            bindings: Box::new([]),
        }),
    }
}

#[derive(Clone, Copy)]
enum NodeAccessor {
    Id,
    ElementId,
    Labels,
}

impl NodeAccessor {
    fn from_builtin(name: &relate_names::FunctionName) -> Option<Self> {
        if *name == "id" {
            Some(Self::Id)
        } else if *name == "elementid" {
            Some(Self::ElementId)
        } else if *name == "labels" {
            Some(Self::Labels)
        } else {
            None
        }
    }

    fn into_expr(self, slot: u16) -> PhysicalExpr {
        match self {
            Self::Id => PhysicalExpr::NodeId(slot),
            Self::ElementId => PhysicalExpr::ElementId(slot),
            Self::Labels => PhysicalExpr::Labels(slot),
        }
    }
}

pub(super) fn slot_bindings(node_var: Option<&SmallName>) -> Box<[(Box<str>, u16)]> {
    node_var.map_or_else(
        || Box::new([]) as Box<[(Box<str>, u16)]>,
        |nv| Box::new([(nv.to_string().into_boxed_str(), 0)]),
    )
}

fn lower_node_expr(expr: &Expr, node_var: Option<&SmallName>) -> PhysicalExpr {
    if let Some((name, Expr::Variable(v))) = crate::eval::unary_plain_call(expr) {
        if node_var.is_some_and(|nv| nv == v) {
            if let Some(acc) = NodeAccessor::from_builtin(name) {
                return acc.into_expr(0);
            }
        }
    }
    match expr {
        Expr::RuntimeValue(val) => PhysicalExpr::Literal(val.clone()),
        Expr::Null => PhysicalExpr::Literal(Value::Null),
        Expr::Bool(b) => PhysicalExpr::Literal(Value::Bool(*b)),
        Expr::Int(i) => PhysicalExpr::Literal(Value::Int(*i)),
        Expr::Float(f) => PhysicalExpr::Literal(Value::Float(*f)),
        Expr::String(s) => PhysicalExpr::Literal(Value::String(s.as_str().into())),
        Expr::Parameter(name) => PhysicalExpr::Param(name.as_str().into()),
        Expr::Variable(v) if node_var.is_some_and(|nv| nv == v) => PhysicalExpr::NodeSlot(0),
        Expr::Property {
            expr: inner,
            key,
            key_id,
        } => {
            if let Expr::Variable(v) = inner.as_ref() {
                if node_var.is_some_and(|nv| nv == v) {
                    return PhysicalExpr::NodeProp {
                        slot: 0,
                        key: (key.clone(), *key_id),
                    };
                }
            }
            PhysicalExpr::General {
                expr: expr.clone(),
                bindings: slot_bindings(node_var),
            }
        }
        other => PhysicalExpr::General {
            expr: other.clone(),
            bindings: slot_bindings(node_var),
        },
    }
}
