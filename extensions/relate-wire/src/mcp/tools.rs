//! The Relate MCP tool catalog (ADR-0442 §2, ADR-0447 §3): one table of
//! every tool name, its client-facing title and description, its input
//! schema, its capability annotations, and the mounts that serve it.
//!
//! Both MCP surfaces derive from this table and add nothing of their own but
//! policy:
//!
//! - the extension mount (`surfaces/relate-cli/src/extensions/mcp.rs`)
//!   serves its five rows as they are, and
//! - the product MCP server (`surfaces/relate-mcp/src/product.rs`) serves
//!   every row whose [`Served::product_tool`] is `Some` under its own
//!   exposure policy, applying its namespace prefix and hiding non-read-only
//!   rows when it runs read-only.
//!
//! No second table, no per-mount description, no parallel refusal string:
//! a rename is an edit here, and every surface's `tools/list` moves with it.

use serde_json::{json, Value};

mod result;
mod schema;

pub use result::{tool_result, BatchCypherResult, ToolCallResult, ToolContent, WriteCypherResult};
use schema::{
    batch_cypher_input_schema, cypher_input_schema, info_input_schema, ontology_input_schema,
    report_input_schema, run_tool_input_schema, schema_input_schema, search_tools_input_schema,
    statement_only_schema, submit_feedback_input_schema,
};
pub use schema::{
    InputSchema, ARG_ARGUMENTS, ARG_CATEGORY, ARG_ERROR_CODE, ARG_EXPECTED, ARG_FORMAT, ARG_LIMIT,
    ARG_MAX_ROWS, ARG_MODEL, ARG_NAME, ARG_OBSERVED, ARG_PARAMETERS, ARG_QUERY, ARG_REQUEST_ID,
    ARG_ROWS, ARG_SAMPLE_SIZE, ARG_SCOPE, ARG_STARTERS, ARG_STATEMENT, ARG_STATEMENTS, ARG_TEXT,
    ARG_TIMEOUT_SECONDS, ARG_TOOL, ARG_TYPE, ARG_URI,
};

pub use relate_model::mcp_tools::{
    BATCH_CYPHER, GET_INFO, GET_ONTOLOGY, GET_SCHEMA, READ_CYPHER, REPORT_OUTPUT, RUN_READ_TOOL,
    RUN_WRITE_TOOL, SEARCH_TOOLS, SUBMIT_FEEDBACK, UPDATE_SCHEMA, WRITE_CYPHER,
};

/// The read guard's pinned rejection text — the reference `mtp-neo4j-cypher`
/// server's wording, kept verbatim so a client keying on it behaves the
/// same against every Relate MCP surface. Both mounts' read tools refuse
/// a writing or schema statement with it.
pub const READ_ONLY_REJECTION: &str = "Only MATCH queries are allowed for read-query";

/// The write guard's pinned rejection text — [`READ_ONLY_REJECTION`]'s
/// sibling in the same wording, for a writing tool handed a pure read.
pub const WRITE_ONLY_REJECTION: &str = "Only write queries are allowed for write-query";

/// The DDL guard's pinned rejection text — [`READ_ONLY_REJECTION`]'s
/// sibling, in the same wording, for `update_schema`: a statement whose plan
/// carries no schema clause is refused before it reaches the graph.
pub const SCHEMA_ONLY_REJECTION: &str = "Only DDL queries are allowed for update-schema";

/// The stream-cap refusals' remedy tail (ADR-0598) — the one spelling
/// both the host's fatal refusal and the child kit's earlier refusal
/// print, so the advice cannot drift between the two sides of the mount.
/// The cap it answers is whole-import framing's whole-run bound; a
/// `per-batch` session never sees either text.
pub const STREAM_CAP_REMEDY: &str = "window the import or move the package to per-batch framing";

/// Typed dispatch identity for every built-in row served on the product MCP
/// server: carried by [`Served`] so adding a product row to [`TOOL_TABLE`]
/// requires wiring its handler at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductTool {
    WriteCypher,
    ReadCypher,
    GetSchema,
    GetInfo,
    GetOntology,
    SearchTools,
    RunReadTool,
    RunWriteTool,
    SubmitFeedback,
}

