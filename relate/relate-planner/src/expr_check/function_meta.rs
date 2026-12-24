//! The per-name planner-side rule table for builtin calls: one
//! [`FunctionMeta`] row per builtin name, matched case-insensitively by
//! [`FunctionName`], carrying the argument-shape rule, the ADR-0175
//! integer-argument sites, the binding-kind / scope rules, and the
//! argument-walk policy ([`ArgWalk`]); the 42I13 arity contracts are one
//! cross-layer table in relate-core (REL8-3114). Split from the
//! expression checker (`shadowing` sets the split precedent) so the checker
//! file is the traversal/predicate policy and this file is the table
//! machinery. The two name-family rules (the temporal constructor family —
//! whose many alias spellings a row per name would duplicate from
//! `is_constructor` — and the `graph.*` composite-only refusal) are the one
//! [`family_rules`] step [`apply_function_meta`] runs before the row lookup,
//! so the dispatcher stays the single place per-name call rules fire.

use relate_core::{
    builtin_arity, integer_args, ArgumentFault, ArityContract, Error, Result, Value,
    LENGTH_REQUIRES_A_PATH,
};
use relate_ir::Expr;
use relate_names::FunctionName;

use super::ExprPos;
use crate::binding::{Binding, Env, EnvBridge};
use crate::literal::{reject_non_integer_literal, static_arg_value};

/// Env-free per-name call rules: a rule judges the call's argument list and
/// returns the authored rejection. Rows live in [`FUNCTION_META`].
type CallRule = fn(&[Expr]) -> Result<()>;

/// Env-dependent per-name call rules: the half that cannot live in the
/// rule column of [`FUNCTION_META`] because it reads the binding scope.
type EnvCallRule = fn(&Env, &[Expr]) -> Result<()>;

/// Argument-walk policy for a builtin call, returned by [`apply_function_meta`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ArgWalk {
    /// Expression position in which each checked argument is evaluated.
    pub(super) pos: ExprPos,
    /// Optional argument index skipped during argument expression checking
    /// (e.g. `property_exists`'s second argument is a property identifier).
    pub(super) skip: Option<usize>,
}

impl ArgWalk {
    const DEFAULT: Self = Self {
        pos: ExprPos::Value,
        skip: None,
    };
}

/// One planner-side rule for a builtin call, matched by [`FunctionName`].
///
/// One table, so a name's arity contract, argument-shape rule, argument-walk
/// policy, and integer-argument sites are decided in one row instead of
/// independent name lookups. The columns are consulted in the order
/// [`apply_function_meta`] documents; a name appears at most once (the
/// `function_meta_rows_are_sorted_and_unique` test).
#[derive(Debug)]
struct FunctionMeta {
    name: &'static str,
    /// The call's argument-list shape rule.
    rule: Option<CallRule>,
    /// ADR-0175 integer-argument sites: (argument index, authored detail
    /// from [`relate_core::integer_args`]).
    int_sites: &'static [(usize, &'static str)],
    /// The binding kinds the first argument's variable may not be bound to,
    /// with the authored rejection *detail* (bare, without the
    /// `InvalidArgumentType` token the consumer composes) — the
    /// `type`/`length`/`properties` family.
    rejected_kinds: Option<(&'static [Binding], &'static str)>,
    /// The env-dependent rule for shapes the kind gate cannot express.
    env_rule: Option<EnvCallRule>,
    /// Argument-walk policy applied after the per-name rules pass.
    walk: ArgWalk,
}

const fn shape_rule(name: &'static str, rule: CallRule) -> FunctionMeta {
    FunctionMeta {
        name,
        rule: Some(rule),
        int_sites: &[],
        rejected_kinds: None,
        env_rule: None,
        walk: ArgWalk::DEFAULT,
    }
}

const fn int_sites_row(
    name: &'static str,
    sites: &'static [(usize, &'static str)],
) -> FunctionMeta {
    FunctionMeta {
        name,
        rule: None,
        int_sites: sites,
        rejected_kinds: None,
        env_rule: None,
        walk: ArgWalk::DEFAULT,
    }
}

