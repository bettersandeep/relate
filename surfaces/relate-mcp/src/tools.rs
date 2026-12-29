//! The MCP tool layer: one implementation of every Relate MCP tool, the
//! one read/write/DDL gating, and the one refusal vocabulary — shared by the
//! two surfaces that serve MCP (ADR-0447 §3):
//!
//! - the product server (`relate serve --mcp`, this crate's
//!   [`crate::McpServer`]) serves the three agent-facing tools and adds its
//!   own two policies on top: the namespace prefix and the read-only gate;
//! - the extension mount (`relate run <name>`, the CLI's
//!   `extensions::mcp`) serves the importer child's tools and adds its own
//!   lifecycle on top: the commit framing, the capacity facts and the
//!   summary.
//!
//! The tool names, titles, descriptions and input schemas are the wire kit's
//! one table ([`relate_wire::mcp::TOOL_TABLE`]); the bodies here run
//! against a host-owned connection ([`Tools`]) — one implementation per
//! tool, one gate per access class, one set of pinned refusal texts.
//!
//! Results keep each surface's own contract (the product server renders the
//! canonical wire envelope and schema map in [`crate::product`]; the extension
//! mount renders importer-shaped counters and rows): the tool *body* is
//! shared, the rendering is the surface's.

mod args;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use relate::{Connection, QueryResult, QueryType, Value};
use serde_json::{Map, Value as Json};

pub use crate::errors::McpErrorCode;
pub(crate) use args::{
    call_object_parts, object_or_empty, optional_integer_arg, optional_parsed_arg,
    optional_positive_usize_arg, optional_string_arg, optional_string_arg_capped,
    parse_timeout_seconds,
};
pub use args::{call_parts, optional_string_array_arg, required_string_arg};
use args::{member_or_empty, optional_array_arg, required_array_arg};
use relate_wire::mcp;
pub use relate_wire::mcp::{
    BATCH_CYPHER, GET_INFO, GET_SCHEMA, READ_CYPHER, READ_ONLY_REJECTION, REPORT_OUTPUT,
    SCHEMA_ONLY_REJECTION, SUBMIT_FEEDBACK, UPDATE_SCHEMA, WRITE_CYPHER, WRITE_ONLY_REJECTION,
};

/// The per-call limits one tool run admits — the wire kit's published caps,
/// enforced here so both surfaces refuse the same payloads: one statement's
/// bytes, the rows one `write_cypher` call may carry, and the statements one
/// `batch_cypher` call may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The per-statement byte cap.
    pub max_statement_bytes: u64,
    /// The rows-per-`write_cypher` cap.
    pub max_rows: usize,
    /// The statements-per-`batch_cypher` cap.
    pub max_statements: usize,
}

impl Limits {
    /// The shipped limits: the wire kit's numbers, one home for both sides.
    pub const fn shipped() -> Self {
        Self {
            max_statement_bytes: relate_wire::MAX_STATEMENT_BYTES,
            max_rows: relate_wire::MAX_ROWS_PER_STATEMENT,
            max_statements: relate_wire::MAX_STATEMENTS,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::shipped()
    }
}

/// A refused tool call — the one vocabulary both surfaces answer with. The
/// pinned texts live here (and the guard texts in the wire kit, re-exported
/// above); a surface renders the text through its own transport frame (a
/// JSON-RPC error on the extension mount, an `isError` tool result on the
/// product server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// A writing or schema statement handed to `read_cypher`.
    ReadOnly,
    /// A pure read handed to `write_cypher` or `batch_cypher`.
    WriteOnly,
    /// A non-DDL statement handed to `update_schema`.
    SchemaOnly,
    /// A `tools/call` payload of the wrong shape.
    InvalidParams {
        /// What was wrong, phrased for the caller.
        detail: String,
    },
    /// The tool name is not one this surface serves.
    UnknownTool {
        /// The name the caller sent.
        name: String,
    },
    /// One statement's bytes exceed the statement cap.
    StatementTooLarge {
        /// The cap, in bytes.
        limit: u64,
    },
    /// A `write_cypher` call's `rows` array exceeds the row cap.
    TooManyRows {
        /// The rows the call carried.
        count: usize,
        /// The cap the count ran under.
        limit: usize,
    },
    /// A `batch_cypher` call carries more statements than the cap.
    TooManyStatements {
        /// The statements the call carried.
        count: usize,
        /// The cap the count ran under.
        limit: usize,
    },
    /// The engine refused the statement.
    Engine {
        /// The engine's own text, verbatim.
        detail: String,
        /// Closed-set error code for feedback enrichment.
        code: McpErrorCode,
    },
}

