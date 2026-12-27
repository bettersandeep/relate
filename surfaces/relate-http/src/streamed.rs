//! The auto-commit statement route's streaming reply (ADR-0682, ADR-0386).
//!
//! The statement runs while the reply is written: the engine hands its
//! result batches to a consumer ([`relate::Connection::query_streaming`]),
//! and the consumer decides the framing the way the one-shot path does —
//! from the serialized size, but over a body that does not exist yet. It
//! buffers the rows it is given until their encoding reaches
//! [`STREAM_THRESHOLD_BYTES`], then writes the chunked head and the
//! envelope's opening (`{"data":{"fields":[...],"values":[`) and from there
//! encodes every batch straight into the frame writer, so a result of any
//! length is held one batch at a time. An answer that ends below the
//! threshold is collected into the ordinary reply and framed by the
//! one-shot path, byte for byte as before.
//!
//! The head is a promise: once the chunked 200 is out, a later failure can
//! no longer change the status. It is written as the Query API's in-band
//! `errors` member after the rows (`{"data":{...},"errors":[...]}`), and
//! the body then ends. A failure before the head — an error ahead of the
//! first byte of a below-threshold answer — is the ordinary error reply with
//! its own status.
//!
//! A failed socket write (including the write timeout, which ends a peer
//! that stopped reading) answers [`BatchFlow::Stop`], which cancels the
//! statement: a stalled client does not keep the engine producing rows.

use std::io::{self, Write};

use relate::{BatchFlow, CancelToken, Error, Namespace, QueryResult, StreamEvent, Value};

use crate::content_encoding;
use crate::reply::{
    collected_raw, engine_error, errors_member, run_error, success_tail, PendingStatement, Reply,
    ResponseMediaType,
};
use crate::stream::{write_chunked_head, ChunkedBody, STREAM_THRESHOLD_BYTES};
use crate::v2_envelope::{streamed as envelope, Member};
use crate::v2_json::{refuse_entities_without_element_ids, Form};

/// How a pending statement's reply left [`serve`].
pub(crate) enum Streamed {
    /// The reply is on the wire, from the chunked head to the last chunk.
    Done,
    /// The answer never reached the threshold, or failed before the head:
    /// the ordinary reply, for the caller to frame and write.
    Buffered(Reply),
}

/// Run `pending`, streaming its rows to `writer` under the reply's content
/// type and `extra_headers`. `accept_encoding` is the request's, read only
/// if the body streams.
pub(crate) fn serve<W: Write + Send>(
    writer: &mut W,
    pending: PendingStatement,
    extra_headers: Vec<(String, String)>,
    accept_encoding: Option<&str>,
) -> io::Result<Streamed> {
    let PendingStatement {
        mut conn,
        statement,
        params,
        include_counters,
        media_type,
        limit,
    } = pending;
    conn.set_statement_limit(limit);
    // The session namespace is the statement's: the engine streams a
    // statement only when it has no `USE` clause (`streamable_part`), so
    // nothing re-routes it, and any statement with one lands and is
    // answered from its result header by the collected path.
    let namespace = conn.namespace();
    let mut gate = Gate::new(
        writer,
        namespace,
        media_type,
        Head {
            extra_headers: &extra_headers,
            accept_encoding,
        },
    );
    let outcome = conn.query_streaming(&statement, params, CancelToken::new(), |event| {
        Ok(gate.on_event(event))
    });
    gate.finish(outcome, include_counters)
}

/// The response head fields the chunked head is built from.
struct Head<'a> {
    extra_headers: &'a [(String, String)],
    accept_encoding: Option<&'a str>,
}

/// Row destination paired with whether a row has already been written to it.
struct Rows<D> {
    dest: D,
    wrote_row: bool,
}

impl<D: Write> Rows<D> {
    fn new(dest: D) -> Self {
        Self {
            dest,
            wrote_row: false,
        }
    }

    fn encode(&mut self, rows: &[Vec<Value>], form: Form) -> Result<(), Failure> {
        envelope::rows(&mut self.dest, &mut self.wrote_row, rows, form).map_err(Failure::from)
    }
}

