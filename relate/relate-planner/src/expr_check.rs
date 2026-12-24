//! Expression checking: variable resolution against the binding
//! environment, predicate shape rules, and the per-variant semantic rules
//! (function arity/argument types, comprehension scopes, subquery
//! expressions, ...). The per-name builtin-call rule table lives in its own
//! [`function_meta`] module (`shadowing` sets the split precedent).

use relate_core::{Error, Result};
// The aggregate-name set is owned by `relate-ir` and re-exported by
// `relate-front::agg` (which adds the CIP-128 alias spellings); the
// known-function registry is owned by `relate-front`. The planner binds
// against these single definitions instead of keeping local copies.
use relate_front::agg::is_aggregate_name as is_agg_fn;
use relate_ir::{BinaryOp, Expr, MapProjectionItem, UnaryOp};
use relate_names::{FunctionName, SmallName};

use crate::binding::{require_bound, Binding, Env, EnvBridge};
use crate::names::query_with_persistent_imports;
use crate::pattern::{check_path_exprs, check_pattern_pred_vars};
use crate::validate::chain::{validate_query_with_env, ConcludingScope, StageSeed};

mod function_meta;
pub(crate) mod shadowing;

pub(crate) use function_meta::call_rejects_first_arg;

use crate::literal::is_static_non_bool;
use function_meta::apply_function_meta;
use shadowing::{reject_binding_shadowing, reject_projection_shadowing};

/// Where an expression sits, which decides the two policies a position
/// carries: whether a pattern expression is legal there, and whether a
/// statically non-boolean operand is rejected. A boolean position reads a
/// predicate, so a pattern expression is legal even in a projection (`RETURN
/// NOT ()--()`), exactly as the front end's projection rule allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExprPos {
    /// An ordinary value position.
    Value,
    /// A position that reads a boolean, named by the context whose
    /// requirement a static non-boolean operand violates (`AND`, `NOT`,
    /// `predicate`, ...).
    Boolean(&'static str),
}

impl ExprPos {
    fn allows_pattern_pred(self) -> bool {
        matches!(self, ExprPos::Boolean(_))
    }

    /// The position a binary operator's operands enter: a boolean connective
    /// reads booleans, every other operator reads values (`NOT` is the one
    /// boolean-reading unary, spelled at its arm).
    fn of_binary_operands(op: BinaryOp) -> Self {
        if op.is_boolean() {
            ExprPos::Boolean(op.as_str())
        } else {
            ExprPos::Value
        }
    }

    /// The compile-time rejection of a statically non-boolean operand in a
    /// boolean position (live Neo4j: `RETURN 1 AND true` is a
    /// SyntaxException). A value of runtime-decided type keeps the runtime
    /// TypeError.
    fn reject_static_non_bool(self, expr: &Expr) -> Result<()> {
        match self {
            ExprPos::Boolean(context) if is_static_non_bool(expr) => {
                Err(Error::static_requires_boolean(context))
            }
            _ => Ok(()),
        }
    }
}

/// The expression-checking context: the binding environment plus the
/// borrowed VALUE facts — [`crate::validate::ValueFacts`], the consts,
/// the star exclusion and the enclosing flag as the one value they
/// travel as (the scope's own grouping, so a context view and a body
/// scope built from it ([`Self::value_facts`]) can never disagree about
/// which of the three a boundary advanced).
#[derive(Clone, Copy)]
pub(crate) struct ExprCtx<'a> {
    pub(crate) env: &'a Env,
    pub(crate) value: &'a crate::validate::ValueFacts,
    /// The names of `env` a subquery-expression body does not import:
    /// empty except under an aggregating projection's ORDER BY / WHERE.
    /// `env` there still carries the names the projection dropped (a
    /// restated grouping key reads them), but a body re-evaluates over
    /// the projected row, so its own pattern declares them afresh
    /// ([`crate::agg::SubclauseScope::row_dropped`]).
    row_dropped: &'a [String],
    subquery_write_gate: crate::validate::write::SubqueryWriteGate,
}

