//! The length ladder of one (s, e) pair: the lengths a partition walk visits,
//! in ascending order, and where it may skip or stop.

use relate_core::{Error, NodeId, Result};

use super::route::Route;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ClosedPolicy {
    Direct,
    SkipToClosed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PositiveGate {
    Unchecked,
    Admitted { closed: Option<u32> },
    Exhausted,
}

pub(super) struct LadderGate {
    pair: (NodeId, NodeId),
    cursor: u32,
    max: u32,
    policy: ClosedPolicy,
    gate: PositiveGate,
}

impl LadderGate {
    pub(super) fn new(pair: (NodeId, NodeId), min: u32, max: u32) -> Self {
        Self {
            pair,
            cursor: min,
            max,
            policy: ClosedPolicy::Direct,
            gate: PositiveGate::Unchecked,
        }
    }

    pub(super) fn skipping_to_closed(pair: (NodeId, NodeId), min: u32, max: u32) -> Self {
        Self {
            policy: ClosedPolicy::SkipToClosed,
            ..Self::new(pair, min, max)
        }
    }

    pub(super) fn next(&mut self, route: &Route<'_>) -> Result<Option<u32>> {
        let s = self.pair.0;
        self.next_with_closed(route, || route.search.closed_min_length(s))
    }

    pub(super) fn next_with_closed(
        &mut self,
        route: &Route<'_>,
        check_closed: impl FnOnce() -> Result<Option<u32>>,
    ) -> Result<Option<u32>> {
        let (s, e) = self.pair;
        self.step_with(
            route.halted(),
            || route.qpp_endpoints_admitted(s, e),
            check_closed,
        )
    }

    pub(super) fn step_with(
        &mut self,
        halted: bool,
        check_endpoints: impl FnOnce() -> Result<bool>,
        check_closed: impl FnOnce() -> Result<Option<u32>>,
    ) -> Result<Option<u32>> {
        let next_len = if halted || self.cursor > self.max {
            None
        } else {
            self.runnable_from(self.cursor, check_endpoints, check_closed)?
                .filter(|&length| length <= self.max)
        };
        match next_len {
            Some(length) => {
                self.cursor = length + 1;
                Ok(Some(length))
            }
            None => {
                self.gate = PositiveGate::Exhausted;
                Ok(None)
            }
        }
    }

    fn runnable_from(
        &mut self,
        from: u32,
        check_endpoints: impl FnOnce() -> Result<bool>,
        check_closed: impl FnOnce() -> Result<Option<u32>>,
    ) -> Result<Option<u32>> {
        if from == 0 {
            return Ok(Some(0));
        }
        let (s, e) = self.pair;
        match self.gate {
            PositiveGate::Exhausted => Ok(None),
            PositiveGate::Admitted { closed } => Ok(Some(closed.map_or(from, |f| from.max(f)))),
            PositiveGate::Unchecked => {
                if !check_endpoints()? {
                    return Ok(None);
                }
                if s != e || self.policy == ClosedPolicy::Direct {
                    self.gate = PositiveGate::Admitted { closed: None };
                    return Ok(Some(from));
                }
                let Some(floor) = check_closed()? else {
                    return Ok(None);
                };
                self.gate = PositiveGate::Admitted {
                    closed: Some(floor),
                };
                Ok(Some(from.max(floor)))
            }
        }
    }
}

/// Outcome of one length-class step inside [`sweep_classes`]: either the class
/// produced `Tally(n)` trails/members (advancing `keep` by `keep.advance(n)`)
/// or the caller requested an immediate `Stop` (e.g. `u128` count overflow).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClassStep {
    Tally(u128),
    Stop,
}

/// Drive a `(s, e)` length-class walk through [`LadderGate::skipping_to_closed`]
/// under `keep`, passing each class its remaining `keep.class_budget(taken)`
/// and stopping once `taken >= keep.target()`, `route.halted()`, the step
/// returns [`ClassStep::Stop`], or no more classes exist.
pub(super) fn sweep_classes(
    route: &Route<'_>,
    (s, e): (NodeId, NodeId),
    keep: super::guard::Keep,
    mut step: impl FnMut(
        u32,
        Option<usize>,
        &mut crate::shortest::class_walk::ClassWalk<'_, '_>,
    ) -> Result<ClassStep>,
) -> Result<()> {
    let max = route.walk_max();
    let Some(mut walk) = crate::shortest::class_walk::ClassWalk::try_new(&route.search, s, e)
    else {
        return Err(Error::internal(
            "shortest-path route: class walk requires bidirectional growth",
        ));
    };
    let mut gate = LadderGate::skipping_to_closed((s, e), route.shape.min, max);
    let mut taken = 0usize;
    let target = keep.target();
    while let Some(length) = gate.next(route)? {
        let ClassStep::Tally(tally) = step(length, keep.class_budget(taken), &mut walk)? else {
            break;
        };
        taken += keep.advance(tally);
        if taken >= target || route.halted() || walk.no_more_classes() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "ladder_tests.rs"]
mod tests;
