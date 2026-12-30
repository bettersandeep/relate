//! Tests for the Bolt 6.0 GQL status table (ADR-1018 decision 6).

use super::*;
use relate_core::ErrorKind;
use relate_model::folder_codec::{CodecError, CodecResolveError};

/// The probe's top-level FAILURE records (Neo4j 2026.11.0): the classes
/// whose status and description the 6.0 reference exchange pins, byte for
/// byte.
#[test]
fn gql_status_pins_the_probed_failure_classes() {
    let rows = [
        (
            Error::syntax("Invalid input ''"),
            "42001",
            "error: syntax error or access rule violation - invalid syntax",
        ),
        (
            Error::database_not_found("nope"),
            // Live sends the class status for an unknown graph, the specific
            // 42N00 condition riding the cause.
            "42001",
            "error: syntax error or access rule violation - invalid syntax",
        ),
        (
            Error::procedure_call("Invalid call signature"),
            "52N37",
            "error: procedure exception - procedure execution error",
        ),
        (
            Error::arithmetic(ArithmeticFailure::DivisionByZero),
            "22012",
            "error: data exception - division by zero",
        ),
    ];
    for (e, code, description) in rows {
        let status = gql_status(&e);
        assert_eq!(status.gql_status, code, "{e}");
        assert_eq!(status.description, description, "{e}");
    }
}

/// Every engine class carries a row: the exhaustive match makes an unmapped
/// class a compile error, and this roster pins that each class yields a
/// well-formed record.
#[test]
fn gql_status_maps_every_engine_class() {
    let classes = [
        Error::syntax("x"),
        Error::semantic("x"),
        Error::execution("x"),
        Error::procedure_not_found("dbms.noSuchProc"),
        Error::procedure_call("x"),
        Error::parameter_missing("p"),
        Error::database_not_found("db"),
        Error::argument_error("x"),
        Error::argument_value_kind(ErrorKind::NumberOutOfRange, "x"),
        Error::argument_value_fault(ArgumentFault::InvalidDimension, "x"),
        Error::argument_value_fault(ArgumentFault::Overflow, "x"),
        Error::argument_value_fault(ArgumentFault::WrongType, "x"),
        Error::argument_value_fault(ArgumentFault::General(ErrorKind::NumberOutOfRange), "x"),
        Error::ty("x"),
        Error::type_error("x"),
        Error::invalid_argument_type("x"),
        Error::vector_dimension_mismatch("idx", 3, 4),
        Error::truncation_unit_too_small("x"),
        Error::truncation_unit_too_large("x"),
        Error::arithmetic(ArithmeticFailure::DivisionByZero),
        Error::arithmetic(ArithmeticFailure::ModuloByZero),
        Error::arithmetic(ArithmeticFailure::RoundingNecessary),
        Error::uniqueness_violation("u", "U", ["k"]),
        Error::codec_refused("markdown", CodecError::unsupported("x")),
        Error::codec_refused("markdown", CodecError::malformed("x")),
        Error::CodecUnresolved(CodecResolveError::Unavailable { name: "x".into() }),
        Error::cancelled(),
        Error::timed_out(std::time::Duration::from_secs(1), false),
        Error::conflict(),
        Error::capacity(7, 5, 1),
        Error::resource_limit(Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT, 16, true),
        Error::resource_limit(Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT, 16, false),
        Error::WrongIndexType {
            index: "idx".into(),
            existing_kind: "RANGE",
            expected_kind: "TEXT",
            owned_by_constraint: false,
        },
        Error::constraint_creation_failed("x"),
        Error::internal("x"),
        Error::storage("x"),
        Error::io("x"),
        Error::Locked("x".into()),
        Error::DestinationExists {
            verb: None,
            detail: None,
        },
        Error::StoreNotFound { detail: None },
    ];
    for e in &classes {
        let status = gql_status(e);
        assert_eq!(status.gql_status.len(), 5, "{e}: {}", status.gql_status);
        assert!(
            status.gql_status.bytes().all(|b| b.is_ascii_alphanumeric()),
            "{e}: {}",
            status.gql_status
        );
        assert!(status.description.starts_with("error: "), "{e}");
    }
}

/// The argument-fault and truncation codes are the ones `error_info` reports:
/// the classification reads them from this table, so the two cannot drift.
#[test]
fn gql_status_argument_and_truncation_rows_agree_with_error_info() {
    let faults = [
        ArgumentFault::InvalidDimension,
        ArgumentFault::UnknownCrs,
        ArgumentFault::InvalidLatitude,
        ArgumentFault::NonFiniteCoordinate,
        ArgumentFault::Overflow,
        ArgumentFault::MalformedPath,
        ArgumentFault::WrongType,
        ArgumentFault::General(ErrorKind::NumberOutOfRange),
    ];
    for fault in faults {
        let e = Error::argument_value_fault(fault, "x");
        assert_eq!(
            gql_status(&e).gql_status,
            crate::error_info(&e).gql_status,
            "{fault:?}"
        );
    }
    for e in [
        Error::truncation_unit_too_small("x"),
        Error::truncation_unit_too_large("x"),
    ] {
        assert_eq!(
            gql_status(&e).gql_status,
            crate::error_info(&e).gql_status,
            "{e}"
        );
    }
}
