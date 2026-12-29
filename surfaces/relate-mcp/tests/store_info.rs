//! End-to-end coverage of `get_info` and the `relate://info` MCP resource
//! across `relate.yaml` `mcp.store_info` gating, store layouts, snapshot
//! codecs, live counts/catalog, preview features, configured bounds, and
//! HTTP/protocol error paths.

#![forbid(unsafe_code)]

use std::time::Duration;

use relate::{
    Database, OpenMode, OpenOptions, PreviewFeature, PreviewFeatures, SnapshotCodecKind,
    StoreInfoReport, TimeoutPolicy,
};
use relate_auth::AuthConfig;
use relate_mcp::{handle_http, McpServer, McpServerConfig, ResultCap};
use relate_test_support::uri;
use serde_json::{json, Value};

fn rpc(server: &McpServer, request: Value) -> Value {
    let reply = server
        .handle_message(&request.to_string())
        .expect("request gets a JSON-RPC reply");
    serde_json::from_str(&reply).expect("reply is valid JSON")
}

fn enabled_config() -> McpServerConfig {
    McpServerConfig {
        store_info: Some(true),
        ..McpServerConfig::default()
    }
}

fn call_get_info(server: &McpServer, name: &str) -> Value {
    let resp = rpc(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": {}},
        }),
    );
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).expect("get_info returns JSON")
}

fn read_info_resource(server: &McpServer) -> Value {
    let resp = rpc(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {"uri": "relate://info"},
        }),
    );
    assert!(resp.get("error").is_none(), "{resp}");
    let contents = resp["result"]["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["uri"], json!("relate://info"));
    assert_eq!(contents[0]["mimeType"], json!("application/json"));
    serde_json::from_str(contents[0]["text"].as_str().unwrap()).expect("resource text is JSON")
}

fn assert_store_info_hidden(server: &McpServer) {
    let init = rpc(
        server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    );
    assert!(init["result"]["capabilities"].get("resources").is_none());

    let tools = rpc(
        server,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"get_info"), "{names:?}");

    let tool_call = rpc(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "get_info", "arguments": {}},
        }),
    );
    assert_eq!(tool_call["result"]["isError"], json!(true));
    assert_eq!(
        tool_call["result"]["content"][0]["text"],
        json!("unknown tool 'get_info'")
    );

    let resources = rpc(
        server,
        json!({"jsonrpc": "2.0", "id": 4, "method": "resources/list", "params": {}}),
    );
    assert_eq!(resources["result"]["resources"], json!([]));

    let read = rpc(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "resources/read",
            "params": {"uri": "relate://info"},
        }),
    );
    assert_eq!(read["error"]["code"], json!(-32002));
    assert!(read["error"]["message"]
        .as_str()
        .unwrap()
        .contains("relate://info"));
}