/// Active output states that can still accept rows.
enum Live<'a, W: Write> {
    Buffering {
        writer: &'a mut W,
        /// Comma-separated JSON row bytes held so far.
        rows: Rows<Vec<u8>>,
    },
    Streaming(Rows<ChunkedBody<&'a mut W>>),
}

/// Terminal states that reject further batches.
enum Stopped<'a, W: Write> {
    /// A row was refused before the chunked head went out.
    RefusedBeforeHead(Error),
    /// A row was refused after the chunked head went out; the error rides the
    /// in-band `errors` member.
    RefusedStreaming {
        body: ChunkedBody<&'a mut W>,
        error: Error,
    },
    /// The socket (or its write timeout) failed: nothing more is written,
    /// and the connection is dropped with this error.
    Broken(io::Error),
}

/// Where the consumer's output goes: active while rows can still be accepted,
/// or stopped on a refused row or failed socket.
enum State<'a, W: Write> {
    Live(Live<'a, W>),
    Stopped(Stopped<'a, W>),
}

impl<'a, W: Write> Live<'a, W> {
    fn settle(self, written: Result<(), Failure>) -> State<'a, W> {
        match written {
            Ok(()) => State::Live(self),
            Err(failure) => self.stop(failure),
        }
    }

    fn stop(self, failure: Failure) -> State<'a, W> {
        let stopped = match (self, failure) {
            (_, Failure::Io(error)) => Stopped::Broken(error),
            (Self::Buffering { .. }, Failure::Refused(error)) => Stopped::RefusedBeforeHead(error),
            (Self::Streaming(rows), Failure::Refused(error)) => Stopped::RefusedStreaming {
                body: rows.dest,
                error,
            },
        };
        State::Stopped(stopped)
    }
}

impl<W: Write> State<'_, W> {
    fn batch_flow(&self) -> BatchFlow {
        match self {
            Self::Live(_) => BatchFlow::Continue,
            Self::Stopped(_) => BatchFlow::Stop,
        }
    }
}

/// Why a write stopped the statement.
enum Failure {
    /// The socket (or its write timeout) failed: the connection is dropped.
    Io(io::Error),
    /// A row the wire cannot carry: answered like an engine error.
    Refused(Error),
}

/// A serializer failure is classified at the boundary: a failed write is the
/// socket's ([`Failure::Io`]); anything else is a value the encoder refused,
/// answered as an engine error ([`Failure::Refused`]).
impl From<serde_json::Error> for Failure {
    fn from(error: serde_json::Error) -> Self {
        if error.is_io() {
            Self::Io(error.into())
        } else {
            Self::Refused(Error::internal(format!(
                "the reply encoder refused a value: {error}"
            )))
        }
    }
}

/// The [`Gate::state`] invariant: only a delivery in progress holds it out.
const STATE_HELD: &str = "the reply state is held between deliveries";

struct Gate<'a, W: Write> {
    /// Held in `Option` solely so `on_event` can move `&'a mut W` into
    /// `ChunkedBody` across the `FnMut` callback without `unsafe` or a dummy
    /// state variant; always `Some` between deliveries.
    state: Option<State<'a, W>>,
    columns: Vec<String>,
    namespace: Namespace,
    media_type: ResponseMediaType,
    head: Head<'a>,
}

impl<'a, W: Write> Gate<'a, W> {
    fn new(
        writer: &'a mut W,
        namespace: Namespace,
        media_type: ResponseMediaType,
        head: Head<'a>,
    ) -> Self {
        let mut initial_rows = Vec::with_capacity(512);
        initial_rows.push(b'[');
        Self {
            state: Some(State::Live(Live::Buffering {
                writer,
                rows: Rows::new(initial_rows),
            })),
            columns: Vec::new(),
            namespace,
            media_type,
            head,
        }
    }

    fn form(&self) -> Form {
        Form {
            media_type: self.media_type,
            namespace: Some(self.namespace),
        }
    }

    fn on_event(&mut self, event: StreamEvent) -> BatchFlow {
        let state = self.state.take().expect(STATE_HELD);
        let next = match (state, event) {
            (stopped @ State::Stopped(_), _) => stopped,
            (state @ State::Live(_), StreamEvent::Columns(columns)) => {
                self.columns = columns;
                state
            }
            (State::Live(live), StreamEvent::Batch(rows)) => self.push(live, rows),
        };
        let flow = next.batch_flow();
        self.state = Some(next);
        flow
    }

