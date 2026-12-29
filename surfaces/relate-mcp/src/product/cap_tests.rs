//! The default result cap of the product server's cypher tools (ADR-0880):
//! a result over the cap returns the cap and the `rowCap` record, the cap is
//! a rendering bound only (aggregates and writes run in full), and a call's
//! own `max_rows` can only lower it.

use serde_json::{Map, Value as Json};

use super::*;
use crate::result_cap::ResultCap;
use crate::server::{McpServer, McpServerConfig};
use crate::tools::{READ_CYPHER, WRITE_CYPHER};

fn capped_server(cap: ResultCap) -> McpServer {
    server_with(McpServerConfig {
        result_cap: cap,
        ..McpServerConfig::default()
    })
}

fn read(server: &McpServer, arguments: &Map<String, Json>) -> Json {
    call_json(server, READ_CYPHER, arguments)
}

#[test]
fn a_result_over_the_default_cap_returns_the_cap_and_the_marker() {
    let server = capped_server(ResultCap::shipped());
    let envelope = read(
        &server,
        args!({"statement": "UNWIND range(1, 5000) AS i RETURN i"}),
    );
    assert_eq!(envelope["rows"].as_array().unwrap().len(), 100);
    assert_eq!(envelope["truncated"], serde_json::json!(true));
    assert_eq!(
        envelope["rowCap"],
        serde_json::json!({"kept": 100, "total": 5000})
    );
}

#[test]
fn a_result_within_the_cap_carries_no_marker() {
    let server = capped_server(ResultCap::shipped());
    let envelope = read(
        &server,
        args!({"statement": "UNWIND range(1, 100) AS i RETURN i"}),
    );
    assert_eq!(envelope["rows"].as_array().unwrap().len(), 100);
    assert!(envelope.get("truncated").is_none());
    assert!(envelope.get("rowCap").is_none());
}

#[test]
fn the_cap_bounds_rendering_never_execution() {
    let server = capped_server(ResultCap::shipped());
    // An aggregate over the whole input is one row and unchanged.
    let count = read(
        &server,
        args!({"statement": "UNWIND range(1, 5000) AS i RETURN count(i) AS n"}),
    );
    assert_eq!(count["rows"], serde_json::json!([{"n": 5000}]));
    assert!(count.get("rowCap").is_none());
    // ORDER BY runs over every row: the kept rows are the first of the order.
    let ordered = read(
        &server,
        args!({"statement": "UNWIND range(1, 5000) AS i RETURN i ORDER BY i DESC"}),
    );
    assert_eq!(ordered["rows"][0], serde_json::json!({"i": 5000}));
    assert_eq!(ordered["rowCap"]["total"], serde_json::json!(5000));
}

#[test]
fn a_write_applies_in_full_when_its_return_rows_are_cut() {
    let server = capped_server(ResultCap::shipped());
    let written = call_json(
        &server,
        WRITE_CYPHER,
        args!({"statement": "UNWIND range(1, 300) AS i CREATE (n:Item {i: i}) RETURN n.i AS i"}),
    );
    assert_eq!(written["stats"]["nodes_created"], serde_json::json!(300));
    assert_eq!(written["rows"].as_array().unwrap().len(), 100);
    assert_eq!(
        written["rowCap"],
        serde_json::json!({"kept": 100, "total": 300})
    );
    let count = read(
        &server,
        args!({"statement": "MATCH (n:Item) RETURN count(n) AS n"}),
    );
    assert_eq!(count["rows"], serde_json::json!([{"n": 300}]));
}

#[test]
fn a_per_call_max_rows_only_lowers_the_server_cap() {
    let server = capped_server(ResultCap::shipped());
    let lower = read(
        &server,
        args!({"statement": "UNWIND range(1, 500) AS i RETURN i", "max_rows": 7}),
    );
    assert_eq!(lower["rows"].as_array().unwrap().len(), 7);
    assert_eq!(
        lower["rowCap"],
        serde_json::json!({"kept": 7, "total": 500})
    );
    let higher = read(
        &server,
        args!({"statement": "UNWIND range(1, 500) AS i RETURN i", "max_rows": 400}),
    );
    assert_eq!(higher["rows"].as_array().unwrap().len(), 100);
}

#[test]
fn a_bad_per_call_max_rows_is_a_tool_error() {
    let server = capped_server(ResultCap::shipped());
    for bad in [
        serde_json::json!(0),
        serde_json::json!(-3),
        serde_json::json!("ten"),
        serde_json::json!(1.5),
    ] {
        let error = product_tool_text(
            &call_tool(
                &server,
                READ_CYPHER,
                args!({"statement": "RETURN 1", "max_rows": bad}),
                None,
            )
            .unwrap_err(),
        );
        assert!(
            error.contains("\"max_rows\" must be a positive integer"),
            "{error}"
        );
    }
}

#[test]
fn an_unlimited_server_returns_every_row_and_a_call_may_still_lower_it() {
    let server = capped_server(ResultCap::unlimited());
    let all = read(
        &server,
        args!({"statement": "UNWIND range(1, 5000) AS i RETURN i"}),
    );
    assert_eq!(all["rows"].as_array().unwrap().len(), 5000);
    assert!(all.get("rowCap").is_none());
    let some = read(
        &server,
        args!({"statement": "UNWIND range(1, 5000) AS i RETURN i", "max_rows": 3}),
    );
    assert_eq!(some["rows"].as_array().unwrap().len(), 3);
}

#[test]
fn the_byte_budget_cuts_wide_rows_and_names_it() {
    let server = capped_server(ResultCap {
        max_rows: Some(100),
        max_bytes: Some(2_000),
    });
    let envelope = read(
        &server,
        args!({"statement": "UNWIND range(1, 100) AS i RETURN i, 'x' + toString(i) + reduce(s = '', k IN range(1, 40) | s + 'y') AS pad"}),
    );
    let kept = envelope["rows"].as_array().unwrap().len();
    assert!(kept > 0 && kept < 100, "kept {kept}");
    assert_eq!(envelope["rowCap"]["by"], serde_json::json!("bytes"));
    assert_eq!(envelope["rowCap"]["total"], serde_json::json!(100));
    assert_eq!(envelope["rowCap"]["kept"], serde_json::json!(kept));
}

#[test]
fn the_cypher_tools_advertise_max_rows_and_the_others_do_not() {
    let specs = tool_specs(&capped_server(ResultCap::shipped())).unwrap();
    let advertised: Vec<&str> = specs["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["inputSchema"]["properties"].get("max_rows").is_some())
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(advertised, vec!["write_cypher", "read_cypher"]);
}
