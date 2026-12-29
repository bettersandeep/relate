//! The MCP server core: protocol dispatch plus the [`serve`] entry point
//! `relate serve --mcp PORT|stdio` calls (LABS-381, ADR-0368 retired the
//! standalone `relate-mcp` binary; mirroring how `relate-bolt`'s lib
//! exposes `serve`).

use std::fmt;
use std::path::{Path, PathBuf};

use relate::Database;
use relate_auth::AuthConfig;
use relate_wire::mcp::{decode_request, Response, RpcError, METHOD_NOT_FOUND};
use serde_json::{json, Value};

use crate::errors::McpErrorCode;
use crate::exposure::{OntologyExposure, OntologyToolsMode};
use crate::product::{FeedbackSession, SessionContext, ToolReply};

/// Which wire the server listens on (ADR-0232 §4: both stdio and streamable
/// HTTP; legacy SSE is deliberately absent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Newline-delimited JSON-RPC over stdin/stdout — for MCP hosts that
    /// spawn the server as a child process. No auth challenge (no trust
    /// boundary to cross).
    Stdio,
    /// Streamable HTTP: `POST` of complete JSON-RPC messages on
    /// `host:port`, RFC 7617 Basic auth on every request, stateless per
    /// request (no `Mcp-Session-Id`).
    Http {
        /// Bind host (e.g. `127.0.0.1`).
        host: String,
        /// Bind port (e.g. `8000`).
        port: u16,
    },
}

/// Server configuration: transport, auth, and tool behavior.
#[derive(Clone, Debug)]
pub struct McpServerConfig {
    /// The transport to serve on.
    pub transport: Transport,
    /// The resolved credential story (ADR-0232 §1). Only the HTTP transport
    /// consults it; stdio skips the challenge entirely.
    pub auth: AuthConfig,
    /// Optional tool-name prefix: with namespace `"db"`, the tools list as
    /// `db-get_schema`, `db-read_cypher`, `db-write_cypher` (mirrors the
    /// reference server's namespacing).
    pub namespace: String,
    /// When true, only tools declared read-only are listed and callable:
    /// `write_cypher`, `run_write_tool`, and every `CANONICAL_WRITE_QUERY`
    /// ontology catalog tool are hidden and refused (the reference server's
    /// `--read-only`).
    pub read_only: bool,
    /// Default per-label sample size for `get_schema`; `None` scans every
    /// node (the `-1` of the wire/CLI edge, converted on the way in). A
    /// call's `sample_size` argument overrides it.
    pub schema_sample_size: Option<u64>,
    /// Cap on simultaneously open HTTP connections (default
    /// [`relate_serve::DEFAULT_MAX_CONNECTIONS`]); an over-cap
    /// connection is accepted then immediately closed (ADR-0110's policy).
    /// The stdio transport has no sockets and ignores it.
    pub max_connections: usize,
    /// Per-read timeout on HTTP connections: a stalled reader is dropped
    /// instead of pinning its connection thread (default
    /// [`relate_serve::DEFAULT_READ_TIMEOUT`]).
    pub read_timeout: std::time::Duration,
    /// Absolute deadline for a complete HTTP request header block
    /// (default [`relate_serve::DEFAULT_HEADER_DEADLINE`], 10 s;
    /// ADR-0451): the per-read timeout is re-armed to the remaining time,
    /// so trickled headers cannot hold a worker. `Duration::ZERO` disables
    /// it. The stdio transport has no sockets and ignores it.
    pub header_deadline: std::time::Duration,
    /// The process-wide connection cap shared with the other listeners
    /// (ADR-0333), the same `HttpConfig` precedent. `None` builds a cap
    /// from [`Self::max_connections`].
    pub connection_cap: Option<std::sync::Arc<relate_serve::ConnectionCap>>,
    /// Absolute deadline for a complete HTTP request body
    /// (default [`relate_serve::DEFAULT_BODY_DEADLINE`], 60 s;
    /// ADR-0451): re-armed per read like the header deadline, so a trickled
    /// declared body cannot hold a worker. `Duration::ZERO` disables it.
    /// The stdio transport has no sockets and ignores it.
    pub body_deadline: std::time::Duration,
    /// The statement deadline policy (ADR-0692): the default budget of a
    /// tool call's statement, and the optional ceiling over it and over
    /// the call's `timeout_seconds`. Default
    /// [`relate::TimeoutPolicy::SERVED`] (30 s, no ceiling).
    pub statement_timeout: relate::TimeoutPolicy,
    /// The default result cap of `read_cypher` / `write_cypher` (ADR-0880):
    /// 100 rows or 64 KiB of rendered rows, whichever binds first. A call's
    /// own `max_rows` can only lower it.
    pub result_cap: crate::result_cap::ResultCap,
    /// Exposure mode for Ontology Graph Spec 2.0.0 tools (ADR-0912). `None`
    /// defaults to `List` when the `ontology-tools` preview feature is enabled,
    /// and `Off` otherwise. Explicit `List` or `Search` fails startup when
    /// `ontology-tools` preview is disabled.
    pub ontology_tools: Option<OntologyToolsMode>,
    /// Whether to expose live store metadata via `get_info` and `relate://info`
    /// (ADR-1078). `None` (default) follows the opened store's `relate.yaml`
    /// `mcp.store_info` setting (default `false`); `Some(bool)` overrides it.
    pub store_info: Option<bool>,
    /// Optional override for the per-user config directory holding the
    /// feedback consent record (`config.json`) and local receipt log
    /// (`feedback-receipts.jsonl`). When `None`, resolves via the shared
    /// `relate-codec-host` config-directory rule.
    pub feedback_config_dir: Option<PathBuf>,
}