impl<'a> ExprCtx<'a> {
    pub(crate) fn new(env: &'a Env, value: &'a crate::validate::ValueFacts) -> Self {
        Self {
            env,
            value,
            row_dropped: &[],
            subquery_write_gate: crate::validate::write::SubqueryWriteGate::Pending,
        }
    }

    pub(crate) fn with_subquery_write_gate(
        self,
        subquery_write_gate: crate::validate::write::SubqueryWriteGate,
    ) -> Self {
        ExprCtx {
            subquery_write_gate,
            ..self
        }
    }

    pub(crate) fn with_env<'b>(&self, env: &'b Env) -> ExprCtx<'b>
    where
        'a: 'b,
    {
        ExprCtx { env, ..*self }
    }

    /// This context with `row_dropped` as its [`Self::row_dropped`] names.
    pub(crate) fn with_row_dropped<'b>(&self, row_dropped: &'b [String]) -> ExprCtx<'b>
    where
        'a: 'b,
    {
        ExprCtx {
            row_dropped,
            ..*self
        }
    }

    /// Run `f` over this context extended with `locals` — a comprehension's,
    /// quantifier's or reduce's variables, or a quantified pattern's
    /// per-element names. The one local-scope extension: each local is
    /// bound in the env, and shadows every outer fact about its name — it
    /// is no VALUE constant, not star-excluded, and not dropped from the
    /// row.
    pub(crate) fn with_locals<R>(
        &self,
        locals: &[(&SmallName, Binding)],
        f: impl FnOnce(ExprCtx<'_>) -> R,
    ) -> R {
        if locals.is_empty() {
            return f(*self);
        }
        let mut env = self.env.clone();
        let mut value = self.value.clone();
        for (name, binding) in locals {
            env.insert_name((*name).clone(), *binding);
            name.with_str(|text| {
                value.remove(text);
            });
        }
        let row_dropped: Vec<String> = self
            .row_dropped
            .iter()
            .filter(|dropped| !locals.iter().any(|(name, _)| **name == *dropped.as_str()))
            .cloned()
            .collect();
        f(ExprCtx {
            env: &env,
            value: &value,
            row_dropped: &row_dropped,
            subquery_write_gate: self.subquery_write_gate,
        })
    }

    /// The VALUE facts this context views, as the one owned value the
    /// subquery-expression body scopes are built from.
    pub(crate) fn value_facts(&self) -> crate::validate::ValueFacts {
        self.value.clone()
    }

    /// The env a subquery-expression body scope is built from: `env` less
    /// [`Self::row_dropped`].
    fn subquery_body_env(&self) -> Env {
        let mut env = self.env.clone();
        for name in self.row_dropped {
            env.remove(name);
        }
        env
    }
}

pub(crate) fn check_expr(
    ctx: ExprCtx<'_>,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    expr: &Expr,
) -> Result<()> {
    check_expr_ctx(ctx, is_write_procedure, expr, ExprPos::Value)
}

pub(crate) fn check_pred(
    ctx: ExprCtx<'_>,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    expr: &Expr,
) -> Result<()> {
    let pos = ExprPos::Boolean("predicate");
    pos.reject_static_non_bool(expr)?;
    if let Expr::Variable(v) = expr {
        if matches!(
            ctx.env.get_name(v),
            Some(Binding::Node | Binding::Rel | Binding::Path)
        ) {
            return Err(Error::invalid_argument_type(
                "an entity or path is not a boolean predicate",
            )
            .into_syntax());
        }
    }
    check_expr_ctx(ctx, is_write_procedure, expr, pos)
}

pub(crate) fn is_delete_target(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Variable(_)
            | Expr::Property { .. }
            | Expr::Subscript { .. }
            | Expr::Function { .. }
            | Expr::Case { .. }
            // `DELETE null` is a legal no-op (Neo4j acceptance
            // `Finish.feature`); the executor ignores `Value::Null`.
            | Expr::Null
    )
}

