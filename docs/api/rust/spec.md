# Rust crate — spec

Crate: `relate`. Errors: `relate::Error` / `relate::Result<T>`.

## `Database`

| Method | Contract |
| --- | --- |
| `Database::open(uri)` | Open `:memory:`, a filesystem path, or `file://…`. `s3://` is rejected (ADR-0044). Always materializes the live graph from the snapshot (if any) plus WAL replay (ADR-0014); corrupt JSON snapshot values, unsupported stored Geometry or unsupported `value_encoding` return `Error::Storage` instead of exposing a partially decoded graph (ADR-0087). The snapshot's format marker is validated before WAL recovery (ADR-0114): a Parquet manifest `format_version` of 1 to 10 is accepted (`unsupported snapshot version N` otherwise; 4 is a v3 manifest plus `ontology_path` selecting the store's immutable `ontology/<128-bit-hex>.json` object, ADR-0120 §5; 5 to 10 record the wide-column part encoding (ADR-0534) — one typed column per promoted property key plus a residual tagged-JSON tail — 6 being 5 plus `ontology_path`; 7 and 8 are 5 and 6 with a vector stored as its packed buffer, ADR-0735; 9 and 10 are 7 and 8 with promoted `FixedSizeList` vector columns, ADR-0818), and JSON `graph.json` must have `value_encoding` absent or 2 to 6 (`unsupported graph value encoding: N`; 3 is encoding 2 plus the inline `ontology` document field, ADR-0120 §6; 4 and 5 are 2 and 3 with a vector stored as its packed buffer, ADR-0735; 6 adds the `uuid` property tag an older binary refuses closed at the gate, ADR-0747) and `read_only` false (`read-only snapshot not supported`); such a failure leaves every WAL segment unchanged. A supported-older store (Parquet manifest `format_version` 1 or 2, JSON `value_encoding` absent) is migrated to the current format in place — legacy-reader load, WAL replay, checkpoint at the current format, WAL rotated to a fresh current-magic segment — with no user action and no downgrade path: at open when the WAL holds an uncheckpointed tail to publish, otherwise at the first checkpoint that publishes, so a writable open that commits nothing leaves the store byte-identical (ADR-0127, ADR-0854; see [Store version compatibility](#store-version-compatibility-adr-0127)). `OpenOptions.read_only` serves that legacy reader and does not rewrite the store (ADR-0136). A store holding an ontology — committed or still pending in the WAL — has `MDBWAL04` WAL segments where a store without one has `MDBWAL03`; `MDBWAL01` and `MDBWAL02` (the same pair before ADR-0735) stay readable and the WAL never migrates (ADR-0120 §4). Open loads the stored document (nothing is derived from it, ADR-0229 §3 — the document is reachable only through the `db.ontology.*` procedures), a `db.ontology.set` committed but not yet checkpointed survives reopen through WAL replay (ADR-0120 §2), and open still screens the folded document's syntax and value model — never the version gate or the schema validator — so a corrupt record fails open while a pre-bump document stays readable (ADR-0364 §4). An existing store keeps the codec its files record (`manifest.json` / `graph.json`); a manifest without a `codec` field means Parquet (ADR-0050). A new store uses Parquet when the `parquet` feature is compiled in and JSON otherwise. `OpenOptions.snapshot_codec: Some(SnapshotCodecKind::Markdown)` (ADR-0406) makes a directory an Obsidian-compatible vault — the markdown files with YAML frontmatter are the durable snapshot read at open and written at checkpoint, the WAL and engine state live under the vault's hidden `.relate/` directory, and a fresh external vault bootstraps its schema (per-label key properties, the relationship-type vocabulary) into the sidecar on first writable open. Under `OpenMode::ReadOnly` (with no explicit `wal_dir`) or `OpenMode::Ephemeral` (ADR-0807), a never-bootstrapped markdown vault (no `.relate/`, lock, or legacy markers and no classic snapshot files) loads directly into memory with zero disk mutations using an empty in-memory read-only WAL — auto-detected from non-hidden, non-reserved `.md` files or a committed ontology (`ontology.yaml`, `ontology.json`, or `relate.yaml` declaring `folder.ontology` (or `markdown.ontology`)), or on any existing directory (even empty) when `snapshot_codec: Some(SnapshotCodecKind::Markdown)` is set; bootstrapped and legacy vaults keep their existing WAL/sidecar/refusal path. A vault file whose frontmatter block is present but does not parse fails the open with `Error::Storage` naming the file and the parse error with its line (ADR-0746) — never a body-only load with the file's properties and links silently dropped; a file with no frontmatter block at all stays a legal body-only file. A writable open of a store still carrying the legacy `.cypherlite/` engine directory adopts it with one directory rename as the last step before the lease — an open refused by any earlier check never renames it; a read-only open refuses a legacy markdown sidecar closed, naming that one writable pass (ADR-0623).  A store that resolves to Parquet, or an explicit Parquet request, fails here with `Error::Storage` in a build without that feature (see [Cargo features](#cargo-features), ADR-0105). `RELATE_SNAPSHOT_FORMAT` applies only to empty URIs. Storage I/O goes through a synchronous VFS (ADR-0072): `:memory:` is an in-process `MemoryVfs` (process-ephemeral); a path ending in `.rl` is a single-file `BundleVfs` (ADR-0074; `.cl` stays accepted as the legacy extension, ADR-0517 §5); other path/`file://` URIs are `NativeVfs` directories. Persistent ownership is acquired before bundle initialization or WAL recovery (ADR-0097). Negative or `i64::MAX` node/relationship IDs, relationship endpoints, and pull-identity local IDs in WAL, or pull-identity snapshot maps, return `Error::Storage` without applying the invalid record/map; the `i64::MAX` sentinel is also rejected in persisted Parquet and JSON graph IDs (ADR-0086). Persistent URIs start a checkpoint timer (ADR-0041) at `RELATE_CHECKPOINT_INTERVAL_SECS` (default 300; `0` off). Honors `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` (`SIZE`: bytes or `mb`/`mib`/`gb`/`gib`; ADR-0042). Local `LOAD CSV` is denied unless `RELATE_LOAD_CSV_DIR` explicitly enables it (ADR-0081). `RELATE_PATTERN_ENGINE` (ADR-0519) is the diagnostic pattern-engine switch, read once here: `auto` (unset or blank) routes as today, `nfa` forces the frontier NFA rung (ADR-0478) onto every frontier-compilable clause, `walk` stands the traversal kernels down to the per-row walker; a value that is not `auto`/`nfa`/`walk` is `Error::Semantic` failing the open (`invalid RELATE_PATTERN_ENGINE: … expected auto, nfa, or walk`) — never a silent default. Diagnostic-only, never Cypher syntax; no stability promise. |
| `Database::open_with(uri, OpenOptions)` | Same as `open`, with `wal_dir`, `checkpoint_interval`, `durability_mode`, `logical_graph_size_limit`, `concurrent_logical_workspace_limit`, `wal_payload_limit`, `expression_memo_budget`, `max_traversal_depth`, `safe_mode`, `vortex_store`, `preview`, `snapshot_codec`, `markdown_body_properties`, `folder_codec`, `load_csv_dir`, `load_csv_max_bytes`, `load_csv_remote`, `advertised_address`, and `load_threads`. The Parquet codec's checkpoint format is the wide-column part encoding (ADR-0553, ADR-0818): every Parquet store writes wide parts — one typed column per promoted scalar or fixed-size vector property key beside a residual tagged-JSON tail — and a `format_version` 9 manifest (10 while the store holds an ontology). A legacy-encoded store (a pre-ADR-0553 manifest at 3/4) is readable as is and upgrades at its next checkpoint, one re-encode, never the reverse. `durability_mode: None` uses `RELATE_DURABILITY_MODE` (full/everysecond/snapshot; a bad value is `Error::Semantic` failing the open) or `Full`; `Some(mode)` wins and is not persisted. `snapshot_codec: None` uses `RELATE_SNAPSHOT_FORMAT` or the build's default for empty URIs; existing directories must match. `Some(SnapshotCodecKind::Parquet)` in a build without the `parquet` feature is `Error::Storage`, never a JSON fallback. `load_csv_dir: Some(path)` overrides `RELATE_LOAD_CSV_DIR`; `None` uses it or denies local files. `load_csv_max_bytes: Some(n)` overrides `RELATE_LOAD_CSV_MAX_BYTES` (a `SIZE` within the same 1..=64 MiB range); `None` uses it or the 8 MiB default, and a bad value is `Error::Semantic` naming the variable. `safe_mode: true` (LABS-680, ADR-0477) refuses the agent-typical shapes listed under [`Database::is_safe_mode()`]. The same options carry ADR-0890's create mode (`OpenOptions::create`): `IfMissing` (the default, every existing entry point) adopts an existing store or creates a missing one; `MustExist` never creates — a missing or empty-root store fails with the typed `Error::StoreNotFound { detail }` rendering `storage error: store not found: <path>`, a zero-length `.rl` file with the invalid-store-file refusal (`not a Relate .rl bundle (missing magic MDBCLB01)`, never initialized); `MustNotExist` creates only — an existing entry fails with the typed `Error::DestinationExists` (`storage error: destination already exists: <path>`), atomically on both physical forms, so of N concurrent opens exactly one wins. Read-only modes treat `IfMissing` and `MustExist` alike (they never create) and refuse `MustNotExist` with a semantic error; `:memory:` is never preexisting (`MustExist` refuses as not found, `MustNotExist` succeeds); a caller-supplied `Vfs` carries the pool spelling (`MustNotExist` = an empty pool, `MustExist` = a pool holding at least one entry). |
| `Database::snapshot_data_bytes()` | Sum of the latest snapshot objects (`manifest.json` plus Parquet parts and the selected immutable pull-identity map, or `graph.json`). Legacy v3 manifests without a selector count the optional `pull-identity.json` sidecar. WAL is excluded. `0` if no checkpoint has been written. On a private `:memory:` store only an explicit `checkpoint()` writes a snapshot, so the value stays `0` until one runs (see `checkpoint()`). A missing manifest-referenced part or selected map is `Error::Storage`; absent v1/v2 monoliths and unreferenced files are excluded. A failed metadata lookup for a present object is an error; JSON manifest and pull-map objects are capped at 16 MiB by VFS metadata and opened-handle length. |
| `Database::checkpoint()` | Write codec-owned store files for rows visible at a pinned `snapshot_ts`, including named schema and validated typed SHOW theater state (index details/options, the fixed namespaces' settings rows (ADR-0116 §8), graph types, derived constraints and enforced labels; ADR-0095). Theater-absent legacy Parquet/JSON snapshots or WAL replay with historically unknown enforced labels keep the theater field absent on checkpoint, preserving known legacy behavior through WAL recycling; a fully complete candidate emits the typed field. A new incomplete named label-existence constraint returns `Error::Storage` before writing any shard, map, graph or manifest. A commit or replication append never waits for a checkpoint under the closed-segment budget: the checkpoint freezes its cut (WAL pin, snapshot pin, schema and dirty-id image) under the publication boundary a commit also takes, then dumps beside commits (ADR-0643); over the budget a commit group waits for the in-flight checkpoint and its recycle (ADR-0644). A checkpoint waits for an in-flight checkpoint, and checkpoints fail closed while the handle is fenced (ADR-0094). A failed checkpoint's dirty ids are handed back so the next one covers them. Parquet rewrites dirty id windows under immutable generation-unique part paths (ADR-0022, ADR-0089); invalid persisted part metrics or a theater image that makes the manifest exceed 16 MiB return `Error::Storage` before replacing the checkpoint. Manifest serialization stops at the 16 MiB cap instead of allocating an unbounded JSON buffer. JSON rewrites `graph.json` in full (ADR-0050), including the inline `pull_identity` map (ADR-0106), rejecting negative next-ID counters, pull-identity local IDs outside `0..i64::MAX`, and unrepresentable core temporal properties or other invalid persisted values with `Error::Storage` before writing `graph.json` or advancing its manifest (ADR-0087). A store holding an ontology checkpoints it too (ADR-0120 §5/§6): Parquet writes the document as one immutable `ontology/<128-bit-hex>.json` object and publishes a manifest selecting it with `ontology_path` at `format_version: 10`, retiring the old object only after publication; JSON carries the document as the inline `graph.json` `ontology` string, written with `value_encoding: 5` (6 instead when the checkpoint's property content crossed a UUID, ADR-0747). A store without an ontology keeps manifest v9 / `value_encoding` 4 — 6 while uuid-bearing content remains — so after a `db.ontology.drop()` and a checkpoint the store returns to the pre-ontology format (WAL segments return to `MDBWAL03` once the `MDBWAL04` segments are recycled), and a store that never set an ontology is byte-for-byte unchanged (ADR-0120 §8). Every checkpoint also rewrites the store's schema text mirror under `.relate/schema/` inside the store directory (ADR-0481, unconditional, no flag): `graph-type.cypher` — the canonical graph type body, absent when the store has no graph type; `ontology.json` / `ontology.yaml` — the ontology document verbatim under the extension naming its format, at most one, both absent when none is set; and `schema.cypher` — one `CREATE INDEX` / `CREATE CONSTRAINT` statement per renderable catalog entry in the catalog's name order (entries with no standalone `CREATE` form are omitted, not fabricated), each the `SHOW INDEXES` / `SHOW CONSTRAINTS` `createStatement` rendering, always present and empty for a schema-less catalog. The manifest and the WAL stay authoritative; the text set is a mirror never re-parsed at open — when the folder exists, open verifies it against the checkpointed state and any drift (changed, missing, or extra file) fails closed with `Error::Storage` naming the file; schema changes still WAL-pending are not drift. Recycle closed WAL only after successful durable manifest publication (ADR-0020, ADR-0045). An explicit `checkpoint()` always writes a snapshot with the store's codec, `:memory:` included. Automatic checkpoints (WAL rotation and close/persist-on-drop) of a private `:memory:` store (the engine built its VFS and no caller holds it) write no snapshot: they only recycle closed WAL up to the checkpoint LSN and GC old versions, on every target and in every build (ADR-0105). A store on a caller-supplied VFS (`Database::open_vfs`) dumps before recycling like a directory store, whether or not that VFS reports `durable()`, so reopening the VFS keeps every acknowledged commit (ADR-1048). Every store that dumps (directories, `.rl` bundles, a caller-supplied VFS) dumps before recycling whenever there is anything to publish: a checkpoint whose WAL holds no uncheckpointed work over an already-published snapshot writes nothing at all — no image rewrite, no recycle, no GC (ADR-0646). That skip covers every automatic and close-path trigger; an explicit `checkpoint()` never takes it, keeping the codec validations that run only on an explicit dump (e.g. the Parquet part-metrics refusal above) and the always-writes contract. |

| `Database::checkpoint_if_pending()` | The close-path checkpoint shape (ADR-0646): exactly [`Database::checkpoint()`](#databasecheckpoint)'s publication for a session that committed or replayed a pending WAL tail, and nothing at all — no byte rewritten — for a session whose WAL is clean over an already-published snapshot. The CLI's final checkpoint and every served-surface close call this; `:memory:` follows ADR-0105's automatic shape (recycle-only), so on `:memory:` use the explicit `checkpoint()` when a snapshot dump is wanted. A read-only handle succeeds without writing (the `checkpoint_if_writable` shape); a fenced handle keeps `checkpoint()`'s typed errors. |
| `Database::is_read_only()` | `true` when the handle was opened with `OpenMode::ReadOnly` or `OpenMode::Follow` (ADR-0136). Surfaces use it to skip their own close-time checkpoint. |
| `Database::is_safe_mode()` | `true` when the handle was opened with `OpenOptions::safe_mode` (LABS-680, ADR-0477); fixed for the life of the handle and never auto-detected. Safe mode refuses, at admission, three agent-typical shapes as a `Semantic` error carrying `SafeModeViolation` (CLI exit 6 and kind `semantic`, Bolt `Neo.ClientError.Statement.SemanticError`, HTTP 400/`42000`): a `CREATE`/`MERGE` of a new named node without a label; and an unbounded read (a `MATCH` body whose final `RETURN`/`WITH` has no `LIMIT` and no reducing aggregate — `collect()` does not count, and neither does a grouping key beside an aggregate, which is one row per distinct key); and a whole-store write (ADR-0849, ADR-1009: a `DELETE`, `DETACH DELETE`, `SET`, or `REMOVE` — including `MERGE … ON CREATE/ON MATCH SET` — whose target can derive, through any chain of `WITH`, `UNWIND`, `FOREACH`, `CALL`, `UNION`, or expressions, from an un-narrowed `MATCH`/`OPTIONAL MATCH`, a dynamic label/type `$(…)`, a procedure `YIELD`, or an unmodeled function; a positive static label or relationship type, property map or property/identity-equality `WHERE` filter, or `LIMIT` narrows it). An `EXPLAIN` statement is never refused, since it executes nothing (the typed preamble decides, not the text); `PROFILE` runs the statement and stays checked. A statement that writes, on a session that may not write (a read-only store, or the READ access mode), is refused with the access-mode error instead, whatever its shape; a read shape safe mode refuses stays the `SafeModeViolation`. |
| `Database::needs_reopen()` | `true` after a [`FollowGapPolicy::Yield`] follower hits a checkpoint gap or a torn WAL apply (ADR-0441). `connect` then returns `Error::ResourceLimit` named `follow-gap` with `retryable: true` (HTTP 429, `metrics.retryable: true`). The loaded graph is left in place. [`FollowGapPolicy::Reload`] never sets this. |
| `Database::clone(source, dest, CloneOptions)` | Copy a database into a new store across the full dir/`.rl` matrix (ADR-0156, ADR-0282). The format of each side is inferred from its path — a `.rl` suffix names a single-file bundle, anything else a native directory (the same classification `Database::open` applies) — so there is no format flag. `CloneOptions` is `wal_dir` plus `to_snapshot_format`; the source is opened `ReadOnly` (not `Follow`) at the LSN that load observes — including a never-bootstrapped markdown vault directory with zero source mutations (ADR-0807) — then `checkpoint_at` and an empty WAL are published into `dest`. `to_snapshot_format: None` (the default) keeps the source's snapshot codec — json stays json, parquet stays parquet; `Some(kind)` transcodes the destination checkpoint to `kind` (ADR-0163). A requested codec not compiled into this build is `Error::Storage` from the storage layer's availability check, raised before the destination is created — no partial destination is left behind. Does not append, checkpoint, migrate, trim, or recycle `source`. A directory destination's WAL is always `<dest>/wal`. `wal_dir` with a `.rl` source is `Error::Storage` from the storage layer (`wal_dir is not supported for .rl single-file databases`, ADR-0074) — a bundle embeds its WAL (ADR-0160, ADR-0163). A `:memory:` or empty source or destination is `Error::Storage`. A writer-held `.rl` source is `Error::Locked`. An existing destination, or a directory destination that is the source directory, is `Error::Storage`. Destination creation is exclusive (ADR-0161): a destination that appears concurrently — including a symlinked final component, which is never followed — is refused (`clone destination already exists`), never adopted, and never deleted. A failure after the destination file or directory is created deletes it; a removal failure is folded into the returned error. The next commit on the clone is the loaded LSN plus one. |
| `Database::open_bundle_bytes(bytes, OpenOptions)` | Open the store a `.rl` bundle's bytes carry as an ephemeral read-only view (ADR-0835). `bytes` are the exact contents of a `.rl` single-file bundle — a downloaded file, an attachment, an in-process buffer — parsed in memory through the same container validation a `.rl` path open runs (superblock CRC selection, catalog bounds, page-ownership checks; a malformed container is `Error::Storage` — `not a Relate .rl bundle`, `truncated .rl superblock` — never an empty database) with no host file, no lock, and no filesystem touch. The snapshot loads and any in-bundle WAL past the checkpoint replays exactly as a `.rl` path open does. Read-only by construction: writes and checkpoints are refused exactly like `OpenMode::ReadOnly` (`WriteOnReadOnlyAccessDatabase`), `opts.mode` is not consulted — the mode is ephemeral, the loaded source is released once the load completes (the bytes buffer is free), and the handle holds nothing open. `opts.wal_dir` is `Error::Storage` (`wal_dir is not supported for .rl single-file databases`) — a bundle embeds its WAL. Every other `OpenOptions` knob applies; the store's committed `relate.yaml` resolves in-band from the bytes alone, and the codec resolves from the store's own evidence (an explicit `snapshot_codec` must match it). Compiles on wasm32 too (ADR-0836) — the bytes backing needs no host file; a wasm32 build decodes JSON and Markdown bundles, and a Parquet bundle refuses with the codec-unavailable error. |
| `Database::clone_from_bytes(bytes, dest, CloneOptions)` | Copy the database a `.rl` bundle's bytes carry into a new store (ADR-0282, ADR-0835): the bytes open in memory as [`Database::clone`]'s frozen source — read-only, snapshot loaded, in-bundle WAL replayed, container and committed config validated — then the same publish machinery runs into `dest`. `dest` follows `clone`'s contract exactly: suffix-inferred format, exclusive create (ADR-0161) with failure cleanup, the source codec kept unless `to_snapshot_format` names another (ADR-0163), next commit at the loaded LSN plus one. `wal_dir` is `Error::Storage` — a bundle embeds its WAL; `:memory:` is refused on `dest`. The bytes are untrusted input and never receive a host path: a malformed container or an invalid committed config fails before the destination is created. `dest` is a host path — native-only; the wasm destination is the caller-supplied VFS of [`Database::clone_from_bytes_into_vfs`](#databaseclone_from_bytes_into_vfsbytes-dest-cloneoptions). |
| `Database::clone_from_bytes_into_vfs(bytes, dest, open, opts)` | Copy the database a `.rl` bundle's bytes carry into a new store on a caller-supplied `Vfs` (ADR-0836) — the clone-from-bytes grammar with the destination a VFS the caller prepared, wasm32's OPFS slot pool — and return the opened clone with its one connection: `open` is the destination store's own open request (its `snapshot_codec` is not consulted — the clone opens in the codec it published). The source opens exactly as `clone_from_bytes`'s does; the publish keeps the source codec unless `to_snapshot_format` names another (ADR-0163) and carries the committed config. The exclusive create (ADR-0161) is spelled for a pool: the destination VFS must be **empty** — any entry at all refuses as `Error::Storage` (`clone destination already exists`) before a byte is written — and a failure after the publish started, or after the clone's own open or session failed, empties the VFS back before the error returns, so the caller sees either the opened store or a reusable destination. `wal_dir` is `Error::Storage` — a bundle embeds its WAL. Compiles on every target. |
| `Database::export_bundle()` | Export the store's committed state as the exact bytes of a `.rl` single-file bundle (ADR-0935) — the reverse of [`Database::open_bundle_bytes`](#databaseopen_bundle_bytesbytes-openoptions). The cut is the one [`Database::clone`] takes, published into a fresh in-memory VFS and read back as the container image: there is no second encoder, so the bytes are the same container `clone` writes and any surface opens. The destination codec is the one `clone` resolves — the source store's own codec, with the markdown body-property inheritance a clone applies (ADR-0163, ADR-0460), never a transcode — so a source that commits `relate.yaml` naming its codec (`folder.codec: markdown`, ADR-0896) exports an image whose config and checkpoint name the same codec. Every codec a handle can hold is compiled into the exporting build, so `open_bundle_bytes` decodes what it exported; on native a JSON-codec source exports JSON (a Parquet-codec source exports Parquet), and a wasm `openBundle` reads a JSON or Markdown image but refuses a Parquet one with the codec-unavailable error (republish with `relate clone --to-snapshot-format json`). Commits after the last checkpoint are in the image (the cut checkpoints the live graph, not the last on-disk snapshot), and the image carries no WAL tail, so the store it opens starts at the exported cut's next commit. An open explicit transaction is excluded and does not refuse — its writes stay staged. Every handle exports: `:memory:`, a live store, and the ephemeral read-only `openBundle` view. A poisoned or unhealthy store, a committed `relate.yaml` that does not read and parse (ADR-0719), or a store opened through a provider-resolved folder codec (a `.rl` publish cannot encode that codec — a clone into a folder destination refuses the same) is `Error::Storage`. Mutates nothing; compiles on every target. |
| `Database::open_with_wal_dir(uri, wal_dir)` | Same as `open`, with an explicit local WAL directory. Ignored for `:memory:`. Native directory URIs default to `<dir>/wal`. Rejected for `.rl` bundle URIs (ADR-0074). A `wal_dir` under the legacy `.cypherlite/` engine spelling means "the engine's WAL directory" and follows the adopted `.relate/` spelling when the store adopts (ADR-0623) — on a fresh vault and a legacy one alike; a WAL location outside the engine directory is used verbatim. |
| `Database::open_vfs(vfs, OpenOptions)` | Open on a caller-supplied `Vfs` (ADR-0145). Snapshot and WAL share that VFS; the WAL prefix is `wal`. There is no native directory: `wal_dir` is ignored and `OpenMode::Follow` is `Error::Semantic` (`live freshness (WAL follow) is only supported for native directory databases`). `snapshot_codec: None` uses `SnapshotCodecKind::default()` (JSON on wasm32). Under `OpenMode::ReadOnly` with `snapshot_codec: Some(SnapshotCodecKind::Markdown)` on an unbootstrapped VFS (no `.relate/` sidecar and no WAL segments), `open_vfs` follows ADR-0807's zero-mutation path with an empty in-memory read-only WAL (no manifest or WAL written to the VFS). `opfs://` is not parsed here; `Database::open("opfs://…")` stays a rejected remote scheme. ADR-0623 is mode-aware in the construction: a writable open adopts a legacy `.cypherlite/` engine directory on the VFS through one `Vfs::rename` before the store is built; a read-only open never adopts — it refuses an un-adopted legacy markdown sidecar with `Error::Storage` naming the one writable pass that adopts it, and a legacy `.cypherlite/` without the manifest (a classic store's schema mirror alone) is inert, opened unchanged with nothing renamed. |
| `StoreTarget::engine_dir()` | The directory holding engine state: `Some(".relate")` for a markdown-codec store, `None` — never a sentinel string — for the snapshot-file codecs, whose engine state lives at the store root. |
| `StoreTarget::from_vfs(vfs)` / `from_vfs_with_codec(vfs, codec)` | Build that store without opening it. `from_vfs` uses `SnapshotCodecKind::default()` and cannot fail. `from_vfs_with_codec` returns `Error::Storage` when the codec is not compiled into this build, and is ADR-0623's writable pass on a caller-supplied VFS: a legacy `.cypherlite/` engine directory is adopted through one `Vfs::rename` — the same shape classification and the same refusals as the native adoption — before the sidecar is first read; a backend whose `rename` moves single entries fails closed through the rename's error, never leaving both spellings. `from_vfs` never adopts, so cold reads keep their refusal. |
| `StoreTarget::from_vfs_with_codec_opening(vfs, codec, mode, config)` | [`from_vfs_with_codec`](#storetargetfrom_vfsvfs--from_vfs_with_codecvfs-codec) carrying the open's mode and codec-specific open-time configuration (the `parse_uri_opening_with_config` shape, [`relate_storage::OpenMode`], [`CodecOpenConfig`](#codecopenconfig)): the configuration is gated **before** ADR-0623's pre-read step, so a config-refused construction never reaches the writable leg's adoption rename — the native leg's fail-before-mutation order (every refusing check first, the rename last), shared by both legs. The pre-read step then runs mode-aware inside the construction, so the mode threads past the refusal into the adoption — no writability bool at this boundary. `OpenOrCreate` adopts as above; `ReadOnly` never reaches the adoption — it refuses an un-adopted legacy markdown sidecar with the same adopt-once verdict the native read-only open raises, and a legacy `.cypherlite/` without the manifest (a classic store's schema mirror alone) is inert: the store constructs unchanged, nothing renamed; `CreateExclusive` refuses a VFS that holds any entry at all — the pool spelling of ADR-0161's exclusive create (ADR-0836), raising the verb-less `destination already exists` error the publish paths frame — and never reaches the adoption. `Database::open_vfs` constructs through it, mapping its own mode once and threading its configuration. The step itself (`codec::sidecar::prepare_legacy_engine_dir_vfs`) is the twin of the native open's pre-lease legs and stays crate-internal — this constructor is the one public path. `None` configures nothing and gates nothing. No writer lease exists on a caller-supplied VFS — its caller owns its concurrency. Wasm-safe. |
| `relate::store_info(path)` / `store_info_uri(uri)` | Cold store-metadata read (ADR-0165), re-exported from `relate_storage` with `StoreInfo`, `StoreLayout`, `StoreSnapshot`, `StoreInfoReport`, `StoreIndexInfo`, `StoreConstraintInfo` and `Manifest` so an embedder needs no direct `relate-storage` dependency (not on wasm32, which has no filesystem): answer "what is in this store?" without opening it — no WAL open or replay, no shard load, no lock acquisition — for a native directory or a `.rl` bundle (`StoreInfo::layout`, `total_bytes`, `wal_segments`). The snapshot half is the public `StoreSnapshot`: `Parquet(Manifest)` for a Parquet store (the same manifest reader and version gate as open), `Envelope { codec, checkpoint_lsn, commit_ts }` for an envelope-only codec store — JSON (ADR-0050) or Markdown (ADR-0406, read from the `.relate/` sidecar, bounded by the sidecar's own 256 MiB metadata limit — the sidecar is engine-authored and scales with the vault, ADR-0648; wasm keeps the 16 MiB ADR-0086 ceiling — checked from VFS metadata before any read, failing closed when the sidecar does not name the markdown codec) — and `None` for a fresh store before its first checkpoint, a state, not an error. `store_info_uri` accepts `file://`, rejects remote schemes and `:memory:` with `Error::Storage`. Other failures (missing database, corrupt `manifest.json`, unreadable `format_version`) are typed `Error::Storage` values, never panics. `StoreInfoReport::from_cold` projects a cold `StoreInfo` into the shared 12-key JSON wire shape (`relate info --json` and MCP). |
| `Database::live_store_info()` | `Result<StoreInfoReport>` (native targets only, ADR-1078). Takes the publication read guard only for the in-memory O(1) live `node_count` and `rel_count` and live `indexes` (`StoreIndexInfo`) / `constraints` (`StoreConstraintInfo`) catalog, releases the guard before container I/O, and returns the shared 12-key `StoreInfoReport` (`layout`: `"native_dir"`, `"bundle"`, `"memory"`, or `"vfs"` for caller-supplied VFS stores, with on-disk container and snapshot metadata read directly through the open `StoreTarget`). A poisoned/fenced handle returns `Error::Storage`. |
| `relate_storage::recorded_folder_codec(dir) -> Result<Option<String>>` | The codec name a folder store's `.relate/manifest.json` records as `codec_name` (ADR-0834 §2), read cold like `store_info` — no lease, no WAL — so a host resolves the codec to hand `OpenOptions.folder_codec` when the open names none (the CLI's `-d DIR` without `--snapshot-format`). `None` for a directory with no sidecar, a markdown vault, or a missing path; an unreadable or oversized sidecar is `None` too (the open itself reports it); a stat failure that is not an absence is `Error::Io`. Native targets only. |
| `Database::memory_usage()` | `Result<(used, limit)>`. `used` is the live logical size. `limit` is `None` when unlimited. Acquires the publication read guard (ADR-0094): a poisoned/fenced handle returns `Error::Storage` rather than reporting an empty, unlimited graph (ADR-0099). |
| `Database::open_peak_transient_bytes()` | `u64`. The most temporary memory, in bytes, the latest load held at once beyond the graph it produced: the snapshot decode and the adjacency rebuild, charged to one per-open tracker. `0` for an empty `:memory:` store; positive for a populated, checkpointed open. A `Follow` handle replaces it with the peak of each gap reload. A measurement, never a limit — `logical_graph_size_limit` does not count it (ADR-0664). |
| `Database::connect()` | New connection sharing the in-memory graph. Read-only queries check health, pin `commit_ts`, and copy named indexes, constraints and theater state (including the fixed namespaces' settings, ADR-0116 §8) under a short publication read guard, then execute without holding that guard (ADR-0013, ADR-0018, ADR-0094). A concurrent schema commit cannot change admitted SHOW INDEXES / SHOW CONSTRAINTS / SHOW GRAPH TYPE / SHOW CURRENT GRAPH TYPE / SHOW DATABASES rows. Writes execute on a private overlay of their snapshot (ADR-0016); `commit_ts` is assigned after conflict/capacity selection. Independent eligible waiters share one `sync_all`; success follows sync and application (ADR-0019). In `Full`, independent waiters share one barrier and SUCCESS waits for it; relaxed modes acknowledge after apply and rely on the later barrier/checkpoint (ADR-0077). |
| `Database::apply_replicated(commit_ts, ops)` | Replica write path: the source commit timestamp and its redo. Under the exclusive publication boundary, checks the prospective destination LSN, advancing nonzero source `commit_ts` (below `u64::MAX`), all persisted IDs, exact bounded WAL JSON and ordered graph/catalog applicability before append; a missing or previously deleted relationship endpoint, duplicate schema or invalid options rejects the entire record with its typed graph error, unchanged WAL and graph. A new named node/relationship label-existence constraint requires matching nonempty derived enforcement metadata in the same record or existing theater; missing/mismatched metadata returns `Error::Storage` before append, leaving the WAL unchanged. Historical WAL replay still accepts old unaccompanied constraints. Invalid IDs/timestamps return `Error::Storage`, and a record over the per-record 64 MiB WAL payload cap returns the capacity refusal `Error::Capacity { kind: CapacityKind::WalPayload, .. }` (ADR-0492, reclassified ADR-0494); missing endpoints return `Error::Semantic`. Then follows the configured durability mode: appends once, barriers once for `Full` (relaxed modes acknowledge after apply and use the later barrier/checkpoint), and applies the same redo, including pull identities. Returns the assigned destination LSN. Growing redo can return `Error::Capacity`; Physical write, barrier, rotation or unexpected post-sync apply errors fence the handle with a distinguishable `Error::Storage` containing `uncertain WAL outcome`; close and reopen rather than retry in-process (ADR-0094). |
| `Database::register_procedure(proc)` | Register a TCK / user procedure visible to later `query` calls. The registry is store-level (ADR-0116 §10): the procedure is callable from every namespace session. |
| `Database::connect_namespace(name)` | New connection whose session namespace is `name` (ADR-0117 §2): `neo4j` or `system` (ADR-0116 §1, ADR-0830), matched case-insensitively. Any other name is `Error::DatabaseNotFound { name }`, whose `Display` is `semantic error: DatabaseNotFound: Graph not found: <name>` (ADR-0146, ADR-0307). Parses `name`, then delegates to `connect_typed`. See the [runnable namespace example](examples/namespace.md). |
| `Database::connect_typed(namespace)` | New connection in the typed session namespace (ADR-0150): no parsing — but a hidden namespace (ADR-0830: `Namespace::SystemOntologies`) still fails with `Error::DatabaseNotFound`, indistinguishable from an unknown name. The canonical constructor — `connect()` is `connect_typed(Namespace::Neo4j)`. |
| `Database::ontology_tool_catalog()` | `Result<Arc<OntologyToolCatalog>>` (ADR-0912). Resolved tool catalog extracted from the store's committed Ontology Graph Spec 2.0.0 document (model, node, and relationship `extensions.tools`), cached per committed revision; returns an empty catalog when no ontology is stored. Re-exported catalog types on `relate`: `OntologyToolCatalog`, `ResolvedTool`, `ToolScope`, `ToolScopeKind`, `ToolSearchQuery`, `ToolType`, `ToolParameter`, `ToolParameterType`, `CatalogWarning`, `NameAdjustment`, `ToolArgError`, `ParseToolScopeError`, `ReservedNameCollision`, `ReservedToolNameError`. |
| `Database::ontology_revision()` | `u64` (ADR-0912). Monotonically increasing revision counter bumped whenever a committed `db.ontology.set`, `db.ontology.drop`, direct facade set/drop, or follower reload changes the stored ontology document. |
| `Database::preview_features()` | `PreviewFeatures`. Returns the preview feature opt-in set resolved once at open (union of `RELATE_PREVIEW`, `relate.yaml`, and `OpenOptions::preview`). |
| `Database::preview_warnings()` | `&[PreviewWarning]`. Returns typed warnings recorded at open for unrecognized preview feature names in `RELATE_PREVIEW` and `relate.yaml` (ADR-0931). |
| `Database::mcp_store_info_enabled()` | `bool` (ADR-1078). Returns whether the store's committed `relate.yaml` declared `mcp.store_info: true` at open (`false` by default). |

When `RELATE_COMMIT_TIMING=1`, each commit records histograms for six
rows — parse+plan, overlay execute, wal_lock wait, encode+write, `sync_all`,
and `apply_redo`. Barrier time is zero for relaxed commit paths; the
`EverySecond` background barrier is not charged to a commit. Printed to
stderr on last handle drop unless already reported.

## `Connection`

`Connection` is synchronous and the crate has no async API and links no async
runtime. An async host moves the connection into a blocking task — a thread,
or `tokio::task::spawn_blocking` — and moves it back out with the answer, so
no executor thread waits on a query or an fsync. See the [runnable async-host
example](examples/async_host.md).

| Method | Contract |
| --- | --- |
| `query(cypher)` | Parse, plan, execute. Auto-commit unless `begin` is open. Conflicts (`Error::Conflict`) and memory capacity (`Error::Capacity`) exclude individual waiters; exact WAL size, LSN/timestamp and ordered redo applicability are checked for **all** eligible slots before any group frame is written. Any deterministic preflight failure rejects every eligible waiter without appending; a passing group has one durability barrier and ordered apply. A read already admitted on a pinned safe snapshot may finish after a later physical WAL uncertainty; subsequent queries, including reads and queries in an open transaction, fail admission with `Error::Storage("uncertain WAL outcome…")` until reopen (ADR-0094). At the next node or relationship ID `i64::MAX`, CREATE returns `Error::Execution` before WAL append. Inside an explicit transaction, writes remain in the overlay until `commit` (ADR-0028). |
| `query_with_params(cypher, params)` | `$name` parameters from a `BTreeMap<String, Value>`. Every parameter the planned statement references must be supplied (a `null` value is fine): a missing one fails the statement before anything executes with `Error::ParameterMissing`, `Display` `semantic error: ParameterMissing: Expected parameter(s): <names>` — each missing name once, in order of first appearance, joined by `, ` (ADR-0308). `EXPLAIN` plans without parameter values. In an explicit transaction the failure needs a rollback like any statement error. |
| `query_with_params_cancellable(cypher, params, token)` | Same as `query_with_params`, but a clone of `token` can stop the running query from another thread (ADR-0111). The executor checks the token at row-production points and inside its long loops. A cancelled query returns `Error::Cancelled`, whose `Display` is `query cancelled` (ADR-0307); the connection remains usable and a later query on it runs normally. The uncancelled `query` / `query_with_params` paths use a token that is never cancelled, so their signatures and behavior are unchanged. Two related entry points serve network transports: `query_staged(cypher, params, token, heartbeat)` reports whether a failure came before or during execution (ADR-0319), and `commit_with_heartbeat(heartbeat)` commits while ticking a caller-side keep-alive (ADR-0312) and returns the bookmark like `commit` (ADR-0502 §7); see [Staged runs and heartbeats](staged.md). |
| `cancel_handle() -> CancelHandle` | A clonable, `Send + Sync` handle that ends the statement running on this connection from another thread (ADR-0906). It shares a slot with the connection, not the connection, so `CancelHandle::cancel()` never takes the connection or waits for the statement. `cancel()` ends the running statement at its next poll with `Error::Cancelled` (never `TimedOut`); with no statement running it does nothing — it is neither queued nor sticky, so a late cancel never aborts the next statement — and the caller learns the outcome from the statement's own result. A cancelled statement fails like a timed-out one: an explicit transaction fails and needs `rollback`, a write batch restores the statement and stays. A handle outlives its connection, where `cancel()` is a no-op. The same `CancelToken` the statement polls is shared with `query_with_params_cancellable` and the statement deadline. |
| `set_statement_timeout(limit: Option<Duration>)` / `set_statement_limit(limit: Option<StatementLimit>)` / `statement_timeout() -> Option<Duration>` | The connection's per-statement wall-clock budget (ADR-0692); `None` (the default — the embedded engine applies no default timeout) is no bound. A statement still running past its budget is cancelled through its `CancelToken` and fails with `Error::TimedOut { limit_ms, requested }`, `Display` `query timed out after <N>s` (or `<N>ms`); `set_statement_timeout` is the caller's own choice (`requested: true`, the `…TimedOutClientConfiguration` code); `set_statement_limit` takes a `TimeoutPolicy::resolve` answer, which records whether the request or a server default chose it. The clock covers the whole statement — including the time a streamed result waits on its consumer — and a statement in an explicit transaction gets its own clock. A caller's own `CancelToken::cancel` stays `Error::Cancelled`. Inside `CALL { … } IN TRANSACTIONS` the budget covers all batches: the in-flight batch is rolled back, batches that already committed stay committed, and `ON ERROR CONTINUE` / `BREAK` never absorb the timeout. The connection remains usable. On wasm32 there is no timer thread, so the budget is recorded but never fires. See the [example](#statement-timeout-adr-0692) below. |
| `set_max_rows(limit: Option<usize>)` / `max_rows() -> Option<usize>` | The connection's per-statement engine row cap (ADR-1044); `None` (the default) is uncapped. Under `Some(n)`, streaming reads stop pulling batches as soon as `n` rows have been kept and a further row arrives — bounding peak result memory to `O(min(n, BATCH_ROWS))` on the physical scan path and `O(BATCH_ROWS)` on the clause-streaming terminal — and return `Ok(QueryResult)` with `result.truncated() == true` and `result.rows.len() == n` (`Some(0)` keeps zero rows and sets `truncated()` when at least one row is produced). A statement producing `<= n` rows (including *exactly* `n` rows) returns `result.truncated() == false`. Non-streaming statements (writes, breakers, `UNION`, `EXPLAIN`, explicit-transaction statements, `PROFILE`) still run to completion so writes never commit partially, and trim their delivered rows to `n`. Applies to `query`, `query_with_params`, `query_with_params_cancellable`, `query_staged`, `query_streaming`, and `query_streaming_staged`. |
| `set_access_mode(mode: AccessMode)` | The connection's access mode (ADR-0742): under `AccessMode::Read` the plan gate refuses a statement that would change the graph or the catalog — a data-write or schema clause anywhere in the plan (a writing `CALL { … }` body included, `EXPLAIN`/`PROFILE`-wrapped included) or a call to a writes-flagged built-in — before any work is done, with `Error::Semantic`, `Display` ending `AccessMode: Writing in read access mode not allowed. Attempted write to <db>` (Neo4j code `Neo.ClientError.Statement.AccessMode`, GQLSTATUS 42N02). The gate keys on that mutation fact, never the result metadata's `type`: a read-only top-level `CALL { … }` runs (it classifies `r`, ADR-0820; `CALL { … } IN TRANSACTIONS` classifies `w`), and a store-registered procedure call runs (a registered procedure is a static row table). `AccessMode::Write` (the default) refuses nothing, so a caller that never sets it is unaffected. The mode is a per-request fact the caller resolves and hands over, the same resolution as the statement budget: the Bolt server sets a transaction's begun `mode` for each of its statements, and an auto-commit request's own. Reads run unchanged under `Read`, the connection remains usable after a refusal, and the mode persists until the next call — a caller that wants the writable default back sets it. |
| `assume_worker_stack_on_caller_thread()` | The connection-thread fast path (ADR-0504, the follow-up to ADR-0233's connection-thread-waits-on-the-worker shape): the caller asserts that every later call into this connection happens on a thread whose stack carries the engine query worker's own provision — 64 MiB, ADR-0259 — for the connection's remaining lifetime. With the assertion, a statement whose plan is bounded READ work (point and joined reads, catalog/admin commands, plain projections — no variable-length or quantified paths, no GPM patterns, no vector search, no cartesian multi-pattern MATCH, no `UNWIND`, `FOREACH`, `CALL {}`/`WHEN` branches, procedures, `LOAD CSV` or pattern expressions, and **no write clause of any kind**: an auto-commit write must never commit after its client gave up waiting, and writes already pay WAL/commit latency that dwarfs the handoff) runs **inline on the calling thread**: no worker handoff, no context switches. Everything else escalates to the connection's 64 MiB query worker exactly as an unasserted connection's statements do, preserving the `Heartbeat` wait shape (ADR-0312) for the statements that can outlive its interval. **The caller owns the guarantee**: the engine cannot check a thread's stack size, and a caller asserting from a smaller stack reintroduces the pre-ADR-0259 exposure for its own process (a deeply nested statement can abort it — the ADR-0257 depth cap is calibrated for ≥ 64 MiB). Parse, lowering, planning and execution recursion is as safe on an honestly asserted thread as on the worker because it is the same stack budget with the same margin; a panicking statement is contained to the same typed internal-error class on both paths, and cancellation behaves identically. One-way (there is no un-assert); the default is unset, and every statement runs on the worker. On wasm32 there is no worker — statements already run on the caller's thread — so the assertion changes nothing. |
| `query_streaming(cypher, params, token, on_batch)` | Run a statement with a batch consumer instead of buffering its answer (ADR-0682). `on_batch: impl FnMut(StreamEvent) -> Result<BatchFlow> + Send` sees `StreamEvent::Columns(Vec<String>)` exactly once, then one `StreamEvent::Batch(Vec<Vec<Value>>)` per bounded batch of result rows (at most `relate_executor::BATCH_ROWS` = 1024), in row order; the call returns the statement's summary as a `QueryResult` whose `rows` are empty (stats, plan, notifications, timings, effect and bookmark are populated as ever). A statement whose terminal `RETURN` maps each row — no aggregation, `DISTINCT`, `ORDER BY`, `SKIP` or `LIMIT`, and no `UNION` or `NEXT` — streams: the terminal pulls the next batch only after the consumer returns, so peak memory is independent of the row count. Every other statement (a `UNION`, a breaker, a write, `EXPLAIN`, a catalog command, a statement in an explicit transaction, `PROFILE`) runs materialized and replays through the same consumer after the run. The consumer runs on the statement's own thread — the connection's query worker, or the caller's thread where the statement runs inline (ADR-0504/ADR-0663). A consumer answering `BatchFlow::Stop` ends the walk and cancels the statement: the call fails with `Error::Cancelled` (`Display` `query cancelled`) and the connection remains usable. The one exception is an auto-commit write that has already committed (its summary's `bookmark` is set): there `Stop` is a discard, as Neo4j's `DISCARD` after the commit is — the rows not yet sent are dropped and the call returns `Ok` with the summary, the write durable (ADR-0923); `token` cancels from another thread as in `query_with_params_cancellable`. An execution error after the first batch ends the statement at the pull that hit it; batches already delivered are not retracted. `query` / `query_with_params` are this call with a collecting consumer. |
| `query_streaming_staged(cypher, params, token, on_batch)` | `query_streaming` that tells the failure phases apart like `query_staged` (ADR-0319, ADR-0682): `Result<Executed>`, where `Err` is a failure before execution, `Ok(Executed::Failed(ExecutionFailure))` a failure while executing — with the planned result `header` (output `columns`, `query_type`, `namespace`) however many batches the consumer had already received — and `Ok(Executed::Rows(result))` the statement summary with empty `rows`. A network surface uses it to announce the planned columns before it reports a deferred error. |
| `execute(cypher)` | Same as `query`; alias for mutation-style calls. |
| `begin()` | Start an explicit transaction: pin entity `snapshot_ts` under the publication guard, allocate `txn_id`. Each later statement checks health and captures the named schema and full theater state under that short guard, then executes without holding it, using the begin-pinned entity view and its own uncommitted overlay. Schema is consistent per statement (changes committed between statements may become visible), not frozen at transaction begin. CREATE/DROP INDEX details, graph types, namespace settings (ADR-0116 §8) and derived constraint SHOW metadata remain private until commit; rollback discards them. An armed pipelined write batch (ADR-0642) commits first, so its statements are durable before the transaction starts. Nested `begin` is `already in a transaction`. `begin()` also captures the transaction's clock instant: every statement in the transaction reads that one instant from `date.transaction()`, `time.transaction()`, `localtime.transaction()`, `datetime.transaction()` and `localdatetime.transaction()`, while `<kind>.statement()`, the default `date()`/`datetime()`/… constructors and `timestamp()` read each statement's own instant and `<kind>.realtime()` the wall clock per call. An autocommit statement is its own transaction, so its `.transaction` and `.statement` instants coincide. |
| `commit() -> Result<Option<String>>` | Publish accumulated redo as one WAL record and one `commit_ts`, and return the commit's bookmark (ADR-0502 §7): ADR-0310's string form `relate:<n>`, where `n` is the store's commit sequence — monotonically increasing across every connection and surface, so a bookmark from a later commit always sorts after an earlier one's. Empty redo is a no-op that returns `Ok(None)`: no bookmark is fabricated for a commit that crossed no WAL boundary. Without `begin`: `no transaction`. Failed txn: `transaction failed; rollback required`. Conflict discards the overlay (`Error::Conflict`). Deterministic invalid redo rejects the eligible group without WAL bytes; uncertain physical outcomes fence reads/writes, checkpoints and drop persistence until reopen (ADR-0094). |
| `access_mode() -> AccessMode` | The connection's access mode as armed by `set_access_mode` or a scoped arm — not including a read-only transaction's narrowing (ADR-0887). |
| `with_read_only<T>(f: impl FnOnce(&mut Connection) -> T) -> T` | Run `f` with the connection armed `AccessMode::Read` for the scope alone (ADR-0887): a statement `f` runs that would change the graph or the catalog is refused at admission with the AccessMode error (see `set_access_mode`). The previous mode is restored on every exit, an unwind included. It narrows and never widens: a connection already armed read stays read inside and after the scope. |
| `begin_read_only() -> Result<()>` | `begin` whose statements all run under the read access mode until the transaction ends (ADR-0887, ADR-0742): a write is refused at admission, which fails the transaction like any statement error (ADR-0028), so the caller rolls back. The mode ends with the transaction and narrows only — a connection already armed read stays read afterwards. `Error::Semantic` `already in a transaction` when one is open. |
| `commit_cancellable(token: &CancelToken) -> Result<Option<String>>` | `commit` that a clone of `token` can stop from another thread (ADR-0111, ADR-0797). The cancellable part is the commit-time property-existence re-check, run only by a transaction that wrote a violation (even one it later repaired): it polls the token per entity and answers `Error::Cancelled`. A cancelled commit rolls the transaction back, as a failed re-check does, and decides nothing durable; once the redo is drained the WAL flush is the commit's point of no return and is not interruptible. `commit` itself is bounded by `set_statement_timeout` the same way (`Error::TimedOut`), and the scan's id list is charged to the workspace budget: a retryable resource refusal (at admission or mid-scan) leaves the transaction open and the commit retryable (ADR-0333), while a violation, cancellation or timeout ends it. |
| `rollback()` | Discard the overlay. Connection drop is implicit rollback. Without `begin`: `no transaction`. |
| `begin_write_batch()` | Arm the pipelined write batch (ADR-0642): the eligible `CREATE`-only auto-commit statements run from here until `commit_write_batch` share one WAL commit instead of committing one per statement. Infallible and inert — the batch opens on the first eligible statement, a statement whose only mutating clause is `CREATE` (no procedure call, no `RETURN`, single part). The batch is not a transaction: `in_transaction()` stays false, `begin` commits it before starting, and a failing batched statement loses only its own writes. Armed by the Bolt server for a framed message batch carrying two or more RUNs. |
| `commit_write_batch() -> Result<Option<String>>` | End the armed pipelined write batch and commit its statements' redo as one WAL record, returning its bookmark like `commit`; `Ok(None)` when no statement joined it or when no batch is armed. An open explicit transaction is untouched. A statement the batch cannot absorb commits the batch first, so it runs on the committed state it expects. |
| `in_transaction()` | `true` after `begin` until `commit`, `rollback`, or drop. A pipelined write batch (ADR-0642) is not a transaction and leaves it `false`. |
| `set_principal(principal: Option<&str>)` | Set (or clear, with `None`) the connection's authenticated principal (ADR-0273). **Display-only**: reported as the `username` column of `dbms.showCurrentUser()`; confers no authorization — Relate has no engine-level access control. Set it only with an identity the caller has itself verified (the Bolt server sets it after a validated HELLO); surfaces with no notion of identity never call it. `Database::connect()` yields a principal-less connection. |
| `principal() -> Option<&str>` | The principal set on this connection, if any. When unset, `dbms.showCurrentUser()` reports the documented placeholder `'relate'`. |
| `namespace()` | The session namespace, typed `Namespace` (ADR-0147): `Namespace::Neo4j` or `Namespace::System` (ADR-0117 §2) — never a hidden namespace (ADR-0830). A statement without a `USE` clause runs in this namespace. |
| `set_namespace(name)` | Change the session namespace between transactions (ADR-0116 §5, ADR-0117 §2). Names match case-insensitively; an unknown name is `Error::DatabaseNotFound { name }`, `Display` ending `DatabaseNotFound: Graph not found: <name>` (ADR-0146, ADR-0307) — and a hidden namespace's name (ADR-0830) fails the same way. While an explicit transaction is open it fails with `Error::Semantic` ending `TransactionError: Cannot change the namespace while a transaction is open.` |
| `pull_lookup(source, kind, remote_id)` | `Result<Option<i64>>`. Local id for a pulled remote element if it still exists, checked against the current transaction overlay first, then committed graph state (ADR-0080). `Ok(None)` means no live mapping for this element; a poisoned/fenced handle returns `Error::Storage` and is never collapsed into `Ok(None)` (ADR-0099). |

## One transaction per connection

A `Connection` is one session with one transaction slot.

- `begin` on a connection that already holds a transaction is
  `Error::Semantic` `already in a transaction`.
- While a transaction is open, every statement on that connection — `query`
  and `execute` included — runs inside it. There is no autocommit beside an
  open transaction, and a `rollback` discards those statements with the rest.
- A statement error fails the transaction (ADR-0028): every later statement
  and `commit` on that connection is refused with `transaction failed;
  rollback required` until `rollback`.
- For concurrent work, open another connection on the same `Database`
  (`db.connect()`, one per thread). A second connection reads only committed
  data, never another connection's uncommitted writes; its autocommit
  statements commit on their own; and it can begin and finish its own
  transaction while the first stays open. Concurrent writers are reconciled
  at commit: a write-write overlap is `Error::Conflict`, so retry the unit of
  work on a fresh transaction.

## Schema (ADR-0040)

Standalone Cypher. Engine label / equality / prefix / trigram indexes stay always available (ADR-0010, ADR-0030; prefix/trigram postings materialize lazily on first seek, ADR-0063); these statements only name a `(label, property)` pair.

| Statement | Contract |
| --- | --- |
| `CREATE [RANGE] INDEX [IF NOT EXISTS] [name] FOR (n:Label) ON (n.prop)` | Catalog write. Omitted `name` is `{label}_{property}`. Duplicate name or schema is `Semantic` unless `IF NOT EXISTS`. |
| `CREATE [RANGE] INDEX [IF NOT EXISTS] [name] ON :Label(prop)` | Same, Neo4j 4 alias. |
| `DROP INDEX [IF EXISTS] name` | Catalog write. Missing name is `Semantic` unless `IF EXISTS`. |
| `DROP INDEX [IF EXISTS] ON :Label(prop)` | Drop by schema. |
| `SHOW INDEXES` / `SHOW INDEX` | Read. Columns `name`, `label`, `property`, `type` (`RANGE`). The full form also reports each declared RANGE, TEXT, POINT and FULLTEXT index's reads (ADR-0957): `readCount` is the number of lookups the index served since it started counting (one per seek, an `IN` list counting once, one per `SEARCH` or `db.index.fulltext.query*` call for a fulltext index, one per POINT nearest page however many internal retries it took, never per row or posting; planner estimates, `EXPLAIN` and a walk that declines to the ordinary plan do not count), `lastRead` the time of the latest, null until the first, and `trackedSince` when counting began. The counters live in memory: a restart or a drop and recreate starts them again. Lookup, vector, relationship and composite RANGE, TEXT and POINT indexes report `readCount` 0 and a null `lastRead`; their `trackedSince` is the time this process began tracking index reads, never null. |

Must be the only clause in the query part. Durable via WAL + `manifest.json` `indexes`.

### `SHOW CURRENT GRAPH TYPE` display variants (ADR-0638)

`SHOW CURRENT GRAPH TYPE [AS CONSOLIDATED | AS FLATTENED] [AS GRAPH [SINGLE | SEPARATE]] [YIELD … [WHERE …]]`
(ADR-0638). Both variants are registered but not supported in this build
(hidden, ADR-0756: no preview source names the row, and either variant
fails closed with the row's own not-supported error); the result columns
are the plain ones (`specification`, or `nodes` and `relationships` with
`AS GRAPH`). The variants are written
before `AS GRAPH`, are mutually exclusive, and `CONSOLIDATED` / `FLATTENED`
are contextual words (identifiers everywhere else); both words, or a
repeated variant, is a parse error.

| Form | Contract |
| --- | --- |
| `AS CONSOLIDATED` | Each independent property-existence / property-type constraint (a single-property one on a label or relationship type that identifies no element type) becomes a property of an element type for its label, created when the label has none: a type constraint is `p :: T`, an existence constraint `p :: ANY NOT NULL`, both `p :: T NOT NULL`. With `AS GRAPH`, such a `NodeLabel` / `RELATIONSHIP_TYPE` becomes a `NodeElementType` / `RELATIONSHIP_ELEMENT_TYPE` carrying the properties. The consolidated constraints' names are dropped. Key and unique constraints (undesignated) stay constraints, now with `=>` when their label became an element type. A second, different type for one property cannot be said as one definition and stays a constraint. |
| `AS FLATTENED` | Node element types only. Each shows its own rules plus everything inherited through its implied labels, transitively: the full implied-label set; the effective properties (a child's own declaration wins, a diamond intersects, a default the child does not state is inherited); independent constraints on non-identifying implied labels as if dependent; and the undesignated constraints of every ancestor, unnamed so they render with their generated names. Edge element types, relationship endpoints and the constraints a label already has stay as they are. |
| neither | The stored graph type, unchanged. |

Both are display transforms of the stored body and the constraints created
outside it: nothing is altered, created or persisted, and the plain `SHOW`
is identical before and after. The result may be a graph type `ALTER CURRENT
GRAPH TYPE SET` would reject (conflicting inlined rules). Either variant
fails with `Error::Semantic` ending `SemanticError: the `SHOW CURRENT
GRAPH TYPE` display variants (`AS CONSOLIDATED` / `AS FLATTENED`) are
not supported`. See the [runnable
example](examples/graph_type_show_variants.md) — it opts in through the
typed `OpenOptions.preview` field, the one path a hidden row's enabled
behavior stays reachable on.

## Types

| Type | Contract |
| --- | --- |
| `OpenOptions` | `wal_dir: Option<PathBuf>`, `checkpoint_interval: Option<Duration>`, `durability_mode: Option<DurabilityMode>` (`None` reads `RELATE_DURABILITY_MODE` (`full`/`everysecond`/`snapshot`); unset or blank is `Full`; a value that does not parse is `Error::Semantic` naming the variable — ADR-0470), `logical_graph_size_limit: Option<u64>` (`None` reads `RELATE_LOGICAL_GRAPH_SIZE_LIMIT`; an unparseable value is `Error::Semantic` from `parse_memory_limit`, not unlimited; `Some(0)` is unlimited), `concurrent_logical_workspace_limit: Option<u64>` (`None` reads `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT` with the same `SIZE` grammar as `logical_graph_size_limit`; unset or blank leaves admission off; a positive value turns admission on at that pool capacity and does not read the environment; `Some(0)` and a zero or unparseable value are `Error::Semantic`. A set `RELATE_TOKEN_ADMISSION` is `Error::Semantic` naming `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT`. ADR-0452), `wal_payload_limit: Option<u64>` (`None` reads `RELATE_WAL_PAYLOAD_LIMIT` with the same `SIZE` grammar; unset or blank keeps the 256 MiB default; a positive value sets the per-commit WAL record cap; `Some(0)` and a zero or unparseable value are `Error::Semantic` naming the variable. Independent of the workspace limit, which bounds how many large commits may be in flight — this bounds how large each record may be. ADR-0650), `expression_memo_budget: Option<u64>` (whole MiB, the shared live-bytes budget of the executor's memo tables for one statement; `None` reads `RELATE_EXPRESSION_MEMO_BUDGET`, a plain non-negative integer with no sign or unit, and unset or blank keeps the default 16; each table's ceiling is half the budget. `Some(0)` or `0` allocates no budgeted table, so every pure check runs as it would without a memo; the compiled-regex cache and the `IN`-list membership index stay on. The node-label memo is a budgeted table too, so it is off at zero. `.realtime` clock reads, `rand()` and `randomUUID()` are never memoised. A negative, unparsable or byte-overflowing value is `Error::Semantic` naming the option or the variable, before the store lease; it never falls back to the default. Speed and memory only: every budget returns the same rows. ADR-0657; [runnable example](examples/memo_budget.md)), `vortex_store: bool` (default `false`; ADR-0703) attaches the experimental Vortex columnar property store (ADR-0665) at open — point reads and the equality/aggregate lookups route to it, writes publish through its delta overlay; answers, the Cypher dialect and the checkpoint format are unchanged. The `RELATE_PREVIEW=vortex-store` row turns it on for every open in the process; `false` keeps the compact records. Served only by a build carrying the `vortex-store` cargo feature: the opt-in on any other build fails the open with `Error::Storage` (`vortex property store is not compiled into this build (enable the "vortex-store" cargo feature)`), never silently ignored. See [the experimental open option](#the-vortex_store-open-option-adr-0703)), `preview: PreviewFeatures` (default `PreviewFeatures::none()`; ADR-0719, ADR-0931) — the typed preview opt-in, an already-resolved set: the embedder parses its own spelling once, at its own boundary, with `PreviewFeatures::parse_named(source, raw)` (returning `ParsedPreview { features, warnings }` — unknown names warn naming `source` and the known features and are ignored while valid names still take effect). Unioned once at open with the variable and the store-committed `relate.yaml` `preview:` list (a directory store's root, or a `.rl` bundle's in-band copy — a writable open (`OpenMode::Writable`) imports a `relate.yaml` beside the bundle into it and renames the host file `relate.loaded.yaml`, a file with no YAML content clearing the bundle's copy; a structurally invalid file fails the open naming the host file, unknown preview names warn and are ignored, and every other mode ignores a pending sidecar) — additive, never a removal; no runtime surface reads or writes the set afterwards, and `SHOW SETTINGS` reports the resolved rows (`relate.preview.<name>`, enabled features only, as a database-administration command from any namespace, each row's description naming the sources that enabled it — `RELATE_PREVIEW`, the store's `relate.yaml`, or the typed opt-in). The file's format ships a published JSON Schema (draft 2020-12) for editor validation — `relate/relate-storage/schema/relate-yaml-1.schema.json` — it pins the file's shape — keys, value types, the closed vocabulary at every level (`version` defaults to `1` when omitted, ADR-1079) — and a drift-guard test checks each against the reader; feature names and the locator's path bound stay the engine's alone (the schema carries no pattern), whose refusals name the known features and the file. The file's `folder:` namespace holds the keys only folder stores read — markdown vaults and every folder codec — inert on every other codec with its shape validating on every store; the `markdown:` namespace's `ontology` and `exclude` keys are their aliases, and both spellings declaring different values refuses the open (ADR-0837, ADR-0877). `folder.codec` names the folder codec the store opens with — a name, or `{name, version, sha256}` — resolved when an open supplies none, a requested snapshot codec refusing unless it is the one the declared codec opens as ([Folder codecs](#folder-codecs-adr-0834)); it has no `markdown:` alias. `folder.ontology` locates the committed ontology. `folder.exclude` (ADR-0804) lists store-root-relative glob patterns — `*` matches within one path segment, `?` one character, a whole `**` segment matches zero or more segments, and a pattern matching a path or any of its ancestor directories excludes the subtree, so naming a directory keeps its whole subtree out — resolved once at open. Excluded paths are never parsed (a malformed-frontmatter drop under one cannot refuse the open), guarded, journaled, rendered into, pruned or counted; a checkpoint plan that would write a node or view file into one refuses naming the path; and `SHOW SETTINGS` reports the resolved list (`relate.folder.exclude`, a row while non-empty, its value the JSON array of patterns; [runnable example](examples/markdown_exclude.md)). The embedder's source, and the only one a wasm host has ([runnable example](examples/preview_opt_in.md)), `snapshot_codec: Option<SnapshotCodecKind>`, `markdown_body_properties: Option<MarkdownBodyProperties>` (`None` reads `RELATE_MARKDOWN_BODY_PROPERTIES` (the `--markdown-body-properties` grammar) or, for a markdown vault, the sidecar's recorded configuration; the unconfigured form is the single `body` property — ADR-0460: the list's first entry renders as the note body, each subsequent one as a `## <property>` section; a set configuration on a store whose codec is not markdown is `Error::Semantic`), `folder_codec: Option<Arc<dyn folder_codec::FolderCodec>>` (the folder codec a folder store reads and writes its files through, ADR-0834; setting it selects `SnapshotCodecKind::Folder`, so `snapshot_codec` (or `RELATE_SNAPSHOT_FORMAT`) must be `None` or `Folder` and `markdown_body_properties` must be unset — either conflict is `Error::Semantic`, the codec-configuration refusal `<configuration> are set but the store's snapshot codec is <codec>, not <required>; the configuration would be ignored`; a store whose `relate.yaml` declares `folder.codec` requires the supplied codec to carry that name and meet its version requirement, else `Error::CodecUnresolved`; `None` resolves the codec the store names through the process's provider; see [Folder codecs](#folder-codecs-adr-0834)), `load_csv_dir: Option<PathBuf>`, `load_csv_max_bytes: Option<u64>` (`None` reads `RELATE_LOAD_CSV_MAX_BYTES` — a `SIZE` in bytes or mb/mib/gb/gib within the same 1..=64 MiB range, unset or blank keeping the 8 MiB default; a bad value is `Error::Semantic` naming the variable, and the explicit option wins), `load_csv_remote: Option<Arc<dyn CsvRemote>>` (the host's fetcher for http(s) `LOAD CSV` sources, ADR-0723; `None`, the default, denies them (no environment variable supplies a fetcher); independent of `load_csv_dir`; see [Remote `LOAD CSV` sources](#remote-load-csv-sources-adr-0723)), `advertised_address: Option<String>` (the `host:port` a serving surface advertises for the store, reported as the `address` column of `SHOW DATABASES`; `None` — the default and the embedded engine — reports null; ADR-0729), `load_threads: Option<usize>` (the threads the open's load phase — snapshot decode, adjacency rebuild, a follower's gap reload — may use; `None` reads `RELATE_LOAD_THREADS`, then the machine's available parallelism; `Some(0)` and a zero, non-integer, or non-UTF-8 value are `Error::Semantic` failing the open before the store is leased, and a still-set pre-rename spelling of the variable fails open naming `RELATE_LOAD_THREADS` (ADR-0517) — ADR-0664), `mode: OpenMode` (`Writable` default, `ReadOnly`, `Follow`, `Ephemeral` — LABS-903, ADR-0500: the turn-into, a read-only open that loads and then releases the source, so nothing is held open or locked and the source can be deleted or opened writable underneath; `Database::open_ephemeral(uri)` is the convenience twin; on `:memory:` it is the plain memory open). `ReadOnly` and `Follow` load once and refuse writes, checkpoints, and `apply_replicated` (`Error::Semantic` carrying the engine's read-only refusal: kind `WriteOnReadOnlyAccessDatabase`, GQL status `42N18`, message `semantic error: WriteOnReadOnlyAccessDatabase: No write operations are allowed on this database. …`). They do not create a missing store, migrate, sweep orphans, or trim a torn WAL tail (ADR-0136). On `ReadOnly` (with no explicit `wal_dir`) and `Ephemeral`, a never-bootstrapped native markdown vault (no engine/ownership/legacy markers and no classic snapshot files) loads directly into memory with zero disk mutations using an empty in-memory read-only WAL — auto-detected from `.md` files or a committed ontology (`ontology.yaml`, `ontology.json`, or `relate.yaml` `folder.ontology` (or `markdown.ontology`)), or on any existing directory with `snapshot_codec: Some(SnapshotCodecKind::Markdown)` (even empty); empty or non-markdown directories without explicit `Markdown` still fail as non-existent databases, and bootstrapped/legacy vaults keep their existing path (ADR-0807). `Follow` is refused when the store has no native directory (`:memory:` and `.rl`) or is an unbootstrapped markdown vault with no WAL to tail (ADR-0807); it tails a native WAL and reloads across a checkpoint or trim gap (ADR-0137), and `Database::promote` stays refused for non-follow read-only handles. `follow_gap: FollowGapPolicy` defaults to `Reload`. `Yield` does not load a second graph: it latches `follow-gap` and [`Database::needs_reopen`] becomes true (ADR-0441). See `open_with`, ADR-0077, ADR-0050, and ADR-0081. `create: CreateMode` (ADR-0890) — whether the open may create the store and whether it may adopt one; `IfMissing` by default. |
| `TimeoutPolicy` / `StatementLimit` / `DEFAULT_STATEMENT_TIMEOUT_SECS` | The statement-deadline policy the network surfaces share (ADR-0692): `TimeoutPolicy { default: Option<Duration>, ceiling: Option<Duration> }` resolves a request's budget with `resolve(request: Option<Duration>) -> Option<StatementLimit>` — the request replaces the default (shorter or longer; `Some(Duration::ZERO)` asks for no bound), and the ceiling, when set, bounds every value including "no bound". `TimeoutPolicy::SERVED` is the surfaces' default (30 s, no ceiling) and `TimeoutPolicy::default()` has neither. |
| `CancelToken` | Cooperative query-cancellation flag (ADR-0111). `CancelToken::new()` is uncancelled; `cancel(&self)` sets the shared flag (idempotent); `is_cancelled(&self) -> bool` reads it. `Clone` shares the same underlying `Arc<AtomicBool>`, so a transport can hold a handle while the worker checks another clone. `Default` is uncancelled. Pass it to `Connection::query_with_params_cancellable`; a cancelled query returns `Error::Cancelled` (`Display` `query cancelled`). The staged-run types `Heartbeat`, `Executed` and `ExecutionFailure` are specified in [Staged runs and heartbeats](staged.md). |
| `relate_executor::CsvPolicy` | Immutable, validated internal-graph CSV capability. `CsvPolicy::new(root: Option<PathBuf>, max_bytes: Option<u64>) -> Result<CsvPolicy>` canonicalizes an existing directory, defaults to no root and 8 MiB, and rejects limits outside `1..=67_108_864` with `Semantic("LOAD CSV invalid configuration")`. An absent root denies local reads regardless of limit. A relative directory resolves against the process working directory. |
| `relate_executor::Graph::configure_load_csv(policy: CsvPolicy)` | Replaces the graph's CSV capability before sharing it with execution views. Only a policy constructed by `CsvPolicy::new` (or its default-deny `Default`) can be installed; failed construction leaves the existing policy unchanged. Embedded `Database::open_with` validates the policy before creating persistent storage. Must run before `Graph::share_services_from`: the store's `StoreServices` bundle is mutated in place, and calling it once the bundle is shared panics rather than silently detaching the graph from the store's one-bundle invariant (ADR-0116 §10). |
| `relate_executor::ExecGraph::create_node(labels, properties) -> Result<NodeId>` | On a write view, allocates the next signed 64-bit node ID, records the create in the private overlay, and returns the ID. At `i64::MAX` next ID, returns `Error::Execution("node ID exhausted")` without adding redo; the sentinel cannot be persisted. A read view has no write scratch. `create_rel` likewise returns `Error::Execution("relationship ID exhausted")` at its independent limit. See [runnable example](examples/id_exhaustion.md). |
| `relate_executor::Graph::create_node(labels, properties) -> Result<NodeId>` | Direct graph creation atomically reserves a node ID below `i64::MAX`; at exhaustion returns `Error::Execution("node ID exhausted")` without changing the graph or producing redo. Concurrent attempts at the final ID yield exactly one success. `Graph::create_rel(start, end, rel_type, properties) -> Result<RelId>` independently enforces the same limit (`relationship ID exhausted`); missing endpoints return `Error::Semantic`, and unsupported endpoint IDs return `Error::Storage`. See [runnable example](examples/id_exhaustion.md). |
| `relate_executor::Graph::begin_write() -> Result<()>` / `begin_write_at(write_ts: u64) -> Result<()>` | Start a direct graph write at `commit_ts + 1` or the supplied timestamp. `u64::MAX` is unsupported: an implicit next timestamp at that value (or overflowing) or an explicit `u64::MAX` returns `Error::Execution("write timestamp exhausted")` before changing write state, statistics or pending redo. A committed timestamp of `u64::MAX - 1` remains readable but cannot begin another implicit write. See [runnable example](examples/id_exhaustion.md). |
| `relate_executor::Graph::apply_redo(ops, commit_ts) -> Result<()>` | Apply physical WAL operations and publish `commit_ts`. The timestamp must advance past the current commit timestamp, be nonzero and be below `u64::MAX`; otherwise it returns `Error::Storage` before applying any operation or changing write state. A fresh graph accepts `u64::MAX - 1`, but replaying it on a graph already at that timestamp is rejected. See [runnable example](examples/id_exhaustion.md) and ADR-0094. |
| `relate_executor::Graph::schema_snapshot() -> SchemaSnapshot` | Copy named indexes, constraints and complete graph-backed SHOW theater metadata (index details/options, the fixed namespaces' settings rows (ADR-0116 §8), graph types, current graph type, derived constraints) for an admitted read. Capture together with `Graph::pin_now()` while serializing with graph publication. The embedded database does both under its short publication read guard. A direct Graph caller must provide its own synchronization against concurrent apply. Catalog and theater are copied under non-overlapping locks. Snapshot capture cannot fail; allocation follows schema size. See the [compiled pinned-read example](examples/pinned_read.md). |
| `relate_executor::Graph::checkpoint_theater() -> CheckpointTheater` / `checkpoint_theater_for_write() -> Result<CheckpointTheater>` / `restore_checkpoint_theater(image) -> Result<()>` | Storage-internal typed committed schema metadata. `checkpoint_theater` captures the committed state; the checkpoint writer must call `checkpoint_theater_for_write` first, which validates against the named catalog and returns a typed image containing all known theater plus only exact legacy-unknown named label constraint definitions, or `Error::Storage` for new/inconsistent omissions. After restoring named indexes and constraints, restore a present image before WAL replay or read admission. `CheckpointTheater::enforced_label(name) -> Option<&str>` inspects a named constraint. Restore rejects markers not matching a named label-existence definition, markers with a derived entry, unmarked incomplete label constraints, missing derived graph-type constraints, or index details without a named index with `Error::Storage`. Images without markers require full enforcement; missing images in legacy snapshots retain historical defaults. Malformed or explicit-null images fail open. See the [compiled pinned-read example](examples/pinned_read.md). |
| `relate_executor::Graph::restore_legacy_enforced_constraints(constraints) -> Result<()>` | Storage JSON import helper: install the optional legacy `enforced_label` annotations after the corresponding named constraints are loaded. Validates against the catalog and returns `Error::Storage` on inconsistent annotations. `restore_graph_type_spec(spec) -> Result<()>` reconstructs the current graph type and its derived constraints for legacy GraphData without a typed theater; malformed specifications return `Error::Storage`. |
| `relate_executor::Graph::mark_legacy_unenforced()` / `apply_replayed_redo(ops, commit_ts) -> Result<()>` | Storage recovery helpers: after restoring a theater-absent legacy catalog, record exact named label-existence definitions with unknown enforcement; historical WAL replay validates ordinary ordered redo applicability but permits an old record lacking a derived enforcement companion and records that legacy omission. Do not use these helpers for fresh writes: `apply_redo` enforces complete new records, and `checkpoint_theater_for_write` refuses untracked omissions. See the [compiled pinned-read example](examples/pinned_read.md) for a complete typed record. |
| `relate_executor::ExecGraph::read_at_with_schema(graph, snapshot_ts, schema) -> ExecGraph` | Construct a read-only executor view using the exact admitted timestamp and `&SchemaSnapshot`, without repinning or copying the schema. Keep the matching `Graph::pin_now()` guard alive for the view's execution; write operations require a scratch overlay and will error/panic if called on this read view. Caller serializes capture with publication. SHOW uses the admitted theater even if a later commit occurs. The constructor cannot fail. See the [compiled pinned-read example](examples/pinned_read.md). |
| `relate_executor::ExecGraph::write_with_schema(graph, scratch, schema) -> ExecGraph` | Construct a write-capable view from a `&RefCell<WriteScratch>` and statement-admitted `&SchemaSnapshot`; entity visibility uses `scratch.snapshot_ts()` (typically pinned at transaction begin), while named schema and theater come from statement admission plus the scratch redo in order. DDL changes stay private until committed apply; dropping the scratch rolls them back. Caller keeps its entity pin alive and serializes schema capture with publication. The constructor cannot fail; borrow conflicts panic under `RefCell` rules, and query/commit errors are returned by their respective operations. See the [compiled pinned-read example](examples/pinned_read.md). |
| `relate_executor::RedoOp::CatalogDerivedConstraint { constraint: relate_model::Constraint }` | WAL operation carrying the typed SHOW metadata for a standalone constraint with an `enforcedLabel`. Apply in the same commit after `CreateConstraint`; the constraint name identifies the metadata entry, and `DropConstraint` removes it. It is staged in an explicit transaction and discarded on rollback; replay restores it. Serialization uses the tagged `op` enum and the existing `Constraint` serde fields. Malformed WAL JSON fails decode/open; valid redo may fail deterministic preflight on accompanying catalog operations before append. See the [compiled pinned-read example](examples/pinned_read.md). |
| `relate_executor::execute_read_at(&ReadAdmission) -> Result<QueryResult>` | Run a read-only logical plan at the admitted snapshot without acquiring a fresh pin or schema. Write clauses error. `ReadAdmission` bundles the admission facts: `graph`, the caller-pinned `snapshot_ts`, the `schema: &SchemaSnapshot` captured with that pin, the `request: ExecRequest` (`plan`, `params`, `query_text`, `principal`), and `cancel`. The caller must hold a `Graph::pin_now()` guard for that graph with `pin.ts() == snapshot_ts` through execution; otherwise version GC can remove needed rows. Capture `schema` together with that pin at admission; SHOW INDEXES / SHOW CONSTRAINTS use it even if a schema commit follows. `cancel: Option<&CancelToken>` attaches cooperative cancellation (ADR-0111); `None` is never cancelled. `principal: Option<&str>` is the connection's authenticated principal (ADR-0273), read by `dbms.showCurrentUser`; `None` reports the documented placeholder. There is deliberately no graph-only wrapper that acquires both itself: the publication read guard lives on the database's `Shared` state, not on a bare `Graph`, so pin and schema cannot be captured atomically there; admission must happen under that guard at the caller. See the [compiled pinned-read example](examples/pinned_read.md). |
| `relate_executor::Graph::pin_now() -> Result<SnapshotPin>` | Claim a snapshot pin so GC cannot drop versions this statement still sees (ADR-0038). Returns `Error::Execution` containing `"snapshot pin"` when all 256 slots stay occupied through a bounded retry budget, instead of spinning forever (ADR-0111). The returned `SnapshotPin` unpins on drop; `detach()` keeps the pin held for an explicit transaction. |
| `relate_executor::Graph::load_checkpoint_node(node) -> Result<()>` / `load_checkpoint_rel(rel) -> Result<()>` / `finish_restore()` | Restore a checkpoint entity as a committed version visible at `commit_ts`. Valid only in the graph's restore phase, which a fresh graph is born in: a call while a write is open, and any call after the phase closed — a published commit or `finish_restore()` — returns `Error::Storage` without changing the graph. Restoring an ID again replaces the earlier restored row — the later row wins: for a node its labels and properties, for a relationship its endpoints, type and properties, and with them its adjacency — so the ID keeps one version that a later delete removes entirely (overlapping legacy parts can hold an ID twice, ADR-0183). Neither call indexes the row or adds it to adjacency: after the last row a loader must call `finish_restore()` once, which builds relationship adjacency and clears the checkpoint dirty IDs, as the recovery codecs do. Indexes complete exactly once per materialization boundary: the snapshot-only `load()` rebuilds them before returning, and a replaying open rebuilds them once at its post-replay site (LABS-1112). `finish_restore` is `#[doc(hidden)]`, like `apply_replayed_redo`: a loader-only step, documented here for loader authors rather than in rustdoc. WAL replay after it (`apply_replayed_redo`) keeps adjacency current; the open flow then runs `Graph::rebuild_indexes()` once, which rebuilds only the indexes. Unsupported IDs (including relationship endpoints) return `Error::Storage` before insertion. Recovery codecs propagate these failures. |
| `SnapshotCodecKind` | `Parquet`, `Json`, `Markdown`, plus the experimental `Rkyv` (ADR-0537). All variants exist in every build; `is_compiled(self) -> bool` and `compiled() -> &'static [SnapshotCodecKind]` report which codecs this build can actually use — `Rkyv` only with its feature on a native target. `SnapshotCodecKind::default()` is the codec for new stores, `compiled()[0]`: `Parquet` with the `parquet` feature, `Json` without it and on wasm32. Requesting or resolving to a codec this build does not compile is `Error::Storage` (`rkyv snapshot codec is not compiled into this build (enable the "rkyv-codec" feature)`), never a fallback. A manifest without a `codec` field decodes as `Parquet` in every build. For writable opens, applies to empty URIs (or first-time markdown vault bootstrap with `Markdown`); existing bootstrapped directories must match `manifest.json`. For `OpenMode::ReadOnly` and `OpenMode::Ephemeral` (ADR-0807), `Some(SnapshotCodecKind::Markdown)` also opens any existing unbootstrapped directory (even empty) with zero disk mutations, and `None` auto-detects unbootstrapped markdown vaults from `.md` or committed-ontology evidence. |
| `DurabilityMode` | `Full` (default), `EverySecond`, or `Snapshot`. `EverySecond` may lose the latest approximately one second of acknowledged writes; `Snapshot` may lose all writes since the latest completed checkpoint. The mode only decides whether and when a WAL barrier follows the record; on `:memory:` (a non-durable WAL) it has no effect. See [the storage-engine guide](../../guides/storage-engine.md) for the per-mode table. |
| `CreateMode` | `IfMissing` (the default — adopt-or-create), `MustExist` (never create; a missing store is the typed `Error::StoreNotFound`, a zero-length `.rl` file the invalid-store-file refusal), or `MustNotExist` (create only; an existing store is the typed `Error::DestinationExists`, and of N concurrent opens exactly one wins — atomic on both physical forms). Consulted by the writable open; the read-only modes never create, so they treat the first two alike and refuse `MustNotExist` as a contradiction. `:memory:` is never preexisting. On the bindings' error channel the two refusals carry their own kinds, `StoreNotFound` and `StoreAlreadyExists`, under the unchanged `SemanticError` class (ADR-0890): the exclusive-create refusal's kind moves from `StorageError` to `StoreAlreadyExists` — message text unchanged — so clone, snapshot and restore refusals report it too. |
| `RedoOp` | One physical redo operation. The element type of `apply_replicated`'s redo. |
| `DEFAULT_CHECKPOINT_INTERVAL_SECS` | `300`. Used when `RELATE_CHECKPOINT_INTERVAL_SECS` is unset or blank; a set value that is not a non-negative integer fails the open naming the variable. |
| `Namespace` | One of the three fixed namespaces of a store (ADR-0116 §1): `Namespace::Neo4j`, `Namespace::System`, `Namespace::SystemOntologies`. A namespace is listed or hidden (ADR-0830); `SystemOntologies` is hidden — kept for the store's durable catalog, never nameable by callers. `Namespace::parse` / `FromStr` match listed names case-insensitively and return `None` for a hidden one; `as_str` / `Display` give the canonical lowercase name; `is_writable()` is true only for `neo4j`; `is_hidden()` reports the visibility; `Namespace::listed()` iterates the listed namespaces (`neo4j`, `system`) and `Namespace::ALL` all three. Session APIs take `&str` names (see `Database::connect_namespace`) or a typed `Namespace` (see `Database::connect_typed`, ADR-0150). |
| `PreviewFeatures` / `ParsedPreview` / `PreviewWarning` | The resolved `RELATE_PREVIEW` opt-in set (ADR-0371, ADR-0931), re-exported by this crate beside `PreviewFeature`, `ParsedPreview`, `PreviewSource`, and `PreviewWarning` (the `OpenOptions.preview` field's type). `PreviewFeatures::parse`, `parse_named`, `parse_named_all`, `parse_optional`, and `from_names` return `ParsedPreview`, enabling recognized listed features and recording typed `PreviewWarning` entries (with `source()`, `label()`, `name()`, and canonical `Display`) without failing; `PreviewFeatures::none()` disables every gated feature. `PreviewFeature` is the registered-feature enum; `ontology` (ADR-0378) gates the `db.ontology.*` procedures, and `vortex-store` (ADR-0703) attaches the experimental property store at open. |
| `QueryType` | The statement's Neo4j Query API v2 `queryType` (ADR-0162): `QueryType::Read`, `QueryType::Write`, `QueryType::ReadWrite` or `QueryType::Schema`. `as_str()` / `Display` give the wire code — `"r"`, `"w"`, `"rw"`, `"s"` — exactly Neo4j's value set; a future fifth Neo4j value is a new ADR, not silent enum growth. Re-exported from `relate_planner`; carried by `QueryResult::header.query_type`. |
| `StreamEvent` / `BatchFlow` | The `query_streaming` consumer's vocabulary (ADR-0682): `StreamEvent::Columns(Vec<String>)` is delivered exactly once, before the first batch; `StreamEvent::Batch(Vec<Vec<Value>>)` carries one bounded batch of result rows in row order. The consumer answers each batch with `BatchFlow::Continue` (next batch) or `BatchFlow::Stop` (end the walk; the statement fails with `Error::Cancelled`, except after a committed auto-commit write, where the rest of the rows are discarded and the call returns `Ok`, ADR-0923); the answer to the `Columns` event carries no flow decision and is ignored, so a consumer that wants out answers `Stop` at the first batch. `BatchFlow` is re-exported from `relate_executor`. |
| `StatementEffect` | The engine's truthful write effect (ADR-0402 Decision 2), one of exactly three states: `None` (the statement's plan holds no mutation operator — a read), `Attempted` (the statement's plan holds a mutation operator and the engine applied nothing) and `Applied` (at least one change reached the write redo). That zero state has exactly one spelling, `StatementEffect::None`. `merge()` — the join a transaction ledger folds its statements through — is an explicit three-state table, so no variant order is load-bearing; `from_facts(attempted, applied)` builds an effect from a statement boundary's two execution facts. The accessors `attempted()`, `applied()` and `changed_nothing()` (`attempted` without `applied`, the CLI note's criterion) read the state. Re-exported from `relate_executor`; named at the statement boundary and carried by `QueryResult::effect`. |
| `relate_core::ElementIdRef` | The parsed shape of an element id (ADR-0116 §7, ADR-0139): `ElementIdRef::parse(id)` splits `<kind>:<segment>:<n|r><id>` into its three borrowed segments (`kind`, `segment`, `id`) or returns `None` when the id does not have exactly three colon-separated segments; `namespace()` maps the middle segment back to its `Namespace` (`None` when it names none). The entity segment stays opaque — validation of it is the caller's choice. |

## Helpers

| Function | Contract |
| --- | --- |
| `params_from_json(&str) -> Result<BTreeMap<String, Value>, String>` | Decode a JSON object of query parameters, as the bindings receive them (C ABI, WASM, script execution). Each value decodes with `try_json_to_param_value`: every nested object, even one with a `__type` key, is an ordinary map; typed values are built in Cypher (`point($p)`). Invalid JSON, a non-object, and unrepresentable numbers are `Err` naming the parameter. A thin front-end over `params_from_value`. |
| `params_from_value(&serde_json::Value) -> Result<BTreeMap<String, Value>, String>` | Decode query parameters from an already-parsed JSON value — the typed sibling of `params_from_json` for surfaces holding a parsed request body (the HTTP Query API, the MCP server), so they never round-trip a `Value` through a string. Same conversion and error style: the value must be an object; a non-object and unrepresentable numbers are `Err` naming the parameter. |
| `params_from_map(&serde_json::Map<String, serde_json::Value>) -> Result<BTreeMap<String, Value>, String>` | The map-taking fold `params_from_value` wraps (ADR-0425): callers that already hold the parameters as a JSON map (the HTTP request dialects' folds, the MCP tools) skip the `Value` re-wrap and its clone. Same conversion and error style: unrepresentable numbers are `Err` naming the parameter. |
| `plain_param_value(&serde_json::Value) -> Result<Value, String>` | The plain parameter fold's one value decoder (every nested object, even one with a `__type` key, is an ordinary map; typed values are built in Cypher). `params_from_map` and the typed request fold's plain-leaf fallback (`typed_param_value`) share it, so the two folds cannot bind different values. |
| `params_from_map_with(&serde_json::Map<String, serde_json::Value>, decode) -> Result<BTreeMap<String, Value>, String>` | The per-entry walk both parameter folds share: `decode` turns one JSON value into an engine value, then the entry gets the `parameter <name>: <error>` prefix and ADR-0462's value-depth check. `params_from_map` passes the plain fold's decoder; a dialect whose values cannot ride JSON — the typed request fold, whose non-finite `Float` has no JSON number — passes its own, so the prefix, the depth check and the collect have one home. |
| `typed_param_value(&serde_json::Value) -> Result<Value, TypedValueError>` | The typed request fold's one value decoder (ADR-0743), the sibling of `plain_param_value`: a `{"$type","_value"}` envelope binds the engine value its tag names — a `Date` parameter is a DATE, a `UUID` a UUID, a `Vector` its `coordinatesType`-declared kind — and any other value folds plain (`plain_param_value`), with an object typed only when its keys are exactly `$type` and `_value` (ADR-0425's ambiguity rule). The HTTP statement routes pass it to `params_from_map_with` under the Query API typed content types; the tag table is one decoder shared with the response wire. Payload shapes and error texts: see `typed_response_value`. |
| `typed_response_value(&serde_json::Value) -> Result<Value, TypedValueError>` | The typed response-wire fold over the same one tag table (ADR-0181, ADR-0743): every value must be a `{"$type","_value"}` envelope — anything else is `TypedValueError::Untagged` — decoding to the engine value its tag names. Payload shapes: `Integer`/`Float` and Vector coordinates are decimal JSON strings (the three non-finite Float spellings are exactly `NaN`/`Infinity`/`-Infinity`), a `Point` is its EWKT string, a `UUID` its canonical hyphenated string, a `Vector` carries its string `coordinatesType` (`FLOAT64`…`INT8`); temporals are ISO-8601 strings parsed by the engine. a `Base64` payload is standard padded base64 decoding to the byte array (ADR-0915); `Node`/`Relationship`/`Path`, `Unsupported` and unknown tags are `Err` naming the tag — never a silent STRING fallback. `relate pull` wraps the error with the owning element id and property key. |
| `TypedValueError` | Why one typed value could not be decoded (ADR-0743): `Unsupported { tag }` (`unsupported typed value {tag:?}`), `Malformed { tag, detail }` (`malformed {tag} value: {detail}`), `Untagged` (a non-envelope position on the response wire), `Plain(String)` (the request fold's plain-leaf failure). One error contract for both folds — the pull failure messages and the HTTP 400 (`parameter <name>: <display>`) read the same. `TypedValueError::malformed(tag, detail)` / `::unsupported(tag)` are the one construction every decoder site and contract test builds. |
| `execute_wire(&mut Connection, query: &str, params_json: Option<&str>) -> serde_json::Value` | Run one statement with `params_json` (decoded by `params_from_json`; `None` or blank means none) and return its `relate_model::wire` envelope: the result, or an error envelope for parameters that do not decode or a failing statement. `run_script_wire` runs each statement through it; the WASM `execute` uses the text form, `execute_wire_text`. |
| `execute_wire_with_options(&mut Connection, query: &str, params_json: Option<&str>, options_json: Option<&str>) -> serde_json::Value` | `execute_wire` with per-call options (ADR-0816): `options_json` is a JSON object (`None` or blank means none) whose one key, `readOnly` (boolean), arms `AccessMode::Read` for this statement alone — a write is refused by the plan gate as an `error` in the envelope with empty `stats`, and the connection's previous access mode is restored whatever the outcome. An unknown key or wrong type is an error envelope and the statement does not run. The WASM `execute` uses the text form, `execute_wire_with_options_text`. |
| `execute_wire_text(&mut Connection, query: &str, params_json: Option<&str>) -> String` | `execute_wire` as the envelope's JSON text, with the same bytes as `execute_wire(..).to_string()`: the rows are encoded one at a time into one `String`, never as a row tree, and the text is charged against the workspace limit (`concurrentLogicalWorkspaceLimit`, ADR-0452) as it grows, before each reallocation. A result whose text would cross the ceiling is the typed `resource limit exceeded` error envelope, and the connection stays usable (ADR-0950). |
| `execute_wire_with_options_text(&mut Connection, query: &str, params_json: Option<&str>, options_json: Option<&str>) -> String` | `execute_wire_with_options` in `execute_wire_text`'s form. The WASM `execute` is this function. |
| `run_script_wire_text(&mut Connection, script: &str, params_json: Option<&str>) -> Vec<String>` | `run_script_wire` with each envelope as `execute_wire_text`'s JSON text. The returned texts are charged together against the workspace limit as the script runs: one that would cross it is the typed refusal envelope for that statement and ends the run. The WASM `executeScript` is this function. |
| `query_result_to_wire_text(QueryResult) -> Result<String>` | The streamed, charged envelope text for one finished result: `query_result_to_wire(&result)?.to_string()`'s bytes with the rows encoded one at a time. Takes the result by value: the ledger that charged its rows is installed for the encoding and the reservation ends with the result (ADR-0950). The text forms above render through it. |
| `classify_wire(&mut Connection, query: &str, params_json: Option<&str>) -> serde_json::Value` | Classify one statement without executing it (ADR-0773) and return its envelope: the `EXPLAIN` run's shape over the statement as sent — no columns or rows, the plan and plan-time notifications populated — plus `queryType`, the plan-derived classification the envelope carries only here (a run's type is its outcome, not its gate). `params_json` decodes as `execute_wire`'s, so the plan is the run's; a syntax error's `error` echoes the caller's own statement. The WASM `classify` is this function. |
| `run_script_wire(&mut Connection, script: &str, params_json: Option<&str>) -> Vec<serde_json::Value>` | Run a script (ADR-0147): statements from `relate_splitter::split_executable_statements` (comment-only pieces skipped; a single leading UTF-8 byte-order mark is stripped before splitting, and a U+FEFF anywhere else is still an `InvalidUnicodeCharacter` syntax error), in order, each with the same parameters (`params_json` decoded by `params_from_json`; `None` or blank means none), each committing on its own. Returns one `relate_model::wire` envelope per statement run and stops after the first with an `error`, so earlier statements stay applied. A blank or comment-only script returns `[]`; parameters that do not decode return one error envelope and run nothing. The WASM `executeScript` uses the text form, `run_script_wire_text`. |
| `split_executable_statements(&str) -> Vec<String>` | The splitter `run_script_wire` uses (re-exported from `relate_splitter`): the script's statements in order, comment-only pieces skipped, so an embedder can run each through `execute_wire` and name the failing one by its text and its number in this list. The error envelope itself carries no statement text. |
| `parse_memory_limit(s)` | Parse `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` / `--logical-graph-size-limit` `SIZE` to logical bytes. Integer, or integer plus `b`/`bytes`/`mb`/`mib`/`gb`/`gib` (case-insensitive; optional space). `mb`/`gb` are SI; `mib`/`gib` are IEC. Empty, unknown unit, or overflow is `Semantic`. |
| `MAX_TRAVERSAL_DEPTH`, `MAX_TRAVERSAL_DEPTH_CEILING` | The traversal-depth admission default (500) and ceiling (10000) for an explicit `*1..N` / `{1,N}` hop bound on general enumeration queries (ADR-0466, ADR-0843); trail-or-stricter shortest-path selectors and `shortestPath()` / `allShortestPaths()` expressions are exempt. Re-exported from `relate`. `require_traversal_depth(name, n)` validates `1..=ceiling` with a `Semantic` error naming `name`; `traversal_depth_exceeded_message(requested, limit)` is the user-facing rejection text. |
| `DEFAULT_LOAD_CSV_MAX_BYTES`, `LOAD_CSV_MAX_BYTES_CEILING` | The `LOAD CSV` per-file byte cap's default (8,388,608 bytes = 8 MiB) and ceiling (67,108,864 bytes = 64 MiB), ADR-0081. Re-exported from `relate`. `require_load_csv_max_bytes(name, n)` validates `1..=ceiling` with a `Semantic` error naming `name` — `invalid <name>: must be between 1 and 67108864 bytes (64 MiB)`; `parse_load_csv_max_bytes(name, s)` parses the `SIZE` grammar (as `parse_memory_limit`'s) plus that range in one step, the one composite the CLI flag, the Bolt parser and the `RELATE_LOAD_CSV_MAX_BYTES` seam parse through. |
| `parse_and_lower_statement_with_limits(src, preview, max_traversal_depth)` | Parse and lower a statement with the store's resolved traversal-depth limit instead of the default; a bound above it is a `Syntax` error carrying `TraversalDepthExceeded`. The existing `parse_and_lower*` entries delegate with `MAX_TRAVERSAL_DEPTH`. |
| `parse_and_lower_statement_with_policy(src, preview, StatementPolicy { safe_mode, max_traversal_depth })` | The policy-carrying entry (LABS-680, ADR-0477): `safe_mode: true` also refuses the safe-mode shapes as a `Semantic` error carrying `SafeModeViolation`, at every nesting depth before lowering. `StatementPolicy::unsafened(limit)` is the historical behavior. |

## Cargo features

| Crate | Feature | Default | Gates |
| --- | --- | --- | --- |
| `relate` | `parquet` | on | Forwards `relate-storage/parquet`. |
| `relate-storage` | `parquet` | on | The optional `arrow`, `parquet` and `bytes` dependencies, the Parquet shard codec (checkpoint, load, bounded shard reads, orphan sweep), and the public items `relate_storage::window_width` and `relate_storage::DEFAULT_SHARD_TARGET_BYTES`. |
| `relate` | `rkyv-codec` | off | Forwards `relate-storage/rkyv-codec` (ADR-0537). |
| `relate-storage` | `rkyv-codec` | off | EXPERIMENTAL, measurement only (ADR-0537): the optional `rkyv` and `lz4_flex` dependencies and the rkyv snapshot codec — one columnar archive with one lz4 block. No store compatibility promise; a store it wrote opens only in a build with the feature. Native targets only. |
| `relate` | `vortex-store` | off | Forwards `relate-executor/vortex-store` and `relate-storage/vortex-store` (ADR-0703). |
| `relate-executor` | `vortex-store` | off | EXPERIMENTAL (ADR-0665/0703): the optional `vortex` dependency and the doc-hidden store adapter behind the `PropStore` seam. Opted in at open by the typed `OpenOptions::vortex_store` field or the `RELATE_PREVIEW=vortex-store` row. |
| `relate-storage` | `vortex-store` | off | EXPERIMENTAL (ADR-0703): the optional `vortex` dependency and the shard codec, installed through the registry at open (`relate_storage::install_vortex_shard_codec`, doc-hidden) so a Vortex checkpoint round-trips. |

Parquet code compiles only with the feature on a non-wasm32 target. wasm32 is
JSON-only with or without it (ADR-0085). Parquet-specific contracts in this
spec (shards, part paths, shard limits) apply only to builds that compile the
codec (ADR-0105). The experimental codecs (ADR-0537) are default-off,
measurement-only, and native-only; their stores carry no compatibility
promise — promoting either is its own ADR.

Check the build at runtime instead of repeating the cfg:

| Function | Contract |
| --- | --- |
| `SnapshotCodecKind::is_compiled(self) -> bool` | `true` for `Json` and `Markdown` in every build. `true` for `Parquet` only with the `parquet` feature on a non-wasm32 target; `true` for the experimental `Rkyv` only with its feature on a native target. `true` for the experimental `Vortex` only once its shard codec is installed — which a `vortex-store` feature build does at open when the store opt-in resolves (ADR-0703, see below). A codec that returns `false` fails at open when requested or found on disk. |
| `SnapshotCodecKind::compiled() -> &'static [SnapshotCodecKind]` | Every codec compiled into the build, new-store default first: `[Parquet, Json, Markdown]` with the `parquet` feature, `[Json, Markdown]` without it and on wasm32; `Vortex` joins once its shard codec is installed (a `vortex-store` feature open does this when the store opt-in resolves), `Rkyv` with its feature. Never empty; `compiled()[0] == SnapshotCodecKind::default()`. |

Both are re-exported from `relate` with `SnapshotCodecKind`. Their
rustdoc doctests in `relate-storage` (`src/codec/kind.rs`) are the
runnable examples and run in CI with and without the feature
(`cargo test -p relate-storage` and
`cargo test -p relate-storage --no-default-features`).

`relate-storage` also checks the codec when building an in-memory store
directly (not re-exported from `relate`):

| Function | Contract |
| --- | --- |
| `relate_storage::memory_store_with_codec(codec) -> Result<StoreTarget>` | A fresh `:memory:` store target (its own `MemoryVfs`) whose snapshots use `codec`. A codec that is not compiled into the build (`Parquet` without the feature) returns `Error::Storage` with the unavailable-codec message below at construction, not at the first checkpoint. `memory_store()` uses `SnapshotCodecKind::default()` and cannot fail. Its rustdoc doctest (`src/lib.rs`) is the runnable example. |

Without the feature:

- New stores, `:memory:` included, use `SnapshotCodecKind::Json`.
- `SnapshotCodecKind::Parquet`, `OpenOptions.snapshot_codec` and the manifest
  types still exist, and format detection still recognises Parquet stores.
- `Database::open` / `open_with` fail with `Error::Storage` when the store
  resolves to Parquet (directory or `.rl` bundle, including a manifest with
  no `codec` field), or when Parquet is requested through
  `OpenOptions.snapshot_codec` or `RELATE_SNAPSHOT_FORMAT=parquet`. The
  message is:

  ```text
  parquet snapshot codec is not compiled into this build (enable the "parquet" feature)
  ```

  `Display` prefixes it with `storage error: `. The failure happens at open,
  not at the first checkpoint, and never falls back to JSON.
- Nothing converts a store between codecs. A store shared between builds
  with and without the feature must be created with `SnapshotCodecKind::Json`.
- Pull-identity maps (ADR-0080) persist with either codec: Parquet in a
  selected sidecar (ADR-0092), JSON inline in `graph.json` (ADR-0106). Pull
  needs no Parquet, so `relate-load` does not enable `parquet` for
  consumers.

Depend on the engine without Parquet by turning off default features:

```toml
[dependencies]
relate = { git = "https://github.com/relatedb/relate", default-features = false }
```

Pin a `tag` or `rev` for reproducible builds ([Rust library reference](../../reference/rust-library.md#adding-it-to-your-project)). v0.7.2 and earlier predate the feature and always compile Parquet, so pin a commit or tag that includes ADR-0105.

Inside this workspace, the `[workspace.dependencies]` entries for `relate`
and `relate-storage` set `default-features = false`, so each member opts in
with `features = ["parquet"]`. `relate-ffi`, `relate-bolt`,
`relate-python` and `relate-datasets` enable it; `relate-cli`
enables it through its own `parquet` feature (in the `full` bundle only;
[CLI feature bundles](../cli/spec.md#build-bundles)). `relate-wasm` does
not, and `relate-load` enables it only for its own tests (a
dev-dependency). A consumer outside the workspace that depends on
`relate` directly gets the crate defaults, so Parquet stays on.

## Experimental: Vortex snapshot format and property-store seams (ADR-0665, ADR-0677)

The Vortex experiment's kernels and A/B harness live outside the publish
closure, in the never-published, workspace-excluded
`testing/relate-vortex-lab` (its own lock; nothing in the workspace names
it). The product crates carry the store adapter and the shard codec
itself behind the default-off `vortex-store` cargo feature (ADR-0703) —
`relate_executor`'s doc-hidden `vortex_store` module and
`relate_storage::install_vortex_shard_codec` — plus the seams they plug
into; the store items stay doc-hidden, an evaluation seam rather than a
public API.

### The `vortex` snapshot format

`SnapshotCodecKind::Vortex` stores node and relationship rows in row-range
Vortex shards:

- `manifest.json` — the shared envelope (`codec: vortex`, checkpoint LSN,
  commit ts, catalog wire, format marker, ontology flag).
- `graph.vortex.json` — the payload manifest: value encoding, next node/rel
  ids, the optional ontology document, and the shard lists.
- `nodes-<n>.vortex` / `rels-<n>.vortex` — one shard per 4096-row window,
  each a single-column UTF-8 Vortex file whose rows are the shared
  node/relationship row encodings (the JSON codec's row model). Shards are
  immutable; a checkpoint publishes a new set and retires the shards no
  shard list names.

The payload manifest is the format's evidence: a directory holding
`graph.vortex.json` resolves to `Vortex` with no codec requested, and the
payload's value-encoding marker and ontology flag are cross-checked against
the envelope. Decoding needs the shard codec: a `vortex-store` feature
build installs it at open when the store opt-in resolves (ADR-0703), and a
build that does not install it cannot decode a Vortex payload — the open
fails closed rather than falling back to another codec.

### The `vortex_store` open option (ADR-0703)

The one runtime opt-in, resolved once at `Database::open`: the typed
`OpenOptions::vortex_store` field (one open), the
`RELATE_PREVIEW=vortex-store` registry row (every open in the process),
and the CLI's `--vortex-store` flag (which sets the field for its one
open). The store attaches on the quiescent, freshly-loaded graph; answers,
the Cypher dialect and the durable checkpoint format are unchanged. An
attached open says so — the CLI's query path prints a stderr note and
`serve` adds a banner line, the rkyv codec's loud-experimental shape.
Both directions fail closed: a build without the `vortex-store` feature
refuses any opt-in with the error in the `OpenOptions` row above, and
`RELATE_PREVIEW` registers the `vortex-store` name in every build
(unknown names keep failing the open closed; only a feature build can
serve the row). The C-ABI clients (Python, JavaScript) reach the same row
through `RELATE_PREVIEW` only; a typed per-open opt-in for them is a
recorded follow-up needing a new C ABI options entry point. The CLI spec
carries [a five-minute try-it
walkthrough](../cli/spec.md#trying-the-experimental-vortex-store-adr-06650703)
— build from source with the feature, opt in, read the note.

The example requires the `vortex-store` cargo feature:

```rust
use relate::{Database, OpenOptions};

fn main() -> relate::Result<()> {
    let db = Database::open_with(
        ":memory:",
        OpenOptions { vortex_store: true, ..Default::default() },
    )?;
    // Point reads and the equality/aggregate lookups route to the store;
    // answers are unchanged.
    let _ = db;
    Ok(())
}
```

### The seams

| Item | Contract |
| --- | --- |
| `relate_executor::PropStore` (doc-hidden) | The property-read seam: `point(ts, id, kid)`; the required gates `carries(kid)` / `serves_at(ts)` (no permissive default — a store that forgot one would misanswer) and the required publication feed `on_publication(ts, rows)`; the equality shape `equality(labels, kid, values, cap)` and the aggregate shapes `folds(labels, kid, wants)` / `grouped_counts(labels, kid)` (each defaulting to `None`, leaving the shape to the index route, the postings path and the scan). |
| `Graph::attach_prop_store(Arc<dyn PropStore>)` (doc-hidden) | Install an experimental store in the graph's shared cell. First attach wins; the graph must be quiescent. Point reads and `=`/`IN` lookups then route to it (the label scan stays on the canonical route — the measured ordering); with none attached the compact records and index routes answer unchanged. |
| `Graph::interned_id(&str) -> Option<u32>` (doc-hidden) | The interned id of a property or label name, so an out-of-crate store maps its name-keyed lookups at the seam. |
| `relate_storage::install_shard_codec(encode, decode)` (doc-hidden) | Register a codec's shard byte serialization. First install wins; `SnapshotCodecKind::is_compiled` reports the registry, and an uninstalled codec fails closed. |
| `relate_storage::install_vortex_shard_codec()` (doc-hidden, `vortex-store` feature) | Install the Vortex shard codec into the registry. A `vortex-store` feature open calls it before the attach, so the store's checkpoints write in its format from the first one. |
| `relate_executor::attach_vortex_store(&Graph) -> Result<()>` (doc-hidden, `vortex-store` feature) | Build the experimental store from the freshly-loaded graph and attach it at the seam — the open's one call. The graph must be quiescent. |

The experiment crate's `relate-vortex-ab` binary runs the query-latency
suite or the pokec groups with the store attached through
`relate_query_latency::suite::GraphOptions::attach` — an
`Option<fn(&Database) -> Result<(), String>>` hook the suite runs once after
the graph loads. The published query-latency binaries leave it `None`.

The pre-push gate's publish-closure check is `scripts/check-package.sh`
(`cargo package --no-verify` for `relate-executor` and `relate-storage`).

## Compatibility gate (ADR-0960)

CI runs `cargo semver-checks` over the published workspace crates the change
can affect (those owning a changed file and their workspace dependents)
against the pull request's merge base, never the base branch's tip
(`scripts/check-api-stability.sh [BASE_REF]`).
A semver-breaking change fails the `Public API semver` job unless a
maintainer other than the author applied the `api-break-approved` label
(until 2027-01-04 the author's own label counts, ADR-1017).
The tool is pinned in `scripts/install-cargo-semver-checks.sh`.

## Package contents (crates.io)

The published crate ships its `src/`, `examples/` and `tests/` sources
plus a crate-level `README.md` and the Apache-2.0 `LICENSE` text. The
`tests/` are the source-of-record for behavior, not a standalone test
suite: they reference `relate-test-support`, a workspace-internal crate
that is deliberately never published, so `cargo test` runs inside this
repository's workspace — from an extracted package tarball the tests do
not compile, while the `examples/` build and run standalone.

## `QueryResult`

- `header: ResultHeader` — the statement's result metadata (ADR-0319, ADR-0343), one struct shared with `ExecutionFailure`:
  - `columns: Vec<String>` — RETURN aliases / generated names
  - `column_types: Vec<String>` — the ADR-0224 per-column type names: one of the 18 canonical names (`STRING`, `INTEGER`, `FLOAT`, `BOOLEAN`, `NODE`, `RELATIONSHIP`, `PATH`, `LIST`, `MAP`, `POINT`, `DATETIME`, `DATE`, `TIME`, `DURATION`, `VECTOR`, `UUID`, `BINARY`, `ANY`) per column, same length and order as `columns`, derived from the FIRST row. A column whose first-row value is Null, or a result with no rows, stamps `ANY`; the name describes the first row only
  - `namespace: Namespace` — the namespace the statement ran in (ADR-0117 §7): the statement's resolved `USE` target, or the session namespace when it carries no `USE` (ADR-0116 §3). Typed as `relate::Namespace`, not a string: construction stamps it, so a result always carries its resolved namespace (ADR-0138)
  - `query_type: QueryType` — the statement's Neo4j Query API v2 `queryType` classification (ADR-0162), derived from the logical plan before execution and stamped at construction for every statement: plain runs, EXPLAIN and PROFILE alike. `QueryType::Read` (`"r"`) is a read-only statement; a write splits on its returned columns (ADR-0332): `QueryType::Write` (`"w"`) writes and returns no columns (e.g. `MATCH … SET` without RETURN), `QueryType::ReadWrite` (`"rw"`) writes and returns columns (e.g. `CREATE (n) RETURN n`); `QueryType::Schema` (`"s"`) is index/constraint DDL. EXPLAIN and PROFILE report the **wrapped** statement's type, so `EXPLAIN` answers "may this run on a read-only target?" without executing anything (its `stats` stay `QueryStats::default()`). See the [runnable query-type example](examples/query_type.md).
  - `elapsed: Duration` — the statement's wall-clock elapsed (ADR-0221): parse, plan, gates and dispatch (execution, or EXPLAIN/PROFILE rendering), measured once around `Connection::run_query`; never includes row serialization or surface-side output. See the [runnable elapsed example](examples/elapsed.md).
- `parse_ms() -> f64` / `plan_ms() -> f64` / `execute_ms() -> f64` — the statement's always-on PARSE / PLAN / EXECUTE split of `header.elapsed` (the ADR-0221 total, split per ADR-0491), in wall-clock milliseconds through the same single Duration→ms conversion as `elapsed_ms()`. PARSE is the front-end parse and lowering; PLAN is binding, logical planning and the admission classification; EXECUTE is the dispatch plus the result build (its `result_generation_ms()` tail) — or, for `EXPLAIN`, the plan render, that path's execute-equivalent stage (the wrapped statement never executes). The three phases are disjoint sub-windows of the measured window, so `parse_ms() + plan_ms() + execute_ms() <= elapsed_ms()`: the inter-stage gaps (the post-EXPLAIN gates, token reservation) stay in the total alone, which keeps its meaning unchanged. Always on — no PROFILE opt-in, no feature flag, no environment variable — and per statement exactly like `elapsed`: a session or transaction running several statements reports each statement's own split, never an accumulated one. See the [runnable phase-timing example](examples/phase_timing.md).
- `lex_parse_ms() -> f64` / `rewrite_ms() -> f64` / `lower_ms() -> f64` — the PARSE stage's fine sub-split (LABS-1120): `lex_parse` covers lexing plus the AST build (fused at the parser's one tokenizing constructor — splitting them would run the tokenizer twice), `rewrite` the CIP-231 `DEFINE`-block resolver pass, `lower` validation-and-lowering (fused: the validation battery runs inside the lowering walk). Sub-windows of `parse_ms()`, so their sum never exceeds it; `0.0` on a plan-cache hit — nothing was parsed, which `plan_cache()` says. Measured always-on like the coarse split: the four extra clock stamps cost ~130 ns, below the p50 resolution of a 16 µs point read (the LABS-1120 measurement).
- `result_generation_ms() -> f64` — the EXECUTE stage's result-generation sub-window (LABS-1120): the buffered executor result's conversion into the `QueryResult` — the column-type stamp, the header, a staged failure's derived columns. A sub-window of `execute_ms()`; `0.0` on `EXPLAIN`, whose execute-equivalent stage (the render) is itself its result generation.
- `is_write_routed() -> bool` — whether the statement is write-routed: the engine's conservative write classification, the one the access-mode gate and the write route use. `true` for any write clause (a data write behind a constant-false predicate included), `LOAD CSV`, schema DDL or a writing procedure; `false` for a pure read. Distinct from `header.query_type`, the Neo4j `queryType` metadata, which reports `r` for such a dead write and for a read-only `LOAD CSV` (ADR-0937). A surface that gates READ access on the classification checks both: `query_type == Read && !is_write_routed()`.
- `plan_cache() -> PlanCacheOutcome` — which plan-cache stage (ADR-0503, ADR-0687, ADR-0700) served the statement (LABS-1120): `PlanCacheOutcome::Miss` (no cached plan served — the first run of a template, or a hit rejected for literal-shape safety), `HitRawFastPath` (stage 1, the raw text), `HitTemplate` (stage 2, the auto-parameterized template), `Replan` (a hit whose cached lowered AST was rebuilt into a fresh plan before serving — the store-wide epoch moved on schema DDL or graph replacement, the per-key value statistics the plan read changed (ADR-0700; a plan that read none is never compared), an entry that recorded an absent name saw a commit, or the plan's own grade degraded past its re-plan threshold), `Bypassed` (not consulted — a caller parameter map carrying the reserved `__AUTO_*__` prefix, or a non-cacheable statement). Invalidation is per token footprint, not per commit (ADR-0687): a cached plan survives commits outside the labels, relationship types and property keys it reads; drift within 2x re-stamps the entry and serves a clean hit; at or past 2x the entry is marked dirty and still serves, re-planning only once the plan's own grade degrades. `as_str()` is the one wire spelling every surface renders; the outcome is what explains a hit's near-zero `parse_ms()` and zero fine parse sub-windows.
- `rows: Vec<Vec<Value>>` — row-major, Cypher nulls as `Value::Null`; a statement without `RETURN` — including index, constraint, database and graph-type DDL — returns zero rows and zero columns. In a `NEXT` chain (CIP-213) such a schema/admin DDL stage still seeds the next stage with one unit row, exactly like a data write, so `CREATE CONSTRAINT c FOR (x:N) REQUIRE x.p IS UNIQUE NEXT MATCH (n) RETURN n` returns the graph's nodes (ADR-0287); row-producing catalog commands (the SHOW family, `TERMINATE TRANSACTIONS`) seed the next stage from their projected rows instead.
- `stats: QueryStats` — two counter families (ADR-0309). The openCypher graph-diff counters the TCK side effects check: `labels_added`/`labels_removed` count label names that appear in or vanish from the graph (`CREATE (:A), (:A)` adds 1), `properties_set`/`properties_removed` count property additions and removals (an overwrite is one of each; a deleted entity's properties are removed). Neo4j's update counters, which every wire `stats` object renders (`relate::query_stats_to_wire`): `node_labels_added` and `node_labels_removed` count labels per node (by `CREATE`/`SET`/`REMOVE`; a delete counts none), and `properties_written` counts one per property a `CREATE`, `SET` or `REMOVE` writes. Shared by both: `nodes_created`, `nodes_deleted`, `relationships_created`, `relationships_deleted`, and the schema DDL counters `indexes_added`, `indexes_removed`, `constraints_added`, `constraints_removed` (an `IF [NOT] EXISTS` no-op counts 0; the range index backing a `UNIQUE`/`KEY` constraint is not counted as an index)
- `effect: StatementEffect` — the engine's truthful write effect for the statement (ADR-0402 Decision 2), the fact the CLI's batch zero-effect write note reads, named once at the statement boundary. One of three engine-recorded states: `None` — the statement's plan holds no mutation operator, so nothing was applied (a read); `Attempted` — the statement's plan holds a mutation operator (a data-write clause, schema DDL, a catalog write — `ALTER DATABASE`, a graph-type change — or a writes-flagged procedure call), including a write inside a `CALL { … }` or `WHEN/THEN/ELSE` body that never dispatched, and the engine applied nothing, even when the row pipeline fed it no rows; `Applied` — at least one change reached the write redo (entity, schema and catalog changes alike, counted through the one redo funnel). `attempted()`, `applied()` and `changed_nothing()` (the note's criterion: `attempted` without `applied`) read the state. Neither the plan-derived `query_type` (deliberately conservative, ADR-0332) nor `stats` can answer it — a `CALL { … } IN TRANSACTIONS` over a read-only body is classified `w`/`rw` and moves no counter, and a catalog change moves no counter either. A read, and every `EXPLAIN` result (which does not execute), carries `StatementEffect::None`; `PROFILE` executes, so its effect is real — the CLI excludes a plan-producing run from its per-statement note only, and a `PROFILE` write still counts in the transaction summary. `merge()` is the join of the three-state lattice, which is how a transaction's ledger is accumulated. This is execution metadata of the same class as `receipt` — not announced result metadata (`header`) and not carried by any wire envelope (ADR-0402 Decision 5). The `QueryResult` doc comment carries a runnable example.
- `bookmark: Option<String>` — the statement's commit bookmark (ADR-0502 §7): ADR-0310's string form `relate:<n>` of the commit timestamp the WAL boundary assigned this statement's auto-commit write. `n` is the store's commit sequence — monotonically increasing across every connection and surface — so a bookmark from a later commit always sorts after an earlier one's, and the batched paths carry the last batch's commit (`CALL { … } IN TRANSACTIONS`, ADR-0210; ADR-0209 bulk batches). `None` on every statement that committed nothing: a read, a write whose row pipeline was empty, an `EXPLAIN` (nothing executes), and every statement inside an explicit transaction — those commit at `commit()`, which returns the bookmark. Execution metadata of the same class as `effect` (ADR-0402), not announced result metadata (`header`). The field's doc comment carries a runnable example.
- `plan: Option<Box<PlanArtifacts>>` — the plan tree and the query notifications derived with it (ADR-0344/0345, ADR-0363, ADR-0374) as one artifact: `Some` when the statement was `EXPLAIN` or `PROFILE`, `None` on every plain run, so a result can never carry notifications without the tree they derive from. `PlanArtifacts { root: PlanNode, notifications: Vec<Notification> }`; `QueryResult::plan_root() -> Option<&PlanNode>` and `QueryResult::notifications() -> &[Notification]` are the read accessors — the notification accessor is the empty slice on a plain run, except a schema statement that applied nothing (`CREATE … IF NOT EXISTS` over an existing object, `DROP … IF EXISTS` of a missing one), whose `00NA0`/`00NA1` notification rides the run (ADR-0876), and `CALL db.ontology.set($doc)` when Ontology Graph Spec 2.0.0 tool lint checks raise `WARNING`/`SCHEMA` notifications (ADR-0912). See [EXPLAIN and PROFILE plan trees](#explain-and-profile-plan-trees-adr-03440345) and [Query notifications](#query-notifications-adr-0363).
- `receipt: Option<ExecutionReceipt>` — the statement's peak logical workspace, in bytes, when concurrent logical-workspace admission is on (ADR-0452, ADR-0501). `ExecutionReceipt { peak_logical_bytes, outcome }`. `peak_logical_bytes` is the high-water mark of the workspace the statement held. `None` when admission is off, and on `EXPLAIN`, which does not reserve. `PROFILE` stamps the same peak on the plan root, and the plan args carry it as `PeakLogicalBytes`. The receipt carries no schedule name.

## Namespaces (ADR-0116, ADR-0117)

Every store exposes two fixed namespaces; neither can be created, dropped or
renamed, and names match case-insensitively (`relate::Namespace`):

| Namespace | Behaviour |
| --- | --- |
| `neo4j` | The user data graph; the only namespace Cypher can write. Existing stores are this namespace. |
| `system` | CE system database: SHOW commands, supported administration commands (`SHOW DATABASES`, `ALTER DATABASE … SET DEFAULT LANGUAGE`) and standalone procedure calls (`CALL … [YIELD …] [RETURN …]`) only. Anything else fails with `Error::Semantic` ending `SemanticError: The following unsupported clauses were used: <clauses>. \nThe system database supports a restricted set of Cypher clauses. The supported clause structure for procedure calls is: CALL, YIELD, RETURN. YIELD and RETURN clauses are optional. The order of the clauses is fixed and each can only occur once.` (the space before the newline is CE's) — except a `WITH` composing an administration command (`… YIELD … WITH … RETURN …`, in either order), which fails with `Error::Semantic` ending `SemanticError: The following clauses are not allowed on a system database: WITH.` It holds no graph data. |

The store also keeps a hidden namespace (ADR-0830), `Namespace::SystemOntologies`,
for its durable catalog only: `SHOW DATABASES` does not list it, and `USE`,
`connect_typed`/`connect_namespace`, `set_namespace` and `ALTER DATABASE`
treat its name as unknown (`Error::DatabaseNotFound`). The stored ontology
document is reachable only through the `db.ontology.*` procedures on
`neo4j`.

A connection's session namespace selects the namespace its statements run in
(`Database::connect_namespace`, `Connection::set_namespace`,
`Connection::namespace`). A statement's `USE` clause overrides it for that
statement (ADR-0116 §3): the target is resolved before execution — a static
name must be `neo4j` or `system` (anything else fails with
`Error::DatabaseNotFound { name }`, ending `DatabaseNotFound: Graph not found: <name>`),
`graph.byElementId('<kind>:rl-id:<n|r><id>')`
resolves through the element id's dash-bearing middle segment (an id
naming no namespace
fails ending ``SemanticError: No database is corresponding to `graph.byElementId(<id>)`. Verify that the elementId is correct.``, with `<id>` echoed as written), and `graph.byName` / `graph.names` / `graph.propertiesByName`
fail ending `SemanticError: Dynamic graph lookup not allowed here. This
feature is only available on composite databases.\nAttempted to access graph
<function call as written>`, as a `USE` target and as a function call.
Several distinct targets in one statement (across `UNION` arms, `CALL`
subqueries or `NEXT`) fail ending `SemanticError: Multiple graphs in the same
query not allowed here. This feature is only available on composite
databases.\nAttempted to access graph <second distinct target>`.
Database-administration commands run from any
namespace against the store's catalog — except through an explicit `USE`
clause targeting a non-system namespace (`USE neo4j SHOW DATABASES`),
which fails with
`Error::Syntax` ending
``UseClauseWithAdministrationCommand: The `USE` clause is not required for
administration commands. Retry your query without the `USE` clause, and it
will be routed automatically.`` (CE 42N79); `USE system` + administration
command stays accepted (ADR-0116 §2's Later references). Explicit transactions read `neo4j`
and `system` and write only `neo4j`. Registered procedures and the LOAD CSV
policy are store-level and shared by every namespace; the memory limit
(`OpenOptions.logical_graph_size_limit`, `Database::memory_usage`) covers every
namespace.

### `SHOW TRANSACTIONS` columns

A bare `SHOW TRANSACTIONS` renders the seven default columns
(`transactionId`, `currentQuery`, `database`, `username`, `status`,
`connectionId`, `clientAddress`) for active transactions across the store-wide
live transaction registry (ADR-0948). `YIELD *` renders all forty columns live
CE 2026.10.1 carries, alphabetical (live's order), and every name is valid in a
named `YIELD`, `RETURN` or `WHERE`; an unknown name is a SyntaxError. The
zero-row result of `SHOW TRANSACTIONS '<id>' YIELD *` carries the same forty
columns.

Filled from engine state via the live transaction registry:
- Transaction identity and session: `transactionId` (`<lowercased-database>-transaction-<id>`),
  `database`, `username`, `connectionId` (empty string for embedded connections),
  `protocol` (`"embedded"`), `status` (`Running` or `Terminated`), and `statusDetails` (`""`).
- Transaction timing: `startTime` (`DateTime` UTC) and `elapsedTime` (`Duration`).
- Transaction metadata: `metaData` map (attached via `tx.setMetaData`).
- Active query observability (when a query is executing; Null when idle): `currentQuery`,
  `currentQueryId` (`query-<id>`), `currentQueryStartTime` (`DateTime` UTC),
  `currentQueryElapsedTime` (`Duration`), `currentQueryStatus` (`"running"`),
  `parameters` map, and `currentQueryProgress` (an 11-key map of atomic activity
  counters: `fileLinesRead`, `labelsAdded`, `labelsRemoved`, `nodesCreated`,
  `nodesDeleted`, `propertiesSet`, `relationshipsCreated`, `relationshipsDeleted`,
  `transactionsCommitted`, `transactionsRolledBack`, `transactionsStarted`).

Typed Null, because the engine keeps no state behind them and no value is
fabricated: `activeLockCount`, `allocatedDirectBytes`, `clientAddress` (Null
under Cypher 25), `cpuTime`, `currentQueryActiveLockCount`,
`currentQueryAllocatedBytes`, `currentQueryCpuTime`, `currentQueryIdleTime`,
`currentQueryPageFaults`, `currentQueryPageHits`, `currentQueryWaitTime`,
`estimatedUsedHeapMemory`, `idleTime`, `indexes`, `initializationStackTrace`,
`outerTransactionId`, `pageFaults`, `pageHits`, `planner`, `requestUri`,
`resourceInformation`, `runtime`, `waitTime`.

```cypher
SHOW TRANSACTIONS YIELD currentQueryStatus, parameters, elapsedTime
```

### `db.checkpoint` procedure (ADR-0839)

`CALL db.checkpoint()` runs the same explicit checkpoint as
[`Database::checkpoint()`](#databasecheckpoint) and yields one row,
`success :: BOOLEAN, message :: STRING` — the way a client of a served store
(HTTP, Bolt, MCP) flushes the store's files without waiting for the timer.
It is admitted only as the whole statement (an optional `YIELD` allowed), outside an
explicit transaction, and not under the READ access mode (its query type is a write, so read-only tool gates refuse it; it reports no graph change); any other position
fails with `ProcedureError: db.checkpoint can only be called as a
standalone statement` (or `… cannot run in an explicit transaction`, or the
AccessMode refusal). A read-only or follower handle refuses it with
`Database::checkpoint`'s own error, and `EXPLAIN CALL db.checkpoint()` plans
without checkpointing. The statement is exercised by
`relate/relate/tests/integration/db_checkpoint_procedure.rs`.

### `db.awaitIndex` procedure (ADR-0497, ADR-0557)

`CALL db.awaitIndex(indexName :: STRING, timeOutSeconds = 300 :: INTEGER)` is
the Neo4j-compatible wait for an index to come online. Indexes build
synchronously with the statement that creates them, so every index
`SHOW INDEXES` lists (a stored index, or one of the two synthesized default
lookup indexes) is already online and the call returns at once with no
columns. A name no index carries fails with `NoSuchIndex: \`<name>\``, the
class `DROP INDEX` raises. `timeOutSeconds` is accepted and has no effect.
`db.awaitIndexes([timeOutSeconds])` is the same wait over every index and
never fails. The call is exercised by
`relate/relate/tests/integration/db_await_index_procedure.rs`.

### Ontology procedures (ADR-0121, ADR-0226, ADR-0227, ADR-0364, ADR-0378, ADR-0667, ADR-0744)

`db.ontology.set`, `db.ontology.get`, `db.ontology.drop` and
`db.ontology.apply` manage the store's single ontology document. Their
contracts — signatures, arguments, result columns, error behavior, the
stored document's form and the transaction rules — are revised
(ADR-0667): `SHOW PROCEDURES` renders the
live signatures and modes, and the
[ontology procedures reference](../../reference/ontology-procedures.md)
documents the framing the signatures do not cover. No database argument
— each acts on the session or `USE`-target namespace, which must be
`neo4j`; executed against `system` they fail with `Error::Semantic` ending `SemanticError: Ontologies can only
be stored for the user database 'neo4j'.` The four procedures require
`RELATE_PREVIEW=ontology` (ADR-0378): `Database::open` resolves the
comma-separated `RELATE_PREVIEW` list once (ADR-0371). With the feature
off, every call fails with `Error::Semantic`:

```text
semantic error: SemanticError: preview feature 'ontology' is not enabled: set RELATE_PREVIEW=ontology
```

`SHOW PROCEDURES` omits the four rows while the feature is off; with it
on, the catalog lists them and every call runs. The gate governs
callability only: a stored document opens, replays and checkpoints with
the gate off and is served again after reopening with the opt-in. `set`
accepts a JSON or YAML document in the published Ontology Graph Spec
1.1.0 shape (ADR-0487, succeeding ADR-0364), accepted from any released
version's canonical URI and re-stamped to the latest at `set`
(ADR-0744) — a `null` or empty argument
clears the stored ontology — and validates it before anything is
committed (the accepted document shape is in the
[ontology procedures reference](../../reference/ontology-procedures.md)).
The document engine is the published spec library
(`ontology-graph-spec`, ADR-0744 §4): the accepted shape, the canonical
stored form and the validation messages are the library's, with
Relate's envelopes on top — the typed model behind
`parse_ontology_document` / `parse_stored_ontology_document` /
`to_graph_type_body` is the library's `GraphModel` (with its `Node`,
`Relationship`, `Property` and `Constraint` types), re-exported by the
`relate-ontology` crate. `get` returns the stored document in the
requested format or `null`
when none is set; `drop` succeeds when none is set; `apply` converts the
document to a CIP-176 graph type and applies it to `neo4j` with `ALTER
CURRENT GRAPH TYPE SET` semantics, failing when existing data violates
it (a validate-first scan; the error names the constraint and the
offending element's element id). There is no privilege check
(ADR-0121 §4). See the [runnable ontology example](examples/ontology.md).


## `Value`

`Null`, `Bool`, `Int(i64)`, `Float(f64)`, `String(Arc<str>)`, `List(Arc<Vec<Value>>)`, `Map(Arc<ValueMap>)`, `Node`, `Relationship`, `Path`, `Temporal` (openCypher date/time/localtime/datetime/localdatetime/duration; ADR-0021), `Point`, `Uuid(u128)` (CIP-246), `Vector { coord: VectorCoordKind, coords: VectorCoords }` (packed per coordinate family — `Arc<[u16]>` binary16 / bfloat16 bit patterns for FLOAT16 / BFLOAT16 at two bytes per coordinate, `Arc<[f32]>` for FLOAT32, `Arc<[f64]>` for FLOAT, `Arc<[i64]>` for the integer kinds; ADR-0706, ADR-0736), `Bytes(Arc<[u8]>)`. Core `Value` has no `Geometry` variant.

`Node` and `Relationship` are built through constructors and read through
accessors ([ADR-0903](../../adr/0903-node-relationship-accessors.md)):
`Node::new(id, labels, properties)` with `Node::labels() -> &[String]`,
`Node::labels_arc() -> &Arc<Vec<String>>`, `Node::properties() -> &PropertyMap`
and `Node::properties_arc() -> &Arc<PropertyMap>`; and
`Relationship::new(id, start, end, rel_type, properties)` with
`Relationship::rel_type() -> &str`, `Relationship::properties() -> &PropertyMap`
and `Relationship::properties_arc() -> &Arc<PropertyMap>`. The `*_arc`
accessors return the shared handle for callers that clone it; the plain
accessors borrow. `id` (and `start`/`end` on a relationship) stay public
fields. `Node::labels_arc_mut()`/`Node::properties_arc_mut()` and
`Relationship::properties_arc_mut()` expose the shared handle for in-place
copy-on-write edits the engine's write path performs; `Node::into_properties()` /
`Relationship::into_properties()` consume the value and yield the shared map
without a refcount bump.

`Bytes` is a byte array ([ADR-0327](../../adr/0327-engine-statement-scoped-bytes-value.md),
[ADR-0915](../../adr/0915-byte-array-properties.md)). No Cypher expression
creates one: it enters as a parameter (`Value::Bytes` passed to
`query_with_params`, or a PackStream Bytes parameter over Bolt) and flows
through expressions, lists and maps into results. It is a valid node or
relationship property value, the empty array included, through CREATE, MERGE
and `SET n.p`, `SET n = map`, `SET n += map`; it is durable (the WAL and the
JSON, markdown, folder and vortex checkpoints carry it under a `bytes` tag
of standard padded base64, and a checkpoint holding one stamps
`value_encoding` 7, so an older binary refuses the store at the gate; a
store without byte arrays keeps its marker). Equality, DISTINCT and grouping
are byte-wise; `<`/`>` compare byte-wise; ORDER BY sorts BYTES directly
after LIST; `size()` is the length; `valueType()` is
`LIST<INTEGER NOT NULL> NOT NULL` and `IS :: LIST<INTEGER>` holds; the
column type stamp is `BINARY`; `logical_bytes()` is 16 plus the length. A
property over bytes is entered in range and equality indexes by its bytes
(byte-wise order), and counts toward the range-index key-size cap: a value
whose key would exceed 8175 bytes (more than 8163 bytes of content) fails the
write naming the index, as Neo4j does. A list holding a byte array, at any depth, fails with
`Error::TypeError` (`Collections containing collections can not be stored
in properties.`, the text Neo4j gives) and writes nothing (the one
property-value verdict walk, ADR-0339). `value_to_cypher` and
`cypher_to_value` cross it losslessly as `CypherValue::Bytes(Arc<[u8]>)`
(a new variant: an exhaustive `match` over `CypherValue` needs the arm); the
`CypherValue` Display form and the wire JSON are its standard padded base64. See the
[runnable byte-array example](examples/bytes_value.md).

`Uuid(u128)` is the UUID kind ([ADR-0747](../../adr/0747-cyphervalue-uuid-variant.md)):
`uuid()` / `uuid('…')` construct one, it stores as a property, and the WAL
and Parquet residual column persist it. The column type stamp is `UUID`.
`value_to_cypher` crosses it losslessly to `CypherValue::Uuid`, so the
model-value surfaces carry the kind: the HTTP typed response tags `UUID`,
the C ABI reports `RELATE_V_UUID` with `relate_value_string` serving the
canonical hyphenated text, Python binds and returns `uuid.UUID`, Arrow maps
it to the self-describing fallback column, and a query binds the kind as a
`Value::Uuid(u128)` parameter. Everywhere a UUID renders as
text — Display, table, CSV, plain JSON, the ADR-0223 wire JSON — it is the
canonical lowercase hyphenated string, and its Cypher literal is
`uuid('…')`; the recording format is unchanged. Only Bolt sends the STRING
(the pinned protocol has no UUID wire type). A JSON or markdown checkpoint
whose content crossed a UUID stamps `value_encoding: 6`. See the
[runnable UUID example](examples/uuid_value.md).

The `String`, `List`, `Map` and `Vector` payloads are shared
`std::sync::Arc`s ([ADR-0154](../../adr/0154-value-clone-cost.md),
[ADR-0170](../../adr/0170-shared-value-payloads.md)). Cloning a `Value`, or
a row or `QueryResult` holding one, increments a refcount and shares the
payload in O(1) instead of copying it. Values are immutable: a shared
payload is never changed in place (`Arc::make_mut` copies a shared payload
first), so a clone never observes a change. `Value` stays
`Send + Sync`, `PartialEq` compares contents, and `Debug` output and
`logical_bytes()` (ADR-0042) are unchanged. The change is breaking only for
Rust code that constructs or destructures these four variants; the C ABI,
Bolt, persisted WAL/JSON/Parquet bytes and `relate_model::CypherValue`
are unchanged. There are no payload accessor helpers, and `Value::map` is the one map constructor:

- **Construct** from an owned `String`/`&str` or `Vec` with `.into()` or
  `Arc::new(..)`; a map with `Value::map(entries)`, which takes a `ValueMap`
  or a `BTreeMap<String, Value>`.
- **Read** through deref (`xs.iter()`, `xs.len()`, `m.get("k")`, `&**s`); `ValueMap` mirrors the `BTreeMap` read API (`get`, `iter`,
  `keys`, `values`, `len`, key-ordered iteration);
  existing methods keep their signatures (`as_string() -> Option<&str>`).
- **Take an owned payload** with `Arc::unwrap_or_clone`: it moves the `Vec`
  or `ValueMap` out (`BTreeMap::from(map)` converts) when the `Arc` is unique and copies it once otherwise.
  `Arc<str>` has no `unwrap_or_clone`; borrow the `&str`, or call
  `String::from(&*s)` where an owned `String` is required.

```rust
use std::collections::BTreeMap;
use std::sync::Arc;
use relate::Value;

let name = Value::String("Alice".into());
let tags = Value::List(vec![Value::Int(1), Value::Int(2)].into());
let person = Value::map(BTreeMap::from([("name".to_string(), name.clone())]));

let copy = tags.clone(); // shares the Vec: one refcount increment
if let Value::List(items) = copy {
    // `tags` still shares the Vec, so this copies it once.
    let owned: Vec<Value> = Arc::unwrap_or_clone(items);
    assert_eq!(owned.len(), 2);
}
if let Value::Map(fields) = &person {
    assert_eq!(fields.get("name"), Some(&name));
}
if let Value::String(s) = name {
    let owned: String = String::from(&*s);
    assert_eq!(owned, "Alice");
}
```

See the [runnable value-sharing example](examples/value_sharing.md).

Display / Cypher literal form is used by the CLI and C ABI text export.

## Persistence JSON and query parameters (ADR-0087)

These are APIs of `relate_model::serde_value` (`CypherValue` is from
`relate_model`), not the untagged `relate_model::wire` result JSON.
The decoder takes a borrowed `serde_json::Value`; decoding does not mutate it.

| Function / type | Contract |
| --- | --- |
| `Error { path: String, message: String }` | The one persistence error type, shared by the writer and the reader (`Display` and `std::error::Error`); `path` starts at `$` and identifies the offending nested map/property key, list or geometry-collection index, vector coordinate, or typed field. `EncodeError` and `DecodeError` are this type's documented historical spellings, alive as aliases (ADR-0747's consolidation of the previously duplicated pair). |
| `cypher_value_to_json(&CypherValue) -> Result<serde_json::Value, EncodeError>` | Encode a v2 persistence value. Simple values use JSON scalars/lists/maps; temporal, duration, point, geometry, vector and uuid values use `__type` tags (a UUID is `{"__type":"uuid","value":"<canonical hyphenated text>"}`, ADR-0747). Every ordinary map with a `__type` key, even nested, is escaped as `{"__type":"map","value":{...}}` with recursively encoded values. Reject non-finite scalar/spatial/vector numbers, invalid vector dimensions/coordinate types/ranges (including inexact Float32), Time/DateTime `FixedOffset`s containing seconds beyond whole minutes, DateTimes whose UTC instant plus offset is outside chrono's local `NaiveDateTime` range, and Node/Relationship/Path at any depth rather than writing null or stringifying graph identities. `serde::Serialize` for `CypherValue` reports the writer failure as a Serde error. |
| `try_json_to_cypher_value_v2(&serde_json::Value) -> Result<CypherValue, DecodeError>` | Decode version-2 persistence JSON, including the exact two-key `map` envelope. Known malformed tags return `Err`, never a repaired value or ordinary map. |
| `try_json_to_cypher_value_legacy(&serde_json::Value) -> Result<CypherValue, DecodeError>` | Decode version-1 snapshot values. `__type=map` remains an ordinary map; recognized valid historical tags retain their typed meaning; malformed recognized tags return `Err`. |
| `try_json_to_cypher_value(&serde_json::Value) -> Result<CypherValue, DecodeError>` | Standalone decoder using version-2 rules (there is no snapshot header). `serde_json::from_*::<CypherValue>` uses these rules and returns a Serde error on invalid tags. |
| `props_to_json(&IndexMap<String, CypherValue>) -> Result<serde_json::Map<String, serde_json::Value>, EncodeError>` | Encode every property with the same fallible persistence writer; errors include the property key in `path` (for example, `$.place.y`). |
| `float32_exact(f64) -> bool` | Retained public FLOAT32 convenience alias for `VectorCoordKind::Float32.is_exact` — it owns no second rule; persistence and Arrow call `is_exact` directly. Accepts finite input only, exactly when the f32 round-trip changes nothing (the `to_bits()`s of `(f as f32) as f64` and `f` match, so both signs of zero keep their own bits); `0.1`, overflow and non-finite inputs return `false`. |
| `VectorCoordKind::is_exact(f64) -> bool` | Whether the value survives that coordinate kind's narrowing unchanged (`is_finite() && narrow_float(f) == Some(f)`), the one exactness rule persistence vector reads/writes and Arrow float-vector writes share: FLOAT16/BFLOAT16 (widened into Arrow Float32), FLOAT32 and FLOAT64 all reject an inexact coordinate instead of silently rounding it. Always `false` for the integer kinds, whose coordinates take their own integer path. |
| `VectorCoords::from_f16_bits(impl Into<Arc<[u16]>>)`, `VectorCoords::from_bf16_bits(…)` | Build the half-width families of a FLOAT16 / BFLOAT16 vector from their 16-bit patterns: two bytes per coordinate in memory and in the durable form (ADR-0736). Every consumer that reads a coordinate (`coord_f64`, `to_f64_vec`, the scan kernels) converts in place, losslessly to `f32`/`f64`. Normal construction is `Value::vector` over `VectorCoords::from_coords`, which picks the family from the kind. |
| `VectorCoords::try_from_coords(kind, impl Iterator<Item = Coord>) -> Result<VectorCoords, PackError>` | The one packing policy with its reason: every coordinate is checked against the kind (finite, exactly representable, within the integer width), then packed into the kind's own family (FLOAT16 / BFLOAT16 as 16-bit patterns). `Err` is a typed `PackError` — `Coordinate { index, reason }` (the first violated per-coordinate message) or `MixedFamilies`; `VectorCoords::from_coords` is the same policy answering `Option`. |
| `VectorCoords::coerce_f64s(kind, impl IntoIterator<Item = f64>) -> Result<VectorCoords, (usize, CoordError)>` | The one producer loop for `f64` input: each number goes through `VectorCoordKind::coerce` (rounding a float kind to its precision, checking an integer kind's width and finiteness), then the coordinates pack through the same policy. `Err` carries the failing coordinate's index and typed `CoordError`, so the calling boundary (the Arrow reader) keeps its own message; `Ok` is in the kind's own family, two bytes per coordinate under FLOAT16. |
| `VectorCoords::coerce_coords(kind, impl IntoIterator<Item = Coord>) -> Result<VectorCoords, (usize, CoordError)>` | The typed sibling for a producer that parses both coordinate shapes: an `Int` token keeps its `i64` under an integer kind (width checked) and widens under a float kind only when the `f64` denotes it exactly (`canonical_key::eq_i64_f64`, the engine's Int/Float rule), so an `i64` past 2^53 is the typed error rather than a shifted value; a `Float` token goes through `VectorCoordKind::coerce`. Same packing policy and same `(index, CoordError)` failure as `coerce_f64s`; the importer reads it. |
| `VectorCoords::to_durable_bytes() -> (&'static str, Vec<u8>)`, `VectorCoords::write_durable_bytes(&mut Vec<u8>) -> &'static str` (the caller-buffer form: appends the bytes, returns the tag), `decode_durable_bytes(kind, family, dim, &[u8]) -> Result<VectorCoords, DurableError>` | The vector codec's byte layer (ADR-0735, ADR-0736): the family tag (`f32`, `f64`, `i64`, `f16`, `bf16`) and the little-endian coordinate bytes, before any transport spelling. The JSON forms wrap it in base64 (`to_durable` / `decode_durable`); the importer's spill writes it raw. Every malformed shape — unknown or reserved tag, a payload that is not `dim` whole coordinates, a family the kind cannot hold, a coordinate the kind cannot hold — is a typed `DurableError`, never a fabricated value. |
| `VectorCoords::as_f32() -> Option<&[f32]>` | The `F32` family's packed slice, the one buffer the scan's slice kernel runs over without widening per coordinate; `None` for every other family (`F64`, integer, `F16`, `Bf16`), which widen each coordinate through `coord_f64`. |
| `VectorCoords::is_half_width() -> bool` | Whether the buffer is a 2-byte family (`F16`/`Bf16`), the predicate a consumer that would otherwise copy rows to four bytes asks before cancelling the saving; the scan reads the 16-bit rows in place. |
| `VectorCoords::map_coords<R>(impl FnMut(Coord) -> R) -> Vec<R>` | Map every coordinate in order, dispatching **once** on the family and then running a tight typed loop — the collecting form of `iter`, whose per-coordinate `coord_at` dispatch stopped hoisting out of the loop once the half-width variants landed (ADR-0736), roughly doubling a 100k-vector open's coordinate-walk cost. The property-index key (`group_key::norm`) uses it; one allocation, `O(len)`. |
| `DEFAULT_STORED_VECTOR_KIND` | The coordinate kind a vector is stored under when its producer declares none (ADR-0736, ADR-0772). FLOAT16: an undeclared vector costs two bytes per coordinate resident and durable, and a coordinate outside the FLOAT16 range, or non-finite, fails with the typed inexact-coordinate error rather than saturating. An in-range coordinate FLOAT16 cannot hold exactly is narrowed at the producer boundary (`VectorCoordKind::coerce`, round to nearest, ties to even) and stored rounded — `0.1` reads back `0.0999755859375`; the packing rule (`VectorCoords::from_coords`) stays exact, so a producer narrows first. A declared kind is never replaced by it (an explicit FLOAT32 stays FLOAT32). Three in-tree producers read it: the two-argument `vector()` constructor when its coordinate type is omitted (ADR-0822), the importer's `vector{dimensions:N}` header when `coordinateType` is omitted (ADR-0821), and the Arrow reader's legacy unkinded `vector-v1` marker over a float child — an integer child keeps its integer kind, which is legal under every kind and exact. A declared kind is honored exactly, a driver's typed vector carries its kind, and a list column with no vector header is a list. |
| `parse_numeric_offset(&str) -> Option<chrono::FixedOffset>` (owned by `relate_model::offset`, re-exported here for the documented path) | Parse exactly six ASCII bytes in `[+-]HH:MM` form: explicit sign, two decimal hour digits, colon, two decimal minute digits (`00..59`). Checked arithmetic and chrono's `FixedOffset` range determine representability. `Some` contains the signed offset (e.g. `+02:30` is +9,000 seconds); `None` means malformed or out of range, including missing sign, wrong width, non-ASCII/multibyte text, non-digits, invalid minutes (`+00:60`), `+99:00`, or `Z`. Pure and stateless: no database/resource lifecycle, and malformed input returns `None` without panicking. |
| `format_numeric_offset(&chrono::FixedOffset) -> String` (owned by `relate_model::offset`, re-exported here) | Render a minute-aligned `FixedOffset` into the inverse six-byte `[+-]HH:MM` spelling (`+00:00` for zero). Pure and stateless; shared by model JSON encoding and Arrow timezone metadata. |
| `try_json_to_props_v2`, `try_json_to_props_legacy`, `try_json_to_props` | Each accepts `&serde_json::Map<String, serde_json::Value>` and returns `Result<IndexMap<String, CypherValue>, DecodeError>`; the unqualified form uses v2. Property errors include the key in their path. |
| `check_integer_tokens(&[u8]) -> Result<(), &'static str>` | The one text-level check for JSON parameter input (ADR-0860): an integer-shaped number (no fraction or exponent) that does not fit `i64` is `Err(INTEGER_OUT_OF_RANGE)`, whatever its magnitude; strings, in-range integers and `1e20`-style floats pass. serde_json keeps no source token, so every entry holding parameter text (CLI `--param`/`--fetch-params`, `params_from_json`, the HTTP and MCP bodies) calls it before parsing. |
| `try_json_to_param_value(&serde_json::Value) -> Result<CypherValue, DecodeError>` | Decode user query JSON recursively: **every object is an ordinary Map**, including complete/incomplete `__type` lookalikes and nested maps. Reject unrepresentable numbers (e.g. a `u64` above `i64::MAX` or non-finite float) with a path-bearing error. Rust callers using `Connection::query_with_params` can also pass typed `Value`s directly; JSON parameters needing typed values can use `point($coords)` / `date($iso)` in Cypher. |

Known persistence tags (`date`, `time`, `datetime`, `localdatetime`,
`duration`, `point`, `geometry`, `vector`) require correctly typed, complete
fields and reject extras; unknown or non-string `__type` remains map data.
Numeric components must fit their declared kind, vectors require a matching
dimension and coordinate type, geometry members must have valid shapes, and
time offsets must be ASCII `±HH:MM` in the representable range. Invalid nested
values produce `DecodeError`, without default coordinates or dropped members.
A syntactically valid tagged `Geometry` decodes as `CypherValue::Geometry` at
this model API boundary, but cannot be stored as a core `Value` property.
Persistence `Time` decoding uses `parse_numeric_offset` for its optional
numeric offset; an invalid offset in a recognized `time` tag therefore becomes
a path-bearing `DecodeError` (and a Serde or snapshot-open error at those
boundaries), rather than a guessed timezone. The parser itself is available to
Rust callers without opening a database; see the
[CI-run offset parser doctest](examples/decoder_formats.md).

On **model JSON/Serde write**, `Time` and `DateTime` with a
`chrono::FixedOffset` whose `local_minus_utc()` seconds are not divisible by
60 return `EncodeError` before formatting; this includes DateTimes with a
timezone-name hint. For `DateTime`, the UTC instant's `naive_utc()` plus the
fixed offset's signed seconds must also fit chrono's local `NaiveDateTime`
range before `to_rfc3339()` is called. Even a minute-aligned, constructible
`DateTime<FixedOffset>` at UTC `NaiveDateTime::MAX` with `+01:00` (or UTC
`NaiveDateTime::MIN` with `-01:00`) returns `EncodeError` with message
`DateTime local time out of range`, rather than panicking while formatting.
Both checks carry the full value path (for example, `$.payload.items[0]`, or
`$.clock` via `props_to_json`); `serde_json::to_value` and other Serde
serializers return errors with that path too. A constructible `+00:00:01`
offset therefore cannot silently become `+00:00` or change the UTC instant.
Minute-aligned Time offsets (for example `+02:30`) and DateTime offsets whose
resulting local time fits retain the existing tagged Time `offset: "+02:30"`
and DateTime RFC3339 `value` shapes, including the optional DateTime `timezone`
name. Valid near-boundary local times, including canonical chrono expanded-year
RFC3339 values, round-trip without changing offset, local time or instant (ADR-0087).
See the [CI-run boundary doctest](examples/decoder_formats.md).

**JSON snapshot lifecycle.** A new JSON `graph.json` checkpoint writes
`value_encoding: 4` — 6 when the checkpoint's property content crossed a UUID value, which adds the `uuid` `__type` tag an older binary refuses closed at the gate rather than silently decoding as a user map (ADR-0747; format follows content, ADR-0120 §8); 2 to 5 are all readable (2 and 3 are the element-wise vector spellings from before ADR-0735); an absent field selects legacy v1; any other value fails
open with `Error::Storage`. The v2 `map` escape preserves arbitrary `__type`
maps through checkpoints on `NativeVfs` and `MemoryVfs`. A legacy bare map
identical to a valid typed tag cannot be distinguished from that typed value:
v1 keeps the historical typed interpretation. A malformed recognized tag in
either version fails the entire `Database::open` with property context. Even a
**valid** `__type: "geometry"` value anywhere in a node or relationship
property (directly or nested in lists/maps, including a v2 escaped map) fails
v1/v2 snapshot open: the snapshot-to-core bridge cannot represent Geometry and
rejects it before it could become `Value::Null`. The `Error::Storage` includes
the entity ID and nested property path, for example
`node 7: invalid graph property $.payload.items[0]: unsupported Geometry`.
Point and Vector are representable and continue to round-trip. No partial graph
is returned or rejected snapshot silently rewritten. Correct the stored data
or restore a valid checkpoint before reopening. See the
[executable decoder examples](examples/decoder_formats.md). On write, the
entire graph's JSON properties are encoded before `graph.json` is written or
the checkpoint manifest is published. A non-finite or otherwise unencodable
property fails the checkpoint with `Error::Storage` identifying the
node/relationship, property and nested value path; the previous committed
snapshot remains available and the graph stays dirty for a later retry. The
same rule applies to `NativeVfs` and `MemoryVfs`. This includes a DateTime
whose UTC instant plus offset exceeds chrono's local range: even a nested
property returns contextual `Error::Storage` (for example,
`relationship 3: invalid graph property $.payload.items[0].bad: DateTime local time out of range`)
before checkpoint publication. A fresh failed checkpoint publishes neither
`graph.json` nor its manifest; a failed checkpoint on an existing store
preserves their previous bytes for recovery. The optional top-level
`pull_identity` array holds the pull-identity map as
`{"source", "kind": "node"|"rel", "remote_id", "local_id"}` entries
(ADR-0106). It is omitted when the map is empty, so a store that never pulled
writes the same `graph.json` as before; an older `graph.json` without the
field loads with an empty map. The map is restored before WAL replay.

**Core temporal properties on JSON checkpoint write.** Before converting a
core `Value` to model `CypherValue` or serializing any graph property, the
checkpoint checks temporal values recursively through lists and maps. It
rejects every `Temporal::CivilDate` and `Temporal::CivilDateTime` (even with
chrono-representable fields); `Temporal::Duration` when its signed `i128`
`nanos / 1_000_000_000` seconds quotient lies outside `i64::MIN..=i64::MAX`;
and `Temporal::Time` / `Temporal::DateTime` when `offset` seconds are not
divisible by 60 or cannot be constructed as a `chrono::FixedOffset`. A
checkpoint failure is `Error::Storage` with the entity kind/ID and full path,
for example `relationship 3: invalid graph property $.payload.items[0]:
unsupported CivilDateTime`. These checks run before the lossy core-to-model
bridge, so a successful serialization cannot conceal a narrowed date, duration
or offset. A failed checkpoint leaves the previous `graph.json` and manifest
bytes intact; it does not undo WAL-committed writes. Core `Date`, `LocalTime`,
`LocalDateTime`, minute-aligned and constructible `Time`, and minute-aligned
`DateTime` whose resulting local time fits chrono's range, plus
`Duration` with an `i64`-representable seconds quotient (including its signed
nanosecond remainder) continue to round-trip, as do Point and Vector. See the
[CI-run checkpoint example](examples/decoder_formats.md).

## Store version compatibility (ADR-0127)

The contract is **hands-off, forward-only migration**
([ADR-0127](../../adr/0127-store-version-compatibility.md)), performed at the
first publishing checkpoint — or at open when the open has a WAL tail to
publish ([ADR-0854](../../adr/0854-legacy-store-migrates-at-first-publishing-checkpoint.md)).
One registry in
`relate-storage` (`src/version.rs`) names, per durable subsystem, what
this binary writes (`CURRENT_VERSION`) and the oldest version it can read:

| Subsystem | Version marker | Writes | Readable |
| --- | --- | --- | --- |
| Parquet snapshot | manifest `format_version` | 9 (10 while the store holds an ontology) — the wide-column part encoding (ADR-0553) with promoted `FixedSizeList` vector columns (ADR-0818) and packed residual vectors (ADR-0735); the legacy 3/4 pair is written only by the experimental codecs (ADR-0537) | 1 to 10 |
| JSON snapshot | `graph.json` `value_encoding` | 4 (5 while the store holds an ontology; 6 when the content crossed a UUID, ADR-0747) | absent (1), 2, 3, 4, 5, 6 |
| WAL | segment magic | `MDBWAL03` (`MDBWAL04` while the store holds an ontology) | `MDBWAL01` to `MDBWAL04` |
| `.rl` bundle container | superblock magic + `VERSION` | `MDBCLB01` / 1 | `MDBCLB01` / 1 |

The ontology-dependent markers follow the content (ADR-0120 §8: a v10
manifest is a v9 manifest plus `ontology_path` selecting one immutable
`ontology/<128-bit-hex>.json` object; `value_encoding` 5 is encoding 4 plus
the inline `ontology` field; `MDBWAL04` heads segments created while the
store holds an ontology, committed or still WAL-pending). Only the pair the
writer emits is current — `(9, no ontology)` or `(10, ontology)` for the
Parquet manifest, `(4, no ontology)` or `(5, ontology)` for `value_encoding` — and
migrate-on-open normalizes any other readable pair to the content's
version. The uuid marker is current unconditionally (ADR-0747): it
outranks the ontology dimension — a uuid-bearing checkpoint stamps it
whether or not the store carries an ontology. A store that never sets an ontology stays byte-for-byte in the
v9/encoding-4/`MDBWAL03` format, and after a drop, a checkpoint and WAL
recycling a store returns to it; older binaries fail closed on an
ontology-carrying store before modifying any data (ADR-0114).

There is one legacy reader per readable version plus the current writer
(the v1/v2 monolithic Parquet fallback and the absent-`value_encoding` JSON
arm are the first legacy readers); each legacy reader is removable when the
minimum readable version advances past it. Detection is the version marker
the codec loader already decoded — the loaders return it alongside the
decoded graph and checkpoint LSN, so a current-format open reads
`manifest.json` / `graph.json` exactly once and there is no separate
pre-read of `manifest.json`, `graph.json` or WAL headers. One per-marker
classification — `Current | Legacy(version) | Unreadable` — backs every
gate: the ADR-0114 unknown-version rejection, the WAL scan and ownership
admission, and migrate-on-open.

`Database::open` / `open_with` are one flow: load with the reader for the
reported marker, `Wal::open`, replay; then, only when a loader reported a
legacy marker, the VFS is durable **and the WAL holds an uncheckpointed
tail to publish** (the nothing-to-publish predicate of ADR-0646), a
checkpoint at the current format, a WAL rotation to a fresh current-magic
segment and recycling of the legacy segments — all on the handles already
open, with no second load, `Wal::open` or replay. Behavior:

- A legacy store with nothing to publish is left as it is: a writable open
  that commits nothing writes no byte, and the store stays readable by the
  release that wrote it. The first checkpoint that publishes (a commit
  followed by any checkpoint trigger, or an explicit `Database::checkpoint()`)
  writes the current format. No record is ever appended to a segment under
  a magic an older release also reads (`MDBWAL01`, `MDBWAL02`): the first
  append on such a segment rotates to a fresh `MDBWAL03`/`MDBWAL04`
  segment, which the older release refuses by magic before touching a
  byte; the rule lives in the append handle, so a follower promoted to the
  writer inherits it. The first commit
  is therefore the point of no return for older releases. A crash between
  that commit and its checkpoint reopens at the legacy snapshot plus the
  fenced tail and migrates at that open. A read-only open never migrates
  (ADR-0136).

- On a current store the step is a no-op; a second open of a migrated
  store performs no migration.
- Every subsystem's markers are validated **before any byte mutates** (the
  ADR-0114 ordering). A store written by a **newer** Relate is not a
  migration input: it hard-fails at open with the unsupported version in
  the error, before any WAL or snapshot byte changes.
- A corrupt or partial old store fails with its original `Error` variant
  and message, the legacy version named in place:
  `{original message} (store snapshot is at manifest version {v})` or
  `{original message} (store snapshot is at value_encoding {v})`; a JSON
  envelope that does not parse fails as
  `failed to parse graph JSON: {serde error} (store snapshot is at value_encoding {v})`.
  Current-format stores keep their errors verbatim and no `storage error:`
  prefix is doubled.
- A crash mid-migration leaves the old store intact (manifest-last
  tmp/rename publication, ADR-0089/ADR-0092); the next open re-migrates
  from scratch.
- `:memory:` never migrates; it has no durable state.
- A `.rl` bundle migrates the payload files inside the container
  (manifest, shards, WAL segments); the container format itself
  (`MDBCLB01`, superblock `VERSION` 1, ADR-0074) is frozen and bumps only
  for a true container layout change.
- The WAL has two readable segment magics. `MDBWAL01` is the default write
  magic; `MDBWAL02` heads segments created while the store holds an
  ontology (ADR-0120, implemented), so older binaries fail closed before
  they could misread an ontology record. Both magics are current content,
  not format ages: the WAL scanner and the native-ownership admission
  accept either, and migrate-on-open never rewrites WAL segments — a fresh
  segment takes the magic matching the store's current ontology state. A
  future `RedoOp` shape change bumps the magic again **and** ships a
  legacy decoder for the previous one; legacy-magic detection lives inside
  `Wal::open`, which already reads every segment's magic and forces a
  fresh current-magic segment even when the WAL tail is empty. Older
  binaries keep failing at an unknown magic before modifying data.

Migration is forward-only: once a store is migrated, older binaries reject
it at its version markers. The `MigrationReport` type is `pub(crate)` — a
plain value whose entries mean "subsystem X was at version N, now current",
empty when no migration happened; there is no user-facing migration API,
and no log or trace line is emitted on open because `relate-storage`
has no logging facility yet (its own ADR under AGENTS.md rule R6).

## Arrow values and WKB (ADR-0088)

These APIs live in `relate_arrow`; their errors are
`arrow::error::ArrowError`. `result_to_record_batch(&[String],
&[IndexMap<String, CypherValue>]) -> Result<RecordBatch, ArrowError>` and
`result_to_record_batches(&[String], &[IndexMap<String, CypherValue>],
max_rows_per_batch: usize) -> Result<Vec<RecordBatch>, ArrowError>` are in
`record_batch`. The latter shares one full-result-inferred schema across
chunks; `max_rows_per_batch = 0` uses chunks of one row, and empty input
returns one empty batch. `from_arrow::record_batch_to_rows(&RecordBatch) ->
Result<DecodedRows, ArrowError>` returns `(column_names,
Vec<IndexMap<String, CypherValue>>)` (`DecodedRows` is that public tuple
alias). A bad field, non-null cell, or unsupported physical type fails the
**whole** batch with field/row context; a null cell decodes as `Null`.

Arrow **field** metadata is exact (no prefix or shape inference):

| Physical field | Required marker | Decodes as |
| --- | --- | --- |
| Node `Struct` | `relate.value_type=node-v1` | Node with non-null Int64 `id`, `List<Utf8>` labels and typed-JSON properties |
| Relationship `Struct` | `relate.value_type=relationship-v1` | Relationship with non-null Int64 `id`, `start_node`, `end_node`, Utf8 `type` and typed-JSON properties |
| Vector `FixedSizeList<primitive>` | `relate.value_type=vector-v1:<KIND>` (`INTEGER8`, `INTEGER16`, `INTEGER32`, `INTEGER`, `FLOAT16`, `BFLOAT16`, `FLOAT32`, `FLOAT`) | Vector of the declared kind; the child dtype must be that kind's physical dtype (FLOAT16/BFLOAT16/FLOAT32 all `Float32`, so a FLOAT16 or BFLOAT16 vector round-trips as itself). A float coordinate must be exact in the kind, and an Int-family coordinate must survive its widening to the child exactly — an `i64` past 2^53 rounds in the float child, so it is refused with a typed error rather than silently narrowed. The legacy unkinded `vector-v1` is still read (never written): a float child stores under `DEFAULT_STORED_VECTOR_KIND` (FLOAT16 — each coordinate narrowed through `VectorCoordKind::coerce`, so `0.1` reads back `0.0999755859375`, and a non-finite or out-of-range coordinate is the typed error, never a clamp), while an integer child keeps its integer kind (an `Int` family is legal under every kind and exact) |
| Composite/mixed `Utf8` | `relate.encoding=typed-json-v1` | Recursively typed values, including maps, lists, graph values and paths |
| Spatial `Binary` | `ARROW:extension:name=geoarrow.wkb` and `relate.srid=<signed i32>` | 2D WKB Point/Geometry at the field's SRID |

Each non-null `typed-json-v1` cell is an **exact** `{"type":T,"value":V}`
object. Supported uppercase `T` values are `NULL`, `BOOLEAN`, `INTEGER`,
`FLOAT`, `STRING`, `LIST`, `MAP`, `NODE`, `RELATIONSHIP`, `PATH`, `DATE`,
`TIME`, `DATE_TIME`, `LOCAL_DATE_TIME`, `DURATION`, `POINT`, `GEOMETRY`, and
`VECTOR`. Lists/maps contain recursively typed envelopes; graph envelopes
require actual identities and typed properties; temporal/spatial/vector
payloads use validated persistence-tag JSON. Missing/extra fields and wrong
types error. The Arrow encoder obtains Point, Geometry and Vector tagged
payloads from the model's fallible persistence writer, keeping their valid
shapes identical; nested writer errors become `ArrowError` with column/row and
member paths. The Arrow envelope and graph properties still have their own
typed-member format. This is an Arrow-only format, not public wire JSON.

Unknown or conflicting markers and markers on the wrong physical type error,
even in empty batches. Legacy `relate.encoding=json` and `tagged` error
because their untyped graph-shaped contents are ambiguous: regenerate those
batches with the new writer. Unmarked `Struct` decodes recursively as Map,
unmarked `FixedSizeList` as List, and unmarked `Utf8` as the verbatim string;
none infer graph identity from shape. Bare Binary without the WKB extension
errors. Marked graph structs require all correctly typed children and valid
properties, never a fabricated ID; parent null rows stay Null.

Both writers use native `Time64(Nanosecond)` for a column of **only unzoned**
`Time` values. Any offset-bearing `Time`, even in an otherwise homogeneous
column, makes the entire column `TypedJson`: `Utf8` with
`relate.encoding=typed-json-v1`. Every non-null cell has its own `TIME`
envelope, including its optional offset; a mix of zoned and unzoned Times
round-trips without dropping either. Offset-bearing Times with a non-minute
offset still return `ArrowError` with column/row and nested value path from the
model writer, including in a later chunk.

For `DateTime`, native `Timestamp(Nanosecond, "[+-]HH:MM")` (UTC instant and one
column-wide fixed-offset timezone) is selected **only if every non-null,
present value in the full result** is within the native nanosecond range, has
the **same minute-aligned fixed offset**, and has **no timezone-name hint**.
Null/absent rows do not affect that choice. Different fixed offsets (including
`+02:30` and `-05:00`) or **any** `Some(timezone_name)`, even in one row,
select the `typed-json-v1` `Utf8` column instead. Its per-cell `DATE_TIME`
envelopes preserve each row's fixed offset, local time, UTC instant and optional
name. The choice is made over the whole result before single-batch or chunked
writing, so chunks share a schema; it is never inferred from the first row or
chunk alone. A non-minute DateTime offset returns `ArrowError` with column/row
and nested value path **even if** differing offsets or a name already forced
the typed-JSON fallback: fallback is not an offset validation bypass (ADR-0088).

Both writers also infer native `Timestamp(Nanosecond)` for representable
`LocalDateTime` (no timezone) and native `Interval(MonthDayNano)` for
representable `Duration`. Nanosecond timestamps must fit `i64`; duration
months and days must each fit `i32`, and
`seconds × 1,000,000,000 + nanoseconds` must fit `i64` using checked
arithmetic. Ordinary out-of-range values cause the **column** to infer
lossless `typed-json-v1` `Utf8` instead of substituting epoch zero or
saturating the interval. If an invalid/forced native writer plan still reaches
conversion, the writer returns `ArrowError` with column/row context; it does
not fabricate a timestamp or interval. The chunked writer uses the same
full-result inference and schema for every batch.

On Arrow timestamp **read**, timezone metadata accepts `Z`, case-insensitive
`UTC`, or a fixed offset with exact ASCII `[+-]HH:MM` syntax, minute `00..59`
and hours representable by `chrono::FixedOffset`. A leading `+`/`-` with
malformed or out-of-range digits (for example `+00:60` or `-12:99`) returns
`ArrowError`, even for an empty/all-null batch; it is not treated as a named
timezone. Nonnumeric named zones retain the UTC instant and zone name for
display without timezone-database resolution. The Arrow reader delegates
signed offset parsing to the same public model `parse_numeric_offset` helper;
it handles `Z`/`UTC` and unsigned named-zone dispatch separately, mapping a
signed candidate's `None` to `ArrowError` during schema validation.

Both writers preflight the **whole-result** child-element budget for each
native FixedSizeList Vector column and the SRIDs for each native spatial
column before chunking. They do not preflight every Vector's validity over
the whole result: direct Vector dimensions, lengths, coordinate types/ranges,
and narrowing are checked while building each Vector array (or while encoding
typed JSON for composite columns). Invalid values return `ArrowError`.
Float32 coordinates must round-trip exactly through `f64 → f32 → f64`
(including signed zero); non-finite coordinates error. Before building a
FixedSizeList vector column, checked `dimension × full_result_row_count`
must be **≤ 16,777,216 child elements**, including placeholders for null or
absent rows; overflow/above-limit errors identify the column and counts.
Across all non-null Point/Geometry values in a spatial column, mixed SRIDs
error with column and conflicting SRIDs, including when they cross chunk
boundaries. A native spatial `Binary`/WKB column requires one consistent SRID
from its non-null values; the writer always emits `relate.srid` on its
field, and a spatial build plan without an SRID returns `ArrowError` rather
than emitting unmarked WKB. Point/Geometry coordinates encoded in
`typed-json-v1` (including values nested in lists, maps or graph properties)
must be finite (including a Point's `z`); non-finite coordinates error rather
than being serialized as null. For native 2D spatial `Binary` columns, the
same full-result preflight also rejects non-finite `x`/`y` in Points and every
Geometry coordinate, recursively through Multi* and GeometryCollection
members. `ArrowError` identifies the column, row, member/coordinate path and
axis before either writer emits a batch, even if the bad row is in a later
chunk.

A column containing **any 3D Point** (`z: Some(_)`) instead uses `Utf8` with
`relate.encoding=typed-json-v1` for every row. Its per-cell `POINT`
envelopes retain `x`, `y`, `z` and SRID, including when 3D Points mix with 2D
Points or Geometry (and across chunks). Other spatial cells retain their own
SRIDs too: native WKB's single field SRID and nested-member SRID/depth checks
do not apply to a typed-JSON column. Columns containing only 2D Points and
Geometry stay native `Binary` WKB with the field SRID and the preflight above.

Arrow WKB has **one external SRID per field**, not an SRID in each WKB geometry
or collection member. Before encoding, both batch writers preflight the full
result: every `GeometryCollection` descendant must match its immediate parent
**and** the field SRID at any nesting depth. A mismatch returns `ArrowError`
with the column, row, conflicting SRIDs and nested member index path (for
example `column 'location' row 3 collection member [1][0]`), including when
that row would be in a later chunk. Uniform-SRID nested collections round-trip
their child SRIDs and coordinates because the reader applies the field SRID to
each decoded member. This is an Arrow WKB writer restriction: model persistence
JSON can preserve different nested SRIDs.

The same full-result spatial preflight bounds **WKB header nesting** before
SRID traversal or encoding. The top-level geometry header is level 1; each
nested header adds one level, including the implicit member headers of
`MultiPoint`, `MultiLineString` and `MultiPolygon`. Level 64 is accepted and
round-trips; level 65 returns `ArrowError` with column, row, WKB depth and
nested member index path before either writer emits any batches (also for a
later chunk). The native WKB writer preflight and reader share the single
Arrow-internal `geo_encoding::MAX_GEOMETRY_DEPTH = 64` bound; this is not a
public constant or a new WKB format. See the
[`result_to_record_batch` doctest](../../../surfaces/relate-arrow/src/record_batch.rs).

There is no partial batch result on error: `result_to_record_batches` returns one
`Err` without exposing earlier batches even when a later chunk contains an
invalid Vector (`Result<Vec<RecordBatch>, ArrowError>`). The
[`record_batch_to_rows` Rust doctest](../../../surfaces/relate-arrow/src/from_arrow.rs)
is covered by CI's `cargo test` run for `relate-arrow`; it writes and reads a
marked Arrow batch, checks that invalid legacy encoding metadata returns an
error, and exercises lossless spatial/numeric fallbacks and invalid external
WKB.

`geo_encoding::wkb_to_cypher_value(&[u8], srid: i32) ->
Result<CypherValue, ArrowError>` reads one complete **2D** WKB value;
`geo_encoding::wkb_array_to_geometries(&dyn arrow_array::Array, srid: i32)
-> Result<Vec<CypherValue>, ArrowError>` accepts only `BinaryArray` and
preserves null cells. WKB carries no SRID per cell; the caller supplies it
(or the Arrow field provides `relate.srid`). These standalone WKB decoding
helpers do not validate that out-of-band SRID against an original collection's
members. The standalone raw WKB **encoding** helpers (`point_to_wkb`,
`geometry_to_wkb`, `cypher_value_to_wkb`, `geometries_to_wkb_array`) write 2D
little-endian bytes without the batch writer's full-result SRID/depth/finite
preflight: a Point's `z` is omitted, and no per-value SRID is recorded. Use a
batch writer for lossless 3D Point column selection and checked native WKB.
Standalone and Arrow-field WKB decoders return a 2D Point with `z: None`.
Readers accept byte-order marker `0` (big-endian) or `1` (little-endian) on
**every** top-level/nested header. Supported shapes: Point, LineString,
Polygon, MultiPoint, MultiLineString, MultiPolygon and GeometryCollection;
a Point child of GeometryCollection cannot be represented as a GeometryValue
and errors. Wrong array types, malformed/truncated counts or nested types,
trailing bytes, nesting deeper than 64 geometry levels, and non-finite `x`/`y`
at any depth return `ArrowError`, not Null. External WKB with NaN/Infinity
(including NaN-sentinel Point EMPTY) is rejected; array decoding adds the row
index to the coordinate/member error. See the
[runnable Arrow and WKB examples](examples/decoder_formats.md).

### Full-column Arrow type inference (`relate_arrow::schema`)

`infer_column_type(col_name: &str, rows: &[IndexMap<String, CypherValue>])
-> ColType` classifies every row of the named column, treating absent cells as
`Null`. The public `ColType` enum represents native kinds (`Bool`, `Int`,
`Float`, `Str`, `Date`, `Time`, `DateTime`, `LocalDateTime`, `Duration`,
`Spatial`, `Vector { coord, dim }`, `Node`, `Relationship`), `Null`, and the
single fallback `TypedJson`. The older `infer_type`/`infer_schema` helpers infer
from one value or sample row and cannot make full-column merge decisions;
the batch writers use full-column inference.

`ColType::TypedJson` covers homogeneous `List`, `Map`, or `Path` columns;
incompatible kinds (including vectors with different dimensions or coordinate
kinds); offset-bearing `Time` (even alone); heterogeneous fixed-offset or
named-zone `DateTime`; and `DateTime`/`LocalDateTime` or `Duration` values outside
their native nanosecond timestamp/interval ranges. A 3D Point, alone or mixed
with 2D Point/Geometry, makes the whole column `TypedJson`, preserving `z` and
per-cell SRIDs; only 2D-only spatial columns remain native WKB. An `Int`/`Float`
mix with any integer not exactly representable as `f64` (for example
`2^53 + 1 = 9_007_199_254_740_993` or `i64::MAX`) also takes the fallback,
preserving separate `INTEGER`/`FLOAT` values. A non-minute DateTime also
classifies as `TypedJson`, but errors when its cell is encoded. It is
**absorbing**: once a column reaches `TypedJson`, later values of any kind,
including `Null`, cannot restore a native kind. Otherwise `Null` is the merge
identity, a column of only null/absent cells stays `Null`, matching vector
kinds/shapes remain native, an all-`Int` column stays `Int64`, and `Int` plus `Float` promotes
to native `Float64` only if **every** integer in the column is exactly
representable as `f64` (including `i64::MIN`). Native
`DateTime`, `LocalDateTime`, and `Duration` still use the checked conversions
and limits above; only a homogeneous unnamed, minute-aligned, native-range
DateTime column stays native.

**Migration:** The public `ColType::Json` and `ColType::Mixed` variants have
been replaced by `ColType::TypedJson`. Update exhaustive matches on either
old variant to match the single new variant. This changes the inferred enum
kind, not the Arrow field format: every such fallback still writes `Utf8` with
the exact `relate.encoding=typed-json-v1` field metadata and the same
typed envelopes described above. Writer validation/errors, reader errors, and
legacy `json`/`tagged` rejection remain as specified above. The
[`infer_column_type` doctest](../../../surfaces/relate-arrow/src/schema.rs)
checks both a Map and an incompatible `Int`/`Str` column in CI.

## Errors

- `Syntax` — parser
- `Syntax("42I11: '' is not a valid token name. Token names cannot be empty or contain any null-bytes.")` — a label, relationship type or property key that is empty or contains a null byte (ADR-1027). Written in the query text (a label, type or property key in `CREATE`, `MERGE`, `MATCH`, `SET`, `REMOVE`, `WHERE`, `RETURN`, `ORDER BY`, a label expression, a map-projection selector or an index or constraint definition) it is refused at parse, at the name's position, with the `42I11:` status leading the message (the same text everywhere); as a key of a map that reaches a write as a value (`SET n += $m`, `SET n = $m`, `CREATE (n $m)`, `MERGE (n $m)`) it is refused by the property-admission walk with the same message. The dynamic positions (`SET n:$($l)`, `SET n[$k] = 1`) keep their own 42I11 text. A name that makes no token stays accepted: a map-literal key (`{``: 1}`), a variable or alias, a dynamic read (`n[$k]`) and `keys()`. Opening a store, replaying the WAL and loading a checkpoint never refuse a token already stored, so a store written before the rule opens and reads. **Breaking change:** a statement or dump that named an empty token ran before and now fails.
- `Syntax("UndefinedVariable: variable '<name>' not defined")` — a variable with no binding in the evaluated row, raised for the expressions the plan-time binding walks cannot see (a `SHOW … WHERE` predicate lowered at run time, ADR-0335); an unbound variable never evaluates to `null`.
- `ArgumentValue { kind: NumberOutOfRange, detail: "Precision argument to 'round()' cannot be negative", fault: None }` — `round()`'s precision is bounded to the int32 range `0..=2147483647` (ADR-0336): above `i32::MAX` the detail is `Invalid input for precision value in function 'round()': Expected an integer between -2147483648 and 2147483647, but got: <n>`, and a precision at or above the value's own decimal scale returns the value unchanged. Both rejections carry the run-time `ArgumentError` class (ADR-0565).
- `Semantic` — unknown variable, type mismatch
- `Located { error, span, position }` (ADR-0800, ADR-0824) — an error with the byte-range `Span` (`relate_model::Span`, statement-relative) it was raised at. `Display` and every classification (`kind`, Neo4j code, GQLSTATUS, binding metadata) are the inner error's; the span is data only, and a renderer turns it into the `(line, column (offset))` text. `Error::at(span)` attaches one (the first span raised wins), `Error::at_option(span)` attaches `Some(span)` and leaves `None` unlocated (e.g. `err.at_option(clause.span())`), `Error::span()` reads it, `Error::unlocated()` returns the inner error — a caller that matches exhaustively reads through it. `Span::line_col(source)` derives the 1-based line and character column, `None` when the span does not fit the text. The front end's semantic rules raise it (ADR-0867): the static expression checks, the pattern and match-shape rules, the write-clause rules, the projection, ordering and aggregation rules, scope, `CALL` and `UNION` structure and the `SHOW` rules, each spanning the narrowest node at fault. A span's start is its node's anchor, where the reference engine reports it (the operator token of an infix, postfix or property expression). A parse error is located too: `relate_parser::ParseError::span` is the offending token's byte range (the empty range just past the last token at end of input), and the front end attaches it with `Error::at_option`. In the planner, `WriteBeforeCallInTransactions` (42I25) carries the offending write clause's lowered `SourceSpan` (ADR-0921); other rules enforced below the front end (planner, executor), and rules for which the reference prints no position, stay unlocated; `relate/relate-front/src/unlocated_raise_sites.txt` and `relate/relate/tests/integration/semantic_positions.rs` list them. A caller that matches `Error` variants directly reads `Error::unlocated()` first. `Connection`'s statement entry points (`query`, `query_with_params`, the cancellable, streamed and staged variants, `classify`, `explain_plan`) resolve the position once, on the way out, from the statement they were given: `Error::position()` returns the `Position { line, column, offset, source_line }` (1-based line and character column, the byte offset of the span start, the text of that line), `None` for an unlocated error or a span that does not fit the text. `Error::resolve_position(statement)` is the idempotent resolver those entry points call; `Error::resolve_position_in_place(&mut self, statement)` is the same resolver on a borrowed error (an already resolved position and an unlocated error are left untouched, and a span that does not fit the text leaves the position `None`). `relate::position_suffix(&Position)` renders the Neo4j `(line L, column C (offset: O))` text and `relate::position_echo(&Position)` the sanitized, windowed source line and caret column; `relate::client_message` appends the suffix for the remote surfaces (on the headline line of a multi-line text, before a parse error's source echo).
- `Semantic("LOAD CSV invalid configuration")` — at database open for an invalid/missing CSV root, or an out-of-range byte limit passed to `CsvPolicy::new` directly; does not include the path or OS error. An out-of-range `OpenOptions.load_csv_max_bytes` and a bad `RELATE_LOAD_CSV_MAX_BYTES` value instead fail the open through the shared enforcer, naming their source: `Semantic("invalid load_csv_max_bytes: must be between 1 and 67108864 bytes (64 MiB)")` / `Semantic("invalid RELATE_LOAD_CSV_MAX_BYTES: …")`.
- `Execution("LOAD CSV file unavailable: local files are not enabled; set a directory with --load-csv-dir DIR or RELATE_LOAD_CSV_DIR")` — a local source while no CSV root is configured (`OpenOptions.load_csv_dir` unset and `RELATE_LOAD_CSV_DIR` absent); no path or OS text. `Execution("LOAD CSV file unavailable")` — local file unavailable, outside the root, non-regular, malformed source, or I/O failure; `Execution("LOAD CSV file exceeds byte limit: the per-file cap is <cap>; split the file, raise it with --load-csv-max-bytes or RELATE_LOAD_CSV_MAX_BYTES (up to 64 MiB), or build a new store with relate import")` — source exceeds the configured per-file byte cap; `<cap>` is the resolved cap, exact (the default renders `8 MiB (8388608 bytes)`). Neither error reveals the source path or OS error.
- `Execution("LOAD CSV remote sources are not enabled")` — an `http`/`https` source while `load_csv_remote` is `None`. `Execution("LOAD CSV remote URL must not carry credentials")` — user info in the URL — and `Execution("LOAD CSV remote URL is not valid")` — an ASCII control character or a space in it; both are refused before any request, so a fetcher never receives either. From the host's fetcher, one generic message per `RemoteFailure`: `"LOAD CSV remote source returned HTTP <status>"`, `"LOAD CSV remote source timed out"`, `"LOAD CSV remote redirect refused"`, `"LOAD CSV remote source unreachable"`; an over-limit body is the existing extended `"LOAD CSV file exceeds byte limit: …"`; a body that is not valid UTF-8 is not an error — each malformed byte sequence reads as U+FFFD, as for a local file. None names the URL, host, or any transport text.
- `Execution("node ID exhausted")` / `Execution("relationship ID exhausted")` — creation cannot reserve another supported ID; direct `Graph` and query writes leave no failed-create redo.
- `Execution("write timestamp exhausted")` — a direct graph write cannot start at the timestamp sentinel; graph write state, statistics and redo are unchanged.
- `Execution("NestedEvaluationBudgetExceeded: nested evaluation exceeds 1000000 passes per statement; nested subqueries compound per level (security budget).")` — a top-level statement's nested evaluation (nested `CALL` bodies, `EXISTS`/`COUNT`/`COLLECT` subqueries, taken conditional branches, `FOREACH` clause lists, NEXT-stage chains) would exceed the 1 000 000-pass budget ([Nested evaluation budget](#nested-evaluation-budget-adr-0395), ADR-0395).
- `Storage("store is damaged: manifest.json is missing but snapshot object <path> exists; …")` — at `Database::open` / `open_with`, in every open mode (writable, read-only, follow), when a directory store holds generated Parquet parts under `nodes/` or `relationships/`, an ontology document under `ontology/`, or a legacy monolith, but no `manifest.json`. The open fails closed instead of reading the store as empty, so no later writable open's orphan sweep can delete the parts. The message names the recovery: restore `manifest.json` from a backup, or, after checking `wal/` holds nothing needed, remove the stray files. A directory with none of those objects still opens as a fresh store; a healthy open pays no extra read (ADR-0890).
- `Storage("schema mirror .relate/schema/<entry> is not part of this store's schema mirror; delete the .relate/schema/ directory and reopen: …")` — at `Database::open` / `open_with`, in every open mode, when the `.relate/schema/` text mirror holds an entry outside its contract files (ADR-0481). The one exemption is the store's own crash-window temporary — a contract file's path followed by `.tmp-` and 32 lowercase hex characters, left as a regular file by a process killed between an atomic write and its rename (a directory or symlink of that name is still drift; a contract file missing only because its own temporary is in flight is not drift either): every open mode ignores it and opens the last committed state, a writable open removes it best effort once its destination exists (a temporary whose destination is still missing stays until the next checkpoint regenerates the file; a failed removal never fails the open; on a single-file `.rl` store a removal whose publication fails fences that handle against later writes, like any failed bundle publication, until it is reopened), and a read-only or follow open never writes (ADR-0933). Any other unknown entry, look-alike names included, is still drift. A single-file `.rl` store holds the mirror inside the bundle.
- `Storage("cannot inspect store evidence <path>: <os error>")` — at `Database::open` / `open_with`, when a root-layout evidence object a directory open probes to classify the store (`graph.json`, `graph.rkyv`, `graph.vortex.json`, the Parquet `nodes/`, `relationships/` directories or their retired monoliths) exists but cannot be inspected (permissions, an I/O fault). The open fails naming the path instead of reading the directory as holding no classic store. A genuinely missing object, or any path under a single-file `.rl` store, still means no evidence.
- `Storage` — WAL redo with `commit_ts == u64::MAX` is unsupported and fails before graph mutation.
- `Storage("parquet snapshot codec is not compiled into this build (enable the \"parquet\" feature)")` — at `Database::open` / `open_with` in a build without the `parquet` feature, when the store resolves to Parquet or Parquet is requested ([Cargo features](#cargo-features), ADR-0105).
- `Storage` — a replicated or directly appended WAL record with a negative or `i64::MAX` node/relationship ID in any redo operation, relationship endpoint, or pull-identity `local_id` is rejected before writing any part of the record. WAL recovery, selected or legacy Parquet snapshot pull-map reads, and JSON `graph.json` `pull_identity` reads apply the same local ID bounds; source names, remote IDs, labels, property keys and values are not local IDs.
- `Type` — value type mismatch. The typed variants `ParameterMissing`, `DatabaseNotFound`, `Arithmetic(ArithmeticFailure)` and `Cancelled` are specified in [Typed error variants](errors.md) (ADR-0307, ADR-0308).
- `Conflict` — optimistic write-write conflict at WAL append, or a commit-time uniqueness admission conflict when a slot would introduce a `unique`/`key` constrained tuple already held by another live entity (`Display` is `write-write conflict`). Retry in the client (ADR-0017); a retried uniqueness-admission statement sees the winner and reports the precise `ConstraintValidationFailed` violation (ADR-0439).
- `Capacity { used, limit, kind }` (`CapacityKind::Graph { requested }`) — a growing write would exceed the live graph + index cap (ADR-0042; `kind: CapacityKind::Graph`, `Display` is `capacity exceeded: used={used} limit={limit} requested={requested} (raise --logical-graph-size-limit)` — `used` the store's charge the write was checked at, `requested` the refused write's bytes, ADR-0817), or one expression-built value, or one result cell's expanded size (shared payloads counted per reference, ADR-0691), would exceed the per-allocation cap (ADR-0463; `kind: CapacityKind::Expression`, `Display` is the plain-language line naming the attempt, the safety intent, and `--expression-memory-limit`), or a write would cross the sealed adjacency tier's structural bounds (ADR-0599; `kind: CapacityKind::AdjacencyTypes` when one node would hold more than 65,535 distinct relationship types in a single direction — the span length's `u16` — and `kind: CapacityKind::SealedArena` when one direction's folded hop streams would cross the arena's 4 GiB offset bound, `used` being that arena's bytes plus the batch's growth, never the store's whole charge, so a delete is never refused for a bound it shrinks toward). `kind: CapacityKind::FulltextPositions` is a fulltext field whose token positions would pass `u32::MAX` (ADR-0805; `used` the position the analysis stopped at, `limit` `u32::MAX`; `Display` names the structural bound and advises splitting the text across properties) — previously a panic during the index build. The adjacency refusals are counted per group commit and fire with no size limit configured, before the redo is logged; `Display` names the bound and the one action. Shrinks and reads still succeed. The engine does not retry.
- `CodecUnresolved(CodecResolveError)` — the folder codec a store names could not be resolved at open: no provider, an unknown name, a supplied or provider-answered codec of another name, a sidecar recording another codec than `relate.yaml` declares, or a codec outside the store's pin. `Display` is the `CodecResolveError`'s message, naming the codec; raised before any lease, so the folder is untouched ([Folder codecs](#folder-codecs-adr-0834)).
- `Locked(String)` — nonblocking OS lock contention on a Native database root's `.relate.lock` or `.relate.writer`, its WAL directory's matching files (including an external `wal_dir`), or the `.rl` host file, whether the other independent opener is in this process or another. Writable opens share the identity marker and exclusively lock `.relate.writer` (ADR-0136). Read-only opens of a Native directory take only the shared identity lock and so run beside the writer; a read-only open of a `.rl` host takes a shared lock, which a live writer's exclusive lock refuses with `Locked` — a bundle admits one process at a time, a reader included, until the writer closes. Reset still takes an exclusive lock on `.relate.lock`. `Display` is `storage locked: {0}` (the contained path). `Database::open`/`open_with` fails before bundle initialization or WAL replay. Root is acquired before WAL; if they are the same directory, the lease is reused. Failed opens release acquired leases; stable Native `.relate.lock` files remain on disk after close. A `Connection` keeps the shared database alive after its `Database` handle is dropped; `StoreTarget`/VFS handles, checkpoints, timer work, and final-drop persistence retain ownership too. The locks release after the last live owner and its final persistence complete, or on process exit/crash. `:memory:` does not lock. The markers are `.relate.lock`/`.relate.writer` with `RELATE-LOCK-v1 root|wal` role bytes (ADR-0738); a writable open adopts a legacy store's `.cypherlite.*` markers in place first — one rename per file under the writer lease, a legacy-typed role retyped, both spellings present refused with the hand repair, a crash inside the window resumed at the next writable open, and a live pre-rename writer's lease failing the adoption with `Error::Locked` before anything is renamed. Concurrent writable first opens of one un-adopted store serialize through the adoption's guard: a raced or vanished legacy lease re-probes instead of failing on the file the winner renamed away, so the loser either finds the adoption finished and proceeds to the single-writer lease, fails `Locked` naming the store directory after bounded attempts, or — when the winner's adoption stalls past the whole budget and the loser's final probe straddles its rename — fails with the remembered repair refusal, which the next open clears. Read-only opens never adopt: legacy marker presence refuses closed naming the one writable open that adopts it. Permission failures, invalid paths, unsupported lock operations, corruption and unrelated I/O errors are `Io`/`Storage`, not `Locked` (ADR-0097). See the [runnable exclusive-open example](examples/storage_lock.md).
- `Storage` — WAL / snapshot VFS (ADR-0072), including malformed tagged values,
  valid but unsupported stored Geometry (with entity ID and property path), or
  unsupported JSON snapshot `value_encoding` during `Database::open`; also
  an unsupported version marker, validated before WAL recovery
  (ADR-0114): `unsupported snapshot version {v}` (Parquet `format_version`
  outside the readable range, 1 to 10; the message names that range, and for a
  version above it says the store was written by a newer release), `unsupported graph value encoding: {v}` (JSON
  `value_encoding` not absent, 2 or 3) and `read-only snapshot not
  supported` (JSON `read_only` true), each leaving every WAL segment
  unchanged; `invalid WAL magic: {path}` (a WAL segment whose magic is
  neither `MDBWAL01` nor `MDBWAL02`) and `unsupported .rl bundle version
  {v}` (a bundle superblock
  `VERSION` other than 1) likewise fail the open before any byte mutates;
  also, when a supported-older store proves corrupt or partial during the
  legacy-reader load, the original error keeps its variant with the version
  named in place — `{original message} (store snapshot is at manifest
  version {v})`, `{original message} (store snapshot is at value_encoding
  {v})`, or `failed to parse graph JSON: {serde error} (store snapshot is
  at value_encoding {v})` for an unparseable JSON envelope — with no
  doubled `storage error:` prefix; the old store is left intact and the
  next open re-migrates (ADR-0127); also
  unrepresentable core temporals on JSON `Database::checkpoint`, with entity ID
  and full property path before serialization (ADR-0087). A Native database or
  `.rl` bundle under an existing Native root's `.relate.lock` is refused even after
  that root closes. An existing external WAL directory containing a nested
  Native `.relate.lock` or `.rl` bundle cannot be attached; reset refuses such
  identities in either the root or disjoint WAL tree before staging or deleting
  anything (ADR-0097).
- `Io` — local filesystem
- `Internal` — engine-internal failure that is not the query's fault: the
  connection's query worker could not be spawned, or the worker panicked
  and the panic was returned as a typed error (ADR-0259). Always recoverable by
  the caller; never an abort. The same worker stays parked for the next
  statement.

Thread safety: `Database` is `Send + Sync`. Do not share a `Connection` across threads.

New Native database directories (including WAL and shard directories) are
created with Unix mode `0700` (also new parent components); new Native files
(including `.relate.lock`, WAL, snapshot, and temporary files) and `.rl` host files
use `0600` even with a permissive umask. A more restrictive umask can remove
permissions and make open fail. Existing paths retain their modes; opening does
not chmod or migrate them. The bundle contains its virtual WAL, snapshots and
catalog in **one host file**, without a `.rl.lock` or other sidecar. Relative,
absolute, `file://`, symlink and bundle hard-link aliases resolve to the same
ownership identity; a symlink in a Native `.relate.lock` final component is refused.
Windows inherits host ACLs rather than promising Unix modes (ADR-0097).
Locks coordinate cooperating processes on supported local filesystems; they
are not filesystem permissions or a guarantee on a network filesystem without
enforced advisory locking. An incomplete reset of a separate WAL may retain
private tombstones and a `.reset-incomplete` root marker. Opening that root
fails with `Storage` until its old WAL is recovered; the reset error lists
recovery paths.

`relate_storage::reset_uri(uri, wal_override)` uses the same exclusive
root/WAL ownership as open. For a directory it stages separate WAL data first,
then the root, before deleting only the private tombstones. Failed staging
restores both names without replacing new occupants or returns an error naming
retained recovery paths. A `.rl` reset unlinks its locked host file without
creating a sidecar; a live independent owner yields `Locked`. A database URI
whose final component is a symlink or Windows reparse-point alias is refused
with `Storage` before taking a lease, including a dangling alias or a `.rl`
alias to an unrelated file. Reset rechecks that the requested path still names
the leased physical target before staging or unlinking it. Ordinary open still
supports aliases. Before modifying the filesystem, reset refuses root/WAL trees
that contain the root, equal it, or sit inside it except for the direct,
physically contained `<root>/wal` directory (`Storage`, not `Locked`). A default
`<root>/wal` symlink to a disjoint external directory and disjoint explicit WAL
overrides remain supported.

`relate_storage::adopt_native_default_wal(root: &Path) -> Result<()>`
is an **offline, operator-asserted** migration for a pre-ADR-0097 Native
directory whose physical direct `wal/` has no typed role. Close both possible
owners first and independently verify the WAL belongs to this root: segment
magic cannot distinguish a direct WAL from a closed independent segment-only
root opened with root == WAL. The root must have a typed root marker or a
direct regular `manifest.json`/`graph.json`; the direct non-symlink WAL must
contain a correctly named segment with a readable WAL magic (`MDBWAL01` or
`MDBWAL02`) and no root-specific
evidence. Existing `.relate.lock` must be missing, empty or already correctly typed;
other nested identities, a reset-incomplete marker, or wrong role return
`Storage` without adopting. A live lease returns `Locked`. The helper
first adopts a store still carrying the legacy `.cypherlite.*` marker
spelling (ADR-0738) — per file, one rename under the writer lease with
the typed roles retyped — so its own marker creation can never plant the
adopted spelling beside a legacy one. It then
preflights both trees before creating missing `.relate.lock` files; with root then WAL
leases held it rechecks physical identities, roles and nested owners, writes
the WAL then root roles in place, and syncs each role and its containing
directory on Unix. No WAL, manifest or snapshot data is moved, deleted or
replayed. It is idempotent for already adopted directories. Failed sync returns
`Io`; inspect roles before retrying. Normal open/reset **never** infer an
untyped direct WAL's ownership and fail closed before touching its contents.
See the [runnable offline adoption example](examples/adopt_legacy_wal.md)
(ADR-0088).
Persistent opens resolve physical ancestors (including symlink aliases) and
reject nested Native roots and `.rl` bundles beneath an existing Native root,
even when its lease is not held. A bundle hard link physically under the root
is nested; a symlink inside the root pointing outside is an alias to the
external file, and reset unlinks only the alias. Native reset scans the physical
root subtree and any disjoint external WAL subtree without following directory
symlinks or Windows reparse points; attaching an existing external WAL also
scans it before creating its lock and again under its lease. These scans
refuse pre-existing nested `.relate.lock` markers or regular `.rl` bundles,
including independently owned live databases (`Storage`, no tombstones or
content changes). Files with bundle magic are also protected when reached via
an external `.rl` alias to a differently named host file under the root; a
`.rl` symlink within the root to an internal target is rejected. The root and
its directly contained owned `wal/.relate.lock` are excluded (a markerless parent
does not presume it owns a `wal/.relate.lock`). Only the disjoint WAL's own verified
`.relate.lock` is exempt in that tree, never a child's marker. The scans match
both marker spellings case-insensitively, and the ancestor checks probe both —
a child or ancestor store not opened since the rename still carries its
markers at the legacy spelling and must stay visible (ADR-0738). Native reset
adopts a store still carrying the legacy marker spelling before it reads or
creates any marker, for the same reason. Ancestor checks take
O(path depth); first open of a markerless existing Native directory, external
WAL attachment, and Native reset additionally scan O(entries) in the inspected
trees. The WAL directory is also scanned on persistent Native open, before and
after taking its lease; this is startup I/O, not query-time work.

## Persistent-input and replacement boundaries (ADR-0098, ADR-0086)

Invalid WAL framing, bundle pages and Parquet metadata/pages fail open/replay
with `Storage`; value conversion can also propagate its typed decode error
(for example `Type` for malformed temporal data). Genuine VFS/OS read errors
propagate as `Io` (some snapshot object reads wrap an underlying I/O error as
`Storage`). A missing snapshot manifest means an empty snapshot, but
an unreadable or invalid *existing* manifest is an error, not an empty graph.
An incompatible legacy file is not silently repaired or discarded.

`Wal::preflight_record(lsn, commit_ts, ops) -> Result<WalPreflight>` validates
and encodes the exact candidate once without writing. The opaque proof owns
the encoded payload and records the prospective LSN and timestamp;
`Wal::append_preflighted(proof) -> Result<AppendCommitStats>` checks that the
proof still names the next record and writes its owned bytes as the frame
without re-encoding or re-checking them. `Wal::append_record` is the direct
one-call form (preflight, then append). A caller that already holds the ops'
one encoding uses
`EncodedOps::encode(ops, &mut WorkspaceCharge, cap) -> Result<EncodedOps>` —
`cap` is the store's resolved per-record payload cap (ADR-0650; an ad-hoc
encoding passes `Error::WAL_PAYLOAD_CAP_BYTES`, and `Wal::payload_cap()`
reads the handle's own resolved value)
(bounded by the per-record cap measured on the record with maximum-width
header fields, refusing with the same `Error::Capacity` as a direct append;
`reservation_bytes()` is the buffer's resident size, its capacity). The
workspace charge is extended before each growth of the buffer (doubling from
1 KiB, clamped to the cap, old and new buffer both charged during the copy),
so a refused charge aborts the encoding with the workspace's typed error
before the bytes are allocated; on success the charge equals the buffer's
capacity on top of what it held, and the caller holds it for the encoding's
life (a no-op with no workspace ledger installed) and
`Wal::preflight_encoded(lsn, commit_ts, encoded)`, which checks the
prospective LSN and timestamp, stamps the header into the buffer in place and
encodes nothing. `EncodedOps::encode` runs the ID and ontology-envelope
validation (`Wal::validate_redo_ids`) and records the ontology-op fact, so
invalid ops are refused with `Storage` before any encoding exists and no typed
ops accompany the proof (ADR-0558). Both append forms return the assigned
LSN and encode/write timing on success; `sync()` is required for a separate
durability barrier. A physical append, sync or rotation error poisons that
`Wal` handle: append, sync, rotate and recycle then return `Storage` with
`uncertain WAL outcome` until reopened. Deterministic preflight errors leave
it usable. See the runnable `Wal::preflight_record` doctest.

On open, only a highest segment that is empty (a segment created but stopped
before its header was written) or holds 1–7 bytes exactly matching a prefix
of `MDBWAL01` can have its header atomically completed, and only after all
predecessors have been fully verified. The repaired header always becomes
`MDBWAL01`: such a segment holds no frames, and ontology ops are never
appended to it (ADR-0120 §4). Sole (empty or short), closed, mismatching and
CRC-invalid predecessor cases fail without this repair.

| Format / operation | Enforced boundary |
| --- | --- |
| WAL append, open/replay and `records_after` | A record has an 8-byte CRC/length header and a JSON payload of **1..=4,294,967,295 bytes** at open/replay (the frame's 32-bit length field; a zero length is refused). The append side enforces the per-commit payload cap, which defaults to **256 MiB (268,435,456 bytes, `Error::WAL_PAYLOAD_CAP_BYTES`)** and is set at open by `OpenOptions::wal_payload_limit` / `RELATE_WAL_PAYLOAD_LIMIT` (ADR-0650; a value above the 32-bit bound is refused at open). Replay is never bounded by the open's cap, so a record written under a larger cap still replays. `Wal::validate_redo_ids(ops) -> Result<()>` checks all persisted node/relationship IDs and endpoints and pull-identity local IDs in `0..i64::MAX`. `Wal::preflight_record(lsn, commit_ts, ops)` validates and encodes the exact serde JSON once into an owned, bounded payload (the commit path encodes once at admission via `EncodedOps` and `Wal::preflight_encoded` only stamps the header, ADR-0558); `append_preflighted` writes those bytes as the frame without re-encoding them, and `append_record` preflights **before** writing its single bounded frame. A group holds each proof's encoded payload until its append consumes it, so pre-append encoded-payload memory scales with the eligible group (each payload stays within the resolved per-commit cap, 256 MiB by default). Preflighting adds serialization CPU and WAL serialization time before the first frame (ADR-0094); benchmark group throughput, mutex wait, p99 and memory in the ADR-0070 baseline environment before accepting a new loadtest envelope. See the runnable Rust doc example on `Wal::validate_redo_ids`. Oversized appends fail with the capacity refusal `Error::Capacity { kind: CapacityKind::WalPayload, .. }` (ADR-0492, reclassified ADR-0494) before writing a frame or publishing its LSN; zero or oversized lengths, invalid or truncated magic, and interior CRC or decode failures fail recovery. Exact EOF at a record boundary is valid. Any segment may end with a torn tail: a short final header (1 to 7 bytes) or an in-range header whose physically incomplete payload ends at EOF. The active segment's final complete frame may also fail its CRC (a relaxed append). A complete frame whose CRC matches but whose payload does not decode fails WAL open, replay and `records_after` with `Error::Storage` in every segment and position; the error names the segment and contains `may have been written by a newer Relate`, and recovery applies tolerated-tail trims (closed and active segments) only after every segment has been scanned, while the highest segment's short magic is repaired only after every earlier segment has validated (ADR-0114). Recovery replays the intact committed prefix and removes the damaged suffix via atomic replacement before later appends; a complete frame failing CRC or decode before the physical EOF, or in a closed segment, remains fatal. A real read/seek/length error or unexpected short read is never treated as EOF/torn tail. WAL open folds segment LSN, timestamp and commit counts over decoded frames; database startup applies records after the checkpoint LSN one at a time to the snapshot, including pull-identity redo in commit order. A genuine (non-tail) recovery error fails open without publishing a partial graph or recycling WAL. The public storage `Wal::replay(from_lsn) -> Result<Vec<WalRecord>>` intentionally materializes all matching records; `Wal::records_after(from_lsn, limit)` materializes at most `limit` records. This is a per-record limit, not a bound on the segment, total WAL size or number of records. |
| `.rl` bundle | Two complete **4096-byte** superblock pages and a physically bounded catalog are required. The catalog is at most **16 MiB (16,777,216 bytes)**, on both read and write. Declared pages cannot exceed complete pages in the host file; catalog, live inode and freelist ranges must be in range, disjoint and non-overlapping with the two superblocks, with inode lengths fitting their extents. Checked WAL-tail ownership precedes orphan reclaim. A WAL write to a page selected by the last durable superblock copies that page to a new extent; the new data and catalog pass a contents barrier before the alternate superblock write and its publication barrier. Only after the second barrier returns can the old page be reused or commit SUCCESS be reported. Failed writes/barriers fence writes on that bundle handle until reopen. Existing v1 bundles, including older catalog WAL lengths restored by the superblock tail hint, remain readable. On macOS these barriers use `F_BARRIERFSYNC` ordering, not a stable-media `F_FULLFSYNC` flush. Existing-page read errors propagate instead of writing zero-filled replacement pages. There is no whole-bundle file-size cap. |
| Parquet manifest and pull-identity JSON; JSON `graph.json` pull identity | Each Parquet-store object is at most **16 MiB (16,777,216 bytes)** on write and before read (both VFS metadata and opened-handle length). The legacy ADR-0092 v3 `pull_identity_path` selector is removed from `Manifest`: a key still present in an old manifest is ignored on read (unknown manifest fields are ignored, so old manifests open unchanged) and dropped on the next write — current code never writes the key — and any `pull-identity/` objects or `pull-identity.json` sidecar an old store still holds are inert legacy data, never read. Every `PullIdentityEntry.local_id` must be in `0..i64::MAX` (inclusive zero, exclusive `i64::MAX`). A checkpoint with an invalid local ID returns `Error::Storage` before creating a new selected map object or publishing a new manifest; the previous snapshot and committed WAL remain available for recovery. Selected and legacy map reads return `Error::Storage` before installing any entries with an invalid local ID. Source names and remote IDs are not subject to the local-ID bound. v1/v2 monolith snapshots remain readable. The map is loaded before WAL replay; identity WAL ops replay with their graph commits. JSON stores have no separate map object: entries live in the optional `graph.json` `pull_identity` array and share its read path with no separate size envelope (ADR-0106), and the same `0..i64::MAX` local-ID rule applies — an invalid entry fails checkpoint with `Error::Storage` before writing `graph.json` or advancing its manifest, and fails load before installing any entries. |
| Parquet node/relationship shard recovery, including older monoliths | Before whole-file allocation, the VFS metadata and opened file length must each be at most **1 GiB (1,073,741,824 bytes)**; a changed length during the read fails. Loader preflight also rejects a shard over **1 GiB** on disk, footer metadata over **16 MiB**, or more than **1,000,000** declared rows across row groups. Checked file/column ranges and at most **2 GiB (2,147,483,648 bytes)** of declared uncompressed column data are required. Before Arrow page decompression, the actual page-header scan bounds headers to **64 KiB**, at most **65,536 pages** per shard, compressed *and* uncompressed payloads to **128 MiB (134,217,728 bytes)** per page, page value/row counts to **1,000,000**, and summed observed uncompressed page bytes to **2 GiB**. It also bounds Thrift nesting/container counts and checks declared/observed totals. Decode uses batches of at most **1024 rows**, counting actual rows (at most **1,000,000**) per batch and decoded column-value bytes (at most **384 MiB / 402,653,184 bytes** per row and **2 GiB** per shard) before copying/parsing each row into graph values. Limits are **per shard**, not per database or total snapshot. |

The loader copies its bounded file bytes again when building the Parquet
reader. `RELATE_SHARD_TARGET_BYTES` defaults to **256 MiB (268,435,456
bytes)** (unset or blank keeps the default) and accepts only decimal integers in **1..=1,073,741,824 bytes**;
invalid, zero, negative, overflowing and larger values return `Storage` when
checkpointing rather than falling back. A direct storage checkpoint target
has the same range. This is a *target*, not a maximum: a single row may
exceed it if its encoded shard remains within all file, page, row, decoded
byte and row-count bounds. Multi-row candidates split if they exceed the
target or any writer envelope bound; an unsplittable row fails without
publishing a manifest or recycling the committed WAL. Before building property
JSON or Arrow columns, the writer counts the exact tagged JSON and label/type
bytes across every candidate row, including rows beyond its initial 64-row
size sample. Its output sink refuses bytes beyond the 1 GiB file ceiling before
growing the encoded buffer; completed output is checked by the same
metadata/page preflight before publication. JSON
snapshot objects and manifest reads do not have these Parquet shard bounds;
these are not whole-database memory limits. Startup's WAL scan retains one
decoded record at a time; explicit `Wal::replay` retains all requested records,
so the frame cap does not bound its aggregate memory use.

New v3 Parquet parts use `nodes/{lo}-{hi}-{random128}.parquet` or
`relationships/{lo}-{hi}-{random128}.parquet`, with a fresh OS-random 128-bit
suffix for each written part (ADR-0089). The writer reserves each final name
exclusively and syncs its bytes and namespace before publishing the manifest
last. Unchanged parts retain their exact paths, including v3 fixed-name
`nodes/{lo}-{hi}.parquet` and `relationships/{lo}-{hi}.parquet` parts. v1/v2
`nodes.parquet` and `relationships.parquet` monoliths remain readable subject
to the same limits only for v1/v2 manifests with empty part lists. In v3 an
empty node or relationship part list is authoritative: retained monoliths are
neither loaded nor included in `snapshot_data_bytes()`. A failed part write
leaves the old manifest's bytes intact and keeps the WAL; a manifest
replacement can return an error after its new
contents become visible, in which case referenced new parts are retained and
the WAL is still kept. After a validated snapshot and WAL replay, unreferenced
generation-named parts can be reclaimed. On Windows, ambiguous old Native
generations are retained because a rename lacks a proven power-loss directory
barrier; Windows does not promise a new manifest's namespace durability.

No pull-identity map is written and no `pull_identity_path` manifest key is
published (ADR-0092's persisted maps are retired): a legacy key still present
in an old manifest is ignored on read and dropped on the next write, and the
`pull-identity/` objects or `pull-identity.json` sidecar an old store may
still hold are inert legacy data — never read, never rewritten, and outside
storage's sweep. The runnable `Manifest` doctest in `relate-storage`
demonstrates that a legacy `pull_identity_path` key is ignored on read; the
`storage_lock` example demonstrates persistent reopen.

`relate_storage::atomic_write` publishes a replacement using an
OS-random, exclusive virtual temporary file in the destination directory:
write, sync file, close (including on Windows), rename, then sync the Native
containing directory on Linux/macOS. New Native parent directory entries are
also synced. The destination is not removed first; a failure before rename
cleans up only the owned temp. A **post-rename directory-sync error** returns
`Io` even if the new bytes are visible; read back/recover rather than assume
which generation survived a crash. On Windows the synced file and atomic
rename do **not** guarantee that the new directory entry survives power loss.
Memory uses virtual replacement with no crash durability. Bundle publishes
virtual inode/catalog changes with its host-file barriers, without a host temp
sidecar or a per-virtual-rename host directory sync (ADR-0074, ADR-0098).
Each dirty Parquet part adds a file sync and (on Native Unix) a shard-directory
sync before the manifest's own file/directory sync. This is checkpoint I/O,
not per-query or per-commit I/O; orphan enumeration runs at validated reopen.

For the lower-level `relate_storage` VFS API, `VfsOpen::create_new()`
requests an atomic exclusive create, refusing an occupied name (including a
dangling final-component symlink on Native). `Vfs::remove_dir_all` removes
the entry at a path and its whole family beneath; the root is not an entry —
a path whose canonical segments are empty (per
`relate_storage::removal_segments`, which validates a removal path and
refuses the root) raises `Error::Storage` — and `Vfs::empty_namespace` is
the root's own operation: it removes every entry under the VFS root and
keeps the root itself (a caller-supplied root is the caller's, ADR-0836 —
a failed publish's destination cleanup). The default `empty_namespace`
removes each root entry through `remove_dir_all`'s entry-or-family
contract; a backend that can empty atomically overrides (Memory's clear, Bundle's one catalog rewrite, OPFS's one stage,
Native's direct host walk classifying each entry without following, so a
symlink is removed as the file it is with its target untouched).
`relate_storage::Removal` is the typed selection those backends run —
`Removal::family(segments)` from `removal_segments`' canonical value,
`Removal::Key`/`Removal::Keys` for exact keys, `Removal::All` for the
namespace — with `selects(key)` as the one membership test, so an
out-of-crate backend consumes the same selection instead of re-deriving
prefix matching. Custom `Vfs` implementations must preserve the
root-survives contract of `empty_namespace` and the root refusal of
`remove_dir_all` when used as a clone destination. `Vfs::open_exclusive` returns
`Ok(None)` on an occupied name; Native/Memory/Bundle implement the reservation
for their respective namespaces. Custom `Vfs` implementations must preserve
these semantics when used with `atomic_write`; the default fallback relies on
`exists` after `open` fails. `Vfs::create_dir_all_for_atomic` prepares parents;
`Vfs::metadata` returns the public
`VfsMeta { kind: VfsEntryKind, len: u64, mtime: Option<u64> }`, so external
VFS wrappers can delegate metadata alongside file I/O. `VfsEntryKind` is the
four-shape vocabulary — `File`, `Dir`, `Symlink` (junction/reparse included),
and `Other` (FIFO, socket, device: never admitted where a plain shape is
required) — and `VfsMeta` derives the predicates `is_dir()`, `is_symlink()`,
and `is_other()` from it, the one shape fact. `metadata` uses lstat semantics
on Native — an entry reports its own shape, never its target's — and the
Native VFS refuses symlinked files at `open` and refuses a symlinked
directory anywhere below the store root before `create_dir_all`,
`open`-with-create, or `rename` creates or writes beneath it, so a vault
walked through it can never read, write, or delete outside the store root.
`VfsMeta` offers the constructors `VfsMeta::file(len, mtime)`,
`VfsMeta::dir()`, `VfsMeta::symlink(len)`, and `VfsMeta::other(len)` — the
one spelling of each entry shape, used by every in-tree backend; `mtime`
(nanoseconds since the epoch) is `None` on virtual backends.
`Vfs::sync_dir` persists a published virtual directory entry on Native Unix.
Both defaults return `Error::Storage` if `durable()` is true, so a custom
durable VFS must override both methods with its own directory-persistence
contract; a post-rename `sync_dir` failure may leave new bytes visible but
cannot report atomic-write success. Memory uses non-durable parent creation
and a no-op directory sync;
Bundle explicitly implements virtual-directory creation and a no-op directory
sync because its host-file publication barriers persist the namespace.
A bare `NativeVfs::new`
does not acquire a database lease: ownership is acquired by persistent URI
parsing / `Database::open`, not every VFS constructor. The generic
`relate_storage::read_to_vec` has no maximum allocation of its own.

## Query input limits (ADR-0257)

Every query through `relate::Database` (`Connection::query`,
`query_with_params`, `execute`) is subject to two hard input limits,
enforced in `relate_parser::parse`:

<!-- limits:begin -->
- **[`query-text-bytes`](../../reference/limits.md#query-text-bytes): 4 MiB (4 194 304 bytes).** Largest query text the parser reads, checked before lexing. The count is exact: 4 194 304 bytes are accepted, 4 194 305 bytes are refused.
- **[`nesting-depth`](../../reference/limits.md#nesting-depth): 500 levels.** Deepest expression or statement nesting the parser and the front accept.
<!-- limits:end -->

The enclosing clause occupies levels of the nesting limit, so the deepest nesting that is accepted depends on the construct and on the clauses around it (at the default, between 497 and 501 levels of the construct itself, for example 499 nested parentheses in `RETURN`), and one level more is refused. The front-end lowering boundary enforces the same limit again.

**On ESP-IDF builds the nesting cap is a host-stack budget.** The
query worker there is 2 MiB, so the parser carries the wasm build's
budget mechanism (ADR-0982: the same weights per level), with a budget
of 210 units sized from measurements on an ESP32-S3. A pure nest is
accepted to 38 levels for most expression constructs (parentheses,
function calls, `CASE`, maps, lists, `NOT` and minus chains), 24
pattern comprehensions, 14 or 15 statement-body levels (`CALL`, `WHEN`,
`FOREACH`, braced query) and 10 `EXISTS`, `COUNT` or `COLLECT` levels;
a mix is limited by the sum. The refusal is the same `Error::Syntax`,
with the text `maximum nesting depth exceeded: this statement's nesting
spends the host stack budget of this build`.

A refused statement returns `Error::Syntax` whose message names the
exceeded limit. `relate::error_info` classifies it as Neo4j code
`Neo.ClientError.Statement.SyntaxError`, GQLSTATUS `42N06`, stage
`Compile` (not retryable). The process never aborts and the connection
stays usable.

## Value nesting depth (ADR-0462)

The input limits above bound static query shape; the values an expression
**builds** are capped independently at `relate::MAX_VALUE_DEPTH` (**500
container levels**). A list/map literal, comprehension, projection,
concatenation, `coll.zip`, or `reduce`/`allReduce` accumulator that would
nest past 500 levels fails with the typed execution error
`ValueDepthExceeded: value nesting exceeds 500 levels; …` instead of
building a value whose later recursive rendering, encoding, comparison or
drop could overflow the stack. Exactly 500 levels are accepted (`[]` is
level 1; `[[]]` is level 2); 501 is rejected. The cap is checked in the
`Value::checked_list`/`Value::checked_map` constructors, iteratively, and
also applies to JSON parameters at `params_from_map`. It is a fixed
constant: no option or environment override, matching the input limits'
house rule. The cap governs runtime **data values** only: the plan tree an
`EXPLAIN`/`PROFILE` result carries is engine-produced metadata whose depth
scales with the statement's clause count, and the plan-wire crossing
`relate::plan_value_to_cypher` (the one conversion behind every
plan-rendering surface's crossing, **iterative** — an explicit heap work
stack, constant caller-stack depth however deep the value nests) converts
it under its own walk-sized budget — `relate::MAX_PLAN_WIRE_DEPTH`,
**1 000 container levels** — erroring loudly past it with the typed
capacity refusal whose text states the scope (the statement itself
executed; only its plan document is refused); the budget sizes the
consumer walks of the crossed value (its recursive drop, the document
builds), which still recurse per level on the calling surface's thread —
see
[ADR-0628](../../adr/0628-plan-wire-conversion-uncapped.md).

## Nested evaluation budget (ADR-0395)

The input limits above bound static shape; nesting multiplies dynamically.
A nested `CALL { … }` body runs once per imported row, an `EXISTS { … }` /
`COUNT { … }` / `COLLECT { … }` subquery once per outer row, and each level
multiplies the passes of the level below — a few hundred bytes of query
text can compound to an exponential number of nested engine passes that no
static limit sees. Every top-level statement therefore carries a **nested
evaluation budget of 1 000 000 nested clause-engine part passes**
(ADR-0670 raised it from 100 000). ADR-0395 originally coupled it to the
compile-side `MAX_CLONED_NODES` rewrite budget (ADR-0382) at the same
number; ADR-0670 split the two axes — a pass is bounded clause-engine
work a bulk load legitimately spends a million of, a cloned plan node is
memory — so the compile budget keeps its 100 000.

**Counting rule:** per top-level statement, the engine counts one nested
clause-engine part pass for every nested body run — each `CALL { … }` body
once per imported row **per UNION part of the body** — except that a
`CALL … IN TRANSACTIONS` body that is a single flat non-projecting part
free of `WITH` and schema/admin DDL, mixing no graph reads with graph
writes and carrying no procedure call (ADR-0669, ADR-0748), ticks **once
per batch**, not once per row, each taken conditional
branch body once, each `EXISTS { … }` / `COUNT { … }` /
`COLLECT { … }` subquery once per outer row, each `FOREACH` clause list once
per list item per row, and each chained NEXT-stage statement once — and a
statement whose next pass would take the count past 1 000 000 fails instead
of running that pass. A wide body costs its part count, so the
rows × parts product lands on the budget, not just the row axis.

A flat query never ticks: the top-level statement's own clause run is not
counted. The budget is a fixed constant — no option, no environment
override. A statement whose legitimate nested fan would exceed it must
split into separate top-level statements; each gets its own budget. The budget is also the one
per-statement bound on nested clause-engine work on every surface alike
(embedded, Bolt, HTTP); deployment guidance for untrusted clients should
treat its 1 000 000-pass magnitude as the accepted per-statement work
ceiling (ADR-0670).

Exceeding the budget fails the statement with `Error::Execution`, whose
message is:

```text
NestedEvaluationBudgetExceeded: nested evaluation exceeds 1000000 passes per statement; nested subqueries compound per level (security budget).
```

## Local `LOAD CSV` capability (ADR-0081)

`OpenOptions.load_csv_dir: Option<PathBuf>` names a pre-existing CSV directory
independently of the database URI (including `:memory:` and `.rl` bundles).
At open, the engine resolves a relative directory against the process working
directory, canonicalizes it and requires a directory. `None` falls back to
`RELATE_LOAD_CSV_DIR`; with neither set, local files are denied. An explicit
option wins over the environment. Setting only `load_csv_max_bytes` never
enables access. These options are resolved when the database opens, not per
connection or per query; reopen the database to change them.

`load_csv_max_bytes: Option<u64>` defaults to **8,388,608 bytes (8 MiB)**;
`Some(n)` must be within **1..=67,108,864 bytes (64 MiB)** — an out-of-range
value fails the open naming the field. `None` falls back
to `RELATE_LOAD_CSV_MAX_BYTES` (a `SIZE` in bytes or mb/mib/gb/gib, the
same range); an explicit option wins, unset or blank keeps the default, and a
bad value fails the open naming the variable. Zero and larger
values fail at open even without a CSV root; a direct `CsvPolicy::new`
keeps the generic `LOAD CSV invalid configuration` refusal for
executor-level callers. The engine reads at most
`n + 1` source bytes and rejects a file with that extra byte, regardless of
the size reported by metadata. Relative source paths stay under the canonical
root; absolute sources must use local `file:///` and stay under the root.
For example, Unix uses `file:///tmp/csv/rows.csv`; Windows uses forward-slash
drive paths such as `file:///C:/csv/rows.csv` (mapped to `C:/csv/rows.csv`).
Windows backslash, UNC/device/verbatim and drive-relative spellings are denied;
percent encoding is not decoded or accepted on either platform.
Bare absolute paths, `..`, other schemes, `file://` authorities, symlink
escapes and non-regular files are unavailable. Errors use the generic typed
messages above, with no filesystem path or OS details. Successful reads are
memoized by original source and canonical path **per statement**, including
nested execution. `relate_executor::execute` starts a fresh CSV memo on
every call, even when the same `ExecGraph` is reused; `execute_read_at`
creates a fresh read execution view for each call. A later statement reads afresh. The exact
canned CIP-202 fixture URL `https://data.neo4j.com/bands/artists.csv` works
without a root and does not fetch from the network. Canonicalization and
opening are not atomic against concurrent filesystem mutation (see ADR-0081).

See the [runnable Rust example](examples/load_csv.md).

## Remote `LOAD CSV` sources (ADR-0723)

`OpenOptions.load_csv_remote: Option<Arc<dyn CsvRemote>>` lets a host serve
`http://` and `https://` sources. The engine takes no networking dependency:
the host implements `CsvRemote::fetch(&self, url: &str, max_bytes: u64) ->
Result<Vec<u8>, RemoteFailure>` (both types are re-exported from `relate`).
`None` — the default, with no environment fallback — denies every http(s)
source with `LOAD CSV remote sources are not enabled`. A fetcher enables no
local files, and `load_csv_dir` enables no URL.

The engine passes the source with any fragment dropped and `load_csv_max_bytes`
as `max_bytes`. The implementation must stop reading at `max_bytes + 1` bytes
and report `RemoteFailure::ExceededLimit` rather than truncate, must bound its
own time, and decides its own redirect policy. The engine re-checks the length
itself, so a fetcher cannot lift the cap, and requires UTF-8. A fetch fails
with one of `Status(u16)`, `ExceededLimit`, `Timeout`, `Redirect`
(too many hops, or a downgrade the host refused) or `Unreachable`
(`RemoteFailure` is `#[non_exhaustive]`: a host only constructs these, and a
later decision may add a reason); the engine
words each as the generic error listed above, so no URL or transport text
reaches a client. A URL with credentials, an ASCII control character (CR, LF, tab, NUL …)
or a space is refused before the fetcher runs, whatever the fetcher's own URI parser tolerates.
One fetch per distinct URL per statement, memoized like a local file: spellings
that differ only in the fragment or in the case of the scheme or host are one
source (the host receives the canonical URL — scheme and host lowercased, the
path keeping its case). The offline fixture URL is never fetched, in any such
spelling. `relate serve` and the standalone Bolt server never install a
fetcher. See the [runnable Rust example](examples/load_csv_remote.md).

## Folder codecs (ADR-0834)

`OpenOptions.folder_codec: Option<Arc<dyn folder_codec::FolderCodec>>` opens a folder of
foreign files as a live writable store: the files are the snapshot, the WAL
and the engine sidecar live under `.relate/` exactly as for a markdown vault
(ADR-0406), and the store's codec kind is `SnapshotCodecKind::Folder`
(internal: it never parses from a name — the codec's own name is recorded in
`.relate/manifest.json` as `codec_name`, beside `codec_version`). The engine
never spawns a process or links a format parser; the host implements the
trait. The whole seam is one module, `relate::folder_codec` (re-exporting
`relate_model::folder_codec`, the one definition every host, the wire kit
and codec children link): the `FolderCodec` trait and the `CodecInfo` it
declares, its `FolderCodecError` (`Codec(CodecError)` — the
codec's typed refusal, `CodecErrorKind::Malformed` or `Unsupported` — or
`Transport(String)` — the call never reached a codec answer), the
exchange types, the `CodecProvider` seam (below), the value-encoding
marker table (`value_marker`: each marker's `PropertyCodec`), and the value
vocabulary their property maps are spelled in (`CypherValue`, `IndexMap`),
so a codec is written against `relate` alone. The host fails the open or the checkpoint closed on either
error: a refusal is `Error::CodecRefused` (`folder codec '<name>':
<kind>: <message>`), a transport failure `Error::Storage` (`folder codec
'<name>': <step>: <message>`). The built-in markdown codec (ADR-0877) is
one implementation of the same trait, served by the same host; its store
kind stays `SnapshotCodecKind::Markdown`:

| Method | Contract |
| --- | --- |
| `info(&self) -> &CodecInfo` | What the codec declares (the `CodecInfo` table below). |
| `select(&self, paths, ontology) -> Result<Vec<String>, FolderCodecError>` | Defaulted to the offered paths whose extension `CodecInfo::file_extensions` declares. The offered paths the codec reads (ADR-0863), each decided on its path alone. The load offers every walked file as a `/`-separated folder-relative path — hidden files included, never one under a hidden directory (`.relate/` included), never the store's own files (`relate.yaml`, `relate.loaded.yaml`, `ontology.yaml`, `ontology.json` and the file `relate.yaml`'s ontology locator names, ADR-0837 §3) — and reads only the selected files, which are then the guarded set; a patch's written path outside the selection is offered alone before the patch applies, and refused unless selected. An answer outside the offer is `Error::Storage` (`select: the codec answered '<path>', which the host did not offer`). |
| `decode(&self, input: DecodeInput) -> Result<Decoded, FolderCodecError>` | Every selected file (`input.files`, each a `FolderFile { path, bytes }`) into nodes keyed by a codec-chosen string `key` (unique in the folder, stable across reloads of unchanged files) and relationships between node keys — `Decoded.graph`, a `CodecGraph` — beside `Decoded.state`, the codec's own state as the load leaves it (`CodecState`, ADR-0877; `CodecState::default()` for a codec that keeps none). `input.ontology: Option<&CodecOntology>` is the store's committed ontology as canonical JSON, `Some` only when the codec asks for it and the store has one; `input.state` is the state the sidecar recorded; `input.value_encoding` the store's value-encoding marker, for a codec whose files carry the engine's tagged property values. A duplicate key, or a relationship naming a key no node carries, fails the open. |
| `encode(&self, input: EncodeInput) -> Result<Encoded, FolderCodecError>` | The files as last loaded (`input.files`) and the `EncodeGraph` (`input.graph`: every node with its engine `id` and its `key`, `None` for a node created since the load; every relationship between node ids) into `Encoded.patch`, a `FolderPatch` — the full new bytes of each changed file (`writes`), the paths to delete, and the key of every node that had none or whose key changed (`keys`) — beside `Encoded.state`, the codec's state as the checkpoint leaves it. `input.state` is the recorded state and `input.vector_properties` the `(label, property)` pairs a vector index covers. Called at every checkpoint to write it. A state the codec cannot express is `FolderCodecError::Codec(CodecError::unsupported(..))`, a file it cannot read `CodecError::malformed` — either reaches the engine as `Error::CodecRefused` (`folder codec '<name>': <kind>: <message>`), its kind kept; a call that never reached a codec answer is `FolderCodecError::Transport`, an `Error::Storage` naming the codec and the step. A written path the store's `exclude` list names (by spelling or case-folded) refuses the checkpoint. |
| `check(&self, paths, files, delta, ontology) -> Result<CheckAnswer, FolderCodecError>` | Called on a `Commit` codec before every commit's WAL append, with the `GraphDelta` the commits since the last checkpoint leave of the nodes they wrote: `nodes` (every written node that still lives, with its `id` and `key`, `None` for one created since the checkpoint), `rels` (every relationship at one of them), `endpoints` (the `NodeKey` of every node `rels` names that `nodes` does not carry) and `deleted` (the `NodeKey` of every written node that is gone and that the folder holds). A node is written when a commit created, deleted or changed it, or created, deleted or changed a relationship at it. The first call carries no `paths`; `CheckAnswer::Need(paths)` calls again with every path asked for so far and, in `files`, those the folder holds; `CheckAnswer::Admit` admits the commit. A refusal fails the commit as `Error::CodecRefused`. |
| `implicit_keys(&self, state) -> Result<BTreeMap<String, String>, FolderCodecError>` | Defaulted empty: the label → key-property pairs the recorded state names unique; the open installs each as a uniqueness constraint. |
| `legacy_rel_identities(&self, rels) -> Result<Vec<Option<String>>, FolderCodecError>` | Defaulted all `None`: the identity an older engine recorded each decoded relationship's id under, one answer per relationship in order, asked once per load for every relationship the sidecar holds no id for under the host's identity (an answer of another length fails the open); the next sidecar write records the host's. |

`CodecInfo` (`CodecInfo::new(name, version)` sets every later member to its
default; on the wire, `relate-codec/1`'s `initialize` answer, a member at its
default is absent):

| Member | Contract |
| --- | --- |
| `name: String` | The codec's name, recorded as `codec_name`. A store reopens only with a codec of that name: an open with no folder codec over a store whose sidecar names one resolves that name through the process's provider (below) — `Error::CodecUnresolved` when it cannot — and an open with another codec is `Error::Storage` (`... written by codec '<name>', not '<other>'`). |
| `version: String` | Recorded as `codec_version`. |
| `file_extensions: Vec<String>` | The extensions (without the dot) the default `select` keeps. |
| `wants_ontology: bool` | Default `false`. Whether the codec asks for the store's committed ontology; only then does `select`/`decode`/`encode`/`check` receive it. |
| `refusal_point: RefusalPoint` | Default `Commit`. Where the codec refuses a state its files cannot express (ADR-0837 §1): `Commit` — every commit is checked through `check`; `Checkpoint` — commits are unchecked and the codec refuses at checkpoint; `Total` — the codec expresses every state. Only a `Commit` codec's store has a commit gate. |
| `walks_hidden_files: bool` | Default `false`, an opt-in: whether the walk offers hidden files to `select`. The built-in markdown codec leaves it off (ADR-0877, ADR-0896). |
| `view_file_names: Vec<String>` | Default empty: the file names (at any depth, matched ASCII case-insensitively, `CodecInfo::is_view`) of the codec's generated views — never offered or guarded, rewritten by any patch that writes them, deleted at the checkpoint whose patch does not (the markdown codec's `index.md` and `log.md`). Each must pass `check_view_file_name` (below); an installed codec's handshake declaring one that does not refuses. |
| `checks_loaded_graph: bool` | Default `true`: whether the open checks the graph a load installs against the graph type the store serves under (ADR-0837). The built-in markdown codec declares `false`: a vault's committed schema applies at the open's tail like any store's. |

`folder_codec::is_codec_name(name) -> bool` is the one codec-name grammar,
1 to 64 characters of `A-Z`, `a-z`, `0-9`, `.`, `_` and `-`: `relate.yaml`'s
`folder.codec` name, a folder sidecar's `codec_name` (a sidecar naming
another does not parse and refuses the open), an installed codec's format
and an `OpenOptions.folder_codec`'s `CodecInfo::name` must pass it. A
supplied codec named outside it, or by a built-in snapshot codec's name
other than the exact `markdown` (`json`, `folder`, `Markdown`, …), refuses
the open before anything is written:
`Error::CodecUnresolved(CodecResolveError::InvalidName { name })` — its
sidecar could not record a name its reopen resolves back to it. `folder_codec::check_view_file_name(name) ->
Result<(), ViewNameRefusal>` is the view-name rule: `Err` for an empty name
(`Empty`), one carrying `/` or `\` (`Separator`), `.` or `..` (`DotName`),
one carrying a control character (`ControlCharacter`), or a store-reserved
root file under the family's case and Unicode fold — `relate.yaml`,
`relate.loaded.yaml`, `ontology.yaml`, `ontology.json` (`Reserved`); the
refusal's `Display` words the reason.

`CodecProvider` is the host's seam for codecs a store names:
`resolve(&self, name, pin: &CodecPin, settings: &CodecSettings) ->
Result<Arc<dyn FolderCodec>, CodecResolveError>`. `CodecPin { version:
Option<String>, sha256: Option<String> }` is what a store pins of the codec
(an unset member pins nothing): `CodecPin::parse(version, sha256)` validates
a semver requirement and 64 hexadecimal digits (kept lowercase),
`is_empty()` says it pins nothing, and `check_version(name, version)` is
`Err(PinMismatch)` when `version` misses the requirement. `CodecSettings` (a
JSON object) configures the codec before any call. `CodecResolveError`
names the codec in every variant (`name()`): `Unavailable { name }` (the
provider has no such codec), `PinMismatch { name, detail }`, `Failed {
name, message }`, `Mismatch { name, supplied }` (the store names `name`,
the open supplies or requests, or the provider answers, `supplied`), `RecordedMismatch {
name, recorded }` (the store's `relate.yaml` names `name`, its sidecar
records `recorded`) and `NoProvider { name, surface }` (no provider is
installed — `surface` is `this process`, or `the wasm surface`, which has
none) and `InvalidName { name }` (a supplied codec's name no store may
record, above).

**The store names its codec.** `relate.yaml`'s `folder.codec` is the codec's
name (`codec: lines`), or a map of the name and a pin (`codec: {name: lines,
version: ^1.2, sha256: <64 hex digits>}`); `markdown` is the built-in codec
and takes no pin, any other built-in snapshot codec name (`parquet`, `json`,
`folder`, …) refuses, as does a name outside `is_codec_name` or a malformed
requirement or digest — each `Error::Storage` naming the file. There is no `markdown.codec` alias.
`relate::folder_codec::set_codec_provider(Arc<dyn CodecProvider>) ->
Result<(), Arc<dyn CodecProvider>>` installs the process's provider once (a
second call hands its provider back; the wasm build has none). An open —
`open_with` on a directory, or `open_vfs` — that supplies no `folder_codec`
resolves the codec the store names before it leases anything: the declared
one, else, when it requests no snapshot codec (`OpenOptions.snapshot_codec`
and `RELATE_SNAPSHOT_FORMAT` unset), the one its sidecar records; a sidecar
recording a codec other than the declared one refuses. A requested snapshot
codec never bypasses the declared one: it must be the codec the declared
one opens as — `markdown` for `markdown`, `SnapshotCodecKind::Folder` for
any other name — else the open refuses with `Mismatch { name, supplied }`
naming the declared codec and the requested one. `markdown`
selects `SnapshotCodecKind::Markdown` without the provider; any other name
resolves through the provider with the declared pin and empty settings —
the engine runs no process and reads nothing the store carries, so the
provider (which checks the `sha256` pin) supplies the codec. The engine
never verifies the `sha256` pin itself: a provider must digest the
executable it will run (the native hosts' provider does before every
spawn), and a codec supplied through `OpenOptions.folder_codec` bypasses
the provider and the digest alike — the engine checks only its name and
version requirement, so the embedder vouches for the code it hands in. The resolved
codec must carry the name and meet the version requirement. A codec the
open supplies still wins, but must carry the declared name and meet its
version requirement. A `.rl` bundle and `open_bundle_bytes` never resolve
one. Every refusal is `Error::CodecUnresolved(CodecResolveError)`, whose
`Display` is the variant's message (`folder codec 'lines' is not available`,
`folder codec 'lines' does not match the store's pin: version 1.1.0 does not
meet ^1.2`, …); it classifies as a storage error (binding kind
`StorageError`).

The host owns ids: the sidecar maps each node key and each relationship
identity (start key, type, end key, ordinal among equal triples — ranked by
the relationships' persisted properties, then by position, so the order a
codec emits parallel relationships in never moves an id; JSON-encoded, so
no key or type spelling collides) to its id, so WAL replay after a
checkpoint lands on the same ids. A folder sidecar records the codec's
identity as `codec_name` and `codec_version` together; one missing either
does not parse and refuses the open. It owns safety too: a
write whose bytes equal the current file is skipped; every file it overwrites
or deletes is journaled first and a crashed checkpoint rolls back at the next
open; an edit to a codec file while the store is open refuses the next
checkpoint, and a changed folder under a non-empty WAL refuses the open — both
`Error::Storage` naming the codec, as for a markdown vault. A property value
no codec can receive (a NaN or infinite float, an out-of-range temporal), a
codec error, a node the patch leaves without a key, a patch keying one node
twice, two nodes sharing a key, a delete naming a file the folder does not
hold, a written path folding (case and Unicode normalization) onto another
file of the folder, or a patch path that is not a canonical plain path
inside the folder fails the checkpoint before any file is touched. A patch
path is refused when it is absolute or not canonical (an empty or `.`
segment, `..`, a backslash), carries `:` (a drive prefix such as `C:x.txt`
or an alternate data stream such as `a.txt:s`), enters a hidden directory
(a hidden file name outside one is a plain file; `.relate` and `.cypherlite`
never are), carries a control byte, has a segment ending in a dot or a space, names a
Windows device (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`,
any extension), carries an 8.3 short name's `~<digit>` (`RELATE~1`), names
a store-reserved root file (`relate.yaml`, `relate.loaded.yaml`, `ontology.yaml`,
`ontology.json`), names the file the ontology locator names, or is not one of
the codec's selected files (a path outside the selection is offered to
`select` first, ADR-0863), or writes a file the load did not read that the
folder now holds (a folder changed on disk). `published_checkpoint_lsn` reads the
sidecar for markdown and folder stores.

**The commit gate (ADR-0837 §1).** A store whose codec's `refusal_point` is
`Commit` checks every local commit — an autocommit statement, an explicit
transaction's `commit`, each batch of `CALL { … } IN TRANSACTIONS` and of a
batched bulk write — before its WAL append, never by encoding the whole
store: the host keeps the nodes written since the last checkpoint (seeded by
the open's WAL replay, extended once each admitted commit lands, pruned of
what a checkpoint's cut covers) and hands the codec their `GraphDelta`
through `check`. While the codec answers `CheckAnswer::Need`, the host reads
only the named files, each guarded against the last checkpoint; it also
guards the store's own files. A commit's cost follows its pending writes and
the files the codec names, not the folder's size. A refusal fails the
commit: the codec's `Error::CodecRefused { codec, error }` with `error.kind`
`malformed` or `unsupported` kept, or `Error::Storage` for a named or store
file changed on disk (`the folder changed on disk while the database was
open`), a named path the load did not read that the folder now holds, or an
answer outside the protocol (`check: the codec needed no path`, `… needed
'<path>' again`, `… still needed files after 4 calls`, a needed path that is
not plain or is one of the store's own files). Nothing reaches the WAL, no
file is touched, a transaction is rolled back, and batches committed before
the refused one stand. Commits to one such store serialize: the statement's
turn spans its snapshot through the append, and a commit waiting for the
turn or a checkpoint's file I/O stops on its cancellation token or statement
deadline (`Error::Cancelled` / `Error::TimedOut`). An explicit transaction
whose snapshot another commit has moved past fails its commit with the
retryable `Error::Conflict`. Such a store opens no pipelined write batch
(ADR-0642): with `Connection::begin_write_batch` armed, each eligible
statement still commits on its own, before its answer. A `Checkpoint` or
`Total` codec's store has no gate: its commits are unchecked and keep
pipelined batches. Replicated records apply without checking; the checkpoint
refusal stays as the backstop. `Error::CodecRefused` classifies
by its kind: `unsupported` as `Neo.ClientError.Schema.ConstraintValidationFailed`
(binding kind `CodecRefused`, class `ConstraintVerificationFailed`),
`malformed` as a storage error (the internal code with the general
GQLSTATUS, class `SemanticError`).

**The committed ontology (ADR-0837 §2, §3).** A folder store resolves its
committed ontology like a markdown vault — `relate.yaml`'s
`folder.ontology` locator (or its alias `markdown.ontology`; both naming different
files refuses), else the root `ontology.yaml` / `ontology.json`, more than one
source refused — validates it, and applies its graph type and indexes at open
the same way. The document and `relate.yaml` are guarded: an edit to either
while the store is open refuses the next commit and checkpoint. The locator
resolves once per load — a commit or checkpoint reads no `relate.yaml` — and
the document a codec receives is parsed from the bytes the external-write
guard just checked. A locator whose parent chain holds a symlinked
directory, or one naming a file under a hidden directory (which the guard
does not walk), refuses the open.

**The open check (ADR-0837 §3).** After the decode — and the committed
graph type's application — every folder store's open checks the loaded graph
against the store's current graph type with the validate-first scan
`db.ontology.apply` runs (constraints in derivation order, elements in id
order). The first node or relationship that breaks a derived constraint
refuses the open with `Error::Storage` naming the element by its codec key
(`<key>` for a node, `(<start key>)-[:TYPE]->(<end key>)` for a
relationship; a node no file holds — a WAL replay created it — is
`#<id>`), the constrained properties with their declared type and the
constraint, then the rule's detail — `folder codec 'names': open: the loaded
node 'a' violates the store's graph type: property 'name' :: INTEGER,
constraint '<name>': …` — instead of a later, unrelated write failing on the
loaded value. The refused open — any failure of the open's tail — writes no checkpoint. A follow reload refuses
the same way and keeps the graph it serves. This holds for every folder
codec, whether or not it asks for the ontology. The CLI's `serve` opens a
folder store through `OpenOptions.folder_codec` like its query session; any
other open of a folder store resolves its codec through the process's
provider, and the WASM surface, which has none, refuses a store naming a
codec that is not built in, naming the codec and the surface. See the
[runnable Rust example](examples/folder_codec.md).

## Query execution stack (ADR-0259)

Every query through `Connection::query` / `query_with_params` / `execute`
runs its input-proportional recursion (parse, front-end
lowering/validation, planning, execution) on that connection's worker
thread, which has a 64 MiB (67 108 864 byte) stack — unless the caller
has asserted the worker's own budget for its thread
(`assume_worker_stack_on_caller_thread`, ADR-0504), in which case
bounded-work statements run inline there and everything else takes the
worker as before. The worker is spawned
on the first query that needs it and joined when the connection is
dropped. Later statements on the same connection reuse it. A connection
whose statements all ran inline never reserves a stack.

The contract: for any query text within the ADR-0257 input limits above
— and for input that violates them — the engine returns a typed error
rather than aborting, **regardless of the calling thread's stack size**.
The calling thread publishes the query and waits (constant, shallow
frames), so callers on threads with small stacks (tokio's 2 MiB
workers, embedded threads, FFI consumer runtimes) are safe without any
action on their part. The sole assumption is that the process can spawn
one 64 MiB-stack thread per connection that has executed a query.

Two failure modes are part of the contract, both typed as
`Error::Internal`:

- **Worker spawn failure** (the OS refused the thread or the stack
  reservation): a typed internal error naming the resource failure. The
  engine never falls back to running the query on the caller's stack.
  The worker stays unset, and a later query may try to spawn again.
- **Worker panic**: caught on the worker and returned as a typed
  internal error carrying the panic message. It never unwinds into or
  aborts the calling thread. The same worker stays parked for the next
  statement.

The worker's budget is the public constant `QUERY_WORKER_STACK_BYTES`
(64 MiB, ADR-0259; 2 MiB on ESP-IDF targets, ADR-1038): the number a host asserting
`Connection::assume_worker_stack_on_caller_thread` must stack its
connection threads with (ADR-0504), exported so the engine's own Bolt
surface *derives* its connection-thread stack from it — the equality the
fast path's safety rests on is a compiler fact, not a copy. On a
caller-stack-asserted connection (ADR-0504) the whole contract holds with
the recursion running inline on that thread instead: same budget, same
typed-error containment (an inline panic is "query panicked on the
caller's thread: …", an admission error is the worker path's), and
statements that could outlive a keep-alive interval still take the worker
path above.

### Embedding on ESP-IDF (ADR-1038)

The engine builds for the ESP-IDF targets (`xtensa-esp32s3-espidf` is the
first) with `--no-default-features` (JSON checkpoints; Arrow does not build
for Xtensa). A host application must:

- **Call the engine from a thread with at least 192 KB of stack.** Opening a
  store peaks near 121 KB; ESP-IDF's 64 KB main task overflows and corrupts a
  neighbouring task, which shows up as a boot loop with a corrupted backtrace.
- **Configure `esp_pthread_set_cfg` with PSRAM stack caps and
  `inherit_cfg: true`.** The engine spawns its 2 MiB query worker from the
  calling thread; without inheritance that stack comes from internal RAM and
  the first query fails with `Not enough space`. The engine's other helper
  threads set no stack size and rely on the same configuration.
- **For a store on internal flash, route flash operations off threads whose
  stack is in PSRAM** (Espressif's `esp_flash_dispatcher`): writing flash
  disables the cache, which ESP-IDF allows only from a task whose stack is in
  internal RAM.

Known limits there: long flat `AND` or `+` chains are not charged by the
nesting budget and overflow the stack at about 450 terms on the 2 MiB worker;
resource exhaustion that is not stack (for example 1,000 sequential `WITH`
clauses on 8 MB of PSRAM) can abort the device.

## EXPLAIN and PROFILE plan trees (ADR-0344/0345)

`EXPLAIN <statement>` plans the statement (parse, lower, plan, gates —
exactly the admission a plain run performs) and returns the structured
plan tree without executing anything — **no columns, no rows**; the plan
rides `QueryResult.plan` alone — `PlanArtifacts::root`, with the
statement's notifications beside it in the same artifact (ADR-0363) —
and the old single `plan` column of rendered string lines is gone
(ADR-0359). `PROFILE <statement>` executes through the normal
dispatch and returns the statement's own rows with the structured
profiled tree — per-operator metrics (`rows` produced, `time_ns`) on every
clause operator the dispatch loop executed — stamped on
`QueryResult.plan` (ADR-0344/0345 phase 2; the deprecated `_profile_*`
columns are removed).

The plan representation is the `PlanNode` tree:

- `Connection::explain_plan(cypher) -> Result<PlanNode>` — plan without
  executing: `ProduceResults` outermost, each earlier clause nested
  beneath (its input), `Union`/`UnionAll` above multi-part pipelines with
  the parts' pipelines as children, `Next` above chained `NEXT` stages.
  A planned write leaves the graph untouched, like `EXPLAIN`; a statement
  that cannot be planned fails with the planner's typed error.
- `Connection::classify(cypher, params) -> Result<QueryResult>` — the
  access gate's classifier (ADR-0773): the `EXPLAIN` run's result shape (no columns,
  no rows; the plan-derived `header.query_type` of ADR-0162/ADR-0332, the
  structured plan tree and the plan-time notifications of ADR-0363) for
  the statement **as sent**, with `params` bound so the plan is exactly
  the run's. No `EXPLAIN` keyword is wrapped around the caller's text, so
  a syntax error echoes the caller's own statement with the caret at the
  caller's own column — the same text `query` reports for it. Every
  parsed preamble plans and never executes: a caller-typed `EXPLAIN`
  plans its inner statement, and a caller-typed `PROFILE` takes the same
  plan-only path, so classifying `PROFILE CREATE (n)` leaves the graph
  untouched. Admission is the one every statement path shares (the query
  worker's stack included, ADR-0259), except that safe mode's shape rules
  are waived: classification executes nothing, so a shape they refuse
  (`CREATE (n)`) still reports its query type. The MCP tools' read/write gate and
  the HTTP `READ` transaction guard classify through it; the C ABI
  (`relate_classify_params`), the Python bindings, the WASM `classify`
  (through `classify_wire`) and every language client expose it (ADR-0774).
- `PlanNode { operator, details, identifiers, children, estimate, id, metrics }` —
  operator names follow the Neo4j vocabulary where the mechanism has an
  analog (`ProduceResults`, `Expand`, `EagerAggregation`, `Union`), this
  engine's own names otherwise (`VectorSearchMatch`, `Catalog`). Each
  operator's `details` name its subject: a `MATCH` pattern carries its
  text (variables, labels, relationship types, quantifier bounds —
  `(:Person)-[:KNOWS*1..2]->(:Person)`), a node-only pattern is a
  `NodeByLabelScan` naming its labels (`AllNodesScan` when it has none),
  a `SEARCH` start keeps `NodeByLabelScan` and names its index in the details (`, SEARCH VECTOR INDEX <name>`, `, SEARCH FULLTEXT INDEX <name>`, `, SEARCH COMBINE (…)`),
  an index-backed start narrates the seek instead (ADR-0486) —
  `NodeIndexSeek` for an anchored-equality point read on a range-indexed
  pair, `NodeIndexSeekByRange` for a comparison window (and for a
  POINT-indexed `point.distance`/`point.withinBBox` window, the details
  reading `POINT INDEX <var>:<Label>(<prop>) WHERE <predicate>`, ADR-0838; A `STARTS WITH` on a range- or TEXT-indexed property narrates `NodeIndexSeekByRange` too (details `RANGE INDEX` or `TEXT INDEX <var>:<Label>(<prop>) WHERE <predicate>`; a TEXT-only pair serves the prefix from its trigrams); a `CONTAINS` or `ENDS WITH` on a TEXT-indexed property narrates `NodeIndexContainsScan` or `NodeIndexEndsWithScan` (details `TEXT INDEX <var>:<Label>(<prop>) WHERE <predicate>`), each with the index's candidate count as the estimate and the scan's strategy and batch facts kept ADR-0902.), the details
  reading `RANGE INDEX <var>:<Label>(<prop>) WHERE <prop> <op> <bound>`
  with a multi-element pattern's text after the line and the estimate
  the seek's own count, and `NodeByLabelSeek` for a per-row keyed lookup
  (LABS-1083) — an equality predicate on a range-indexed pair whose bound
  is a row expression, or a label disjunction served as the per-arm union
  of keyed postings, the details reading
  `RANGE INDEX <var>:<Label>(<prop>)` (one target per arm, no `WHERE`
  clause: the bound is per row; a lookup on several keys names every index it reads: one `(<prop>, <prop>)` target for a composite index the keys cover, or one target per index joined by ` INTERSECT ` when separate single-property indexes serve them (ADR-0942); a `MERGE` carries the same line in its details.) with no count of its own — an
  aggregation names its grouping keys, a
  `Create`/`Merge` carries its
  pattern text. `estimate` (`Option<PlanEstimate { rows, provenance }>`, `estimated_rows()` reads the rows) is filled at tree construction from the
  planner's own pricing ladder (ADR-0708) — the rows of a single pattern's
  start element (an index seek's count, a label's rows, a sampled or
  default-selectivity estimate), `None` where the ladder only ranks the
  element and for a multi-pattern clause. A `WITH`/`RETURN` projection
  over a node-only `MATCH` (or over an estimated projection) carries the rows it
  hands on: a grouping, aggregation or `DISTINCT` is priced from its keys'
  distinct counts (a node variable is its label's rows, `var.key` the key's
  distinct values) by the uniform-draw occupancy curve, and a literal
  `SKIP`/`LIMIT` caps it; the provenance is the weaker of the input's and
  `statistic`. A projection over an expanding `MATCH`, an unmeasured or
  expression key, a global aggregate or a `WITH … WHERE` has none.
  `provenance`
  (`EstimateProvenance`: `measured`, `sampled`, `statistic`, `defaulted`) names the
  ladder level, held with the rows as one fact; `metrics`
  (`Option<ClauseMetrics { rows (an `Option<u64>`: `None` when the engine did not count the operator's rows, ADR-0866), db_hits, memory_bytes, expression_built_bytes,
  peak_working_set_bytes, time_ns, reads, start, phases, batched, zone_skips, frontier, frontier_decline,
  memo, memo_kinds, intx }>` — `peak_working_set_bytes` is the peak live logical
  working set (in unrounded bytes, ADR-0871) retained by the operator above its
  entry baseline via ADR-0463's `WorkspaceCharge` meter, distinct from
  `memory_bytes` and `expression_built_bytes`, emitted as `PeakWorkingSetBytes`
  on the wire only when nonzero; the root `PlanNode` also carries
  `statement_peak_working_set_bytes: Option<u64>`, emitted as
  `StatementPeakWorkingSetBytes` when nonzero — `reads` is the
  `StoreReads` kind mix behind `db_hits` (hops / neighbor walks / node
  reads), `start` the `Option<WalkStart>` naming the walk's element,
  direction and reason class, both re-exported by this crate (LABS-369,
  ADR-0375), `phases` the `PhaseTimes` seek/walk split (LABS-448),
  `batched` whether the clause ran ADR-0468's batch scan/filter/project
  chain over `Chunk` — `true` only on a scan-shaped `MATCH` the chain
  took, `false` on every other operator and every shape it declined; the
  plan table's `Details` cell marks it `[batched]` and the wire emits
  `Batched` with the metric set when true — and `zone_skips` (LABS-645)
  how many conjunct-batch evaluations that chain's filter provably
  replaced with the correct empty survivor set: the chunk's derived
  per-column min/max zone showed the conjunct can hold for no value, so
  the row walk never ran. `0` on every operator the chain declined and
  every clause that skipped nothing; the `Details` cell marks it
  `[zone-skips N]` and the wire emits `ZoneSkips` with the metric set
  when nonzero — and `frontier`
  (ADR-0478) the `FrontierCounters` run set of the frontier-NFA QPP
  kernel — `edge_visits` (the incident-edge visits its walk budget
  caps, riding the neighbor-walk read kind), `levels` (BFS levels
  completed), `endpoints` (endpoints accepted) and `cells` (the
  (node, state) pairs the runs created) — summed over the
  clause's per-seed runs, plus the NFA rung's own facts (ADR-0516):
  `rearrival_work` (the re-arrival rule's spent work, the numerator of
  `FrontierCounters::budget_fraction`, spent over the exported
  `REARRIVAL_WORK_BUDGET` constant), `memo_hits`/`memo_misses` (the
  rule's verdict-table asks answered without and with a search) and the
  admission asks by verdict — `representative_proofs`
  (representative-chain proof), `search_proven`, `search_disproven`
  and `declined_exhausted` (the budget's cut, ADR-0516): all zero on
  every clause the family declined, `levels > 0` marking the engaged
  operator, whose `Details` cell reads
  `[frontier edges=N levels=L endpoints=P cells=C]` and
  `[frontier-rule budget=F memo-hits=H memo-misses=M
  representative-proofs=R search-proven=SP search-disproven=SD
  declined-exhausted=DE]` while the wire emits the ten integers
  (`FrontierEdges`, `FrontierLevels`, `FrontierEndpoints`,
  `FrontierCells`, `FrontierMemoHits`, `FrontierMemoMisses`,
  `FrontierRepresentativeProofs`, `FrontierSearchProven`,
  `FrontierSearchDisproven`, `FrontierDeclinedExhausted`) together with
  the `FrontierBudgetFraction` float with the metric set when engaged —
  and `frontier_decline` (ADR-0516, ADR-0582) the typed reason the frontier
  rung did not serve the clause (`FrontierDeclineReason`, re-exported by this crate
  beside `FrontierCounters` and `PhaseTimes`; `as_str` names the reason):
  either `Run(FrontierRunDecline)` (ADR-0516) — the rung ran and fell
  through: `RearrivalBudget`, the re-arrival budget's exhaustion,
  `TableBudget`, the sparse tables' allocation ceiling (ADR-0521), or
  `ShortCap`, a capped run that ended before its cap filled (its
  pair-level witnesses cannot answer the full-enumeration question the
  cap admitted); the counters above stay recorded beside it — or
  `Plan(FrontierDecline)`
  (also re-exported) — a plan-time gate kept the clause off the rung, the
  counters zero: `Conjunct` (a `WHERE` conjunct outside the boundary
  vocabulary), `NfaShape` (the pattern does not compile to the NFA, e.g.
  an untyped hop), `Cost` (the cost gate priced the clause output-bound),
  `FullEnumeration`, `PathCount`, `OrderedCap`, `PathConsumer` (the
  statement's consumer needs every row or the path multiset), `Mode`,
  `CarryingRow`, `PinnedBinding`, `NestedSpine`, `AllReduceGroup`,
  `GuardedGroup`, `MultiplePatterns`. Recorded for a clause that has one
  quantified pattern and whose family the diagnostic switch has not stood
  down; `None` on every clause the rung served and on every clause it
  never considered. The `Details` cell marks it
  `[frontier-declined conjunct]` (the kebab-case name) and the wire emits
  `FrontierDeclineReason` with the metric set when present — and `memo`
  (ADR-0654) the `MemoCounters` of the expression memos the operator's
  stage ran (ADR-0640's per-memo facts summed): `probes` (table lookups,
  warm-up inputs not counted), `hits`, `inserts`, `refused` (answers a
  byte ceiling or the retained meter turned away), `bytes` (the tables'
  allocation when read — its own figure, never part of `memory_bytes`,
  and `0` for a memo that gave up and dropped its table) and
  `disabled_count` (how many of the memos gave up at their hit-rate
  review). The datetime-constructor memo serves any expression, so its
  sums attach to the plan root instead, added to the root's own, and
  `memo_kinds` (`MemoKindsWire`, empty on every other operator) names the
  memo types behind the root's sums (`node-label`, `datetime`). All zero
  on every operator that probed no memo; the `Memo` table column reads
  `hits/probes` (`*`-suffixed when `disabled_count > 0`) and the wire
  emits `MemoProbes`, `MemoHits`, `MemoInserts`, `MemoRefused`,
  `MemoBytes`, `MemoDisabledCount` together with the metric set only when
  `probes > 0`, plus the root's `MemoKinds` list of names) — and `intx`
  the `CALL { … } IN TRANSACTIONS` batch facts the `CallSubquery`
  operator reports (ADR-0681): `batches` (transactions the arm ran),
  `committed`, `rolled_back` (the per-batch failure the `ON ERROR` policy
  handled), and the per-batch maxima — `peak_input_rows_bytes` (the
  largest input batch's retained row bytes), `peak_output_rows_bytes`
  (the largest installed output's), `peak_scratch_bytes` (the most
  scratch one batch created — entities, adjacency and property state,
  the redo log excluded) and `peak_wal_bytes` (the most redo-log bytes
  one batch carried at its commit — the WAL payload it wrote). All-zero
  on every other operator and on an arm that ran no batch; the `Details`
  cell marks the operator `[in-tx batches=N committed=M rolled-back=K]`
  and `[in-tx-peak …]` and the wire emits `InTxBatches`, `InTxCommitted`,
  `InTxRolledBack`, `InTxPeakInputRowsBytes`, `InTxPeakOutputRowsBytes`,
  `InTxPeakScratchBytes`, `InTxPeakWalBytes` together with the metric set
  only when `batches > 0`. The same operator's plan children are the
  body's operators (EXPLAIN and PROFILE both): each body clause renders
  as a child behind the pipeline's data-flow child, carrying no metrics
  of its own — the body runs inside the operator's batch, so its work is
  the operator's record. A plain `CALL { … }` body and a top-level
  conditional's `WHEN` branches and `ELSE` render the same way, in written
  order (ADR-0901)) is
  `None` on every EXPLAIN node and stamped on every clause-granularity
  node the dispatch loop executed on a PROFILE run (ADR-0344). `kernel`
  (`Option<KernelRung>`, LABS-1117) names the traversal rung that served
  the clause's `MATCH` walk — `Chain { hops }`, `HubStar`, `FrontierNfa`,
  `ShortestRoute`, or `Walker` — `None` for every clause with no `MATCH` operator (a
  non-`MATCH` clause, a folded `MATCH`, a nested `MATCH`) and for a
  `MATCH` the batch chain answered (`batched`); a `SEARCH` `MATCH` reports
  `Walker`; the `Details` cell marks
  it `[kernel …]` and the wire emits `KernelRung` (plus `KernelHops` for
  the chain) with the metric set when present. `vector_scan`
  (`relate::VectorScanCounters`, ADR-0424; example: [PROFILE vector-scan path](examples/profile_vector_scan.md)) counts the vector
  similarity scans the clause ran by serving path — `companion` (the binary
  companion's prune and exact rerank; approximate ids, exact scores, recall
  set by the expansion factor, ADR-0801) and `value_scan` (the exact `Value`
  sweep it declines to; the packed `f32` matrix was deleted, ADR-0786), with
  `filter_first` counting the sweeps the filter-first pre-filter served
  (ADR-0892, ADR-0894) — the exact sweep's fused arm or the companion's
  survivor-mask arm (ADR-0893) — `0` beside a nonzero `value_scan` or
  `companion` is the score-first decline; all zero on every clause that ran no scan, and the
  wire emits `VectorScanValue`, `VectorScanCompanion` and
  `VectorScanFilterFirst` together with the metric set when any is nonzero.
  EXPLAIN states the static half: an eligible filtered search's MATCH
  operator carries `filter-first: eligible` in its details (ADR-0894), and
  a `COMBINE` marks each eligible vector source `(filter-first: eligible)`
  inside its own `COMBINE (…)` details text (ADR-0897). `fulltext_scan`
  (`relate::FulltextScanCounters`, ADR-0897) counts the fulltext scans the
  clause ran by their work facts — `postings_read`, `docs_scored`,
  `corpus_warm` (a cache or memo hit), `corpus_delta` (an exact-term hit ranked
  from the stale cached corpus plus the documents edited since it was built, no
  build; ADR-0973), the build outcomes `corpus_cold` (the
  first build of the index in the shared cache), `corpus_rebuilt` (a rebuild
  after a write) and `corpus_statement_built` (the statement built its own
  corpus because the shared cache could not serve its snapshot; ADR-0930;
  `corpus_builds()` is their sum, which the plan document spells as the derived `corpus_built`), and the builds' work — `corpus_documents`
  and the nanoseconds of the `build_enumerate_ns`, `build_read_tokenize_ns`
  and `build_assemble_ns` phases (`0` when no build ran; a phase that ran
  reports at least `1`; example: [PROFILE a fulltext corpus
  build](examples/profile_fulltext_corpus.md)) — all zero when none ran, the
  wire emitting the twelve `FulltextScan*` keys (`FulltextScanPostingsRead`,
  `FulltextScanDocsScored`, `FulltextScanCorpusWarm`, `FulltextScanCorpusBuilt`
  (derived, `corpus_builds()`), `FulltextScanCorpusCold`,
  `FulltextScanCorpusRebuilt`, `FulltextScanCorpusStatementBuilt`,
  `FulltextScanCorpusDelta`, `FulltextScanCorpusDocuments`, `FulltextScanBuildEnumerateNs`,
  `FulltextScanBuildReadTokenizeNs`, `FulltextScanBuildAssembleNs`) together
  when any scan fact is nonzero. `combine` (`relate::CombineProfile`, ADR-0897; example: [PROFILE a COMBINE](examples/profile_combine.md); per-source `SCORE AS` result columns, ADR-0953: [Per-source scores in a COMBINE](examples/combine_source_scores.md)) is the `COMBINE`
  clause's record: `sources` holds one `CombineSourceRecord` per source in
  first-seen order — `path` (the 0-based ordinal, prefixed by every enclosing
  source's ordinal for a nested `COMBINE`), `index` (absent on a nested
  combine), `candidates` (the fetched list's length summed over input rows)
  and `scan`, a `CombineSourceScan` — `Vector(VectorScanCounters)` (the
  serving path of that source's scans), `Fulltext(FulltextScanCounters)` or
  `Combine` (a nested combine carries no scan; its inner sources do), with
  `kind()` naming `vector`, `fulltext` or `combine` — beside `fused_entries` (the fused set's size) and
  `fused_bytes` (the bytes the fused maps charged to the workspace, `0` when
  no memory ledger is installed), both summed over input rows; empty on every
  clause that ran no `COMBINE`. The wire emits `CombineFusedEntries`,
  `CombineFusedBytes` and a `CombineSources` list of maps together when a
  `COMBINE` ran; each entry carries `Source` (dot-joined path, `"1.0"`),
  `Kind`, `Index`, `Candidates` and the `VectorScan*` or `FulltextScan*`
  group of its kind, spelled with the node-level keys. `PlanNode::pattern_engine`
  (`Option<relate_executor::PatternEngine>`, LABS-1117) carries the
  store's static `RELATE_PATTERN_ENGINE` mode on every `MATCH` operator,
  EXPLAIN included (the wire `PatternEngine` arg) — the runtime rungs
  are operator-internal choices, so the plan can state the mode while
  `kernel` states what actually ran. The tree itself is only
  ever constructed on the
  EXPLAIN/PROFILE path, so a plain query pays nothing for it. `id` is the
  pre-order number (parent before children) the text `Id` column and the
  wire form's `args.Id` both read; the engine stamps it when it builds the
  tree, and a hand-built tree stamps its own with `PlanNode::assign_ids`
  (`PlanNode::new` is the one constructor — it starts `estimated_rows` at
  `None`, `id` at `0` and `warnings` empty). `warnings`
  (`Vec<PlanWarning>`) carries the typed warnings detected at tree
  construction: `PlanWarning::CartesianProduct` (a multi-pattern `MATCH`
  whose patterns share no join anchor), `PlanWarning::AllNodesScan`
  (a label-less scan while the store carries a property index, and no
  `SEARCH` supplies the node's binding — a SEARCH-driven start reads the
  index, never the node store; it carries no payload — the message advises
  a label),
  `PlanWarning::LabelDisjunctionScan { indexes }` (a folded label
  disjunction no seek serves, LABS-1083 — the scan answers per disjunct
  label; `indexes` names the predicate's own per-label `:Label(property)`
  pairs, e.g. `:Model(id), :Source(id)`, as the suggestion), and —
  `PROFILE` only — `PlanWarning::EstimationMiss` (an operator whose
  estimate overshoots its actual rows by 10x or more, the same policy that
  flags the `Est/Actual` cell with `!`). A hand-built tree attaches its
  own with `PlanNode::with_warnings`. `PlanWarning::severity()`
  is the severity of that notification kind (ADR-0916), the value the wire
  entry's `severity` carries, so the plan and the notification list agree.
  `PlanWarning::notification_kind()`
  names the `NotificationKind` each variant projects to — the one mapping
  the EXPLAIN/PROFILE derivation reads, and the three kinds are exactly
  the `PlanWarning` side of `NotificationKind::is_plan_warning()`.
- Plan text is rendered **at the boundary**, never in the engine
  (ADR-0359): the engine emits the tree only, and the removed
  `PlanNode::render_lines`/`render_with`/`render_lines_for_statement`/
  `render_header_for_statement` (and `PlanRenderOptions`) have no
  successors here. The one plan layout is `relate-formatter`'s
  `plan_text_lines(tree, echo)` — the `Query:` echo header (the
  statement's one `EXPLAIN`/`PROFILE` preamble keyword stripped by the
  engine, stamped on the tree as `statement_echo`, then
  whitespace-collapsed) plus the `Plan:` marker and the boxed operator
  table (`| +` tree glyphs, per-column borders) — with the header pieces
  `plan_header_lines(echo)` and the boundary's text entry
  `plan_text_of(tree)` (the engine's own wire form crossed once, then
  this layout) serving a text-only consumer. The table-mode composition —
  the same text
  followed by the one `Notifications:` block (ADR-0363 decision 8) — is
  the formatter's internal plan arm, not a public function: the data table
  goes to the main writer and that composition goes to the diagnostic
  writer, so one owner routes the plan. The prebuilt header means the
  renderer never re-derives it from an echo, so the bundle's facts cannot
  desync. `Formatter::format_with(data,
  diagnostics, columns, rows, meta)` is that two-writer entry point —
  every non-table mode ignores `diagnostics` and carries its plan payload
  on `data` — while `Formatter::format(w, columns, rows, meta)` is the
  one-writer form whose diagnostics are `w` itself (the CLI's machine
  modes and every embedded caller). The CLI, Bolt and HTTP read the
  boundary's one composition (`relate-formatter`'s `plan_wire` module:
  render the text, then decorate through `to_neo4j_value`) every
  plan-carrying surface shares, so the rendering and the decoration cannot
  drift — Bolt through `plan_presentation(tree)`, the engine `Value` form
  its packer reads, the CLI and HTTP through `plan_wire_forms(tree)`, the
  same composition with both forms crossed to the model value once inside
  (ADR-0628), and a text-only consumer through `plan_text_of(tree)`. The
  composition takes the engine's `PlanNode` because it must call the
  engine's decorator, while the renderer itself keeps the wire-value
  contract. An embedded consumer that wants plan text depends on the
  formatter crate (`relate-formatter` is a surface crate — not available
  to, and not used by, the engine).
- `PlanNode.role: Option<ChildRole>` — the one owner of "this node is not
  its parent's data-flow child", `None` on every real operator. The two
  roles are mutually exclusive by construction, so the field is one
  `Option`:
  - `ChildRole::Fused(FusedChild)` (ADR-0622) — a display-only fused
    virtual child: the seek step or one `Expand` hop step nested under a
    seek-started `MATCH` that has at least one relationship.
    `FusedChild { parent: usize, metrics: Option<FusedChildMetrics> }`
    keeps the fused parent's operator id and the step's measured pair
    together, so a flag without a parent is unrepresentable.
    `FusedChildMetrics { seek_ns, node_reads }` is the seek step's only
    measured data on a PROFILE tree; a hop step and every EXPLAIN child has
    `metrics: None`, and a fused child never carries the parent's
    `PlanMetrics` (rows, time, db hits, memory). On the wire (`to_value`)
    the fact is `args.FusedInto` (the parent id) and, on the seek step,
    `args.SeekTimeNs` + `args.NodeReads`; `relate_model::wire::plan_node_wire`
    parses them and rejects any half-state. Build one with
    `PlanNode::with_fused(parent, metrics)`; `PlanNode::fused()` reads it
    back.
  - `ChildRole::Body { parent }` (ADR-0681, ADR-0901) — the root of a
    `CALL { … }` body subtree (batched or plain) the `CallSubquery`
    operator renders as its children, or of one `WHEN`/`ELSE` branch
    subtree of a `Conditional`; `parent` is the operator's id. On the wire
    (`to_value`) the fact is `args.BodyOf` (the parent id), and the agent
    plan document carries it as `body_of` (`null` where absent);
    `PlanNode::body_of()` reads it back.
  `PlanNode::executed_children()` yields the children whose `role` is
  `None` — the one skip policy for a walk reading executed operators or
  metrics, so a fused step or a body operator is never counted or laid out
  as a child of the statement's own pipeline.
- `PlanNode::to_neo4j_value(plan_text)` — the Neo4j-facing plan value
  (ADR-0357), called on a result's plan root: the machine-native form
  decorated with the root args Neo4j's plan carries —
  `string-representation` (headed by the `Cypher`/`Planner`/`Runtime`
  lines tooling parses, then the caller's rendered plan text), `version`
  (the Cypher language version the statement ran under, `25`, ADR-0882), the
  `planner`/`planner-impl`/`planner-version` and
  `runtime`/`runtime-impl`/`runtime-version` identity args (named honestly
  `relate`, never Neo4j's `COST`/`SLOTTED`) and `Memory` (the root's
  row-materialization bytes) — with `EstimatedRows` mirrored as Neo4j's
  float. `plan_text: Option<&str>` is the surface's rendering of the plan
  (ADR-0359: the boundary renders it through `relate-formatter`'s
  `plan_text_of`); the engine only heads it with the identity block.
  `None` leaves `string-representation` off — what a consumer with no
  text rendering (a machine-mode consumer) asks for. It is the one
  decoration every surface calls at its boundary before converting the
  value to its own wire type, so the plan metadata cannot drift between
  Bolt, the HTTP Query API and the CLI's machine modes. `to_value` stays
  the undecorated engine form — the typed table/speedscope renderers walk
  it, so the float mirror never reaches their engine-form accessors. Either
  form crosses to the model value inside the boundary's one plan-wire
  composition (`plan_wire_forms`), through
  `relate::plan_value_to_cypher` — the plan-wire bridge conversion that
  does not ride the ADR-0462 data-value depth cap (the plan tree's depth
  scales with the statement's clause count) but carries its own
  walk-sized budget, `relate::MAX_PLAN_WIRE_DEPTH` (1 000 container
  levels). Every plan-crossing boundary gates on the budget FIRST, from
  the typed tree — `PlanNode::ensure_plan_wire_budget`, an iterative
  depth probe, no build — so the recursive producer builds
  (`to_value`/`to_neo4j_value`) never run on a past-budget plan; the
  typed tree's own `Drop` is an iterative drain, so a deep plan drops
  stack-flat wherever the caller's result drops; past it the crossing —
  and every composition and projection over it, including
  `query_result_to_wire`'s `plan` member — fails with the typed capacity
  refusal whose text states the scope (the statement itself executed;
  only its plan document is refused);
  [ADR-0628](../../adr/0628-plan-wire-conversion-uncapped.md).

- On a PROFILE tree an operator an index served names it in `Details`: `served by :Person(name)` for a RANGE or TEXT index, `served by <index name>` for a POINT, FULLTEXT or VECTOR index, the same for every spelling of the predicate; an operator no index served carries no such text (ADR-0957).
- `QueryResult.plan: Option<Box<PlanArtifacts>>` — the plan artifact stamped on
  the result when the statement was `EXPLAIN` **or `PROFILE`**; its `root` is
  the structured tree (ADR-0344 phase 2 + metric fields: the PROFILE tree
  carries per-operator metrics
  — `rows` produced, `time_ns` elapsed, `db_hits` store accesses (hop
  expansions + neighbor walks + node-store reads — every node a scan examines or
  index posting read, ADR-0567; LABS-375),
  `memory_bytes` row-materialization bytes, `expression_built_bytes` the
  ADR-0463 construction-work telemetry (bytes the clause built, never an
  enforcement total; one over-cap allocation is refused) — on every
  clause-granularity node the dispatch loop executed), and its
  `notifications` is the list
  [Query notifications](#query-notifications-adr-0363) describes.
  `None` on every plain run — and on a `PROFILE` whose post-run estimates
  read is refused because the store was poisoned while the statement ran:
  that refusal leaves the executed rows untouched, so the result rides
  un-enriched rather than as an error that would discard it. The
  machine-native form is
  `PlanNode::to_value()` — a `Value::Map` in Neo4j's structured-plan
  field shape (`operatorType`, `args` with `Id`/`Details`/`EstimatedRows`,
  `PeakLogicalBytes` on the root when admission produced a receipt
  (ADR-0501), `StatementPeakWorkingSetBytes` on the root when nonzero
  (ADR-0871), and — on profiled nodes — `Rows`/`TimeNs`/`DbHits`/`MemoryBytes`/
  `ExpressionBuiltBytes` emitted together (plus `PeakWorkingSetBytes` when
  nonzero, ADR-0871),
  `identifiers`, `children`, and — on warned nodes — a `warnings` list
  of the warning maps, `EstimationMiss`/`CartesianProduct`/`AllNodesScan`/
  `LabelDisjunctionScan`, each `{name, severity}` plus `index` when it
  carries a payload — `severity` is the matching notification's, ADR-0916), numbered pre-order globally, the same ids the
  plan table's `Id` column shows — so consumers that already read
  Neo4j plans read this engine's plans unmodified. `PlanNode::is_profiled()`
  classifies the tree: `true` exactly on `PROFILE` trees — `EXPLAIN` never
  stamps metrics, `PROFILE` stamps them on every executed clause operator —
  the one classification fact every surface reads to pick its summary key
  (`plan` vs `profile` on Bolt, `queryPlan` vs `profiledQueryPlan` on the
  HTTP Query API), pinned by the engine test
  `is_profiled_classifies_explain_from_profile`
  (`relate/relate/tests/integration/explain_profile.rs`).

See the [plan-tree example](examples/plan_tree.md) and the
[PROFILE memo-counters example](examples/profile_memo.md).

## Query notifications (ADR-0363)

`QueryResult::notifications()` is the flat notification list derived with the
plan tree, stored on the result's `PlanArtifacts` beside that tree: `EXPLAIN`
and `PROFILE` populate it, every plain run leaves it empty because no tree is
built there (ADR-0363 decision 3) — except a schema statement that applied
nothing (`CREATE … IF NOT EXISTS` over an existing object, `DROP … IF EXISTS`
of a missing one), whose `00NA0`/`00NA1` entry rides the result itself
(ADR-0876). The list cannot exist without the tree,
so "notifications without a plan" is unrepresentable. The list is
deterministic (ADR-0363 decision 6): the operator-scoped entries follow the
tree's pre-order (the `Id` column's order), then the statement-scoped entries
follow by category (`UNRECOGNIZED` before `DEPRECATION`), then code, then
description, and identical `(kind, description)` pairs collapse to the first.

Each entry is a `relate::Notification` (the `relate-model` record
re-exported at the crate root; `NotificationKind`, `NotificationSeverity` and
`NotificationCategory` are re-exported beside it, so consumers never need the
`relate-model` crate for the vocabulary):

- `kind() -> NotificationKind` — the vocabulary row. The kind supplies the
  metadata, so a record never duplicates it:
  `code() -> &'static str`, `gql_status() -> &'static str`,
  `title() -> &'static str`, `severity() -> NotificationSeverity` and
  `category() -> NotificationCategory` (both with `as_str()` giving the wire
  spelling, `INFORMATION`/`WARNING` and `PERFORMANCE`/`UNRECOGNIZED`/
  `DEPRECATION`/`SCHEMA`/`HINT`), and `remedy() -> &'static str` (the kind's canonical
  remedy).
- `description() -> &str` — the instance detail (the unknown name, the index
  text, the warning message).
- `remedy() -> &str` — the effective remedy: the instance-specific action
  when the detector supplied one (`with_remedy`), else the kind's canonical
  remedy.
- `operator_id() -> Option<usize>` — the raising operator's `PlanNode.id`,
  present on operator-scoped kinds only.

The vocabulary is the one table in `relate_model::wire`
(`NotificationKind`, ADR-0363 decision 1): the operator-scoped
`CartesianProduct` (`Neo.ClientNotification.Statement.CartesianProduct`,
`03N90`), `UnboundedVariableLengthPattern` (`03N91`), `AllNodesScan`
(`Relate.Notification.Statement.AllNodesScan`, `03C90`), `MissingIndex`
(`03C91`), `EagerAggregation` (`03C92`), `EstimationMiss` (`03C93`) and
`LabelDisjunctionScan` (`Relate.Notification.Statement.LabelDisjunctionScan`,
`03C94`, LABS-1083), plus
the statement-scoped `UnknownLabelWarning` (`01N50`),
`UnknownRelationshipTypeWarning` (`01N51`), `UnknownPropertyKeyWarning`
(`01N52`),
`DeprecatedFunction`/`DeprecatedProcedure`/`DeprecatedRelationshipTypeSeparator`
(`FeatureDeprecationWarning`, `01N01`), `CallSubqueryWithoutScope`
(`01N00`) and `ParameterMissing` (`01N60`). The three existing `PlanWarning`
variants project to their rows by
an exhaustive match; their message text is the notification description, so
the plan table's warnings column/footer and the list cannot drift. `EstimationMiss` is
`PROFILE`-only: it needs actual rows.

### Statement-scoped notifications

The statement-scoped kinds have no operator to attach to, so they carry no
`operator_id`. Their triggers and remedies are the ADR-0363 decision 5 rows:

| kind | code | GQLSTATUS | trigger | remedy |
| --- | --- | --- | --- | --- |
| `UnknownLabelWarning` | `Neo.ClientNotification.Statement.UnknownLabelWarning` | `01N50` | A **read** node pattern names a label absent from the store catalog. | Check the spelling; the label exists after the first write that creates it. |
| `UnknownRelationshipTypeWarning` | `Neo.ClientNotification.Statement.UnknownRelationshipTypeWarning` | `01N51` | A **read** relationship pattern names a type absent from the store catalog. | Check the spelling; the type exists after the first write that creates it. |
| `UnknownPropertyKeyWarning` | `Neo.ClientNotification.Statement.UnknownPropertyKeyWarning` | `01N52` | A **read** property access or a **read** pattern property map names a key the store has never stored. | Check the spelling; the key exists after the first write that sets it. |
| `DeprecatedFunction` | `Neo.ClientNotification.Statement.FeatureDeprecationWarning` | `01N01` | A function call resolves to a function catalog entry whose `deprecated_by` is `Some` (`id()`, and the misspelled legacy aggregate pair `stdev_pop`/`stdev_samp`). One notification per call site; an alias-resolved call site is read from the plan's alias-rewrite record, because the lowering rewrote its name to the display spelling (ADR-0918). | The remedy renders the replacement identifier (`id(n)` → `elementId`); the catalog's display prose is never backticked. |
| `DeprecatedProcedure` | `Neo.ClientNotification.Statement.FeatureDeprecationWarning` | `01N01` | A `CALL` resolves to a procedure registry signature whose `deprecated_by` is `Some` (e.g. `db.index.vector.queryNodes`). A registered procedure of the same name shadows the built-in, as it does for execution. | The remedy names the replacement for what it is: an identifier or a clause (`SEARCH`). |
| `DeprecatedRelationshipTypeSeparator` | `Neo.ClientNotification.Statement.FeatureDeprecationWarning` | `01N01` | A `MATCH` relationship type list is written with the deprecated `\|:` separator (`[:R\|:T]`); one notification per occurrence, rendering the written and the replacement spelling. | Separate the relationship types with a single bar: `[:R|T]` instead of `[:R\|:T]`. |
| `CallSubqueryWithoutScope` | `Neo.ClientNotification.Statement.FeatureDeprecationWarning` | `01N00` | A `CALL { … }` subquery lowers to `CallScope::None`. The scoped forms `CALL (n) { … }` and `CALL () { … }` do not fire. | Add the scope clause the body imports: `CALL (n) { … }`, or `CALL () { … }` when it imports nothing. |
| `ParameterMissing` | `Neo.ClientNotification.Statement.ParameterMissing` | `01N60` | An `EXPLAIN`ed statement references a parameter the caller did not supply (`relate_planner::plan_missing_parameters` — the ADR-0308 predicate). The plain path refuses the statement instead (ADR-0308), and `PROFILE` refuses it too, so the notice is `EXPLAIN`-only. The predicate reads the IR expression walks, which treat the catalog/admin clause family as a leaf (`Clause::Catalog` — the over-approximation documented on `expr_vars`), so a parameter appearing only inside a `SHOW` or index-DDL clause is not seen here; the executor refuses that statement at run time instead. | Supply the parameter(s): without them the statement can only be planned, never run. |

The detectors read the facts the existing surfaces already expose, never a
second vocabulary (ADR-0363 decision 5):

- labels and relationship types read the statement view's `labels` /
  `rel_types` sets (the committed catalog plus an explicit transaction's
  scratch writes), the same names `db.labels` and `db.relationshipTypes`
  project and every write (and every checkpoint/WAL restore) records;
- property keys read the statement view's interner (committed plus scratch),
  a **superset** of the keys `db.propertyKeys` walks. Every stored key is interned on CREATE/SET/MERGE
  and again on checkpoint/WAL restore, so a key the store has never held is
  absent — a miss is a true miss and the warning never fires for a stored
  key. Labels, relationship types and the internal `ts` key share the
  interner and a removed key stays interned, so a hit can suppress a
  warning (a false negative) but can never invent one;
- deprecations read the function catalog's `deprecated_by` option
  (`SHOW FUNCTIONS`) and the procedure registry's
  `ProcSignature.deprecated_by` option (`SHOW PROCEDURES`) through the
  typed `builtin_function_deprecation` / `builtin_procedure_deprecation`
  lookups; `None` means not deprecated, and there is no parallel list of
  deprecated names. An alias-resolved call site never reaches the lookup
  through the expression walk — the lowering rewrote its name — so those
  sites are read from the plan's alias-rewrite record and take the same
  one lookup against their authored spelling (ADR-0918).

**Write-clause scope (ADR-0363 decision 13).** The three `Unknown*Warning`
kinds are derived only from read-side evidence: the labels, relationship
types and pattern property keys of `MATCH` patterns (including patterns
nested in pattern predicates, comprehensions and `shortestPath`) and read
property accesses (`n.key`, `expr { .key }`). A `CREATE`/`MERGE` target
pattern contributes nothing — its names are the statement's own output — and
a `SET`/`REMOVE` property target contributes nothing for that target key,
while a read on the right-hand side (`SET n.key = n.other`) still does. A
mixed statement still reports its read half: `MATCH (n:Persn) SET n.name =
'Ada'` reports 01N50 for `Persn` and nothing for `name`, and a fresh
`CREATE (:Person {name: 'Ada'})` reports neither 01N50 nor 01N52.

**Names the statement wrote earlier (ADR-1059).** A label, relationship type
or property key that a `CREATE`/`MERGE` pattern, a `SET n.key`, the literal
keys of `SET n = {…}` / `SET n += {…}`, or a `SET n:Label` wrote earlier in
the same statement is not evidence for a later read of it:
`CREATE (n:Parity {name: 'a'}) RETURN n.name` reports no 01N52, in `EXPLAIN`
and `PROFILE` alike. A read that comes before the write (`MATCH (n:Ahead)
CREATE (:Ahead)`) and a misspelt read nothing in the statement writes
(`… RETURN n.nmae`) still report.

`UnknownLabelWarning`, `UnknownRelationshipTypeWarning` and
`UnknownPropertyKeyWarning` are emitted at most once per unknown name per
statement. The deprecation rows are 01N01 because every deprecated catalog
entry currently names a replacement; the vocabulary has no 01N02 row yet.

### Operator-scoped non-warning notifications

The three operator-scoped kinds that are **not** plan warnings (ADR-0363
decisions 4 and 8) derive from the tree's pattern/operator/estimate facts at
tree construction, carry their operator's `PlanNode.id`, and appear only in
`QueryResult::notifications()` — the plan table's `Warnings` column and footer
keep `CartesianProduct`, `AllNodesScan`, `LabelDisjunctionScan` and
`EstimationMiss`, so no kind is
rendered twice:

- `UnboundedVariableLengthPattern` (`Neo.ClientNotification.Statement.UnboundedVariableLengthPattern`,
  `03N91`, INFORMATION/PERFORMANCE) — a variable-length relationship
  pattern or quantified path group with no upper bound (`[:R*]`, `[*1..]`, a
  quantified group with `max: None`) that plans as an `Expand`. The
  description names the pattern text, and the canonical remedy asks for a
  bound (`[:R*1..5]`) or a selective endpoint/label predicate plus `LIMIT`.
  A bounded `[:R*1..3]` does not fire.
- `MissingIndex` (`Relate.Notification.Statement.MissingIndex`, `03C91`,
  INFORMATION/PERFORMANCE) — a label pattern with an equality property
  predicate the planner folded into the node's properties (`WHERE n.email =
  $e` or an inline `{email: $e}`) while no RANGE index serves that
  `(Label, property)` pair. Coverage is the typed executor read: a composite
  index covers every component (the executor materializes and seeks each
  one), a relationship index serves no node pair, and a property name is
  never split on a comma. The description names
  the label and property,
  and the instance remedy overrides the canonical text with the exact
  runnable statement
  `CREATE INDEX relate_<Label>__<property> FOR (n:<Label>) ON (n.<prop>)`:
  the name preserves each name's case and escapes injectively rather than
  folding, so distinct `(label, property)` pairs never share the global
  index name: `_` becomes `_5f`, every other non-ASCII-alphanumeric byte
  becomes `_` plus two lowercase hex digits, and the two escaped parts are
  joined by a double underscore (`A-B` → `relate_A_2dB__x`, `A_B` →
  `relate_A_5fB__x`, `Order Item`/`ship-date` →
  `relate_Order_20Item__ship_2ddate`, `Person`/`email` →
  `relate_Person__email`). An escaped part never contains `__` (every
  underscore starts a three-character `_hh` escape), so after the fixed
  `relate_` prefix the first `__` is the separator and the split is
  unambiguous — `(A_, x)` (`relate_A_5f__x`) and `(A, _x)`
  (`relate_A___5fx`) stay distinct, as do case-variant labels.
  Unusual labels/properties are backtick-quoted with embedded
  backticks doubled. Keyword names are quoted too (``ON (n.`order`)``),
  because the property-name position rejects a clause keyword unquoted; the
  quoting rule is the parser's single policy
  (`relate_parser::token::quote_identifier`).
  Executing the remedy verbatim creates the index and the next
  `EXPLAIN` derives no `MissingIndex`.
- `EagerAggregation` (`Relate.Notification.Statement.EagerAggregation`,
  `03C92`, INFORMATION/PERFORMANCE) — an `EagerAggregation` operator whose
  input child's `estimated_rows` reaches `EAGER_INPUT_NOTIFICATION_ROWS`
  (`100_000`). The description names the input estimate and the threshold;
  the canonical remedy asks to reduce the rows reaching the aggregation
  with a selective predicate or a `LIMIT` before it.

The formatter's composed table-mode presentation — the bundle's tree
rendered through the one plan layout, followed by the `Notifications:`
block — is what `Formatter::format_with(data, diagnostics, columns, rows,
meta)` writes: the data table goes to `data`, the plan table and its block
go to `diagnostics`, so the block follows the table it annotates. `meta.kind`
(`StatementKind::Plain`, `Explain`, or `Profile`, built via
`StatementKind::of`) owns the `PlanPresentation`
(Neo4j-facing wire
value, engine-form tree, prebuilt header lines, notification list, the
result header's plan-derived query type), so the
table header comes from the bundle rather than a re-derived echo. Every
other mode ignores `diagnostics`; `Formatter::format(w, columns, rows, meta)`
is the one-writer form whose diagnostics are `w` itself.

Two wire forms exist (ADR-0363 decisions 9/11/12). Their serializers are
defined in the shared `relate_model::wire` module and re-exported at the
`relate` crate root beside `Notification`, so a consumer imports one
crate:

- `relate::notification_to_wire_json(&Notification)` — the
  engine-native entry: `code`, `gql_status`, `severity`, `category`,
  `title`, `description`, `remedy`, plus `operator_id` on operator-scoped
  kinds. `relate::notifications_to_wire_json(&[Notification])` renders
  the array.
- `relate::notification_to_neo4j_json(&Notification)` — the
  Neo4j-shaped entry: exactly `code`, `title`, `description`, `severity`,
  `category`; the remedy is appended to `description` as
  ` (remedy: <remedy>)`, and no `remedy` or `position` key ever appears.
  `notification_to_neo4j_entries(&Notification)` is its ordered-pairs form
  (`Vec<(&'static str, String)>`) for callers that build a protocol record
  key by key instead of re-reading a JSON object; both read the one key
  table, so Bolt and the HTTP Query API cannot drift.

`relate::query_result_wire_rows(&QueryResult) -> Vec<serde_json::Value>`
is the envelope's `rows` member on its own: one JSON object per row, keyed by
column name, byte-identical to the `rows` of `query_result_to_wire` for the
same result. A surface that renders rows itself (the CLI's MCP tool mount)
calls it instead of re-spelling the positional-row → named-row → wire-row
chain; its rustdoc carries a runnable example.

The shared success envelope (built by the one canonical
`relate_model::wire::response_envelope`, which
`execute_wire`/`run_script_wire`, the C ABI's
`query_result_to_wire`, and the MCP tool envelope use) always carries a
`notifications` array — empty on a plain run, never omitted — and the
per-phase timing split
`parse_ms` / `plan_ms` / `execute_ms` beside `elapsed_ms` (ADR-0491): the
statement's always-on PARSE / PLAN / EXECUTE window split, each phase
re-sourced from the result header through the same single Duration→ms
conversion as `elapsed_ms` (the one projection:
`relate::timing_stamp_ms(&QueryResult)` bundles the total and its
split into the `wire::TimingStampMs` the builder takes), so the three sum
to no more than the total (the inter-stage gaps stay in the total alone).

See the [notification example](examples/notifications.md).

## Batched global bulk writes (ADR-0209)

Auto-commit write statements whose plan is a *global bulk* shape — bare
`MATCH` patterns with no `WHERE`, `OPTIONAL`, or `SEARCH`, at most
pure-rename `WITH`s, and exactly one terminal write clause
(`DELETE`/`DETACH DELETE` of the matched variables, per-entity
`SET`/`REMOVE`, or `CREATE` without graph-sensitive expressions) — do not
run as one giant transaction. Relationship patterns must be directed
(`()-[r:T]->()`), and two of them in one `MATCH` clause must have
disjoint types: the batched cross product cannot reproduce an
undirected pattern's two orientations or the clause's relationship
uniqueness, so those shapes stay on the unbatched path. When the
estimated touched-entity count reaches the batching threshold, the
engine snapshots the matched entity id set and applies the write in
bounded batches, each batch its own WAL
commit (the same trade-off `CALL { } IN TRANSACTIONS` makes explicit).

Consequences:

- Memory stays bounded by the batch budget plus the matched id vectors,
  and no single WAL record approaches the per-commit WAL payload cap (256 MiB by default, `OpenOptions::wal_payload_limit`), so
  statements like `MATCH (n) DETACH DELETE n` on a dense store or a
  417×417 cross-product `CREATE` complete instead of exhausting memory.
- The success path is identical to the unbatched run: same final store
  state, same summed `QueryStats`, same (empty) result rows.
- The error path is not atomic: batches committed before a failure stay
  committed. The one exception is a non-`DETACH` node `DELETE`, whose
  `DeleteConnectedNode` check is preflighted across all targets before
  the first batch commits, so it fails with nothing written — as long as
  no concurrent writer commits a new relationship after the preflight
  snapshot; such a race surfaces `DeleteConnectedNode` mid-run with
  earlier batches committed. A non-`DETACH` `DELETE` mixing node and
  relationship targets is not eligible and keeps the unbatched path, as
  does any statement once a constraint exists (the batched run re-checks
  the catalog per batch and fails if one appears mid-statement).
- Statements on a catalog with constraints, inside an explicit
  transaction (`begin`/`commit`), or below the threshold keep the
  single-commit atomic path.

Two env vars tune the behavior (both default when unset or invalid, and
both are read once at `Database::open`, like the other engine knobs):
`RELATE_BULK_BATCH_THRESHOLD` (default `10000`, the estimated
touched-entity count at which batching engages) and
`RELATE_BULK_BATCH_BUDGET` (default `25000`, the estimated
touched-entity budget per batch). Set-but-invalid values fail open with a semantic error, like `RELATE_LOGICAL_GRAPH_SIZE_LIMIT`.

`RELATE_PLAN_SAMPLE_BUDGET` (ADR-0889) enables opt-in, deterministic,
fixed-seed walk sampling during pattern orientation when a pattern carries
high hop-degree skew (`max_degree / avg_degree >= 10.0`). Default `0`
(disabled); positive values are clamped to `1_000..=100_000` lookups.

### Cancel handle (ADR-0906)

```rust
use std::thread;
use std::time::Duration;
use relate::{Database, Error};

let db = Database::open(":memory:")?;
let mut conn = db.connect()?;
let handle = conn.cancel_handle();
let canceller = thread::spawn(move || {
    thread::sleep(Duration::from_millis(100));
    handle.cancel(); // never waits for the connection
});
match conn.query("UNWIND range(1, 2000000000) AS x RETURN count(x) AS n") {
    Err(Error::Cancelled) => {}
    other => panic!("expected a cancellation, got {other:?}"),
}
canceller.join().unwrap();
conn.query("RETURN 1 AS n")?; // the connection stays usable
# Ok::<(), Error>(())
```

### Statement timeout (ADR-0692)

The budget bounds the whole statement, planning included: a statement still being parsed, bound or planned when the deadline passes (or a host cancel arrives) is stopped the same way and returns the same error, not only one that is executing (ADR-0979); this includes the plan-only `classify` and `explain_plan`, which run under the connection's statement timeout.

```rust
use std::time::Duration;
use relate::{Database, Error};

let db = Database::open(":memory:")?;
let mut conn = db.connect()?;
conn.set_statement_timeout(Some(Duration::from_millis(200)));
match conn.query("UNWIND range(1, 2000000000) AS x RETURN count(x) AS n") {
    Err(Error::TimedOut { limit_ms: 200, requested: true }) => {}
    other => panic!("expected a timeout, got {other:?}"),
}
conn.set_statement_timeout(None); // the connection stays usable
conn.query("RETURN 1 AS n")?;
# Ok::<(), Error>(())
```

## Examples

Runnable examples live in [`relate/relate/examples/`](../../../relate/relate/examples/)
so cargo compiles and runs them in CI (`cargo run -p relate --example <name>`):

| Example | Shows |
| --- | --- |
| `create_match.rs` | open `:memory:`, create a node, match it back |
| `transaction.rs` | explicit multi-statement transaction (ADR-0028) |
| `create_index.rs` | `CREATE INDEX` / `SHOW INDEXES` / `DROP INDEX` |
| `memory_limit.rs` | `parse_memory_limit` SIZE parsing |
| `open_options.rs` | `Database::open_with` checkpoint timer + memory cap |
| `snapshot_json.rs` | JSON snapshot codec (ADR-0050) |
| `write_conflict.rs` | client-side `Error::Conflict` retry (ADR-0017) |
| `load_csv.rs` | opt-in root and custom bounded per-file read; run `cargo run -p relate --example load_csv` |
| `storage_lock.rs` | exclusive persistent open, typed contention error and reopen after drop; run `cargo run -p relate --example storage_lock` |
| `adopt_legacy_wal.rs` | offline operator-verified default-WAL adoption, reopen and reset; run `cargo run -p relate --example adopt_legacy_wal` |
| `decoder_snapshot.rs` | checkpoint and reopen Point/Vector and valid temporals, verify a failed temporal checkpoint preserves the previous JSON checkpoint, decode a v2 escaped map, reject direct/nested Geometry on v1/v2 snapshot open with contextual `Error::Storage`, and reject a malformed point |
| `graph_type_show_variants.rs` | `SHOW CURRENT GRAPH TYPE AS CONSOLIDATED` / `AS FLATTENED` under the display-variants row's typed opt-in (ADR-0638; the row is hidden, ADR-0756, so the typed field is the one opt-in); run `cargo run -p relate --example graph_type_show_variants` |
| `folder_codec.rs` | an in-process `FolderCodec` opens a folder of `*.names` files as a writable store, a `SET`/`CREATE` checkpoint rewrites the file, and the reopen keeps the codec's keys (ADR-0834); run `cargo run -p relate --example folder_codec` ([walkthrough](examples/folder_codec.md)) |
| `value_sharing.rs` | clones of String/List/Map/Vector results share their `Arc` payload; `.into()` / `Arc::new` parameters, `Arc::unwrap_or_clone` (ADR-0170); run `cargo run -p relate --example value_sharing` ([walkthrough](examples/value_sharing.md)) |

The [persistence writer and decoder examples](examples/decoder_formats.md) are
Rust doctests in `relate-model` and `relate-arrow`, run by
`cargo test --doc -p relate-model -p relate-arrow` in the Rust test job.
They include the public numeric-offset parser's valid and invalid inputs,
zoned Time, heterogeneous/named DateTime, subminute-offset and extreme
local-range failures, expanded-year near-boundary DateTime roundtrips, the
nested WKB SRID/depth boundary, 3D Point and inexact mixed-number fallbacks,
and external non-finite WKB rejection.
