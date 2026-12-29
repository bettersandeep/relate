//! The store-committed config file (ADR-0719) end to end through the
//! facade, on stores that carry no committed ontology: `relate.yaml` is
//! a directory-store fact, its declaration is one additive preview
//! source beside the variable and the typed opt-in, and every invalid
//! file refuses the open naming the file. On a markdown vault the
//! declaration drives the committed ontology's document half and the
//! locator relocates its file; the rest of that open tail lives in
//! `ontology_file_open_tail`.

use crate::common;
use common::rows::scalar_one;
use common::store::{opts, preview_rows, write_store_config};
use common::vault::{committed_vault, ONTOLOGY};
use relate::{Database, OpenMode, OpenOptions, SnapshotCodecKind, Value};

/// A markdown vault's open with no preview source of its own — the
/// shared test-store policy for the markdown codec.
fn vault_opts() -> OpenOptions {
    opts(SnapshotCodecKind::Markdown)
}

/// Every open in this suite goes through the env seam, the binary's one
/// test-store open path, so no sibling test's environment pin reaches it.
fn open(dir: &std::path::Path, opts: OpenOptions) -> relate::Result<Database> {
    common::env_seam::try_open(dir.to_str().unwrap(), opts)
}

/// The config is a directory-store fact, not a markdown one (ADR-0719
/// decision 1): a native store's root — committed before the store's
/// first open — carries the declaration, and the gated family runs.
#[test]
fn a_native_store_resolves_its_declared_surface() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(dir.path(), "version: 1\npreview:\n  - ontology\n");
    let db = open(dir.path(), OpenOptions::default()).unwrap();
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);
    let mut conn = db.connect().unwrap();
    assert_eq!(
        scalar_one(
            &mut conn,
            "SHOW PROCEDURES YIELD name WHERE name STARTS WITH 'db.ontology.' RETURN count(*)"
        ),
        Value::Int(4)
    );
}

#[test]
fn a_config_omitting_version_defaults_to_format_version_one() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(dir.path(), "preview: [ontology, ontology-tools]\n");
    let db = open(dir.path(), OpenOptions::default()).unwrap();
    assert_eq!(
        preview_rows(&db),
        ["relate.preview.ontology", "relate.preview.ontology-tools"]
    );
    let mut conn = db.connect().unwrap();
    assert_eq!(
        scalar_one(
            &mut conn,
            "SHOW PROCEDURES YIELD name WHERE name STARTS WITH 'db.ontology.' RETURN count(*)"
        ),
        Value::Int(4)
    );
}

/// The union (ADR-0719 decision 3) across the typed and store sources:
/// each adds, none removes — the store declares one feature, the typed
/// opt-in another, and the open resolves both.
#[test]
fn the_sources_union_additively() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(dir.path(), "version: 1\npreview:\n  - ontology\n");
    // The typed carrier in its own shape: an already-resolved set from
    // the shared fixture constructor, never a re-parsed name string.
    let opts = common::fixtures::preview_options(&[relate::PreviewFeature::MixedLabelSyntax]);
    let db = open(dir.path(), opts).unwrap();
    assert_eq!(
        preview_rows(&db),
        [
            "relate.preview.mixed-label-syntax",
            "relate.preview.ontology"
        ]
    );
}

/// Every invalid file refuses the open naming the file — and leaves the
/// store openable once the file is fixed.
#[test]
fn an_invalid_config_refuses_the_open_naming_the_file() {
    let dir = tempfile::tempdir().unwrap();
    for (config, needle) in [
        ("version: 2\n", "format version 2"),
        ("version: 1\nextra: 1\n", "unknown field `extra`"),
        (
            "version: 1\nmarkdown:\n  exclude:\n    - '../up/**'\n",
            "the markdown.exclude pattern",
        ),
    ] {
        write_store_config(dir.path(), config);
        let refused = open(dir.path(), OpenOptions::default())
            .err()
            .expect("an invalid config refuses the open")
            .to_string();
        assert!(
            refused.contains("store config file relate.yaml:") && refused.contains(needle),
            "{config:?}: {refused}"
        );
    }
    write_store_config(dir.path(), "version: 1\n");
    let db = open(dir.path(), OpenOptions::default()).unwrap();
    assert!(
        preview_rows(&db).is_empty(),
        "a fixed file opens with nothing declared"
    );
}

