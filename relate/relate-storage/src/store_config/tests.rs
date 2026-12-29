use super::*;

use crate::vfs::MemoryVfs;

/// One config-bearing memory root: every fixture writes the file
/// through this single spelling so the name never drifts from
/// [`STORE_CONFIG_FILE`].
fn root_with(config: &str) -> MemoryVfs {
    let vfs = MemoryVfs::new();
    crate::atomic_write(&vfs, STORE_CONFIG_FILE, config.as_bytes()).unwrap();
    vfs
}

/// One read of the file on `vfs`, keeping absence visible for the
/// assertions (the open itself reads absence as the default config).
fn read_vfs(vfs: &dyn Vfs) -> Result<Option<StoreConfig>> {
    Ok(read_root(vfs)?.map(|(_, config)| config))
}

/// The refusal text of one read, for the assertions.
fn refused(config: &str) -> String {
    read_vfs(&root_with(config)).unwrap_err().to_string()
}

#[test]
fn an_absent_file_is_none_and_a_minimal_file_parses() {
    assert!(read_vfs(&MemoryVfs::new()).unwrap().is_none());
    let config = read_vfs(&root_with("version: 1\n"))
        .unwrap()
        .expect("a present file parses");
    assert_eq!(config.preview().features(), PreviewFeatures::none());
    assert_eq!(config.ontology(), None);
    assert!(config.exclude().is_empty());
    assert!(!config.mcp_store_info());
}

#[test]
fn mcp_store_info_defaults_false_and_rejects_invalid_keys_or_types() {
    assert!(!StoreConfig::default().mcp_store_info());
    let enabled = read_vfs(&root_with("version: 1\nmcp:\n  store_info: true\n"))
        .unwrap()
        .expect("mcp.store_info: true parses");
    assert!(enabled.mcp_store_info());
    let disabled = read_vfs(&root_with("version: 1\nmcp:\n  store_info: false\n"))
        .unwrap()
        .expect("mcp.store_info: false parses");
    assert!(!disabled.mcp_store_info());
    let empty_section = read_vfs(&root_with("version: 1\nmcp: {}\n"))
        .unwrap()
        .expect("empty mcp section parses");
    assert!(!empty_section.mcp_store_info());
    let unknown = refused("version: 1\nmcp:\n  extra: true\n");
    assert!(unknown.contains("unknown field `extra`"), "{unknown}");
    assert!(unknown.contains("store_info"), "{unknown}");
    let bad_type = refused("version: 1\nmcp:\n  store_info: \"yes\"\n");
    assert!(bad_type.contains("invalid type"), "{bad_type}");
}

#[test]
fn the_v1_keys_parse_to_their_fields() {
    let config = read_vfs(&root_with(
        "version: 1\npreview:\n  - ontology\nmarkdown:\n  ontology: schema/onto.yaml\n",
    ))
    .unwrap()
    .expect("a present file parses");
    assert_eq!(
        config.preview().features(),
        PreviewFeatures::parse("ontology").features()
    );
    assert!(config.preview().warnings().is_empty());
    assert_eq!(config.ontology(), Some("schema/onto.yaml"));
    assert!(config.exclude().is_empty());
}

/// ADR-0804: the `markdown.exclude` list parses to its canonical
/// patterns — the declared spellings the codec's one matcher compiles
/// — and an empty list is the no-exclusions contract, exactly the
/// absent key's.
#[test]
fn the_exclude_list_parses_to_its_canonical_patterns() {
    let config = read_vfs(&root_with(
        "version: 1\nmarkdown:\n  exclude:\n    - inbox/**\n    - ./drafts/\n    - 'a//b.md'\n",
    ))
    .unwrap()
    .expect("a present file parses");
    assert_eq!(
        config.exclude(),
        ["inbox/**", "drafts", "a/b.md"].map(String::from)
    );
    // The other namespace keys are untouched beside it.
    assert_eq!(config.ontology(), None);
    let empty = read_vfs(&root_with("version: 1\nmarkdown:\n  exclude: []\n"))
        .unwrap()
        .expect("an empty list is the no-exclusions contract");
    assert!(empty.exclude().is_empty());
}

