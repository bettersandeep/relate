//! The plan-cache half of the statically-typed builtin arguments: the
//! hit veto's re-derivation of the compile-time verdict under a hit's
//! values — a caller's parameter, a list placeholder's elements, a
//! parameter or pinned alias projected through a WITH/LET item or a
//! stage's terminal RETURN, and an operator expression over any of
//! them (folded through the one operator table the cold compile's own
//! operand typing reads) — plus the var-length reuse gate's
//! pass-through provenance and the push-only pin list's no-masking
//! rule. The front-end compile-time-rejection scenarios live in the
//! sibling `builtin_static_argument_types` suite; the two share the one
//! assertion home in `common::builtin_arguments`.

use crate::common;

use common::builtin_arguments::{
    assert_compile_time_rejected, list_rejection, param_type_mismatch, type_mismatch,
};
use common::fixtures::connection;
use common::rows::scalar_one;
use common::values::params;
use relate::{PlanCacheOutcome, Value};

/// The plan cache's literal templates never smuggle a mistyped literal
/// past the rule: once the admitted spelling's template is cached (its
/// repeat is a cache hit), the same statement with a wrong-typed literal
/// is still refused — evaluated and never-evaluated alike, for the string
/// family and the math and aggregate rows.
#[test]
fn a_cached_template_does_not_admit_a_mistyped_literal() {
    for (valid, mistyped, sentence) in [
        (
            "RETURN toUpper('a') AS v",
            "RETURN toUpper(1) AS v",
            type_mismatch("String", "Integer"),
        ),
        (
            "MATCH (n:Nope) RETURN toLower('a') AS v",
            "MATCH (n:Nope) RETURN toLower(1) AS v",
            type_mismatch("String", "Integer"),
        ),
        (
            "UNWIND [] AS u RETURN log(2) AS x",
            "UNWIND [] AS u RETURN log('a') AS x",
            type_mismatch("Float", "String"),
        ),
        (
            "UNWIND [] AS u RETURN sum(2) AS x",
            "UNWIND [] AS u RETURN sum('a') AS x",
            type_mismatch("Float, Integer or Duration", "String"),
        ),
        (
            "UNWIND [] AS u RETURN stddev_samp(2) AS x",
            "UNWIND [] AS u RETURN stddev_samp('a') AS x",
            type_mismatch("Float", "String"),
        ),
    ] {
        assert_warm_hit_never_serves(valid, mistyped, &sentence);
    }
}

/// A cached template's values are the shapes the template text cannot
/// carry: a caller's parameter (`toUpper($p)` compiled for a string,
/// hit with an integer), a list placeholder's elements (`UNWIND ['a']`
/// and `UNWIND [1]` share one template), and a parameter projected
/// through a WITH item, a stage's terminal RETURN (including a WHEN arm
/// feeding NEXT), or a read-only CALL subquery. A hit under refusing
/// values is vetoed into an uncached compile that reports the compile
/// error itself, and the admitted sibling still hits its template
/// afterwards.
#[test]
fn a_template_hit_rederives_the_typed_argument_verdict() {
    let string_int = type_mismatch("String", "Integer");
    for (statement, sentence) in [
        // A caller parameter directly.
        (
            "RETURN toUpper($p) AS v",
            param_type_mismatch("p", "String", "Integer"),
        ),
        // A parameter projected through a WITH item.
        ("WITH $p AS x RETURN toUpper(x) AS v", string_int.clone()),
        // A terminal RETURN's items feeding a NEXT stage.
        (
            "RETURN $p AS x NEXT RETURN toUpper(x) AS v",
            string_int.clone(),
        ),
        // A WHEN arm's terminal RETURN feeding a NEXT stage.
        (
            "WHEN true THEN RETURN $p AS x NEXT RETURN toUpper(x) AS v",
            string_int.clone(),
        ),
        // A parameter exported through a read-only CALL subquery's RETURN.
        (
            "CALL { RETURN $p AS x } RETURN toUpper(x) AS v",
            string_int.clone(),
        ),
    ] {
        assert_hit_is_vetoed_under_its_own_values(statement, &sentence);
    }

    // A list placeholder's elements — directly and exported through a
    // CALL subquery's body: the string element's plan caches, and the
    // integer element's statement shares its template.
    for (warm, probe) in [
        (
            "UNWIND ['a'] AS x RETURN toUpper(x) AS v",
            "UNWIND [1] AS x RETURN toUpper(x) AS v",
        ),
        (
            "CALL { UNWIND ['a'] AS t RETURN t AS x } RETURN toUpper(x) AS v",
            "CALL { UNWIND [1] AS t RETURN t AS x } RETURN toUpper(x) AS v",
        ),
    ] {
        assert_warm_hit_never_serves(warm, probe, &string_int);
    }
}

