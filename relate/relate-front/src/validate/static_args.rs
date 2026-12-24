//! The statically-typed builtin arguments — and the operator operands (the
//! `IN` list slot, the `=~` string slot, a subscript's base and index) —
//! beyond the literal the argument itself spells: the scope-ordered pass that types a call's arguments
//! through the bindings and parameters the statement carries — a
//! pattern-bound entity (`toUpper(r)`), a variable projected from a
//! statically-known expression (`WITH 1 AS x RETURN toUpper(x)`, an
//! `UNWIND`/`FOR` element from a homogeneous list), a call's declared
//! return type (`toUpper(date())`), and a bound parameter (`toUpper($p)`
//! with `p = 1`, live's sentence naming the parameter). Live Neo4j
//! 2026.10.1 answers every one of those during semantic analysis
//! (`SyntaxError` 22G03, `Type mismatch: expected … but was …`), whatever
//! the row count; an argument only a row decides (a property read, a
//! runtime-typed variable) keeps the runtime type error.
//!
//! The per-call rule itself is one function,
//! [`check_static_input_call`], judged against relate-core's
//! [`static_input_signature`] table: the front battery's env-less pass
//! (the literal half, [`super::static_calls`]) and this module's scoped
//! pass both call it, the former with no bindings and no parameters, the
//! latter with the clause-ordered ones — the LABS-709 `dynamic` module's
//! shape. The battery runs first, so a literal rejection it already made
//! never re-fires here; everything this pass adds is a verdict the
//! env-less half could not reach.
//!
//! The scope model is not this module's: [`ArgTypeVisit`] supplies the
//! argument-kind payload to the one scope-ordered clause walk
//! (`scope::expr_scope::walk_scope_ordered` — which names are in scope at
//! each clause, every nested-body seed), the pattern positions' kinds
//! come from the canonical pattern walk's argument-kind fold
//! (`scope::pattern_usage::bind_clause_arg_kinds`), and the
//! literal-kind correspondence is relate-core's
//! (`StaticArgKind::literal_kind`). Deliberate under-approximations,
//! answered per row instead of at compile time (live refuses them during
//! semantic analysis): a quantifier's or comprehension's bound element,
//! and the union-reducing expressions (`coalesce`, `CASE`) relate-core's
//! module header records.
//!
//! The plan-cache half of the same rule lives in the planner's hit veto
//! (`relate-planner/src/hit_veto/mod.rs`): a cached template's placeholders
//! and a caller's parameters are values, so
//! [`validate_scoped_static_arguments`] runs per original compile and the
//! veto re-derives the verdict on a hit.

use std::collections::BTreeMap;

use relate_core::{StaticArgKind, Value};
use relate_error::{EngineError, ErrorKind};
use relate_names::SmallName;
use relate_parser::{Clause, Expr, ExprKind, LiteralValue, Statement};

use crate::ast::collect::binder_names;
use crate::ast::tree::{unparen, walk_expr};
use crate::ident_hash::{IdentHashMap, IdentHashSet};

use super::scope::pattern_usage::bind_clause_arg_kinds;
use super::scope::walk_scope_ordered;
use super::scope::ScopeOrderedVisit;
use super::static_literal::{is_regex_operator, static_type_in};

/// The scope-ordered pass's payload visitor: the statement's bound
/// parameters (the caller's own plus the plan cache's `$__AUTO_*__`
/// placeholders — a placeholder resolves through
/// [`relate_core::auto_literal`], a caller's parameter through the map)
/// and the argument-kind answers each binding shape's payload reads.
/// The battery's env-less half passes the empty map — no bindings, no
/// parameters, only what the argument's own text decides.
struct ArgTypeVisit<'a> {
    params: &'a BTreeMap<String, Value>,
}

impl<'a> ScopeOrderedVisit<StaticArgKind> for ArgTypeVisit<'a> {
    fn item_payload(
        &self,
        expr: &Expr,
        incoming: &IdentHashMap<SmallName, StaticArgKind>,
    ) -> Option<StaticArgKind> {
        // The empty shadow set: a projection item is a clause position,
        // not an expression-local binder's body.
        resolve_arg(
            unparen(expr),
            incoming,
            self.params,
            &IdentHashSet::default(),
        )
        .filter(|resolved| !resolved.is_float_parameter())
        .map(|resolved| resolved.kind)
    }

