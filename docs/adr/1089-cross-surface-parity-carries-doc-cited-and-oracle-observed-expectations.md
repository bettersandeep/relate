---
type: adr
area: surface
claim: d26c4add3aadbfda3f2680ee0ac65881a13bcdfc
date: 2026-12-31
deciders: Relate maintainers
name: 1089-cross-surface-parity-carries-doc-cited-and-oracle-observed-expectations
status: proposed
tags:
  - conformance
  - parity
  - semantics
  - testing
title: Cross-surface parity may carry committed, doc-cited expectations beside the Rust-API reference
REFERENCES:
  - "[[adr/0002-cypher-25-semantic-target]]"
  - "[[adr/0865-lone-surrogate-escape-in-string-literals]]"
  - "[[adr/1027-a-token-name-is-never-empty-or-null-byte-bearing]]"
  - "[[adr/1054-one-scenario-set-runs-on-every-surface-and-is-compared-with-the-rust-api]]"
  - "[[adr/1056-result-counters-and-notifications-join-the-cross-surface-parity-outcome]]"
---

# ADR-1089: Cross-surface parity may carry committed, doc-cited expectations beside the Rust-API reference

## Context

[ADR-1054](./1054-one-scenario-set-runs-on-every-surface-and-is-compared-with-the-rust-api.md)
runs one scenario set on every surface and compares each outcome with a
reference taken only from the Rust API; it defers Bolt until a decoding
client exists. That design catches a surface drifting from the engine. It
cannot catch the engine being wrong, because the reference is the engine's
own current answer.

A string-semantics corpus needs the second kind of check. Strings are where
surfaces disagree about encoding (lone surrogates, invalid UTF-8, NUL,
normalization forms), and where the engine's answer is itself the thing
under test. An expectation regenerated from the engine would bless
whatever it does today.

Two sources can decide an expected value without the engine. The documented
semantics decide some cases: a lone surrogate escape reads as U+FFFD
([ADR-0865](./0865-lone-surrogate-escape-in-string-literals.md)),
identifiers compare code point by code point, an empty or NUL-bearing token
name is refused
([ADR-1027](./1027-a-token-name-is-never-empty-or-null-byte-bearing.md)),
`normalize()` follows its documented forms. Where the documents are silent,
[ADR-0002](./0002-cypher-25-semantic-target.md) makes Neo4j under
`CYPHER 25` the authority.

## Decision

The parity kit gains a second kind of expectation, committed beside the
Rust-API reference and never produced by it.

- **The corpus** is `testing/relate-test-support/parity/strings.json`, read
  by every runner like the scenario set of ADR-1054. Each case carries a
  statement, parameters, and an expectation of exactly one of three kinds.
- **Documented.** The documented semantics decide the value. The case
  commits the expected value and cites the document section that decides it.
- **Observed.** The documents are silent, so live Neo4j under `CYPHER 25`
  decides. The case commits the query, the observed result, the Neo4j
  version and a one-line rationale. Neo4j is never a CI dependency: only the
  committed values are used, and refreshing one is a human act outside CI.
- **Undecided.** Neither source can decide. The case runs on every surface
  and only cross-surface equality is asserted. Its answers print in a loud
  summary on every run. An undecided case is never skipped and never put on
  an allowlist; it stays undecided until a documented or observed
  expectation replaces it.
- **Bolt joins the kit** as a `Surface::Bolt` variant, closing the Bolt
  deferral of ADR-1054, with its own minimal normalizer and distinction
  tests under the same rules as the other surfaces.
- **Lone surrogates and invalid UTF-8 on Bolt and HTTP** are recorded as
  observed behaviour only, in the corpus, until a separate decision makes
  them documented errors. This ADR does not change any surface's behaviour.
- **Per-surface carried fields.** A comparison field counts as not carried
  on a surface only where that surface's own spec
  (`docs/api/<surface>/spec.md`) says its envelope does not carry it; the
  capability table cites the spec line. A field a spec promises and the
  surface omits is a defect and stays red, never a capability. Every
  uncompared field prints per case in the run summary (surface, field, case
  id, and the excusing capability or known divergence). The judge still
  fails on any divergence in a cell, row, column, message or a carried code.
  Existing shrink-only known divergences keep their own table and are not
  widened. A gap shrinks when its fix lands (Bolt's status in a failure
  summary; the Neo4j code on HTTP).
- **The gate row** for cross-surface parity in the verification-gates table
  is amended to name the corpus, the three expectation kinds and Bolt.
- **Failure messages carry rule, fix and escalation.** A failure names the
  case, the surface and the field. It states that changing an `expected`
  needs a doc citation or a Neo4j observation, never the engine's output,
  and that an undecided case or a disagreement between the documents and
  Neo4j goes to the human driver.
- **The gate proves it can fail.** A self-test per divergence kind mutates
  one expectation or outcome and asserts the matching typed divergence, so
  an `expected` that no surface can fail against is caught.

## Alternatives considered

- **Amend ADR-1054 to allow other reference sources.** Rejected: it is
  accepted and immutable; this ADR extends it and leaves a note there.
- **No oracle: compare surfaces with the Rust API only.** Rejected: it
  passes when every surface agrees on a wrong answer, which is the failure
  a string corpus exists to find.
- **Query live Neo4j in CI.** Rejected: it makes a third-party server a
  dependency of every lane and makes results move with its releases.
- **Regenerate expectations from the engine.** Rejected: it turns the
  expectation into a copy of the answer under test.

## Consequences

- A wrong engine answer on a string case fails against a value the engine
  did not write, and a surface that drifts still fails against the
  Rust-API reference.
- Every non-engine expectation has a citation or an observation record, so
  a reviewer can check a changed `expected` against its source.
- A field a surface does not carry is excused only by its own spec and is
  listed on every run, so a capability cannot hide a defect.
- Undecided cases are visible on every run and cannot quietly become
  skips; each is a standing question for the human driver.
- Bolt parity needs a decoding client in the test lane; its cost is
  measured on the implementing change.
- Observed Neo4j values can go stale when Neo4j changes; the recorded
  version says which release they describe.
- This ADR lands alone; the corpus, the Bolt variant and the row
  amendment follow in the implementing change.