impl ProductTool {
    /// Canonical unprefixed wire name for this product MCP tool, drawn from
    /// `relate_model::mcp_tools` so `TOOL_TABLE` names and dispatch tags
    /// cannot drift apart.
    pub const fn name(self) -> &'static str {
        match self {
            Self::WriteCypher => WRITE_CYPHER,
            Self::ReadCypher => READ_CYPHER,
            Self::GetSchema => GET_SCHEMA,
            Self::GetInfo => GET_INFO,
            Self::GetOntology => GET_ONTOLOGY,
            Self::SearchTools => SEARCH_TOOLS,
            Self::RunReadTool => RUN_READ_TOOL,
            Self::RunWriteTool => RUN_WRITE_TOOL,
            Self::SubmitFeedback => SUBMIT_FEEDBACK,
        }
    }

    /// Whether this product MCP tool runs a Cypher statement capped by the
    /// server's per-call `max_rows` property (ADR-0880, ADR-0912).
    pub const fn caps_rows(self) -> bool {
        match self {
            Self::WriteCypher | Self::ReadCypher | Self::RunReadTool | Self::RunWriteTool => true,
            Self::GetSchema
            | Self::GetInfo
            | Self::GetOntology
            | Self::SearchTools
            | Self::SubmitFeedback => false,
        }
    }

    /// Whether this product MCP tool mutates the graph store and is therefore
    /// hidden and refused when the server runs `--read-only`.
    pub const fn writes_graph(self) -> bool {
        self.hints().writes_graph()
    }

    /// Canonical MCP capability annotations for this product tool — the single
    /// source of truth shared by `tools/list` annotations, read-only admission,
    /// and `tools/call` read/write gate selection.
    pub const fn hints(self) -> ToolHints {
        match self {
            Self::WriteCypher | Self::RunWriteTool => ToolHints::Destructive,
            Self::ReadCypher
            | Self::GetSchema
            | Self::GetInfo
            | Self::GetOntology
            | Self::SearchTools
            | Self::RunReadTool => ToolHints::ReadOnly,
            Self::SubmitFeedback => ToolHints::ExternalAction,
        }
    }
}

/// Extension-mount-only built-in MCP tool identifiers (the three rows served
/// only by `relate run <name>`, alongside the two shared Cypher rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionTool {
    UpdateSchema,
    BatchCypher,
    ReportOutput,
}

impl ExtensionTool {
    /// Canonical unprefixed wire name for this extension-only MCP tool.
    pub const fn name(self) -> &'static str {
        match self {
            Self::UpdateSchema => UPDATE_SCHEMA,
            Self::BatchCypher => BATCH_CYPHER,
            Self::ReportOutput => REPORT_OUTPUT,
        }
    }

    /// Canonical MCP capability annotations for this extension-only tool.
    pub const fn hints(self) -> ToolHints {
        match self {
            Self::UpdateSchema => ToolHints::NonDestructiveWrite,
            Self::BatchCypher => ToolHints::Destructive,
            Self::ReportOutput => ToolHints::ReadOnly,
        }
    }
}

/// Capability annotations rendered into every MCP `tools/list` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolHints {
    /// Read-only, non-destructive, idempotent local tool.
    ReadOnly,
    /// Non-destructive write tool (for example DDL `update_schema`).
    NonDestructiveWrite,
    /// Potentially destructive write tool.
    Destructive,
    /// Non-destructive external action (such as `submit_feedback`): not
    /// read-only so MCP hosts do not auto-approve off-machine sends.
    ExternalAction,
}

impl ToolHints {
    pub const fn read_only(self) -> bool {
        matches!(self, Self::ReadOnly)
    }

    pub const fn destructive(self) -> bool {
        matches!(self, Self::Destructive)
    }

    pub const fn idempotent(self) -> bool {
        matches!(self, Self::ReadOnly)
    }

    pub const fn open_world(self) -> bool {
        matches!(self, Self::ExternalAction)
    }

