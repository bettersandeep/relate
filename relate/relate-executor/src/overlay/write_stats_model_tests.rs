//! A write statement's reported counters against a store diff (verification
//! gate P7, the API half of the bug-corpus gap behind B216).
//!
//! A statement reports what it did: nodes and relationships created and
//! deleted, labels added and removed, properties set and removed. Those
//! counters are the engine's own bookkeeping, kept beside the writes, so a
//! write path that forgets (or double counts) a case is invisible to any test
//! that reads only the counters. B216: adding labels to a node that does not
//! exist applied nothing yet counted a gained label.
//!
//! Here the oracle is the store itself. A generated sequence of writes runs
//! through one write view (one statement) over a small seeded graph; the
//! visible store is read before and after (which nodes and relationships
//! exist, their labels, types, endpoints and properties, through the view's
//! read API), and the counters the statement reports must equal the ones the
//! diff implies. The counters are never read to build the expectation.
//!
//! The sequence draws every write the view offers (create node and
//! relationship, add, remove and set labels, set and merge properties, set a
//! property to `null`, delete a relationship, delete a node with its
//! relationships) and aims a third of them at ids the store does not hold:
//! the writes that must change nothing and count nothing.
//!
//! The diff's rules, which are the statement's net effect (a node created
//! and deleted in one statement leaves nothing and counts nothing):
//!
//! * created / deleted: an id absent before and present after (present
//!   before, absent after);
//! * labels added / removed: by the store's label population (a label no node
//!   carried that one does now; one a node carried that none does now);
//! * properties set: a key present after whose value is new or changed;
//!   removed: a key present before that is gone or changed. Every written
//!   value is fresh, so an overwrite never writes the old value back.
//!
//! The seed and the case count are fixed; the run asserts both.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use relate_core::Value;

use super::ExecGraph;
use crate::exec::test_support::write_scratch;
use crate::graph::{Graph, QueryStats};

/// The recorded case count (a floor: `PROPTEST_CASES` may raise it).
const CASES: u32 = 3000;
/// The fixed seed of the run.
const SEED: u64 = 0x5eed_0216;
/// Ids the sequences address: the seeded store holds ids below `SEEDED`,
/// the rest are missing (until a create reuses one).
const SEEDED_NODES: usize = 4;
/// Ids the writes target: the seeded nodes and four ids no create reaches.
const NODE_TARGETS: [i64; 8] = [0, 1, 2, 3, 50, 51, 52, 53];
/// The seeded relationships and four missing ids.
const REL_TARGETS: [i64; 7] = [0, 1, 2, 60, 61, 62, 63];
/// Ids the snapshot reads (every id a create can allocate in a sequence).
const NODE_RANGE: i64 = 24;
const REL_RANGE: i64 = 24;

const LABELS: [&str; 3] = ["A", "B", "C"];
const KEYS: [&str; 3] = ["p", "q", "r"];

fn seed_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for chunk in bytes.chunks_mut(8) {
        chunk.copy_from_slice(&SEED.to_le_bytes());
    }
    bytes
}

/// One write the sequence applies. Ids are drawn over the seeded and the
/// missing range alike; property values are supplied fresh by the runner.
#[derive(Debug, Clone)]
enum Op {
    CreateNode {
        labels: Vec<usize>,
        keys: Vec<usize>,
    },
    CreateRel {
        start: i64,
        end: i64,
        keys: Vec<usize>,
    },
    AddLabels {
        node: i64,
        labels: Vec<usize>,
    },
    RemoveLabels {
        node: i64,
        labels: Vec<usize>,
    },
    SetLabels {
        node: i64,
        labels: Vec<usize>,
    },
    SetNodeProp {
        node: i64,
        key: usize,
        null: bool,
    },
    SetRelProp {
        rel: i64,
        key: usize,
        null: bool,
    },
    MergeNodeProps {
        node: i64,
        keys: Vec<usize>,
    },
    DeleteRel {
        rel: i64,
    },
    DeleteNode {
        node: i64,
    },
}

fn picks(max: usize) -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0..max, 0..=3)
}

