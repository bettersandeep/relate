//! LABS-384: the `coll.zip(list1, list2, ...)` and
//! `coll.hasAnyOf` / `coll.hasAllOf` / `coll.hasNoneOf` collection functions.
//! `coll.zip` zips to the longest input, padding with null; the `coll.has*Of`
//! functions are quantifiers over the canonical three-valued `IN`
//! membership, so a null element acts as an unknown value exactly like
//! `any()` / `all()` / `none()`.
//!
//! Both families are default surface (they ship in the reference release
//! 2026.11): no preview opt-in is needed, and `SHOW FUNCTIONS` lists them.

use crate::common;

use common::builtin_arguments::list_rejection;
use common::rows::{column_strings, err_text, scalar_one};
use common::values::{list, string};
use relate::Value;

fn i(n: i64) -> Value {
    Value::Int(n)
}

/// `RETURN <expr> AS result` → the single result value.
fn eval(query: &str) -> Value {
    let mut conn = common::fixtures::connection();
    scalar_one(&mut conn, query)
}

fn eval_err(query: &str) -> String {
    let mut conn = common::fixtures::connection();
    err_text(conn.query(query).map(|_| ()))
}

/// The coll.* family's `SHOW FUNCTIONS` rows, lowercased and sorted —
/// the one spelling of the family's name filter and listing read this
/// file's assertions share, over the canonical column extractor.
fn advertised_coll_names(conn: &mut relate::Connection) -> Vec<String> {
    let mut names: Vec<String> = column_strings(
        conn,
        "SHOW FUNCTIONS YIELD name WHERE toLower(name) IN ['coll.zip', 'coll.hasanyof', \
         'coll.hasallof', 'coll.hasnoneof'] RETURN name",
    )
    .into_iter()
    .map(|name| name.to_ascii_lowercase())
    .collect();
    names.sort();
    names
}

#[test]
fn coll_zip_pairs_equal_length_lists() {
    assert_eq!(
        eval("RETURN coll.zip([1, 2, 3], ['a', 'b', 'c']) AS result"),
        list(vec![
            list(vec![i(1), string("a")]),
            list(vec![i(2), string("b")]),
            list(vec![i(3), string("c")])
        ])
    );
}

#[test]
fn coll_zip_takes_three_or_more_lists() {
    assert_eq!(
        eval("RETURN coll.zip([1, 2], ['a', 'b'], [true, false]) AS result"),
        list(vec![
            list(vec![i(1), string("a"), Value::Bool(true)]),
            list(vec![i(2), string("b"), Value::Bool(false)])
        ])
    );
}

#[test]
fn coll_zip_type_checks_every_argument_before_null_propagates() {
    // TCK `Zip lists; type errors compile time` @1.2: a statically known
    // wrong type is refused at compile time whatever its siblings are, so
    // the boolean at index 2 raises even though the null at index 1 would
    // propagate. A type-clean null pair still propagates null.
    assert!(eval_err("RETURN coll.zip([], null, false) AS z")
        .contains(&list_rejection("coll.zip", 2, "BOOLEAN")));
    assert_eq!(eval("RETURN coll.zip([], null) AS z"), Value::Null);
}

/// `coll.zip` is judged in a boolean position like any other
/// list-returning builtin: the list-coercion rejection at compile time,
/// even when no row reaches the predicate.
#[test]
fn coll_zip_in_a_boolean_position_is_the_list_coercion_rejection() {
    let error = eval_err("MATCH (n:Movie) WHERE coll.zip([1], [2]) RETURN n");
    assert!(
        error.contains(
            "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead."
        ),
        "{error}"
    );
}

/// A nested `coll.zip` is judged from every position too: the wrapper's
/// own rule answers — a typed wrapper's declared return (the derived-type
/// rule), a list-returning wrapper (the list rule).
#[test]
fn a_nested_coll_zip_in_a_boolean_position_is_judged_from_every_position() {
    for (query, want) in [
        (
            "MATCH (n:Movie) WHERE size(coll.zip([1], [2])) RETURN n",
            "Type mismatch: expected Boolean but was Integer",
        ),
        (
            "MATCH (n:Movie) WHERE tail(coll.zip([1], [2])) RETURN n",
            "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
        ),
        (
            "MATCH (n:Movie) WHERE 1 + size(coll.zip([1], [2])) RETURN n",
            "Type mismatch: expected Boolean but was Integer",
        ),
    ] {
        let error = eval_err(query);
        assert!(error.contains(want), "`{query}`: {error}");
    }
}

