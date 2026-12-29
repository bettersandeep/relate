//! The statement-execution cluster (ADR-0104): the `Exec` session bundle,
//! the `run_relate` dispatch, the per-statement exec helpers, and the
//! interactive tails (`run_repl`, `run_import_interactive`) with the ADR-0164
//! open-transaction exit policy and the ADR-0402 zero-effect write notes.
//! `main.rs` stays thin parse-and-dispatch, and the run-and-render seam of one
//! statement — [`crate::exec_query`] — stays out of this module: the session
//! owns what surrounds a run (dot-command dispatch, the ledger, the exit
//! policy), that module owns the run and its reports.
//!
//! The ADR-0402 criterion is the engine's: the executor stamps a
//! [`relate::StatementEffect`] on every executed result (a mutation
//! operator reached execution, a change was applied), and `zero_effect` owns
//! the CLI half — batch-only, a plan artifact suppressing only its own note,
//! a failed run taking no note, and the pinned wording.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read};
use std::rc::Rc;

use relate::StatementEffect;
use relate_formatter::{Formatter, Mode};
use relate_model::CypherValue;
use relate_splitter::split_statements;

use crate::colon;
use crate::eggs;
use crate::exec_query::{self, RenderOpts};
use crate::history::{self, HistorySetting, SessionHistory};
use crate::progress::{Position, TxnBook};
use crate::VERSION;
use crate::{errors, exit_flushed, print_error, repl, telemetry, zero_effect};

/// The experimental-store attachment fact, spelled once for the whole
/// CLI: every surface that announces it (the query session's stderr
/// note, the serve banner) prefixes this one text. This module is
/// always compiled, so the fact reaches every bundle.
pub(crate) const VORTEX_STORE_NOTE: &str = "the experimental Vortex property store is attached \
     (--vortex-store / RELATE_PREVIEW=vortex-store); answers and \
     the Cypher dialect are unchanged";

/// The final-checkpoint policy shared by [`exit_closed`] and the extension
/// persist path: a persistent database checkpoints before exit; a
/// checkpoint failure is reported and forces a non-zero exit code.
///
/// The close shape is [`Database::checkpoint_if_pending`] (ADR-0646), not
/// the explicit `checkpoint()`: a session whose WAL holds nothing
/// uncheckpointed over the published snapshot writes nothing — for a
/// markdown vault the difference between exiting and re-rendering every
/// file — while a session that committed, or replayed a pending tail,
/// publishes exactly like an explicit ask. The read-only verdict is the
/// callee's: `checkpoint_if_pending` succeeds without writing on a
/// read-only handle, so the gate here is the CLI's own persistence fact.
pub(crate) fn final_checkpoint(
    db: &relate::Database,
    storage: telemetry::StorageKind,
    code: i32,
) -> i32 {
    if storage.is_persistent() {
        if let Err(e) = db.checkpoint_if_pending() {
            print_error(format_args!("Error: final checkpoint failed: {e}"));
            return code.max(1);
        }
    }
    code
}

/// Printed to stderr when the process exits with an open `.begin`
/// transaction (ADR-0164). Byte-for-byte the pre-579592c9 text: wrapper
/// scripts grep stderr for `rolling back`, so the wording is an observable
/// contract, not prose.
const OPEN_TRANSACTION_WARNING: &str = "Warning: exiting with an open transaction; rolling back uncommitted changes. Use .commit before exiting to persist them.";

/// The ADR-0164 open-transaction exit contract: an open `.begin`
/// transaction at exit is discarded (never checkpointed), so warn on stderr
/// before the final checkpoint. Batch paths (one-shot, piped stdin) force
/// the exit code to 1 without overriding a higher code already earned by a
/// failed statement; interactive exit keeps its code — discarding on
/// connection drop is the documented ADR-0028 behavior there, not an error.
/// The `source` is the invocation-mode trichotomy `main` already classified
/// as `telemetry::QuerySource`; the exit policy reads it directly instead of
/// re-probing `is_terminal()` on the exit path.
fn warn_open_transaction(
    conn: &relate::Connection,
    code: i32,
    source: telemetry::QuerySource,
) -> i32 {
    if !conn.in_transaction() {
        return code;
    }
    print_error(OPEN_TRANSACTION_WARNING);
    // No catch-all: the match enumerates the closed QuerySource taxonomy, so
    // a new variant fails to compile until the exit policy classifies it.
    // `is_batch` is itself an exhaustive match over the closed QuerySource
    // taxonomy, so a new variant fails to compile until it is classified.
    if source.is_batch() {
        code.max(1)
    } else {
        code
    }
}

