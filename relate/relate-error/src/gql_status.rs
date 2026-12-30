//! The GQL status record a Bolt 6.0 FAILURE carries (ADR-1018 decision 6):
//! one row per engine error class — its `gql_status` and the status's
//! canonical description.
//!
//! [`error_info`](crate::error_info) stays the engine's one classification
//! for the ABI and HTTP surfaces: the Neo4j code, the stage and the
//! transient test. Its `gql_status` is the *condition* code those surfaces
//! report (42N00 for an unknown graph, 22N20 for a point's bad
//! dimensionality). Live's 6.0 FAILURE carries the class-level status at the
//! top and the specific condition in a `cause`; the engine raises no
//! separate inner cause, so the FAILURE's status is the live status each
//! class raises at its own site — pinned from the 2026.11.0 probe for the
//! syntax, unknown-graph, procedure and division classes, and the status
//! code's canonical description (Neo4j's status-codes table) for the rest.
//! The argument-fault and truncation rows live here so the two columns
//! cannot drift: [`error_info`](crate::error_info) reads their codes from
//! this table.
//!
//! The diagnostic record's `_classification` is not a row here: it is the
//! class `error_info`'s `neo4j_code` already names (`Neo.ClientError`,
//! `Neo.TransientError`, `Neo.DatabaseError`), so the Bolt 6.0 FAILURE
//! derives it from that code rather than from a second table.

use relate_core::{ArgumentFault, ArithmeticFailure, Error, TruncationCondition};
use relate_model::folder_codec::CodecErrorKind;

use crate::nested_class::{
    GQLSTATUS_CONSTRAINT_CREATION_FAILED, GQLSTATUS_GENERAL, GQLSTATUS_INTERNAL,
    GQLSTATUS_TRUNCATION_UNIT_TOO_LARGE, GQLSTATUS_TRUNCATION_UNIT_TOO_SMALL, GQLSTATUS_TYPE,
};

/// One engine error class's GQL status record (ADR-1018 decision 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GqlStatus {
    /// The five-character GQLSTATUS the FAILURE carries.
    pub gql_status: &'static str,
    /// The status's canonical description: its class phrase and condition
    /// name. Live appends an instance sentence; the engine's `message`
    /// already carries the instance detail.
    pub description: &'static str,
}

const fn status(gql_status: &'static str, description: &'static str) -> GqlStatus {
    GqlStatus {
        gql_status,
        description,
    }
}

// The table: one row per status the FAILURE can carry. The four probed rows
// (`42001`, `52N37`, `22012` and the unknown-graph top-level `42001`) are
// the 6.0 probe's; every other description is Neo4j's status-codes table.
const SYNTAX: GqlStatus = status(
    "42001",
    "error: syntax error or access rule violation - invalid syntax",
);
const NO_SUCH_PROCEDURE: GqlStatus = status(
    "42N08",
    "error: syntax error or access rule violation - no such procedure",
);
const MISSING_PARAMETER: GqlStatus = status(
    "42N81",
    "error: syntax error or access rule violation - missing request parameter",
);
const GENERAL: GqlStatus = status(
    GQLSTATUS_GENERAL,
    "error: syntax error or access rule violation",
);
const PROCEDURE_CALL: GqlStatus = status(
    "52N37",
    "error: procedure exception - procedure execution error",
);
const TYPE: GqlStatus = status(GQLSTATUS_TYPE, "error: data exception - invalid value type");
const POINT_DIMENSION: GqlStatus = status(
    "22N20",
    "error: data exception - invalid spatial value dimensions",
);
const POINT_CRS: GqlStatus = status(
    "22N21",
    "error: data exception - unsupported coordinate reference system",
);
const POINT_LATITUDE: GqlStatus = status("22N23", "error: data exception - invalid latitude value");
const POINT_COORDINATE: GqlStatus = status(
    "22N24",
    "error: data exception - invalid coordinate arguments",
);
const OVERFLOW: GqlStatus = status("22N28", "error: data exception - overflow error");
const MALFORMED_PATH: GqlStatus = status("22G0Z", "error: data exception - malformed path");
const TRUNCATION_TOO_SMALL: GqlStatus = status(
    GQLSTATUS_TRUNCATION_UNIT_TOO_SMALL,
    "error: data exception - invalid date, time, or datetime function field name",
);
const TRUNCATION_TOO_LARGE: GqlStatus =
    status(GQLSTATUS_TRUNCATION_UNIT_TOO_LARGE, "error: data exception");
