//! The fulltext corpus builder (ADR-0778, ADR-0781, ADR-0832): enumerates an
//! index's population, tokenizes each document's indexed fields into the
//! shared [`Corpus`] layout (`crate::fulltext_corpus`), and — when the
//! pool's budget admits it — builds in fixed-size chunks on the canonical
//! scoped worker pool (`exec::parallel::run_chunks_parallel`, ADR-0791), the
//! vector companion's chunked-build pattern (ADR-0424). The per-statement
//! fallback memo lives in the sibling `corpus` module.

use std::sync::Arc;

use relate_core::{PropertyMap, Value};

use super::analyzer::{position_of, FieldTokens};
use super::Analyzer;
use crate::exec::candidates::{index_population, node_population_ids};
use crate::exec::parallel::{run_chunks_parallel, ChunkSource};
use crate::exec::parallel_budget::corpus_build_budget;
use crate::fulltext_corpus::{Corpus, CorpusField, FieldStats};
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;

/// Documents per parallel-build chunk (the vector companion's
/// `BUILD_CHUNK` precedent, ADR-0424).
const BUILD_CHUNK: usize = 4096;

/// The chunk size a build reads — the constant in production, the
/// override in tests (the differential spans many chunks over a small
/// fixture through the real entry point).
fn parallel_chunk_size() -> usize {
    chunk_size_override().unwrap_or(BUILD_CHUNK)
}

#[cfg(test)]
thread_local! {
    static CHUNK_SIZE_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn chunk_size_override() -> Option<usize> {
    CHUNK_SIZE_OVERRIDE.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn chunk_size_override() -> Option<usize> {
    None
}

/// Test-only chunk-size override through the exec seams' one scoped
/// helper (`exec::test_support::with_override`).
#[cfg(test)]
fn with_parallel_chunk_size<R>(chunk_size: usize, f: impl FnOnce() -> R) -> R {
    crate::exec::test_support::with_override(&CHUNK_SIZE_OVERRIDE, chunk_size, f)
}

/// The parallel-build count's one static (the crate's canonical
/// take-and-reset counter home: events fire on pool worker threads, so
/// the process-wide `SharedCounter`, never a thread-local).
#[cfg(any(test, feature = "test-hooks"))]
static PARALLEL_BUILDS: crate::graph::build_counter::SharedCounter =
    crate::graph::build_counter::SharedCounter::new();

/// The seam's one key — one counter, one corpus-build seam.
#[cfg(any(test, feature = "test-hooks"))]
const PARALLEL_BUILDS_KEY: &str = "fulltext-parallel-corpus-build";

/// Take the number of parallel corpus builds (ADR-0832), resetting it.
/// Behind `test-hooks` so integration tests pin the parallel path
/// without wall-clock.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_fulltext_parallel_corpus_builds() -> u64 {
    PARALLEL_BUILDS.take(PARALLEL_BUILDS_KEY)
}

fn note_parallel_build() {
    #[cfg(any(test, feature = "test-hooks"))]
    PARALLEL_BUILDS.bump(PARALLEL_BUILDS_KEY);
}

/// An index's population, decoded once: the arm a document reads through
/// is the type, never a per-document re-check.
enum Population {
    /// The node arm: ids only — each chunk's values come from one batched
    /// read per (chunk, field) (`ExecGraph::node_prop_batch`, ADR-0832).
    Nodes(Vec<i64>),
    /// The relationship arm: the population sweep's already-read records,
    /// tokenized and not retained (the base has no per-type postings, so
    /// the sweep is the enumeration).
    Records(Vec<(i64, Arc<PropertyMap>)>),
}

/// The population in one enumeration (ADR-0706 decision 3 for the node
/// arm: exact per-label ids, no per-candidate full-map rebuild).
fn enumerate_documents(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
) -> relate_core::Result<Population> {
    if detail.relationship {
        Ok(Population::Records(index_population(graph, detail)?))
    } else {
        Ok(Population::Nodes(node_population_ids(graph, detail)))
    }
}

/// What one corpus build did, for PROFILE (ADR-0930): the documents it
/// processed and the nanoseconds of its three phases. The times stay `0`
/// unless a PROFILE arm was armed when the build started; a measured
/// phase is at least one nanosecond, so `0` never stands for a
/// measurement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BuildWork {
    pub(super) documents: u64,
    pub(super) enumerate_ns: u64,
    pub(super) read_tokenize_ns: u64,
    pub(super) assemble_ns: u64,
}

