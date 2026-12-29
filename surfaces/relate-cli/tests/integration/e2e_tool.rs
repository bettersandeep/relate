#![cfg(feature = "tool")]

use crate::support;

use serde_json::Value;
use support::{run_cli, tempdir, CliRunOptions as Opts};

const ONTOLOGY_DOC: &str = r#"{
  "schema": "https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json",
  "id": "acme",
  "version": "1",
  "nodes": {
    "Person": {
      "label": "Person",
      "aliases": ["Engineer", "Developer"],
      "extensions": {
        "tools": {
          "find_by_name": {
            "type": "CANONICAL_READ_QUERY",
            "name": "Find Person",
            "description": "Find a person by name",
            "query": "MATCH (p:Person {name: $name}) RETURN p.name AS name, p.age AS age",
            "parameters": {
              "name": {"type": "STRING", "description": "Person name"}
            }
          },
          "create_person": {
            "type": "CANONICAL_WRITE_QUERY",
            "name": "Create Person",
            "description": "Create a new person node",
            "query": "CREATE (p:Person {name: $name, age: $age}) RETURN p.name AS name, p.age AS age",
            "parameters": {
              "name": {"type": "STRING", "description": "Person name"},
              "age": {"type": "INTEGER", "description": "Age in years"}
            }
          },
          "smuggled_write": {
            "type": "CANONICAL_READ_QUERY",
            "name": "Smuggled Write",
            "description": "Declared read but tries to write",
            "query": "CREATE (p:Person {name: 'Evil'}) RETURN p.name AS name"
          },
          "smuggled_read": {
            "type": "CANONICAL_WRITE_QUERY",
            "name": "Smuggled Read",
            "description": "Declared write but only reads",
            "query": "MATCH (p:Person) RETURN count(p) AS c"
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
      "extensions": {
        "tools": {
          "friends_of": {
            "type": "CANONICAL_READ_QUERY",
            "name": "Friends Of",
            "description": "List friends of a person",
            "query": "MATCH (:Person {name: $name})-[:KNOWS]->(f:Person) RETURN f.name AS friend ORDER BY f.name",
            "parameters": {
              "name": {"type": "STRING", "description": "Person name"}
            }
          }
        }
      }
    }
  },
  "extensions": {
    "tools": {
      "list_all_people": {
        "type": "CANONICAL_READ_QUERY",
        "name": "List All People",
        "description": "Return all people ordered by name",
        "query": "MATCH (p:Person) RETURN p.name AS name ORDER BY p.name"
      },
      "slow_spin": {
        "type": "CANONICAL_READ_QUERY",
        "name": "Slow Spin",
        "description": "Deliberately expensive cross product for timeout tests",
        "query": "UNWIND range(1, 50000) AS a UNWIND range(1, 50000) AS b RETURN count(*) AS c"
      }
    }
  }
}"#;

fn seed_ontology_store(home: &std::path::Path) -> std::path::PathBuf {
    let db = home.join("store");
    let db_str = db.to_str().unwrap();
    let param = format!(
        "doc={}",
        serde_json::to_string(ONTOLOGY_DOC).expect("serialize ontology doc")
    );
    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "query",
            "CREATE (a:Person {name: 'Ada', age: 36}), (g:Person {name: 'Grace', age: 40}), (b:Person {name: 'Bob', age: 29}), (a)-[:KNOWS]->(g), (a)-[:KNOWS]->(b)",
            "-d",
            db_str,
        ])
        .in_home(home),
    );
    assert!(status.success(), "seed data failed: {stderr}");

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "query",
            "CALL db.ontology.set($doc)",
            "--param",
            &param,
            "--preview",
            "ontology",
            "-d",
            db_str,
        ])
        .in_home(home),
    );
    assert!(status.success(), "db.ontology.set failed: {stderr}");
    db
}

