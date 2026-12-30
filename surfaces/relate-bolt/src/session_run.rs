//! RUN preparation and transaction/auto-commit execution (ADR-0110, ADR-0309,
//! ADR-0311, ADR-0682).

use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use relate::{Connection, Value};

use crate::failures::CodeFailure;
use crate::fields::{NotificationConfig, RunRequest};
use crate::packstream::Pack;
use crate::protocol::ConnConfig;
use crate::results::{check_result_cap, OpenResults, OverCap};
use crate::summary::{self, send_success};

use super::session_batch::BatchPipeline;
use super::session_extra::{self, TxSettings};
use super::session_stream::{self, AutoCommitResult, AutoCommitStage, BufferedStage};
use super::{
    apply_extra_db, fail_engine, fail_over_cap, fail_stalled, fail_with_code, step_result,
    OpenState, SessionMeta, SessionState, Step, StepOutcome,
};

pub(super) struct RunHeadline {
    pub(super) columns: Vec<String>,
    pub(super) column_types: Vec<String>,
    pub(super) t_first: Duration,
}

struct PreparedRun {
    cypher: String,
    params: BTreeMap<String, Value>,
    notifications: NotificationConfig,
}

enum PrepareRunError {
    InvalidRequest(String),
    Engine(relate::Error),
}

fn prepare_run(
    meta: &SessionMeta,
    conn: &mut Connection,
    fields: &[Pack],
    tx_settings: Option<&TxSettings>,
    policy: &relate_core::deadline::TimeoutPolicy,
) -> Result<PreparedRun, PrepareRunError> {
    let RunRequest { cypher, params } =
        RunRequest::parse(fields, meta.dialect).map_err(PrepareRunError::InvalidRequest)?;
    let run_settings =
        crate::fields::statement_settings(fields, 2).map_err(PrepareRunError::InvalidRequest)?;
    let (base, effective_statement) = match tx_settings {
        Some(tx) => (&tx.notifications, tx.statement),
        None => (&meta.notifications, run_settings),
    };
    let notifications = meta
        .overlay_notifications(fields, 2, base)
        .map_err(PrepareRunError::InvalidRequest)?;
    apply_extra_db(conn, fields, 2).map_err(PrepareRunError::Engine)?;
    session_extra::arm_statement(conn, effective_statement, policy);
    Ok(PreparedRun {
        cypher,
        params,
        notifications,
    })
}

fn fail_prepare<W: Write>(
    meta: &SessionMeta,
    conn: Box<Connection>,
    stream: &mut W,
    error: PrepareRunError,
) -> StepOutcome {
    match error {
        PrepareRunError::InvalidRequest(message) => fail_with_code(
            conn,
            stream,
            CodeFailure::RequestInvalid,
            &message,
            meta.dialect,
        ),
        PrepareRunError::Engine(e) => fail_engine(meta, conn, stream, &e),
    }
}

pub(super) fn run_in_tx<W: Write>(
    meta: &SessionMeta,
    mut conn: Box<Connection>,
    tx: TxSettings,
    mut results: OpenResults,
    stream: &mut W,
    fields: &[Pack],
    config: &ConnConfig,
) -> StepOutcome {
    let PreparedRun {
        cypher,
        params,
        notifications,
    } = match prepare_run(meta, &mut conn, fields, Some(&tx), &config.limits.timeout) {
        Ok(prepared) => prepared,
        Err(error) => return fail_prepare(meta, conn, stream, error),
    };
    let (body, headline) =
        match session_stream::stage_buffered(&mut conn, stream, &cypher, params, config) {
            BufferedStage::Staged(body, headline) => (body, headline),
            BufferedStage::EngineError(e) => return fail_engine(meta, conn, stream, &e),
            BufferedStage::IoError(error) => {
                return step_result(SessionState::Open(OpenState::Failed { conn }), Err(error));
            }
        };
    let qid = match results.open(body, config.limits.max_result_bytes, cypher, notifications) {
        Ok(qid) => qid,
        Err(OverCap) => return fail_over_cap(conn, stream, config, meta.dialect),
    };
    let run_summary = summary::run(
        meta.dialect,
        &headline.columns,
        &headline.column_types,
        headline.t_first,
        Some(qid),
        None,
    );
    step_result(
        SessionState::Open(OpenState::InTx { conn, tx, results }),
        send_success(stream, run_summary).map(|()| Step::Continue),
    )
}

pub(super) fn run_auto_commit<W: Write>(
    meta: &SessionMeta,
    open: OpenState,
    stream: &mut W,
    fields: &[Pack],
    pipeline: &mut BatchPipeline,
    config: &ConnConfig,
) -> StepOutcome {
    let mut conn = open.into_conn();
    let PreparedRun {
        cypher,
        params,
        notifications,
    } = match prepare_run(meta, &mut conn, fields, None, &config.limits.timeout) {
        Ok(prepared) => prepared,
        Err(error) => return fail_prepare(meta, conn, stream, error),
    };
    pipeline.arm_if_pending(&mut conn);
    // ADR-1018 decision 5: a 6.0 autocommit RUN SUCCESS carries the
    // statement's resolved namespace; the builder's dialect capability
    // decides whether it rides.
    let run_db = meta.session_db(&conn);
    let (auto_body, headline) =
        match session_stream::stage_auto_commit(conn, stream, &cypher, params, *pipeline, config) {
            AutoCommitStage::Staged(body, headline) => (body, headline),
            AutoCommitStage::EngineError(conn, e) => return fail_engine(meta, conn, stream, &e),
            AutoCommitStage::Stalled(conn) => return fail_stalled(conn, stream, meta.dialect),
            AutoCommitStage::IoError(conn, error) => {
                return step_result(SessionState::Open(OpenState::Failed { conn }), Err(error));
            }
            AutoCommitStage::Lost(error) => {
                return StepOutcome::Lost {
                    error: error.into(),
                };
            }
        };
    if let Err(OverCap) = check_result_cap(
        &cypher,
        auto_body.initial_rows(),
        0,
        config.limits.max_result_bytes,
    ) {
        return fail_over_cap(auto_body.into_conn(), stream, config, meta.dialect);
    }
    let run_summary = summary::run(
        meta.dialect,
        &headline.columns,
        &headline.column_types,
        headline.t_first,
        None,
        Some(&run_db),
    );
    let next = OpenState::Streaming {
        stream: Box::new(AutoCommitResult {
            body: auto_body,
            streamed: Duration::ZERO,
            notification_config: notifications,
        }),
    };
    step_result(
        SessionState::Open(next),
        send_success(stream, run_summary).map(|()| Step::Continue),
    )
}
