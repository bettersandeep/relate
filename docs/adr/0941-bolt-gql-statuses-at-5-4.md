---
type: adr
area: surface
claim: fbf097d4679c3aeaa29dc50d396dfb4bf716d11f
name: 0941-bolt-gql-statuses-at-5-4
status: accepted
tags:
  - bolt
  - observability
title: Bolt 5.4 carries a `statuses` list beside the legacy notifications
REFERENCES:
  - "[[adr/0363-query-notifications]]"
  - "[[adr/0484-bolt-5-4]]"
---

# ADR-0941: Bolt 5.4 carries a `statuses` list beside the legacy notifications

## Context

ADR-0363 decision 11 puts the statement's notifications on the SUCCESS that
ends a result as a `notifications` list of five-key entries (`code`,
`title`, `description`, `severity`, `category`), and ADR-0484 negotiates
Bolt 5.4, whose only notification shape is that legacy list.

The Neo4j drivers build their GQL status objects in one of two ways. When
the ending metadata carries a `statuses` list they read it as sent. When it
does not, they synthesize one status object per legacy entry and cannot
recover a specific status: the Python driver (6.1.0 and 5.28.8) fixes `01N42`
(warning, unknown warning) for severity `WARNING` and `03N42` (informational,
unknown notification) otherwise, reading only `description`, `title`,
`category`, `severity`, `position` and `neo4j_code` from the entry. The Go
driver (5.28.5 and 6.0.0) reads `statuses` the same way; the Java driver
(5.28.5 and 6.3.0) reads it only at a newer Bolt version and keeps the
legacy synthesis at 5.4, and the Python 5.15 and 4.4 drivers predate GQL
status objects. A `gql_status` key added to a
legacy entry is never read. The engine already knows the specific status of
every notification it raises (`01N50`, `01N51`, `01N52` for an unknown label,
relationship type and property key, and the rest of the vocabulary), and the
CLI, the HTTP surface and the C ABI report it, so over Bolt every warning
reads as `01N42` in a driver's `gql_status_objects`.

## Decision

1. **An additive `statuses` key on the ending SUCCESS.** The SUCCESS that
   ends a result (the PULL or DISCARD with `has_more == false`) carries a
   `statuses` list **only when the statement has notifications after the
   ADR-0484 decision 8 filter, and only on a 5.4 connection**; a 4.4
   connection's summary is exactly what it was. A statement with no notifications sends
   exactly the ending summary it sends today, with no extra key, no extra
   work and no extra bytes.

2. **Entry shape: Neo4j's `statuses` entry.** Each entry is a map with
   `gql_status`, `status_description` and `diagnostic_record`; a notification
   entry also carries `neo4j_code` (the notification code, for example
   `Neo.ClientNotification.Statement.UnknownLabelWarning`) and `title`. The
   `diagnostic_record` carries the three default keys (`OPERATION`,
   `OPERATION_CODE`, `CURRENT_SCHEMA`) and, for a notification, `_severity`
   and `_classification` (the legacy `severity` and `category` values). No
   `_position` is sent, because the front-end retains no source spans
   (ADR-0363 decision 11). `gql_status` is the engine's specific status;
   `status_description` is the same text the legacy `description` carries.
   Each field is derived from the engine's one notification value, so the
   legacy entry and the status entry cannot disagree.

3. **The result status leads.** A driver that finds `statuses` uses the list
   as sent and does not add its own result status, so the list also carries
   the one result status Neo4j sends: `00000` when the result returned rows,
   `02000` (no data) when it has columns but returned no rows, `00001`
   (omitted result) when the statement returns no columns. The order follows
   Neo4j's precedence: no data, then warnings, then success, then
   informational entries, notification order kept within a group.

4. **The legacy `notifications` list stays as it is.** Same key, same five
   keys in the same order, same filter, same omission when empty
   (ADR-0363 decision 11 is unchanged). A driver that reads only the legacy
   list sees no difference; a driver that prefers `statuses` sees the
   specific statuses. The status entries are derived from the filtered
   notification list at the moment the ending SUCCESS is built, so no state
   is stored per statement and no second copy of the vocabulary exists.

5. **No version change.** The negotiated version stays 5.4; no new version
   is offered. The key is additive and unknown ending-metadata keys are
   ignored by every driver that does not read it; the implementation change
   proves it against the official Python, Go and Java drivers, including a
   driver that reads only the legacy list and a 4.4 driver.

## Consequences

- A driver's `gql_status_objects` reports `01N50`, `01N51` and `01N52` and
  the other specific statuses over Bolt, as it does against a server that
  speaks a newer version.
- Cost lands only on statements that have notifications: one extra list of
  at most the notification count plus one result status, built from the
  list already in hand and dropped with the summary. A statement without
  notifications pays nothing.
- The five-key legacy entry shape and `docs/api/bolt/spec.md`'s
  Notifications section stay true for the legacy list; the section gains the
  `statuses` key description and the protocol tests gain the new shape.
- The shape is Neo4j's, but Neo4j sends `statuses` at newer Bolt versions;
  at 5.4 it is a Relate extension that the Python and Go drivers read without
  a version check. A driver that gates the key by negotiated version (the
  Java driver) keeps the legacy synthesis and keeps reporting `01N42`; the
  specific status is still on the legacy entry's `code`.
- The result status needs the row and column facts the ending SUCCESS
  already has at the PULL: the buffered result's column count and row count.

## Alternatives rejected

- **Offer a newer Bolt version.** Negotiating a version whose handshake and
  message set the server does not speak is a larger, riskier change than one
  additive key, and was ruled out for this change.
- **Close it as a driver limitation.** The status is known and one key
  carries it; leaving every warning at `01N42` hides the specific status
  from every Bolt client that could use it.
- **Add `gql_status` to the legacy entry.** Verified not to work: the
  official driver never reads that key from a legacy entry.

## Later references

- [ADR-1018](./1018-bolt-6.md) moves the `statuses` list into the Bolt 6.0
  dialect as the only summary form (6.0 drops the legacy `notifications`
  list) and leaves the 5.4 shape this ADR decided unchanged.