#[test]
fn test_tool_requires_ontology_tools_preview_and_does_not_create_store() {
    let home = tempdir();
    let missing = home.path().join("uncreated");
    let (status, stdout, stderr) =
        run_cli(Opts::new(&["tool", "list", "-d", missing.to_str().unwrap()]).in_home(home.path()));
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(stdout.is_empty(), "stdout: {stdout}");
    assert!(
        stderr.contains("preview feature 'ontology-tools' is not enabled"),
        "stderr: {stderr}"
    );
    assert!(
        !missing.exists(),
        "disabled preview must fail before creating a store"
    );
}

#[test]
fn test_tool_list_search_and_filters_across_output_modes() {
    let home = tempdir();
    let db = seed_ontology_store(home.path());
    let db_str = db.to_str().unwrap();

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "-d",
            db_str,
            "--preview",
            "ontology-tools",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "tool list failed: {stderr}");
    let items: Vec<Value> = serde_json::from_str(&stdout).expect("valid JSON array");
    let names: Vec<&str> = items
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "list_all_people",
            "slow_spin",
            "Person__find_by_name",
            "Person__create_person",
            "Person__smuggled_write",
            "Person__smuggled_read",
            "KNOWS__friends_of",
        ]
    );
    let find_entry = items
        .iter()
        .find(|r| r["name"] == "Person__find_by_name")
        .unwrap();
    assert_eq!(find_entry["scope"], "node");
    assert_eq!(find_entry["scopeId"], "Person");
    assert_eq!(find_entry["type"], "CANONICAL_READ_QUERY");
    assert_eq!(
        find_entry["description"],
        "[Node: Person] Find a person by name"
    );
    assert_eq!(find_entry["inputSchema"]["additionalProperties"], false);
    assert_eq!(
        find_entry["inputSchema"]["required"],
        serde_json::json!(["name"])
    );

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "-d",
            db_str,
            "--scope",
            "relationship",
            "--type",
            "CANONICAL_READ_QUERY",
            "--json",
        ])
        .with_envs(&[("RELATE_PREVIEW", "ontology-tools")])
        .in_home(home.path()),
    );
    assert!(status.success(), "filtered list failed: {stderr}");
    let filtered: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["name"], "KNOWS__friends_of");
    assert_eq!(filtered[0]["scope"], "relationship");
    assert_eq!(filtered[0]["scopeId"], "KNOWS");

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "search",
            "developer",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "tool search failed: {stderr}");
    let hits: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    let hit_names: Vec<&str> = hits.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert!(hit_names.contains(&"Person__find_by_name"));
    assert!(
        !hit_names.contains(&"Person__create_person"),
        "read-only search must hide CANONICAL_WRITE_QUERY: {hit_names:?}"
    );
    assert!(!hit_names.contains(&"Person__smuggled_read"));

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--limit",
            "2",
            "--toon",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "toon list failed: {stderr}");
    assert!(
        stdout.starts_with("rows[2]{name,title,scope,scopeId,type,description,inputSchema}:"),
        "got: {stdout}"
    );
}

#[test]
fn test_tool_run_params_json_args_stdin_and_write_persistence() {
    let home = tempdir();
    let db = seed_ontology_store(home.path());
    let db_str = db.to_str().unwrap();

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__find_by_name",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--param",
            "name=Ada",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "run read tool failed: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(out["data"], serde_json::json!([{"name": "Ada", "age": 36}]));

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__create_person",
            "-d",
            db_str,
            "--preview",
            "ontology-tools",
            "--args",
            r#"{"name":"Linus","age":20}"#,
            "--param",
            "age=55",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "run write tool failed: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        out["data"],
        serde_json::json!([{"name": "Linus", "age": 55}])
    );

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__find_by_name",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--args",
            "-",
            "--mode",
            "envelope",
        ])
        .with_stdin(br#"{"name":"Linus"}"#)
        .in_home(home.path()),
    );
    assert!(status.success(), "stdin args run failed: {stderr}");
    let env: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(env["columns"], serde_json::json!(["name", "age"]));
    assert_eq!(
        env["rows"],
        serde_json::json!([{"name": "Linus", "age": 55}])
    );
}

