use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read};

use indexmap::IndexMap;
use relate::{
    PreviewFeature, PreviewFeatures, QueryResult, QueryType, ResolvedTool, ToolScope,
    ToolSearchQuery,
};
use relate_formatter::{Formatter, Mode};
use relate_model::limits::TOOL_STDIN_ARGS_BYTES;
use relate_model::{serde_value::try_json_to_param_value, CypherValue};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::agent_mode::AgentMode;
use crate::errors::{self, ReportCtx};
use crate::exec_query::{self, QueryExecution, RenderOpts};
use crate::{row_cap, session, telemetry};

mod args;
pub(crate) use args::{parse_tool_args, ArgsInput, OutputOpts, RunArgs, ToolAction, ToolCmd};

const CATALOG_COLUMNS: [(&str, &str); 7] = [
    ("name", "STRING"),
    ("title", "STRING"),
    ("scope", "STRING"),
    ("scopeId", "STRING"),
    ("type", "STRING"),
    ("description", "STRING"),
    ("inputSchema", "MAP"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolGate {
    Read,
    Write,
}

impl ToolGate {
    fn of(tool: &ResolvedTool) -> Self {
        if tool.is_read_only() {
            Self::Read
        } else {
            Self::Write
        }
    }

    fn execution(self) -> QueryExecution {
        match self {
            Self::Read => QueryExecution::ReadOnly,
            Self::Write => QueryExecution::Normal,
        }
    }

    fn check(self, classified: &QueryResult, tool_name: &str) -> Result<(), relate::Error> {
        let query_type = classified.header.query_type;
        let write_routed = classified.is_write_routed();
        match self {
            Self::Read => {
                if matches!(query_type, QueryType::Read) && !write_routed {
                    Ok(())
                } else {
                    Err(relate::Error::semantic(format!(
                        "ontology tool '{tool_name}' is declared CANONICAL_READ_QUERY but its statement is not read-only"
                    )))
                }
            }
            Self::Write => {
                if write_routed
                    || matches!(
                        query_type,
                        QueryType::Write | QueryType::ReadWrite | QueryType::Schema
                    )
                {
                    Ok(())
                } else {
                    Err(relate::Error::semantic(format!(
                        "ontology tool '{tool_name}' is declared CANONICAL_WRITE_QUERY but its statement does not write"
                    )))
                }
            }
        }
    }
}

fn require_ontology_tools(preview: PreviewFeatures) -> Result<(), i32> {
    if preview.enabled(PreviewFeature::OntologyTools) {
        return Ok(());
    }
    let feature = PreviewFeature::OntologyTools;
    let base = relate_core::preview_feature_disabled_text(feature);
    let name = feature.kebab_name();
    crate::print_error(format_args!(
        "Error: {base}, pass --preview {name}, or enable it in relate.yaml"
    ));
    Err(2)
}

fn resolve_or_report<T, E: std::fmt::Display>(result: Result<T, E>, code: i32) -> Result<T, i32> {
    result.map_err(|err| {
        crate::print_error(format_args!("Error: {err}"));
        code
    })
}

fn or_report<T>(mode: &Mode, result: relate::Result<T>) -> Result<T, i32> {
    result.map_err(|err| errors::report_query_error("Error: ", &err, mode, ReportCtx::NONE))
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

fn tool_row(tool: &ResolvedTool) -> Result<IndexMap<String, CypherValue>, String> {
    let schema = tool.input_schema().map_err(|e| e.to_string())?;
    let schema_val = try_json_to_param_value(&schema).map_err(|e| e.to_string())?;
    let scope_id = match tool.scope.entity_id() {
        Some(id) => CypherValue::Str(id.to_owned()),
        None => CypherValue::Null,
    };
    let values = [
        CypherValue::Str(tool.name.clone()),
        CypherValue::Str(tool.title.clone()),
        CypherValue::Str(tool.scope.kind().as_str().to_owned()),
        scope_id,
        CypherValue::Str(tool.tool_type.as_str().to_owned()),
        CypherValue::Str(formatted_description(tool)),
        schema_val,
    ];
    Ok(CATALOG_COLUMNS
        .iter()
        .map(|(col, _)| (*col).to_owned())
        .zip(values)
        .collect())
}

struct RenderConfig {
    formatter: Formatter,
    max_rows: Option<usize>,
    max_bytes: Option<usize>,
}

fn render_catalog_tools(tools: &[&ResolvedTool], render: &RenderConfig) -> i32 {
    let columns: Vec<String> = CATALOG_COLUMNS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let column_types: Vec<String> = CATALOG_COLUMNS
        .iter()
        .map(|(_, ty)| (*ty).to_owned())
        .collect();
    let total = tools.len();
    let (kept, _) = row_cap::truncation(total, render.max_rows);
    let mut rows = Vec::with_capacity(kept);
    for tool in tools.iter().take(kept) {
        match tool_row(tool) {
            Ok(row) => rows.push(row),
            Err(err) => {
                return errors::report_query_error(
                    "Error: ",
                    &relate::Error::execution(err),
                    &render.formatter.mode,
                    ReportCtx::NONE,
                );
            }
        }
    }
    exec_query::render_tabular_rows(
        &columns,
        &column_types,
        rows,
        total,
        &render.formatter,
        render.max_rows,
        render.max_bytes,
    )
}

fn read_stdin_args() -> Result<JsonMap<String, JsonValue>, String> {
    let mut buf = String::new();
    let mut limited = io::stdin().take(TOOL_STDIN_ARGS_BYTES + 1);
    limited
        .read_to_string(&mut buf)
        .map_err(|e| format!("failed to read --args from stdin: {e}"))?;
    if buf.len() as u64 > TOOL_STDIN_ARGS_BYTES {
        return Err(format!(
            "--args stdin input exceeds maximum size of {TOOL_STDIN_ARGS_BYTES} bytes"
        ));
    }
    crate::params::parse_json_object(&buf).map_err(|e| format!("invalid --args: {e}"))
}

fn merge_run_args(
    args_input: Option<ArgsInput>,
    params: IndexMap<String, JsonValue>,
) -> Result<JsonMap<String, JsonValue>, String> {
    let mut merged = match args_input {
        None => JsonMap::new(),
        Some(ArgsInput::Inline(map)) => map,
        Some(ArgsInput::Stdin) => read_stdin_args()?,
    };
    for (k, v) in params {
        merged.insert(k, v);
    }
    Ok(merged)
}

fn resolve_formatter_and_caps(
    output: &OutputOpts,
    agent_mode: Result<AgentMode, String>,
) -> Result<RenderConfig, i32> {
    let agent = resolve_or_report(agent_mode, 2)?;
    if let Some(line) = agent.announcement() {
        crate::print_notice(line);
    }
    let max_bytes = resolve_or_report(
        row_cap::effective_max_bytes_from_env(output.max_rows, agent.is_on()),
        2,
    )?;
    let max_rows = resolve_or_report(
        row_cap::effective_max_rows_from_env(output.max_rows, agent.is_on()),
        2,
    )?;
    let stdout_is_tty = io::stdout().is_terminal();
    let mode = output
        .mode
        .clone()
        .unwrap_or_else(|| crate::default_mode(stdout_is_tty, agent.is_on()));
    let formatter = Formatter {
        mode,
        headers: !output.no_header,
        pretty: output.pretty || stdout_is_tty,
        render_timings: false,
        width: crate::width::effective_width(output.width),
    };
    Ok(RenderConfig {
        formatter,
        max_rows,
        max_bytes,
    })
}

fn execute_run(
    db: &relate::Database,
    catalog: &relate::OntologyToolCatalog,
    req: RunArgs,
    render: &RenderConfig,
) -> Result<i32, i32> {
    let mode = &render.formatter.mode;
    let tool = or_report(
        mode,
        catalog.get(&req.name).ok_or_else(|| {
            relate::Error::argument_error(format!("unknown ontology tool '{}'", req.name))
        }),
    )?;
    if db.is_read_only() && !tool.is_read_only() {
        or_report(
            mode,
            Err::<(), _>(relate::Error::semantic(format!(
                "ontology tool '{}' is a write tool (CANONICAL_WRITE_QUERY) and cannot run in read-only mode",
                req.name
            ))),
        )?;
    }
    let merged = resolve_or_report(merge_run_args(req.args, req.params), 2)?;
    let bound: BTreeMap<String, relate::Value> = or_report(
        mode,
        tool.validate_and_bind_args(&merged)
            .map_err(|err| relate::Error::argument_error(err.to_string())),
    )?;
    let mut conn = or_report(mode, db.connect_typed(relate::Namespace::Neo4j))?;
    let gate = ToolGate::of(tool);
    let active_timeout = req.timeout.filter(|limit| !limit.is_zero());
    conn.set_statement_timeout(active_timeout);
    let classified = match conn.classify(&tool.query, bound.clone()) {
        Ok(c) => c,
        Err(err) => {
            if let (relate::Error::TimedOut { .. }, Some(limit)) = (err.unlocated(), active_timeout)
            {
                let mut out = io::stdout();
                let mut diagnostics = io::stderr();
                let code = errors::report_timeout_to(mode, limit, None, &mut out, &mut diagnostics);
                crate::agent_feedback_hint::write_hint(
                    &mut diagnostics,
                    Some(errors::timeout_code_name()),
                );
                return Err(code);
            }
            return Err(errors::report_query_error(
                "Error: ",
                &err,
                mode,
                ReportCtx::NONE,
            ));
        }
    };
    or_report(mode, gate.check(&classified, &tool.name))?;
    let opts = RenderOpts {
        max_rows: render.max_rows,
        max_bytes: render.max_bytes,
        timeout: req.timeout,
        progress: None,
        timer: false,
        execution: gate.execution(),
    };
    Ok(exec_query::exec_relate_query(&mut conn, &tool.query, &bound, &render.formatter, opts).code)
}

pub(crate) fn run(cmd: ToolCmd, agent_mode: Result<AgentMode, String>) -> i32 {
    match run_inner(cmd, agent_mode) {
        Ok(code) | Err(code) => code,
    }
}

fn run_inner(cmd: ToolCmd, agent_mode: Result<AgentMode, String>) -> Result<i32, i32> {
    let render = resolve_formatter_and_caps(&cmd.output, agent_mode)?;
    let knobs = resolve_or_report(
        crate::flags::env::resolve_open_knobs(&crate::flags::env::OpenKnobFlags::default()),
        2,
    )?;

    let mut open = relate::OpenOptions::with_mode(cmd.access);
    open.preview = cmd.preview.features();
    knobs.apply(&mut open);

    let source_uri = crate::load::source_uri(&cmd.database, cmd.load.as_deref());
    let preflight = relate::preflight_preview_features(source_uri, &open)
        .map_err(|err| errors::report_open_error("Error: ", &err, &render.formatter.mode))?;
    if let Some(preview) = preflight {
        require_ontology_tools(preview)?;
    }

    let db_path = crate::load::resolve(
        &cmd.database,
        cmd.load.as_deref(),
        cmd.snapshot_format,
        &mut open,
    )
    .map_err(|err| {
        crate::print_error(format_args!("Error: {err}"));
        err.code()
    })?;
    let mut created = crate::load::CreatedTarget::arm(&cmd.database, cmd.load.is_some());
    let db = crate::open_cli_database(&db_path, open, Some(&cmd.preview))
        .map_err(|err| errors::report_open_error("Error: ", &err, &render.formatter.mode))?;
    crate::load::release_source_after_open(cmd.access);

    require_ontology_tools(db.preview_features())?;
    let catalog = or_report(&render.formatter.mode, db.ontology_tool_catalog())?;
    created.disarm();
    let read_only = db.is_read_only();
    let storage = telemetry::StorageKind::for_store(&db_path, cmd.access);

    let code = match cmd.action {
        ToolAction::List {
            scope,
            tool_type,
            limit,
        } => {
            let query = ToolSearchQuery {
                query: "",
                scope,
                tool_type,
                limit,
            };
            render_query_hits(&catalog, &query, read_only, &render)
        }
        ToolAction::Search {
            query,
            scope,
            tool_type,
            limit,
        } => {
            let query = ToolSearchQuery {
                query: &query,
                scope,
                tool_type,
                limit,
            };
            render_query_hits(&catalog, &query, read_only, &render)
        }
        ToolAction::Run(req) => match execute_run(&db, &catalog, req, &render) {
            Ok(code) | Err(code) => code,
        },
    };

    Ok(session::final_checkpoint(&db, storage, code))
}

fn render_query_hits(
    catalog: &relate::OntologyToolCatalog,
    query: &ToolSearchQuery<'_>,
    read_only: bool,
    render: &RenderConfig,
) -> i32 {
    let tools = catalog.search_matching(query, |tool| !read_only || tool.is_read_only());
    render_catalog_tools(&tools, render)
}