#[test]
fn coll_zip_pads_short_lists_with_null() {
    // Longer first list: the second list's missing tail is null.
    assert_eq!(
        eval("RETURN coll.zip([1, 2, 3, 4], ['a', 'b', 'c']) AS result"),
        list(vec![
            list(vec![i(1), string("a")]),
            list(vec![i(2), string("b")]),
            list(vec![i(3), string("c")]),
            list(vec![i(4), Value::Null])
        ])
    );
    // Longer second list: the first list's missing tail is null.
    assert_eq!(
        eval("RETURN coll.zip([1, 2], ['a', 'b', 'c']) AS result"),
        list(vec![
            list(vec![i(1), string("a")]),
            list(vec![i(2), string("b")]),
            list(vec![Value::Null, string("c")])
        ])
    );
    // Only one of several lists is short: each column pads independently.
    assert_eq!(
        eval("RETURN coll.zip([1, 2, 3], [], ['a']) AS result"),
        list(vec![
            list(vec![i(1), Value::Null, string("a")]),
            list(vec![i(2), Value::Null, Value::Null]),
            list(vec![i(3), Value::Null, Value::Null])
        ])
    );
}

#[test]
fn coll_zip_empty_lists_zip_to_an_empty_list() {
    assert_eq!(eval("RETURN coll.zip([], []) AS result"), list(vec![]));
    // A non-empty list against an empty one still zips to its own length.
    assert_eq!(
        eval("RETURN coll.zip([1, 2, 3], []) AS result"),
        list(vec![
            list(vec![i(1), Value::Null]),
            list(vec![i(2), Value::Null]),
            list(vec![i(3), Value::Null])
        ])
    );
}

#[test]
fn coll_zip_keeps_null_elements_of_the_input_lists() {
    assert_eq!(
        eval("RETURN coll.zip([1, null, 3], []) AS result"),
        list(vec![
            list(vec![i(1), Value::Null]),
            list(vec![Value::Null, Value::Null]),
            list(vec![i(3), Value::Null])
        ])
    );
}

#[test]
fn coll_zip_propagates_a_null_argument() {
    for query in [
        "RETURN coll.zip([1, 2, 3], null) AS result",
        "RETURN coll.zip(null, ['a', 'b']) AS result",
        "RETURN coll.zip(null, []) AS result",
        "RETURN coll.zip([1], [1], [1], [1], null) AS result",
    ] {
        assert_eq!(eval(query), Value::Null, "{query}");
    }
}

#[test]
fn coll_zip_requires_two_or_more_list_arguments() {
    assert!(
        eval_err("RETURN coll.zip([1, 2, 3]) AS result").contains("InvalidNumberOfArguments"),
        "one argument must be an arity error"
    );
    // A statically known non-list argument is the compile-time sentence
    // naming its position, in either position.
    for (query, index) in [
        ("RETURN coll.zip(5, []) AS result", 0),
        ("RETURN coll.zip([], 5) AS result", 1),
    ] {
        let text = eval_err(query);
        assert!(
            text.contains(&list_rejection("coll.zip", index, "INTEGER")),
            "{query}: {text}"
        );
    }
}

/// One `coll.has*Of` truth row, its columns named.
struct HasCase {
    /// The first argument (the list to search).
    list: &'static str,
    /// The second argument (the values looked for).
    values: &'static str,
    /// The expected `coll.hasAnyOf` result.
    any: Value,
    /// The expected `coll.hasAllOf` result.
    all: Value,
    /// The expected `coll.hasNoneOf` result.
    none: Value,
}

