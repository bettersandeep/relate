//! The product MCP server's face (`tools/list`, `tools/call`, result envelope,
//! and per-call `max_rows` attachment), separated from the mount-shared
//! [`crate::tools::Tools`] execution bodies.

mod feedback;
mod info;
mod ontology;
#[cfg(test)]
pub(crate) use ontology::MAX_SEARCH_QUERY_BYTES;
mod schema;

pub(crate) use feedback::{FeedbackSession, SessionContext};
pub(crate) use info::{read_resource, resources_list};

#[derive(Debug)]
pub(crate) struct ToolReply {
    pub(crate) text: String,
    pub(crate) is_error: bool,
}

impl ToolReply {
    pub(crate) fn ok(text: String) -> Self {
        Self {
            text,
            is_error: false,
        }
    }

    pub(crate) fn error(text: String) -> Self {
        Self {
            text,
            is_error: true,
        }
    }
}

use std::time::Duration;

use relate_model::wire::{ResponseEnvelope, RowCapRecord};
use relate_wire::mcp::{self, ProductTool, RpcError};
use serde_json::{json, Map, Value as Json};

use crate::result_cap::{cap_rows, Capped, ResultCap};
use crate::server::McpServer;
use crate::tools::{
    optional_integer_arg, optional_positive_usize_arg, parse_timeout_seconds, Gate, Limits,
    QueryOutcome, ToolError, Tools,
};

/// Optional per-call execution bounds (statement timeout and row cap) parsed
/// from a product MCP tool's arguments (ADR-0692, ADR-0880, ADR-0912).
#[derive(Debug, Clone, Copy)]
struct RunBounds {
    timeout: Option<Duration>,
    max_rows: Option<usize>,
}

impl RunBounds {
    const NONE: Self = Self {
        timeout: None,
        max_rows: None,
    };

    fn from_arguments(arguments: &Map<String, Json>) -> Result<Self, ToolError> {
        Ok(Self {
            timeout: parse_timeout_seconds(arguments)?,
            max_rows: optional_positive_usize_arg(arguments, mcp::ARG_MAX_ROWS)?,
        })
    }
}

/// Whether `server` admits a product tool with the given `read_only` flag: a
/// read-only server admits only read-only tools.
pub(super) fn admits_tool(server: &McpServer, read_only: bool) -> bool {
    !server.read_only() || read_only
}

/// Whether `server` admits one built-in product tool under its exposure policy,
/// live feedback consent grant, and read-only flag — the single filter shared
/// by `tools/list` and `tools/call`. Evaluating `feedback_enabled` only for
/// `SubmitFeedback` avoids touching `config.json` on non-feedback tool calls.
fn admits_builtin(server: &McpServer, tool: ProductTool) -> bool {
    let feedback = tool == ProductTool::SubmitFeedback && feedback::feedback_enabled(server);
    server
        .ontology_exposure()
        .admits_product_tool(tool, server.store_info_enabled(), feedback)
        && admits_tool(server, !tool.writes_graph())
}

