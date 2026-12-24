use super::*;
use crate::graph::Graph;
use crate::test_support::ints;
use relate_model::VectorCoords;

#[test]
fn tail_drops_the_head_of_a_shared_or_unique_list() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    let tail = |v: Value| bi_tail(&graph, "tail", vec![v]).unwrap();

    // Unique payload: moved out and shifted in place.
    assert_eq!(tail(ints(&[1, 2, 3])), ints(&[2, 3]));
    // Shared payload: only the tail is copied; the input is untouched.
    let input = ints(&[1, 2, 3]);
    assert_eq!(tail(input.clone()), ints(&[2, 3]));
    assert_eq!(input, ints(&[1, 2, 3]));
    // An empty list stays empty, shared or not.
    let empty = ints(&[]);
    assert_eq!(tail(empty.clone()), ints(&[]));
    assert_eq!(tail(empty), ints(&[]));
    assert_eq!(tail(Value::Null), Value::Null);
}

fn assert_invalid_argument(error: Error, expected: &str) {
    match error {
        Error::InvalidArgumentType(detail) => {
            assert!(
                detail.contains(expected),
                "detail should name the accepted type: {detail}"
            )
        }
        other => panic!("expected InvalidArgumentType, got {other:?}"),
    }
}

/// The legacy `InvalidArgumentValue` channel (`22N27`, [`Error::Type`]):
/// the class token is the variant's, the detail carries the shared
/// acceptance sentence.
fn assert_invalid_argument_value(error: Error, expected: &str) {
    match error {
        Error::Type(detail) => assert!(
            detail.contains(expected),
            "detail should name the accepted type: {detail}"
        ),
        other => panic!("expected the InvalidArgumentValue type error, got {other:?}"),
    }
}

/// The zero-argument backstop rejection: the one core spelling the
/// planner's `FUNCTION_META` row and the executor backstop share —
/// the names no directed core contract carries.
fn assert_one_argument_error(error: Error) {
    assert_eq!(
        error,
        Error::invalid_number_of_arguments(FUNCTION_REQUIRES_ONE_ARGUMENT),
        "zero or extra arguments is the one-argument arity rejection"
    );
}

/// The directed backstop rejection a core contract carries (probed
/// 2026.10.2): the too-few and too-many sentences are the reference
/// server's own, hand-spelled — a pin never composes its expectation
/// from the production helper it pins.
#[test]
fn tail_and_size_backstops_answer_the_directed_sentences() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    for (error, want) in [
        (
            bi_tail(&graph, "tail", vec![]).unwrap_err(),
            "Insufficient parameters for function 'tail'",
        ),
        (
            bi_tail(&graph, "tail", vec![ints(&[1]), ints(&[2])]).unwrap_err(),
            "Too many parameters for function 'tail'",
        ),
        (
            bi_size(&graph, "size", vec![]).unwrap_err(),
            "Insufficient parameters for function 'size'",
        ),
        (
            bi_size(&graph, "size", vec![ints(&[1]), ints(&[2])]).unwrap_err(),
            "Too many parameters for function 'size'",
        ),
    ] {
        assert_eq!(
            error,
            Error::invalid_number_of_arguments(want),
            "the directed arity rejection is the reference's own"
        );
    }
}