#[test]
fn unknown_preview_in_store_config_warns_and_keeps_valid_features() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(dir.path(), "version: 1\npreview: [ontology, nope]\n");
    let db = open(dir.path(), OpenOptions::default()).unwrap();
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);
    assert_eq!(db.preview_warnings().len(), 1);
    let rendered = db.preview_warnings()[0].to_string();
    assert!(
        rendered.contains("unknown preview feature 'nope'") && rendered.contains("relate.yaml"),
        "{rendered}"
    );
}

/// The markdown namespace is inert on a native store (ADR-0719 decision
/// 2): a locator rides the file without effect, while a typo inside the
/// namespace still refuses — inert is scoped to known keys.
#[test]
fn the_markdown_namespace_is_inert_on_a_native_store() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(
        dir.path(),
        "version: 1\nmarkdown:\n  ontology: missing.yaml\n",
    );
    let db = open(dir.path(), OpenOptions::default()).unwrap();
    assert!(db.ontology_document().unwrap().is_none());
    drop(db);
    write_store_config(
        dir.path(),
        "version: 1\nmarkdown:\n  ontolgy: missing.yaml\n",
    );
    assert!(open(dir.path(), OpenOptions::default())
        .err()
        .expect("a typo refuses on any codec")
        .to_string()
        .contains("unknown field `ontolgy`"));
}

/// The `.rl` sidecar (ADR-0719 decision 8): a bundle's config lives
/// in-band, so a `relate.yaml` beside the bundle is the edit. A
/// writable open imports it — the open resolves it, the bundle keeps
/// it, the host file becomes `relate.loaded.yaml` — and later opens
/// resolve the in-band copy with no sidecar in sight.
#[test]
fn a_bundle_imports_its_sidecar_on_a_writable_open() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("portable.rl");
    drop(open(&bundle, OpenOptions::default()).unwrap());
    write_store_config(dir.path(), "version: 1\npreview:\n  - ontology\n");

    let db = open(&bundle, OpenOptions::default()).unwrap();
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);
    drop(db);
    assert!(!dir.path().join(relate_core::STORE_CONFIG_FILE).exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join(relate_storage::LOADED_STORE_CONFIG_FILE)).unwrap(),
        "version: 1\npreview:\n  - ontology\n"
    );
    // Persisted in-band: a read-only reopen resolves it.
    let db = open(&bundle, OpenOptions::with_mode(OpenMode::ReadOnly)).unwrap();
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);
}

/// A first open that creates the bundle imports the sidecar too — the
/// bundle is born with its contract.
#[test]
fn a_created_bundle_is_born_with_its_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(dir.path(), "version: 1\npreview:\n  - ontology\n");
    let db = open(&dir.path().join("fresh.rl"), OpenOptions::default()).unwrap();
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);
}

/// A refused sidecar beside a bundle that does not exist yet leaves
/// nothing behind: the sidecar validates before the open would create
/// the bundle.
#[test]
fn a_refused_sidecar_creates_no_bundle() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(dir.path(), "version: 1\nbogus_key: 1\n");
    let bundle = dir.path().join("fresh.rl");
    let refused = open(&bundle, OpenOptions::default())
        .err()
        .expect("an invalid sidecar refuses the open")
        .to_string();
    assert!(refused.contains("unknown field `bogus_key`"), "{refused}");
    assert!(!bundle.exists(), "no bundle was created");
    assert!(dir.path().join(relate_core::STORE_CONFIG_FILE).exists());
}