fn op() -> impl Strategy<Value = Op> {
    let node = || prop::sample::select(NODE_TARGETS.to_vec());
    let rel = || prop::sample::select(REL_TARGETS.to_vec());
    prop_oneof![
        2 => (picks(LABELS.len()), picks(KEYS.len()))
            .prop_map(|(labels, keys)| Op::CreateNode { labels, keys }),
        2 => (node(), node(), picks(KEYS.len()))
            .prop_map(|(start, end, keys)| Op::CreateRel { start, end, keys }),
        3 => (node(), picks(LABELS.len())).prop_map(|(node, labels)| Op::AddLabels { node, labels }),
        2 => (node(), picks(LABELS.len())).prop_map(|(node, labels)| Op::RemoveLabels { node, labels }),
        1 => (node(), picks(LABELS.len())).prop_map(|(node, labels)| Op::SetLabels { node, labels }),
        2 => (node(), 0..KEYS.len(), any::<bool>())
            .prop_map(|(node, key, null)| Op::SetNodeProp { node, key, null }),
        1 => (rel(), 0..KEYS.len(), any::<bool>())
            .prop_map(|(rel, key, null)| Op::SetRelProp { rel, key, null }),
        1 => (node(), picks(KEYS.len())).prop_map(|(node, keys)| Op::MergeNodeProps { node, keys }),
        1 => rel().prop_map(|rel| Op::DeleteRel { rel }),
        1 => node().prop_map(|node| Op::DeleteNode { node }),
    ]
}

fn labels_of(picks: &[usize]) -> Vec<String> {
    picks.iter().map(|&i| LABELS[i].to_string()).collect()
}

/// Everything the diff reads: the store as the view shows it.
#[derive(Debug, Default, PartialEq)]
struct Snapshot {
    nodes: BTreeMap<i64, (BTreeSet<String>, BTreeMap<String, Value>)>,
    rels: BTreeMap<i64, (i64, i64, String, BTreeMap<String, Value>)>,
}

fn snapshot(view: &ExecGraph<'_>) -> Snapshot {
    let mut snap = Snapshot::default();
    for id in (0..NODE_RANGE).chain(NODE_TARGETS) {
        if !view.node_exists(id) {
            continue;
        }
        let labels = view
            .node_labels(id)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let props = view
            .node_prop_keys(id)
            .into_iter()
            .filter_map(|k| view.node_prop(id, &k).map(|v| (k, v)))
            .collect();
        snap.nodes.insert(id, (labels, props));
    }
    for id in (0..REL_RANGE).chain(REL_TARGETS) {
        if !view.rel_exists(id) {
            continue;
        }
        let (start, end) = view
            .rel_ends(id)
            .expect("an existing relationship has ends");
        let props = view
            .rel_prop_keys(id)
            .into_iter()
            .filter_map(|k| view.rel_prop(id, &k).map(|v| (k, v)))
            .collect();
        snap.rels.insert(
            id,
            (start, end, view.rel_type(id).unwrap_or_default(), props),
        );
    }
    snap
}

/// Properties set / removed between two property maps of one entity (an
/// absent entity has the empty map).
fn prop_delta(before: &BTreeMap<String, Value>, after: &BTreeMap<String, Value>) -> (i64, i64) {
    let set = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .count() as i64;
    let removed = before
        .iter()
        .filter(|(k, v)| after.get(*k) != Some(*v))
        .count() as i64;
    (set, removed)
}

/// The counters the store diff implies.
fn expected(before: &Snapshot, after: &Snapshot) -> QueryStats {
    let empty_node = (BTreeSet::new(), BTreeMap::new());
    let mut stats = QueryStats::default();
    let ids: BTreeSet<i64> = before
        .nodes
        .keys()
        .chain(after.nodes.keys())
        .copied()
        .collect();
    for id in ids {
        let (b, a) = (before.nodes.get(&id), after.nodes.get(&id));
        stats.nodes_created += i64::from(b.is_none() && a.is_some());
        stats.nodes_deleted += i64::from(b.is_some() && a.is_none());
        let (_, bp) = b.unwrap_or(&empty_node);
        let (_, ap) = a.unwrap_or(&empty_node);
        let (set, removed) = prop_delta(bp, ap);
        stats.properties_set += set;
        stats.properties_removed += removed;
    }
    // Labels count by the store's label population, not per node (a label the
    // store did not carry that some node now carries; one it carried that no
    // node carries any more): `CREATE (:N), (:N)` adds one label.
    let population = |s: &Snapshot| -> BTreeSet<String> {
        s.nodes
            .values()
            .flat_map(|(labels, _)| labels.iter().cloned())
            .collect()
    };
    let (bl, al) = (population(before), population(after));
    stats.labels_added = al.difference(&bl).count() as i64;
    stats.labels_removed = bl.difference(&al).count() as i64;
    let ids: BTreeSet<i64> = before
        .rels
        .keys()
        .chain(after.rels.keys())
        .copied()
        .collect();
    let none = BTreeMap::new();
    for id in ids {
        let (b, a) = (before.rels.get(&id), after.rels.get(&id));
        stats.relationships_created += i64::from(b.is_none() && a.is_some());
        stats.relationships_deleted += i64::from(b.is_some() && a.is_none());
        let (set, removed) = prop_delta(b.map_or(&none, |r| &r.3), a.map_or(&none, |r| &r.3));
        stats.properties_set += set;
        stats.properties_removed += removed;
    }
    stats
}

