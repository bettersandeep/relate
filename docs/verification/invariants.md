# Named verification invariants

This table is the single registry of Relate's top-level invariants. Each
invariant has a stable id, one precise statement, one home, an evidence
class and the checks that touch it. A test, model, proof or gate that
serves an invariant should name its id; the crash-model tests do
(for example `relate/relate-storage/tests/recovery_crash_exhaustive/cut.rs`),
the other checks do not yet, and the
governing decision ([ADR-0964](../adr/0964-named-verification-invariants.md)) makes the reference required
for new checks and for existing checks as they are touched. A change to an
invariant follows that decision.

The table states what is checked today, not what is intended. Where the
repository has no check for an aspect, the gap says so.

## Vocabulary

**Evidence class** — the strongest kind of check that covers the
*statement as written* (a check of a neighbouring property does not count):

| Class | Meaning |
|---|---|
| `unbounded proof` | Proved for all inputs (deductive proof, or a proof harness without input bounds) |
| `bounded-exhaustive` | Every state or input up to a stated bound is checked (kla model checking, Kani with unwind bounds) |
| `sampled` | Checked on examples or generated samples (unit and integration tests, proptest, Jepsen, spec-harness scenarios) |
| `none yet` | No check in the repository |

Today every invariant below is `sampled`. The kla models in the tree are
bounded-exhaustive, but over lifecycle state machines (WAL state, bundle
access, transaction slot, group-commit waiters), not over these statements;
the rows name them as adjacent evidence.

**Write-mode scope** — durability modes from `DurabilityMode`
(`relate/relate/src/lib.rs`, [ADR-0077](../adr/0077-embedded-durability-boundary.md)):
`full` (barrier before acknowledgement), `everysecond` (acknowledge after
apply, background barrier about once a second), `snapshot` (only completed
checkpoints are durable), and `memory` (`:memory:` and the Memory VFS:
nothing survives process exit).

## Summary

| Id | Invariant | Evidence | Home | Escaped bugs |
|---|---|---|---|---|
| INV-DUR-1 | Recovery is a function of the durable WAL prefix | sampled | none yet → spec | 17 |
| INV-DUR-2 | Recovery is idempotent | sampled | none yet → spec | 0 |
| INV-DUR-3 | Checkpoint publication order and acknowledged-commit durability | sampled | partial: durability_crash_model → spec | 3 |
| INV-TXN-1 | Snapshot visibility (SI, eager clause boundary) | sampled | none yet → spec | 8 |
| INV-ORD-1 | Index keys coarsen evaluator order; seeks return a superset the predicate refines | sampled | none yet → type | 7 |
| INV-PLAN-1 | Rewrites and specialized paths preserve semantics | sampled | none yet → spec | 40 |
| INV-MEM-1 | The statement memory meter bounds every allocation path | sampled | none yet → type | 34 |
| INV-CAP-1 | Every cap refuses with a typed error at its documented per-surface limit | sampled | none yet → contract | 8 |
| INV-ERR-1 | Typed errors are never silently swallowed | sampled | contract | 7 |
| INV-SURF-1 | Surface and release parity | sampled | none yet → contract | 108 (upper bound) |
| INV-CONF-1 | Neo4j conformance contract (live Neo4j under `CYPHER 25`, TCK floor) | sampled | contract | 202 |