/// ADR-1034 §3: the history file is compacted at exit only when it has
/// grown past twice its bound — one step both interactive exits run.
fn compact_history(exec: &Exec<'_>) {
    exec.history.borrow_mut().compact_at_exit();
}

/// Close the database, then exit through [`exit_flushed`]. `process::exit`
/// skips the engine's persist-on-drop checkpoint, so a persistent database
/// checkpoints here; that pins the `--snapshot-format` codec into
/// manifest.json. An open `.begin` transaction is never checkpointed, so its
/// writes are discarded; [`warn_open_transaction`] reports that discard
/// (ADR-0165) before the checkpoint runs.
fn exit_closed(exec: &mut Exec<'_>, code: i32) -> ! {
    let code = warn_open_transaction(&exec.conn, code, exec.query_ctx.source);
    // Memory-vs-persistent was classified once, in `main` (or in the
    // bootstrap), as `query_ctx.storage`; consult it here rather than
    // re-deriving it from the database path.
    let code = final_checkpoint(exec.db, exec.query_ctx.storage, code);
    compact_history(exec);
    exit_flushed(exec.telemetry, code)
}

/// The interactive tail shared by the plain shell and the extension
/// (ADR-0279): print the banner, then run the prompt loop. Returns the REPL
/// exit code; the caller owns the final checkpoint and the process exit.
fn run_repl(exec: &mut Exec<'_>, history_setting: &HistorySetting) -> i32 {
    let banner = format!("Relate {VERSION}. End statements with ;  (.quit to exit)");
    let human = exec.query_ctx.is_human_repl();
    if !eggs::print_banner(human, &banner) {
        println!("{banner}");
    }
    // ADR-0945: the one session list, shared by the editor's recall, the
    // `.history` command (through `exec`) and the history file.
    let history = Rc::new(RefCell::new(SessionHistory::open(history_setting)));
    exec.history = Rc::clone(&history);
    repl::run_interactive(&eggs::prompt_style(human), &history, |input| {
        history.borrow_mut().record(input);
        exec_relate_input(exec, input);
    })
}

/// The interactive-tail decision every import-run lifecycle shares
/// (ADR-0286): only an omitted store target — the `:memory:` default,
/// whose graph disappears with the process — opens the shell, and only
/// on a real TTY with `repl` compiled in. An explicit `-d`/`--database`
/// (`Some`) names a target the caller keeps, so that invocation prints
/// its summary and exits.
///
/// The extension host's decision (ADR-0430 §7) — one policy, owned here
/// since the compiled-in importers retired with the `lab` surface.
#[cfg(feature = "extensions")]
pub(crate) fn opens_interactive_shell(db: Option<&str>, tty: bool) -> bool {
    db.is_none() && tty && cfg!(feature = "repl")
}

/// Open the interactive shell on an already-populated import database
/// (ADR-0279, ADR-0286): the extension host's interactive handoff — the default in-memory run's graph is queried
/// before the process exits and it disappears. Bootstraps the shared REPL
/// ([`run_repl`]) and returns its exit code instead of exiting, so the
/// command layers own the final checkpoint and the process exit. Only
/// reachable when an importer surface and `repl` are compiled in
/// (ADR-0104).
#[cfg(feature = "extensions")]
pub(crate) fn run_import_interactive(
    db: &relate::Database,
    db_path: &str,
    storage: telemetry::StorageKind,
    telemetry: &mut telemetry::Telemetry,
) -> i32 {
    let conn = match db.connect_typed(relate::Namespace::Neo4j) {
        Ok(c) => c,
        Err(e) => {
            print_error(e);
            return 1;
        }
    };
    let mut exec = Exec::interactive(db, conn, db_path, storage, telemetry);
    let code = run_repl(&mut exec, &HistorySetting::resolve(None));
    compact_history(&exec);
    // The importing command layers own their final checkpoint, so warn
    // about an open transaction here, before it runs (ADR-0164).
    // Interactive, so the exit code is unchanged.
    warn_open_transaction(&exec.conn, code, exec.query_ctx.source)
}

