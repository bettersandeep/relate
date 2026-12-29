//! Identifier round trip (plan item 1.18): every place that writes a label,
//! a relationship type, a property key or a schema name into Cypher text
//! must give the same name back when the text is parsed. The names come
//! from the one shared corpus (`relate_test_support::hostile_names`), so a
//! generator that loses a backtick, a control character or a keyword fails
//! here with the name that reproduces it.
//!
//! The generators proved here are the replay paths a user can run again:
//! the quoting functions the engine and its surfaces call
//! (`quote_identifier_always`, the keyword-aware `quote_identifier`), the
//! `createStatement` text of `SHOW INDEXES` / `SHOW CONSTRAINTS`, the
//! `SHOW CURRENT GRAPH TYPE` specification, and the dynamic-name parameter
//! forms (`:$(…)`, `n[$key]`), which carry the name as a value and need no
//! escaping at all.

use crate::common;

use relate::Connection;
use relate_model::identifier::quote_identifier_always;
use relate_parser::token::quote_identifier;
use relate_test_support::hostile_names::{hostile_names, hostile_token_names, refused_token_names};
use relate_test_support::store_names::{column_strings, tokens, Tokens};

use common::fixtures::connection;
use common::rows::first_column_ints;
use common::values::{params, string};

/// `render` writes the name as a label, a type and a property key; the store
/// reports exactly that one name for each. A fresh store per name, so one
/// name's failure cannot hide behind another's tokens.
fn assert_render_round_trips(what: &str, render: fn(&str) -> String) {
    for name in hostile_token_names() {
        let id = render(&name);
        let mut c = connection();
        c.query(&format!("CREATE (a:{id} {{{id}: 1}})-[:{id}]->(b)"))
            .unwrap_or_else(|e| panic!("{what}: {name:?} rendered {id:?} does not parse: {e}"));
        assert_eq!(
            tokens(&mut c),
            Tokens::only(&name),
            "{what}: {name:?} ({id:?})"
        );
    }
}

#[test]
fn the_always_quoting_escaper_round_trips_every_name() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    assert_render_round_trips("quote_identifier_always", quote_identifier_always);
}

#[test]
fn the_keyword_aware_escaper_round_trips_every_name() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    assert_render_round_trips("quote_identifier", quote_identifier);
}

/// The round trip can fail: an escaper that wraps the name in backticks but
/// does not double a backtick inside it writes text that does not parse (or
/// parses to another name) for the names that hold one, and the round trip
/// goes red on it.
#[test]
fn an_escaper_that_loses_a_backtick_turns_the_round_trip_red() {
    fn forgets_to_double_backticks(name: &str) -> String {
        format!("`{name}`")
    }
    let red = std::panic::catch_unwind(|| {
        assert_render_round_trips("planted escaper", forgets_to_double_backticks);
    });
    let panic = red.expect_err("an escaper that loses a backtick must fail the round trip");
    let text = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .expect("the round trip panics with a message");
    assert!(text.contains("planted escaper: "), "{text}");
}

/// The three schema objects of one name: a node index, a relationship
/// index and a constraint, each named after the name plus a kind suffix.
fn schema_ddl(name: &str) -> [String; 3] {
    let q = quote_identifier_always(name);
    let named = |suffix: &str| quote_identifier_always(&format!("{name}{suffix}"));
    [
        format!("CREATE INDEX {} FOR (n:{q}) ON (n.{q})", named("-ni")),
        format!("CREATE INDEX {} FOR ()-[r:{q}]-() ON (r.{q})", named("-ri")),
        format!(
            "CREATE CONSTRAINT {} FOR (n:{q}) REQUIRE n.k IS UNIQUE",
            named("-c")
        ),
    ]
}

/// The names and `createStatement`s of the store's indexes (`-ni`, `-ri`)
/// and constraints (`-c`), sorted by name. A constraint's backing index is
/// listed by `SHOW INDEXES` too, so each source keeps only its own suffixes.
fn schema_objects(c: &mut Connection) -> Vec<(String, String)> {
    let mut objects = Vec::new();
    for (source, filter) in [
        (
            "SHOW INDEXES",
            "name ENDS WITH '-ni' OR name ENDS WITH '-ri'",
        ),
        ("SHOW CONSTRAINTS", "name ENDS WITH '-c'"),
    ] {
        let result = c
            .query(&format!(
                "{source} YIELD name, createStatement WHERE {filter} RETURN name, createStatement"
            ))
            .unwrap_or_else(|e| panic!("{source}: {e}"));
        for row in &result.rows {
            match (&row[0], &row[1]) {
                (relate::Value::String(name), relate::Value::String(create)) => {
                    objects.push((name.to_string(), create.to_string()));
                }
                other => panic!("{source}: unexpected row {other:?}"),
            }
        }
    }
    objects.sort();
    objects
}

/// The `createStatement` of every index and constraint a store lists replays
/// in a fresh store and lists the same schema objects there.
#[test]
fn show_create_statements_replay_every_name() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    for name in hostile_token_names() {
        let mut c = connection();
        for statement in schema_ddl(&name) {
            c.query(&statement)
                .unwrap_or_else(|e| panic!("{name:?}: {statement:?} does not run: {e}"));
        }
        let before = schema_objects(&mut c);
        assert_eq!(before.len(), 3, "{name:?}: {before:?}");
        let mut replay = connection();
        for (_, create) in &before {
            replay
                .query(create)
                .unwrap_or_else(|e| panic!("{name:?}: replay of {create:?} fails: {e}"));
        }
        assert_eq!(schema_objects(&mut replay), before, "{name:?}");
        assert!(
            tokens(&mut replay).labels.is_empty(),
            "schema DDL creates no data label ({name:?})"
        );
    }
}

