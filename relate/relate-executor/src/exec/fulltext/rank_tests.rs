//! The posting-list scan's differential suite and work pins. The oracle
//! is the per-document walk the posting scan replaced (ADR-0778): the
//! same corpus facts, re-derived forward — each document's tokens
//! re-tokenized from its properties, each field's document frequency
//! counted itself — and scored document by document, the exact algorithm
//! the walk ran. A seeded round of writes (creates, rewrites, list
//! values, empty strings, nulls, deletes, off-label documents) re-runs a
//! battery of queries through both paths after every round, over a
//! two-field standard-analyzer index and an english-analyzer index, and
//! pins identical ids, identical order and bit-identical scores. The
//! scored-documents counter pins the selectivity the walk never had: an
//! absent term scores 0 documents, a `df = k` term scores exactly `k`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::analyzer::FieldTokens;
use super::corpus::CorpusMemo;
use super::leapfrog::Join;
use super::query::{parse, Group, Leaf, Node, Occur};
use super::scoring::{bm25_idf, bm25_score, resolve_leaf, FieldMatch};
use super::{rank, rank_joined, resolve_analyzers, take_docs_scored, Analyzer, FulltextScan};
use crate::exec::candidates::{index_population, TopWindow};
use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;
use relate_test_support::rng::Rng;

/// The shared vocabulary the fixtures draw from: overlapping terms (BM25
/// with a real document frequency spread), near terms (fuzzy), shared
/// prefixes (wildcards), and stemming pairs for the english analyzer.
const WORDS: &[&str] = &[
    "alpha",
    "bravo",
    "charlie",
    "delta",
    "echo",
    "lamp",
    "lampa",
    "lampb",
    "kolleger",
    "kollegers",
    "company",
    "companies",
    "holding",
    "holdings",
    "the",
];

