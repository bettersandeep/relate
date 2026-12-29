//! LABS-370 (v1): the count-only statistics short-circuit — the shape
//! recognizer that answers a whole-population count from the maintained
//! statistics instead of scanning its population. The pattern population
//! helpers and the count grammar live in [`shortcut_common`](super::shortcut_common);
//! this module owns the count-only recognizer and its answer. Declared
//! beside `count_stats_tests`, its contract tests (ADR-0387).

use std::collections::HashSet;

use relate_core::Result;
use relate_ir::{Clause, Direction, Projection};
use relate_names::SmallName;

use crate::graph::CountProbe;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::project::return_result;
use super::scope::Scope;
use super::shortcut_common::{
    count_distinct_identity_of, count_of, match_return_pattern, node_population, node_vars_unique,
    Count, Pop,
};
use super::QueryResult;
use crate::exec::catalog::count_value;

/// LABS-370 (v1): the count-only shape recognizer (LABS-425, the round-6
/// decomposition of the round-1 F-1-4 finding — the recognizer, the
/// gates, and the answer are three concerns in three places, not one
/// 160-line function). Deliberately conservative — every shape it does
/// not recognize returns `None` and the caller falls back to the clause
/// loop's scan:
/// exactly `[Match, Return]` (the `MATCH` half is
/// [`match_return_pattern`](super::shortcut_common::match_return_pattern), the one
/// plain-pattern gate every short-circuit recognizer starts from); the
/// pattern's nodes each answer
/// one population ([`node_population`]): exactly one plain label, or —
/// LABS-851 — no label at all (the whole-population arms: the total
/// node count, the per-type and total rel counts); its rel — when present — is
/// single-hop, single-type or untyped, property-free, predicate-free and
/// directed (`Both` counts both orientations, which the one-directional
/// counts cannot answer); the pattern's node variables do not repeat
/// (round 3, F-1-4: a same-variable self-loop shape would answer from
/// the pair count, which includes distinct-endpoint rels the scan
/// excludes); the RETURN projects exactly one `count(*)` or `count(var)`
/// with no DISTINCT, grouping, ORDER BY, SKIP or LIMIT. `count(var)`
/// equals `count(*)` when the pattern binds the variable on every row
/// it emits — the binding check is recognition, so it lives here.
fn recognize_count_shape(clauses: &[Clause]) -> Option<(CountProbe, &Projection)> {
    let pattern = match_return_pattern(clauses)?;
    let Clause::Return {
        distinct: false,
        group_by: relate_ir::GroupBy::Infer,
        items,
        order,
        skip: None,
        limit: None,
    } = &clauses[1]
    else {
        return None;
    };
    if !order.is_empty() || items.len() != 1 {
        return None;
    }
    let item = &items[0];
    // Plain `count(*)` / `count(var)`, or — for a single-node population where
    // every emitted row carries one unique non-null node — `count(DISTINCT var)`
    // / `count(DISTINCT id(var))`. Checked before `node_vars_unique` so
    // non-shortcut aggregations decline with zero allocations.
    let is_single_node = pattern.rels.is_empty() && pattern.nodes.len() == 1;
    let counted_var = count_of(&item.expr).or_else(|| {
        is_single_node
            .then(|| count_distinct_identity_of(&item.expr))
            .flatten()
    })?;
    // Round 3, F-1-4: repeated node variables decline (the pair count
    // includes distinct-endpoint rels the same-variable shape excludes).
    if !node_vars_unique(pattern) {
        return None;
    }
    let probe = if is_single_node {
        // The single-node shape: the whole label population, or —
        // LABS-851 — the whole node population when the node carries no
        // label at all.
        single_node_count_probe(&pattern.nodes[0])
    } else if pattern.rels.len() == 1 && pattern.nodes.len() == 2 {
        let rp = &pattern.rels[0];
        // Round 3, F-1-3: the rel-side predicate fields — a dynamic or
        // non-mirroring type expression and an inline WHERE change the
        // scan's row set (a statically mirroring type expression is the
        // raw front-lowered shape and is accepted — round 4, F-4-2).
        if !rp.is_plain_one_hop() {
            return None;
        }
        // The one direction fact, stated once for every endpoint arm:
        // the counts hold each rel once (the pair in its own direction,
        // the type and total counts direction-free); an undirected
        // pattern matches each rel twice minus self-loops, which no
        // maintained count expresses.
        if !matches!(rp.direction, Direction::Outgoing | Direction::Incoming) {
            return None;
        }
        match (
            node_population(&pattern.nodes[0]),
            node_population(&pattern.nodes[1]),
            &rp.types[..],
        ) {
            // The exact (start-label, type, end-label) pair count. `In`
            // is the same single rel seen from the other end: the pair
            // the stats hold is (start, type, end) in the rel's own
            // direction, whichever way the pattern spells it.
            (Pop::Label(a), Pop::Label(b), [(rel_type, _)]) => {
                // Text render: the count probe owns its label/type text
                // (String domain, interned on the count-state side).
                let (s, e) = match rp.direction {
                    Direction::Outgoing => (a, b),
                    _ => (b, a),
                };
                Some(CountProbe::Pair(
                    s.to_string(),
                    rel_type.to_string(),
                    e.to_string(),
                ))
            }
            // LABS-851 + static rel-type unions: both endpoints unlabeled —
            // zero, one, or many static types deduplicated in O(n) and summed
            // under a single stats lock; direction is irrelevant (the same
            // rels, seen from either end).
            (Pop::Any, Pop::Any, types) => Some(rel_types_probe(types)),
            // One labeled endpoint beside one unlabeled endpoint (the
            // (label, type) side counts are not maintained — the
            // LABS-851 follow-up arm), or a shape the per-label counts
            // cannot mirror — the scan answers.
            _ => None,
        }
    } else {
        None
    };
    let probe = probe?;
    // `count(var)` is answerable only when the pattern binds the
    // variable on every row it emits — recognition, not answer: an
    // unbound variable's count rides the scan's expression semantics.
    if let Count::Of(v) = counted_var {
        let bound = pattern
            .nodes
            .iter()
            .filter_map(|n| n.variable.as_ref())
            .chain(pattern.rels.iter().filter_map(|r| r.variable.as_ref()))
            .any(|name| name == v);
        if !bound {
            return None;
        }
    }
    Some((probe, item))
}

