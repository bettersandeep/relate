---
type: adr
claim: e0efa58a7de59d3d554d3e4516778cf5725dc2eb
area: infra
date: 2026-12-28
deciders: Relate maintainers
name: 1064-a-weekly-miner-lists-bug-corpus-candidates-from-merged-fixes
status: accepted
tags:
  - testing
  - ci
  - verification
title: A weekly miner lists bug-corpus candidates from merged fixes and files one issue; porting stays with the monthly ladder
REFERENCES:
  - "[[adr/0995-bug-corpus-reinjection]]"
---

# ADR-1064: A weekly miner lists bug-corpus candidates from merged fixes and files one issue; porting stays with the monthly ladder

## Context

[ADR-0995](./0995-bug-corpus-reinjection.md) section 11 says merged fixes
are ported into the corpus weekly. Nothing does the first half of that
sentence: the corpus holds the 17 bugs of its pilot, and no process says
which later fixes qualify. Fix commits, reverts and bug tickets keep
arriving (recent corrections to the engine, the planner and the CI gates
are the examples), and each one that is not recorded is a bug no gate is
ever measured against. The corpus decays into a one-time set.

## Decision

A weekly job lists candidates. It does not port, and it never touches
`testing/bug-corpus/`.

- **Sources.** Commits on the default branch since the last mined commit:
  conventional `fix(` subjects, and reverts (`Revert` subjects). Labels on
  the commit's pull request (a correctness label raises its priority).
  Ticket identifiers found in commit messages are carried along as hints
  for the reader; the job reads no tracker.
- **Filters.** A commit becomes a candidate only if it changes production
  code (not tests, docs, workflows or lockfiles alone) and adds or changes
  at least one test function, because the witness oracle of ADR-0995
  section 3 needs a test that fails with the bug and passes with the fix.
  A fix whose pull request number is already in a `bug.toml`, or recorded
  as retired, is dropped.
- **Output.** One record per candidate: pull request number, fix commit,
  changed production files and components, added test names, production
  diff size, class guess from the label and subject. The job opens or
  updates one issue with the list; the next run replaces the list, so the
  issue never grows. Choosing and porting a candidate is the monthly
  ladder's work (section 2), by a human or a model-drafted port, reviewed
  as section 3 requires.
- **Permissions.** Read-only repository permission, no secret, no token,
  run from the scheduled background lane and by manual dispatch, with a
  condition that survives a cancelled earlier step. It never gates a pull
  request.
- **Out of reach, stated plainly.** A defect with only a ticket and no fix
  commit yet is not seen: the miner reads commits, not a tracker. It
  becomes a candidate in the week its fix merges.

## Alternatives considered

- **Read the tracker for High correctness tickets.** Rejected: it needs a
  token, and the repository creates no secret for a scheduled lane.
- **Open a bot pull request that adds corpus directories.** Rejected: a
  patch that is only the faulty lines needs the port ladder and review;
  a mechanical pull request would add unverified patches.
- **Mine every fix, with no test filter.** Rejected: a fix with no test
  has no witness, so it can only retire.

## Consequences

- A fix that qualifies is listed within a week of merging, and a fix that
  does not qualify is not listed, so the list stays short enough to read.
- The classification is heuristic (subject and label); a missed or
  mislabelled fix is not listed. The corpus owner reads the issue, and
  adds a fix by hand when the heuristic missed it.
- The monthly lane of ADR-0995 section 9 is not built by this decision; the
  list is useful on its own and feeds it when it exists.
- A seeded test pins the filters: a planted fix commit with an added test
  becomes a candidate; one with no production diff, one with no test, and
  one already in the corpus do not.
