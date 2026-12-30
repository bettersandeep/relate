//! The batch stream's unit tests, a child of `stream.rs` so they keep its
//! private items in scope.

use super::*;
use crate::exec::test_support::batches_ledger;
use crate::test_support::assert_pool_refusal;

#[test]
fn batches_are_bounded_by_batch_rows() {
    let rows = (0..=BATCH_ROWS).map(|_| Row::new()).collect();
    let mut stream = RowStream::held(rows);
    let first = stream
        .next_batch()
        .expect("the held stream is infallible")
        .expect("a first batch");
    assert_eq!(first.into_iter().count(), BATCH_ROWS);
    let tail = stream
        .next_batch()
        .expect("the held stream is infallible")
        .expect("a tail batch");
    assert_eq!(tail.into_iter().count(), 1);
    assert!(stream
        .next_batch()
        .expect("the held stream is infallible")
        .is_none());
}

/// ADR-0660's write barrier: a write over an input longer than one
/// batch is handed one bounded batch at a time — never the whole
/// input — and its transformed rows are emitted as the stream's own
/// rows, one batch in flight on the ledger.
#[test]
fn the_write_barrier_holds_one_batch_not_the_whole_input() {
    let batches = 4;
    let rows: Vec<Row> = (0..batches * BATCH_ROWS).map(|_| Row::new()).collect();
    let mut ledger = crate::test_support::roomy_ledger();
    relate_core::tokens::with_installed_ledger(&mut ledger, || {
        let stream = RowStream::held(rows);
        let mut widths = Vec::new();
        let mut out = stream.write_barrier(
            |batch| {
                widths.push(batch.len());
                Ok(batch)
            },
            None,
        );
        let mut emitted = 0usize;
        while let Some(batch) = out.next_batch().expect("the held stream is infallible") {
            emitted += batch.into_vec().len();
        }
        drop(out);
        assert_eq!(widths, vec![BATCH_ROWS; batches]);
        assert_eq!(emitted, batches * BATCH_ROWS);
        let one_batch = crate::workspace::retained_rows_bytes(BATCH_ROWS, 0);
        let (_, peak, _) = relate_core::tokens::workspace_meter().expect("a ledger is installed");
        // The input batch is in flight while the write runs; the emitted
        // batch is the stream's one row container. Both are one batch —
        // never the whole input beside the whole answer.
        assert!(
            peak <= 2 * one_batch,
            "the barrier billed {peak} bytes, more than one batch in flight plus one emitted"
        );
    });
}

/// The write's transformed output streams: a write over more answer
/// than the pool holds answers under it, because only one batch is ever
/// in flight — the collected form is what refuses (the sibling
/// `materialize` pin).
#[test]
fn the_write_barrier_streams_an_answer_past_the_pool() {
    let mut ledger = batches_ledger(3, 0);
    relate_core::tokens::with_installed_ledger(&mut ledger, || {
        let rows: Vec<Row> = (0..4 * BATCH_ROWS).map(|_| Row::new()).collect();
        let mut stream = RowStream::held(rows).write_barrier(Ok, None);
        let mut emitted = 0usize;
        while let Some(batch) = stream
            .next_batch()
            .expect("a streamed answer never crosses the pool")
        {
            emitted += batch.into_vec().len();
        }
        assert_eq!(emitted, 4 * BATCH_ROWS);
    });
}

/// A produced sequence materializes through the charged batch loop:
/// the collecting consumer's container refuses at the crossing batch,
/// never after the whole result is already in hand.
#[test]
fn materialize_refuses_a_produced_answer_past_the_pool() {
    let mut ledger = batches_ledger(3, 0);
    relate_core::tokens::with_installed_ledger(&mut ledger, || {
        let rows = (0..4 * BATCH_ROWS).map(|_| Ok::<Row, relate_core::Error>(Row::new()));
        assert_pool_refusal(
            RowStream::emitting(rows)
                .materialize()
                .expect_err("an answer past the pool must refuse"),
        );
    });
}

#[test]
fn stop_generates_nothing_further() {
    let mut stream = RowStream::held(vec![Row::new()]);
    stream.stop().expect("the held stream is infallible");
    assert!(stream
        .next_batch()
        .expect("the held stream is infallible")
        .is_none());
    assert!(stream
        .drain()
        .expect("the held stream is infallible")
        .is_empty());
}