/// An operator expression over a pinned variable or parameter folds
/// through the same operator table the cold compile folds it through
/// (relate-core's, the one table both the front's operand typing and
/// the pin-model fold read): the string value's template caches, the
/// integer hit is vetoed into the uncached compile that reports the
/// compile-time mismatch the cold compile reports — never served — and
/// the admitted sibling still hits its template.
#[test]
fn an_operator_expression_over_a_pinned_variable_rederives_its_kind() {
    // The parameter-projected pin: `WITH $p AS x` carries the parameter's
    // kind, the fold re-derives `x + 1` under the hit's value.
    assert_hit_is_vetoed_under_its_own_values(
        "MATCH (n:Nope) WITH $p AS x RETURN toUpper(x + 1) AS v",
        &type_mismatch("String", "Integer"),
    );

    // The list placeholder's elements: the same fold over an UNWIND
    // alias's element kind.
    let mut conn = connection();
    let first = common::rows::run(
        &mut conn,
        "UNWIND ['a'] AS x MATCH (n:Nope) RETURN toUpper(x + 1) AS v",
    );
    assert_eq!(first.plan_cache(), PlanCacheOutcome::Miss);
    assert_compile_time_rejected(
        &mut conn,
        "UNWIND [1] AS x MATCH (n:Nope) RETURN toUpper(x + 1) AS v",
        params(&[]),
        &type_mismatch("String", "Integer"),
    );

    // The projection route: a WITH item that is an operator over a
    // pinned alias pins the folded kind, so a later call on the item's
    // alias re-derives the same verdict. The source alias is read twice
    // (the operator item and a pass-through) so the lowering keeps the
    // binding instead of inlining it away.
    let mut conn = connection();
    assert_compile_time_rejected(
        &mut conn,
        "UNWIND [1] AS x MATCH (n:Nope) WITH x + 1 AS y, x AS z \
         RETURN toUpper(y) AS v, z AS w",
        params(&[]),
        &type_mismatch("String", "Integer"),
    );
    let mut conn = connection();
    let first = common::rows::run(
        &mut conn,
        "UNWIND ['a'] AS x MATCH (n:Nope) WITH x + 1 AS y, x AS z \
         RETURN toUpper(y) AS v, z AS w",
    );
    assert_eq!(first.plan_cache(), PlanCacheOutcome::Miss);
    assert_compile_time_rejected(
        &mut conn,
        "UNWIND [1] AS x MATCH (n:Nope) WITH x + 1 AS y, x AS z \
         RETURN toUpper(y) AS v, z AS w",
        params(&[]),
        &type_mismatch("String", "Integer"),
    );
}

/// A var-length relationship binding that a WITH item passes through
/// keeps the UNWIND/FOR source's provenance: the pass-through hands the
/// incoming pin on whole, so a hit whose elements are not list-kind —
/// the scalar element's statement shares the list element's template —
/// is vetoed into the uncached compile that reports the group-variable
/// reuse the cold compile reports, never served from the cached plan
/// (the projected alias reads the same as the alias itself).
#[test]
fn a_var_length_reuse_through_a_with_pass_through_keeps_its_provenance() {
    let mut conn = connection();
    let first = common::rows::run(
        &mut conn,
        "UNWIND [[]] AS r WITH r AS rs MATCH p = ()-[rs*1..2]->() RETURN p",
    );
    assert_eq!(
        first.plan_cache(),
        PlanCacheOutcome::Miss,
        "the list-element shape compiles and caches"
    );
    assert_compile_time_rejected(
        &mut conn,
        "UNWIND [1] AS r WITH r AS rs MATCH p = ()-[rs*1..2]->() RETURN p",
        params(&[]),
        "GroupVariableReuse: `rs` is already bound",
    );
    // The list-element sibling still hits its template afterwards: the
    // rejection never cached a poisoned plan, and the veto judges the
    // values, not the shape.
    let sibling = common::rows::run(
        &mut conn,
        "UNWIND [[1]] AS r WITH r AS rs MATCH p = ()-[rs*1..2]->() RETURN p",
    );
    assert_eq!(
        sibling.plan_cache(),
        PlanCacheOutcome::HitTemplate,
        "the admitted shape still hits — the veto judges the values"
    );
}

