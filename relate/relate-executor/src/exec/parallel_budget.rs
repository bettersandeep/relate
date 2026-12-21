//! Unified volume-gated parallelism budget and `O(1)` work estimators
//! (ADR-0791).
//!
//! Every parallel operator (`StarDegreePlan`, morsel pipeline counts, WCOJ
//! `Intersect`, MS-BFS distinct folds) prices its expected work in uniform
//! edge/row work units and delegates both worker count scaling and morsel
//! chunk sizing to [`ParallelBudget::decide`].
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use relate_ir::{Direction, LabelScanShape, NodePattern};

use crate::eval::bytecode::BATCH_ROWS;
use crate::exec::kernels::matcher::Hop as ChainHop;
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::pattern_walk::CandidateStream;
use crate::store::RelTypes;

/// Minimum estimated work units (~1 ms of edge/row work) before spawning
/// worker threads.
const MIN_PARALLEL_WORK_UNITS: u64 = 50_000;

/// Target estimated work units per spawned worker thread.
const WORK_PER_WORKER: u64 = 50_000;

/// Target number of lock-free work-stealing chunks per worker thread to smooth
/// degree skew.
const CHUNKS_PER_WORKER: usize = 8;

#[cfg(test)]
thread_local! {
    static MIN_WORK_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Test-only override for `MIN_PARALLEL_WORK_UNITS` so small fixtures can
/// deterministically exercise parallel worker paths without inflating fixture
/// sizes. Restores the prior override on drop (panic-safe).
#[cfg(test)]
pub(crate) fn with_min_parallel_work_units<R>(min_work: u64, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<u64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            MIN_WORK_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let prev = MIN_WORK_OVERRIDE.with(|c| c.replace(Some(min_work)));
    let _guard = Reset(prev);
    f()
}

#[inline]
fn min_work_units() -> u64 {
    #[cfg(test)]
    {
        MIN_WORK_OVERRIDE
            .with(std::cell::Cell::get)
            .unwrap_or(MIN_PARALLEL_WORK_UNITS)
    }
    #[cfg(not(test))]
    {
        MIN_PARALLEL_WORK_UNITS
    }
}

/// Canonical parallel execution decision produced by [`ParallelBudget::decide`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ParallelDecision {
    pub(super) workers: usize,
    pub(super) chunk_size: usize,
}

/// Rough work units per document-field pass in a fulltext corpus build
/// (a read, a tokenization, a handful of postings), for the budget's
/// worker scaling (ADR-0832).
const CORPUS_WORK_UNITS_PER_DOC_FIELD: u64 = 8;

/// Estimated retained bytes per document-field in a corpus-build worker's
/// chunk output, for the pool's per-worker headroom check (ADR-0832).
const CORPUS_CHUNK_BYTES_PER_DOC_FIELD: u64 = 512;

/// The fulltext corpus build's budget (ADR-0832): the document-field pass
/// count as work units, chunks pinned to the build's chunk size so chunk
/// boundaries are fixed by document count, never by worker scheduling.
/// Returns the budget beside the per-worker retained-bytes estimate the
/// pool's headroom check reads.
pub(super) fn corpus_build_budget(
    n_docs: usize,
    n_fields: usize,
    chunk_size: usize,
) -> (ParallelBudget, u64) {
    // The file's one usize→u64 conversion idiom.
    let n_docs = u64::try_from(n_docs).unwrap_or(u64::MAX);
    let n_fields = u64::try_from(n_fields).unwrap_or(u64::MAX);
    (
        ParallelBudget {
            est_work_units: n_docs
                .saturating_mul(n_fields)
                .saturating_mul(CORPUS_WORK_UNITS_PER_DOC_FIELD),
            min_chunk: chunk_size,
            max_chunk: chunk_size,
        },
        // A worker's accumulator retains every chunk it pulls before the
        // merge — with the chunk size pinned, that share is the whole
        // output divided by the worker count. The pool never runs more
        // workers than the configured thread ceiling, so pricing the
        // share at the ceiling is the conservative per-worker figure:
        // workers × share ≥ the corpus-sized total the headroom check
        // must cover.
        n_docs
            .saturating_mul(n_fields)
            .saturating_mul(CORPUS_CHUNK_BYTES_PER_DOC_FIELD)
            / u64::try_from(relate_core::resolve_query_threads().max(1)).unwrap_or(u64::MAX),
    )
}

