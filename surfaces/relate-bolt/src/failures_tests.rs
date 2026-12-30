//! ADR-0307 / ADR-0308 pins: every engine variant's Neo4j status code, the
//! ADR-0260 genericization under its new code, and the wire FAILUREs for a
//! syntax error, an unknown `db`, an unconvertible parameter, a missing
//! parameter and the result byte cap.
use std::net::TcpStream;
use std::sync::Arc;

use super::*;
use crate::dialect::Dialect;
// The engine-classification code constants (ADR-0502 §2 moved them to the
// engine's one classification; the assertions below keep pinning them so a
// policy change cannot hide behind a mirror).
use crate::protocol::{ConnConfig, ConnLimits};
use crate::testutil::{
    assert_ignored, connected_client_with, engine_error, failure_map, field, map, read_msg,
    send_struct, success_map,
};
use relate_error::{
    error_info, ErrorStage, ARITHMETIC_ERROR_CODE, CONSTRAINT_VALIDATION_FAILED_CODE,
    DATABASE_NOT_FOUND_CODE, INTERNAL_MESSAGE, OUTDATED_CODE, PARAMETER_MISSING_CODE,
    PROCEDURE_NOT_FOUND_CODE, SEMANTIC_ERROR_CODE, SYNTAX_ERROR_CODE,
    TRANSACTION_OUT_OF_MEMORY_CODE, TRANSACTION_TIMED_OUT_CODE, TYPE_ERROR_CODE,
    UNKNOWN_ERROR_CODE,
};

/// The wire FAILURE metadata `send_engine_failure` writes for `e` on the
/// classic 4.4 shape: the class→code and class→message policy is asserted
/// through its one home, never re-derived here.
fn wire_failure(e: &relate::Error) -> Pack {
    wire_failure_at(Dialect::plain_44(), e)
}

/// [`wire_failure`] at `dialect`.
fn wire_failure_at(dialect: Dialect, e: &relate::Error) -> Pack {
    let mut buf: Vec<u8> = Vec::new();
    send_engine_failure(&mut buf, e, dialect).unwrap();
    failure_map(read_msg(&mut &buf[..]))
}

/// A located error's FAILURE carries the Neo4j suffix in the message and the
/// structured position in the metadata (ADR-0824); an unlocated one has no
/// `position` key.
#[test]
fn a_located_failure_carries_the_suffix_and_the_position_map() {
    let located = relate::Error::semantic("bad")
        .at(relate::Span::new(7, 8))
        .resolve_position("RETURN 1");
    let Pack::Map(entries) = wire_failure(&located) else {
        panic!("failure metadata is a map");
    };
    let get = |k: &str| {
        entries
            .iter()
            .find(|(key, _)| matches!(key, Pack::String(s) if s == k))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        get("message"),
        Some(Pack::String(
            "semantic error: bad (line 1, column 8 (offset: 7))".into()
        ))
    );
    let Some(Pack::Map(position)) = get("position") else {
        panic!("no position map");
    };
    assert_eq!(position.len(), 3);
    assert_eq!(position[0].1, Pack::Int(1));
    assert_eq!(position[1].1, Pack::Int(8));
    assert_eq!(position[2].1, Pack::Int(7));
    let Pack::Map(plain) = wire_failure(&relate::Error::semantic("bad")) else {
        panic!("failure metadata is a map");
    };
    assert!(!plain
        .iter()
        .any(|(k, _)| matches!(k, Pack::String(s) if s == "position")));
}

