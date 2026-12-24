//! Named-path elision and length-only strength reduction.
//!
//! When a `MATCH` or `OPTIONAL MATCH` binds a path variable `p` that is never
//! materialized as a `Value::Path`:
//!
//! - **Dead / non-null-only elision (`PathReplacement::Elide`):** `p` has zero
//!   uses in scope (any pattern shape, including unbounded var-length, QPP,
//!   inline/path `WHERE`, `OPTIONAL MATCH`, `REPEATABLE ELEMENTS`, and
//!   selectors), or on a non-optional `MATCH` is only used by `count(p)`
//!   (non-distinct) / `p IS NULL` / `p IS NOT NULL`. Clears `pat.variable` with
//!   no synthetic variable, unlocking every unnamed-path fast path.
//! - **Case A (fixed-length non-optional `MATCH`, `PathReplacement::Const`):**
//!   every match has hop count `k = pat.rels.len()`, so `length(p)` /
//!   `size(relationships(p))` folds to `k`, `size(nodes(p))` folds to `k + 1`,
//!   and `pat.variable` is cleared.
//! - **Case B (var-length bounded/unbounded, QPP, or `OPTIONAL MATCH`,
//!   `PathReplacement::Var`):** a synthetic integer variable
//!   (`pat.length_variable`) receives the traversed hop count (or `null` on an
//!   `OPTIONAL MATCH` miss), `pat.variable` is cleared, and length/null checks
//!   rewrite to that variable without materializing `Value::Path`.
//!
//! Runs after validation on top-level entering-row-free query parts, ahead of
//! pattern ordering and match-strategy selection.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use relate_ir::{
    BinaryOp, ChildScope, Clause, Expr, MapProjectionItem, PathPattern, PatternElement, Projection,
    Query, UnaryOp,
};
use relate_names::{FunctionName, SmallName};

use crate::rewrite_exprs::{self, ClauseRewriter, ClauseValidator};

enum PathUse {
    RelCount,
    NodeCount,
    Count,
    IsNull,
    IsNotNull,
}

enum PathReplacement {
    Elide,
    Const(i64),
    Var(SmallName),
}

impl PathReplacement {
    fn expr_for(&self, use_kind: PathUse) -> Expr {
        match (self, use_kind) {
            (Self::Elide | Self::Const(_), PathUse::Count) => Expr::CountStar,
            (Self::Elide | Self::Const(_), PathUse::IsNull) => Expr::Bool(false),
            (Self::Elide | Self::Const(_), PathUse::IsNotNull) => Expr::Bool(true),
            (Self::Const(k), PathUse::RelCount) => Expr::Int(*k),
            (Self::Const(k), PathUse::NodeCount) => Expr::Int(*k + 1),
            (Self::Var(name), PathUse::RelCount) => Expr::Variable(name.clone()),
            (Self::Var(name), PathUse::NodeCount) => Expr::Binary {
                op: BinaryOp::Add,
                left: Box::new(Expr::Variable(name.clone())),
                right: Box::new(Expr::Int(1)),
            },
            (Self::Var(name), PathUse::Count) => Expr::Function {
                name: FunctionName::from_name("count"),
                distinct: false,
                args: vec![Expr::Variable(name.clone())],
            },
            (Self::Var(name), PathUse::IsNull) => Expr::Unary {
                op: UnaryOp::IsNull,
                expr: Box::new(Expr::Variable(name.clone())),
            },
            (Self::Var(name), PathUse::IsNotNull) => Expr::Unary {
                op: UnaryOp::IsNotNull,
                expr: Box::new(Expr::Variable(name.clone())),
            },
            (Self::Elide, PathUse::RelCount | PathUse::NodeCount) => {
                unreachable!("Elide is never chosen when length uses are present")
            }
        }
    }
}

#[derive(Default)]
struct UseSummary {
    length_uses: usize,
    non_null_uses: usize,
}

impl UseSummary {
    fn total(&self) -> usize {
        self.length_uses + self.non_null_uses
    }
}

struct ValidateCtx<'a> {
    target: &'a SmallName,
    uses: UseSummary,
}

