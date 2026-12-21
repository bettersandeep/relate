//! The nearest candidate source (REL8-3564, the ADR-0853 funnel shape): for a
//! bare node scan under an `ORDER BY point.distance(n.key, origin) [, …]
//! LIMIT k` window, one batched distance pass over the scan's own candidates
//! narrows the stream to the nodes that can still enter the window. The
//! window, its keys and its projection run unchanged over the narrowed
//! stream, so the answer — ids, distances, ties — is the scan's answer by
//! construction.
//!
//! The pass reads each candidate's point once, computes the one distance
//! core the `point.distance` builtin rides ([`distance_between`]), and folds
//! `(distance, id)` into a bounded per-worker heap (`skip + limit` entries,
//! charged per worker, ADR-0555/0463) on the canonical morsel pool
//! ([`run_chunks_parallel`], ADR-0791); the coordinator merges the heaps.
//!
//! Exactness: the survivors are every node whose distance is `<=` the
//! `keep`-th smallest distance `c`. Nodes tied with `c` that a heap dropped
//! are recovered by a second pass; a tie set above [`MAX_TIES`], a null or
//! NaN distance that could matter, a point that raises, or an origin that is
//! not a point decline to the unchanged scan. Survivors keep the scan's
//! arrival order, so a key with no tiebreak orders ties as the scan does.

use std::collections::BinaryHeap;
use std::num::NonZeroUsize;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, PointValue, Result, Value};
use relate_names::{NamedToken, PropKeyId};

use super::order_basis::OrderBasis;
use super::parallel::{run_chunks_parallel, ChunkSource};
use super::parallel_budget::nearest_scan_budget;
use crate::ctx::{empty_row, ExecCtx};
use crate::eval::bytecode::BATCH_ROWS;
use crate::overlay::ExecGraph;
use crate::spatial::distance_between;

/// Window sizes above this decline: the per-worker heap is `keep` entries.
const MAX_KEEP: usize = 16_384;

/// The most tied survivors the recovery pass retains; more declines.
const MAX_TIES: usize = 1 << 16;

#[cfg(feature = "test-hooks")]
static NEAREST_SERVES: crate::graph::build_counter::SharedCounter =
    crate::graph::build_counter::SharedCounter::new();

/// Take the number of scans the nearest candidate source narrowed for the
/// key property `key`, resetting it — the test seam behind the off-by-default
/// `test-hooks` feature.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_nearest_serves(key: &str) -> u64 {
    NEAREST_SERVES.take(key)
}

#[cfg(feature = "test-hooks")]
fn note_serve(key: &str) {
    NEAREST_SERVES.bump(key);
}

#[cfg(not(feature = "test-hooks"))]
fn note_serve(_key: &str) {}

#[cfg(feature = "test-hooks")]
static NEAREST_POOL_PASSES: crate::graph::build_counter::SharedCounter =
    crate::graph::build_counter::SharedCounter::new();

/// Take the number of distance passes over the key property `key` that ran
/// on the morsel pool, resetting it — the test seam behind the
/// off-by-default `test-hooks` feature.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_nearest_pool_passes(key: &str) -> u64 {
    NEAREST_POOL_PASSES.take(key)
}

#[cfg(feature = "test-hooks")]
fn note_pool_pass(key: &str) {
    NEAREST_POOL_PASSES.bump(key);
}

#[cfg(not(feature = "test-hooks"))]
fn note_pool_pass(_key: &str) {}

/// One worker's fold: the `keep` smallest `(distance bits, id)` pairs, the
/// smallest distance it had to drop, and the facts that make it decline.
struct Fold {
    keep: usize,
    heap: BinaryHeap<(u64, NodeId)>,
    /// The smallest distance (bits) a full heap turned away; `u64::MAX` when
    /// nothing was dropped.
    dropped_min: u64,
    non_null: u64,
    /// A distance that is not a plain non-negative number, or a point whose
    /// distance raised: the answer is left to the scan.
    unusable: bool,
}