/// Every invalid pattern refuses naming the key and the file — the
/// same refusal class and segment policy as the locator's (ADR-0804
/// decision 1), so a typo never silently excludes nothing.
#[test]
fn every_invalid_exclude_pattern_refuses_naming_the_key() {
    for pattern in [
        "/abs/inbox",
        "C:/inbox",
        "schema/a:b",
        "../up/inbox",
        "",
        ".",
        "a\\\\b.md",
    ] {
        let error = refused(&format!(
            "version: 1\nmarkdown:\n  exclude: ['{pattern}']\n"
        ));
        assert!(
            error.contains("the markdown.exclude pattern"),
            "{pattern:?}: {error}"
        );
        assert!(
            error.contains(&format!("store config file {STORE_CONFIG_FILE}:")),
            "{pattern:?}: the refusal names the file: {error}"
        );
    }
    // A wrong value type is serde's typed refusal, like every key.
    for config in [
        "version: 1\nmarkdown:\n  exclude: 7\n",
        "version: 1\nmarkdown:\n  exclude: [7]\n",
    ] {
        assert!(refused(config).contains("invalid type"), "{config}");
    }
}

#[test]
fn version_defaults_to_one_when_omitted() {
    let empty = read_vfs(&root_with("{}\n"))
        .unwrap()
        .expect("an empty mapping parses under version 1");
    assert_eq!(empty.preview().features(), PreviewFeatures::none());
    assert_eq!(empty.ontology(), None);
    assert!(empty.exclude().is_empty());
    assert_eq!(empty.codec(), None);

    let config = read_vfs(&root_with(
        "preview: [ontology, ontology-tools]\nfolder:\n  ontology: schema/onto.yaml\n  exclude: [inbox/**]\n  codec: lines\n",
    ))
    .unwrap()
    .expect("versionless config parses under version 1");
    assert_eq!(
        config.preview().features(),
        PreviewFeatures::parse("ontology,ontology-tools").features()
    );
    assert!(config.preview().warnings().is_empty());
    assert_eq!(config.ontology(), Some("schema/onto.yaml"));
    assert_eq!(config.exclude(), &["inbox/**"]);
    assert_eq!(config.codec().map(DeclaredCodec::name), Some("lines"));
}

#[test]
fn every_invalid_shape_fails_closed_naming_the_file() {
    for (config, needle) in [
        // Unknown keys at both levels: serde names the known ones.
        ("version: 1\nextra: yes\n", "unknown field `extra`"),
        ("extra: yes\n", "unknown field `extra`"),
        (
            "version: 1\nmarkdown:\n  extra: yes\n",
            "unknown field `extra`, expected `ontology` or `exclude`",
        ),
        (
            "version: 2\n",
            "format version 2 is not one this engine reads",
        ),
        (
            "version: 0\n",
            "format version 0 is not one this engine reads",
        ),
        ("version: one\n", "invalid type"),
        ("version: null\n", "invalid type"),
        ("version: 1\npreview: ontology\n", "invalid type"),
        ("version: 1\npreview: [1]\n", "invalid type"),
        ("version: 1\nmarkdown: 7\n", "invalid type"),
        ("version: 1\nmarkdown:\n  ontology: 7\n", "invalid type"),
        ("- a\n- list\n", "invalid type"),
    ] {
        let error = refused(config);
        assert!(error.contains(needle), "{config:?}: {error}");
        // One prefix, one error class, whatever the failing key.
        assert!(
            error.contains(&format!("store config file {STORE_CONFIG_FILE}:")),
            "{config:?}: the refusal names the file: {error}"
        );
        assert!(
            matches!(read_vfs(&root_with(config)), Err(Error::Storage(_))),
            "{config:?}: every refusal is the storage class"
        );
    }
}

#[test]
fn a_content_free_file_declares_the_default_contract() {
    // Absent and content-free declare the same contract: the grammar's
    // no-value answer, the same one the `.rl` sidecar reads as "clear".
    for config in ["", "  \n", "# only a comment\n\n# another\n"] {
        let config = read_vfs(&root_with(config))
            .unwrap()
            .expect("a present file parses");
        assert_eq!(config.preview().features(), PreviewFeatures::none());
        assert_eq!(config.ontology(), None);
    }
}

