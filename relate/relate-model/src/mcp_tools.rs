//! Shared MCP tool names across engine validation and MCP mounts.

pub const WRITE_CYPHER: &str = "write_cypher";
pub const READ_CYPHER: &str = "read_cypher";
pub const GET_SCHEMA: &str = "get_schema";
pub const GET_INFO: &str = "get_info";
pub const GET_ONTOLOGY: &str = "get_ontology";
pub const SEARCH_TOOLS: &str = "search_tools";
pub const RUN_READ_TOOL: &str = "run_read_tool";
pub const RUN_WRITE_TOOL: &str = "run_write_tool";
pub const SUBMIT_FEEDBACK: &str = "submit_feedback";
pub const UPDATE_SCHEMA: &str = "update_schema";
pub const BATCH_CYPHER: &str = "batch_cypher";
pub const REPORT_OUTPUT: &str = "report_output";

/// Built-in product MCP tool names that ontology tools may never collide with.
///
/// Extension-mount-only tools (`update_schema`, `batch_cypher`, `report_output`)
/// are deliberately excluded because the product MCP server never lists them;
/// `extensions/relate-wire` pins every product-served row in `TOOL_TABLE`
/// against this set.
pub const RESERVED_PRODUCT_MCP_TOOL_NAMES: &[&str] = &[
    GET_SCHEMA,
    GET_INFO,
    GET_ONTOLOGY,
    READ_CYPHER,
    WRITE_CYPHER,
    SEARCH_TOOLS,
    RUN_READ_TOOL,
    RUN_WRITE_TOOL,
    SUBMIT_FEEDBACK,
];

/// Whether `name` collides with a built-in product MCP tool name.
pub fn is_reserved_product_mcp_tool_name(name: &str) -> bool {
    RESERVED_PRODUCT_MCP_TOOL_NAMES.contains(&name)
}

/// Default wire format for `get_ontology`'s `format` argument.
pub const DEFAULT_ONTOLOGY_DOCUMENT_FORMAT: &str = "yaml";

/// Canonical wire names for `get_ontology`'s `format` argument, shared by the
/// wire JSON Schema (`relate-wire`) and `relate-ontology::DocumentFormat`.
pub const ONTOLOGY_DOCUMENT_FORMATS: &[&str] = &[DEFAULT_ONTOLOGY_DOCUMENT_FORMAT, "json"];

/// Canonical wire names for `search_tools`'s `scope` filter, shared by the
/// wire JSON Schema (`relate-wire`) and `relate-ontology::ToolScopeKind`.
pub const ONTOLOGY_TOOL_SCOPES: &[&str] = &["model", "node", "relationship"];

/// Canonical wire names for `search_tools`'s `type` filter, shared by the
/// wire JSON Schema (`relate-wire`) and `relate-ontology::ToolType`.
pub const ONTOLOGY_TOOL_TYPES: &[&str] = &["CANONICAL_READ_QUERY", "CANONICAL_WRITE_QUERY"];

/// Default wire category for `submit_feedback`'s `category` argument.
pub const DEFAULT_FEEDBACK_CATEGORY: &str = "friction";

/// Canonical wire categories for `submit_feedback`'s `category` argument,
/// shared with `relate-feedback::report::Category::ALL`.
pub const FEEDBACK_CATEGORIES: &[&str] = &[
    DEFAULT_FEEDBACK_CATEGORY,
    "unclear_error",
    "unexpected_behavior",
    "missing_capability",
];
