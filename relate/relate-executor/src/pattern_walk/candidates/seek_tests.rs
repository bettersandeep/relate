use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::Value;
use relate_ir::BinaryOp;

use super::seek::{in_list_ids, IdConversion, Seek};
use crate::eval::ordering_operator;
use crate::graph::{EqualityValues, Graph, RangeSeek, StringSeek};
use crate::overlay::ExecGraph;
use crate::redo::{self, IndexDetailSpec, IndexKindSpec, RedoOp};

/// [`in_list_ids`]: a null member can never admit a row, so it is dropped
/// before the id conversion — a mixed list keeps its seek, a null-only list
/// seeks nothing — while a non-null element the conversion cannot read still
/// declines the whole seek (the residual answers that list at scan cost).
#[test]
fn in_list_ids_drops_null_members_and_keeps_the_rest() {
    let ids = |xs: Vec<Value>, conv: &IdConversion| in_list_ids(&Value::List(xs.into()), conv);
    let int = IdConversion::Int;
    assert_eq!(
        ids(vec![Value::Null, Value::Int(9), Value::Int(9)], &int),
        Some(vec![9])
    );
    assert_eq!(ids(vec![Value::Int(9), Value::Null], &int), Some(vec![9]));
    assert_eq!(ids(vec![Value::Null], &int), Some(Vec::new()));
    assert_eq!(ids(vec![Value::Int(9), Value::Float(1.25)], &int), None);
    assert_eq!(ids(vec![Value::Null, Value::Float(1.25)], &int), None);

    let element = IdConversion::ElementId(relate_core::parse_node_element_id);
    assert_eq!(
        ids(
            vec![
                Value::String("4:rl-id:n9".into()),
                Value::Null,
                Value::String("4:rl-id:n9".into()),
            ],
            &element,
        ),
        Some(vec![9])
    );
    assert_eq!(ids(vec![Value::Null], &element), Some(Vec::new()));
    assert_eq!(ids(vec![Value::String("garbage".into())], &element), None);
}

/// Borrowed single-label slice probes (`&["N"]`) match the owned `&[String]`
/// form across all seek families, and the two `Seek::Range` probes (`Equals`
/// and `Cmp`) perform zero heap allocations.
#[test]
fn cardinality_capped_borrowed_label_slice_matches_owned() {
    let g = Graph::default();
    g.begin_write().unwrap();
    for i in 0..32i64 {
        let s = if i < 3 {
            format!("zz_{i}")
        } else {
            format!("aa_{i}")
        };
        g.create_node(
            vec!["N".into()],
            BTreeMap::from([
                ("k".into(), Value::Int(i)),
                ("s".into(), Value::String(s.into())),
            ]),
        )
        .unwrap();
    }
    g.commit_write();
    let ts = g.commit_ts();
    let detail = |prop: &str| IndexDetailSpec {
        kind: IndexKindSpec::Range,
        relationship: false,
        labels: vec!["N".into()],
        properties: vec![prop.into()],
        with_properties: Vec::new(),
    };
    g.apply_redo(
        vec![
            RedoOp::CatalogIndexDetail {
                name: "idx_n_k".into(),
                detail: detail("k"),
                options: redo::props_json(&BTreeMap::new()),
            },
            RedoOp::CatalogIndexDetail {
                name: "idx_n_s".into(),
                detail: detail("s"),
                options: redo::props_json(&BTreeMap::new()),
            },
        ],
        ts + 1,
    )
    .unwrap();

    let view = ExecGraph::read(&g);
    let owned_labels = vec!["N".to_string()];
    let eq_seek = Seek::Range(
        "k".into(),
        RangeSeek::Equals(EqualityValues::List(Arc::new(vec![
            Value::Int(1),
            Value::Int(2),
        ]))),
    );
    let cmp_seek = Seek::Range(
        "k".into(),
        RangeSeek::Cmp {
            op: ordering_operator(BinaryOp::Lt).unwrap(),
            bound: Value::Int(4),
        },
    );
    let prefix_seek = Seek::Text("s".into(), StringSeek::Prefix("zz_".into()));

    // Warm the index drain once before measuring steady-state probe allocs.
    assert_eq!(eq_seek.cardinality_capped(&view, &["N"], 8), Some(2));
    assert_eq!(cmp_seek.cardinality_capped(&view, &["N"], 8), Some(4));
    assert_eq!(prefix_seek.cardinality_capped(&view, &["N"], 8), Some(3));

    for seek in [&eq_seek, &cmp_seek] {
        for cap in [1, 4, 8] {
            let expected = seek.cardinality_capped(&view, &owned_labels, cap);
            let (got, allocs, _bytes) =
                crate::test_support::allocations(|| seek.cardinality_capped(&view, &["N"], cap));
            assert_eq!(got, expected);
            assert_eq!(allocs, 0, "borrowed-label range probe must not allocate");
        }
    }
    for cap in [1, 4, 8] {
        assert_eq!(
            prefix_seek.cardinality_capped(&view, &["N"], cap),
            prefix_seek.cardinality_capped(&view, &owned_labels, cap),
        );
    }
}
