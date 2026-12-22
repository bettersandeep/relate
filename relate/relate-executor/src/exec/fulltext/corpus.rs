//! The per-statement fulltext corpus fallback memo (ADR-0778, ADR-0781):
//! serves committed reads from the graph-level cache
//! (`Graph::cached_fulltext_corpus`), and falls back to the bounded-recency
//! per-statement [`CorpusMemo`] when a view holds uncommitted scratch writes or
//! the graph cache declines an older snapshot. The corpus builder lives in the
//! sibling `corpus_build` module (ADR-0832).

use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::sync::Arc;

use super::corpus_build::{build_corpus, BuildWork};
use super::Analyzer;
use crate::exec::kernels::memo::MemoLedger;
use crate::fulltext_corpus::{Corpus, FulltextCorpusKey};
#[cfg(test)]
use crate::fulltext_corpus::{CorpusField, FieldStats, TermPostings};
use crate::graph::{CacheBuild, CacheServe};
use crate::metrics::MemoCounters;
use crate::overlay::ExecGraph;
use crate::recency::RecencySlots;
use crate::redo::IndexDetailSpec;

/// How many distinct `(index, analyzer)` corpora one fallback memo keeps
/// alive — the constant bound on retained *slot count* regardless of who
/// owns the memo. A SEARCH clause's source list is statement text (a COMBINE
/// alternating its sources hits every slot); the `db.index.fulltext.query*`
/// path evaluates `indexName` per input row, so an `UNWIND` over many
/// index names would otherwise retain one fully-tokenized corpus per name
/// touched — memory scaling with runtime data, never with the statement.
/// The slot count and the charged byte total bound the fallback memo together
/// ([`CorpusMemo`]): whichever the next insert would cross first stops
/// the growth.
const MEMO_CAPACITY: usize = 16;

/// One retained fallback corpus beside the bytes its insert charged — the
/// refund on eviction is exactly what the charge added, so the running total
/// cannot drift from the retained set.
struct CorpusSlot {
    key: FulltextCorpusKey,
    corpus: Arc<Corpus>,
    charged: u64,
}

/// The corpora a SEARCH clause or `db.index.fulltext.query*` call scans,
/// keyed by `(index detail, index analyzer)`.
///
/// For committed reads without uncommitted scratch writes, [`Self::corpus`]
/// consults the graph-level cross-statement cache
/// (`Graph::cached_fulltext_corpus`, ADR-0781), which is not governed by or
/// charged to the per-statement meters. When the graph cache declines — an
/// uncommitted write overlay, an older pinned snapshot, or an in-flight write
/// window — [`Self::corpus`] falls back to this per-statement bounded-recency
/// memo.
///
/// Retained fallback memory is bounded twice over: at most [`MEMO_CAPACITY`]
/// slots, and — the bound that holds in *bytes* — the charged total of every
/// retained fallback corpus stays under the kernel memos' own ceiling
/// (`MemoLive::table_ceiling`), settled through [`MemoLedger::settle`]
/// (ADR-0463, ADR-0654, ADR-0657).
pub(crate) struct CorpusMemo {
    state: RefCell<CorpusMemoState>,
}

/// The fallback memo's live state: the recency-ordered slots and the shared
/// two-meter books ([`MemoLedger`]), whose charged total is the retained
/// set's sum and whose live counter is the graph's own `memo_live` — the
/// same counter every kernel memo of the statement charges, so fallback
/// corpora join the joint per-statement bound from the first insert.
struct CorpusMemoState {
    slots: RecencySlots<CorpusSlot>,
    ledger: MemoLedger,
}

impl Drop for CorpusMemoState {
    /// The memo dies with its clause or call: any fallback retained bytes
    /// fold into PROFILE's memo group when an arm is armed (the kernel
    /// memo's own drop fold, `MemoState::drop`, ADR-0654 — otherwise
    /// nothing is read); the ledger then returns every corpus still
    /// retained to the query's shared counter as it drops.
    fn drop(&mut self) {
        crate::exec::record_memos(|| MemoCounters {
            bytes: self.ledger.charged(),
            ..MemoCounters::default()
        });
    }
}

impl CorpusMemo {
    /// An empty memo — the shared recency table at the slot-count cap,
    /// charging the graph's live counter on fallback inserts.
    pub(crate) fn new(graph: &ExecGraph<'_>) -> Self {
        Self {
            state: RefCell::new(CorpusMemoState {
                slots: RecencySlots::new(
                    NonZeroUsize::new(MEMO_CAPACITY).expect("a non-zero memo cap"),
                ),
                ledger: MemoLedger::new(graph.memo_live()),
            }),
        }
    }

