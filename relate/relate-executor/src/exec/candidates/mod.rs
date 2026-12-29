//! The exec engine's node-match residency: the relationship twin of the
//! node id seek ([`rel_seek_expr`], the LABS-161 decode), the node
//! admission ([`node_ok`]), and the shared SEARCH scan contract — index
//! resolution, survivor materialization, the ranked ordering and the
//! bounded [`TopWindow`], the one spelling every ranked scan (vector,
//! fulltext, WRRF fusion) calls — which lives here (stellar round 3,
//! std-6), not in either feature module. The node-candidate funnel
//! itself — which index, if any, answers a node pattern's residual
//! predicates, and the label/property scan it falls back to — is not
//! this engine's: both walk engines read it, so it lives at the shared
//! walk tier ([`crate::pattern_walk::node_candidates`]). Relationship
//! expansion lives in `expand`.

use std::cmp::Ordering as CmpOrdering;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::ops::ControlFlow;
use std::sync::Arc;

use relate_core::{Error, Node, NodeId, PropertyMap, RelId, Relationship, Result, Value};
use relate_ir::{BinaryOp, Direction, Expr, IdentityForm, NodePattern, RelPattern};
use relate_model::EntityKind;
use relate_names::SmallName;

use crate::eval::eval_bound;
use crate::graph::{NodeScanRange, DEFAULT_SCAN_CHUNK};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{static_rel_type_ok, IdConversion, NodeReadView};
use crate::redo::{IndexDetailSpec, IndexKindSpec};
use crate::row::Row;
use crate::store::RelTypes;

