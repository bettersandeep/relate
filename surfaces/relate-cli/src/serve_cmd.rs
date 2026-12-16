//! `relate serve [--database PATH] [--load SOURCE] [--http PORT] [--mcp PORT|stdio] [--bolt PORT] [--read-only[=FRESHNESS]] [--auth USER:PASSWORD] [--concurrent-logical-workspace-limit SIZE] [--max-traversal-depth N] [--logical-graph-size-limit SIZE] [--durability-mode MODE]`
//! (ADR-0232): host Relate's network surfaces in-process on one open
//! store until SIGINT/SIGTERM.
//!
//! - `--http PORT` serves the HTTP Query API v2 statement endpoint
//!   (`surfaces/relate-http`), `--mcp PORT` the MCP server on its
//!   streamable-HTTP transport (`surfaces/relate-mcp`), `--bolt PORT`
//!   the Bolt server (`surfaces/relate-bolt`; LABS-298 — cheap since
//!   ADR-0233 removed bolt's async runtime). Each flag is compiled in with
//!   its Cargo feature; with no surface flag at all the command is a usage
//!   error — there is nothing to serve.
//! - `--mcp stdio` (LABS-381, ADR-0368) serves the MCP stdio transport in
//!   the foreground — newline-delimited JSON-RPC on the process's
//!   stdin/stdout, the way MCP hosts spawn a server — until the host
//!   closes stdin, then the store takes its final checkpoint and the
//!   process exits 0. The stdio transport is a foreground surface: it runs
//!   on the main thread after every listener surface is spawned, and
//!   stdin EOF (not SIGINT) is its shutdown. Stdio skips the auth story
//!   entirely (ADR-0232 §1 — the host spawned us, so there is no trust
//!   boundary): a `--mcp stdio` run with no listener surface and an
//!   explicit `--auth` is a usage error rather than an ignored flag.
//! - `--read-only[=FRESHNESS]` (ADR-0306, the ADR-0480 spelling) sets the
//!   open's access mode — the same opens as `relate query` (ADR-0136,
//!   ADR-0137): read-only takes no writer lease and never creates the
//!   store; `=live` (the former `--follow`) tails the WAL beside a
//!   writable open. Post-verb, the value attached only, and once-only; the
//!   banner names a non-writable mode, and the MCP surface hides
//!   `write_cypher` on a read-only handle.
//! - `--load SOURCE` (LABS-903, ADR-0500) is the two-axis store grammar's
//!   source half, resolved by the shared `crate::load` exactly as the
//!   query session resolves it: a `:memory:` target turns the source into
//!   the in-memory store (read-only by construction — the source is
//!   released after the load, no lock held, and a fetched copy is removed
//!   right after it), a path target is created from the source and opened
//!   normally. `--read-only` beside a durable `--load` target, and
//!   `--read-only=live` with any `--load`, are usage errors at parse time.
//! - `--logical-graph-size-limit SIZE` (ADR-0390, the ADR-0368 follow-up) caps the
//!   served store's live graph + index bytes — the query session's
//!   storage flag with its shared resolution (`--logical-graph-size-limit` >
//!   `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` > unlimited), applied to the serve open
//!   exactly as `relate query` applies it to its own. The memory-shape
//!   loadtest's bolt cases pass it (LABS-424).
//! - `--concurrent-logical-workspace-limit SIZE` (ADR-0452) is that same
//!   shape for the executing-query pool: a positive value turns admission
//!   on, unset leaves it off, and the resolution is the query session's
//!   (`--concurrent-logical-workspace-limit` >
//!   `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT` > off).
//! - `--max-traversal-depth N` (LABS-610, ADR-0466) is the served store's
//!   traversal-depth admission limit: an explicit `*1..N` / `{1,N}` hop
//!   bound above it fails the statement at admission. Values are 1 through
//!   10000; unset uses `RELATE_MAX_TRAVERSAL_DEPTH`, then 500. The
//!   resolution is the query session's.
//! - `--durability-mode MODE` (ADR-0470) is the served store's commit
//!   durability policy (ADR-0077): `full`, `everysecond`, or `snapshot`.
//!   Unset uses `RELATE_DURABILITY_MODE`, then `full`. The resolution
//!   is the query session's (`flags::durability_mode_from_env_checked`).
//! - Ports carry no defaults: the flag's value is the port. Every surface
//!   binds `--host` (default `127.0.0.1`, loopback only); a non-loopback
//!   host is deliberate plaintext exposure and gets a loud startup warning
//!   (ADR-0248). A taken port is a loud startup error before any banner
//!   prints.
//! - Both surfaces share one auth resolution (`relate_auth::resolve`:
//!   `--auth` > `RELATE_AUTH` > generated token) and enforce it
//!   identically — the RFC 7617 `Authorization: Basic` header on every
//!   request. The banner tells the token story once for the server. Auth
//!   is the last fallible setup step — after the open, the binds, and the
//!   Bolt identity read — so the generated token file is persisted only
//!   once every other setup step has succeeded.
//! - SIGINT/SIGTERM shut the server down: the accept loops stop with the
//!   process and a persistent, writable store takes its final checkpoint
//!   (the same `session::final_checkpoint` policy the query session applies).

#[cfg(feature = "surface")]
use std::net::TcpListener;
use std::sync::Arc;