/// A completing source runs out its remaining work when the consumer
/// stops (ADR-0660: a page stops the rows, not the transactions); the
/// rows past the page are discarded, never emitted.
#[test]
fn a_stop_finishes_a_completing_source() {
    let pulls = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = std::rc::Rc::clone(&pulls);
    let rows = (0..3 * BATCH_ROWS).map(move |_| {
        counter.set(counter.get() + 1);
        Ok(Row::new())
    });
    let mut stream = RowStream::emitting_to_completion(rows, None);
    assert_eq!(
        stream
            .next_batch()
            .expect("the produced stream is infallible")
            .expect("a first batch")
            .into_iter()
            .count(),
        BATCH_ROWS
    );
    stream.stop().expect("the produced stream is infallible");
    assert_eq!(
        pulls.get(),
        3 * BATCH_ROWS,
        "every remaining row was pulled"
    );
    assert!(stream
        .next_batch()
        .expect("the stopped stream yields nothing")
        .is_none());
}

/// A produced source batches exactly like a held one: the same batch
/// bound, the same exhaustion, and no rows in hand to probe.
#[test]
fn a_produced_source_batches_like_a_held_one() {
    assert!(RowStream::emitting(std::iter::empty()).probe().is_empty());
    let mut stream =
        RowStream::emitting((0..=BATCH_ROWS).map(|_| Ok::<Row, relate_core::Error>(Row::new())));
    let first = stream
        .next_batch()
        .expect("the produced stream is infallible")
        .expect("a first batch");
    assert_eq!(first.into_iter().count(), BATCH_ROWS);
    assert_eq!(
        stream
            .next_batch()
            .expect("the produced stream is infallible")
            .expect("a tail batch")
            .into_iter()
            .count(),
        1
    );
    assert!(stream
        .next_batch()
        .expect("the produced stream is infallible")
        .is_none());
}

/// A producer's error ends the stream at the pull that produced it; a
/// batch already delivered is not retracted.
#[test]
fn a_producer_error_ends_the_stream() {
    let rows: Vec<Result<Row>> = (0..=BATCH_ROWS)
        .map(|_| Ok(Row::new()))
        .chain([Err(relate_core::Error::internal("boom"))])
        .collect();
    let mut stream = RowStream::emitting(rows.into_iter());
    assert_eq!(
        stream
            .next_batch()
            .expect("the first batch is fine")
            .expect("a batch")
            .into_iter()
            .count(),
        BATCH_ROWS
    );
    assert!(stream.next_batch().is_err());
    assert!(stream
        .next_batch()
        .expect("the ended stream yields nothing")
        .is_none());
}

#[test]
fn held_stream_preserves_is_held_after_stop_and_drain() {
    let mut stopped = RowStream::held(vec![Row::new()]);
    assert!(stopped.is_held());
    stopped.stop().expect("held stop is infallible");
    assert!(stopped.is_held());
    assert!(stopped.probe().is_empty());
    assert!(stopped.pending().is_none());
    assert!(!stopped.settle_due().is_due());

    let mut drained = RowStream::held(vec![Row::new(), Row::new()]);
    assert_eq!(drained.drain().expect("held drain is infallible").len(), 2);
    assert!(drained.is_held());
    assert!(drained.drain().expect("second drain is empty").is_empty());
}