/// The shared table of `coll.has*Of` truth.
fn has_cases() -> Vec<HasCase> {
    let b = Value::Bool;
    vec![
        // Intersecting lists: Any true, All true, None false (both orders).
        HasCase {
            list: "[1, 2, 3, 4]",
            values: "[1]",
            any: b(true),
            all: b(true),
            none: b(false),
        },
        // Disjoint lists: Any false, All false, None true.
        HasCase {
            list: "[1, 2, 3, 4]",
            values: "['1', true, date()]",
            any: b(false),
            all: b(false),
            none: b(true),
        },
        // Numeric equality across INTEGER and FLOAT (1 = 1.0).
        HasCase {
            list: "[1]",
            values: "[1.0]",
            any: b(true),
            all: b(true),
            none: b(false),
        },
        // NaN <> NaN in Cypher: a list of NaN has no intersection with itself.
        HasCase {
            list: "[0.0/0.0]",
            values: "[0.0/0.0]",
            any: b(false),
            all: b(false),
            none: b(true),
        },
        // Set logic, not multiset logic: duplicates in the subset are not new.
        HasCase {
            list: "[1, 2, 3, 4, 5]",
            values: "[1, 1, 2, 2, 3, 3, 4, 4]",
            any: b(true),
            all: b(true),
            none: b(false),
        },
        // `hasAllOf` is not symmetric: the subset direction matters.
        HasCase {
            list: "[1, 2, 3, 4]",
            values: "[1, 5]",
            any: b(true),
            all: b(false),
            none: b(false),
        },
        // Nested lists and maps compare structurally.
        HasCase {
            list: "[[1, 2], [3, 4]]",
            values: "[[1, 2]]",
            any: b(true),
            all: b(true),
            none: b(false),
        },
        HasCase {
            list: "[{a: 1}, {b: 2}]",
            values: "[{a: 1}]",
            any: b(true),
            all: b(true),
            none: b(false),
        },
        // Empty values list: Any false, All (vacuously) true, None true.
        HasCase {
            list: "[1, 2, 3]",
            values: "[]",
            any: b(false),
            all: b(true),
            none: b(true),
        },
        HasCase {
            list: "[]",
            values: "[]",
            any: b(false),
            all: b(true),
            none: b(true),
        },
        // A null element of values is unknown for Any/None; for All the
        // known-missing 3 decides false even beside the null.
        HasCase {
            list: "[1, 2]",
            values: "[3, null]",
            any: Value::Null,
            all: b(false),
            none: Value::Null,
        },
        // A null element is irrelevant once another value decides.
        HasCase {
            list: "[1, 2]",
            values: "[1, null]",
            any: b(true),
            all: Value::Null,
            none: b(false),
        },
        // The reversed direction of the row above (null in the list, not in
        // the values): the missing subset element could still match the null
        // list element, so hasAllOf stays unknown.
        HasCase {
            list: "[1, null]",
            values: "[1, 2]",
            any: b(true),
            all: Value::Null,
            none: b(false),
        },
        // Null in list: the missing subset element could still match it.
        HasCase {
            list: "[1, null]",
            values: "[1, 3]",
            any: b(true),
            all: Value::Null,
            none: b(false),
        },
        // Null in both lists: null <> null, so nothing is decided.
        HasCase {
            list: "[1, null]",
            values: "[1, null]",
            any: b(true),
            all: Value::Null,
            none: b(false),
        },
        HasCase {
            list: "[null]",
            values: "[null]",
            any: Value::Null,
            all: Value::Null,
            none: Value::Null,
        },
        // A null value against an empty list is decided: no intersection.
        HasCase {
            list: "[]",
            values: "[null]",
            any: b(false),
            all: b(false),
            none: b(true),
        },
    ]
}

#[test]
fn coll_has_functions_follow_the_quantifier_semantics() {
    for HasCase {
        list,
        values,
        any,
        all,
        none,
    } in has_cases()
    {
        // `Any` and `None` are symmetric in their two arguments (the
        // quantifier runs over the second one either way); `All` is not
        // (subset direction), so the reversed call is only checked there
        // through the table's own asymmetric rows.
        for (function, expected, symmetric) in [
            ("coll.hasAnyOf", any, true),
            ("coll.hasAllOf", all, false),
            ("coll.hasNoneOf", none, true),
        ] {
            let query = format!("RETURN {function}({list}, {values}) AS result");
            assert_eq!(eval(&query), expected, "{query}");
            if symmetric {
                let reversed = format!("RETURN {function}({values}, {list}) AS result");
                assert_eq!(eval(&reversed), expected, "{reversed}");
            }
        }
    }
}

#[test]
fn coll_has_functions_propagate_a_null_argument() {
    for function in ["coll.hasAnyOf", "coll.hasAllOf", "coll.hasNoneOf"] {
        let query = format!("RETURN {function}([1, 2, 3, 4], null) AS result");
        assert_eq!(eval(&query), Value::Null, "{query}");
        let query = format!("RETURN {function}(null, [1, 2]) AS result");
        assert_eq!(eval(&query), Value::Null, "{query}");
    }
}