#[test]
fn a_preview_item_is_one_name_never_a_comma_list() {
    let comma = read_vfs(&root_with("version: 1\npreview: ['ontology,gql-value']\n"))
        .unwrap()
        .expect("parses with warning");
    assert_eq!(comma.preview().features(), PreviewFeatures::none());
    assert!(comma.preview().warnings()[0]
        .to_string()
        .contains("unknown preview feature 'ontology,gql-value'"));

    let empty_item = read_vfs(&root_with("version: 1\npreview: ['']\n"))
        .unwrap()
        .expect("parses with warning");
    assert_eq!(empty_item.preview().features(), PreviewFeatures::none());
    assert!(empty_item.preview().warnings()[0]
        .to_string()
        .contains("unknown preview feature ''"));

    let mixed = read_vfs(&root_with("version: 1\npreview: [ontology, bogus]\n"))
        .unwrap()
        .expect("parses with warning");
    assert_eq!(
        mixed.preview().features(),
        PreviewFeatures::parse("ontology").features()
    );
    assert_eq!(mixed.preview().warnings().len(), 1);
    let rendered = mixed.preview().warnings()[0].to_string();
    assert!(rendered.contains("unknown preview feature 'bogus'"));
    assert!(rendered.contains(STORE_CONFIG_FILE));
    assert!(rendered.contains("known features:"));
}

#[test]
fn the_locator_canonicalizes_through_the_vfs_segment_policy() {
    // Spellings the VFS opens as one file canonicalize to one string.
    for (declared, canonical) in [
        ("ontology.yaml", "ontology.yaml"),
        ("./ontology.yaml", "ontology.yaml"),
        ("schema//vault.yaml", "schema/vault.yaml"),
        ("schema/./vault.yaml", "schema/vault.yaml"),
    ] {
        let config = read_vfs(&root_with(&format!(
            "version: 1\nmarkdown:\n  ontology: '{declared}'\n"
        )))
        .unwrap()
        .expect("a present file parses");
        assert_eq!(config.ontology(), Some(canonical), "{declared}");
    }
    // Absolute, escaping, empty and backslashed paths refuse.
    for path in [
        "/abs/onto.yaml",
        "C:/onto.yaml",
        "schema/a:b.yaml",
        "../up/onto.yaml",
        "",
        ".",
        "a\\\\b.yaml",
    ] {
        let error = refused(&format!("version: 1\nmarkdown:\n  ontology: '{path}'\n"));
        assert!(
            error.contains("must be a non-empty path relative to the store root"),
            "{path}: {error}"
        );
    }
}

#[test]
fn the_markdown_namespace_is_inert_to_the_reader() {
    // The reader is codec-blind: the namespace parses and carries the
    // locator whatever the store's codec — which codec consults it is
    // the storage dispatch's own fact.
    let config = read_vfs(&root_with("version: 1\nmarkdown:\n  ontology: onto.yaml\n"))
        .unwrap()
        .expect("the namespace is inert, never a refusal");
    assert_eq!(config.ontology(), Some("onto.yaml"));
}

/// ADR-0877: the exclusion list is a folder-store fact — the
/// `folder.exclude` key, with `markdown.exclude` its alias — and two
/// spellings declaring different lists refuse.
#[test]
fn the_folder_exclude_list_and_its_markdown_alias_are_one_fact() {
    for config in [
        "version: 1\nfolder:\n  exclude:\n    - inbox/**\n",
        "version: 1\nmarkdown:\n  exclude:\n    - inbox/**\n",
        "version: 1\nfolder:\n  exclude:\n    - ./inbox/**\nmarkdown:\n  exclude:\n    - inbox//**\n",
    ] {
        let config = read_vfs(&root_with(config))
            .unwrap()
            .expect("a present file parses");
        assert_eq!(config.exclude(), ["inbox/**"].map(String::from));
    }
    let error =
        refused("version: 1\nfolder:\n  exclude:\n    - a\nmarkdown:\n  exclude:\n    - b\n");
    assert!(
        error.contains(
            "the folder.exclude list and its markdown.exclude alias declare different patterns"
        ),
        "{error}"
    );
    let error = refused("version: 1\nfolder:\n  exclude:\n    - ../up\n");
    assert!(error.contains("the folder.exclude pattern"), "{error}");
    let error = refused("version: 1\nmarkdown:\n  exclude:\n    - ../up\n");
    assert!(error.contains("the markdown.exclude pattern"), "{error}");
    for codec in [SnapshotCodecKind::Markdown, SnapshotCodecKind::Folder] {
        let config = read_vfs(&root_with("version: 1\nfolder:\n  exclude:\n    - inbox\n"))
            .unwrap()
            .unwrap();
        assert_eq!(config.exclude_for(codec), ["inbox"].map(String::from));
    }
    let config = read_vfs(&root_with("version: 1\nfolder:\n  exclude:\n    - inbox\n"))
        .unwrap()
        .unwrap();
    assert!(config.exclude_for(SnapshotCodecKind::Json).is_empty());
}

