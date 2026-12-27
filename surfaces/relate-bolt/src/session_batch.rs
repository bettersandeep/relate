//! The batch rule of the session dispatch (ADR-0317, ADR-0642).

use std::io::Write;

use relate::Connection;

use crate::packstream::{decode_message, DecodeError, DecodeLimit, Pack};
use crate::protocol::ConnConfig;
use crate::requests::{request, Message, Refused};
use crate::version::BoltVersion;

use super::{dispatch, Flow, Session, SessionState, StepOutcome};

type DecodedPayload = Result<Result<(Message, Vec<Pack>), Refused>, DecodeError>;

fn decode_payload(payload: &[u8], limit: DecodeLimit, version: BoltVersion) -> DecodedPayload {
    match decode_message(payload, limit) {
        Ok(pack) => Ok(request(pack, version).map_err(Refused::Undecodable)),
        Err(error) => match Refused::from_decode(error, payload, version) {
            Ok(refused) => Ok(Err(refused)),
            Err(fatal) => Err(fatal),
        },
    }
}

/// Explicit write-batch mode for one framed batch (ADR-0642).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BatchPipeline {
    Single,
    PipelinedPending,
    PipelinedArmed,
}

impl BatchPipeline {
    pub(super) fn from_reachable_runs(reachable_runs: usize) -> Self {
        if reachable_runs > 1 {
            Self::PipelinedPending
        } else {
            Self::Single
        }
    }

    pub(super) fn arm_if_pending(&mut self, conn: &mut Connection) {
        if matches!(self, Self::PipelinedPending) {
            conn.begin_write_batch();
            *self = Self::PipelinedArmed;
        }
    }
}

impl Session {
    pub(crate) fn serve_batch<W: Write>(
        mut self,
        stream: &mut W,
        batch: Vec<Vec<u8>>,
        config: &ConnConfig,
    ) -> Result<Flow, Box<dyn std::error::Error + Send + Sync>> {
        let scan_limit = self.decode_limit();
        let (last_reset, mut pipeline, cached) = if batch.len() <= 1 {
            (None, BatchPipeline::Single, Vec::new())
        } else {
            let scan = BatchScan::new(&batch, scan_limit, self.meta.dialect.version());
            (
                scan.last_reset(),
                BatchPipeline::from_reachable_runs(scan.reachable_runs()),
                scan.cached,
            )
        };
        let outcome = dispatch_messages(
            &mut self.meta,
            self.state,
            stream,
            &batch,
            last_reset,
            scan_limit,
            cached,
            &mut pipeline,
            config,
        );
        let (mut state, result) = match outcome {
            StepOutcome::Continue(state) => (state, Ok(true)),
            StepOutcome::Close(state) => (state, Ok(false)),
            StepOutcome::Fatal { state, error } => (state, Err(error)),
            StepOutcome::Lost { error } => return Err(error),
        };
        let committed = commit_if_armed(pipeline, &mut state);
        match (result, committed) {
            (Ok(true), Ok(_)) => {
                self.state = state;
                Ok(Flow::Continue(self))
            }
            (Ok(false), Ok(_)) => Ok(Flow::Close),
            (Ok(_), Err(commit_err)) => Err(commit_err.into()),
            (Err(dispatch_err), Ok(_)) => Err(dispatch_err),
            (Err(dispatch_err), Err(commit_err)) => {
                eprintln!(
                    "bolt: pipelined write-batch commit failed after dispatch error: {commit_err}"
                );
                Err(dispatch_err)
            }
        }
    }
}