#[test]
fn coll_has_functions_require_two_list_arguments() {
    for function in ["coll.hasAnyOf", "coll.hasAllOf", "coll.hasNoneOf"] {
        // One or three arguments is an arity error, mirroring coll.zip's
        // arity guard.
        for args in ["[1, 2, 3, 4]", "[1, 2, 3, 4], [1], [5]"] {
            let query = format!("RETURN {function}({args}) AS result");
            assert!(
                eval_err(&query).contains("InvalidNumberOfArguments"),
                "{query}: expected an InvalidNumberOfArguments error"
            );
        }
        // A statically known non-list argument is the compile-time 22N27
        // sentence naming the position, whatever the sibling is — a null
        // beside it does not make it a null result.
        for (args, index, kind) in [
            ("[1, 2, 3, 4], 1", 1, "INTEGER"),
            ("1, [1, 2, 3, 4]", 0, "INTEGER"),
            ("null, 5", 1, "INTEGER"),
            ("'x', null", 0, "STRING"),
        ] {
            let query = format!("RETURN {function}({args}) AS result");
            let text = eval_err(&query);
            assert!(
                text.contains(&list_rejection(function, index, kind)),
                "{query}: {text}"
            );
        }
    }
}

#[test]
fn coll_zip_and_has_functions_appear_in_show_functions() {
    let mut conn = common::fixtures::connection();
    assert_eq!(
        advertised_coll_names(&mut conn),
        [
            "coll.hasallof",
            "coll.hasanyof",
            "coll.hasnoneof",
            "coll.zip"
        ],
        "every new function must be advertised by SHOW FUNCTIONS"
    );
}

/// The released catalogue rows (Neo4j 2026.11.0, `SHOW FUNCTIONS`),
/// verbatim: signature, description and argument descriptions of the four
/// functions.
#[test]
fn the_catalogue_rows_are_the_released_ones() {
    let mut conn = common::fixtures::connection();
    let rows = column_strings(
        &mut conn,
        "SHOW FUNCTIONS YIELD name, signature, description, category, isBuiltIn \
         WHERE name IN ['coll.zip', 'coll.hasAnyOf', 'coll.hasAllOf', 'coll.hasNoneOf'] \
         RETURN name + ' | ' + signature + ' | ' + description + ' | ' + category + ' | ' \
         + toString(isBuiltIn) AS row ORDER BY name",
    );
    assert_eq!(
        rows,
        [
            "coll.hasAllOf | coll.hasAllOf(list :: LIST<ANY>, subset :: LIST<ANY>) :: BOOLEAN | \
             Returns true if every element of `subset` is in `list`, false if any is missing, \
             and null if the result cannot be determined. | List | true",
            "coll.hasAnyOf | coll.hasAnyOf(list1 :: LIST<ANY>, list2 :: LIST<ANY>) :: BOOLEAN | \
             Returns true if any element of `list1` is also in `list2`, false if none are, \
             and null if the result cannot be determined. | List | true",
            "coll.hasNoneOf | coll.hasNoneOf(list1 :: LIST<ANY>, list2 :: LIST<ANY>) :: BOOLEAN | \
             Returns true if no element of `list1` is in `list2`, false if any is, \
             and null if the result cannot be determined. | List | true",
            "coll.zip | coll.zip(list1 :: LIST<ANY>, list2 :: LIST<ANY> ...) :: LIST<ANY> | \
             Returns the given lists zipped together. | List | true",
        ]
    );
}

