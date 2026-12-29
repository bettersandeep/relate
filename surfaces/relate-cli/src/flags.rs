//! Hand-rolled CLI flag parser (ADR-0069, ADR-0104): parsed invocation
//! contract and argv parse loop.

use indexmap::IndexMap;

use relate_formatter::Mode;

use crate::help::{HelpScope, HelpTopic};
use crate::params;
use crate::parse_error::{is_access_sighting, parse_access_sighting, set_access_once, Rider};
use crate::print_error;

pub(crate) mod env;
mod knob;
mod lifecycle;
pub(crate) use lifecycle::LifecycleCommand;
mod history;
mod load_csv;
mod output;
mod param;
mod preview;
#[cfg(any(feature = "serve", feature = "tool"))]
pub(crate) use preview::PreviewFlag;

mod snapshot_format;
pub(crate) use snapshot_format::{parse_session as parse_session_format, SnapshotFormat};

mod usage;
#[cfg(feature = "extensions")]
pub(crate) use lifecycle::reserved_word;
#[cfg(feature = "extensions")]
pub(crate) use lifecycle::wants_help;
pub(crate) use usage::command_usage_error;
use usage::usage_error;
#[cfg(feature = "extensions")]
pub(crate) use usage::{render_usage_error, UsageSuggestion};

/// The default store target (ADR-0286): what a run with no
/// `-d`/`--database` opens — the in-memory store. Stated once here and
/// consulted at every resolution site (the query path's store
/// resolution, [`SessionFlags::open_mode`]'s load-target classification, and
/// the `run` host's own default), so no site hand-spells it.
pub(crate) const DEFAULT_DB_TARGET: &str = ":memory:";

/// Run-level parsed CLI result: the single `--agent-mode`/`--no-agent-mode`
/// override alongside the mutually exclusive [`Invocation`].
pub(crate) struct ParsedCli {
    /// `--agent-mode` (`Some(true)`), `--no-agent-mode` (`Some(false)`), or
    /// absent (`None`; defers to `RELATE_AGENT_MODE` and harness detection).
    pub(crate) agent: Option<bool>,
    pub(crate) invocation: Invocation,
}

/// The resolved CLI invocation mode: mutually exclusive at the parse boundary
/// so `main` dispatches exhaustively without precedence booleans.
pub(crate) enum Invocation {
    Help,
    Version { mode: Option<Mode> },
    Lifecycle(Box<LifecycleCommand>),
    Session(Box<SessionFlags>),
}

/// How a statement-session invocation supplies its input (ADR-0200, ADR-0231).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) enum SessionInput {
    #[default]
    Bare,
    ExplicitQuery,
    Statement(String),
}

/// Parsed command-line state for a statement-session invocation.
#[derive(Default)]
#[expect(clippy::struct_excessive_bools, reason = "predates the lint")]
pub(crate) struct SessionFlags {
    /// `-d`/`--database` sighting: `None` means absent (resolves to
    /// [`DEFAULT_DB_TARGET`] via [`Self::db_target`], preserving given-vs-absent
    /// for lifecycle rider conflict checks, REL8-2959).
    pub db_path: Option<String>,
    /// Statement-session input source: bare, explicit `query`, or statement.
    pub input: SessionInput,
    /// Explicit `--mode`/`--format`/shortcut; `None` defers to TTY/agent default.
    pub mode: Option<Mode>,
    pub no_header: bool,
    /// `--pretty`: force indented JSON even when stdout is not a terminal (ADR-0240).
    pub pretty: bool,
    /// `--timings`: opt-in terminal timing line for jsonl (ADR-0581).
    pub timings: bool,
    /// Parameter assignments (`--param` and `--fetch-params`), last-wins in order.
    pub assignments: IndexMap<String, params::Assignment>,
    /// `--snapshot-format`; `None` defers to `RELATE_SNAPSHOT_FORMAT` then build default.
    pub snapshot_format: Option<SnapshotFormat>,
    /// `--markdown-body-properties`; `None` defers to env or sidecar manifest.
    pub markdown_body_properties: Option<relate::MarkdownBodyProperties>,
    pub wal_dir: Option<std::path::PathBuf>,
    pub checkpoint_interval_secs: Option<u64>,
    /// Six env-backed open knobs resolved in `flags::env::resolve_open_knobs`.
    pub knobs: env::OpenKnobFlags,
    /// `--vortex-store` experimental opt-in (ADR-0703; feature-gated).
    pub vortex_store: bool,
    /// `--preview NAME[,NAME]` additive opt-in (ADR-0719, ADR-0931).
    pub preview: relate::ParsedPreview,
    /// `--max-rows`; `None` defers to `row_cap` policy (`0` = unlimited).
    pub max_rows: Option<usize>,
    /// `--width` display columns; `None` defers to terminal width / natural width.
    pub width: Option<usize>,
    /// `--timeout` per-statement bound; `None` when absent or `0` (unbounded).
    pub timeout: Option<std::time::Duration>,
    pub load_csv_dir: Option<std::path::PathBuf>,
    /// `--load-csv-max-bytes`; `None` defers to `RELATE_LOAD_CSV_MAX_BYTES` then 8 MiB.
    pub load_csv_max_bytes: Option<u64>,
    /// `--load-csv-remote` opt-in (ADR-0723; fails closed without feature).
    pub load_csv_remote: bool,
    /// `--read-only[=FRESHNESS]` sighting; `None` defaults to `OpenMode::Writable`.
    /// Always resolve through [`Self::open_mode`].
    pub access: Option<relate::OpenMode>,
    /// `--namespace`; `None` defaults to `neo4j`.
    pub namespace: Option<relate::Namespace>,
    /// `--load SOURCE` (`.rl`, directory, or `https` URL); `None` when absent.
    pub load: Option<String>,
    /// `--classify` plan-only run, valid only in `query` verb scope (ADR-0773).
    pub classify: bool,
    /// `--history`; `None` defers to `RELATE_HISTORY` then the location rule (ADR-0945).
    pub history: Option<crate::history::HistorySetting>,
}

