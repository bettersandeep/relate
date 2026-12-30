use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_front::parse_and_lower;
use relate_planner::{plan, LogicalPlan};

use super::plan::{LookupKey, PageBound, PhysicalOp};
use super::try_compile_physical;
use crate::consumer::{BatchFlow, RowConsumer, StreamSink};
use crate::exec::test_support::exec_autocommit;
use crate::exec::{execute_read_at, execute_read_streaming_at, ExecRequest, ReadAdmission};
use crate::graph::Graph;

fn plan_query(cypher: &str) -> LogicalPlan {
    let q = parse_and_lower(cypher).expect("parse and lower");
    plan(q, &mut |_| false).expect("plan")
}

struct TestConsumer {
    columns: Vec<String>,
    batches: Vec<Vec<Vec<Value>>>,
    stop_after_batches: Option<usize>,
}

impl TestConsumer {
    fn new(stop_after_batches: Option<usize>) -> Self {
        Self {
            columns: Vec::new(),
            batches: Vec::new(),
            stop_after_batches,
        }
    }

    fn rows(&self) -> Vec<Vec<Value>> {
        self.batches.iter().flatten().cloned().collect()
    }
}

impl RowConsumer for TestConsumer {
    fn columns(&mut self, columns: &[String]) -> Result<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn batch(&mut self, rows: Vec<Vec<Value>>) -> Result<BatchFlow> {
        self.batches.push(rows);
        if let Some(stop) = self.stop_after_batches {
            if self.batches.len() >= stop {
                return Ok(BatchFlow::Stop);
            }
        }
        Ok(BatchFlow::Continue)
    }
}

#[test]
fn constant_project_literal_and_paging() {
    let g = Graph::default();
    let schema = g.schema_snapshot();

    // RETURN 1 AS a, 'hello' AS b
    let lp = plan_query("RETURN 1 AS a, 'hello' AS b");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    assert_eq!(&*phys.columns, &["a", "b"]);
    assert!(matches!(phys.root, PhysicalOp::ConstantProject { .. }));
    assert!(phys.estimated_bytes() > 0);

    let pin = g.pin_now().unwrap();
    let params = BTreeMap::new();
    let admission = ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "RETURN 1 AS a, 'hello' AS b",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    };
    let res = execute_read_at(&admission).expect("execution succeeds");
    assert_eq!(res.columns, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        res.rows,
        vec![vec![Value::Int(1), Value::String("hello".into())]]
    );

    // LIMIT / SKIP
    let lp_skip = plan_query("RETURN 1 AS x SKIP 1");
    let phys_skip = try_compile_physical(&lp_skip, &g, &schema).expect("must compile");
    assert!(matches!(
        phys_skip.root,
        PhysicalOp::Limit {
            skip: PageBound::Const(1),
            limit: None,
            ..
        }
    ));
    let res_skip = execute_read_at(&ReadAdmission {
        request: ExecRequest {
            plan: &lp_skip,
            physical: Some(&phys_skip),
            ..admission.request
        },
        ..admission
    })
    .expect("exec");
    assert!(res_skip.rows.is_empty());

    let lp_lim0 = plan_query("RETURN 1 AS x LIMIT 0");
    let phys_lim0 = try_compile_physical(&lp_lim0, &g, &schema).expect("must compile");
    assert!(matches!(
        phys_lim0.root,
        PhysicalOp::Limit {
            skip: PageBound::Const(0),
            limit: Some(PageBound::Const(0)),
            ..
        }
    ));
    let res_lim0 = execute_read_at(&ReadAdmission {
        request: ExecRequest {
            plan: &lp_lim0,
            physical: Some(&phys_lim0),
            ..admission.request
        },
        ..admission
    })
    .expect("exec");
    assert!(res_lim0.rows.is_empty());
}

#[test]
fn constant_project_params_and_missing_error() {
    let g = Graph::default();
    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    let lp = plan_query("RETURN $x AS val");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");

    // With parameter provided
    let mut params = BTreeMap::new();
    params.insert("x".to_string(), Value::Int(42));
    let res = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "RETURN $x AS val",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res.rows, vec![vec![Value::Int(42)]]);

    // With missing parameter
    let empty_params = BTreeMap::new();
    let Err(err) = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &empty_params,
            query_text: "RETURN $x AS val",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    }) else {
        panic!("expected missing parameter error");
    };
    assert!(err.to_string().contains("Expected parameter(s): x"));
}