*Escaped bugs* counts fixed bugs whose primary invariant this is, from an
escaped-bug classification of 555 bugs with a merged fix PR (issue reports
without a PR are excluded). The classification is a maintainer-held
analysis outside the repository; the predicates in
[Appendix A](#appendix-a-bug-mapping) document the method. 434 bugs map
to an invariant; 121 map to none.

The first nine rows are the required set. INV-PLAN-1 and INV-ERR-1 are
the two additions: INV-PLAN-1 because 40 escaped bugs are unsound
rewrites or specialized paths that disagreed with the general path, and
[ADR-0666](../adr/0666-specialized-path-change-verification.md) already
imposes the duty; INV-ERR-1 because "no silent fallbacks" is an
`AGENTS.md` code-shape rule with seven escaped violations and no
mechanical check. Follower apply atomicity is folded into INV-TXN-1
(one escaped bug) rather than kept as its own row.

## Exclusion: experimental Vortex code

The experimental Vortex columnar store and snapshot codec are outside
every invariant, gate and baseline in this table: the `vortex-store`
feature (`relate/relate-executor/Cargo.toml`, `relate/relate-storage/Cargo.toml`),
`relate/relate-executor/src/graph/vortex_store.rs`,
`relate/relate-storage/src/codec/vortex.rs`,
`relate/relate-storage/src/codec/vortex_shard.rs`, `testing/relate-vortex-lab`
and `.github/workflows/vortex-lab.yml`
([ADR-0665](../adr/0665-vortex-columnar-property-store.md),
[ADR-0677](../adr/0677-vortex-publish-closure.md),
[ADR-0703](../adr/0703-vortex-store-preview-gate.md), all proposed). The
exclusion holds until that code is reworked and re-enters through its own
ADR, which names the invariants it must meet.

## INV-DUR-1 — Recovery is a function of the durable WAL prefix

| Field | Value |
|---|---|
| Statement | For every store S and every crash point, `open(S)` either fails with a typed error naming the offending object and changes no durable byte, or returns exactly apply(C, W): C is the newest durably published checkpoint image (manifest plus parts, checkpoint LSN c), and W is every WAL record after c up to the tolerated torn tail. The torn tail is only an incomplete frame at end of file, a run of zero bytes from a frame boundary to end of file ([ADR-1011](../adr/1011-wal-recovery-recovers-torn-segments.md)), an all-zero 8-byte frame header (`[0u8; 8]`) at a frame boundary or an all-zero segment magic (`[0u8; 8]`) on an interpretable active segment even when unsynced bytes follow out of order ([ADR-1028](../adr/1028-wal-recovery-tolerates-out-of-order-zero-header.md)), or a complete final frame failing its checksum at the active segment's end of file ([ADR-0114](../adr/0114-wal-recovery-rejects-undecodable-records.md), `relate/relate-storage/src/wal/scan.rs`); any other invalid frame (a zero-length header with a non-zero checksum field, a zeroed magic or non-zero bytes after a zeroed header in a closed segment, a checksum failure in a closed segment, a checksum-valid frame that does not decode) fails the open and trims nothing. Equality is over the canonical tagged state (nodes, relationships, labels, properties, catalog). An unreadable, missing or undecodable durable object is never read as absent or empty. The result does not depend on the VFS (native directory, single-file bundle, Memory VFS) or on concurrent first opens. |
| full | W contains every acknowledged commit. |
| everysecond | W contains every commit covered by a completed background barrier; later acknowledged commits may be absent (the bound is INV-DUR-3). |
| snapshot | W may be any validated prefix, including empty; the result is still apply(C, W). |
| memory | Holds across reopen on the same in-process Memory VFS (recycle-only checkpoints); nothing survives process exit. |
| Evidence | sampled |
| Trusted base | VFS/OS semantics (write, platform barrier, rename, directory sync); WAL frame CRC detects torn and corrupt frames; serde_json and Parquet decoders; proptest; Rust compiler and std |
| Gap | Crash points are WAL truncations at commit boundaries plus two injected checkpoint faults in `recovery_proptest`. No fsync-loss VFS runs in PR or nightly lanes (LazyFS runs on demand). The crash model covers JSON, Parquet, Markdown, and a synthetic `FolderCodec` in bounded-exhaustive tiers (Recovery/Cut/Fixpoint with OutOfOrder/ZeroFill witnesses) and full-bound sampled tier with sanitized keys, with the folder-codec journal roll-forward and fast-clear dir-sync crash windows closed. Markdown round-trip fidelity (sanitized/nested/multi-label/ontology keys, wikilinks + rel props + set semantics, persistable CypherValue types + vector sidecar props, body props, views, incremental vs full parity, WAL+checkpoint replay on Memory+Native VFS) is covered by `markdown_fidelity_proptest.rs`, and `LinesCodec`, `MarkdownCodec`, and `StructuredCodec` (CSV/lines/JSON/YAML + ontology, direct and Loopback) are covered by `folder_verify` (`folder_codec_verification.rs`). The single-file bundle remains unmodelled in CrashVfs, and generated op sequences in `recovery_proptest` hold at most 16 ops. |
| Home | `relate/relate-storage/tests/recovery_crash_exhaustive` (the crash model, ADR-0966, with power cuts, ADR-0985) plus `relate/relate-storage/src/wal/tests/model_check_crash.rs` (the kla crash and publication model) plus a protocol specification to be named |
| ADRs | [ADR-0014](../adr/0014-single-wal-write-path.md), [ADR-0086](../adr/0086-bounded-persistence-input.md), [ADR-0105](../adr/0105-optional-parquet-codec.md), [ADR-0114](../adr/0114-wal-recovery-rejects-undecodable-records.md), [ADR-0127](../adr/0127-store-version-compatibility.md), [ADR-0145](../adr/0145-wasm-opfs-vfs.md), [ADR-0406](../adr/0406-markdown-vault-snapshot-codec.md), [ADR-0746](../adr/0746-vault-open-refuses-unparseable-frontmatter.md), [ADR-0884](../adr/0884-read-only-open-admits-a-store-with-no-wal-segment.md), [ADR-1011](../adr/1011-wal-recovery-recovers-torn-segments.md), [ADR-1028](../adr/1028-wal-recovery-tolerates-out-of-order-zero-header.md) (accepted) |
| Escaped bugs | 17 |

Checks:

- `relate/relate-storage/tests/recovery_proptest.rs` (proptest): checkpoint
  reload equals the checkpointed graph; a WAL truncated at a commit
  boundary recovers the committed prefix; checkpoint plus surviving WAL
  equals full replay. Memory and native VFS; 256 cases per PR run, 1024 in
  `.github/workflows/proptest-nightly.yml`.
- `relate/relate-storage/tests/wal_proptest.rs` (proptest): replay is
  deterministic; a torn tail is trimmed to the committed prefix;
  re-encoded records are lossless. 256 cases, 10 000 nightly.
- `relate/relate-storage/tests/proptest_support/wal_model.rs` (proptest
  reference model, driven by `wal_state_machine_proptest.rs`): LSN,
  resident-record digest and segment count over up to 64 transitions;
  checkpoint publishes through `checkpoint_with_lsn` on the WAL's pin (an
  empty graph: the snapshot's content is not modelled), reads the
  published LSN back, holds it to the model's pin and below the recovered
  LSN, and recycles at it; it is drawn after a power cut too (rotate and
  publish at the tip). A power-cut transition (pessimistic image, every
  barriered commit survives) and a kill inside an append, a sync or a
  rotation (reopen on the Kill image: LSN one before or after, never a
  torn frame) end the segment-layout comparison. A kill inside a
  checkpoint's publication or recycle leaves the pin at the old value or
  the new one (the manifest publication is atomic): the harness reads the
  real pin from the recovered store, asserts it is one of the two, and
  holds every later comparison to it; the commits above it and the LSN
  survive either way. A proof test plants a model that insists the pin
  advanced, and one that insists it did not, and shows a fixed seed
  catches each. The relaxed rotation is not drawn.
- `relate/relate-storage/src/wal/tests/model_check_crash.rs` (kla, exhaustive
  over its bounds): per-segment written against durable LSN, removal pending
  against durable, manifest written against durable and the checkpoint
  phase, under power loss and restart; INV-DUR-1 (full) and INV-DUR-3(3) at
  every power-loss image. It models the fixed protocol (a barrier covers
  every earlier unsynced segment, a reopen adopts the active segment
  unsynced, ADR-1011); the `wal/tests/lifecycle.rs` tests pin both rules in
  the engine, one conformance test ties the open's sub-magic rule, and a
  negative control shows the pre-fix barrier is caught.
- `relate/relate-storage/tests/recovery_crash_exhaustive` (bounded-exhaustive
  crash model, ADR-0966): every crash image of every step sequence up to
  depth N, recovery against the model's own record; the cut tier continues
  the sequence after a power cut (one test per tier). No defect is open, so
  every finding fails the run.
- `relate/relate/tests/integration/recovery_fails_closed.rs`: an
  undecodable WAL frame or an unsupported store version fails the open
  and leaves the segment bytes unchanged.
- `relate/relate-storage/src/snapshot/native/tests/recovery.rs`: a failed
  checkpoint keeps the old parts; a manifest-sync fault still recovers the
  new state; native, bundle and Memory VFS.
- `relate/relate/tests/golden_stores.rs`: stores written by released
  versions (`testdata/stores`) open.
- `relate/relate-storage/src/wal/tests/model_check_wal.rs` (kla):
  bounded-exhaustive over the WAL lifecycle model; adjacent evidence only.
- `relate/relate-storage/tests/markdown_fidelity_proptest.rs` (proptest):
  Markdown vault round-trip fidelity — sanitized, nested, multi-label and
  ontology-declared keys, wikilinks with relationship properties and set
  semantics, persistable `CypherValue` types and vector sidecar properties,
  body properties, derived views, incremental-vs-full checkpoint parity,
  and WAL+checkpoint joint replay on Memory and Native VFS.
- `testing/relate-codec-fixture/tests/folder_codec_verification.rs`
  (`relate_test_support::folder_verify`): engine-owned round-trip fidelity
  and `CrashVfs` recovery, fixpoint, OutOfOrder/ZeroFill, and
  killed-checkpoint sweeps over `LinesCodec`, `MarkdownCodec`, and
  `StructuredCodec` (CSV, lines, JSON, YAML with ontology, direct and
  in-process `Loopback`).
- `testing/jepsen` (set workload, kill -9): acked ⊆ recovered ⊆ attempted;
  nightly in full mode over Bolt and HTTP (`.github/workflows/jepsen.yml`).

## INV-DUR-2 — Recovery is idempotent

| Field | Value |
|---|---|
| Statement | For every store S: if `open(S)` returns G and leaves durable state S1 (torn tail trimmed, empty newest segment repaired, crash orphans swept), then `open(S1)` returns G, and a writable open that commits nothing leaves S1 byte-identical. A crash at any point during open's own mutations leaves a state S′ with `open(S′)` = G. A failing open leaves the durable bytes unchanged, so the failure repeats. |
| full, everysecond, snapshot | Same statement in every mode. |
| memory | Within one process over the same Memory VFS. |
| Evidence | sampled |
| Trusted base | as INV-DUR-1 |
| Gap | No check opens a generated store twice and compares graph and bytes; no crash is injected inside open (between tail trim and replay, during empty-segment repair, during orphan sweep). No escaped bug maps here, so its priority rests on the cost of a failure, not on observed frequency. |
| Home | `relate/relate-storage/tests/recovery_crash_exhaustive` (the crash model: fixpoint and crash-inside-open sweeps) plus a protocol specification to be named |
| ADRs | [ADR-0077](../adr/0077-embedded-durability-boundary.md), [ADR-0114](../adr/0114-wal-recovery-rejects-undecodable-records.md), [ADR-0854](../adr/0854-legacy-store-migrates-at-first-publishing-checkpoint.md), [ADR-0884](../adr/0884-read-only-open-admits-a-store-with-no-wal-segment.md) (accepted) |
| Escaped bugs | 0 |

Checks:

- `relate/relate-storage/tests/wal_proptest.rs`: `replay_is_idempotent`
  (WAL replay is a pure read: two reads and a read after reopen agree);
  `torn_tail_prefix_survives` (the trim leaves exactly the committed prefix
  and the reopened replay is unchanged).
- `relate/relate/tests/integration/recovery_fails_closed.rs`: segment bytes
  unchanged across repeated failing opens; a read-only open leaves the
  store unmodified.
- `relate/relate-storage/src/snapshot/native/tests/recovery.rs`: crash
  orphans are swept only after a validated reopen.
- `relate/relate/tests/integration/legacy_store_untouched.rs`: a writable
  open that commits nothing leaves an older-release store byte-identical.

## INV-DUR-3 — Checkpoint publication order and acknowledged-commit durability

| Field | Value |
|---|---|
| Statement | (1) A WAL segment holding LSN l is recycled only after a checkpoint with checkpoint LSN ≥ l is durably published: parts under generation-unique paths, manifest written, its directory synced. A failed or ambiguous publication recycles nothing, and the previous manifest's parts stay readable. (2) A crash at any point of checkpoint publication or close leaves a store INV-DUR-1 recovers; temporaries and orphans are tolerated. (3) No commit is acknowledged before its WAL frame is appended, and the commits a crash loses are always a suffix of commit order; the mode fixes how long that suffix may be. |
| full | An acknowledged commit survives any crash: the group's WAL barrier completes before acknowledgement. |
| everysecond | An acknowledged commit is durable once the next background barrier completes (about 1 s; scheduling or a slow barrier extends it). A host, OS or storage failure can lose that window. A barrier failure is sticky for later writes and checkpoints. |
| snapshot | Only commits covered by a completed checkpoint are durable; a crash can lose every acknowledged commit since. |
| memory | No acknowledged commit survives process exit (the Jepsen `memory-vfs` lane is the negative control). |
| Evidence | sampled |
| Trusted base | platform barrier and directory-sync semantics (table in ADR-0077); atomic rename; Parquet writer; Jepsen and LazyFS; Rust compiler and std |
| Gap | The order "publish durably, then recycle" is a statement sequence in `pin_dump_and_recycle` (`relate/relate/src/checkpoint.rs`), checked by two injected-failure examples and by a kla model that abstracts the publication to its manifest write and directory sync; no enumeration covers the publication's individual file operations. The group-commit model has no barrier, so "acknowledge after barrier" in `full` is unmodelled. Relaxed-mode loss bounds and power loss are checked only on demand; the nightly runs `full` under kill -9, which keeps the page cache. Still unmodelled: concurrent commits and group-commit batches, a checkpoint racing commits (ADR-0643), `.rl` bundles, native directories in the Database crash model, followers, the real one-second `everysecond` window (the timer is covered by one liveness test, since a barrier that never ran only lowers the model's floor), and writes reordered within one sync window. |
| Home | `relate/relate-storage/src/wal/tests/model_check_crash.rs` (kla: publication order, recycle and the suffix-loss rule over every power-loss image; `full` only) plus the crash model `relate/relate-storage/tests/recovery_crash_exhaustive` (ADR-0966, ADR-0985); also `relate/relate/tests/integration/durability_crash_model.rs` (the Database-level sampled model) |
| ADRs | [ADR-0014](../adr/0014-single-wal-write-path.md), [ADR-0019](../adr/0019-group-commit-shared-fsync.md), [ADR-0020](../adr/0020-segmented-wal-concurrent-checkpoint.md), [ADR-0041](../adr/0041-timed-checkpoint.md), [ADR-0077](../adr/0077-embedded-durability-boundary.md), [ADR-0089](../adr/0089-immutable-checkpoint-shard-publication.md), [ADR-0646](../adr/0646-checkpoint-nothing-to-publish-writes-nothing.md), [ADR-0854](../adr/0854-legacy-store-migrates-at-first-publishing-checkpoint.md), [ADR-0933](../adr/0933-schema-mirror-temp-leftover.md) (accepted); [ADR-0098](../adr/0098-safe-atomic-replacement.md), [ADR-0470](../adr/0470-serve-durability-mode.md), [ADR-0643](../adr/0643-checkpoint-cuts-before-the-dump.md) (proposed) |
| Escaped bugs | 3 |