    pub(super) fn corpus(
        &self,
        graph: &ExecGraph<'_>,
        detail: &IndexDetailSpec,
        index: Analyzer,
    ) -> relate_core::Result<Arc<Corpus>> {
        let key = FulltextCorpusKey::from_detail(detail, index);
        let (corpus, source) = self.resolve(graph, detail, index, key)?;
        // The one PROFILE fact (ADR-0897 §9, ADR-0930) of this resolve,
        // from the typed provenance the resolver returned.
        crate::exec::count_fulltext_scan(|| source.counters());
        Ok(corpus)
    }

    fn resolve(
        &self,
        graph: &ExecGraph<'_>,
        detail: &IndexDetailSpec,
        index: Analyzer,
        key: FulltextCorpusKey,
    ) -> relate_core::Result<(Arc<Corpus>, CorpusSource)> {
        if graph.has_no_pending_writes() {
            if let Some((corpus, served)) =
                graph
                    .base()
                    .cached_fulltext_corpus(&key, graph.snapshot_ts(), || {
                        build_corpus(graph, detail, index)
                    })?
            {
                return Ok((corpus, CorpusSource::of_cache(served)));
            }
        }
        self.statement_corpus(graph, detail, index, key)
    }

    fn statement_corpus(
        &self,
        graph: &ExecGraph<'_>,
        detail: &IndexDetailSpec,
        index: Analyzer,
        key: FulltextCorpusKey,
    ) -> relate_core::Result<(Arc<Corpus>, CorpusSource)> {
        let mut state = self.state.borrow_mut();
        // The one recency policy (the shared `RecencySlots`): a hit
        // refreshes its slot to the back.
        if let Some(slot) = state.slots.hit(|slot| slot.key == key) {
            return Ok((Arc::clone(&slot.corpus), CorpusSource::Warm));
        }
        // The kernel memo's own freeze gate
        // (`exec::kernels::memo::Memo::remember`): the scan's corpus is
        // built either way (the query needs it), but only a kept slot
        // pays the estimate and the settle — a frozen or at-ceiling
        // memo's misses cost a build and nothing more, so the corpus
        // rides back uncached and unmeasured; a kept slot settles both
        // meters by the one comparison — the new corpus against the
        // evicted refund.
        let (corpus, work) = build_corpus(graph, detail, index)?;
        let corpus = Arc::new(corpus);
        if !state
            .ledger
            .admits(state.ledger.charged(), state.ledger.table_ceiling())
        {
            return Ok((corpus, CorpusSource::Statement(work)));
        }
        let bytes = corpus.heap_bytes() as u64;
        let refund = state
            .slots
            .insert(CorpusSlot {
                key,
                corpus: Arc::clone(&corpus),
                charged: bytes,
            })
            .map_or(0, |evicted| evicted.charged);
        // The one settle (`MemoLedger::settle`): both meters move by the
        // net of the new corpus over the evicted refund.
        state.ledger.settle(graph, bytes, refund);
        Ok((corpus, CorpusSource::Statement(work)))
    }
}

/// How one corpus resolve was served: from a cache or memo (`Warm`), or by
/// a build — in the shared graph cache from an empty slot (`Cold`), in it
/// after a write outdated the slot (`Rebuilt`), or by the statement
/// itself (`Statement`) — the provenance PROFILE counts (ADR-0897 §9,
/// ADR-0930). A build carries the work it did.
#[derive(Clone, Copy)]
enum CorpusSource {
    Warm,
    Cold(BuildWork),
    Rebuilt(BuildWork),
    Statement(BuildWork),
}

impl CorpusSource {
    /// The provenance of a graph-cache answer.
    fn of_cache(served: CacheServe<BuildWork>) -> Self {
        match served {
            CacheServe::Hit => Self::Warm,
            CacheServe::Built(CacheBuild::Cold, work) => Self::Cold(work),
            CacheServe::Built(CacheBuild::Rebuild, work) => Self::Rebuilt(work),
        }
    }

