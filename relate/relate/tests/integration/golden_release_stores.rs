//! The release-produced golden stores, opened by the PR's engine (plan 2.10
//! leg A).
//!
//! Each set under `testdata/stores/` was written by a published release's
//! CLI (`scripts/golden_stores.py`) and is described by a `GOLDEN.toml`: the
//! producing version, the SHA256 of every file, what each store holds, and
//! the answers a fixed query set gave when the producing release read the
//! store itself. The sets: `v1.7.0` (format generation G2: manifest 9/10,
//! `MDBWAL03`/`04`, `value_encoding` 4-6 — clean and WAL-tail stores in
//! every codec and durability mode, a markdown vault, an ontology) and the
//! older `v1.5.0-checkpoint-only` (generation G1), whose record sits beside
//! the set so the set itself is never modified.
//!
//! The record is a restricted TOML subset (`[a.b]` headers, `key = value`
//! lines whose values are JSON-spelled strings, booleans or arrays); the
//! reader here parses exactly that, so the test needs no TOML dependency.
//! A committed copy is always opened through a temporary copy.

#![cfg(feature = "parquet")]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use relate::test_opts::{read_only, writable};
use relate::{Database, OpenOptions, SnapshotCodecKind, Value};
use relate_test_support::fs_snapshot::{snapshot_tree, EntrySnapshot};
use relate_test_support::{
    copy_dir_all, golden_store, hex, uri, walk_tree, GOLDEN_RECORDED_SETS, GOLDEN_STORE_SETS,
};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use crate::common;
use common::store::manifest_format_version;

/// The size budget of all of `testdata/stores/`.
const BUDGET_BYTES: u64 = 2 * 1024 * 1024;

/// A statement that changes nothing the recorded queries read, except the
/// label census, which the post-commit comparison skips.
const PROBE: &str = "CREATE (:GoldenProbe {name: 'probe'})";

struct Store {
    name: String,
    path: String,
    kind: String,
    markdown: bool,
    wal_tail: bool,
    ontology: bool,
    queries: Vec<(String, String)>,
    files: BTreeMap<String, String>,
    answers: BTreeMap<String, String>,
}

impl Store {
    /// Whether the store is one `.rl` file rather than a directory tree.
    fn bundle(&self) -> bool {
        self.kind == "bundle"
    }

    /// Whether the producing release recorded a uniqueness constraint (its
    /// `constraints` answer).
    fn constraints(&self) -> bool {
        self.answers.contains_key("constraints")
    }
}

struct Set {
    dir: &'static str,
    version: String,
    stores: Vec<Store>,
}

type Section = BTreeMap<String, Json>;

/// Parse the restricted TOML subset into `section path -> key -> value`.
fn parse_record(text: &str) -> BTreeMap<String, Section> {
    let mut sections: BTreeMap<String, Section> = BTreeMap::new();
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = header.to_string();
            sections.entry(current.clone()).or_default();
            continue;
        }
        let (key, value) = if line.starts_with('"') {
            let mut keys = serde_json::Deserializer::from_str(line).into_iter::<String>();
            let key = keys
                .next()
                .expect("a quoted key")
                .expect("a JSON string key");
            let rest = &line[keys.byte_offset()..];
            (key, rest.strip_prefix(" = ").expect("`key = value`"))
        } else {
            let (key, value) = line.split_once(" = ").expect("`key = value`");
            (key.to_string(), value)
        };
        let value = serde_json::from_str(value)
            .unwrap_or_else(|e| panic!("record line `{line}` is not a JSON-spelled value: {e}"));
        sections
            .entry(current.clone())
            .or_default()
            .insert(key, value);
    }
    sections
}

fn text(section: &Section, key: &str) -> String {
    section[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string"))
        .to_string()
}

fn strings(sections: &BTreeMap<String, Section>, path: &str) -> BTreeMap<String, String> {
    sections
        .get(path)
        .unwrap_or_else(|| panic!("record has no [{path}]"))
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().expect("a string value").to_string()))
        .collect()
}

fn load(dir: &'static str, record: &str) -> Set {
    let text_ = fs::read_to_string(golden_store(".", record)).unwrap();
    let sections = parse_record(&text_);
    let version = text(&sections["set"], "version");
    let mut stores = Vec::new();
    for (path, section) in &sections {
        let Some(name) = path.strip_prefix("stores.").filter(|n| !n.contains('.')) else {
            continue;
        };
        let queries = strings(&sections, &format!("queries.{}", text(section, "queries")))
            .into_iter()
            .collect();
        let entry_path = text(section, "path");
        let answers = strings(&sections, &format!("{path}.answers"));
        stores.push(Store {
            name: name.to_string(),
            kind: text(section, "kind").clone(),
            markdown: text(section, "format") == "markdown",
            wal_tail: section["wal_tail"]
                .as_bool()
                .expect("wal_tail is a boolean"),
            ontology: text(section, "preview") == "ontology",
            queries,
            files: strings(&sections, &format!("{path}.files")),
            answers,
            path: entry_path,
        });
    }
    assert!(!stores.is_empty(), "{record} records no store");
    Set {
        dir,
        version,
        stores,
    }
}

