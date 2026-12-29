//! The constraint-kind x write-path matrix: every constraint kind
//! (unique, node key, existence, property type, label existence, endpoint
//! labels; node and relationship forms) against every statement shape that
//! can bring a violating entity into the graph (`CREATE`, `MERGE`,
//! `UNWIND … CREATE`, `CALL { … } IN TRANSACTIONS`, `LOAD CSV … CREATE`, an
//! explicit transaction, `apoc.create.addLabels`) and against every statement
//! shape that breaks an existing entity (`SET n.p = dup`, `SET n.p = null`,
//! `REMOVE`, `SET n = {..}`, `SET n += {..}`, `SET n:L`, a wrong-typed `SET`).
//! Each cell either refuses
//! with the same typed `ConstraintValidationFailed` the plain `CREATE`
//! gets, or is listed as not applicable with its reason; after a refusal the
//! graph is read back and must equal what it was. `matrix.rs` carries the
//! per-trigger exact error texts.

use crate::support::*;

/// What a red write-path cell tells whoever hit it: a constraint that stops
/// refusing through one path is an engine bug, never a test to adjust.
const FIX: &str = "\nWhy it is a rule: the matrix pins that every constraint kind refuses through every write path (and after a reopen, from the WAL and from a checkpoint).\nHow to fix: the named kind admitted a violating write through the named path: add the check on that path (write-time unique check in overlay/unique.rs, end-of-statement validation, or commit admission) and keep the other layers. Never narrow the matrix or the path list to pass.\nEscalate when: a new write path or constraint kind is added: extend the matrix in the same change; ask the human driver if a path cannot be covered.\nAll gates: docs/testing/verification-gates.md";

/// One constraint kind: its DDL, a seed that makes the pattern collide
/// where the kind is about uniqueness, the violating `CREATE` pattern, and
/// a `MERGE` pattern that does not match the seed (so it takes the create
/// branch) while violating the same constraint.
struct Kind {
    name: &'static str,
    ddl: &'static str,
    seed: Option<&'static str>,
    bad: &'static str,
    merge_bad: &'static str,
    /// A label-existence kind also has the `apoc.create.addLabels` path:
    /// the seed node carries only `from`, the call adds the labels.
    add_labels: Option<(&'static str, &'static str)>,
}

const KINDS: &[Kind] = &[
    Kind {
        name: "unique/node",
        ddl: UNIQUE,
        seed: Some("CREATE (:P {id: 1})"),
        bad: "(:P {id: 1})",
        merge_bad: "(:P {id: 1, tag: 'n'})",
        add_labels: Some(("CREATE (:X {id: 1})", "P")),
    },
    Kind {
        name: "unique/rel",
        ddl: REL_UNIQUE,
        seed: Some("CREATE ()-[:R {id: 1}]->()"),
        bad: "()-[:R {id: 1}]->()",
        merge_bad: "(:A)-[:R {id: 1}]->(:B)",
        add_labels: None,
    },
    Kind {
        name: "key/node-duplicate",
        ddl: KEY,
        seed: Some("CREATE (:P {k: 1})"),
        bad: "(:P {k: 1})",
        merge_bad: "(:P {k: 1, tag: 'n'})",
        add_labels: Some(("CREATE (:X {k: 1})", "P")),
    },
    Kind {
        name: "key/node-missing",
        ddl: KEY,
        seed: None,
        bad: "(:P)",
        merge_bad: "(:P {tag: 'n'})",
        add_labels: Some(("CREATE (:X)", "P")),
    },
    Kind {
        name: "key/rel-duplicate",
        ddl: REL_KEY,
        seed: Some("CREATE ()-[:R {k: 1}]->()"),
        bad: "()-[:R {k: 1}]->()",
        merge_bad: "(:A)-[:R {k: 1}]->(:B)",
        add_labels: None,
    },
    Kind {
        name: "key/rel-missing",
        ddl: REL_KEY,
        seed: None,
        bad: "()-[:R]->()",
        merge_bad: "(:A)-[:R]->(:B)",
        add_labels: None,
    },
    Kind {
        name: "exists/node",
        ddl: EXISTS,
        seed: None,
        bad: "(:P)",
        merge_bad: "(:P {tag: 'n'})",
        add_labels: Some(("CREATE (:X)", "P")),
    },
    Kind {
        name: "exists/rel",
        ddl: REL_EXISTS,
        seed: None,
        bad: "()-[:R]->()",
        merge_bad: "(:A)-[:R]->(:B)",
        add_labels: None,
    },
    Kind {
        name: "type/node",
        ddl: TYPED,
        seed: None,
        bad: "(:P {age: 'x'})",
        merge_bad: "(:P {age: 'x', tag: 'n'})",
        add_labels: Some(("CREATE (:X {age: 'x'})", "P")),
    },
    Kind {
        name: "type/rel",
        ddl: REL_TYPED,
        seed: None,
        bad: "()-[:R {t: 'x'}]->()",
        merge_bad: "(:A)-[:R {t: 'x'}]->(:B)",
        add_labels: None,
    },
    Kind {
        name: "label-existence",
        ddl: LABEL_EXISTENCE,
        seed: None,
        bad: "(:P)",
        merge_bad: "(:P {tag: 'n'})",
        add_labels: Some(("CREATE (:X)", "P")),
    },
    Kind {
        name: "source-label",
        ddl: SOURCE_LABEL,
        seed: None,
        bad: "()-[:R]->()",
        merge_bad: "(:X)-[:R]->(:Y)",
        add_labels: None,
    },
    Kind {
        name: "target-label",
        ddl: TARGET_LABEL,
        seed: None,
        bad: "()-[:R]->()",
        merge_bad: "(:X)-[:R]->(:Y)",
        add_labels: None,
    },
];

