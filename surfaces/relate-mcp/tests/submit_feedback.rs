//! End-to-end coverage of the `submit_feedback` MCP tool: standing consent
//! gate, local validation/redaction policy, Mixpanel envelope (`surface: "mcp"`),
//! local receipt writing without leaking host paths, closed-set auto-enrichment
//! over stdio and real HTTP sockets, `--read-only` admission, and reserved-name
//! enforcement.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use relate::{Database, OpenMode, OpenOptions, PreviewFeature, PreviewFeatures};
use relate_auth::AuthConfig;
use relate_feedback::authorization::{FeedbackConsent, MAX_AUTHORIZATION_DAYS};
use relate_mcp::{serve_http_on, serve_stdio, McpServer, McpServerConfig, Transport};
use relate_test_support::loopback::spawn_capture_server;
use serde_json::{json, Value};

fn rpc(server: &McpServer, request: Value) -> Value {
    let reply = server
        .handle_message(&request.to_string())
        .expect("request gets a JSON-RPC reply");
    serde_json::from_str(&reply).expect("reply is valid JSON")
}

fn call_feedback(server: &McpServer, name: &str, arguments: Value) -> (bool, Value) {
    let resp = rpc(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }),
    );
    let is_error = resp["result"]["isError"].as_bool().expect("isError bool");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let parsed: Value = serde_json::from_str(text).expect("submit_feedback returns JSON");
    (is_error, parsed)
}

fn authorize_at(dir: &Path, endpoint: &str, at: DateTime<Utc>) {
    let mut consent = FeedbackConsent::default();
    consent.authorize(at, endpoint.to_string());
    consent.save(dir).unwrap();
}

fn authorize(dir: &Path, endpoint: &str) {
    authorize_at(dir, endpoint, Utc::now());
}

fn build_server(dir: &Path, read_only: bool, namespace: &str, transport: Transport) -> McpServer {
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            mode: if read_only {
                OpenMode::ReadOnly
            } else {
                OpenMode::default()
            },
            ..OpenOptions::default()
        },
    )
    .unwrap();
    McpServer::new(
        db,
        McpServerConfig {
            transport,
            auth: AuthConfig::None,
            read_only,
            namespace: namespace.to_string(),
            feedback_config_dir: Some(dir.to_path_buf()),
            ..McpServerConfig::default()
        },
    )
    .unwrap()
}

fn server_in(dir: &Path) -> McpServer {
    build_server(dir, false, "", Transport::Stdio)
}

fn read_only_server_in(dir: &Path) -> McpServer {
    build_server(dir, true, "", Transport::Stdio)
}

fn namespaced_server_in(dir: &Path, namespace: &str) -> McpServer {
    build_server(dir, false, namespace, Transport::Stdio)
}

fn http_server_in(dir: &Path, port: u16) -> McpServer {
    build_server(
        dir,
        false,
        "",
        Transport::Http {
            host: "127.0.0.1".to_string(),
            port,
        },
    )
}