Checks:

- `relate/relate-storage/src/snapshot/native/tests/recovery.rs`:
  `failed_checkpoint_keeps_old_parts`,
  `manifest_sync_ambiguity_retains_visible_parts_and_wal_on_all_vfses`.
- `relate/relate/src/commit/tests/faults.rs`: injected sync, apply and
  rotate faults fence publication, reads, checkpoint and drop.
- `relate/relate/src/checkpoint/tests/recycle.rs`: `:memory:` checkpoints
  only recycle; a row in the open segment survives reopen through the WAL.
- `relate/relate/src/tests/persist.rs`: relaxed modes checkpoint and reopen
  on native and bundle stores.
- `relate/relate/tests/integration/durability_crash_model.rs`: sampled
  sequences of commits, batches, checkpoints, restarts, kills inside a
  commit or checkpoint and power cuts, over `full`, `everysecond`, `snapshot`
  and the memory disk, through the real `Database`; every reopen is judged
  against the mode's floor and ceiling, and `full` acknowledgements are
  audited against the trace's barriers.
- `relate/relate-storage/tests/wal_state_machine_proptest.rs`: the
  checkpoint transition keeps segment count and digest equal to the model.
- `relate/relate-storage/src/wal/tests/model_check_crash.rs` (kla): recycle
  only after a durably published checkpoint (INV-DUR-3(1)), and a lost
  commit is always a suffix (INV-DUR-3(3)), over power loss, directory-sync
  and restart events; a negative control recycles before the manifest is
  durable and must fail.