fn props_of(keys: &[usize], fresh: &mut i64) -> BTreeMap<String, Value> {
    keys.iter()
        .map(|&k| {
            *fresh += 1;
            (KEYS[k].to_string(), Value::Int(*fresh))
        })
        .collect()
}

fn apply(view: &ExecGraph<'_>, op: &Op, fresh: &mut i64) {
    match op {
        Op::CreateNode { labels, keys } => {
            view.create_node(labels_of(labels), props_of(keys, fresh))
                .expect("a create on a seeded store allocates an id");
        }
        Op::CreateRel { start, end, keys } => {
            let _ = view.create_rel(*start, *end, "T".into(), props_of(keys, fresh));
        }
        Op::AddLabels { node, labels } => view.add_labels(*node, &labels_of(labels)),
        Op::RemoveLabels { node, labels } => view.remove_labels(*node, &labels_of(labels)),
        Op::SetLabels { node, labels } => view.set_labels(*node, &labels_of(labels)),
        Op::SetNodeProp { node, key, null } => {
            *fresh += 1;
            let value = if *null {
                Value::Null
            } else {
                Value::Int(*fresh)
            };
            view.set_property_node(*node, KEYS[*key], value);
        }
        Op::SetRelProp { rel, key, null } => {
            *fresh += 1;
            let value = if *null {
                Value::Null
            } else {
                Value::Int(*fresh)
            };
            view.set_property_rel(*rel, KEYS[*key], value);
        }
        Op::MergeNodeProps { node, keys } => {
            view.merge_properties_node(*node, &props_of(keys, fresh));
        }
        Op::DeleteRel { rel } => view.delete_rel(*rel),
        Op::DeleteNode { node } => view.delete_node(*node, true),
    }
}

/// A small store: four nodes (labelled, with properties), a chain of
/// relationships between them.
fn seeded_graph() -> Graph {
    let g = Graph::default();
    for i in 0..SEEDED_NODES as i64 {
        let mut props = BTreeMap::new();
        props.insert("p".to_string(), Value::Int(-1 - i));
        g.create_node(vec![LABELS[i as usize % LABELS.len()].to_string()], props)
            .expect("seed node");
    }
    for i in 0..SEEDED_NODES as i64 - 1 {
        let mut props = BTreeMap::new();
        props.insert("q".to_string(), Value::Int(-100 - i));
        g.create_rel(i, i + 1, "T".to_string(), props)
            .expect("seed relationship");
    }
    g
}

/// The sequence a statement runs: each existing node or relationship is the
/// target of at most one write, so the counters' net semantics for repeated
/// writes to one entity (which the diff cannot state without choosing a
/// reference) stay out of the comparison, and a relationship is never created
/// beside a node the sequence deletes. A create never targets an id another
/// write names, so created entities are touched by nothing else.
fn distinct_targets(ops: &[Op]) -> Vec<Op> {
    let deleted: BTreeSet<i64> = ops
        .iter()
        .filter_map(|op| match op {
            Op::DeleteNode { node } => Some(*node),
            _ => None,
        })
        .collect();
    // The seeded chain joins node i to node i + 1 by relationship i: a node's
    // detach delete takes the relationships at both its ends along.
    let detached: BTreeSet<i64> = deleted.iter().flat_map(|n| [n - 1, *n]).collect();
    let (mut nodes, mut rels) = (BTreeSet::new(), BTreeSet::new());
    let mut kept = Vec::new();
    for op in ops {
        let fresh_target = match op {
            Op::CreateNode { .. } => true,
            Op::CreateRel { start, end, .. } => !deleted.contains(start) && !deleted.contains(end),
            Op::AddLabels { node, .. }
            | Op::RemoveLabels { node, .. }
            | Op::SetLabels { node, .. }
            | Op::SetNodeProp { node, .. }
            | Op::MergeNodeProps { node, .. }
            | Op::DeleteNode { node } => nodes.insert(*node),
            Op::SetRelProp { rel, .. } | Op::DeleteRel { rel } => {
                !detached.contains(rel) && rels.insert(*rel)
            }
        };
        if fresh_target {
            kept.push(op.clone());
        }
    }
    kept
}