/// A later WITH re-bind of a name never masks the earlier decided pin
/// the veto needs — the push-only dialect of the front's
/// clear-on-undecided rule: a re-bind with no decided fact (a caller's
/// byte-array parameter carries no argument kind) pins nothing, and a
/// decided one adds a candidate rather than replacing. The call site
/// sits before the re-bind in a never-evaluated position (the label
/// matches nothing) and the re-bound name is read after it, so the
/// binding survives the lowering and a served plan would answer zero
/// rows — the compile-time mismatch on the hit is the veto falling to
/// an uncached compile, never a served answer. One scenario, both
/// re-bind kinds.
fn assert_rebind_never_masks(conn_param: Value, label: &str) {
    let mut conn = connection();
    let bound = params(&[("p", conn_param)]);
    let first = common::rows::run_with_params(
        &mut conn,
        "UNWIND ['a'] AS x MATCH (n:Nope) WITH toUpper(x) AS v WITH $p AS x, v RETURN v, x",
        bound.clone(),
    );
    assert_eq!(first.plan_cache(), PlanCacheOutcome::Miss, "{label}");
    assert_compile_time_rejected(
        &mut conn,
        "UNWIND [1] AS x MATCH (n:Nope) WITH toUpper(x) AS v WITH $p AS x, v RETURN v, x",
        bound,
        &type_mismatch("String", "Integer"),
    );
}

/// [`assert_rebind_never_masks`]' two re-bind kinds: an undecided
/// re-bind (the byte-array parameter) and a decided one (the string
/// parameter) — the call's own binding, the UNWIND element, is never
/// hidden behind either.
#[test]
fn a_later_with_rebind_never_masks_the_earlier_decided_pin() {
    assert_rebind_never_masks(Value::Bytes(vec![0x61].into()), "an undecided re-bind");
    assert_rebind_never_masks(Value::String("s".into()), "a decided re-bind");
}

/// A shadowed binder name consumed by an operator whose result feeds a
/// typed call is undecided at compile time (the quantifier gap's safe
/// direction), and the runtime answers the bound element's own
/// arithmetic — live 2026.10.1 returns `true` / `['AA']` for these
/// shapes (probed 2026-12-04); the outer Integer binding never reaches
/// the fold.
#[test]
fn a_shadowed_binder_name_through_an_operator_answers_at_runtime() {
    let mut conn = connection();
    assert_eq!(
        scalar_one(
            &mut conn,
            "WITH 1 AS p RETURN any(p IN ['a'] WHERE toUpper(p + p) = 'AA') AS v",
        ),
        Value::Bool(true)
    );
    assert_eq!(
        scalar_one(
            &mut conn,
            "WITH 1 AS q RETURN [q IN ['a'] | toUpper(q + q)] AS v"
        ),
        Value::List(vec![Value::String("AA".into())].into())
    );
}

/// The hit-veto's script, the shape the parameter-value suites share:
/// the mistyped parameter is refused cold, an admitted value compiles
/// and misses, a second admitted value hits the cached template (the
/// veto judges the values, not the shape), the mistyped parameter is
/// refused again under the hit, and a third admitted value still hits
/// afterwards.
fn assert_hit_is_vetoed_under_its_own_values(statement: &str, mismatch_sentence: &str) {
    let admitted = ["a", "b", "c"].map(|s| Value::String(s.into()));
    assert_hit_is_vetoed_under_values(statement, "p", mismatch_sentence, admitted, Value::Int(1));
}