/// The trigger statements that change an entity that already exists: the
/// `(path, extra seed, statement)` rows of a kind. `SET n.p = dup` and
/// `SET n += {..}` / `SET n = {..}` map writes, `SET n.p = null` and
/// `REMOVE n.p`, `SET n:L` on an entity that lacks what `L` requires, a
/// wrong-typed `SET`, and the same on relationships. A kind absent from the
/// list has none that violates (a property type admits `null`, so
/// `type/*` has no null or `REMOVE` row; a relationship's type is fixed, so
/// no relationship kind has a label row).
fn mutations(kind: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match kind {
        "unique/node" => &[
            (
                "set-property",
                "CREATE (:P {id: 2})",
                "MATCH (n:P {id: 2}) SET n.id = 1",
            ),
            (
                "set-map-plus",
                "CREATE (:P {id: 2})",
                "MATCH (n:P {id: 2}) SET n += {id: 1}",
            ),
            (
                "set-map",
                "CREATE (:P {id: 2})",
                "MATCH (n:P {id: 2}) SET n = {id: 1}",
            ),
            ("set-label", "CREATE (:X {id: 1})", "MATCH (n:X) SET n:P"),
        ],
        "unique/rel" => &[
            (
                "set-property",
                "CREATE ()-[:R {id: 2}]->()",
                "MATCH ()-[r:R {id: 2}]->() SET r.id = 1",
            ),
            (
                "set-map-plus",
                "CREATE ()-[:R {id: 2}]->()",
                "MATCH ()-[r:R {id: 2}]->() SET r += {id: 1}",
            ),
            (
                "set-map",
                "CREATE ()-[:R {id: 2}]->()",
                "MATCH ()-[r:R {id: 2}]->() SET r = {id: 1}",
            ),
        ],
        "key/node-duplicate" => &[
            (
                "set-property",
                "CREATE (:P {k: 2})",
                "MATCH (n:P {k: 2}) SET n.k = 1",
            ),
            (
                "set-map-plus",
                "CREATE (:P {k: 2})",
                "MATCH (n:P {k: 2}) SET n += {k: 1}",
            ),
            (
                "set-map",
                "CREATE (:P {k: 2})",
                "MATCH (n:P {k: 2}) SET n = {k: 1}",
            ),
            ("set-label", "CREATE (:X {k: 1})", "MATCH (n:X) SET n:P"),
        ],
        "key/node-missing" => &[
            (
                "set-null",
                "CREATE (:P {k: 1})",
                "MATCH (n:P) SET n.k = null",
            ),
            ("remove", "CREATE (:P {k: 1})", "MATCH (n:P) REMOVE n.k"),
            ("set-map", "CREATE (:P {k: 1})", "MATCH (n:P) SET n = {}"),
            (
                "set-map-plus-null",
                "CREATE (:P {k: 1})",
                "MATCH (n:P) SET n += {k: null}",
            ),
            ("set-label", "CREATE (:X)", "MATCH (n:X) SET n:P"),
        ],
        "key/rel-duplicate" => &[
            (
                "set-property",
                "CREATE ()-[:R {k: 2}]->()",
                "MATCH ()-[r:R {k: 2}]->() SET r.k = 1",
            ),
            (
                "set-map-plus",
                "CREATE ()-[:R {k: 2}]->()",
                "MATCH ()-[r:R {k: 2}]->() SET r += {k: 1}",
            ),
            (
                "set-map",
                "CREATE ()-[:R {k: 2}]->()",
                "MATCH ()-[r:R {k: 2}]->() SET r = {k: 1}",
            ),
        ],
        "key/rel-missing" => &[
            (
                "set-null",
                "CREATE ()-[:R {k: 1}]->()",
                "MATCH ()-[r:R]->() SET r.k = null",
            ),
            (
                "remove",
                "CREATE ()-[:R {k: 1}]->()",
                "MATCH ()-[r:R]->() REMOVE r.k",
            ),
            (
                "set-map",
                "CREATE ()-[:R {k: 1}]->()",
                "MATCH ()-[r:R]->() SET r = {}",
            ),
            (
                "set-map-plus-null",
                "CREATE ()-[:R {k: 1}]->()",
                "MATCH ()-[r:R]->() SET r += {k: null}",
            ),
        ],
        "exists/node" => &[
            (
                "set-null",
                "CREATE (:P {name: 'a'})",
                "MATCH (n:P) SET n.name = null",
            ),
            (
                "remove",
                "CREATE (:P {name: 'a'})",
                "MATCH (n:P) REMOVE n.name",
            ),
            (
                "set-map",
                "CREATE (:P {name: 'a'})",
                "MATCH (n:P) SET n = {}",
            ),
            (
                "set-map-plus-null",
                "CREATE (:P {name: 'a'})",
                "MATCH (n:P) SET n += {name: null}",
            ),
            ("set-label", "CREATE (:X)", "MATCH (n:X) SET n:P"),
        ],
        "exists/rel" => &[
            (
                "set-null",
                "CREATE ()-[:R {w: 1}]->()",
                "MATCH ()-[r:R]->() SET r.w = null",
            ),
            (
                "remove",
                "CREATE ()-[:R {w: 1}]->()",
                "MATCH ()-[r:R]->() REMOVE r.w",
            ),
            (
                "set-map",
                "CREATE ()-[:R {w: 1}]->()",
                "MATCH ()-[r:R]->() SET r = {}",
            ),
            (
                "set-map-plus-null",
                "CREATE ()-[:R {w: 1}]->()",
                "MATCH ()-[r:R]->() SET r += {w: null}",
            ),
        ],
        "type/node" => &[
            (
                "set-property",
                "CREATE (:P {age: 1})",
                "MATCH (n:P) SET n.age = 'x'",
            ),
            (
                "set-map-plus",
                "CREATE (:P {age: 1})",
                "MATCH (n:P) SET n += {age: 'x'}",
            ),
            (
                "set-map",
                "CREATE (:P {age: 1})",
                "MATCH (n:P) SET n = {age: 'x'}",
            ),
            ("set-label", "CREATE (:X {age: 'x'})", "MATCH (n:X) SET n:P"),
        ],
        "type/rel" => &[
            (
                "set-property",
                "CREATE ()-[:R {t: 1}]->()",
                "MATCH ()-[r:R]->() SET r.t = 'x'",
            ),
            (
                "set-map-plus",
                "CREATE ()-[:R {t: 1}]->()",
                "MATCH ()-[r:R]->() SET r += {t: 'x'}",
            ),
            (
                "set-map",
                "CREATE ()-[:R {t: 1}]->()",
                "MATCH ()-[r:R]->() SET r = {t: 'x'}",
            ),
        ],
        "label-existence" => &[
            ("set-label", "CREATE (:X)", "MATCH (n:X) SET n:P"),
            ("remove-label", "CREATE (:P:Q)", "MATCH (n:P) REMOVE n:Q"),
        ],
        "source-label" => &[(
            "remove-label",
            "CREATE (:A)-[:R]->(:B)",
            "MATCH (n:A) REMOVE n:A",
        )],
        "target-label" => &[(
            "remove-label",
            "CREATE (:A)-[:R]->(:B)",
            "MATCH (n:B) REMOVE n:B",
        )],
        other => panic!("no mutation rows for {other}"),
    }
}

