//! Relate CLI entry point.

use std::io::{self, IsTerminal};

use flags::LifecycleCommand;
use relate_formatter::{sanitize_error_text, Mode};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

extern "C" {
    fn mi_collect(force: bool);
}

#[cfg(feature = "agent-context")]
mod agent_context_cmd;
mod agent_mode;
mod agent_vars;
// The shared atomic-write + staging-name kit: the telemetry/upgrade writes,
// and the remote `--load` source's staged file (LABS-872). The `staging`
// marker feature is what those three list, so the kit's gate is one word
// instead of a three-way disjunction (the `serve`/`surface` precedent).
#[cfg(feature = "staging")]
mod atomic_file;
mod clone_cmd;
mod colon;
// The config directory (ADR-0079 §3's resolution): shared by telemetry's
// state walk, the feedback consent record (ADR-0588), the extension
// registry's discovery (ADR-0429 §6) and the eggs' first-run banner marker
// (ADR-0543). The feedback verbs compile in every bundle, so it does too.
mod config_dir;
mod csv_remote;
mod dot_info;
mod eggs;
mod env;
mod errors;
mod examples;
mod exec_query;
// The per-user base reads (`$HOME`, `%USERPROFILE%`, the absolute rule):
// shared by the config directory (itself in every build) and the agent
// catalog's `~` expansion.
mod history;
mod home_dir;
// The usage(2)/runtime(1) exit split, stated once for every typed error
// carrier (round 4, F-2-12): `--load`'s errors and the extension install
// flow's classify through the same class, each adding only its own
// message prefix.
mod exit_class;
// The `extension` lifecycle verbs (ADR-0431): `extension init|install|list|
// remove`. `init`/`list`/`remove` are dependency-free; `install` (and
// `list --available`) ride the `extension-install` feature inside the
// extensions tree.
#[cfg(feature = "extensions")]
mod extension_cmd;
// `relate extension init` (ADR-0431 §3): the language templates the
// scaffold writes — generated MCP clients, no published dependency —
// dependency-free beside the verb.
#[cfg(feature = "extensions")]
mod extension_init;
// The extension system (ADR-0429, ADR-0430): the wire protocol, the
// registry, the provenance marker, and — behind `extension-install` —
// the distribution half (ADR-0431: the signed channel, the unpacker,
// the install flow). `full` + `agent` bundles (ADR-0429 §8).
#[cfg(feature = "extensions")]
mod extensions;
// The two feedback channels (ADR-0588 §3): `feedback` is the person's —
// a prefilled GitHub issue plus the agent grant's action words; the new
// `agent_feedback_cmd` is the agent's — one consented report under that
// grant. The crate owns the report model, the submit pipeline and the
// consent record; these modules own the grammar, the sender-owned context
// and the exit codes. A first-party command group of the product binary, so
// they carry no feature and compile in every bundle; `main` gates each to
// its mode.
mod agent_feedback_cmd;
mod agent_feedback_hint;
mod feedback_cmd;
mod lifecycle;
// The feedback grant ask (ADR-0588 §3 as revised): one module for both ask
// surfaces — the first-run ask and the windowed install/upgrade resurface —
// so their preconditions and persistence are one shape.
mod feedback_ask;
#[cfg(feature = "fetch-params")]
mod fetch_params;
mod flags;
// The one GitHub web-URL vocabulary: the host recognition and
// owner/repo/verb/tail split every fetcher that accepts a pasted
// github.com URL shares (`--load`'s store rule and the extension
// install's package rule each state their policy over it).
mod github_url;
mod help;
#[cfg(feature = "import")]
mod import_cmd;
#[cfg(feature = "info")]
mod info_cmd;
mod param_cmd;
mod params;
mod parse_error;
// The ADR-0199 statement-progress report: Position and Progress, the
// arithmetic of how far a failed multi-statement run got and what of it is
// durable. The error envelope renders its fields, the stderr line its
// prose, the ADR-0402 zero-effect note its position.
mod progress;
// The one terminal-prompt answer kit (fail-closed): skill refresh's ask and
// the feedback grant ask share it, so an unrecognized answer can never
// grant anything.
mod prompt;
// The CLI's one plaintext-transport vocabulary (LABS-872): the
// authority→host extraction and the loopback predicates every `http://` gate
// states its policy in terms of.
mod plaintext;
mod platform;
#[cfg(feature = "pull")]
mod pull_cmd;
#[cfg(feature = "push")]
mod push_cmd;
// `--load SOURCE` (LABS-903, ADR-0500): the two-axis store grammar's source
// half — the memory turn-into and the durable-target load — resolved for
// the query session and `serve` alike (the remote fetch is `remote_db`'s).
mod load;
// The built-in snapshot-codec vocabulary (ADR-0163, ADR-0834 §2): one owner
// below the argv grammar and the extension registry.
mod snapshot_codecs;
// The remote `--load` source (LABS-872, ADR-0496): the remote `.rl` bundle —
// parsed and refused in every build, fetched only with the
// `remote-database` feature.
mod remote_db;
mod repl;
mod row_cap;
// The staging-directory convention (the `skill install` staging shape,
// ADR-0261, generalized by ADR-0431 §4 step 4): shared by the skills-dir
// installer and the extension installer's XDG dir, and consulted by the
// extension registry's walk (staged siblings are never packages).
#[cfg(any(feature = "skill", feature = "extensions"))]
mod staging;
mod width;
// The ADR-0402 zero-effect write policy — the effect model, its gate and the
// two byte-pinned notes — which `session` only wires.
mod zero_effect;
// `relate serve` (ADR-0232) compiles with the `serve` feature, which
// every network-surface feature implies; each surface flag inside is
// gated on its own feature.
#[cfg(feature = "serve")]
mod serve_args;
#[cfg(feature = "serve")]
mod serve_cmd;
mod session;
// The one capped HTTP GET every CLI-process fetch rides: compiled with the
// `http-fetch` capability, whose dependency set Cargo.toml states once.
#[cfg(feature = "http-fetch")]
mod url_fetch;
// The one `StoreInfo` projection every info surface renders (ADR-0165);
// ungated because `.info` compiles in every build.
mod store_info_render;
mod suggest;
mod syntax_position;
// The first-party release channel's shared machinery (ADR-0431 §1): the
// one HTTP client, the probe-then-fallback download routes, the GitHub
// API asset route, and the one signing root — shared by `upgrade`
// (ADR-0250, ADR-0358) and `extension install` (ADR-0431). The `agent`
// bundle carries the extension channel without the self-upgrade.
#[cfg(any(feature = "upgrade", feature = "extension-install"))]
mod release_channel;
mod timeout;
// The agent catalog is shared: `skill` installs into it and `upgrade`
// detects it to offer a skill refresh.
#[cfg(any(feature = "skill", feature = "upgrade"))]
#[cfg_attr(not(feature = "skill"), allow(dead_code))]
mod skill;
#[cfg(feature = "skill")]
mod skill_cmd;
// Anonymous usage telemetry (ADR-0079), wired into the entry/exit points
// below. Nothing reaches stdout/stderr and all failures are swallowed.
mod telemetry;
#[cfg(feature = "telemetry")]
mod telemetry_cmd;
#[cfg(feature = "tool")]
mod tool_cmd;
#[cfg(feature = "upgrade")]
mod upgrade_cmd;