    /// Whether a tool in this annotation class mutates the local graph store.
    pub const fn writes_graph(self) -> bool {
        matches!(self, Self::NonDestructiveWrite | Self::Destructive)
    }

    /// Canonical read/write annotation preset from a tool's declared
    /// `read_only` flag (`ReadOnly` when true, `Destructive` otherwise).
    pub const fn from_read_only(read_only: bool) -> Self {
        if read_only {
            Self::ReadOnly
        } else {
            Self::Destructive
        }
    }
}

/// The mounts one table row serves — a closed three-state enum carrying one
/// typed tool identity (`ExtensionTool` or `ProductTool`) that owns both its
/// wire name and its [`ToolHints`], so an unserved row or mismatched
/// name/hint/tag combination cannot be constructed at compile time. Exposure
/// policy belongs to the product server (`relate_mcp`), not this wire kit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    /// Only the extension mount (always exposed there), carrying its
    /// [`ExtensionTool`] identity.
    ExtensionOnly(ExtensionTool),
    /// Only the product MCP server, carrying its [`ProductTool`] identity.
    ProductOnly(ProductTool),
    /// Both mounts, exposed under one name and one base `input_schema` builder
    /// (the product server attaches its live `max_rows` property to both shared
    /// Cypher tools, ADR-0880).
    Both(ProductTool),
}

impl Served {
    /// The unprefixed wire name derived from this row's single identity tag.
    pub const fn name(self) -> &'static str {
        match self {
            Self::ExtensionOnly(tool) => tool.name(),
            Self::Both(tool) | Self::ProductOnly(tool) => tool.name(),
        }
    }

    /// The MCP capability annotations derived from this row's single identity.
    pub const fn hints(self) -> ToolHints {
        match self {
            Self::ExtensionOnly(tool) => tool.hints(),
            Self::Both(tool) | Self::ProductOnly(tool) => tool.hints(),
        }
    }

    /// Whether this row belongs to the extension mount (`relate run <name>`).
    pub const fn serves_extension(self) -> bool {
        match self {
            Self::ExtensionOnly(_) | Self::Both(_) => true,
            Self::ProductOnly(_) => false,
        }
    }

    /// The product server's [`ProductTool`] identity when this row belongs to
    /// the product MCP server (`relate serve --mcp`).
    pub const fn product_tool(self) -> Option<ProductTool> {
        match self {
            Self::ExtensionOnly(_) => None,
            Self::Both(tool) | Self::ProductOnly(tool) => Some(tool),
        }
    }
}

/// One tool of the Relate MCP vocabulary: its identity, mount membership, and
/// capability annotations (`served`, which owns [`Self::name`] and
/// [`Self::hints`]), the client-facing title and description, and the typed
/// input schema. `input_schema` is a function so the table is a `const` without
/// building JSON trees at startup.
#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    /// The MCP annotation title a client shows.
    pub title: &'static str,
    /// The description a client reads — the tool-selection prompt.
    pub description: &'static str,
    /// The typed `inputSchema` builder.
    pub input_schema: fn() -> InputSchema,
    /// The mounts that serve the tool, carrying its single identity tag and
    /// capability hints.
    pub served: Served,
}

impl ToolSpec {
    /// The unprefixed tool name a `tools/call` names (derived once from
    /// [`Self::served`]; a serving mount may add its own namespace prefix).
    pub const fn name(&self) -> &'static str {
        self.served.name()
    }

    /// The MCP capability annotations (`readOnlyHint`, `destructiveHint`,
    /// `idempotentHint`) derived once from [`Self::served`].
    pub const fn hints(&self) -> ToolHints {
        self.served.hints()
    }

    /// Construct one [`TOOL_TABLE`] row.
    const fn row(
        served: Served,
        title: &'static str,
        description: &'static str,
        input_schema: fn() -> InputSchema,
    ) -> Self {
        Self {
            title,
            description,
            input_schema,
            served,
        }
    }
}

