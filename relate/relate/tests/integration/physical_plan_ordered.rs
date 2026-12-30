//! Differential tests for the nullable ordered top-k lowering over the
//! physical layer (ADR-1083, ADR-1010): the same statements over generated
//! data with the `physical-plan` preview on and off must answer
//! identically — columns, rows and error text — whatever the schema, null
//! density, key types, tie shape, bounds, hint and persistence state. The
//! off connection runs the interpreter and is the oracle. The index's
//! `readCount` shows which columns are read in key order.

use std::collections::BTreeMap;

use crate::common;
use common::fixtures::{connection, gated_connection, preview_options, reopened_with};
use common::rows::{column_ints, run};
use common::values::{int, params};
use relate::{PreviewFeature, Value};
use relate_test_support::rng::Rng;

#[derive(Clone, Copy, Debug)]
enum Keys {
    Ints,
    Strings,
    IntegralFloats,
    MixedIntNonIntegralFloat,
    WithNaN,
    AllSame,
    TiedThousands,
}

#[derive(Clone, Copy, Debug)]
enum Cover {
    Range,
    None,
    TextOnly,
    PointOnly,
}

struct Case {
    label: String,
    key: String,
    keys: Keys,
    null_pct: u64,
    cover: Cover,
}

impl Case {
    fn index_name(&self) -> String {
        format!("ix_{}", self.label.to_lowercase())
    }

    /// Whether the ordered operator may serve this case: a RANGE index over a
    /// key column the index can order (one `Int` or `String` family).
    fn orderable(&self) -> bool {
        matches!(self.cover, Cover::Range)
            && matches!(
                self.keys,
                Keys::Ints
                    | Keys::Strings
                    | Keys::IntegralFloats
                    | Keys::AllSame
                    | Keys::TiedThousands
            )
    }

    fn statements(&self) -> Vec<String> {
        let (l, k) = (&self.label, &self.key);
        let name = self.index_name();
        let mut out = Vec::new();
        match self.cover {
            Cover::Range => out.push(format!("CREATE RANGE INDEX {name} FOR (n:{l}) ON (n.{k})")),
            Cover::TextOnly => out.push(format!("CREATE TEXT INDEX {name} FOR (n:{l}) ON (n.{k})")),
            Cover::PointOnly => {
                out.push(format!("CREATE POINT INDEX {name} FOR (n:{l}) ON (n.{k})"))
            }
            Cover::None => {}
        }
        let (count, value) = match self.keys {
            Keys::Ints | Keys::MixedIntNonIntegralFloat | Keys::WithNaN => {
                (40, "(i * 37) % 23".to_string())
            }
            Keys::Strings => (40, "'s' + toString((i * 37) % 23)".to_string()),
            Keys::IntegralFloats => (40, "toFloat((i * 37) % 23)".to_string()),
            Keys::AllSame => (40, "7".to_string()),
            Keys::TiedThousands => (2600, "i % 3".to_string()),
        };
        let pct = self.null_pct;
        out.push(format!(
            "UNWIND range(1, {count}) AS i CREATE (:{l} {{{k}: CASE WHEN (i * 7) % 100 < {pct} THEN null ELSE {value} END, v: i}})"
        ));
        match self.keys {
            Keys::MixedIntNonIntegralFloat => {
                out.push(format!("CREATE (:{l} {{{k}: 2.5, v: 9001}})"))
            }
            Keys::WithNaN => out.push(format!("CREATE (:{l} {{{k}: 0.0 / 0.0, v: 9002}})")),
            _ => {}
        }
        out.push(format!(
            "CREATE (:{l} {{v: 9003}}), (:{l} {{{k}: null, v: 9004}})"
        ));
        out
    }

    fn queries(&self) -> Vec<String> {
        let (l, k) = (&self.label, &self.key);
        let mut qs = Vec::new();
        for dir in ["", " DESC"] {
            for page in [
                "",
                " LIMIT 5",
                " SKIP 3 LIMIT 5",
                " LIMIT 0",
                " SKIP 1000000",
                " SKIP $s LIMIT $l",
                " LIMIT $l",
            ] {
                qs.push(format!(
                    "MATCH (n:{l}) RETURN n.{k}, n.v ORDER BY n.{k}{dir}{page}"
                ));
            }
            for filter in [
                format!("n.{k} IS NOT NULL"),
                "n.v > 10".to_string(),
                "10 < n.v".to_string(),
                format!("n.v = 3 OR n.{k} IS NULL"),
                "size(toString(n.v)) = 2".to_string(),
            ] {
                qs.push(format!(
                    "MATCH (n:{l}) WHERE {filter} RETURN n.{k}, n.v ORDER BY n.{k}{dir} SKIP 2 LIMIT 7"
                ));
            }
            qs.push(format!(
                "MATCH (n:{l} WHERE n.v > 10) RETURN n.{k}, n.v ORDER BY n.{k}{dir} LIMIT 7"
            ));
            qs.push(format!(
                "MATCH (n:{l}) USING SCAN n:{l} RETURN n.{k}, n.v ORDER BY n.{k}{dir} LIMIT 7"
            ));
        }
        qs.push(format!(
            "MATCH (n:{l}) RETURN n.{k} ORDER BY n.{k} LIMIT $f"
        ));
        qs.push(format!(
            "MATCH (n:{l}) RETURN n.{k} ORDER BY n.{k} SKIP $missing LIMIT 0"
        ));
        qs
    }
}