const fn kind_row(
    name: &'static str,
    rejected: &'static [Binding],
    message: &'static str,
) -> FunctionMeta {
    FunctionMeta {
        name,
        rule: None,
        int_sites: &[],
        rejected_kinds: Some((rejected, message)),
        env_rule: None,
        walk: ArgWalk::DEFAULT,
    }
}

/// The four `to*List()` rows: the statically-known entity rejection (the
/// one-argument arity contract is a row in relate-core's table). Live Neo4j
/// resolves the signature at compile time, so `toStringList(n)` over a node
/// or `toStringList(r)` over a relationship is GQLSTATUS 22G03 even on an
/// empty graph — both statically-known entity kinds are refused here; a
/// dynamic argument keeps the runtime check.
const fn list_conversion_row(name: &'static str, detail: &'static str) -> FunctionMeta {
    FunctionMeta {
        name,
        rule: None,
        int_sites: &[],
        rejected_kinds: Some((&[Binding::Node, Binding::Rel], detail)),
        env_rule: None,
        walk: ArgWalk::DEFAULT,
    }
}

/// The one planner-side rule table for builtin calls, sorted by name.
const FUNCTION_META: &[FunctionMeta] = &[
    FunctionMeta {
        name: "exists",
        rule: Some(reject_removed_exists_property_form),
        int_sites: &[],
        rejected_kinds: Some((
            &[
                Binding::Node,
                Binding::Rel,
                Binding::Path,
                Binding::List,
                Binding::Group,
            ],
            "exists() requires a pattern or boolean expression",
        )),
        env_rule: None,
        walk: ArgWalk {
            pos: ExprPos::Boolean("exists"),
            skip: None,
        },
    },
    kind_row("labels", &[Binding::Rel], "labels() needs a node"),
    int_sites_row("left", &[(1, integer_args::LEFT_LENGTH.type_error)]),
    FunctionMeta {
        name: "length",
        rule: Some(rule_length_non_path_literal),
        int_sites: &[],
        rejected_kinds: Some((
            &[
                Binding::Node,
                Binding::Rel,
                Binding::Scalar,
                Binding::List,
                Binding::Group,
            ],
            LENGTH_REQUIRES_A_PATH,
        )),
        env_rule: None,
        walk: ArgWalk::DEFAULT,
    },
    shape_rule("point", reject_invalid_point_literals),
    kind_row(
        "properties",
        &[
            Binding::Scalar,
            Binding::List,
            Binding::Group,
            Binding::Path,
        ],
        "properties() needs a node, relationship, or map",
    ),
    FunctionMeta {
        name: "property_exists",
        rule: None,
        int_sites: &[],
        rejected_kinds: None,
        env_rule: None,
        walk: ArgWalk {
            pos: ExprPos::Value,
            skip: Some(1),
        },
    },
    int_sites_row(
        "range",
        &[
            (0, integer_args::RANGE_START.type_error),
            (1, integer_args::RANGE_END.type_error),
            (2, integer_args::RANGE_STEP.type_error),
        ],
    ),
    int_sites_row("right", &[(1, integer_args::RIGHT_LENGTH.type_error)]),
    FunctionMeta {
        name: "size",
        rule: None,
        int_sites: &[],
        rejected_kinds: None,
        env_rule: Some(rule_size_argument),
        walk: ArgWalk::DEFAULT,
    },
    int_sites_row(
        "substring",
        &[
            (1, integer_args::SUBSTRING_START.type_error),
            (2, integer_args::SUBSTRING_LENGTH.type_error),
        ],
    ),
    // `tail` and `size` carry no arity row here: their contracts live in
    // relate-core's `builtin_arity` table (the reference's direction-split
    // sentences), which `apply_function_meta` reads ahead of this table.
    list_conversion_row("tobooleanlist", "toBooleanList() needs a list or vector"),
    list_conversion_row("tofloatlist", "toFloatList() needs a list or vector"),
    list_conversion_row("tointegerlist", "toIntegerList() needs a list or vector"),
    list_conversion_row("tostringlist", "toStringList() needs a list or vector"),
    kind_row("type", &[Binding::Node], "type() needs a relationship"),
];

