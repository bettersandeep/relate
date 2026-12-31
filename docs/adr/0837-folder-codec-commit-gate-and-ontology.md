---
type: adr
area: engine
claim: 3b43a332b70b682da128d6b41b350c15d10989aa
date: 2026-12-08
deciders: the maintainers
name: 0837-folder-codec-commit-gate-and-ontology
status: accepted
tags:
  - extensions
  - ontology
  - storage
  - write-path
title: Folder stores check commits against the writes pending since the checkpoint, and read their committed ontology and settings from one source
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0642-pipelined-bolt-write-batch]]"
  - "[[adr/0649-vault-committed-ontology-file]]"
  - "[[adr/0667-ontology-procedure-parity]]"
  - "[[adr/0719-store-committed-config-file]]"
  - "[[adr/0804-markdown-exclude-vault-walk]]"
  - "[[adr/0834-folder-codec-extensions]]"
  - "[[adr/0877-markdown-is-the-built-in-folder-codec]]"
  - "[[adr/0896-a-store-names-its-folder-codec]]"
  - "[[adr/0947-incremental-folder-checkpoints-session-cache-and-drift-diagnostics]]"
---

# ADR-0837: Folder stores check commits against the writes pending since the checkpoint, and read their committed ontology and settings from one source

## Context

A folder codec ([ADR-0834](./0834-folder-codec-extensions.md)) writes its
files at checkpoint. A write the files cannot express is already in the WAL
by then: the checkpoint refuses, every reopen replays the write, and the
store is stuck. Checking each commit by encoding the whole store would make
a write's cost grow with the folder.

Folders of configuration and data files have no fixed graph shape; a codec
needs the user's schema. The store's committed ontology
([ADR-0649](./0649-vault-committed-ontology-file.md)) is the schema a store
already commits, but only the markdown codec could locate it
(`relate.yaml`'s `markdown.ontology`,
[ADR-0719](./0719-store-committed-config-file.md)), and a codec child links
no ontology parser.

## Decision

1. **The commit gate.** A codec declares its *refusal point*: `total` (it
   expresses every state), `checkpoint` (it refuses only when a checkpoint
   encodes) or `commit` (the default). Only a `commit` codec's store has a
   gate. There, every local commit — autocommit, explicit transaction, each
   `IN TRANSACTIONS` and bulk-load batch, an ontology commit — passes one
   admission before its WAL append, and the append takes only admitted redo,
   so no write path reaches the WAL around it. The check judges the *pending
   set*, not one commit's redo: the files lag the WAL until a checkpoint, so
   a collision split across two commits must be visible. The set holds every
   node a commit since the last checkpoint created, deleted or changed, or
   at which it changed a relationship; the open's WAL replay seeds it, each
   admitted commit extends it once its append lands, and a checkpoint prunes
   what its cut covers. The codec receives the delta — the written nodes
   that live (id and key), every relationship at them, the keys of their
   other ends, and the keys of written nodes that are gone and that the
   folder holds — and answers `admit`, a refusal, or `need` with folder
   paths. The host then calls again with every path asked for so far and the
   files among them the folder holds: at most four calls, and an empty,
   repeated, non-plain or store-file path fails the commit. It reads and
   guards only those files plus the store's own files, so a commit costs its
   pending writes and the files the codec names, not the folder. Bounds: a
   commit leaving more than 1024 nodes pending asks for a checkpoint, and
   the check charges what it copies to the workspace budget
   ([ADR-0463](./0463-expression-allocation-budget.md)), refusing retryably
   past it. A refusal fails the commit with the typed codec-refused error,
   its kind kept — `unsupported` classifies as a constraint validation
   failure, `malformed` as a storage refusal — nothing reaches the WAL, no
   file is touched, earlier batches stand. A per-store turn spans a commit's
   snapshot through its append, so commits serialize; a waiting commit stops
   on its cancellation and statement deadline. Such a store opens no
   pipelined write batch ([ADR-0642](./0642-pipelined-bolt-write-batch.md)).
   Replicated records apply unchecked but take the turn and join the pending
   set. The checkpoint's encode stays the backstop for a state only a whole
   encode refuses. The host keeps one codec session per store across calls.