/// The operand an expression reads as a map: a property access's base or
/// a map projection's target (which the projection reads as a map,
/// whatever its items). The one extractor for a caller that does not
/// already know the expression's shape — the plan-cache hit veto's alias
/// test; the `reject_property_on_non_map` arms destructure their own
/// known shapes directly.
pub(crate) fn map_read_operand(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Property { expr: base, .. } | Expr::MapProjection { expr: base, .. } => Some(base),
        _ => None,
    }
}

/// The one property-access-on-non-map rejection: a variable bound to a
/// path or a statically non-map kind ([`Binding::is_statically_non_map`]
/// — a WITH-projected literal or a pinned UNWIND/FOR element) has no
/// properties to read. Both map-read positions ([`map_read_operand`])
/// share it, so "what is not map-like" is decided once; any other
/// operand's kind is the runtime's to judge.
fn reject_property_on_non_map(env: &Env, operand: &Expr) -> Result<()> {
    if bare_variable_binding(env, operand)
        .is_some_and(|binding| binding == Binding::Path || binding.is_statically_non_map())
    {
        return Err(
            Error::invalid_argument_type("property access on a non-map value").into_syntax(),
        );
    }
    Ok(())
}

/// The one label-write target's statically-known non-node rejection
/// (REL8-2781): a `SET x:Label` / `SET labels(x) = …` / `REMOVE x:Label`
/// target bound to a statically-known non-node kind
/// ([`Binding::is_statically_non_node`] — a projected literal, a typed
/// UNWIND/FOR element, a relationship, path, list or map binding) names
/// nothing that can carry labels, and the reference rejects exactly that
/// class during semantic analysis (live 2026.10.1, probed: a compile-time
/// `Neo.ClientError.Statement.SyntaxError`, `Type mismatch: expected Node
/// but was <kind>`, whatever the row count — a zero-row `MATCH` fails the
/// statement; the same probe round keeps a mixed or map-element UNWIND, a
/// dynamic source and a parameter in the runtime's per-row family). The
/// phase and class match live; the text keeps the engine's authored
/// spelling, the property-form gate's split (REL8-2618's `property
/// access on a non-map value`). Every undecided binding (`Value`) and
/// every non-variable target expression defers: the executor's resolver
/// answers those per row with the reference's runtime `TypeError`.
pub(crate) fn reject_label_target_on_non_node(
    env: &Env,
    target: &Expr,
    err: &'static str,
) -> Result<()> {
    reject_write_target(env, target, err, Binding::is_statically_non_node)
}

/// The one write-target gate both statically-known-kind rejections share:
/// a bare-variable `target` whose binding `rejects` is the compile-time
/// `err`. Every other target expression defers to the executor's per-row
/// check, and each caller owns its predicate and its authored sentence.
fn reject_write_target(
    env: &Env,
    target: &Expr,
    err: &'static str,
    rejects: impl Fn(Binding) -> bool,
) -> Result<()> {
    if bare_variable_binding(env, target).is_some_and(rejects) {
        return Err(Error::syntax(err));
    }
    Ok(())
}

/// The binding of a bare-variable expression, `None` for every other shape
/// (or an unbound name): the one precondition the property-read and the
/// write-target gates share before they test a static-kind predicate.
fn bare_variable_binding(env: &Env, expr: &Expr) -> Option<Binding> {
    match expr {
        Expr::Variable(name) => env.get_name(name).copied(),
        _ => None,
    }
}

/// The map-write target's statically-known non-entity rejection: a `SET v =
/// <map>` / `SET v += <map>` target bound to a kind no entity can be (a
/// projected scalar, list, group or map, a path, a typed UNWIND/FOR element,
/// [`Binding::is_statically_non_entity`]) names nothing that carries
/// properties, and the reference rejects exactly that class during semantic
/// analysis (`expected Node or Relationship but was <kind>`, whatever the row
/// count). Phase and class match; the text keeps the engine's authored
/// spelling, the label gate's split. Every undecided binding (`Value`) and
/// every non-variable target defers to the executor's per-row check.
pub(crate) fn reject_map_write_target_on_non_entity(
    env: &Env,
    target: &Expr,
    err: &'static str,
) -> Result<()> {
    reject_write_target(env, target, err, Binding::is_statically_non_entity)
}