/// The graph type of one name, as an `ALTER CURRENT GRAPH TYPE` statement.
fn graph_type_ddl(name: &str) -> String {
    let q = quote_identifier_always(name);
    format!(
        "ALTER CURRENT GRAPH TYPE SET {{ (:{q} => {{ {q} :: STRING }}), (:{q})-[:{q}]->(:{q}) }}"
    )
}

/// `SHOW CURRENT GRAPH TYPE` text re-applies in a fresh store and shows the
/// same text, for every name a graph type accepts.
#[test]
fn the_graph_type_specification_replays_every_name() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    for name in hostile_names()
        .into_iter()
        .filter(|n| !dynamic_form_refuses(n))
    {
        let mut c = connection();
        c.query(&graph_type_ddl(&name))
            .unwrap_or_else(|e| panic!("graph type for {name:?} does not apply: {e}"));
        let spec = column_strings(&mut c, "SHOW CURRENT GRAPH TYPE");
        assert_eq!(spec.len(), 1, "{name:?}: {spec:?}");
        let mut replay = connection();
        replay
            .query(&format!("ALTER CURRENT GRAPH TYPE SET {}", spec[0]))
            .unwrap_or_else(|e| panic!("{name:?}: spec {:?} does not re-apply: {e}", spec[0]));
        assert_eq!(
            column_strings(&mut replay, "SHOW CURRENT GRAPH TYPE"),
            spec,
            "graph type of {name:?} changes on replay"
        );
    }
}

/// A graph type refuses the names the dynamic forms refuse (the empty name
/// and any name containing NUL), while the backticked `CREATE` form still
/// accepts NUL (REL8-4064 records the disagreement). A refused name that
/// starts to create a graph type fails here.
#[test]
fn a_graph_type_refuses_the_names_the_dynamic_forms_refuse() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    for name in hostile_names()
        .into_iter()
        .filter(|n| dynamic_form_refuses(n))
    {
        assert!(
            connection().query(&graph_type_ddl(&name)).is_err(),
            "{name:?} now creates a graph type: update dynamic_form_refuses and this test"
        );
    }
}

/// The names no token carries (ADR-1027) are refused where a label, type or
/// key is written, whatever the quoting: the corpus keeps them, and this pins
/// the refusal for every one of them.
#[test]
fn the_names_no_token_carries_are_refused_where_they_are_written() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    for name in refused_token_names() {
        let id = quote_identifier_always(&name);
        for statement in [
            format!("CREATE (a:{id})"),
            format!("CREATE ()-[:{id}]->()"),
            format!("CREATE ({{{id}: 1}})"),
        ] {
            let error = connection().query(&statement).unwrap_err();
            assert!(
                error.to_string().contains("is not a valid token name"),
                "{name:?}: {statement:?}: {error}"
            );
        }
    }
}

/// Names the dynamic forms refuse where the backticked form accepts them:
/// the empty name and NUL (REL8-4064 records the disagreement). Pinned both
/// ways: a name that starts to work must leave the list.
fn dynamic_form_refuses(name: &str) -> bool {
    name.is_empty() || name.contains('\0')
}

/// The dynamic-name forms carry the name as a parameter value: no
/// escaping, so every accepted name comes back verbatim, and a refused one
/// is refused with the syntax error that says the name is invalid.
#[test]
fn the_dynamic_name_forms_carry_every_name_verbatim() {
    let _fix = relate_test_support::remediation::print_on_panic(remediation());
    for name in hostile_names() {
        let mut c = connection();
        let result = c.query_with_params(
            "CREATE (a:$($n))-[:$($n)]->(b) SET a[$n] = 1",
            params(&[("n", string(&name))]),
        );
        if dynamic_form_refuses(&name) {
            let err = result.expect_err(&format!("{name:?} is now accepted: drop the pin"));
            assert!(
                err.to_string().contains("invalid name"),
                "{name:?} refused with {err}"
            );
            continue;
        }
        result.unwrap_or_else(|e| panic!("dynamic forms refuse {name:?}: {e}"));
        assert_eq!(tokens(&mut c), Tokens::only(&name), "{name:?}");
        let found = c
            .query_with_params(
                "MATCH (a:$($n))-[r:$($n)]->() WHERE a[$n] = 1 RETURN count(r) AS c",
                params(&[("n", string(&name))]),
            )
            .unwrap_or_else(|e| panic!("dynamic match refuses {name:?}: {e}"));
        assert_eq!(first_column_ints(&found), [1], "{name:?}");
    }
}

/// What a red identifier round trip tells whoever hit it (ADR-0182).
fn remediation() -> String {
    relate_test_support::remediation::block(
        "identifier round trip",
        "ADR-0182: every name the engine accepts (label, type, key, graph-type name) must be written back so it parses to exactly that name; the hostile-name corpus is the standing check.",
        "fix the writer or escaper that produced the failing text so the printed name round-trips (backtick-double, keyword-aware quoting); never drop a name from the corpus. A name pinned as a known failure keeps its pin ticket until it round-trips, then the pin is deleted.",
        "a name cannot be written back at all (the grammar refuses it): ask the human driver whether the engine or the grammar changes.",
    )
}

#[test]
fn a_red_round_trip_says_what_to_do() {
    relate_test_support::remediation::assert_block(&remediation());
}