/// The ADR-0307 table, one row per engine variant, with the literal code
/// and message strings so a policy change cannot hide behind a mirror.
#[test]
fn every_engine_variant_maps_to_its_neo4j_status_code() {
    use relate::{ArithmeticFailure, Error as E};
    let rows: Vec<(E, &str, &str)> = vec![
        (
            E::syntax("parse error"),
            "Neo.ClientError.Statement.SyntaxError",
            "syntax error: parse error",
        ),
        (
            E::procedure_not_found("dbms.noSuchProc"),
            "Neo.ClientError.Procedure.ProcedureNotFound",
            "syntax error: ProcedureNotFound: dbms.noSuchProc",
        ),
        (
            E::parameters_missing(["p"]),
            "Neo.ClientError.Statement.ParameterMissing",
            "semantic error: ParameterMissing: Expected parameter(s): p",
        ),
        (
            E::ty("expected number"),
            "Neo.ClientError.Statement.TypeError",
            "type error: expected number",
        ),
        (
            E::type_error("x"),
            "Neo.ClientError.Statement.TypeError",
            "type error: TypeError: x",
        ),
        (
            E::invalid_argument_type("x"),
            "Neo.ClientError.Statement.TypeError",
            "type error: InvalidArgumentType: x",
        ),
        // REL8-2829: the temporal truncation unit-vs-kind condition keeps
        // the type family's code with live's per-condition GQLSTATUS
        // selected by the typed condition.
        (
            E::truncation_unit_too_small("Unit too small for truncation: Hours"),
            "Neo.ClientError.Statement.TypeError",
            "type error: TruncationUnitTooSmall: Unit too small for truncation: Hours",
        ),
        (
            E::truncation_unit_too_large("Unit is too large to be used for truncation"),
            "Neo.ClientError.Statement.TypeError",
            "type error: TruncationUnitTooLarge: Unit is too large to be used for truncation",
        ),
        (
            E::vector_dimension_mismatch("emb", 4, 3),
            "Neo.ClientError.Statement.TypeError",
            "type error: Vector index 'emb' has a configured dimensionality of 4, but the provided vector has dimension 3.",
        ),
        (
            E::arithmetic(ArithmeticFailure::DivisionByZero),
            "Neo.ClientError.Statement.ArithmeticError",
            "type error: / by zero",
        ),
        (
            E::arithmetic(ArithmeticFailure::ModuloByZero),
            "Neo.ClientError.Statement.ArithmeticError",
            "type error: % by zero",
        ),
        (
            E::arithmetic(ArithmeticFailure::RoundingNecessary),
            "Neo.ClientError.Statement.ArithmeticError",
            "ArithmeticError: rounding necessary",
        ),
        (
            E::database_not_found("nosuchdb"),
            "Neo.ClientError.Database.DatabaseNotFound",
            "semantic error: DatabaseNotFound: Graph not found: nosuchdb",
        ),
        (
            E::uniqueness_violation("p_id", "P", ["id"]),
            "Neo.ClientError.Schema.ConstraintValidationFailed",
            "semantic error: ConstraintValidationFailed: `p_id` uniqueness \
             (label `P`, properties `id`)",
        ),
        (
            E::cancelled(),
            "Neo.ClientError.Transaction.TransactionTimedOut",
            "query cancelled",
        ),
        (
            E::conflict(),
            "Neo.TransientError.Transaction.Outdated",
            "write-write conflict",
        ),
        (
            E::capacity(7, 5, 1),
            "Neo.ClientError.General.TransactionOutOfMemoryError",
            "capacity exceeded: used=7 limit=5 requested=1 (raise --logical-graph-size-limit)",
        ),
        (
            // ADR-0494: the per-record WAL payload cap refusal joins the
            // memory code — the engine message passes verbatim, never
            // genericized as the internal class it used to share.
            E::capacity_wal_payload(67_108_864, E::WAL_PAYLOAD_CAP_BYTES),
            "Neo.ClientError.General.TransactionOutOfMemoryError",
            "This statement tried to commit a single WAL record of at least \
             64 MB. This is a safety limit protecting against memory \
             exhaustion — the per-commit WAL payload cap is 256 MB (ADR-0650); \
             commit the data in smaller transactions (CALL { … } IN \
             TRANSACTIONS OF n ROWS, or client-side batches).",
        ),
        (
            E::semantic("variable `n` not defined"),
            "Neo.ClientError.Statement.SemanticError",
            "semantic error: variable `n` not defined",
        ),
        (
            E::execution("node ID exhausted"),
            "Neo.ClientError.Statement.SemanticError",
            "node ID exhausted",
        ),
        (
            E::internal("boom"),
            "Neo.DatabaseError.General.UnknownError",
            "internal error",
        ),
        (
            E::storage("/x"),
            "Neo.DatabaseError.General.UnknownError",
            "internal error",
        ),
        (
            E::io("os error 2"),
            "Neo.DatabaseError.General.UnknownError",
            "internal error",
        ),
        (
            E::Locked("/x".into()),
            "Neo.DatabaseError.General.UnknownError",
            "internal error",
        ),
    ];
    for (e, code, message) in rows {
        let fields = wire_failure(&e);
        assert_eq!(field(&fields, "code"), code, "{e:?}");
        assert_eq!(field(&fields, "message"), message, "{e:?}");
    }
    // No `Relate.*` code is left (ADR-0307).
    for code in [
        PROCEDURE_NOT_FOUND_CODE,
        UNAUTHORIZED_CODE,
        REQUEST_INVALID_CODE,
        SYNTAX_ERROR_CODE,
        SEMANTIC_ERROR_CODE,
        TYPE_ERROR_CODE,
        ARITHMETIC_ERROR_CODE,
        PARAMETER_MISSING_CODE,
        DATABASE_NOT_FOUND_CODE,
        CONSTRAINT_VALIDATION_FAILED_CODE,
        TRANSACTION_TIMED_OUT_CODE,
        OUTDATED_CODE,
        TRANSACTION_OUT_OF_MEMORY_CODE,
        UNKNOWN_ERROR_CODE,
    ] {
        assert!(code.starts_with("Neo."), "{code}");
    }
    assert_eq!(REQUEST_INVALID_CODE, "Neo.ClientError.Request.Invalid");
}