/// LABS-709: `head`/`last`/`tail`/`reverse` raise Neo4j's typed
/// wrong-argument error instead of silently returning null. Null input
/// still propagates null (documented for each function), and the
/// positive cases keep their documented results.
#[test]
fn head_last_tail_and_reverse_reject_wrong_argument_types() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);

    // The loop's arity expectation, hand-spelled per name: `tail`'s
    // backstop answers the reference's directed sentences (probed
    // 2026.10.2), `head`/`last` the shared one-argument detail.
    let arity_rejection = |name: &str, count: usize| {
        Error::invalid_number_of_arguments(match (name, count) {
            ("tail", 0) => "Insufficient parameters for function 'tail'",
            ("tail", _) => "Too many parameters for function 'tail'",
            (_, _) => FUNCTION_REQUIRES_ONE_ARGUMENT,
        })
    };
    for (name, builtin, nonempty, empty) in [
        (
            "head",
            bi_head as super::super::implementation::Builtin,
            Value::Int(1),
            Value::Null,
        ),
        (
            "last",
            bi_last as super::super::implementation::Builtin,
            Value::Int(3),
            Value::Null,
        ),
        (
            "tail",
            bi_tail as super::super::implementation::Builtin,
            ints(&[2, 3]),
            ints(&[]),
        ),
    ] {
        // The positive cases ride the same table as the negative ones,
        // so a builtin added here cannot lack either.
        assert_eq!(
            builtin(&graph, name, vec![ints(&[1, 2, 3])]).unwrap(),
            nonempty
        );
        assert_eq!(builtin(&graph, name, vec![ints(&[])]).unwrap(), empty);
        // Null-in stays null-out; zero arguments is the typed arity
        // error (the planner's `FUNCTION_META` row owns the
        // user-facing rejection, this is the executor backstop).
        assert_eq!(
            builtin(&graph, name, vec![Value::Null]).unwrap(),
            Value::Null
        );
        assert_eq!(
            builtin(&graph, name, vec![]).unwrap_err(),
            arity_rejection(name, 0),
            "zero arguments is `{name}`'s own arity rejection"
        );
        // Extra arguments are rejected, not silently truncated to the
        // first: `head(1, 2)` is the same arity error, not `head(1)`.
        assert_eq!(
            builtin(&graph, name, vec![ints(&[1, 2]), Value::Null]).unwrap_err(),
            arity_rejection(name, 2),
            "extra arguments is `{name}`'s own arity rejection"
        );
        // Every other type is the 22N01 wrong-argument error.
        for bad in [
            Value::Int(1),
            Value::Float(1.5),
            Value::Bool(true),
            Value::String("abc".into()),
            Value::map(std::collections::BTreeMap::new()),
            Value::vector(
                relate_core::VectorCoordKind::Float64,
                VectorCoords::from_f64(vec![1.0]),
            ),
        ] {
            let error = builtin(&graph, name, vec![bad]).unwrap_err();
            assert_invalid_argument(error, "LIST<ANY>");
        }
    }

    assert_eq!(
        bi_reverse(&graph, "reverse", vec![Value::Null]).unwrap(),
        Value::Null
    );
    assert_one_argument_error(
        bi_reverse(&graph, "reverse", vec![ints(&[1]), ints(&[2])]).unwrap_err(),
    );
    assert_eq!(
        bi_reverse(&graph, "reverse", vec![ints(&[1, 2, 3])]).unwrap(),
        ints(&[3, 2, 1])
    );
    assert_eq!(
        bi_reverse(&graph, "reverse", vec![Value::String("abc".into())]).unwrap(),
        Value::String("cba".into())
    );
    for bad in [
        Value::Int(1),
        Value::Bool(true),
        Value::map(std::collections::BTreeMap::new()),
        Value::vector(
            relate_core::VectorCoordKind::Float64,
            VectorCoords::from_f64(vec![1.0]),
        ),
    ] {
        let error = bi_reverse(&graph, "reverse", vec![bad]).unwrap_err();
        assert_invalid_argument(error, "STRING or LIST<ANY>");
    }
}

