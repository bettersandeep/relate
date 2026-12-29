//! The shared tool layer's behavior tests (the dir-module pattern, LABS-421):
//! one implementation, one gate, one vocabulary — asserted here so both
//! surfaces' suites can stay about their own transport and lifecycle.

use relate::Database;

use super::*;

/// A fresh in-memory store and the connection the tool layer runs over.
fn store() -> (Database, Connection) {
    let db = Database::open(":memory:").unwrap();
    let conn = db.connect().unwrap();
    (db, conn)
}

/// Run one tool call over a fresh store, returning the outcome.
fn run(name: &str, arguments: Json) -> Result<ToolOutcome, ToolError> {
    let (_db, mut conn) = store();
    Tools::new(&mut conn, Limits::shipped()).call(name, arguments.as_object().expect("an object"))
}

/// The counters of the first result of a written statement.
fn created(outcome: &ToolOutcome) -> i64 {
    let ToolOutcome::Query(outcome) = outcome else {
        panic!("a cypher call answers a query outcome");
    };
    outcome.result.stats.nodes_created
}

#[test]
fn write_cypher_executes_the_statement_and_the_row_parameter() {
    let outcome = run(
        WRITE_CYPHER,
        serde_json::json!({
            "statement": "UNWIND $rows AS row CREATE (n:N {id: row.id})",
            "parameters": {"rows": [{"id": 1}, {"id": 2}]},
        }),
    )
    .unwrap();
    assert_eq!(created(&outcome), 2);
}

#[test]
fn read_cypher_returns_the_rows_and_refuses_a_write() {
    let outcome = run(
        READ_CYPHER,
        serde_json::json!({"statement": "RETURN 1 AS one"}),
    )
    .unwrap();
    let ToolOutcome::Query(outcome) = outcome else {
        panic!("a read answers a query outcome");
    };
    assert_eq!(outcome.result.rows.len(), 1);

    assert_eq!(
        run(
            READ_CYPHER,
            serde_json::json!({"statement": "CREATE (n:Person {name: 'Ada'})"}),
        )
        .unwrap_err(),
        ToolError::ReadOnly
    );
    // Schema DDL mutates the catalog: the read tool refuses it too.
    assert_eq!(
        run(
            READ_CYPHER,
            serde_json::json!({"statement": "CREATE INDEX person_name FOR (n:Person) ON (n.name)"}),
        )
        .unwrap_err(),
        ToolError::ReadOnly
    );
}

/// `queryType` reports `r` for a read-only `LOAD CSV` and a dead write
/// (ADR-0937), but both stay write-routed: the read tool refuses them (no
/// host file read, no reliance on the constant fold) and the write tool
/// admits the dead write.
#[test]
fn read_cypher_refuses_load_csv_and_dead_writes_and_write_cypher_admits_them() {
    let (_db, mut conn) = store();
    for statement in [
        "LOAD CSV FROM 'file:///x.csv' AS r RETURN r",
        "MATCH (n) WHERE false CREATE (:Zed)",
    ] {
        let err = Tools::new(&mut conn, Limits::shipped())
            .call(
                READ_CYPHER,
                serde_json::json!({"statement": statement})
                    .as_object()
                    .unwrap(),
            )
            .unwrap_err();
        assert_eq!(err, ToolError::ReadOnly, "{statement}");
    }
    let count = conn.query("MATCH (n:Zed) RETURN count(n) AS c").unwrap();
    assert_eq!(count.rows[0][0], relate::Value::Int(0));

    let classified = conn
        .classify("MATCH (n) WHERE false CREATE (:Zed)", BTreeMap::new())
        .unwrap();
    assert_eq!(classified.header.query_type, QueryType::Read);
    assert!(classified.is_write_routed());
    Tools::new(&mut conn, Limits::shipped())
        .call(
            WRITE_CYPHER,
            serde_json::json!({"statement": "MATCH (n) WHERE false CREATE (:Zed)"})
                .as_object()
                .unwrap(),
        )
        .expect("the write tool admits a dead write");
}

