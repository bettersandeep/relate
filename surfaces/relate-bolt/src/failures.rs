//! Bolt FAILURE rendering: the Neo4j status codes the server sends
//! (ADR-0307), the engine-error classification at the trust boundary
//! (ADR-0260) and the wire senders for FAILURE and IGNORED messages.
//!
//! ADR-0502 §2: the classification itself — the code, the stage, the
//! retryable verdict — is single-sourced in the engine
//! (`relate_error::error_info`); this module renders it onto the Bolt
//! wire. The engine-classification code constants live there too; the two
//! codes below are this transport's own (authentication and request
//! shape), never an engine error's.

use std::io::Write;

use relate_error::{
    client_message, error_info, gql_status, log_internal_original, TRANSACTION_OUT_OF_MEMORY_CODE,
    TRANSACTION_TIMED_OUT_CODE, UNKNOWN_ERROR_CODE,
};
use relate_model::wire::{notification_keys, status_keys};

use crate::dialect::Dialect;
use crate::packstream::{encode_error, try_struct_msg, DecodeLimit, Pack};

/// The `code` sent when authentication is required or fails (ADR-0126): the
/// Neo4j code drivers branch on.
pub(crate) const UNAUTHORIZED_CODE: &str = "Neo.ClientError.Security.Unauthorized";
pub(crate) const REQUEST_INVALID_CODE: &str = "Neo.ClientError.Request.Invalid";

/// The code-only FAILUREs the session raises itself — a refused credential,
/// a malformed request, a capped or abandoned result. Every one names its
/// Neo4j code, its GQL status and its description in the one exhaustive
/// match below, so a code cannot be sent without its Bolt 6.0 shape
/// (ADR-1018 decision 6). Engine errors are not here: they classify through
/// [`relate_error::error_info`] and render through [`gql_failure_metadata`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CodeFailure {
    /// A missing or rejected credential (ADR-0126, ADR-0484 decision 4).
    Unauthorized,
    /// A request the negotiated version cannot accept: a malformed field, a
    /// message shape refusal, an out-of-range telemetry `api`.
    RequestInvalid,
    /// A result over `--max-result-bytes` (ADR-0110).
    TransactionOutOfMemory,
    /// A result stream abandoned past the idle timeout.
    TransactionTimedOut,
    /// An out-of-range TELEMETRY `api` (ADR-0484 decision 5), the probed
    /// live class.
    UnknownError,
}

impl CodeFailure {
    /// Every failure, for the shape-completeness tests.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 5] = [
        Self::Unauthorized,
        Self::RequestInvalid,
        Self::TransactionOutOfMemory,
        Self::TransactionTimedOut,
        Self::UnknownError,
    ];

    /// The Neo4j code: the classic 4.4/5.4 FAILURE's `code`, and the 6.0
    /// FAILURE's `neo4j_code`.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Unauthorized => UNAUTHORIZED_CODE,
            Self::RequestInvalid => REQUEST_INVALID_CODE,
            Self::TransactionOutOfMemory => TRANSACTION_OUT_OF_MEMORY_CODE,
            Self::TransactionTimedOut => TRANSACTION_TIMED_OUT_CODE,
            Self::UnknownError => UNKNOWN_ERROR_CODE,
        }
    }

    /// The 6.0 FAILURE's `gql_status` and canonical `description`
    /// (ADR-1018 decision 6). A code the engine can also raise carries the
    /// status its engine error class carries, so the two paths agree:
    /// `Capacity`/a non-retryable cap → `51N73`, `TimedOut`/`Cancelled` →
    /// `42000`, the internal class → `50N42` (the engine's one status table,
    /// [`gql_status`]); the status-only codes take the surface's own rows —
    /// `42NFF` from the HTTP unauthorized status
    /// (`surfaces/relate-http/src/reply.rs`, `docs/api/http/spec.md`) and
    /// `42000` from the wire-refusal table (every [`RefusalClass`]).
    pub(crate) const fn gql(self) -> (&'static str, &'static str) {
        match self {
            // The 42-class phrase, the description the status table's
            // general row (`42000`) carries: no more specific condition
            // phrase for 42NFF exists in the tree.
            Self::Unauthorized => ("42NFF", "error: syntax error or access rule violation"),
            Self::RequestInvalid => ("42000", "error: syntax error or access rule violation"),
            Self::TransactionOutOfMemory => (
                "51N73",
                "error: system configuration or operation exception - \
                 transaction memory limit reached",
            ),
            Self::TransactionTimedOut => ("42000", "error: syntax error or access rule violation"),
            Self::UnknownError => (
                "50N42",
                "error: general processing exception - unexpected error",
            ),
        }
    }
}