    /// Take one batch into `live` and return the state it leaves.
    fn push(&self, live: Live<'a, W>, batch: Vec<Vec<Value>>) -> State<'a, W> {
        if let Err(error) = refuse_entities_without_element_ids(self.namespace, &batch) {
            return live.stop(Failure::Refused(error));
        }
        let form = self.form();
        match live {
            Live::Buffering { writer, mut rows } => {
                let written = rows.encode(&batch, form);
                if written.is_ok() && rows.dest.len() - 1 >= STREAM_THRESHOLD_BYTES {
                    return self.switch(writer, rows);
                }
                Live::Buffering { writer, rows }.settle(written)
            }
            Live::Streaming(mut rows) => {
                let written = rows.encode(&batch, form);
                Live::Streaming(rows).settle(written)
            }
        }
    }

    /// The framing decision: the buffered rows reached the threshold, so the
    /// chunked head goes out with the envelope's opening and the rows held.
    fn switch(&self, writer: &'a mut W, buffered: Rows<Vec<u8>>) -> State<'a, W> {
        let mut headers = self.head.extra_headers.to_vec();
        content_encoding::push_vary(&mut headers);
        let encoding = match write_chunked_head(
            writer,
            200,
            self.media_type.content_type(),
            headers,
            self.head.accept_encoding,
        ) {
            Ok(encoding) => encoding,
            Err(error) => return State::Stopped(Stopped::Broken(error)),
        };
        let mut body = ChunkedBody::new(writer, encoding);
        let written = envelope::open(&mut body, &self.columns)
            .map_err(Failure::from)
            .and_then(|()| body.write_all(&buffered.dest[1..]).map_err(Failure::Io));
        Live::Streaming(Rows {
            dest: body,
            wrote_row: buffered.wrote_row,
        })
        .settle(written)
    }

    /// Settle the run: an answer that never streamed is the ordinary reply;
    /// a streamed one gets its tail (or its in-band error) and its last
    /// chunk; a broken one drops the connection.
    fn finish(
        self,
        outcome: relate::Result<QueryResult>,
        include_counters: bool,
    ) -> io::Result<Streamed> {
        let Self {
            state,
            media_type,
            head,
            ..
        } = self;
        match state.expect(STATE_HELD) {
            State::Stopped(Stopped::Broken(error)) => Err(error),
            State::Stopped(Stopped::RefusedBeforeHead(error)) => {
                Ok(buffered_reply(run_error(&error), head.extra_headers))
            }
            State::Live(Live::Buffering { rows, .. }) => {
                let raw_values = envelope::finish_values(rows.dest);
                let reply = match outcome {
                    Ok(result) => collected_raw(result, include_counters, media_type, raw_values),
                    Err(error) => run_error(&error),
                };
                Ok(buffered_reply(reply, head.extra_headers))
            }
            State::Stopped(Stopped::RefusedStreaming { body, error }) => {
                finish_streamed(body, in_band_errors(&error))
            }
            State::Live(Live::Streaming(rows)) => {
                let members = match outcome
                    .and_then(|result| success_tail(&result, include_counters, media_type))
                {
                    Ok(members) => members,
                    Err(error) => in_band_errors(&error),
                };
                finish_streamed(rows.dest, members)
            }
        }
    }
}

fn in_band_errors(error: &Error) -> Vec<(String, Member)> {
    let (_, detail) = engine_error(error);
    vec![errors_member(detail)]
}

fn buffered_reply(mut reply: Reply, extra_headers: &[(String, String)]) -> Streamed {
    reply.extra_headers = extra_headers.to_vec();
    Streamed::Buffered(reply)
}

fn finish_streamed<W: Write>(
    mut body: ChunkedBody<W>,
    members: Vec<(String, Member)>,
) -> io::Result<Streamed> {
    envelope::close(&mut body, &members).map_err(io::Error::from)?;
    body.finish()?;
    Ok(Streamed::Done)
}

#[cfg(test)]
#[path = "streamed_unit_tests.rs"]
mod tests;