- `relate/relate/src/fsm_model_tests/group_commit.rs` (kla):
  bounded-exhaustive waiter protocol (completion at most once, no
  stranded waiter, no deadlock); adjacent evidence.
- `relate/relate-storage/src/vfs/bundle/tests/model_check.rs` (kla):
  bounded-exhaustive bundle access and publication model; adjacent evidence.
- `testing/jepsen/lanes.sh` (on demand): `memory-vfs`, `everysecond`,
  `snapshot`, `full` lanes under kill -9 with per-mode loss bounds;
  `testing/jepsen/run-poweroff.sh` (on demand): LazyFS power-off;
  `.github/workflows/jepsen.yml` (nightly): `full` only, Bolt and HTTP, 90 s.

## INV-TXN-1 — Snapshot visibility

| Field | Value |
|---|---|
| Statement | (1) Every committed history is strong-session snapshot isolation, the level stated by [ADR-0994](../adr/0994-snapshot-isolation-is-the-isolation-level.md): a transaction reads the state at its snapshot (last committed at begin) plus its own writes, and commits only if no concurrently committed transaction wrote an entity it wrote; otherwise its commit fails with a write-write conflict and the engine does not retry ([ADR-0017](../adr/0017-client-conflict.md), [ADR-0028](../adr/0028-user-visible-transactions.md)); a connection sees its own earlier commits; a failed statement fails the transaction, so no effect of it can commit; write skew is permitted, a documented relaxation of serializability. (2) A reader, including a follower, observes only prefix-closed committed states: a pinned snapshot never shows part of one commit or of one follower apply. (3) Within one statement, a clause observes every pending write of earlier clauses whose footprint conflicts with its reads or writes (the eager clause boundary), so the result equals clause-at-a-time execution. |
| full, everysecond, snapshot | Independent of durability mode: relaxed modes weaken crash durability, not isolation (ADR-0077). |
| memory | Same statement. |
| Evidence | sampled |
| Trusted base | Rust atomics and memory model behind snapshot pins and `commit_ts` publication; OS scheduler; Jepsen and Elle; kla |
| Gap | [ADR-0994](../adr/0994-snapshot-isolation-is-the-isolation-level.md) states the level, so the statement now includes strong-session SI; it is `proposed` until the owner accepts it. Strong-session SI is checked by the on-demand Elle lane and by examples in `relate/relate/src/tests/txn.rs`, with no per-PR history checker, and no test asserts that write skew is allowed. First committer wins with the loser getting the conflict is checked by one explicit-transaction example (`explicit_txn_conflict_at_commit`); no generated concurrent history checks it, and no history checker runs in-process or per PR. The eager boundary is checked by examples, with no clause-at-a-time reference oracle over generated statements. Follower apply atomicity has no model. |
| Home | none yet; [ADR-0994](../adr/0994-snapshot-isolation-is-the-isolation-level.md) states the level in prose, and the executable spec remains the target: an isolation and visibility spec (Quint, TLA+ or kla) that includes the intra-statement visibility rule |
| ADRs | [ADR-0017](../adr/0017-client-conflict.md), [ADR-0023](../adr/0023-incremental-version-gc.md), [ADR-0028](../adr/0028-user-visible-transactions.md), [ADR-0038](../adr/0038-lock-free-snapshot-pins.md), [ADR-0137](../adr/0137-wal-follow.md), [ADR-0480](../adr/0480-one-access-flag-read-only-freshness.md), [ADR-0793](../adr/0793-eager-clause-boundary.md), [ADR-0859](../adr/0859-eager-boundary-named-footprint-conflicts.md), [ADR-0439](../adr/0439-commit-time-uniqueness.md) (accepted); [ADR-0440](../adr/0440-follower-writer-toggle.md), [ADR-0994](../adr/0994-snapshot-isolation-is-the-isolation-level.md) (proposed) |
| Escaped bugs | 8 |

Checks:

- `testing/jepsen/src/jepsen/relate/elle.clj` (on demand): counter
  (list-append) and bank (rw-register) histories checked for SI and
  strong-session SI, gated on serializable. The only place strong-session SI
  is asserted.
- `testing/jepsen/src/jepsen/relate/write_skew.clj` (nightly Jepsen workflow):
  the write-skew probe. Two barrier-synchronized transactions per round read
  a pair and each writes only its own half; the history must pass the SI
  models, fail `[:serializable]` with `:G2-item`, and show a real skew.
- `relate/relate/src/tests/txn.rs`: read-your-writes; `explicit_txn_conflict_at_commit`
  (the second committer gets the conflict); a second connection sees only
  committed data.
- `relate/relate/src/commit/tests/concurrency.rs`: concurrent conflicting
  `SET`s, retried on conflict, leave one of the written values (no lost
  or torn write; it does not check which committer wins).
- `relate/relate-executor/src/exec/eager_boundary_tests.rs`: 19
  statements driven past a batch split.
- `relate/relate/src/fsm_model_tests/txn_slot.rs` (kla): transaction-slot
  lifecycle (pin held iff a transaction is open); adjacent evidence.
- `relate/relate-storage/src/wal/tests/model_check_wal.rs` (kla): a
  follower is never ahead of its source; its cursor never passes the
  applied LSN.
- `relate/relate-executor/src/graph/constraint_keys/property_tests/mod.rs`
  (proptest): constraint admission of a flush group against an
  independent model.

## INV-ORD-1 — Index keys coarsen evaluator order; seeks return a superset the predicate refines