impl SessionFlags {
    pub(crate) fn query(&self) -> Option<&str> {
        match &self.input {
            SessionInput::Statement(q) => Some(q.as_str()),
            SessionInput::Bare | SessionInput::ExplicitQuery => None,
        }
    }

    fn rider_sightings(&self) -> Vec<Rider> {
        Rider::WALK
            .into_iter()
            .filter(|rider| match rider {
                Rider::Access => self.access.is_some(),
                Rider::Store => self.db_path.is_some(),
                Rider::Format => self.snapshot_format.is_some(),
                Rider::Query => self.query().is_some(),
            })
            .collect()
    }

    pub(crate) fn db_target(&self) -> &str {
        resolve_db_target(self.db_path.as_deref())
    }

    pub(crate) fn open_mode(&self) -> relate::OpenMode {
        crate::load::access_mode(self.db_target(), self.load.is_some(), self.access)
    }
}

/// The one absent→default resolution for a store-target slot:
/// [`SessionFlags::db_target`] and the `run` host's own parsed flag both
/// resolve through this, so the in-memory default policy has exactly
/// one statement.
pub(crate) fn resolve_db_target(db: Option<&str>) -> &str {
    db.unwrap_or(DEFAULT_DB_TARGET)
}

fn take_value<'a>(
    args: &'a [String],
    i: &mut usize,
    arg: &str,
    scope: HelpScope,
    what: &str,
) -> &'a str {
    *i += 1;
    if *i >= args.len() {
        usage_error(scope, &format!("{arg} requires {what}"), None);
    }
    &args[*i]
}

/// The caller-nameable namespaces joined by `sep` (`neo4j or system`,
/// `neo4j|system`), derived from [`relate::Namespace::listed`].
pub(crate) fn namespace_names(sep: &str) -> String {
    relate::Namespace::listed()
        .map(|ns| ns.as_str())
        .collect::<Vec<_>>()
        .join(sep)
}

fn set_query(input: &mut SessionInput, value: &str) {
    if matches!(input, SessionInput::Statement(_)) {
        print_error("Error: --command cannot be combined with a positional query");
        std::process::exit(2);
    }
    *input = SessionInput::Statement(value.to_string());
}