mod stream_kla_model {
    use super::StreamState;
    use kla::{Disabled, Explore, Fair, Machine};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) enum SourceKind {
        Produced,
        Completing,
        Generator,
        Mapped,
    }

    impl SourceKind {
        fn stops_upstream(self) -> bool {
            matches!(self, Self::Mapped | Self::Generator)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) struct MockSource {
        kind: SourceKind,
        remaining: u8,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) struct MockPending {
        pub(super) writes: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(super) enum StreamEvent {
        NextOk,
        NextErr,
        Stop,
        NotePending { writes: bool },
        TakePending,
        Drain,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum StreamOut {
        Row,
        Eof,
        Err,
        Stopped,
        Drained,
        Noted,
        TookPending(bool),
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    #[expect(clippy::struct_excessive_bools, reason = "predates the lint")]
    pub(super) struct StreamModel {
        pub(super) state: StreamState<u8, MockSource, MockPending, bool>,
        initial_held: bool,
        initial_completing: bool,
        pub(super) upstream_stopped: bool,
        completing_remaining: u8,
        pub(super) error_seen: bool,
        notes_done: u8,
        takes_done: u8,
    }

    impl StreamModel {
        pub(super) fn held(rows: u8) -> Self {
            Self {
                state: StreamState::Held(rows),
                initial_held: true,
                initial_completing: false,
                upstream_stopped: false,
                completing_remaining: 0,
                error_seen: false,
                notes_done: 0,
                takes_done: 0,
            }
        }

        pub(super) fn live(kind: SourceKind, remaining: u8, pending: Option<MockPending>) -> Self {
            Self {
                state: StreamState::Live {
                    source: MockSource { kind, remaining },
                    pending,
                },
                initial_held: false,
                initial_completing: kind == SourceKind::Completing,
                upstream_stopped: false,
                completing_remaining: if kind == SourceKind::Completing {
                    remaining
                } else {
                    0
                },
                error_seen: false,
                notes_done: 0,
                takes_done: 0,
            }
        }

        pub(super) fn is_stopped(&self) -> bool {
            matches!(self.state, StreamState::Stopped { .. })
        }

        pub(super) fn is_terminal(&self) -> bool {
            matches!(
                self.state,
                StreamState::Exhausted { .. } | StreamState::Stopped { .. }
            )
        }
    }

    impl Machine for StreamModel {
        type Event = StreamEvent;
        type Output = StreamOut;

        fn step(
            &mut self,
            event: Self::Event,
            out: &mut Vec<Self::Output>,
        ) -> std::result::Result<(), Disabled> {
            match event {
                StreamEvent::NotePending { writes } => {
                    if self.notes_done >= 1 {
                        return Err(Disabled);
                    }
                    self.notes_done += 1;
                    self.state.add_pending(MockPending { writes }, |c, n| {
                        c.writes |= n.writes;
                    });
                    out.push(StreamOut::Noted);
                    Ok(())
                }
                StreamEvent::TakePending => {
                    if self.takes_done >= 1 {
                        return Err(Disabled);
                    }
                    self.takes_done += 1;
                    let took = self.state.take_pending().is_some();
                    out.push(StreamOut::TookPending(took));
                    Ok(())
                }
                StreamEvent::NextOk => match &mut self.state {
                    StreamState::Stopped { .. } => Err(Disabled),
                    StreamState::Exhausted { .. } => {
                        out.push(StreamOut::Eof);
                        Err(Disabled)
                    }
                    StreamState::Held(rem) => {
                        if *rem > 0 {
                            *rem -= 1;
                            out.push(StreamOut::Row);
                        } else {
                            self.state.mark_stopped(true);
                            out.push(StreamOut::Eof);
                        }
                        Ok(())
                    }
                    StreamState::Live { source, .. } => {
                        if source.remaining > 0 {
                            source.remaining -= 1;
                            if source.kind == SourceKind::Completing {
                                self.completing_remaining = source.remaining;
                            }
                            out.push(StreamOut::Row);
                        } else {
                            self.state.exhaust_live(|p| p.writes, false);
                            out.push(StreamOut::Eof);
                        }
                        Ok(())
                    }
                },
                StreamEvent::NextErr => match &self.state {
                    StreamState::Live { .. } => {
                        self.state.mark_stopped(false);
                        self.error_seen = true;
                        out.push(StreamOut::Err);
                        Ok(())
                    }
                    StreamState::Held(_)
                    | StreamState::Exhausted { .. }
                    | StreamState::Stopped { .. } => Err(Disabled),
                },
                StreamEvent::Stop => match &self.state {
                    StreamState::Stopped { .. } => Err(Disabled),
                    StreamState::Exhausted { .. } => {
                        self.state.mark_stopped(false);
                        out.push(StreamOut::Stopped);
                        Ok(())
                    }
                    StreamState::Held(_) => {
                        self.state.mark_stopped(true);
                        out.push(StreamOut::Stopped);
                        Ok(())
                    }
                    StreamState::Live { source, .. } => {
                        if source.kind == SourceKind::Completing {
                            self.completing_remaining = 0;
                            self.state.exhaust_live(|p| p.writes, false);
                            self.state.mark_stopped(false);
                        } else {
                            let stops_upstream = source.kind.stops_upstream();
                            let _ = self.state.stop_live();
                            if stops_upstream {
                                self.upstream_stopped = true;
                            }
                        }
                        out.push(StreamOut::Stopped);
                        Ok(())
                    }
                },
                StreamEvent::Drain => match &self.state {
                    StreamState::Stopped { .. } | StreamState::Exhausted { .. } => Err(Disabled),
                    StreamState::Held(_) => {
                        let _ = self.state.stop_held();
                        out.push(StreamOut::Drained);
                        Ok(())
                    }
                    StreamState::Live { source, .. } => {
                        if source.kind == SourceKind::Completing {
                            self.completing_remaining = 0;
                        }
                        self.state.exhaust_live(|p| p.writes, false);
                        out.push(StreamOut::Drained);
                        Ok(())
                    }
                },
            }
        }

        fn invariant(&self) -> std::result::Result<(), &'static str> {
            if self.state.is_held() != self.initial_held {
                return Err("IsHeldChangedAcrossLifecycle");
            }
            match &self.state {
                StreamState::Held(_) => {
                    if self.state.pending().is_some() || self.state.settle_due(|p| p.writes, false)
                    {
                        return Err("HeldCarriesPendingOrSettle");
                    }
                }
                StreamState::Exhausted { .. } => {
                    if self.state.pending().is_some() {
                        return Err("ExhaustedCarriesPending");
                    }
                }
                StreamState::Stopped { was_held } => {
                    if *was_held != self.initial_held {
                        return Err("StoppedWasHeldMismatch");
                    }
                    if self.state.pending().is_some() || self.state.settle_due(|p| p.writes, false)
                    {
                        return Err("StoppedCarriesPendingOrSettle");
                    }
                    if self.initial_completing && !self.error_seen && self.completing_remaining > 0
                    {
                        return Err("CompletingStoppedWithWorkRemaining");
                    }
                }
                StreamState::Live { .. } => {}
            }
            Ok(())
        }
    }

    impl Explore for StreamModel {
        fn events(&self, out: &mut Vec<Self::Event>) {
            if self.notes_done < 1 {
                out.push(StreamEvent::NotePending { writes: true });
            }
            if self.takes_done < 1 {
                out.push(StreamEvent::TakePending);
            }
            if !self.is_stopped() {
                out.push(StreamEvent::Stop);
            }
            if !self.is_terminal() {
                out.push(StreamEvent::NextOk);
                out.push(StreamEvent::Drain);
                if matches!(self.state, StreamState::Live { .. }) {
                    out.push(StreamEvent::NextErr);
                }
            }
        }

        fn transition(
            &self,
            event: &Self::Event,
            next: &Self,
            _out: &[Self::Output],
        ) -> std::result::Result<(), &'static str> {
            if self.is_stopped() && !next.is_stopped() {
                return Err("LeftStoppedState");
            }
            if matches!(event, StreamEvent::NextErr) && !next.is_stopped() {
                return Err("ErrorDidNotStopStream");
            }
            if matches!(self.state, StreamState::Exhausted { .. })
                && matches!(next.state, StreamState::Live { .. } | StreamState::Held(_))
            {
                return Err("ExhaustedReopened");
            }
            Ok(())
        }

        fn quiet(&self) -> std::result::Result<(), &'static str> {
            if self.is_stopped() && self.notes_done == 1 && self.takes_done == 1 {
                Ok(())
            } else {
                Err("UnexpectedDeadlock")
            }
        }
    }

    impl Fair for StreamModel {
        type Class = StreamEvent;

        fn fairness(&self, event: &Self::Event) -> Option<Self::Class> {
            Some(*event)
        }

        fn strong(_class: &Self::Class) -> bool {
            false
        }
    }
}