use session::{run_relate, QueryContext, RunOpts, Session};

/// Single-sourced from the crate's `Cargo.toml` (`version.workspace = true`).
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The license of the `relate` binary (ADR-0432): the name only, never
/// the license text. One const, consulted by both `--version` output shapes.
const LICENSE: &str = "Apache 2.0 (binary)";

fn main() {
    let args: Vec<String> = std::env::args().collect();

    let flags::ParsedCli { agent, invocation } = flags::parse(&args);

    if let Err(e) = relate::reject_cypherlite_env() {
        print_error(format!("Error: {e}"));
        std::process::exit(1);
    }
    #[cfg(feature = "extensions")]
    relate_codec_host::register(flags::reserved_word);

    let mut telemetry = telemetry::Telemetry::new();
    let stdout_is_tty = io::stdout().is_terminal();

    let agent_mode_resolved = agent_mode::effective_agent_mode_from_env(agent, stdout_is_tty);
    let feedback_surface = match &agent_mode_resolved {
        Ok(mode) => agent_mode::FeedbackSurface::of(*mode),
        Err(_) => agent_mode::FeedbackSurface::Human,
    };
    if matches!(feedback_surface, agent_mode::FeedbackSurface::Agent) {
        agent_feedback_hint::arm();
    }

    let flags = match invocation {
        flags::Invocation::Help => {
            exit_help(&mut telemetry, &help::top_level(feedback_surface));
        }
        flags::Invocation::Version { mode } => {
            telemetry.deliver_backlog_at_exit();
            telemetry.emit(telemetry::Event::Startup {
                kind: telemetry::StartupKind::Version,
            });
            println!("{}", version_output(mode.as_ref()));
            exit_flushed(&mut telemetry, 0);
        }
        flags::Invocation::Lifecycle(command) => {
            lifecycle::run_lifecycle_command(
                *command,
                &mut telemetry,
                feedback_surface,
                agent_mode_resolved,
            );
        }
        flags::Invocation::Session(flags) => *flags,
    };

    let open_mode = flags.open_mode();
    let db_path = flags.db_target().to_string();
    let flags::SessionFlags {
        db_path: _,
        access: _,
        input,
        mode,
        no_header,
        pretty,
        timings,
        assignments,
        snapshot_format,
        markdown_body_properties,
        wal_dir,
        checkpoint_interval_secs,
        knobs,
        vortex_store,
        preview,
        max_rows,
        width,
        timeout,
        load_csv_dir,
        load_csv_max_bytes,
        load_csv_remote,
        namespace,
        load,
        classify,
        history,
    } = flags;

    let stdin_is_tty = is_terminal();

    let session = match classify_session(&input, stdin_is_tty) {
        Some(session) => session,
        None => exit_help(&mut telemetry, &help::top_level(feedback_surface)),
    };

    // The six env-backed open knobs (the live-graph cap, the expression
    // cap, the workspace pool, the traversal-depth limit, safe mode, the
    // durability policy) resolve together, through the one owner
    // (`flags::env::resolve_open_knobs`), only once help, version, and
    // lifecycle commands have exited. A bad value — flag or env — takes
    // the same exit-2 path as a bad flag: the one resolve-or-exit
    // scaffold every post-parse resolution rides (ADR-0407's round: one
    // convention, no per-site exiting wrappers).
    let knobs = resolve_or_exit(flags::env::resolve_open_knobs(&knobs), &mut telemetry, 2);
    // The agent mode (ADR-0407) resolves here for the same reason: a bad
    // RELATE_AGENT_MODE exits 2 only on a run that executes statements.
    // One resolution feeds its three consumers — the announcement, the row
    // cap's default, and the piped output-mode default (ADR-0426) — so they
    // can never disagree.
    let agent_mode = resolve_or_exit(agent_mode_resolved, &mut telemetry, 2);
    // ADR-0407: the one-line announcement — the deliberate acts confirm
    // themselves; detection stays silent (a per-command CLI never repeats
    // a banner). The mode owns the line whole; `main` only prints it.
    if let Some(line) = agent_mode.announcement() {
        // Not a diagnostic: the announcement is a success line, so it
        // prints through the notice sink and never spends the
        // agent-feedback pointer's once-per-run latch.
        print_notice(line);
    }
    // The row cap (ADR-0196) resolves from the decided mode: a bad
    // RELATE_MAX_ROWS exits 2 only on a run that executes statements.
    // The byte budget (ADR-0880) resolves from the flag as given, before
    // the row cap collapses it: `--max-rows 0` lifts both bounds.
    let max_bytes = resolve_or_exit(
        row_cap::effective_max_bytes_from_env(max_rows, agent_mode.is_on()),
        &mut telemetry,
        2,
    );
    let max_rows = resolve_or_exit(
        row_cap::effective_max_rows_from_env(max_rows, agent_mode.is_on()),
        &mut telemetry,
        2,
    );

    // Resolve parameter assignments now that every no-side-effect exit
    // (--help, --version, lifecycle) is done. See params::resolve for the
    // last-assignment-wins and error contracts. Fetch/parse failures are
    // runtime errors (exit 1).
    let params = resolve_or_exit(params::resolve(assignments), &mut telemetry, 1);

    // The remote LOAD CSV opt-in (ADR-0723), resolved with the other knobs —
    // after every no-side-effect exit, so `--load-csv-remote --help` prints
    // help in any build — and before any store is opened: the CLI's fetcher
    // when the flag is set and compiled in, an exit-1 refusal (ADR-0270)
    // when it is set in a build without it.
    let load_csv_remote =
        resolve_or_exit(csv_remote::from_flag(load_csv_remote), &mut telemetry, 1);

    // LABS-903 (ADR-0500), ADR-0163, ADR-0834: the open plan — the
    // `--database` target's refusal, `--snapshot-format` onto the run's
    // open (a built-in codec, or a folder codec extension resolved and
    // launched), then the two-axis store grammar into the store to open —
    // is `load`'s one owner, so `main` stays dispatch-only. The fetch and
    // a failed codec handshake are runtime errors (exit 1); a refused value
    // shape, safe mode, an unknown format, or an existing durable target
    // is a usage error (exit 2). A durable-target load creates the store
    // with the run's codec knobs (R-M2), so the created store and the open
    // agree. The open is built whole first, so the plan reads a finished
    // value (its safe mode, its markdown body properties).
    let mut open = relate::OpenOptions::with_mode(open_mode);
    open.markdown_body_properties = markdown_body_properties;
    // The run's open: the non-knob fields set here, the six env-backed
    // knobs applied from the one resolved bundle (its `apply` owns the
    // knobs→OpenOptions mapping for both surfaces). The fields with no
    // CLI flag stay the constructor's defaults: their values resolve
    // through the open preflight's own RELATE_* reads (RELATE_LOAD_THREADS,
    // RELATE_WAL_PAYLOAD_LIMIT ADR-0650, RELATE_EXPRESSION_MEMO_BUDGET
    // ADR-0657). The plan below writes the two codec fields it owns.
    open.wal_dir = wal_dir;
    open.checkpoint_interval = checkpoint_interval_secs.map(std::time::Duration::from_secs);
    open.load_csv_dir = load_csv_dir;
    // ADR-0081: the per-file cap, range-checked at the flag's arm; `None`
    // leaves the open's own resolution (`RELATE_LOAD_CSV_MAX_BYTES`, then
    // the 8 MiB default).
    open.load_csv_max_bytes = load_csv_max_bytes;
    open.load_csv_remote = load_csv_remote;
    // ADR-0703: the experimental store's opt-in (the flag exists
    // only in feature builds; `false` carries nothing).
    open.vortex_store = vortex_store;
    open.preview = preview.features();
    knobs.apply(&mut open);
    let db_path = resolve_store(
        &db_path,
        load.as_deref(),
        snapshot_format,
        &mut open,
        &mut telemetry,
    );

    telemetry.emit(telemetry::Event::Startup {
        kind: telemetry::StartupKind::from(session.source()),
    });
    // First-run notice (ADR-0079 §6): emitted on the first run where
    // telemetry is enabled, regardless of whether stdin is a terminal.
    // `claim_first_run_notice` returns false (and prints nothing) when
    // telemetry is opted out or the notice was already claimed.
    if telemetry.claim_first_run_notice() {
        eprintln!("{FIRST_RUN_NOTICE}");
    }

    // Resolve the output mode exactly once so telemetry and the formatter can
    // never disagree (ADR-0107). An explicit flag always wins; otherwise the
    // default depends on stdout's terminal-ness — read once, above, with
    // the resolutions that needed it first.
    let output_mode_choice =
        mode.unwrap_or_else(|| default_mode(stdout_is_tty, agent_mode.is_on()));
    // The hint's prefill fact: a statement run's failures name the query
    // surface, the one visible command a statement run is.
    agent_feedback_hint::set_run_command("query");
    run_relate(RunOpts {
        db_path: &db_path,
        session,
        params: &params,
        mode: output_mode_choice,
        no_header,
        // ADR-0240: indented JSON is a terminal courtesy; piped or
        // redirected stdout gets one compact line unless --pretty asks.
        pretty: pretty || stdout_is_tty,
        // ADR-0581: the jsonl terminal timing line's opt-in; off by
        // default, so the piped default's stream is pure rows.
        timings,
        max_rows,
        max_bytes,
        // LABS-399: an explicit --width wins; otherwise the grid wraps to
        // the terminal width (COLUMNS) on a TTY — a piped run keeps the
        // natural width so its output stays stable.
        width: width::effective_width(width),
        timeout,
        // ADR-0773: the `query` verb's plan-only classification run.
        classify,
        // ADR-0945: the flag, else RELATE_HISTORY, else the location rule.
        history: history::HistorySetting::resolve(history),
        open,
        preview: &preview,
        namespace,
        telemetry: &mut telemetry,
        query_ctx: QueryContext {
            source: session.source(),
            // The memory-vs-persistent classification happens exactly once,
            // here; `exit_closed` consults `query_ctx.storage` instead of
            // re-deriving it from the path. LABS-903: `for_store` owns the
            // mode-aware mapping — a `--load` memory turn-into IS the
            // in-memory store after the load, whatever path or URL it came
            // from; a durable-target load is the target's persistent store.
            storage: telemetry::StorageKind::for_store(&db_path, open_mode),
            agent_mode: agent_mode.is_on(),
        },
    });
}