impl ToolError {
    /// Canonical constructor for [`Self::InvalidParams`] across payload
    /// extractors and tool bodies.
    pub(crate) fn invalid_params(detail: impl Into<String>) -> Self {
        Self::InvalidParams {
            detail: detail.into(),
        }
    }

    /// Canonical constructor for [`Self::UnknownTool`] across product dispatch
    /// and ontology tool lookup.
    pub(crate) fn unknown_tool(name: impl Into<String>) -> Self {
        Self::UnknownTool { name: name.into() }
    }

    /// Canonical constructor for [`Self::Engine`] across engine, schema, and
    /// serialization failures.
    pub fn engine(detail: impl std::fmt::Display) -> Self {
        Self::Engine {
            detail: detail.to_string(),
            code: McpErrorCode::FatalError,
        }
    }

    /// Closed-set error code recorded for `submit_feedback` enrichment.
    pub(crate) fn feedback_error_code(&self) -> McpErrorCode {
        match self {
            Self::ReadOnly => McpErrorCode::ReadOnly,
            Self::WriteOnly => McpErrorCode::WriteOnly,
            Self::SchemaOnly => McpErrorCode::SchemaOnly,
            Self::InvalidParams { .. } | Self::UnknownTool { .. } => McpErrorCode::UsageError,
            Self::StatementTooLarge { .. }
            | Self::TooManyRows { .. }
            | Self::TooManyStatements { .. } => McpErrorCode::LimitExceeded,
            Self::Engine { code, .. } => *code,
        }
    }

    /// The JSON-RPC error code used when answering tool refusals as JSON-RPC
    /// errors (`INVALID_PARAMS`).
    pub fn code(&self) -> i64 {
        mcp::INVALID_PARAMS
    }

    pub(crate) fn into_rpc(self) -> mcp::RpcError {
        mcp::RpcError {
            code: self.code(),
            message: self.to_string(),
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnly => f.write_str(READ_ONLY_REJECTION),
            Self::WriteOnly => f.write_str(WRITE_ONLY_REJECTION),
            Self::SchemaOnly => f.write_str(SCHEMA_ONLY_REJECTION),
            Self::InvalidParams { detail } => write!(f, "invalid params: {detail}"),
            Self::UnknownTool { name } => write!(f, "unknown tool '{name}'"),
            Self::StatementTooLarge { limit } => {
                write!(f, "the statement exceeds the {limit}-byte statement cap")
            }
            Self::TooManyRows { count, limit } => {
                write!(f, "the call carries {count} rows, over the {limit}-row cap")
            }
            Self::TooManyStatements { count, limit } => write!(
                f,
                "the call carries {count} statements, over the {limit}-statement cap"
            ),
            Self::Engine { detail, .. } => write!(f, "engine error: {detail}"),
        }
    }
}

/// One executed cypher statement and the classification plan that admitted
/// it: `classified` is the `Connection::classify` result the gate read, so
/// a surface that renders plan metadata (the product server's envelope)
/// has it without a second plan.
#[derive(Debug)]
pub struct QueryOutcome {
    /// The executed statement's result.
    pub result: QueryResult,
    /// The classification result.
    pub classified: QueryResult,
}

/// What one tool call produced, before the surface renders it. The query
/// outcome is boxed: two executed results are the largest thing the layer
/// hands back, and the other variants would pay for that size per call.
#[derive(Debug)]
pub enum ToolOutcome {
    /// A cypher statement executed (`read_cypher`, `write_cypher`).
    Query(Box<QueryOutcome>),
    /// A DDL call's created schema names (`update_schema`).
    Created(Vec<String>),
    /// A batch call's per-statement results, in call order (`batch_cypher`).
    Batch(Vec<QueryResult>),
}

/// Whether `name` is a tool that writes — read from the one tool table, so a
/// caller that must frame writes in a transaction asks the vocabulary
/// instead of re-spelling names.
pub fn writes(name: &str) -> bool {
    mcp::tool_spec(name).is_some_and(|spec| spec.hints().writes_graph())
}

/// Which access a tool call runs under — the one gating (ADR-0447 §3): a
/// read admits only a pure read (schema DDL mutates the catalog, so it is
/// refused too), a write refuses a pure read and admits every writing type
/// schema included, and a DDL call admits only schema statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    Read,
    Write,
    Schema,
}