/// The invocation-mode trichotomy (ADR-0079 §4), classified exactly once in
/// `main`: a oneshot query argument, piped stdin, or the interactive REPL.
/// `run_relate` dispatches on it, so the oneshot query text travels with
/// its discriminant and the dispatch site needs no re-assertion that the two
/// agree.
#[derive(Clone, Copy)]
pub(crate) enum Session<'a> {
    Oneshot(&'a str),
    Stdin,
    Repl,
}

impl Session<'_> {
    /// The telemetry `RELATE-CLI_QUERY` `source` label for this session
    /// kind; the strings are fixed by ADR-0079 §4.
    pub(crate) fn source(&self) -> telemetry::QuerySource {
        match self {
            Session::Oneshot(_) => telemetry::QuerySource::Oneshot,
            Session::Stdin => telemetry::QuerySource::Stdin,
            Session::Repl => telemetry::QuerySource::Repl,
        }
    }
}

/// Bundled options for [`run_relate`] (avoids `clippy::too_many_arguments`).
#[expect(clippy::struct_excessive_bools, reason = "predates the lint")]
pub(crate) struct RunOpts<'a> {
    pub(crate) db_path: &'a str,
    pub(crate) session: Session<'a>,
    pub(crate) params: &'a HashMap<String, CypherValue>,
    pub(crate) mode: Mode,
    pub(crate) no_header: bool,
    pub(crate) pretty: bool,
    /// The `--timings` flag (ADR-0581): the jsonl terminal timing line's
    /// opt-in; off by default, so the jsonl stream is pure rows.
    pub(crate) timings: bool,
    pub(crate) max_rows: Option<usize>,
    /// The byte budget over the rendered rows (ADR-0880).
    pub(crate) max_bytes: Option<usize>,
    /// The total display width the human table wraps to (LABS-399).
    pub(crate) width: Option<usize>,
    /// ADR-0241 per-statement timeout; `None` is no bound.
    pub(crate) timeout: Option<std::time::Duration>,
    /// `--classify` (ADR-0773): classify each statement through
    /// `Connection::classify` instead of executing it.
    pub(crate) classify: bool,
    /// The resolved statement-history setting (ADR-0945).
    pub(crate) history: HistorySetting,
    /// The engine open configuration, bundled as the type
    /// `Database::open_with` takes rather than carried field-by-field.
    pub(crate) open: relate::OpenOptions,
    pub(crate) preview: &'a relate::ParsedPreview,
    pub(crate) namespace: Option<relate::Namespace>,
    pub(crate) telemetry: &'a mut telemetry::Telemetry,
    pub(crate) query_ctx: QueryContext,
}

/// The `RELATE-CLI_QUERY` dimensions that are fixed for a whole CLI run
/// (ADR-0079 §4); only `success` varies per statement.
#[derive(Clone, Copy)]
pub(crate) struct QueryContext {
    pub(crate) source: telemetry::QuerySource,
    pub(crate) storage: telemetry::StorageKind,
    /// The resolved agent mode (ADR-0407), `true` when on.
    pub(crate) agent_mode: bool,
}

impl QueryContext {
    /// The interactive REPL with a human at it: the one fact the hidden
    /// client-side commands gate on (never agent mode).
    fn is_human_repl(&self) -> bool {
        self.source == telemetry::QuerySource::Repl && !self.agent_mode
    }
}