/// The delay before a failed HELLO's Unauthorized FAILURE is sent
/// (ADR-0139): bounds online guessing of a preset credential to one attempt
/// per connection per second. A successful HELLO is answered immediately.
pub(crate) const FAILED_HELLO_DELAY_MS: u64 = 1000;

/// The worked example of the open-limit text: one row of three integer
/// fields costs about this many decoded bytes (the value-limit tests
/// bracket it between the over-budget and the admitted batches) ...
pub(crate) const EXAMPLE_ROW_DECODED_BYTES: usize = 230;
/// ... and this many rows make the example batch, whose size in MiB the
/// text derives from the two figures rather than restating it.
const EXAMPLE_ROWS: usize = 100_000;

/// The FAILURE text for a message over its decode limit: what was
/// measured, the limit, how the cost is counted, and what to do.
/// `at_least_bytes` is a lower bound — the decoder stops at the limit — so
/// the text says "at least" and rounds the figure down, never up.
pub(crate) fn decode_budget_message(
    at_least_bytes: usize,
    limit: DecodeLimit,
    wire_bytes: usize,
) -> String {
    const MIB: usize = 1024 * 1024;
    let limit_mib = limit.bytes() / MIB;
    let at_least_mib = at_least_bytes / MIB;
    let example_mib = (EXAMPLE_ROWS * EXAMPLE_ROW_DECODED_BYTES).div_ceil(MIB);
    let measured = format!(
        "Bolt message of {wire_bytes} bytes decodes to at least {at_least_mib} MiB of values, \
         over the per-message limit of {limit_mib} MiB"
    );
    match limit {
        DecodeLimit::PreAuth => format!(
            "{measured} that applies until the session is open (only a LOGON is accepted \
             before that, and it is a few kilobytes): authenticate first, then send the request."
        ),
        DecodeLimit::Open => format!(
            "{measured} (every value costs a fixed node plus its string bytes: a row of 3 \
             integer fields is about {EXAMPLE_ROW_DECODED_BYTES} bytes). Send fewer rows per \
             request: split the batch into smaller UNWIND chunks, for example {EXAMPLE_ROWS} \
             rows of 3 fields is about {example_mib} MiB."
        ),
    }
}

/// The two wire refusals the surface answers with a FAILURE instead of a
/// dropped connection. Each declares its text here and the code-only
/// FAILURE class it rides, so its Neo4j code and GQL status come from
/// [`CodeFailure`], never a second table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RefusalClass {
    /// A request whose values nest past the engine's value depth.
    RequestTooNested,
    /// A message whose payload passes the wire cap.
    MessageTooLarge,
}

impl RefusalClass {
    /// Every class, for the table-completeness test.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 2] = [Self::RequestTooNested, Self::MessageTooLarge];

    /// The code-only FAILURE this refusal is: both refusals are the
    /// request-shape failure, a ClientError drivers do not retry.
    pub(crate) const fn failure(self) -> CodeFailure {
        match self {
            Self::RequestTooNested | Self::MessageTooLarge => CodeFailure::RequestInvalid,
        }
    }

    /// The FAILURE message: the limit, and what to do.
    pub(crate) fn message(self) -> String {
        match self {
            Self::RequestTooNested => format!(
                "Bolt request too nested: a value nests more than {} levels. \
                 Flatten the parameter or send a shallower value.",
                relate::MAX_VALUE_DEPTH
            ),
            Self::MessageTooLarge => format!(
                "Bolt message too large: it exceeds the limit of {} bytes. \
                 Split the request into smaller messages; the connection closes after this reply.",
                relate_core::MAX_WIRE_MESSAGE_BYTES
            ),
        }
    }
}

pub(crate) fn failure_metadata(code: &str, message: &str) -> Vec<(Pack, Pack)> {
    vec![
        (Pack::String("code".into()), Pack::String(code.into())),
        (Pack::String("message".into()), Pack::String(message.into())),
    ]
}

