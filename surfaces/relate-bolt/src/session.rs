//! One Bolt session (ADR-0233): explicit session and open-state machines
//! governing the pre-HELLO auth gate (ADR-0126), rejected-HELLO state
//! (ADR-0313), 5.x AUTHENTICATION gate (ADR-0484), RESET priority (ADR-0317),
//! failed state (ADR-0110), protocol breaches (ADR-0314), and RUN/PULL/DISCARD.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use relate::{Connection, Value};

use crate::dialect::Dialect;
use crate::failures::{
    send_engine_failure, send_failure_with_code, send_ignored, workspace_refusal, CodeFailure,
    FAILED_HELLO_DELAY_MS,
};
use crate::fields::{
    bolt_agent_is_string_map, db_name, extra_str, illegal_value_for_field, patch_names,
    ConsumeRequest, NotificationConfig,
};
use crate::keepalive::with_keep_alive;
use crate::packstream::{DecodeLimit, Pack};
use crate::patches::BoltPatches;
use crate::protocol::{ConnConfig, QueryOutcome};
use crate::requests::{breach_text, Message, Refused};
use crate::results::OpenResults;
use crate::summary::{self, send_success};
use crate::value_codec::{MdbPackError, ValueCodec};
use crate::version::BoltVersion;
use session_batch::BatchPipeline;
use session_extra::TxSettings;
use session_pages::Consume;
use session_phase::{
    InitialGate, OpenPhase, OverBudgetDecision, RequestDecision, SessionPhase, UndecodableDecision,
};
use session_stream::AutoCommitResult;

/// The FAILURE message of a HELLO without a string `user_agent` (ADR-0313),
/// Neo4j's text.
pub(crate) const USER_AGENT_REQUIRED: &str =
    "Illegal value for field \"user_agent\": Expected value to be non-null";

/// The FAILURE message of a 5.x HELLO whose `bolt_agent` is not a map of
/// string keys and string values (ADR-0484 decision 3), Neo4j's text.
pub(crate) const BOLT_AGENT_REQUIRED: &str =
    "Illegal value for field \"bolt_agent\": Must be a map with string keys and string values.";

const HELLO_UNAUTHORIZED: &str = "authentication failed";

/// The FAILURE message of a LOGON that does not authenticate (ADR-0484
/// decision 4).
pub(crate) const LOGON_UNAUTHORIZED: &str =
    "The client is unauthorized due to authentication failure.";

/// Whether the session continues after a batch.
pub(crate) enum Flow {
    Continue(Session),
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Continue,
    Close,
}

enum StepOutcome {
    Continue(SessionState),
    Close(SessionState),
    Fatal {
        state: SessionState,
        error: Box<dyn std::error::Error + Send + Sync>,
    },
    Lost {
        error: Box<dyn std::error::Error + Send + Sync>,
    },
}

fn step_result(state: SessionState, res: std::io::Result<Step>) -> StepOutcome {
    match res {
        Ok(Step::Continue) => StepOutcome::Continue(state),
        Ok(Step::Close) => StepOutcome::Close(state),
        Err(error) => StepOutcome::Fatal {
            state,
            error: error.into(),
        },
    }
}

/// Typed outcome of the HELLO/LOGON credential check.
enum AuthVerdict {
    Verified,
    Rejected,
}

/// Typed reason an [`OpenState`] does not directly hold `&mut Connection`:
/// an active streamed result's worker owns it until reclaimed.
#[derive(Debug)]
struct ActiveStreamHoldsConn;

/// Phase-specific state of an open Bolt session. Every variant owns exactly one
/// engine [`Connection`] (either directly or inside an active stream worker).
enum OpenState {
    Ready {
        conn: Box<Connection>,
    },
    Streaming {
        stream: Box<AutoCommitResult>,
    },
    InTx {
        conn: Box<Connection>,
        tx: TxSettings,
        results: OpenResults,
    },
    Failed {
        conn: Box<Connection>,
    },
}

impl OpenState {
    fn phase(&self) -> OpenPhase {
        match self {
            Self::Ready { .. } => OpenPhase::Ready,
            Self::Streaming { .. } => OpenPhase::Streaming,
            Self::InTx { results, .. } => OpenPhase::InTx {
                has_results: !results.is_empty(),
            },
            Self::Failed { .. } => OpenPhase::Failed,
        }
    }

    fn into_conn(self) -> Box<Connection> {
        match self {
            Self::Ready { conn } | Self::InTx { conn, .. } | Self::Failed { conn } => conn,
            Self::Streaming { stream } => stream.into_conn(),
        }
    }