/// The `coll.has*Of` answers probed against Neo4j 2026.11.0, one row per
/// query: `T` true, `F` false, `N` null. Each is the released server's own
/// output, not a derivation.
#[test]
fn the_has_functions_answer_what_the_released_server_answers() {
    let (t, f, n) = (Value::Bool(true), Value::Bool(false), Value::Null);
    let cases: &[(&str, Value)] = &[
        ("coll.hasAnyOf([1,2,3],[3,4])", t.clone()),
        ("coll.hasAnyOf([1,2,3],[4,5])", f.clone()),
        ("coll.hasAnyOf([1,2,3],[])", f.clone()),
        ("coll.hasAnyOf([],[1])", f.clone()),
        ("coll.hasAnyOf([],[])", f.clone()),
        ("coll.hasAnyOf(null,[1])", n.clone()),
        ("coll.hasAnyOf([1],null)", n.clone()),
        ("coll.hasAnyOf(null,null)", n.clone()),
        ("coll.hasAnyOf([1,null],[null])", n.clone()),
        ("coll.hasAnyOf([1,2],[null])", n.clone()),
        ("coll.hasAnyOf([1,2],[null,2])", t.clone()),
        ("coll.hasAnyOf([1,2],[1.0])", t.clone()),
        ("coll.hasAnyOf([1.0],[1])", t.clone()),
        ("coll.hasAnyOf(['1'],[1])", f.clone()),
        ("coll.hasAnyOf([1,1,1],[1,1])", t.clone()),
        ("coll.hasAnyOf([[1,2]],[[1,2]])", t.clone()),
        ("coll.hasAnyOf([{a:1}],[{a:1}])", t.clone()),
        (
            "coll.hasAnyOf([date('2020-01-01')],[date('2020-01-01')])",
            t.clone(),
        ),
        ("coll.hasAnyOf([0.0/0.0],[0.0/0.0])", f.clone()),
        ("coll.hasAnyOf([1,null],[3])", n.clone()),
        ("coll.hasAnyOf([],[null])", f.clone()),
        ("coll.hasAnyOf([1,2],[1,null])", t.clone()),
        ("coll.hasAnyOf([1,2],[3,null])", n.clone()),
        ("coll.hasAnyOf([[1,null]],[[1,null]])", n.clone()),
        ("coll.hasAnyOf(['a','b'],['B'])", f.clone()),
        ("coll.hasAnyOf([true],[true])", t.clone()),
        (
            "coll.hasAnyOf([date('2020-01-01')],[datetime('2020-01-01T00:00:00Z')])",
            f.clone(),
        ),
        ("coll.hasAnyOf(range(1,100000),[100000])", t.clone()),
        ("coll.hasAnyOf([1,2,3],range(5,100000)+[3])", t.clone()),
        ("coll.hasAllOf([1,2,3],[1,2])", t.clone()),
        ("coll.hasAllOf([1,2,3],[1,4])", f.clone()),
        ("coll.hasAllOf([1,2,3],[])", t.clone()),
        ("coll.hasAllOf([],[])", t.clone()),
        ("coll.hasAllOf([],[1])", f.clone()),
        ("coll.hasAllOf(null,[1])", n.clone()),
        ("coll.hasAllOf([1],null)", n.clone()),
        ("coll.hasAllOf(null,null)", n.clone()),
        ("coll.hasAllOf([1,null],[null])", n.clone()),
        ("coll.hasAllOf([1,2],[null])", n.clone()),
        ("coll.hasAllOf([1,2],[1,null])", n.clone()),
        ("coll.hasAllOf([1,2],[1.0,2.0])", t.clone()),
        ("coll.hasAllOf([1,1],[1,1,1])", t.clone()),
        ("coll.hasAllOf([[1]],[[1]])", t.clone()),
        ("coll.hasAllOf([1,2],[3,null])", f.clone()),
        ("coll.hasAllOf([1,2],[null,3])", f.clone()),
        ("coll.hasAllOf([1,null],[1])", t.clone()),
        ("coll.hasAllOf([null],[null])", n.clone()),
        ("coll.hasAllOf(null,[])", n.clone()),
        ("coll.hasAllOf([1,2,3],[1,1,2,2,3,3])", t.clone()),
        ("coll.hasNoneOf([1,2,3],[4,5])", t.clone()),
        ("coll.hasNoneOf([1,2,3],[3,4])", f.clone()),
        ("coll.hasNoneOf([1,2,3],[])", t.clone()),
        ("coll.hasNoneOf([],[1])", t.clone()),
        ("coll.hasNoneOf([],[])", t.clone()),
        ("coll.hasNoneOf(null,[1])", n.clone()),
        ("coll.hasNoneOf([1],null)", n.clone()),
        ("coll.hasNoneOf(null,null)", n.clone()),
        ("coll.hasNoneOf([1,null],[null])", n.clone()),
        ("coll.hasNoneOf([1,2],[null])", n.clone()),
        ("coll.hasNoneOf([1,2],[null,3])", n.clone()),
        ("coll.hasNoneOf([1,2],[1.0])", f.clone()),
        ("coll.hasNoneOf([1,2],[null,2])", f.clone()),
        ("coll.hasNoneOf([1,null],[2])", n.clone()),
        ("coll.hasNoneOf([1,null],[1])", f.clone()),
        ("coll.hasNoneOf([1,2],[3,null])", n.clone()),
        ("coll.hasNoneOf([1,2],[1,null])", f.clone()),
        ("coll.hasNoneOf([null],[])", t.clone()),
        ("coll.hasNoneOf([],null)", n.clone()),
    ];
    for (call, expected) in cases {
        assert_eq!(
            &eval(&format!("RETURN {call} AS result")),
            expected,
            "{call}"
        );
    }
}