use crate::serve_args::ServeCmd;

mod banner;
#[cfg(feature = "mcp")]
mod mcp;

#[cfg(feature = "surface")]
mod spawn;

use banner::{kind_banner_lines, non_loopback_warning};
#[cfg(feature = "mcp")]
use mcp::{McpOptions, McpRole};
#[cfg(feature = "bolt")]
use spawn::BoltSurface;
#[cfg(feature = "http")]
use spawn::HttpSurface;

/// True when `host` names a loopback interface — the shared
/// `relate-serve` predicate (parse-based; a `127.0.0.1.evil.com`
/// hostname must not pass), re-used by the container entrypoint so the two
/// loopback postures cannot drift.
use relate_serve::is_loopback_host;

/// Render `--host` beside a port — the surface startup lines (the
/// Neo4j-format `Bolt enabled on host:port.` / `HTTP enabled on
/// host:port.` of REL8-1762, and the MCP line's URL) and the discovery
/// document's `bolt_direct` endpoint: an IPv6 literal must be bracketed
/// (`http://::1:7474` is not a URL; `::1:7687` beside a port is
/// ambiguous; `[::1]:7687` reads), while a hostname or IPv4 renders
/// as-is. The bind itself takes the bare literal (`TcpListener::bind`),
/// so only the rendering brackets. The `:` test is the render rule, not
/// a shape sniff: a registered name never contains a colon, and a scoped
/// literal (`fe80::1%en0`) brackets too.
// Live only through a surface feature (the banner/discovery rendering is
// surface code); a serve-only build compiles no caller (LABS-638).
#[cfg(feature = "surface")]
fn url_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// The Bolt surface's HELLO `server` agent string (ADR-0293): the
/// `--bolt-identity` flag, else `RELATE_IDENTITY`, else the honest
/// `Relate/<version>` default — the same precedence as serve's auth
/// (flag > env > default). Pure on its inputs so the precedence is
/// unit-tested without touching the process environment.
#[cfg(feature = "bolt")]
fn resolve_bolt_identity(flag: Option<&str>, env: Option<&str>) -> String {
    flag.or(env)
        .map(str::to_string)
        .unwrap_or_else(relate_bolt::protocol::default_server_identity)
}

/// Bind a listener on `--host` for one surface, or report the bind failure
/// (EADDRINUSE and friends are loud startup errors, exit 1). On success the
/// **bound** port rides with the listener — for `port` 0 that is the
/// ephemeral port the OS assigned, so the banner never announces `:0`.
// Live only through a surface feature (every bind site is a surface's
// setup); a serve-only build binds nothing (LABS-638).
#[cfg(feature = "surface")]
fn bind(flag: &str, host: &str, port: u16) -> Result<(u16, TcpListener), i32> {
    match TcpListener::bind((host, port)) {
        Ok(listener) => {
            let bound = listener.local_addr().map_err(|e| {
                crate::print_error(format_args!(
                    "Error: serve {flag} {port}: cannot read the bound address: {e}"
                ));
                1
            })?;
            Ok((bound.port(), listener))
        }
        Err(e) => {
            crate::print_error(format_args!(
                "Error: serve {flag} {port}: cannot bind {host}:{port}: {e}"
            ));
            Err(1)
        }
    }
}

/// A bound surface's `host:port` endpoint: the bound port beside `--host`,
/// rendered the one way: the startup lines, the discovery document's
/// `bolt_direct` and the store's advertised address (ADR-0729) all read it.
#[cfg(feature = "surface")]
fn endpoint(host: &str, port: u16) -> String {
    format!("{}:{port}", url_host(host))
}

/// The `(bolt, http)` bound endpoints of this run, from each surface's bound
/// port — each `None` when that surface was not requested or this build
/// compiles none ([`endpoint`] per port), so setup reads each surface's endpoint once.
#[cfg(any(feature = "bolt", feature = "http"))]
fn bound_endpoints(
    host: &str,
    #[cfg(feature = "bolt")] bolt: Option<u16>,
    #[cfg(feature = "http")] http: Option<u16>,
) -> (Option<String>, Option<String>) {
    #[cfg(feature = "bolt")]
    let bolt = bolt.map(|port| endpoint(host, port));
    #[cfg(not(feature = "bolt"))]
    let bolt = None;
    #[cfg(feature = "http")]
    let http = http.map(|port| endpoint(host, port));
    #[cfg(not(feature = "http"))]
    let http = None;
    (bolt, http)
}

/// Unwrap a setup step or print its error and return the exit code: the one
/// shape every `serve` setup failure takes. Exit code 1 (a startup
/// failure); [`or_report_as`] is the same epilogue with a caller-chosen
/// code.
fn or_report<T>(result: Result<T, impl std::fmt::Display>) -> Result<T, i32> {
    or_report_as(1, result)
}

/// [`or_report`]'s epilogue with the exit code the failure carries — the
/// one print-and-return shape, parameterized (round 2, F-2-1): a usage-error
/// class failing through setup takes 2 here instead of hand-rolling a
/// second epilogue beside the one this module states once. Delegates to
/// [`or_report_with`], the one body.
fn or_report_as<T>(code: i32, result: Result<T, impl std::fmt::Display>) -> Result<T, i32> {
    or_report_with(result, |_| code)
}