#[test]
fn node_index_seek_literal_and_param() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (n:Person {id: 1, name: 'Alice'}), (m:Person {id: 2, name: 'Bob'})",
    );
    let _ = exec_autocommit(&g, "CREATE INDEX FOR (n:Person) ON (n.id)");

    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    // Inline property index seek with literal
    let lp = plan_query("MATCH (n:Person {id: 1}) RETURN n.name AS name, n.missing AS missing");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    match &phys.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::NodeIndexSeek {
                label,
                key,
                lookup,
                out_slot,
            } => {
                assert_eq!(&**label, "Person");
                assert_eq!(&**key, "id");
                assert_eq!(lookup, &LookupKey::Literal(Value::Int(1)));
                assert_eq!(*out_slot, 0);
            }
            other => panic!("expected NodeIndexSeek, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    let params = BTreeMap::new();
    let res = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "MATCH (n:Person {id: 1}) RETURN n.name AS name, n.missing AS missing",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res.columns, vec!["name".to_string(), "missing".to_string()]);
    assert_eq!(
        res.rows,
        vec![vec![Value::String("Alice".into()), Value::Null]]
    );

    // WHERE clause index seek with $param
    let lp_param = plan_query("MATCH (n:Person) WHERE n.id = $pid RETURN n.name AS name");
    let phys_param = try_compile_physical(&lp_param, &g, &schema).expect("must compile");
    match &phys_param.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::NodeIndexSeek { lookup, .. } => {
                assert_eq!(lookup, &LookupKey::Param("pid".into()));
            }
            other => panic!("expected NodeIndexSeek, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    let mut param_map = BTreeMap::new();
    param_map.insert("pid".to_string(), Value::Int(2));
    let res_param = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp_param,
            params: &param_map,
            query_text: "MATCH (n:Person) WHERE n.id = $pid RETURN n.name AS name",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys_param),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res_param.rows, vec![vec![Value::String("Bob".into())]]);

    // Null parameter returns 0 rows
    let mut null_param_map = BTreeMap::new();
    null_param_map.insert("pid".to_string(), Value::Null);
    let res_null = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp_param,
            params: &null_param_map,
            query_text: "MATCH (n:Person) WHERE n.id = $pid RETURN n.name AS name",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys_param),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert!(res_null.rows.is_empty());
}

#[test]
fn node_scan_with_predicate_bytecode_filter() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (a:Item {val: 10, tag: 'x'}), (b:Item {val: 20, tag: 'y'}), (c:Item {val: 30, tag: 'x'})",
    );

    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    // Label scan with range WHERE predicate (no equality -> NodeScan + Filter)
    let lp_range = plan_query("MATCH (n:Item) WHERE n.val > 15 AND n.val < 35 RETURN n.val AS v");
    let phys_range = try_compile_physical(&lp_range, &g, &schema).expect("must compile");
    match &phys_range.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, slot, .. } => {
                assert_eq!(*slot, 0);
                assert!(
                    matches!(input.as_ref(), PhysicalOp::NodeScan { label: Some(l), .. } if &**l == "Item")
                );
            }
            other => panic!("expected Filter over NodeScan, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    // Labelled equality predicate without a declared index routes to NodeIndexSeek
    // (served via lazy property postings) with residual range predicate in Filter.
    let lp = plan_query("MATCH (n:Item) WHERE n.val > 15 AND n.tag = 'x' RETURN n.val AS v");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    match &phys.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, slot, .. } => {
                assert_eq!(*slot, 0);
                assert!(
                    matches!(input.as_ref(), PhysicalOp::NodeIndexSeek { label, key, .. } if &**label == "Item" && &**key == "tag")
                );
            }
            other => panic!("expected Filter over NodeIndexSeek, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }

    let params = BTreeMap::new();
    let res = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: "MATCH (n:Item) WHERE n.val > 15 AND n.tag = 'x' RETURN n.val AS v",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res.rows, vec![vec![Value::Int(30)]]);

    // Unlabelled node scan
    let lp_unlabelled = plan_query("MATCH (n) WHERE n.tag = 'y' RETURN n.val AS v");
    let phys_unlabelled = try_compile_physical(&lp_unlabelled, &g, &schema).expect("must compile");
    match &phys_unlabelled.root {
        PhysicalOp::Project { input, .. } => match input.as_ref() {
            PhysicalOp::Filter { input, .. } => {
                assert!(matches!(
                    input.as_ref(),
                    PhysicalOp::NodeScan { label: None, .. }
                ));
            }
            other => panic!("expected Filter over unlabelled NodeScan, got {other:?}"),
        },
        other => panic!("expected Project, got {other:?}"),
    }
    let res_unlabelled = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp_unlabelled,
            params: &params,
            query_text: "MATCH (n) WHERE n.tag = 'y' RETURN n.val AS v",
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys_unlabelled),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("exec");
    assert_eq!(res_unlabelled.rows, vec![vec![Value::Int(20)]]);
}