/// The relationship twin of the node ids seek (`crate::pattern_walk`'s
/// `ids_seek_expr`, LABS-161): `id(r) = <expr>`
/// (integer) or `elementId(r) = <expr>` (the `5:rl-id:r<id>` string
/// form, which self-encodes the RelId) on the relationship variable `var`
/// resolves the RelId directly, so the walk can seek the id-keyed
/// relationship storage instead of walking every node's adjacency. Both
/// operand orders seek: the shape comes from the shared two-sided
/// [`identity_comparison`](relate_ir::identity_comparison) policy the node
/// twin reads, so `$x = id(r)` normalises to the same decode as
/// `id(r) = $x`. Only equality — an `IN` list stays a walk (the residual
/// re-evaluates the predicate either way, so a declined seek never changes
/// the result) — and only the `id()`/`elementId()` spellings: a bare `r`
/// is the row-binding path [`resolve_rel_seek`] already reconciles.
pub(crate) fn rel_seek_expr(
    var: &SmallName,
    expr: &Expr,
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Option<RelId> {
    let (form, bound, op) = relate_ir::identity_comparison(expr, var)?;
    if op != BinaryOp::Eq || form == IdentityForm::Entity {
        return None;
    }
    let to_id = IdConversion::of(form, relate_core::parse_rel_element_id);
    // The id evaluates on the entry row — the same readiness-proof
    // pairing the node-side seek recognizers read (`crate::eval::eval_bound`).
    let val = eval_bound(bound, graph, row, params)?;
    to_id.apply(&val)
}

/// Outcome of the shared LABS-161 seek decode ([`resolve_rel_seek`]),
/// before the caller applies its own anchoring policy.
pub(crate) enum SeekedRel {
    /// No seek applies: the caller enumerates the adjacency.
    Decline,
    /// The resolved rel id cannot match: not visible (`rel_ends` misses),
    /// or rejected by the pattern's static type filter.
    Gone,
    /// The rel id with both raw endpoints; orientation is the caller's.
    Resolved {
        start: NodeId,
        end: NodeId,
        rid: RelId,
    },
}

/// The decode core shared by the walk's first-hop seek (`first_rel_seek`
/// in `expand`) and the one-hop aggregate fold: resolve the row-bound rel
/// or the `elementId(r) = …` / `id(r) = …` equality conjunct to a RelId,
/// check visibility via `rel_ends`, and apply the pattern's static type
/// filter (the adjacency enumeration applies it while scanning, so the
/// seek applies it in place). Declines for a var-length or anonymous rel,
/// a null or non-relationship row binding (the pre-bound reconciliation
/// keeps its existing behavior), or no equality conjunct. The residual
/// re-evaluates the predicate either way, so the decode narrows the
/// search, never the result.
pub(crate) fn resolve_rel_seek(
    graph: &ExecGraph<'_>,
    rp: &RelPattern,
    types: &RelTypes,
    conjuncts: &[Expr],
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> SeekedRel {
    if rp.quantification.is_var_length() {
        return SeekedRel::Decline;
    }
    let Some(v) = rp.variable.as_ref() else {
        return SeekedRel::Decline;
    };
    let rid = match row.get_name(v) {
        Some(Value::Relationship(r)) => r.id,
        Some(_) => return SeekedRel::Decline,
        None => match conjuncts
            .iter()
            .find_map(|c| rel_seek_expr(v, c, graph, row, params))
        {
            Some(rid) => rid,
            None => return SeekedRel::Decline,
        },
    };
    let Some((start, end)) = graph.rel_ends(rid) else {
        return SeekedRel::Gone;
    };
    // The caller resolved the pattern's type filter once for the walk
    // (LABS-801); the seek applies it in place of the adjacency
    // enumeration's.
    if !static_rel_type_ok(graph, rid, types) {
        return SeekedRel::Gone;
    }
    SeekedRel::Resolved { start, end, rid }
}

/// Start-node anchor(s) for a resolved relationship seek. Directed hops and
/// undirected self-loops seed a single endpoint; an undirected non-loop hop
/// seeds both endpoints so both orientations are emitted from the one lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelAnchors {
    One(NodeId),
    Two(NodeId, NodeId),
}

impl RelAnchors {
    pub(crate) fn to_vec(self) -> Vec<NodeId> {
        match self {
            Self::One(a) => vec![a],
            Self::Two(a, b) => vec![a, b],
        }
    }
}

/// The direction-oriented start anchor(s) of a resolved seek rel.
/// `Direction::Both` seeds both endpoints when `start != end`, and a single
/// endpoint on a self-loop (`start == end`) so a loop emits once.
pub(crate) fn oriented_starts(rp: &RelPattern, start: NodeId, end: NodeId) -> RelAnchors {
    match rp.direction {
        Direction::Outgoing => RelAnchors::One(start),
        Direction::Incoming => RelAnchors::One(end),
        Direction::Both if start == end => RelAnchors::One(start),
        Direction::Both => RelAnchors::Two(start, end),
    }
}

/// Fetch a candidate the enumeration claimed is present; a miss is an
/// invariant violation, not a skip. One spelling for every read of an
/// enumeration-filtered candidate — the vector and fulltext scans'
/// materialization (`exec/vector.rs`) and the GPM walk's id-slice reads
/// (`exec/gpm/mod.rs`'s `materialize_path` and the selector's rel-type
/// read — every id there was claimed by the walk's neighbor enumeration,
/// which yields only rels that exist, or passed its node visibility
/// read). A caller whose candidate set is NOT
/// enumeration-filtered (the LABS-161 rel seek, which can point at a
/// since-deleted rel) spells its own miss handling — `SeekedRel::Gone`.
pub(crate) fn expect_enumerated_candidate<T>(candidate: Option<T>, id: i64) -> T {
    candidate.unwrap_or_else(|| vanished_enumerated_candidate(id))
}

/// The one spelling of the enumerated-candidate invariant's panic.
fn vanished_enumerated_candidate(id: i64) -> ! {
    panic!("enumerated candidate {id} vanished from the read snapshot")
}

/// The one SEARCH index resolution (stellar round 3, std-6): the schema
/// read, the missing-index policy, the wrong-kind rejection, and the
/// still-populating rejection of an index the current transaction created
/// (ADR-0678) — one spelling both SEARCH paths (vector, fulltext) call
/// instead of hand-building the errors a second time. The two catalog maps
/// are installed by the same redo op under the same name (apply_redo.rs,
/// theater.rs; drops remove both), so either miss is a missing index.
pub(crate) fn resolve_search_index(
    graph: &ExecGraph<'_>,
    index_name: &str,
    expected_kind: IndexKindSpec,
) -> Result<(IndexDetailSpec, BTreeMap<String, Value>)> {
    let theater = graph.show_schema()?;
    let (detail, options) = match (
        theater.data.index_details.get(index_name),
        theater.data.index_options.get(index_name),
    ) {
        (Some(detail), Some(options)) => (detail.clone(), options.clone()),
        _ => return Err(Error::execution(format!("IndexDoesNotExist: {index_name}"))),
    };
    if detail.kind != expected_kind {
        let owned_by_constraint =
            crate::redo::backing_constraint_by_name(index_name, &graph.named_constraints())
                .is_some();
        return Err(Error::WrongIndexType {
            index: index_name.to_string(),
            existing_kind: detail.kind.display_name(),
            expected_kind: expected_kind.display_name(),
            owned_by_constraint,
        });
    }
    // An index created inside the current transaction is populating until
    // the transaction commits — a transient rejection, not a scan over a
    // half-installed catalog entry.
    if graph.index_created_in_scratch(index_name) {
        return Err(Error::execution(format!(
            "IndexStillPopulating: Index `{index_name}` is not ready yet. \
             Wait until it finishes populating and retry the transaction."
        )));
    }
    Ok((detail, options))
}

/// The enumerated candidate's one kind→record fork, stated once: the
/// node and relationship projectors both run through it, so the
/// dispatch and its vanished-candidate invariant exist in one place for
/// every reader — the materialization and the properties read below
/// build on it, never each restating the branch.
fn map_candidate<T>(
    graph: &ExecGraph<'_>,
    kind: EntityKind,
    id: i64,
    node: impl FnOnce(Node) -> T,
    rel: impl FnOnce(Relationship) -> T,
) -> T {
    let candidate = if kind.is_relationship() {
        graph.rel(id).map(rel)
    } else {
        graph.node(id).map(node)
    };
    expect_enumerated_candidate(candidate, id)
}

/// Materialize one scored survivor (stellar round 2, std-6): the id was
/// just read from this same read-only graph, so a failed re-fetch is an
/// invariant violation — a panic, not a silently short result set. The
/// shared scan contract's kind-dispatching composite (stellar round 3,
/// std-6): both SEARCH paths (vector, fulltext) read it from here, not
/// from the vector feature module.
pub(crate) fn materialize_candidate(graph: &ExecGraph<'_>, kind: EntityKind, id: i64) -> Value {
    map_candidate(graph, kind, id, Value::from_node, Value::from_relationship)
}

/// The enumerated candidate's own properties — the read half of the
/// shared scan contract beside [`materialize_candidate`]'s write half,
/// so a scan gating its candidates by the inner WHERE reads the record
/// through one home, the vector node scan and the fulltext scan alike.
pub(crate) fn candidate_properties(
    graph: &ExecGraph<'_>,
    kind: EntityKind,
    id: i64,
) -> Arc<PropertyMap> {
    map_candidate(
        graph,
        kind,
        id,
        |node| node.into_properties(),
        |rel| rel.into_properties(),
    )
}

/// The survivor materialization every ranked scan ends with: windowed
/// `(id, score)` rows — order already decided, best-first under
/// [`ranked_better_cmp`] — become `(entity, score)` candidates. One
/// composition over [`materialize_candidate`]: the vector scan, the
/// fulltext orchestration, and the fulltext procedure all end here,
/// never each re-spelling the loop.
pub(crate) fn ranked_candidates(
    graph: &ExecGraph<'_>,
    kind: EntityKind,
    ranked: impl IntoIterator<Item = (i64, f64)>,
) -> Vec<(Value, f64)> {
    ranked
        .into_iter()
        .map(|(id, score)| (materialize_candidate(graph, kind, id), score))
        .collect()
}

/// The presence invariant of an enumerated node: the enumeration named it,
/// so it must exist in the read snapshot — the shared panic, without
/// fetching the record.
pub(crate) fn expect_enumerated_node(graph: &ExecGraph<'_>, id: NodeId) {
    if !graph.node_exists(id) {
        vanished_enumerated_candidate(id);
    }
}

/// One property of an enumerated node, by a single-key read. `None` only
/// for a genuinely absent key: a node the enumeration named that has
/// vanished from the read snapshot is an invariant violation, as
/// [`index_population`]'s record read treats it.
pub(crate) fn enumerated_node_prop(graph: &ExecGraph<'_>, id: NodeId, key: &str) -> Option<Value> {
    let value = graph.node_prop(id, key);
    if value.is_none() {
        expect_enumerated_node(graph, id);
    }
    value
}

/// The node arm's enumeration alone — the exact per-label ids, sorted and
/// deduplicated (the multi-label index is the union) — for a scan that
/// reads one property per id instead of materializing every node's full
/// map ([`index_population`] is this plus the record reads).
pub(crate) fn node_population_ids(graph: &ExecGraph<'_>, detail: &IndexDetailSpec) -> Vec<NodeId> {
    let mut ids: Vec<NodeId> = detail
        .labels
        .iter()
        .flat_map(|label| graph.live_node_ids_with_label(label))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The index population restricted to an identity allowlist: the allowed
/// ids that are live carriers of one of the index's labels, ascending —
/// exactly `node_population_ids ∩ allowed`, answered by one overlay-aware
/// membership probe per allowed id instead of enumerating the label. `None`
/// when the allowlist is not smaller than the population (the label count
/// bounds the union), where the enumeration is the cheaper pass; the caller
/// then takes [`node_population_ids`].
pub(crate) fn node_population_ids_in(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    allowed: &std::collections::HashSet<i64>,
) -> Option<Vec<NodeId>> {
    let population: u64 = detail.labels.iter().map(|l| graph.label_count(l)).sum();
    if u64::try_from(allowed.len()).map_or(true, |n| n >= population) {
        return None;
    }
    let mut ids: Vec<NodeId> = allowed
        .iter()
        .copied()
        .filter(|&id| {
            detail
                .labels
                .iter()
                .any(|label| graph.node_has_label(id, label) == Some(true))
        })
        .collect();
    ids.sort_unstable();
    Some(ids)
}

/// Stream every relationship matching `detail.labels` in bounded
/// [`DEFAULT_SCAN_CHUNK`] id chunks without collecting the full population into
/// memory first (ADR-0555).
///
/// Charges one [`DEFAULT_SCAN_CHUNK`]-row cancellation window at the start of
/// each non-empty chunk before type filtering or property reads, so a cancelled
/// statement aborts promptly even across non-matching relationship types.
/// Both the type read and the relationship lookup go through
/// [`expect_enumerated_candidate`].
pub(crate) fn for_each_relationship_population(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    mut on_candidate: impl FnMut(i64, Arc<PropertyMap>) -> Result<()>,
) -> Result<()> {
    if detail.labels.is_empty() {
        return Ok(());
    }
    let range = NodeScanRange {
        start: 0,
        end: graph.base().rel_scan_span(),
        include_overflow: true,
    };
    graph.for_each_rel_chunk_in_range(range, DEFAULT_SCAN_CHUNK, None, false, |chunk| {
        if !chunk.is_empty() {
            graph.cancel_ticks_n(DEFAULT_SCAN_CHUNK)?;
        }
        for &id in chunk {
            let rel_type = expect_enumerated_candidate(graph.rel_type_shared(id), id);
            if !detail
                .labels
                .iter()
                .any(|label| label.as_str() == rel_type.as_ref())
            {
                continue;
            }
            let rel = expect_enumerated_candidate(graph.rel(id), id);
            on_candidate(id, Arc::clone(rel.properties_arc()))?;
        }
        Ok(ControlFlow::Continue(()))
    })
}

/// One FULLTEXT index's collected entity population: every live entity the
/// index covers as `(id, properties)` — used by the fulltext corpus builder
/// (which needs a slice for multi-threaded chunking) and its rank reference
/// test; the vector relationship exact scan streams through
/// [`for_each_relationship_population`] directly instead of collecting.
///
/// * node: the exact per-label enumeration (`live_node_ids_with_label`;
///   LABS-442 — a sparse label skips the other labels' rows and lookups
///   instead of sweeping every id and label-checking each record). The
///   multi-label index is the per-label union; no labels enumerates
///   nothing, as a sweep's label check did.
/// * relationship: delegates to [`for_each_relationship_population`], which
///   sweeps bounded id chunks and propagates cancellation errors.
///
/// Both arms hand back an enumerated record via
/// [`expect_enumerated_candidate`] — the type read included — so a miss
/// anywhere is a catalog/visibility invariant violation, never a silently
/// dropped candidate.
pub(crate) fn index_population(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
) -> Result<Vec<(i64, Arc<PropertyMap>)>> {
    if detail.relationship {
        let mut out = Vec::new();
        for_each_relationship_population(graph, detail, |id, props| {
            out.push((id, props));
            Ok(())
        })?;
        // The sweep is not guaranteed to visit ids in ascending order. Sort
        // once here so every consumer of the collected population — the
        // fulltext corpus's `docs` and the chunks' `doc_base` — is in id
        // order: the fulltext scan then probes relationship postings by id
        // rather than only when the enumeration happened to be ordered. The
        // ranking breaks score ties by element id, never document order, so
        // this changes no answer.
        out.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    } else {
        Ok(node_population_ids(graph, detail)
            .into_iter()
            .map(|id| {
                let node = expect_enumerated_candidate(graph.node(id), id);
                (id, Arc::clone(node.properties_arc()))
            })
            .collect())
    }
}

/// The one canonical CIP-225 candidate ordering: `a` is `Greater` (better)
/// than `b` when its score is higher, or the scores tie and its element id
/// is lower. Scores order by `f64::total_cmp` — the crate's canonical
/// float order (the aggregate sort's), total and transitive where
/// `partial_cmp` + tie is not (a pathological NaN score now orders above
/// every finite one instead of tying intransitively with each). Shared by
/// every ranked scan (vector, fulltext, WRRF fusion).
pub(crate) fn ranked_better_cmp(score_a: f64, id_a: i64, score_b: f64, id_b: i64) -> CmpOrdering {
    score_a.total_cmp(&score_b).then_with(|| id_b.cmp(&id_a))
}

/// A scan candidate ordered by [`ranked_better_cmp`]: `Greater` is better.
/// `PartialEq` agrees with `Ord` by construction (stellar round 1, std-5):
/// the derived-eq disagreement on NaN ties is gone.
#[derive(Clone, Copy)]
struct Ranked {
    score: f64,
    id: i64,
}

// Total under `ranked_better_cmp` (`total_cmp` scores), so `Ord` applies
// even though the bare `f64` score is not `Eq`.
impl Eq for Ranked {}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == CmpOrdering::Equal
    }
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        ranked_better_cmp(self.score, self.id, other.score, other.id)
    }
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