/// The gate classifies the statement as sent (`Connection::classify`), so
/// the preambles a wrapped `EXPLAIN` could never parse now classify: a
/// PROFILEd read is served, a PROFILEd write is refused as the write it
/// wraps (and never executes), and a caller-typed EXPLAIN classifies its
/// inner statement.
#[test]
fn read_cypher_classifies_the_preamble_forms_as_sent() {
    let outcome = run(
        READ_CYPHER,
        serde_json::json!({"statement": "PROFILE MATCH (n) RETURN n"}),
    )
    .unwrap();
    let ToolOutcome::Query(outcome) = outcome else {
        panic!("a PROFILEd read answers a query outcome");
    };
    assert_eq!(outcome.classified.header.query_type, QueryType::Read);

    // PROFILE executes through normal dispatch when run; the gate only
    // ever plans it, and refuses the write it wraps.
    let (_db, mut conn) = store();
    let mut tools = Tools::new(&mut conn, Limits::shipped());
    assert_eq!(
        tools
            .call(
                READ_CYPHER,
                args!({"statement": "PROFILE CREATE (n:Profiled)"}),
            )
            .unwrap_err(),
        ToolError::ReadOnly
    );
    let count = conn
        .query("MATCH (n:Profiled) RETURN count(n) AS c")
        .unwrap();
    assert_eq!(count.rows[0][0], Value::Int(0), "the gate executed nothing");

    // A caller-typed EXPLAIN (CYPHER-prefixed included) plans its inner
    // statement — no doubled-preamble parse error.
    for statement in [
        "EXPLAIN MATCH (n) RETURN n",
        "CYPHER 25 EXPLAIN MATCH (n) RETURN n",
    ] {
        let outcome = run(READ_CYPHER, serde_json::json!({"statement": statement}));
        assert!(
            matches!(outcome, Ok(ToolOutcome::Query(_))),
            "{statement}: {outcome:?}"
        );
    }
}

/// A syntax error quotes the statement as sent — the caller's own echo and
/// caret column, never the `EXPLAIN`-wrapped text the gate used to plan —
/// identical to what a plain engine run of the same statement reports.
#[test]
fn read_cypher_reports_a_syntax_error_against_the_statement_as_sent() {
    let (_db, mut conn) = store();
    for (statement, caret) in [
        ("MATCH (n RETURN n", format!("  {}^", " ".repeat(9))),
        (
            "CYPHER 25 MATCH (n RETURN n",
            format!("  {}^", " ".repeat(19)),
        ),
    ] {
        // The reference text first: a plain run of the same statement.
        let ran = relate::client_message(&conn.query(statement).unwrap_err()).into_owned();
        let error = Tools::new(&mut conn, Limits::shipped())
            .call(READ_CYPHER, args!({"statement": statement}))
            .map(|_| ())
            .unwrap_err();
        let ToolError::Engine { detail } = &error else {
            panic!("a syntax error is the engine's own text: {error}");
        };
        assert_eq!(detail, &ran, "{statement}");
        assert!(
            detail.contains(statement),
            "{statement} echoed as sent: {detail}"
        );
        assert!(!detail.contains("EXPLAIN"), "{statement}: {detail}");
        assert!(
            detail.lines().nth(2) == Some(caret.as_str()),
            "{statement}: the caret sits at the caller's column: {detail}"
        );
    }
}

#[test]
fn write_cypher_refuses_a_pure_read() {
    assert_eq!(
        run(
            WRITE_CYPHER,
            serde_json::json!({"statement": "MATCH (n) RETURN n"}),
        )
        .unwrap_err(),
        ToolError::WriteOnly
    );
}

#[test]
fn update_schema_reports_the_created_names_and_refuses_a_data_write() {
    let outcome = run(
        UPDATE_SCHEMA,
        serde_json::json!({"statement": "CREATE INDEX n_id FOR (n:N) ON (n.id)"}),
    )
    .unwrap();
    let ToolOutcome::Created(created) = outcome else {
        panic!("a DDL call answers the created names");
    };
    assert_eq!(created, ["n_id"]);

    for statement in ["CREATE (n:N)", "MATCH (n) RETURN n"] {
        assert_eq!(
            run(UPDATE_SCHEMA, serde_json::json!({"statement": statement})).unwrap_err(),
            ToolError::SchemaOnly,
            "{statement}"
        );
    }
}

#[test]
fn batch_cypher_runs_every_statement_in_order() {
    let outcome = run(
        BATCH_CYPHER,
        serde_json::json!({"statements": [
            {"statement": "CREATE (n:Batch {slot: 1})"},
            {"statement": "CREATE (n:Batch {slot: 2})"},
        ]}),
    )
    .unwrap();
    let ToolOutcome::Batch(results) = outcome else {
        panic!("a batch call answers the per-statement results");
    };
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| result.stats.nodes_created == 1));
}

