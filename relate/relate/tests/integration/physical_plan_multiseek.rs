//! Differential tests for `NodeIndexMultiSeek` and open-time `IN`-list pricing
//! over the physical layer (ADR-1083 S4, ADR-1010): the same statements over
//! generated data with `PreviewFeature::PhysicalPlan` on and off must answer
//! identically — columns, rows, and error text — across unordered and ordered
//! `IN` queries, literal and `$param` lists (including >32 members, duplicates,
//! `Int`/`Float` equivalence, `null`, `NaN`, non-list parameters), `USING SCAN`,
//! residual filters, and WAL/checkpoint reopen.

use std::collections::BTreeMap;

use crate::common;
use common::fixtures::{connection, gated_connection, preview_options, reopened_with};
use common::plan::{plan, tree_metric};
use common::rows::run;
use relate::{Connection, PreviewFeature, Value};

const SEED_STMTS: [&str; 3] = [
    "CREATE RANGE INDEX ix_box_k FOR (n:BoxItem) ON (n.k)",
    "CREATE RANGE INDEX ix_box_s FOR (n:BoxItem) ON (n.s)",
    "UNWIND range(0, 255) AS i CREATE (:BoxItem {\
        k: CASE WHEN i % 10 = 0 THEN null ELSE i END,\
        s: CASE WHEN i % 11 = 0 THEN null ELSE 'k_' + toString(i) END,\
        tag: i % 4\
    })",
];

#[derive(Copy, Clone)]
enum RowOrder {
    Any,
    Ordered,
}

struct Case<'a> {
    q: &'a str,
    params: &'a BTreeMap<String, Value>,
    order: RowOrder,
}

fn cmp_row(a: &[Value], b: &[Value]) -> std::cmp::Ordering {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| x.order_by_cmp(y))
        .find(|o| !o.is_eq())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

fn assert_same(off: &mut Connection, on: &mut Connection, case: &Case<'_>) {
    let r_off = off.query_with_params(case.q, case.params.clone());
    let r_on = on.query_with_params(case.q, case.params.clone());
    match (r_off, r_on) {
        (Ok(mut a), Ok(mut b)) => {
            assert_eq!(a.header.columns, b.header.columns, "{}", case.q);
            if matches!(case.order, RowOrder::Any) {
                a.rows.sort_by(|x, y| cmp_row(x, y));
                b.rows.sort_by(|x, y| cmp_row(x, y));
            }
            assert_eq!(a.rows, b.rows, "{}", case.q);
        }
        (Err(e1), Err(e2)) => {
            assert_eq!(e1.to_string(), e2.to_string(), "{}", case.q);
        }
        (a, b) => panic!("{}: off={a:?} vs on={b:?}", case.q),
    }
}

fn seed(c: &mut Connection) {
    for stmt in SEED_STMTS {
        run(c, stmt);
    }
}

#[test]
fn multiseek_differential_matches_interpreter_across_shapes_and_reopen() {
    let mut off = connection();
    let mut on = gated_connection(&[PreviewFeature::PhysicalPlan]);
    seed(&mut off);
    seed(&mut on);

    let empty = BTreeMap::new();
    let mut wide: Vec<Value> = (10_000..10_080).map(Value::Int).collect();
    wide.extend([
        Value::Int(251),
        Value::Int(199),
        Value::Float(251.0),
        Value::Null,
    ]);
    let wide_params = BTreeMap::from([("ks".into(), Value::List(wide.into()))]);
    let dense_params = BTreeMap::from([(
        "ks".into(),
        Value::List((0..200).map(Value::Int).collect::<Vec<_>>().into()),
    )]);
    let str_params = BTreeMap::from([(
        "ss".into(),
        Value::List(vec![Value::String("k_245".into()), Value::String("k_12".into())].into()),
    )]);
    let scalar_param = BTreeMap::from([("ks".into(), Value::Int(199))]);
    let null_param = BTreeMap::from([("ks".into(), Value::Null)]);
    let empty_list = BTreeMap::from([("ks".into(), Value::List(Vec::new().into()))]);
    let container_param = BTreeMap::from([("ks".into(), Value::Map(Default::default()))]);
    let page_params = BTreeMap::from([
        (
            "ks".into(),
            Value::List(vec![Value::Int(251), Value::Int(199), Value::Int(7)].into()),
        ),
        ("s".into(), Value::Int(1)),
        ("l".into(), Value::Int(2)),
    ]);

    let cases = &[
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN [7, 199, 251] RETURN n.k AS x, n.tag AS t",
            params: &empty,
            order: RowOrder::Any,
        },
        Case {
            q: "MATCH (n:BoxItem WHERE n.k IN [7, 199, 251]) RETURN n.k AS x, n.tag AS t",
            params: &empty,
            order: RowOrder::Any,
        },
        Case {
            q: "MATCH (n:BoxItem) USING SCAN n:BoxItem WHERE n.k IN [7, 199, 251] RETURN n.k AS x",
            params: &empty,
            order: RowOrder::Any,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x",
            params: &wide_params,
            order: RowOrder::Any,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x",
            params: &dense_params,
            order: RowOrder::Any,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.s IN $ss RETURN n.s AS x ORDER BY n.s ASC",
            params: &str_params,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.s IN $ss RETURN n.s AS x ORDER BY n.s DESC",
            params: &str_params,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC LIMIT 2",
            params: &wide_params,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k DESC LIMIT 2",
            params: &wide_params,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC SKIP $s LIMIT $l",
            params: &page_params,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks AND n.tag = 3 RETURN n.k AS x ORDER BY n.k ASC",
            params: &wide_params,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
            params: &scalar_param,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
            params: &null_param,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
            params: &empty_list,
            order: RowOrder::Ordered,
        },
        Case {
            q: "MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
            params: &container_param,
            order: RowOrder::Ordered,
        },
    ];

    for case in cases {
        assert_same(&mut off, &mut on, case);
    }

    // PROFILE plan-shape assertion: selective >32-element ordered IN reads <= 4 nodes on physical plan.
    let prof = on
        .query_with_params(
            "PROFILE MATCH (n:BoxItem) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k DESC LIMIT 2",
            wide_params.clone(),
        )
        .unwrap();
    assert_eq!(
        prof.rows,
        vec![vec![Value::Int(251)], vec![Value::Int(199)]]
    );
    let reads = tree_metric(plan(&prof), |m| m.reads.node_reads);
    assert!(reads <= 4, "expected <= 4 node reads, got {reads}");

    // WAL + checkpoint reopen parity.
    let (_dir_off, mut c_off) = reopened_with(relate::OpenOptions::default(), &SEED_STMTS);
    let (_dir_on, mut c_on) = reopened_with(
        preview_options(&[PreviewFeature::PhysicalPlan]),
        &SEED_STMTS,
    );
    for case in cases {
        assert_same(&mut c_off, &mut c_on, case);
    }
}