fn sets() -> Vec<Set> {
    GOLDEN_RECORDED_SETS
        .iter()
        .map(|(dir, record)| load(dir, record))
        .collect()
}

fn each_store(mut check: impl FnMut(&Set, &Store, &Path)) {
    for set in sets() {
        for store in &set.stores {
            let tmp = tempfile::tempdir().unwrap();
            let copy = tmp.path().join(&store.path);
            let committed = golden_store(set.dir, &store.path);
            if store.bundle() {
                fs::copy(&committed, &copy).unwrap();
            } else {
                copy_dir_all(&committed, &copy);
            }
            check(&set, store, &copy);
        }
    }
}

/// `base` carrying what the store needs to open: the markdown codec for a
/// vault, the `ontology` preview for an ontology store.
fn opts(store: &Store, base: OpenOptions) -> OpenOptions {
    let base = if store.markdown {
        OpenOptions {
            snapshot_codec: Some(SnapshotCodecKind::Markdown),
            ..base
        }
    } else {
        base
    };
    if store.ontology {
        common::ontology::with_ontology(base)
    } else {
        base
    }
}

fn json_of(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::from(*b),
        Value::Int(i) => Json::from(*i),
        Value::String(s) => Json::from(&**s),
        Value::List(items) => Json::Array(items.iter().map(json_of).collect()),
        other => panic!("the recorded queries project no {other:?}"),
    }
}

/// The rows of `query` as the CLI's `jsonl` mode prints them.
fn rows(db: &Database, query: &str) -> Vec<Json> {
    let result = db.connect().unwrap().query(query).unwrap();
    common::rows::rows_by_column(&result)
        .iter()
        .map(|row| Json::Object(row.iter().map(|(k, v)| (k.clone(), json_of(v))).collect()))
        .collect()
}

fn recorded(answer: &str) -> Vec<Json> {
    answer
        .lines()
        .map(|line| serde_json::from_str(line).expect("a recorded answer line is JSON"))
        .collect()
}

/// Assert every recorded query (except those containing `skip`) answers as
/// the producing release did.
fn assert_answers(db: &Database, set: &Set, store: &Store, skip: &str, when: &str) {
    let mut queried: Vec<&String> = store.queries.iter().map(|(name, _)| name).collect();
    queried.sort();
    let answered: Vec<&String> = store.answers.keys().collect();
    assert_eq!(
        queried, answered,
        "{}/{}: every recorded query has a recorded answer and every recorded answer a query",
        set.version, store.name
    );
    for (name, query) in &store.queries {
        if !skip.is_empty() && query.contains(skip) {
            continue;
        }
        assert_eq!(
            rows(db, query),
            recorded(&store.answers[name]),
            "{}/{}: query `{name}` {when}",
            set.version,
            store.name
        );
    }
}

/// The snapshot of the temp dir holding `copy` (one store per dir, so a
/// bundle file and a directory store snapshot alike).
fn copy_snapshot(copy: &Path) -> BTreeMap<String, EntrySnapshot> {
    snapshot_tree(copy.parent().expect("a copy lives in its own temp dir"))
}

/// The SHA-256 of every file of a golden store (a bundle file or a directory
/// store), keyed the way `GOLDEN.toml`'s `files` table is.
fn hashes_of(root: &Path) -> BTreeMap<String, String> {
    if root.is_file() {
        let name = root.file_name().unwrap().to_string_lossy().into_owned();
        BTreeMap::from([(name, hex(&Sha256::digest(fs::read(root).unwrap())))])
    } else {
        snapshot_tree(root)
            .into_iter()
            .filter_map(|(rel, entry)| match entry {
                EntrySnapshot::File(bytes) => Some((rel, hex(&Sha256::digest(bytes)))),
                EntrySnapshot::Dir => None,
                EntrySnapshot::Symlink(_) => {
                    panic!("{rel}: a golden store holds no symlink")
                }
            })
            .collect()
    }
}

/// Plan 2.10 leg A: the committed bytes are the bytes the release wrote — a
/// modified golden fails against the hashes its `GOLDEN.toml` records.
#[test]
fn a_committed_golden_store_still_hashes_to_its_record() {
    for set in sets() {
        for store in &set.stores {
            let actual = hashes_of(&golden_store(set.dir, &store.path));
            assert_eq!(
                actual, store.files,
                "{}/{}: the committed files differ from GOLDEN.toml",
                set.version, store.name
            );
        }
    }
}

/// The hash check can fail: a copy of each committed store matches its record
/// (the control), and the same copy with one byte appended to a file, or with
/// a file added, no longer does.
#[test]
fn a_modified_golden_file_fails_the_hash_check() {
    each_store(|set, store, copy| {
        let which = format!("{}/{}", set.version, store.name);
        assert_eq!(
            hashes_of(copy),
            store.files,
            "{which}: control: the untouched copy matches its record"
        );
        let victim = if copy.is_file() {
            copy.to_path_buf()
        } else {
            let first = store.files.keys().next().expect("a store records a file");
            copy.join(first)
        };
        let mut bytes = fs::read(&victim).unwrap();
        bytes.push(0);
        fs::write(&victim, &bytes).unwrap();
        assert_ne!(
            hashes_of(copy),
            store.files,
            "{which}: a modified file must not match its record"
        );
        bytes.pop();
        fs::write(&victim, &bytes).unwrap();
        if copy.is_dir() {
            fs::write(copy.join("stowaway.bin"), b"x").unwrap();
            assert_ne!(
                hashes_of(copy),
                store.files,
                "{which}: an added file must not match its record"
            );
        }
    });
}