impl Gate {
    /// Derive a tool's Cypher execution gate from its wire [`mcp::ToolHints`]
    /// — the single read-only-hint → `Gate` mapping shared by `product::dispatch`,
    /// `Tools::read_cypher` / `write_cypher`, and ontology catalog execution.
    pub(crate) const fn for_tool_hints(hints: mcp::ToolHints) -> Self {
        if hints.read_only() {
            Self::Read
        } else {
            Self::Write
        }
    }

    /// Require that a tool's declared gate matches this expected gate,
    /// returning this gate's pinned refusal on mismatch.
    pub(crate) fn require(self, actual: Self) -> Result<(), ToolError> {
        if actual == self {
            Ok(())
        } else {
            Err(self.refusal())
        }
    }

    /// The refusal answered when a statement fails this gate.
    fn refusal(self) -> ToolError {
        match self {
            Self::Read => ToolError::ReadOnly,
            Self::Write => ToolError::WriteOnly,
            Self::Schema => ToolError::SchemaOnly,
        }
    }

    /// The one access decision, exhaustive over the gate, the plan's query
    /// type and its write route. `queryType` follows Neo4j (`r` for a dead
    /// write and a read-only `LOAD CSV`, ADR-0937); the write route is the
    /// engine's conservative classification, so a read refuses anything
    /// write-routed and a write admits it.
    fn check(self, classified: &QueryResult) -> Result<(), ToolError> {
        let query_type = classified.header.query_type;
        let write_routed = classified.is_write_routed();
        let allowed = match self {
            Self::Read => matches!(query_type, QueryType::Read) && !write_routed,
            Self::Write => {
                write_routed
                    || matches!(
                        query_type,
                        QueryType::Write | QueryType::ReadWrite | QueryType::Schema
                    )
            }
            Self::Schema => matches!(query_type, QueryType::Schema),
        };
        if allowed {
            Ok(())
        } else {
            Err(self.refusal())
        }
    }
}

/// The tool bodies over a host-owned connection: every MCP tool that runs a
/// statement, one implementation for both surfaces.
pub struct Tools<'a> {
    conn: &'a mut Connection,
    limits: Limits,
    /// The statement deadline policy (ADR-0692): no bound unless the host
    /// sets one through [`Self::with_timeout`].
    timeout: relate::TimeoutPolicy,
}

impl<'a> Tools<'a> {
    /// The tool bodies over `conn`, under `limits`.
    pub fn new(conn: &'a mut Connection, limits: Limits) -> Self {
        Self {
            conn,
            limits,
            timeout: relate::TimeoutPolicy::default(),
        }
    }

    /// The same tool bodies under the statement deadline `timeout`
    /// (ADR-0692): each call's budget is its `timeout_seconds` argument,
    /// else the policy default, under the policy ceiling.
    pub fn with_timeout(mut self, timeout: relate::TimeoutPolicy) -> Self {
        self.timeout = timeout;
        self
    }

    /// Hand the engine a resolved call budget (ADR-0692): `request` is the
    /// optional per-call `timeout_seconds` duration, resolved against
    /// `self.timeout`.
    pub(crate) fn arm_timeout(&mut self, request: Option<Duration>) {
        self.conn.set_statement_limit(self.timeout.resolve(request));
    }

    /// Borrow the timeout-armed connection directly for schema introspection
    /// reads (`get_schema`).
    pub(crate) fn connection(&mut self) -> &mut Connection {
        self.conn
    }

    /// Hand the engine this call's budget (ADR-0692): the optional
    /// `timeout_seconds` argument resolved against the policy.
    fn apply_timeout(&mut self, arguments: &Map<String, Json>) -> Result<(), ToolError> {
        self.arm_timeout(parse_timeout_seconds(arguments)?);
        Ok(())
    }

    /// Dispatch one call by name — the extension mount's entry point, whose
    /// tool set is a subset of the table. `get_schema` needs the store
    /// handle rather than a connection (served in [`crate::product`]) and
    /// `report_output` is the extension mount's own lifecycle call, so
    /// neither is dispatched here.
    pub fn call(
        &mut self,
        name: &str,
        arguments: &Map<String, Json>,
    ) -> Result<ToolOutcome, ToolError> {
        self.apply_timeout(arguments)?;
        match name {
            mcp::WRITE_CYPHER => self
                .write_cypher(arguments)
                .map(|outcome| ToolOutcome::Query(Box::new(outcome))),
            mcp::READ_CYPHER => self
                .read_cypher(arguments)
                .map(|outcome| ToolOutcome::Query(Box::new(outcome))),
            mcp::UPDATE_SCHEMA => self.update_schema(arguments).map(ToolOutcome::Created),
            mcp::BATCH_CYPHER => self.batch_cypher(arguments).map(ToolOutcome::Batch),
            other => Err(ToolError::unknown_tool(other)),
        }
    }