#[test]
fn an_unknown_tool_is_the_pinned_refusal() {
    assert_eq!(
        run("drop_everything", serde_json::json!({})).unwrap_err(),
        ToolError::UnknownTool {
            name: "drop_everything".to_string()
        }
    );
    // `get_schema` and `report_output` are not statement tools: the former
    // reads the store handle, the latter is the extension mount's lifecycle
    // call, so neither is dispatched here.
    assert!(matches!(
        run(GET_SCHEMA, serde_json::json!({})).unwrap_err(),
        ToolError::UnknownTool { .. }
    ));
    assert!(matches!(
        run(GET_INFO, serde_json::json!({})).unwrap_err(),
        ToolError::UnknownTool { .. }
    ));
    assert!(matches!(
        run(REPORT_OUTPUT, serde_json::json!({"text": "x"})).unwrap_err(),
        ToolError::UnknownTool { .. }
    ));
}

#[test]
fn the_caps_refuse_before_the_engine() {
    let (_db, mut conn) = store();
    let limits = Limits {
        max_statement_bytes: 16,
        max_rows: 2,
        max_statements: 1,
    };
    let mut tools = Tools::new(&mut conn, limits);
    assert_eq!(
        tools
            .call(
                WRITE_CYPHER,
                args!({"statement": "UNWIND $rows AS row CREATE (n:N {id: row.id})"}),
            )
            .unwrap_err(),
        ToolError::StatementTooLarge { limit: 16 }
    );
    assert_eq!(
        tools
            .call(
                WRITE_CYPHER,
                args!({
                    "statement": "X",
                    "parameters": {"rows": [{"id": 1}, {"id": 2}, {"id": 3}]},
                }),
            )
            .unwrap_err(),
        ToolError::TooManyRows { count: 3, limit: 2 }
    );
    assert_eq!(
        tools
            .call(
                BATCH_CYPHER,
                args!({"statements": [{"statement": "X"}, {"statement": "Y"}]}),
            )
            .unwrap_err(),
        ToolError::TooManyStatements { count: 2, limit: 1 }
    );
}

#[test]
fn a_malformed_payload_names_what_is_missing() {
    let (_db, mut conn) = store();
    let mut tools = Tools::new(&mut conn, Limits::shipped());
    for (call, detail) in [
        (
            tools.call(WRITE_CYPHER, args!({})),
            "missing string \"statement\"",
        ),
        (
            tools.call(
                WRITE_CYPHER,
                args!({"statement": "RETURN 1", "parameters": 4}),
            ),
            "\"parameters\" must be an object",
        ),
        (
            tools.call(BATCH_CYPHER, args!({})),
            "missing array \"statements\"",
        ),
        (
            tools.call(BATCH_CYPHER, args!({"statements": [4]})),
            "statements[0] must be an object",
        ),
    ] {
        assert_eq!(
            call.unwrap_err(),
            ToolError::InvalidParams {
                detail: detail.to_string()
            }
        );
    }
}

/// The tool name and arguments of one `tools/call` — the one extraction both
/// surfaces run, and its refusals.
#[test]
fn call_parts_reads_the_name_and_arguments() {
    let params = serde_json::json!({"name": "read_cypher", "arguments": {"statement": "RETURN 1"}});
    let (name, arguments) = call_parts(Some(&params)).unwrap();
    assert_eq!(name, READ_CYPHER);
    assert_eq!(arguments, args!({"statement": "RETURN 1"}));
    // Absent or null arguments is the empty call, not a refusal.
    for params in [
        serde_json::json!({"name": "get_schema"}),
        serde_json::json!({"name": "get_schema", "arguments": null}),
    ] {
        assert!(call_parts(Some(&params)).unwrap().1.is_empty());
    }
    // A non-object arguments is refused in the one shared wording.
    assert_eq!(
        call_parts(Some(
            &serde_json::json!({"name": "read_cypher", "arguments": 4})
        ))
        .unwrap_err(),
        ToolError::InvalidParams {
            detail: "\"arguments\" must be an object".to_string()
        }
    );
    for params in [Json::Null, serde_json::json!({})] {
        assert_eq!(
            call_parts(Some(&params)).unwrap_err(),
            ToolError::InvalidParams {
                detail: "missing string \"name\"".to_string()
            }
        );
    }
    assert_eq!(
        call_parts(Some(&serde_json::json!({"name": 4}))).unwrap_err(),
        ToolError::InvalidParams {
            detail: "\"name\" must be a string".to_string()
        }
    );
    assert_eq!(
        call_parts(Some(&serde_json::json!([1]))).unwrap_err(),
        ToolError::InvalidParams {
            detail: "\"params\" must be an object".to_string()
        }
    );
}