impl McpServerConfig {
    /// Validate the admission deadlines against the library bound
    /// (ADR-0451). The CLI resolver already enforces it; this is the guard
    /// for a directly constructed config entering the library.
    pub fn validate(&self) -> Result<(), String> {
        relate_serve::validate_admission_deadlines(self.header_deadline, self.body_deadline)
    }
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            transport: Transport::Stdio,
            auth: AuthConfig::None,
            namespace: String::new(),
            read_only: false,
            schema_sample_size: Some(1000),
            max_connections: relate_serve::DEFAULT_MAX_CONNECTIONS,
            read_timeout: relate_serve::DEFAULT_READ_TIMEOUT,
            header_deadline: relate_serve::DEFAULT_HEADER_DEADLINE,
            connection_cap: None,
            body_deadline: relate_serve::DEFAULT_BODY_DEADLINE,
            statement_timeout: relate::TimeoutPolicy::SERVED,
            result_cap: crate::result_cap::ResultCap::shipped(),
            ontology_tools: None,
            store_info: None,
            feedback_config_dir: None,
        }
    }
}

/// Errors from [`serve`] and the transport loops.
#[derive(Debug)]
pub enum ServeError {
    /// An underlying I/O failure (bind, accept, read, write).
    Io(std::io::Error),
    /// A configuration value failed validation at an entry point.
    InvalidConfig(String),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServeError::Io(err) => write!(f, "I/O error: {err}"),
            ServeError::InvalidConfig(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ServeError::Io(err) => Some(err),
            ServeError::InvalidConfig(_) => None,
        }
    }
}

impl From<std::io::Error> for ServeError {
    fn from(err: std::io::Error) -> Self {
        ServeError::Io(err)
    }
}

impl ServeError {
    /// A config validation failure: the one typed-error mapping for every
    /// entry point that accepts a directly constructed config.
    pub(crate) fn invalid_config(message: String) -> Self {
        Self::InvalidConfig(message)
    }
}

/// The wire/CLI edge's sample-size convention (reference-server
/// compatibility): `-1` means a full scan, other negatives are invalid.
/// Everything inside the server carries the typed `Option<u64>` instead
/// (`None` = full scan).
pub fn sample_size_at_edge(value: i64) -> Result<Option<u64>, String> {
    match value {
        -1 => Ok(None),
        n if n < 0 => Err(format!("sample_size must be -1 or non-negative, got {n}")),
        n => Ok(Some(n as u64)),
    }
}

/// The MCP server: a `Database` handle plus configuration, dispatching
/// JSON-RPC messages for `initialize`, `ping`, `tools/list` and
/// `tools/call`.
pub struct McpServer {
    db: std::sync::Arc<Database>,
    /// The validated configuration as handed in at construction; every
    /// pass-through knob is stored and read in one place.
    config: McpServerConfig,
    /// Pre-normalized tool-name prefix (`""` or `"<namespace>-"`) resolved once
    /// at construction so `tools/list` and `tools/call` borrow without re-deriving.
    namespace_prefix: String,
    /// Resolved ontology surface exposure (`get_ontology` + `--tools`, ADR-0912).
    ontology_exposure: OntologyExposure,
    /// Whether `get_info` and `relate://info` are enabled (ADR-1078).
    store_info_enabled: bool,
    /// Single-client stdio session metadata for closed-set `submit_feedback`
    /// enrichment; unused on stateless `Transport::Http`.
    feedback_session: FeedbackSession,
}

