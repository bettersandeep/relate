//! Cap-boundary table for the MCP surface: each declared input cap at
//! exactly `N` (accepted) and `N + 1` (refused with the cap's typed
//! refusal). A row names the typed refusal ([`Kind`]: the JSON-RPC code, the
//! [`ToolError`] variant or the HTTP status), never its text, and, where the
//! current behaviour is not the target one, a `KnownGap` that pins the
//! current behaviour and fails the moment it reaches the target. The rule
//! and the ticket-id check are `relate_test_support::cap_table`; adding a
//! row is described in `docs/testing/cap-boundary.md`.

use std::net::TcpListener;

use relate::{Database, OpenOptions, PreviewFeature, PreviewFeatures};
use relate_auth::AuthConfig;
use relate_serve::DEFAULT_MAX_BODY_BYTES;
use relate_test_support::cap_table::{assert_table_well_formed, judge, Expectation};
use relate_test_support::loopback::{exchange, post};
use serde_json::{json, Map, Value as Json};

use crate::http::serve_http_on;
use crate::server::{McpServer, McpServerConfig};
use crate::tools::{Limits, ToolError, Tools, BATCH_CYPHER, READ_CYPHER, WRITE_CYPHER};
use relate_wire::mcp::PARSE_ERROR;

/// The most open containers (the envelope object included) serde_json
/// accepts in one request line: its recursion limit of 128 refuses the
/// 128th open container, so 127 are accepted and 128 refused.
const JSON_DEPTH_LIMIT: usize = 127;

/// The typed refusal a probe observed (the variant, never its text).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The cap admitted the input.
    Accepted,
    /// A JSON-RPC error envelope with this code.
    Rpc(i64),
    /// [`ToolError::StatementTooLarge`].
    StatementTooLarge,
    /// [`ToolError::TooManyRows`].
    TooManyRows,
    /// [`ToolError::TooManyStatements`].
    TooManyStatements,
    /// [`ToolError::InvalidParams`].
    InvalidParams,
    /// An HTTP status other than 200.
    Http(u16),
}

fn tool_kind<T>(result: Result<T, ToolError>) -> Kind {
    match result {
        Ok(_) => Kind::Accepted,
        Err(ToolError::StatementTooLarge { .. }) => Kind::StatementTooLarge,
        Err(ToolError::TooManyRows { .. }) => Kind::TooManyRows,
        Err(ToolError::TooManyStatements { .. }) => Kind::TooManyStatements,
        Err(ToolError::InvalidParams { .. }) => Kind::InvalidParams,
        Err(other) => panic!("a cap probe met an unrelated refusal: {other:?}"),
    }
}

struct Row {
    cap: &'static str,
    n: usize,
    probe: fn(usize) -> Kind,
    /// The refusal at `n + 1`: the target, or a known gap.
    expectation: Expectation<Kind>,
}

/// A request line with exactly `depth` open containers: the root object,
/// then `depth - 1` nested lists, the outermost being `params` (`ping`
/// ignores its params).
fn ping_with_depth(depth: usize) -> String {
    let lists = depth - 1;
    format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{}1{}}}"#,
        "[".repeat(lists),
        "]".repeat(lists)
    )
}

/// A server over a fresh in-memory store, the one setup every probe shares;
/// the ambient preview opt-in must be unset so no probe sees a gate open.
fn server_over(db: Database, config: McpServerConfig) -> McpServer {
    relate::test_opts::assert_preview_unset();
    McpServer::new(db, config).unwrap()
}

fn json_depth(depth: usize) -> Kind {
    let server = server_over(
        Database::open(":memory:").unwrap(),
        McpServerConfig::default(),
    );
    let line = server
        .handle_message(&ping_with_depth(depth))
        .expect("a request line is answered");
    let response: Json = serde_json::from_str(&line).unwrap();
    match response["error"]["code"].as_i64() {
        Some(code) => Kind::Rpc(code),
        None => {
            assert_eq!(response["result"], json!({}), "ping answers {{}}");
            Kind::Accepted
        }
    }
}

/// A store with one connection for the tool-level caps, run under `limits`.
fn run_tool(limits: Limits, name: &str, arguments: &Map<String, Json>) -> Kind {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    tool_kind(Tools::new(&mut conn, limits).call(name, arguments))
}

/// A statement of exactly `bytes` bytes (a trailing comment pads it).
fn statement_of_bytes(bytes: usize) -> String {
    let head = "RETURN 1 AS x /*";
    let tail = "*/";
    format!(
        "{head}{}{tail}",
        "p".repeat(bytes - head.len() - tail.len())
    )
}

