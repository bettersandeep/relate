//! Input JSON-Schema builders and canonical argument-name constants for the
//! shared MCP [`TOOL_TABLE`](super::TOOL_TABLE).

use serde_json::{json, Map, Value};

/// Canonical MCP argument names shared by the wire JSON schemas and
/// `relate-mcp`'s argument extractors so no wire parameter name is spelled twice.
pub const ARG_ARGUMENTS: &str = "arguments";
pub const ARG_CATEGORY: &str = "category";
pub const ARG_ERROR_CODE: &str = "error_code";
pub const ARG_EXPECTED: &str = "expected";
pub const ARG_FORMAT: &str = "format";
pub const ARG_LIMIT: &str = "limit";
pub const ARG_MAX_ROWS: &str = "max_rows";
pub const ARG_MODEL: &str = "model";
pub const ARG_NAME: &str = "name";
pub const ARG_OBSERVED: &str = "observed";
pub const ARG_PARAMETERS: &str = "parameters";
pub const ARG_QUERY: &str = "query";
pub const ARG_REQUEST_ID: &str = "request_id";
pub const ARG_ROWS: &str = "rows";
pub const ARG_SAMPLE_SIZE: &str = "sample_size";
pub const ARG_SCOPE: &str = "scope";
pub const ARG_STARTERS: &str = "starters";
pub const ARG_STATEMENT: &str = "statement";
pub const ARG_STATEMENTS: &str = "statements";
pub const ARG_TEXT: &str = "text";
pub const ARG_TIMEOUT_SECONDS: &str = "timeout_seconds";
pub const ARG_TOOL: &str = "tool";
pub const ARG_TYPE: &str = "type";
pub const ARG_URI: &str = "uri";

/// Typed object-shaped MCP tool `inputSchema` carrying its `properties` map
/// and derived `required` key list so builders and mount-specific extensions
/// (such as the product server's live `max_rows` property) attach properties
/// through one chainable API without untyped `Value` mutation, duplicate
/// required-key lists, or panicking invariants.
#[derive(Debug, Clone)]
pub struct InputSchema {
    properties: Map<String, Value>,
    required: Vec<&'static str>,
}

impl InputSchema {
    fn new() -> Self {
        Self {
            properties: Map::new(),
            required: Vec::new(),
        }
    }

    /// Attach or replace one optional property on this tool's `inputSchema`.
    pub fn with_property(mut self, key: &str, property: Value) -> Self {
        self.properties.insert(key.to_owned(), property);
        self
    }

    /// Attach one required property on this tool's `inputSchema`, recording
    /// `key` in both `properties` and `required` once so the two cannot drift.
    fn with_required_property(mut self, key: &'static str, property: Value) -> Self {
        self.properties.insert(key.to_owned(), property);
        self.required.push(key);
        self
    }

    /// Serialize this schema into its JSON Schema `{"type": "object", …}` wire
    /// form, omitting `"required"` when empty.
    pub fn into_value(self) -> Value {
        let mut obj = Map::new();
        obj.insert("type".into(), json!("object"));
        obj.insert("properties".into(), Value::Object(self.properties));
        if !self.required.is_empty() {
            obj.insert("required".into(), json!(self.required));
        }
        Value::Object(obj)
    }
}

fn timeout_seconds_property() -> Value {
    json!({
        "type": "number",
        "description": "The statement's time budget in seconds; it replaces the \
                        server default. 0 asks for no bound (a server ceiling \
                        may still apply). A statement over its budget is cancelled.",
    })
}

/// Shared single-statement object schema (`statement` + optional `parameters`),
/// reused by single-statement Cypher tools and each item of `batch_cypher`.
fn statement_and_parameters_schema() -> InputSchema {
    InputSchema::new()
        .with_required_property(
            ARG_STATEMENT,
            json!({
                "type": "string",
                "description": "The Cypher statement.",
            }),
        )
        .with_property(
            ARG_PARAMETERS,
            json!({
                "type": "object",
                "description": "The statement's parameters; a `rows` array feeds `$rows`.",
                "default": {},
            }),
        )
}

/// The one statement-argument schema: a `statement` string, an optional
/// `parameters` object, and an optional `timeout_seconds` budget — the shape
/// both cypher tools take, the extension mount's writing/reading calls and
/// the product server's alike.
pub(super) fn cypher_input_schema() -> InputSchema {
    statement_and_parameters_schema().with_property(ARG_TIMEOUT_SECONDS, timeout_seconds_property())
}

/// The `get_schema` argument schema: the optional per-label sample size.
pub(super) fn schema_input_schema() -> InputSchema {
    InputSchema::new().with_property(
        ARG_SAMPLE_SIZE,
        json!({
            "type": "integer",
            "description": "The sample size used to infer the graph schema. Larger \
                            samples are slower, but more accurate. Smaller samples are \
                            faster, but might miss information. -1 samples the whole \
                            graph.",
        }),
    )
}

/// The `get_info` argument schema: takes no arguments.
pub(super) fn info_input_schema() -> InputSchema {
    InputSchema::new()
}

