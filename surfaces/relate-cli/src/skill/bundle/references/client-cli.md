# CLI feedback reports

## Install

Nothing extra: both feedback commands are built into the `relate` binary in
every bundle. In agent mode `agent-feedback` appears in `relate --help`
(`feedback` is the person's own command and is not listed there).

## The agent flow: draft, ask, send

A report is the person's decision, never yours. On friction in a session — a
command that failed, a wrong expectation, a missing capability — follow these
steps in this order:

1. **Draft.** Write a concise report: the observed problem, the failed
   attempts it caused, and the improvement you suggest.
2. **Ask.** Show the draft to the person and ask for explicit approval.
3. **Send — only after that approval** — with the full structural invocation:

```bash
relate agent-feedback \
  --category unclear_error \
  --expected "the info command to print the version" \
  --observed "it printed help instead" \
  --command info
```

An unapproved draft is dropped, never sent. Do not use the person's
one-liner (`relate feedback "…"`): that command is the person's own GitHub
issue form, exists only in their interactive run, and sends nothing.

`--category` defaults to `friction`; the other values are `unclear_error`,
`unexpected_behavior`, and `missing_capability`. `--expected` and
`--observed` are required. `agent-feedback` prints one JSON outcome line on
stdout: `{"outcome": ..., "reason": ..., "request_id": ..., ...}`. Exit
codes: **0** only when the report was sent, **1** when it was not sent
(locally rejected, the send failed or timed out, or no grant is recorded), **2**
for a usage error. Every outcome carries a plain `message` (also on stderr)
saying whether it went out; `DO_NOT_TRACK` does not block a granted send. A locally rejected report records no payload in the local
receipt.

## The grant comes first

The send carries no permission of its own: `agent-feedback` requires the
person's live standing grant, and without one it refuses with `not_enabled`
(exit 1) naming `relate feedback enable`. `relate serve --mcp` exposes the same
pipeline as the `submit_feedback` MCP tool under the same standing grant
(emitting `surface: "mcp"`). The grant is the person's act at a
terminal — ask them to run:

```bash
relate feedback enable   # authorize agent reports for 30 days
```

The CLI also asks the person directly, one line, default **yes** (an empty
answer or `y`/`yes` grants; any other answer declines): once on their first
interactive feedback command, and on `skill install` and `relate upgrade`
runs — once per 30-day window, so a lapsed or declined grant is asked about
again near its end. An opted-out telemetry ladder suppresses the ask
entirely. Never try to grant it yourself: the agent-mode command does not
exist, and a piped `enable` is refused.

Agent-mode error output also points here: an agent run's diagnostics carry a
one-line hint to this flow, exactly once per run — prefilled with the failing
command and its error code when the CLI knows them (closed-set values only),
worded by the grant (a live grant gets the draft → ask → send instruction
with that command; no grant gets the `relate feedback enable` pointer, never
a draft it cannot send). `relate agent-context` carries the same synopsis in its `Feedback:`
block, and agent-mode `relate --help` ends with one pointer line.

## Opt in your own agents (REL8-1734)

A person who wants their agents to report friction pastes this into the
project's `AGENTS.md` or `CLAUDE.md`. It is opt-in: the snippet only
instructs; the send still needs the person's grant and per-draft approval.

```markdown
When a `relate` command fails, errors confusingly, or behaves differently
from its `--help` or the relate skill: draft one sentence each for
`--expected` and `--observed` (no secrets, hosts, paths, Cypher, or pasted
output), show me the draft, and send it with `relate agent-feedback` only
after I approve. If it answers `not_enabled`, tell me I can run
`relate feedback enable` — never work around it.
```

## Gotchas

- **A PROFILE operator names the index that served it (ADR-0957):** its `Details` text carries `served by :Person(name)` (RANGE or TEXT index) or `served by <index name>` (POINT, FULLTEXT, VECTOR), and an operator no index served carries none, so read the plan, not the timing, to see whether an index was used.
- **A label, relationship type or property key is never empty or null-byte-bearing (ADR-1027):** `CREATE (:``)`, `n.`` ` and every other spelling in the query text fail as a syntax error (`42I11`, `'' is not a valid token name…`) at the name before anything runs, reads included, and so does an empty key in a bound map (`SET n += $m`, `CREATE (n $m)`). Map-literal keys, aliases and `n[$k]` stay accepted.
- **Ask before every send.** The recorded grant is consent for the channel,
  not approval of *this* draft; an unapproved draft is never sent.
- **Free text is validated and redacted before any send.** Emails, URLs, host
  names, IP addresses, file paths, data filenames, secrets, Cypher snippets
  and pasted output are rejected whole (never rewritten); a port-less token
  in a known procedure namespace (`apoc.…`, `gds.…`, `db.ontology.…`) is an
  identifier, not a host name — a token with an explicit port is always
  assessed as a host; the one exception
  is a documentation link to this project's own docs or repository, by path
  (`relatedb.ai/<path>`, `github.com/relatedb/relate/<path>`), or to the
  Neo4j Cypher manual (`neo4j.com/docs/`). A bare host URL with no path
  (`relatedb.ai`, `github.com/relatedb/relate`) is refused. `--expected` and
  `--observed` are at most 255 bytes.
- **Optional fields are dropped, not refused.** `--command` survives only for
  a visible command path; `--error-code` only for a code name in the CLI's
  exit table (`fatal_error`, `usage_error`, `conflict`, `validation_error`,
  `timeout`); `--model` only for a lowercase provider-prefixed label (at most
  40 chars). The outcome's `dropped_fields` names what was removed.
- **Nothing is queued.** A report is one synchronous POST with a 2-second
  deadline and no retries; `--request-id` lets a retry keep the same id (and
  the `$insert_id` dedup key) after `failed` or `unknown`.
- **The recorded destination is the consent.** `RELATE_FEEDBACK_ENDPOINT`
  is resolved when the person grants (`relate feedback enable`) and recorded;
  a later environment change cannot divert it, and a different destination
  needs a new grant.
- **Local receipts** — `feedback-receipts.jsonl` in the config directory
  (`$XDG_CONFIG_HOME/relate/` or `~/.config/relate/`) records every rejection
  and send attempt.
- **Fused plan children** — in the `{"plan": …}` machine modes a seek-started
  `MATCH` nests display-only children marked by `FusedInto` (ADR-0622);
  skip them when counting executed operators. They carry no `Rows`/`TimeNs`/`DbHits`.
- **Body children** — a `CALL { … }` (batched or plain) nests its body's
  operators, and a `WHEN … THEN … ELSE` `Conditional` nests one subtree per
  branch, all marked by `BodyOf` (ADR-0681, ADR-0901); they run inside the
  parent operator, so skip them when counting executed operators, and they carry
  no metric block either. A plan-based read-only gate walks them to see a write
  inside a branch or a `CALL` body.
- **Memo counters** — a `PROFILE` table gains a `Memo` column (`hits/probes`,
  `*` when a memo gave up) only when the statement used an expression memo; the
  machine modes carry `MemoProbes`/`MemoHits`/`MemoInserts`/`MemoRefused`/
  `MemoBytes`/`MemoDisabledCount` (and the root's `MemoKinds`) on those operators
  only (ADR-0654). `MemoBytes` is not part of `MemoryBytes`.

Full contract: `docs/api/cli/spec.md` (flag tables, mode gating, exit codes,
environment, state files).
