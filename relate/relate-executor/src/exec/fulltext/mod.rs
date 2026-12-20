//! CIP-225 fulltext query semantics: the Lucene-style query parser
//! (implicit OR between terms, `AND`/`OR`/`NOT`, `property:term`), the two
//! differentiated search analyzers (`standard`, `english`), and the
//! relevance scoring both the SEARCH clause and the
//! `db.index.fulltext.query*` procedures share. The corpus subsystem
//! (the per-field inverted postings, the BM25 statistics they subsume,
//! the retained-byte estimate, and the bounded-recency memo that caches
//! them) lives in [`corpus`](self::corpus), and the calibrated scoring
//! kernel (the BM25 and fuzzy math) in [`scoring`](self::scoring) — both
//! re-exported below like the analyzer and query modules.
//!
//! Scoring is calibrated against live Neo4j 2026.10.1 (enterprise): the
//! observed `SCORE AS` values reproduce exactly with
//!
//! ```text
//! score = Σ over matching (property, term): idf · tf / (tf + k1·(1 - b + b·dl/avgdl))
//! idf   = ln(1 + (N - df + 0.5) / (df + 0.5))
//! ```
//!
//! `k1 = 1.2`, `b = 0.75`; `N`, `df` and `avgdl` are per indexed property
//! (field) over the index's own entity population, and the `(k1 + 1)`
//! numerator of textbook BM25 is absent (live-vs-model fit: a constant
//! 1/2.2 scale across every probe corpus).
//!
//! The scan reads posting lists, never a per-document token walk
//! (ADR-0778): each clause's terms resolve through the addressed fields'
//! postings, one k-way merge of the clauses' document-ordered streams
//! admits each document by the boolean algebra and scores only the
//! admitted ones into the top window ([`merge`]) — an absent term costs
//! one map miss per field, a selective term costs its matches, whatever
//! the index's size.
//!
//! The query syntax accepts the forms `docs/reference/cypher-syntax.md`
//! documents — terms, exact phrases (`"alpha beta"`), boolean operators,
//! `+`/`-`/`!` clause modifiers, grouping parentheses (`(a OR b)^2`) and
//! field groups (`field:(a OR b)`), property prefixes, fuzzy, wildcard,
//! boost, and backslash/quote escaping — and rejects the rest with an
//! authored syntax error naming the offending character: ranges, regular
//! expressions, and phrase slop are never silently read as a flat OR (see
//! [`query`], ADR-0672, ADR-0805, ADR-0927). The index's own
//! `fulltext.analyzer` config runs its full analysis on the stored tokens —
//! accent folding for `standard-folding`, stop-word filtering and Porter
//! stemming for `english`, CJK bigrams for `cjk` — and a query without
//! `WITH ANALYZER` is analyzed
//! by that same index analyzer; `WITH ANALYZER` overrides the query side
//! only (ADR-0636). Every live-admitted analyzer
//! name is accepted (the one [`analyzer::ANALYZERS`] table below — the same table
//! `exec::ddl_options`' config validation reads); the names other than
//! `english`, `standard-folding` and `cjk` share the standard tokenizer, so
//! their stored tokens and queries are unstemmed. The standard tokenizer
//! splits the scripts written without spaces (Han, Hiragana, Katakana) the
//! way UAX #29 has it, so CJK text is searchable by its words (ADR-0672).
//! `standard-folding` ASCII-folds Latin diacritics and ligatures (see
//! [`fold`]) in the index's stored tokens and in analyzed query terms.
//!
//! `term*` / `te?m` wildcard terms (see [`wildcard`]; folded under a folding
//! analyzer, unlike live) match the field's vocabulary and score a constant
//! 1.0 per matching field (times the boost), with no expansion cap and no
//! materialized expansion set — all calibrated
//! against Neo4j 2026.09-enterprise (ADR-0583).
//!
//! `term~N` (fuzzy, N in 0..=2, bare `~` = 2) expands against each field's
//! vocabulary by bounded Damerau-Levenshtein distance (see [`distance`]) and
//! `term^B` multiplies a clause's score; both are parsed in [`query`], their
//! scoring choices are calibrated against Neo4j 2026.09-enterprise.

use relate_core::{Error, Result, Value};
use relate_ir::SearchIndexSpec;
use relate_model::EntityKind;

use crate::ctx::ExecCtx;
use crate::eval::eval;
use crate::exec::candidates::{ranked_candidates, resolve_search_index, TopWindow};
use crate::exec::ddl_options::{index_analyzer, index_eventually_consistent};
use crate::exec::search_filters::{prepare_search_filters, PreparedSearchFilter};
use crate::overlay::ExecGraph;
use crate::redo::{IndexDetailSpec, IndexKindSpec};

use crate::row::Row;