#[test]
fn a_bundle_sidecar_clears_refuses_and_waits_for_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("portable.rl");
    write_store_config(dir.path(), "version: 1\npreview:\n  - ontology\n");
    drop(open(&bundle, OpenOptions::default()).unwrap());

    write_store_config(dir.path(), "version: 1\nbogus_key: 1\n");
    let sidecar = dir.path().join(relate_core::STORE_CONFIG_FILE);
    let refused = open(&bundle, OpenOptions::default())
        .err()
        .expect("an invalid sidecar refuses the open")
        .to_string();
    assert!(
        refused.contains(&format!("store config file {}:", sidecar.display()))
            && refused.contains("unknown field `bogus_key`"),
        "{refused}"
    );
    assert!(sidecar.exists(), "a refused import keeps the sidecar");

    // Read-only: the pending sidecar is ignored, and waits.
    let db = open(&bundle, OpenOptions::with_mode(OpenMode::ReadOnly)).unwrap();
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);
    drop(db);
    assert!(sidecar.exists(), "a read-only open leaves the sidecar");

    // Empty: the next writable open clears the in-band copy.
    write_store_config(dir.path(), "");
    let db = open(&bundle, OpenOptions::default()).unwrap();
    assert!(preview_rows(&db).is_empty(), "an empty sidecar clears");
    drop(db);
    assert!(!sidecar.exists());
    let db = open(&bundle, OpenOptions::with_mode(OpenMode::ReadOnly)).unwrap();
    assert!(preview_rows(&db).is_empty(), "the clear persisted");
}

/// ADR-0719 decision 3: the store-committed declaration is a preview
/// source in its own right — a vault opened with no env variable and
/// no typed opt-in still resolves the surface its config declares,
/// and the declaration travels: every plain reopen of the same vault
/// sees the same dialect.
#[test]
fn the_store_config_declares_the_preview_surface() {
    let dir = tempfile::tempdir().unwrap();
    committed_vault(dir.path(), "ontology.yaml");
    write_store_config(dir.path(), "version: 1\npreview:\n  - ontology\n");

    let db = open(dir.path(), vault_opts()).unwrap();
    let mut conn = db.connect().unwrap();
    let document = scalar_one(
        &mut conn,
        "CALL db.ontology.get() YIELD ontology RETURN ontology",
    );
    assert!(
        document.as_string().unwrap().contains("vault-schema"),
        "the config-declared surface serves the file's document"
    );
    // The report surface names the resolved feature.
    assert_eq!(preview_rows(&db), ["relate.preview.ontology"]);

    // The declaration travels: a plain reopen (still no env, no
    // option) resolves the same surface — the store is the source.
    drop(conn);
    drop(db);
    let db = open(dir.path(), vault_opts()).unwrap();
    assert!(db
        .ontology_document()
        .unwrap()
        .is_some_and(|document| document.contains("vault-schema")));
}