/// ADR-0260 survives ADR-0307: the internal-class variants still reach the
/// client only as the fixed `internal error` message; only the code moved.
#[test]
fn internal_class_errors_keep_the_fixed_message_under_unknown_error() {
    for e in [
        relate::Error::internal("query worker thread panicked: secret-payload"),
        relate::Error::storage("/host/secret/path"),
        relate::Error::io("No such file or directory (os error 2)"),
        relate::Error::Locked("/host/secret/path".into()),
    ] {
        assert!(
            error_info(&e).stage == ErrorStage::Internal,
            "{e:?} must classify internal"
        );
        let fields = wire_failure(&e);
        assert_eq!(
            field(&fields, "code"),
            "Neo.DatabaseError.General.UnknownError"
        );
        assert_eq!(field(&fields, "message"), "internal error");
    }
}

/// A connected client (HELLO done) on a fresh in-memory database.
fn client_with(config: ConnConfig) -> TcpStream {
    connected_client_with(
        Arc::new(relate::Database::open(":memory:").unwrap()),
        config,
    )
}

/// The FAILURE metadata map: `code` then `message`, nothing else.
#[test]
fn failure_metadata_is_the_code_then_message_pair() {
    assert_eq!(
        failure_metadata(REQUEST_INVALID_CODE, "boom"),
        vec![
            (
                Pack::String("code".into()),
                Pack::String("Neo.ClientError.Request.Invalid".into()),
            ),
            (Pack::String("message".into()), Pack::String("boom".into())),
        ]
    );
    assert_eq!(
        failure_metadata(UNKNOWN_ERROR_CODE, INTERNAL_MESSAGE),
        vec![
            (
                Pack::String("code".into()),
                Pack::String("Neo.DatabaseError.General.UnknownError".into()),
            ),
            (
                Pack::String("message".into()),
                Pack::String(INTERNAL_MESSAGE.into()),
            ),
        ]
    );
}

/// Two engine messages ADR-0307 passes through verbatim, pinned by their
/// text; the table above pins the same property for every row over the
/// wire.
#[test]
fn conflict_and_capacity_messages_pass_through_verbatim() {
    for (e, message) in [
        (relate::Error::conflict(), "write-write conflict"),
        (
            relate::Error::capacity(7, 5, 1),
            "capacity exceeded: used=7 limit=5 requested=1 (raise --logical-graph-size-limit)",
        ),
    ] {
        let fields = wire_failure(&e);
        assert_eq!(field(&fields, "message"), message, "{e:?}");
    }
}