/// What [`TopWindow`] does with a candidate, carrying the candidate it was
/// decided for (`None` from `admission_for` drops it): the decision is
/// enacted instead of re-derived, and [`TopWindow::push_if_passes`] pre-gates
/// per-candidate work on it (ADR-0705's filter reads).
enum Admission {
    /// Room in the window: append.
    Append(Ranked),
    /// Window full and the candidate beats the worst retained entry:
    /// replace it.
    Replace(Ranked),
}

/// ADR-0256: the bounded top-k collector for the indexed scans — the one
/// CIP-225 result window (score descending, element id ascending,
/// `SKIP`/`LIMIT`). Retains only the best `offset + limit` candidates —
/// worst at the heap root — so the scan costs `O(n log window)` with no
/// full-length collect, and materializes the element `Value` only for the
/// survivors. Owns `(offset, limit)` itself so no caller can let the
/// retained window and the windowed rows drift (stellar round 1, std-5).
pub(crate) struct TopWindow {
    worst_first: BinaryHeap<Reverse<Ranked>>,
    offset: usize,
    limit: usize,
    /// `offset + limit`, computed once: the heap's retention bound and the
    /// per-push comparison, never re-derived on the scan's hot path.
    window: usize,
}

impl TopWindow {
    pub(crate) fn new(offset: usize, limit: usize) -> Self {
        // `offset + limit`, computed once here — the only place the
        // retention bound is derived.
        let window = offset.saturating_add(limit);
        Self {
            // The heap grows on demand; the clamp only avoids reserving an
            // unbounded window's capacity up front.
            worst_first: BinaryHeap::with_capacity(window.min(1024)),
            offset,
            limit,
            window,
        }
    }