/// ADR-0719 decision 2: the `markdown.ontology` locator replaces the fixed
/// root spellings — the reserved document may live anywhere under the
/// root — while a locator beside an undeclared root default is the
/// ambiguous source, and a declared locator whose target is missing
/// refuses naming it: the declaration replaced the spellings, so
/// nothing falls back.
#[test]
fn the_locator_renames_the_committed_ontology() {
    let dir = tempfile::tempdir().unwrap();
    committed_vault(dir.path(), "schema/vault.yaml");
    write_store_config(
        dir.path(),
        "version: 1\npreview:\n  - ontology\nmarkdown:\n  ontology: schema/vault.yaml\n",
    );

    let db = open(dir.path(), vault_opts()).unwrap();
    let mut conn = db.connect().unwrap();
    // The mapping half found the relocated file: its index installs.
    assert_eq!(
        scalar_one(
            &mut conn,
            "SHOW INDEXES YIELD name WHERE name = 'title_range' RETURN count(*)"
        ),
        Value::Int(1)
    );
    // And the document half, under the same config's declaration.
    let document = scalar_one(
        &mut conn,
        "CALL db.ontology.get() YIELD ontology RETURN ontology",
    );
    assert!(document.as_string().unwrap().contains("vault-schema"));

    // A locator beside an undeclared root default: two sources, both
    // named.
    drop(conn);
    drop(db);
    std::fs::write(dir.path().join("ontology.yaml"), ONTOLOGY).unwrap();
    let refused = open(dir.path(), vault_opts())
        .err()
        .expect("two sources for one committed document")
        .to_string();
    assert!(
        refused.contains(
            "more than one source (ontology.yaml, schema/vault.yaml (declared by \
             relate.yaml))"
        ),
        "the refusal names both sources, got {refused}"
    );

    // A declared locator whose target does not exist: no fallback to
    // the spellings — the earlier root default is gone with this
    // rewrite, and the declaration is the only source.
    std::fs::remove_file(dir.path().join("ontology.yaml")).unwrap();
    std::fs::remove_file(dir.path().join("schema/vault.yaml")).unwrap();
    let refused = open(dir.path(), vault_opts())
        .err()
        .expect("a declared target must exist")
        .to_string();
    assert!(
        refused.contains("the ontology locator names 'schema/vault.yaml', which does not exist"),
        "the refusal names the declared target, got {refused}"
    );
}

/// ADR-0804: a markdown vault's declared exclusion list resolves at
/// open and reports through `SHOW SETTINGS` — the row's value is the
/// resolved list, and the description carries the provenance — while
/// the vault's files stay exactly the admitted set.
#[test]
fn a_markdown_store_reports_its_declared_exclusion_list() {
    let dir = tempfile::tempdir().unwrap();
    common::vault::vault_with_untrusted_drop(dir.path());
    write_store_config(
        dir.path(),
        "version: 1\nmarkdown:\n  exclude:\n    - inbox/**\n    - drafts/*.md\n",
    );
    let db = open(dir.path(), vault_opts()).unwrap();
    let mut conn = db.connect().unwrap();
    assert_eq!(
        scalar_one(
            &mut conn,
            "SHOW SETTINGS YIELD name, value, description \
             WHERE name = 'relate.folder.exclude' RETURN value"
        ),
        Value::String("[\"inbox/**\",\"drafts/*.md\"]".into())
    );
    assert_eq!(
        scalar_one(
            &mut conn,
            "SHOW SETTINGS YIELD name, description \
             WHERE name = 'relate.folder.exclude' RETURN description"
        ),
        Value::String(
            "The folder store paths kept out of the walk, resolved once at open; \
             declared by the store's relate.yaml — excluded paths are never parsed, \
             guarded or written."
                .into()
        )
    );
    // The drop beside the graph never loaded: ADR-0746's refusal is
    // scoped to admitted files.
    assert_eq!(
        scalar_one(&mut conn, "MATCH (n) RETURN count(*)"),
        Value::Int(1)
    );
}

/// ADR-0804 decision 1, the inertness rule: on a native store the
/// declaration rides the file without effect — no row, nothing
/// excluded. Its shape still validates on every codec: the invalid
/// pattern is a row of `an_invalid_config_refuses_the_open_naming_the_file`.
#[test]
fn the_exclude_list_is_inert_on_a_native_store() {
    let dir = tempfile::tempdir().unwrap();
    write_store_config(
        dir.path(),
        "version: 1\nmarkdown:\n  exclude:\n    - inbox/**\n",
    );
    let db = open(dir.path(), OpenOptions::default()).unwrap();
    let mut conn = db.connect().unwrap();
    assert_eq!(
        scalar_one(
            &mut conn,
            "SHOW SETTINGS YIELD name WHERE name = 'relate.folder.exclude' RETURN count(*)"
        ),
        Value::Int(0),
        "the report agrees with the effect: the key is inert off the markdown codec"
    );
}