/// Runs `ops` as one statement and compares the reported counters, after
/// `tamper` has had a go at them, with the ones the store diff implies.
fn check(ops: &[Op], tamper: fn(&mut QueryStats)) -> Result<(), TestCaseError> {
    let ops = &distinct_targets(ops);
    let g = seeded_graph();
    let scratch = write_scratch(&g);
    let view = ExecGraph::write(&g, &scratch);
    let before = snapshot(&view);
    let mut fresh = 0i64;
    for op in ops {
        apply(&view, op, &mut fresh);
    }
    let after = snapshot(&view);
    let want = expected(&before, &after);
    let mut got = view.stats();
    tamper(&mut got);
    for (name, want, got) in [
        ("nodes_created", want.nodes_created, got.nodes_created),
        ("nodes_deleted", want.nodes_deleted, got.nodes_deleted),
        (
            "relationships_created",
            want.relationships_created,
            got.relationships_created,
        ),
        (
            "relationships_deleted",
            want.relationships_deleted,
            got.relationships_deleted,
        ),
        ("labels_added", want.labels_added, got.labels_added),
        ("labels_removed", want.labels_removed, got.labels_removed),
        ("properties_set", want.properties_set, got.properties_set),
        (
            "properties_removed",
            want.properties_removed,
            got.properties_removed,
        ),
    ] {
        prop_assert_eq!(
            got,
            want,
            "{} reported {} but the store diff implies {}; sequence {:?}",
            name,
            got,
            want,
            ops
        );
    }
    Ok(())
}

/// Runs every generated sequence with `tamper` applied to the counters the
/// statement reports: the number of cases run, or the first disagreement.
fn run_cases(tamper: fn(&mut QueryStats)) -> Result<u32, String> {
    let config = Config {
        failure_persistence: None,
        ..crate::test_support::config_with_floor(CASES)
    };
    let cases = config.cases;
    assert!(cases >= CASES, "the recorded case count is a floor");
    let mut runner = TestRunner::new_with_rng(
        config,
        TestRng::from_seed(RngAlgorithm::ChaCha, &seed_bytes()),
    );
    let ran = std::cell::Cell::new(0u32);
    let outcome = runner.run(&prop::collection::vec(op(), 1..=8), |ops| {
        ran.set(ran.get() + 1);
        check(&ops, tamper)
    });
    match outcome {
        Err(failure) => Err(format!(
            "a reported write counter disagrees with the store (seed {SEED:#x}, {cases} cases): {failure}"
        )),
        Ok(()) => Ok(ran.get()),
    }
}

#[test]
fn reported_write_stats_match_the_store_diff() {
    let ran = run_cases(|_| {}).unwrap_or_else(|failure| panic!("{failure}"));
    let cases = crate::test_support::config_with_floor(CASES).cases;
    assert_eq!(ran, cases, "the run must execute every case");
}

/// The comparison can fail: a statement that over-reports a counter (the
/// shape of a write path that counts a label it never applied) is reported,
/// naming the counter.
#[test]
fn a_planted_wrong_counter_is_reported_naming_it() {
    let failure = run_cases(|stats| stats.labels_added += 1)
        .expect_err("a counter one too high must disagree with the store diff");
    assert!(failure.contains("labels_added reported"), "{failure}");
    let failure = run_cases(|stats| stats.nodes_deleted = stats.nodes_deleted.saturating_sub(1))
        .expect_err("a counter that misses a deletion must disagree with the store diff");
    assert!(failure.contains("nodes_deleted reported"), "{failure}");
}