    fn conn_mut(&mut self) -> Result<&mut Connection, ActiveStreamHoldsConn> {
        match self {
            Self::Ready { conn } | Self::InTx { conn, .. } | Self::Failed { conn } => Ok(conn),
            Self::Streaming { stream } => stream.conn_mut().ok_or(ActiveStreamHoldsConn),
        }
    }

    fn set_principal(mut self, user: &str) -> Self {
        match self.conn_mut() {
            Ok(conn) => {
                conn.set_principal(Some(user));
                self
            }
            Err(ActiveStreamHoldsConn) => {
                let mut conn = self.into_conn();
                conn.set_principal(Some(user));
                Self::Ready { conn }
            }
        }
    }

    /// Attach the authenticated `principal` the caller's credential check
    /// resolved, if any — the 4.4 HELLO and 5.x LOGON steps pass
    /// `config.auth.verified_principal()`, sharing this one `Option`
    /// decision so neither spells it.
    fn with_principal(self, principal: Option<&str>) -> Self {
        match principal {
            Some(user) => self.set_principal(user),
            None => self,
        }
    }
}

/// Explicit lifecycle state of a Bolt session across handshake/auth gates and
/// open-session work.
enum SessionState {
    AwaitingHello { conn: Box<Connection> },
    HelloRejected { conn: Box<Connection> },
    AwaitingLogon { inner: Box<OpenState> },
    Open(OpenState),
}

impl SessionState {
    fn phase(&self) -> SessionPhase {
        match self {
            Self::AwaitingHello { .. } => SessionPhase::AwaitingHello,
            Self::HelloRejected { .. } => SessionPhase::HelloRejected,
            Self::AwaitingLogon { inner } => SessionPhase::AwaitingLogon(inner.phase()),
            Self::Open(open) => SessionPhase::Open(open.phase()),
        }
    }

    fn into_conn(self) -> Box<Connection> {
        match self {
            Self::AwaitingHello { conn } | Self::HelloRejected { conn } => conn,
            Self::AwaitingLogon { inner } => inner.into_conn(),
            Self::Open(open) => open.into_conn(),
        }
    }

    fn commit_write_batch(&mut self) -> relate::Result<Option<String>> {
        let conn = match self {
            Self::AwaitingHello { conn } | Self::HelloRejected { conn } => Ok(&mut **conn),
            Self::Open(open) => open.conn_mut(),
            Self::AwaitingLogon { inner } => inner.conn_mut(),
        };
        conn.expect("an armed pipelined write batch never leaves an active stream worker holding the connection")
            .commit_write_batch()
    }
}

/// Connection-scoped metadata shared across every [`SessionState`].
struct SessionMeta {
    connection_id: String,
    dialect: Dialect,
    notifications: NotificationConfig,
    on_query: Option<Arc<dyn Fn(QueryOutcome) + Send + Sync>>,
}

impl SessionMeta {
    fn note_query(&self, outcome: QueryOutcome) {
        if let Some(on_query) = &self.on_query {
            on_query(outcome);
        }
    }

    /// The `db` value a 6.0 BEGIN or autocommit RUN SUCCESS carries
    /// (ADR-1018 decision 5): the connection's resolved namespace. Whether
    /// the key rides is the builder's capability decision
    /// ([`summary::begin`], [`summary::run`]); this is the one home of the
    /// value, so the two callers never re-derive it.
    fn session_db(&self, conn: &Connection) -> String {
        conn.namespace().to_string()
    }
}

/// One Bolt session's state and connection metadata (ADR-0233).
pub(crate) struct Session {
    meta: SessionMeta,
    state: SessionState,
}

impl Session {
    pub(crate) fn new(conn: Connection, config: &ConnConfig, version: BoltVersion) -> Self {
        let conn = Box::new(conn);
        let auth_none = !config.auth.is_enabled();
        let state = match SessionPhase::initial_gate(version, auth_none) {
            InitialGate::OpenReady => SessionState::Open(OpenState::Ready { conn }),
            InitialGate::AwaitingHello => SessionState::AwaitingHello { conn },
        };
        Self {
            meta: SessionMeta {
                connection_id: config.next_connection_id(),
                dialect: Dialect::for_version(version),
                notifications: NotificationConfig::default(),
                on_query: config.on_query.clone(),
            },
            state,
        }
    }

    fn decode_limit(&self) -> DecodeLimit {
        self.state.phase().decode_limit()
    }
}