#[test]
fn test_tool_run_enforces_read_only_schema_and_plan_gates() {
    let home = tempdir();
    let db = seed_ontology_store(home.path());
    let db_str = db.to_str().unwrap();

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__create_person",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--param",
            "name=Blocked",
            "--param",
            "age=1",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(6), "stderr: {stderr}");
    assert!(stderr.contains("read-only"), "stderr: {stderr}");
    let err_env: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(err_env["error"]["code"], "validation_error");

    for (extra, needle) in [
        (&[][..], "missing required parameter 'name'"),
        (
            &["--param", "name=Ada", "--param", "extra=1"][..],
            "unknown parameter 'extra'",
        ),
        (&["--args", r#"{"name":123}"#][..], "expects STRING"),
    ] {
        let mut argv = vec![
            "tool",
            "run",
            "Person__find_by_name",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
        ];
        argv.extend_from_slice(extra);
        let (status, _, stderr) = run_cli(Opts::new(&argv).in_home(home.path()));
        assert_eq!(status.code(), Some(6), "{argv:?}: {stderr}");
        assert!(
            stderr.contains(needle),
            "{argv:?}: expected {needle:?}, got: {stderr}"
        );
    }

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "does_not_exist",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(6), "stderr: {stderr}");
    assert!(
        stderr.contains("unknown ontology tool 'does_not_exist'"),
        "stderr: {stderr}"
    );

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__smuggled_write",
            "-d",
            db_str,
            "--preview",
            "ontology-tools",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(6), "stderr: {stderr}");
    assert!(stderr.contains("not read-only"), "stderr: {stderr}");

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__smuggled_read",
            "-d",
            db_str,
            "--preview",
            "ontology-tools",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(6), "stderr: {stderr}");
    assert!(stderr.contains("does not write"), "stderr: {stderr}");

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__find_by_name",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--param",
            "name=Evil",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "stderr: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        out["data"],
        serde_json::json!([]),
        "smuggled write must not mutate graph: {out:?}"
    );
}

#[test]
fn test_tool_run_honors_max_rows_and_timeout() {
    let home = tempdir();
    let db = seed_ontology_store(home.path());
    let db_str = db.to_str().unwrap();

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "list_all_people",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--max-rows",
            "1",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "max-rows run failed: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(out["data"].as_array().unwrap().len(), 1);
    assert_eq!(out["rowCap"]["kept"], 1);
    assert_eq!(out["rowCap"]["total"], 3);
    assert!(
        stderr.contains("result truncated to 1 rows (the statement returned 3)"),
        "stderr: {stderr}"
    );

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "slow_spin",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
            "--timeout",
            "1ms",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(7), "expected timeout exit 7: {stderr}");
    let err_env: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(err_env["error"]["code"], "timeout");
}

#[test]
fn test_tool_works_on_unbootstrapped_vault_with_relate_yaml_preview() {
    let home = tempdir();
    let vault = home.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(
        vault.join("relate.yaml"),
        "version: 1\npreview:\n  - ontology-tools\n",
    )
    .unwrap();
    std::fs::write(vault.join("ontology.yaml"), ONTOLOGY_DOC).unwrap();
    let people = vault.join("Person");
    std::fs::create_dir_all(&people).unwrap();
    std::fs::write(
        people.join("Ada.md"),
        "---\ntype: Person\nname: Ada\nage: 36\n---\n",
    )
    .unwrap();

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "Person__find_by_name",
            "-d",
            vault.to_str().unwrap(),
            "--read-only",
            "--param",
            "name=Ada",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "vault tool run failed: {stderr}");
    let out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(out["data"], serde_json::json!([{"name": "Ada", "age": 36}]));
    assert!(
        !vault.join(".relate").exists(),
        "read-only unbootstrapped vault must not create .relate/"
    );

    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "--agent-mode",
            "tool",
            "list",
            "--load",
            vault.to_str().unwrap(),
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "vault --load list failed: {stderr}");
    assert!(
        stdout.starts_with("rows["),
        "agent-mode piped tool list should default to toon: {stdout}"
    );
    assert!(!stdout.contains("Person__create_person"), "got: {stdout}");
    assert!(!vault.join(".relate").exists());
}