/// The `--version` output (ADR-0193, ADR-0432): one compact JSON object with
/// the binary's `license` member in JSON mode; the `Relate v<version>`
/// line plus the `License: <name>` line in every other mode.
fn version_output(mode: Option<&Mode>) -> String {
    if mode == Some(&Mode::Json) {
        serde_json::json!({
            "name": "relate",
            "version": VERSION,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "license": LICENSE,
        })
        .to_string()
    } else {
        format!("Relate v{VERSION}\nLicense: {LICENSE}")
    }
}

fn is_terminal() -> bool {
    io::stdin().is_terminal()
}

/// The invocation classifier (ADR-0200, ADR-0231): which session the run
/// is, or `None` when the bare form on piped or redirected stdin prints
/// the top-level help instead of running anything. With no statement and
/// no `query` verb, a terminal stdin opens the shell — exactly the session
/// `query` with no STATEMENT runs; a statement (positional or `-c`) is a
/// oneshot either way. Pure so the decision table is unit-testable without
/// a PTY.
fn classify_session(input: &flags::SessionInput, stdin_is_tty: bool) -> Option<Session<'_>> {
    match (input, stdin_is_tty) {
        (flags::SessionInput::Statement(q), _) => Some(Session::Oneshot(q)),
        (flags::SessionInput::Bare | flags::SessionInput::ExplicitQuery, true) => {
            Some(Session::Repl)
        }
        (flags::SessionInput::ExplicitQuery, false) => Some(Session::Stdin),
        (flags::SessionInput::Bare, false) => None,
    }
}

