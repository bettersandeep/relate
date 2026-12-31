---
type: adr
area: engine
claim: 229123cfa10ae897c861f92f48f70c2d8e3b35ac
date: 2026-12-31
deciders: the maintainers
name: 1090-markdown-commit-gate-refuses-names-the-checkpoint-cannot-write
status: proposed
tags:
  - extensions
  - storage
  - write-path
title: The markdown vault's commit gate refuses a name the checkpoint cannot write, by the checkpoint's own derivation
REFERENCES:
  - "[[adr/0406-markdown-vault-snapshot-codec]]"
  - "[[adr/0806-vault-label-keys]]"
  - "[[adr/0837-folder-codec-commit-gate-and-ontology]]"
  - "[[adr/0852-markdown-key-is-a-node-key]]"
  - "[[adr/0875-markdown-vault-inference-and-label-guards]]"
  - "[[adr/0877-markdown-is-the-built-in-folder-codec]]"
---

# 1090: The markdown vault's commit gate refuses a name the checkpoint cannot write

## Context

The commit gate ([ADR-0837](./0837-folder-codec-commit-gate-and-ontology.md))
exists so that a write the folder's files cannot express never reaches the
WAL: a write the checkpoint refuses would otherwise replay on every open
and block every later checkpoint. The markdown codec's check
([ADR-0877](./0877-markdown-is-the-built-in-folder-codec.md)) judges only
that a node has a label. A key value is already refused when it is missing
or duplicated ([ADR-0852](./0852-markdown-key-is-a-node-key.md)), but a
value the vault cannot spell as a file name is not.

A probe of hostile strings found that a `CREATE` whose key value is `..`,
the empty string, a blank, `con.txt`, `nul.md` or a 256-byte string, or
whose label is `..` or `con.txt`, commits. The next checkpoint then
refuses with a typed error, and so does every later one, until the node is
found and deleted. Later writes still commit, so the store keeps growing a
WAL it cannot publish. A hostile string over any surface can therefore stop
checkpointing for the whole store. Path traversal itself is not at issue:
none of the probed names escaped the vault.

Two things keep the check from judging a name today. It is not told which
property is a label's key, which the host holds
([ADR-0806](./0806-vault-label-keys.md)). And the rule that refuses
`con.txt.md` lives in the host's path check, while the name sanitizer the
codec calls knows only the bare device names, so a second copy of the rule
inside the codec would drift.

## Decision

1. **The check derives the checkpoint's names.** For every node in the
   delta the markdown check runs the functions the checkpoint plans with:
   the key choice, the sanitized key value and its final-segment budget
   ([ADR-0875](./0875-markdown-vault-inference-and-label-guards.md)), the
   label directory, and the whole planned path under the segment rule of
   point 3. A name any of them refuses is refused at the gate with the
   same message and the same kind (`unsupported`, a constraint validation
   failure), before the WAL append, naming the node and the remedy. There
   is one derivation, called by both; the checkpoint's is the original.
2. **The keys reach the check in process, not on the wire.** The
   `FolderCodec` trait gains a method with a default body that forwards to
   `check`, taking the label-to-key-property pairs the host records
   ([ADR-0877](./0877-markdown-is-the-built-in-folder-codec.md)). The host
   calls it, and the markdown codec overrides it. A codec behind
   `relate-codec/1` keeps the default, so `GraphDelta`, the `check`
   request and every child's decoding are unchanged. A label with no
   recorded key is inferred over the delta by the checkpoint's own
   inference.
3. **One segment rule.** The pure per-segment rules — control byte,
   trailing dot or space, Windows device name with any extension, 8.3 short
   name — move from the host's path module to `relate-model::folder_codec`.
   The host's patch-path check and the markdown check both call them. The
   crate boundaries stay as they are: the codec crate links only core,
   model and markdown.
4. **Out of scope.** Which spelling a key value is read back in after a
   reopen is a separate question and is not decided here.

## Alternatives considered

- **A `keys` member on `GraphDelta`.** It reaches every codec child for
  one codec's need, changes a protocol shape that denies unknown members in
  the host's own types, and needs the extension spec and every scaffold
  checked. The in-process method gives the same answer with no wire change.
- **Defuse `con.txt` in the sanitizer, as bare `con` is.** That adds a
  third copy of the device rule and renames a node's file where the
  checkpoint refuses today; the expected behavior is a refusal at write
  time with the existing typed error.
- **A repair tool for a stuck checkpoint.** A store that needs repair after
  an ordinary `CREATE` is still stuck; the gate's purpose is that it never
  gets there.
- **Run the whole checkpoint encode at every commit.** The cost would grow
  with the folder, which ADR-0837 rules out.

## Consequences

- A name the vault cannot write fails the `CREATE` or `SET` that
  introduces it, commits nothing, and leaves the store checkpointable.
  Existing stores already holding such a node still refuse their
  checkpoints until it is deleted; the gate does not rewrite history.
- The gate does more per commit for the nodes in the delta: a sanitize and
  a path check each, with no folder read.
- A new codec rule about names changes the checkpoint and the gate
  together, because they share the derivation.
- Tests: each probed name is refused at `CREATE` and `SET`, and the
  store checkpoints afterwards. A planted fault that disables the gate's
  call turns them red.
