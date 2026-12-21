---
type: adr
area: cypher
claim: 822618384a283a9b8c08039a9c7865148393d04f
date: 2026-12-21
deciders: Relate maintainers
name: 1000-gqlstatus-follows-the-standard-one-status-table-records-neo4j-differences
status: proposed
tags:
  - conformance
  - errors
title: GQLSTATUS follows the GQL standard; one status table records Neo4j differences
REFERENCES:
  - "[[adr/0116-fixed-namespaces-community-edition-semantics]]"
  - "[[adr/0232-network-surfaces-charter]]"
  - "[[adr/0308-absent-parameter-fails-before-execution]]"
  - "[[adr/0502-typed-c-abi-v2]]"
  - "[[adr/0742-bolt-read-access-mode]]"
  - "[[adr/0996-one-limits-table-is-the-single-source-of-every-implementation-limit]]"
---

# 1000: GQLSTATUS follows the GQL standard; one status table records Neo4j differences

## Context

Every failure Relate reports carries a GQLSTATUS on four surfaces (Rust
`ErrorInfo`, HTTP `errors[].code`, Python `.gql_status`, the C ABI error JSON
and the clients over it). Two things are wrong with the codes today.

- **Some codes are mis-assigned by both references.** Every syntax-class
  failure gets `42N06`, including static type checks and runtime temporal
  parse failures. Neo4j's public GQL error page gives `42N06` another meaning
  (an unsupported action on a composite database) and names the syntax code
  `42001`. The same page gives `42N02` as "writing in read access mode" and
  `42N51` as "invalid parameter"; Relate uses `42N02` for both.
- **There is no stated rule.** A code is whatever a literal in
  `classification.rs`, `nested_class.rs` or an HTTP file says: 30 distinct
  literals in the error mapping plus three written inline in HTTP. No row
  records whether a code is the standard's, Neo4j's, or Relate's own, so a
  difference from Neo4j is never a decision on record.

A live differential run against Neo4j (four generated corpora) found 5,516
statements both engines reject with different GQLSTATUS. The largest groups,
Neo4j against Relate: `42001` vs `42N06` (1,641), `22007` vs `42N06` (1,222),
`22007` vs `22G03` (1,197), `22007` vs `42000` (642), `22G03` vs `42N06`
(240). The `22007` rows are temporal parse failures; Neo4j sends the
standard's "invalid datetime format".

Sources are public only: Neo4j's published GQL status-code page and the
public GQL status listing.

## Decision

1. **The target of every GQLSTATUS is the standard's code.** Neo4j-only
   subclasses (`N`, `I`) are used only where Neo4j documents one and the
   standard has none. A difference between Neo4j's observed code and the
   target is allowed but must be recorded.
2. **One status table.** One closed enum, `GqlCondition`, with one variant per
   failure condition and no wildcard, and one `const fn row(condition)` giving:
   the target `gql_status`; a `source` (`Standard`, `Neo4jDocumented`,
   `RelateDefined`); and an optional `neo4j` difference (`gql_status`, `scope`,
   `reason`) set only when Neo4j's observed code differs. Everything that
   assigns a code projects from the table and holds no literal of its own: the
   error mapping, the nested-class tokens, the argument-fault and truncation
   sub-tables, and the HTTP codes. A unit test refuses a five-character error
   class literal outside the table; a generated `docs/reference/gqlstatus.md`
   renders the rows and a check fails on a hand edit. Notification codes
   (classes `00` and `01`) are a separate table and out of scope.
3. **`neo4j_code` is untouched.** Drivers branch on it.
4. **Limit codes belong to ADR-0996.** Limit refusals keep their current
   code in every slice this ADR governs.

### Code changes (all take effect together, with their slices)

| Condition | Today | Target | Neo4j differs |
| --- | --- | --- | --- |
| parser: unexpected or invalid token | `42N06` | `42001` | no |
| static semantic rejection | `42N06` | `42001` | no |
| static type rejection, operators and prefix operators | `42N06` | `42001` | no |
| static type rejection, function arguments | `42N06` | `42001` | yes: `22G03` (open question D3) |
| temporal text that does not parse | `42N06`, `22G03`, `42000` | `22007` | no |
| temporal field value out of range | `42N06`, `22G03` | `22000` unless a public listing names a datetime-field code | to confirm |
| schema and data statements mixed | `42000` | `25G02` | no |
| `CALL ... IN TRANSACTIONS` inside an explicit transaction | `42000` | `25000` | yes: `25N17` |
| namespace change inside a transaction | `42000` | `25000` | no |
| begin while a transaction is active | `42000` | `25G01` | no |
| write in a read-only transaction or mode | `42N02` | `25G03` | yes: `42N02` (the AccessMode neo4j code stays) |
| commit or rollback with no transaction | `42000` | `25000` | yes: `25N05` |
| missing parameter | `42N02` | `42N51` | no |
| malformed HTTP request body | `42N06` | its own row (open question D4) | not a Cypher error |
| runtime value-type fault | `22G03` | `22G03` | yes for some functions: `22N38` |

`25G01` and `25G03` are to be confirmed from a public GQL listing before
acceptance; if they cannot be, the target is `25000`. `42N90`, `42N91` and
`42NFF` keep their values and move into the table as rows.

There is no separate code for "unexpected token" on the wire: Neo4j nests its
`42I06` under a top-level `42001`, Relate has no cause chain, so the top-level
code is the contract.

## This change is BREAKING

It changes the GQLSTATUS value of the errors listed above.

- **Affected:** the HTTP `errors[].code`; the Python `gql_status`; the C ABI
  error JSON `gql_status` and the JavaScript, Go, Java, Swift and .NET clients
  over it; the Rust `ErrorInfo.gql_status`. Callers that match on a changed
  code must change.
- **Unaffected:** Bolt (its FAILURE carries only the `neo4j_code` and a
  message, and the negotiated dialect predates GQL error fields); MCP, WASM and
  the CLI (none expose an error GQLSTATUS); every `neo4j_code`; every message.

Each slice that changes codes says so in its PR description, names these
surfaces, updates the specs and client skill references that quote a code,
and carries a changelog fragment. The owner approves this ADR before it is
accepted.

## Open questions for the owner

- **D1.** Collapse every compile-time syntax-class rejection to `42001`.
- **D2.** The class-25 targets, with `25G01` and `25G03` confirmed from a
  public listing or replaced by `25000`.
- **D3.** Function-argument type rejection: the standard-style `42001`
  (decided before execution) or Neo4j's `22G03` recorded as a non-standard
  choice.
- **D4.** The code of a malformed HTTP request body (a request error, not a
  Cypher one).

## Later references

On acceptance, add a **Later references** note to each accepted ADR whose text
quotes a code this ADR changes: 0502 (the C ABI error fields), 0232 (the
network surfaces' code table), 0308 and 0742 (`42N02`) and 0116 (namespace
codes). Not part of the proposal that adds this ADR.

## Alternatives considered

- **Fix per-site literals one at a time.** Rejected: that is how `42N06`
  spread; nothing would record a deliberate difference.
- **Match Neo4j everywhere, or change `neo4j_code` too.** Rejected: its page
  documents its own deviations, and drivers branch on `neo4j_code`.

## Consequences

- A difference from Neo4j is a row with a scope and a reason; an offline
  snapshot of Neo4j's answers (a ratchet that only shrinks) and the nightly
  live differential measure what remains.
- Clients that matched `42N06`, `42N02` or `42000` for these conditions break
  once; the table above is the migration.
- Not covered: Bolt GQL error fields, error GQLSTATUS on MCP/WASM/CLI, cause chains.