impl ClauseValidator for ValidateCtx<'_> {
    fn name_conflicts(&self, name: &SmallName) -> bool {
        name == self.target
    }

    fn visit_expr(&mut self, expr: &Expr) -> bool {
        validate_expr(expr, self)
    }
}

struct RewriteCtx<'a> {
    target: &'a SmallName,
    repl: &'a PathReplacement,
}

impl ClauseRewriter for RewriteCtx<'_> {
    fn name_conflicts(&self, name: &SmallName) -> bool {
        name == self.target
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> bool {
        rewrite_expr_in_place(expr, self)
    }
}

enum DownstreamStep {
    Continue,
    ScopeEnded,
    BailOut,
}

/// Rewrite every eligible length-only named path in `clauses`.
pub(crate) fn rewrite_length_only_paths(clauses: &mut [Clause]) {
    let has_named_path = clauses.iter().any(|clause| {
        matches!(
            clause,
            Clause::Match {
                search: None,
                patterns,
                ..
            } if patterns.iter().any(|p| p.variable.is_some())
        )
    });
    if !has_named_path {
        return;
    }
    let mut all_names = collect_all_names(clauses);
    let mut in_scope: HashSet<SmallName> = HashSet::new();

    for idx in 0..clauses.len() {
        if let Clause::Match {
            optional,
            patterns,
            search,
            ..
        } = &clauses[idx]
        {
            if search.is_none() {
                let optional = *optional;
                let pat_count = patterns.len();
                for pat_idx in 0..pat_count {
                    try_rewrite_pattern(
                        &mut clauses[idx..],
                        pat_idx,
                        optional,
                        &in_scope,
                        &mut all_names,
                    );
                }
            }
        }
        advance_scope(&clauses[idx], &mut in_scope);
    }
}

fn try_rewrite_pattern(
    tail: &mut [Clause],
    pat_idx: usize,
    optional: bool,
    in_scope: &HashSet<SmallName>,
    all_names: &mut HashSet<String>,
) {
    let path_var = {
        let Clause::Match { patterns, .. } = &tail[0] else {
            return;
        };
        let pat = &patterns[pat_idx];
        let Some(path_var) = pat.variable.clone() else {
            return;
        };
        if !pattern_is_candidate(pat, &path_var, patterns, pat_idx, in_scope) {
            return;
        }
        path_var
    };

    // Pass 1: read-only validation (zero cloning). Only mutate in place once
    // every reference in scope is proven to be dead, non-null-only, or
    // length/size-only.
    let Some(uses) = validate_tail(tail, &path_var) else {
        return;
    };

    let replacement = {
        let Clause::Match { patterns, .. } = &tail[0] else {
            return;
        };
        let Some(repl) =
            choose_replacement(&patterns[pat_idx], &path_var, optional, &uses, all_names)
        else {
            return;
        };
        repl
    };

    // Pass 2: in-place rewrite over the validated tail.
    let (head, rest) = tail.split_at_mut(1);
    if let Clause::Match {
        patterns,
        where_clause,
        ..
    } = &mut head[0]
    {
        if uses.total() > 0 {
            let mut ctx = RewriteCtx {
                target: &path_var,
                repl: &replacement,
            };
            for pat in patterns.iter_mut() {
                let ok = rewrite_exprs::rewrite_pattern_exprs(pat, &mut |e| {
                    rewrite_expr_in_place(e, &mut ctx)
                });
                debug_assert!(ok, "validated pattern rewrite must succeed");
            }
            let ok = rewrite_exprs::rewrite_opt_expr(where_clause, &mut |e| {
                rewrite_expr_in_place(e, &mut ctx)
            });
            debug_assert!(ok, "validated WHERE rewrite must succeed");
        }

        patterns[pat_idx].variable = None;
        if let PathReplacement::Var(ref synth) = replacement {
            patterns[pat_idx].length_variable = Some(Box::new(synth.clone()));
            if patterns[pat_idx].has_compact_alternating_elements() {
                patterns[pat_idx].rebuild_elements();
            }
            all_names.insert(synth.to_string());
        }
    }

    if uses.total() == 0 {
        return;
    }

    let mut ctx = RewriteCtx {
        target: &path_var,
        repl: &replacement,
    };
    for clause in rest {
        match rewrite_downstream_clause(clause, &mut ctx) {
            DownstreamStep::Continue => {}
            DownstreamStep::ScopeEnded => break,
            DownstreamStep::BailOut => {
                debug_assert!(false, "validated downstream rewrite must succeed");
                break;
            }
        }
    }
}

