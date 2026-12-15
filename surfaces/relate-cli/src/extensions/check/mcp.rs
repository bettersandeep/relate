//! The command package's runtime stages 3-6 (ADR-0447's mount
//! handshake, the runtime class): the spawn, `initialize`,
//! `notifications/initialized` and the tool table, over a hostless
//! session that opens no store.

use std::process::ChildStdin;
use std::time::Duration;

use relate_formatter::sanitize_error_text;
use relate_mcp::tools as tool_layer;
use relate_wire::mcp::{
    decode_request, extension_tools, extension_tools_list, Capacity, Response, ToolSpec,
    MCP_PROTOCOL_VERSION, METHOD_INITIALIZED,
};
use relate_wire::read_cap::{write_line, DeadlineReader, LineArrival};

use super::{Failure, Stage};
use crate::extensions::host::default_envelope;
use crate::extensions::mcp::{
    initialize_facts, require_protocol_version, server_info, FirstRoute, McpError, McpRefusal,
    Route,
};
use crate::extensions::protocol::Caps;
use crate::extensions::registry::ExtensionEntry;
use relate_codec_host::child::{self, Drain, PipedChild};

/// Stages 3-6 in order, each appending its report line.
pub(super) fn run(
    entry: &ExtensionEntry,
    deadline: Duration,
    lines: &mut Vec<String>,
) -> Result<(), Failure> {
    let mut child = stage_spawn(entry, deadline, lines)?;
    stage_initialize(&mut child, entry, lines)?;
    stage_initialized(&mut child, lines)?;
    stage_tool_table(&mut child, lines)
}

/// Stage 3: spawn the child over the mount's std pipes and write its
/// request envelope — the flag table's defaults, since a check passes no
/// flags. The envelope write belongs here: a child that died before
/// reading it never started.
fn stage_spawn(
    entry: &ExtensionEntry,
    deadline: Duration,
    lines: &mut Vec<String>,
) -> Result<Child, Failure> {
    let command = &entry.manifest;
    let mut piped = child::spawn_piped(&entry.executable_path(), None)
        .map_err(|error| Failure::at(Stage::Spawn, error.to_string()))?;
    let envelope = default_envelope(command);
    if let Err(error) = child::write_envelope_line(&mut piped.stdin, &envelope) {
        child::kill_and_reap(&mut piped.child);
        return Err(Failure::at(Stage::Spawn, error.to_string()));
    }
    lines.push("spawn: ok".to_string());
    Ok(Child::new(piped, deadline))
}

/// Stage 4: the child's first request is `initialize`, it names the
/// revision this host serves, and it is answered with the mount's own
/// `initialize` result.
fn stage_initialize(
    child: &mut Child,
    entry: &ExtensionEntry,
    lines: &mut Vec<String>,
) -> Result<(), Failure> {
    let request = child.expect_request(
        Stage::Initialize,
        "the initialize request",
        McpError::InitializeMissing.to_string(),
    )?;
    // The mount's own classification of the first request: only an
    // `initialize` with an id opens the session.
    let (id, params) = match FirstRoute::of(request) {
        FirstRoute::Initialize { id, params } => (id, params),
        FirstRoute::InitializeWithoutId(error) => {
            return Err(Failure::at(Stage::Initialize, error.to_string()))
        }
        FirstRoute::NotInitialize { method } => {
            return Err(Failure::at(
                Stage::Initialize,
                McpError::InitializeNotFirst { method }.to_string(),
            ))
        }
    };
    let named = require_protocol_version(params.as_ref())
        .map_err(|refusal| Failure::at(Stage::Initialize, refusal.to_string()))?;
    // What the member *says* is the check's own contract — a child of
    // another revision cannot mount, so the check names both instead of
    // answering and letting the child fail on its decode.
    if named != MCP_PROTOCOL_VERSION {
        return Err(Failure::at(
            Stage::Initialize,
            format!(
                "the extension names MCP revision '{named}'; this host serves \
                 '{MCP_PROTOCOL_VERSION}'"
            ),
        ));
    }
    let command = &entry.manifest;
    let facts = initialize_facts(
        Caps::MOUNT,
        command.requires_fresh_store,
        command.commit,
        // No store: the check publishes an empty, unlimited capacity rather
        // than an invented one, and runs no tool that could read it.
        Capacity::new(0, None),
    );
    child.answer_at(Stage::Initialize, &Response::success(id, facts).to_line())?;
    let identity = server_info();
    lines.push(format!(
        "initialize: ok (MCP {MCP_PROTOCOL_VERSION}, server {} {})",
        sanitize_error_text(&identity.name),
        sanitize_error_text(&identity.version)
    ));
    Ok(())
}