impl BuildWork {
    /// The PROFILE delta of one build: `outcome` (the build's own counter)
    /// with this work's documents and phase times added.
    pub(super) fn fold_into(
        self,
        outcome: crate::metrics::FulltextScanCounters,
    ) -> crate::metrics::FulltextScanCounters {
        crate::metrics::FulltextScanCounters {
            corpus_documents: self.documents,
            build_enumerate_ns: self.enumerate_ns,
            build_read_tokenize_ns: self.read_tokenize_ns,
            build_assemble_ns: self.assemble_ns,
            ..outcome
        }
    }
}

/// One of a build's three timed phases.
#[derive(Clone, Copy)]
enum Phase {
    Enumerate,
    ReadTokenize,
    Assemble,
}

/// A build's PROFILE record in the making (ADR-0930): times each phase once,
/// on the calling thread, around the phase's whole body (the parallel chunk
/// pass included) — and only when the arm was armed at the build's start:
/// an un-profiled build reads the flag once and takes no timestamp.
struct BuildProfile {
    armed: bool,
    work: BuildWork,
}

impl BuildProfile {
    fn start() -> Self {
        Self {
            armed: crate::exec::profiling::is_store_profiling_armed(),
            work: BuildWork::default(),
        }
    }

    /// Run `body`, recording its elapsed nanoseconds under `phase` when armed.
    fn time<R>(&mut self, phase: Phase, body: impl FnOnce() -> R) -> R {
        if !self.armed {
            return body();
        }
        let started = web_time::Instant::now();
        let out = body();
        let ns = u64::try_from(started.elapsed().as_nanos())
            .unwrap_or(u64::MAX)
            .max(1);
        match phase {
            Phase::Enumerate => self.work.enumerate_ns = ns,
            Phase::ReadTokenize => self.work.read_tokenize_ns = ns,
            Phase::Assemble => self.work.assemble_ns = ns,
        }
        out
    }
}

/// Build one index's inverted corpus over `graph`'s snapshot, beside the
/// work facts PROFILE reports (ADR-0930).
pub(super) fn build_corpus(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
) -> relate_core::Result<(Corpus, BuildWork)> {
    let mut profile = BuildProfile::start();
    let population = profile.time(Phase::Enumerate, || enumerate_documents(graph, detail))?;
    let corpus = match &population {
        Population::Nodes(ids) => build_over(
            graph,
            detail,
            index,
            ids,
            &mut profile,
            |id| *id,
            build_chunk_nodes,
        ),
        Population::Records(records) => build_over(
            graph,
            detail,
            index,
            records,
            &mut profile,
            |(id, _)| *id,
            build_chunk_records,
        ),
    }?;
    profile.work.documents = corpus.docs.len() as u64;
    Ok((corpus, profile.work))
}

/// One build over a typed population: the pool's chunked parallel pass
/// when its budget admits it, else one serial chunk through the same
/// per-chunk builder; the corpus assembles once, either way. The
/// document ids derive from the population through `doc_id`, the one
/// projection — never a second list carried beside the items.
fn build_over<T: Sync>(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
    items: &[T],
    profile: &mut BuildProfile,
    doc_id: impl Fn(&T) -> i64,
    chunk_builder: impl Fn(
            &ExecGraph<'_>,
            &IndexDetailSpec,
            Analyzer,
            &[T],
            u32,
        ) -> relate_core::Result<Vec<FieldChunk>>
        + Sync,
) -> relate_core::Result<Corpus> {
    let chunk_size = parallel_chunk_size();
    let docs: Vec<i64> = items.iter().map(&doc_id).collect();
    // The two loop-invariants bind once; the pool and the serial
    // fallback call the same closure.
    let build_chunk = |graph: &ExecGraph<'_>, items: &[T], doc_base: u32| {
        chunk_builder(graph, detail, index, items, doc_base)
    };
    let chunks = profile.time(Phase::ReadTokenize, || {
        build_parallel(
            graph,
            items,
            detail.properties.len(),
            chunk_size,
            &build_chunk,
        )
    })?;
    Ok(profile.time(Phase::Assemble, || assemble(docs, detail, chunks)))
}