/// Shared context for executing statements: engine handles, formatting, and
/// telemetry (keeps the exec helpers under the clippy argument limit).
struct Exec<'a> {
    db: &'a relate::Database,
    conn: relate::Connection,
    /// The database path as opened, for `.info`'s cold store read (ADR-0165).
    db_path: &'a str,
    params: std::collections::BTreeMap<String, relate::Value>,
    formatter: Formatter,
    /// The per-run render knobs (row cap, timeout, classify, timer), set
    /// once at construction and mutated by the `.timer`/`.timeout` verbs —
    /// one bundle, handed to `run_query` per statement with only the batch
    /// progress stamped.
    render: exec_query::RenderOpts,
    telemetry: &'a mut telemetry::Telemetry,
    query_ctx: QueryContext,
    /// The engine effect of every successful statement run since the last
    /// transaction command, folded with [`StatementEffect::merge`], for the
    /// ADR-0402 commit summary: a plan-producing `PROFILE` folds in too (it
    /// executed), so the summary reads the same facts the per-statement notes
    /// did. `.begin` / `.commit` / `.rollback` are its only reset, so an
    /// autocommit statement outside a transaction cannot reach a later
    /// summary.
    txn_ledger: StatementEffect,
    /// The ADR-0199 progress bookkeeping — where the open transaction
    /// began and what rolled-back blocks discarded — one typed value the
    /// verbs drive and the failure site reads a snapshot from. Idle in
    /// the shell, where no run reports progress.
    txn_book: TxnBook,
    /// The statement history: the interactive shell's one list, or an
    /// [`SessionHistory::off`] list in a piped or `-c` run, which records
    /// nothing and has nothing to list.
    history: Rc<RefCell<SessionHistory>>,
}

impl Exec<'_> {
    /// The one constructor for the shared shape: the engine handles, the
    /// store path, telemetry and the query context, with the inert
    /// defaults set once (no row cap, no timeout, no classify, timer off,
    /// empty ledger and book). Callers override what their session carries
    /// (struct-update), never re-spell the inert half.
    fn new<'a>(
        db: &'a relate::Database,
        conn: relate::Connection,
        db_path: &'a str,
        telemetry: &'a mut telemetry::Telemetry,
        query_ctx: QueryContext,
    ) -> Exec<'a> {
        Exec {
            db,
            conn,
            db_path,
            params: std::collections::BTreeMap::new(),
            formatter: Formatter::new(Mode::Table),
            render: exec_query::RenderOpts::default(),
            telemetry,
            query_ctx,
            txn_ledger: StatementEffect::None,
            txn_book: TxnBook::new(),
            history: Rc::new(RefCell::new(SessionHistory::off())),
        }
    }

    /// Interactive-shell bootstrap for the import handoffs (ADR-0279,
    /// ADR-0430 §7): no parameters, table output, REPL telemetry source.
    /// The plain shell builds through [`Exec::new`]'s struct-update form;
    /// this hands it the REPL query context.
    #[cfg(feature = "extensions")]
    fn interactive<'a>(
        db: &'a relate::Database,
        conn: relate::Connection,
        db_path: &'a str,
        storage: telemetry::StorageKind,
        telemetry: &'a mut telemetry::Telemetry,
    ) -> Exec<'a> {
        Exec::new(
            db,
            conn,
            db_path,
            telemetry,
            QueryContext {
                source: telemetry::QuerySource::Repl,
                storage,
                // The extension host has no agent-mode flag of its own; the
                // env ladder decides, and an invalid value fails closed
                // (agent mode) rather than guessing a human.
                agent_mode: crate::agent_mode::effective_agent_mode_from_env(None, true)
                    .map_or(true, |m| m.is_on()),
            },
        )
    }

    /// Emit `RELATE-CLI_QUERY` for one executed statement. `&mut self`:
    /// the live handle's `emit` takes the owning thread's `&mut` (its
    /// backlog is plainly owned), and this method's only caller holds
    /// `&mut exec`.
    fn emit_query(&mut self, success: bool) {
        self.telemetry.emit(telemetry::Event::Query {
            success,
            source: self.query_ctx.source,
            storage: self.query_ctx.storage,
            // Derived from the formatter at emit time, so telemetry and
            // the formatter can never disagree.
            output_mode: telemetry::OutputMode::from(&self.formatter.mode),
        });
    }
}