    fn unwind_payload(
        &self,
        source: &Expr,
        bindings: &IdentHashMap<SmallName, StaticArgKind>,
    ) -> Option<StaticArgKind> {
        // An UNWIND/FOR source's element kind: a list whose elements are
        // uniformly one statically-known kind binds the alias to that
        // kind (live: `UNWIND [1, 2] AS x` makes `x` an Integer); a
        // caller parameter's list carries no element type, so the alias
        // stays undecided (live answers `UNWIND $l AS x` per row). The
        // empty shadow set — the source is a clause position.
        match resolve_arg(source, bindings, self.params, &IdentHashSet::default())?.kind {
            StaticArgKind::List(Some(element)) => Some(*element),
            _ => None,
        }
    }

    fn pattern_payloads(
        &self,
        clause: &Clause,
    ) -> Result<Vec<(SmallName, StaticArgKind)>, EngineError> {
        // The canonical pattern walk's argument-kind fold — the same one
        // walk that answers the scope vocabulary's `VarType`s, with this
        // module's richer payload beside it. The fold's one error is the
        // nested-quantified-path structural rejection a hand-built AST
        // can carry (the parser refuses the shape, and through the
        // engine the scope pass rejects it before this pass runs): it
        // propagates as the typed error that pass raises for the same
        // shape — never a panic, and no static pin is fabricated for a
        // pattern the canonical walk could not walk.
        let mut kinds = IdentHashMap::default();
        bind_clause_arg_kinds(clause, &mut kinds)?;
        Ok(kinds.into_iter().collect())
    }

    fn check_expr(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, StaticArgKind>,
    ) -> Result<(), EngineError> {
        check_expr_tree(expr, bindings, self.params)
    }
}

/// One resolved argument: its statically-known kind, and the caller
/// parameter it *is* when it is one — live's sentence for a parameter
/// argument names the parameter (`Type mismatch for parameter 'p': …`),
/// while a parameter's value reaching the call through a variable keeps
/// the plain sentence.
struct ResolvedArg {
    kind: StaticArgKind,
    parameter: Option<String>,
}

impl ResolvedArg {
    /// A caller parameter holding a Float: the reference types no such
    /// parameter statically (live: `x IN $p`, `$p[0]`, `[1][$p]`, `'a' =~ $p`
    /// with `$p = 4.7` run, and the non-list cases fail per row), so an
    /// operator operand it fills is the runtime's to judge.
    fn is_float_parameter(&self) -> bool {
        self.parameter.is_some() && self.kind == StaticArgKind::Float
    }

    fn of(kind: StaticArgKind) -> Self {
        Self {
            kind,
            parameter: None,
        }
    }
}

/// The one `InvalidArgumentType` mismatch sentence over a resolved operand:
/// live's `Type mismatch: <detail>`, the parameter form naming the
/// caller's parameter when the operand itself is one, located at the
/// operand.
fn mismatch_error(arg: &Expr, resolved: &ResolvedArg, detail: String) -> EngineError {
    let subject = match &resolved.parameter {
        Some(parameter) => format!("Type mismatch for parameter '{parameter}': "),
        None => "Type mismatch: ".to_string(),
    };
    EngineError::semantic(ErrorKind::InvalidArgumentType, format!("{subject}{detail}"))
        .located(arg.span)
}

/// [`mismatch_error`] for a refused kind: live's `expected <expected> but
/// was <kind>` detail, built once for every position that judges against an
/// expected-type phrase.
fn expected_mismatch(arg: &Expr, resolved: &ResolvedArg, expected: &str) -> EngineError {
    mismatch_error(
        arg,
        resolved,
        format!("expected {expected} but was {}", resolved.kind.camel_name()),
    )
}

/// Formats and raises the `InvalidArgumentType` rejection for any position in
/// `args` whose statically-known kind is refused by `rejection` — shared by
/// builtin-call signatures (`check_static_input_call`) and `PATH [...]`
/// element positions (`relate_core::static_path_element_rejection`).
fn check_positional_args(
    args: &[Expr],
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
    rejection: impl Fn(usize, &StaticArgKind) -> Option<&'static str>,
) -> Result<(), EngineError> {
    for (position, arg) in args.iter().enumerate() {
        let Some(resolved) = resolve_arg(arg, bindings, params, shadowed) else {
            continue;
        };
        if let Some(expected) = rejection(position, &resolved.kind) {
            return Err(expected_mismatch(arg, &resolved, expected));
        }
    }
    Ok(())
}