#[test]
fn disabled_by_default_and_gated_by_relate_yaml() {
    relate::test_opts::assert_preview_unset();

    // In-memory store defaults to disabled.
    let mem = McpServer::new(
        Database::open(":memory:").unwrap(),
        McpServerConfig::default(),
    )
    .unwrap();
    assert_store_info_hidden(&mem);

    // Persistent directory without relate.yaml defaults to disabled.
    let dir = tempfile::tempdir().unwrap();
    let plain_path = dir.path().join("plain");
    let plain_db = Database::open(uri(&plain_path)).unwrap();
    assert!(!plain_db.mcp_store_info_enabled());
    let plain = McpServer::new(plain_db, McpServerConfig::default()).unwrap();
    assert_store_info_hidden(&plain);

    // Persistent directory with relate.yaml `mcp.store_info: false` stays disabled.
    let false_path = dir.path().join("false_cfg");
    std::fs::create_dir_all(&false_path).unwrap();
    std::fs::write(
        false_path.join("relate.yaml"),
        "version: 1\nmcp:\n  store_info: false\n",
    )
    .unwrap();
    let false_db = Database::open(uri(&false_path)).unwrap();
    assert!(!false_db.mcp_store_info_enabled());
    let false_server = McpServer::new(false_db, McpServerConfig::default()).unwrap();
    assert_store_info_hidden(&false_server);

    // Persistent directory with relate.yaml `mcp.store_info: true` enables both tool and resource.
    let true_path = dir.path().join("true_cfg");
    std::fs::create_dir_all(&true_path).unwrap();
    std::fs::write(
        true_path.join("relate.yaml"),
        "version: 1\nmcp:\n  store_info: true\n",
    )
    .unwrap();
    let true_db = Database::open(uri(&true_path)).unwrap();
    assert!(true_db.mcp_store_info_enabled());
    let true_server = McpServer::new(true_db, McpServerConfig::default()).unwrap();
    let init = rpc(
        &true_server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    );
    assert!(init["result"]["capabilities"]["resources"].is_object());
    let tools = rpc(
        &true_server,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["write_cypher", "read_cypher", "get_schema", "get_info"]
    );
    assert_eq!(
        call_get_info(&true_server, "get_info"),
        read_info_resource(&true_server)
    );
    drop(true_server);

    // Embedder override `store_info: Some(false)` overrides relate.yaml `true`.
    let override_db = Database::open(uri(&true_path)).unwrap();
    assert!(override_db.mcp_store_info_enabled());
    let overridden = McpServer::new(
        override_db,
        McpServerConfig {
            store_info: Some(false),
            ..McpServerConfig::default()
        },
    )
    .unwrap();
    assert_store_info_hidden(&overridden);
}

#[test]
fn memory_store_reports_live_counts_catalog_and_default_bounds() {
    relate::test_opts::assert_preview_unset();
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    conn.query("CREATE INDEX person_name FOR (n:Person) ON (n.name)")
        .unwrap();
    conn.query("CREATE CONSTRAINT person_id_unique FOR (n:Person) REQUIRE n.id IS UNIQUE")
        .unwrap();
    conn.query("CREATE (:Person {id: 1, name: 'Ada'})-[:KNOWS]->(:Person {id: 2, name: 'Bob'})")
        .unwrap();
    conn.query("CREATE (:Tmp) WITH 1 AS x MATCH (t:Tmp) DELETE t")
        .unwrap();
    drop(conn);

    let server = McpServer::new(db, enabled_config()).unwrap();

    let tool_info = call_get_info(&server, "get_info");
    let resource_info = read_info_resource(&server);
    assert_eq!(tool_info, resource_info);

    assert_eq!(tool_info["layout"], json!("memory"));
    assert_eq!(tool_info["superblock_version"], Value::Null);
    assert_eq!(tool_info["codec"], Value::Null);
    assert_eq!(tool_info["format_version"], Value::Null);
    assert_eq!(tool_info["checkpoint_lsn"], Value::Null);
    assert_eq!(tool_info["commit_ts"], Value::Null);
    assert_eq!(tool_info["total_bytes"], Value::Null);
    assert_eq!(tool_info["wal_segments"], Value::Null);
    assert_eq!(tool_info["node_count"], json!(2));
    assert_eq!(tool_info["rel_count"], json!(1));
    assert_eq!(
        tool_info["indexes"],
        json!([
            {"name": "person_id_unique", "label": "Person", "property": "id", "type": "RANGE"},
            {"name": "person_name", "label": "Person", "property": "name", "type": "RANGE"},
        ])
    );
    assert_eq!(
        tool_info["constraints"],
        json!([
            {
                "name": "person_id_unique",
                "kind": "unique",
                "label": "Person",
                "relationship": false,
                "properties": ["id"],
                "property_type": null,
                "enforced_label": null,
            }
        ])
    );
    assert_eq!(tool_info["preview_features"], json!([]));
    assert_eq!(
        tool_info["bounds"],
        json!({
            "read_only": false,
            "safe_mode": false,
            "max_rows": 100,
            "max_output_bytes": 65536,
            "statement_timeout_secs": 30.0,
            "statement_timeout_max_secs": null,
        })
    );
}