fn parse_value<T, E: std::fmt::Display>(
    arg: &str,
    value: &str,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> T {
    match parse(value) {
        Ok(v) => v,
        Err(e) => {
            print_error(format!("Error: invalid {arg}: {e}"));
            std::process::exit(2);
        }
    }
}

fn parse_authored_value<T>(parse: impl FnOnce() -> relate::Result<T>) -> T {
    match parse() {
        Ok(v) => v,
        Err(e) => {
            print_error(format!("Error: {}", env::semantic_message(e)));
            std::process::exit(2);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PendingExit {
    Version,
}

impl PendingExit {
    fn into_invocation(self, mode: Option<Mode>) -> Invocation {
        match self {
            Self::Version => Invocation::Version { mode },
        }
    }
}

fn resolve_pending(
    pending: Option<PendingExit>,
    state: SessionFlags,
    otherwise: impl FnOnce(SessionFlags) -> Invocation,
) -> Invocation {
    match pending {
        Some(exit) => exit.into_invocation(state.mode),
        None => otherwise(state),
    }
}

#[derive(Clone, Copy)]
pub(super) enum FlagMatch {
    Unknown,
    Applied,
    Help,
    Defer(PendingExit),
}

impl FlagMatch {
    fn or_else(self, next: impl FnOnce() -> Self) -> Self {
        match self {
            Self::Unknown => next(),
            matched => matched,
        }
    }
}

fn apply_core_flag(
    arg: &str,
    args: &[String],
    i: &mut usize,
    state: &mut SessionFlags,
    agent: &mut Option<bool>,
    scope: HelpScope,
) -> FlagMatch {
    match arg {
        "-h" | "--help" => FlagMatch::Help,
        "-version" | "--version" | "-v" => FlagMatch::Defer(PendingExit::Version),
        "--agent-mode" | "--no-agent-mode" => {
            *agent = Some(arg == "--agent-mode");
            FlagMatch::Applied
        }
        "-d" | "--database" => {
            state.db_path = Some(
                take_value(args, i, crate::parse_error::STORE_FLAG, scope, "a path").to_string(),
            );
            FlagMatch::Applied
        }
        "--wal-dir" => {
            state.wal_dir = Some(std::path::PathBuf::from(take_value(
                args, i, arg, scope, "a path",
            )));
            FlagMatch::Applied
        }
        "--checkpoint-interval-secs" => {
            let value = take_value(args, i, arg, scope, "a number");
            state.checkpoint_interval_secs = Some(parse_value(arg, value, |v| {
                v.parse::<u64>()
                    .map_err(|_| format!("'{v}' is not a number"))
            }));
            FlagMatch::Applied
        }
        token if is_access_sighting(token) => {
            let next = args.get(*i + 1).map(String::as_str);
            let die = |e: crate::parse_error::ParseError| usage_error(scope, &e.to_string(), None);
            parse_access_sighting(token, next)
                .and_then(|freshness| set_access_once("relate", &mut state.access, freshness))
                .unwrap_or_else(die);
            FlagMatch::Applied
        }
        "--load" => {
            state.load = Some(
                take_value(
                    args,
                    i,
                    arg,
                    scope,
                    "a store source (a .rl path, a directory, or an https URL)",
                )
                .to_string(),
            );
            FlagMatch::Applied
        }
        #[cfg(feature = "vortex-store")]
        "--vortex-store" => {
            state.vortex_store = true;
            FlagMatch::Applied
        }
        "--namespace" => {
            let listed = namespace_names(" or ");
            let value = take_value(args, i, arg, scope, &format!("a value ({listed})"));
            match relate::Namespace::parse(value) {
                Some(ns) => state.namespace = Some(ns),
                None => usage_error(
                    scope,
                    &format!(
                        "invalid --namespace: unknown namespace '{value}' (expected {listed})"
                    ),
                    None,
                ),
            }
            FlagMatch::Applied
        }
        "-c" | "--command" => {
            let value = take_value(args, i, arg, scope, "a Cypher statement");
            set_query(&mut state.input, value);
            FlagMatch::Applied
        }
        "--timeout" => {
            let value = take_value(args, i, arg, scope, "a duration (e.g. 500ms, 10s, 2m)");
            let parsed = parse_value(arg, value, crate::timeout::parse_timeout);
            state.timeout = (!parsed.is_zero()).then_some(parsed);
            FlagMatch::Applied
        }
        "--snapshot-format" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                &format!("a value ({})", crate::snapshot_codecs::codec_names(" or ")),
            );
            state.snapshot_format = Some(parse_value(arg, value, parse_session_format));
            FlagMatch::Applied
        }
        "--markdown-body-properties" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                "a value (property list, or Label=property list; entries separated by ';')",
            );
            state.markdown_body_properties = Some(parse_value(arg, value, |v| {
                relate::MarkdownBodyProperties::parse(v)
            }));
            FlagMatch::Applied
        }
        flag if matches!(scope, HelpScope::Command(HelpTopic::Query)) => {
            match crate::help::query_scoped(flag) {
                Some(crate::help::QueryScoped::Classify) => {
                    state.classify = true;
                    FlagMatch::Applied
                }
                None => FlagMatch::Unknown,
            }
        }
        _ => FlagMatch::Unknown,
    }
}