    /// Execute one Cypher tool call (`read_cypher` / `write_cypher`) under
    /// `gate` on a connection whose statement deadline is already armed.
    pub(crate) fn run_cypher(
        &mut self,
        arguments: &Map<String, Json>,
        gate: Gate,
    ) -> Result<QueryOutcome, ToolError> {
        let (statement, params) = self.cypher_call(arguments)?;
        self.run(statement, params, gate)
    }

    /// `write_cypher`: one writing statement with its parameters (a `rows`
    /// array feeds `$rows`). A pure read is refused — the write tool is for
    /// writes on both surfaces.
    pub fn write_cypher(
        &mut self,
        arguments: &Map<String, Json>,
    ) -> Result<QueryOutcome, ToolError> {
        self.run_cypher(
            arguments,
            Gate::for_tool_hints(mcp::ProductTool::WriteCypher.hints()),
        )
    }

    /// `read_cypher`: one read-only statement. A writing or schema statement
    /// is refused with the reference server's pinned text.
    pub fn read_cypher(
        &mut self,
        arguments: &Map<String, Json>,
    ) -> Result<QueryOutcome, ToolError> {
        self.run_cypher(
            arguments,
            Gate::for_tool_hints(mcp::ProductTool::ReadCypher.hints()),
        )
    }

    /// `update_schema`: one DDL statement. Returns the schema object names it
    /// created — the `SHOW INDEXES` / `SHOW CONSTRAINTS` name difference
    /// across the call. A data write or a read is refused before it touches
    /// the graph.
    pub fn update_schema(
        &mut self,
        arguments: &Map<String, Json>,
    ) -> Result<Vec<String>, ToolError> {
        let statement = self.statement(arguments)?;
        self.gate(statement, BTreeMap::new(), Gate::Schema)?;
        let before = self.schema_names()?;
        self.conn.query(statement).map_err(|e| engine_error(&e))?;
        let after = self.schema_names()?;
        Ok(after.difference(&before).cloned().collect())
    }

    /// `batch_cypher`: several statements, each gated as a write. The
    /// transaction around them is the caller's framing (the extension
    /// mount's commit policy; the product server runs them as it receives
    /// them).
    pub fn batch_cypher(
        &mut self,
        arguments: &Map<String, Json>,
    ) -> Result<Vec<QueryResult>, ToolError> {
        let statements = required_array_arg(arguments, mcp::ARG_STATEMENTS)?;
        if statements.len() > self.limits.max_statements {
            return Err(ToolError::TooManyStatements {
                count: statements.len(),
                limit: self.limits.max_statements,
            });
        }
        // Prepare every statement before running one: a malformed call is
        // refused whole, never half-executed.
        let mut prepared = Vec::with_capacity(statements.len());
        for (index, item) in statements.iter().enumerate() {
            let Some(item) = item.as_object() else {
                return Err(ToolError::invalid_params(format!(
                    "statements[{index}] must be an object"
                )));
            };
            let (statement, params) = self.cypher_call(item)?;
            prepared.push((statement, params));
        }
        let mut results = Vec::with_capacity(prepared.len());
        for (statement, params) in prepared {
            results.push(self.run(statement, params, Gate::Write)?.result);
        }
        Ok(results)
    }