/// The canonical `Pop -> CountProbe` mapping for an unfiltered single node
/// (either a single plain label or all live nodes).
pub(super) fn population_count_probe(pop: Pop<'_>) -> Option<CountProbe> {
    match pop {
        Pop::Label(label) => Some(CountProbe::Label(label.to_string())),
        Pop::Any => Some(CountProbe::AllNodes),
        Pop::No => None,
    }
}

fn single_node_count_probe(node: &relate_ir::NodePattern) -> Option<CountProbe> {
    population_count_probe(node_population(node))
}

/// Build a deduplicated `CountProbe` for an unlabeled directed relationship
/// type list (`[]` -> `AllRels`, non-empty -> `RelTypes` with O(n) dedup so
/// repeated alternatives like `R|S|R` contribute once).
fn rel_types_probe(
    types: &[(SmallName, relate_names::Token<relate_names::RelTypeId>)],
) -> CountProbe {
    if types.is_empty() {
        return CountProbe::AllRels;
    }
    let mut seen: HashSet<&SmallName> = HashSet::with_capacity(types.len());
    let mut unique: Vec<String> = Vec::with_capacity(types.len());
    for (rel_type, _) in types {
        if seen.insert(rel_type) {
            unique.push(rel_type.to_string());
        }
    }
    CountProbe::RelTypes(unique)
}

/// Read an exact base-store count under the stats lock window, returning
/// `None` whenever an active write overlay makes base-store counts stale.
pub(super) fn exact_stats_count(graph: &ExecGraph<'_>, probe: CountProbe) -> Option<u64> {
    graph
        .base()
        .windowed_stats_count(|| graph.sees_exact_base_stats(), probe)
}

/// LABS-370 (v1): recognize the count-only shape and answer it from the
/// statistics. The answer lives here; the exactness and seed gate is
/// [`stats_view_serves`](super::stats_short_circuit::stats_view_serves),
/// checked once by the short-circuit's owner; the shape decline-ladder
/// lives in [`recognize_count_shape`] (LABS-425, the round-6 decomposition
/// of the round-1 F-1-4 finding). The contract is two states plus the
/// result boundary's error: `Ok(Some)` = answered, `Ok(None)` = decline to
/// the clause loop's scan, `Err` = the shared result boundary failed. The
/// seed rows must be exactly one row with no bindings (round 3, F-1-3:
/// `run_clauses_mode` runs per part with the previous stage's rows — a
/// NEXT/WHEN/ELSE body seeded with N rows must answer N × population, 0
/// when N = 0, which the single-population read cannot express).
pub(super) fn count_only_stats_result(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
) -> Result<Option<QueryResult>> {
    let Some((probe, item)) = recognize_count_shape(clauses) else {
        return Ok(None);
    };
    let Some(count) = exact_stats_count(graph, probe) else {
        return Ok(None);
    };
    // Round 3, F-1-18: the value is constructed once.
    let value = count_value(count);
    // The same result boundary the ladder's other two rungs finish
    // through — columns, the strict cell move, the view's own stats.
    // `return_result` moves each cell out of `rows`, leaving them drained,
    // so only the built `QueryResult` leaves this function.
    let mut rows = vec![Row::from([(item.output_name(0), value)])];
    let result = return_result(
        graph,
        std::slice::from_ref(item),
        clauses,
        &mut rows,
        Scope::None,
    )?;
    Ok(Some(result))
}