/// [`or_report`]'s epilogue with the exit code taken from the error itself
/// (round 4, F-3-3): a resolution whose error classes split across codes —
/// [`crate::load::resolve`]'s usage-2 vs runtime-1 — keeps the module's
/// one print-and-return shape instead of a bespoke `.map_err` beside it.
/// The one body both fixed-code forms delegate to.
fn or_report_with<T, E: std::fmt::Display>(
    result: Result<T, E>,
    code: impl FnOnce(&E) -> i32,
) -> Result<T, i32> {
    result.map_err(|e| {
        crate::print_error(format_args!("Error: {e}"));
        code(&e)
    })
}

/// The serve [`setup`] prepared, and everything [`run`] needs for it: the
/// kind-invariant fields — the opened store and its banner — hoisted into
/// the struct, the kind carried in [`ReadyKind`] beside the fields only
/// one kind reads (round 2, F-2-5, so `banner` is plain field access and
/// no pass-through match re-states the shared fields per variant).
struct Ready {
    /// The opened store.
    db: Arc<relate::Database>,
    /// The banner lines, for run's one pre-dispatch print. On a Listening
    /// run the assembled listener prologue: the ADR-0248 host warning
    /// fronts the Vec — listener-prologue content, assembled in
    /// [`setup`] where the listeners bind — then the ADR-0306 §5
    /// access-mode line, then the auth lines, then the ADR-0333
    /// unlimited-cap warning when it fires (also [`setup`]'s, so run
    /// never re-derives a prologue input). A stdio-only run binds no
    /// listener, so its banner is the access-mode line alone and carries
    /// no warning (round 3, F-1-3).
    banner: Vec<String>,
    kind: ReadyKind,
}

/// The kind of serve [`setup`] prepared — the per-kind story beside
/// [`Ready`]'s shared fields. The stdio-only kind carries its pre-validated
/// [`relate_mcp::McpServer`] alone: no listener surface exists, so no auth or
/// listener admission bundle does. The Listening kind holds the resolved auth,
/// HTTP/Bolt admission limits, and bound surfaces (each `None` when not
/// requested). The bare-`serve` bundle is the recorded exception (LABS-638):
/// no surface flag even parses there — `parse_serve_args` rejects every
/// invocation with nothing-to-serve — so no serve-only run ever reaches this
/// kind.
enum ReadyKind {
    /// A `--mcp stdio` serve with no listener surface
    /// ([`ServeCmd::is_stdio_only`]): the whole run is the foreground
    /// stdio transport — stdin EOF, not a signal, is the lifecycle — and
    /// the listener prologue (auth and the unlimited-cap warning) does not
    /// exist for it. The stdio server is built and validated in [`setup`].
    #[cfg(feature = "mcp")]
    StdioOnly(Box<relate_mcp::McpServer>),
    /// A serve with at least one listener surface bound. The auth and
    /// admission configs compile only beside the surfaces that read them
    /// (LABS-638) — the bare `serve` bundle typechecks the variant fieldless
    /// and never constructs it at runtime anyway: its parse rejects every
    /// invocation with nothing-to-serve.
    Listening {
        #[cfg(any(feature = "http", feature = "bolt"))]
        auth: relate_auth::AuthConfig,
        /// The resolved connection cap, WebSocket session cap, and
        /// header/body admission deadlines (ADR-0333, ADR-0451, ADR-0459),
        /// carried to the HTTP and Bolt listener spawners (MCP's server is
        /// already constructed in [`setup`]).
        #[cfg(any(feature = "http", feature = "bolt"))]
        admission: Box<Admission>,
        /// The resolved HTTP managed-transaction limits (ADR-0435 §4),
        /// carried from the pre-auth resolution in [`setup`] to the HTTP
        /// surface's spawn, where the registry is constructed from them.
        #[cfg(feature = "http")]
        tx_limits: relate_http::TxLimits,
        #[cfg(feature = "http")]
        http: Option<HttpSurface>,
        /// The MCP role (round 1, F-1-5): absent, a bound listener, or the
        /// foreground stdio transport — one typed three-state value, so
        /// run's arm dispatches on the role and never reaches back into
        /// `cmd` for the serve shape.
        #[cfg(feature = "mcp")]
        mcp: McpRole,
        #[cfg(feature = "bolt")]
        bolt: Option<BoltSurface>,
    },
}

/// The resolved admission limits the listener spawners share: the
/// process-wide connection cap (ADR-0333), the opt-in WebSocket session cap
/// (ADR-0459), and the absolute header and body admission deadlines of the
/// HTTP-based listeners (ADR-0451). One value keeps the spawners' argument
/// lists small and makes "the cap every listener gets" and "the deadlines
/// every HTTP listener gets" travel together. Origin allowlists are command
/// policy, not admission limits: their spawners receive the parsed
/// `ServeCmd` values directly (`--origin` for HTTP, `--ws-allow-origin` for
/// Bolt).
struct Admission {
    connection_cap: Arc<relate_serve::ConnectionCap>,
    /// The opt-in WebSocket session cap (ADR-0459); `0` leaves WebSocket
    /// sessions uncapped beyond [`Self::connection_cap`]. Bolt-only, so the
    /// field compiles with the bolt surface.
    #[cfg(feature = "bolt")]
    ws_max_connections: usize,
    #[cfg(any(feature = "http", feature = "mcp"))]
    header_deadline: std::time::Duration,
    #[cfg(any(feature = "http", feature = "mcp"))]
    body_deadline: std::time::Duration,
    /// The statement deadline policy every surface enforces (ADR-0692).
    #[cfg_attr(not(feature = "surface"), allow(dead_code))]
    statement_timeout: relate::TimeoutPolicy,
}

