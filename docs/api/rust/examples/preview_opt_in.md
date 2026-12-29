# Preview opt-in example

Run with `cargo run -p relate --example preview_opt_in`.

The preview opt-in resolves once at `Database::open` as the union of
three additive sources (ADR-0371 as amended by ADR-0719 and ADR-0931): the
`RELATE_PREVIEW` environment variable, the typed
`OpenOptions.preview` field (an already-resolved set: the embedder
parses its own spelling once with `PreviewFeatures::parse_named`, returning
`ParsedPreview` whose `warnings()` report any unknown names without failing —
the embedder's source, and the only
one a wasm host has), and the
store-committed `relate.yaml` `preview:` list (a directory store's
declared client contract, or a `.rl` bundle's in-band copy: the engine
never edits the file; `version` defaults to `1` when omitted (ADR-1079),
an unknown key or format version fails the open
naming the file, while an unknown preview feature name warns and is ignored). None removes; no runtime surface — procedure, API, or
command — reads or writes the set afterwards.

The example drives the typed field, then the same shape of store with
no source at all: `SHOW SETTINGS` reports the resolved rows
(`relate.preview.<name>`, enabled features only — an off feature is
named by nothing), the gated `db.ontology.*` family is callable under
the opt-in and refuses with the authored preview error without it, and
the second open's resolve-once contract means nothing mid-session can
flip either answer.