/// The name-family rules a per-name row cannot express: the temporal
/// constructor family's static construction check (a row per alias spelling
/// would duplicate `is_constructor`), then the `graph.*` selector family's
/// composite-only refusal with its own arity rule (REL8-3114: one step, so
/// the dispatcher stays the one place call rules fire; the selector names
/// are `is_known_function`-known via the front's unadvertised set, so this
/// runs after the unknown-name check).
fn family_rules(name: &FunctionName, args: &[Expr]) -> Result<()> {
    name.with_str(|text| {
        if relate_core::temporal::is_constructor(text) {
            check_static_temporal_construction(text, args)
        } else {
            Ok(())
        }
    })?;
    if name.with_str(relate_core::is_graph_selector_function_name) {
        let call_text = crate::expr_text::graph_call_text(name, args);
        name.with_str(|text| {
            relate_core::ce_messages::check_graph_selector_arity(&call_text, text, args.len())
        })?;
        return Err(relate_core::ce_messages::composite_only_graph_function(
            &call_text,
        ));
    }
    Ok(())
}

/// Apply the per-name rules for `name`: the two name-family rules, the
/// cross-layer arity contract, then the [`FUNCTION_META`] row, if any.
/// Returns the call's [`ArgWalk`] policy ([`ArgWalk::DEFAULT`] when no row
/// matches) without exposing table rows.
///
/// The true precedence: the family rules (temporal constructors, then the
/// `graph.*` composite-only refusal), then the 42I13 arity contract, then
/// the row's columns in their order: the argument-list shape rule, the
/// ADR-0175 integer-argument sites (a non-INTEGER literal fails at plan
/// time; a non-literal value is handled at runtime), the binding-kind gate,
/// then the env-dependent rule. The sequence is stated once so a future
/// row cannot reorder it by accident.
pub(super) fn apply_function_meta(
    env: &Env,
    name: &FunctionName,
    args: &[Expr],
) -> Result<ArgWalk> {
    family_rules(name, args)?;
    // One arity table answers every builtin: relate-core's `builtin_arity`
    // (the front end's check reads it too), ahead of this table's rows.
    if let Some(contract) = name.with_str(builtin_arity) {
        check_arity_contract(contract, args.len())?;
    }
    let Some(meta) = meta_for(name) else {
        return Ok(ArgWalk::DEFAULT);
    };
    if let Some(rule) = meta.rule {
        rule(args)?;
    }
    for &(index, what) in meta.int_sites {
        if let Some(arg) = args.get(index) {
            reject_non_integer_literal(arg, what)?;
        }
    }
    if let Some(Expr::Variable(variable)) = args.first() {
        if let Some(detail) = env
            .get_name(variable)
            .and_then(|binding| rejected_first_arg_detail(meta, args, *binding))
        {
            return Err(Error::syntax(format!("InvalidArgumentType: {detail}")));
        }
    }
    if let Some(rule) = meta.env_rule {
        rule(env, args)?;
    }
    Ok(meta.walk)
}

/// The 42I13 rejection for a call outside `contract`: the contract's bare
/// detail under the one `InvalidNumberOfArguments` token, composed once for
/// this layer.
fn check_arity_contract(contract: ArityContract, count: usize) -> Result<()> {
    match contract.violation(count) {
        Some(detail) => Err(Error::invalid_number_of_arguments(detail)),
        None => Ok(()),
    }
}

/// The one application rule of the `rejected_kinds` column: the row's
/// membership test fires only when the first argument is a bare variable
/// — the compile-time rule's own precondition, shared by
/// [`apply_function_meta`] (which reads the env's binding) and the
/// plan-cache hit veto (which reads the pinned element binding). Returns
/// the row's authored detail when it fires.
fn rejected_first_arg_detail(
    meta: &FunctionMeta,
    args: &[Expr],
    binding: Binding,
) -> Option<&'static str> {
    if !matches!(args.first(), Some(Expr::Variable(_))) {
        return None;
    }
    let (rejected, detail) = meta.rejected_kinds?;
    binding.matches_rejected(rejected).then_some(detail)
}