#[test]
fn the_folder_locator_and_its_markdown_alias_are_one_fact() {
    for config in [
        "version: 1\nfolder:\n  ontology: schema/onto.yaml\n",
        "version: 1\nmarkdown:\n  ontology: schema/onto.yaml\n",
        "version: 1\nfolder:\n  ontology: ./schema/onto.yaml\nmarkdown:\n  ontology: schema//onto.yaml\n",
    ] {
        let config = read_vfs(&root_with(config))
            .unwrap()
            .expect("a present file parses");
        assert_eq!(config.ontology(), Some("schema/onto.yaml"));
    }
    let error = refused("version: 1\nfolder:\n  ontology: a.yaml\nmarkdown:\n  ontology: b.yaml\n");
    assert!(
        error.contains(
            "the folder.ontology locator names 'a.yaml' and its markdown.ontology alias names \
             'b.yaml'"
        ),
        "{error}"
    );
    let error = refused("version: 1\nfolder:\n  ontology: ../up.yaml\n");
    assert!(
        error.contains("the folder.ontology locator \"../up.yaml\" must be a non-empty path"),
        "{error}"
    );
    assert!(refused("version: 1\nfolder:\n  ontology: 7\n").contains("invalid type"));
}

/// The folder-store keys live under `folder:` (or the `markdown:`
/// alias) only: a top-level `ontology` or `exclude` is an unknown key,
/// refused naming the known ones, and so is an unknown key inside the
/// namespace.
#[test]
fn the_folder_keys_are_unknown_at_the_top_level() {
    for config in [
        "version: 1\nontology: onto.yaml\n",
        "version: 1\nexclude:\n  - inbox\n",
        "version: 1\nfolder:\n  locator: onto.yaml\n",
    ] {
        let error = refused(config);
        assert!(error.contains("unknown field"), "{config}: {error}");
    }
    let error = refused("version: 1\nontology: onto.yaml\n");
    assert!(
        error.contains("folder"),
        "the refusal names the known keys: {error}"
    );
}

#[test]
fn an_absent_file_reads_as_the_default_contract() {
    let target = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    let config = read(&target).unwrap();
    assert_eq!(config.preview().features(), PreviewFeatures::none());
    assert_eq!(config.ontology(), None);
}

#[test]
fn the_carry_writes_the_exact_bytes_of_a_valid_file_only() {
    let config = "# a comment\nversion: 1\npreview: [ontology]\n";
    let source = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    let dest = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    let carry = crate::carry_committed_files;
    carry(&source, &dest).unwrap();
    assert!(
        !dest.vfs().exists(STORE_CONFIG_FILE).unwrap(),
        "no file carries nothing"
    );
    crate::atomic_write(&*source.vfs(), STORE_CONFIG_FILE, config.as_bytes()).unwrap();
    carry(&source, &dest).unwrap();
    assert_eq!(
        crate::vfs::read_to_vec(&*dest.vfs(), STORE_CONFIG_FILE).unwrap(),
        config.as_bytes()
    );
    crate::atomic_write(&*source.vfs(), STORE_CONFIG_FILE, b"version: 9\n").unwrap();
    assert!(
        carry(&source, &dest).is_err(),
        "an invalid file refuses the carry"
    );
}