/// Stage 5: MCP's handshake confirmation — the id-less
/// `notifications/initialized`, the one message a child may send before its
/// first request.
fn stage_initialized(child: &mut Child, lines: &mut Vec<String>) -> Result<(), Failure> {
    let request = child.expect_request(
        Stage::Initialized,
        "notifications/initialized",
        "the extension ended its MCP session before notifications/initialized".to_string(),
    )?;
    if request.method != METHOD_INITIALIZED {
        return Err(Failure::at(
            Stage::Initialized,
            format!(
                "the extension sent '{}' before notifications/initialized",
                request.method
            ),
        ));
    }
    lines.push("notifications/initialized: ok".to_string());
    Ok(())
}

/// Stage 6: the tool table. The check serves the wire kit's one table — a
/// `tools/list` request is answered with it — and refuses a `tools/call`
/// naming a tool the mount does not serve. A child that asks for nothing
/// (it is off doing its import) or that ends after the handshake passes:
/// nothing was asked of the host that the mount could not answer.
fn stage_tool_table(child: &mut Child, lines: &mut Vec<String>) -> Result<(), Failure> {
    let specs: Vec<&ToolSpec> = extension_tools().collect();
    let called = serve_tool_requests(child, &specs)?;
    let suffix = called
        .map(|tool| format!("; the extension calls '{}'", sanitize_error_text(&tool)))
        .unwrap_or_default();
    lines.push(format!(
        "tools/list: ok (the shared tool table: {} tools{suffix})",
        specs.len()
    ));
    Ok(())
}

/// The most post-handshake requests the tool-table stage serves.
const TOOL_REQUEST_BUDGET: usize = 2;