pub(crate) use corpus::CorpusMemo;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use corpus_build::take_fulltext_parallel_corpus_builds;
pub(crate) use explain::explain_node;
pub(crate) use restrict::pre_bound_id;
pub(crate) use snippet::{snippet_node, FieldSnippet, SnippetOptions};

mod analyzer;
mod bool_tree;
mod corpus;
mod corpus_build;
mod distance;
mod explain;
mod fold;
mod leapfrog;
mod merge;
mod query;
mod restrict;
mod scoring;
mod snippet;
mod stemmer;
mod wildcard;

/// Min-heap of `(doc, stream_index)` shared by the k-way merge frontier
/// ([`merge`]) and wildcard posting unions ([`scoring`]).
type DocHeap = std::collections::BinaryHeap<std::cmp::Reverse<(u32, usize)>>;

/// Heap bytes of one [`DocHeap`] slot, shared by the expression-budget charges
/// in [`merge`] and [`scoring`] (ADR-0463).
const DOC_HEAP_SLOT_BYTES: u64 = std::mem::size_of::<std::cmp::Reverse<(u32, usize)>>() as u64;

pub(crate) use analyzer::{analyzer_catalog, Analyzer, Analyzers};
use query::parse;

/// The SEARCH clause's fulltext candidate generation — the vector
/// orchestration's twin ([`crate::exec::vector::index_candidates`]):
/// the shared catalog-descriptor phase (index resolution, the per-row
/// `WITH ANALYZER` override), the inner WHERE's single-stage gate
/// prepared per input row, the posting-list scan, survivor materialization
/// — living beside [`search`] (the scan it orchestrates).
///
/// `bound` is the id of an entity the SEARCH variable is already bound to
/// (a standalone source over a pre-bound row): it joins the inner WHERE's
/// prepared gate as one more identity set, so the scan probes that entity's
/// postings through the same `id_allowlist` seam an inner `id(n) IN $ids`
/// takes, and no ranked window is widened to find it. The gate only ever
/// narrows, so the one entity's rank, score and presence are the
/// unrestricted window's own.
pub(crate) fn index_candidates(
    ctx: ExecCtx<'_>,
    corpora: &CorpusMemo,
    input: &Row,
    index: &SearchIndexSpec,
    query: &str,
    window: usize,
    bound: Option<i64>,
) -> Result<(EntityKind, Vec<(Value, f64)>)> {
    let ExecCtx { graph, params, .. } = ctx;
    // The per-row `WITH ANALYZER` expression; an absent slot — or a NULL
    // value — is no override, so the query follows the index's analyzer
    // (ADR-0636), and the value's own unknown-name/type rejections are
    // `Analyzer::from_value`'s.
    let query_override = match &index.analyzer {
        None => None,
        Some(expr) => Analyzer::from_value(&eval(graph, input, expr, params)?)?,
    };
    // The SEARCH arm's catalog-descriptor entry ([`resolve_for_search`]):
    // the one resolution, with the SEARCH-only eventually-consistent
    // rejection raised inside it (ADR-0680; the procedures stay the
    // supported surface for such an index, through [`resolve_analyzers`]).
    let scan = resolve_for_search(graph, &index.index_name, query_override)?;
    // The inner WHERE's single-stage gate, prepared per input row (the
    // RHS of every predicate is row-correlated) and applied to each
    // matching document before the window — the same placement the
    // vector scan gives its filters. The preparation returns the entity
    // kind with the prepared predicates — the one derivation — and the
    // survivor materialization below uses that returned kind.
    let (kind, mut prepared) =
        prepare_search_filters(&index.filters, &scan.detail, graph, input, params)?;
    if let Some(id) = bound {
        prepared.push(PreparedSearchFilter::Ids {
            ids: std::iter::once(id).collect(),
        });
    }
    let candidates = ranked_candidates(
        graph,
        kind,
        search(corpora, graph, &scan, query, 0, window, &prepared)?,
    );
    Ok((kind, candidates))
}

/// The resolved facts one fulltext scan needs, from the one canonical
/// descriptor phase ([`resolve_analyzers`]) — `exec/vector.rs`'s
/// [`crate::exec::vector::VectorScan`] twin: the catalog detail (whose
/// relationship flag is the entity kind's fact, one derivation in
/// [`crate::redo::IndexDetailSpec::entity_kind`], and whose labels gate
/// the corpus population) and the two-sided [`Analyzers`] with the
/// query-side override applied.
pub(crate) struct FulltextScan {
    pub(crate) detail: IndexDetailSpec,
    pub(crate) analyzers: Analyzers,
}