/// Default output mode when no output flag is given. A terminal is a
/// human's (ADR-0196): the table, whatever the agent mode. A pipe or
/// redirect is a machine's: JSONL for human pipelines (ADR-0107), and —
/// when agent ergonomics are in effect (ADR-0407's ladder: an explicit
/// `--agent-mode`/`RELATE_AGENT_MODE=1` or a detected harness) — the
/// compact tabular `toon` (ADR-0239, flipped per ADR-0426's measured
/// tool-output-bytes win with correctness held). An explicit `--mode`
/// always wins over every default.
pub(crate) fn default_mode(stdout_is_tty: bool, agent_on: bool) -> Mode {
    match (stdout_is_tty, agent_on) {
        (true, _) => Mode::Table,
        (false, true) => Mode::Toon,
        (false, false) => Mode::Jsonl,
    }
}

/// One-time first-run notice (ADR-0079 §6), printed to stderr on the first
/// run where telemetry is enabled (interactive or not).
const FIRST_RUN_NOTICE: &str =
    "relate collects anonymous usage metrics; disable anytime: relate telemetry off";

/// One post-parse resolution's error-exit scaffold: the Err arm prints
/// the shared diagnostic and exits `code` through the flushing exit —
/// spelled once for every resolve-or-exit site (the agent mode, the row
/// cap, the params) instead of a match per resolution.
fn resolve_or_exit<T>(
    result: Result<T, String>,
    telemetry: &mut telemetry::Telemetry,
    code: i32,
) -> T {
    resolve_or_exit_coded(result, telemetry, |_| code)
}