impl McpServer {
    /// Build a server over `db` from its configuration, validating both
    /// admission deadlines (ADR-0451) and `--tools` preview gating (ADR-0912).
    pub fn new(db: Database, config: McpServerConfig) -> Result<Self, ServeError> {
        Self::new_shared(std::sync::Arc::new(db), config)
    }

    /// Build a server over a shared `db` handle: the embedding CLI
    /// (`relate serve`) opens one store and hands an `Arc` of it to
    /// every network surface it hosts (ADR-0232 Consequences).
    pub fn new_shared(
        db: std::sync::Arc<Database>,
        config: McpServerConfig,
    ) -> Result<Self, ServeError> {
        config.validate().map_err(ServeError::invalid_config)?;
        let ontology_exposure =
            OntologyExposure::resolve(db.preview_features(), config.ontology_tools)
                .map_err(|err| ServeError::invalid_config(err.to_string()))?;
        let store_info_enabled = config
            .store_info
            .unwrap_or_else(|| db.mcp_store_info_enabled());
        let namespace_prefix = if config.namespace.is_empty() || config.namespace.ends_with('-') {
            config.namespace.clone()
        } else {
            format!("{}-", config.namespace)
        };
        Ok(Self {
            db,
            config,
            namespace_prefix,
            ontology_exposure,
            store_info_enabled,
            feedback_session: FeedbackSession::default(),
        })
    }

    /// The configured transport (read by [`serve_shared`] after construction).
    pub(crate) fn transport(&self) -> &Transport {
        &self.config.transport
    }

    /// The resolved auth configuration (the HTTP transport checks it).
    pub fn auth(&self) -> &AuthConfig {
        &self.config.auth
    }

    /// The database this server exposes.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// The tool-name namespace prefix (`""` or `"<namespace>-"`).
    pub fn namespace_prefix(&self) -> &str {
        &self.namespace_prefix
    }

    /// Whether only read-only tools are admitted (when true, `write_cypher`,
    /// `run_write_tool`, and `CANONICAL_WRITE_QUERY` catalog tools are hidden
    /// and refused).
    pub fn read_only(&self) -> bool {
        self.config.read_only
    }

    pub(crate) fn ontology_exposure(&self) -> OntologyExposure {
        self.ontology_exposure
    }

    /// Whether `get_info` and `relate://info` are enabled on this server (ADR-1078).
    pub fn store_info_enabled(&self) -> bool {
        self.store_info_enabled
    }

    pub(crate) fn advertises_tools_list_changed(&self) -> bool {
        matches!(self.transport(), Transport::Stdio)
            && self.ontology_exposure.exposes_catalog_tools()
    }

    /// Monotonic revision of the store's ontology document — drives stdio
    /// `notifications/tools/list_changed` (ADR-0912) because the ontology
    /// catalog is the only dynamic input to `tools/list`.
    pub(crate) fn ontology_revision(&self) -> u64 {
        self.db.ontology_revision()
    }

    /// The default `get_schema` sample size (`None` = full scan).
    pub fn schema_sample_size(&self) -> Option<u64> {
        self.config.schema_sample_size
    }

    // The admission-accessor family (cap, per-read timeout, both deadlines)
    // is crate-internal: an embedder configures through the public
    // `McpServerConfig`, and only this crate's own transport reads the
    // resolved values back. One visibility policy for the whole family
    // (the repo's pub(crate)-until-a-second-crate-needs-it rule).
    /// The configured process-wide cap (`None` builds one from
    /// [`Self::max_connections`]).
    pub(crate) fn connection_cap(&self) -> Option<std::sync::Arc<relate_serve::ConnectionCap>> {
        self.config.connection_cap.clone()
    }

    /// The HTTP connection cap (the ADR-0110 bar).
    pub(crate) fn max_connections(&self) -> usize {
        self.config.max_connections
    }

    /// The per-read timeout on HTTP connections.
    pub(crate) fn read_timeout(&self) -> std::time::Duration {
        self.config.read_timeout
    }

    /// The absolute header deadline on HTTP connections (zero = disabled).
    pub(crate) fn header_deadline(&self) -> std::time::Duration {
        self.config.header_deadline
    }

    /// The statement deadline policy tool calls resolve their budget
    /// against (ADR-0692): default budget and optional ceiling.
    pub(crate) fn statement_timeout(&self) -> relate::TimeoutPolicy {
        self.config.statement_timeout
    }

