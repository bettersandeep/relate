//! The shared PULL/DISCARD step (ADR-0110, ADR-0311) over both explicit
//! transaction results and auto-commit results (ADR-0682).

use std::time::Instant;

use relate::QueryResult;

use crate::results::{matches_qid, Body};

use super::session_pages::{write_rows, Consume, Page, RecordError, StreamStep};
use super::session_stream::{consume_stream, AutoCommitBody, AutoCommitResult, StreamConsume};
use super::*;

fn ending_success<W: Write>(
    meta: &SessionMeta,
    next: OpenState,
    stream: &mut W,
    metadata: summary::Metadata,
) -> StepOutcome {
    let written = send_success(stream, metadata);
    if written.is_ok() {
        meta.note_query(QueryOutcome::Success);
    }
    step_result(SessionState::Open(next), written.map(|()| Step::Continue))
}

fn has_more_success<W: Write>(next: OpenState, stream: &mut W) -> StepOutcome {
    step_result(
        SessionState::Open(next),
        send_success(stream, summary::has_more()).map(|()| Step::Continue),
    )
}

fn fail_depth_exceeded<W: Write>(
    conn: Box<Connection>,
    stream: &mut W,
    dialect: Dialect,
) -> StepOutcome {
    fail_with_code(
        conn,
        stream,
        CodeFailure::RequestInvalid,
        &format!("result value {}", MdbPackError::DepthExceeded),
        dialect,
    )
}

fn fail_no_result<W: Write>(
    conn: Box<Connection>,
    stream: &mut W,
    qid: i64,
    dialect: Dialect,
) -> StepOutcome {
    fail_with_code(
        conn,
        stream,
        CodeFailure::RequestInvalid,
        &format!("no open result with qid {qid}"),
        dialect,
    )
}

fn consume_buffered<W: Write>(
    dialect: Dialect,
    stream: &mut W,
    result: &QueryResult,
    cursor: &mut usize,
    step: StreamStep<'_>,
) -> std::io::Result<Page> {
    let started = Instant::now();
    let StreamStep {
        request,
        mode,
        streamed,
        notifications,
    } = step;
    let remaining = result.rows.len() - *cursor;
    let take = request.take(remaining);
    let codec = ValueCodec::new(dialect, result.header.namespace);
    let written = write_rows(stream, mode, &result.rows[*cursor..*cursor + take], codec);
    *streamed += started.elapsed();
    Ok(match written {
        Err(RecordError::Fatal(e)) => return Err(e),
        Err(RecordError::DepthExceeded) => Page::DepthExceeded,
        Ok(()) => {
            *cursor += take;
            if *cursor == result.rows.len() {
                Page::Ending(summary::ending(
                    result,
                    *streamed,
                    codec,
                    notifications,
                    !result.rows.is_empty(),
                )?)
            } else {
                Page::HasMore
            }
        }
    })
}