/// The battery every round runs through both paths: exact terms, the
/// boolean operators, property filters (addressed and unaddressed),
/// fuzzy and wildcard terms, boosts, stop-word-only queries, and the
/// absent term, plus the multi-clause mixes (repeats, `MUST` beside
/// `SHOULD`, several `MUST NOT`s, every target kind in one query).
const QUERIES: &[&str] = &[
    "alpha",
    "zzqxv",
    "alpha bravo",
    "alpha AND bravo",
    "alpha OR charlie",
    "alpha AND NOT bravo",
    "NOT alpha",
    "title:alpha",
    "body:alpha",
    "nosuchfield:alpha",
    "kolleger~1",
    "kolleger~",
    "lamp~0",
    "alpha~2",
    "lamp*",
    "?amp",
    "*a*",
    "alpha^2",
    "title:alpha^0.5 AND body:bravo^3",
    "the",
    "alpha the bravo",
    "holdings",
    "holding",
    "alpha AND bravo AND charlie",
    "lamp* AND NOT lampa",
    "title:kolleg*^2 OR body:holdings",
    "\"alpha bravo\"",
    "\"bravo alpha\"",
    "\"alpha gamma\"",
    "\"lamp alpha\"",
    "\"alpha the bravo\"",
    "title:\"alpha bravo\"^2",
    "body:\"alpha bravo\" AND NOT title:\"lamp alpha\"",
    "\"alpha zzqxv\"",
    "\"company holding\"",
    "alpha alpha",
    "alpha AND bravo charlie",
    "alpha AND bravo AND NOT charlie AND NOT delta",
    "lamp* kolleger~1 \"alpha bravo\"",
    "alpha^3 alpha",
    "body:lamp* title:alpha",
    "NOT alpha NOT bravo",
    "alpha AND NOT alpha",
    "alpha~1 AND NOT lamp*",
    "title:\"alpha bravo\" body:\"alpha bravo\"^2",
    // Grouping parentheses, nested groups, group boosts, field groups, and
    // `+`/`-`/`!` clause modifiers.
    "(alpha OR bravo) AND charlie",
    "alpha OR (bravo AND charlie)",
    "alpha AND NOT (bravo OR charlie)",
    "alpha AND NOT (bravo AND charlie)",
    "((alpha OR bravo)^2 AND (charlie OR delta))^1.5",
    "(alpha OR bravo)^0 AND charlie",
    "title:(alpha OR bravo)",
    "title:(alpha AND body:(bravo OR charlie))",
    "title:(alpha AND *:bravo)^2",
    "+alpha -bravo",
    "+alpha !bravo",
    "alpha -bravo",
    "alpha !bravo",
    "-alpha",
    "!alpha",
    "+alpha bravo",
    "alpha +bravo",
    "+(alpha OR bravo) -(charlie OR delta)",
    "+title:\"alpha bravo\" -body:charlie",
    "alpha AND NOT (NOT bravo)",
    "title:(+alpha -bravo) OR body:(+charlie !delta)",
    // Required groups with dead alternatives (the pre-merge early exit):
    // all dead, one dead and one live (never vetoed), nested, negation-only,
    // dead phrase / wildcard / fuzzy / unknown-field alternatives, boosted.
    "alpha AND (zzqxv OR absent)",
    "(zzqxv OR absent) AND alpha",
    "alpha AND (bravo OR zzqxv)",
    "alpha AND (zzqxv OR bravo)",
    "alpha AND (zzqxv AND bravo)",
    "alpha AND (-bravo)",
    "alpha AND (-zzqxv)",
    "alpha AND (NOT bravo NOT charlie)",
    "alpha AND (zzqxv OR (absent AND bravo))",
    "alpha AND (bravo OR (zzqxv AND absent))",
    "alpha AND ((zzqxv OR absent) OR charlie)",
    "alpha AND (\"alpha gamma\" OR zzqxv)",
    "alpha AND (\"alpha bravo\" OR zzqxv)",
    "alpha AND (lamp* OR zzqxv*)",
    "alpha AND (zzqxv~1 OR absent~1)",
    "alpha AND (nosuchfield:alpha OR zzqxv)",
    "alpha AND nosuchfield:(alpha OR bravo)",
    "alpha AND (zzqxv^3 OR absent^2)^2",
    "+alpha +(zzqxv absent)",
    "+alpha +(bravo zzqxv) -charlie",
    "alpha AND (+zzqxv bravo)",
    "alpha AND NOT (zzqxv OR absent)",
    "alpha OR (zzqxv AND absent)",
    "(alpha OR bravo) AND (zzqxv OR absent)",
    "alpha AND (title:zzqxv OR body:bravo)",
    // Required spines the leapfrog candidate stream drives: a rare term
    // beside the common `the`, term order both ways, nested required
    // groups, `SHOULD` and `MUST NOT` followers, boosts, fuzzy and
    // multi-field required leaves, and spines it must decline (a required
    // wildcard or phrase, an optional-only group).
    "the AND alpha",
    "alpha AND the",
    "the AND alpha AND bravo",
    "the AND (alpha AND bravo)",
    "the AND (alpha AND (bravo AND charlie))",
    "the AND alpha zzqxv",
    "the AND alpha bravo",
    "the AND alpha NOT bravo",
    "+the +alpha^2 -delta",
    "the^3 AND alpha^2",
    "the AND (alpha OR bravo)",
    "the AND (+alpha bravo)",
    "the AND (+alpha -bravo)",
    "(the AND alpha) OR bravo",
    "title:the AND body:alpha",
    "title:the AND alpha",
    "alpha~1 AND the",
    "kolleger~1 AND the",
    "the AND lamp*",
    "the AND \"alpha bravo\"",
    "the AND alpha AND lamp*^2",
    "the AND NOT alpha",
    "the AND zzqxv",
    "the AND alpha AND zzqxv",
    "the AND alpha AND the",
    // A mandatory group of several live alternatives: the union of the
    // alternatives drives, a repeated term's addend splits over one document,
    // a `MUST NOT` sibling narrows an alternative, and a field group unions.
    "the AND (alpha OR charlie)",
    "the AND (alpha OR alpha^2)",
    "the AND (alpha OR (charlie -bravo))",
    "the AND (alpha OR charlie OR delta)",
    "(title:alpha OR title:charlie) AND body:the",
];

/// The windows the battery runs under: a small window, a page, and a
/// window past the population.
const WINDOWS: &[(usize, usize)] = &[(0, 3), (2, 4), (0, 100)];

/// One document of the walk's forward corpus: the entity's id beside its
/// per-field positioned tokens — `None` where the field carries none, the
/// walk's own `doc.fields` shape.
struct WalkDoc {
    id: i64,
    tokens: Vec<Option<FieldTokens>>,
}