/// The fulltext catalog-descriptor phase both call kinds share — the
/// SEARCH clause's orchestration ([`index_candidates`]) and the
/// `db.index.fulltext.query*` procedures: resolve the index (the one
/// shared spelling, missing-index and wrong-kind policies included),
/// read the stored analyzer options, and build the two-sided
/// [`Analyzers`] with the caller's query-side override (an absent
/// override follows the index's own analyzer, ADR-0636).
pub(crate) fn resolve_analyzers(
    graph: &ExecGraph<'_>,
    index_name: &str,
    query_analyzer: Option<Analyzer>,
) -> Result<FulltextScan> {
    let (detail, options) = resolve_search_index(graph, index_name, IndexKindSpec::Fulltext)?;
    analyzers_from(index_name, detail, &options, query_analyzer)
}

/// The SEARCH clause's resolution entry (ADR-0680): the same one catalog
/// read [`resolve_analyzers`] performs, with the SEARCH-only
/// eventually-consistent rejection raised inside it — the
/// `db.index.fulltext.query*` procedures admit such an index, so the
/// policy sits at its own entry, never on the resolved scan every caller
/// carries.
fn resolve_for_search(
    graph: &ExecGraph<'_>,
    index_name: &str,
    query_analyzer: Option<Analyzer>,
) -> Result<FulltextScan> {
    let (detail, options) = resolve_search_index(graph, index_name, IndexKindSpec::Fulltext)?;
    if index_eventually_consistent(&options, index_name)? {
        return Err(Error::execution(format!(
            "EventuallyConsistentIndexNotSupported: The index `{index_name}` is eventually \
             consistent, which is not currently supported with `SEARCH`"
        )));
    }
    analyzers_from(index_name, detail, &options, query_analyzer)
}

/// The two-sided [`Analyzers`] from the resolved options — the one
/// construction both resolution entries end with.
fn analyzers_from(
    index_name: &str,
    detail: IndexDetailSpec,
    options: &std::collections::BTreeMap<String, Value>,
    query_analyzer: Option<Analyzer>,
) -> Result<FulltextScan> {
    let analyzers = Analyzers::new(index_analyzer(options, index_name)?, query_analyzer);
    Ok(FulltextScan { detail, analyzers })
}

/// The one fulltext scan, windowed: rank the index's matching entities by
/// the calibrated BM25 score, best-first under
/// [`crate::exec::candidates::ranked_better_cmp`] (score descending,
/// element id ascending), through the shared CIP-225 [`TopWindow`], in the
/// family's named window (`offset` before `limit`, never a positional
/// pair). The two callers state different windows: the SEARCH clause
/// passes a limit-only window (`index_candidates` always passes offset 0 —
/// the clause's SKIP/OFFSET pages entity survivors in the caller, over the
/// entities the whole MATCH keeps), and the procedures' `options` supply
/// both `skip` and `limit`.
pub(crate) fn search(
    memo: &CorpusMemo,
    graph: &ExecGraph<'_>,
    scan: &FulltextScan,
    query: &str,
    offset: usize,
    limit: usize,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<Vec<(i64, f64)>> {
    rank(
        memo,
        graph,
        scan,
        query,
        TopWindow::new(offset, limit),
        filters,
    )
}

/// The fulltext arm's operand read, the twin of the vector arm's
/// `vector_operand` (exec::vector): NULL matches nothing (the
/// null-propagates-to-no-candidates policy), a STRING is the query, every
/// other type is the typed rejection.
pub(crate) fn operand(value: &Value) -> Result<Option<&str>> {
    match value {
        Value::Null => Ok(None),
        Value::String(query) => Ok(Some(query)),
        _ => Err(Error::ty(
            "InvalidValueType: fulltext SEARCH requires a STRING query",
        )),
    }
}

fn rank(
    memo: &CorpusMemo,
    graph: &ExecGraph<'_>,
    scan: &FulltextScan,
    query: &str,
    window: TopWindow,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<Vec<(i64, f64)>> {
    rank_joined(
        memo,
        graph,
        scan,
        query,
        window,
        filters,
        leapfrog::Join::Cost,
    )
}

/// [`rank`] with the merge's candidate stream pinned: the differential
/// suite's seam for running one query through both streams. A parameter,
/// never a process-wide switch.
fn rank_joined(
    memo: &CorpusMemo,
    graph: &ExecGraph<'_>,
    scan: &FulltextScan,
    query: &str,
    window: TopWindow,
    filters: &[PreparedSearchFilter<'_>],
    join: leapfrog::Join,
) -> Result<Vec<(i64, f64)>> {
    let FulltextScan { detail, analyzers } = scan;
    let group = parse(query, analyzers.query)?;
    if group.clauses.is_empty() {
        return Ok(Vec::new());
    }
    let corpus = memo.corpus(graph, detail, analyzers.index)?;
    merge::rank_streamed(graph, detail, &corpus, &group, window, filters, join)
}

/// The documents scans on this thread have scored since the last take —
/// the differential suite's work pin (`rank_tests`), the production
/// counter's `docs_scored` read.
#[cfg(test)]
use crate::exec::profiling::take_fulltext_docs_scored as take_docs_scored;

#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod rank_tests;