| Field | Value |
|---|---|
| Statement | For every index structure that answers a predicate or an order (RANGE order keys, equality buckets, constraint keys, grouping and `DISTINCT` keys) and all values a, b of an indexable kind: the key is a monotone coarsening of the evaluator's order and equality — if the evaluator orders a before b then key(a) ≤ key(b), and if a and b are equal (equivalent, for grouping) under Cypher semantics (INTEGER and FLOAT by mathematical value, 0.0 = −0.0) then key(a) = key(b). Distinct values may share a key (a zoned `Time` key carries the instant; the evaluator breaks the tie on the offset). A seek returns every candidate whose key satisfies the bound inclusively (the key-tie group of a strict bound included), and the evaluator predicate filters that superset. A value with no order key (NaN, out-of-window temporal) is never answered by a seek: the seek declines to the residual. Hence an indexed answer equals the unindexed answer. |
| Write modes | Not write-mode dependent. |
| Evidence | sampled |
| Trusted base | IEEE 754 binary64; chrono date/time arithmetic; Rust compiler |
| Gap | No generated property pairs the index key with the evaluator order (monotonicity) or checks that every seek re-applies the predicate; no proof that the evaluator's `ORDER BY` order is total (antisymmetric, transitive). `relate/relate-model/src/canonical_key.rs` is the one home of the INTEGER/FLOAT rule only; the order of the other kinds is built separately for the RANGE key (`relate/relate-executor/src/graph/declared/order.rs`) and for evaluation (`relate/relate-core/src/value/ordering.rs`). No accepted ADR states the value-order contract. |
| Home | none yet; target: type — one order-key derivation in `relate/relate-core/src/value/ordering.rs` from which every index key is built (`canonical_key.rs` is the partial home today) |
| ADRs | [ADR-0446](../adr/0446-temporal-identity-three-relations.md) (proposed) |
| Escaped bugs | 7 |

Checks:

- `relate/relate-executor/src/graph/declared/order/tests.rs`: order-key
  examples (INTEGER/FLOAT share a bucket, NaN marks, far-year dates and
  infinite bounds decline); `strict_temporal_seek_includes_the_key_tie_group`
  shows one key for two evaluator-ordered zoned times and the predicate
  refining the scanned superset.
- `relate/relate/tests/integration/property_index_numeric_equivalence.rs`:
  index answer equals residual answer per value domain.
- `relate/relate/tests/integration/temporal_chronological_index.rs`:
  `USING INDEX` and `USING SCAN` agree.
- `relate/relate/tests/integration/distinct_differential.rs`: every
  `DISTINCT` site over seeded generated graphs against a declared
  equivalence-class reference.
- `relate/relate/tests/integration/comparison_semantics.rs`: order and
  equality of maps, durations, UUIDs, temporals.

## INV-PLAN-1 — Rewrites and specialized paths preserve semantics

| Field | Value |
|---|---|
| Statement | For every planner rewrite or specialized execution path P (predicate push-down, clause merge, constant fold, kernel, ordered or top-k cap, seek choice), every graph and every statement P applies to: the rewritten or specialized plan returns the general path's result (as a multiset, or as a sequence where `ORDER BY` fixes it) and the general path's error outcome. P neither removes an error the general path raises nor adds one; a fallible predicate never moves across a clause boundary; a path whose premise does not hold declines to the general path. |
| Write modes | Not write-mode dependent. |
| Evidence | sampled |
| Trusted base | the general evaluator as reference; Neo4j reference answers in the spec harness; proptest |
| Gap | No IR verifier between passes and no per-rule declared equivalence checked by translation validation. The query-mutation operators in `testing/expand-workload/skill/scripts/mutate_queries.py` run in no CI lane. The perturbation property runs 24 cases. |
| Home | none yet; target: spec — per-rule declared equivalences checked by translation validation and an IR verifier ([ADR-0666](../adr/0666-specialized-path-change-verification.md) stays the contract for specialized paths) |
| ADRs | [ADR-0024](../adr/0024-match-rewrite-planner.md), [ADR-0666](../adr/0666-specialized-path-change-verification.md), [ADR-0895](../adr/0895-closed-where-conjuncts-fail-when-the-filter-starts.md) (accepted); [ADR-0519](../adr/0519-diagnostic-pattern-engine-switch.md), [ADR-0720](../adr/0720-flat-bytecode-node-predicate-evaluator.md), [ADR-0825](../adr/0825-formal-verification-query-engine-invariants.md) (proposed) |
| Escaped bugs | 40 |

Checks:

- `relate/relate-executor/src/exec/perturbation_proptest.rs` (proptest):
  generated adversarial multigraphs; result multiset and bounded
  `db_hits` invariant across meaning-preserving perturbations; 24 cases.
- `relate/relate-executor/src/exec/frontier/frontier_differential_tests.rs`:
  frontier NFA against the walker.
- `relate/relate/tests/integration/match_where_pushdown_safety.rs`:
  fallible predicates never cross clause boundaries.
- `relate/relate/tests/integration/distinct_differential.rs`: `DISTINCT`
  sites against a reference.
- `.github/workflows/spec-harness.yml`: a scenario per user-visible
  specialized-path decision, under the failing-id ratchet.

## INV-MEM-1 — The statement memory meter bounds every allocation path

| Field | Value |
|---|---|
| Statement | For every statement and every allocation made on its behalf that can grow with input (operator state, retained rows, values an expression builds, result encoding on any surface, commit redo encoding): the allocation is charged before or as it is made, so the meter's high-water mark is at least the live logical bytes of all such allocations. With a limit set, a statement whose charge would exceed it fails with a typed capacity error, leaves no partial effect and does not abort the process. An operator that is not a declared breaker retains at most a bounded batch. |
| Write modes | Not write-mode dependent; for `memory`, the Memory VFS store's WAL bytes are graph memory, not statement memory. |
| Evidence | sampled |
| Trusted base | the logical-byte formula (`relate/relate-executor/src/workspace.rs`) as a model of allocator bytes; allocator; OS RSS measurement in loadtests |
| Gap | Nothing checks that every allocation path charges (no marker, lint or operator walk); each charge site has its own example test. The per-statement total is not capped by default: the per-query limit flag of ADR-0333 is not in today's CLI flag table, the shipped control is the concurrent logical-workspace pool (ADR-0452, proposed), off unless set, and the 256 MiB expression cap is per value, not per statement. |
| Home | none yet; target: type — a charge-carrying allocation guard every executor allocation path must take ([ADR-0555](../adr/0555-operators-stream-rows-never-accumulate.md) as the contract) |
| ADRs | [ADR-0042](../adr/0042-graph-memory-limit.md), [ADR-0333](../adr/0333-processing-memory-controls.md), [ADR-0463](../adr/0463-expression-allocation-budget.md), [ADR-0950](../adr/0950-wasm-result-text-is-charged.md) (accepted); [ADR-0452](../adr/0452-workspace-limit-enables-admission.md), [ADR-0555](../adr/0555-operators-stream-rows-never-accumulate.md), [ADR-0691](../adr/0691-result-expansion-budget.md) (proposed) |
| Escaped bugs | 34 |

Checks:

- `relate/relate/tests/integration/order_by_top_k_bounds.rs`: a generated
  `UNWIND` feed streams into the window (a 2M-row answer refuses under a
  16 MiB pool if held).
- `relate/relate/tests/integration/unwind_source_memory_bounds.rs`,
  `closed_expression_memory.rs`, `write_barrier_charge.rs` (same directory),
  `relate/relate-executor/src/exec/aggregate_charge_tests.rs`: per-site
  charge examples.