    /// The window of a VECTOR source's scan: the LIMIT alone. The scan
    /// ranks from the top — a VECTOR source admits no SKIP (the front's
    /// 42N14) — and the caller's growth loop pages the survivors
    /// (ADR-0678). The one home of that policy.
    pub(crate) fn vector_window(limit: usize) -> Self {
        Self::new(0, limit)
    }

    /// The admission decision for `(score, id)`: what the window would do
    /// with it — `None` drops it. The window has room, or the candidate
    /// beats the worst retained entry; equal `(score, id)` pairs never
    /// displace each other, and ids are unique per candidate so an
    /// equal-ranked push is always the same candidate. The one spelling
    /// of the decision: [`Self::push`] and [`Self::push_if_passes`] both
    /// enact it.
    fn admission_for(&self, score: f64, id: i64) -> Option<Admission> {
        let candidate = Ranked { score, id };
        if self.worst_first.len() < self.window {
            return Some(Admission::Append(candidate));
        }
        self.worst_first
            .peek()
            .is_some_and(|worst| candidate > worst.0)
            .then_some(Admission::Replace(candidate))
    }

    /// The one gated collector: push `(score, id)` only when the window
    /// would keep it AND `passes` (the filter gate, evaluated lazily — a
    /// row that cannot place never reads its properties) accepts it.
    /// Every windowed scan (companion, node, relationship) offers its
    /// candidates through this, so the pre-ranking filter semantics have
    /// one spelling.
    pub(crate) fn push_if_passes(
        &mut self,
        score: f64,
        id: i64,
        passes: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        // The decision is made once and enacted once: the window is
        // untouched between the two.
        let Some(admission) = self.admission_for(score, id) else {
            return Ok(());
        };
        if passes()? {
            self.enact(admission);
        }
        Ok(())
    }