pub(crate) fn check_nonneg_int_arg(expr: &Expr) -> Result<()> {
    // One authored detail (`relate_core`), one token composition; this layer
    // decides only the class.
    let negative = matches!(expr, Expr::Int(i) if *i < 0)
        || matches!(
            expr,
            Expr::Unary {
                op: UnaryOp::Minus,
                expr,
            } if matches!(expr.as_ref(), Expr::Int(i) if *i > 0)
        );
    if negative {
        return Err(Error::syntax(relate_core::negative_page_bound_text()));
    }
    Ok(())
}

/// Whether the expression is non-static for CIP-34 concurrency / CIP-198
/// retry-duration purposes: it references a variable, a map projection (its
/// base is a row value), a pattern, or a subquery — at any nesting depth.
/// This is a single fold over `Expr::children`, so no variant (e.g. a list
/// comprehension under a subscript) can smuggle a variable past the check.
pub(crate) fn expr_non_static(expr: &Expr) -> bool {
    expr.any(&mut |e| {
        matches!(e, Expr::Variable(_) | Expr::MapProjection { .. }) || e.is_scope_bearing()
    })
}

fn expr_contains_rand(expr: &Expr) -> bool {
    expr.any(&mut |e| {
        matches!(e, Expr::Function { name, .. }
            if name.with_str(|n| n.eq_ignore_ascii_case("rand")))
    })
}

/// The known-function check the binder applies to lowered IR. Delegates to
/// the single registry owned by `relate-front` (`KNOWN_FUNCTIONS` plus
/// the unadvertised lowered-internal names such as `string.interp`), so a
/// function advertised by `SHOW FUNCTIONS` can no longer be rejected here
/// (and vice versa).
fn is_known_function(name: &str) -> bool {
    relate_front::is_known_function(name)
}

/// The policy every subquery-expression body (`EXISTS { … }`, `COUNT { … }`,
/// `COLLECT { … }`) must satisfy: resolve the enclosing scope as its imports,
/// reject a NEXT-stage projection that shadows one, forbid `FINISH` and
/// writes, validate the body under the enclosing bindings, and return the
/// body's validated output names. The one kind-specific rule — COLLECT's
/// single-column requirement — is the `check_expr_ctx` subquery arm's
/// `CollectSubquery` test, at the site that owns that difference. The body's chain validates through the
/// canonical driver ([`validate_query_with_env`] over
/// [`StageSeed::expression_body`]), so the one chain-advance policy — the
/// VALUE facts' boundary advance, the conclude rule, the `NEXT` seeding —
/// governs it exactly as it governs a planned statement.
fn check_subquery_expression(
    scope: crate::validate::Scope,
    gate: crate::validate::write::SubqueryWriteGate,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    query: &relate_ir::Query,
) -> Result<Vec<String>> {
    // The 42N07 import set is the scope's own carried fact —
    // `Scope::expression_body` built it from exactly the outer env's
    // keys — never re-derived here from the env a second time.
    let imported: Vec<String> = scope.imports.iter().cloned().collect();
    reject_projection_shadowing(query, &imported)?;
    reject_binding_shadowing(query, &scope.env)?;
    let seed = StageSeed::expression_body(scope);
    let persistent: Vec<String> = seed
        .scope
        .env
        .keys()
        .filter(|name| !seed.scope.value.contains_const(name))
        .cloned()
        .collect();
    let scoped_query = query_with_persistent_imports(query, &persistent);
    match gate {
        crate::validate::write::SubqueryWriteGate::Pending => {
            crate::validate::write::reject_subquery_expression_body(
                &scoped_query,
                is_write_procedure,
            )?;
        }
        crate::validate::write::SubqueryWriteGate::Verified => {
            crate::validate::write::reject_subquery_expression_finish(&scoped_query)?;
        }
    }
    validate_query_with_env(
        &scoped_query,
        seed,
        is_write_procedure,
        ConcludingScope::Expression,
    )
}