pub(crate) fn run_relate(opts: RunOpts<'_>) -> ! {
    let telemetry = opts.telemetry;
    let open_mode = opts.open.mode;
    let db = match crate::open_cli_database(opts.db_path, opts.open, Some(opts.preview)) {
        Ok(d) => d,
        Err(e) => {
            let code = errors::report_open_error("Failed to open Relate: ", &e, &opts.mode);
            exit_flushed(telemetry, code);
        }
    };
    crate::load::release_source_after_open(open_mode);
    // ADR-0703 §4: an open that attached the experimental vortex store
    // says so — stderr, so the row streams (jsonl, timings) stay pure.
    // The fact is spelled once (below); the serve banner prefixes the
    // same text.
    if db.vortex_store_attached() {
        eprintln!("note: {VORTEX_STORE_NOTE}");
    }
    let namespace = opts.namespace.unwrap_or(relate::Namespace::Neo4j);
    let conn = match db.connect_typed(namespace) {
        Ok(c) => c,
        Err(e) => {
            let code = errors::report_query_error("", &e, &opts.mode, errors::ReportCtx::NONE);
            exit_flushed(telemetry, code);
        }
    };
    let mapped: std::collections::BTreeMap<String, relate::Value> = opts
        .params
        .iter()
        .map(|(k, v)| (k.clone(), relate::cypher_to_value(v)))
        .collect();
    let mut formatter = Formatter::new(opts.mode);
    if opts.no_header {
        formatter.headers = false;
    }
    formatter.pretty = opts.pretty;
    formatter.width = opts.width;
    // ADR-0581: the jsonl terminal timing line's opt-in — one run-level
    // fact on the formatter (the `pretty` shape), off by default, so the
    // piped default's stream is pure rows.
    formatter.render_timings = opts.timings;
    // The ADR-0164 exit policy reads `query_ctx.source` directly: the
    // invocation-mode trichotomy `main` already classified as a
    // `telemetry::QuerySource`.
    let mut exec = Exec {
        params: mapped,
        formatter,
        render: exec_query::RenderOpts {
            max_rows: opts.max_rows,
            max_bytes: opts.max_bytes,
            timeout: opts.timeout,
            execution: if opts.classify {
                exec_query::QueryExecution::Classify
            } else {
                exec_query::QueryExecution::Normal
            },
            ..exec_query::RenderOpts::default()
        },
        ..Exec::new(&db, conn, opts.db_path, telemetry, opts.query_ctx)
    };

    // The session kind was classified once in `main`; dispatch on it
    // directly — a `Session::Oneshot` carries its query text.
    match opts.session {
        Session::Oneshot(q) => {
            let code = exec_relate_input(&mut exec, q);
            exit_closed(&mut exec, code);
        }
        Session::Stdin => {
            let mut input = String::new();
            // A read error here — including invalid UTF-8 — is fatal:
            // executing a partial or mangled script silently would be worse
            // than failing. Report it and exit non-zero, executing nothing.
            if let Err(e) = io::stdin().read_to_string(&mut input) {
                print_error(format!("Error: could not read query input from stdin: {e}"));
                exit_closed(&mut exec, 1);
            }
            let code = exec_relate_input(&mut exec, &input);
            exit_closed(&mut exec, code);
        }
        Session::Repl => {
            let code = run_repl(&mut exec, &opts.history);
            exit_closed(&mut exec, code);
        }
    }
}