/// The MCP result cap (ADR-0880) through the flag → environment → default
/// ladder; `0` is unlimited, so a lifted bound is an explicit operator act.
#[cfg(feature = "mcp")]
pub(crate) fn resolve_result_cap(cmd: &ServeCmd) -> Result<relate_mcp::ResultCap, String> {
    relate_mcp::ResultCap::resolve(cmd.max_rows, cmd.max_output_bytes)
}

impl Admission {
    /// Resolve every admission limit as one step, before auth: a malformed
    /// `RELATE_MAX_CONNECTIONS`, `RELATE_WS_MAX_CONNECTIONS`,
    /// `RELATE_HEADER_DEADLINE_SECS`, or `RELATE_BODY_DEADLINE_SECS`
    /// fails startup before the generated-token path persists anything. The
    /// single constructor makes "resolved together" structural; [`setup`]
    /// cannot resolve one and forget the other.
    fn resolve(cmd: &ServeCmd) -> Result<Self, i32> {
        // `--max-connections`, else `RELATE_MAX_CONNECTIONS`, else the
        // process-wide default (ADR-0451) — the ladder itself lives in
        // `relate_serve::resolve_connection_cap`.
        let max = or_report(relate_serve::resolve_connection_cap(cmd.max_connections))?;
        Ok(Self {
            connection_cap: Arc::new(relate_serve::ConnectionCap::new(max)),
            // `--ws-max-connections`, else `RELATE_WS_MAX_CONNECTIONS`,
            // else unlimited (ADR-0459).
            #[cfg(feature = "bolt")]
            ws_max_connections: or_report(relate_serve::resolve_ws_connection_cap(
                cmd.ws_max_connections,
            ))?,
            #[cfg(any(feature = "http", feature = "mcp"))]
            header_deadline: or_report(relate_serve::resolve_header_deadline(
                cmd.header_deadline_secs,
            ))?,
            #[cfg(any(feature = "http", feature = "mcp"))]
            body_deadline: or_report(relate_serve::resolve_body_deadline(cmd.body_deadline_secs))?,
            // `--query-timeout-secs` / `--query-timeout-max-secs`, else the
            // environment, else 30 s with no ceiling (ADR-0692).
            statement_timeout: relate::TimeoutPolicy::from_secs(
                or_report(relate_serve::resolve_query_timeout_secs(
                    cmd.query_timeout_secs,
                    relate::DEFAULT_STATEMENT_TIMEOUT_SECS,
                ))?,
                or_report(relate_serve::resolve_query_timeout_max_secs(
                    cmd.query_timeout_max_secs,
                ))?,
            ),
        })
    }
}

/// The served store's `OpenOptions`, built as one fallible step
/// (ADR-0306 §2, ADR-0390, ADR-0452, ADR-0463, LABS-610, LABS-680,
/// ADR-0470): the parsed access mode — the same opens as `relate
/// query` (ADR-0136, ADR-0137) — plus every storage knob the command
/// carries, each resolved
/// through its one canonical `flags::*_from_env_checked` helper so serve
/// and the query session cannot drift on the same store. A bad value
/// (flag or env) fails through setup's own `Err(code)` contract (exit 2,
/// the query path's usage-error code, via `or_report_as`), so the serve
/// run's telemetry flush still runs — never a bare `process::exit` inside
/// setup. One constructor keeps "resolved together" structural: [`setup`]
/// cannot resolve one knob and forget another, and the tests assert the
/// built options directly.
fn store_options(cmd: &ServeCmd) -> Result<relate::OpenOptions, i32> {
    let mut options = relate::OpenOptions::with_mode(cmd.access);
    // The six env-backed knobs resolve together through the one owner
    // (`flags::env::resolve_open_knobs`), so serve and the query session cannot
    // drift on the same store: `--…` over `RELATE_…` over the engine
    // default/off, a bad value (flag or env) a usage error here (exit 2,
    // via `or_report_as`) rather than a failed open. The storage flags the
    // memory-shape loadtest's bolt cases (LABS-424) and the Jepsen matrix
    // (LABS-653) pass ride the same ladder.
    let knobs = or_report_as(
        2,
        crate::flags::env::resolve_open_knobs(&crate::flags::env::OpenKnobFlags {
            logical_graph_size_limit: cmd.logical_graph_size_limit,
            expression_memory_limit: cmd.expression_memory_limit,
            concurrent_logical_workspace_limit: cmd.concurrent_logical_workspace_limit,
            max_traversal_depth: cmd.max_traversal_depth,
            safe: cmd.safe,
            durability_mode: cmd.durability_mode,
        }),
    )?;
    knobs.apply(&mut options);
    // ADR-0703: the experimental store's opt-in — the serve open's one
    // flag-set field (the arm exists only in feature builds).
    options.vortex_store = cmd.vortex_store;
    // ADR-0719: the typed preview opt-in — the validated `--preview`
    // list onto the one open the served surfaces share, unioned there
    // with the variable and the store's `relate.yaml` declaration. An
    // absent flag is the empty set, which adds nothing to that union.
    options.preview = cmd.preview;
    Ok(options)
}