#[test]
fn streaming_execution_continue_and_stop() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (n:Num {v: 1}), (m:Num {v: 2}), (p:Num {v: 3}), (q:Num {v: 4})",
    );
    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();

    let lp = plan_query("MATCH (n:Num) RETURN n.v AS v");
    let phys = try_compile_physical(&lp, &g, &schema).expect("must compile");
    let params = BTreeMap::new();

    // Stream with BatchFlow::Continue
    let mut consumer = TestConsumer::new(None);
    let mut sink = StreamSink::new(&mut consumer);
    let res = execute_read_streaming_at(
        &ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: "MATCH (n:Num) RETURN n.v AS v",
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        },
        &mut sink,
    )
    .expect("streaming succeeds");

    assert!(res.rows.is_empty(), "streamed QueryResult has empty rows");
    assert_eq!(consumer.columns, vec!["v".to_string()]);
    assert_eq!(consumer.rows().len(), 4);

    // Stream with BatchFlow::Stop
    let mut stop_consumer = TestConsumer::new(Some(1));
    let mut stop_sink = StreamSink::new(&mut stop_consumer);
    let Err(err) = execute_read_streaming_at(
        &ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: "MATCH (n:Num) RETURN n.v AS v",
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        },
        &mut stop_sink,
    ) else {
        panic!("expected cancelled error");
    };
    assert!(matches!(err, Error::Cancelled));
}

#[test]
fn fallback_none_for_unsupported_shapes() {
    let g = Graph::default();
    let schema = g.schema_snapshot();

    // Write mutation
    let lp_write = plan_query("CREATE (n:Person {name: 'Eve'}) RETURN n");
    assert!(try_compile_physical(&lp_write, &g, &schema).is_none());

    // ORDER BY
    let lp_order = plan_query("MATCH (n:Person) RETURN n.name ORDER BY n.name");
    assert!(try_compile_physical(&lp_order, &g, &schema).is_none());

    // Aggregate
    let lp_agg = plan_query("MATCH (n:Person) RETURN count(n)");
    assert!(try_compile_physical(&lp_agg, &g, &schema).is_none());

    // Multi-hop pattern
    let lp_multihop = plan_query("MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.name");
    assert!(try_compile_physical(&lp_multihop, &g, &schema).is_none());

    // UNION
    let lp_union = plan_query("RETURN 1 AS x UNION RETURN 2 AS x");
    assert!(try_compile_physical(&lp_union, &g, &schema).is_none());

    // DISTINCT
    let lp_distinct = plan_query("RETURN DISTINCT 1 AS x");
    assert!(try_compile_physical(&lp_distinct, &g, &schema).is_none());

    // OPTIONAL MATCH
    let lp_opt = plan_query("OPTIONAL MATCH (n:Person) RETURN n");
    assert!(try_compile_physical(&lp_opt, &g, &schema).is_none());
}