/// Execute one or more statements / slim REPL commands.
/// The batch-vs-interactive bit derives from the session kind `main`
/// classified once (the `QuerySource` the `Exec` bundle already carries),
/// not a hand-threaded bool: batch sessions (one-shot and piped stdin)
/// fail fast — the first failure stops the batch and returns 1 — and only
/// such a run reports its progress (ADR-0199): an interactive line keeps
/// going after a failure, so "N not run" would not be true there.
fn exec_relate_input(exec: &mut Exec<'_>, input: &str) -> i32 {
    // `is_batch` is itself an exhaustive match over the closed QuerySource
    // taxonomy (like warn_open_transaction), so a new variant fails to
    // compile until the batch policy classifies it.
    let fail_fast = exec.query_ctx.source.is_batch();
    let mut code = 0;
    let mut statements = split_statements(input);
    statements.retain(|s| !s.trim().is_empty());
    let total = statements.len();
    for (i, stmt) in statements.iter().enumerate() {
        let at = (fail_fast && total > 1).then(|| Position::new(i + 1, total));
        let stmt_code = exec_relate_stmt(exec, stmt.trim(), at);
        if stmt_code != 0 {
            code = stmt_code;
            if fail_fast {
                return code;
            }
        }
    }
    code
}

fn exec_relate_stmt(exec: &mut Exec<'_>, stmt: &str, at: Option<Position>) -> i32 {
    // ADR-0946: a colon line is the dot command of the same name; the
    // spelling the user typed is kept for the unknown-command error.
    let resolved = match colon::resolve(stmt) {
        Ok(resolved) => resolved,
        Err(message) => return report_message(&message),
    };
    let typed = resolved.typed;
    let stmt = resolved.line.as_ref();
    // ADR-0945: `history::parse` owns what a `.history` line is.
    if let Some(command) = history::parse(stmt) {
        return history::run(command, &mut exec.history.borrow_mut());
    }
    let cmd = stmt.split_whitespace().next().unwrap_or("");
    match cmd {
        ".quit" | ".exit" | "EXIT" | "exit" => {
            exit_closed(exec, 0);
        }
        ".help" => {
            exec.telemetry.emit(telemetry::Event::Help);
            println!("  Cypher statement ending with ;");
            println!("  .begin / .commit / .rollback / .checkpoint");
            println!("  .info");
            println!("  .history [N] [TEXT] | .history clear");
            println!("  .timer on|off");
            println!("  .timeout [DURATION|off]");
            println!("  .param {{map}} | NAME => expr | [list] | clear   (also .params)");
            println!("  .quit   (also .exit)");
            println!("  Every command also answers to a leading : (:begin, :param, :exit)");
            0
        }
        ".timer" => {
            match stmt.split_whitespace().nth(1) {
                Some("on") => {
                    exec.render.timer = true;
                    println!("Timer: on");
                }
                Some("off") => {
                    exec.render.timer = false;
                    println!("Timer: off");
                }
                _ => println!("Usage: .timer on|off"),
            }
            0
        }
        ".timeout" => {
            // ADR-0692: show, set or clear the per-statement budget, with
            // the same value grammar as `--timeout`.
            match stmt.split_whitespace().nth(1) {
                None => match exec.render.timeout.filter(|limit| !limit.is_zero()) {
                    Some(limit) => println!("Timeout: {limit:?}"),
                    None => println!("Timeout: off"),
                },
                Some("off") => {
                    exec.render.timeout = None;
                    println!("Timeout: off");
                }
                Some(value) => match crate::timeout::parse_timeout(value) {
                    Ok(limit) if limit.is_zero() => {
                        exec.render.timeout = None;
                        println!("Timeout: off");
                    }
                    Ok(limit) => {
                        exec.render.timeout = Some(limit);
                        println!("Timeout: {limit:?}");
                    }
                    Err(message) => println!("Usage: .timeout [DURATION|off] ({message})"),
                },
            }
            0
        }
        ".begin" => exec.begin(at),
        ".commit" => exec.commit(),
        ".rollback" => exec.rollback(at),
        ".checkpoint" => report(&exec.db.checkpoint()),
        ".info" => exec.info(),
        ".param" | ".params" => exec.param(&stmt.trim_start()[cmd.len()..]),
        _ if cmd.starts_with('.') => {
            if let Some(code) = eggs::try_dispatch(
                stmt,
                exec.db,
                &mut exec.conn,
                exec.query_ctx.is_human_repl(),
            ) {
                return code;
            }
            print_error(format_args!("Error: unknown command {typed}"));
            1
        }
        _ => {
            let code = exec.run_query(stmt, at);
            exec.emit_query(code == 0);
            code
        }
    }
}