/// One chunk's per-field build output: the shared model's own
/// accumulator beside the chunk's coordinates. `property` is the field's
/// identity (the merge asserts it against the index's definition order,
/// so a misalignment is loud); `doc_base` is the chunk's global document
/// index, so a posting's document derives from its slot and nothing is
/// carried twice.
struct FieldChunk {
    property: Arc<str>,
    doc_base: u32,
    stats: FieldStats,
}

/// One empty chunk table per indexed field, in definition order.
fn field_chunks(detail: &IndexDetailSpec, docs: usize, doc_base: u32) -> Vec<FieldChunk> {
    detail
        .properties
        .iter()
        .map(|property| FieldChunk {
            property: Arc::from(&**property),
            doc_base,
            stats: FieldStats {
                lengths: vec![0; docs],
                ..FieldStats::default()
            },
        })
        .collect()
}

/// Tokenize one document's field value into the chunk's tables.
///
/// A field counts only when it carries tokens: the property's value is
/// present AND tokenizes to at least one term. An absent property, a
/// non-string value, or a string the analyzer strips bare all yield no
/// tokens to match — a tokenized field for them would only be filtered
/// back out by every reader downstream, and the BM25 statistics count
/// documents per carried field, so a zero-term field must not reach them
/// either (Lucene's own document count counts only documents with terms
/// in the field).
fn post_document(
    chunk: &mut FieldChunk,
    slot: usize,
    value: Option<&Value>,
    index: Analyzer,
) -> relate_core::Result<()> {
    let FieldTokens {
        mut tokens,
        element_starts,
    } = value
        .map(|value| index.value_positioned_tokens(value))
        .transpose()?
        .unwrap_or_default();
    if tokens.is_empty() {
        return Ok(());
    }
    // The corpus's document index is a `u32` into `Corpus::docs`; a field
    // past `u32::MAX` tokens is far past the memo's byte ceiling — both
    // narrows are guarded `try_from`s, invariants, never silent casts.
    let doc = chunk
        .doc_base
        .checked_add(u32::try_from(slot).expect("a corpus holds at most u32::MAX documents"))
        .expect("a corpus holds at most u32::MAX documents");
    chunk
        .stats
        .element_starts
        .extend(element_starts.into_iter().map(|pos| (doc, pos)));
    chunk.stats.docs += 1;
    chunk.stats.total_len += tokens.len();
    let length = position_of(tokens.len())?;
    chunk.stats.lengths[slot] = length;
    // One posting per distinct term the document carries in the field,
    // beside its strictly ascending positions — `PositionedToken` orders
    // by `(term, pos)`, so one `sort_unstable` groups runs and orders
    // positions without a per-document hash table, and the term is
    // looked up before cloning so a repeated term never allocates its
    // key again.
    tokens.sort_unstable();
    for run in tokens.chunk_by(|a, b| a.term == b.term) {
        // The term is looked up before cloning so a repeated term never
        // allocates its key again; the push policy lives once, outside
        // the entry resolution.
        let term_postings = match chunk.stats.postings.get_mut(run[0].term.as_str()) {
            Some(term_postings) => term_postings,
            None => chunk.stats.postings.entry(run[0].term.clone()).or_default(),
        };
        term_postings.push_doc(doc, run.iter().map(|t| t.pos));
    }
    Ok(())
}

/// The indexed fields' statistics over just the documents `ids` (slot `i` is
/// `ids[i]`, document base 0): the builder's own tokenization and statistics
/// rules applied to a handful of documents, so an overlay over a stale corpus
/// ([`super::delta`]) reads exactly what a rebuild would post for them.
pub(super) fn tokenize_documents(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
    ids: &[i64],
) -> relate_core::Result<Vec<FieldStats>> {
    Ok(build_chunk_nodes(graph, detail, index, ids, 0)?
        .into_iter()
        .map(|chunk| chunk.stats)
        .collect())
}