fn apply_flag(
    arg: &str,
    args: &[String],
    i: &mut usize,
    state: &mut SessionFlags,
    agent: &mut Option<bool>,
    preview_flag: &mut preview::PreviewFlag,
    scope: HelpScope,
) -> FlagMatch {
    preview_flag
        .apply(arg, args, i, scope)
        .or_else(|| load_csv::apply(arg, args, i, state, scope))
        .or_else(|| output::apply(arg, args, i, state, scope))
        .or_else(|| knob::apply(arg, args, i, state, scope))
        .or_else(|| param::apply(arg, args, i, state, scope))
        .or_else(|| history::apply(arg, args, i, state, scope))
        .or_else(|| apply_core_flag(arg, args, i, state, agent, scope))
}

fn check_load_conflict(state: &SessionFlags) {
    if let Some(msg) =
        crate::load::parse_conflict(state.db_target(), state.load.is_some(), state.access)
    {
        usage_error(HelpScope::TopLevel, &msg, None);
    }
}

/// Parse `args` (including argv[0], which is skipped) into [`ParsedCli`].
pub(crate) fn parse(args: &[String]) -> ParsedCli {
    let mut state = SessionFlags::default();
    let mut agent = None;
    let mut scope = HelpScope::TopLevel;
    let mut pending: Option<PendingExit> = None;
    let mut end_of_options = false;
    let mut preview_flag = preview::PreviewFlag::default();
    let mut i = 1;
    let mut positional_count = 0;
    while i < args.len() {
        let arg = &args[i];

        if !end_of_options && arg == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }

        if !end_of_options && arg.starts_with('-') && arg != "-" {
            match apply_flag(
                arg.as_str(),
                args,
                &mut i,
                &mut state,
                &mut agent,
                &mut preview_flag,
                scope,
            ) {
                FlagMatch::Applied => {}
                FlagMatch::Help => {
                    return ParsedCli {
                        agent,
                        invocation: Invocation::Help,
                    };
                }
                FlagMatch::Defer(exit) => pending = Some(exit),
                FlagMatch::Unknown => {
                    usage_error(
                        scope,
                        &format!("unknown flag: {arg}"),
                        usage::unknown_flag_suggestion(scope, arg, state.query()),
                    );
                }
            }
        } else {
            if positional_count == 0 && !end_of_options && matches!(scope, HelpScope::TopLevel) {
                if let Some(word) = lifecycle::COMMAND_WORDS
                    .iter()
                    .copied()
                    .find(|w| *w == arg.as_str())
                {
                    if word == "query" {
                        if lifecycle::wants_help(&args[i + 1..]) {
                            let invocation = resolve_pending(pending, state, |_| {
                                Invocation::Lifecycle(Box::new(LifecycleCommand::Help {
                                    topic: HelpTopic::Query,
                                }))
                            });
                            return ParsedCli { agent, invocation };
                        }
                        if matches!(state.input, SessionInput::Bare) {
                            state.input = SessionInput::ExplicitQuery;
                        }
                        scope = HelpScope::Command(HelpTopic::Query);
                        i += 1;
                        continue;
                    }
                    let riders = if pending.is_some() {
                        Vec::new()
                    } else {
                        state.rider_sightings()
                    };
                    let command = lifecycle::parse_lifecycle_command(
                        word,
                        &args[i + 1..],
                        state.namespace,
                        &riders,
                    );
                    let invocation = resolve_pending(pending, state, |state| {
                        if !command.is_help_shaped() {
                            check_load_conflict(&state);
                        }
                        Invocation::Lifecycle(Box::new(command))
                    });
                    return ParsedCli { agent, invocation };
                }
            }
            match positional_count {
                0 => set_query(&mut state.input, arg),
                _ => usage_error(
                    scope,
                    &format!("unexpected argument: {arg}"),
                    usage::statement_usage_suggestion(state.query()),
                ),
            }
            positional_count += 1;
        }
        i += 1;
    }

    let invocation = resolve_pending(pending, state, |mut state| {
        check_load_conflict(&state);
        state.preview = preview_flag.finish();
        Invocation::Session(Box::new(state))
    });
    ParsedCli { agent, invocation }
}

#[cfg(test)]
mod tests;