fn receipt_lines(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("feedback-receipts.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn http_post_json(port: u16, user_agent: Option<&str>, body: &Value) -> Value {
    let payload = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ua_header = user_agent
        .map(|ua| format!("User-Agent: {ua}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{ua_header}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (_, response_body) = raw.split_once("\r\n\r\n").expect("HTTP response boundary");
    serde_json::from_str(response_body).expect("JSON-RPC response")
}

fn listed_tool_names(server: &McpServer) -> Vec<String> {
    let list = rpc(
        server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    );
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn call_feedback_raw(server: &McpServer, name: &str, arguments: Value) -> (bool, String) {
    let resp = rpc(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }),
    );
    let is_error = resp["result"]["isError"].as_bool().expect("isError bool");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text content")
        .to_string();
    (is_error, text)
}

#[test]
fn tools_list_advertises_submit_feedback_annotations_description_and_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let server = read_only_server_in(tmp.path());
    assert!(
        !listed_tool_names(&server)
            .iter()
            .any(|n| n == "submit_feedback"),
        "submit_feedback must be omitted without an active consent grant"
    );

    authorize(tmp.path(), "https://api.mixpanel.com/track");
    let list = rpc(
        &server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    );
    let tools = list["result"]["tools"].as_array().unwrap();
    let entry = tools
        .iter()
        .find(|t| t["name"] == "submit_feedback")
        .expect("submit_feedback must be listed under --read-only when a live grant exists");

    assert_eq!(entry["annotations"]["title"], json!("Submit Feedback"));
    assert_eq!(entry["annotations"]["readOnlyHint"], json!(false));
    assert_eq!(entry["annotations"]["destructiveHint"], json!(false));
    assert_eq!(entry["annotations"]["idempotentHint"], json!(false));
    assert_eq!(entry["annotations"]["openWorldHint"], json!(true));

    let desc = entry["description"].as_str().unwrap();
    assert!(desc.contains("approve"), "{desc}");
    assert!(desc.contains("relate feedback enable"), "{desc}");

    assert_eq!(
        entry["inputSchema"]["required"],
        json!(["expected", "observed"])
    );
    assert_eq!(
        entry["inputSchema"]["properties"]["category"]["enum"],
        json!([
            "friction",
            "unclear_error",
            "unexpected_behavior",
            "missing_capability"
        ])
    );
}

#[test]
fn consent_gate_hides_and_refuses_missing_corrupt_declined_and_expired_grants() {
    let (sink, port) = spawn_capture_server("200 OK", "1");
    let endpoint = format!("http://127.0.0.1:{port}/track");
    let sample_args = json!({"expected": "a clear message", "observed": "a vague message"});

    let assert_hidden_and_refused = |dir: &Path, label: &str| {
        let server = server_in(dir);
        let names = listed_tool_names(&server);
        assert!(
            !names.iter().any(|n| n == "submit_feedback"),
            "{label}: submit_feedback must be hidden from tools/list: {names:?}"
        );
        let (is_error, text) = call_feedback_raw(&server, "submit_feedback", sample_args.clone());
        assert!(is_error, "{label}: expected isError");
        assert_eq!(text, "unknown tool 'submit_feedback'", "{label}");
        assert!(
            !dir.join("feedback-receipts.jsonl").exists(),
            "{label}: refused call must not write a receipt"
        );
    };

    let missing_dir = tempfile::tempdir().unwrap();
    assert_hidden_and_refused(missing_dir.path(), "missing");

    let corrupt_dir = tempfile::tempdir().unwrap();
    fs::write(corrupt_dir.path().join("config.json"), "{ not json").unwrap();
    assert_hidden_and_refused(corrupt_dir.path(), "corrupt");

    let declined_dir = tempfile::tempdir().unwrap();
    FeedbackConsent::Declined.save(declined_dir.path()).unwrap();
    assert_hidden_and_refused(declined_dir.path(), "declined");

    let expired_dir = tempfile::tempdir().unwrap();
    authorize_at(
        expired_dir.path(),
        &endpoint,
        Utc::now() - ChronoDuration::days(MAX_AUTHORIZATION_DAYS + 1),
    );
    assert_hidden_and_refused(expired_dir.path(), "expired");

    assert_eq!(sink.bodies().len(), 0);
}

#[test]
fn consent_grant_enable_and_disable_take_effect_live_without_restart() {
    let (sink, port) = spawn_capture_server("200 OK", "1");
    let endpoint = format!("http://127.0.0.1:{port}/track");
    let dir = tempfile::tempdir().unwrap();
    let server = server_in(dir.path());
    let sample_args = json!({"expected": "a clear message", "observed": "a vague message"});

    assert!(!listed_tool_names(&server)
        .iter()
        .any(|n| n == "submit_feedback"));
    let (is_error, text) = call_feedback_raw(&server, "submit_feedback", sample_args.clone());
    assert!(is_error);
    assert_eq!(text, "unknown tool 'submit_feedback'");

    // Grant feedback live while the server is running.
    authorize(dir.path(), &endpoint);
    assert!(listed_tool_names(&server)
        .iter()
        .any(|n| n == "submit_feedback"));
    let (is_error, doc) = call_feedback(&server, "submit_feedback", sample_args.clone());
    assert!(!is_error, "{doc}");
    assert_eq!(doc["outcome"], json!("sent"));
    assert_eq!(sink.bodies().len(), 1);

    // Revoke feedback live (`relate feedback disable` persists Unset).
    FeedbackConsent::Unset.save(dir.path()).unwrap();
    assert!(!listed_tool_names(&server)
        .iter()
        .any(|n| n == "submit_feedback"));
    let (is_error, text) = call_feedback_raw(&server, "submit_feedback", sample_args);
    assert!(is_error);
    assert_eq!(text, "unknown tool 'submit_feedback'");
    assert_eq!(sink.bodies().len(), 1);
}

#[test]
fn redaction_and_validation_reject_locally_before_any_send() {
    let (sink, port) = spawn_capture_server("200 OK", "1");
    let endpoint = format!("http://127.0.0.1:{port}/track");
    let dir = tempfile::tempdir().unwrap();
    authorize(dir.path(), &endpoint);
    let server = server_in(dir.path());

    let over_long = "x".repeat(relate_feedback::report::MAX_TEXT_BYTES + 1);
    for (args, expected_reason, expected_detector) in [
        (
            json!({"expected": "clean", "observed": "contact dev@example.com"}),
            "policy_violation",
            "email",
        ),
        (
            json!({"expected": "clean", "observed": "token=abc123"}),
            "policy_violation",
            "secret",
        ),
        (
            json!({"expected": "clean", "observed": "read /etc/passwd"}),
            "policy_violation",
            "file_path",
        ),
        (
            json!({"expected": "clean", "observed": "MATCH (n:Person) RETURN n"}),
            "policy_violation",
            "cypher",
        ),
        (
            json!({"expected": over_long, "observed": "short"}),
            "invalid_input",
            "too_long",
        ),
        (
            json!({"category": "bogus", "expected": "clean", "observed": "short"}),
            "invalid_input",
            "invalid_input",
        ),
    ] {
        let (is_error, doc) = call_feedback(&server, "submit_feedback", args);
        assert!(is_error, "{doc}");
        assert_eq!(doc["outcome"], json!("rejected"), "{doc}");
        assert_eq!(doc["reason"], json!(expected_reason), "{doc}");
        assert_eq!(
            doc["violations"][0]["detector"],
            json!(expected_detector),
            "{doc}"
        );
        assert!(doc["receipt_path"].is_null());
    }

    assert_eq!(sink.bodies().len(), 0);
    let receipts = receipt_lines(dir.path());
    assert_eq!(receipts.len(), 6);
    assert!(receipts.iter().all(|line| line["payload"].is_null()));
}

#[test]
fn stdio_authorized_send_auto_enriches_and_hides_receipt_path() {
    let (sink, port) = spawn_capture_server("200 OK", "1");
    let endpoint = format!("http://127.0.0.1:{port}/track");
    let dir = tempfile::tempdir().unwrap();
    authorize(dir.path(), &endpoint);
    let server = read_only_server_in(dir.path());

    let session_input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"Claude Code","version":"1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"MATCH (n RETURN n"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"submit_feedback","arguments":{"expected":"bad args"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"submit_feedback","arguments":{"category":"unclear_error","expected":"syntax error to mention closing parenthesis","observed":"the error message omitted the expected token","model":"claude-opus-5-5"}}}"#,
        "\n"
    );
    let mut output = Vec::new();
    serve_stdio(&server, session_input.as_bytes(), &mut output).unwrap();
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[1]["result"]["isError"], json!(true));
    assert_eq!(lines[2]["result"]["isError"], json!(true));
    assert_eq!(lines[3]["result"]["isError"], json!(false));

    let doc: Value =
        serde_json::from_str(lines[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(doc["outcome"], json!("sent"));
    assert_eq!(doc["reason"], json!("sent"));
    assert_eq!(doc["report_id"], doc["request_id"]);
    assert!(doc["receipt_path"].is_null());
    assert_eq!(doc["payload"]["surface"], json!("mcp"));
    assert_eq!(doc["payload"]["invoker"], json!("agent"));
    assert_eq!(doc["payload"]["command_id"], json!("read_cypher"));
    assert_eq!(doc["payload"]["error_code"], json!("validation_error"));
    assert_eq!(doc["payload"]["agent"]["harness"], json!("claude-code"));
    assert_eq!(doc["payload"]["agent"]["model"], json!("claude-opus-5-5"));

    let bodies = sink.bodies();
    assert_eq!(bodies.len(), 1);
    let batch: Value = serde_json::from_str(&bodies[0]).unwrap();
    let event = &batch[0];
    assert_eq!(event["event"], json!("RELATE-CLI_AGENT_FEEDBACK"));
    assert_eq!(event["properties"]["surface"], json!("mcp"));
    assert_eq!(event["properties"]["invoker"], json!("agent"));
    assert_eq!(event["properties"]["command_id"], json!("read_cypher"));
    assert_eq!(event["properties"]["error_code"], json!("validation_error"));
    assert_eq!(event["properties"]["agent_harness"], json!("claude-code"));
    assert_eq!(event["properties"]["agent_model"], json!("claude-opus-5-5"));

    let receipts = receipt_lines(dir.path());
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["payload"]["surface"], json!("mcp"));
    assert_eq!(receipts[0]["payload"]["command_id"], json!("read_cypher"));
}

#[test]
fn http_transport_enriches_harness_from_user_agent_and_hides_unknown_clients() {
    let (sink, sink_port) = spawn_capture_server("200 OK", "1");
    let endpoint = format!("http://127.0.0.1:{sink_port}/track");
    let dir = tempfile::tempdir().unwrap();
    authorize(dir.path(), &endpoint);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mcp_port = listener.local_addr().unwrap().port();
    let server = http_server_in(dir.path(), mcp_port);
    thread::spawn(move || {
        serve_http_on(server, listener).expect("serve_http_on runs until the listener closes");
    });

    let init = http_post_json(
        mcp_port,
        Some("Claude-Code/1.0"),
        &json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "Claude Code", "version": "1.0"}
            },
        }),
    );
    assert!(init["result"]["serverInfo"].is_object());

    let fail = http_post_json(
        mcp_port,
        Some("Cursor/0.49.0 (Macintosh)"),
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "read_cypher", "arguments": {"statement": "CREATE (n)"}},
        }),
    );
    assert_eq!(fail["result"]["isError"], json!(true));

    let sent = http_post_json(
        mcp_port,
        Some("Cursor/0.49.0 (Macintosh)"),
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "submit_feedback",
                "arguments": {
                    "expected": "read guard wording to name read_cypher",
                    "observed": "it said read-query instead",
                    "tool": "read_cypher",
                    "error_code": "read_only"
                }
            },
        }),
    );
    assert_eq!(sent["result"]["isError"], json!(false), "{sent}");
    let doc: Value =
        serde_json::from_str(sent["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(doc["payload"]["surface"], json!("mcp"));
    assert_eq!(doc["payload"]["command_id"], json!("read_cypher"));
    assert_eq!(doc["payload"]["error_code"], json!("read_only"));
    assert_eq!(doc["payload"]["agent"]["harness"], json!("cursor"));

    let private_sent = http_post_json(
        mcp_port,
        Some("acme-internal-bot/3.1"),
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "submit_feedback",
                "arguments": {
                    "expected": "get_info to report store status",
                    "observed": "it omitted a field"
                }
            },
        }),
    );
    assert_eq!(private_sent["result"]["isError"], json!(false));
    let private_doc: Value = serde_json::from_str(
        private_sent["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(
        private_doc["payload"].get("agent").is_none(),
        "{private_doc}"
    );
    assert!(
        private_doc["payload"].get("command_id").is_none(),
        "stateless HTTP must not leak another request's failure: {private_doc}"
    );
    assert_eq!(sink.bodies().len(), 2);
}

