//! A string a vault cannot hold written raw is escaped, never left as a
//! file the loader refuses: the byte order mark (U+FEFF) is printable
//! YAML that the reader rejects anywhere inside a document, so the
//! emitter writes it as an escape and the value comes back byte-exact —
//! as a key value, as a plain property and as a label (the directory
//! name plus the frontmatter's first line), through checkpoint, WAL
//! replay and read-only reopens.

use std::collections::BTreeMap;
use std::path::Path;

use relate::{Database, OpenMode, SnapshotCodecKind, Value};

use crate::common;

use common::store::opts;

const BOM: &str = "\u{FEFF}";

fn params(name: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("n".to_string(), Value::String(name.into()))])
}

fn open(uri: &str, mode: OpenMode) -> Database {
    let mut options = opts(SnapshotCodecKind::Markdown);
    options.mode = mode;
    Database::open_with(uri, options).unwrap_or_else(|e| panic!("open {mode:?} {uri}: {e}"))
}

/// Every vault file outside the engine sidecar, as raw bytes.
fn vault_files(root: &Path) -> Vec<(String, Vec<u8>)> {
    relate_test_support::walk_tree(root, |path, rel| {
        (rel.to_string(), std::fs::read(path).unwrap())
    })
    .into_iter()
    .filter(|(rel, _)| !rel.starts_with(".relate/"))
    .collect()
}

fn names(db: &Database, cypher: &str) -> Vec<String> {
    let mut conn = db.connect().unwrap();
    let result = conn.query(cypher).unwrap();
    let mut out: Vec<String> = result
        .rows
        .iter()
        .map(|row| match &row[0] {
            Value::String(s) => s.to_string(),
            other => panic!("not a string: {other:?}"),
        })
        .collect();
    out.sort();
    out
}

/// Write `create` (one statement over `$n`), checkpoint, then prove the
/// file holds no raw mark and `read` returns exactly `expected` from a
/// read-write reopen and a read-only reopen.
fn round_trip(create: &str, name: &str, read: &str, expected: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    let uri = vault.to_str().unwrap();
    {
        let db = open(uri, OpenMode::default());
        let mut conn = db.connect().unwrap();
        conn.query("CREATE (:Person {name: 'seed'})").unwrap();
        conn.query_with_params(create, params(name)).unwrap();
        db.checkpoint().unwrap();
    }
    // The generated view files carry file names in wikilinks (body
    // text, which the reader accepts); the YAML frontmatter is where a
    // raw mark is refused, so that is the block that must hold none.
    for (file, bytes) in vault_files(&vault) {
        let text = String::from_utf8_lossy(&bytes);
        let Some(rest) = text.strip_prefix("---\n") else {
            continue;
        };
        let frontmatter = rest.split("\n---\n").next().unwrap();
        assert!(
            !frontmatter.contains(BOM),
            "{file}: a raw byte order mark reached the frontmatter: {frontmatter:?}"
        );
    }
    let mut expected: Vec<&str> = expected.to_vec();
    expected.sort_unstable();
    for mode in [OpenMode::default(), OpenMode::ReadOnly] {
        let db = open(uri, mode);
        assert_eq!(names(&db, read), expected, "{mode:?}");
    }
}

#[test]
fn a_key_value_with_a_byte_order_mark_round_trips() {
    let key = format!("{BOM}x");
    round_trip(
        "CREATE (:Person {name: $n})",
        &key,
        "MATCH (p:Person) RETURN p.name AS n",
        &[&key, "seed"],
    );
    let trailing = format!("x{BOM}");
    round_trip(
        "CREATE (:Person {name: $n})",
        &trailing,
        "MATCH (p:Person) RETURN p.name AS n",
        &[&trailing, "seed"],
    );
}

#[test]
fn a_plain_property_with_a_byte_order_mark_round_trips() {
    // The mark rides a property of the seed-keyed node, so only the
    // frontmatter holds it (the file name is plain).
    let note = format!("a{BOM}b");
    round_trip(
        "CREATE (:Person {name: 'carrier', note: $n})",
        &note,
        "MATCH (p:Person) WHERE p.note IS NOT NULL RETURN p.note AS n",
        &[&note],
    );
    let long = format!("{}{BOM}{}", "x".repeat(70), "y".repeat(70));
    round_trip(
        "CREATE (:Person {name: 'carrier', note: $n})",
        &long,
        "MATCH (p:Person) WHERE p.note IS NOT NULL RETURN p.note AS n",
        &[&long],
    );
}

#[test]
fn a_label_with_a_byte_order_mark_round_trips() {
    let label = format!("L{BOM}");
    let create = format!("CREATE (:`{label}` {{name: $n}})");
    let read = format!("MATCH (p:`{label}`) RETURN p.name AS n");
    round_trip(&create, "member", &read, &["member"]);
}

#[test]
fn a_mark_committed_to_the_wal_replays_without_a_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    let uri = vault.to_str().unwrap();
    let note = format!("{BOM}wal");
    {
        let db = open(uri, OpenMode::default());
        let mut conn = db.connect().unwrap();
        conn.query("CREATE (:Person {name: 'seed'})").unwrap();
        db.checkpoint().unwrap();
        conn.query_with_params("CREATE (:Person {name: 'later', note: $n})", params(&note))
            .unwrap();
    }
    for mode in [OpenMode::default(), OpenMode::ReadOnly] {
        let db = open(uri, mode);
        assert_eq!(
            names(
                &db,
                "MATCH (p:Person) WHERE p.note IS NOT NULL RETURN p.note AS n"
            ),
            [note.as_str()],
            "{mode:?}"
        );
    }
}

/// The planted fault: a vault note carrying the mark raw is what an
/// emitter that skipped the escape would write. The reader refuses it,
/// naming the file and the rule, so the round-trip tests above go red
/// the moment the emitter stops escaping — and the refusal itself stays
/// the typed storage error, never a silent drop of the value.
#[test]
fn a_raw_byte_order_mark_in_frontmatter_is_refused_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    relate_test_support::write_file(
        &vault.join("Person/seed.md"),
        format!("---\ntype: Person\nname: seed\nnote: x{BOM}y\n---\n").as_bytes(),
    );
    let err = Database::open_with(vault.to_str().unwrap(), opts(SnapshotCodecKind::Markdown))
        .err()
        .expect("a raw byte order mark inside frontmatter must refuse the open");
    let text = err.to_string();
    assert!(text.contains("Person/seed.md"), "{text}");
    assert!(text.contains("byte order mark"), "{text}");
}