/// ADR-0138: ProcedureNotFound maps to Neo4j's procedure code, and only the
/// typed variant does — a syntax error whose text merely resembles the
/// pinned shape keeps the syntax-error code (ADR-0307).
#[test]
fn procedure_not_found_maps_to_the_neo4j_code() {
    assert_eq!(
        PROCEDURE_NOT_FOUND_CODE,
        "Neo.ClientError.Procedure.ProcedureNotFound"
    );
    assert_eq!(
        field(
            &wire_failure(&relate::Error::procedure_not_found("dbms.noSuchProc")),
            "code"
        ),
        PROCEDURE_NOT_FOUND_CODE
    );

    // Only the typed variant does: a syntax error whose text merely
    // resembles the pinned shape keeps the syntax-error code (ADR-0307).
    for msg in ["unexpected end of input", "ProcedureNotFound: dbms.x"] {
        assert_eq!(
            field(&wire_failure(&relate::Error::syntax(msg)), "code"),
            SYNTAX_ERROR_CODE
        );
    }
    // Internal-class errors still genericize (ADR-0260).
    assert_eq!(
        field(&wire_failure(&relate::Error::internal("boom")), "code"),
        UNKNOWN_ERROR_CODE
    );
}

/// The shared wire-failure shape: the engine's own error text for `cypher`
/// (via [`engine_error`]), then `cypher` over the wire through the file's
/// canonical [`run`] — the FAILURE carries `code` and exactly that message.
fn assert_wire_failure(cypher: &str, code: &str) {
    let expected = engine_error(cypher);
    let mut client = client_with(ConnConfig::default());
    run(&mut client, cypher, map(vec![]), map(vec![]));
    let fields = failure_map(read_msg(&mut client));
    assert_eq!(field(&fields, "code"), code);
    assert_eq!(field(&fields, "message"), expected);
}

#[test]
fn engine_syntax_error_failure_is_verbatim() {
    assert_wire_failure(
        "THIS IS NOT CYPHER",
        "Neo.ClientError.Statement.SyntaxError",
    );
}

#[test]
fn procedure_not_found_failure_carries_the_neo4j_code_on_the_wire() {
    let expected = engine_error("CALL dbms.noSuchProc()");
    assert!(
        expected.contains("ProcedureNotFound"),
        "the engine must raise procedure-not-found: {expected}"
    );
    assert_wire_failure(
        "CALL dbms.noSuchProc()",
        "Neo.ClientError.Procedure.ProcedureNotFound",
    );
}

fn run(client: &mut TcpStream, cypher: &str, params: Pack, extra: Pack) {
    send_struct(
        client,
        0x10,
        vec![Pack::String(cypher.into()), params, extra],
    );
}

fn pull_all(client: &mut TcpStream) {
    send_struct(
        client,
        0x3F,
        vec![Pack::Map(vec![(Pack::String("n".into()), Pack::Int(-1))])],
    );
}

/// RUN fails with `code` and `message`; PULL is IGNORED; RESET recovers.
fn assert_run_fails(client: &mut TcpStream, code: &str, message: &str) {
    let fields = failure_map(read_msg(client));
    assert_eq!(field(&fields, "code"), code);
    assert_eq!(field(&fields, "message"), message);
    pull_all(client);
    assert_ignored(client, "a PULL after a failed RUN");
    send_struct(client, 0x0F, vec![]);
    success_map(read_msg(client));
}

/// The `neo4j-status-codes.bolt` behaviors over `handle_conn`: compile-time
/// failures and a server-side parameter rejection, each with its code.
#[test]
fn wire_failures_carry_neo4j_status_codes() {
    let mut client = client_with(ConnConfig::default());
    run(&mut client, "RETURN 1 +", map(vec![]), map(vec![]));
    let fields = failure_map(read_msg(&mut client));
    assert_eq!(
        field(&fields, "code"),
        "Neo.ClientError.Statement.SyntaxError"
    );
    send_struct(&mut client, 0x0F, vec![]);
    success_map(read_msg(&mut client));

    run(
        &mut client,
        "RETURN 1 AS n",
        map(vec![]),
        map(vec![("db", Pack::String("nosuchdb".into()))]),
    );
    assert_run_fails(
        &mut client,
        "Neo.ClientError.Database.DatabaseNotFound",
        "semantic error: DatabaseNotFound: Graph not found: nosuchdb",
    );

    run(
        &mut client,
        "RETURN $p AS p",
        map(vec![(
            "p",
            Pack::Struct {
                tag: 0x4E,
                fields: vec![Pack::Int(1), Pack::List(vec![]), Pack::Map(vec![])],
            },
        )]),
        map(vec![]),
    );
    assert_run_fails(
        &mut client,
        "Neo.ClientError.Request.Invalid",
        "unsupported parameter value for $p: Struct(0x4E)",
    );

    // A `USE` of an unknown graph is the same typed DatabaseNotFound.
    run(
        &mut client,
        "USE nosuchdb RETURN 1 AS n",
        map(vec![]),
        map(vec![]),
    );
    assert_run_fails(
        &mut client,
        "Neo.ClientError.Database.DatabaseNotFound",
        "semantic error: DatabaseNotFound: Graph not found: nosuchdb",
    );

    // Division by zero is the typed arithmetic failure; it is raised while
    // executing, so it arrives at the first PULL (ADR-0319).
    run(&mut client, "RETURN 1 / 0 AS v", map(vec![]), map(vec![]));
    success_map(read_msg(&mut client));
    pull_all(&mut client);
    let fields = failure_map(read_msg(&mut client));
    assert_eq!(
        field(&fields, "code"),
        "Neo.ClientError.Statement.ArithmeticError"
    );
    assert_eq!(field(&fields, "message"), "type error: / by zero");
}