/// The one per-call rule over relate-core's static input table: every
/// argument position the signature judges, left to right, against the
/// argument's statically-known kind. A wrong count is the arity rule's
/// (live reports it first), an undecided kind is the runtime's, and the
/// rejection is live's sentence under the `InvalidArgumentType` class —
/// the parameter form when the argument itself is a caller parameter.
/// The bindings are the scope the surrounding clause walk holds (empty
/// for the battery's env-less half); `params` the statement's bound
/// parameters; `shadowed` the expression-local binder names — a
/// quantifier's, comprehension's, reduce's or pattern comprehension's
/// own variable shadows every clause-scope binding of the same name
/// inside its body, so a reference to one is undecided (the bound
/// element's kind is the module's documented gap), never the outer
/// binding.
pub(super) fn check_static_input_call(
    name: &str,
    args: &[Expr],
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    let canonical = crate::agg::canonical_function_name(name);
    if relate_core::is_list_argument_function(canonical) {
        check_list_arguments(canonical, args, bindings, params, shadowed)?;
    }
    let Some(signature) = relate_core::static_input_signature(canonical) else {
        return Ok(());
    };
    if !signature.judges_count(args.len()) {
        return Ok(());
    }
    check_positional_args(args, bindings, params, shadowed, |position, kind| {
        relate_core::static_input_rejection(signature, position, kind)
    })
}

/// The list-argument `coll.*` rule (ADR-0881): every argument position, left
/// to right, whose statically-known kind is neither a list nor null is live's
/// 22N27 sentence naming the function and the position — whatever the
/// sibling arguments are, so `coll.hasAnyOf(null, 1)` is refused while a
/// per-row argument keeps the runtime's null-before-type order. A Float
/// caller parameter is undecided, like every operand position.
fn check_list_arguments(
    canonical: &str,
    args: &[Expr],
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for (position, arg) in args.iter().enumerate() {
        let Some(resolved) = resolve_arg(arg, bindings, params, shadowed)
            .filter(|resolved| !resolved.is_float_parameter())
        else {
            continue;
        };
        if let Some(display) =
            relate_core::static_list_argument_rejection(canonical, args.len(), &resolved.kind)
        {
            return Err(EngineError::semantic(
                ErrorKind::InvalidArgumentType,
                format!(
                    "Invalid input '{}' for argument at index {position} of function \
                     {display}. Expected to be LIST.",
                    resolved.kind.wire_name()
                ),
            )
            .located(arg.span));
        }
    }
    Ok(())
}