/// LABS-709: `size()` is STRING/LIST/VECTOR only. A MAP used to count
/// its keys; Neo4j rejects it as an invalid entity type (`22N27`).
#[test]
fn size_rejects_maps_and_other_unsized_types() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);

    // The zero- and extra-argument arity rejections (the reference's
    // directed sentences) are `tail_and_size_backstops_answer_the_directed_sentences`'s.
    assert_eq!(
        bi_size(&graph, "size", vec![ints(&[1, 2, 3])]).unwrap(),
        Value::Int(3)
    );
    assert_eq!(
        bi_size(&graph, "size", vec![Value::String("héllo".into())]).unwrap(),
        Value::Int(5)
    );
    assert_eq!(
        bi_size(
            &graph,
            "size",
            vec![Value::vector(
                relate_core::VectorCoordKind::Float64,
                VectorCoords::from_f64(vec![1.0, 2.0]),
            )]
        )
        .unwrap(),
        Value::Int(2)
    );
    assert_eq!(
        bi_size(&graph, "size", vec![Value::Null]).unwrap(),
        Value::Null
    );

    assert_eq!(
        bi_size(&graph, "size", vec![Value::Bytes(vec![1, 2, 3].into())]).unwrap(),
        Value::Int(3)
    );

    for bad in [
        Value::map(std::collections::BTreeMap::new()),
        Value::Int(1),
        Value::Bool(true),
    ] {
        let error = bi_size(&graph, "size", vec![bad]).unwrap_err();
        assert_invalid_argument_value(error, "LIST<ANY>, STRING or VECTOR");
    }
}

/// LABS-709: `coll.zip` type-checks every argument as a LIST — a
/// non-list raises, and only a null argument propagates null.
#[test]
fn coll_zip_rejects_non_list_arguments() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);

    for args in [
        vec![Value::Int(1), ints(&[1])],
        vec![ints(&[1]), Value::Int(1)],
        vec![ints(&[1]), Value::String("x".into())],
    ] {
        let error = bi_coll_zip(&graph, "coll.zip", args).unwrap_err();
        assert_invalid_argument_value(error, "coll.zip() requires a list");
    }
    // A null argument is the documented null-propagation exit, whichever
    // position it occupies.
    assert_eq!(
        bi_coll_zip(&graph, "coll.zip", vec![Value::Null, ints(&[1])]).unwrap(),
        Value::Null
    );
    assert_eq!(
        bi_coll_zip(&graph, "coll.zip", vec![ints(&[1]), Value::Null]).unwrap(),
        Value::Null
    );
    assert_eq!(
        bi_coll_zip(&graph, "coll.zip", vec![ints(&[1, 2]), ints(&[3, 4])]).unwrap(),
        Value::List(vec![ints(&[1, 3]), ints(&[2, 4])].into())
    );
}

/// A null argument answers null before any sibling's type is judged — the
/// runtime order for an argument only a row types (the front refuses a
/// statically known wrong type first) — while two non-null arguments
/// still raise for a non-list.
#[test]
fn coll_zip_and_has_answer_null_before_a_sibling_type_error() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    for args in [
        vec![Value::Null, Value::Int(1)],
        vec![Value::Int(1), Value::Null],
        vec![ints(&[1]), Value::Int(1), Value::Null],
    ] {
        assert_eq!(
            bi_coll_zip(&graph, "coll.zip", args.clone()).unwrap(),
            Value::Null,
            "{args:?}"
        );
    }
    for args in [
        vec![Value::Null, Value::Int(1)],
        vec![Value::Int(1), Value::Null],
    ] {
        assert_eq!(
            bi_coll_has_any_of(&graph, "coll.hasAnyOf", args.clone()).unwrap(),
            Value::Null,
            "{args:?}"
        );
    }
    let error =
        bi_coll_has_any_of(&graph, "coll.hasAnyOf", vec![Value::Int(1), ints(&[1])]).unwrap_err();
    assert_invalid_argument_value(error, "coll.hasAnyOf() requires a list");
}