/// ADR-0308 over the wire (`parameter-missing.bolt`): nothing executes, no
/// RECORD with null, PULL is IGNORED, RESET recovers, and the same RUN with
/// the parameter supplied succeeds.
#[test]
fn missing_parameter_fails_the_run_with_parameter_missing() {
    let mut client = client_with(ConnConfig::default());
    run(&mut client, "RETURN $p AS p", map(vec![]), map(vec![]));
    assert_run_fails(
        &mut client,
        "Neo.ClientError.Statement.ParameterMissing",
        "semantic error: ParameterMissing: Expected parameter(s): p",
    );
    run(
        &mut client,
        "RETURN $p AS p",
        map(vec![("p", Pack::Int(1))]),
        map(vec![]),
    );
    success_map(read_msg(&mut client));
    pull_all(&mut client);
    assert_eq!(
        read_msg(&mut client),
        Pack::Struct {
            tag: 0x71,
            fields: vec![Pack::List(vec![Pack::Int(1)])],
        }
    );
    success_map(read_msg(&mut client));
}

/// The `--max-result-bytes` cap is the non-retryable memory code.
#[test]
fn result_cap_failure_is_transaction_out_of_memory() {
    let mut client = client_with(ConnConfig {
        limits: ConnLimits {
            max_result_bytes: 20,
            ..ConnLimits::default()
        },
        ..Default::default()
    });
    run(
        &mut client,
        "RETURN 'abcdefghijklmnopqrstuvwxyz' AS s",
        map(vec![]),
        map(vec![]),
    );
    assert_run_fails(
        &mut client,
        "Neo.ClientError.General.TransactionOutOfMemoryError",
        "query result exceeds max-result-bytes limit of 20 bytes",
    );
}

/// A streamed result whose later batch exceeds the cap closes with the
/// out-of-memory FAILURE and hands the engine connection back: the next
/// statement on the session runs (ADR-0682).
#[test]
fn a_streamed_batch_over_the_cap_leaves_the_session_usable() {
    let mut client = client_with(ConnConfig {
        limits: ConnLimits {
            max_result_bytes: 100_000,
            ..ConnLimits::default()
        },
        ..Default::default()
    });
    let long = "x".repeat(200);
    run(
        &mut client,
        &format!(
            "UNWIND range(1, 3000) AS i RETURN CASE WHEN i > 1024 THEN '{long}' ELSE '' END AS s"
        ),
        map(vec![]),
        map(vec![]),
    );
    success_map(read_msg(&mut client));
    pull_all(&mut client);
    // The first batch's RECORDs, then the FAILURE at the batch that is over.
    let fields = loop {
        match read_msg(&mut client) {
            Pack::Struct { tag: 0x71, .. } => {}
            other => break failure_map(other),
        }
    };
    assert_eq!(
        field(&fields, "code"),
        "Neo.ClientError.General.TransactionOutOfMemoryError"
    );
    send_struct(&mut client, 0x0F, vec![]);
    success_map(read_msg(&mut client));
    run(&mut client, "RETURN 1 AS n", map(vec![]), map(vec![]));
    success_map(read_msg(&mut client));
    pull_all(&mut client);
    assert_eq!(
        read_msg(&mut client),
        Pack::Struct {
            tag: 0x71,
            fields: vec![Pack::List(vec![Pack::Int(1)])],
        }
    );
    success_map(read_msg(&mut client));
}