fn check_expr_ctx(
    ctx: ExprCtx<'_>,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    expr: &Expr,
    pos: ExprPos,
) -> Result<()> {
    match expr {
        Expr::Variable(v) => {
            require_bound(ctx.env, v)?;
        }
        Expr::Star => {}
        Expr::Function { name, args, .. } => {
            check_call(ctx, is_write_procedure, name, args)?;
        }
        Expr::Property { expr: inner, .. } => {
            reject_property_on_non_map(ctx.env, inner)?;
            expr.try_each_child(&mut |child| check_expr(ctx, &mut *is_write_procedure, child))?;
        }
        Expr::Unary { op, expr: operand } => {
            let operand_pos = match op {
                UnaryOp::Not => ExprPos::Boolean("NOT"),
                UnaryOp::Plus | UnaryOp::Minus | UnaryOp::IsNull | UnaryOp::IsNotNull => {
                    ExprPos::Value
                }
            };
            check_operands(
                ctx,
                is_write_procedure,
                operand_pos,
                &[operand.as_ref()],
                false,
            )?;
        }
        Expr::Binary { op, left, right } => {
            check_binary(ctx, is_write_procedure, *op, left, right)?;
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(operand) = operand {
                check_expr_ctx(ctx, is_write_procedure, operand, pos)?;
            }
            for (when, then) in when_then {
                check_pred(ctx, is_write_procedure, when)?;
                check_expr_ctx(ctx, is_write_procedure, then, pos)?;
            }
            if let Some(e) = else_expr {
                check_expr_ctx(ctx, is_write_procedure, e, pos)?;
            }
        }
        Expr::ListComp {
            ident,
            list,
            predicate,
            projection,
        } => {
            check_expr(ctx, is_write_procedure, list)?;
            ctx.with_locals(&[(ident, Binding::Value)], |inner| {
                if let Some(p) = predicate {
                    check_pred(inner, is_write_procedure, p)?;
                }
                check_expr(inner, is_write_procedure, projection)
            })?;
        }
        Expr::MapComp {
            key_ident,
            value_ident,
            source,
            predicate,
            key_expr,
            value_expr,
        } => {
            check_expr(ctx, is_write_procedure, source)?;
            let mut locals = Vec::with_capacity(2);
            if let Some(k) = key_ident {
                locals.push((k, Binding::Value));
            }
            locals.push((value_ident, Binding::Value));
            ctx.with_locals(&locals, |inner| {
                if let Some(p) = predicate {
                    check_pred(inner, is_write_procedure, p)?;
                }
                check_expr(inner, is_write_procedure, key_expr)?;
                check_expr(inner, is_write_procedure, value_expr)
            })?;
        }
        Expr::Quantifier {
            ident,
            list,
            predicate,
            ..
        } => {
            check_expr(ctx, is_write_procedure, list)?;
            ctx.with_locals(&[(ident, Binding::Value)], |inner| {
                check_pred(inner, is_write_procedure, predicate)
            })?;
        }
        Expr::Reduce {
            accumulator,
            initial,
            ident,
            list,
            expression,
        } => {
            check_expr(ctx, is_write_procedure, initial)?;
            check_expr(ctx, is_write_procedure, list)?;
            ctx.with_locals(
                &[(accumulator, Binding::Value), (ident, Binding::Value)],
                |inner| check_expr(inner, is_write_procedure, expression),
            )?;
        }
        Expr::AllReduce {
            accumulator,
            initial,
            ident,
            list,
            expression,
            predicate,
        } => {
            check_expr(ctx, is_write_procedure, initial)?;
            check_expr(ctx, is_write_procedure, list)?;
            ctx.with_locals(
                &[(accumulator, Binding::Value), (ident, Binding::Value)],
                |inner| {
                    check_expr(inner, is_write_procedure, expression)?;
                    check_pred(inner, is_write_procedure, predicate)
                },
            )?;
        }
        Expr::PatternPred { path } => {
            if !pos.allows_pattern_pred() {
                return Err(Error::syntax(
                    "UnexpectedSyntax: pattern predicates are only valid in WHERE",
                ));
            }
            check_pattern_pred_vars(ctx, is_write_procedure, path)?;
            if path.rels.is_empty() {
                return Err(Error::syntax(
                    "InvalidArgumentType: a node pattern is not a valid predicate",
                ));
            }
            check_path_exprs(ctx, is_write_procedure, path)?;
        }
        Expr::ShortestPath { path, .. } => {
            check_pattern_pred_vars(ctx, is_write_procedure, path)?;
            check_path_exprs(ctx, is_write_procedure, path)?;
        }
        Expr::MapProjection {
            expr: target,
            items,
        } => {
            check_expr(ctx, is_write_procedure, target)?;
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { value, .. } => {
                        check_expr(ctx, is_write_procedure, value)?
                    }
                    MapProjectionItem::Variable { name } => {
                        require_bound(ctx.env, name)?;
                    }
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {}
                }
            }
            reject_property_on_non_map(ctx.env, target)?;
        }
        Expr::ExistsSubquery { query, origin }
        | Expr::CountSubquery { query, origin }
        | Expr::CollectSubquery { query, origin } => {
            let body = crate::validate::Scope::origin_body(
                ctx.subquery_body_env(),
                ctx.value_facts(),
                origin,
            );
            let names = check_subquery_expression(
                body,
                ctx.subquery_write_gate,
                is_write_procedure,
                query,
            )?;
            if matches!(expr, Expr::CollectSubquery { .. }) && names.len() != 1 {
                return Err(Error::syntax(
                    "CollectExpressionMustReturnSingleColumn: COLLECT { } requires one column",
                ));
            }
        }
        Expr::Subscript { expr: inner, index } => {
            crate::literal::reject_float_integer_site(expr)?;
            check_expr(ctx, is_write_procedure, inner)?;
            check_expr(ctx, is_write_procedure, index)?;
        }
        Expr::Slice { .. } => {
            crate::literal::reject_float_integer_site(expr)?;
            expr.try_each_child(&mut |child| check_expr(ctx, &mut *is_write_procedure, child))?;
        }
        other => {
            other.try_each_child(&mut |child| check_expr(ctx, &mut *is_write_procedure, child))?;
        }
    }
    Ok(())
}