/// The fallible prologue of [`run`], one `?` per step: every failure has
/// already printed its message and carries the process exit code. The
/// steps run in the order that keeps the side-effectful steps last: the
/// store and admission knobs resolve, the listeners bind and the Bolt
/// identity resolves (side-effect-free, before the load), the `--load`
/// source resolves (a fetch or clone is side-effectful, but every
/// refusal — a bad value, safe mode, an existing durable target —
/// precedes its I/O, and so does the bind), and the store opens before
/// auth — because the
/// generated-token path persists `<store>.auth-token` (creating its
/// parent directory), a malformed knob, a failed bind, a taken port, a
/// failed load, a failed open, or a
/// malformed identity must fail first and leave no token file (or
/// downloaded source, or created target store) behind.
/// The result is the serve kind ([`Ready`]): a stdio-only run stops after
/// the open — no listener surface exists, so no bind or auth story does —
/// and a Listening run carries the resolved listener prologue.
fn setup(cmd: &ServeCmd) -> Result<Ready, i32> {
    let mut options = store_options(cmd)?;
    // The admission limits (ADR-0333, ADR-0451) resolve beside the store
    // options, before the open: they do not depend on the store, so a
    // malformed cap or deadline variable fails before the store is opened
    // (or created). One fallible step whose `or_report` epilogue prints the
    // resolution's own `Error: ...` and exits 1, so the failure is loud for
    // every run kind — never silently ignored by `--mcp stdio` — and it
    // runs before auth, so the generated-token path cannot persist
    // anything first. The deadline is resolved whenever a surface with
    // HTTP-style headers is compiled, not only when this run binds one:
    // the environment spelling is a startup contract in those builds, and
    // a valid value is simply unused by a bolt-only run.
    let admission = Admission::resolve(cmd)?;
    #[cfg(feature = "mcp")]
    let result_cap = or_report(resolve_result_cap(cmd))?;
    // Bind every listener before printing anything — before auth resolves,
    // and before the `--load` side effects below: a taken port fails
    // loudly instead of surfacing after a "listening" banner, leaves no
    // token file behind, and fails before a fetched source or a created
    // target store exists (a leftover created target would poison the
    // retry with the exists refusal). A stdio-only run binds nothing —
    // its listener flags are a parse-time usage error — so these blocks
    // are all no-ops for it.
    #[cfg(feature = "http")]
    let http = cmd
        .http_port
        .map(|port| bind("--http", &cmd.host, port))
        .transpose()?;
    // The MCP role composes where cmd.mcp folds (round 7, F-7-1; round 1,
    // F-1-5): the stdio transport binds nothing and is the mixed run's
    // foreground half, so it is a role of its own — carried in
    // [`ReadyKind::Listening`] as the typed [`McpRole`], never an
    // `Option<McpSurface>` plus a separate bool.
    #[cfg(feature = "mcp")]
    let mcp_bound = cmd.mcp.map(|mode| mcp::bind(mode, &cmd.host)).transpose()?;
    #[cfg(feature = "bolt")]
    let bolt = cmd
        .bolt_port
        .map(|port| bind("--bolt", &cmd.host, port))
        .transpose()?;
    // ADR-0293: the HELLO identity resolves at startup when bolt serves —
    // flag, then env, then the honest default — and folds into the bound
    // bolt surface ([`BoltSurface`]): one value, so [`spawn_bolt`]
    // destructures the listener and the identity together (round 6,
    // F-6-8). The env
    // fallback is the shared loud read (relate_auth::env_string): a
    // non-UTF-8 RELATE_IDENTITY is malformed input (startup error),
    // never a silent fall-through to the default. This is a fallible step,
    // so it runs before auth: it reads only the flag and the process
    // environment and adds no banner line, and it must not be able to
    // abort startup after the generated-token path has persisted the
    // token file.
    #[cfg(feature = "bolt")]
    let bolt = match bolt {
        Some((port, listener)) => Some(BoltSurface {
            port,
            listener,
            identity: resolve_bolt_identity(
                cmd.bolt_identity.as_deref(),
                or_report(relate_auth::env_string("RELATE_IDENTITY"))?.as_deref(),
            ),
        }),
        None => None,
    };
    // ADR-0729: the store advertises the bound endpoint of the serving
    // surface — Bolt, else HTTP — composed from the bound port `bind`
    // already read and the `--host` the discovery document's `bolt_direct`
    // also renders. MCP is an agent transport, not a Desktop/Browser
    // connection target, so it never advertises. Resolved here, beside the
    // binds and before the `--load` side effects, so it cannot fail late.
    #[cfg(any(feature = "bolt", feature = "http"))]
    let (bolt_endpoint, http_endpoint) = bound_endpoints(
        &cmd.host,
        #[cfg(feature = "bolt")]
        bolt.as_ref().map(|surface| surface.port),
        #[cfg(feature = "http")]
        http.as_ref().map(|(port, _)| *port),
    );
    #[cfg(any(feature = "bolt", feature = "http"))]
    {
        options.advertised_address = bolt_endpoint.clone().or(http_endpoint);
    }
    #[cfg(feature = "mcp")]
    if cmd.tools.is_some() {
        mcp::preflight_tools_flag(cmd, &options)?;
    }
    // LABS-903 (ADR-0500), ADR-0163, ADR-0834: the open plan the query
    // session rides (`crate::load::resolve`): the remote-URL target
    // refusal, then `--snapshot-format` onto the one open the served
    // surfaces share — a built-in codec, or a folder codec extension (the
    // one a codec format names, else the one a folder store's sidecar
    // records) whose child the served store keeps for its life — then
    // `--load SOURCE` into the store this run opens: the memory turn-into
    // for a `:memory:` target (a fetched copy is released after the load,
    // so nothing is kept), a created-and-cloned store for a path target,
    // opened normally. The load's announcements print inside the
    // resolution; its errors keep their own exits through setup's
    // `Err(code)` contract (usage 2, runtime 1) — the module's one
    // print-and-return epilogue in its code-from-error form. A
    // durable-target load creates the store with the run's codec (R-M2),
    // so the created store and the open agree. It runs after the
    // admission limits and the binds, so a malformed knob or a taken port
    // refuses before any codec child starts, any fetch, or any
    // target-store creation.
    let store_path = or_report_with(
        crate::load::resolve(
            &cmd.database,
            cmd.load.as_deref(),
            cmd.snapshot_format.clone(),
            &mut options,
        ),
        |e| e.code(),
    )?;
    // Declared before `db` so any post-open refusal drops `db` first (releasing
    // file locks) and then rolls back a durable `--load` target automatically.
    let mut created_target = crate::load::CreatedTarget::arm(&cmd.database, cmd.load.is_some());
    let db = relate::Database::open_with(&store_path, options).map_err(|e| {
        crate::print_error(format_args!("Error: Failed to open Relate: {e}"));
        1
    })?;
    // The turn-into released the source at the open — a fetched scratch
    // copy is unreferenced the moment the open returns, so it is removed
    // then instead of at exit. The rule is `load`'s one statement, keyed
    // on the access this run opened with — the same key the query
    // session's post-open site uses.
    crate::load::release_source_after_open(cmd.access);
    #[cfg(feature = "mcp")]
    let mcp_options = McpOptions {
        result_cap,
        ontology_tools: mcp::resolve_tools_mode(db.preview_features(), cmd.tools)?,
    };
    // A stdio-only serve ([`ServeCmd::is_stdio_only`], the parse's
    // stdio-only fact) has no listener surface, so the rest of the listener
    // prologue — the auth story, and with it the token-file side effect —
    // does not exist for it (LABS-381, ADR-0368); the binds above were its
    // no-ops. The early return sits directly after the open (round 2,
    // F-2-6): the doc's "a stdio-only run stops at the open" is the code's
    // shape, not a fast path that arrives after no-op setup steps. Its
    // banner is the ADR-0306 §5 access-mode line alone; run's StdioOnly
    // arm takes it from here.
    #[cfg(feature = "mcp")]
    if cmd.is_stdio_only() {
        // The stdio-only banner is the kind-invariant lines alone (round
        // 3, F-1-3): nothing binds, so no host warning and no listener
        // prologue exist for this kind.
        let banner = kind_banner_lines(db.vortex_store_attached(), cmd.access);
        let db = Arc::new(db);
        let server = Box::new(mcp::build_stdio_server(&db, &admission, mcp_options)?);
        created_target.disarm();
        return Ok(Ready {
            db,
            banner,
            kind: ReadyKind::StdioOnly(server),
        });
    }
    // The HTTP surface's spawn input is one composed value (round 6,
    // F-6-2): beside its bound pair it carries the discovery document's
    // `bolt_direct` endpoint, composed HERE in setup — where both
    // surfaces have bound — from the BOUND bolt port, never the requested
    // `--bolt` value, which is ephemeral-shaped: advertising
    // `bolt://host:0` would point tooling nowhere. `None` advertises no
    // bolt endpoint: this run bound no bolt surface, or this build
    // compiles none.
    #[cfg(feature = "http")]
    let http = http.map(|(port, listener)| HttpSurface {
        port,
        listener,
        #[cfg(feature = "bolt")]
        bolt_direct: bolt_endpoint.map(|endpoint| format!("bolt://{endpoint}")),
        #[cfg(not(feature = "bolt"))]
        bolt_direct: None,
    });
    // The HTTP managed-transaction limits (ADR-0435 §4) resolve beside the
    // connection cap, before auth: a malformed
    // RELATE_TX_IDLE_TIMEOUT_SECS or RELATE_MAX_OPEN_TRANSACTIONS
    // — or an idle timeout the reply cannot render as a deadline, refused
    // by the limits' validating constructor — must fail startup before the
    // generated-token path persists anything.
    //
    // They resolve whenever the `http` feature is compiled, not only when
    // `--http` is requested. The flags themselves are rejected at the parse
    // when no HTTP surface is served (the one unbound-surface flag policy,
    // `serve_args::unbound::reject`), but the environment
    // variables are still resolved for every run: a malformed
    // RELATE_TX_IDLE_TIMEOUT_SECS must fail startup in an http-built
    // binary regardless of which surface this run bound, and a valid value
    // simply yields limits the registry never reads. The unguarded-registry
    // warning below stays keyed on the HTTP surface actually running,
    // because a registry that is never built has nothing to warn about.
    #[cfg(feature = "http")]
    let tx_limits = or_report(relate_http::resolve_tx_limits(
        cmd.tx_idle_timeout_secs,
        cmd.max_open_transactions,
    ))?;
    // One auth resolution for every LISTENER surface (ADR-0232 §1), the
    // last fallible setup step: the generated-token path persists the
    // token file, so it must not run while the open, a bind, the identity
    // read, or the connection-cap resolution could still abort startup
    // (the same ordering as `relate-mcp`'s open). A malformed
    // flag/env value or token file is a loud startup error, never a
    // silent fallback.
    let env = or_report(relate_auth::env_credential())?;
    let (auth, auth_banner) = or_report(relate_auth::resolve(
        cmd.auth.as_deref(),
        env.as_deref(),
        &cmd.database,
    ))?;
    // The config half is read only by the listener spawners; without a
    // compiled surface it is discarded at the source (the banner half
    // still assembles) — compile-only either way, since a serve-only
    // parse rejects every invocation before setup runs (LABS-638).
    #[cfg(not(feature = "surface"))]
    let _ = auth;
    // The banner assembles in render order (round 6, F-6-4): the ADR-0248
    // plaintext-posture warning first — listener-prologue content (round
    // 3, F-1-3), pushed here where the listeners have bound, so a
    // stdio-only run, which binds nothing, never warns about exposing
    // surfaces — then the ADR-0306 §5 access-mode line, then the ADR-0703
    // vortex-store note when a store attached, then the auth
    // lines, then the ADR-0333 unlimited-cap warning when it fires
    // (round 4, F-4-1/F-4-3), appended here where the cap is resolved, so
    // run's one banner print carries the whole prologue and never
    // re-derives a prologue input.
    // The bind posture, computed once: both loopback-keyed warnings read
    // these two locals instead of re-deriving the predicate or the
    // description beside their own message.
    let bind_loopback = is_loopback_host(&cmd.host);
    let bind_description = format!("--host {}", cmd.host);
    let mut banner = Vec::new();
    banner.extend(non_loopback_warning(bind_loopback, &bind_description));
    // The kind-invariant lines (access mode, the ADR-0703 vortex-store
    // note) share the stdio-only return's one home.
    banner.extend(kind_banner_lines(db.vortex_store_attached(), cmd.access));
    banner.extend(auth_banner);
    banner.extend(relate_serve::unlimited_cap_warning(
        admission.connection_cap.max(),
        bind_loopback,
        &bind_description,
    ));
    // ADR-0435 §4: the managed-transaction warning fires only when BOTH
    // protections are off on a non-loopback bind.
    // Only an HTTP-enabled serve owns a transaction registry — a
    // bolt-only serve must not warn about protections for one it will
    // never build.
    // The guard reads the composed bound-surface fact (the `Option` handed
    // to the spawner), not `cmd.http_port` re-derived: this run builds a
    // registry exactly when an HTTP surface actually bound.
    #[cfg(feature = "http")]
    banner.extend(http.as_ref().and_then(|_| {
        relate_http::unguarded_tx_registry_warning(&tx_limits, bind_loopback, &bind_description)
    }));
    let db = Arc::new(db);
    // Construct the MCP server in setup (after auth resolved, with admission
    // deadlines and `--tools` already validated above) so every config check
    // finishes before any surface spawns.
    #[cfg(feature = "mcp")]
    let mcp = mcp::role(mcp_bound, &db, &cmd.host, &auth, &admission, mcp_options)?;
    created_target.disarm();
    Ok(Ready {
        db,
        banner,
        kind: ReadyKind::Listening {
            #[cfg(any(feature = "http", feature = "bolt"))]
            auth,
            #[cfg(any(feature = "http", feature = "bolt"))]
            admission: Box::new(admission),
            #[cfg(feature = "http")]
            tx_limits,
            #[cfg(feature = "http")]
            http,
            #[cfg(feature = "mcp")]
            mcp,
            #[cfg(feature = "bolt")]
            bolt,
        },
    })
}