fn unauthorized_close<W: Write>(
    state: SessionState,
    stream: &mut W,
    dialect: Dialect,
) -> StepOutcome {
    step_result(
        state,
        send_failure_with_code(
            stream,
            CodeFailure::Unauthorized,
            "HELLO with valid credentials required first",
            dialect,
        )
        .map(|()| Step::Close),
    )
}

fn dispatch<W: Write>(
    meta: &mut SessionMeta,
    state: SessionState,
    stream: &mut W,
    decoded: Result<(Message, Vec<Pack>), Refused>,
    queued_ahead_of_reset: bool,
    pipeline: &mut BatchPipeline,
    config: &ConnConfig,
) -> StepOutcome {
    match decoded {
        Err(Refused::Undecodable(undecodable)) => match state.phase().decide_undecodable() {
            UndecodableDecision::UnauthorizedClose => {
                unauthorized_close(state, stream, meta.dialect)
            }
            UndecodableDecision::Close => {
                eprintln!("bolt: {undecodable}; closing connection");
                StepOutcome::Close(state)
            }
        },
        Err(Refused::OverBudget(over)) => match state.phase().decide_over_budget(
            over.interruptible(),
            over.ignored_while_failed(),
            queued_ahead_of_reset,
        ) {
            OverBudgetDecision::Ignore => {
                step_result(state, send_ignored(stream).map(|()| Step::Continue))
            }
            OverBudgetDecision::UnauthorizedClose => {
                unauthorized_close(state, stream, meta.dialect)
            }
            OverBudgetDecision::CloseFailure => step_result(
                state,
                close_with_invalid(stream, &over.failure_text(), meta.dialect),
            ),
            OverBudgetDecision::FailSession => fail_with_code(
                state.into_conn(),
                stream,
                CodeFailure::RequestInvalid,
                &over.failure_text(),
                meta.dialect,
            ),
        },
        Ok((message, fields)) => {
            match state.phase().decide_request(message, queued_ahead_of_reset) {
                RequestDecision::Ignore => {
                    step_result(state, send_ignored(stream).map(|()| Step::Continue))
                }
                RequestDecision::Close => StepOutcome::Close(state),
                RequestDecision::UnauthorizedClose => {
                    unauthorized_close(state, stream, meta.dialect)
                }
                RequestDecision::Breach { state: name } => step_result(
                    state,
                    close_with_invalid(stream, &breach_text(message, name), meta.dialect),
                ),
                RequestDecision::Handle => match (state, message) {
                    (state @ SessionState::AwaitingHello { .. }, Message::Hello) => {
                        hello(meta, state, stream, &fields, config)
                    }
                    (SessionState::AwaitingLogon { inner }, Message::Logon) => {
                        session_5x::logon(meta, *inner, stream, &fields, config)
                    }
                    (SessionState::Open(open), message) => match message {
                        Message::Hello => {
                            hello(meta, SessionState::Open(open), stream, &fields, config)
                        }
                        Message::Reset => reset(meta, open, stream),
                        Message::Run => match open {
                            OpenState::InTx { conn, tx, results } => session_run::run_in_tx(
                                meta, conn, tx, results, stream, &fields, config,
                            ),
                            other => session_run::run_auto_commit(
                                meta, other, stream, &fields, pipeline, config,
                            ),
                        },
                        Message::Pull => session_consume::consume(
                            meta,
                            open,
                            stream,
                            &fields,
                            Consume::Pull,
                            config,
                        ),
                        Message::Discard => session_consume::consume(
                            meta,
                            open,
                            stream,
                            &fields,
                            Consume::Discard,
                            config,
                        ),
                        Message::Begin => begin(meta, open, stream, &fields),
                        Message::Commit => commit(meta, open, stream, config),
                        Message::Rollback => rollback(meta, open, stream),
                        Message::Route => route(open, stream, &fields, config),
                        Message::Logoff => session_5x::logoff(open, stream),
                        Message::Telemetry => {
                            session_5x::telemetry(open, stream, &fields, meta.dialect)
                        }
                        Message::Goodbye | Message::Logon => {
                            StepOutcome::Close(SessionState::Open(open))
                        }
                    },
                    (other, _) => StepOutcome::Close(other),
                },
            }
        }
    }
}