/// A function call's checks: the unknown-name rule, the per-name rules
/// (the family rules, the shared arity table and the `FUNCTION_META` row,
/// all inside `apply_function_meta`), and the argument walk.
fn check_call(
    ctx: ExprCtx<'_>,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    name: &FunctionName,
    args: &[Expr],
) -> Result<()> {
    if !name.with_str(is_known_function) {
        return Err(name.with_str(Error::unknown_function));
    }
    let walk = apply_function_meta(ctx.env, name, args)?;
    let is_agg = name.with_str(is_agg_fn);
    if is_agg && args.iter().any(expr_contains_rand) {
        return Err(Error::syntax(
            "NonConstantExpression: aggregations cannot contain rand()",
        ));
    }
    // An aggregate's arguments read the incoming row, before the
    // projection drops any name from it.
    let arg_ctx = if is_agg {
        ctx.with_row_dropped(&[])
    } else {
        ctx
    };
    for (index, a) in args.iter().enumerate() {
        if walk.skip == Some(index) {
            continue;
        }
        check_expr_ctx(arg_ctx, is_write_procedure, a, walk.pos)?;
    }
    Ok(())
}

/// Walk every operand at `pos`, then reject a statically non-boolean one when
/// `pos` reads booleans: all operands are walked first, so a name error
/// outranks the static type rejection. `skip_static_check` carries
/// [`check_binary`]'s absorbing-constant exemption (ADR-0511): the walk
/// always runs, the static-type rejection is the one phase it skips.
fn check_operands(
    ctx: ExprCtx<'_>,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    pos: ExprPos,
    operands: &[&Expr],
    skip_static_check: bool,
) -> Result<()> {
    for operand in operands {
        check_expr_ctx(ctx, is_write_procedure, operand, pos)?;
    }
    if !skip_static_check {
        for operand in operands {
            pos.reject_static_non_bool(operand)?;
        }
    }
    Ok(())
}

