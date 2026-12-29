---
type: adr
area: engine
claim: 1098aa8c346f3dbd3e70d7e891b0ef5667f91cbc
date: 2026-11-28
deciders: the maintainers
name: 0719-store-committed-config-file
status: proposed
tags:
  - cli
  - dialect
  - ontology
  - python
  - storage
  - wasm
title: "A store-committed config file: relate.yaml carries the store's client contract — preview opt-in, schema locator, capability floor"
REFERENCES:
  - "[[adr/0074-single-file-bundle-vfs]]"
  - "[[adr/0116-fixed-namespaces-community-edition-semantics]]"
  - "[[adr/0120-ontology-document-persistence]]"
  - "[[adr/0371-preview-feature-gating]]"
  - "[[adr/0378-ontology-procedures-preview-gate]]"
  - "[[adr/0406-markdown-vault-snapshot-codec]]"
  - "[[adr/0649-vault-committed-ontology-file]]"
  - "[[adr/0703-vortex-store-preview-gate]]"
  - "[[adr/0837-folder-codec-commit-gate-and-ontology]]"
  - "[[adr/0896-a-store-names-its-folder-codec]]"
  - "[[adr/0931-warn-on-unknown-preview-features]]"
  - "[[adr/1079-relate-yaml-default-version]]"
---

# 0719: A store-committed config file

## Context

The preview opt-in is per-machine: `RELATE_PREVIEW`, read once at open
([ADR-0371](./0371-preview-feature-gating.md)). A store shared through
version control — a markdown vault ([ADR-0649](./0649-vault-committed-ontology-file.md)
on the codec of [ADR-0406](./0406-markdown-vault-snapshot-codec.md)) or a
native directory store — carries its data and, since ADR-0649, its schema,
but not its dialect needs: every machine that opens it must export the
same variable or see a different dialect, and a fresh clone starts
disagreeing. WASM has no process environment at all ([ADR-0593](./0593-system-ontologies-visibility-preview-gate.md)'s
own consequence), so an env-carried opt-in is unreachable there for every
store shape.

ADR-0649's committed ontology file sharpened the question without
answering it: its presence seeds the vault's mapping — vocabulary, key
bindings, graph type, indexes — unconditionally, and a store whose
schema comes from an ontology document is a store whose clients plausibly
need the `ontology` surface. [ADR-0371](./0371-preview-feature-gating.md)
recorded the two ends of the spectrum and rejected both a CLI flag and a
stored setting; what was missing was the middle: a declaration that
travels with the store the way its schema now does, explicit the way the
env var is, and per-store the way nothing today is.

## Decision