/// The Neo4j class an `error_info` code's `Neo.<Class>.<Name>` prefix names
/// — the 6.0 FAILURE's `_classification` (ADR-1018 decision 6), read from
/// the engine's one classification (ADR-0502 §2) instead of a table of its
/// own.
enum Neo4jClass {
    Client,
    Transient,
    Database,
}

impl Neo4jClass {
    /// The class of `neo4j_code`: every code the engine's one
    /// classification and [`CodeFailure`] use begins with one of the three
    /// classes.
    fn of(neo4j_code: &str) -> Self {
        if neo4j_code.starts_with("Neo.ClientError") {
            Neo4jClass::Client
        } else if neo4j_code.starts_with("Neo.TransientError") {
            Neo4jClass::Transient
        } else if neo4j_code.starts_with("Neo.DatabaseError") {
            Neo4jClass::Database
        } else {
            unreachable!("a Neo4j code names a Neo4j class: {neo4j_code}")
        }
    }

    /// The diagnostic record's `_classification` spelling (ADR-1018
    /// decision 6): the one rendering both the engine-error and the
    /// code-only 6.0 FAILURE consume.
    const fn classification(self) -> &'static str {
        match self {
            Neo4jClass::Client => "CLIENT_ERROR",
            Neo4jClass::Transient => "TRANSIENT_ERROR",
            Neo4jClass::Database => "DATABASE_ERROR",
        }
    }
}

/// The three coordinates a [`relate::Position`] carries on the wire, so each
/// FAILURE shape can pin its element order in one place: the classic
/// `position` map leads `line`, `column`, `offset`; the GQL `_position` map
/// leads `line`, `offset`, `column` (ADR-0824, ADR-1018 decision 6).
#[derive(Clone, Copy)]
enum PositionField {
    Line,
    Column,
    Offset,
}

/// The structured position map both FAILURE shapes carry, built from `order`
/// so the classic `position` and the GQL `_position` share one body and pin
/// only their element order (ADR-0824, ADR-1018 decision 6).
fn position_map(position: &relate::Position, order: [PositionField; 3]) -> Pack {
    let int = |n: usize| Pack::Int(i64::try_from(n).expect("a statement position fits i64"));
    Pack::Map(
        order
            .into_iter()
            .map(|field| {
                let (key, value) = match field {
                    PositionField::Line => ("line", position.line),
                    PositionField::Column => ("column", position.column),
                    PositionField::Offset => ("offset", position.offset),
                };
                (Pack::String(key.into()), int(value))
            })
            .collect(),
    )
}

/// The one Bolt 6.0 FAILURE builder (ADR-1018 decision 6): `neo4j_code`,
/// `message`, `gql_status`, `description` and `diagnostic_record`, never the
/// 5.4 `code`, so an engine error and a code-only failure cannot disagree
/// about the shape or its key order. The diagnostic record leads with
/// `_classification`, the class `neo4j_code` names ([`Neo4jClass`]), and
/// then the caller's extra entries (`_position` for a located engine error;
/// none for a code-only failure with no position). `cause` is absent: the
/// engine raises no separate inner cause, so the status row is the error's
/// own.
fn gql_failure_metadata(
    neo4j_code: &str,
    message: &str,
    (status, description): (&str, &str),
    extra_diagnostic: Vec<(Pack, Pack)>,
) -> Vec<(Pack, Pack)> {
    let classification = Neo4jClass::of(neo4j_code).classification();
    let mut diagnostic = vec![(
        Pack::String(status_keys::CLASSIFICATION.into()),
        Pack::String(classification.into()),
    )];
    diagnostic.extend(extra_diagnostic);
    vec![
        (
            Pack::String(status_keys::NEO4J_CODE.into()),
            Pack::String(neo4j_code.into()),
        ),
        (Pack::String("message".into()), Pack::String(message.into())),
        (
            Pack::String(notification_keys::GQL_STATUS.into()),
            Pack::String(status.into()),
        ),
        (
            Pack::String(notification_keys::DESCRIPTION.into()),
            Pack::String(description.into()),
        ),
        (
            Pack::String(status_keys::DIAGNOSTIC_RECORD.into()),
            Pack::Map(diagnostic),
        ),
    ]
}