/// A `.`-command's failure text to the same policy as [`report`]: on
/// stderr, exit 1.
fn report_message(message: &str) -> i32 {
    print_error(message);
    1
}

/// A `.`-command's `Result<()>` to exit-code policy, written once: 0 on
/// success, the error on stderr and 1 on failure. Borrowed, so a caller
/// can settle transaction state from the same result it reported.
fn report(result: &relate::Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => report_message(&e.to_string()),
    }
}

impl Exec<'_> {
    /// `.begin` (ADR-0028) with the ADR-0402 ledger opened with it: the
    /// commit summary counts only statements this transaction ran, and the
    /// ADR-0199 bookkeeping records where in the batch the transaction
    /// began, so a later failure can split the completed statements there.
    /// A failed `begin` leaves both alone.
    fn begin(&mut self, at: Option<Position>) -> i32 {
        let result = self.conn.begin();
        let code = report(&result);
        self.settle_txn(&result, |book| book.begin(at));
        code
    }

    /// `.commit` with the ADR-0402 Decision 4 summary: a commit that closed a
    /// transaction which ran a write but applied nothing says so on stderr.
    /// A failed commit keeps its error line and exit code, so no summary.
    fn commit(&mut self) -> i32 {
        // ADR-0502 §7: the engine commit returns the transaction's
        // bookmark; the shell's `.commit` reports success only — no
        // bookmark echo is printed.
        let result = self.conn.commit().map(|_| ());
        let code = report(&result);
        // A proceeding run's summary is an advisory, not a diagnostic: the
        // one emission, so it never spends the agent-feedback hint's
        // once-per-run latch.
        crate::print_advisory_note(zero_effect::commit_note(
            code,
            self.query_ctx.source,
            self.txn_ledger,
        ));
        self.settle_txn(&result, TxnBook::close);
        code
    }

    /// `.rollback` — the discard was asked for, so no summary (ADR-0402
    /// Decision 4). The ADR-0199 bookkeeping drops the whole block with it:
    /// from its `.begin` to this `.rollback`, delimiters included, none of
    /// those statements is durable.
    fn rollback(&mut self, at: Option<Position>) -> i32 {
        let result = self.conn.rollback();
        let code = report(&result);
        self.settle_txn(&result, |book| book.discard_through(at));
        code
    }

    /// The one transition a transaction command's outcome drives, read
    /// from the command's typed result: on success the ADR-0402 ledger
    /// resets and `apply` drives the ADR-0199 bookkeeping — `.begin` opens
    /// where the run saw it, `.commit` just closes, `.rollback` discards
    /// the block it closed and closes. A failed command leaves both alone:
    /// the transaction that is still open keeps its ledger and its
    /// recorded origin. Every statement folds into the ledger as it runs,
    /// so this reset is the only place a statement's effect leaves the
    /// ledger — no in-transaction guard duplicates it.
    fn settle_txn(&mut self, result: &relate::Result<()>, apply: impl FnOnce(&mut TxnBook)) {
        if result.is_ok() {
            self.txn_ledger = StatementEffect::None;
            apply(&mut self.txn_book);
        }
    }

    /// Run one statement and render it under the session's knobs (row cap,
    /// timeout, `.timer`), forwarding the bundle's fields so the dispatcher
    /// arm does not re-thread them. `at` is the batch statement's position
    /// (ADR-0199), absent for a single statement and in the shell.
    fn run_query(&mut self, query: &str, at: Option<Position>) -> i32 {
        // The one boundary where engine truth meets the session's
        // bookkeeping (ADR-0199): the book owns the partition arithmetic,
        // the engine owns whether a transaction is open.
        let progress = at.map(|at| self.txn_book.snapshot(at, self.conn.in_transaction()));
        let run = exec_query::exec_relate_query(
            &mut self.conn,
            query,
            &self.params,
            &self.formatter,
            RenderOpts {
                progress,
                ..self.render
            },
        );
        let code = run.code;
        // A proceeding run's note is an advisory: the one emission.
        crate::print_advisory_note(
            zero_effect::note_run(&mut self.txn_ledger, self.query_ctx.source, &run, at).as_deref(),
        );
        code
    }

    /// `.param` / `.params` (ADR-0944): set, list or clear the session's
    /// parameters. Every expression is evaluated before anything is
    /// merged, so a failure leaves the set exactly as it was.
    fn param(&mut self, args: &str) -> i32 {
        use crate::param_cmd::{evaluate_entries, parse, render, ParamCommand};
        let Some(command) = parse(args) else {
            return report_message(crate::param_cmd::USAGE);
        };
        match command {
            ParamCommand::List => println!("{}", render(&self.params)),
            ParamCommand::Clear => self.params.clear(),
            ParamCommand::Eval(evaluation) => {
                let timeout = self.render.timeout;
                match evaluate_entries(&mut self.conn, &self.params, &evaluation, timeout) {
                    Ok(entries) => self.params.extend(entries),
                    Err(message) => return report_message(&message),
                }
            }
        }
        0
    }

    /// `.info` (ADR-0165 Decision 4), forwarded with the bundle's fields so
    /// the dispatcher arm does not reach into `Exec`'s layout.
    fn info(&mut self) -> i32 {
        crate::dot_info::run_info(
            &mut self.conn,
            self.db_path,
            &self.params,
            &self.formatter,
            self.query_ctx.storage,
        )
    }
}