/// Plan 2.10 leg A: no committed set under `testdata/stores/` escapes the
/// gate, and the committed stores stay inside the size budget.
#[test]
fn every_committed_set_is_gated_and_inside_the_size_budget() {
    let root = golden_store(".", "");
    for entry in fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().unwrap().is_dir() {
            assert!(
                GOLDEN_STORE_SETS.contains(&name.as_str())
                    || GOLDEN_RECORDED_SETS.iter().any(|(d, _)| *d == name),
                "testdata/stores/{name} is a store set no golden test opens: \
                 add it to GOLDEN_STORE_SETS or GOLDEN_RECORDED_SETS \
                 (relate-test-support)"
            );
        }
    }
    let total: u64 = walk_tree(&root, |path, _| fs::metadata(path).unwrap().len())
        .iter()
        .sum();
    assert!(
        total <= BUDGET_BYTES,
        "testdata/stores is {total} bytes, over {BUDGET_BYTES}"
    );
}

/// Plan 2.10 leg A: a read-only open of a release-written store changes no
/// byte and answers the recorded queries as the producing release did.
#[test]
fn a_read_only_open_of_a_release_store_is_byte_identical_and_answers_as_recorded() {
    each_store(|set, store, copy| {
        let before = copy_snapshot(copy);
        let db = Database::open_with(uri(copy), opts(store, read_only())).unwrap();
        assert_answers(&db, set, store, "", "on a read-only open");
        drop(db);
        assert_eq!(
            copy_snapshot(copy),
            before,
            "{}/{}: a read-only open wrote to the store",
            set.version,
            store.name
        );
    });
}

/// Plan 2.10 leg A: a writable open that commits nothing leaves a store
/// with no WAL tail byte-identical (ADR-0854), and every store still
/// answers the recorded queries — a tail store publishes its tail when the
/// open closes, so only its answers are held.
#[test]
fn a_writable_open_that_commits_nothing_leaves_a_release_store_untouched() {
    each_store(|set, store, copy| {
        let before = copy_snapshot(copy);
        let db = Database::open_with(uri(copy), opts(store, writable())).unwrap();
        assert_answers(&db, set, store, "", "on a writable open");
        drop(db);
        if !store.wal_tail {
            assert_eq!(
                copy_snapshot(copy),
                before,
                "{}/{}: a writable open that commits nothing wrote to the store",
                set.version,
                store.name
            );
        }
        let db = Database::open_with(uri(copy), opts(store, read_only())).unwrap();
        assert_answers(&db, set, store, "", "after the writable open closed");
    });
}

/// Plan 2.10 leg A: the first commit migrates a release store to the
/// current format, a reopen reads it, the recorded answers hold, and a
/// declared constraint still refuses a duplicate.
#[test]
fn a_commit_migrates_a_release_store_and_a_reopen_answers_as_recorded() {
    each_store(|set, store, copy| {
        let db = Database::open_with(uri(copy), opts(store, writable())).unwrap();
        db.connect().unwrap().execute(PROBE).unwrap();
        db.checkpoint().unwrap();
        drop(db);
        if !store.markdown && !copy.join("graph.json").exists() {
            let expect = if store.ontology { 10 } else { 9 };
            assert_eq!(
                manifest_format_version(copy),
                expect,
                "{}/{}: format changed: the publishing checkpoint no longer writes manifest \
                 format {expect}; add a golden for the new generation (see \
                 testdata/stores/README.md, \"Adding a golden set for a new format \
                 generation\") and update this expectation with it",
                set.version,
                store.name
            );
        }
        let db = Database::open_with(uri(copy), opts(store, read_only())).unwrap();
        assert_eq!(
            rows(&db, "MATCH (p:GoldenProbe) RETURN p.name AS name"),
            recorded(r#"{"name":"probe"}"#),
            "{}/{}: the committed probe survives the reopen",
            set.version,
            store.name
        );
        assert_answers(&db, set, store, "labels(", "after the migrating commit");
        drop(db);
        if store.constraints() {
            let db = Database::open_with(uri(copy), opts(store, writable())).unwrap();
            let refused = db
                .connect()
                .unwrap()
                .execute("CREATE (:Person {name: 'Dup', email: 'ada@example.com'})");
            assert!(
                matches!(&refused, Err(e) if matches!(
                    e.unlocated(),
                    relate::Error::UniquenessViolation { .. }
                )),
                "{}/{}: expected a uniqueness violation after the migration, got {refused:?}",
                set.version,
                store.name
            );
        }
    });
}