/// The walk's own per-field statistics: how many documents carry the
/// field, the field's total token count, and every carried term's
/// document frequency — counted by the walk itself, never read from the
/// postings.
#[derive(Default)]
struct WalkFieldStats {
    docs: usize,
    total_len: usize,
    df: HashMap<String, usize>,
}

/// The walk's forward corpus: every document with its tokenized fields,
/// and the statistics counted over them.
struct WalkCorpus {
    docs: Vec<WalkDoc>,
    stats: Vec<WalkFieldStats>,
}

impl WalkCorpus {
    /// Build the forward view of the same population the inverted corpus
    /// reads: the same population enumeration, the same analyzer — the
    /// derivation is the walk's own, tokens and document frequencies
    /// never shared with the posting build.
    fn build(graph: &ExecGraph<'_>, detail: &IndexDetailSpec, analyzer: Analyzer) -> Self {
        let properties: Vec<Arc<str>> = detail.properties.iter().map(|p| Arc::from(&**p)).collect();
        let population = index_population(graph, detail).expect("rank test runs uncancelled");
        let mut stats: Vec<WalkFieldStats> = properties
            .iter()
            .map(|_| WalkFieldStats::default())
            .collect();
        let mut docs = Vec::with_capacity(population.len());
        for (id, values) in &population {
            let mut tokens = Vec::with_capacity(properties.len());
            for (field, property) in properties.iter().enumerate() {
                let field_tokens = values
                    .get(property)
                    .map(|value| analyzer.value_positioned_tokens(value).unwrap())
                    .unwrap_or_default();
                if field_tokens.tokens.is_empty() {
                    tokens.push(None);
                    continue;
                }
                let stat = &mut stats[field];
                stat.docs += 1;
                stat.total_len += field_tokens.tokens.len();
                let mut seen = HashSet::new();
                for token in &field_tokens.tokens {
                    if seen.insert(token.term.as_str()) {
                        *stat.df.entry(token.term.clone()).or_insert(0) += 1;
                    }
                }
                tokens.push(Some(field_tokens));
            }
            docs.push(WalkDoc { id: *id, tokens });
        }
        Self { docs, stats }
    }
}

/// One leaf's contribution on one document — the walk's own scoring,
/// verbatim: fields fold in property order, alternatives in resolution
/// order, a field's alternatives folded into a field sum before the
/// field sums add.
fn walk_leaf_score(
    leaf: &Leaf,
    resolved: &[(usize, FieldMatch)],
    doc: &WalkDoc,
    stats: &[WalkFieldStats],
) -> Option<f64> {
    let fields = resolved.iter().filter_map(|(field, field_match)| {
        let tokens = doc.tokens[*field].as_ref()?;
        walk_field_score(field_match, tokens, &stats[*field])
    });
    fields
        .fold(None, |sum, score| Some(sum.unwrap_or(0.0) + score))
        .map(|score| score * leaf.boost)
}

/// Forward-walk resolved node mirroring [`Group`] / [`Node`].
enum WalkNode<'a> {
    Leaf(&'a Leaf, Vec<(usize, FieldMatch)>),
    Group(WalkGroup<'a>),
}

struct WalkGroup<'a> {
    clauses: Vec<(Occur, WalkNode<'a>)>,
    boost: f64,
}

fn resolve_walk_group<'a>(
    group: &'a Group,
    corpus: &crate::fulltext_corpus::Corpus,
) -> WalkGroup<'a> {
    let clauses = group
        .clauses
        .iter()
        .map(|c| {
            let node = match &c.node {
                Node::Leaf(leaf) => WalkNode::Leaf(leaf, resolve_leaf(leaf, corpus)),
                Node::Group(sub) => WalkNode::Group(resolve_walk_group(sub, corpus)),
            };
            (c.occur, node)
        })
        .collect();
    WalkGroup {
        clauses,
        boost: group.boost,
    }
}

