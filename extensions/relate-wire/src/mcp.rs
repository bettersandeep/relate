//! The extension mount's MCP stdio wire (ADR-0442): the shared facts both
//! sides of the pipe need.
//!
//! The mount is MCP stdio (ADR-0447): the child writes JSON-RPC 2.0
//! requests on stdout and reads the host's JSON-RPC responses from stdin,
//! after one request envelope line on stdin — its resolved flag values. The
//! child is the MCP client (it drives the import), the host is the MCP
//! server (it owns the store).
//!
//! The JSON-RPC 2.0 records ([`Request`], [`Response`], [`RpcError`]) with
//! their strict decode and the error codes are the crate's shared
//! `jsonrpc` module, which the folder codec wire speaks too; this module
//! publishes them as the mount's. The kit has four parts, one module each:
//!
//! - `protocol` — the MCP revision this mount serves
//!   ([`MCP_PROTOCOL_VERSION`]) and its
//!   notification names, the one shared object-or-refuse read
//!   ([`object_member`]) the params and member extractions of both sides
//!   consult, the [`ServerFacts`] the `initialize` result carries (MCP's
//!   revision, capabilities and server identity, plus the mount's store
//!   facts — the commit policy, the caps, and the store's [`Capacity`]),
//!   and the request framing bound derived from the statement cap;
//! - `budget` — the whole-run [`StreamBudget`] both sides of the mount
//!   charge their request lines against under whole-import framing
//!   (ADR-0598): the one derivation of whether a session's stream
//!   answers to a cap, and the one line-cost rule a written or read
//!   line charges;
//! - `tools` (with `tools/schema` for input-schema builders and `tools/result`
//!   for wire envelopes and writing results) — the one tool table both MCP
//!   surfaces serve ([`TOOL_TABLE`], [`extension_tools`], [`product_tools`],
//!   [`tool_entry`], [`tools_list_result`], [`render_tool_entry`]): every name,
//!   description, input schema and annotation, plus the pinned rejection
//!   texts; each mount serves the rows [`Served`] marks for it, with the
//!   product server applying its own exposure policy and namespace prefix. The
//!   submodules also carry the [`ToolCallResult`] envelope the host writes and
//!   the child decodes, and the two writing results ([`WriteCypherResult`],
//!   [`BatchCypherResult`]) with the store's remaining bytes;
//! - `child` — the child-side client kit ([`McpChild`], [`serve`]): the
//!   initialize handshake, `tools/call` per record, the chunked
//!   `write_cypher`, and the typed [`McpChildError`] refusals.
//!
//! Layering across the MCP crates: this kit owns the tool table, input
//! schemas, pinned refusal texts, and pure wire envelopes (pure std +
//! serde_json, so a child links it without touching a store);
//! `relate_mcp::tools` owns the shared argument extraction and `Tools`
//! execution both mounts call; `relate_mcp::exposure` owns the `--tools` mode
//! vocabulary, preview gate, and product-tool admission; `relate_mcp::product`
//! owns the product envelope and catalog-tool listing; and the CLI
//! (`surfaces/relate-cli/src/extensions/mcp.rs`)
//! owns the extension mount's session, transport, and caps. The manifest's
//! `protocol` and the handshake's `protocolVersion` are the same fact:
//! [`MCP_PROTOCOL_VERSION`], the one revision this mount serves.

mod budget;
mod child;
mod protocol;
mod tools;

pub use crate::jsonrpc::{
    decode_request, Request, RequestError, Response, ResponseError, RpcError, INTERNAL_ERROR,
    INVALID_PARAMS, INVALID_REQUEST, JSONRPC_VERSION, METHOD_NOT_FOUND, PARSE_ERROR,
    RESOURCE_NOT_FOUND,
};
pub use budget::{StreamBudget, StreamCapExceeded};
pub use child::{serve, McpChild, McpChildError, StdioChild};
pub use protocol::{
    is_notification, object_member, request_bytes_cap, tools_list_changed_notification, Capacity,
    CapsFacts, CommitFacts, ServerCapabilities, ServerFacts, ServerInfo, ToolsCapability,
    MCP_PROTOCOL_VERSION, METHOD_INITIALIZE, METHOD_INITIALIZED, METHOD_PING,
    METHOD_RESOURCES_LIST, METHOD_RESOURCES_READ, METHOD_TOOLS_CALL, METHOD_TOOLS_LIST,
    METHOD_TOOLS_LIST_CHANGED, PRODUCT_DEFAULT_PROTOCOL_VERSION, REQUEST_ENVELOPE_HEADROOM,
    RESOURCE_STORE_INFO_URI,
};
pub use tools::{
    extension_tools, extension_tools_list, prefixed_name, product_tools, render_tool_entry,
    tool_entry, tool_entry_with_schema, tool_result, tool_spec, tools_list_result,
    BatchCypherResult, ExtensionTool, InputSchema, ProductTool, Served, ToolCallResult,
    ToolContent, ToolHints, ToolSpec, WriteCypherResult, ARG_ARGUMENTS, ARG_CATEGORY,
    ARG_ERROR_CODE, ARG_EXPECTED, ARG_FORMAT, ARG_LIMIT, ARG_MAX_ROWS, ARG_MODEL, ARG_NAME,
    ARG_OBSERVED, ARG_PARAMETERS, ARG_QUERY, ARG_REQUEST_ID, ARG_ROWS, ARG_SAMPLE_SIZE, ARG_SCOPE,
    ARG_STARTERS, ARG_STATEMENT, ARG_STATEMENTS, ARG_TEXT, ARG_TIMEOUT_SECONDS, ARG_TOOL, ARG_TYPE,
    ARG_URI, BATCH_CYPHER, GET_INFO, GET_ONTOLOGY, GET_SCHEMA, READ_CYPHER, READ_ONLY_REJECTION,
    REPORT_OUTPUT, RUN_READ_TOOL, RUN_WRITE_TOOL, SCHEMA_ONLY_REJECTION, SEARCH_TOOLS,
    STREAM_CAP_REMEDY, SUBMIT_FEEDBACK, TOOL_TABLE, UPDATE_SCHEMA, WRITE_CYPHER,
    WRITE_ONLY_REJECTION,
};