    /// The one-resolve delta this provenance adds to the PROFILE group.
    fn counters(self) -> crate::metrics::FulltextScanCounters {
        use crate::metrics::FulltextScanCounters as C;
        match self {
            Self::Warm => C {
                corpus_warm: 1,
                ..C::default()
            },
            Self::Cold(work) => work.fold_into(C {
                corpus_cold: 1,
                ..C::default()
            }),
            Self::Rebuilt(work) => work.fold_into(C {
                corpus_rebuilt: 1,
                ..C::default()
            }),
            Self::Statement(work) => work.fold_into(C {
                corpus_statement_built: 1,
                ..C::default()
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// One named source's index detail, the tests' own shape.
    fn detail(property: &str) -> IndexDetailSpec {
        IndexDetailSpec {
            kind: crate::redo::IndexKindSpec::Fulltext,
            relationship: false,
            labels: vec!["Doc".to_string()],
            properties: vec![property.to_string()],
            with_properties: Vec::new(),
        }
    }

    /// A behind-head snapshot so the graph cache declines and `memo.corpus`
    /// exercises the per-statement fallback slot table and books directly.
    fn with_fallback_memo(check: impl FnOnce(&ExecGraph<'_>, &CorpusMemo)) {
        let g = crate::graph::Graph::default();
        g.set_commit_ts(1);
        let graph = ExecGraph::read_at(&g, 0);
        let memo = CorpusMemo::new(&graph);
        check(&graph, &memo);
    }

    /// The charged sum over exactly the retained slots' own charges.
    fn retained_sum(memo: &CorpusMemo) -> u64 {
        memo.state
            .borrow()
            .slots
            .iter()
            .map(|slot| slot.charged)
            .sum()
    }

    /// ADR-0930: each provenance adds exactly its own counter plus the
    /// build's work, and a warm serve adds no build work.
    #[test]
    fn each_corpus_provenance_counts_its_own_outcome() {
        use crate::metrics::FulltextScanCounters as C;
        let work = BuildWork {
            documents: 7,
            enumerate_ns: 1,
            read_tokenize_ns: 2,
            assemble_ns: 3,
        };
        let built = |counts: C| C {
            corpus_documents: 7,
            build_enumerate_ns: 1,
            build_read_tokenize_ns: 2,
            build_assemble_ns: 3,
            ..counts
        };
        assert_eq!(
            CorpusSource::Warm.counters(),
            C {
                corpus_warm: 1,
                ..C::default()
            }
        );
        assert_eq!(
            CorpusSource::Cold(work).counters(),
            built(C {
                corpus_cold: 1,
                ..C::default()
            })
        );
        assert_eq!(
            CorpusSource::Rebuilt(work).counters(),
            built(C {
                corpus_rebuilt: 1,
                ..C::default()
            })
        );
        assert_eq!(
            CorpusSource::Statement(work).counters(),
            built(C {
                corpus_statement_built: 1,
                ..C::default()
            })
        );
    }

    /// ADR-0930: a disarmed resolve records nothing — the counting entry
    /// never evaluates the provenance's counters.
    #[test]
    fn a_disarmed_resolve_records_no_corpus_facts() {
        crate::exec::disarm_store_profiling();
        let before = crate::exec::fulltext_scan_counters();
        with_fallback_memo(|graph, memo| {
            memo.corpus(graph, &detail("a"), Analyzer::Standard)
                .unwrap();
        });
        assert_eq!(crate::exec::fulltext_scan_counters(), before);
        crate::exec::arm_store_profiling();
    }

    #[test]
    fn committed_head_reads_share_one_graph_corpus_across_statements_without_charging_memo() {
        let g = crate::graph::Graph::default();
        let g1 = ExecGraph::read(&g);
        let g2 = ExecGraph::read(&g);
        let prior = crate::exec::arm_store_profiling();
        let before = crate::exec::memo_counters();
        let m1 = CorpusMemo::new(&g1);
        let m2 = CorpusMemo::new(&g2);
        let first = m1.corpus(&g1, &detail("a"), Analyzer::Standard).unwrap();
        let second = m2.corpus(&g2, &detail("a"), Analyzer::Standard).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(live_slots(&m1), 0);
        assert_eq!(live_slots(&m2), 0);
        assert_eq!(charged_bytes(&m1), 0);
        assert_eq!(charged_bytes(&m2), 0);
        assert_eq!(g1.memo_live().live_bytes(), 0);
        assert_eq!(g2.memo_live().live_bytes(), 0);
        drop(m1);
        drop(m2);
        let after = crate::exec::memo_counters();
        crate::exec::restore_store_profiling(prior);
        assert_eq!(after.since(before).bytes, 0);
    }

    #[test]
    fn the_same_index_and_analyzer_share_one_corpus() {
        with_fallback_memo(|graph, memo| {
            let first = memo
                .corpus(graph, &detail("a"), Analyzer::Standard)
                .unwrap();
            assert!(Arc::ptr_eq(
                &first,
                &memo
                    .corpus(graph, &detail("a"), Analyzer::Standard)
                    .unwrap()
            ));
        });
    }

    #[test]
    fn a_different_analyzer_or_index_is_its_own_corpus() {
        with_fallback_memo(|graph, memo| {
            let first = memo
                .corpus(graph, &detail("a"), Analyzer::Standard)
                .unwrap();
            // A different analyzer tokenizes differently and a different
            // index holds different documents: each is kept alive for the
            // statement's lifetime — a COMBINE alternating sources hits
            // both slots instead of thrashing one.
            let folding = memo
                .corpus(graph, &detail("a"), Analyzer::StandardFolding)
                .unwrap();
            assert!(!Arc::ptr_eq(&first, &folding));
            let other = memo
                .corpus(graph, &detail("b"), Analyzer::Standard)
                .unwrap();
            assert!(!Arc::ptr_eq(&folding, &other));
            assert!(Arc::ptr_eq(
                &other,
                &memo
                    .corpus(graph, &detail("b"), Analyzer::Standard)
                    .unwrap()
            ));
            // Re-scanning the first index after the others hits its slot
            // (the old one-slot memo would have rebuilt it).
            assert!(Arc::ptr_eq(
                &first,
                &memo
                    .corpus(graph, &detail("a"), Analyzer::Standard)
                    .unwrap()
            ));
        });
    }

    /// The capacity bound and the recency policy: fill the table to the
    /// cap, re-use the first-built corpus (its slot refreshes to the back),
    /// then overflow — the eviction victim is the least-recently-USED slot
    /// (a-folding, untouched since built), not the oldest-built, so
    /// retained memory is the cap AND the still-in-use corpora stay
    /// resident.
    #[test]
    fn the_overflow_evicts_the_least_recently_used_slot() {
        with_fallback_memo(|graph, memo| {
            let first = memo
                .corpus(graph, &detail("a"), Analyzer::Standard)
                .unwrap();
            let folding = memo
                .corpus(graph, &detail("a"), Analyzer::StandardFolding)
                .unwrap();
            memo.corpus(graph, &detail("b"), Analyzer::Standard)
                .unwrap();
            for slot in 0..MEMO_CAPACITY - live_slots(memo) {
                memo.corpus(graph, &detail(&format!("n{slot}")), Analyzer::Standard)
                    .unwrap();
            }
            assert_eq!(live_slots(memo), MEMO_CAPACITY);
            // a-std was touched last of the original three, so its slot is
            // the freshest — the overflow evicts a-folding.
            let refreshed = memo
                .corpus(graph, &detail("a"), Analyzer::Standard)
                .unwrap();
            assert!(Arc::ptr_eq(&first, &refreshed));
            memo.corpus(graph, &detail("one-too-many"), Analyzer::Standard)
                .unwrap();
            assert_eq!(live_slots(memo), MEMO_CAPACITY);
            assert!(Arc::ptr_eq(
                &first,
                &memo
                    .corpus(graph, &detail("a"), Analyzer::Standard)
                    .unwrap()
            ));
            // The untouched a-folding is gone — its next scan rebuilds.
            assert!(!Arc::ptr_eq(
                &folding,
                &memo
                    .corpus(graph, &detail("a"), Analyzer::StandardFolding)
                    .unwrap()
            ));
        });
    }

    /// The one overflow fixture: build `MEMO_CAPACITY + 2` distinct corpora
    /// so the table fills to the cap and evicts twice. The byte-counter pins
    /// share this fill and state only the meter each one reads.
    fn overflowed(graph: &ExecGraph<'_>, memo: &CorpusMemo) {
        for slot in 0..MEMO_CAPACITY + 2 {
            memo.corpus(graph, &detail(&format!("n{slot}")), Analyzer::Standard)
                .unwrap();
        }
    }

    /// The byte bound: the charged total equals the sum over exactly the
    /// retained slots' own estimates — each overflow's eviction refunds the
    /// evicted slot's charge, so the total never sums everything ever
    /// built.
    #[test]
    fn the_charged_total_is_the_retained_slots_sum() {
        with_fallback_memo(|graph, memo| {
            overflowed(graph, memo);
            assert_eq!(charged_bytes(memo), retained_sum(memo));
            assert!(retained_sum(memo) > 0);
            assert_eq!(live_slots(memo), MEMO_CAPACITY);
        });
    }

    /// The shared live counter (ADR-0657): every retained corpus charges
    /// there too and an eviction releases at once, so the query-wide figure
    /// is the same retained sum — never everything ever built, and visible
    /// to the joint bound the kernel memos charge against.
    #[test]
    fn the_shared_live_counter_tracks_the_retained_sum() {
        with_fallback_memo(|graph, memo| {
            overflowed(graph, memo);
            assert_eq!(graph.memo_live().live_bytes(), retained_sum(memo));
        });
    }

    /// The retained estimate covers every retained text — the postings'
    /// term keys and the property name's payload — not just the
    /// containers' slots: the same corpus with empty strings estimates
    /// exactly the texts' bytes less.
    #[test]
    fn the_retained_estimate_counts_every_retained_text() {
        let corpus = |property: &str, token: &str| {
            let mut tp = TermPostings::default();
            tp.push_doc(0, [0]);
            Corpus::new(
                vec![1],
                vec![CorpusField::new(
                    Arc::from(property),
                    FieldStats {
                        docs: 1,
                        total_len: 1,
                        lengths: vec![1],
                        element_starts: Vec::new(),
                        postings: HashMap::from([(token.to_string(), tp)]),
                    },
                )],
            )
        };
        // The token is retained twice: in the dictionary and in the (charged-up-front)
        // prefix directory.
        let texts = 2 * "lampa".len() + "name".len();
        assert_eq!(
            corpus("name", "lampa").heap_bytes() - corpus("", "").heap_bytes(),
            texts
        );
    }

    /// The live slot count, read through the private state for the
    /// capacity pins.
    fn live_slots(memo: &CorpusMemo) -> usize {
        memo.state.borrow().slots.len()
    }

    /// The prefix directory is charged with the corpus, before it is built
    /// and by exactly what the build allocates: the figure an insert
    /// charges neither moves when the lazy directory initialises nor misses
    /// the directory's retained bytes.
    #[test]
    fn the_lazy_prefix_directory_is_charged_with_the_corpus() {
        let build = |terms: &[&str]| {
            let postings = terms
                .iter()
                .map(|term| {
                    let mut tp = TermPostings::default();
                    tp.push_doc(0, [0]);
                    ((*term).to_string(), tp)
                })
                .collect();
            Corpus::new(
                vec![1],
                vec![CorpusField::new(
                    Arc::from("name"),
                    FieldStats {
                        docs: 1,
                        total_len: 1,
                        lengths: vec![1],
                        element_starts: Vec::new(),
                        postings,
                    },
                )],
            )
        };
        let corpus = build(&["lampa", "lampb", "lampc", "other"]);
        let field = &corpus.fields[0];
        let charged = corpus.heap_bytes();
        let without_directory = corpus.docs.capacity() * 8
            + std::mem::size_of::<CorpusField>() * corpus.fields.capacity()
            + field.property.len()
            + field.stats.heap_bytes();
        assert!(!field.directory_built());
        assert!(
            charged > without_directory,
            "an unbuilt directory is charged"
        );
        assert_eq!(field.prefix_postings("lamp").count(), 3);
        assert!(field.directory_built());
        // What the build retains is inside the figure charged before it.
        let built = field.built_directory_bytes().unwrap();
        assert_eq!(charged - without_directory, built);
        assert_eq!(corpus.heap_bytes(), charged);
    }

    /// The running charged-bytes total, read through the private state
    /// for the byte-bound pins.
    fn charged_bytes(memo: &CorpusMemo) -> u64 {
        memo.state.borrow().ledger.charged()
    }

    /// The fallback memo's retained bytes fold into PROFILE's memo group at
    /// the memo's drop (the kernel memo's own drop fold, ADR-0654): the
    /// thread's group is a never-reset accumulator, so the pin reads it
    /// as a delta — the snapshot pattern every canonical reader uses —
    /// and the arm restores what it was (a pre-armed test thread stays
    /// armed, LABS-805).
    #[test]
    fn the_retained_bytes_fold_into_the_profile_memo_group() {
        let g = crate::graph::Graph::default();
        g.set_commit_ts(1);
        let graph = ExecGraph::read_at(&g, 0);
        let prior = crate::exec::arm_store_profiling();
        let before = crate::exec::memo_counters();
        let memo = CorpusMemo::new(&graph);
        memo.corpus(&graph, &detail("a"), Analyzer::Standard)
            .unwrap();
        memo.corpus(&graph, &detail("b"), Analyzer::Standard)
            .unwrap();
        let expected = charged_bytes(&memo);
        drop(memo);
        let after = crate::exec::memo_counters();
        crate::exec::restore_store_profiling(prior);
        assert!(expected > 0);
        assert_eq!(after.since(before).bytes, expected);
    }
}