pub(super) fn consume<W: Write>(
    meta: &SessionMeta,
    open: OpenState,
    stream: &mut W,
    fields: &[Pack],
    mode: Consume,
    config: &ConnConfig,
) -> StepOutcome {
    let request = match ConsumeRequest::parse(fields) {
        Ok(request) => request,
        Err(message) => {
            return fail_with_code(
                open.into_conn(),
                stream,
                CodeFailure::RequestInvalid,
                &message,
                meta.dialect,
            )
        }
    };
    match open {
        OpenState::InTx {
            conn,
            tx,
            mut results,
        } => {
            let Some(mut open_result) = results.take(request.qid) else {
                return fail_no_result(conn, stream, request.qid, meta.dialect);
            };
            let step = StreamStep {
                request: &request,
                mode,
                streamed: &mut open_result.streamed,
                notifications: &open_result.notification_config,
            };
            let page = match &mut open_result.body {
                Body::Rows { result, cursor } => {
                    match consume_buffered(meta.dialect, stream, result, cursor, step) {
                        Ok(page) => page,
                        Err(error) => {
                            return step_result(
                                SessionState::Open(OpenState::Failed { conn }),
                                Err(error),
                            );
                        }
                    }
                }
                Body::Failed(error) => return fail_engine(meta, conn, stream, error),
            };
            match page {
                Page::Ending(metadata) => ending_success(
                    meta,
                    OpenState::InTx { conn, tx, results },
                    stream,
                    metadata,
                ),
                Page::HasMore => {
                    results.restore(open_result);
                    has_more_success(OpenState::InTx { conn, tx, results }, stream)
                }
                Page::DepthExceeded => fail_depth_exceeded(conn, stream, meta.dialect),
            }
        }
        OpenState::Streaming { stream: auto } => {
            if !matches_qid(request.qid, 0, Some(0)) {
                return fail_no_result(auto.into_conn(), stream, request.qid, meta.dialect);
            }
            let AutoCommitResult {
                body,
                mut streamed,
                notification_config,
            } = *auto;
            match body {
                AutoCommitBody::Buffered {
                    conn,
                    body: Body::Failed(error),
                } => fail_engine(meta, conn, stream, &error),
                AutoCommitBody::Buffered {
                    conn,
                    body: Body::Rows { result, mut cursor },
                } => {
                    let step = StreamStep {
                        request: &request,
                        mode,
                        streamed: &mut streamed,
                        notifications: &notification_config,
                    };
                    let page =
                        match consume_buffered(meta.dialect, stream, &result, &mut cursor, step) {
                            Ok(page) => page,
                            Err(error) => {
                                return step_result(
                                    SessionState::Open(OpenState::Failed { conn }),
                                    Err(error),
                                );
                            }
                        };
                    match page {
                        Page::Ending(metadata) => {
                            ending_success(meta, OpenState::Ready { conn }, stream, metadata)
                        }
                        Page::HasMore => has_more_success(
                            OpenState::Streaming {
                                stream: Box::new(AutoCommitResult {
                                    body: AutoCommitBody::Buffered {
                                        conn,
                                        body: Body::Rows { result, cursor },
                                    },
                                    streamed,
                                    notification_config,
                                }),
                            },
                            stream,
                        ),
                        Page::DepthExceeded => fail_depth_exceeded(conn, stream, meta.dialect),
                    }
                }
                AutoCommitBody::Stream(stream_body) => {
                    let step = StreamStep {
                        request: &request,
                        mode,
                        streamed: &mut streamed,
                        notifications: &notification_config,
                    };
                    match consume_stream(meta.dialect, stream, stream_body, step, config) {
                        Err(error) => StepOutcome::Lost {
                            error: error.into(),
                        },
                        Ok(StreamConsume::Ended { conn, metadata }) => {
                            ending_success(meta, OpenState::Ready { conn }, stream, metadata)
                        }
                        Ok(StreamConsume::HasMore(stream_body)) => has_more_success(
                            OpenState::Streaming {
                                stream: Box::new(AutoCommitResult {
                                    body: AutoCommitBody::Stream(stream_body),
                                    streamed,
                                    notification_config,
                                }),
                            },
                            stream,
                        ),
                        Ok(StreamConsume::Failed { conn, error }) => {
                            fail_engine(meta, conn, stream, &error)
                        }
                        Ok(StreamConsume::OverCap { conn }) => {
                            fail_over_cap(conn, stream, config, meta.dialect)
                        }
                        Ok(StreamConsume::Stalled { conn }) => {
                            fail_stalled(conn, stream, meta.dialect)
                        }
                        Ok(StreamConsume::DepthExceeded { conn }) => {
                            fail_depth_exceeded(conn, stream, meta.dialect)
                        }
                    }
                }
            }
        }
        other @ (OpenState::Ready { .. } | OpenState::Failed { .. }) => {
            fail_no_result(other.into_conn(), stream, request.qid, meta.dialect)
        }
    }
}