fn param_sets() -> Vec<BTreeMap<String, Value>> {
    vec![
        params(&[("s", int(2)), ("l", int(6))]),
        params(&[("s", int(0)), ("l", int(0))]),
        params(&[("s", int(5000)), ("l", int(3))]),
        params(&[
            ("s", Value::Float(1.0)),
            ("l", int(2)),
            ("f", Value::Float(1.0)),
        ]),
        params(&[
            ("s", int(-1)),
            ("l", int(-1)),
            ("f", Value::Float(f64::NAN)),
        ]),
        params(&[("s", Value::Null), ("l", Value::Null), ("f", int(2))]),
    ]
}

/// Compare one statement on the off and on connections: columns, rows and
/// error text. Rendered with `Debug` so a NaN cell equals itself.
fn assert_same(
    off: &mut relate::Connection,
    on: &mut relate::Connection,
    query: &str,
    args: &BTreeMap<String, Value>,
) {
    let oracle = format!("PROFILE {query}");
    let off = off.query_with_params(&oracle, args.clone());
    let on = on.query_with_params(query, args.clone());
    match (off, on) {
        (Ok(off), Ok(on)) => {
            assert_eq!(
                off.header.columns, on.header.columns,
                "columns: {query} {args:?}"
            );
            assert_eq!(
                format!("{:?}", off.rows),
                format!("{:?}", on.rows),
                "rows: {query} {args:?}"
            );
        }
        (Err(off), Err(on)) => {
            assert_eq!(off.to_string(), on.to_string(), "error: {query} {args:?}");
        }
        (Ok(_), Err(e)) => panic!("off answered, on failed ({e}): {query} {args:?}"),
        (Err(e), Ok(_)) => panic!("off failed ({e}), on answered: {query} {args:?}"),
    }
}

fn compare_all(off: &mut relate::Connection, on: &mut relate::Connection, case: &Case) {
    for query in case.queries() {
        for args in param_sets() {
            assert_same(off, on, &query, &args);
        }
    }
}

fn gated() -> relate::Connection {
    gated_connection(&[PreviewFeature::PhysicalPlan])
}

fn generated_cases(seed: u64, count: usize) -> Vec<Case> {
    let mut rng = Rng(seed);
    let keys = [
        Keys::Ints,
        Keys::Strings,
        Keys::IntegralFloats,
        Keys::MixedIntNonIntegralFloat,
        Keys::WithNaN,
        Keys::AllSame,
        Keys::TiedThousands,
    ];
    let covers = [
        Cover::Range,
        Cover::Range,
        Cover::None,
        Cover::TextOnly,
        Cover::PointOnly,
    ];
    (0..count)
        .map(|i| Case {
            label: format!("Lbl{i}x{}", rng.below(1_000_000)),
            key: format!("key{}", rng.below(1_000_000)),
            keys: *rng.pick(&keys),
            null_pct: *rng.pick(&[0, 25, 50, 100]),
            cover: *rng.pick(&covers),
        })
        .collect()
}

#[test]
fn generated_schemas_answer_identically_with_the_preview_on_and_off() {
    for case in generated_cases(0x5eed_1083, 14) {
        let (mut off, mut on) = (connection(), gated());
        for statement in case.statements() {
            run(&mut off, &statement);
            run(&mut on, &statement);
        }
        compare_all(&mut off, &mut on, &case);
    }
}

#[test]
fn every_key_shape_and_density_is_covered_at_least_once() {
    use Keys::*;
    for keys in [
        Ints,
        Strings,
        IntegralFloats,
        MixedIntNonIntegralFloat,
        WithNaN,
        AllSame,
        TiedThousands,
    ] {
        for null_pct in [0, 25, 50, 100] {
            let case = Case {
                label: format!("Sweep{keys:?}{null_pct}"),
                key: "sweep_key".to_string(),
                keys,
                null_pct,
                cover: Cover::Range,
            };
            let (mut off, mut on) = (connection(), gated());
            for statement in case.statements() {
                run(&mut off, &statement);
                run(&mut on, &statement);
            }
            compare_all(&mut off, &mut on, &case);
        }
    }
}