/// LABS-709: the one-argument `coll.*` builtins reject extra arguments
/// through the same `unary_arg` contract as the six list builtins — the
/// planner's `FIXED_ARITY_FUNCTIONS` row owns the plan-time rejection,
/// this is the executor backstop — and reject a non-list with the
/// list-argument error naming the function (never a generic message).
#[test]
fn one_argument_coll_builtins_reject_extra_arguments_and_non_lists() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    for (name, builtin) in [
        (
            "coll.sort",
            bi_coll_sort as super::super::implementation::Builtin,
        ),
        (
            "coll.min",
            bi_coll_min as super::super::implementation::Builtin,
        ),
        (
            "coll.max",
            bi_coll_max as super::super::implementation::Builtin,
        ),
        (
            "coll.distinct",
            bi_coll_distinct as super::super::implementation::Builtin,
        ),
    ] {
        assert_one_argument_error(
            builtin(&graph, name, vec![ints(&[1, 2]), ints(&[3])]).unwrap_err(),
        );
        assert_eq!(
            builtin(&graph, name, vec![Value::Null]).unwrap(),
            Value::Null
        );
        let error = builtin(&graph, name, vec![Value::Int(1)]).unwrap_err();
        assert_invalid_argument_value(error, &format!("{name}() requires a list"));
    }
}

/// `length()`/`cardinality()` share the one unary-arity contract of the
/// other list builtins: extra and zero arguments are the typed arity
/// error, null stays null. `length` registers as a form row (its
/// `shortestPath` lowering), so its body is exercised directly.
#[test]
fn length_and_cardinality_use_the_unary_arity_contract() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    let cardinality = bi_cardinality as super::super::implementation::Builtin;
    assert_one_argument_error(cardinality(&graph, "cardinality", vec![]).unwrap_err());
    assert_one_argument_error(
        cardinality(&graph, "cardinality", vec![ints(&[1]), ints(&[2])]).unwrap_err(),
    );
    assert_eq!(
        cardinality(&graph, "cardinality", vec![Value::Null]).unwrap(),
        Value::Null
    );
    // `cardinality` counts a list; `length` accepts a path only (live
    // Neo4j 2026.10.1 rejects a list at the signature check).
    assert_eq!(
        cardinality(&graph, "cardinality", vec![ints(&[1, 2])]).unwrap(),
        Value::Int(2)
    );
    assert_one_argument_error(path_length(vec![]).unwrap_err());
    assert_one_argument_error(path_length(vec![ints(&[1]), ints(&[2])]).unwrap_err());
    assert_eq!(path_length(vec![Value::Null]).unwrap(), Value::Null);
    assert_eq!(
        path_length(vec![ints(&[1, 2])]).unwrap_err(),
        Error::invalid_argument_type(LENGTH_REQUIRES_A_PATH)
    );
}

/// `coll.min`/`coll.max` use the one openCypher ORDER BY rank
/// (MAP < … < LIST < … < STRING < BOOLEAN < NUMBER), not an ad-hoc
/// type grouping: the harness pins
/// `coll.min([7, 2, [2], 2, 5, 'a'])[0]` = 2, which only holds when the
/// list `[2]` is the minimum.
#[test]
fn coll_min_and_max_rank_across_types_like_order_by() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    let mixed = Value::List(
        vec![
            Value::Int(7),
            Value::Int(2),
            ints(&[2]),
            Value::Int(2),
            Value::Int(5),
            Value::String("a".into()),
        ]
        .into(),
    );
    assert_eq!(
        bi_coll_min(&graph, "coll.min", vec![mixed.clone()]).unwrap(),
        ints(&[2])
    );
    assert_eq!(
        bi_coll_max(&graph, "coll.max", vec![mixed]).unwrap(),
        Value::Int(7)
    );
    // A string outranks a list, and every number outranks both.
    let ranked = Value::List(
        vec![
            Value::String("a".into()),
            ints(&[1]),
            Value::Int(3),
            Value::Bool(true),
        ]
        .into(),
    );
    assert_eq!(
        bi_coll_min(&graph, "coll.min", vec![ranked.clone()]).unwrap(),
        ints(&[1])
    );
    assert_eq!(
        bi_coll_max(&graph, "coll.max", vec![ranked]).unwrap(),
        Value::Int(3)
    );
}