/// **The table** (ADR-0447 §3): every Relate MCP tool, spelled,
/// described and schema'd once. Table order is the listing order.
pub const TOOL_TABLE: &[ToolSpec] = &[
    ToolSpec::row(
        Served::Both(ProductTool::WriteCypher),
        "Write Cypher",
        "Execute one writing Cypher statement (CREATE, MERGE, SET, DELETE, …). \
         `parameters` is passed as the statement's parameters; an object with a `rows` \
         array feeds the statement's `$rows` parameter. Returns the mutation counters.",
        cypher_input_schema,
    ),
    ToolSpec::row(
        Served::Both(ProductTool::ReadCypher),
        "Read Cypher",
        "Execute one read-only Cypher statement. Returns the result's rows. \
         Write and schema (DDL) statements are rejected.",
        cypher_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::GetSchema),
        "Get Schema",
        "Get the schema of the graph store: node labels with their property \
         keys and inferred types, and the relationship types between them. Prefer \
         `get_ontology` when available for semantic domain context. `sample_size` \
         bounds how many nodes and relationships are examined per label (larger is \
         slower but more accurate; -1 examines all).",
        schema_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::GetInfo),
        "Get Store Info",
        "Get live metadata for the open graph store: layout, snapshot codec, \
         checkpoint state, exact live node and relationship counts, indexes, \
         constraints, active preview features, and configured server bounds.",
        info_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::GetOntology),
        "Get Ontology",
        "Get the stored Ontology Graph Spec document for semantic domain context \
         (labels, relationship semantics, descriptions, aliases, and constraints). Returns \
         null when no ontology is stored.",
        ontology_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::SearchTools),
        "Search Ontology Tools",
        "Search available ontology tools by keyword, scope (model, node, \
         relationship), or query type (CANONICAL_READ_QUERY, CANONICAL_WRITE_QUERY). \
         Returns matching tool names, descriptions, and full input schemas.",
        search_tools_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::RunReadTool),
        "Run Read Ontology Tool",
        "Execute a read-only ontology tool (CANONICAL_READ_QUERY) by its resolved \
         name with typed parameters. Write and schema statements are rejected.",
        run_tool_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::RunWriteTool),
        "Run Write Ontology Tool",
        "Execute a writing ontology tool (CANONICAL_WRITE_QUERY) by its resolved \
         name with typed parameters. Pure read statements are rejected.",
        run_tool_input_schema,
    ),
    ToolSpec::row(
        Served::ProductOnly(ProductTool::SubmitFeedback),
        "Submit Feedback",
        "Submit one person-consented feedback report about Relate friction, an unclear \
         error, unexpected behavior, or a missing capability. Always draft concise \
         one-sentence `expected` and `observed` descriptions (max 255 bytes each; no \
         secrets, emails, URLs, hosts, IP addresses, file paths, data filenames, Cypher \
         snippets, or pasted output), show the draft to the user, and call this tool \
         ONLY after the user explicitly approves. Requires the user's standing terminal \
         consent grant (`relate feedback enable`, 30 days per grant); never bypass or \
         work around a `not_enabled` or `authorization_expired` response.",
        submit_feedback_input_schema,
    ),
    ToolSpec::row(
        Served::ExtensionOnly(ExtensionTool::UpdateSchema),
        "Update Schema",
        "Execute one DDL statement (an index or a constraint). Returns the \
         schema object names it created. Data writes and reads are rejected.",
        statement_only_schema,
    ),
    ToolSpec::row(
        Served::ExtensionOnly(ExtensionTool::BatchCypher),
        "Batch Cypher",
        "Execute several writing statements in one transaction and return \
         their mutation counters in order. Under `whole-import` a failing statement \
         fails the run (the session's one transaction cannot roll back a single call); \
         under `per-batch` the call alone rolls back.",
        batch_cypher_input_schema,
    ),
    ToolSpec::row(
        Served::ExtensionOnly(ExtensionTool::ReportOutput),
        "Report Output",
        "Report the run's summary: one line of text plus optional starter \
         queries for the interactive handoff. Returns an empty object.",
        report_input_schema,
    ),
];