fn read_count(c: &mut relate::Connection, name: &str) -> i64 {
    column_ints(
        c,
        &format!("SHOW INDEXES YIELD name, readCount WHERE name = '{name}' RETURN readCount"),
    )
    .first()
    .copied()
    .unwrap_or_else(|| panic!("SHOW INDEXES lists no index named {name}"))
}

/// The index's `readCount` moves for an orderable RANGE column and never for
/// an unorderable one, a TEXT/POINT-only cover or a `USING SCAN` statement.
/// The interpreter's own ordered rung moves it too, so the positive half pins
/// the contract of both paths; it does not prove the operator engaged (the
/// executor-level plan-shape tests do, a `Connection` `PROFILE` never carries
/// a physical plan).
#[test]
fn the_index_is_read_in_key_order_only_where_it_can_answer() {
    use Keys::*;
    for (keys, cover) in [
        (Ints, Cover::Range),
        (Strings, Cover::Range),
        (IntegralFloats, Cover::Range),
        (TiedThousands, Cover::Range),
        (MixedIntNonIntegralFloat, Cover::Range),
        (WithNaN, Cover::Range),
        (Ints, Cover::TextOnly),
        (Ints, Cover::PointOnly),
    ] {
        let case = Case {
            label: format!("Eng{keys:?}{cover:?}"),
            key: "k".to_string(),
            keys,
            null_pct: 25,
            cover,
        };
        let mut on = gated();
        for statement in case.statements() {
            run(&mut on, &statement);
        }
        let name = case.index_name();
        let (l, k) = (&case.label, &case.key);
        let before = read_count(&mut on, &name);
        run(
            &mut on,
            &format!("MATCH (n:{l}) RETURN n.{k} ORDER BY n.{k} LIMIT 3"),
        );
        let after = read_count(&mut on, &name);
        assert_eq!(
            after > before,
            case.orderable(),
            "index read? {keys:?} {cover:?}"
        );

        // The hint names the scan: the ordered operator never opens.
        let before = read_count(&mut on, &name);
        run(
            &mut on,
            &format!("MATCH (n:{l}) USING SCAN n:{l} RETURN n.{k} ORDER BY n.{k} LIMIT 3"),
        );
        assert_eq!(
            read_count(&mut on, &name),
            before,
            "USING SCAN reads no index: {keys:?}"
        );
    }
}

#[test]
fn a_walk_over_a_store_reopened_from_checkpoint_and_wal_answers_identically() {
    let case = Case {
        label: "Persisted".to_string(),
        key: "pk".to_string(),
        keys: Keys::TiedThousands,
        null_pct: 25,
        cover: Cover::Range,
    };
    let statements = case.statements();
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    let (_off_dir, mut off) = reopened_with(preview_options(&[]), &statements);
    let (_on_dir, mut on) = reopened_with(
        preview_options(&[PreviewFeature::PhysicalPlan]),
        &statements,
    );
    compare_all(&mut off, &mut on, &case);

    let before = read_count(&mut on, &case.index_name());
    run(
        &mut on,
        "MATCH (n:Persisted) RETURN n.pk ORDER BY n.pk LIMIT 3",
    );
    assert!(
        read_count(&mut on, &case.index_name()) > before,
        "index read after reopen"
    );
}

/// Rows only the WAL tail carries (a crash after the fsync, no closing
/// checkpoint) join the checkpointed ones: the replayed index answers the
/// same on both settings.
#[test]
fn a_store_with_a_wal_tail_past_its_checkpoint_answers_identically() {
    let case = Case {
        label: "Tailed".to_string(),
        key: "tk".to_string(),
        keys: Keys::Ints,
        null_pct: 25,
        cover: Cover::Range,
    };
    let reopen = |features: &[PreviewFeature]| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let uri = relate_test_support::uri(&path);
        let db = common::env_seam::open(
            uri,
            common::store::opts(relate_storage::SnapshotCodecKind::default()),
        );
        let mut c = db.connect().unwrap();
        for statement in case.statements() {
            run(&mut c, &statement);
        }
        db.checkpoint().unwrap();
        run(
            &mut c,
            "UNWIND range(100, 130) AS i CREATE (:Tailed {tk: i % 17, v: i})",
        );
        run(&mut c, "CREATE (:Tailed {v: 777})");
        drop(c);
        db.leak_without_checkpoint();
        let reopened = common::env_seam::open(uri, preview_options(features));
        (dir, reopened.connect().unwrap())
    };
    let (_d_off, mut off) = reopen(&[]);
    let (_d_on, mut on) = reopen(&[PreviewFeature::PhysicalPlan]);
    compare_all(&mut off, &mut on, &case);
}