/// Every built-in product row from [`mcp::TOOL_TABLE`] admitted by `server`'s
/// current exposure policy, live feedback consent grant, and read-only flag.
fn admitted_builtins(
    server: &McpServer,
) -> impl Iterator<Item = (&'static mcp::ToolSpec, ProductTool)> + '_ {
    mcp::product_tools().filter(move |(_, tool)| admits_builtin(server, *tool))
}

/// The `tools/list` result: the wire kit's admitted product rows (with
/// `max_rows` attached when [`mcp::ProductTool::caps_rows`] is true), each
/// carrying the server's namespace prefix and respecting `read_only`, followed
/// by catalog ontology tools when `--tools list` is active.
pub(crate) fn tool_specs(server: &McpServer) -> Result<Json, RpcError> {
    let mut tools: Vec<Json> = admitted_builtins(server)
        .map(|(spec, tool)| spec_entry(spec, tool, server))
        .collect();
    tools.extend(ontology::catalog_tool_specs(server)?);
    Ok(mcp::tools_list_result(tools))
}

/// Render one static [`mcp::ToolSpec`] entry for the product server, attaching
/// the live `max_rows` property (ADR-0880) when `tool.caps_rows()` is true.
fn spec_entry(spec: &mcp::ToolSpec, tool: ProductTool, server: &McpServer) -> Json {
    let mut schema = (spec.input_schema)();
    if tool.caps_rows() {
        schema = schema.with_property(mcp::ARG_MAX_ROWS, max_rows_property(server));
    }
    mcp::tool_entry_with_schema(spec, server.namespace_prefix(), schema)
}

fn max_rows_property(server: &McpServer) -> Json {
    let cap_rule = match server.result_cap().max_rows {
        Some(rows) => {
            format!("The server returns at most {rows} rows; a larger value is lowered to {rows}.")
        }
        None => "The server applies no row cap.".to_string(),
    };
    json!({
        "type": "integer",
        "minimum": 1,
        "description": format!(
            "Return at most this many rows. {cap_rule} A truncated result carries \
             `truncated: true` and a `rowCap` record with the rows kept and the \
             total the statement produced."
        ),
    })
}

/// Client-facing `isError: true` text rendered by the product MCP server:
/// engine failures keep the server's `Error: ` prefix while every caller-side
/// refusal variant formats through `Display`.
pub(crate) fn product_tool_text(error: &ToolError) -> String {
    match error {
        ToolError::Engine { detail, .. } => format!("Error: {detail}"),
        ToolError::ReadOnly
        | ToolError::WriteOnly
        | ToolError::SchemaOnly
        | ToolError::InvalidParams { .. }
        | ToolError::UnknownTool { .. }
        | ToolError::StatementTooLarge { .. }
        | ToolError::TooManyRows { .. }
        | ToolError::TooManyStatements { .. } => error.to_string(),
    }
}

/// Execute one `tools/call`: strips the server's namespace prefix, dispatches
/// any admitted built-in row directly (without touching the ontology catalog),
/// and otherwise looks up and runs an admitted catalog ontology tool when
/// `--tools list` is active. Unknown or disabled tool names fail as
/// [`ToolError::UnknownTool`].
pub(crate) fn call_tool(
    server: &McpServer,
    name: &str,
    arguments: &Map<String, Json>,
    user_agent: Option<&str>,
) -> Result<ToolReply, ToolError> {
    let Some(base) = name.strip_prefix(server.namespace_prefix()) else {
        return Err(ToolError::unknown_tool(name));
    };
    if let Some((_, tool)) = mcp::product_tools().find(|(spec, _)| spec.name() == base) {
        if !admits_builtin(server, tool) {
            return Err(ToolError::unknown_tool(name));
        }
        let result = dispatch_builtin(server, tool, arguments, user_agent);
        if tool != ProductTool::SubmitFeedback {
            if let Err(ref err) = result {
                server.record_failure(tool.name(), err.feedback_error_code());
            }
        }
        return result;
    }
    let catalog = ontology::listed_catalog(server)?;
    let tool = catalog
        .as_deref()
        .and_then(|catalog| ontology::admitted_catalog_tool(server, catalog, base))
        .ok_or_else(|| ToolError::unknown_tool(name))?;
    ontology::run_catalog_tool(server, tool, arguments)
        .map(ToolReply::ok)
        .inspect_err(|err| {
            server.record_failure(
                feedback::ONTOLOGY_TOOL_COMMAND_ID,
                err.feedback_error_code(),
            );
        })
}

fn dispatch_builtin(
    server: &McpServer,
    tool: ProductTool,
    arguments: &Map<String, Json>,
    user_agent: Option<&str>,
) -> Result<ToolReply, ToolError> {
    match tool {
        ProductTool::GetSchema => call_get_schema(server, arguments).map(ToolReply::ok),
        ProductTool::GetInfo => info::call_get_info(server).map(ToolReply::ok),
        ProductTool::ReadCypher | ProductTool::WriteCypher => {
            call_cypher(server, arguments, Gate::for_tool_hints(tool.hints())).map(ToolReply::ok)
        }
        ProductTool::GetOntology => {
            ontology::call_get_ontology(server, arguments).map(ToolReply::ok)
        }
        ProductTool::SearchTools => {
            ontology::call_search_tools(server, arguments).map(ToolReply::ok)
        }
        ProductTool::RunReadTool | ProductTool::RunWriteTool => {
            ontology::call_meta_run_tool(server, arguments, Gate::for_tool_hints(tool.hints()))
                .map(ToolReply::ok)
        }
        ProductTool::SubmitFeedback => {
            feedback::call_submit_feedback(server, arguments, user_agent)
        }
    }
}

/// The `get_schema` call's `sample_size` argument, resolved against the
/// server's configured default: absent or null takes the default, a number is
/// converted at the wire edge (`-1` = the whole graph), anything else is the
/// pinned refusal.
fn sample_size_argument(
    arguments: &Map<String, Json>,
    configured: Option<u64>,
) -> Result<Option<u64>, ToolError> {
    match optional_integer_arg(arguments, mcp::ARG_SAMPLE_SIZE)? {
        None => Ok(configured),
        Some(n) => crate::server::sample_size_at_edge(n).map_err(ToolError::invalid_params),
    }
}

fn call_get_schema(server: &McpServer, arguments: &Map<String, Json>) -> Result<String, ToolError> {
    let sample_size = sample_size_argument(arguments, server.schema_sample_size())?;
    let schema = with_tools(server, None, |tools| {
        schema::collect_schema(tools.connection(), sample_size)
    })?;
    serde_json::to_string(&schema).map_err(ToolError::engine)
}

fn call_cypher(
    server: &McpServer,
    arguments: &Map<String, Json>,
    gate: Gate,
) -> Result<String, ToolError> {
    let bounds = RunBounds::from_arguments(arguments)?;
    run_capped(server, bounds, |tools| tools.run_cypher(arguments, gate))
}

/// Run one product tool body under `server`'s connection, shipped limits, and
/// ADR-0692 timeout policy (resolved once through `Tools::arm_timeout`) — the
/// single statement-execution front half shared by `get_schema`,
/// `get_ontology`, built-in Cypher tools, and ontology tools.
pub(super) fn with_tools<T>(
    server: &McpServer,
    timeout: Option<Duration>,
    run: impl FnOnce(&mut Tools<'_>) -> Result<T, ToolError>,
) -> Result<T, ToolError> {
    let mut conn = server.database().connect()?;
    let mut tools =
        Tools::new(&mut conn, Limits::shipped()).with_timeout(server.statement_timeout());
    tools.arm_timeout(timeout);
    run(&mut tools)
}

/// Run one statement-producing tool under `server`'s connection, timeout
/// policy, per-call `bounds`, and canonical capped wire envelope — shared by
/// built-in Cypher tools and ontology tools.
fn run_capped(
    server: &McpServer,
    bounds: RunBounds,
    run: impl FnOnce(&mut Tools<'_>) -> Result<QueryOutcome, ToolError>,
) -> Result<String, ToolError> {
    let cap = server.result_cap().lowered_by(bounds.max_rows);
    let outcome = with_tools(server, bounds.timeout, run)?;
    envelope(&outcome, cap)
}

/// The tool envelope for `outcome`: rows as objects under `rows` beside
/// mutation counters, classification notifications, timings, and `plan`.
fn envelope(outcome: &QueryOutcome, cap: ResultCap) -> Result<String, ToolError> {
    let columns = &outcome.result.header.columns;
    let total = relate_model::wire::reported_row_count(columns, &outcome.result.rows);
    let capped = cap_rows(total, cap, |index| {
        let row = relate::query_result_row_to_cypher(&outcome.result, index);
        relate_model::wire::row_to_wire_json(columns, &row)
    });
    result_envelope_json(outcome, capped)
}

fn result_envelope_json(outcome: &QueryOutcome, capped: Capped) -> Result<String, ToolError> {
    let result = &outcome.result;
    let classified = &outcome.classified;
    let stats = relate::query_stats_to_wire(&result.stats);
    let timings = relate::timing_stamp_ms(result);
    let plan = relate::plan_wire_json(classified).map_err(ToolError::engine)?;
    let row_cap = capped.cut_by.map(|by| RowCapRecord {
        total: capped.total,
        by,
    });
    let envelope = relate_model::wire::response_envelope(ResponseEnvelope {
        columns: &result.header.columns,
        column_types: &result.header.column_types,
        rows: capped.rows,
        stats: relate_model::wire::stats_to_wire_json(&stats),
        notifications: classified.notifications(),
        timings,
        plan,
        row_cap,
    });
    serde_json::to_string(&envelope).map_err(ToolError::engine)
}

/// Shared closed-gate server constructor for the product face's unit suites:
/// asserts `RELATE_PREVIEW` is unset and pins `feedback_config_dir` to an
/// isolated empty directory so ambient host state never alters listings.
#[cfg(test)]
fn server_with(mut config: crate::server::McpServerConfig) -> McpServer {
    relate::test_opts::assert_preview_unset();
    if config.feedback_config_dir.is_none() {
        static EMPTY_FEEDBACK_DIR: std::sync::OnceLock<tempfile::TempDir> =
            std::sync::OnceLock::new();
        let dir = EMPTY_FEEDBACK_DIR.get_or_init(|| tempfile::tempdir().unwrap());
        config.feedback_config_dir = Some(dir.path().to_path_buf());
    }
    McpServer::new(relate::Database::open(":memory:").unwrap(), config).unwrap()
}

/// Shared JSON decode helper for the product face's unit suites.
#[cfg(test)]
fn call_json(server: &McpServer, tool: &str, arguments: &Map<String, Json>) -> Json {
    serde_json::from_str(&call_tool(server, tool, arguments, None).unwrap().text).unwrap()
}

#[cfg(test)]
mod cap_tests;
#[cfg(test)]
mod tests;