/// The carry plants the bytes read at the cut: an edit after the read
/// changes neither the config the cut was admitted under nor the file.
#[test]
fn the_carry_plants_the_config_read_at_the_cut() {
    let cut = "version: 1\nmarkdown:\n  exclude: [drafts]\n";
    let source = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    let dest = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    crate::atomic_write(&*source.vfs(), STORE_CONFIG_FILE, cut.as_bytes()).unwrap();
    let carried = CarriedConfig::read(&source).unwrap();
    crate::atomic_write(&*source.vfs(), STORE_CONFIG_FILE, b"version: 1\n").unwrap();
    assert_eq!(carried.config().exclude(), ["drafts".to_string()]);
    carried.carry(&source, &dest).unwrap();
    assert_eq!(
        crate::vfs::read_to_vec(&*dest.vfs(), STORE_CONFIG_FILE).unwrap(),
        cut.as_bytes()
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod sidecar {
    use super::*;

    /// The open's two steps in order: read and validate, then apply.
    fn import_bundle_sidecar(bundle_path: &std::path::Path, bundle: &dyn Vfs) -> Result<()> {
        match BundleSidecar::read(bundle_path)? {
            Some(sidecar) => sidecar.apply(bundle),
            None => Ok(()),
        }
    }

    /// A fresh bundle at `<dir>/db.rl`, with `sidecar` (when given)
    /// written beside it.
    fn bundle_beside(dir: &std::path::Path, sidecar: Option<&str>) -> crate::vfs::BundleVfs {
        if let Some(sidecar) = sidecar {
            std::fs::write(dir.join(STORE_CONFIG_FILE), sidecar).unwrap();
        }
        crate::vfs::BundleVfs::open_or_create(dir.join("db.rl")).unwrap()
    }

    fn in_band(bundle: &crate::vfs::BundleVfs) -> Option<Vec<u8>> {
        bundle
            .exists(STORE_CONFIG_FILE)
            .unwrap()
            .then(|| crate::vfs::read_to_vec(bundle, STORE_CONFIG_FILE).unwrap())
    }

    #[test]
    fn a_valid_sidecar_lands_in_band_and_is_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let config = "version: 1\npreview: [ontology]\n";
        let bundle = bundle_beside(dir.path(), Some(config));
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(config.as_bytes()));
        assert!(!dir.path().join(STORE_CONFIG_FILE).exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOADED_STORE_CONFIG_FILE)).unwrap(),
            config
        );
        // Consumed: a second import is a no-op.
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(config.as_bytes()));
    }

    #[test]
    fn an_empty_sidecar_clears_the_in_band_copy() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert!(in_band(&bundle).is_some());
        for empty in ["", "  \n# only a comment\n"] {
            crate::atomic_write(&bundle, STORE_CONFIG_FILE, b"version: 1\n").unwrap();
            std::fs::write(dir.path().join(STORE_CONFIG_FILE), empty).unwrap();
            import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
            assert_eq!(in_band(&bundle), None, "{empty:?} clears");
            assert!(!dir.path().join(STORE_CONFIG_FILE).exists());
        }
    }

    #[test]
    fn an_invalid_sidecar_refuses_naming_the_host_file_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), None);
        crate::atomic_write(&bundle, STORE_CONFIG_FILE, b"version: 1\n").unwrap();
        std::fs::write(
            dir.path().join(STORE_CONFIG_FILE),
            "version: 1\nbogus_key: 1\n",
        )
        .unwrap();
        let error = import_bundle_sidecar(&dir.path().join("db.rl"), &bundle)
            .unwrap_err()
            .to_string();
        let sidecar = dir.path().join(STORE_CONFIG_FILE).display().to_string();
        assert!(
            error.contains(&format!("store config file {sidecar}:")),
            "{error}"
        );
        assert!(error.contains("unknown field `bogus_key`"), "{error}");
        assert_eq!(in_band(&bundle).as_deref(), Some(&b"version: 1\n"[..]));
        assert!(
            dir.path().join(STORE_CONFIG_FILE).exists(),
            "the sidecar stays"
        );
        assert!(!dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
    }

    #[test]
    fn a_sidecar_with_unknown_preview_imports_and_keeps_valid_features() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), None);
        let body = "version: 1\npreview: [ontology, nope]\n";
        std::fs::write(dir.path().join(STORE_CONFIG_FILE), body).unwrap();
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(body.as_bytes()));
        assert!(!dir.path().join(STORE_CONFIG_FILE).exists());
        assert!(dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
        let loaded = peek_vfs_config(&bundle).unwrap();
        assert_eq!(
            loaded.preview().features(),
            PreviewFeatures::parse("ontology").features()
        );
        assert_eq!(loaded.preview().warnings().len(), 1);
        assert!(loaded.preview().warnings()[0]
            .to_string()
            .contains("unknown preview feature 'nope'"));
    }

    #[test]
    fn an_edit_racing_the_import_is_left_for_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        let sidecar = BundleSidecar::read(&dir.path().join("db.rl"))
            .unwrap()
            .expect("a sidecar");
        // The user edits the file between the read and the apply.
        let edited = "version: 1\npreview: [ontology]\n";
        std::fs::write(dir.path().join(STORE_CONFIG_FILE), edited).unwrap();
        sidecar.apply(&bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(&b"version: 1\n"[..]));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STORE_CONFIG_FILE)).unwrap(),
            edited,
            "the newer edit stays the sidecar"
        );
        assert!(!dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
    }

    #[test]
    fn an_oversized_edit_racing_the_import_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        let sidecar = BundleSidecar::read(&dir.path().join("db.rl"))
            .unwrap()
            .expect("a sidecar");
        // A raced edit past the 64 KiB bound: the read-back fails, and the
        // file is restored rather than left marked consumed.
        let oversized = format!("version: 1\n# {}\n", "x".repeat(70 * 1024));
        std::fs::write(dir.path().join(STORE_CONFIG_FILE), &oversized).unwrap();
        sidecar.apply(&bundle).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STORE_CONFIG_FILE)).unwrap(),
            oversized
        );
        assert!(!dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
    }

    #[test]
    fn a_previous_loaded_file_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOADED_STORE_CONFIG_FILE), "stale").unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOADED_STORE_CONFIG_FILE)).unwrap(),
            "version: 1\n"
        );
    }
}