    /// The result cap tool calls run under (ADR-0880).
    pub(crate) fn result_cap(&self) -> crate::result_cap::ResultCap {
        self.config.result_cap
    }

    /// The absolute body deadline on HTTP connections (zero = disabled).
    pub(crate) fn body_deadline(&self) -> std::time::Duration {
        self.config.body_deadline
    }

    pub(crate) fn feedback_config_dir(&self) -> Option<&Path> {
        self.config.feedback_config_dir.as_deref()
    }

    pub(crate) fn session_context(&self) -> SessionContext {
        if matches!(self.transport(), Transport::Stdio) {
            self.feedback_session.snapshot()
        } else {
            SessionContext::default()
        }
    }

    pub(crate) fn record_failure(&self, tool: &'static str, code: McpErrorCode) {
        if matches!(self.transport(), Transport::Stdio) {
            self.feedback_session.record_failure(tool, code);
        }
    }

    /// Handle one JSON-RPC message body. Returns `None` for notifications
    /// (no response is written), `Some(response_json)` otherwise — including
    /// for decode refusals, which answer with the shared strict decode's
    /// JSON-RPC error envelope (`id: null`) and its pinned wording, the
    /// same policy the extension mount answers with.
    pub fn handle_message(&self, body: &str) -> Option<String> {
        self.handle_message_with_user_agent(body, None)
    }

    pub(crate) fn handle_message_with_user_agent(
        &self,
        body: &str,
        user_agent: Option<&str>,
    ) -> Option<String> {
        let request = match decode_request(body.as_bytes()) {
            Ok(request) => request,
            Err(error) => {
                return Some(
                    Response::error(Value::Null, error.code(), error.to_string()).to_line(),
                );
            }
        };
        // ADR-0860: the integer check needs the text, so it runs on the raw
        // body once the envelope decoded, and answers under the request's id.
        let outcome = match relate_model::serde_value::check_integer_tokens(body.as_bytes()) {
            Err(message) => Err(RpcError {
                code: relate_wire::mcp::INVALID_PARAMS,
                message: message.to_string(),
            }),
            Ok(()) => self.dispatch(&request.method, request.params.as_ref(), user_agent),
        };
        // The notification rule frames the whole response: no id, no answer.
        request.id.map(|id| match outcome {
            Ok(result) => Response::success(id, result).to_line(),
            Err(error) => Response::error(id, error.code, error.message).to_line(),
        })
    }

    fn dispatch(
        &self,
        method: &str,
        params: Option<&Value>,
        user_agent: Option<&str>,
    ) -> Result<Value, RpcError> {
        use relate_wire::mcp::{
            METHOD_INITIALIZE, METHOD_PING, METHOD_RESOURCES_LIST, METHOD_RESOURCES_READ,
            METHOD_TOOLS_CALL, METHOD_TOOLS_LIST,
        };
        match method {
            METHOD_INITIALIZE => Ok(self.initialize_result(params)),
            METHOD_PING => Ok(json!({})),
            m if relate_wire::mcp::is_notification(m) => Ok(Value::Null),
            METHOD_TOOLS_LIST => crate::product::tool_specs(self),
            METHOD_TOOLS_CALL => self.call_tool(params, user_agent),
            METHOD_RESOURCES_LIST => Ok(crate::product::resources_list(self)),
            METHOD_RESOURCES_READ => crate::product::read_resource(self, params),
            other => Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("Method not found: {other}"),
            }),
        }
    }

    fn initialize_result(&self, params: Option<&Value>) -> Value {
        if matches!(self.transport(), Transport::Stdio) {
            let client_name = params
                .and_then(|p| p.get("clientInfo"))
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str);
            self.feedback_session.record_client_info(client_name);
        }
        let requested = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let mut capabilities = serde_json::Map::new();
        capabilities.insert(
            "tools".into(),
            json!({"listChanged": self.advertises_tools_list_changed()}),
        );
        if self.store_info_enabled {
            capabilities.insert("resources".into(), json!({}));
        }
        json!({
            // Echo the client's version when it sent one: the tool surface
            // is identical across the protocol versions in the field.
            "protocolVersion": requested.unwrap_or(relate_wire::mcp::PRODUCT_DEFAULT_PROTOCOL_VERSION),
            "capabilities": Value::Object(capabilities),
            "serverInfo": {
                "name": "relate-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            },
        })
    }

    fn call_tool(
        &self,
        params: Option<&Value>,
        user_agent: Option<&str>,
    ) -> Result<Value, RpcError> {
        // The one extraction both surfaces run: a malformed payload is
        // refused in the shared vocabulary, with the same words the
        // extension mount answers.
        let (name, arguments) =
            crate::tools::call_parts(params).map_err(crate::tools::ToolError::into_rpc)?;
        // One envelope shape; the call's outcome only picks the flag.
        let reply = crate::product::call_tool(self, name, arguments, user_agent)
            .unwrap_or_else(|error| ToolReply::error(crate::product::product_tool_text(&error)));
        Ok(relate_wire::mcp::tool_result(&reply.text, reply.is_error))
    }
}