/// The node arm's chunk: each field's values arrive in one batched read
/// through the executor's canonical batch path (ADR-0832) — one
/// interning and one store dispatch per (chunk, field); the per-document
/// read-guard acquisition of the single-key read is what serializes
/// otherwise-parallel workers on the store lock's reader count.
fn build_chunk_nodes(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
    ids: &[i64],
    doc_base: u32,
) -> relate_core::Result<Vec<FieldChunk>> {
    let mut chunks = field_chunks(detail, ids.len(), doc_base);
    let mut values = vec![None; ids.len()];
    for chunk in chunks.iter_mut() {
        let named = relate_names::unresolved(relate_names::SmallName::from_name(&chunk.property));
        graph.node_prop_batch(ids, &named, &mut values);
        for (slot, value) in values.iter().enumerate() {
            graph.cancel_tick()?;
            // The batch read answers None for an absent property AND for
            // a vanished node; a vanish is the crate's one
            // enumerated-candidate invariant (the single-key read's
            // `enumerated_node_prop` reaches it through the same
            // candidate helper).
            if value.is_none() {
                crate::exec::candidates::expect_enumerated_node(graph, ids[slot]);
            }
            post_document(chunk, slot, value.as_ref(), index)?;
        }
        values.fill(None);
    }
    Ok(chunks)
}

/// The relationship arm's chunk: the sweep's records are the values.
fn build_chunk_records(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
    records: &[(i64, Arc<PropertyMap>)],
    doc_base: u32,
) -> relate_core::Result<Vec<FieldChunk>> {
    let mut chunks = field_chunks(detail, records.len(), doc_base);
    for (slot, (_id, properties)) in records.iter().enumerate() {
        graph.cancel_tick()?;
        for chunk in chunks.iter_mut() {
            post_document(chunk, slot, properties.get(&chunk.property), index)?;
        }
    }
    Ok(chunks)
}