/// The resolve-or-exit scaffold's code-carrying form — the one body the
/// fixed-code form above delegates to (round 4, F-3-1): the error carries
/// its own exit code (and renders itself), so a resolution whose error
/// classes split across codes — [`load::resolve`]'s usage-2 vs runtime-1 —
/// reports through the same one scaffold instead of a hand-rolled exiting
/// match beside it.
fn resolve_or_exit_coded<T, E: std::fmt::Display>(
    result: Result<T, E>,
    telemetry: &mut telemetry::Telemetry,
    code: impl FnOnce(&E) -> i32,
) -> T {
    match result {
        Ok(value) => value,
        Err(e) => {
            print_error(format!("Error: {e}"));
            exit_flushed(telemetry, code(&e));
        }
    }
}

/// The store to open (LABS-903, ADR-0500) and its codecs (ADR-0163,
/// ADR-0834), by the one open plan ([`load::resolve`] — the remote-URL
/// target refusal, `--snapshot-format` onto `open`, then the memory
/// turn-into, the durable-target load, or the plain target passthrough),
/// reported through the one resolve-or-exit scaffold's code-carrying form:
/// a usage error (exit 2) for a refused value shape, safe mode, an unknown
/// format, or an existing durable target, and a runtime error (exit 1) for
/// the fetch, the clone or a failed codec handshake, like a
/// `--fetch-params` source. The resolved path travels to the open and the
/// storage classification, so neither re-derives it.
fn resolve_store(
    db_path: &str,
    load: Option<&str>,
    snapshot_format: Option<flags::SnapshotFormat>,
    open: &mut relate::OpenOptions,
    telemetry: &mut telemetry::Telemetry,
) -> String {
    resolve_or_exit_coded(
        load::resolve(db_path, load, snapshot_format, open),
        telemetry,
        |e| e.code(),
    )
}