#[test]
fn namespaced_tool_and_dropped_fields_follow_closed_allow_lists() {
    let (sink, port) = spawn_capture_server("200 OK", "1");
    let endpoint = format!("http://127.0.0.1:{port}/track");
    let dir = tempfile::tempdir().unwrap();
    authorize(dir.path(), &endpoint);
    let server = namespaced_server_in(dir.path(), "prod");

    let (is_error, doc) = call_feedback(
        &server,
        "prod-submit_feedback",
        json!({
            "expected": "schema sampling to infer type",
            "observed": "it stayed empty",
            "tool": "prod-get_schema",
            "error_code": "not_a_known_code",
            "model": "Private-Model"
        }),
    );
    assert!(!is_error, "{doc}");
    assert_eq!(doc["payload"]["command_id"], json!("get_schema"));
    assert!(doc["payload"].get("error_code").is_none());
    assert_eq!(doc["dropped_fields"], json!(["error_code", "agent.model"]));

    let (is_error, doc) = call_feedback(
        &server,
        "prod-submit_feedback",
        json!({
            "expected": "self-report tool name excluded",
            "observed": "still clean",
            "tool": "submit_feedback"
        }),
    );
    assert!(!is_error, "{doc}");
    assert!(doc["payload"].get("command_id").is_none());
    assert_eq!(doc["dropped_fields"], json!(["command_id"]));
    assert_eq!(sink.bodies().len(), 2);
}