#[test]
fn workspace_refusal_is_only_the_logical_workspace_limit() {
    use crate::protocol::QueryOutcome;
    let retryable = relate::Error::resource_limit(
        relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
        4096,
        true,
    );
    let blocked = relate::Error::resource_limit(
        relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
        4096,
        false,
    );
    let draining = relate::Error::resource_limit(relate::Error::WRITER_DRAINING, 0, true);
    assert_eq!(
        workspace_refusal(&retryable),
        Some(QueryOutcome::RetryableRefusal)
    );
    assert_eq!(
        workspace_refusal(&blocked),
        Some(QueryOutcome::NonRetryableRefusal)
    );
    assert_eq!(workspace_refusal(&draining), None);
    assert_eq!(
        workspace_refusal(&relate::Error::Capacity {
            used: 1,
            limit: 1,
            kind: relate::CapacityKind::Graph { requested: 1 },
        }),
        None
    );
    assert_eq!(workspace_refusal(&relate::Error::syntax("nope")), None);
}

/// The Bolt 6.0 FAILURE shape (ADR-1018 decision 6) against the classic
/// 4.4/5.4 bytes beside it: the 6.0 map carries `neo4j_code`, `message`,
/// `gql_status`, `description` and `diagnostic_record` (never `code`), from
/// the engine's one status table, while 4.4 and 5.4 keep their exact bytes.
mod bolt6_failure {
    use super::*;
    use crate::dialect::Dialect;
    use crate::testutil::connected_client_at;
    use crate::version::BoltVersion;
    use relate_error::{client_message, gql_status};

    fn wire_bytes(dialect: Dialect, e: &relate::Error) -> Vec<u8> {
        let mut buf: Vec<u8> = Vec::new();
        send_engine_failure(&mut buf, e, dialect).unwrap();
        buf
    }

    fn keys(fields: &Pack) -> Vec<&str> {
        let Pack::Map(entries) = fields else {
            panic!("failure metadata is a map: {fields:?}");
        };
        entries
            .iter()
            .map(|(k, _)| k.as_str().expect("a FAILURE key is a string"))
            .collect()
    }