/// The row for `name`, matched through [`FunctionName`]'s case-insensitive
/// equality — the single lookup home for [`FUNCTION_META`].
fn meta_for(name: &FunctionName) -> Option<&'static FunctionMeta> {
    FUNCTION_META.iter().find(|meta| name == meta.name)
}

/// Whether call `name` rejects `binding` as a bare-variable first
/// argument — the plan-cache hit veto's read of the one table: a hit
/// whose pinned UNWIND/FOR element kind a call rejects must fall to an
/// uncached compile, which re-derives the binding under the current
/// values.
pub(crate) fn call_rejects_first_arg(name: &FunctionName, args: &[Expr], binding: Binding) -> bool {
    meta_for(name)
        .and_then(|meta| rejected_first_arg_detail(meta, args, binding))
        .is_some()
}

/// `length()` accepts only a path (or null). Live Neo4j resolves the
/// signature at compile time, so a string or list literal fails with
/// GQLSTATUS 22G03 before any row is produced (`length([1, 2, 3])`,
/// `length('a string')`, probed 2026-11-11). The `rejected_kinds` column
/// refuses the same kinds (and the entity kinds) when they arrive bound to
/// a variable; any other value keeps the runtime backstop (the length
/// form row's `path_length`, same message).
///
/// A number or boolean literal is deliberately left to the runtime
/// backstop: live resolves it the same way, but the corpus's
/// `length of an integer raises a type error` row pins the runtime
/// `TypeError` class, so the plan-time rejection stays limited to the
/// string/list shapes whose corpus rows pin the compile-time class.
fn rule_length_non_path_literal(args: &[Expr]) -> Result<()> {
    match args.first() {
        Some(Expr::String(_) | Expr::List(_)) => Err(Error::syntax(format!(
            "InvalidArgumentType: {LENGTH_REQUIRES_A_PATH}"
        ))),
        _ => Ok(()),
    }
}

/// `size()` cannot take a pattern predicate, nor a statically-path value.
fn rule_size_argument(env: &Env, args: &[Expr]) -> Result<()> {
    match args.first() {
        Some(Expr::PatternPred { .. }) => Err(Error::syntax(
            "UnexpectedSyntax: size() cannot be applied to a pattern predicate",
        )),
        Some(Expr::Variable(v)) if env.get_name(v) == Some(&Binding::Path) => Err(Error::syntax(
            "InvalidArgumentType: size() cannot be applied to a path",
        )),
        _ => Ok(()),
    }
}

/// A temporal constructor over a fully-static one-argument string form is
/// constructed at compile time: a literal that cannot construct is a
/// front-end rejection, not a row-time one (live Neo4j: `date('2022-1')` is a
/// SyntaxError). The rejection is deliberate and applies under `EXPLAIN` too
/// (ADR-0566 item 5): it is not deferred to execution start. The construction's own argument-value class — an out-of-range
/// zone offset, a named zone on a date-less time — is live's ArgumentError and
/// is kept; a duration whose lanes overflow (a value fault, live's
/// run-time ArgumentError under 22N28) is left to the run-time call, so
/// a statement that never reaches it never fails; every other failure
/// (the parse/type faults) is the compile-time SyntaxError class. The field-map form and the CIP-228 `(value, pattern)`
/// form keep their runtime classes (their corpus contract pins run-time
/// invalidity).
fn check_static_temporal_construction(name: &str, args: &[Expr]) -> Result<()> {
    let [arg] = args else {
        return Ok(());
    };
    let Some(value) = static_arg_value(arg) else {
        return Ok(());
    };
    if !matches!(value, Value::String(_)) {
        return Ok(());
    }
    match relate_core::temporal::construct_named(name, std::slice::from_ref(&value)) {
        Ok(_) => Ok(()),
        Err(Error::ArgumentValue {
            fault: ArgumentFault::Overflow,
            ..
        }) => Ok(()),
        Err(e @ (Error::ArgumentError(_) | Error::Syntax(_))) => Err(e),
        // The class moves to Syntax; the typed detail must not carry the old
        // class prefix into the new message.
        Err(e) => Err(e.into_syntax()),
    }
}