/// The `coll.zip` answers probed against Neo4j 2026.11.0.
#[test]
fn coll_zip_answers_what_the_released_server_answers() {
    let n = Value::Null;
    let cases: Vec<(&str, Value)> = vec![
        (
            "coll.zip([1, 2, 3], ['a', 'b'])",
            list(vec![
                list(vec![i(1), string("a")]),
                list(vec![i(2), string("b")]),
                list(vec![i(3), n.clone()]),
            ]),
        ),
        (
            "coll.zip([1], ['a', 'b', 'c'])",
            list(vec![
                list(vec![i(1), string("a")]),
                list(vec![n.clone(), string("b")]),
                list(vec![n.clone(), string("c")]),
            ]),
        ),
        ("coll.zip([], [])", list(vec![])),
        ("coll.zip([], [1])", list(vec![list(vec![n.clone(), i(1)])])),
        ("coll.zip(null, [1])", n.clone()),
        ("coll.zip([1], null)", n.clone()),
        ("coll.zip(null, null)", n.clone()),
        ("coll.zip([1, 2], null, [3])", n.clone()),
        (
            "coll.zip([null, 1], [2, null])",
            list(vec![
                list(vec![n.clone(), i(2)]),
                list(vec![i(1), n.clone()]),
            ]),
        ),
        (
            "coll.zip([1, 2], [3], [])",
            list(vec![
                list(vec![i(1), i(3), n.clone()]),
                list(vec![i(2), n.clone(), n.clone()]),
            ]),
        ),
        (
            "coll.zip([1], [2], [3], [4])",
            list(vec![list(vec![i(1), i(2), i(3), i(4)])]),
        ),
        ("size(coll.zip(range(1, 1000), range(1, 1000)))", i(1000)),
    ];
    for (call, expected) in &cases {
        assert_eq!(
            &eval(&format!("RETURN {call} AS result")),
            expected,
            "{call}"
        );
    }
}

/// A null argument beside a sibling whose type only a row decides answers
/// null (live 2026.11.0), for every position and both families; two
/// non-null siblings of which one is no list keep the per-row type error.
/// A statically known wrong type stays the compile-time rejection — the
/// binder forms (`WITH`/`UNWIND`-bound constants) included.
#[test]
fn a_null_beside_a_per_row_typed_argument_answers_null() {
    let mut conn = common::fixtures::connection();
    conn.query("CREATE (:N {a: 1, l: [1], s: 'x'})").unwrap();
    for call in [
        "coll.zip(n.zz, n.a)",
        "coll.zip(n.a, n.zz)",
        "coll.zip(n.l, n.a, n.zz)",
        "coll.zip(n.l, n.zz)",
        "coll.zip(n.zz, n.zz)",
        "coll.hasAnyOf(n.a, n.zz)",
        "coll.hasAnyOf(n.zz, n.a)",
        "coll.hasAllOf(n.zz, n.s)",
        "coll.hasNoneOf(n.s, n.zz)",
    ] {
        let query = format!("MATCH (n:N) RETURN {call} AS result");
        assert_eq!(scalar_one(&mut conn, &query), Value::Null, "{query}");
    }
    for call in [
        "coll.zip(n.l, n.a)",
        "coll.hasAnyOf(n.l, n.a)",
        "coll.hasAllOf(n.a, n.l)",
    ] {
        let query = format!("MATCH (n:N) RETURN {call} AS result");
        let text = err_text(conn.query(&query).map(|_| ()));
        assert!(text.contains("requires a list"), "{query}: {text}");
    }
    for (query, index) in [
        ("WITH 1 AS x RETURN coll.hasAnyOf(null, x) AS result", 1),
        (
            "UNWIND [null] AS x UNWIND [1] AS y RETURN coll.zip(x, y) AS result",
            1,
        ),
    ] {
        let text = err_text(conn.query(query).map(|_| ()));
        assert!(
            text.contains(&format!("for argument at index {index} of function")),
            "{query}: {text}"
        );
    }
}
