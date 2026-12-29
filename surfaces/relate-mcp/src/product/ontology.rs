//! Preview-gated `get_ontology` and Ontology Graph Spec 2.0.0 tool exposure
//! (`--tools off|list|search`) on the product MCP server (ADR-0912).

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

use relate::{
    parse_tool_type, OntologyToolCatalog, ResolvedTool, ToolScope, ToolScopeKind, ToolSearchQuery,
    Value as CoreValue,
};
use relate_wire::mcp::{self, RpcError, ToolHints};
use serde_json::{json, Map, Value as Json};

use super::{run_capped, with_tools, RunBounds};
use crate::server::McpServer;
use crate::tools::{
    call_object_parts, optional_parsed_arg, optional_positive_usize_arg, optional_string_arg,
    optional_string_arg_capped, Gate, ToolError,
};

/// Upper bound on `search_tools`'s `query` argument so one client call cannot
/// trigger unbounded lexical scoring work across the catalog.
pub(crate) const MAX_SEARCH_QUERY_BYTES: usize = relate_model::limits::TOOL_SEARCH_QUERY_BYTES;

/// Single admission predicate for every ontology catalog tool across listing,
/// direct invocation (`--tools list`), and search discovery (`--tools search`).
fn admits_catalog_tool(server: &McpServer, tool: &ResolvedTool) -> bool {
    super::admits_tool(server, tool.is_read_only())
}

/// Single catalog fetch shared by direct listing/resolution (`--tools list`),
/// discovery search (`search_tools`), and meta-tool invocation (`run_*_tool`).
fn ontology_catalog(server: &McpServer) -> Result<Arc<OntologyToolCatalog>, ToolError> {
    Ok(server.database().ontology_tool_catalog()?)
}

/// Load the store's ontology catalog when `server`'s exposure projects catalog
/// tools directly, returning `None` otherwise.
pub(super) fn listed_catalog(
    server: &McpServer,
) -> Result<Option<Arc<OntologyToolCatalog>>, ToolError> {
    server
        .ontology_exposure()
        .exposes_catalog_tools()
        .then(|| ontology_catalog(server))
        .transpose()
}

fn admitted_catalog_tools<'a>(
    server: &'a McpServer,
    catalog: &'a OntologyToolCatalog,
) -> impl Iterator<Item = &'a ResolvedTool> {
    catalog
        .tools()
        .filter(|tool| admits_catalog_tool(server, tool))
}

/// Single admitted lookup shared by direct `--tools list` resolution and
/// `--tools search` meta-tool invocation (`run_read_tool` / `run_write_tool`).
pub(super) fn admitted_catalog_tool<'a>(
    server: &McpServer,
    catalog: &'a OntologyToolCatalog,
    name: &str,
) -> Option<&'a ResolvedTool> {
    catalog
        .get(name)
        .filter(|tool| admits_catalog_tool(server, tool))
}

pub(super) fn catalog_tool_specs(server: &McpServer) -> Result<Vec<Json>, RpcError> {
    let internal = |err: ToolError| RpcError {
        code: mcp::INTERNAL_ERROR,
        message: err.to_string(),
    };
    let Some(catalog) = listed_catalog(server).map_err(internal)? else {
        return Ok(Vec::new());
    };
    let prefix = server.namespace_prefix();
    admitted_catalog_tools(server, &catalog)
        .map(|tool| {
            let input_schema = resolved_input_schema(tool).map_err(internal)?;
            Ok(mcp::render_tool_entry(
                mcp::prefixed_name(prefix, &tool.name),
                &tool.title,
                &formatted_description(tool),
                input_schema,
                ToolHints::from_read_only(tool.is_read_only()),
            ))
        })
        .collect()
}

fn catalog_tool_gate(tool: &ResolvedTool) -> Gate {
    Gate::for_tool_hints(ToolHints::from_read_only(tool.is_read_only()))
}

pub(super) fn run_catalog_tool(
    server: &McpServer,
    tool: &ResolvedTool,
    arguments: &Map<String, Json>,
) -> Result<String, ToolError> {
    execute_ontology_tool(server, tool, arguments, RunBounds::NONE)
}