#[test]
fn persistent_parquet_store_matches_cold_key_sequence_with_live_overlay() {
    relate::test_opts::assert_preview_unset();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(
        path.join("relate.yaml"),
        "version: 1\nmcp:\n  store_info: true\n",
    )
    .unwrap();
    let db = Database::open(uri(&path)).unwrap();
    db.connect()
        .unwrap()
        .query("CREATE (:Person {name: 'Ada'})")
        .unwrap();

    let server = McpServer::new(db, McpServerConfig::default()).unwrap();

    let fresh = call_get_info(&server, "get_info");
    assert_eq!(fresh["layout"], json!("native_dir"));
    assert_eq!(fresh["codec"], json!("parquet"));
    assert_eq!(fresh["checkpoint_lsn"], Value::Null);
    assert_eq!(fresh["format_version"], Value::Null);
    assert!(fresh["total_bytes"].as_u64().unwrap() > 0);
    assert_eq!(fresh["node_count"], json!(1));
    assert_eq!(fresh["rel_count"], json!(0));

    server.database().checkpoint().unwrap();
    server
        .database()
        .connect()
        .unwrap()
        .query("CREATE (:Person {name: 'Bob'})-[:KNOWS]->(:Person {name: 'Grace'})")
        .unwrap();
    server
        .database()
        .connect()
        .unwrap()
        .query("CREATE INDEX person_name FOR (n:Person) ON (n.name)")
        .unwrap();

    let live = call_get_info(&server, "get_info");
    let cold = serde_json::to_value(StoreInfoReport::from_cold(
        &relate::store_info(&path).unwrap(),
    ))
    .unwrap();

    let cold_keys: Vec<&str> = cold
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let live_keys: Vec<&str> = live
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(&live_keys[..cold_keys.len()], cold_keys.as_slice());
    assert_eq!(
        &live_keys[cold_keys.len()..],
        ["preview_features", "bounds"]
    );

    assert_eq!(live["layout"], cold["layout"]);
    assert_eq!(live["codec"], json!("parquet"));
    assert_eq!(live["format_version"], cold["format_version"]);
    assert_eq!(live["checkpoint_lsn"], cold["checkpoint_lsn"]);
    assert_eq!(live["commit_ts"], cold["commit_ts"]);
    assert_eq!(cold["node_count"], json!(1));
    assert_eq!(live["node_count"], json!(3));
    assert_eq!(live["rel_count"], json!(1));
    assert_eq!(
        live["indexes"],
        json!([{"name": "person_name", "label": "Person", "property": "name", "type": "RANGE"}])
    );
}