fn declared(config: &str) -> Option<DeclaredCodec> {
    read_vfs(&root_with(config))
        .unwrap()
        .expect("a present file parses")
        .codec()
        .cloned()
}

#[test]
fn folder_codec_parses_a_name_or_a_pinned_map() {
    assert_eq!(declared("version: 1\n"), None);
    let named = declared("version: 1\nfolder:\n  codec: lines\n").expect("a codec");
    assert_eq!(named.name(), "lines");
    assert!(named.pin().is_empty());
    assert_eq!(named.builtin(), None);
    let digest = "AB".repeat(32);
    let pinned = declared(&format!(
        "version: 1\nfolder:\n  codec:\n    name: lines\n    version: ^1.2\n    sha256: {digest}\n"
    ))
    .expect("a codec");
    assert_eq!(pinned.name(), "lines");
    assert_eq!(pinned.pin().version.as_deref(), Some("^1.2"));
    assert_eq!(pinned.pin().sha256, Some("ab".repeat(32)));
    let bare = declared("version: 1\nfolder:\n  codec: {name: lines}\n").expect("a codec");
    assert!(bare.pin().is_empty());
    let markdown = declared("version: 1\nfolder:\n  codec: markdown\n").expect("a codec");
    assert_eq!(markdown.builtin(), Some(SnapshotCodecKind::Markdown));
}

#[test]
fn every_invalid_folder_codec_refuses_naming_the_file() {
    for (config, reason) in [
        ("folder:\n  codec: 7\n", "must be a codec name or a map"),
        (
            "folder:\n  codec: [lines]\n",
            "must be a codec name or a map",
        ),
        ("folder:\n  codec: ''\n", "must be 1 to 64 characters"),
        ("folder:\n  codec: ' lines'\n", "must be 1 to 64 characters"),
        (
            "folder:\n  codec: \"li\\nnes\"\n",
            "must be 1 to 64 characters",
        ),
        ("folder:\n  codec: my/codec\n", "must be 1 to 64 characters"),
        (
            &*format!("folder:\n  codec: {}\n", "x".repeat(65)),
            "must be 1 to 64 characters",
        ),
        ("folder:\n  codec: {version: ^1}\n", "missing field `name`"),
        (
            "folder:\n  codec: {name: lines, pin: x}\n",
            "unknown field `pin`",
        ),
        (
            "folder:\n  codec: {name: lines, version: one}\n",
            "not a semver requirement",
        ),
        (
            "folder:\n  codec: {name: lines, sha256: abc}\n",
            "64 hexadecimal digits",
        ),
        (
            "folder:\n  codec: parquet\n",
            "spells the built-in snapshot codec 'parquet'",
        ),
        (
            "folder:\n  codec: folder\n",
            "spells the built-in snapshot codec 'folder'",
        ),
        (
            "folder:\n  codec: Markdown\n",
            "spells the built-in snapshot codec 'markdown'",
        ),
        (
            "folder:\n  codec: {name: markdown, version: ^1}\n",
            "takes no version or sha256 pin",
        ),
        (
            "markdown:\n  codec: lines\n",
            "unknown field `codec`, expected `ontology` or `exclude`",
        ),
    ] {
        let refusal = refused(&format!("version: 1\n{config}"));
        assert!(
            refusal.starts_with(&format!(
                "storage error: store config file {STORE_CONFIG_FILE}"
            )),
            "{config}: {refusal}"
        );
        assert!(refusal.contains(reason), "{config}: {refusal}");
    }
}