fn validate_tail(tail: &[Clause], target: &SmallName) -> Option<UseSummary> {
    let mut vctx = ValidateCtx {
        target,
        uses: UseSummary::default(),
    };

    if let Clause::Match {
        patterns,
        where_clause,
        ..
    } = &tail[0]
    {
        for pat in patterns {
            if !rewrite_exprs::visit_pattern_exprs(pat, &mut |e| validate_expr(e, &mut vctx)) {
                return None;
            }
        }
        if !rewrite_exprs::visit_opt_expr(where_clause, &mut |e| validate_expr(e, &mut vctx)) {
            return None;
        }
    }

    for clause in &tail[1..] {
        match validate_downstream_clause(clause, &mut vctx) {
            DownstreamStep::Continue => {}
            DownstreamStep::ScopeEnded => break,
            DownstreamStep::BailOut => return None,
        }
    }

    Some(vctx.uses)
}

fn elements_bind(elements: &[PatternElement], target: &SmallName) -> bool {
    elements.iter().any(|elem| match elem {
        PatternElement::Node(n) => n.variable.as_ref() == Some(target),
        PatternElement::Relationship(r) => r.variable.as_ref() == Some(target),
        PatternElement::Quantified(q) => {
            q.subpath_variable.as_ref() == Some(target) || elements_bind(&q.elements, target)
        }
    })
}

fn pattern_is_candidate(
    pat: &PathPattern,
    path_var: &SmallName,
    all_patterns: &[PathPattern],
    pat_idx: usize,
    in_scope: &HashSet<SmallName>,
) -> bool {
    if pat.subpath_variable.is_some()
        || pat.length_variable.is_some()
        || pat.is_shortest_path_function
        || in_scope.contains(path_var)
    {
        return false;
    }
    if pat
        .nodes
        .iter()
        .any(|n| n.variable.as_ref() == Some(path_var))
        || pat
            .rels
            .iter()
            .any(|r| r.variable.as_ref() == Some(path_var))
        || elements_bind(&pat.elements, path_var)
    {
        return false;
    }
    for (idx, other) in all_patterns.iter().enumerate() {
        if idx != pat_idx && pattern_binds(other, path_var) {
            return false;
        }
    }
    true
}

fn choose_replacement(
    pat: &PathPattern,
    path_var: &SmallName,
    optional: bool,
    uses: &UseSummary,
    all_names: &HashSet<String>,
) -> Option<PathReplacement> {
    if uses.length_uses == 0 && (uses.non_null_uses == 0 || !optional) {
        return Some(PathReplacement::Elide);
    }
    if pat.selector.is_some() {
        return None;
    }
    let all_fixed = !pat.nodes.is_empty()
        && pat.nodes.len() == pat.rels.len() + 1
        && pat.has_compact_alternating_elements()
        && pat.mode.is_none()
        && pat.all_rels_plain_single();
    if all_fixed && !optional {
        return Some(PathReplacement::Const(pat.rels.len() as i64));
    }
    Some(PathReplacement::Var(mint_length_var(path_var, all_names)))
}

fn mint_length_var(path_var: &SmallName, existing: &HashSet<String>) -> SmallName {
    let base = path_var.with_str(|text| format!("__plen_{text}"));
    if !existing.contains(&base) {
        return SmallName::from_name(&base);
    }
    let mut suffix = 1usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !existing.contains(&candidate) {
            return SmallName::from_name(&candidate);
        }
        suffix += 1;
    }
}