#[test]
fn envelope_codecs_and_bundle_report_codec_and_live_counts() {
    relate::test_opts::assert_preview_unset();
    let dir = tempfile::tempdir().unwrap();

    for (subdir, codec, expected_codec) in [
        ("json_db", SnapshotCodecKind::Json, "json"),
        ("md_db", SnapshotCodecKind::Markdown, "markdown"),
    ] {
        let path = dir.path().join(subdir);
        let db = Database::open_with(
            uri(&path),
            OpenOptions {
                snapshot_codec: Some(codec),
                ..OpenOptions::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .query("CREATE (:Note {name: 'hello'})")
            .unwrap();
        db.checkpoint().unwrap();
        let server = McpServer::new(db, enabled_config()).unwrap();
        let info = call_get_info(&server, "get_info");
        assert_eq!(info["layout"], json!("native_dir"));
        assert_eq!(info["codec"], json!(expected_codec));
        assert_eq!(info["format_version"], Value::Null);
        assert!(info["checkpoint_lsn"].as_u64().is_some());
        assert_eq!(info["node_count"], json!(1));
        assert_eq!(info["rel_count"], json!(0));
    }

    // Bundle importing relate.yaml sidecar enables store_info automatically.
    let bundle_dir = dir.path().join("bundle_dir");
    std::fs::create_dir_all(&bundle_dir).unwrap();
    std::fs::write(
        bundle_dir.join("relate.yaml"),
        "version: 1\nmcp:\n  store_info: true\n",
    )
    .unwrap();
    let bundle_path = bundle_dir.join("store.rl");
    let db = Database::open(uri(&bundle_path)).unwrap();
    assert!(db.mcp_store_info_enabled());
    db.connect()
        .unwrap()
        .query("CREATE (:Item)-[:LINK]->(:Item)")
        .unwrap();
    db.checkpoint().unwrap();
    let server = McpServer::new(db, McpServerConfig::default()).unwrap();
    let bundle_info = call_get_info(&server, "get_info");
    assert_eq!(bundle_info["layout"], json!("bundle"));
    assert_eq!(bundle_info["superblock_version"], json!(1));
    assert_eq!(bundle_info["codec"], json!("parquet"));
    assert!(bundle_info["total_bytes"].as_u64().unwrap() > 0);
    assert_eq!(bundle_info["node_count"], json!(2));
    assert_eq!(bundle_info["rel_count"], json!(1));
}

#[test]
fn custom_bounds_preview_features_and_namespace_are_reported() {
    relate::test_opts::assert_preview_unset();
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            mode: OpenMode::ReadOnly,
            safe_mode: true,
            preview: PreviewFeatures::none().with_feature(PreviewFeature::Ontology),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let config = McpServerConfig {
        namespace: "prod".to_string(),
        read_only: db.is_read_only(),
        result_cap: ResultCap {
            max_rows: Some(25),
            max_bytes: None,
        },
        statement_timeout: TimeoutPolicy {
            default: Some(Duration::from_millis(500)),
            ceiling: Some(Duration::from_secs(10)),
        },
        store_info: Some(true),
        ..McpServerConfig::default()
    };
    let server = McpServer::new(db, config).unwrap();

    let info = call_get_info(&server, "prod-get_info");
    assert_eq!(info["preview_features"], json!(["ontology"]));
    assert_eq!(
        info["bounds"],
        json!({
            "read_only": true,
            "safe_mode": true,
            "max_rows": 25,
            "max_output_bytes": null,
            "statement_timeout_secs": 0.5,
            "statement_timeout_max_secs": 10.0,
        })
    );
}

#[test]
fn resources_protocol_and_http_auth_contract() {
    relate::test_opts::assert_preview_unset();
    let db = Database::open(":memory:").unwrap();
    let server = McpServer::new(
        db,
        McpServerConfig {
            auth: AuthConfig::basic("neo4j", "s3cret"),
            store_info: Some(true),
            ..McpServerConfig::default()
        },
    )
    .unwrap();

    let list = rpc(
        &server,
        json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list", "params": {}}),
    );
    let resources = list["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0]["uri"], json!("relate://info"));
    assert_eq!(resources[0]["mimeType"], json!("application/json"));

    let missing = rpc(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {"uri": "relate://unknown"},
        }),
    );
    assert_eq!(missing["error"]["code"], json!(-32002));
    assert!(missing["error"]["message"]
        .as_str()
        .unwrap()
        .contains("relate://unknown"));

    for bad_params in [json!(null), json!({}), json!({"uri": 42}), json!([1])] {
        let bad = rpc(
            &server,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "resources/read",
                "params": bad_params,
            }),
        );
        assert_eq!(bad["error"]["code"], json!(-32602), "{bad}");
    }

    let unauth = handle_http(
        &server,
        "POST",
        None,
        r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"relate://info"}}"#,
    );
    assert_eq!(unauth.status, 401);

    let auth = handle_http(
        &server,
        "POST",
        Some("Basic bmVvNGo6czNjcmV0"),
        r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"relate://info"}}"#,
    );
    assert_eq!(auth.status, 200);
    let auth_body: Value = serde_json::from_str(&auth.body).unwrap();
    assert_eq!(
        auth_body["result"]["contents"][0]["uri"],
        json!("relate://info")
    );
}