/// Recursive forward-walk evaluation of one boolean group on one document.
fn walk_group_score(group: &WalkGroup<'_>, doc: &WalkDoc, stats: &[WalkFieldStats]) -> Option<f64> {
    let needs_should = !group.clauses.iter().any(|(occur, _)| *occur == Occur::Must);
    let mut musts_hold = true;
    let mut should_holds = false;
    let mut prohibited = false;
    let mut score = 0.0;
    for (occur, node) in &group.clauses {
        let contribution = match node {
            WalkNode::Leaf(leaf, fields) => walk_leaf_score(leaf, fields, doc, stats),
            WalkNode::Group(sub) => walk_group_score(sub, doc, stats),
        };
        match occur {
            Occur::MustNot => prohibited |= contribution.is_some(),
            Occur::Must => {
                musts_hold &= contribution.is_some();
                if let Some(s) = contribution {
                    score += s;
                }
            }
            Occur::Should => {
                if let Some(s) = contribution {
                    should_holds = true;
                    score += s;
                }
            }
        }
    }
    if !(musts_hold && !prohibited && (should_holds || !needs_should)) {
        return None;
    }
    Some(score * group.boost)
}

/// One clause's score on one document field, the walk's own — `None`
/// when the field holds no term the clause matches there.
fn walk_field_score(
    field_match: &FieldMatch,
    field: &FieldTokens,
    stat: &WalkFieldStats,
) -> Option<f64> {
    let tokens = &field.tokens;
    match field_match {
        FieldMatch::Weighted(alternatives) => {
            let n = stat.docs as f64;
            let dl = tokens.len() as f64;
            let avgdl = stat.total_len as f64 / n;
            let scores = alternatives.iter().filter_map(|alternative| {
                let tf = tokens
                    .iter()
                    .filter(|token| token.term == alternative.term)
                    .count();
                if tf == 0 {
                    return None;
                }
                let df = stat
                    .df
                    .get(&alternative.term)
                    .copied()
                    .expect("a carried token is in the field's document frequency table")
                    as f64;
                let idf = bm25_idf(n, df);
                Some(bm25_score(alternative.weight, idf, tf as f64, dl, avgdl))
            });
            scores.fold(None, |sum, score| Some(sum.unwrap_or(0.0) + score))
        }
        FieldMatch::Constant(pattern) => tokens
            .iter()
            .any(|token| pattern.matches(&token.term))
            .then_some(1.0),
        FieldMatch::Phrase(phrase) => {
            let n = stat.docs as f64;
            let dl = tokens.len() as f64;
            let avgdl = stat.total_len as f64 / n;
            let mut phrase_idf = 0.0;
            for pt in phrase.iter() {
                let df = *stat.df.get(&pt.term)? as f64;
                phrase_idf += bm25_idf(n, df);
            }
            let mut freq = 0u32;
            for (start_idx, token) in tokens.iter().enumerate() {
                if token.term != phrase.first.term {
                    continue;
                }
                let base = token.pos;
                let matches = phrase.rest.iter().all(|pt| {
                    let Some(target) = base.checked_add(pt.offset) else {
                        return false;
                    };
                    // An occurrence never bridges two list elements.
                    if field
                        .element_starts
                        .iter()
                        .any(|&pos| base < pos && pos <= target)
                    {
                        return false;
                    }
                    tokens[start_idx..]
                        .binary_search_by_key(&target, |t| t.pos)
                        .is_ok_and(|at| tokens[start_idx + at].term == pt.term)
                });
                if matches {
                    freq += 1;
                }
            }
            (freq > 0).then(|| bm25_score(1.0, phrase_idf, f64::from(freq), dl, avgdl))
        }
    }
}

/// The walk's rank: the per-document scan the posting scan replaced,
/// over the walk's own forward corpus, resolution shared with the
/// posting path (the parser and the clause resolution are not what the
/// differential pins — the scoring walk is).
fn walk_rank(
    graph: &ExecGraph<'_>,
    memo: &CorpusMemo,
    scan: &FulltextScan,
    walk: &WalkCorpus,
    query: &str,
    skip: usize,
    limit: usize,
) -> Vec<(i64, f64)> {
    let group = parse(query, scan.analyzers.query).expect("a battery query parses");
    if group.clauses.is_empty() {
        return Vec::new();
    }
    let corpus = memo
        .corpus(graph, &scan.detail, scan.analyzers.index)
        .unwrap();
    let resolved = resolve_walk_group(&group, &corpus);
    let mut window = TopWindow::new(skip, limit);
    for doc in &walk.docs {
        if let Some(score) = walk_group_score(&resolved, doc, &walk.stats) {
            window.push(score, doc.id);
        }
    }
    window.into_sorted_rows()
}