/// The `get_ontology` argument schema: the optional document format.
pub(super) fn ontology_input_schema() -> InputSchema {
    let default = relate_model::mcp_tools::DEFAULT_ONTOLOGY_DOCUMENT_FORMAT;
    let formats = relate_model::mcp_tools::ONTOLOGY_DOCUMENT_FORMATS
        .iter()
        .map(|fmt| format!("'{fmt}'"))
        .collect::<Vec<_>>()
        .join(" or ");
    InputSchema::new().with_property(
        ARG_FORMAT,
        json!({
            "type": "string",
            "enum": relate_model::mcp_tools::ONTOLOGY_DOCUMENT_FORMATS,
            "default": default,
            "description": format!(
                "Output format of the stored ontology document: {formats} (default '{default}')."
            ),
        }),
    )
}

/// The `search_tools` argument schema: optional keyword query, scope filter,
/// query-type filter, and result limit.
pub(super) fn search_tools_input_schema() -> InputSchema {
    InputSchema::new()
        .with_property(
            ARG_QUERY,
            json!({
                "type": "string",
                "description": "Free-text keyword search over tool name, title, description, entity id, entity aliases, and parameter names.",
            }),
        )
        .with_property(
            ARG_SCOPE,
            json!({
                "type": "string",
                "enum": relate_model::mcp_tools::ONTOLOGY_TOOL_SCOPES,
                "description": "Filter tools by ontology scope.",
            }),
        )
        .with_property(
            ARG_TYPE,
            json!({
                "type": "string",
                "enum": relate_model::mcp_tools::ONTOLOGY_TOOL_TYPES,
                "description": "Filter tools by ontology query type.",
            }),
        )
        .with_property(
            ARG_LIMIT,
            json!({
                "type": "integer",
                "minimum": 1,
                "description": "Maximum number of matching tools to return.",
            }),
        )
}

/// The `run_read_tool` / `run_write_tool` argument schema: resolved tool name,
/// optional typed arguments object, and optional per-call timeout.
pub(super) fn run_tool_input_schema() -> InputSchema {
    InputSchema::new()
        .with_required_property(
            ARG_NAME,
            json!({
                "type": "string",
                "description": "Resolved ontology tool name (as returned by search_tools).",
            }),
        )
        .with_property(
            ARG_ARGUMENTS,
            json!({
                "type": "object",
                "description": "Typed parameter arguments matching the tool's inputSchema.",
                "default": {},
            }),
        )
        .with_property(ARG_TIMEOUT_SECONDS, timeout_seconds_property())
}

/// The `update_schema` argument schema: the DDL statement alone.
pub(super) fn statement_only_schema() -> InputSchema {
    InputSchema::new().with_required_property(
        ARG_STATEMENT,
        json!({"type": "string", "description": "The DDL statement."}),
    )
}

/// The `batch_cypher` argument schema: the statements, each with its
/// optional parameters.
pub(super) fn batch_cypher_input_schema() -> InputSchema {
    InputSchema::new().with_required_property(
        ARG_STATEMENTS,
        json!({
            "type": "array",
            "description": "The statements, each with its optional parameters.",
            "items": statement_and_parameters_schema().into_value(),
        }),
    )
}

/// The `report_output` argument schema: the summary line and the optional
/// starters.
pub(super) fn report_input_schema() -> InputSchema {
    InputSchema::new()
        .with_required_property(
            ARG_TEXT,
            json!({
                "type": "string",
                "description": "One summary line reporting what was written.",
            }),
        )
        .with_property(
            ARG_STARTERS,
            json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "Optional Cypher queries offered to the user after the import.",
            }),
        )
}

/// The `submit_feedback` argument schema: required `expected` and `observed`
/// descriptions plus optional closed-set metadata and idempotency key.
pub(super) fn submit_feedback_input_schema() -> InputSchema {
    let default_category = relate_model::mcp_tools::DEFAULT_FEEDBACK_CATEGORY;
    InputSchema::new()
        .with_required_property(
            ARG_EXPECTED,
            json!({
                "type": "string",
                "description": "Concise description of what was expected (max 255 bytes; no secrets, emails, URLs, hosts, IPs, paths, data filenames, Cypher, or pasted output).",
            }),
        )
        .with_required_property(
            ARG_OBSERVED,
            json!({
                "type": "string",
                "description": "Concise description of what actually happened (max 255 bytes; same content policy as `expected`).",
            }),
        )
        .with_property(
            ARG_CATEGORY,
            json!({
                "type": "string",
                "enum": relate_model::mcp_tools::FEEDBACK_CATEGORIES,
                "default": default_category,
                "description": format!("Feedback category (default '{default_category}')."),
            }),
        )
        .with_property(
            ARG_TOOL,
            json!({
                "type": "string",
                "description": "Optional failing MCP tool name (closed-set built-in name; omit to auto-fill from the last failing MCP tool).",
            }),
        )
        .with_property(
            ARG_ERROR_CODE,
            json!({
                "type": "string",
                "description": "Optional closed-set error code (omit to auto-fill from the last failing MCP tool).",
            }),
        )
        .with_property(
            ARG_MODEL,
            json!({
                "type": "string",
                "description": "Optional lowercase provider-prefixed model label (max 40 chars, e.g. 'claude-opus-5-5').",
            }),
        )
        .with_property(
            ARG_REQUEST_ID,
            json!({
                "type": "string",
                "description": "Optional lowercase UUIDv4 for safe idempotent retries after a failed or unknown outcome.",
            }),
        )
}
