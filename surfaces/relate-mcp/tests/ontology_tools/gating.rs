//! Preview-flag gating (`ontology` vs `ontology-tools`), `get_ontology`
//! across all `--tools` modes, and `--tools off` hiding.

use std::sync::Arc;

use relate::{PreviewFeature, PreviewFeatures};
use relate_mcp::{serve_shared, McpServer, McpServerConfig, OntologyToolsMode, ServeError};
use serde_json::{json, Value as Json};

use super::{
    call_text, empty_feedback_dir, listed_names, open_db_with, previews_server, rpc, seed_ontology,
    seeded_server,
};

#[test]
fn preview_off_keeps_existing_surface() {
    let db = open_db_with(PreviewFeatures::none());
    let server = McpServer::new(
        db,
        McpServerConfig {
            feedback_config_dir: Some(empty_feedback_dir()),
            ..McpServerConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        listed_names(&server),
        vec!["write_cypher", "read_cypher", "get_schema"]
    );
    assert!(call_text(&server, "get_ontology", json!({})).is_err());
}

#[test]
fn preview_required_modes_rejected_without_ontology_tools_preview() {
    for preview in [
        PreviewFeatures::none(),
        PreviewFeatures::none().with_feature(PreviewFeature::Ontology),
    ] {
        let db = Arc::new(open_db_with(preview));
        for mode in OntologyToolsMode::ALL {
            let expected_ok = match mode {
                OntologyToolsMode::Off => true,
                OntologyToolsMode::List | OntologyToolsMode::Search => false,
            };
            let cfg = McpServerConfig {
                ontology_tools: Some(mode),
                ..Default::default()
            };
            if expected_ok {
                assert!(McpServer::new_shared(Arc::clone(&db), cfg).is_ok());
            } else {
                let err = McpServer::new_shared(Arc::clone(&db), cfg.clone())
                    .err()
                    .expect(
                        "McpServer::new_shared must fail closed without ontology-tools preview",
                    );
                assert!(
                    matches!(err, ServeError::InvalidConfig(ref m) if m.contains("ontology-tools")),
                    "{err}"
                );
                let err = serve_shared(Arc::clone(&db), cfg).unwrap_err();
                assert!(
                    matches!(err, ServeError::InvalidConfig(ref m) if m.contains("ontology-tools")),
                    "{err}"
                );
            }
        }
    }
}

#[test]
fn ontology_alone_gates_get_ontology_and_hides_catalog_tools() {
    let db = open_db_with(PreviewFeatures::none().with_feature(PreviewFeature::Ontology));
    seed_ontology(&db);
    let server = McpServer::new(
        db,
        McpServerConfig {
            feedback_config_dir: Some(empty_feedback_dir()),
            ..McpServerConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        listed_names(&server),
        vec!["write_cypher", "read_cypher", "get_schema", "get_ontology"]
    );
    let doc = call_text(&server, "get_ontology", json!({})).unwrap();
    assert!(doc.contains("id: movies"), "{doc}");
    assert!(
        call_text(&server, "Person__find_by_name", json!({"name": "Ada"})).is_err(),
        "catalog tool must stay hidden without ontology-tools"
    );
}

#[test]
fn get_ontology_is_listed_in_every_tools_mode() {
    for mode in OntologyToolsMode::ALL {
        let server = previews_server("db1", Some(mode));
        assert!(listed_names(&server).contains(&"db1-get_ontology".to_owned()));
    }
}

#[test]
fn get_ontology_answers_null_then_the_document_in_every_tools_mode() {
    for mode in OntologyToolsMode::ALL {
        let server = previews_server("db1", Some(mode));
        assert_eq!(
            call_text(&server, "db1-get_ontology", json!({})).unwrap(),
            "null"
        );

        seed_ontology(server.database());
        let yaml = call_text(&server, "db1-get_ontology", json!({})).unwrap();
        assert!(yaml.contains("id: movies"), "{yaml}");
    }
}

#[test]
fn get_ontology_renders_json() {
    let server = seeded_server("db1", Some(OntologyToolsMode::Off));
    let json_str = call_text(&server, "db1-get_ontology", json!({"format": "json"})).unwrap();
    let parsed: Json = serde_json::from_str(&json_str).unwrap();
    assert_eq!(parsed["id"], "movies");
}

#[test]
fn an_unknown_ontology_format_is_refused() {
    let server = seeded_server("db1", Some(OntologyToolsMode::Off));
    assert!(call_text(&server, "db1-get_ontology", json!({"format": "xml"})).is_err());
}

#[test]
fn get_schema_advertises_get_ontology_in_its_description() {
    let server = previews_server("db1", Some(OntologyToolsMode::List));
    let list = rpc(&server, "tools/list", json!({}));
    let schema_tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "db1-get_schema")
        .unwrap();
    assert!(schema_tool["description"]
        .as_str()
        .unwrap()
        .contains("get_ontology"));
}

#[test]
fn off_mode_hides_all_ontology_and_meta_tools() {
    let server = seeded_server("", Some(OntologyToolsMode::Off));
    assert_eq!(
        listed_names(&server),
        vec!["write_cypher", "read_cypher", "get_schema", "get_ontology"]
    );
    for blocked in [
        "count_people",
        "search_tools",
        "run_read_tool",
        "run_write_tool",
    ] {
        assert!(
            call_text(&server, blocked, json!({})).is_err(),
            "{blocked} must be refused in off mode"
        );
    }
}