/// The posting scan's rank for the same query and window.
fn posting_rank(
    graph: &ExecGraph<'_>,
    memo: &CorpusMemo,
    scan: &FulltextScan,
    query: &str,
    skip: usize,
    limit: usize,
) -> Vec<(i64, f64)> {
    rank(memo, graph, scan, query, TopWindow::new(skip, limit), &[]).expect("a battery query scans")
}

/// The same rank through one pinned candidate stream.
fn joined_rank(
    graph: &ExecGraph<'_>,
    memo: &CorpusMemo,
    scan: &FulltextScan,
    query: &str,
    skip: usize,
    limit: usize,
    join: Join,
) -> Vec<(i64, u64)> {
    let window = TopWindow::new(skip, limit);
    rank_joined(memo, graph, scan, query, window, &[], join)
        .expect("a battery query scans")
        .into_iter()
        .map(|(id, score)| (id, score.to_bits()))
        .collect()
}

/// Either candidate stream, pinned, answers the walk's ids in the walk's
/// order with the walk's score bits.
fn assert_pinned_streams_agree(
    graph: &ExecGraph<'_>,
    memo: &CorpusMemo,
    scan: &FulltextScan,
    query: &str,
    skip: usize,
    limit: usize,
    walked: &[(i64, f64)],
) {
    let walked_bits: Vec<(i64, u64)> = walked.iter().map(|&(id, s)| (id, s.to_bits())).collect();
    for join in [Join::Sequential, Join::Leapfrog] {
        assert_eq!(
            joined_rank(graph, memo, scan, query, skip, limit, join),
            walked_bits,
            "{query:?} {join:?} skip {skip} limit {limit}"
        );
    }
}

