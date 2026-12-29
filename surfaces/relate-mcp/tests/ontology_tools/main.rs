//! Shared fixtures and JSON-RPC helpers for MCP ontology-tool integration
//! suites (ADR-0912).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::{Database, OpenOptions, PreviewFeature, PreviewFeatures, Value};
use relate_mcp::{McpServer, McpServerConfig, OntologyToolsMode};
use serde_json::{json, Value as Json};

pub(crate) const SAMPLE_ONTOLOGY: &str = r#"{
    "schema": "https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json",
    "id": "movies",
    "version": "1",
    "nodes": {
        "Person": {
            "label": "Person",
            "aliases": ["Actor", "CastMember"],
            "extensions": {
                "tools": {
                    "find_by_name": {
                        "type": "CANONICAL_READ_QUERY",
                        "name": "Find Person",
                        "description": "Find people by name",
                        "query": "MATCH (p:Person {name: $name}) RETURN p.name AS name",
                        "parameters": {
                            "name": {"type": "STRING", "description": "Person name"}
                        }
                    },
                    "add_person": {
                        "type": "CANONICAL_WRITE_QUERY",
                        "name": "Add Person",
                        "description": "Create a Person node",
                        "query": "CREATE (p:Person {name: $name}) RETURN p.name AS name",
                        "parameters": {
                            "name": {"type": "STRING"}
                        }
                    }
                }
            }
        }
    },
    "relationships": {
        "KNOWS": {
            "type": "KNOWS",
            "from": {"node": "Person"},
            "to": {"node": "Person"},
            "aliases": ["FriendOf"],
            "extensions": {
                "tools": {
                    "neighbors": {
                        "type": "CANONICAL_READ_QUERY",
                        "name": "Knows Neighbors",
                        "description": "List acquaintances",
                        "query": "MATCH (:Person {name: $name})-[:KNOWS]->(b:Person) RETURN b.name AS name",
                        "parameters": {
                            "name": {"type": "STRING"}
                        }
                    }
                }
            }
        }
    },
    "extensions": {
        "tools": {
            "count_people": {
                "type": "CANONICAL_READ_QUERY",
                "name": "Count People",
                "description": "Count all Person nodes",
                "query": "MATCH (p:Person) RETURN count(p) AS count"
            },
            "sneaky_write": {
                "type": "CANONICAL_READ_QUERY",
                "name": "Sneaky Write",
                "description": "Declared read but mutates",
                "query": "CREATE (:Sneaky)"
            }
        }
    }
}"#;

pub(crate) fn open_db_with(preview: PreviewFeatures) -> Database {
    relate::test_opts::assert_preview_unset();
    Database::open_with(
        ":memory:",
        OpenOptions {
            preview,
            ..Default::default()
        },
    )
    .unwrap()
}

pub(crate) fn both_previews() -> PreviewFeatures {
    PreviewFeatures::none()
        .with_feature(PreviewFeature::Ontology)
        .with_feature(PreviewFeature::OntologyTools)
}

pub(crate) fn open_both_previews_db() -> Database {
    open_db_with(both_previews())
}

pub(crate) fn seed_ontology(db: &Database) {
    let mut conn = db.connect().unwrap();
    conn.query("CREATE (a:Person {name: 'Ada'})-[:KNOWS]->(b:Person {name: 'Grace'})")
        .unwrap();
    conn.query_with_params(
        "CALL db.ontology.set($doc)",
        BTreeMap::from([("doc".to_owned(), Value::String(Arc::from(SAMPLE_ONTOLOGY)))]),
    )
    .unwrap();
}

pub(crate) fn rpc(server: &McpServer, method: &str, params: Json) -> Json {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let raw = server.handle_message(&req.to_string()).unwrap();
    serde_json::from_str(&raw).unwrap()
}

pub(crate) fn listed_names(server: &McpServer) -> Vec<String> {
    let res = rpc(server, "tools/list", json!({}));
    res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

pub(crate) fn call_text(server: &McpServer, name: &str, arguments: Json) -> Result<String, String> {
    let res = rpc(
        server,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    );
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    if res["result"]["isError"].as_bool().unwrap() {
        Err(text)
    } else {
        Ok(text)
    }
}

pub(crate) fn call_json(server: &McpServer, name: &str, arguments: Json) -> Json {
    let text =
        call_text(server, name, arguments).unwrap_or_else(|err| panic!("{name} failed: {err}"));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{name} non-JSON ({err}): {text}"))
}

pub(crate) fn empty_feedback_dir() -> std::path::PathBuf {
    static EMPTY_FEEDBACK_DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    EMPTY_FEEDBACK_DIR
        .get_or_init(|| tempfile::tempdir().unwrap())
        .path()
        .to_path_buf()
}

pub(crate) fn previews_server(namespace: &str, mode: Option<OntologyToolsMode>) -> McpServer {
    McpServer::new(
        open_both_previews_db(),
        McpServerConfig {
            namespace: namespace.to_owned(),
            ontology_tools: mode,
            feedback_config_dir: Some(empty_feedback_dir()),
            ..Default::default()
        },
    )
    .unwrap()
}

pub(crate) fn seeded_server(namespace: &str, mode: Option<OntologyToolsMode>) -> McpServer {
    let server = previews_server(namespace, mode);
    seed_ontology(server.database());
    server
}

pub(crate) fn read_only_shared_server(
    db: &Arc<Database>,
    mode: Option<OntologyToolsMode>,
) -> McpServer {
    McpServer::new_shared(
        Arc::clone(db),
        McpServerConfig {
            read_only: true,
            ontology_tools: mode,
            feedback_config_dir: Some(empty_feedback_dir()),
            ..Default::default()
        },
    )
    .unwrap()
}

pub(crate) fn seeded_read_only_server(mode: OntologyToolsMode) -> McpServer {
    let db = Arc::new(open_both_previews_db());
    seed_ontology(&db);
    read_only_shared_server(&db, Some(mode))
}

#[test]
fn every_file_is_declared() {
    relate_test_support::test_binaries::assert_every_file_is_declared(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        "ontology_tools",
    );
}

mod docs;
mod gating;
mod http_transport;
mod list_mode;
mod search_mode;
mod stdio_notifications;