/// [`assert_hit_is_vetoed_under_its_own_values`] over caller-chosen values:
/// the statement's one bound parameter `param`, three admitted values and
/// the refused one, for a position whose admitted kind is not a string.
fn assert_hit_is_vetoed_under_values(
    statement: &str,
    param: &str,
    mismatch_sentence: &str,
    [first_value, sibling_value, after_value]: [Value; 3],
    refused: Value,
) {
    let mut conn = connection();
    assert_compile_time_rejected(
        &mut conn,
        statement,
        params(&[(param, refused.clone())]),
        mismatch_sentence,
    );
    let mut conn = connection();
    let first =
        common::rows::run_with_params(&mut conn, statement, params(&[(param, first_value)]));
    assert_eq!(first.plan_cache(), PlanCacheOutcome::Miss, "{statement}");
    let sibling =
        common::rows::run_with_params(&mut conn, statement, params(&[(param, sibling_value)]));
    assert_eq!(
        sibling.plan_cache(),
        PlanCacheOutcome::HitRawFastPath,
        "{statement}: the admitted value still hits — the veto judges the values"
    );
    assert_compile_time_rejected(
        &mut conn,
        statement,
        params(&[(param, refused.clone())]),
        mismatch_sentence,
    );
    let after =
        common::rows::run_with_params(&mut conn, statement, params(&[(param, after_value)]));
    assert_eq!(
        after.plan_cache(),
        PlanCacheOutcome::HitRawFastPath,
        "{statement}: an admitted value still hits after a vetoed hit"
    );
}

/// A list argument's element kind is value-decided when its items are
/// the caller's parameters: the cold compile decorates the list through
/// the uniform element fold — `split('', [$p])` with p = 1 is
/// `List<Integer>`, compile-refused — so the veto's re-derivation
/// decorates it the same way. A hit from the p = 'a' compile (which
/// answers `['']` — the empty-input branch fires before the delimiter
/// list is decoded, so the optimistic-hit retry does not cover it) is
/// vetoed into the uncached compile, never served, and the admitted
/// sibling still hits its template.
#[test]
fn a_parameter_itemed_list_argument_decorates_its_element_kind() {
    assert_hit_is_vetoed_under_its_own_values(
        "RETURN split('', [$p]) AS v",
        &type_mismatch("String or List<String>", "List<Integer>"),
    );
}

/// An UNWIND source whose items are the caller's parameters pins the
/// uniform element kind — the cold compile's own `unwind_payload`
/// resolves the source through the argument resolver — so a typed call
/// on the alias re-derives its verdict under the hit's values; the
/// alias's `Binding` stays inert (the cold compile keeps the property
/// rules the runtime's for a value-driven source).
#[test]
fn an_unwind_source_of_parameter_items_pins_the_element_kind() {
    assert_hit_is_vetoed_under_its_own_values(
        "UNWIND [$p] AS x RETURN toUpper(x) AS v",
        &type_mismatch("String", "Integer"),
    );
}

/// The fold's dedup cap: a deep operator chain over a multi-pinned
/// alias — the push-only, name-scoped pin list carries both the UNWIND
/// element kind and the parameter projection's — folds in time linear
/// in the chain's depth, because every node's candidates are
/// deduplicated against the fixed kind vocabulary. Pre-fix, each `+`
/// multiplied the candidates (2^depth at depth 40, an admission-thread
/// hang); this pin builds a 490-deep chain (the parser's nesting cap
/// is 500), asserts the veto completes and stays correct (the admitted
/// sibling still hits, the refusing hit vetoes into the compile-time
/// mismatch), well inside a generous wall bound.
#[test]
fn a_deep_operator_chain_over_a_multi_pinned_alias_folds_in_linear_time() {
    let query = |depth: usize| {
        let mut chain = String::from("x");
        for _ in 0..depth {
            chain.push_str(" + x");
        }
        format!("UNWIND ['a'] AS x MATCH (n:Nope) WITH $p AS x RETURN toUpper({chain}) AS v")
    };
    let mut conn = connection();
    let first = common::rows::run_with_params(
        &mut conn,
        &query(490),
        params(&[("p", Value::String("a".into()))]),
    );
    assert_eq!(first.plan_cache(), PlanCacheOutcome::Miss);
    let started = std::time::Instant::now();
    let sibling = common::rows::run_with_params(
        &mut conn,
        &query(490),
        params(&[("p", Value::String("b".into()))]),
    );
    assert_eq!(
        sibling.plan_cache(),
        PlanCacheOutcome::HitRawFastPath,
        "the admitted value still hits — the fold judged the 490-deep chain"
    );
    assert_compile_time_rejected(
        &mut conn,
        &query(490),
        params(&[("p", Value::Int(1))]),
        &type_mismatch("String", "Integer"),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "the linear fold over a 490-deep chain is instantaneous; 30s is \
         the generous bound: {:?}",
        started.elapsed()
    );
}