#[test]
fn kla_stream_state_safety_reachability_and_liveness() {
    use kla::Property;
    use stream_kla_model::{MockPending, SourceKind, StreamModel};

    let props = [
        Property::eventually("EventuallyTerminal", |m: &StreamModel| m.is_terminal()),
        Property::eventually("EventuallyStopped", |m: &StreamModel| m.is_stopped()),
        Property::settles("StoppedSettles", |m: &StreamModel| m.is_stopped()),
        Property::steps_settle("StoppedIsAbsorbing", |a: &StreamModel, b: &StreamModel| {
            !a.is_stopped() || b.is_stopped()
        }),
    ];

    let held = StreamModel::held(2);
    let stats = kla::checker(held.clone()).exact().check().unwrap();
    assert!(stats.distinct > 3);
    kla::checker(held).exact().live(&props).unwrap();

    for kind in [
        SourceKind::Produced,
        SourceKind::Completing,
        SourceKind::Generator,
        SourceKind::Mapped,
    ] {
        let init = StreamModel::live(kind, 2, Some(MockPending { writes: true }));
        let stats = kla::checker(init.clone()).exact().check().unwrap();
        assert!(stats.distinct > 5);
        kla::checker(init.clone()).exact().live(&props).unwrap();

        assert!(
            kla::checker(init.clone())
                .exact()
                .find(|m, _| matches!(m.state, StreamState::Exhausted { settle: true }))
                .unwrap()
                .is_some(),
            "Exhausted must preserve settle_due from writing Live pending"
        );
        assert!(
            kla::checker(init.clone())
                .exact()
                .find(|m, _| m.error_seen
                    && matches!(m.state, StreamState::Stopped { was_held: false }))
                .unwrap()
                .is_some(),
            "Live error must transition to Stopped"
        );
        if matches!(kind, SourceKind::Mapped | SourceKind::Generator) {
            assert!(
                kla::checker(init)
                    .exact()
                    .find(|m, _| m.upstream_stopped && m.is_stopped())
                    .unwrap()
                    .is_some(),
                "Mapped/Generator Stop must stop upstream"
            );
        }
    }
}