#[test]
fn lookup_single_prop_at_parity_with_lookup_nodes_at() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE INDEX FOR (p:Person) ON (p.id)").unwrap();
    exec_autocommit(&g, "CREATE INDEX FOR (p:Person) ON (p.name)").unwrap();
    exec_autocommit(&g, "CREATE INDEX FOR (p:Person) ON (p.val)").unwrap();

    exec_autocommit(
        &g,
        "CREATE (:Person {id: 1, name: 'Alice', val: 1.0, unindexed: 'match_me'}),
                (:Person {id: 2, name: 'Bob', val: 1, unindexed: 'other'}),
                (:Person {id: 3, name: 'Charlie', val: 1.0, unindexed: 'match_me'}),
                (:Person {id: 4, name: 'Dave', val: 2})",
    )
    .unwrap();

    let pin = g.pin_now().unwrap();
    let ts = pin.ts();

    let check_parity = |label: &str, key: &str, val: &Value| {
        let single = g.lookup_single_prop_at(label, key, val, ts);
        let multi = g
            .lookup_nodes_at(
                &[label.to_string()],
                &BTreeMap::from([(key.to_string(), val.clone())]),
                ts,
            )
            .unwrap_or_default();
        assert_eq!(
            single, multi,
            "parity mismatch for label={label}, key={key}, val={val:?}"
        );
        single
    };

    // 1. exact int/string match
    let alice = check_parity("Person", "id", &Value::Int(1));
    assert_eq!(alice.len(), 1);
    let bob = check_parity("Person", "name", &Value::String("Bob".into()));
    assert_eq!(bob.len(), 1);

    // 2. miss
    let miss_id = check_parity("Person", "id", &Value::Int(999));
    assert!(miss_id.is_empty());
    let miss_name = check_parity("Person", "name", &Value::String("NonExistent".into()));
    assert!(miss_name.is_empty());

    // 3. multiple matches (ascending order)
    let multiple = check_parity("Person", "val", &Value::Int(1));
    assert_eq!(multiple.len(), 3);
    assert!(
        multiple.windows(2).all(|w| w[0] < w[1]),
        "must be in strictly ascending order: {multiple:?}"
    );

    // 4. Cypher cross-type equality (1 vs 1.0)
    let by_int = check_parity("Person", "val", &Value::Int(1));
    let by_float = check_parity("Person", "val", &Value::Float(1.0));
    assert_eq!(by_int, by_float);
    assert_eq!(by_int.len(), 3);

    // 5. Value::Null and f64::NAN returning empty
    let null_res = check_parity("Person", "id", &Value::Null);
    assert!(null_res.is_empty());
    let nan_res = check_parity("Person", "val", &Value::Float(f64::NAN));
    assert!(nan_res.is_empty());

    // 6. uninterned label or key returning empty
    let uninterned_label = check_parity("NeverInternedLabel", "id", &Value::Int(1));
    assert!(uninterned_label.is_empty());
    let uninterned_key = check_parity("Person", "neverInternedKey", &Value::Int(1));
    assert!(uninterned_key.is_empty());

    // 7. unindexed fallback returning exact matches
    let unindexed_matches = check_parity("Person", "unindexed", &Value::String("match_me".into()));
    assert_eq!(unindexed_matches.len(), 2);
    assert_eq!(unindexed_matches, vec![alice[0], multiple[2]]);
}

#[test]
fn node_id_element_id_labels_and_limit_zero_parity() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE INDEX FOR (u:User) ON (u.id)").unwrap();
    exec_autocommit(
        &g,
        "CREATE (:User:Active {id: 1, name: 'Alice'}), (:User {id: 2, name: 'Bob'})",
    )
    .unwrap();
    let schema = g.schema_snapshot();
    let params = BTreeMap::from([("id".to_string(), Value::Int(1))]);

    for q in [
        "MATCH (u:User {id: $id}) RETURN u.name, id(u), elementId(u), labels(u)",
        "MATCH (u:User) WHERE u.id = $id RETURN u.name, id(u), elementId(u), labels(u)",
        "MATCH (u:User WHERE u.id = $id) RETURN u.name, id(u), elementId(u), labels(u)",
        "MATCH (u:User) RETURN u.name LIMIT 0",
    ] {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema).expect("must lower to physical plan");
        let pin = g.pin_now().unwrap();
        let admission = ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        };
        let phys_res = execute_read_at(&admission).unwrap();
        let interp_res = crate::exec::test_support::try_exec_cypher_params(&g, q, &params).unwrap();
        assert_eq!(phys_res.columns, interp_res.columns, "columns for {q}");
        assert_eq!(phys_res.rows, interp_res.rows, "rows for {q}");
    }
}

#[test]
fn pattern_prop_param_rejects_non_storable_value() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:User {id: 1, name: 'Alice'})").unwrap();
    let schema = g.schema_snapshot();
    let q = "MATCH (u:User {id: $v}) RETURN u.name";
    let lp = plan_query(q);
    let phys = try_compile_physical(&lp, &g, &schema).expect("must lower to physical plan");
    let pin = g.pin_now().unwrap();
    let nested_list = Value::List(vec![Value::List(vec![Value::Int(1)].into())].into());
    let params = BTreeMap::from([("v".to_string(), nested_list)]);
    let Err(err) = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: q,
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    }) else {
        panic!("expected InvalidPropertyType error");
    };
    assert!(
        err.to_string().contains("InvalidPropertyType"),
        "expected InvalidPropertyType, got {err}"
    );
}