/// The published JSON Schema (ADR-0719) agrees with the reader — the
/// drift guard. It never evaluates the schema generally: it reads the
/// schema's own vocabulary, closedness, requiredness, constants and
/// value types at every level and checks the reader agrees with each.
/// It fails closed on any keyword it does not mirror, so the schema can
/// never claim a constraint (a `pattern`, a bound) the guard silently
/// skips — preview names and the locator's path bound are the engine's
/// alone, and the schema carries neither.
#[test]
fn the_published_schema_agrees_with_the_reader() {
    check_level(&published_schema(), &[]);
    assert!(
        accepts(&minimal()),
        "the minimal document omits every optional key"
    );
}

fn published_schema() -> serde_json::Value {
    serde_json::from_str(include_str!("../../schema/relate-yaml-1.schema.json"))
        .expect("the published schema is valid JSON")
}

/// The annotation keywords: no validation semantics to mirror.
fn is_annotation(keyword: &str) -> bool {
    matches!(
        keyword,
        "$schema" | "$id" | "title" | "description" | "examples"
    )
}

/// The refusal for a keyword the guard does not mirror: the schema can
/// never claim a constraint the guard silently skips.
fn unmirrored(path: &[&str], keyword: &str) -> ! {
    panic!(
        "{path:?}: the schema uses `{keyword}`, which the drift guard does not \
         mirror — teach the guard or drop the keyword"
    )
}

/// Check one object level of the schema, reached at `path` (the keys
/// from the root), against the reader. Each keyword's check is one arm,
/// so the arms are the mirrored vocabulary.
fn check_level(schema: &serde_json::Value, path: &[&str]) {
    for (keyword, value) in schema.as_object().expect("a schema level is an object") {
        match keyword.as_str() {
            // The level's own kind; its parent's property arm checks it.
            "type" => assert_eq!(value, "object", "{path:?}"),
            // Closedness: an unknown key at this level refuses.
            "additionalProperties" => {
                assert_eq!(value, &serde_json::json!(false), "{path:?}");
                assert!(
                    !accepts(&with_key(path, "drift_guard_probe", serde_json::json!(1))),
                    "{path:?}"
                );
            }
            // Requiredness: dropping a required key refuses; the minimal
            // valid document omits every optional one.
            "required" => {
                for key in value.as_array().expect("required is a list") {
                    let key = key.as_str().expect("a key");
                    assert!(
                        !accepts(&without_key(path, key)),
                        "{path:?}: `{key}` is required"
                    );
                }
            }
            "properties" => {
                for (key, rule) in value.as_object().expect("properties is an object") {
                    check_property(path, key, rule);
                }
            }
            other if is_annotation(other) => {}
            other => unmirrored(path, other),
        }
    }
}