    /// The ungated entry point: decide via `admission_for`, hand the
    /// decision to `enact`.
    pub(crate) fn push(&mut self, score: f64, id: i64) {
        if let Some(admission) = self.admission_for(score, id) {
            self.enact(admission);
        }
    }

    /// Enact a decided admission: append into room, or replace the worst
    /// of a full window.
    fn enact(&mut self, admission: Admission) {
        match admission {
            Admission::Append(candidate) => self.worst_first.push(Reverse(candidate)),
            Admission::Replace(candidate) => {
                // A retained entry exists exactly when the window is full,
                // which is why this arm is Replace.
                *self
                    .worst_first
                    .peek_mut()
                    .expect("a full window has a worst entry") = Reverse(candidate);
            }
        }
    }

    /// The retained candidates best-first, windowed by the constructor's
    /// `offset`/`limit` — the heap emits best-first already
    /// (`Reverse<Ranked>` ascending is `Ranked` best-first).
    pub(crate) fn into_sorted_rows(self) -> Vec<(i64, f64)> {
        self.worst_first
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(r)| (r.id, r.score))
            .skip(self.offset)
            .take(self.limit)
            .collect()
    }
}

pub(crate) fn node_ok(
    graph: &ExecGraph<'_>,
    id: NodeId,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Result<bool> {
    NodeReadView::for_candidate(graph, id, np, row).admits(params)
}

/// The part of [`node_ok`] that is decidable before a stop's own bindings
/// write anything — the clone-free early reject's half of the accept,
/// spelled here beside `node_ok` so the decidable subset has one
/// definition instead of each stop site re-deriving which checks are
/// pre-bind-sound. `Some(verdict)` when the pattern's shape makes the
/// full check's answer pre-bind-decidable (no inline properties, a label
/// expression the retained list serves by name — reads that touch
/// nothing a stop binds); `None` when the pattern can read a name the
/// stop's own bindings write (inline properties, a dynamic label
/// expression) — the full accept, on the bound state, is the only sound
/// check there.
pub(crate) fn node_ok_before_bind(
    graph: &ExecGraph<'_>,
    id: NodeId,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
) -> Result<Option<bool>> {
    if np.properties.is_some() || !np.labels_serve_by_name() {
        return Ok(None);
    }
    Ok(Some(node_ok(graph, id, np, row, params)?))
}

#[cfg(test)]
mod top_window_tests;