/// Serve the child's post-handshake requests the way the mount would, at
/// most [`TOOL_REQUEST_BUDGET`] (two): a child that asks for the table and then names its first
/// tool, or one that goes straight to the call. A child that asks for
/// anything else, ends, or stalls has asked nothing more of the host — the
/// mount would keep serving it, but the check's contract is the table, not
/// the import. Returns the tool the child called, when it called one; every
/// request is classified by the mount's own [`Route`].
fn serve_tool_requests(child: &mut Child, specs: &[&ToolSpec]) -> Result<Option<String>, Failure> {
    for _ in 0..TOOL_REQUEST_BUDGET {
        let request = match child.next_request(Stage::ToolTable)? {
            Arrival::Request(request) => request,
            Arrival::Ended | Arrival::Silent => return Ok(None),
        };
        let route =
            Route::of(request).map_err(|error| Failure::at(Stage::ToolTable, error.to_string()))?;
        match route {
            // A notification asks nothing of the host.
            Route::Notification => {}
            Route::ToolsList { id } => child.answer_at(
                Stage::ToolTable,
                &Response::success(id, extension_tools_list()).to_line(),
            )?,
            Route::ToolsCall { params, .. } => {
                let (name, _arguments) = tool_layer::call_parts(params.as_ref())
                    .map_err(|error| Failure::at(Stage::ToolTable, error.to_string()))?;
                if !specs.iter().any(|spec| spec.name() == name) {
                    let served: Vec<&str> = specs.iter().map(|spec| spec.name()).collect();
                    return Err(Failure::at(
                        Stage::ToolTable,
                        format!(
                            "the extension calls '{name}'; this mount serves: {}",
                            served.join(", ")
                        ),
                    ));
                }
                return Ok(Some(name.to_string()));
            }
            // A second `initialize` or any other method is the mount's own
            // refusal, answered and not a check failure: the mount would
            // answer it too and keep the session.
            Route::Initialize { id, .. } => {
                return child
                    .answer_at(
                        Stage::ToolTable,
                        &McpRefusal::AlreadyInitialized.into_line(id),
                    )
                    .map(|()| None)
            }
            Route::Unknown { id, method } => {
                return child
                    .answer_at(
                        Stage::ToolTable,
                        &McpRefusal::UnknownMethod { method }.into_line(id),
                    )
                    .map(|()| None)
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------
// The hostless session
// ---------------------------------------------------------------------

/// What the child's next arrival was, once the refusals are classified.
enum Arrival {
    /// A decoded request.
    Request(relate_wire::mcp::Request),
    /// The child ended its request stream.
    Ended,
    /// The child wrote nothing within the deadline.
    Silent,
}

/// A spawned child the check drives: its stdin (the response channel), the
/// mount's shared deadline-bounded request stream, and the read deadline.
struct Child {
    child: std::process::Child,
    stdin: ChildStdin,
    requests: DeadlineReader,
    /// The stderr drain's handle, detached when the child is dropped: the
    /// check never waits on a child's stderr (a stray grandchild holding it
    /// open would hang the diagnostic), and the mount's rule — a child must
    /// never stall on a full stderr pipe — still holds while the drain runs.
    _stderr_drain: Drain,
    request_cap: u64,
    deadline: Duration,
}

impl Child {
    /// Take the spawned process apart: the request stream is the mount's
    /// shared deadline reader, so every [`Self::next`] can time out.
    fn new(piped: PipedChild, deadline: Duration) -> Self {
        let PipedChild {
            child,
            stdin,
            stdout,
            stderr_drain,
        } = piped;
        let request_cap = Caps::MOUNT.mcp_request_bytes();
        Self {
            child,
            stdin,
            requests: DeadlineReader::spawn(stdout, request_cap),
            _stderr_drain: stderr_drain,
            request_cap,
            deadline,
        }
    }

    /// The child's next request at `stage`, waiting at most the deadline:
    /// the one classification of an arrival — a line decoded by the
    /// mount's own strict decode, an oversized line or a failed read the
    /// mount's refusals — leaving the stream's end and the deadline to the
    /// caller, which alone knows whether either is a failure.
    fn next_request(&mut self, stage: Stage) -> Result<Arrival, Failure> {
        match self.requests.next(self.deadline) {
            Some(LineArrival::Line(line)) => decode_request(&line)
                .map(Arrival::Request)
                .map_err(|error| Failure::at(stage, McpRefusal::from(error).to_string())),
            Some(LineArrival::Exceeded) => Err(self.record_too_large(stage)),
            Some(LineArrival::Failed(detail)) => {
                Err(Failure::at(stage, McpError::ReadFailed(detail).to_string()))
            }
            // The reader thread exits without sending when the stream ends.
            Some(LineArrival::Eof) => Ok(Arrival::Ended),
            None => Ok(Arrival::Silent),
        }
    }

    /// The request a stage expects: the stream's end and the deadline
    /// carry the stage's own texts, so every failure names what was
    /// expected.
    fn expect_request(
        &mut self,
        stage: Stage,
        waiting: &str,
        ended: String,
    ) -> Result<relate_wire::mcp::Request, Failure> {
        match self.next_request(stage)? {
            Arrival::Request(request) => Ok(request),
            Arrival::Ended => Err(Failure::at(stage, ended)),
            Arrival::Silent => Err(Failure::at(
                stage,
                format!(
                    "the extension wrote no request within {:?} ({waiting} was expected)",
                    self.deadline
                ),
            )),
        }
    }

    /// The mount's record-cap refusal for a line past the framing bound.
    fn record_too_large(&self, stage: Stage) -> Failure {
        Failure::at(
            stage,
            McpError::RecordTooLarge {
                limit: self.request_cap,
            }
            .to_string(),
        )
    }

    /// Write one response line to the child — the mount's own write, so the
    /// failure text is the mount's — its failure recorded at `stage`.
    fn answer_at(&mut self, stage: Stage, line: &str) -> Result<(), Failure> {
        write_line(&mut self.stdin, line).map_err(|error| {
            Failure::at(
                stage,
                McpError::ResponseWriteFailed(error.to_string()).to_string(),
            )
        })
    }
}

impl Drop for Child {
    /// The child never outlives the check: a stage that failed leaves it
    /// waiting on a response that will never come, so the drop kills and
    /// reaps it — the mount's reaping policy (ADR-0377), applied to the
    /// diagnostic.
    fn drop(&mut self) {
        child::kill_and_reap(&mut self.child);
    }
}