/// The warm/probe script for templates that cache and serve hits on
/// admitted values: the `warm` statement compiles and misses on its first
/// run, hits its cached template on its second run, and the `probe` — the
/// same template under a value the cold compile rejects — is refused at
/// compile time with the mismatch `sentence`, never served from the cache.
fn assert_warm_hit_never_serves(warm: &str, probe: &str, sentence: &str) {
    let mut conn = connection();
    assert_eq!(
        common::rows::run(&mut conn, warm).plan_cache(),
        PlanCacheOutcome::Miss,
        "{warm}: first run compiles and misses"
    );
    assert_eq!(
        common::rows::run(&mut conn, warm).plan_cache(),
        PlanCacheOutcome::HitRawFastPath,
        "{warm}: second run hits the cached template"
    );
    assert_compile_time_rejected(&mut conn, probe, params(&[]), sentence);
}

/// The warm/probe script for decorated-list subscripts (ADR-0789):
/// `plan_has_bound_list_subscript_element` over-vetoes every decorated
/// list under a subscript, so the `warm` statement misses on compile and
/// is vetoed back to `Miss` on repeat, and the `probe` sharing its
/// template is refused at compile time with the mismatch `sentence`.
fn assert_list_subscript_veto_never_serves(warm: &str, probe: &str, sentence: &str) {
    let mut conn = connection();
    assert_eq!(
        common::rows::run(&mut conn, warm).plan_cache(),
        PlanCacheOutcome::Miss,
        "{warm}: first run compiles and inserts the template"
    );
    assert_eq!(
        common::rows::run(&mut conn, warm).plan_cache(),
        PlanCacheOutcome::Miss,
        "{warm}: decorated-list subscript over-vetoes its repeat"
    );
    assert_compile_time_rejected(&mut conn, probe, params(&[]), sentence);
}

/// A cached plan for a numeric element never serves a statement whose
/// element the cold compile rejects (ADR-0789): the shared template's
/// hit is vetoed even where the run itself would raise nothing — an
/// out-of-range index, no rows.
#[test]
fn a_list_subscript_hit_never_serves_a_rejected_element() {
    for (warm, probe) in [
        ("RETURN [1][5] * 2 AS r", "RETURN ['a'][5] * 2 AS r"),
        (
            "UNWIND [] AS y RETURN [1][0] * 2 AS r",
            "UNWIND [] AS y RETURN ['a'][0] * 2 AS r",
        ),
        (
            "RETURN coalesce([1][5]) * 2 AS r",
            "RETURN coalesce(['a'][5]) * 2 AS r",
        ),
        (
            "RETURN head([[1]])[5] * 2 AS r",
            "RETURN head([['a']])[5] * 2 AS r",
        ),
        (
            "WITH [1][5] AS a RETURN a * 2 AS r",
            "WITH ['a'][5] AS a RETURN a * 2 AS r",
        ),
        (
            "UNWIND [1] AS x RETURN collect(x)[5] * 2 AS r",
            "UNWIND ['a'] AS x RETURN collect(x)[5] * 2 AS r",
        ),
        (
            "UNWIND [1] AS x WITH collect(x) AS l RETURN l[5] * 2 AS r",
            "UNWIND ['a'] AS x WITH collect(x) AS l RETURN l[5] * 2 AS r",
        ),
        (
            "UNWIND [] AS y WITH [[1]] AS l WITH head(l) AS x RETURN x[0] * 2 AS r",
            "UNWIND [] AS y WITH [['a']] AS l WITH head(l) AS x RETURN x[0] * 2 AS r",
        ),
        (
            "UNWIND [] AS y WITH [1] AS l RETURN l[0..1][0] * 2 AS r",
            "UNWIND [] AS y WITH ['a'] AS l RETURN l[0..1][0] * 2 AS r",
        ),
    ] {
        assert_list_subscript_veto_never_serves(
            warm,
            probe,
            &type_mismatch("Float, Integer or Duration", "String"),
        );
    }
}

/// The predicate-root twin: a cached `[true]` element never serves the
/// integer element's statement, whose cold compile names the mismatch.
#[test]
fn a_list_subscript_predicate_hit_never_serves_a_rejected_element() {
    assert_list_subscript_veto_never_serves(
        "UNWIND [] AS y WITH [true] AS l WHERE l[0] RETURN 1 AS r",
        "UNWIND [] AS y WITH [1] AS l WHERE l[0] RETURN 1 AS r",
        &type_mismatch("Boolean", "Integer"),
    );
}