/// Run `serve`: open the store, bind every requested surface, resolve auth
/// once, spawn the surfaces, then block until SIGINT/SIGTERM and shut down
/// with the shared final-checkpoint policy. Returns the process exit code.
pub(crate) fn run(cmd: ServeCmd) -> i32 {
    // REL8-2067: before the store opens, so every large query buffer of the
    // served process is an mmap allocation that goes back to the OS on free.
    if let Err(refusal) = relate_serve::allocator::pin_mmap_threshold() {
        crate::print_notice(format_args!("relate serve: {refusal}"));
    }
    // REL8-1884: arm the shutdown watcher BEFORE setup binds anything —
    // every port a client can observe accepting is then already covered
    // by a live handler, and a Ctrl-C during startup (open, binds, auth)
    // is captured and delivered at the wait after the spawners instead
    // of killing the process by default disposition with no clean
    // shutdown and no final checkpoint.
    //
    // The arming predicate is the WAITING fact, not the network fact
    // (round-4 blocker): a run whose continuation is the foreground
    // stdio transport — stdio-only OR mixed (a listener beside
    // `--mcp stdio`) — returns into stdio before the wait and never
    // consumes the watcher, and signal-hook never restores the default
    // disposition once an action is registered: an armed mixed run would
    // swallow SIGINT/SIGTERM for its whole lifetime — immune to Ctrl-C
    // and `docker stop`, worse than the default kill. Both stdio shapes
    // keep the default disposition their stdin-EOF lifecycle already
    // claims (ADR-0368); the guarantee covers exactly the runs that
    // reach the wait.
    #[cfg(feature = "mcp")]
    let foreground_stdio = cmd.is_mcp_stdio();
    #[cfg(not(feature = "mcp"))]
    let foreground_stdio = false;
    let mut shutdown = if foreground_stdio {
        None
    } else {
        match relate_serve::signal::install_or_report("Error: serve") {
            Ok(signals) => Some(signals),
            Err(line) => {
                // The ADR-0238 policy: a server that cannot watch for its
                // shutdown signal must not run unwatched — a startup
                // failure (exit 1) through run's own return, so the
                // telemetry flush still runs.
                crate::print_error(line);
                return 1;
            }
        }
    };
    let ready = match setup(&cmd) {
        Ok(ready) => ready,
        Err(code) => return code,
    };

    // The banner [`setup`] assembled — its content and render order are
    // the assembly's to state ([`Ready::banner`]'s field doc), not this
    // print's. One print for both serve kinds; all of it to stderr so
    // stdout stays free of banners.
    let Ready { db, banner, kind } = ready;
    for line in &banner {
        crate::print_error(line);
    }
    let storage = crate::telemetry::StorageKind::for_uri(&cmd.database);
    match kind {
        // The stdio-only kind — the old fast path, now the type's own: no
        // listener surface bound, so stdin EOF, not a signal, is the whole
        // lifecycle (LABS-381, ADR-0368).
        #[cfg(feature = "mcp")]
        ReadyKind::StdioOnly(server) => run_mcp_stdio(storage, &server),
        ReadyKind::Listening {
            #[cfg(any(feature = "http", feature = "bolt"))]
            auth,
            #[cfg(any(feature = "http", feature = "bolt"))]
            admission,
            #[cfg(feature = "http")]
            tx_limits,
            #[cfg(feature = "http")]
            http,
            #[cfg(feature = "mcp")]
            mcp,
            #[cfg(feature = "bolt")]
            bolt,
        } => {
            // The spawners take their bound surface as the one value
            // [`setup`] composed (round 6, F-6-2, F-6-8): no port
            // extraction and no cfg-shadow in this dispatch.
            #[cfg(feature = "http")]
            if let Some(surface) = http {
                spawn::spawn_http(
                    &db,
                    surface,
                    &auth,
                    cmd.host.as_str(),
                    &cmd.origins,
                    &admission,
                    tx_limits,
                );
            }
            #[cfg(feature = "bolt")]
            if let Some(surface) = bolt {
                spawn::spawn_bolt(
                    &db,
                    surface,
                    &auth,
                    cmd.host.as_str(),
                    &cmd.ws_allow_origins,
                    &admission,
                );
            }
            // The MCP role decides the continuation in place (round 1,
            // F-1-5): a bound listener spawns here; the foreground stdio
            // transport IS the main-thread continuation, so it returns. The
            // typed role makes the two mutually exclusive, so no
            // `Some(listener)` + stdio state exists to run both. A mixed
            // run (LABS-381, ADR-0368) has spawned its listeners above and
            // now serves stdio until the host closes stdin — stdin EOF, not
            // a signal, is its shutdown. A stdio-only run never reached this
            // arm.
            #[cfg(feature = "mcp")]
            match mcp {
                McpRole::Absent => {}
                McpRole::Listener(surface) => spawn::spawn_mcp(*surface, cmd.host.as_str()),
                McpRole::StdioForeground(server) => {
                    return run_mcp_stdio(storage, &server);
                }
            }

            // The workspace's one shutdown-signal wait (ADR-0233,
            // ADR-0238), on the watcher [`run`] armed before setup
            // (REL8-1884): the main thread owns the shutdown, so the
            // final checkpoint runs off the signal context, and a signal
            // captured mid-startup is delivered here — never by default
            // disposition.
            shutdown
                .take()
                .expect("a run that reaches the wait armed the watcher before setup")
                .wait();
            crate::print_error("serve: shutting down");
            crate::session::final_checkpoint(&db, storage, 0)
        }
    }
}

/// Run the pre-validated MCP stdio server in the foreground (LABS-381,
/// ADR-0368): serves stdin/stdout until the host closes stdin, then takes the
/// store's final checkpoint and returns the transport's exit code.
#[cfg(feature = "mcp")]
fn run_mcp_stdio(storage: crate::telemetry::StorageKind, server: &relate_mcp::McpServer) -> i32 {
    crate::print_error("serve: MCP (stdio) serving on stdin/stdout (auth: none)");
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let code = match relate_mcp::serve_stdio(server, stdin.lock(), stdout.lock()) {
        Ok(()) => {
            crate::print_error("serve: stdin closed, shutting down");
            0
        }
        Err(e) => {
            crate::print_error(format_args!(
                "Error: serve: MCP stdio transport failed: {e}"
            ));
            1
        }
    };
    crate::session::final_checkpoint(server.database(), storage, code)
}

// serve_cmd's unit tests live in `tests.rs` (the skill_cmd dir-module
// pattern) so this file stays under the repo's 1k-line budget.
#[cfg(test)]
mod tests;