impl Fold {
    fn new(keep: usize) -> Self {
        Self {
            keep,
            heap: BinaryHeap::with_capacity(keep),
            dropped_min: u64::MAX,
            non_null: 0,
            unusable: false,
        }
    }

    fn offer(&mut self, bits: u64, id: NodeId) {
        if self.heap.len() < self.keep {
            self.heap.push((bits, id));
            return;
        }
        let mut worst = self.heap.peek_mut().expect("a full heap");
        let turned_away = if (bits, id) < *worst {
            std::mem::replace(&mut *worst, (bits, id)).0
        } else {
            bits
        };
        self.dropped_min = self.dropped_min.min(turned_away);
    }

    fn merge(&mut self, other: Fold) {
        self.dropped_min = self.dropped_min.min(other.dropped_min);
        self.non_null += other.non_null;
        self.unusable |= other.unusable;
        for (bits, id) in other.heap {
            self.offer(bits, id);
        }
    }

    /// The `keep`-th smallest distance, once `keep` distances are held.
    fn cutoff(&self) -> Option<u64> {
        (self.heap.len() == self.keep).then(|| self.heap.peek().map(|worst| worst.0))?
    }
}

/// One node's distance as the pass reads it.
enum Distance {
    /// `point.distance` answers null: no point, or a different CRS family.
    Null,
    /// A non-negative distance's bits, which order as the numbers do.
    Bits(u64),
    /// A negative or NaN distance, or one that raised: left to the scan.
    Unusable,
}

fn distance_of(value: Option<&Value>, origin: &PointValue) -> Distance {
    let Some(Value::Point(point)) = value else {
        return Distance::Null;
    };
    match distance_between(point, origin) {
        // `d + 0.0` turns a negative zero into the zero the bit order ranks first.
        Ok(Some(d)) if d >= 0.0 => Distance::Bits((d + 0.0).to_bits()),
        Ok(None) => Distance::Null,
        Ok(Some(_)) | Err(_) => Distance::Unusable,
    }
}

/// Read the points of `chunk` and call `visit(id, bits)` for each non-null
/// distance; an unusable distance sets `unusable` and stops the chunk.
fn for_each_distance(
    graph: &ExecGraph<'_>,
    chunk: &[NodeId],
    key: &NamedToken<PropKeyId>,
    origin: &PointValue,
    scratch: &mut Vec<Option<Value>>,
    unusable: &mut bool,
    mut visit: impl FnMut(NodeId, u64),
) -> Result<()> {
    graph.cancel_ticks_n(chunk.len())?;
    scratch.clear();
    scratch.resize(chunk.len(), None);
    graph.node_prop_batch(chunk, key, scratch);
    for (&id, value) in chunk.iter().zip(scratch.iter()) {
        match distance_of(value.as_ref(), origin) {
            Distance::Null => {}
            Distance::Bits(bits) => visit(id, bits),
            Distance::Unusable => {
                *unusable = true;
                return Ok(());
            }
        }
    }
    Ok(())
}

/// The bytes one worker's fold and read buffer hold.
fn worker_bytes(keep: usize) -> u64 {
    let heap = crate::workspace::buffer_bytes_saturating(
        keep,
        std::mem::size_of::<(u64, NodeId)>() as u64,
    );
    heap.saturating_add(crate::workspace::value_buffer_bytes(BATCH_ROWS))
        .max(relate_core::tokens::CHARGE_QUANTUM_BYTES)
}