/// The table rows the extension mount serves, in table order.
pub fn extension_tools() -> impl Iterator<Item = &'static ToolSpec> {
    TOOL_TABLE
        .iter()
        .filter(|spec| spec.served.serves_extension())
}

/// Every built-in table row served on the product MCP server, in table order,
/// paired with its [`ProductTool`] identity.
pub fn product_tools() -> impl Iterator<Item = (&'static ToolSpec, ProductTool)> {
    TOOL_TABLE
        .iter()
        .filter_map(|spec| spec.served.product_tool().map(|tool| (spec, tool)))
}

/// Look up a single row in [`TOOL_TABLE`] by unprefixed tool name.
pub fn tool_spec(name: &str) -> Option<&'static ToolSpec> {
    TOOL_TABLE.iter().find(|spec| spec.name() == name)
}

/// Render one MCP `tools/list` entry with the canonical annotation shape.
pub fn render_tool_entry(
    name: String,
    title: &str,
    description: &str,
    input_schema: Value,
    hints: ToolHints,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
        "annotations": {
            "title": title,
            "readOnlyHint": hints.read_only(),
            "destructiveHint": hints.destructive(),
            "idempotentHint": hints.idempotent(),
            "openWorldHint": hints.open_world(),
        },
    })
}

/// Compose a client-facing MCP tool name from a serving mount's `prefix` and
/// an unprefixed `name` — the one namespace join shared by static table rows
/// and dynamic ontology catalog tools.
pub fn prefixed_name(prefix: &str, name: &str) -> String {
    format!("{prefix}{name}")
}

/// Render one [`ToolSpec`] into an MCP `tools/list` entry with `prefix` and a
/// caller-extended [`InputSchema`] (for example the product server attaching
/// its live `max_rows` property via [`InputSchema::with_property`]).
pub fn tool_entry_with_schema(spec: &ToolSpec, prefix: &str, input_schema: InputSchema) -> Value {
    render_tool_entry(
        prefixed_name(prefix, spec.name()),
        spec.title,
        spec.description,
        input_schema.into_value(),
        spec.hints(),
    )
}

/// Render one [`ToolSpec`] into an MCP `tools/list` entry with `prefix`.
pub fn tool_entry(spec: &ToolSpec, prefix: &str) -> Value {
    tool_entry_with_schema(spec, prefix, (spec.input_schema)())
}

/// Wrap rendered MCP tool entries in the `tools/list` response envelope — the
/// single wire-key home shared by the extension mount and the product server.
pub fn tools_list_result(tools: Vec<Value>) -> Value {
    json!({"tools": tools})
}