#[cfg(test)]
mod warn_open_transaction_tests {
    use super::*;
    use telemetry::QuerySource;

    /// The ADR-0164 open-transaction exit decision table. The warning text
    /// itself is pinned byte-for-byte by the e2e tests; here only the exit
    /// code matters (the stderr write is harmless in a unit test).
    #[test]
    fn warn_open_transaction_decision_table() {
        let db = relate::Database::open(":memory:").unwrap();
        let mut conn = db.connect_typed(relate::Namespace::Neo4j).unwrap();

        // No open transaction: the incoming code passes through in every mode.
        assert_eq!(warn_open_transaction(&conn, 0, QuerySource::Oneshot), 0);
        assert_eq!(warn_open_transaction(&conn, 0, QuerySource::Stdin), 0);
        assert_eq!(warn_open_transaction(&conn, 0, QuerySource::Repl), 0);

        conn.begin().unwrap();

        // Open transaction: batch paths force at least 1...
        assert_eq!(warn_open_transaction(&conn, 0, QuerySource::Oneshot), 1);
        assert_eq!(warn_open_transaction(&conn, 0, QuerySource::Stdin), 1);
        // ...interactive keeps the incoming code...
        assert_eq!(warn_open_transaction(&conn, 0, QuerySource::Repl), 0);
        // ...and a higher already-earned code is never lowered.
        assert_eq!(warn_open_transaction(&conn, 2, QuerySource::Oneshot), 2);
        assert_eq!(warn_open_transaction(&conn, 2, QuerySource::Stdin), 2);
        assert_eq!(warn_open_transaction(&conn, 2, QuerySource::Repl), 2);
    }
}

/// The interactive-handoff decision every import-run lifecycle shares
/// (ADR-0286) — moved here with the decision when the extension host
/// became its caller.
#[cfg(all(test, feature = "extensions"))]
mod opens_interactive_shell_tests {
    use super::opens_interactive_shell;

    #[test]
    fn explicit_db_never_opens_the_shell() {
        assert!(!opens_interactive_shell(Some("./graph"), true));
        assert!(!opens_interactive_shell(Some("./graph"), false));
        assert!(!opens_interactive_shell(Some(":memory:"), true));
    }

    #[test]
    fn omitted_db_opens_the_shell_only_on_a_tty_with_repl() {
        assert_eq!(opens_interactive_shell(None, true), cfg!(feature = "repl"));
        assert!(!opens_interactive_shell(None, false));
    }
}