fn validate_downstream_clause(clause: &Clause, ctx: &mut ValidateCtx<'_>) -> DownstreamStep {
    match clause {
        Clause::With {
            items,
            group_by,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            if !validate_projection_clause(
                items,
                group_by.as_deref(),
                order,
                skip,
                limit,
                where_clause,
                ctx,
            ) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        Clause::Return {
            items,
            group_by,
            order,
            skip,
            limit,
            ..
        } => {
            if !validate_projection_clause(
                items,
                group_by.as_deref(),
                order,
                skip,
                limit,
                &None,
                ctx,
            ) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        other => {
            if rewrite_exprs::visit_non_projection_clause(other, ctx) {
                DownstreamStep::Continue
            } else {
                DownstreamStep::BailOut
            }
        }
    }
}

fn rewrite_downstream_clause(clause: &mut Clause, ctx: &mut RewriteCtx<'_>) -> DownstreamStep {
    match clause {
        Clause::With {
            items,
            group_by,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            if !rewrite_projection_clause(items, group_by, order, skip, limit, where_clause, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        Clause::Return {
            items,
            group_by,
            order,
            skip,
            limit,
            ..
        } => {
            let mut no_where = None;
            if !rewrite_projection_clause(items, group_by, order, skip, limit, &mut no_where, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        other => {
            if rewrite_exprs::rewrite_non_projection_clause(other, ctx) {
                DownstreamStep::Continue
            } else {
                DownstreamStep::BailOut
            }
        }
    }
}

fn validate_projection_clause(
    items: &[Projection],
    group_by: Option<&[Expr]>,
    order: &[relate_ir::OrderItem],
    skip: &Option<Expr>,
    limit: &Option<Expr>,
    where_clause: &Option<Expr>,
    ctx: &mut ValidateCtx<'_>,
) -> bool {
    if items.iter().any(|item| matches!(item.expr, Expr::Star)) {
        return false;
    }
    let shadows_target = items
        .iter()
        .enumerate()
        .any(|(index, item)| ctx.target.with_str(|t| item.output_name(index) == t));
    if shadows_target && group_by.is_some() {
        return false;
    }
    if !items.iter().all(|item| validate_expr(&item.expr, ctx)) {
        return false;
    }
    if let Some(keys) = group_by {
        if !keys.iter().all(|expr| validate_expr(expr, ctx)) {
            return false;
        }
    }
    if !rewrite_exprs::visit_opt_expr(skip, &mut |e| validate_expr(e, ctx))
        || !rewrite_exprs::visit_opt_expr(limit, &mut |e| validate_expr(e, ctx))
    {
        return false;
    }
    if !shadows_target {
        if !order.iter().all(|item| validate_expr(&item.expr, ctx)) {
            return false;
        }
        if !rewrite_exprs::visit_opt_expr(where_clause, &mut |e| validate_expr(e, ctx)) {
            return false;
        }
    }
    true
}

fn rewrite_projection_clause(
    items: &mut [Projection],
    group_by: &mut Option<Vec<Expr>>,
    order: &mut [relate_ir::OrderItem],
    skip: &mut Option<Expr>,
    limit: &mut Option<Expr>,
    where_clause: &mut Option<Expr>,
    ctx: &mut RewriteCtx<'_>,
) -> bool {
    if items.iter().any(|item| matches!(item.expr, Expr::Star)) {
        return false;
    }
    let shadows_target = items
        .iter()
        .enumerate()
        .any(|(index, item)| ctx.target.with_str(|t| item.output_name(index) == t));
    if shadows_target && group_by.is_some() {
        return false;
    }
    for (index, item) in items.iter_mut().enumerate() {
        if item.alias.is_none() && expr_mentions(&item.expr, ctx.target) {
            item.alias = Some(SmallName::from_name(&item.output_name(index)));
        }
        if !rewrite_expr_in_place(&mut item.expr, ctx) {
            return false;
        }
    }
    if let Some(keys) = group_by.as_deref_mut() {
        if !rewrite_exprs::rewrite_expr_slice(keys, &mut |e| rewrite_expr_in_place(e, ctx)) {
            return false;
        }
    }
    if !rewrite_exprs::rewrite_opt_expr(skip, &mut |e| rewrite_expr_in_place(e, ctx))
        || !rewrite_exprs::rewrite_opt_expr(limit, &mut |e| rewrite_expr_in_place(e, ctx))
    {
        return false;
    }
    if !shadows_target {
        if !order
            .iter_mut()
            .all(|item| rewrite_expr_in_place(&mut item.expr, ctx))
        {
            return false;
        }
        if !rewrite_exprs::rewrite_opt_expr(where_clause, &mut |e| rewrite_expr_in_place(e, ctx)) {
            return false;
        }
    }
    true
}

fn rewrite_expr_in_place(expr: &mut Expr, ctx: &mut RewriteCtx<'_>) -> bool {
    let Some(next) = rewrite_expr(expr, ctx) else {
        return false;
    };
    *expr = next;
    true
}

fn classify_path_use(expr: &Expr, target: &SmallName) -> Option<PathUse> {
    match expr {
        Expr::Unary {
            op: UnaryOp::IsNull,
            expr: inner,
        } if matches!(inner.as_ref(), Expr::Variable(v) if v == target) => Some(PathUse::IsNull),
        Expr::Unary {
            op: UnaryOp::IsNotNull,
            expr: inner,
        } if matches!(inner.as_ref(), Expr::Variable(v) if v == target) => Some(PathUse::IsNotNull),
        Expr::Function {
            name,
            distinct: false,
            args,
        } => {
            let [arg] = args.as_slice() else {
                return None;
            };
            if name.with_str(|s| s.eq_ignore_ascii_case("length")) {
                return matches!(arg, Expr::Variable(v) if v == target)
                    .then_some(PathUse::RelCount);
            }
            if name.with_str(|s| s.eq_ignore_ascii_case("count")) {
                return matches!(arg, Expr::Variable(v) if v == target).then_some(PathUse::Count);
            }
            if name.with_str(|s| s.eq_ignore_ascii_case("size")) {
                let Expr::Function {
                    name: inner_name,
                    distinct: false,
                    args: inner_args,
                } = arg
                else {
                    return None;
                };
                let [Expr::Variable(v)] = inner_args.as_slice() else {
                    return None;
                };
                if v != target {
                    return None;
                }
                if inner_name.with_str(|s| s.eq_ignore_ascii_case("relationships")) {
                    return Some(PathUse::RelCount);
                }
                if inner_name.with_str(|s| s.eq_ignore_ascii_case("nodes")) {
                    return Some(PathUse::NodeCount);
                }
            }
            None
        }
        _ => None,
    }
}

/// Read-only scope-respecting validation: returns `false` if `ctx.target` is
/// referenced anywhere outside `length(p)` / `size(relationships(p))` /
/// `size(nodes(p))` / `count(p)` / `p IS [NOT] NULL`, tallying valid uses in
/// `ctx.uses`.
fn validate_expr(expr: &Expr, ctx: &mut ValidateCtx<'_>) -> bool {
    if let Some(kind) = classify_path_use(expr, ctx.target) {
        match kind {
            PathUse::RelCount | PathUse::NodeCount => ctx.uses.length_uses += 1,
            PathUse::Count | PathUse::IsNull | PathUse::IsNotNull => ctx.uses.non_null_uses += 1,
        }
        return true;
    }
    match expr {
        Expr::Variable(name) if name == ctx.target => false,
        Expr::MapProjection { expr: base, items } => {
            if !validate_expr(base, ctx) {
                return false;
            }
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { value, .. } => {
                        if !validate_expr(value, ctx) {
                            return false;
                        }
                    }
                    MapProjectionItem::Variable { name } => {
                        if name == ctx.target {
                            return false;
                        }
                    }
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {}
                }
            }
            true
        }
        Expr::PatternPred { path } | Expr::ShortestPath { path, .. } => {
            !pattern_binds(path, ctx.target)
                && rewrite_exprs::visit_pattern_exprs(path, &mut |e| validate_expr(e, ctx))
        }
        Expr::ExistsSubquery { query, .. }
        | Expr::CountSubquery { query, .. }
        | Expr::CollectSubquery { query, .. } => !subquery_mentions_or_star(query, ctx.target),
        other => {
            debug_assert!(
                !other.is_scope_bearing(),
                "unhandled scope-bearing variant in path_length::validate_expr: {other:?}"
            );
            let mut ok = true;
            relate_ir::walk_scope_children(other, &mut |child, scope| {
                if !ok {
                    return;
                }
                match scope {
                    ChildScope::Enclosing => {
                        if !validate_expr(child, ctx) {
                            ok = false;
                        }
                    }
                    ChildScope::Element(bound) => {
                        if !bound.iter().any(|b| b == ctx.target) && !validate_expr(child, ctx) {
                            ok = false;
                        }
                    }
                }
            });
            ok
        }
    }
}

/// Scope-respecting expression rewrite (called only after [`validate_expr`]
/// has proven every use of `ctx.target` is a valid length/size form).
fn rewrite_expr(expr: &Expr, ctx: &mut RewriteCtx<'_>) -> Option<Expr> {
    if let Some(use_kind) = classify_path_use(expr, ctx.target) {
        return Some(ctx.repl.expr_for(use_kind));
    }
    match expr {
        Expr::Variable(name) if name == ctx.target => None,
        Expr::MapProjection { expr: base, items } => {
            let base = Box::new(rewrite_expr(base, ctx)?);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { key, value } => {
                        out.push(MapProjectionItem::KeyValue {
                            key: key.clone(),
                            value: rewrite_expr(value, ctx)?,
                        });
                    }
                    MapProjectionItem::Variable { name } => {
                        if name == ctx.target {
                            return None;
                        }
                        out.push(MapProjectionItem::Variable { name: name.clone() });
                    }
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {
                        out.push(item.clone());
                    }
                }
            }
            Some(Expr::MapProjection {
                expr: base,
                items: out,
            })
        }
        Expr::PatternPred { path } => {
            if pattern_binds(path, ctx.target) {
                return None;
            }
            let mut cloned = path.clone();
            if !rewrite_exprs::rewrite_pattern_exprs(&mut cloned, &mut |e| {
                rewrite_expr_in_place(e, ctx)
            }) {
                return None;
            }
            Some(Expr::PatternPred { path: cloned })
        }
        Expr::ShortestPath { all, path } => {
            if pattern_binds(path, ctx.target) {
                return None;
            }
            let mut cloned = path.clone();
            if !rewrite_exprs::rewrite_pattern_exprs(&mut cloned, &mut |e| {
                rewrite_expr_in_place(e, ctx)
            }) {
                return None;
            }
            Some(Expr::ShortestPath {
                all: *all,
                path: cloned,
            })
        }
        Expr::ExistsSubquery { query, .. }
        | Expr::CountSubquery { query, .. }
        | Expr::CollectSubquery { query, .. } => {
            if subquery_mentions_or_star(query, ctx.target) {
                return None;
            }
            Some(expr.clone())
        }
        other => {
            debug_assert!(
                !other.is_scope_bearing(),
                "unhandled scope-bearing variant in path_length::rewrite_expr: {other:?}"
            );
            relate_ir::try_map_scope_children(other, &mut |child, scope| match scope {
                ChildScope::Enclosing => rewrite_expr(child, ctx).ok_or(()),
                ChildScope::Element(bound) => {
                    if bound.iter().any(|b| b == ctx.target) {
                        Ok(child.clone())
                    } else {
                        rewrite_expr(child, ctx).ok_or(())
                    }
                }
            })
            .ok()
        }
    }
}

fn expr_mentions(expr: &Expr, target: &SmallName) -> bool {
    !relate_ir::all_vars_satisfy(expr, |var| target != var)
}

fn subquery_mentions_or_star(query: &Query, target: &SmallName) -> bool {
    let hit = Cell::new(false);
    relate_ir::walk_query(
        query,
        &mut |clause| {
            for_each_clause_binding(clause, &mut |name| {
                if name == target {
                    hit.set(true);
                }
            });
        },
        &mut |expr| match expr {
            Expr::Star => hit.set(true),
            Expr::Variable(v) if v == target => hit.set(true),
            Expr::MapProjection { items, .. }
                if relate_ir::map_projection_shorthand_names(items).any(|name| name == target) =>
            {
                hit.set(true);
            }
            _ => {}
        },
        &mut |_| {},
    );
    hit.get()
}

fn for_each_clause_binding(clause: &Clause, sink: &mut impl FnMut(&SmallName)) {
    match clause {
        Clause::Match {
            patterns, search, ..
        } => {
            for pat in patterns {
                for name in relate_ir::pattern_anchor_variables(pat) {
                    sink(&name);
                }
            }
            for score in search.iter().flat_map(|search| search.score_vars()) {
                sink(score);
            }
        }
        Clause::Create { patterns, .. } => {
            for pat in patterns {
                for name in relate_ir::pattern_anchor_variables(pat) {
                    sink(&name);
                }
            }
        }
        Clause::Merge { pattern, .. } => {
            for name in relate_ir::pattern_anchor_variables(pattern) {
                sink(&name);
            }
        }
        Clause::Unwind { alias, .. } => sink(alias),
        Clause::LoadCsv { variable, .. } => sink(variable),
        Clause::Foreach { variable, .. } => sink(variable),
        Clause::Call { yield_items, .. } => {
            for (name, alias) in yield_items.items() {
                sink(alias.as_ref().unwrap_or(name));
            }
        }
        Clause::With { items, .. } | Clause::Return { items, .. } => {
            for item in items {
                if let Some(alias) = &item.alias {
                    sink(alias);
                }
            }
        }
        _ => {}
    }
}

fn pattern_binds(pattern: &PathPattern, target: &SmallName) -> bool {
    relate_ir::pattern_anchor_variables(pattern)
        .iter()
        .any(|name| name == target)
}

fn collect_all_names(clauses: &[Clause]) -> HashSet<String> {
    let names = RefCell::new(HashSet::new());
    relate_ir::walk_clauses(
        clauses,
        &mut |clause| {
            for_each_clause_binding(clause, &mut |binding| {
                names.borrow_mut().insert(binding.to_string());
            });
        },
        &mut |expr| match expr {
            Expr::Variable(v) => {
                names.borrow_mut().insert(v.to_string());
            }
            Expr::MapProjection { items, .. } => {
                let mut set = names.borrow_mut();
                for name in relate_ir::map_projection_shorthand_names(items) {
                    set.insert(name.to_string());
                }
            }
            _ => {}
        },
        &mut |_| {},
    );
    names.into_inner()
}

/// One nested body's name collection: every binding the body's whole
/// clause tree introduces joins the live scope — a `CALL { … }` body's
/// and each conditional arm body's, the one spelling both container
/// arms of [`advance_scope`] read.
fn collect_body_names(query: &Query, in_scope: &mut HashSet<SmallName>) {
    relate_ir::walk_query(
        query,
        &mut |c| {
            for_each_clause_binding(c, &mut |name| {
                in_scope.insert(name.clone());
            });
        },
        &mut |_| {},
        &mut |_| {},
    );
}

fn advance_scope(clause: &Clause, in_scope: &mut HashSet<SmallName>) {
    match clause {
        Clause::With { items, .. } => {
            let has_star = items.iter().any(|item| matches!(item.expr, Expr::Star));
            if !has_star {
                in_scope.clear();
            }
            for (index, item) in items.iter().enumerate() {
                if !matches!(item.expr, Expr::Star) {
                    in_scope.insert(SmallName::from_name(&item.output_name(index)));
                }
            }
        }
        Clause::Return { .. } => {
            in_scope.clear();
        }
        Clause::CallSubquery { query, .. } => collect_body_names(query, in_scope),
        Clause::Conditional {
            branches,
            else_query,
        } => {
            for body in relate_ir::conditional_arm_queries(branches, else_query.as_deref()) {
                collect_body_names(body, in_scope);
            }
        }
        other => {
            for_each_clause_binding(other, &mut |name| {
                in_scope.insert(name.clone());
            });
        }
    }
}

#[cfg(test)]
#[path = "path_length_tests.rs"]
mod tests;