1. **The file.** `relate.yaml` — one spelling, no JSON twin — at the root
   of any directory store, markdown vault or native directory alike.
   A `.rl` bundle's flat inode space is a root of its own: the bundle
   may carry the file in-band, and every publish/clone carries it —
   the source's exact bytes, re-read and re-validated at the cut (a
   config edited since the source's open travels as it now stands; an
   invalid edit refuses the clone), written into the destination the
   engine itself is creating. Into a markdown destination the carry
   also brings the committed ontology file the source resolves — a
   fixed root spelling or the file the `markdown.ontology` locator
   names — verbatim at the same path: a vault's committed schema is
   files beside its notes, and a carried locator must name a file the
   clone holds (a locator naming a missing file refuses the clone with
   the open's own refusal). Every other codec stores its schema in its
   snapshot, which the checkpoint already carries. The engine still never edits the
   user's file: an in-band copy inside an engine-owned single-file
   artifact is the checkpoint's own trust shape (ADR-0120 §7's
   carried document), not an edit of committed content — and it
   never touches the source. The bundle's in-band copy changes only
   by a carry into a bundle the engine creates or by decision 8's
   sidecar import, the one host-side write: the user hands a file
   in, and the engine marks it consumed. A `:memory:` open is empty by
   construction, while a caller-built in-memory VFS is a directory
   store and carries one like any other — the rule is the store's
   shape, not its URI.
   A file with no YAML content at all — empty, blank, or comments
   only — declares the default contract, exactly as an absent one.
   User-owned committed content: the engine reads it and never edits
   it (ADR-0649 decision 1's rule, extended), and it is invisible to
   every codec walk, checkpoint, and deletion phase — and known to
   the fresh-root adoption check, so a new root may carry one before
   its first open without reading as legacy residue. An absent file
   is exactly today's behavior.
2. **The format.** Three top-level keys at version 1:
   - `version:` — required, integer, currently `1`. An unknown version
     refuses the open naming the file: the format's own forward
     compatibility, never an engine-release pin.
   - `preview:` — a list of registered feature names, the same kebab
     vocabulary and the same fail-closed unknown-name contract as
     `RELATE_PREVIEW` (the one registry stays the single name table).
     Each item is one name, resolved on its own — a typed list never
     round-trips through the variable's comma grammar.
   - `markdown:` — the markdown codec's own namespace, consulted only
     by the markdown codec's load. Its one key at version 1,
     `ontology:`, is a vault-root-relative path to the committed
     ontology document, replacing ADR-0649's fixed root spellings for
     that store; the path is bound (`..` segments, backslashes and
     absolute paths refuse) and canonicalized through the VFS's own
     segment policy, so `./ontology.yaml` names the same file as
     `ontology.yaml`. The namespace exists because a committed schema file is
     a markdown vault's concept — the vault's durable form is the
     files themselves, while every other codec stores its ontology in
     its own WAL and snapshot (ADR-0120) — so on any other codec the
     section is inert, a deliberate no-op that lets one config travel
     beside stores of different codecs. Inert is scoped to known keys:
     the section's shape validates on every store, so a typo refuses
     on any codec. More than one source for the committed document —
     both fixed spellings, or a locator beside a fixed spelling naming
     a different file — is one ambiguous-source refusal naming every
     source: the pair refusal ADR-0649 decision 1 already holds,
     widened to the locator.
   Unknown keys refuse — top level or inside a namespace: an
   engine-native format, where a typo must not silently no-op. The
   reader is one typed model whose fields are the key vocabulary, and
   every refusal names the file under one prefix and one error class.
   The format ships a published JSON Schema
   (`relate/relate-storage/schema/relate-yaml-1.schema.json`, draft
   2020-12) for editor validation and autocomplete. It pins the
   file's shape — keys, value types, the closed vocabulary at every
   level — and a drift-guard test checks each of those against the
   reader, failing closed on any schema keyword it does not mirror.
   Preview names and the locator's path bound stay the engine's alone
   (the schema carries no pattern): the engine's refusals carry the
   better errors (the known-features list, the file's name) than any
   stale enum or regex in a schema could.
3. **The resolution contract.** One open resolves the preview set as the
   union `RELATE_PREVIEW ∪ relate.yaml's preview ∪ OpenOptions.preview`.
   All three sources are additive; none removes — a machine may opt into
   more than the store declares, never into less. The set is read once at
   open and nothing runtime — procedure, API, or command — reads or
   writes it afterwards. The presence of the ontology file implies
   nothing: ADR-0649's re-cut (this change) keeps its mapping role
   unconditional and makes its dialect role an explicit declaration.
   The storage-representation row ([ADR-0703](./0703-vortex-store-preview-gate.md)'s
   `vortex-store`) resolves at the open tail over the full union: the
   preflight keeps its early fail-before-lease refusal for the
   environment and option sources, and the authoritative resolution —
   the one the attach uses — runs once the store's declaration has
   joined, so a `relate.yaml` declaration of the row attaches exactly
   like the variable's. The sources are built once, where all three
   are known: the preflight carries only the two it can see.
4. **The capability floor is names, not engine versions.** A client that
   does not know a name the file declares refuses the open naming it and
   the known names — the same loud failure as an unknown env name. A
   client that knows the name but lacks the capability — a
   cargo-feature-gated row — refuses through [ADR-0703](./0703-vortex-store-preview-gate.md)'s
   closed form. No version-to-capability table exists or is added: the
   registry is the one capability table.
5. **The typed carrier.** `OpenOptions.preview` — an already-resolved
   preview set — is the embedder's opt-in. Each surface parses its own
   spelling once, at its own boundary, with the one grammar, so a bad
   name refuses where it was written: the wasm bindings' open and
   constructor gain the parameter (page init code, which alongside
   this file is the only carrier a wasm host has), the Python
   bindings' open gains the keyword, and the CLI gains
   `--preview NAME[,NAME]` for interactive sessions. The three
   carriers are one vocabulary in the engine — each source's parse
   name and provenance label derive from it.
6. **`SHOW SETTINGS` gains the store's resolved preview state, and
   joins the administration family.** The command already ships as the
   static settings catalog (live-verified parity rows); this change
   adds one row per enabled preview feature —
   `relate.preview.<name>`, value `true`, `is_dynamic` false
   (decision 3: resolution is once at open; the parity column reports
   it honestly) — whose description carries the **provenance**:
   which sources enabled the feature (`RELATE_PREVIEW`, the store's
   `relate.yaml`, the typed opt-in), joined for the multi-source
   case. The union's parts are the stored fact on the store's
   services bundle and the union derives from them, so the parts and
   the whole cannot drift and the report answers *why* a feature is
   on — over a union of sources, which no settings surface in the
   field does (the nearest, a server-side single-file provenance
   column, reports one config file's origin). A gated
   feature's name appears only while enabled — a hidden name is named
   by nothing ([ADR-0593](./0593-system-ontologies-visibility-preview-gate.md)'s
   rule); none enabled, no rows. And the command joins
   [ADR-0116](./0116-fixed-namespaces-community-edition-semantics.md) §2's
   any-namespace administration family: a read-only report, never a
   mutation.
7. **The charter.** The file holds the store's client-facing contract —
   dialect surface, schema location, format version — the things every
   machine that opens the store must agree on for it to behave
   identically. Machine policy (memory limits, traversal caps,
   durability mode, CSV roots, cadences) never rides it: those may
   legitimately differ per machine, and committing them would be a new
   trust class with no interoperability payoff. Every future key is its
   own decision.
8. **The `.rl` sidecar import.** A bundle's in-band copy is out of an
   editor's reach, so the edit is a `relate.yaml` beside the bundle's
   host file — the same spelling, in the directory holding the `.rl`.
   A writable open (adopt-or-create; a bundle this open creates
   included) imports it, so the open resolves the imported contract:
   the file validates whole through the one reader before the bundle
   is opened (a refusal names the host file, refuses the open and
   changes nothing — a missing bundle is not even created); under the
   bundle's exclusive lock, before the load reads the config, its exact
   bytes become the bundle's in-band copy, durable through the
   bundle's own publication barrier; and only then is the host file
   renamed to `relate.loaded.yaml` (replacing an earlier one), so the
   next open does not import it again — unless the host file changed
   since it was read, in which case it stays for the next writable
   open to import. A file with no YAML content —
   empty, or blank and comment lines only — clears the in-band copy
   instead. A crash between the in-band write and the rename leaves
   the sidecar in place, and the next writable open imports the same
   bytes again: the import is idempotent. A read-only, ephemeral or
   follow open ignores a pending sidecar and resolves the in-band
   copy; the file waits for the next writable open. A
   create-exclusive open (a publish) imports nothing: its own carry
   decides the destination's file. Every `.rl` in one directory reads
   the one spelling, so the first bundle there opened writable
   consumes it; a bundle inside a directory store's root never reads
   that store's own file, because the open refuses a bundle nested
   under a store's identity.

## Alternatives considered

- **Presence-implied opt-in — the ontology file's presence enables the
  `ontology` feature.** Rejected: explicit over implicit. The file's
  mapping role (how the vault loads) and its dialect role (what the store
  asks its clients to admit) are separable, and the second is a contract
  a store owner declares on purpose; ADR-0649's re-cut records the split.
- **Engine version ranges (`min_version`, `requires: ">=X"`).** Rejected:
  a second version-to-capability table that goes stale in both
  directions; error text naming neither the missing capability nor its
  remedy; blind to cargo-feature builds that satisfy a version and lack
  the capability. Names resolve all three precisely through the one
  registry, and the `version:` key covers the file format's own
  compatibility.
- **Neo4j's `dbms.setConfigValue` parity — runtime mutation of
  settings.** Rejected: the engine resolves once at open by design
  ([ADR-0371](./0371-preview-feature-gating.md); the store-level services
  bundle, the plan cache, statement admission), and a mid-session
  dialect flip buys cache-invalidation rules for an interactive
  convenience an open-time flag already serves.
- **Config in the `.relate/` sidecar.** Rejected: per-machine derived
  state — the entire problem is that it does not travel with version
  control.
- **A locator key inside the ontology document.** Rejected: circular —
  the engine must find the file before it can read anything in it, so
  nothing inside a file can free its name. Discovery starts at a fixed
  well-known name, and only a pointer in a different, fixed-name file
  can free this one.
- **Leave a bundle's config immutable, changed only by re-cloning
  from a directory store.** Rejected: editing one key of a portable
  artifact would take a round trip through a directory store. The
  sidecar import keeps the file the interface — the same spelling,
  the same reader — and leaves no second file to drift beside the
  bundle once it is consumed.
- **A per-bundle sidecar spelling (`<name>.relate.yaml`).** Rejected:
  it cannot land in the wrong bundle, but it gives the one file a
  second spelling for one store shape. The shared spelling's cost, the
  first writable bundle in a directory consumes the file, is stated in
  decision 8.
- **A `relate.json` twin.** Rejected: an engine-native format needs one
  spelling. The ontology file's YAML/JSON pair exists because that
  document is an external-spec format found as JSON in the wild; this
  file is not.

## Consequences

- A store's dialect travels with it: a fresh clone, a pulled edit, a
  wasm host, a Python embedder open the same surface. `docs/` becomes
  the first consumer — its `relate.yaml`, landing in this change,
  declares `preview: ontology` for the ADR vault.
- [ADR-0371](./0371-preview-feature-gating.md) (still proposed) is
  amended in this change: the opt-in resolves as the union of the three
  sources, and its rejected alternatives on a CLI flag and a stored
  setting are re-cut by decisions 3 and 5. [ADR-0649](./0649-vault-committed-ontology-file.md)
  (still proposed) is re-cut in the same change: the committed
  application splits — mapping facts unconditional, document state under
  the feature. [ADR-0116](./0116-fixed-namespaces-community-edition-semantics.md)
  (accepted) gains a Later-references note for `SHOW SETTINGS`.
- The trust boundary is ADR-0649's, extended from schema to dialect:
  anyone who can commit to the store's repository changes the dialect
  surface for every machine that opens it — review a `relate.yaml`
  change like DDL. Preview features in it are declared moving
  dependencies (non-final by definition), so a store pinning its dialect
  to one is choosing churn until the row graduates; when a registry row
  is deleted at graduation, a config still naming it fails loudly on the
  new engine, and the fix is a one-line store edit.
- `RELATE_PREVIEW` keeps its exact contract where an environment exists
  — the machine's local extra on top of the store's declaration. No
  stored setting is added: the durable form is committed content, never
  WAL state.
- The published JSON Schema is the format's editor face: editors
  validate and autocomplete `relate.yaml` against it (the
  `yaml-language-server` modeline in `docs/relate.yaml` is the living
  example), and the drift-guard test keeps its shape in step with
  the reader — the first embedded-database config file we know of
  with a schema, and the first whose schema is tested against the
  engine that reads the file.
- The `.rl` carry makes the portable artifact self-describing: a
  bundle opened anywhere resolves the contract it was cloned with —
  no environment, no flag — and a clone chain propagates it (each
  hop re-reads and re-validates at its cut). Cloning a store with no
  config invents none. The sidecar import (decision 8) is how a
  bundle's contract changes in place: drop a `relate.yaml` beside it
  and open it writable — an empty one clears the contract, and the
  consumed file stays behind as `relate.loaded.yaml`.
- Docs and skill obligations ride the same change: the
  `docs/api/{cli,rust,python,wasm}` specs, the CLI flag table and
  hand-written `--help`, the bundled skill references, AGENTS.md's
  dialect paragraph, and a changelog entry.

## Later references

- [ADR-0837](./0837-folder-codec-commit-gate-and-ontology.md) adds a
  `folder:` namespace to decision 2's format for the keys the markdown
  vault and the folder stores read: `folder.ontology`, the codec-neutral
  locator, and `folder.exclude`, the walk's exclusion list.
  `markdown.ontology` and `markdown.exclude` stay their accepted aliases,
  and both spellings declaring different values refuse.
  [ADR-0896](./0896-a-store-names-its-folder-codec.md) adds
  `folder.codec`, the folder codec the store names, with no `markdown:`
  alias.
- [ADR-0931](./0931-warn-on-unknown-preview-features.md) revises decisions
  2, 4, and 5 for unknown preview feature names: an unrecognized name in
  `relate.yaml`, `RELATE_PREVIEW`, or a surface's typed opt-in now emits
  a warning and is ignored instead of refusing the open, while unknown
  YAML keys, wrong format versions, wrong value types, and uncompiled
  cargo-feature rows remain fail-closed.
- [ADR-1079](./1079-relate-yaml-default-version.md) revises decision 2
  so `version` defaults to `1` when omitted from `relate.yaml`, while
  explicit unknown or wrongly typed `version` values remain fail-closed.
