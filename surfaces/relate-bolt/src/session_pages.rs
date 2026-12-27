//! The PULL/DISCARD page-writing and batch-stepping machinery (ADR-0309,
//! ADR-0110): shared by both `session_consume` and `session_stream` so neither
//! sibling depends on the other.

use std::io::Write;
use std::time::Duration;

use relate::Value;

use crate::fields::{ConsumeRequest, NotificationConfig};
use crate::packstream::{chunk_message_into, encode_error};
use crate::stream::Demand;
use crate::summary;
use crate::value_codec::{MdbPackError, ValueCodec};

/// Flush threshold for buffered RECORD writes during one `write_page` call.
const PAGE_WIRE_FLUSH_BYTES: usize = 64 * 1024;

/// PULL streams the rows it takes; DISCARD drops them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Consume {
    Pull,
    Discard,
}

/// What one iteration of serving an active stream batch does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BatchStep {
    /// Serve `take` rows; rows still remain in the current batch (`has_more`).
    ServePartial { take: usize },
    /// Serve the remaining `take` rows of the current batch, then send `demand`
    /// to the worker, carrying the residual row cap forward.
    ServeAndDemand {
        take: usize,
        demand: Demand,
        cap_left: Option<usize>,
    },
}

pub(crate) fn plan_batch_step(
    batch_len: usize,
    cursor: usize,
    cap: Option<usize>,
    mode: Consume,
) -> BatchStep {
    let remaining = batch_len - cursor;
    let take = ConsumeRequest::clamp(cap, remaining);
    if cursor + take < batch_len {
        BatchStep::ServePartial { take }
    } else {
        let cap_left = cap.map(|n| n - take);
        let demand = match (mode, cap_left) {
            (Consume::Discard, None) => Demand::Skip,
            _ => Demand::Resume,
        };
        BatchStep::ServeAndDemand {
            take,
            demand,
            cap_left,
        }
    }
}

/// Parameters shared by buffered and streamed PULL/DISCARD execution.
pub(super) struct StreamStep<'a> {
    pub(super) request: &'a ConsumeRequest,
    pub(super) mode: Consume,
    pub(super) streamed: &'a mut Duration,
    pub(super) notifications: &'a NotificationConfig,
}

/// One buffered PULL/DISCARD step's outcome (ADR-0309, ADR-0110).
pub(super) enum Page {
    Ending(summary::Metadata),
    HasMore,
    DepthExceeded,
}

pub(super) enum RecordError {
    DepthExceeded,
    Fatal(std::io::Error),
}

pub(super) fn write_page<W: Write>(
    stream: &mut W,
    rows: &[Vec<Value>],
    codec: ValueCodec,
) -> Result<(), RecordError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut record_buf = Vec::with_capacity(256);
    let initial_wire_cap = PAGE_WIRE_FLUSH_BYTES.min(rows.len().saturating_mul(64).max(256));
    let mut wire_buf = Vec::with_capacity(initial_wire_cap);
    for row in rows {
        record_buf.clear();
        match codec.encode_record(row, &mut record_buf) {
            Ok(()) => {}
            Err(MdbPackError::DepthExceeded) => {
                if !wire_buf.is_empty() {
                    stream.write_all(&wire_buf).map_err(RecordError::Fatal)?;
                }
                return Err(RecordError::DepthExceeded);
            }
            Err(e) => return Err(RecordError::Fatal(encode_error(e.to_string()))),
        }
        chunk_message_into(&record_buf, &mut wire_buf);
        if wire_buf.len() >= PAGE_WIRE_FLUSH_BYTES {
            stream.write_all(&wire_buf).map_err(RecordError::Fatal)?;
            wire_buf.clear();
        }
    }
    if !wire_buf.is_empty() {
        stream.write_all(&wire_buf).map_err(RecordError::Fatal)?;
    }
    Ok(())
}

pub(super) fn write_rows<W: Write>(
    stream: &mut W,
    mode: Consume,
    rows: &[Vec<Value>],
    codec: ValueCodec,
) -> Result<(), RecordError> {
    match mode {
        Consume::Pull => write_page(stream, rows, codec),
        Consume::Discard => Ok(()),
    }
}
