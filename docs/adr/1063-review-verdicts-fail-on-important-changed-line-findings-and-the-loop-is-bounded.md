---
type: adr
claim: 887de0c60bca65a994641251db1c3313ef1ea276
area: infra
date: 2026-12-28
deciders: Relate maintainers
name: 1063-review-verdicts-fail-on-important-changed-line-findings-and-the-loop-is-bounded
status: accepted
tags:
  - review
  - ci
title: Review verdicts fail only on important findings in changed lines, and the review loop is bounded
REFERENCES:
  - "[[adr/0258-automated-pr-reviews]]"
  - "[[adr/0354-nits-collapsed-appendix-not-threads]]"
  - "[[adr/0271-stellar-review-deterministic-pipeline]]"
---

# ADR-1063: Review verdicts fail only on important findings in changed lines, and the review loop is bounded

## Context

The three review lanes (stellar, rust-review, security-review) fail the
check on any Critical, High or Medium finding (ADR-0258; stellar's blocker
and medium, ADR-0354). The merge bar in AGENTS.md is narrower: fix
blockers, criticals, highs and Mediums that are bugs; defer the rest to a
review-tasks ticket. The gap is paid by hand on every pull request: the
check is red for structural or cleanup Mediums that are deferred anyway,
for findings in code the pull request did not touch, and for the same
finding re-reported in every round. One pull request failed a rust-review
on a single Low; another was flagged for file structure it never touched;
the stellar ledger re-reports resolved findings verbatim on later heads.
A check that is red for reasons the merge bar does not count trains
everyone to read it as noise.

## Decision

The verdict computes the merge bar mechanically, and the loop is bounded.

**Class and scope.** Every finding carries two facts.

- `class` (`important`, `cleanup` or `nit`) is assigned by the reviewing
  model. A Critical or High is always important: the model cannot
  downgrade it. A Medium is important when it is a bug (a wrong result, a
  crash, a leak, data loss, a security hole, a broken contract or gate)
  and cleanup when it is structure, duplication, naming or polish. A
  finding with no class, or an unknown one, is important: a missing
  field fails closed, never passes.
- `scope` (`changed` or `pre-existing`) is computed, never claimed. It is
  derived from the pull request diff's changed line ranges against the
  merge base, by the same anchoring the stellar ledger already uses for
  its units: a finding is `changed` when its line range intersects an
  added or modified line, and `pre-existing` otherwise. A `scope` the
  model writes is ignored (a disagreement with the computed value is
  logged as a signal about the model, never a verdict input), so a real
  bug on a changed line cannot be mislabelled into a pass.

**Verdict.** A finding fails the check when it is important, in changed
lines, and meets its lane's severity policy, one table:

| Lane | Fails on (important, changed lines) |
| --- | --- |
| stellar | blocker |
| rust-review | Critical, High, Medium bug |
| security-review | Critical, High and every Medium, whatever its class |

Security stays strict: any Medium or above in changed lines fails, bug or
not. Everything else is still posted and never fails: a cleanup Medium is
tagged `[Cleanup]`, a nit `[Nit]`, a pre-existing finding `[Pre-existing]`.
The tag leads the finding line, so the pull request shows what was
decided and a reader can still act on it. A partial or timed-out review
still fails (it may have missed an important finding).

**Bounded loop.** The ledger's round counter drives three limits.

- From round 3 on, a review covers only the delta since the last reviewed
  head. The delta is matched by patch content, so an amended or squashed
  push (every fix round here amends one commit) does not fall back to a
  full review of the whole pull request.
- A finding already posted on the pull request is never posted again: the
  ledger matches on the same finding id, or on the same file and the same
  class of problem, and carries the earlier finding instead of printing a
  new one.
- After N rounds (`REVIEW_ROUND_CAP`, default 3), only a new important
  finding in changed lines can fail the check. A finding carried from an
  earlier round no longer does: it is listed in the summary as waived by
  the cap, so it stays visible and is never silently dropped.

## Alternatives considered

- **Let the model say `scope`.** Rejected: a mislabelled real bug would
  pass the check; the diff already decides the fact deterministically.
- **Drop nits and cleanup findings instead of posting them.** Rejected:
  the recurrence loop and the deferred-findings ticket need them
  (ADR-0354's reasoning); only their power to fail the check goes.
- **One severity threshold for all lanes.** Rejected: the security lane's
  strictness is deliberate and a table makes each lane's policy a single
  reviewed row.
- **A hard stop after N rounds with no verdict.** Rejected: a new bug
  introduced in round N+1 must still be able to fail the check.

## Consequences

- A red review check means an important finding in the pull request's own
  changes; deferred structural findings no longer need a manual dismissal.
- A model that tags a real bug `cleanup` can still pass a Medium in the
  rust and stellar lanes; Critical, High and every security finding are
  immune. The merge-time reviewer still reads the posted `[Cleanup]` list.
- After the cap a carried important finding stops failing; the waiver line
  makes that visible. Raising N, or the cap's absence, is a reviewed change.
- The findings schema gains `class`; the deterministic scope needs the
  changed line ranges the poster already has.
- A seeded test per row pins the behaviour: a High on a changed line fails
  even when the model tags it `pre-existing`; a nit, a cleanup Medium and a
  pre-existing finding pass; a re-posted finding is suppressed; round 4
  fails only on a new important finding.
- ADR-0258 and ADR-0354 stay accepted; each gains a **Later references**
  note with this ADR's implementation change.