2. **The `folder:` namespace.** `relate.yaml` gains a `folder:` section for
   the keys only folder stores read, the markdown vault included:
   `folder.ontology`, a store-root-relative locator with
   `markdown.ontology`'s bounds (a parent chain holding a symlinked or a
   hidden directory refuses), and `folder.exclude`, the walk's exclusion
   list ([ADR-0804](./0804-markdown-exclude-vault-walk.md),
   [ADR-0877](./0877-markdown-is-the-built-in-folder-codec.md)).
   `markdown.ontology` and `markdown.exclude` stay accepted aliases; both
   spellings declaring different values refuse, naming both. The keys are
   inert on every other codec, though every store validates their shape. The
   format version stays 1: the section is additive, and an engine that does
   not know it refuses the file loudly. `folder.codec`
   ([ADR-0896](./0896-a-store-names-its-folder-codec.md)) joins the section
   without an alias.
3. **The committed ontology, one source.** For a folder store the host
   resolves the document — the locator, else the root `ontology.yaml` or
   `ontology.json`, more than one source one ambiguity refusal — validates
   it, and applies its graph type and indexes as for a vault. It resolves
   once per load: a commit or checkpoint reads no `relate.yaml`, and the
   document a codec receives is parsed from the bytes the external-edit
   guard just checked. The document and `relate.yaml` are the store's own
   files: never offered to a codec, never a patch path, and guarded — an
   edit while open refuses the next commit and checkpoint, and an edit under
   pending writes refuses the open. After the decode and the graph type's
   application, the open (and every follow reload) of a codec declaring
   `checksLoadedGraph` — the default — checks the loaded graph against the
   store's graph type with the validate-first scan `db.ontology.apply` runs;
   the first element breaking a derived constraint refuses, naming its codec
   key, the property, its declared type and the constraint, so a bad file
   value fails where it was read, never at a later unrelated write. The
   markdown codec declares `false`: a vault's schema applies at the open's
   tail like any store's.
4. **Within `relate-codec/1`.** A codec answering `wantsOntology` receives
   the document as canonical JSON
   ([ADR-0667](./0667-ontology-procedure-parity.md)) on `select`, `decode`,
   `encode` and `check`; it is absent otherwise. `refusalPoint` is absent
   for `commit`. `check` takes the paths asked for so far, their files, the
   delta and the optional ontology, and answers `admit` or `need` with
   paths. The ontology members and `refusalPoint` are optional, so a codec
   that never uses them sees the wire unchanged.

## Alternatives considered

- **Refuse only at checkpoint, with a WAL repair tool.** A store that needs
  repair after an ordinary edit is still stuck.
- **Encode the whole post-commit state at every commit.** Write cost would
  grow with the folder: every commit pays a full encode and census.
- **Check each commit's own redo.** Two commits that each pass alone — two
  nodes taking one path — would both land and the checkpoint would refuse.
- **One refusal point for every codec.** A codec that never refuses would
  pay a serialized gate and lose pipelined batches for nothing.
- **The child reads the ontology file.** It would need the parser and the
  locator, duplicate the host's validation, and read a guarded file.
- **Reuse `markdown.*`, or a top-level `ontology:` key.** The first names
  one codec; the second reads as a contract every store honors — the
  `folder:` section says which stores consult it.

## Consequences

- A `commit` codec's store cannot get stuck on its own writes, short of a
  state only a whole encode refuses; commits to it serialize.
- A folder whose files hold a value its graph type refuses does not open;
  the refusal names the key to fix.
- An external edit to a file no check reads is caught by the next
  checkpoint's guard, not the commit's.

## Later references

- [ADR-0947](./0947-incremental-folder-checkpoints-session-cache-and-drift-diagnostics.md)
  caches the validated `CodecOntology` across commit checks and checkpoints
  while guarded store files remain unchanged, adds `relate-codec/1`
  session-cache references for `check` and `encode`, and includes bounded
  drifted file paths with WAL-aware recovery guidance in external-edit
  refusals.
- [ADR-1090](./1090-markdown-commit-gate-refuses-names-the-checkpoint-cannot-write.md)
  has the markdown codec's check refuse a name the checkpoint cannot write,
  by the checkpoint's own derivation, and passes it the recorded key
  properties in process, leaving the `relate-codec/1` wire unchanged.