/// `coll.max` poisons on any null element while `coll.min` skips
/// nulls — live Neo4j 2026.10.1, probed 2026-11-07; the plain
/// `max()`/`min()` aggregates keep the null-skipping fold.
#[test]
fn coll_max_poisons_on_null_while_coll_min_skips() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    let with_null = Value::List(
        vec![
            Value::String("hello".into()),
            Value::Int(1),
            Value::Bool(true),
            Value::Null,
        ]
        .into(),
    );
    assert_eq!(
        bi_coll_max(&graph, "coll.max", vec![with_null.clone()]).unwrap(),
        Value::Null
    );
    assert_eq!(
        bi_coll_min(&graph, "coll.min", vec![with_null]).unwrap(),
        Value::String("hello".into())
    );
    // A null among numbers poisons max the same way, and a null input
    // list is null for both.
    let nums = Value::List(vec![Value::Int(1), Value::Null, Value::Int(2)].into());
    assert_eq!(
        bi_coll_max(&graph, "coll.max", vec![nums.clone()]).unwrap(),
        Value::Null
    );
    assert_eq!(
        bi_coll_min(&graph, "coll.min", vec![nums]).unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        bi_coll_max(&graph, "coll.max", vec![Value::Null]).unwrap(),
        Value::Null
    );
}

#[test]
fn isempty_reads_list_map_and_string_emptiness() {
    let g = Graph::default();
    let graph = ExecGraph::read(&g);
    let isempty = |v: Value| bi_isempty(&graph, "isEmpty", vec![v]).unwrap();
    // Zero arguments is the same typed arity backstop as the other
    // builtins in the planner's one-argument row.
    assert_one_argument_error(bi_isempty(&graph, "isEmpty", vec![]).unwrap_err());
    assert_one_argument_error(
        bi_isempty(&graph, "isEmpty", vec![ints(&[]), ints(&[])]).unwrap_err(),
    );
    let map = crate::test_support::value_map;

    assert_eq!(isempty(Value::Null), Value::Null);
    assert_eq!(isempty(ints(&[])), Value::Bool(true));
    assert_eq!(isempty(ints(&[1])), Value::Bool(false));
    assert_eq!(isempty(map(&[])), Value::Bool(true));
    assert_eq!(isempty(map(&[("a", Value::Int(1))])), Value::Bool(false));
    assert_eq!(isempty(Value::String("".into())), Value::Bool(true));
    assert_eq!(isempty(Value::String("hello".into())), Value::Bool(false));
    // Only the collection and string types are admissible; every other
    // type is the shared 22N01 sentence naming the actual type.
    let error = bi_isempty(&graph, "isEmpty", vec![Value::Int(1)]).unwrap_err();
    assert_invalid_argument(error, "STRING, LIST or MAP");
}

/// ADR-0463: `coll.flatten` and `coll.zip` charge their output buffers
/// before building them. With the statement budget already spent, a
/// tiny input is refused with the typed capacity error.
#[test]
fn expression_budget_refuses_flatten_and_zip_allocations() {
    let mut g = Graph::default();
    g.configure_expression_memory_limit(Some(1));
    let graph = ExecGraph::read(&g);
    let list = |xs: Vec<Value>| Value::List(xs.into());
    let nested = list(vec![Value::Int(1), list(vec![Value::Int(2)])]);
    let error = bi_coll_flatten(&graph, "coll.flatten", vec![nested]).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Capacity {
                limit: 1,
                kind: relate_core::CapacityKind::Expression,
                ..
            }
        ),
        "{error}"
    );
    let a = list(vec![Value::Int(1), Value::Int(2)]);
    let b = list(vec![Value::Int(3)]);
    let error = bi_coll_zip(&graph, "coll.zip", vec![a, b]).unwrap_err();
    assert!(
        matches!(
            error,
            Error::Capacity {
                limit: 1,
                kind: relate_core::CapacityKind::Expression,
                ..
            }
        ),
        "{error}"
    );
}