/// The extension mount's `tools/list` result, unprefixed.
pub fn extension_tools_list() -> Value {
    tools_list_result(extension_tools().map(|spec| tool_entry(spec, "")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_row(name: &str) -> &'static ToolSpec {
        tool_spec(name).unwrap_or_else(|| panic!("the table lists '{name}'"))
    }

    /// The vocabulary both mounts serve is spelled once, here: the
    /// extension mount's five and the product server's schema tool. A rename
    /// is an edit in this one place, and each surface's tests pin the same
    /// strings against its catalog.
    #[test]
    fn the_shared_tool_vocabulary_is_spelled_once() {
        assert_eq!(
            [
                WRITE_CYPHER,
                READ_CYPHER,
                GET_SCHEMA,
                GET_INFO,
                GET_ONTOLOGY,
                SEARCH_TOOLS,
                RUN_READ_TOOL,
                RUN_WRITE_TOOL,
                SUBMIT_FEEDBACK,
                UPDATE_SCHEMA,
                BATCH_CYPHER,
                REPORT_OUTPUT
            ],
            [
                "write_cypher",
                "read_cypher",
                "get_schema",
                "get_info",
                "get_ontology",
                "search_tools",
                "run_read_tool",
                "run_write_tool",
                "submit_feedback",
                "update_schema",
                "batch_cypher",
                "report_output"
            ]
        );
        let names: Vec<&str> = TOOL_TABLE.iter().map(ToolSpec::name).collect();
        assert_eq!(
            names,
            [
                WRITE_CYPHER,
                READ_CYPHER,
                GET_SCHEMA,
                GET_INFO,
                GET_ONTOLOGY,
                SEARCH_TOOLS,
                RUN_READ_TOOL,
                RUN_WRITE_TOOL,
                SUBMIT_FEEDBACK,
                UPDATE_SCHEMA,
                BATCH_CYPHER,
                REPORT_OUTPUT
            ]
        );
    }

    #[test]
    fn each_mount_lists_its_own_rows() {
        let extension: Vec<&str> = extension_tools().map(ToolSpec::name).collect();
        assert_eq!(
            extension,
            [
                WRITE_CYPHER,
                READ_CYPHER,
                UPDATE_SCHEMA,
                BATCH_CYPHER,
                REPORT_OUTPUT
            ]
        );
        let all_product: Vec<&str> = product_tools().map(|(spec, _)| spec.name()).collect();
        assert_eq!(
            all_product,
            [
                WRITE_CYPHER,
                READ_CYPHER,
                GET_SCHEMA,
                GET_INFO,
                GET_ONTOLOGY,
                SEARCH_TOOLS,
                RUN_READ_TOOL,
                RUN_WRITE_TOOL,
                SUBMIT_FEEDBACK,
            ]
        );
        for name in &all_product {
            assert!(
                relate_model::mcp_tools::is_reserved_product_mcp_tool_name(name),
                "every product-mount MCP tool must be reserved: {name}"
            );
        }
        assert_eq!(
            all_product.len(),
            relate_model::mcp_tools::RESERVED_PRODUCT_MCP_TOOL_NAMES.len()
        );
    }

    #[test]
    fn the_extension_catalog_is_the_mounts_five() {
        let list = extension_tools_list();
        let tools = list["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                WRITE_CYPHER,
                READ_CYPHER,
                UPDATE_SCHEMA,
                BATCH_CYPHER,
                REPORT_OUTPUT
            ]
        );
        let read_only = |name: &str| {
            tools.iter().find(|t| t["name"] == name).unwrap()["annotations"]["readOnlyHint"]
                .as_bool()
                .unwrap()
        };
        assert!(read_only(READ_CYPHER));
        assert!(read_only(REPORT_OUTPUT));
        assert!(!read_only(WRITE_CYPHER));
        assert!(!read_only(UPDATE_SCHEMA));
        assert!(!read_only(BATCH_CYPHER));
        // A writing tool that can delete says so; nothing else does.
        let destructive = |name: &str| {
            tools.iter().find(|t| t["name"] == name).unwrap()["annotations"]["destructiveHint"]
                .as_bool()
                .unwrap()
        };
        assert!(destructive(WRITE_CYPHER));
        assert!(destructive(BATCH_CYPHER));
        assert!(!destructive(READ_CYPHER));
        assert!(!destructive(UPDATE_SCHEMA));
        assert!(!destructive(REPORT_OUTPUT));
        // Every tool carries an object schema, and the ones that take an
        // argument name what they require.
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
        assert_eq!(
            (table_row(UPDATE_SCHEMA).input_schema)().into_value()["required"],
            json!(["statement"])
        );
        assert_eq!(
            (table_row(BATCH_CYPHER).input_schema)().into_value()["required"],
            json!(["statements"])
        );
        assert_eq!(
            (table_row(REPORT_OUTPUT).input_schema)().into_value()["required"],
            json!(["text"])
        );
    }

    /// The one renderer honours a prefix, which is all a serving mount adds
    /// on top of the table (the product server's namespace policy).
    #[test]
    fn a_prefixed_catalog_prefixes_every_name() {
        let entries: Vec<Value> = product_tools()
            .map(|(spec, _)| tool_entry(spec, "db1-"))
            .collect();
        let names: Vec<&str> = entries
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "db1-write_cypher",
                "db1-read_cypher",
                "db1-get_schema",
                "db1-get_info",
                "db1-get_ontology",
                "db1-search_tools",
                "db1-run_read_tool",
                "db1-run_write_tool",
                "db1-submit_feedback",
            ]
        );
    }
}