/// The write paths. `Create` is the baseline every other path's error is
/// compared with.
#[derive(Clone, Copy, Debug)]
enum Path {
    Create,
    Merge,
    UnwindCreate,
    CallInTransactions,
    LoadCsv,
    ExplicitTransaction,
    AddLabels,
}

const PATHS: &[Path] = &[
    Path::Create,
    Path::Merge,
    Path::UnwindCreate,
    Path::CallInTransactions,
    Path::LoadCsv,
    Path::ExplicitTransaction,
    Path::AddLabels,
];

/// A store whose `LOAD CSV` root is `csv_dir`, carrying the kind's DDL and
/// seeds.
fn setup_kind(
    kind: &Kind,
    extra_seed: Option<&str>,
    csv_dir: &std::path::Path,
) -> relate::Connection {
    let db = relate::Database::open_with(
        ":memory:",
        relate::OpenOptions {
            load_csv_dir: Some(csv_dir.to_path_buf()),
            ..relate::OpenOptions::default()
        },
    )
    .unwrap();
    let mut c = db.connect().unwrap();
    for statement in std::iter::once(kind.ddl).chain(kind.seed).chain(extra_seed) {
        c.query(statement).unwrap();
    }
    c
}

/// The statement of `path` for `kind`, or `None` when the path does not
/// apply (a merge/add-labels pattern the kind has no form of).
fn statement(kind: &Kind, path: Path, csv: &str) -> Option<String> {
    Some(match path {
        Path::Create => format!("CREATE {}", kind.bad),
        Path::Merge => format!("MERGE {}", kind.merge_bad),
        Path::UnwindCreate => format!("UNWIND [0] AS i CREATE {}", kind.bad),
        Path::CallInTransactions => format!(
            "UNWIND [0] AS i CALL {{ WITH i CREATE {} }} IN TRANSACTIONS OF 1 ROWS",
            kind.bad
        ),
        Path::LoadCsv => format!("LOAD CSV FROM '{csv}' AS row CREATE {}", kind.bad),
        Path::ExplicitTransaction => format!("CREATE {}", kind.bad),
        Path::AddLabels => {
            let (_, label) = kind.add_labels?;
            format!("MATCH (n:X) CALL apoc.create.addLabels(n, ['{label}']) YIELD node RETURN node")
        }
    })
}