/// A binary node's checks: operand walks, the boolean-operand requirement,
/// and the `IN` list rule.
///
/// `BinaryOp::absorbing_constant` folds a boolean connective's value at
/// evaluation time (`x OR true` → `true`), but live Neo4j still resolves
/// both operands' variables first — `true OR zz`, `zz OR true` and `false
/// AND zz` all raise `Variable 'zz' not defined` — so the fold is a
/// runtime-value shortcut, never a scope-checking exemption: both operands
/// are always walked for name resolution. ADR-0511 (LABS-400) keeps a
/// narrower exemption on top: a statically non-boolean operand the fold
/// discards (`1 OR true`) is not rejected for its static type, since the
/// whole node evaluates to the constant regardless of that operand's type.
fn check_binary(
    ctx: ExprCtx<'_>,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
) -> Result<()> {
    check_operands(
        ctx,
        is_write_procedure,
        ExprPos::of_binary_operands(op),
        &[left, right],
        op.absorbing_constant(left, right).is_some(),
    )?;
    if op == BinaryOp::In {
        if let Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String(_) = right {
            return Err(Error::syntax(format!(
                "InvalidArgumentType: {} requires a list",
                BinaryOp::In.as_str()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_names::SmallName;

    fn ctx(env: &Env) -> ExprCtx<'_> {
        static EMPTY_VALUE: std::sync::OnceLock<crate::validate::ValueFacts> =
            std::sync::OnceLock::new();
        ExprCtx::new(
            env,
            EMPTY_VALUE.get_or_init(crate::validate::ValueFacts::default),
        )
    }

    #[test]
    fn static_boolean_requiring_sites_raise_the_syntax_class() {
        let mut env = Env::new();
        env.insert("n".to_string(), Binding::Node);

        let err = check_pred(ctx(&env), &mut |_| false, &Expr::Int(1)).unwrap_err();
        assert!(matches!(err, Error::Syntax(_)), "predicate: {err:?}");
        assert!(
            err.to_string().contains("predicate requires a boolean"),
            "{err}"
        );

        let err = check_pred(
            ctx(&env),
            &mut |_| false,
            &Expr::Variable(SmallName::from_name("n")),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Syntax(_)), "entity: {err:?}");
        assert!(
            err.to_string()
                .contains("an entity or path is not a boolean predicate"),
            "{err}"
        );

        let and = Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(Expr::Int(1)),
            right: Box::new(Expr::Bool(true)),
        };
        let err = check_expr(ctx(&env), &mut |_| false, &and).unwrap_err();
        assert!(matches!(err, Error::Syntax(_)), "{err:?}");
        assert!(err.to_string().contains("AND requires a boolean"), "{err}");

        let not = Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(Expr::Int(1)),
        };
        let err = check_expr(ctx(&env), &mut |_| false, &not).unwrap_err();
        assert!(matches!(err, Error::Syntax(_)), "{err:?}");
        assert!(err.to_string().contains("NOT requires a boolean"), "{err}");
    }

    #[test]
    fn a_folded_away_boolean_operand_is_exempt_from_the_static_rule() {
        let env = Env::new();
        let or = Expr::Binary {
            op: BinaryOp::Or,
            left: Box::new(Expr::Int(1)),
            right: Box::new(Expr::Bool(true)),
        };
        check_expr(ctx(&env), &mut |_| false, &or)
            .unwrap_or_else(|e| panic!("folded-away operand rejected: {e}"));
    }
}