/// The Bolt 6.0 FAILURE metadata for an engine error: the status and its
/// canonical description come from the engine's one status table
/// ([`gql_status`]) — the class-level live status, not `error_info`'s
/// condition code — and `diagnostic_record` carries `_position` (in the
/// probe's key order) where the front end knows a position.
fn engine_gql_failure_metadata(e: &relate::Error) -> Vec<(Pack, Pack)> {
    let status = gql_status(e);
    let info = error_info(e);
    let position = e.position().map(|position| {
        (
            Pack::String("_position".into()),
            position_map(
                position,
                [
                    PositionField::Line,
                    PositionField::Offset,
                    PositionField::Column,
                ],
            ),
        )
    });
    gql_failure_metadata(
        info.neo4j_code,
        &client_message(e),
        (status.gql_status, status.description),
        position.into_iter().collect(),
    )
}

/// Send a code-only FAILURE: the classic `{code, message}` pair on 4.4 and
/// 5.4 (byte-identical), the GQL shape on Bolt 6.0 (ADR-1018 decision 6).
pub(crate) fn send_failure_with_code<W: Write>(
    stream: &mut W,
    failure: CodeFailure,
    message: &str,
    dialect: Dialect,
) -> Result<(), std::io::Error> {
    let metadata = if dialect.carries_gql_failure() {
        gql_failure_metadata(failure.code(), message, failure.gql(), Vec::new())
    } else {
        failure_metadata(failure.code(), message)
    };
    stream.write_all(&try_struct_msg(0x7F, vec![Pack::Map(metadata)]).map_err(encode_error)?)
}

/// The workspace-limit outcome of `e`, when it is one.
///
/// The same split HTTP reads from `metrics.retryable`: retryable when
/// the pool was busy, non-retryable when the statement cannot fit an
/// empty pool. Graph capacity and `writer-draining` are not this limit.
pub(crate) fn workspace_refusal(e: &relate::Error) -> Option<crate::protocol::QueryOutcome> {
    match e.unlocated() {
        relate::Error::ResourceLimit {
            name, retryable, ..
        } if *name == relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT => Some(if *retryable {
            crate::protocol::QueryOutcome::RetryableRefusal
        } else {
            crate::protocol::QueryOutcome::NonRetryableRefusal
        }),
        _ => None,
    }
}

/// Send the FAILURE for an engine error (ADR-0307): the code and the
/// message both come from the engine's one classification (ADR-0502 §2) —
/// [`ErrorInfo::client_message`] carries the caller-facing classes' Display
/// text and genericizes the internal class (ADR-0260,
/// OPLANE_REQ-00340359), so this boundary holds neither a classification
/// nor a message-exposure table of its own; the internal class's original
/// is logged server-side (Bolt is its own process, stderr is the server
/// log). The engine-classification stage that decides which message an
/// engine error fails — the RUN for a compile-class error, the first PULL
/// or DISCARD for a runtime-class one (ADR-0319) — is `error_info`'s
/// stage, read directly by `fails_run` (in `results`).
///
/// A Bolt 6.0 connection sends the GQL-shaped FAILURE instead
/// ([`engine_gql_failure_metadata`], ADR-1018 decision 6); 4.4 and 5.4 keep
/// the exact classic bytes.
pub(crate) fn send_engine_failure<W: Write>(
    stream: &mut W,
    e: &relate::Error,
    dialect: Dialect,
) -> Result<(), std::io::Error> {
    log_internal_original(e, "bolt");
    let metadata = if dialect.carries_gql_failure() {
        engine_gql_failure_metadata(e)
    } else {
        let mut metadata = failure_metadata(error_info(e).neo4j_code, &client_message(e));
        // ADR-0824: a located error's resolved position rides the metadata as
        // a structured map beside the message's `(line L, column C (offset:
        // O))` suffix; absent for an unlocated error. The 6.0 shape carries
        // it inside `diagnostic_record` instead (ADR-1018 decision 6).
        if let Some(position) = e.position() {
            metadata.push((
                Pack::String("position".into()),
                position_map(
                    position,
                    [
                        PositionField::Line,
                        PositionField::Column,
                        PositionField::Offset,
                    ],
                ),
            ));
        }
        metadata
    };
    stream.write_all(&try_struct_msg(0x7F, vec![Pack::Map(metadata)]).map_err(encode_error)?)
}

pub(crate) fn send_ignored<W: Write>(stream: &mut W) -> Result<(), std::io::Error> {
    stream.write_all(&try_struct_msg(0x7E, vec![]).map_err(encode_error)?)
}

#[cfg(test)]
#[path = "failures_tests.rs"]
mod tests;