fn commit_if_armed(
    pipeline: BatchPipeline,
    state: &mut SessionState,
) -> relate::Result<Option<String>> {
    match pipeline {
        BatchPipeline::PipelinedArmed => state.commit_write_batch(),
        BatchPipeline::PipelinedPending | BatchPipeline::Single => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_messages<W: Write>(
    meta: &mut super::SessionMeta,
    mut state: SessionState,
    stream: &mut W,
    batch: &[Vec<u8>],
    last_reset: Option<usize>,
    scan_limit: DecodeLimit,
    cached: Vec<DecodedPayload>,
    pipeline: &mut BatchPipeline,
    config: &ConnConfig,
) -> StepOutcome {
    let version = meta.dialect.version();
    let mut cached = cached.into_iter();
    for (index, payload) in batch.iter().enumerate() {
        let queued_ahead_of_reset = last_reset.is_some_and(|reset| index < reset);
        let current_limit = state.phase().decode_limit();
        let cached_item = cached.next();
        let decoded = match cached_item {
            Some(item) if current_limit == scan_limit => item,
            _ => decode_payload(payload, current_limit, version),
        };
        let decoded = match decoded {
            Ok(result) => result,
            Err(fatal) => {
                return StepOutcome::Fatal {
                    state,
                    error: fatal.into(),
                };
            }
        };
        match dispatch(
            meta,
            state,
            stream,
            decoded,
            queued_ahead_of_reset,
            pipeline,
            config,
        ) {
            StepOutcome::Continue(next) => state = next,
            stop @ (StepOutcome::Close(_)
            | StepOutcome::Fatal { .. }
            | StepOutcome::Lost { .. }) => return stop,
        }
    }
    StepOutcome::Continue(state)
}

/// One framed batch's pre-scan (ADR-0317): the prefix before the first fatal
/// message and the last RESET inside it.
pub(super) struct BatchScan {
    last_reset: Option<usize>,
    reachable_runs: usize,
    cached: Vec<DecodedPayload>,
}

impl BatchScan {
    pub(super) fn new(batch: &[Vec<u8>], limit: DecodeLimit, version: BoltVersion) -> Self {
        let mut last_reset = None;
        let mut reachable_runs = 0;
        let mut cached = Vec::with_capacity(batch.len());
        for (index, payload) in batch.iter().enumerate() {
            let decoded = decode_payload(payload, limit, version);
            let message = match &decoded {
                Ok(Ok((message, _))) => Some(*message),
                Ok(Err(Refused::OverBudget(over))) => over.message,
                Ok(Err(Refused::Undecodable(_))) | Err(_) => {
                    cached.push(decoded);
                    break;
                }
            };
            cached.push(decoded);
            let Some(message) = message else {
                continue;
            };
            match message {
                Message::Goodbye => break,
                Message::Reset => {
                    last_reset = Some(index);
                    reachable_runs = 0;
                }
                Message::Run => reachable_runs += 1,
                _ => {}
            }
        }
        Self {
            last_reset,
            reachable_runs,
            cached,
        }
    }

    pub(super) fn last_reset(&self) -> Option<usize> {
        self.last_reset
    }

    pub(super) fn reachable_runs(&self) -> usize {
        self.reachable_runs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packstream::{encode, Pack};

    fn payload(message: Message) -> Vec<u8> {
        encode(&Pack::Struct {
            tag: message.signature(),
            fields: vec![],
        })
        .unwrap()
    }

    fn unknown() -> Vec<u8> {
        encode(&Pack::Struct {
            tag: 0x0E,
            fields: vec![],
        })
        .unwrap()
    }

    #[test]
    fn a_reset_after_a_payload_naming_no_request_is_not_reached() {
        let limit = DecodeLimit::Open;
        let v = BoltVersion::V4_4;
        let batch = [payload(Message::Run), unknown(), payload(Message::Reset)];
        assert_eq!(BatchScan::new(&batch, limit, v).last_reset(), None);
        let batch = [payload(Message::Reset), unknown(), payload(Message::Reset)];
        assert_eq!(BatchScan::new(&batch, limit, v).last_reset(), Some(0));
    }

    #[test]
    fn a_5x_only_request_is_unspoken_at_4_4_and_reached_at_5_4() {
        let limit = DecodeLimit::Open;
        let batch = [payload(Message::Logon), payload(Message::Reset)];
        assert_eq!(
            BatchScan::new(&batch, limit, BoltVersion::V4_4).last_reset(),
            None
        );
        assert_eq!(
            BatchScan::new(&batch, limit, BoltVersion::V5_4).last_reset(),
            Some(1)
        );
    }

    #[test]
    fn only_dispatched_runs_count_toward_the_batch() {
        let limit = DecodeLimit::Open;
        let v = BoltVersion::V4_4;
        let two = [payload(Message::Run), payload(Message::Run)];
        assert_eq!(BatchScan::new(&two, limit, v).reachable_runs(), 2);
        let ignored = [
            payload(Message::Run),
            payload(Message::Reset),
            payload(Message::Run),
        ];
        assert_eq!(BatchScan::new(&ignored, limit, v).reachable_runs(), 1);
        let unreached = [payload(Message::Run), unknown(), payload(Message::Run)];
        assert_eq!(BatchScan::new(&unreached, limit, v).reachable_runs(), 1);
    }
}