const DATA_EXCEPTION: GqlStatus = status("22000", "error: data exception");
const DIVISION_BY_ZERO: GqlStatus = status("22012", "error: data exception - division by zero");
const UNIQUENESS_VIOLATION: GqlStatus = status(
    "22N79",
    "error: data exception - property uniqueness constraint violated",
);
const WRONG_INDEX_TYPE: GqlStatus = status("22NCG", "error: data exception - wrong index type");
const TRANSACTION_ROLLBACK: GqlStatus = status("40000", "error: transaction rollback");
const MEMORY_POOL: GqlStatus = status(
    "51N72",
    "error: system configuration or operation exception - memory pool out of memory",
);
const MEMORY_LIMIT: GqlStatus = status(
    "51N73",
    "error: system configuration or operation exception - transaction memory limit reached",
);
const CONSTRAINT_CREATION_FAILED: GqlStatus = status(
    GQLSTATUS_CONSTRAINT_CREATION_FAILED,
    "error: general processing exception - constraint creation failed",
);
const UNEXPECTED: GqlStatus = status(
    GQLSTATUS_INTERNAL,
    "error: general processing exception - unexpected error",
);

/// The GQL status of a truncation condition ([`TruncationCondition`]): the
/// too-small family's documented `22G05`, the too-large one's generic
/// `22000` (live-probed 2026-12-04).
pub(crate) fn truncation_condition_status(condition: TruncationCondition) -> GqlStatus {
    match condition {
        TruncationCondition::TooSmall => TRUNCATION_TOO_SMALL,
        TruncationCondition::TooLarge => TRUNCATION_TOO_LARGE,
    }
}

/// The GQL status of a run-time argument rejection's per-site fault
/// ([`ArgumentFault`]): the site's own status, or the type family's for a
/// wrong-typed argument, or the general code for a kind-carrying site.
pub(crate) fn argument_fault_status(fault: ArgumentFault) -> GqlStatus {
    match fault {
        ArgumentFault::InvalidDimension => POINT_DIMENSION,
        ArgumentFault::UnknownCrs => POINT_CRS,
        ArgumentFault::InvalidLatitude => POINT_LATITUDE,
        ArgumentFault::NonFiniteCoordinate => POINT_COORDINATE,
        ArgumentFault::Overflow => OVERFLOW,
        ArgumentFault::MalformedPath => MALFORMED_PATH,
        ArgumentFault::WrongType => TYPE,
        ArgumentFault::General(_) => GENERAL,
    }
}

/// The GQL status record for an engine error (ADR-1018 decision 6): the
/// code and canonical description a Bolt 6.0 FAILURE carries. Exhaustive on
/// purpose: a new engine variant does not compile until its FAILURE row is
/// decided here, and no row falls back to a default.
///
/// ```
/// use relate_error::gql_status;
///
/// let e = relate_core::Error::database_not_found("nope");
/// let status = gql_status(&e);
/// assert_eq!(status.gql_status, "42001");
/// assert_eq!(
///     status.description,
///     "error: syntax error or access rule violation - invalid syntax"
/// );
/// ```
pub fn gql_status(e: &Error) -> GqlStatus {
    match e.unlocated() {
        Error::Located { .. } => unreachable!("unlocated() peels every Located"),
        Error::Syntax(_) | Error::DatabaseNotFound { .. } => SYNTAX,
        Error::ProcedureNotFound { .. } => NO_SUCH_PROCEDURE,
        Error::ParameterMissing(_) => MISSING_PARAMETER,
        Error::ArgumentError(_) => GENERAL,
        Error::ArgumentValue { fault, .. } => argument_fault_status(*fault),
        Error::ProcedureCall(_) => PROCEDURE_CALL,
        Error::Type(_)
        | Error::TypeError(_)
        | Error::InvalidArgumentType(_)
        | Error::VectorDimensionMismatch { .. } => TYPE,
        Error::TruncationUnit { condition, .. } => truncation_condition_status(*condition),
        Error::Arithmetic(ArithmeticFailure::DivisionByZero | ArithmeticFailure::ModuloByZero) => {
            DIVISION_BY_ZERO
        }
        Error::Arithmetic(ArithmeticFailure::RoundingNecessary) => DATA_EXCEPTION,
        Error::UniquenessViolation { .. } => UNIQUENESS_VIOLATION,
        Error::CodecRefused { error, .. } => match error.kind {
            CodecErrorKind::Unsupported => GENERAL,
            CodecErrorKind::Malformed => UNEXPECTED,
        },
        Error::CodecUnresolved(_) => UNEXPECTED,
        Error::Cancelled | Error::TimedOut { .. } => GENERAL,
        Error::Conflict => TRANSACTION_ROLLBACK,
        Error::Capacity { .. } => MEMORY_LIMIT,
        Error::ResourceLimit { retryable, .. } => {
            if *retryable {
                MEMORY_POOL
            } else {
                MEMORY_LIMIT
            }
        }
        Error::WrongIndexType { .. } => WRONG_INDEX_TYPE,
        Error::Semantic(_) | Error::Execution(_) => GENERAL,
        Error::ConstraintCreationFailed { .. } => CONSTRAINT_CREATION_FAILED,
        Error::Internal(_)
        | Error::Storage(_)
        | Error::Io(_)
        | Error::Locked(_)
        | Error::DestinationExists { .. }
        | Error::StoreNotFound { .. } => UNEXPECTED,
    }
}

#[cfg(test)]
mod tests;