/// The statically-known kind of one argument, resolved through the
/// bindings and parameters: literals (a list decorated with its uniform
/// element kind), plan-cache placeholders, caller parameters, variables,
/// the calls whose declared return the core table knows, `count(*)`, and
/// — through the shared operator lattice, projected by the one literal
/// correspondence — a constant expression over any of those. `None` is
/// the runtime's to answer.
fn resolve_arg(
    expr: &Expr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Option<ResolvedArg> {
    match &unparen(expr).kind {
        ExprKind::Literal(LiteralValue::Null) => Some(ResolvedArg::of(StaticArgKind::Null)),
        ExprKind::Literal(LiteralValue::Bool(_)) => Some(ResolvedArg::of(StaticArgKind::Boolean)),
        ExprKind::Literal(LiteralValue::Integer(_)) => {
            Some(ResolvedArg::of(StaticArgKind::Integer))
        }
        ExprKind::Literal(LiteralValue::Float(_)) => Some(ResolvedArg::of(StaticArgKind::Float)),
        ExprKind::Literal(LiteralValue::String(_)) => Some(ResolvedArg::of(StaticArgKind::String)),
        ExprKind::List(items) => {
            // The one uniform-element fold (relate-core's), over this
            // pass's per-item resolutions: uniformly one decided kind
            // decorates the list, everything else leaves `List<T>`.
            let element = StaticArgKind::uniform_element(items.iter().map(|item| {
                resolve_arg(item, bindings, params, shadowed).map(|resolved| resolved.kind)
            }));
            Some(ResolvedArg::of(StaticArgKind::List(element)))
        }
        ExprKind::Map(_) => Some(ResolvedArg::of(StaticArgKind::Map)),
        ExprKind::PathConstruct(_) => Some(ResolvedArg::of(StaticArgKind::Path)),
        // A plan-cache placeholder stands for the literal it replaced
        // (ADR-0503): its value's kind, the plain sentence. Any other
        // name is a caller's parameter: its value's kind under the
        // parameter typing — no static kind for a byte array (live
        // answers it per row), elements dropped for a list, a map the
        // reference's union — the sentence naming it.
        ExprKind::Parameter(name) => match relate_core::auto_literal(name) {
            Some(value) => Some(ResolvedArg::of(StaticArgKind::of_literal_value(&value))),
            None => params.get(name.as_str()).and_then(|value| {
                StaticArgKind::of_param_value(value).map(|kind| ResolvedArg {
                    kind,
                    parameter: Some(name.clone()),
                })
            }),
        },
        // A reference to an expression-local binder's variable reads the
        // bound element — the module's documented gap — never the
        // clause-scope binding of the same name it shadows (the
        // MiscAcceptance path-shadowing shape: `ALL(p IN nodes(p) WHERE
        // …)` with an outer path `p`), through the one clause-scope
        // lookup the operator lattice's operand resolution follows too.
        ExprKind::Variable(name) => super::scope::shadowed_scope_kind(bindings, shadowed, name)
            .map(|kind| ResolvedArg::of(kind.clone())),
        ExprKind::FunctionCall(call) => {
            let name = call.name.with_str(str::to_ascii_lowercase);
            relate_core::static_call_return(&name).map(ResolvedArg::of)
        }
        ExprKind::CountStar => Some(ResolvedArg::of(StaticArgKind::Integer)),
        // The operator lattice over the same bindings, through the same
        // clause-scope lookup: a decided constant expression keeps its
        // type (`toUpper(x + 1)` with an integer `x`), a shadowed binder
        // name inside one is undecided like a direct reference (live
        // 2026.10.1 answers `toUpper(p + p)` over a String quantifier
        // element — the outer Integer `p` never reaches the fold), and
        // everything else defers.
        ExprKind::Unary(_) | ExprKind::Binary(_) | ExprKind::Comparison(_) => {
            let literal = static_type_in(expr, &|name: &SmallName| {
                super::scope::shadowed_scope_kind(bindings, shadowed, name)
                    .and_then(StaticArgKind::literal_kind)
            })?;
            Some(ResolvedArg::of(StaticArgKind::from(literal)))
        }
        _ => None,
    }
}

/// The statically-known kind of one expression with no scope bindings,
/// no bound parameters and no expression-local shadowing — what the
/// expression's own text decides (a literal, a list, a map, a call whose
/// declared return the core table knows, `count(*)`, a constant
/// expression over those), never what a scope or a parameter value
/// would. The one env-less resolution, over the same
/// [`resolve_arg`]: the local-callables rewrite judges a written
/// parameter type against it at every call site
/// (`local_callables::rewrite`'s `complete_args`), where no scope walk
/// runs.
pub(crate) fn envless_static_kind(expr: &Expr) -> Option<StaticArgKind> {
    resolve_arg(
        unparen(expr),
        &IdentHashMap::default(),
        &BTreeMap::new(),
        &IdentHashSet::default(),
    )
    .map(|resolved| resolved.kind)
}

/// The scope-ordered pass: [`check_static_input_call`] over every
/// expression of every clause, against the bindings the one scope-ordered
/// clause walk holds at that point. Scope-sensitive, so it runs per
/// top-level statement body — the [`super::dynamic`] module's entry
/// shape.
pub(super) fn validate_scoped_static_arguments(
    stmt: &Statement,
    params: &BTreeMap<String, Value>,
) -> Result<(), EngineError> {
    let visit = ArgTypeVisit { params };
    let bindings = IdentHashMap::default();
    walk_scope_ordered(stmt, &bindings, &visit)?;
    Ok(())
}

/// Every expression node of one root: the typed-builtin calls and `PATH [...]`
/// constructors are judged against the bindings the surrounding clause walk
/// carries, with the root's expression-local binder names shadowing their
/// clause-scope twins inside their bodies.
fn check_expr_tree(
    expr: &Expr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
) -> Result<(), EngineError> {
    let shadowed = binder_names(expr)?;
    walk_expr(expr, &mut |expr| {
        match &expr.kind {
            ExprKind::FunctionCall(call) => {
                let name = call.name.with_str(str::to_ascii_lowercase);
                check_static_input_call(&name, &call.args, bindings, params, &shadowed)?;
            }
            ExprKind::PathConstruct(elements) => {
                check_positional_args(
                    elements,
                    bindings,
                    params,
                    &shadowed,
                    relate_core::static_path_element_rejection,
                )?;
            }
            ExprKind::In(ie) => judge_operand(
                &ie.list,
                (bindings, params, &shadowed),
                relate_core::static_in_list_rejection,
            )?,
            ExprKind::Comparison(c) if is_regex_operator(c.op) => {
                for operand in [&c.left, &c.right] {
                    judge_operand(
                        operand,
                        (bindings, params, &shadowed),
                        relate_core::static_regex_operand_rejection,
                    )?;
                }
            }
            ExprKind::Subscript(s) => check_subscript_kinds(s, bindings, params, &shadowed)?,
            _ => {}
        }
        Ok(())
    })
}

/// One operator operand against its slot: a decided operand
/// ([`decided_operand`]) whose kind `rejection` refuses is the
/// `expected … but was …` mismatch. The scope the clause walk holds is the
/// one `(bindings, params, shadowed)` argument.
fn judge_operand(
    operand: &Expr,
    scope: (
        &IdentHashMap<SmallName, StaticArgKind>,
        &BTreeMap<String, Value>,
        &IdentHashSet<SmallName>,
    ),
    rejection: fn(&StaticArgKind) -> Option<&'static str>,
) -> Result<(), EngineError> {
    let (bindings, params, shadowed) = scope;
    match decided_operand(operand, bindings, params, shadowed) {
        Some(resolved) => match rejection(&resolved.kind) {
            Some(expected) => Err(expected_mismatch(operand, &resolved, expected)),
            None => Ok(()),
        },
        None => Ok(()),
    }
}

/// A variable or caller-parameter operand's statically-known kind: the
/// operands the scoped pass judges. A literal spelling — and a plan-cache
/// placeholder standing for one — keeps its own rules (the env-less
/// battery's, and the corpus-pinned runtime answers: `'abc'[1]` stays a
/// per-row `TypeError`), so only what a scope or a parameter value decides
/// is read here.
fn decided_operand(
    expr: &Expr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Option<ResolvedArg> {
    match &unparen(expr).kind {
        ExprKind::Variable(_) => resolve_arg(expr, bindings, params, shadowed),
        ExprKind::Parameter(name) if relate_core::auto_literal(name).is_none() => {
            resolve_arg(expr, bindings, params, shadowed)
                .filter(|resolved| !resolved.is_float_parameter())
        }
        _ => None,
    }
}

/// A subscript's base and index kinds against the reference's per-base
/// matrix ([`relate_core::static_subscript_fault`]): judged only when the
/// base is a decided operand ([`decided_operand`]); the index (or a slice
/// bound) may be any statically-known expression. The index operands are
/// resolved once, each paired with its position, so the faulting operand is
/// read from the same list the fault was judged over.
fn check_subscript_kinds(
    subscript: &relate_parser::SubscriptExpr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    use relate_core::{static_subscript_fault, SubscriptIndex, SubscriptPosition};
    use relate_parser::SubscriptKind;
    let Some(base) = decided_operand(&subscript.expr, bindings, params, shadowed) else {
        return Ok(());
    };
    let positioned: Vec<(SubscriptPosition, Option<&Expr>)> = match &subscript.kind {
        SubscriptKind::Index(index) => vec![(SubscriptPosition::Index, Some(index))],
        SubscriptKind::Slice { from, to } => vec![
            (SubscriptPosition::SliceFrom, from.as_ref()),
            (SubscriptPosition::SliceTo, to.as_ref()),
        ],
    };
    let operands: Vec<(SubscriptPosition, &Expr, ResolvedArg)> = positioned
        .into_iter()
        .filter_map(|(position, expr)| {
            let expr = expr?;
            Some((
                position,
                expr,
                resolve_arg(expr, bindings, params, shadowed)
                    .filter(|resolved| !resolved.is_float_parameter())?,
            ))
        })
        .collect();
    let kind_at = |at: SubscriptPosition| {
        operands
            .iter()
            .find(|(position, ..)| *position == at)
            .map(|(.., resolved)| &resolved.kind)
    };
    let shape = match &subscript.kind {
        SubscriptKind::Index(_) => SubscriptIndex::Single(kind_at(SubscriptPosition::Index)),
        SubscriptKind::Slice { .. } => SubscriptIndex::Slice {
            from: kind_at(SubscriptPosition::SliceFrom),
            to: kind_at(SubscriptPosition::SliceTo),
        },
    };
    let Some((position, expectation)) = static_subscript_fault(&base.kind, shape) else {
        return Ok(());
    };
    let (operand, resolved) = if position == SubscriptPosition::Base {
        (&subscript.expr, &base)
    } else {
        operands
            .iter()
            .find(|(at, ..)| *at == position)
            .map(|(_, expr, resolved)| (*expr, resolved))
            .expect("a fault names an operand the shape was judged over")
    };
    Err(mismatch_error(
        operand,
        resolved,
        expectation.detail(&resolved.kind.camel_name()),
    ))
}

#[cfg(test)]
mod tests;