/// Check one property's rule at `path.key`: its example is accepted, and
/// each validation keyword's violation refuses.
fn check_property(path: &[&str], key: &str, rule: &serde_json::Value) {
    let example = rule["examples"][0].clone();
    assert!(!example.is_null(), "{path:?}.{key} carries an example");
    assert!(
        accepts(&with_key(path, key, example)),
        "{path:?}.{key}: its example"
    );
    // An object-typed property is a schema level of its own: a wrong
    // scalar refuses, and `check_level` checks the level's keywords.
    if rule["type"] == "object" {
        assert!(
            !accepts(&with_key(path, key, serde_json::json!("not-a-container"))),
            "{path:?}.{key}: a wrong type"
        );
        let mut nested = path.to_vec();
        nested.push(key);
        check_level(rule, &nested);
        return;
    }
    for (keyword, value) in rule.as_object().expect("a property rule is an object") {
        match keyword.as_str() {
            "type" => {
                let wrong = match value.as_str() {
                    Some("array") => serde_json::json!("not-a-container"),
                    Some("string") => serde_json::json!(7),
                    Some("integer") => serde_json::json!("seven"),
                    Some("boolean") => serde_json::json!("not-a-bool"),
                    other => panic!("{path:?}.{key}: type {other:?} is not mirrored"),
                };
                assert!(
                    !accepts(&with_key(path, key, wrong)),
                    "{path:?}.{key}: a wrong type"
                );
            }
            "const" => {
                let constant = value.as_i64().expect("an integer constant");
                assert!(
                    !accepts(&with_key(path, key, serde_json::json!(constant + 1))),
                    "{path:?}.{key}: only the constant"
                );
            }
            "default" => {
                assert!(
                    accepts(&without_key(path, key)),
                    "{path:?}.{key}: omitting a key with a default is accepted"
                );
                assert!(
                    accepts(&with_key(path, key, value.clone())),
                    "{path:?}.{key}: its default value is accepted"
                );
            }
            "oneOf" => {
                for branch in value.as_array().expect("oneOf is a list") {
                    check_branch(path, key, branch);
                }
                assert!(
                    !accepts(&with_key(path, key, serde_json::json!(7))),
                    "{path:?}.{key}: a value no branch matches"
                );
            }
            "items" => {
                let item_wrong = match value["type"].as_str() {
                    Some("string") => serde_json::json!([7]),
                    other => panic!("{path:?}.{key}: item type {other:?} is not mirrored"),
                };
                assert!(
                    !accepts(&with_key(path, key, item_wrong)),
                    "{path:?}.{key}: a wrong item"
                );
                for item_keyword in value.as_object().expect("items is an object").keys() {
                    if item_keyword != "type" && !is_annotation(item_keyword) {
                        unmirrored(path, item_keyword);
                    }
                }
            }
            other if is_annotation(other) => {}
            other => unmirrored(path, other),
        }
    }
}

/// Check one `oneOf` branch of `path.key`: its example is accepted; a
/// string branch carries no other keyword, an object branch is a schema
/// level of its own.
fn check_branch(path: &[&str], key: &str, branch: &serde_json::Value) {
    let example = branch["examples"][0].clone();
    assert!(
        accepts(&with_key(path, key, example)),
        "{path:?}.{key}: a branch's example"
    );
    match branch["type"].as_str() {
        Some("string") => {
            for keyword in branch.as_object().expect("a branch is an object").keys() {
                if keyword != "type" && !is_annotation(keyword) {
                    unmirrored(path, keyword);
                }
            }
        }
        Some("object") => {
            let mut nested = path.to_vec();
            nested.push(key);
            check_level(branch, &nested);
        }
        other => panic!("{path:?}.{key}: branch type {other:?} is not mirrored"),
    }
}

/// The smallest document the reader accepts.
fn minimal() -> serde_json::Value {
    serde_json::json!({})
}

/// The object at `path` inside `document`, each missing level created
/// holding its required keys at their first examples — the one path walk
/// both document builders share.
fn level_mut<'a>(
    document: &'a mut serde_json::Value,
    path: &[&str],
) -> &'a mut serde_json::Map<String, serde_json::Value> {
    let schema = published_schema();
    let mut rule = &schema;
    let mut level = document;
    for segment in path {
        rule = &rule["properties"][*segment];
        if let Some(branches) = rule["oneOf"].as_array() {
            rule = branches
                .iter()
                .find(|branch| branch["type"] == "object")
                .expect("an object branch");
        }
        let required: serde_json::Map<_, _> = rule["required"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|key| {
                let key = key.as_str().expect("a key");
                (
                    key.to_string(),
                    rule["properties"][key]["examples"][0].clone(),
                )
            })
            .collect();
        level = level
            .as_object_mut()
            .expect("an object level")
            .entry(segment.to_string())
            .or_insert_with(|| serde_json::Value::Object(required));
    }
    level.as_object_mut().expect("an object level")
}

/// The minimal document with `key` set to `value` at `path`.
fn with_key(path: &[&str], key: &str, value: serde_json::Value) -> serde_json::Value {
    let mut document = minimal();
    level_mut(&mut document, path).insert(key.to_string(), value);
    document
}

/// The minimal document with `key` removed at `path` (the level itself
/// present, so a required key's absence is the only change).
fn without_key(path: &[&str], key: &str) -> serde_json::Value {
    let mut document = minimal();
    level_mut(&mut document, path).remove(key);
    document
}

/// The reader's verdict on one document (JSON is YAML).
fn accepts(document: &serde_json::Value) -> bool {
    parse(document.to_string().as_bytes(), STORE_CONFIG_FILE).is_ok()
}