/// The framing fact is the table's: a tool that is not read-only writes.
#[test]
fn writes_reads_the_one_tool_table() {
    assert!(writes(WRITE_CYPHER));
    assert!(writes(BATCH_CYPHER));
    assert!(writes(UPDATE_SCHEMA));
    assert!(!writes(READ_CYPHER));
    assert!(!writes(GET_SCHEMA));
    assert!(!writes(GET_INFO));
    assert!(!writes(REPORT_OUTPUT));
    // An unserved name is not a write — its dispatch refuses it first.
    assert!(!writes("drop_everything"));
}

#[test]
fn the_refusal_texts_are_the_pinned_vocabulary() {
    assert_eq!(ToolError::ReadOnly.to_string(), READ_ONLY_REJECTION);
    assert_eq!(ToolError::WriteOnly.to_string(), WRITE_ONLY_REJECTION);
    assert_eq!(ToolError::SchemaOnly.to_string(), SCHEMA_ONLY_REJECTION);
    assert_eq!(
        ToolError::UnknownTool {
            name: "x".to_string()
        }
        .to_string(),
        "unknown tool 'x'"
    );
    assert_eq!(
        ToolError::InvalidParams {
            detail: "missing string \"statement\"".to_string()
        }
        .to_string(),
        "invalid params: missing string \"statement\""
    );
    assert_eq!(
        ToolError::Engine {
            detail: "boom".to_string()
        }
        .to_string(),
        "engine error: boom"
    );
    // Every tool refusal is the caller's payload, never a protocol fault.
    assert_eq!(ToolError::ReadOnly.code(), mcp::INVALID_PARAMS);
}

#[test]
fn the_shipped_limits_are_the_kit_numbers() {
    let limits = Limits::shipped();
    assert_eq!(limits.max_statement_bytes, relate_wire::MAX_STATEMENT_BYTES);
    assert_eq!(limits.max_rows, relate_wire::MAX_ROWS_PER_STATEMENT);
    assert_eq!(limits.max_statements, relate_wire::MAX_STATEMENTS);
    assert_eq!(Limits::default(), limits);
}

/// Null is absent for every optional member: `parameters.rows: null` is not
/// a shape error, exactly like a null `parameters` or `arguments`.
#[test]
fn null_rows_is_absent_like_every_optional_member() {
    let outcome = run(
        READ_CYPHER,
        serde_json::json!({"statement": "RETURN 1 AS x", "parameters": {"rows": null}}),
    )
    .unwrap();
    assert!(matches!(outcome, ToolOutcome::Query(_)));
    let outcome = run(
        READ_CYPHER,
        serde_json::json!({"statement": "RETURN 1 AS x", "parameters": null}),
    )
    .unwrap();
    assert!(matches!(outcome, ToolOutcome::Query(_)));
}

/// ADR-0692: a call's `timeout_seconds` is its statement budget, resolved
/// against the host's policy; a statement past it fails with the typed
/// timeout and the connection stays usable.
#[test]
fn a_call_timeout_seconds_bounds_its_statement() {
    let (_db, mut conn) = store();
    let mut tools =
        Tools::new(&mut conn, Limits::shipped()).with_timeout(relate::TimeoutPolicy::SERVED);
    let error = tools
        .call(
            READ_CYPHER,
            args!({
                "statement": "UNWIND range(1, 2000000000) AS x RETURN count(x) AS n",
                "timeout_seconds": 0.2,
            }),
        )
        .map(|_| ())
        .unwrap_err();
    assert!(
        error.to_string().contains("query timed out after 200ms"),
        "{error}"
    );
    let ok = tools.call(READ_CYPHER, args!({"statement": "RETURN 1 AS one"}));
    assert!(ok.is_ok(), "the connection stays usable");
}

#[test]
fn a_bad_timeout_seconds_is_invalid_params() {
    for bad in [serde_json::json!(-1), serde_json::json!("soon")] {
        let error = run(
            READ_CYPHER,
            serde_json::json!({"statement": "RETURN 1", "timeout_seconds": bad}),
        )
        .map(|_| ())
        .unwrap_err();
        assert!(
            matches!(error, ToolError::InvalidParams { .. }),
            "{error:?}"
        );
    }
}