    fn entry<'a>(fields: &'a Pack, key: &str) -> &'a Pack {
        fields
            .get(key)
            .unwrap_or_else(|| panic!("missing FAILURE key {key}: {fields:?}"))
    }

    /// One row per error-class group: the engine status code, the
    /// class-level GQLSTATUS the status table gives, its canonical
    /// description and the diagnostic record's `_classification`.
    #[test]
    fn every_class_group_carries_the_six_zero_failure_shape() {
        use relate::{ArithmeticFailure, Error as E};
        let rows: Vec<(E, &str, &str, &str, &str)> = vec![
            (
                E::syntax("parse error"),
                "Neo.ClientError.Statement.SyntaxError",
                "42001",
                "error: syntax error or access rule violation - invalid syntax",
                "CLIENT_ERROR",
            ),
            (
                E::database_not_found("nope"),
                "Neo.ClientError.Database.DatabaseNotFound",
                "42001",
                "error: syntax error or access rule violation - invalid syntax",
                "CLIENT_ERROR",
            ),
            (
                E::procedure_not_found("dbms.noSuchProc"),
                "Neo.ClientError.Procedure.ProcedureNotFound",
                "42N08",
                "error: syntax error or access rule violation - no such procedure",
                "CLIENT_ERROR",
            ),
            (
                E::ty("expected number"),
                "Neo.ClientError.Statement.TypeError",
                "22G03",
                "error: data exception - invalid value type",
                "CLIENT_ERROR",
            ),
            (
                E::arithmetic(ArithmeticFailure::DivisionByZero),
                "Neo.ClientError.Statement.ArithmeticError",
                "22012",
                "error: data exception - division by zero",
                "CLIENT_ERROR",
            ),
            (
                E::conflict(),
                "Neo.TransientError.Transaction.Outdated",
                "40000",
                "error: transaction rollback",
                "TRANSIENT_ERROR",
            ),
            (
                E::capacity(7, 5, 1),
                "Neo.ClientError.General.TransactionOutOfMemoryError",
                "51N73",
                "error: system configuration or operation exception - transaction memory limit reached",
                "CLIENT_ERROR",
            ),
            (
                E::internal("boom"),
                "Neo.DatabaseError.General.UnknownError",
                "50N42",
                "error: general processing exception - unexpected error",
                "DATABASE_ERROR",
            ),
        ];
        for (e, code, gql, description, classification) in rows {
            let fields = wire_failure_at(Dialect::at_6_0(), &e);
            assert_eq!(
                keys(&fields),
                [
                    "neo4j_code",
                    "message",
                    "gql_status",
                    "description",
                    "diagnostic_record"
                ],
                "{e:?}"
            );
            assert_eq!(field(&fields, "neo4j_code"), code, "{e:?}");
            assert_eq!(
                field(&fields, "message"),
                client_message(&e).as_ref(),
                "{e:?}"
            );
            assert_eq!(field(&fields, "gql_status"), gql, "{e:?}");
            assert_eq!(field(&fields, "description"), description, "{e:?}");
            assert_eq!(gql_status(&e).description, description, "{e:?}");
            let record = entry(&fields, "diagnostic_record");
            assert_eq!(
                keys(record),
                ["_classification"],
                "{e:?} carries no position"
            );
            assert_eq!(field(record, "_classification"), classification, "{e:?}");
            // The five status codes the assertions above read come from the
            // engine's one table, never from `error_info`'s condition code.
            assert_eq!(gql_status(&e).gql_status, gql, "{e:?}");
        }
    }

    /// The diagnostic record's `_classification` is derived from
    /// `error_info`'s code, so it cannot drift from the class the engine
    /// already reports: every engine error class yields the value the
    /// removed status-table column pinned.
    #[test]
    fn every_engine_class_keeps_the_removed_classification() {
        use relate::folder_codec::{CodecError, CodecResolveError};
        use relate::{ArgumentFault, ArithmeticFailure, Error as E};
        use relate_error::ErrorKind;

        let client = [
            E::syntax("x"),
            E::semantic("x"),
            // A nested class carrying its own code reports the class too.
            E::semantic("EntityNotFound: x"),
            E::execution("x"),
            E::procedure_not_found("dbms.noSuchProc"),
            E::procedure_call("x"),
            E::parameter_missing("p"),
            E::database_not_found("db"),
            E::argument_error("x"),
            E::argument_value_kind(ErrorKind::NumberOutOfRange, "x"),
            E::argument_value_fault(ArgumentFault::InvalidDimension, "x"),
            E::argument_value_fault(ArgumentFault::UnknownCrs, "x"),
            E::argument_value_fault(ArgumentFault::InvalidLatitude, "x"),
            E::argument_value_fault(ArgumentFault::NonFiniteCoordinate, "x"),
            E::argument_value_fault(ArgumentFault::Overflow, "x"),
            E::argument_value_fault(ArgumentFault::MalformedPath, "x"),
            E::argument_value_fault(ArgumentFault::WrongType, "x"),
            E::argument_value_fault(ArgumentFault::General(ErrorKind::NumberOutOfRange), "x"),
            E::ty("x"),
            E::type_error("x"),
            E::invalid_argument_type("x"),
            E::vector_dimension_mismatch("idx", 3, 4),
            E::truncation_unit_too_small("x"),
            E::truncation_unit_too_large("x"),
            E::arithmetic(ArithmeticFailure::DivisionByZero),
            E::arithmetic(ArithmeticFailure::ModuloByZero),
            E::arithmetic(ArithmeticFailure::RoundingNecessary),
            E::uniqueness_violation("u", "U", ["k"]),
            E::codec_refused("markdown", CodecError::unsupported("x")),
            E::cancelled(),
            E::timed_out(std::time::Duration::from_secs(1), false),
            E::timed_out(std::time::Duration::from_secs(1), true),
            E::capacity(7, 5, 1),
            E::resource_limit(E::CONCURRENT_LOGICAL_WORKSPACE_LIMIT, 16, false),
            E::WrongIndexType {
                index: "idx".into(),
                existing_kind: "RANGE",
                expected_kind: "TEXT",
                owned_by_constraint: false,
            },
            E::constraint_creation_failed("x"),
        ];
        let transient = [
            E::conflict(),
            E::resource_limit(E::CONCURRENT_LOGICAL_WORKSPACE_LIMIT, 16, true),
        ];
        let database = [
            E::codec_refused("markdown", CodecError::malformed("x")),
            E::CodecUnresolved(CodecResolveError::Unavailable { name: "x".into() }),
            E::internal("x"),
            E::storage("x"),
            E::io("x"),
            E::Locked("x".into()),
            E::DestinationExists {
                verb: None,
                detail: None,
            },
            E::StoreNotFound { detail: None },
        ];
        let groups: [(&[E], &str); 3] = [
            (&client, "CLIENT_ERROR"),
            (&transient, "TRANSIENT_ERROR"),
            (&database, "DATABASE_ERROR"),
        ];
        for (errors, expected) in groups {
            for e in errors {
                let fields = wire_failure_at(Dialect::at_6_0(), e);
                let record = entry(&fields, "diagnostic_record");
                assert_eq!(field(record, "_classification"), expected, "{e:?}");
            }
        }
    }

    /// A located error keeps its position — inside `diagnostic_record` as
    /// `_position`, in the probe's key order — and the message keeps the
    /// suffix; there is no top-level `position` and no `code` or `cause`.
    #[test]
    fn a_located_six_zero_failure_keeps_the_position_in_the_diagnostic_record() {
        let located = relate::Error::semantic("bad")
            .at(relate::Span::new(7, 8))
            .resolve_position("RETURN 1");
        let fields = wire_failure_at(Dialect::at_6_0(), &located);
        assert_eq!(
            field(&fields, "message"),
            "semantic error: bad (line 1, column 8 (offset: 7))"
        );
        let record = entry(&fields, "diagnostic_record");
        assert_eq!(keys(record), ["_classification", "_position"]);
        let position = entry(record, "_position");
        assert_eq!(keys(position), ["line", "offset", "column"]);
        assert_eq!(entry(position, "line"), &Pack::Int(1));
        assert_eq!(entry(position, "offset"), &Pack::Int(7));
        assert_eq!(entry(position, "column"), &Pack::Int(8));
        for absent in ["code", "position", "cause"] {
            assert!(
                !keys(&fields).contains(&absent),
                "{absent} must not ride a 6.0 FAILURE"
            );
        }
    }

    /// 4.4 and 5.4 keep the classic bytes: their FAILURE frames are
    /// byte-identical to each other, carry `code` and no GQL key, and do
    /// not move with the 6.0 shape.
    #[test]
    fn classic_failure_bytes_are_identical_at_four_four_and_five_four() {
        use relate::Error as E;
        for e in [
            E::syntax("parse error"),
            E::database_not_found("nope"),
            E::internal("boom"),
        ] {
            let at_44 = wire_bytes(Dialect::plain_44(), &e);
            let at_54 = wire_bytes(Dialect::at_5_4(), &e);
            assert_eq!(at_44, at_54, "{e:?}: 4.4 and 5.4 bytes differ");
            let fields = failure_map(read_msg(&mut &at_44[..]));
            assert_eq!(keys(&fields), ["code", "message"], "{e:?}");
            assert_ne!(
                at_44,
                wire_bytes(Dialect::at_6_0(), &e),
                "{e:?}: the 6.0 shape must not reach 4.4"
            );
        }
    }

    /// The failed-state and RESET flows are the dialect's message flow, not
    /// the FAILURE's shape: at 4.4 and 5.4 a failing RUN leaves the session
    /// FAILED, PULL is IGNORED and RESET answers SUCCESS.
    #[test]
    fn failed_state_and_reset_flow_is_unchanged() {
        for version in [BoltVersion::V4_4, BoltVersion::V5_4] {
            let mut client = connected_client_at(version);
            run(&mut client, "RETURN $p AS p", map(vec![]), map(vec![]));
            assert_run_fails(
                &mut client,
                "Neo.ClientError.Statement.ParameterMissing",
                "semantic error: ParameterMissing: Expected parameter(s): p",
            );
        }
    }
}
