//! The engine→surface error mapping for the MCP tools (ADR-0260's trust
//! boundary, mirroring the HTTP Query API). A leaf module both `tools` and
//! `schema` use, so the crate graph stays acyclic (server → tools →
//! schema; errors is shared leafward).

/// Closed-set error code vocabulary for MCP tool failures and `submit_feedback`
/// enrichment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpErrorCode {
    FatalError,
    UsageError,
    Conflict,
    ValidationError,
    Timeout,
    ReadOnly,
    WriteOnly,
    SchemaOnly,
    LimitExceeded,
}

impl McpErrorCode {
    /// Every closed-set MCP error code accepted by `submit_feedback`.
    pub const ALL: [Self; 9] = [
        Self::FatalError,
        Self::UsageError,
        Self::Conflict,
        Self::ValidationError,
        Self::Timeout,
        Self::ReadOnly,
        Self::WriteOnly,
        Self::SchemaOnly,
        Self::LimitExceeded,
    ];

    /// Canonical snake_case wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FatalError => "fatal_error",
            Self::UsageError => "usage_error",
            Self::Conflict => "conflict",
            Self::ValidationError => "validation_error",
            Self::Timeout => "timeout",
            Self::ReadOnly => "read_only",
            Self::WriteOnly => "write_only",
            Self::SchemaOnly => "schema_only",
            Self::LimitExceeded => "limit_exceeded",
        }
    }
}

/// Classify a query-engine error into its closed-set [`McpErrorCode`], matching
/// the CLI's error-code taxonomy so feedback analytics align across surfaces.
pub(crate) fn classify_engine_error(error: &relate::Error) -> McpErrorCode {
    use relate::{ArithmeticFailure, Error as E};
    match error.unlocated() {
        E::Located { .. } => unreachable!("unlocated() peels every Located"),
        E::TimedOut { .. } => McpErrorCode::Timeout,
        E::Conflict | E::Locked(_) => McpErrorCode::Conflict,
        E::Syntax(_)
        | E::ProcedureNotFound { .. }
        | E::Semantic(_)
        | E::UniquenessViolation { .. }
        | E::ConstraintCreationFailed { .. }
        | E::ParameterMissing(_)
        | E::DatabaseNotFound { .. }
        | E::ArgumentError(_)
        | E::ArgumentValue { .. }
        | E::ProcedureCall(_)
        | E::Type(_)
        | E::InvalidArgumentType(_)
        | E::TypeError(_)
        | E::TruncationUnit { .. }
        | E::VectorDimensionMismatch { .. }
        | E::Arithmetic(ArithmeticFailure::DivisionByZero | ArithmeticFailure::ModuloByZero) => {
            McpErrorCode::ValidationError
        }
        E::CodecRefused { error, .. } => match error.kind {
            relate::folder_codec::CodecErrorKind::Unsupported => McpErrorCode::ValidationError,
            relate::folder_codec::CodecErrorKind::Malformed => McpErrorCode::FatalError,
        },
        E::Execution(_)
        | E::WrongIndexType { .. }
        | E::Arithmetic(ArithmeticFailure::RoundingNecessary)
        | E::Cancelled
        | E::Capacity { .. }
        | E::ResourceLimit { .. }
        | E::Storage(_)
        | E::DestinationExists { .. }
        | E::StoreNotFound { .. }
        | E::CodecUnresolved(_)
        | E::Io(_)
        | E::Internal(_) => McpErrorCode::FatalError,
    }
}

/// An engine error as tool-error text: the message the engine's
/// classification allows across (ADR-0260, single-sourced in
/// `relate_error::client_message`) — internal-class detail (filesystem
/// paths, storage internals, panic payloads, and the Storage/Io/Locked
/// family, not just `Error::Internal`) is genericized before it can reach
/// an MCP host's tool-call logs; client-facing errors pass through
/// verbatim.
pub(crate) fn engine_error_text(err: &relate::Error) -> String {
    // The bare client-safe message; the ToolError renderer owns the
    // `Error: ` framing (one renderer, framed exactly once).
    relate::client_message(err).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_engine_errors_are_genericized_in_tool_errors() {
        // ADR-0260's trust boundary: internal detail (paths, storage
        // internals, panic payloads) never reaches the host's tool logs —
        // for the whole internal class, not just `Error::Internal`.
        for err in [
            relate::Error::Internal("worker panic at /secret/store/wal".into()),
            relate::Error::storage("checkpoint /secret/store/wal failed"),
            relate::Error::Locked("/secret/store/wal".into()),
        ] {
            let text = engine_error_text(&err);
            assert_eq!(text, relate::INTERNAL_MESSAGE);
            assert!(!text.contains("secret"), "{text}");
        }
        let client = engine_error_text(&relate::Error::syntax("bad query"));
        assert!(client.contains("bad query"), "{client}");
    }
}