fn refusal(c: &mut relate::Connection, kind: &Kind, path: Path, text: &str) -> String {
    if let Path::ExplicitTransaction = path {
        c.begin().unwrap();
        let first = c.query(text).err().map(|e| e.to_string());
        let error = match first {
            Some(error) => error,
            None => c
                .commit()
                .expect_err("an invalid transaction must not commit")
                .to_string(),
        };
        let _ = c.rollback();
        return error;
    }
    c.query(text)
        .err()
        .unwrap_or_else(|| panic!("{} via {path:?}: `{text}` was admitted{FIX}", kind.name))
        .to_string()
}

/// Run every write path of every kind in `kinds`; the number of creating
/// cells, the number of all cells, and a line per cell that did not refuse
/// with `ConstraintValidationFailed` and leave the graph as it was.
fn run_matrix(kinds: &[Kind]) -> (usize, usize, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("rows.csv");
    std::fs::write(&file, "x\n").unwrap();
    let csv = "rows.csv".to_string();
    let mut cells = 0;
    let mut failures = Vec::new();
    for kind in kinds {
        let baseline = {
            let mut c = setup_kind(kind, None, dir.path());
            refusal(
                &mut c,
                kind,
                Path::Create,
                &statement(kind, Path::Create, &csv).unwrap(),
            )
        };
        assert!(
            baseline.contains("ConstraintValidationFailed"),
            "{}: {baseline}{FIX}",
            kind.name
        );
        for &path in PATHS {
            let extra = match (path, kind.add_labels) {
                (Path::AddLabels, Some((seed, _))) => Some(seed),
                _ => None,
            };
            let Some(text) = statement(kind, path, &csv) else {
                continue;
            };
            let mut c = setup_kind(kind, extra, dir.path());
            let before = dump(&mut c);
            let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                refusal(&mut c, kind, path, &text)
            }));
            cells += 1;
            match error {
                Err(_) => failures.push(format!("{} via {path:?}: admitted `{text}`", kind.name)),
                Ok(error) => {
                    if !error.contains("ConstraintValidationFailed") {
                        failures.push(format!("{} via {path:?}: wrong error: {error}", kind.name));
                    } else if matches!(
                        path,
                        Path::UnwindCreate
                            | Path::CallInTransactions
                            | Path::LoadCsv
                            | Path::ExplicitTransaction
                    ) && error != baseline
                    {
                        failures.push(format!(
                            "{} via {path:?}: error differs from CREATE's:\n  {error}\n  {baseline}",
                            kind.name
                        ));
                    }
                    if dump(&mut c) != before {
                        failures.push(format!(
                            "{} via {path:?}: graph changed after the refusal",
                            kind.name
                        ));
                    }
                }
            }
        }
    }
    // 13 kinds x 7 creating paths = 91, less the seven relationship kinds
    // that have no `apoc.create.addLabels` form (a relationship has no
    // labels), plus the existing-entity rows below.
    let creating = cells;
    for kind in kinds {
        for &(path, extra, text) in mutations(kind.name) {
            let mut c = setup_kind(kind, Some(extra), dir.path());
            let before = dump(&mut c);
            cells += 1;
            match c.query(text) {
                Ok(_) => failures.push(format!("{} via {path}: admitted `{text}`", kind.name)),
                Err(error) => {
                    let error = error.to_string();
                    if !error.contains("ConstraintValidationFailed") {
                        failures.push(format!("{} via {path}: wrong error: {error}", kind.name));
                    }
                    if dump(&mut c) != before {
                        failures.push(format!(
                            "{} via {path}: graph changed after the refusal",
                            kind.name
                        ));
                    }
                }
            }
        }
    }
    (creating, cells, failures)
}