/// Flush pending telemetry events, then exit with `code`. Every exit path
/// after the shared handle is constructed goes through this helper. The
/// flush is one local spool append wherever no exit join applied — never
/// a network wait (ADR-0079 §5, ADR-0545 §1) — and where the run's shape
/// earned one, the bounded join has already happened inside `flush`
/// (ADR-0615): pending events are confirmed at this exit or ride the next
/// enabled run.
fn exit_flushed(telemetry: &mut telemetry::Telemetry, code: i32) -> ! {
    // A remote `--load` source's staged bundle is this process's temp file
    // (LABS-872); every post-fetch exit — success, a failed open, a failed
    // statement — passes through here, and `process::exit` would skip any
    // Drop-based cleanup. Every staged copy is scratch (the turn-into
    // releases it after the load, the durable-target load after the
    // clone), so the exit path removes whatever the load left registered.
    remote_db::cleanup_staged();
    telemetry.flush();
    std::process::exit(code);
}

/// The one help-exit sequence, shared by the top-level `--help` path and a
/// per-command `--help`: `Startup{kind: Help}`, the `RELATE-CLI_HELP`
/// event (ADR-0079 §4), the page, then exit 0 through the shared flush path.
/// A non-query exit (ADR-0615): the delivery window opens before the page
/// prints, and the exit joins the drain, bounded.
fn exit_help(telemetry: &mut telemetry::Telemetry, page: &str) -> ! {
    telemetry.deliver_backlog_at_exit();
    telemetry.emit(telemetry::Event::Startup {
        kind: telemetry::StartupKind::Help,
    });
    telemetry.emit(telemetry::Event::Help);
    print!("{page}");
    exit_flushed(telemetry, 0)
}