    /// The one cypher-call front half: the `statement` and `parameters`
    /// arguments, caps applied.
    fn cypher_call<'v>(
        &self,
        arguments: &'v Map<String, Json>,
    ) -> Result<(&'v str, BTreeMap<String, Value>), ToolError> {
        let statement = self.statement(arguments)?;
        let parameters = self.parameters(arguments)?;
        Ok((statement, params_map(parameters)?))
    }

    /// The one gated execution: classify the statement as sent (bound
    /// with the call's own parameters, so the plan is exactly the run's),
    /// apply the gate, then run.
    pub(crate) fn run(
        &mut self,
        statement: &str,
        params: BTreeMap<String, Value>,
        gate: Gate,
    ) -> Result<QueryOutcome, ToolError> {
        let classified = self.gate(statement, params.clone(), gate)?;
        // A read runs armed read-only: were the classification ever to
        // drift, the engine's access mode still refuses a mutation.
        let result = if gate == Gate::Read {
            self.conn
                .with_read_only(|conn| conn.query_with_params(statement, params))
        } else {
            self.conn.query_with_params(statement, params)
        }
        .map_err(|e| engine_error(&e))?;
        Ok(QueryOutcome { result, classified })
    }

    /// The plan-derived query type (ADR-0162) of `statement`, gated by
    /// `gate` — classified on the statement as sent
    /// (`Connection::classify`, ADR-0773), never executed, so a syntax error quotes
    /// the caller's own text with the caller's own caret column, and a
    /// `PROFILE`-prefixed write is refused as the write it wraps instead
    /// of failing to parse behind a wrapped `EXPLAIN`.
    fn gate(
        &mut self,
        statement: &str,
        params: BTreeMap<String, Value>,
        gate: Gate,
    ) -> Result<QueryResult, ToolError> {
        let classified = self
            .conn
            .classify(statement, params)
            .map_err(|e| engine_error(&e))?;
        gate.check(&classified)?;
        Ok(classified)
    }

    /// The `statement` argument, cap-checked before it reaches the engine.
    fn statement<'v>(&self, arguments: &'v Map<String, Json>) -> Result<&'v str, ToolError> {
        let statement = required_string_arg(arguments, mcp::ARG_STATEMENT)?;
        if statement.len() as u64 > self.limits.max_statement_bytes {
            return Err(ToolError::StatementTooLarge {
                limit: self.limits.max_statement_bytes,
            });
        }
        Ok(statement)
    }

    /// The optional `parameters` object, with its `rows` array capped before
    /// the engine sees it — returned as the borrow it is: the caps read the
    /// payload, `params_map` builds the engine's owned copy, and no third
    /// copy exists between them.
    fn parameters<'v>(
        &self,
        arguments: &'v Map<String, Json>,
    ) -> Result<&'v Map<String, Json>, ToolError> {
        // The caps run on the BORROWED object: an oversized or malformed
        // payload is refused before the engine's own copy is built, so a
        // too-large rows array never doubles the request's memory on its
        // way to the refusal. Absence (or null) folds to `EMPTY_OBJECT`.
        let parameters = member_or_empty(arguments, mcp::ARG_PARAMETERS)?;
        let rows_label = format!("{}.{}", mcp::ARG_PARAMETERS, mcp::ARG_ROWS);
        if let Some(rows) = optional_array_arg(parameters, mcp::ARG_ROWS, &rows_label)? {
            if rows.len() > self.limits.max_rows {
                return Err(ToolError::TooManyRows {
                    count: rows.len(),
                    limit: self.limits.max_rows,
                });
            }
        }
        Ok(parameters)
    }

    /// The names of every index and constraint in the store — the DDL
    /// tool's before/after reading. A `SHOW` row that is not one string is
    /// an engine invariant break, not a name to skip.
    fn schema_names(&mut self) -> Result<BTreeSet<String>, ToolError> {
        let mut names = BTreeSet::new();
        for statement in ["SHOW INDEXES YIELD name", "SHOW CONSTRAINTS YIELD name"] {
            let result = self.conn.query(statement).map_err(|e| engine_error(&e))?;
            for row in &result.rows {
                let Some(cell) = row.first() else {
                    return Err(ToolError::engine(format!(
                        "{statement} returned an empty row"
                    )));
                };
                let Value::String(name) = cell else {
                    return Err(ToolError::engine(format!(
                        "{statement} returned a non-string name: {cell:?}"
                    )));
                };
                names.insert(name.to_string());
            }
        }
        Ok(names)
    }
}

/// An engine failure as the tool layer's refusal — the message the
/// engine's classification allows across (ADR-0260, via
/// `ErrorInfo::client_message`: the internal class is genericized, so a
/// storage path never reaches an MCP host), the caller-facing classes
/// verbatim so a caller sees exactly what failed.
fn engine_error(error: &relate::Error) -> ToolError {
    ToolError::Engine {
        detail: crate::errors::engine_error_text(error),
        code: crate::errors::classify_engine_error(error),
    }
}

impl From<relate::Error> for ToolError {
    /// The write layer's framing converts the engine's typed error through
    /// this, so a failed `begin`/`commit` crosses the boundary as the
    /// tool layer's refusal instead of a flattened string.
    fn from(error: relate::Error) -> Self {
        engine_error(&error)
    }
}

/// Decode an arguments object into the engine's parameters through the
/// engine's canonical JSON→parameter fold (plain maps; typed values need
/// the statement's own constructors). A `rows` array becomes the `$rows`
/// list.
fn params_map(parameters: &Map<String, Json>) -> Result<BTreeMap<String, Value>, ToolError> {
    relate::params_from_map(parameters)
        .map_err(|detail| ToolError::invalid_params(format!("parameters: {detail}")))
}

#[cfg(test)]
mod tests;