#[test]
fn test_tool_preverb_riders_redirect_cleanly() {
    let home = tempdir();
    for (argv, needle) in [
        (
            &["-d", "./db", "tool", "list"][..],
            "tool takes --database after the verb",
        ),
        (
            &["--read-only", "tool", "list", "-d", "./db"][..],
            "tool takes --read-only after the verb",
        ),
        (
            &["--snapshot-format", "json", "tool", "list", "-d", "./db"][..],
            "tool does not take --snapshot-format before the verb",
        ),
    ] {
        let (status, stdout, stderr) = run_cli(Opts::new(argv).in_home(home.path()));
        assert_eq!(status.code(), Some(2), "{argv:?}: {stderr}");
        assert!(stdout.is_empty(), "{argv:?}: {stdout}");
        assert!(stderr.contains(needle), "{argv:?}: {stderr}");
    }
}

#[test]
fn test_tool_list_empty_catalog_exits_zero() {
    let home = tempdir();
    let (status, stdout, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "-d",
            ":memory:",
            "--preview",
            "ontology-tools",
            "--json",
        ])
        .in_home(home.path()),
    );
    assert!(status.success(), "empty list failed: {stderr}");
    let items: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert!(items.is_empty());
}

#[test]
fn test_tool_load_refuses_existing_target_without_deleting_it() {
    let home = tempdir();
    let src = seed_ontology_store(home.path());
    let existing = home.path().join("existing-target");
    std::fs::create_dir_all(&existing).unwrap();
    let sentinel = existing.join("keep.txt");
    std::fs::write(&sentinel, "must survive").unwrap();

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "-d",
            existing.to_str().unwrap(),
            "--load",
            src.to_str().unwrap(),
            "--preview",
            "ontology-tools",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(
        sentinel.exists(),
        "refused --load must never delete a pre-existing --database target"
    );
}

#[test]
fn test_tool_honors_env_open_knobs_and_safe_mode() {
    let home = tempdir();
    let db = seed_ontology_store(home.path());
    let db_str = db.to_str().unwrap();

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "--load",
            "https://example.com/store.rl",
            "--preview",
            "ontology-tools",
        ])
        .with_envs(&[("RELATE_SAFE_MODE", "1")])
        .in_home(home.path()),
    );
    assert_eq!(
        status.code(),
        Some(2),
        "safe mode must refuse remote --load: {stderr}"
    );
    assert!(stderr.contains("safe mode"), "stderr: {stderr}");

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "run",
            "list_all_people",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
        ])
        .with_envs(&[("RELATE_SAFE_MODE", "1")])
        .in_home(home.path()),
    );
    assert_eq!(
        status.code(),
        Some(6),
        "safe mode must refuse unbounded MATCH: {stderr}"
    );
    assert!(stderr.contains("safe mode"), "stderr: {stderr}");

    let (status, _, stderr) = run_cli(
        Opts::new(&[
            "tool",
            "list",
            "-d",
            db_str,
            "--read-only",
            "--preview",
            "ontology-tools",
        ])
        .with_envs(&[("RELATE_SAFE_MODE", "2")])
        .in_home(home.path()),
    );
    assert_eq!(
        status.code(),
        Some(2),
        "invalid RELATE_SAFE_MODE must exit 2: {stderr}"
    );
    assert!(stderr.contains("RELATE_SAFE_MODE"), "stderr: {stderr}");
}