/// Estimated work volume and chunk-size bounds for one parallel operator run.
#[derive(Clone, Copy, Debug)]
pub(super) struct ParallelBudget {
    pub(super) est_work_units: u64,
    pub(super) min_chunk: usize,
    pub(super) max_chunk: usize,
}

impl ParallelBudget {
    /// Decide whether to execute in parallel and, if so, how many worker
    /// threads and what morsel chunk size to use.
    ///
    /// Returns `None` when serial execution should run (`max_workers <= 1`,
    /// `n_starts < 2`, `est_work_units < min_work_units()`, or fewer than 2
    /// chunks remain after clamping `chunk_size`).
    pub(super) fn decide(self, n_starts: usize, max_workers: usize) -> Option<ParallelDecision> {
        if max_workers <= 1 || n_starts < 2 || self.est_work_units < min_work_units() {
            return None;
        }
        let min_c = self.min_chunk.max(1);
        let max_c = self.max_chunk.max(min_c);
        let scaled = (self.est_work_units / WORK_PER_WORKER).clamp(2, max_workers as u64) as usize;
        let chunk_size = (n_starts / scaled.saturating_mul(CHUNKS_PER_WORKER)).clamp(min_c, max_c);
        let workers = scaled.min(n_starts.div_ceil(chunk_size));
        (workers >= 2).then_some(ParallelDecision {
            workers,
            chunk_size,
        })
    }

    /// Scale `est_work_units` proportionally to `sub_starts / total_starts`
    /// for per-label sub-streams inside [`CandidateStream::LabelUnion`].
    pub(super) fn scaled_for(self, sub_starts: usize, total_starts: usize) -> Self {
        if total_starts == 0 || sub_starts == 0 {
            return Self {
                est_work_units: 0,
                ..self
            };
        }
        let est = ((u128::from(self.est_work_units) * (sub_starts as u128))
            / (total_starts as u128))
            .min(u128::from(u64::MAX)) as u64;
        Self {
            est_work_units: est,
            ..self
        }
    }
}

/// Which endpoints of a morsel-pipeline chain are folded via `O(1)` degree
/// lookups rather than expanded edge-by-edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PipelineEnds {
    Plain,
    TerminalFolded,
    BothEndsFolded,
}

/// `O(1)` upper estimate of the number of candidate start nodes in `stream`.
pub(super) fn stream_estimated_len(stream: &CandidateStream, graph: &ExecGraph<'_>) -> usize {
    match stream {
        CandidateStream::Ids(ids) => ids.len(),
        CandidateStream::AllNodes => graph.base().node_scan_span(),
        CandidateStream::IdRange(bounds) => {
            let range = bounds.to_scan_range(graph.base().node_scan_span());
            range.end.saturating_sub(range.start)
        }
        CandidateStream::LabelIdRange { lid, bounds, .. } => {
            let range = bounds.to_scan_range(graph.base().node_scan_span());
            let label_cnt = lid
                .map(|id| usize::try_from(graph.base().label_count_by_id(id)).unwrap_or(usize::MAX))
                .unwrap_or(0);
            range.end.saturating_sub(range.start).min(label_cnt)
        }
        CandidateStream::LabelUnion(labels) => labels
            .iter()
            .map(|l| usize::try_from(graph.base().label_count(l)).unwrap_or(usize::MAX))
            .fold(0usize, usize::saturating_add),
    }
}

/// `O(1)` live relationship count matching `rel_types`, doubled for undirected
/// traversals (`Direction::Both`).
pub(super) fn rel_types_incidences(graph: &Graph, rel_types: &RelTypes, dir: Direction) -> u64 {
    let rows = match rel_types.ids() {
        None => graph.pattern_all_rel_rows(),
        Some(ids) => ids
            .map(|id| graph.pattern_rel_type_rows_by_id(id))
            .fold(0u64, u64::saturating_add),
    };
    match dir {
        Direction::Both => rows.saturating_mul(2),
        Direction::Outgoing | Direction::Incoming => rows,
    }
}