#[test]
fn every_kind_refuses_through_every_write_path() {
    let (creating, cells, failures) = run_matrix(KINDS);
    assert_eq!(creating, 91 - 7, "the creating paths changed shape");
    assert!(
        failures.is_empty(),
        "{} of {cells} cells:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The matrix can fail: a kind whose constraint is never created (its DDL is
/// a no-op) admits the violating write, and the matrix goes red on it.
#[test]
fn a_kind_whose_constraint_check_is_missing_turns_the_matrix_red() {
    let planted = [Kind {
        name: "planted/no-constraint",
        ddl: "RETURN 1",
        seed: None,
        bad: "(:P {id: 1})",
        merge_bad: "(:P {id: 1, tag: 'n'})",
        add_labels: None,
    }];
    let red = std::panic::catch_unwind(|| run_matrix(&planted));
    let Err(panic) = red else {
        panic!("a kind that enforces nothing must turn the matrix red");
    };
    let text = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .expect("the matrix panics with a message");
    assert!(
        text.contains("planted/no-constraint") && text.contains("was admitted"),
        "{text}"
    );
}

/// Every kind still refuses after the store is closed and reopened, with
/// the constraint and its seed recovered from the WAL only and from a
/// checkpoint (the recovery paths that rebuild the key maps).
fn kinds_refuse_after_reopen(checkpoint: bool) {
    for kind in KINDS {
        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap();
        {
            let db = relate::Database::open(uri).unwrap();
            let mut c = db.connect().unwrap();
            for statement in std::iter::once(kind.ddl).chain(kind.seed) {
                c.query(statement).unwrap();
            }
            if checkpoint {
                db.checkpoint().unwrap();
            }
            drop(c);
            db.leak_without_checkpoint();
        }
        let db = relate::Database::open(uri).unwrap();
        let mut c = db.connect().unwrap();
        let before = dump(&mut c);
        let text = format!("CREATE {}", kind.bad);
        let error = c
            .query(&text)
            .err()
            .unwrap_or_else(|| {
                panic!(
                    "{} (checkpoint={checkpoint}): `{text}` admitted{FIX}",
                    kind.name
                )
            })
            .to_string();
        assert!(
            error.contains("ConstraintValidationFailed"),
            "{} (checkpoint={checkpoint}): {error}{FIX}",
            kind.name
        );
        assert_eq!(
            dump(&mut c),
            before,
            "{} (checkpoint={checkpoint})",
            kind.name
        );
    }
}

#[test]
fn every_kind_refuses_after_a_reopen_from_the_wal() {
    kinds_refuse_after_reopen(false);
}

#[test]
fn every_kind_refuses_after_a_reopen_from_a_checkpoint() {
    kinds_refuse_after_reopen(true);
}

/// Two transactions open at once, each making the same key value: the
/// commit-admission loop (ADR-0439) lets exactly one commit and refuses the
/// other with the retryable `Conflict`, and the graph holds one holder. The
/// first column is the kind, the second the `CREATE` that makes a holder, the
/// third a pair of seeds and the `SET`s that move each seed to one value.
const CONCURRENT: &[(&str, &str, [&str; 2], [&str; 2])] = &[
    (
        "unique/node",
        "CREATE (:P {id: 77})",
        ["CREATE (:P {id: 1})", "CREATE (:P {id: 2})"],
        [
            "MATCH (n:P {id: 1}) SET n.id = 9",
            "MATCH (n:P {id: 2}) SET n.id = 9",
        ],
    ),
    (
        "unique/rel",
        "CREATE ()-[:R {id: 77}]->()",
        ["CREATE ()-[:R {id: 1}]->()", "CREATE ()-[:R {id: 2}]->()"],
        [
            "MATCH ()-[r:R {id: 1}]->() SET r.id = 9",
            "MATCH ()-[r:R {id: 2}]->() SET r.id = 9",
        ],
    ),
    (
        "key/node-duplicate",
        "CREATE (:P {k: 77})",
        ["CREATE (:P {k: 1})", "CREATE (:P {k: 2})"],
        [
            "MATCH (n:P {k: 1}) SET n.k = 9",
            "MATCH (n:P {k: 2}) SET n.k = 9",
        ],
    ),
    (
        "key/rel-duplicate",
        "CREATE ()-[:R {k: 77}]->()",
        ["CREATE ()-[:R {k: 1}]->()", "CREATE ()-[:R {k: 2}]->()"],
        [
            "MATCH ()-[r:R {k: 1}]->() SET r.k = 9",
            "MATCH ()-[r:R {k: 2}]->() SET r.k = 9",
        ],
    ),
];

/// Both transactions write, then commit one after the other: the second
/// commit is the `Conflict`, and `holders` counts the entities left carrying
/// the value.
fn two_writers_one_winner(kind: &Kind, seeds: &[&str], writes: [&str; 2], holders: &str) {
    let db = relate::Database::open(":memory:").unwrap();
    let mut setup = db.connect().unwrap();
    for statement in std::iter::once(kind.ddl).chain(seeds.iter().copied()) {
        setup.query(statement).unwrap();
    }
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    first.query(writes[0]).unwrap();
    second.query(writes[1]).unwrap();
    first.commit().unwrap();
    assert!(
        matches!(second.commit(), Err(relate::Error::Conflict)),
        "{}: the second concurrent commit must be refused with Conflict",
        kind.name
    );
    let mut check = db.connect().unwrap();
    assert_eq!(
        crate::common::rows::scalar(&mut check, holders),
        relate::Value::Int(1),
        "{}: exactly one holder",
        kind.name
    );
}

#[test]
fn concurrent_commits_of_one_key_value_let_one_through() {
    for (name, create, seeds, sets) in CONCURRENT {
        let kind = KINDS.iter().find(|kind| kind.name == *name).unwrap();
        let (count_create, count_set) = if name.ends_with("/rel") || name.ends_with("rel-duplicate")
        {
            (
                "MATCH ()-[r:R]->() WHERE r.id = 77 OR r.k = 77 RETURN count(r)",
                "MATCH ()-[r:R]->() WHERE r.id = 9 OR r.k = 9 RETURN count(r)",
            )
        } else {
            (
                "MATCH (n:P) WHERE n.id = 77 OR n.k = 77 RETURN count(n)",
                "MATCH (n:P) WHERE n.id = 9 OR n.k = 9 RETURN count(n)",
            )
        };
        two_writers_one_winner(kind, &[], [create, create], count_create);
        two_writers_one_winner(kind, seeds, *sets, count_set);
    }
}

/// The realistic import failure: the destination already holds a row that
/// collides with an incoming one on a constraint the MERGE key does not
/// cover. `relate push` writes `UNWIND $rows AS row MERGE (n:L {key:
/// row.key.key}) SET n += row.props` (ADR-0401): the MERGE finds no node
/// under the new key, creates it, and the `SET n += row.props` lands a
/// value another node holds. The statement must refuse with the typed
/// violation and leave the destination as it was. Rows: the constraints,
/// the destination's rows, the import statement.
const IMPORT_COLLISIONS: &[(&str, &[&str], &str)] = &[
    (
        "unique second key",
        &[
            "CREATE CONSTRAINT p_name FOR (n:P) REQUIRE n.name IS UNIQUE",
            "CREATE CONSTRAINT p_id FOR (n:P) REQUIRE n.id IS UNIQUE",
            "CREATE (:P {name: 'a', id: 1})",
        ],
        "UNWIND [{key: {name: 'b'}, props: {id: 1}}] AS row \
         MERGE (n:P {name: row.key.name}) SET n += row.props",
    ),
    (
        "node key second key",
        &[
            "CREATE CONSTRAINT p_name FOR (n:P) REQUIRE n.name IS UNIQUE",
            "CREATE CONSTRAINT p_key FOR (n:P) REQUIRE n.k IS NODE KEY",
            "CREATE (:P {name: 'a', k: 1})",
        ],
        "UNWIND [{key: {name: 'b'}, props: {k: 1}}] AS row \
         MERGE (n:P {name: row.key.name}) SET n += row.props",
    ),
    (
        "node key left unset by the import row",
        &[
            "CREATE CONSTRAINT p_name FOR (n:P) REQUIRE n.name IS UNIQUE",
            "CREATE CONSTRAINT p_key FOR (n:P) REQUIRE n.k IS NODE KEY",
            "CREATE (:P {name: 'a', k: 1})",
        ],
        "UNWIND [{key: {name: 'b'}, props: {other: 1}}] AS row \
         MERGE (n:P {name: row.key.name}) SET n += row.props",
    ),
    (
        "relationship unique second key",
        &[
            "CREATE CONSTRAINT r_ref FOR ()-[r:R]-() REQUIRE r.ref IS UNIQUE",
            "CREATE CONSTRAINT r_id FOR ()-[r:R]-() REQUIRE r.id IS UNIQUE",
            "CREATE (:A {n: 1})-[:R {ref: 'x', id: 1}]->(:B {n: 1})",
        ],
        "UNWIND [{key: {ref: 'y'}, props: {id: 1}}] AS row \
         MATCH (a:A), (b:B) MERGE (a)-[r:R {ref: row.key.ref}]->(b) SET r += row.props",
    ),
];

#[test]
fn an_import_row_colliding_under_another_key_is_refused() {
    for (name, setup_statements, import) in IMPORT_COLLISIONS {
        let mut c = setup(setup_statements);
        let before = dump(&mut c);
        let error = c
            .query(import)
            .err()
            .unwrap_or_else(|| panic!("{name}: the colliding import row was admitted"))
            .to_string();
        assert!(
            error.contains("ConstraintValidationFailed"),
            "{name}: {error}"
        );
        assert_eq!(dump(&mut c), before, "{name}: the destination changed");
    }
}

#[test]
fn a_red_cell_says_what_to_do() {
    for part in ["Why it is a rule:", "How to fix:", "Escalate when:"] {
        assert!(FIX.contains(part), "{part}");
    }
}