#[test]
fn physical_profile_narrates_scan_seek_filter_limit_and_constant_project() {
    use std::cell::RefCell;

    use crate::metrics::{ClauseMetricsRecord, PlanMetricsSink, StatementMemoRecord};

    #[derive(Default)]
    struct CaptureSink {
        clauses: RefCell<Vec<ClauseMetricsRecord>>,
        memos: RefCell<usize>,
    }

    impl PlanMetricsSink for CaptureSink {
        fn record_clause(&self, record: ClauseMetricsRecord) {
            self.clauses.borrow_mut().push(record);
        }

        fn record_statement_memos(&self, _record: StatementMemoRecord) {
            *self.memos.borrow_mut() += 1;
        }
    }

    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX user_id FOR (u:User) ON (u.id)").unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(1, 20) AS i CREATE (:User {id: i, name: 'u' + toString(i)})",
    )
    .unwrap();
    let schema = g.schema_snapshot();
    let pin = g.pin_now().unwrap();
    let empty = BTreeMap::new();

    let run_profiled = |q: &str| -> (crate::exec::QueryResult, Vec<ClauseMetricsRecord>) {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema).expect("must lower to physical plan");
        let sink = CaptureSink::default();
        let res = execute_read_at(&ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &empty,
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: Some(&sink),
                tx_registry: None,
                query_progress: None,
                physical: Some(&phys),
            },
            cancel: None,
            ontology_document: None,
        })
        .unwrap();
        assert_eq!(*sink.memos.borrow(), 1);
        (res, sink.clauses.into_inner())
    };

    // 1. Indexed point seek: narrates MATCH (clause 0) with served_by + real node_reads
    // and RETURN (clause 1) with output rows + memory_bytes.
    let (res_seek, recs_seek) = run_profiled("MATCH (u:User {id: 7}) RETURN u.name");
    assert_eq!(res_seek.rows.len(), 1);
    assert_eq!(recs_seek.len(), 2);
    assert_eq!(
        (recs_seek[0].stage, recs_seek[0].part, recs_seek[0].clause),
        (1, 0, 0)
    );
    assert_eq!(recs_seek[0].rows, Some(1));
    assert!(recs_seek[0].reads.node_reads >= 1);
    assert!(recs_seek[0].reads.node_reads <= 2);
    assert_eq!(recs_seek[0].served_by, vec![":User(id)".to_string()]);
    assert_eq!(
        (recs_seek[1].stage, recs_seek[1].part, recs_seek[1].clause),
        (1, 0, 1)
    );
    assert_eq!(recs_seek[1].rows, Some(1));
    assert!(recs_seek[1].memory_bytes > 0);

    // 2. Filtered scan with LIMIT: early-stops and records exact touched node_reads.
    let (res_scan, recs_scan) =
        run_profiled("MATCH (u:User) WHERE u.id > 5 RETURN u.id SKIP 1 LIMIT 3");
    assert_eq!(res_scan.rows.len(), 3);
    assert_eq!(recs_scan.len(), 2);
    assert_eq!(recs_scan[0].rows, Some(4));
    assert!(recs_scan[0].reads.node_reads >= 4);
    assert!(recs_scan[0].reads.node_reads < 20);
    assert_eq!(recs_scan[1].rows, Some(3));

    // 2b. Unfiltered scan with LIMIT 2 charges only 2 node_reads, not a full chunk.
    let (res_lim, recs_lim) = run_profiled("MATCH (u:User) RETURN u.id LIMIT 2");
    assert_eq!(res_lim.rows.len(), 2);
    assert_eq!(recs_lim[0].rows, Some(2));
    assert_eq!(recs_lim[0].reads.node_reads, 2);
    assert_eq!(recs_lim[1].rows, Some(2));

    // 3. Bare ConstantProject RETURN: single clause (1, 0, 0).
    let (res_const, recs_const) = run_profiled("RETURN 42 AS x");
    assert_eq!(res_const.rows.len(), 1);
    assert_eq!(recs_const.len(), 1);
    assert_eq!(
        (
            recs_const[0].stage,
            recs_const[0].part,
            recs_const[0].clause
        ),
        (1, 0, 0)
    );
    assert_eq!(recs_const[0].rows, Some(1));
    assert!(recs_const[0].memory_bytes > 0);
}