/// `O(1)` estimated node population matching `seed`'s static label filter.
pub(super) fn seed_node_count(graph: &Graph, seed: &NodePattern) -> u64 {
    match seed.label_scan() {
        // Both keyed shapes seed from the retained `labels` list:
        // `Exact`'s list is the requirement itself (a static
        // conjunction's base is its own operand list, the invariant the
        // lowering populates it from), `Superset`'s is a mixed
        // expression's positive base — the base population, an `O(1)`
        // over-estimate that only gates parallelism volume, never a
        // match count. An empty list (an untyped exact node) falls
        // back to the whole graph.
        LabelScanShape::Exact | LabelScanShape::Superset => seed
            .labels
            .iter()
            .map(|(label, _)| label.with_str(|s| graph.label_count(s)))
            .min()
            .unwrap_or_else(|| graph.approx_node_count()),
        LabelScanShape::Disjunction(arms) => {
            let union_sum = arms
                .disjuncts()
                .iter()
                .map(|l| l.with_str(|s| graph.label_count(s)))
                .fold(0u64, u64::saturating_add);
            let base_min = arms
                .base()
                .iter()
                .map(|l| l.with_str(|s| graph.label_count(s)))
                .min();
            match base_min {
                Some(b) => b.min(union_sum),
                None => union_sum,
            }
        }
        LabelScanShape::All => graph.approx_node_count(),
    }
}

/// `O(1)` average per-node hop degree leaving `seed` along `rel_types` in
/// direction `dir`. Returns `0` when no edges match `rel_types`.
pub(super) fn avg_hop_degree(
    graph: &Graph,
    seed: &NodePattern,
    rel_types: &RelTypes,
    dir: Direction,
) -> u64 {
    let incidences = rel_types_incidences(graph, rel_types, dir);
    if incidences == 0 {
        return 0;
    }
    let denom = seed_node_count(graph, seed).max(1);
    incidences.div_ceil(denom)
}

/// Budget for `StarDegreePlan` (`O(1)` degree-product lookup per hub arm).
pub(super) fn star_budget(n_hubs: usize, num_arms: usize) -> ParallelBudget {
    let arms = u64::try_from(num_arms.max(1)).unwrap_or(u64::MAX);
    let est = u64::try_from(n_hubs)
        .unwrap_or(u64::MAX)
        .saturating_mul(arms);
    ParallelBudget {
        est_work_units: est,
        min_chunk: 64,
        max_chunk: BATCH_ROWS,
    }
}