/// Serve a `Database` on the configured transport — the entry point the
/// CLI's `serve --mcp PORT|stdio` command calls. Blocks until the transport ends
/// (stdin EOF for stdio; forever for the HTTP listener).
pub fn serve(db: Database, config: McpServerConfig) -> Result<(), ServeError> {
    serve_shared(std::sync::Arc::new(db), config)
}

/// [`serve`] over a shared `Database` handle: a host running several
/// surfaces on one store (the CLI's `serve` with both `--http` and `--mcp`)
/// passes an `Arc` clone to each.
pub fn serve_shared(
    db: std::sync::Arc<Database>,
    config: McpServerConfig,
) -> Result<(), ServeError> {
    let server = McpServer::new_shared(db, config)?;
    match server.transport() {
        Transport::Stdio => {
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            crate::stdio::serve_stdio(&server, stdin.lock(), stdout.lock())
        }
        Transport::Http { host, port } => {
            // Bind here so a taken port is a loud startup error before the
            // (diverging) serve loop starts.
            let listener = std::net::TcpListener::bind((host.as_str(), *port))?;
            crate::http::serve_http_on(server, listener)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_server() -> McpServer {
        let db = Database::open(":memory:").unwrap();
        McpServer::new(db, McpServerConfig::default()).unwrap()
    }

    #[test]
    fn initialize_echoes_protocol_version_and_server_info() {
        let server = memory_server();
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                     "protocolVersion":"2025-03-26","capabilities":{},
                     "clientInfo":{"name":"t","version":"0"}}}"#,
            )
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["id"], json!(1));
        assert_eq!(value["result"]["protocolVersion"], json!("2025-03-26"));
        assert_eq!(value["result"]["serverInfo"]["name"], json!("relate-mcp"));
        assert!(value["result"]["capabilities"]["tools"].is_object());
        assert!(value["result"]["capabilities"].get("resources").is_none());
    }

    #[test]
    fn initialize_advertises_resources_when_store_info_enabled() {
        let db = Database::open(":memory:").unwrap();
        let server = McpServer::new(
            db,
            McpServerConfig {
                store_info: Some(true),
                ..McpServerConfig::default()
            },
        )
        .unwrap();
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#)
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert!(value["result"]["capabilities"]["resources"].is_object());
    }

    #[test]
    fn initialize_defaults_protocol_version() {
        let server = memory_server();
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#)
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["result"]["protocolVersion"], json!("2024-11-05"));
    }

    #[test]
    fn notifications_initialized_gets_no_response() {
        let server = memory_server();
        assert!(server
            .handle_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
    }

    #[test]
    fn ping_answers_empty_object() {
        let server = memory_server();
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#)
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["result"], json!({}));
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let server = memory_server();
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"prompts/list"}"#)
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["error"]["code"], json!(METHOD_NOT_FOUND));
        assert!(value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("prompts/list"));
    }

    #[test]
    fn an_integer_outside_i64_is_refused_with_invalid_params() {
        let server = memory_server();
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"x","arguments":{"parameters":{"n":18446744073709551616}}}}"#,
            )
            .unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            value["error"]["code"],
            json!(relate_wire::mcp::INVALID_PARAMS)
        );
        assert!(value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("integer exceeds i64 range"));
    }

    #[test]
    fn garbage_gets_parse_error_with_null_id() {
        let server = memory_server();
        let response = server.handle_message("{ not json").unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["id"], Value::Null);
        assert_eq!(value["error"]["code"], json!(relate_wire::mcp::PARSE_ERROR));
    }

    #[test]
    fn namespace_prefix_formats_like_the_reference_server() {
        let db = Database::open(":memory:").unwrap();
        let config = McpServerConfig {
            namespace: "db1".to_string(),
            ..McpServerConfig::default()
        };
        let server = McpServer::new(db, config).unwrap();
        assert_eq!(server.namespace_prefix(), "db1-");
    }
}