- `relate/relate/tests/integration/open_peak_rss.rs`: open peak over the snapshot's own
  bytes is a fixed budget (open-time RSS, not a statement charge; adjacent
  evidence).
- `relate/relate/tests/open_peak_rss_churn.rs`: multi-store open churn keeps
  process peak RSS within 1.6x (Linux x86_64; 2.0x elsewhere) the held state under a pinned mimalloc purge
  delay of 0, the default-delay run reported only (ADR-0664, ADR-1088). One
  test per binary: the high-water RSS is process-wide, so a sibling test's
  peak would count toward the bound. Nightly only (`open-peak-rss` lane,
  `--ignored`): a process RSS reading is no per-PR gate.
- `baselines/memory-controls.json`: the `memory-controls` CI job compares
  against the frozen envelope; an envelope miss only warns, a behavioural
  miss fails. `baselines/memory-shape-loadtest.json`: local
  target only, not in the CI compare set.

## INV-CAP-1 — Every cap refuses with a typed error at its documented per-surface limit

| Field | Value |
|---|---|
| Statement | For each fixed input cap and every surface (Rust, C ABI and its clients, Python, Bolt, HTTP, MCP, CLI, WASM), let L be the cap's effective limit on that surface: the engine cap, lowered only by a transport bound the surface documents. Input at L is accepted and input at L + 1 is refused with a typed error through the surface's documented error mapping, raised before unbounded work or native-stack recursion; no surface panics, aborts or overflows the stack first, and no in-query handler (`ON ERROR`) absorbs the refusal. Engine caps: `MAX_QUERY_BYTES` (4 MiB), `MAX_NESTING_DEPTH` (500), `MAX_VALUE_DEPTH` (500), `MAX_TRAVERSAL_DEPTH` (default 500, settable 1–10000), `MAX_PLAN_WIRE_DEPTH` (1000), `NESTED_EVAL_BUDGET` (1 000 000 passes per statement, one window per `IN TRANSACTIONS` batch). Known lower transport bounds: Bolt PackStream container depth 128 (`surfaces/relate-bolt/src/packstream.rs`, documented in `docs/api/bolt/spec.md`) and the Python container walk 128 (`surfaces/relate-python/src/walk.rs`). |
| Write modes | Not write-mode dependent. WASM sets the traversal limit through its options object only. |
| Evidence | sampled |
| Trusted base | thread stack sizes (the big-stack test harness stands in for release stacks); surface decoders (PackStream, serde_json, pyo3, wasm-bindgen, the C ABI params builder) |
| Gap | Value depth is not surface-independent: a value nested 129–500 levels is accepted by the Rust API and refused over Bolt (`DepthExceeded`, a PackStream error, not the engine's `ValueDepthExceeded`) and over Python (`ValueError`); the Python bound is not in `docs/api/python/spec.md`. No matrix runs each cap at L and L + 1 on every surface; most caps are tested on one or two surfaces. [ADR-0257](../adr/0257-query-input-limits.md) and [ADR-0462](../adr/0462-value-nesting-depth.md) are still proposed. The caps live in three crates (`relate-parser`, `relate-core`, `relate-executor`) plus the surface decoders, with no one table. |
| Home | none yet; target: contract — one cap registry (one row per cap: value, error variant, per-surface mapping) with ADR-0257 accepted |
| ADRs | [ADR-0758](../adr/0758-gpm-walk-explicit-stack-machine.md), [ADR-0843](../adr/0843-engine-aware-traversal-depth-limit.md), [ADR-0845](../adr/0845-nested-eval-budget-per-transaction-batch.md), [ADR-0860](../adr/0860-json-parameter-integer-outside-i64-is-an-error.md) (accepted); [ADR-0257](../adr/0257-query-input-limits.md), [ADR-0395](../adr/0395-nested-evaluation-budget.md), [ADR-0462](../adr/0462-value-nesting-depth.md), [ADR-0466](../adr/0466-traversal-depth-admission-limit.md), [ADR-0628](../adr/0628-plan-wire-conversion-uncapped.md) (proposed) |
| Escaped bugs | 8 |

Checks:

- `relate/relate-parser/tests/limits.rs`: `MAX_QUERY_BYTES` at N and N+1;
  nesting guards per grammar class on the big-stack harness.
- `relate/relate-executor/src/exec/nested_eval_tests.rs`: nested-evaluation
  budget refusals.
- `surfaces/relate-http/src/query_api_tests.rs`: traversal-depth refusal
  envelope on HTTP.
- `surfaces/relate-ffi/src/tests/params_builder.rs`: value-depth cap in the
  C ABI params builder.
- `surfaces/relate-bolt/src/value_codec_tests.rs`: PackStream container
  depth 128 accepted, 129 refused (the Bolt transport bound, not the 500
  engine cap).
- `relate/relate-core/src/convert.rs`: `the_plan_wire_budget_pins_its_boundary`,
  `MAX_PLAN_WIRE_DEPTH` levels cross and one more refuses with the typed
  capacity error.

## INV-ERR-1 — Typed errors are never silently swallowed

| Field | Value |
|---|---|
| Statement | No code path turns an error, an unreadable or ill-formed input, or an unparseable setting into a default, an absence or a no-op: each such condition returns a typed error naming the object and the remedy. Deliberate tolerances (for example the torn WAL tail trim) are decided by their own ADRs ([ADR-0077](../adr/0077-embedded-durability-boundary.md), [ADR-0114](../adr/0114-wal-recovery-rejects-undecodable-records.md)) and are not swallowed errors. |
| Write modes | Not write-mode dependent; covers the sticky `everysecond` barrier failure. |
| Evidence | sampled |
| Trusted base | Rust compiler (`must_use`, exhaustive `match`); Clippy |
| Gap | Only per-site regression tests; no mechanical check (lint, xtask rule) covers all sites. The `AGENTS.md` rule is enforced by LLM review only. |
| Home | contract — `AGENTS.md`, code-shape rule "No silent fallbacks" |
| ADRs | [ADR-0114](../adr/0114-wal-recovery-rejects-undecodable-records.md), [ADR-0746](../adr/0746-vault-open-refuses-unparseable-frontmatter.md) (accepted); [ADR-0087](../adr/0087-fallible-persistence-decoding.md) (proposed) |
| Escaped bugs | 7 |

Checks:

- `relate/relate-storage/src/vfs/tests.rs`:
  `native_exists_separates_absence_from_a_denied_stat`.
- `relate/relate/src/open_config/tests.rs`: blank and unparseable
  checkpoint-interval and CSV-directory settings.
- `relate/relate/tests/integration/recovery_fails_closed.rs`: an
  undecodable WAL record refuses the open.

## INV-SURF-1 — Surface and release parity

| Field | Value |
|---|---|
| Statement | For every public surface X (Rust, C ABI and the JS/Java/Go/Swift/.NET clients over it, Python, Bolt, HTTP, MCP, CLI, WASM) and every statement and parameter set: X returns the same rows, column names and types, result metadata (resolved namespace, query type, counters, notifications) and, on failure, the same engine error through X's documented error mapping, as the embedded Rust API, modulo X's documented value encoding. Every release artifact of every distribution channel installs on its supported platforms, runs, and opens a store written by any earlier release that the store-version contract admits. |
| Write modes | Durability-mode flags are part of each surface's documented flag set. WASM persistence uses its own VFS (ADR-0145), a documented surface difference. |
| Evidence | sampled |
| Trusted base | C toolchains, pyo3, wasm-bindgen; JVM, Go, .NET and Node runtimes; package managers and registries; CI runners; release signing |
| Gap | No replay matrix runs one scenario set on every surface and compares rows, metadata and errors. Install smoke is dispatched by hand after a release and never opens an older store; golden stores open through the library, not through installed artifacts. |
| Home | none yet; target: contract — a cross-surface contract with a replay matrix; each `docs/api/<surface>/spec.md` stays the per-surface home |
| ADRs | [ADR-0054](../adr/0054-one-c-abi-env-python.md), [ADR-0057](../adr/0057-embedded-c-abi-and-bolt.md), [ADR-0115](../adr/0115-sshsig-release-signing.md), [ADR-0127](../adr/0127-store-version-compatibility.md), [ADR-0285](../adr/0285-c-abi-result-metadata-accessors.md), [ADR-0502](../adr/0502-typed-c-abi-v2.md), [ADR-0774](../adr/0774-classify-on-every-client-surface.md), [ADR-0860](../adr/0860-json-parameter-integer-outside-i64-is-an-error.md) (accepted); [ADR-0659](../adr/0659-package-manager-distribution-channels.md) (proposed) |
| Escaped bugs | 108 (upper bound; split in Appendix A) |

Checks:

- `.github/workflows/ci.yml`: jobs `relate-bolt` (official driver smoke),
  `relate-clients`, `python`, `wasm`, `npm-smoke`, `os-surface`.
- `surfaces/relate-ffi/src/tests/ffi_api.rs`: C ABI contract;
  `clients/go/header_test.go`: vendored header byte-equal.
- `surfaces/relate-python/python/tests`: Python surface suite.
- `relate/relate/tests/golden_stores.rs`: released-version stores open
  through the library; `surfaces/relate-cli/tests/integration/e2e_read_only_legacy_store.rs`:
  the CLI opens a legacy store read-only.
- `.github/workflows/install-smoke.yml` with `scripts/install_smoke.py`
  (manual dispatch): per channel, install, `--version`, one query.

The 108 escaped bugs are an upper bound for this row: 44 are
surface-specific, 29 are release-pipeline defects (build and distribution
only), and 35 are engine defects first seen through a surface (the bug also
carries an engine component). A replay matrix would catch the first group;
the second needs install checks; the third belongs to engine rows the
mapping does not reach.

## INV-CONF-1 — Neo4j conformance contract

| Field | Value |
|---|---|
| Statement | For every statement in the supported dialect (the default dialect plus the enabled preview features), the outcome — the row multiset (a sequence where `ORDER BY` fixes it) and column names, or the error's kind ([ADR-0003](../adr/0003-tck-named-error-kinds.md): the TCK error kind is the contract, message text is not; GQLSTATUS only where a scenario asserts it) — equals live Neo4j's outcome under `CYPHER 25` ([ADR-0002](../adr/0002-cypher-25-semantic-target.md)), except where an accepted ADR records a deliberate deviation. The openCypher TCK is the floor ([ADR-0056](../adr/0056-opencypher-tck-language-contract.md)), held as a ratchet: no scenario fails that the spec-harness baseline does not already carry as failing ([ADR-0661](../adr/0661-spec-harness-regression-gate.md)); where the TCK and live Neo4j disagree, Neo4j wins ([ADR-0188](../adr/0188-remove-superseded-tck-scenario-from-pin.md)). |
| Write modes | Not write-mode dependent. |
| Evidence | sampled |
| Trusted base | live Neo4j under `CYPHER 25` (its version not pinned in one place); fidelity of the TCK corpus sync; the external spec harness; the Python wheel as the engine under test |
| Gap | Deviations are recorded only in single ADRs, `docs/limitations.md` and `docs/reference/cypher-syntax.md`: no register lists them, so the exception clause cannot be consulted mechanically. A written oracle ordering (Neo4j, TCK floor, standard text where Neo4j defines nothing, recorded deviations) and a deviation register are target artifacts that a dialect ADR would decide; this registry does not decide them. The Neo4j reference version is not pinned in one place: the generated differential runs `neo4j:5.26.0` and its harness names no `CYPHER 25` selection, while in-repo tests cite live 2026.10 answers. The ratchet tolerates a standing failing set. The generated differential runs on demand only. |
| Home | contract — [ADR-0002](../adr/0002-cypher-25-semantic-target.md) (live Neo4j under `CYPHER 25` is authoritative); target: a dialect register of deliberate deviations, decided by its own ADR |
| ADRs | [ADR-0002](../adr/0002-cypher-25-semantic-target.md), [ADR-0003](../adr/0003-tck-named-error-kinds.md), [ADR-0006](../adr/0006-tck-harness-and-skips.md), [ADR-0056](../adr/0056-opencypher-tck-language-contract.md), [ADR-0176](../adr/0176-graph-examples-report-only-nightly.md), [ADR-0188](../adr/0188-remove-superseded-tck-scenario-from-pin.md), [ADR-0482](../adr/0482-spec-harness-coverage-lane.md), [ADR-0661](../adr/0661-spec-harness-regression-gate.md), [ADR-0666](../adr/0666-specialized-path-change-verification.md) (accepted); [ADR-0371](../adr/0371-preview-feature-gating.md), [ADR-0520](../adr/0520-move-cypher-tests-to-spec-harness.md), [ADR-0719](../adr/0719-store-committed-config-file.md) (proposed) |
| Escaped bugs | 202 |

Checks:

- `.github/workflows/spec-harness.yml`: TCK and reference-pinned scenarios
  on every ready PR; required failing-id ratchet.
  `.github/workflows/spec-harness-baseline.yml`: the merge lane writes the
  baseline.
- `testing/jepsen/src/jepsen/relate/compare.clj` (on demand): generated
  differential against `neo4j:5.26.0` with shrinking.
- `.github/workflows/graph-examples-nightly.yml`: graph-examples
  differential, report-only.
- `docs/tck/compliance.md`: the retired in-repo pin and the harness
  pointer.

## Appendix A: bug mapping

Source: a maintainer-held escaped-bug classification, not in the
repository, shaped `(:Bug)-[:IN]->(:Component)` with a class `A`, a cause
`C` and the fix PRs. It holds 565 bugs; the 10 issue reports with no PR are
excluded, leaving 555. The predicates document the method; the counts
cannot be re-run from the repository. Each bug maps to at most one invariant:
the rules below are evaluated in the order given, and the first match
wins. Shared bindings:

```
MATCH (b:Bug)-[:IN]->(c:Component) WHERE size(b.prs) > 0
WITH b, collect(c.name) AS cs
WITH b, cs, toLower(b.title) AS t, toLower(coalesce(b.aSub, '')) AS s,
     any(x IN cs WHERE x IN ['storage WAL','checkpoint/publication','VFS/OS',
         'Parquet/codec','follower/WAL-follow/CDC']) AS store,
     any(x IN cs WHERE x STARTS WITH 'surface:') AS surf
```

| Order | Invariant | Predicate | Count |
|---|---|---|---|
| 1 | INV-DUR-3 | `store AND b.A IN ['DURABILITY','CORRUPTION','COMPAT','CONTRACT'] AND t =~ '.*(checkpoint[^e]\|closing\|close\\(\\)\|migrat\|atomic-write\|killed\|publish).*' AND NOT t =~ '.*(label key\|vault key\|vault link).*'` | 3 |
| 2 | INV-DUR-1 | `store AND (b.A IN ['DURABILITY','CORRUPTION'] OR (b.A IN ['CRASH','WRONG-RESULT','CONTRACT'] AND (t =~ '.*(open\|replay\|segment\|manifest\|recover).*' OR s =~ '.*replay.*')) OR (b.A = 'ERROR-SEMANTICS' AND b.C IN ['swallowed error/silent fallback','concurrency race'] AND t =~ '.*(open\|exists\|store-evidence).*'))` | 17 |
| 3 | INV-DUR-2 | `store AND t =~ '.*(idempot\|recover.*twice\|repeated open).*'` | 0 |
| 4 | INV-TXN-1 | `(any(x IN cs WHERE x IN ['transactions/MVCC','follower/WAL-follow/CDC']) AND b.A IN ['WRONG-RESULT','ISOLATION']) OR (b.A = 'WRONG-RESULT' AND t =~ '.*pending batches.*')` | 8 |
| 5 | INV-ORD-1 | `b.A IN ['WRONG-RESULT','CONFORMANCE'] AND t =~ '.*(total order\|sorts before\|sort order\|order durations\|compare paths\|unordered for strict\|one key rule).*'` | 7 |
| 6 | INV-PLAN-1 | `b.C = 'unsound rewrite' OR ('planner/rewrite' IN cs AND b.A = 'WRONG-RESULT') OR ('executor operator' IN cs AND b.A = 'WRONG-RESULT' AND t =~ '.*(decline\|capped limit\|nodebytecode).*')` | 40 |
| 7 | INV-CAP-1 | `t =~ '.*(nesting\|depth\|stack-safe\|explicit heap stack\|nested-evaluation budget).*' AND NOT t =~ '.*profile.*' AND b.A IN ['CRASH','ERROR-SEMANTICS','RESOURCE','HANG','SECURITY','CONTRACT']` | 8 |
| 8 | INV-MEM-1 | `(b.A = 'RESOURCE' AND NOT t =~ '.*wal payload cap.*') OR (b.A IN ['HANG','CRASH','SECURITY'] AND 'memory budget/caps' IN cs)` | 34 |
| 9 | INV-ERR-1 | `b.C = 'swallowed error/silent fallback'` | 7 |
| 10 | INV-SURF-1 | `b.A IN ['CONTRACT','COMPAT','CRASH','ERROR-SEMANTICS','WRONG-RESULT','SECURITY'] AND (surf OR ('build/toolchain' IN cs AND t =~ '.*(release\|install\|publish\|distribut\|packag\|npm\|pypi\|crates\|chocolatey\|winget\|scoop\|maven\|central\|aar\|sdist\|artifact\|glibc\|natives\|nuspec\|smctl\|js-client).*'))` | 108 |
| 11 | INV-CONF-1 | `b.A = 'CONFORMANCE' OR (b.A = 'ERROR-SEMANTICS' AND b.C = 'spec gap')` | 202 |
| — | unmapped | none of the above | 121 |

Notes on the counts:

- INV-DUR-1: 8 of its 17 bugs name the markdown vault in their title
  (codec fidelity: keys, links, frontmatter), mapped here for want of a
  closer row; the rest are open, replay, segment and catalog-install
  handling.
- INV-SURF-1: rule 10 matches any bug with a surface component, so its
  count is an upper bound: 44 surface-specific, 29 release-pipeline, 35
  engine defects seen through a surface.
- INV-CONF-1 counts every bug the classification marks as a conformance
  divergence. Wrong results in value semantics (temporal and duration
  arithmetic, `avg`, regex) that the classification records without a
  reference oracle are not counted here; they are the largest unmapped
  group.
- INV-DUR-2 has no escaped bug in this history.

Unmapped bugs by class (121 bugs; the rows sum to 121):

| Group | Count | Note |
|---|---|---|
| Wrong result, expression/value semantics | 37 | temporal, duration, numeric and regex evaluation; candidate for INV-CONF-1 once a reference oracle is recorded per bug |
| Wrong result, no value-semantics component | 30 | executor and binder scoping, subquery row shape, star projections, `CALL` bodies; no invariant states clause-level scoping |
| Contract | 14 | mostly internal tooling (CI scripts, review tooling, loadtest and dataset scripts), plus `PROFILE` counters |
| Performance | 12 | out of scope for correctness invariants |
| Flaky tests | 10 | test harness defects |
| Error semantics, other | 7 | front-end error placement and wording |
| Hang, termination and cancellation | 6 | no invariant states bounded-time cancellation |
| Crash, other | 2 | |
| Durability (tooling) | 1 | a review-tooling defect, not engine storage |
| Compatibility | 1 | |
| Resource (WAL payload cap) | 1 | |

## Appendix B: findings recorded while grounding

- `docs/limitations.md` ("Query and value nesting limits") stated that
  `CALL { … } IN TRANSACTIONS` does not reset the nested-evaluation count
  per batch, contradicting accepted ADR-0845 and the executor; this change
  corrects the sentence.
- Value nesting depth was 500 in the engine and 128 over Bolt (PackStream)
  and Python; ADR-1039 aligns both surfaces on the engine's 500 (see
  INV-CAP-1).
- The kla models in the tree check lifecycle state machines exhaustively
  within their bounds; none checks recovery equality, publication order,
  snapshot isolation or value order. The group-commit model has no barrier
  step.
- No Kani harness exists in the tree (`cfg(kani)` appears nowhere);
  ADR-0825 is proposed.
- The WAL proptest suites cite ADR-0268, which the decision log records
  as superseded (by ADR-0360, itself proposed).