/// Budget for morsel-pipeline chain count folds (plain, terminal-folded, and
/// both-end-folded). Accumulates `cur * deg` across `hops`, saturating at
/// `u64::MAX`, with `min_chunk = 4` for multi-hop and `64` for 1-hop.
pub(super) fn pipeline_budget(
    graph: &ExecGraph<'_>,
    n_starts: usize,
    hops: &[ChainHop<'_>],
    ends: PipelineEnds,
) -> ParallelBudget {
    let (has_head_weight, has_terminal) = match ends {
        PipelineEnds::Plain => (false, false),
        PipelineEnds::TerminalFolded => (false, true),
        PipelineEnds::BothEndsFolded => (true, true),
    };
    let mut cur = u64::try_from(n_starts).unwrap_or(u64::MAX);
    let mut est = 0u64;
    if has_head_weight {
        est = est.saturating_add(cur);
    }
    for hop in hops {
        let rel_types = graph.rel_types_of(hop.rel);
        let deg = avg_hop_degree(graph.base(), hop.seed, &rel_types, hop.traverse);
        cur = cur.saturating_mul(deg);
        est = est.saturating_add(cur);
        if cur == 0 {
            break;
        }
    }
    if has_terminal {
        est = est.saturating_add(cur);
    }
    let is_multi_hop = hops.len() >= 2 || (hops.len() == 1 && !matches!(ends, PipelineEnds::Plain));
    ParallelBudget {
        est_work_units: est,
        min_chunk: if is_multi_hop { 4 } else { 64 },
        max_chunk: BATCH_ROWS,
    }
}

/// Budget for one hop of acyclic-chain count DP: estimates
/// `curr_len * avg_hop_degree` edge visits with fine chunk sizing
/// (`min_chunk = 4`, `max_chunk = BATCH_ROWS`) so skewed hub frontiers
/// rebalance dynamically across workers.
pub(super) fn chain_dp_hop_budget(
    graph: &ExecGraph<'_>,
    curr_len: usize,
    hop: &ChainHop<'_>,
    hop_types: &RelTypes,
) -> ParallelBudget {
    let deg = avg_hop_degree(graph.base(), hop.seed, hop_types, hop.traverse);
    let est = u64::try_from(curr_len)
        .unwrap_or(u64::MAX)
        .saturating_mul(deg);
    ParallelBudget {
        est_work_units: est,
        min_chunk: 4,
        max_chunk: BATCH_ROWS,
    }
}

/// Budget for WCOJ multi-way sorted CSR `Intersect` counting.
pub(super) fn wcoj_budget(
    n_candidates: usize,
    first_hop_deg: u64,
    n_levels: usize,
) -> ParallelBudget {
    let mut est = u64::try_from(n_candidates).unwrap_or(u64::MAX);
    let steps = n_levels.saturating_sub(1).max(1);
    for _ in 0..steps {
        est = est.saturating_mul(first_hop_deg);
    }
    ParallelBudget {
        est_work_units: est,
        min_chunk: 4,
        max_chunk: 128,
    }
}

/// Budget for 64-lane MS-BFS distinct-endpoint folds (`min_chunk == max_chunk == lanes`).
pub(super) fn ms_bfs_budget(
    num_sources: usize,
    lanes: usize,
    per_chunk_edges: u64,
) -> ParallelBudget {
    let step = lanes.max(1);
    let num_chunks = u64::try_from(num_sources.div_ceil(step)).unwrap_or(u64::MAX);
    ParallelBudget {
        est_work_units: num_chunks.saturating_mul(per_chunk_edges),
        min_chunk: step,
        max_chunk: step,
    }
}

/// Budget for fixed-length chain MS-BFS distinct-endpoint folds: accumulates
/// per-chunk edge visits across `hops` (capping the active frontier at the
/// graph's node population) and delegates to [`ms_bfs_budget`].
pub(super) fn ms_bfs_chain_budget(
    graph: &ExecGraph<'_>,
    num_sources: usize,
    lanes: usize,
    hops: &[ChainHop<'_>],
    hop_types: &[RelTypes],
) -> ParallelBudget {
    let v_cap = graph.base().approx_node_count().max(1);
    let mut cur = u64::try_from(num_sources.min(lanes)).unwrap_or(u64::MAX);
    let mut per_chunk_edges = 0u64;
    for (hop, types) in hops.iter().zip(hop_types) {
        let deg = avg_hop_degree(graph.base(), hop.seed, types, hop.traverse);
        let edges = cur.saturating_mul(deg);
        per_chunk_edges = per_chunk_edges.saturating_add(edges);
        cur = edges.min(v_cap);
        if cur == 0 {
            break;
        }
    }
    ms_bfs_budget(num_sources, lanes, per_chunk_edges)
}

/// Budget for zero-hop filtered node-scan counts (`MATCH (n:Label) WHERE ...
/// RETURN count(*)`). Predicates carrying subquery/pattern probes (`EXISTS`,
/// `NOT EXISTS`, `COUNT { }`, `COLLECT { }`, pattern predicates) do multi-hop
/// work per candidate and use fine chunks (`min_chunk = 4`, `max_chunk = 256`)
/// to smooth hub degree skew; plain expression filters scale at 1 unit/node.
pub(super) fn zero_hop_filter_budget(n_starts: usize, has_subquery: bool) -> ParallelBudget {
    let n = u64::try_from(n_starts).unwrap_or(u64::MAX);
    if has_subquery {
        ParallelBudget {
            est_work_units: n.saturating_mul(64),
            min_chunk: 4,
            max_chunk: 256,
        }
    } else {
        ParallelBudget {
            est_work_units: n,
            min_chunk: 64,
            max_chunk: BATCH_ROWS,
        }
    }
}

/// Budget for independent read-only `UNION` / `UNION ALL` arms: one chunk per
/// arm, volume-gated by `graph_work` against `min_work_units()` so small-graph
/// or trivial `UNION` bodies never pay thread-spawn overhead, while scaling
/// workers up to `min(part_count, max_workers)` once above threshold.
pub(super) fn union_arms_budget(part_count: usize, graph_work: u64) -> ParallelBudget {
    let arms = u64::try_from(part_count).unwrap_or(u64::MAX);
    let est = if graph_work < min_work_units() {
        graph_work
    } else {
        graph_work.max(arms.saturating_mul(WORK_PER_WORKER))
    };
    ParallelBudget {
        est_work_units: est,
        min_chunk: 1,
        max_chunk: 1,
    }
}

/// Rough work units one exact-vector-scan candidate costs beyond its
/// coordinate multiplies: the enumerated property read, its coordinate parse,
/// and the window admission (ADR-0879).
const VECTOR_CANDIDATE_WORK_UNITS: u64 = 8;

/// Estimated retained bytes one worker's exact-scan window holds per retained
/// candidate: a `limit`-sized heap entry beside the row it returns (ADR-0879,
/// the scalar `Ranked` heap and its `(id, score)` output pair).
const VECTOR_WINDOW_BYTES_PER_ENTRY: u64 = 32;

/// Budget for the exact vector scan's morsels over the index population
/// (ADR-0879): one work unit per coordinate multiplied plus a fixed
/// per-candidate read, chunked in morsels sized by [`ParallelBudget::decide`].
/// The per-worker retained-bytes estimate is the `limit`-sized top-k window
/// one worker holds, floored at the ledger's charge quantum so an empty charge
/// never escapes reservation.
pub(super) fn vector_scan_budget(n_ids: usize, dim: usize, limit: usize) -> (ParallelBudget, u64) {
    let n_ids = u64::try_from(n_ids).unwrap_or(u64::MAX);
    let per_candidate = u64::try_from(dim)
        .unwrap_or(u64::MAX)
        .saturating_add(VECTOR_CANDIDATE_WORK_UNITS);
    let limit = u64::try_from(limit).unwrap_or(u64::MAX);
    (
        ParallelBudget {
            est_work_units: n_ids.saturating_mul(per_candidate),
            min_chunk: 64,
            max_chunk: BATCH_ROWS,
        },
        limit
            .saturating_mul(VECTOR_WINDOW_BYTES_PER_ENTRY)
            .max(relate_core::tokens::CHARGE_QUANTUM_BYTES),
    )
}

/// Rough work units one nearest-scan candidate costs: the point read, the
/// distance core and the heap offer (REL8-3564), about one exact vector
/// candidate's fixed cost.
const NEAREST_CANDIDATE_WORK_UNITS: u64 = 8;

/// Budget for the nearest candidate source's distance passes over `n_ids`
/// candidates, with the per-worker retained bytes floored at the ledger's
/// charge quantum so an empty charge never escapes reservation.
pub(super) fn nearest_scan_budget(n_ids: usize, worker_bytes: u64) -> (ParallelBudget, u64) {
    let n_ids = u64::try_from(n_ids).unwrap_or(u64::MAX);
    (
        ParallelBudget {
            est_work_units: n_ids.saturating_mul(NEAREST_CANDIDATE_WORK_UNITS),
            min_chunk: 64,
            max_chunk: BATCH_ROWS,
        },
        worker_bytes.max(relate_core::tokens::CHARGE_QUANTUM_BYTES),
    )
}

/// Budget for multi-seed GPM / frontier VLP count walks: each seed performs a
/// multi-hop traversal, with fine chunks (`min_chunk = 4`, `max_chunk = 256`)
/// to rebalance skewed reply/reachability trees across workers.
pub(super) fn gpm_seed_budget(n_seeds: usize) -> ParallelBudget {
    let n = u64::try_from(n_seeds).unwrap_or(u64::MAX);
    ParallelBudget {
        est_work_units: n.saturating_mul(64),
        min_chunk: 4,
        max_chunk: 256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_declines_below_threshold_or_trivial_inputs() {
        let below = ParallelBudget {
            est_work_units: MIN_PARALLEL_WORK_UNITS - 1,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(below.decide(10_000, 8), None);

        let plenty = ParallelBudget {
            est_work_units: 1_000_000,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(plenty.decide(1, 8), None);
        assert_eq!(plenty.decide(0, 8), None);
        assert_eq!(plenty.decide(10_000, 1), None);
        assert_eq!(plenty.decide(10_000, 0), None);
    }

    #[test]
    fn decide_scales_workers_proportionally_and_caps() {
        let b100k = ParallelBudget {
            est_work_units: 100_000,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(
            b100k.decide(100_000, 8),
            Some(ParallelDecision {
                workers: 2,
                chunk_size: BATCH_ROWS,
            })
        );

        let b200k = ParallelBudget {
            est_work_units: 200_000,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(
            b200k.decide(100_000, 8),
            Some(ParallelDecision {
                workers: 4,
                chunk_size: BATCH_ROWS,
            })
        );

        // Capped at max_workers
        let b10m = ParallelBudget {
            est_work_units: 10_000_000,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(b10m.decide(100_000, 6).map(|d| d.workers), Some(6));

        // Capped at num_chunks (e.g. MS-BFS with 3 chunks of 64 lanes)
        let ms = ms_bfs_budget(192, 64, 500_000);
        assert_eq!(
            ms.decide(192, 8),
            Some(ParallelDecision {
                workers: 3,
                chunk_size: 64,
            })
        );

        // Single MS-BFS chunk declines to serial
        let ms_one = ms_bfs_budget(64, 64, 500_000);
        assert_eq!(ms_one.decide(64, 8), None);
    }

    #[test]
    fn decide_uses_fine_chunks_for_skewed_small_start_multi_hop() {
        let skewed = ParallelBudget {
            est_work_units: 2_000_000,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        let decision = skewed.decide(111, 8).expect("parallel decision");
        assert_eq!(decision.workers, 8);
        assert_eq!(decision.chunk_size, 4);
    }

    #[test]
    fn scaled_for_handles_zero_proportional_and_u64_max() {
        let base = ParallelBudget {
            est_work_units: 400_000,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(base.scaled_for(0, 1000).est_work_units, 0);
        assert_eq!(base.scaled_for(500, 0).est_work_units, 0);
        assert_eq!(base.scaled_for(250, 1000).est_work_units, 100_000);
        assert_eq!(base.scaled_for(1000, 1000).est_work_units, 400_000);

        // Overflow-safe scaling at u64::MAX
        let huge = ParallelBudget {
            est_work_units: u64::MAX,
            min_chunk: 4,
            max_chunk: BATCH_ROWS,
        };
        assert_eq!(huge.scaled_for(1, 2).est_work_units, u64::MAX / 2);
        assert_eq!(huge.scaled_for(100, 10).est_work_units, u64::MAX);
    }

    #[test]
    fn with_min_parallel_work_units_restores_on_panic() {
        assert_eq!(min_work_units(), MIN_PARALLEL_WORK_UNITS);
        let res = std::panic::catch_unwind(|| {
            with_min_parallel_work_units(1, || {
                assert_eq!(min_work_units(), 1);
                panic!("simulated unwind");
            });
        });
        assert!(res.is_err());
        assert_eq!(min_work_units(), MIN_PARALLEL_WORK_UNITS);
    }

    #[test]
    fn star_and_wcoj_budget_edge_cases() {
        // star_budget: 0 hubs -> 0 work; 0 arms clamped to 1; saturates cleanly
        assert_eq!(star_budget(0, 3).est_work_units, 0);
        assert_eq!(star_budget(100, 0).est_work_units, 100);
        assert_eq!(star_budget(usize::MAX, 4).est_work_units, u64::MAX);

        // wcoj_budget: 0 candidates or 0 deg -> 0 work; n_levels <= 1 still 1 step; saturates
        assert_eq!(wcoj_budget(0, 10, 3).est_work_units, 0);
        assert_eq!(wcoj_budget(100, 0, 3).est_work_units, 0);
        assert_eq!(wcoj_budget(100, 5, 1).est_work_units, 500);
        assert_eq!(wcoj_budget(100, 5, 3).est_work_units, 2_500);
        assert_eq!(wcoj_budget(100, u64::MAX, 4).est_work_units, u64::MAX);
    }

    #[test]
    fn zero_hop_union_and_gpm_budgets() {
        // Subquery zero-hop scales by 64 with fine chunks; plain scales by 1
        let sub = zero_hop_filter_budget(1_000, true);
        assert_eq!(sub.est_work_units, 64_000);
        assert_eq!(sub.min_chunk, 4);
        assert_eq!(sub.max_chunk, 256);
        assert!(sub.decide(1_000, 4).is_some());

        let plain = zero_hop_filter_budget(1_000, false);
        assert_eq!(plain.est_work_units, 1_000);
        assert_eq!(plain.decide(1_000, 4), None);

        // Union arms: 1 arm declines; small graph work declines; above threshold
        // scales to min(arms, max_workers)
        assert_eq!(union_arms_budget(1, 100_000).decide(1, 4), None);
        assert_eq!(union_arms_budget(3, 1_000).decide(3, 8), None);
        assert_eq!(
            union_arms_budget(3, 100_000).decide(3, 8),
            Some(ParallelDecision {
                workers: 3,
                chunk_size: 1,
            })
        );
        assert_eq!(
            union_arms_budget(6, 100_000).decide(6, 4),
            Some(ParallelDecision {
                workers: 4,
                chunk_size: 1,
            })
        );

        // GPM seed budget: 1,000 seeds -> 64k work -> parallel with fine chunks
        let gpm = gpm_seed_budget(1_000);
        assert_eq!(gpm.est_work_units, 64_000);
        assert_eq!(gpm.min_chunk, 4);
        assert!(gpm.decide(1_000, 4).is_some());
    }
}