/// Pass one: the folded `keep` nearest of `ids`.
fn nearest_fold(
    ctx: ExecCtx<'_>,
    ids: &[NodeId],
    key: &NamedToken<PropKeyId>,
    origin: &PointValue,
    keep: usize,
) -> Result<Option<Fold>> {
    let (budget, per_worker) = nearest_scan_budget(ids.len(), worker_bytes(keep));
    let fold_chunk = |graph: &ExecGraph<'_>,
                      chunk: &[NodeId],
                      fold: &mut Fold,
                      scratch: &mut Vec<Option<Value>>|
     -> Result<()> {
        let mut unusable = false;
        let mut non_null = 0u64;
        let mut hits = Vec::new();
        for_each_distance(
            graph,
            chunk,
            key,
            origin,
            scratch,
            &mut unusable,
            |id, bits| {
                hits.push((bits, id));
            },
        )?;
        for (bits, id) in hits {
            non_null += 1;
            fold.offer(bits, id);
        }
        fold.non_null += non_null;
        fold.unusable |= unusable;
        Ok(())
    };
    let merged = run_chunks_parallel(
        ctx,
        ids,
        budget,
        per_worker,
        Fold::new(keep),
        |worker_ctx, source: &ChunkSource<'_, NodeId>| {
            let _charge = WorkspaceCharge::retain_with(|| per_worker)?;
            let mut fold = Fold::new(keep);
            let mut scratch = Vec::with_capacity(BATCH_ROWS);
            source.for_each_chunk(worker_ctx.graph, |chunk| {
                fold_chunk(worker_ctx.graph, chunk, &mut fold, &mut scratch)
            })?;
            Ok(fold)
        },
        |acc, fold| {
            acc.merge(fold);
            Ok(())
        },
    )?;
    if let Some(fold) = merged {
        note_pool_pass(&key.0.to_string());
        return Ok(Some(fold));
    }
    // A pool too tight for the pass's own state leaves the answer to the scan.
    let Some(_charge) = WorkspaceCharge::try_retain_with(|| per_worker) else {
        return Ok(None);
    };
    let mut fold = Fold::new(keep);
    let mut scratch = Vec::with_capacity(BATCH_ROWS);
    for chunk in ids.chunks(BATCH_ROWS) {
        fold_chunk(ctx.graph, chunk, &mut fold, &mut scratch)?;
    }
    Ok(Some(fold))
}

/// Pass two: every id of `ids` at distance `<= cutoff`, `None` past
/// [`MAX_TIES`].
fn tied_survivors(
    ctx: ExecCtx<'_>,
    ids: &[NodeId],
    key: &NamedToken<PropKeyId>,
    origin: &PointValue,
    cutoff: u64,
) -> Result<Option<Vec<NodeId>>> {
    /// The survivors so far, and whether they outgrew [`MAX_TIES`].
    #[derive(Default)]
    struct Ties {
        ids: Vec<NodeId>,
        over: bool,
    }
    impl Ties {
        fn absorb(&mut self, mut ids: Vec<NodeId>) {
            if self.ids.len() + ids.len() > MAX_TIES {
                self.over = true;
            } else {
                self.ids.append(&mut ids);
            }
        }
    }
    let per_worker = worker_bytes(MAX_TIES / 8);
    let (budget, per_worker) = nearest_scan_budget(ids.len(), per_worker);
    let collect_chunk = |graph: &ExecGraph<'_>,
                         chunk: &[NodeId],
                         ties: &mut Ties,
                         scratch: &mut Vec<Option<Value>>|
     -> Result<()> {
        let mut unusable = false;
        let mut found = Vec::new();
        for_each_distance(
            graph,
            chunk,
            key,
            origin,
            scratch,
            &mut unusable,
            |id, bits| {
                if bits <= cutoff {
                    found.push(id);
                }
            },
        )?;
        // The first pass saw every distance and found none unusable.
        debug_assert!(!unusable);
        ties.absorb(found);
        Ok(())
    };
    let merged = run_chunks_parallel(
        ctx,
        ids,
        budget,
        per_worker,
        Ties::default(),
        |worker_ctx, source: &ChunkSource<'_, NodeId>| {
            let _charge = WorkspaceCharge::retain_with(|| per_worker)?;
            let mut ties = Ties::default();
            let mut scratch = Vec::with_capacity(BATCH_ROWS);
            source.for_each_chunk(worker_ctx.graph, |chunk| {
                collect_chunk(worker_ctx.graph, chunk, &mut ties, &mut scratch)
            })?;
            Ok(ties)
        },
        |acc, ties| {
            acc.over |= ties.over;
            acc.absorb(ties.ids);
            Ok(())
        },
    )?;
    let ties = match merged {
        Some(ties) => ties,
        None => {
            let Some(_charge) = WorkspaceCharge::try_retain_with(|| per_worker) else {
                return Ok(None);
            };
            let mut ties = Ties::default();
            let mut scratch = Vec::with_capacity(BATCH_ROWS);
            for chunk in ids.chunks(BATCH_ROWS) {
                collect_chunk(ctx.graph, chunk, &mut ties, &mut scratch)?;
            }
            ties
        }
    };
    Ok((!ties.over).then_some(ties.ids))
}