/// 42I52: Cypher 25 removed the property-existence function form
/// `exists(<property>)` (also the dynamic `exists(n['prop'])`);
/// `exists { <subquery> }`, `exists(<pattern>)`, and `property_exists(...)`
/// stay. Live-verified against neo4j:2026.09-enterprise.
fn reject_removed_exists_property_form(args: &[Expr]) -> Result<()> {
    match args {
        [Expr::Property { .. } | Expr::DynamicProperty { .. } | Expr::Subscript { .. }] => {
            Err(Error::syntax(
                "InvalidPropertyExistence: the property existence syntax `exists(variable.property)` is no longer supported. Please use `variable.property IS NOT NULL` or `property_exists(...)` instead",
            ))
        }
        _ => Ok(()),
    }
}

/// 42I16: a statically-known `point()` argument is checked at compile
/// time, not as a runtime argument-value error. Two shapes are knowable
/// here: a *literal map* must carry a coordinate family (Neo4j rejects
/// `point({xxx: 1, yyy: 2})` as `InvalidPoint`), and a non-map *literal*
/// (`point(5)`, `point('foo')`) fails the signature check — live
/// neo4j:2026.09 reports every non-map spelling, literal or parameter,
/// as `Neo.ClientError.Statement.SyntaxError`; the parameter and
/// variable spellings stay with the executor's runtime backstop
/// (`spatial::point_construct`), which carries the same class.
/// `point(null)` is legal (null), and an entity argument is a `Variable`,
/// not knowable here.
fn reject_invalid_point_literals(args: &[Expr]) -> Result<()> {
    let [arg] = args else {
        return Ok(());
    };
    match arg {
        Expr::Map(pairs) => {
            let has = |key: &str| {
                pairs
                    .iter()
                    .any(|(k, _)| relate_model::point::point_key_matches(key, k))
            };
            if (has("x") && has("y")) || (has("latitude") && has("longitude")) {
                Ok(())
            } else {
                Err(Error::syntax(
                    "InvalidPoint: the map is not a valid POINT. Use either Cartesian ('x' and 'y') or geographic ('latitude' and 'longitude') coordinates",
                ))
            }
        }
        // The rejection is the one `Error::point_requires_a_map`, shared
        // with the executor's runtime backstop (`spatial::point_construct`).
        Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String(_) | Expr::List(_) => {
            Err(Error::point_requires_a_map())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_names::SmallName;

    /// The table is the whole rule vocabulary: one row per name, sorted so a
    /// reader can find a name and a duplicate cannot hide.
    #[test]
    fn function_meta_rows_are_sorted_and_unique() {
        let names: Vec<&str> = FUNCTION_META.iter().map(|meta| meta.name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted, "FUNCTION_META must be sorted and unique");
    }

    /// The kind gate, arity contract, and argument-walk metadata fire from
    /// the table regardless of casing, and an unrelated name is unaffected.
    #[test]
    fn function_meta_applies_the_row_it_names() {
        let mut env = Env::new();
        env.insert_name(SmallName::from_name("n"), Binding::Node);

        let node_args = [Expr::Variable(SmallName::from_name("n"))];
        let err =
            apply_function_meta(&env, &FunctionName::from_name("TYPE"), &node_args).unwrap_err();
        assert!(
            err.to_string().contains("type() needs a relationship"),
            "{err}"
        );
        assert!(call_rejects_first_arg(
            &FunctionName::from_name("Type"),
            &node_args,
            Binding::Node
        ));

        let one_int = [Expr::Int(1)];
        let err =
            apply_function_meta(&env, &FunctionName::from_name("Timestamp"), &one_int).unwrap_err();
        assert!(
            err.to_string().contains("InvalidNumberOfArguments"),
            "{err}"
        );

        let exists_walk =
            apply_function_meta(&env, &FunctionName::from_name("EXISTS"), &one_int).unwrap();
        assert_eq!(
            exists_walk,
            ArgWalk {
                pos: ExprPos::Boolean("exists"),
                skip: None,
            }
        );

        let prop_exists_walk = apply_function_meta(
            &env,
            &FunctionName::from_name("Property_Exists"),
            &node_args,
        )
        .unwrap();
        assert_eq!(
            prop_exists_walk,
            ArgWalk {
                pos: ExprPos::Value,
                skip: Some(1),
            }
        );

        assert_eq!(
            apply_function_meta(&env, &FunctionName::from_name("toString"), &one_int).unwrap(),
            ArgWalk::DEFAULT
        );
    }

    /// The statically-known type faults live Neo4j reports as GQLSTATUS
    /// 22G03 resolve at compile time, so they fail even when the driving
    /// pattern matches no row: a relationship argument to `labels()`, an
    /// entity argument of either kind to a list conversion, and a
    /// string/list literal or bound list to `length()`.
    #[test]
    fn static_type_faults_are_rejected_at_plan_time() {
        let mut env = Env::new();
        env.insert_name(SmallName::from_name("r"), Binding::Rel);
        env.insert_name(SmallName::from_name("n"), Binding::Node);
        env.insert_name(SmallName::from_name("l"), Binding::List);
        env.insert_name(SmallName::from_name("m"), Binding::Map);
        let rel = vec![Expr::Variable(SmallName::from_name("r"))];
        let node = vec![Expr::Variable(SmallName::from_name("n"))];
        let list = vec![Expr::Variable(SmallName::from_name("l"))];
        let map = vec![Expr::Variable(SmallName::from_name("m"))];

        assert!(apply_function_meta(&env, &FunctionName::from_name("labels"), &rel).is_err());
        assert!(apply_function_meta(&env, &FunctionName::from_name("labels"), &node).is_ok());
        for name in [
            "toStringList",
            "toIntegerList",
            "toFloatList",
            "toBooleanList",
        ] {
            let fn_name = FunctionName::from_name(name);
            assert!(
                apply_function_meta(&env, &fn_name, &node).is_err(),
                "{name} / node"
            );
            assert!(
                apply_function_meta(&env, &fn_name, &rel).is_err(),
                "{name} / rel"
            );
        }
        assert!(apply_function_meta(
            &env,
            &FunctionName::from_name("toStringList"),
            &[Expr::List(Vec::new())]
        )
        .is_ok());
        // length(): a string/list literal and a bound list agree on the
        // plan-time rejection; the number/boolean/map shapes keep the
        // runtime backstop (same class live reports there).
        let length = FunctionName::from_name("length");
        for args in [
            vec![Expr::String("s".into())],
            vec![Expr::List(Vec::new())],
            list,
        ] {
            assert!(
                apply_function_meta(&env, &length, &args).is_err(),
                "{args:?}"
            );
        }
        for args in [
            vec![Expr::Map(Vec::new())],
            vec![Expr::Int(1)],
            vec![Expr::Float(1.0)],
            vec![Expr::Bool(true)],
            map,
        ] {
            assert!(
                apply_function_meta(&env, &length, &args).is_ok(),
                "{args:?}"
            );
        }
        // A dynamic argument keeps the runtime backstop.
        assert!(apply_function_meta(&env, &length, &[Expr::Parameter("p".into())]).is_ok());
        assert!(apply_function_meta(&env, &length, &[Expr::Null]).is_ok());
    }

    /// REL8-4053: `RETURN ALL(1)` / `MATCH (n:ALL) RETURN ALL(n)` parse as
    /// the `ALL` set quantifier followed by a parenthesized expression, while
    /// `EXISTS(1)` and `EXISTS(n)` over an entity binding fail at compile time
    /// with `InvalidArgumentType` (22G03).
    #[test]
    fn all_and_exists_function_shapes_match_neo4j() {
        for ok in [
            "RETURN ALL(1)",
            "MATCH (n:ALL) RETURN ALL(n)",
            "RETURN all(x IN [1, 2] WHERE x > 0)",
            "MATCH (n) WHERE exists((n)-->()) RETURN n",
        ] {
            let _ = crate::plan_of(ok);
        }
        for bad in ["RETURN EXISTS(1)", "MATCH (n:EXISTS) RETURN EXISTS(n)"] {
            let err = crate::rejection(bad);
            assert!(
                err.contains("InvalidArgumentType"),
                "{bad}: expected InvalidArgumentType, got: {err}"
            );
        }
    }
}