/// Print a human-facing error or warning to stderr, sanitized by the shared
/// formatter: whitespace control characters (LF, CR, tab) become a single
/// space so multi-line error texts render legibly on one line, and every
/// other unsafe output character (Cc controls + Cf format chars) is
/// stripped.
///
/// Structural rule: EVERY interpolated stderr diagnostic in this binary
/// routes through this function (or its writer form [`write_error`], which a
/// run with a caller-supplied sink uses) — flag-parse errors, usage errors,
/// command errors, and warnings alike. Error text can embed argv,
/// engine-generated, or REPL/stdin-derived strings (a query error may quote
/// part of the statement; a `.foo` token is echoed verbatim), so a crafted
/// value must never reach the terminal raw where it could inject a control
/// sequence or reorder text. The caller supplies any `Error: ...` prefix and
/// it survives untouched. The only raw `eprintln!` calls left in this binary
/// print purely static text, or a message whose interpolated values were
/// already sanitized (e.g. the multi-line skill error — see its call site).
/// New code: if the message interpolates anything, call `print_error`, not
/// `eprintln!`.
///
/// `print_error` is a *diagnostic* sink — it also emits the once-per-run
/// agent-feedback pointer (LABS-1736). A success or notice announcement
/// (`--load …: loaded into …`, `serve: … listening on …`, the bare
/// Neo4j-format `Bolt enabled on …` / `HTTP enabled on …` startup lines of
/// REL8-1762) is not a diagnostic and must not spend that pointer's
/// once-per-run latch: print it through [`print_notice`] instead.
pub(crate) fn print_error(msg: impl std::fmt::Display) {
    write_error(&mut io::stderr(), msg);
    // LABS-1736: the pointer is the agent channel's own concern — the hint
    // call owns its gate and latch (see `agent_feedback_cmd`). This sink
    // holds no classified code, so the prefill carries the run's command
    // word alone; the classified report paths pass their own code.
    agent_feedback_hint::write_hint(&mut io::stderr(), None);
}

/// The sanitized stderr line for a success or notice announcement —
/// [`print_error`]'s rendering without its pointer: the pointer rides the
/// run's first diagnostic, so a load or serve announcement on a successful
/// run must leave the latch unspent for the error that may still come.
pub(crate) fn print_notice(msg: impl std::fmt::Display) {
    write_error(&mut io::stderr(), msg);
}

/// The one emission of a probe's optional advisory note (ADR-0358 §6): a
/// proceeding run's note goes through the notice sink, so the
/// agent-feedback hint's once-per-run latch stays for a failure that may
/// still come. The route/probe sites hand their `note` here instead of
/// each re-spelling the guard.
pub(crate) fn print_advisory_note(note: Option<&str>) {
    if let Some(note) = note {
        print_notice(note);
    }
}

pub(crate) fn open_cli_database(
    uri: &str,
    options: relate::OpenOptions,
    parsed_preview: Option<&relate::ParsedPreview>,
) -> relate::Result<relate::Database> {
    let db = relate::Database::open_with(uri, options)?;
    // SAFETY: `mi_collect` is provided by `libmimalloc-sys` (linked via the
    // `mimalloc` global allocator above) and is safe to call from any thread
    // to force immediate return of freed restore/Parquet buffers to the OS.
    unsafe {
        mi_collect(true);
    }
    if let Some(parsed) = parsed_preview {
        for warning in parsed.warnings() {
            print_notice(warning);
        }
    }
    for warning in db.preview_warnings() {
        print_notice(warning);
    }
    Ok(db)
}

/// [`print_error`]'s writer form: the one sanitized rendering of a
/// human-facing diagnostic, with the sink supplied by the caller. A statement
/// run whose writers are injected (the render-failure test) reports through
/// it instead of the process stderr, and both paths share the sanitizer.
///
/// A failed write is dropped: the sink is the caller's own report channel, so
/// there is no second stream to escalate to, and the run's exit code is the
/// outcome of record.
pub(crate) fn write_error(sink: &mut dyn std::io::Write, msg: impl std::fmt::Display) {
    let _ = writeln!(sink, "{}", sanitize_error_text(&msg.to_string()));
}

/// [`write_error`]'s plain form for a line the CLI generated itself — a
/// timing line or an error envelope: no sanitization (the bytes are the CLI's
/// own), one newline-terminated line to the caller's sink, and the same
/// dropped-on-failure rule.
pub(crate) fn write_report(sink: &mut dyn std::io::Write, line: impl std::fmt::Display) {
    let _ = writeln!(sink, "{line}");
}

/// The one argv builder for the command-parser unit tests (the `*_cmd`
/// modules): `args(&["./db", "--json"])` instead of a verbatim copy per
/// module.
#[cfg(test)]
pub(crate) fn args(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

// Unit tests for the entry point's pure helpers live in `tests.rs` so
// this file stays under the repo's 1k-line budget.
#[cfg(test)]
mod tests;