/// Narrow `ids` (the scan's candidates, in arrival order) to the nodes that
/// can enter `basis`' window, or return them unchanged when the basis is not
/// a nearest basis or any exactness condition fails.
pub(crate) fn narrow(
    graph: &ExecGraph<'_>,
    params: &std::collections::BTreeMap<String, Value>,
    basis: &OrderBasis,
    ids: Vec<NodeId>,
) -> Result<Vec<NodeId>> {
    let OrderBasis::Nearest {
        key,
        origin,
        keep: Some(keep),
        ..
    } = basis
    else {
        return Ok(ids);
    };
    let keep: NonZeroUsize = *keep;
    if keep.get() > MAX_KEEP || ids.len() <= keep.get() {
        return Ok(ids);
    }
    let Some(Value::Point(origin)) = crate::eval::eval_bound(origin, graph, empty_row(), params)
    else {
        return Ok(ids);
    };
    let ctx = ExecCtx::new(graph, params);
    let Some(fold) = nearest_fold(ctx, &ids, key, &origin, keep.get())? else {
        return Ok(ids);
    };
    // The pass read every candidate's point: PROFILE counts those reads
    // beside the funnel's own listing of the same nodes.
    crate::ctx::count_node_reads(ids.len() as u64);
    let Some(cutoff) = fold.cutoff() else {
        return Ok(ids);
    };
    if fold.unusable || fold.non_null < keep.get() as u64 {
        return Ok(ids);
    }
    let mut survivors: Vec<NodeId> = if fold.dropped_min == cutoff {
        crate::ctx::count_node_reads(ids.len() as u64);
        match tied_survivors(ctx, &ids, key, &origin, cutoff)? {
            Some(tied) => tied,
            None => return Ok(ids),
        }
    } else {
        fold.heap.into_iter().map(|(_, id)| id).collect()
    };
    survivors.sort_unstable();
    note_serve(&key.0.to_string());
    // The scan's arrival order, so equal keys tie-break as the scan does.
    Ok(ids
        .into_iter()
        .filter(|id| survivors.binary_search(id).is_ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold_of(keep: usize, offers: &[(f64, NodeId)]) -> Fold {
        let mut fold = Fold::new(keep);
        for &(d, id) in offers {
            fold.offer(d.to_bits(), id);
        }
        fold
    }

    #[test]
    fn a_full_heap_reports_its_cutoff_and_what_it_turned_away() {
        let fold = fold_of(2, &[(3.0, 1), (1.0, 2), (2.0, 3), (5.0, 4)]);
        assert_eq!(fold.cutoff(), Some(2.0f64.to_bits()));
        // 3.0 was evicted and 5.0 never entered: the smaller is reported.
        assert_eq!(fold.dropped_min, 3.0f64.to_bits());
    }

    #[test]
    fn a_tie_at_the_cutoff_that_lost_on_id_is_reported() {
        let fold = fold_of(2, &[(1.0, 5), (2.0, 6), (2.0, 7)]);
        assert_eq!(fold.cutoff(), Some(2.0f64.to_bits()));
        assert_eq!(fold.dropped_min, fold.cutoff().unwrap());
    }

    #[test]
    fn merging_keeps_the_best_keep_and_the_smallest_dropped() {
        let mut a = fold_of(3, &[(1.0, 1), (4.0, 2), (6.0, 3)]);
        let b = fold_of(3, &[(2.0, 4), (3.0, 5), (9.0, 6), (9.5, 7)]);
        a.merge(b);
        let mut kept: Vec<_> = a
            .heap
            .iter()
            .map(|&(bits, id)| (f64::from_bits(bits), id))
            .collect();
        kept.sort_by(|x, y| x.partial_cmp(y).unwrap());
        assert_eq!(kept, vec![(1.0, 1), (2.0, 4), (3.0, 5)]);
        assert_eq!(a.dropped_min, 4.0f64.to_bits());
        assert_eq!(a.non_null, 0, "the offers, not the folds, count non-nulls");
    }

    #[test]
    fn a_heap_below_its_keep_has_no_cutoff() {
        assert_eq!(fold_of(3, &[(1.0, 1)]).cutoff(), None);
    }

    /// Per-point cost of the pass's kernel stages, release only:
    /// `cargo test -p relate-executor --release --lib nearest_kernel_cost -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "microbench: run in release on a quiet box"]
    fn nearest_kernel_cost() {
        use relate_test_support::rng::Rng;
        const N: usize = 2_000_000;
        let mut rng = Rng(0x3564);
        let cart: Vec<PointValue> = (0..N)
            .map(|_| PointValue {
                srid: 7203,
                x: rng.unit() * 1e6,
                y: rng.unit() * 1e6,
                z: None,
            })
            .collect();
        let geo: Vec<PointValue> = (0..N)
            .map(|_| PointValue {
                srid: 4326,
                x: -2.5 + rng.unit() * 4.3,
                y: 50.5 + rng.unit() * 2.5,
                z: None,
            })
            .collect();
        let cart_origin = PointValue {
            srid: 7203,
            x: 5e5,
            y: 5e5,
            z: None,
        };
        let geo_origin = PointValue {
            srid: 4326,
            x: -0.1,
            y: 51.5,
            z: None,
        };
        let ns = |label: &str, f: &mut dyn FnMut() -> u64| {
            let mut best = f64::MAX;
            for _ in 0..5 {
                let t = std::time::Instant::now();
                std::hint::black_box(f());
                best = best.min(t.elapsed().as_secs_f64() * 1e9 / N as f64);
            }
            println!("{label:<34} {best:>7.2} ns/point (best of 5)");
        };
        ns("cartesian distance_between", &mut || {
            cart.iter()
                .map(|p| {
                    distance_between(p, &cart_origin)
                        .unwrap()
                        .unwrap()
                        .to_bits()
                })
                .fold(0, |a, b| a ^ b)
        });
        ns("geographic distance_between", &mut || {
            geo.iter()
                .map(|p| distance_between(p, &geo_origin).unwrap().unwrap().to_bits())
                .fold(0, |a, b| a ^ b)
        });
        for keep in [10usize, 1000] {
            ns(&format!("cartesian + heap offer keep={keep}"), &mut || {
                let mut fold = Fold::new(keep);
                for (i, p) in cart.iter().enumerate() {
                    let d = distance_between(p, &cart_origin).unwrap().unwrap();
                    fold.offer(d.to_bits(), i as NodeId);
                }
                fold.cutoff().unwrap_or(0)
            });
        }
        let values: Vec<Option<Value>> =
            cart.iter().map(|p| Some(Value::point(p.clone()))).collect();
        ns("distance_of over Option<Value>", &mut || {
            values
                .iter()
                .map(|v| match distance_of(v.as_ref(), &cart_origin) {
                    Distance::Bits(b) => b,
                    _ => 0,
                })
                .fold(0, |a, b| a ^ b)
        });
    }

    #[test]
    fn non_negative_distance_bits_order_as_the_numbers_do() {
        let ds = [0.0, 1e-300, 0.5, 1.0, 1e300, f64::INFINITY];
        assert!(ds.windows(2).all(|w| w[0].to_bits() < w[1].to_bits()));
    }
}
