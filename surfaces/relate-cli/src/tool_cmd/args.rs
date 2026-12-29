use std::str::FromStr;
use std::time::Duration;

use indexmap::IndexMap;
use relate_formatter::Mode;
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::flags::{parse_session_format, resolve_db_target, PreviewFlag, SnapshotFormat};
use crate::parse_error::{
    database_flag, flag_value, is_access_sighting, parse_access_sighting, set_access_once,
    set_once, ParseError,
};
use relate_model::limits::TOOL_SEARCH_QUERY_BYTES;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct OutputOpts {
    pub mode: Option<Mode>,
    pub pretty: bool,
    pub no_header: bool,
    pub width: Option<usize>,
    pub max_rows: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ArgsInput {
    Inline(JsonMap<String, JsonValue>),
    Stdin,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunArgs {
    pub name: String,
    pub args: Option<ArgsInput>,
    pub params: IndexMap<String, JsonValue>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolAction {
    List {
        scope: Option<relate::ToolScopeKind>,
        tool_type: Option<relate::ToolType>,
        limit: Option<usize>,
    },
    Search {
        query: String,
        scope: Option<relate::ToolScopeKind>,
        tool_type: Option<relate::ToolType>,
        limit: Option<usize>,
    },
    Run(RunArgs),
}

impl ToolAction {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::List { .. } => "list",
            Self::Search { .. } => "search",
            Self::Run(_) => "run",
        }
    }
}

#[derive(Debug)]
pub(crate) struct ToolCmd {
    pub database: String,
    pub load: Option<String>,
    pub snapshot_format: Option<SnapshotFormat>,
    pub access: relate::OpenMode,
    pub preview: relate::ParsedPreview,
    pub output: OutputOpts,
    pub action: ToolAction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimeoutFlag {
    Unbounded,
    Bounded(Duration),
}

impl TimeoutFlag {
    fn from_duration(d: Duration) -> Self {
        if d.is_zero() {
            Self::Unbounded
        } else {
            Self::Bounded(d)
        }
    }

    fn limit(self) -> Option<Duration> {
        match self {
            Self::Unbounded => None,
            Self::Bounded(d) => Some(d),
        }
    }
}

#[derive(Default)]
struct CommonFlags {
    database: Option<String>,
    load: Option<String>,
    snapshot_format: Option<SnapshotFormat>,
    access: Option<relate::OpenMode>,
    preview: PreviewFlag,
    output: OutputOpts,
}

impl CommonFlags {
    fn try_parse<'a>(
        &mut self,
        cmd_label: &str,
        arg: &str,
        args: &mut std::iter::Peekable<std::slice::Iter<'a, String>>,
    ) -> Result<bool, ParseError> {
        match arg {
            "-d" | "--database" => {
                let value = database_flag(args)?;
                set_once(cmd_label, &mut self.database, "--database", value.clone())?;
            }
            "--load" => {
                let value = flag_value(
                    args,
                    "--load",
                    "a store source (a .rl path, a directory, or an https URL)",
                )?;
                set_once(cmd_label, &mut self.load, "--load", value.clone())?;
            }
            "--snapshot-format" => {
                let what = format!("a value ({})", crate::snapshot_codecs::codec_names(" or "));
                let value = flag_value(args, "--snapshot-format", &what)?;
                let parsed = parse_session_format(value)
                    .map_err(|e| format!("invalid --snapshot-format: {e}"))?;
                set_once(
                    cmd_label,
                    &mut self.snapshot_format,
                    "--snapshot-format",
                    parsed,
                )?;
            }
            "--preview" => {
                let value = flag_value(args, "--preview", crate::parse_error::PREVIEW_HINT)?;
                self.preview.push(value);
            }
            token if is_access_sighting(token) => {
                let next = args.peek().map(|s| s.as_str());
                let freshness = parse_access_sighting(token, next)?;
                set_access_once(cmd_label, &mut self.access, freshness)?;
            }
            "--json" => self.output.mode = Some(Mode::Json),
            "--csv" => self.output.mode = Some(Mode::Csv),
            "--markdown" => self.output.mode = Some(Mode::Markdown),
            "--jsonl" => self.output.mode = Some(Mode::Jsonl),
            "--toon" => self.output.mode = Some(Mode::Toon),
            "--pretty" => self.output.pretty = true,
            "--noheader" => self.output.no_header = true,
            "--width" => {
                let value = flag_value(args, "--width", "a value (a terminal width in columns)")?;
                let parsed = crate::width::parse_width(value)
                    .map_err(|e| format!("invalid --width: {e}"))?;
                self.output.width = Some(parsed);
            }
            "--max-rows" => {
                let value = flag_value(args, "--max-rows", "a value (a row count; 0 = unlimited)")?;
                let parsed = crate::row_cap::parse_max_rows(value)
                    .map_err(|e| format!("invalid --max-rows: {e}"))?;
                self.output.max_rows = Some(parsed);
            }
            "--mode" | "--format" => {
                let what = format!("a value (one of: {})", Mode::names());
                let value = flag_value(args, arg, &what)?;
                let mode = Mode::parse(value).ok_or_else(|| {
                    format!(
                        "invalid mode '{value}' (expected one of: {})",
                        Mode::names()
                    )
                })?;
                self.output.mode = Some(mode);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn finish(self, action: ToolAction) -> Result<ToolCmd, ParseError> {
        let database = match self.database {
            None if self.load.is_none() => return Err("tool requires --database".into()),
            database => resolve_db_target(database.as_deref()).to_string(),
        };
        if let Some(msg) = crate::load::parse_conflict(&database, self.load.is_some(), self.access)
        {
            return Err(msg.into());
        }
        let access = crate::load::access_mode(&database, self.load.is_some(), self.access);
        Ok(ToolCmd {
            database,
            load: self.load,
            snapshot_format: self.snapshot_format,
            access,
            preview: self.preview.finish(),
            output: self.output,
            action,
        })
    }
}

#[derive(Default)]
struct FilterFlags {
    scope: Option<relate::ToolScopeKind>,
    tool_type: Option<relate::ToolType>,
    limit: Option<usize>,
}

impl FilterFlags {
    fn try_parse<'a>(
        &mut self,
        cmd_label: &str,
        arg: &str,
        args: &mut std::iter::Peekable<std::slice::Iter<'a, String>>,
    ) -> Result<bool, ParseError> {
        match arg {
            "--scope" => {
                let value = flag_value(args, "--scope", "a scope (model, node, or relationship)")?;
                let parsed = relate::ToolScopeKind::from_str(value)
                    .map_err(|e| format!("invalid --scope: {e}"))?;
                set_once(cmd_label, &mut self.scope, "--scope", parsed)?;
            }
            "--type" => {
                let value = flag_value(
                    args,
                    "--type",
                    "a tool type (CANONICAL_READ_QUERY or CANONICAL_WRITE_QUERY)",
                )?;
                let parsed =
                    relate::parse_tool_type(value).map_err(|e| format!("invalid --type: {e}"))?;
                set_once(cmd_label, &mut self.tool_type, "--type", parsed)?;
            }
            "--limit" => {
                let value = flag_value(args, "--limit", "a positive integer")?;
                let parsed = value
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        format!("invalid --limit '{value}': expected a positive integer")
                    })?;
                set_once(cmd_label, &mut self.limit, "--limit", parsed)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn parse_action_loop<'a>(
    cmd_label: &str,
    rest: &'a [String],
    common: &mut CommonFlags,
    mut try_flag: impl FnMut(
        &str,
        &mut std::iter::Peekable<std::slice::Iter<'a, String>>,
    ) -> Result<bool, ParseError>,
    mut on_positional: impl FnMut(&str) -> Result<(), ParseError>,
) -> Result<(), ParseError> {
    let mut end_of_options = false;
    let mut args = rest.iter().peekable();
    while let Some(arg) = args.next() {
        if !end_of_options && arg == "--" {
            end_of_options = true;
            continue;
        }
        if !end_of_options
            && (common.try_parse(cmd_label, arg, &mut args)? || try_flag(arg, &mut args)?)
        {
            continue;
        }
        if !end_of_options && arg.starts_with('-') {
            return Err(ParseError::unexpected(cmd_label, arg));
        }
        on_positional(arg)?;
    }
    Ok(())
}

pub(crate) fn parse_tool_args(rest: &[String]) -> Result<ToolCmd, ParseError> {
    let Some((action_arg, tail)) = rest.split_first() else {
        return Err("tool requires an action (list, search, or run)".into());
    };
    match action_arg.as_str() {
        "list" => parse_list(tail),
        "search" => parse_search(tail),
        "run" => parse_run(tail),
        other => Err(ParseError::unexpected("tool", other)),
    }
}

fn parse_list(rest: &[String]) -> Result<ToolCmd, ParseError> {
    let mut common = CommonFlags::default();
    let mut filters = FilterFlags::default();
    parse_action_loop(
        "tool list",
        rest,
        &mut common,
        |arg, args| filters.try_parse("tool list", arg, args),
        |arg| Err(ParseError::unexpected("tool list", arg)),
    )?;
    common.finish(ToolAction::List {
        scope: filters.scope,
        tool_type: filters.tool_type,
        limit: filters.limit,
    })
}

fn parse_search(rest: &[String]) -> Result<ToolCmd, ParseError> {
    let mut common = CommonFlags::default();
    let mut filters = FilterFlags::default();
    let mut query: Option<String> = None;
    parse_action_loop(
        "tool search",
        rest,
        &mut common,
        |arg, args| filters.try_parse("tool search", arg, args),
        |arg| {
            if query.is_some() {
                return Err(ParseError::unexpected("tool search", arg));
            }
            if arg.len() > TOOL_SEARCH_QUERY_BYTES {
                return Err(format!(
                    "tool search query exceeds maximum length of {TOOL_SEARCH_QUERY_BYTES} bytes"
                )
                .into());
            }
            query = Some(arg.to_owned());
            Ok(())
        },
    )?;
    let query = query.ok_or_else(|| "tool search requires a <query> argument".to_string())?;
    common.finish(ToolAction::Search {
        query,
        scope: filters.scope,
        tool_type: filters.tool_type,
        limit: filters.limit,
    })
}

fn parse_run(rest: &[String]) -> Result<ToolCmd, ParseError> {
    let mut common = CommonFlags::default();
    let mut name: Option<String> = None;
    let mut args_input: Option<ArgsInput> = None;
    let mut params: IndexMap<String, JsonValue> = IndexMap::new();
    let mut timeout: Option<TimeoutFlag> = None;
    parse_action_loop(
        "tool run",
        rest,
        &mut common,
        |arg, args| match arg {
            "--param" => {
                let raw = flag_value(args, "--param", "a name=value pair")?;
                let (key, value) = crate::params::parse_param_assignment(raw)
                    .map_err(|e| format!("invalid --param '{raw}': {e}"))?;
                params.insert(key, value);
                Ok(true)
            }
            "--args" => {
                let raw = flag_value(args, "--args", "a JSON object (or - for stdin)")?;
                let parsed = if raw == "-" {
                    ArgsInput::Stdin
                } else {
                    let map = crate::params::parse_json_object(raw)
                        .map_err(|e| format!("invalid --args: {e}"))?;
                    ArgsInput::Inline(map)
                };
                set_once("tool run", &mut args_input, "--args", parsed)?;
                Ok(true)
            }
            "--timeout" => {
                let raw = flag_value(args, "--timeout", "a duration (e.g. 500ms, 10s, 2m)")?;
                let parsed = crate::timeout::parse_timeout(raw)
                    .map_err(|e| format!("invalid --timeout: {e}"))?;
                set_once(
                    "tool run",
                    &mut timeout,
                    "--timeout",
                    TimeoutFlag::from_duration(parsed),
                )?;
                Ok(true)
            }
            _ => Ok(false),
        },
        |arg| {
            if name.is_some() {
                return Err(ParseError::unexpected("tool run", arg));
            }
            name = Some(arg.to_owned());
            Ok(())
        },
    )?;
    let name = name.ok_or_else(|| "tool run requires a <name> argument".to_string())?;
    common.finish(ToolAction::Run(RunArgs {
        name,
        args: args_input,
        params,
        timeout: timeout.and_then(TimeoutFlag::limit),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args;

    #[test]
    fn requires_action_and_database() {
        assert!(parse_tool_args(&args(&[]))
            .unwrap_err()
            .to_string()
            .contains("action"));
        assert!(parse_tool_args(&args(&["list"]))
            .unwrap_err()
            .to_string()
            .contains("--database"));
        assert_eq!(
            parse_tool_args(&args(&["bogus"])).unwrap_err(),
            ParseError::unexpected("tool", "bogus")
        );
    }

    #[test]
    fn parses_list_with_filters_and_output_flags() {
        let cmd = parse_tool_args(&args(&[
            "list",
            "-d",
            "./db",
            "--read-only",
            "--preview",
            "ontology-tools",
            "--scope",
            "node",
            "--type",
            "CANONICAL_READ_QUERY",
            "--limit",
            "5",
            "--toon",
            "--max-rows",
            "20",
        ]))
        .unwrap();
        assert_eq!(cmd.database, "./db");
        assert_eq!(cmd.access, relate::OpenMode::ReadOnly);
        assert!(cmd
            .preview
            .features()
            .enabled(relate::PreviewFeature::OntologyTools));
        assert_eq!(cmd.output.mode, Some(Mode::Toon));
        assert_eq!(cmd.output.max_rows, Some(20));
        assert_eq!(
            cmd.action,
            ToolAction::List {
                scope: Some(relate::ToolScopeKind::Node),
                tool_type: Some(relate::ToolType::CanonicalReadQuery),
                limit: Some(5),
            }
        );
    }

    #[test]
    fn parses_search_and_rejects_missing_or_extra_query() {
        assert!(parse_tool_args(&args(&["search", "-d", "./db"]))
            .unwrap_err()
            .to_string()
            .contains("<query>"));
        assert_eq!(
            parse_tool_args(&args(&["search", "a", "b", "-d", "./db"])).unwrap_err(),
            ParseError::unexpected("tool search", "b")
        );
        let cmd = parse_tool_args(&args(&["search", "person", "-d", "./db", "--json"])).unwrap();
        assert_eq!(cmd.output.mode, Some(Mode::Json));
        assert!(matches!(cmd.action, ToolAction::Search { query, .. } if query == "person"));
    }

    #[test]
    fn parses_run_with_args_params_and_timeout() {
        let cmd = parse_tool_args(&args(&[
            "run",
            "Person__find",
            "-d",
            "./db",
            "--args",
            r#"{"email":"a@b.com","limit":5}"#,
            "--param",
            "limit=10",
            "--timeout",
            "5s",
        ]))
        .unwrap();
        match cmd.action {
            ToolAction::Run(run) => {
                assert_eq!(run.name, "Person__find");
                assert!(matches!(run.args, Some(ArgsInput::Inline(m)) if m["email"] == "a@b.com"));
                assert_eq!(run.params["limit"], serde_json::json!(10));
                assert_eq!(run.timeout, Some(Duration::from_secs(5)));
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_args_and_cross_action_flags() {
        assert!(
            parse_tool_args(&args(&["run", "t", "-d", "./db", "--args", "[1,2]"]))
                .unwrap_err()
                .to_string()
                .contains("JSON object")
        );
        assert_eq!(
            parse_tool_args(&args(&["list", "-d", "./db", "--param", "a=1"])).unwrap_err(),
            ParseError::unexpected("tool list", "--param")
        );
        assert_eq!(
            parse_tool_args(&args(&["run", "t", "-d", "./db", "--scope", "node"])).unwrap_err(),
            ParseError::unexpected("tool run", "--scope")
        );
        assert!(
            parse_tool_args(&args(&["list", "-d", "./db", "--limit", "0"]))
                .unwrap_err()
                .to_string()
                .contains("positive integer")
        );
    }
}