/// A cached list concatenation's range slice never serves the
/// same-shaped statement whose operands are strings, which the cold
/// compile rejects (a decided STRING under a range subscript). The
/// normalizer types a scalar literal into the template key, so this
/// probe is refused by a differing key, not by the hit veto: the veto's
/// `||` fold is pinned where it can run, by `hit_veto`'s own unit test
/// (`a_concat_folds_through_the_core_operator_table`).
#[test]
fn a_concat_range_slice_hit_never_serves_a_string_operand() {
    for (warm, probe) in [
        (
            "RETURN ([1] || [2])[1..] AS r",
            "RETURN ('a' || 'b')[1..] AS r",
        ),
        (
            "UNWIND [] AS y RETURN ([1] || [2])[0..1] AS r",
            "UNWIND [] AS y RETURN ('a' || 'b')[0..1] AS r",
        ),
    ] {
        assert_warm_hit_never_serves(warm, probe, relate_core::SUBSCRIPT_LIST_OR_MAP_DETAIL);
    }
}

/// The operator operands' hit veto: an `IN` right operand, a `=~` operand
/// and a subscript's base — a variable or a caller parameter, whose kind the
/// values decide — are re-judged under a hit's values, so a template cached
/// for a list or string never serves a statement the cold compile refuses
/// (the front's scoped pass and this veto read the one
/// `relate_core::static_*` judgments), and the admitted sibling still hits.
#[test]
fn a_cached_template_does_not_admit_a_mistyped_operator_operand() {
    // A caller parameter directly: the parameter sentence under the hit.
    assert_hit_is_vetoed_under_its_own_values(
        "RETURN 'a' =~ $p AS v",
        &param_type_mismatch("p", "String", "Integer"),
    );
    // A pattern-bound base (its entity kind is the text's) with a
    // value-decided key: the node's string key admits, the integer is the
    // property-key mismatch.
    assert_hit_is_vetoed_under_its_own_values(
        "MATCH (n:Nope) RETURN n[$p] AS v",
        "Type mismatch for parameter 'p': node or relationship property key must be given as String, but was Integer",
    );
    // The same base re-exported through a WITH alias.
    assert_hit_is_vetoed_under_its_own_values(
        "MATCH (n:Nope) WITH n AS m RETURN m[$p] AS v",
        "Type mismatch for parameter 'p': node or relationship property key must be given as String, but was Integer",
    );
    // An UNWIND alias's element kind: the list literals share one template
    // whatever their elements.
    for (valid, mistyped, sentence) in [
        (
            "UNWIND [[1]] AS x RETURN 0 IN x AS v",
            "UNWIND [1] AS x RETURN 0 IN x AS v",
            type_mismatch("List<T>", "Integer"),
        ),
        (
            "UNWIND ['a'] AS x RETURN x =~ 'a' AS v",
            "UNWIND [1] AS x RETURN x =~ 'a' AS v",
            type_mismatch("String", "Integer"),
        ),
        (
            "UNWIND [[1, 2]] AS l RETURN l[0] AS v",
            "UNWIND [1] AS l RETURN l[0] AS v",
            type_mismatch("List<T>", "Integer"),
        ),
        (
            "UNWIND [[1, 2]] AS l RETURN l[0..1] AS v",
            "UNWIND [1] AS l RETURN l[0..1] AS v",
            type_mismatch("List<T>", "Integer"),
        ),
    ] {
        assert_warm_hit_never_serves(valid, mistyped, &sentence);
    }
}

/// The list-argument `coll.*` rule's cache half: a plan cached for a list
/// parameter is vetoed on a hit whose parameter is an integer (a null
/// beside it does not make it a null answer), and the admitted lists
/// still hit their template.
#[test]
fn a_list_argument_coll_hit_never_serves_a_non_list_parameter() {
    let lists = [1, 2, 3].map(|n| Value::List(vec![Value::Int(n)].into()));
    assert_hit_is_vetoed_under_values(
        "RETURN coll.hasAnyOf(null, $p) AS v",
        "p",
        &list_rejection("coll.hasAnyOf", 1, "INTEGER"),
        lists,
        Value::Int(1),
    );
}