fn formatted_description(tool: &ResolvedTool) -> String {
    let prefix = match &tool.scope {
        ToolScope::Model => String::new(),
        ToolScope::Node(id) => format!("[Node: {id}]"),
        ToolScope::Relationship(id) => format!("[Relationship: {id}]"),
    };
    [prefix.as_str(), tool.description.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolved_input_schema(tool: &ResolvedTool) -> Result<Json, ToolError> {
    tool.input_schema().map_err(ToolError::engine)
}

pub(super) fn call_get_ontology(
    server: &McpServer,
    arguments: &Map<String, Json>,
) -> Result<String, ToolError> {
    // Delegate the absent-format default to `db.ontology.get` (ADR-0667).
    let format = optional_string_arg(arguments, mcp::ARG_FORMAT)?
        .map(|value| CoreValue::String(Arc::from(value)))
        .unwrap_or(CoreValue::Null);
    let params = BTreeMap::from([("format".to_owned(), format)]);
    let outcome = with_tools(server, None, |tools| {
        tools.run(
            "CALL db.ontology.get($format) YIELD ontology RETURN ontology",
            params,
            Gate::Read,
        )
    })?;
    match outcome.result.rows.first().and_then(|row| row.first()) {
        Some(CoreValue::String(doc)) => Ok(doc.to_string()),
        Some(CoreValue::Null) => Ok("null".to_string()),
        None => Err(ToolError::engine("db.ontology.get returned no rows")),
        Some(other) => Err(ToolError::engine(format!(
            "db.ontology.get returned unexpected value: {other:?}"
        ))),
    }
}

fn search_entry(tool: &ResolvedTool) -> Result<Json, ToolError> {
    let input_schema = resolved_input_schema(tool)?;
    Ok(json!({
        "name": tool.name,
        "title": tool.title,
        "scope": tool.scope.kind().as_str(),
        "scopeId": tool.scope.entity_id(),
        "type": tool.tool_type.as_str(),
        "description": formatted_description(tool),
        "inputSchema": input_schema,
    }))
}

pub(super) fn call_search_tools(
    server: &McpServer,
    arguments: &Map<String, Json>,
) -> Result<String, ToolError> {
    let query = optional_string_arg_capped(arguments, mcp::ARG_QUERY, MAX_SEARCH_QUERY_BYTES)?
        .unwrap_or("");
    let scope = optional_parsed_arg(arguments, mcp::ARG_SCOPE, ToolScopeKind::from_str)?;
    let tool_type = optional_parsed_arg(arguments, mcp::ARG_TYPE, parse_tool_type)?;
    let limit = optional_positive_usize_arg(arguments, mcp::ARG_LIMIT)?;

    let catalog = ontology_catalog(server)?;
    let entries = catalog
        .search_matching(
            &ToolSearchQuery {
                query,
                scope,
                tool_type,
                limit,
            },
            |tool| admits_catalog_tool(server, tool),
        )
        .into_iter()
        .map(search_entry)
        .collect::<Result<Vec<Json>, ToolError>>()?;
    serde_json::to_string(&mcp::tools_list_result(entries)).map_err(ToolError::engine)
}

pub(super) fn call_meta_run_tool(
    server: &McpServer,
    arguments: &Map<String, Json>,
    expected_gate: Gate,
) -> Result<String, ToolError> {
    let (tool_name, tool_args) = call_object_parts(arguments)?;
    let bounds = RunBounds::from_arguments(arguments)?;

    let catalog = ontology_catalog(server)?;
    let Some(tool) = admitted_catalog_tool(server, &catalog, tool_name) else {
        return Err(ToolError::unknown_tool(tool_name));
    };
    expected_gate.require(catalog_tool_gate(tool))?;
    execute_ontology_tool(server, tool, tool_args, bounds)
}

fn execute_ontology_tool(
    server: &McpServer,
    tool: &ResolvedTool,
    arguments: &Map<String, Json>,
    bounds: RunBounds,
) -> Result<String, ToolError> {
    let gate = catalog_tool_gate(tool);
    let bound = tool
        .validate_and_bind_args(arguments)
        .map_err(|err| ToolError::invalid_params(err.to_string()))?;
    run_capped(server, bounds, |tools| tools.run(&tool.query, bound, gate))
}
