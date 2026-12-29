//! The product server's face: the shared tool table with namespace prefixing,
//! read-only admission, and result-envelope framing on top.

use serde_json::Value as Json;

use super::*;
use crate::server::{McpServer, McpServerConfig};
use crate::tools::{
    GET_SCHEMA, READ_CYPHER, READ_ONLY_REJECTION, WRITE_CYPHER, WRITE_ONLY_REJECTION,
};

/// A default-configured server over a fresh in-memory store.
fn server() -> McpServer {
    server_with(McpServerConfig::default())
}

fn tool_names(specs: &Json) -> Vec<&str> {
    specs["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

fn tool_entry<'a>(specs: &'a Json, name: &str) -> &'a Json {
    specs["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_else(|| panic!("expected tool '{name}' in tools/list"))
}

#[test]
fn the_server_lists_the_product_rows_under_its_namespace() {
    let specs = tool_specs(&server()).unwrap();
    assert_eq!(tool_names(&specs), [WRITE_CYPHER, READ_CYPHER, GET_SCHEMA]);
    // The kit's annotations, not a per-surface copy.
    assert_eq!(
        tool_entry(&specs, READ_CYPHER)["annotations"]["readOnlyHint"],
        serde_json::json!(true)
    );
    assert_eq!(
        tool_entry(&specs, WRITE_CYPHER)["annotations"]["destructiveHint"],
        serde_json::json!(true)
    );
    // The read tool's input schema is the shared one: a statement and its
    // parameters.
    assert_eq!(
        tool_entry(&specs, READ_CYPHER)["inputSchema"]["required"],
        serde_json::json!(["statement"])
    );

    let namespaced = server_with(McpServerConfig {
        namespace: "db1".to_string(),
        ..McpServerConfig::default()
    });
    assert_eq!(
        tool_names(&tool_specs(&namespaced).unwrap()),
        [
            format!("db1-{WRITE_CYPHER}"),
            format!("db1-{READ_CYPHER}"),
            format!("db1-{GET_SCHEMA}"),
        ]
    );
}

#[test]
fn a_read_only_server_hides_and_rejects_the_writing_tool() {
    let read_only = server_with(McpServerConfig {
        read_only: true,
        ..McpServerConfig::default()
    });
    assert_eq!(
        tool_names(&tool_specs(&read_only).unwrap()),
        [READ_CYPHER, GET_SCHEMA]
    );
    assert_eq!(
        product_tool_text(
            &call_tool(
                &read_only,
                WRITE_CYPHER,
                args!({"statement": "CREATE (n)"}),
                None
            )
            .unwrap_err()
        ),
        format!("unknown tool '{WRITE_CYPHER}'")
    );
}

/// The tool results keep the product server's envelope contract: rows under
/// `rows` with the engine's column types for a read, the counters under
/// `stats` for a write; a write's `RETURN` rows ride `rows` beside them.
#[test]
fn the_tool_results_carry_the_canonical_envelope() {
    let server = server();
    let counters = call_json(
        &server,
        WRITE_CYPHER,
        args!({
            "statement": "CREATE (n:Person {name: $name})",
            "parameters": {"name": "Ada"},
        }),
    );
    assert_eq!(counters["stats"]["nodes_created"], serde_json::json!(1));
    assert_eq!(counters["rows"], serde_json::json!([]));
    assert_eq!(counters["columns"], serde_json::json!([]));

    let rows = call_json(
        &server,
        READ_CYPHER,
        args!({"statement": "MATCH (n:Person) RETURN n.name AS name"}),
    );
    assert_eq!(rows["rows"], serde_json::json!([{"name": "Ada"}]));
    assert_eq!(rows["columnTypes"], serde_json::json!(["STRING"]));
    // The classification plan rides the result (LABS-418, ADR-0381).
    assert_eq!(rows["plan"]["schema"], serde_json::json!("relate.plan/v1"));
}

/// Virtual plan operators: the classification plan an index-seek-started
/// MATCH rides lists its fused children — the seek step and one step per
/// hop — each naming the fused parent operator's id.
#[test]
fn the_plan_lists_the_fused_children_of_an_index_seek_match() {
    let server = server();
    for statement in relate_test_support::fused_seek::FUSED_SEEK_SEED {
        call_tool(
            &server,
            WRITE_CYPHER,
            args!({ "statement": statement }),
            None,
        )
        .unwrap();
    }
    let rows = call_json(
        &server,
        READ_CYPHER,
        args!({
            "statement": relate_test_support::fused_seek::FUSED_SEEK_MATCH
        }),
    );
    let seek = &rows["plan"]["root"]["children"][0];
    assert!(
        seek["fused_into"].is_null(),
        "the parent is a real operator"
    );
    let fused = seek["children"].as_array().expect("fused children");
    assert_eq!(fused.len(), 2, "the seek step plus one hop: {seek:?}");
    let parent_id = seek["children"][0]["fused_into"]
        .as_i64()
        .expect("parent id");
    assert!(fused.iter().all(|c| c["fused_into"] == parent_id));
}

/// ADR-0491: both cypher tools carry the executed statement's phase split —
/// `parse_ms` / `plan_ms` / `execute_ms` beside the envelope's
/// `elapsed_ms` — as non-negative milliseconds whose sum never exceeds
/// the total (§4: the phases partition the window the total spans).
#[test]
fn the_tool_results_carry_the_phase_split_beside_elapsed_ms() {
    let server = server();
    let envelope = call_json(&server, READ_CYPHER, args!({"statement": "RETURN 1 AS n"}));
    let number = |key: &str| {
        envelope[key]
            .as_f64()
            .unwrap_or_else(|| panic!("{key} must be a JSON number: {envelope}"))
    };
    let elapsed = number("elapsed_ms");
    let mut sum = 0.0;
    for key in ["parse_ms", "plan_ms", "execute_ms"] {
        let ms = number(key);
        assert!(ms >= 0.0, "{key} is a non-negative duration: {ms}");
        sum += ms;
    }
    assert!(
        sum <= elapsed,
        "the phases partition the total's window (ADR-0491 §4): {sum} > {elapsed}"
    );
}

/// A guard refusal reaches the client as the shared text, and an engine
/// failure keeps the server's `Error:` convention.
#[test]
fn the_guard_and_engine_refusals_keep_their_texts() {
    let server = server();
    assert_eq!(
        product_tool_text(
            &call_tool(
                &server,
                READ_CYPHER,
                args!({"statement": "CREATE (n)"}),
                None
            )
            .unwrap_err()
        ),
        READ_ONLY_REJECTION
    );
    assert_eq!(
        product_tool_text(
            &call_tool(
                &server,
                WRITE_CYPHER,
                args!({"statement": "MATCH (n) RETURN n"}),
                None,
            )
            .unwrap_err()
        ),
        WRITE_ONLY_REJECTION
    );
    let engine = product_tool_text(
        &call_tool(
            &server,
            READ_CYPHER,
            args!({"statement": "MATCH (n RETURN n"}),
            None,
        )
        .unwrap_err(),
    );
    assert!(engine.starts_with("Error: "), "{engine}");
}

/// An unknown tool name is refused with the pinned unknown-tool error.
#[test]
fn an_unknown_tool_name_is_refused() {
    let server = server();
    assert_eq!(
        product_tool_text(&call_tool(&server, "drop_everything", args!({}), None).unwrap_err()),
        "unknown tool 'drop_everything'"
    );
}

/// `get_schema` answers the schema map as a JSON object and lists a label's
/// properties under both bounded and full (`-1`) sampling.
#[test]
fn get_schema_answers_the_schema_map() {
    let server = server();
    let created = call_json(
        &server,
        WRITE_CYPHER,
        args!({"statement": "CREATE (n:Person {name: 'Ada'})"}),
    );
    assert_eq!(created["stats"]["nodes_created"], serde_json::json!(1));
    let sampled = call_json(&server, GET_SCHEMA, args!({"sample_size": 100}));
    assert!(sampled.get("Person").is_some(), "{sampled}");
    let full = call_json(&server, GET_SCHEMA, args!({"sample_size": -1}));
    assert!(full.get("Person").is_some(), "{full}");
}

/// A writing statement ending in `RETURN` answers its rows beside the
/// mutation counters (ADR-0819), and the write is committed.
#[test]
fn write_cypher_returns_the_rows_of_a_returning_write_with_its_stats() {
    let server = server();
    let out = call_json(
        &server,
        WRITE_CYPHER,
        args!({"statement": "CREATE (n:X {k: 1}) RETURN n.k AS k"}),
    );
    assert_eq!(out["columns"], serde_json::json!(["k"]));
    assert_eq!(out["columnTypes"], serde_json::json!(["INTEGER"]));
    assert_eq!(out["rows"], serde_json::json!([{"k": 1}]));
    assert_eq!(out["stats"]["nodes_created"], serde_json::json!(1));

    let read = call_json(
        &server,
        READ_CYPHER,
        args!({"statement": "MATCH (n:X) RETURN n.k AS k"}),
    );
    assert_eq!(read["rows"], serde_json::json!([{"k": 1}]));
}

/// ADR-1059: the classification's list the envelope carries skips a name the
/// same write created earlier, so a fresh store's `CREATE … RETURN n.name`
/// matches a plain run (an empty list), while a misspelt read still reports.
#[test]
fn write_cypher_does_not_warn_about_a_name_its_own_create_wrote() {
    let server = server();
    let out = call_json(
        &server,
        WRITE_CYPHER,
        args!({"statement": "CREATE (n:Parity {name: 'a'}) RETURN n.name AS name"}),
    );
    assert_eq!(out["rows"], serde_json::json!([{"name": "a"}]));
    assert_eq!(out["notifications"], serde_json::json!([]), "{out}");

    let typo = call_json(
        &server,
        WRITE_CYPHER,
        args!({"statement": "CREATE (n:Parity {name: 'b'}) RETURN n.nmae AS name"}),
    );
    assert_eq!(
        typo["notifications"][0]["code"],
        "Neo.ClientNotification.Statement.UnknownPropertyKeyWarning",
        "{typo}"
    );
}