/// The parallel cold build (ADR-0832) on the canonical chunked worker pool
/// (`run_chunks_parallel`, ADR-0791's budget, worker-count, nested-guard,
/// headroom, cancellation and panic-propagation policies): fixed-size
/// document chunks pulled from the pool's work-stealing cursor, each
/// worker materializing its own [`ExecGraph`] from the statement's shared
/// read view, merged by chunk index so the corpus's content is
/// independent of the thread count. Declines (`None`) whenever the pool
/// does — small populations, single-core machines, views with pending
/// writes, nested workers, tight memory headroom, wasm32.
fn build_parallel<T: Sync>(
    graph: &ExecGraph<'_>,
    items: &[T],
    n_fields: usize,
    chunk_size: usize,
    build_chunk: &(impl Fn(&ExecGraph<'_>, &[T], u32) -> relate_core::Result<Vec<FieldChunk>> + Sync),
) -> relate_core::Result<Vec<Vec<FieldChunk>>> {
    let ctx = crate::ctx::ExecCtx::of_graph(graph);
    let (budget, per_worker_bytes) = corpus_build_budget(items.len(), n_fields, chunk_size);
    let Some(mut built) = run_chunks_parallel(
        ctx,
        items,
        budget,
        per_worker_bytes,
        Vec::new(),
        |worker_ctx, source: &ChunkSource<'_, T>| {
            let mut out = Vec::new();
            source.for_each_chunk_indexed(worker_ctx.graph, |chunk_idx, start, chunk| {
                out.push((
                    chunk_idx,
                    build_chunk(
                        worker_ctx.graph,
                        chunk,
                        u32::try_from(start).expect("a corpus holds at most u32::MAX documents"),
                    )?,
                ));
                Ok(())
            })?;
            Ok(out)
        },
        |built: &mut Vec<(usize, Vec<FieldChunk>)>, out| {
            built.extend(out);
            Ok(())
        },
    )?
    else {
        // The pool declined: the serial fallback runs the same bounded
        // slices through the same builder, so its value buffer never
        // exceeds one chunk.
        let mut chunks = Vec::new();
        for (chunk_idx, chunk) in items.chunks(chunk_size).enumerate() {
            let doc_base = u32::try_from(chunk_idx * chunk_size)
                .expect("a corpus holds at most u32::MAX documents");
            chunks.push(build_chunk(graph, chunk, doc_base)?);
        }
        return Ok(chunks);
    };
    // The pool's index owns the chunk count: order by it and check
    // contiguity once — an uncancelled build covers 0..n exactly.
    built.sort_unstable_by_key(|(chunk_idx, _)| *chunk_idx);
    assert!(
        built.iter().enumerate().all(|(i, (idx, _))| i == *idx),
        "an uncancelled build covers every chunk"
    );
    note_parallel_build();
    Ok(built.into_iter().map(|(_, chunk)| chunk).collect())
}

/// Merge chunk-ordered per-chunk field tables into the corpus's fields:
/// lengths concatenate, statistics sum, and postings append in document
/// order (`TermPostings::append` rebases `pos_end`) — the corpus's
/// content is independent of the chunking.
fn assemble(
    docs: Vec<i64>,
    detail: &IndexDetailSpec,
    chunk_results: Vec<Vec<FieldChunk>>,
) -> Corpus {
    // The index's fields in definition order, one row per entry.
    let mut fields: Vec<CorpusField> = detail
        .properties
        .iter()
        .map(|property| CorpusField::new(Arc::from(&**property), FieldStats::default()))
        .collect();
    for chunk in chunk_results {
        for (field, built) in fields.iter_mut().zip(chunk) {
            relate_core::invariant_eq!(
                field.property,
                built.property,
                "a chunk's fields align with the index's definition order"
            );
            field.stats.merge(built.stats);
        }
    }
    Corpus::new(docs, fields)
}

#[cfg(test)]
mod tests {
    use super::super::analyzer::POSITION_INCREMENT_GAP;
    use super::*;
    use crate::exec::parallel_budget::with_min_parallel_work_units;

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

    /// ADR-0930: the build's phase times are taken only while a PROFILE arm
    /// is armed. A disarmed build reads no clock (every phase `0`, "no
    /// measurement") yet still reports its document count; an armed one
    /// measures every phase it ran, each at least one nanosecond.
    #[test]
    fn phase_times_are_measured_only_when_armed() {
        use crate::exec::profiling::{arm_store_profiling, disarm_store_profiling};
        use crate::exec::test_support::exec_autocommit;
        let g = crate::graph::Graph::default();
        exec_autocommit(
            &g,
            "CREATE FULLTEXT INDEX t_name FOR (t:Doc) ON EACH [t.text]",
        )
        .unwrap();
        exec_autocommit(&g, "CREATE (:Doc {text: 'alpha'}), (:Doc {text: 'beta'})").unwrap();
        let graph = ExecGraph::read(&g);

        disarm_store_profiling();
        let (_, off) = build_corpus(&graph, &detail("text"), Analyzer::Standard).unwrap();
        assert_eq!(
            off,
            BuildWork {
                documents: 2,
                ..BuildWork::default()
            },
            "an un-profiled build takes no timestamp"
        );

        let prior = arm_store_profiling();
        let (_, on) = build_corpus(&graph, &detail("text"), Analyzer::Standard).unwrap();
        crate::exec::profiling::restore_store_profiling(prior);
        assert_eq!(on.documents, 2);
        assert!(
            on.enumerate_ns > 0 && on.read_tokenize_ns > 0 && on.assemble_ns > 0,
            "every phase that ran is measured: {on:?}"
        );
    }

    /// The inverted invariants of one build: a term's document frequency
    /// is its posting list's length, the entries sit ascending with
    /// non-zero term frequencies and strictly ascending positions, and a
    /// length is recorded exactly where the field counted a document.
    #[test]
    fn the_postings_carry_the_document_frequencies() {
        use crate::exec::test_support::exec_autocommit;
        let g = crate::graph::Graph::default();
        exec_autocommit(
            &g,
            "CREATE FULLTEXT INDEX t_name FOR (t:Doc) ON EACH [t.text]",
        )
        .unwrap();
        exec_autocommit(
            &g,
            "CREATE (:Doc {text: 'alpha beta'}), (:Doc {text: 'beta beta'}), \
             (:Doc {text: ['gamma', 'delta']}), (:Doc {other: 'alpha'}), (:Other {text: 'alpha'})",
        )
        .unwrap();
        let graph = ExecGraph::read(&g);
        let corpus = build_corpus(&graph, &detail("text"), Analyzer::Standard)
            .unwrap()
            .0;
        let stat = &corpus.fields[0].stats;
        assert_eq!(stat.docs, 3);
        let postings =
            |term: &str| -> Vec<(u32, u32)> { stat.postings[term].doc_tf_iter().collect() };
        // `beta`: two documents, twice in the second.
        assert_eq!(postings("beta"), [(0, 1), (1, 2)]);
        assert_eq!(stat.postings["beta"].positions_at(0), &[1]);
        assert_eq!(stat.postings["beta"].positions_at(1), &[0, 1]);
        // `alpha`: the first document only — the `:Other` node is outside
        // the index population.
        assert_eq!(postings("alpha"), [(0, 1)]);
        assert_eq!(stat.postings["alpha"].positions_at(0), &[0]);
        // List elements are separated by POSITION_INCREMENT_GAP so a phrase
        // cannot bridge across array entries.
        assert_eq!(stat.postings["gamma"].positions_at(0), &[0]);
        assert_eq!(
            stat.postings["delta"].positions_at(0),
            &[1 + POSITION_INCREMENT_GAP]
        );
        // The vocabulary is the field's distinct tokens, every list is
        // ascending with a positive term frequency, and a carrying
        // document has its field length recorded.
        assert_eq!(stat.postings.len(), 4);
        for (term, list) in &stat.postings {
            assert!(
                list.postings()
                    .windows(2)
                    .all(|pair| pair[0].doc < pair[1].doc),
                "{term}"
            );
            for (idx, (doc, tf)) in list.doc_tf_iter().enumerate() {
                assert!(tf > 0, "{term}");
                let positions = list.positions_at(idx);
                assert_eq!(positions.len(), tf as usize, "{term}");
                assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{term}");
                assert!(stat.lengths[doc as usize] > 0);
            }
        }
        // The fourth document carries no tokens in the field: no length.
        assert_eq!(stat.lengths[3], 0);
    }

    /// The serial-vs-parallel differential (ADR-0832): the forced
    /// parallel build (a small chunk size and the test's work-unit
    /// override, so a small population spans many chunks and workers)
    /// produces an identical corpus to the serial build, for both entity
    /// arms and two analyzers.
    #[test]
    fn the_parallel_build_matches_the_serial_build() {
        use crate::exec::test_support::exec_autocommit;
        let g = crate::graph::Graph::default();
        exec_autocommit(
            &g,
            "CREATE FULLTEXT INDEX t_doc FOR (t:Doc) ON EACH [t.text, t.alt]",
        )
        .unwrap();
        exec_autocommit(
            &g,
            "CREATE FULLTEXT INDEX t_rel FOR ()-[r:LINK]-() ON EACH [r.text]",
        )
        .unwrap();
        exec_autocommit(
            &g,
            "UNWIND range(1, 600) AS i \
             CREATE (:Doc {text: 'Alpha ' + toString(i % 7) + ' beta beta', \
                             alt: CASE WHEN i % 5 = 0 THEN ['gamma', toString(i)] \
                                       WHEN i % 3 = 0 THEN 42 \
                                       ELSE 'delta' END})",
        )
        .unwrap();
        exec_autocommit(
            &g,
            "MATCH (a:Doc), (b:Doc) WHERE a <> b AND a.text STARTS WITH 'Alpha 1' \
             WITH a, b LIMIT 300 CREATE (a)-[:LINK {text: 'link ' + toString(b.text)}]->(b)",
        )
        .unwrap();
        let rel_detail = IndexDetailSpec {
            kind: crate::redo::IndexKindSpec::Fulltext,
            relationship: true,
            labels: vec!["LINK".to_string()],
            properties: vec!["text".to_string()],
            with_properties: Vec::new(),
        };
        let node_detail = IndexDetailSpec {
            kind: crate::redo::IndexKindSpec::Fulltext,
            relationship: false,
            labels: vec!["Doc".to_string()],
            properties: vec!["text".to_string(), "alt".to_string()],
            with_properties: Vec::new(),
        };
        for analyzer in [Analyzer::Standard, Analyzer::StandardFolding] {
            for detail in [&node_detail, &rel_detail] {
                let graph = ExecGraph::read(&g);
                // The serial build (the pool's work-unit threshold
                // declines a 600-document fixture) against the same entry
                // point forced parallel: two workers, 64-document chunks,
                // so the fixture spans many chunks and both arms of the
                // merge.
                let serial = build_corpus(&graph, detail, analyzer).unwrap().0;
                let parallel = with_min_parallel_work_units(1, || {
                    relate_core::with_query_threads(2, || {
                        with_parallel_chunk_size(64, || build_corpus(&graph, detail, analyzer))
                    })
                })
                .unwrap()
                .0;
                assert_eq!(
                    serial, parallel,
                    "serial vs parallel, analyzer {analyzer:?}, relationship {}",
                    detail.relationship
                );
            }
        }
    }
}