/// The statement cap, at a small `max_statement_bytes` so the boundary row
/// executes the accepted statement end to end; the shipped 8 MiB figure is
/// pinned by `the_shipped_limits_are_the_kit_numbers`.
const STATEMENT_CAP: usize = 64;

fn statement_bytes(bytes: usize) -> Kind {
    let limits = Limits {
        max_statement_bytes: STATEMENT_CAP as u64,
        ..Limits::shipped()
    };
    run_tool(
        limits,
        READ_CYPHER,
        args!({"statement": statement_of_bytes(bytes)}),
    )
}

fn rows_per_call(count: usize) -> Kind {
    let rows: Vec<Json> = (0..count).map(|id| json!({"id": id})).collect();
    run_tool(
        Limits::shipped(),
        WRITE_CYPHER,
        args!({
            "statement": "UNWIND $rows AS row CREATE (:N {id: row.id})",
            "parameters": {"rows": rows},
        }),
    )
}

fn statements_per_call(count: usize) -> Kind {
    let statements: Vec<Json> = (0..count)
        .map(|_| json!({"statement": "CREATE (:N)"}))
        .collect();
    run_tool(
        Limits::shipped(),
        BATCH_CYPHER,
        args!({"statements": statements}),
    )
}

fn search_query_bytes(bytes: usize) -> Kind {
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            preview: PreviewFeatures::none()
                .with_feature(PreviewFeature::Ontology)
                .with_feature(PreviewFeature::OntologyTools),
            ..Default::default()
        },
    )
    .unwrap();
    let server = server_over(
        db,
        McpServerConfig {
            ontology_tools: Some(crate::OntologyToolsMode::Search),
            ..McpServerConfig::default()
        },
    );
    tool_kind(crate::product::call_tool(
        &server,
        "search_tools",
        args!({"query": "a".repeat(bytes)}),
        None,
    ))
}

/// A `ping` request whose HTTP body is exactly `bytes` long (trailing JSON
/// whitespace pads it), over a real loopback socket.
fn http_body_bytes(bytes: usize) -> Kind {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = server_over(
        Database::open(":memory:").unwrap(),
        McpServerConfig {
            auth: AuthConfig::None,
            ..McpServerConfig::default()
        },
    );
    std::thread::spawn(move || serve_http_on(server, listener).expect("serve_http_on starts"));
    let json = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let body = format!("{json}{}", " ".repeat(bytes - json.len()));
    assert_eq!(body.len(), bytes);
    let (status, _) = exchange(port, post("/mcp", &body, None).as_bytes());
    match status {
        200 => Kind::Accepted,
        other => Kind::Http(other),
    }
}

fn rows() -> Vec<Row> {
    vec![
        Row {
            cap: "request JSON nesting depth (serde_json recursion limit)",
            n: JSON_DEPTH_LIMIT,
            probe: json_depth,
            expectation: Expectation::Target(Kind::Rpc(PARSE_ERROR)),
        },
        Row {
            cap: "tool call statement bytes (Limits::max_statement_bytes)",
            n: STATEMENT_CAP,
            probe: statement_bytes,
            expectation: Expectation::Target(Kind::StatementTooLarge),
        },
        Row {
            cap: "write_cypher rows per call (MAX_ROWS_PER_STATEMENT)",
            n: relate_wire::MAX_ROWS_PER_STATEMENT,
            probe: rows_per_call,
            expectation: Expectation::Target(Kind::TooManyRows),
        },
        Row {
            cap: "batch_cypher statements per call (MAX_STATEMENTS)",
            n: relate_wire::MAX_STATEMENTS,
            probe: statements_per_call,
            expectation: Expectation::Target(Kind::TooManyStatements),
        },
        Row {
            cap: "search_tools query bytes (MAX_SEARCH_QUERY_BYTES)",
            n: crate::product::MAX_SEARCH_QUERY_BYTES,
            probe: search_query_bytes,
            expectation: Expectation::Target(Kind::InvalidParams),
        },
        Row {
            cap: "HTTP request body bytes (DEFAULT_MAX_BODY_BYTES)",
            n: DEFAULT_MAX_BODY_BYTES,
            probe: http_body_bytes,
            expectation: Expectation::Target(Kind::Http(413)),
        },
    ]
}

#[test]
fn every_mcp_cap_is_exact_at_n_and_refused_at_n_plus_1() {
    for row in rows() {
        let at_n = (row.probe)(row.n);
        assert_eq!(at_n, Kind::Accepted, "cap `{}` at N = {}", row.cap, row.n);
        let over = (row.probe)(row.n + 1);
        judge(row.cap, &row.expectation, |expect| *expect == over);
    }
}

#[test]
fn the_mcp_cap_table_is_well_formed() {
    let rows = rows();
    assert_table_well_formed(rows.iter().map(|r| (r.cap, &r.expectation)));
}