fn check_credentials<W: Write>(
    stream: &mut W,
    fields: &[Pack],
    config: &ConnConfig,
    unauthorized_text: &str,
    dialect: Dialect,
) -> std::io::Result<AuthVerdict> {
    if !crate::auth::check_hello(
        &config.auth,
        extra_str(fields, 0, "scheme"),
        extra_str(fields, 0, "principal"),
        extra_str(fields, 0, "credentials"),
    ) {
        std::thread::sleep(Duration::from_millis(FAILED_HELLO_DELAY_MS));
        send_failure_with_code(
            stream,
            CodeFailure::Unauthorized,
            unauthorized_text,
            dialect,
        )?;
        return Ok(AuthVerdict::Rejected);
    }
    Ok(AuthVerdict::Verified)
}

fn reject_hello<W: Write>(
    conn: Box<Connection>,
    stream: &mut W,
    text: &str,
    dialect: Dialect,
) -> StepOutcome {
    step_result(
        SessionState::HelloRejected { conn },
        send_failure_with_code(stream, CodeFailure::RequestInvalid, text, dialect)
            .map(|()| Step::Continue),
    )
}

fn hello<W: Write>(
    meta: &mut SessionMeta,
    state: SessionState,
    stream: &mut W,
    fields: &[Pack],
    config: &ConnConfig,
) -> StepOutcome {
    if extra_str(fields, 0, "user_agent").is_none() {
        return reject_hello(state.into_conn(), stream, USER_AGENT_REQUIRED, meta.dialect);
    }
    if meta.dialect.speaks_5x() {
        return session_5x::hello_5x(meta, state, stream, fields, config);
    }
    match check_credentials(stream, fields, config, HELLO_UNAUTHORIZED, meta.dialect) {
        Ok(AuthVerdict::Verified) => {}
        Ok(AuthVerdict::Rejected) => return StepOutcome::Close(state),
        Err(error) => return step_result(state, Err(error)),
    }
    let open = match state {
        SessionState::Open(open) => open,
        SessionState::AwaitingHello { conn } => OpenState::Ready { conn },
        other @ (SessionState::HelloRejected { .. } | SessionState::AwaitingLogon { .. }) => {
            return StepOutcome::Close(other);
        }
    };
    let open = open.with_principal(config.auth.verified_principal());
    let metadata = build_hello_44_metadata(meta, fields, config);
    step_result(
        SessionState::Open(open),
        send_success(stream, metadata).map(|()| Step::Continue),
    )
}

fn build_hello_44_metadata(
    meta: &mut SessionMeta,
    fields: &[Pack],
    config: &ConnConfig,
) -> summary::Metadata {
    let requested = BoltPatches::from_hello(patch_names(fields));
    let mut metadata = summary::hello(
        meta.dialect,
        &config.server_identity,
        meta.dialect.version().protocol_name(),
        &meta.connection_id,
        config.limits.keep_alive_interval,
        Vec::new(),
    );
    if let Some(names) = meta.dialect.negotiate_patches(requested) {
        metadata.push(summary::patch_bolt(&names));
    }
    metadata
}

fn ready_after_rollback<W: Write>(
    meta: &SessionMeta,
    mut conn: Box<Connection>,
    stream: &mut W,
) -> StepOutcome {
    if let Err(e) = conn.rollback() {
        return fail_engine(meta, conn, stream, &e);
    }
    step_result(
        SessionState::Open(OpenState::Ready { conn }),
        send_success(stream, vec![]).map(|()| Step::Continue),
    )
}

fn reset<W: Write>(meta: &SessionMeta, open: OpenState, stream: &mut W) -> StepOutcome {
    let conn = open.into_conn();
    if conn.in_transaction() {
        return ready_after_rollback(meta, conn, stream);
    }
    step_result(
        SessionState::Open(OpenState::Ready { conn }),
        send_success(stream, vec![]).map(|()| Step::Continue),
    )
}

fn begin<W: Write>(
    meta: &SessionMeta,
    open: OpenState,
    stream: &mut W,
    fields: &[Pack],
) -> StepOutcome {
    let mut conn = open.into_conn();
    let settings = match meta.begin_settings(fields) {
        Ok(settings) => settings,
        Err(message) => {
            return fail_with_code(
                conn,
                stream,
                CodeFailure::RequestInvalid,
                &message,
                meta.dialect,
            )
        }
    };
    if let Err(e) = apply_extra_db(&mut conn, fields, 0) {
        return fail_engine(meta, conn, stream, &e);
    }
    if let Err(e) = conn.begin() {
        return fail_engine(meta, conn, stream, &e);
    }
    // ADR-1018 decision 5: a 6.0 BEGIN SUCCESS carries the transaction's
    // resolved namespace; the builder's dialect capability decides.
    let db = meta.session_db(&conn);
    step_result(
        SessionState::Open(OpenState::InTx {
            conn,
            tx: settings,
            results: OpenResults::default(),
        }),
        send_success(stream, summary::begin(meta.dialect, &db)).map(|()| Step::Continue),
    )
}