#[test]
fn network_and_endpoint_failures_surface_as_is_error_outcomes() {
    let (bad_sink, bad_port) = spawn_capture_server("400 Bad Request", "");
    let bad_endpoint = format!("http://127.0.0.1:{bad_port}/track");
    let dir = tempfile::tempdir().unwrap();
    authorize(dir.path(), &bad_endpoint);
    let server = server_in(dir.path());

    let (is_error, doc) = call_feedback(
        &server,
        "submit_feedback",
        json!({"expected": "a", "observed": "b"}),
    );
    assert!(is_error);
    assert_eq!(doc["outcome"], json!("rejected"));
    assert_eq!(doc["reason"], json!("server_rejected"));

    drop(bad_sink);
    let (is_error, doc) = call_feedback(
        &server,
        "submit_feedback",
        json!({"expected": "a", "observed": "b"}),
    );
    assert!(is_error);
    assert_eq!(doc["outcome"], json!("failed"));
    assert_eq!(doc["reason"], json!("unreachable"));

    let unapproved_dir = tempfile::tempdir().unwrap();
    authorize(unapproved_dir.path(), "https://evil.example/track");
    let unapproved_server = server_in(unapproved_dir.path());
    let (is_error, doc) = call_feedback(
        &unapproved_server,
        "submit_feedback",
        json!({"expected": "a", "observed": "b"}),
    );
    assert!(is_error);
    assert_eq!(doc["outcome"], json!("failed"));
    assert_eq!(doc["reason"], json!("not_configured"));
}

#[test]
fn submit_feedback_name_is_reserved_against_ontology_tools() {
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            preview: PreviewFeatures::none()
                .with_feature(PreviewFeature::Ontology)
                .with_feature(PreviewFeature::OntologyTools),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let doc = json!({
        "schema": "https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json",
        "id": "test_reserved",
        "version": "1",
        "extensions": {
            "tools": {
                "submit_feedback": {
                    "type": "CANONICAL_READ_QUERY",
                    "name": "Collide",
                    "description": "Must be rejected",
                    "query": "RETURN 1 AS n"
                }
            }
        }
    })
    .to_string();
    let err = db
        .connect()
        .unwrap()
        .query_with_params(
            "CALL db.ontology.set($doc)",
            [("doc".to_string(), relate::Value::String(doc.into()))]
                .into_iter()
                .collect(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("submit_feedback"),
        "reserved name collision must be rejected: {err}"
    );
}