/// The differential: every battery query, every window, both indexes,
/// after every seeded round of writes — identical ids, order, scores.
#[test]
fn the_posting_scan_answers_what_the_document_walk_did() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX diff_all FOR (d:Doc) ON EACH [d.title, d.body]",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX diff_en FOR (d:Doc) ON EACH [d.title] \
         OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
    )
    .unwrap();
    let mut rng = Rng(0x5EED_51DE);
    for round in 0..4 {
        // The round's writes: fresh documents from the vocabulary, a list
        // value, an empty string, a null, a rewrite, a delete, and an
        // off-label document the index population excludes.
        let title = |rng: &mut Rng| {
            (0..1 + rng.below(3))
                .map(|_| rng.pick(WORDS).to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let body = |rng: &mut Rng| {
            (0..2 + rng.below(4))
                .map(|_| rng.pick(WORDS).to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        for i in 0..3 {
            let unique = format!("tok{round}_{i}");
            exec_autocommit(
                &g,
                &format!(
                    "CREATE (:Doc {{title: '{}', body: '{} {}', other: '{}'}})",
                    title(&mut rng),
                    body(&mut rng),
                    unique,
                    unique
                ),
            )
            .unwrap();
        }
        exec_autocommit(
            &g,
            "CREATE (:Doc {title: ['alpha', 'gamma'], body: 'bravo'})",
        )
        .unwrap();
        exec_autocommit(&g, "CREATE (:Doc {title: '', body: 'alpha'})").unwrap();
        exec_autocommit(&g, "CREATE (:Doc {body: 'alpha bravo'})").unwrap();
        exec_autocommit(&g, "CREATE (:Other {title: 'alpha', body: 'alpha'})").unwrap();
        exec_autocommit(
            &g,
            "MATCH (d:Doc) WHERE d.title CONTAINS 'kolleger' SET d.title = 'lamp alpha'",
        )
        .unwrap();
        exec_autocommit(
            &g,
            &format!(
                "MATCH (d:Doc) WHERE d.title STARTS WITH 'tok{round}_' AND d.other ENDS WITH '_1' \
                 REMOVE d.body"
            ),
        )
        .unwrap();
        if round == 2 {
            exec_autocommit(
                &g,
                "MATCH (d:Doc) WHERE d.title IS NULL WITH d LIMIT 1 DELETE d",
            )
            .unwrap();
        }
        let graph = ExecGraph::read(&g);
        let memo = CorpusMemo::new(&graph);
        for index_name in ["diff_all", "diff_en"] {
            let scan = resolve_analyzers(&graph, index_name, None).unwrap();
            let walk = WalkCorpus::build(&graph, &scan.detail, scan.analyzers.index);
            for query in QUERIES {
                for (skip, limit) in WINDOWS {
                    let posting = posting_rank(&graph, &memo, &scan, query, *skip, *limit);
                    let walked = walk_rank(&graph, &memo, &scan, &walk, query, *skip, *limit);
                    assert_eq!(
                        posting, walked,
                        "round {round} {index_name} {query:?} skip {skip} limit {limit}"
                    );
                    assert_pinned_streams_agree(
                        &graph, &memo, &scan, query, *skip, *limit, &walked,
                    );
                }
            }
        }
    }
}

/// The work pin: the scan scores exactly the documents its clauses
/// admit — an absent term none of them, a `df = k` term exactly `k` —
/// where the walk it replaced scored the whole population per query
/// whatever the term.
#[test]
fn the_scan_scores_only_the_admitted_documents() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX pin_ft FOR (d:Pin) ON EACH [d.text]",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "CREATE (:Pin {text: 'needle needle haystack'}), (:Pin {text: 'haystack'}), \
         (:Pin {text: 'haystack straw'}), (:Pin {text: 'straw'})",
    )
    .unwrap();
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let run = |query: &str| -> (usize, u64) {
        let scan = resolve_analyzers(&graph, "pin_ft", None).unwrap();
        let rows = rank(&memo, &graph, &scan, query, TopWindow::new(0, 10), &[]).unwrap();
        (rows.len(), take_docs_scored())
    };
    // A term no document holds: no rows, and no document scored.
    let (rows, scored) = run("zzqxv");
    assert_eq!((rows, scored), (0, 0));
    // A term one document holds — twice, which changes the score, not
    // the count.
    let (rows, scored) = run("needle");
    assert_eq!((rows, scored), (1, 1));
    // A term three documents hold.
    let (rows, scored) = run("haystack");
    assert_eq!((rows, scored), (3, 3));
    // A boolean query admits the intersection only.
    let (rows, scored) = run("haystack AND straw");
    assert_eq!((rows, scored), (1, 1));
    // An exact phrase scores only the documents where the terms occur adjacently.
    let (rows, scored) = run("\"needle haystack\"");
    assert_eq!((rows, scored), (1, 1));
    let (rows, scored) = run("\"straw haystack\"");
    assert_eq!((rows, scored), (0, 0));
    let (rows, scored) = run("\"needle zzqxv\"");
    assert_eq!((rows, scored), (0, 0));
    // Grouped queries and +/-/! modifiers still score only admitted documents.
    let (rows, scored) = run("(needle OR straw) AND haystack");
    assert_eq!((rows, scored), (2, 2));
    let (rows, scored) = run("+haystack -needle -straw");
    assert_eq!((rows, scored), (1, 1));
    let (rows, scored) = run("+haystack !(needle OR straw)");
    assert_eq!((rows, scored), (1, 1));
    let (rows, scored) = run("(zzqxv OR missing) AND haystack");
    assert_eq!((rows, scored), (0, 0));
}

/// ADR-0781 two-size work pin: second and later statements over an unchanged
/// store pay only the posting-list scan — zero graph-cache builds, zero
/// store reads for an absent term and `df = 1` term, and identical scored
/// document counts at 10x population size.
#[test]
fn second_statement_work_is_flat_across_index_sizes() {
    use relate_model::EntityKind;

    use crate::graph::{take_fulltext_corpus_builds, take_fulltext_corpus_serves};

    let measure = |label: &str, count: usize| {
        let g = Graph::default();
        exec_autocommit(
            &g,
            &format!("CREATE FULLTEXT INDEX ft_{label} FOR (d:{label}) ON EACH [d.text]"),
        )
        .unwrap();
        exec_autocommit(
            &g,
            &format!("CREATE (:{label} {{text: 'uniquetoken common'}})"),
        )
        .unwrap();
        exec_autocommit(
            &g,
            &format!(
                "UNWIND range(1, {}) AS i CREATE (:{label} {{text: 'common filler ' + toString(i)}})",
                count - 1
            ),
        )
        .unwrap();

        let _ = take_fulltext_corpus_builds(EntityKind::Node, &[label], &["text"], "standard");
        let _ = take_fulltext_corpus_serves(EntityKind::Node, &[label], &["text"], "standard");

        let run_stmt = |query: &str| {
            let graph = ExecGraph::read(&g);
            let memo = CorpusMemo::new(&graph);
            let scan = resolve_analyzers(&graph, &format!("ft_{label}"), None).unwrap();
            let _ = take_docs_scored();
            let rows = rank(&memo, &graph, &scan, query, TopWindow::new(0, 10), &[]).unwrap();
            (
                rows.len(),
                take_docs_scored(),
                take_fulltext_corpus_builds(EntityKind::Node, &[label], &["text"], "standard"),
                take_fulltext_corpus_serves(EntityKind::Node, &[label], &["text"], "standard"),
            )
        };

        // First statement warms the graph slot once.
        let warm = run_stmt("uniquetoken");
        assert_eq!(warm, (1, 1, 1, 1));

        // Second, third, fourth and fifth statements hit the graph cache:
        // zero builds, flat scored-document work across index sizes.
        let absent = run_stmt("zzqxv_absent");
        let rare = run_stmt("uniquetoken");
        let phrase = run_stmt("\"uniquetoken common\"");
        let grouped = run_stmt("+(uniquetoken OR zzqxv_absent) -filler");
        (absent, rare, phrase, grouped)
    };

    let (small_absent, small_rare, small_phrase, small_grouped) = measure("FtFlatSmall", 100);
    let (large_absent, large_rare, large_phrase, large_grouped) = measure("FtFlatLarge", 1_000);

    assert_eq!(small_absent, (0, 0, 0, 1));
    assert_eq!(large_absent, (0, 0, 0, 1));
    assert_eq!(small_rare, (1, 1, 0, 1));
    assert_eq!(large_rare, (1, 1, 0, 1));
    assert_eq!(small_phrase, (1, 1, 0, 1));
    assert_eq!(large_phrase, (1, 1, 0, 1));
    assert_eq!(small_grouped, (1, 1, 0, 1));
    assert_eq!(large_grouped, (1, 1, 0, 1));
}

/// Many-clause sums are order-sensitive in floating point: a query of
/// several boosted, repeated, field-qualified clauses over documents of
/// varied lengths and frequencies must add its addends in the walk's
/// exact order, so the scores agree to the last bit (the battery's
/// short queries add too few addends to tell a reordered fold apart).
#[test]
fn many_clause_sums_match_the_walk_bit_for_bit() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX bits_ft FOR (d:Bits) ON EACH [d.title, d.body]",
    )
    .unwrap();
    let mut rng = Rng(0xB175_0F5E);
    let text = |rng: &mut Rng, max: u64| {
        (0..1 + rng.below(max))
            .map(|_| rng.pick(WORDS).to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    for _ in 0..150 {
        let (title, body) = (text(&mut rng, 6), text(&mut rng, 30));
        exec_autocommit(
            &g,
            &format!("CREATE (:Bits {{title: '{title}', body: '{body}'}})"),
        )
        .unwrap();
    }
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let scan = resolve_analyzers(&graph, "bits_ft", None).unwrap();
    let walk = WalkCorpus::build(&graph, &scan.detail, scan.analyzers.index);
    let mut multi_addend_rows = 0;
    for _ in 0..80 {
        let query = (0..4 + rng.below(6))
            .map(|_| {
                let mut clause = rng.pick(WORDS).to_string();
                match rng.below(5) {
                    0 => clause = format!("title:{clause}"),
                    1 => clause = format!("body:{clause}"),
                    _ => {}
                }
                if rng.below(3) == 0 {
                    clause = format!("{clause}^{:.3}", 0.2 + 2.0 * rng.unit());
                }
                clause
            })
            .collect::<Vec<_>>()
            .join(" ");
        let posting = posting_rank(&graph, &memo, &scan, &query, 0, 400);
        let walked = walk_rank(&graph, &memo, &scan, &walk, &query, 0, 400);
        let bits = |rows: &[(i64, f64)]| -> Vec<(i64, u64)> {
            rows.iter().map(|&(id, s)| (id, s.to_bits())).collect()
        };
        assert_eq!(bits(&posting), bits(&walked), "{query:?}");
        multi_addend_rows += posting.len();
    }
    assert!(multi_addend_rows > 1000, "the battery must score real rows");
}