fn commit<W: Write>(
    meta: &SessionMeta,
    open: OpenState,
    stream: &mut W,
    config: &ConnConfig,
) -> StepOutcome {
    let mut conn = open.into_conn();
    let committed = match with_keep_alive(stream, config.limits.keep_alive_interval, |heartbeat| {
        conn.commit_with_heartbeat(heartbeat)
    }) {
        Ok(committed) => committed,
        Err(error) => {
            return step_result(SessionState::Open(OpenState::Failed { conn }), Err(error));
        }
    };
    let bookmark = match committed {
        Ok(bookmark) => bookmark,
        Err(e) => return fail_engine(meta, conn, stream, &e),
    };
    step_result(
        SessionState::Open(OpenState::Ready { conn }),
        send_success(stream, summary::commit(bookmark)).map(|()| Step::Continue),
    )
}

fn rollback<W: Write>(meta: &SessionMeta, open: OpenState, stream: &mut W) -> StepOutcome {
    ready_after_rollback(meta, open.into_conn(), stream)
}

fn route<W: Write>(
    open: OpenState,
    stream: &mut W,
    fields: &[Pack],
    config: &ConnConfig,
) -> StepOutcome {
    let requested_address = extra_str(fields, 0, "address");
    let db = db_name(fields, 2);
    let self_address = requested_address.unwrap_or(&config.local_address);
    step_result(
        SessionState::Open(open),
        send_success(stream, summary::route(self_address, db)).map(|()| Step::Continue),
    )
}

fn fail_engine<W: Write>(
    meta: &SessionMeta,
    conn: Box<Connection>,
    stream: &mut W,
    e: &relate::Error,
) -> StepOutcome {
    let written = send_engine_failure(stream, e, meta.dialect);
    if written.is_ok() {
        if let Some(outcome) = workspace_refusal(e) {
            meta.note_query(outcome);
        }
    }
    step_result(
        SessionState::Open(OpenState::Failed { conn }),
        written.map(|()| Step::Continue),
    )
}

fn fail_with_code<W: Write>(
    conn: Box<Connection>,
    stream: &mut W,
    failure: CodeFailure,
    message: &str,
    dialect: Dialect,
) -> StepOutcome {
    step_result(
        SessionState::Open(OpenState::Failed { conn }),
        send_failure_with_code(stream, failure, message, dialect).map(|()| Step::Continue),
    )
}

fn fail_over_cap<W: Write>(
    conn: Box<Connection>,
    stream: &mut W,
    config: &ConnConfig,
    dialect: Dialect,
) -> StepOutcome {
    fail_with_code(
        conn,
        stream,
        CodeFailure::TransactionOutOfMemory,
        &format!(
            "query result exceeds max-result-bytes limit of {} bytes",
            config.limits.max_result_bytes
        ),
        dialect,
    )
}

fn fail_stalled<W: Write>(conn: Box<Connection>, stream: &mut W, dialect: Dialect) -> StepOutcome {
    fail_with_code(
        conn,
        stream,
        CodeFailure::TransactionTimedOut,
        "result stream abandoned: no PULL arrived within the idle timeout",
        dialect,
    )
}

fn close_with_invalid<W: Write>(
    stream: &mut W,
    message: &str,
    dialect: Dialect,
) -> std::io::Result<Step> {
    send_failure_with_code(stream, CodeFailure::RequestInvalid, message, dialect)?;
    Ok(Step::Close)
}

fn apply_extra_db(
    conn: &mut Connection,
    fields: &[Pack],
    index: usize,
) -> Result<(), relate::Error> {
    if conn.in_transaction() {
        return Ok(());
    }
    conn.set_namespace(db_name(fields, index))
}

#[path = "session_5x.rs"]
mod session_5x;

#[path = "session_batch.rs"]
mod session_batch;

#[path = "session_consume.rs"]
mod session_consume;

#[path = "session_stream.rs"]
mod session_stream;

#[path = "session_extra.rs"]
mod session_extra;

#[path = "session_pages.rs"]
pub(crate) mod session_pages;

#[path = "session_phase.rs"]
pub(crate) mod session_phase;

#[path = "session_run.rs"]
mod session_run;
