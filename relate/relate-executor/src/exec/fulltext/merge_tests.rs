//! The merge rank's work pins: the PROFILE figures (`postings_read`,
//! `docs_scored`) every clause shape reports, derived by hand from the
//! fixture below. The answers themselves — ids, order, bit-identical
//! scores — are pinned against the per-document walk in `rank_tests`.

use super::corpus::CorpusMemo;
use super::leapfrog::Join;
use super::merge::HEAP_FROM;
use super::{rank, rank_joined, resolve_analyzers, take_docs_scored};
use crate::exec::candidates::TopWindow;
use crate::exec::profiling::fulltext_scan_counters;
use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;
use crate::overlay::ExecGraph;

#[test]
fn every_clause_shape_reports_its_documented_work() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE FULLTEXT INDEX wk FOR (d:W) ON EACH [d.text]").unwrap();
    // Documents 0..=5. Postings: alpha {0, 1}, beta {0, 2}, gamma {3},
    // alphabet {4}, alphas {5}.
    exec_autocommit(
        &g,
        "CREATE (:W {text: 'alpha beta'}), (:W {text: 'alpha'}), (:W {text: 'beta'}), \
         (:W {text: 'gamma'}), (:W {text: 'alphabet'}), (:W {text: 'alphas'})",
    )
    .unwrap();
    let graph = ExecGraph::read(&g);
    // Each clause reads the documents it matches; a document is scored once
    // the boolean algebra admits it.
    for (query, expected) in [
        // OR terms: df(alpha) + df(beta) read, the union of three scored.
        ("alpha beta", (4, 3)),
        // A repeated term is read once per clause and scores each document once.
        ("alpha alpha", (4, 2)),
        ("zzqxv", (0, 0)),
        ("alpha OR zzqxv", (2, 2)),
        // MUST: the intersection only.
        ("alpha AND beta", (4, 1)),
        // A MUST beside a SHOULD: the SHOULD is read, never admits.
        ("alpha AND beta gamma", (5, 1)),
        // MUST NOT subtracts; a lone MUST NOT admits nothing.
        ("alpha NOT beta", (4, 1)),
        ("NOT alpha", (2, 0)),
        // A boost changes the score, never the work.
        ("alpha^2 beta", (4, 3)),
        // Wildcard: the union of alpha, alphabet and alphas documents.
        ("alph*", (4, 4)),
        ("alph* AND beta", (6, 1)),
        // Fuzzy: alpha and its one-edit neighbour alphas.
        ("alpha~1", (3, 3)),
        // Phrase: only the document where the terms are adjacent.
        ("\"alpha beta\"", (1, 1)),
        ("\"beta alpha\"", (0, 0)),
        // Grouping parentheses and +/-/! modifiers: same leaf-read & admit work.
        ("alpha AND (missing OR absent)", (0, 0)),
        ("alpha AND (beta AND absent)", (0, 0)),
        ("alpha AND (missing OR (absent AND gamma))", (0, 0)),
        ("alpha AND (beta OR absent)", (4, 1)),
        ("alpha OR (missing AND absent)", (2, 2)),
        ("alpha AND (+beta -absent)", (4, 1)),
        ("alpha AND (\"beta alpha\" OR absent)", (0, 0)),
        // The required `gamma` (df 1) drives and seeks the group's lists:
        // one entry read, where the sequential merge read all five.
        ("(alpha OR beta) AND gamma", (1, 0)),
        // The required `beta` drives; the group's lists are read at its documents only.
        ("(alpha OR gamma) AND beta", (4, 1)),
        ("+alpha -beta", (4, 1)),
        ("+alpha !beta", (4, 1)),
        ("+(alpha beta) -beta", (6, 1)),
        ("-(alpha OR beta)", (4, 0)),
    ] {
        assert_eq!(work(&graph, "wk", query, Join::Cost), expected, "{query:?}");
    }
}

/// The scan-frontier path (`< HEAP_FROM` cursors) and the heap-indexed
/// frontier path (`>= HEAP_FROM` cursors) must produce identical document ids
/// and bit-identical scores on overlapping posting lists.
#[test]
fn scan_and_heap_frontiers_agree_across_the_cursor_threshold() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE FULLTEXT INDEX fh FOR (d:H) ON EACH [d.text]").unwrap();
    exec_autocommit(
        &g,
        "CREATE (:H {text: 'alpha gamma'}), (:H {text: 'alpha beta delta'}), \
         (:H {text: 'beta gamma'}), (:H {text: 'beta delta'}), \
         (:H {text: 'alpha beta gamma delta'}), (:H {text: 'gamma'})",
    )
    .unwrap();
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let scan = resolve_analyzers(&graph, "fh", None).unwrap();

    let bits = |query: &str| -> Vec<(i64, u64)> {
        rank(&memo, &graph, &scan, query, TopWindow::new(0, 100), &[])
            .unwrap()
            .into_iter()
            .map(|(id, score)| (id, score.to_bits()))
            .collect()
    };

    // Derive cursor counts on both sides of `HEAP_FROM`: 4 live cursors take
    // the linear scan path, and adding `pad_groups * 4` zero-boosted `Should`
    // clauses beside `Must` groups crosses `HEAP_FROM` onto the heap-indexed
    // path without altering admission or score bits.
    let base = "+(alpha OR beta)^2 +(gamma OR delta)";
    let base_cursors = 4;
    let pad_groups = HEAP_FROM.div_ceil(4);
    assert!(base_cursors < HEAP_FROM);
    assert!(base_cursors + pad_groups * 4 >= HEAP_FROM);
    let padding = " alpha^0 beta^0 gamma^0 delta^0".repeat(pad_groups);
    let heap_query = format!("{base}{padding}");

    let scan_rows = bits(base);
    let heap_rows = bits(&heap_query);
    assert_eq!(scan_rows.len(), 5);
    assert_eq!(scan_rows, heap_rows);
}

/// `(postings_read, docs_scored, ranked rows as (id, score bits))` of one
/// scan with the candidate stream pinned (`Join::Cost`: the cost comparison).
type Scanned = (u64, u64, Vec<(i64, u64)>);

fn scan_with(graph: &ExecGraph<'_>, index: &str, query: &str, join: Join) -> Scanned {
    let memo = CorpusMemo::new(graph);
    let scan = resolve_analyzers(graph, index, None).unwrap();
    let _ = take_docs_scored();
    let rows = rank_joined(
        &memo,
        graph,
        &scan,
        query,
        TopWindow::new(0, 5000),
        &[],
        join,
    )
    .unwrap();
    let counters = fulltext_scan_counters();
    let _ = take_docs_scored();
    let bits = rows.iter().map(|&(id, s)| (id, s.to_bits())).collect();
    (counters.postings_read, counters.docs_scored, bits)
}

/// 2000 documents: `common` in all, `needle` in 4 (`i % 500 = 7`), `twin`
/// in 4 others (`i % 500 = 8`), `pin` in 5 (`i % 400 = 7`), `half` in the
/// even ones and `odd` in the rest, `lone` in the last, `fuzza`/`fuzzb`
/// in 4 each (one edit from `fuzzz`), `edgein` in 182 and `edgeout` in 183
/// (the sides of the cost crossover against `common`), and a `title` field
/// the second index adds.
fn skewed_store() -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE FULLTEXT INDEX sk FOR (d:K) ON EACH [d.text]").unwrap();
    exec_autocommit(
        &g,
        "CREATE FULLTEXT INDEX sk2 FOR (d:K) ON EACH [d.text, d.title]",
    )
    .unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(0, 1999) AS i CREATE (:K {text: 'common' \
         + CASE WHEN i % 500 = 7 THEN ' needle' ELSE '' END \
         + CASE WHEN i % 400 = 7 THEN ' pin' ELSE '' END \
         + CASE WHEN i % 2 = 0 THEN ' half' ELSE '' END \
         + CASE WHEN i = 1999 THEN ' lone' ELSE '' END \
         + CASE WHEN i % 2 = 1 THEN ' odd' ELSE '' END \
         + CASE WHEN i % 500 = 8 THEN ' twin' ELSE '' END \
         + CASE WHEN i % 500 = 3 THEN ' fuzza' WHEN i % 500 = 4 THEN ' fuzzb' ELSE '' END \
         + CASE WHEN i % 11 = 0 THEN ' edgein edgeout' WHEN i = 1999 THEN ' edgeout' ELSE '' END, \
         title: CASE WHEN i % 500 = 7 THEN 'needle' ELSE 'common' END})",
    )
    .unwrap();
    g
}

/// The work an eligible, skewed AND reports on every spelling: the rarest
/// required list drives and the others are read at its documents only
/// (ADR-0951), where the sequential merge reads every list through. Each
/// row pins the answer to the sequential merge's, bit for bit.
#[test]
fn a_skewed_and_reads_only_what_the_rarest_list_reaches() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    for (query, expected, sequential) in [
        // The issue's shape: one needle entry per document it carries, and
        // the `common` entry at each - 8 of 2004.
        ("common AND needle", (8, 4), 2004),
        ("needle AND common", (8, 4), 2004),
        ("+common +needle", (8, 4), 2004),
        // `half` (even documents) never meets `needle` (odd): each round
        // reads one needle entry and one half entry, `common` none.
        ("common AND needle AND half", (8, 0), 3004),
        // Nested required groups and modifiers land on the same plan: the
        // three-way chase reads one entry per leaf per hop and `common`
        // only at the one surviving document.
        ("common AND (needle AND pin)", (9, 1), 2009),
        ("common AND (+needle +pin)", (9, 1), 2009),
        // A MUST NOT or SHOULD follower is read at the surviving documents
        // only: its seek overshoots to the next entry past each of them.
        ("common AND needle -pin", (12, 3), 2009),
        ("common AND needle half", (12, 4), 3004),
        ("common AND needle NOT half", (12, 4), 3004),
        // Boosts change the score, never the work.
        ("needle^2 AND common", (8, 4), 2004),
        ("common^3 AND needle^0.5", (8, 4), 2004),
        // The driver ends the scan: `lone` is one document, and `needle`
        // has none past it.
        ("common AND lone", (2, 1), 2001),
        ("needle AND lone", (1, 0), 5),
    ] {
        let (reads, scored, rows) = scan_with(&graph, "sk", query, Join::Cost);
        assert_eq!((reads, scored), expected, "{query:?}");
        let (seq_reads, _, seq_rows) = scan_with(&graph, "sk", query, Join::Sequential);
        assert_eq!(seq_reads, sequential, "{query:?} sequential");
        assert_eq!(rows, seq_rows, "{query:?}: ids, order and score bits");
    }
}

/// `(postings_read, docs_scored)` of one scan, the candidate stream pinned
/// (`Join::Cost`: the cost comparison).
fn work(graph: &ExecGraph<'_>, index: &str, query: &str, join: Join) -> (u64, u64) {
    let (reads, scored, _) = scan_with(graph, index, query, join);
    (reads, scored)
}

/// The cost comparison, not a ratio constant, picks the stream: against
/// `common` (2000 entries) a driver of 182 entries is the last one that
/// seeks cheaper than reading through (`d * (1 + log2 2000) < d + 2000`
/// fails from `d = 183`), a dense pair never leapfrogs, and equal-sized
/// lists drive from the first clause.
#[test]
fn the_cost_comparison_picks_the_stream() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    // Just inside the crossover: leapfrog, 182 driver + 182 `common` entries.
    assert_eq!(
        work(&graph, "sk", "edgein AND common", Join::Cost),
        (364, 182)
    );
    // Just past it: the sequential merge's 183 + 2000.
    assert_eq!(
        work(&graph, "sk", "edgeout AND common", Join::Cost),
        (2183, 183)
    );
    assert_eq!(
        work(&graph, "sk", "edgeout AND common", Join::Leapfrog),
        (366, 183)
    );
    // A dense control pair reads through whatever order it is written in.
    for query in [
        "half AND common",
        "common AND half",
        "odd AND half",
        "half odd",
    ] {
        assert_eq!(
            work(&graph, "sk", query, Join::Cost),
            work(&graph, "sk", query, Join::Sequential),
            "{query:?}"
        );
    }
    assert_eq!(
        work(&graph, "sk", "half AND common", Join::Cost),
        (3000, 1000)
    );
    // Equal document frequencies: the first clause drives (the tie rule),
    // so the two spellings chase differently, each deterministically. Both
    // lists are small enough that the gate reads them through (4 + 4), so
    // the pin forces the stream.
    assert_eq!(work(&graph, "sk", "needle AND twin", Join::Cost), (8, 0));
    assert_eq!(work(&graph, "sk", "twin AND needle", Join::Cost), (8, 0));
    assert_eq!(
        work(&graph, "sk", "needle AND twin", Join::Leapfrog),
        (8, 0)
    );
    assert_eq!(
        work(&graph, "sk", "twin AND needle", Join::Leapfrog),
        (7, 0)
    );
}

/// A required leaf that is several cursors (a fuzzy expansion) drives as the
/// union of its alternatives: a document only the second alternative
/// carries is still a candidate.
#[test]
fn a_fuzzy_driver_leaf_proposes_every_alternatives_documents() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    let (reads, scored, rows) = scan_with(&graph, "sk", "fuzzz~1 AND common", Join::Cost);
    assert_eq!((reads, scored), (16, 8));
    let (_, _, sequential) = scan_with(&graph, "sk", "fuzzz~1 AND common", Join::Sequential);
    assert_eq!(rows, sequential);
    let ids: Vec<i64> = rows.iter().map(|&(id, _)| id).collect();
    for fuzzb_doc in [4, 504, 1004, 1504] {
        assert!(ids.contains(&fuzzb_doc), "{fuzzb_doc} in {ids:?}");
    }
}

/// Shapes without a seekable required spine keep the sequential merge:
/// pinning leapfrog changes nothing for them, neither work nor answer.
#[test]
fn ineligible_shapes_keep_the_sequential_merge() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    for query in [
        "needle OR pin",
        "needle pin",
        "NOT needle",
        "common AND needl*",
        "needl* AND common",
        "\"common needle\" AND pin",
        "zzqxv AND common",
    ] {
        let sequential = scan_with(&graph, "sk", query, Join::Sequential);
        for join in [Join::Leapfrog, Join::Cost] {
            assert_eq!(
                scan_with(&graph, "sk", query, join),
                sequential,
                "{query:?} {join:?}"
            );
        }
    }
}

/// Shapes eligible on `common` alone (a group that requires no particular
/// leaf; a prohibited clause): a pinned leapfrog seeks the other lists and
/// answers identically, and the cost comparison, which would read the lists
/// through, is what keeps them off by default.
#[test]
fn eligible_shapes_the_cost_comparison_keeps_sequential() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    for query in ["common AND (needle OR half)", "common AND NOT needle"] {
        let sequential = scan_with(&graph, "sk", query, Join::Sequential);
        let leapfrog = scan_with(&graph, "sk", query, Join::Leapfrog);
        assert_eq!(sequential.2, leapfrog.2, "{query:?}");
        assert_eq!(
            work(&graph, "sk", query, Join::Cost),
            (sequential.0, sequential.1),
            "{query:?}"
        );
    }
}

/// A source that cannot seek (a wildcard union) is read up to each target:
/// `postings_read` counts every entry it yields on the way, not one per
/// target. `pi*` carries the five `pin` documents; four `needle` candidates
/// read them all (7, then 407 and 807, 1207, 1607) beside the four `needle`
/// entries.
#[test]
fn a_read_through_follower_counts_every_entry_it_reads() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    assert_eq!(work(&graph, "sk", "+needle pi*", Join::Leapfrog), (9, 4));
}

/// A leapfrog whose lists never meet still polls for cancellation: `half`
/// and `odd` interleave without sharing a document, so no document is ever
/// offered to the window (the old per-offer poll) yet the scan must stop
/// within a sampling window of the token being cancelled.
#[test]
fn a_matchless_leapfrog_observes_cancellation() {
    let g = skewed_store();
    // Warm the corpus on an uncancelled view, then scan under a cancelled one.
    scan_with(&ExecGraph::read(&g), "sk", "half AND odd", Join::Leapfrog);
    let token = relate_core::CancelToken::new();
    let graph = ExecGraph::read(&g).with_cancel(Some(&token));
    let memo = CorpusMemo::new(&graph);
    let scan = resolve_analyzers(&graph, "sk", None).unwrap();
    token.cancel();
    let err = rank_joined(
        &memo,
        &graph,
        &scan,
        "half AND odd",
        TopWindow::new(0, 10),
        &[],
        Join::Leapfrog,
    )
    .unwrap_err();
    assert!(matches!(err, relate_core::Error::Cancelled), "{err:?}");
    let reads = fulltext_scan_counters().postings_read;
    assert!(
        reads < 2 * crate::overlay::CANCEL_SAMPLE_INTERVAL as u64,
        "{reads} postings read before the poll"
    );
}

/// `(ranked rows as (id, score bits), postings_read)` of one scan restricted
/// to `ids`, the candidate stream pinned.
fn restricted_scan(
    memo: &CorpusMemo,
    graph: &ExecGraph<'_>,
    scan: &super::FulltextScan,
    query: &str,
    ids: &[i64],
    join: Join,
) -> (Vec<(i64, u64)>, u64) {
    let filters = [crate::exec::search_filters::PreparedSearchFilter::Ids {
        ids: ids.iter().copied().collect(),
    }];
    let _ = take_docs_scored();
    let rows = rank_joined(
        memo,
        graph,
        scan,
        query,
        TopWindow::new(0, 10),
        &filters,
        join,
    )
    .unwrap();
    let reads = fulltext_scan_counters().postings_read;
    let _ = take_docs_scored();
    (
        rows.into_iter().map(|(id, s)| (id, s.to_bits())).collect(),
        reads,
    )
}

/// A restricted stream counts the inner entries it walks to reach an allowed
/// document in the sequential frontier too, the same unit the leapfrog's
/// seeks report (ADR-0951): `comm*` reads its list through to document 1999
/// and the phrase reads its four to the end, beside the two ordinary seeks.
/// Both streams answer the same ids with bit-identical scores.
#[test]
fn a_restricted_frontier_counts_inner_reads_like_the_leapfrog() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let scan = resolve_analyzers(&graph, "sk", None).unwrap();
    // 1 lone + 1 common + 2000 `comm*` entries read through to document 1999.
    let wildcard = ("+lone +common comm*", 2002);
    // 1 lone + 1 common + the phrase's four entries read through.
    let phrase = ("+lone +common \"common needle\"", 6);
    for (query, expected) in [wildcard, phrase] {
        let sequential = restricted_scan(&memo, &graph, &scan, query, &[1999], Join::Sequential);
        assert_eq!(sequential.1, expected, "{query:?} sequential reads");
        assert_eq!(
            sequential,
            restricted_scan(&memo, &graph, &scan, query, &[1999], Join::Leapfrog),
            "{query:?}: ids, order, score bits and reads"
        );
    }
}

/// A restricted scan no required leaf can satisfy still reports the entries
/// its positioning read — the leapfrog stops with the same count, and the
/// ordinary lookahead beside it stays free.
#[test]
fn an_unsatisfiable_restricted_scan_reports_its_positioning_reads() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    let memo = CorpusMemo::new(&graph);
    let scan = resolve_analyzers(&graph, "sk", None).unwrap();
    // Document 1999 is odd, so `+half` has no allowed document: one `lone`
    // entry is read, `half` seeks past its list and reads none.
    let sequential = restricted_scan(
        &memo,
        &graph,
        &scan,
        "+lone +half",
        &[1999],
        Join::Sequential,
    );
    assert_eq!(sequential, (Vec::new(), 1));
    assert_eq!(
        sequential,
        restricted_scan(&memo, &graph, &scan, "+lone +half", &[1999], Join::Leapfrog)
    );
}

/// A mandatory group whose `Should` alternatives shrink to one live leaf
/// admits only through that leaf, so it joins the required spine and the
/// plain AND's seek applies: a boosted, nested or wildcard-dead alternative
/// still reads the two entries. Answers and score bits stay the sequential
/// merge's.
#[test]
fn a_mandatory_groups_only_live_alternative_drives_the_intersection() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    for query in [
        "common AND (lone OR missing)",
        "common AND (missing OR (lone OR absent))",
        "common AND (lone^2 OR absent)",
        // `miss*` matches no term: the group still has one live leaf.
        "common AND (lone OR miss*)",
        "common AND (lone OR absent) AND (needle OR missing)",
    ] {
        let sequential = scan_with(&graph, "sk", query, Join::Sequential);
        assert_eq!(scan_with(&graph, "sk", query, Join::Cost).2, sequential.2);
        assert_eq!(
            scan_with(&graph, "sk", query, Join::Leapfrog).2,
            sequential.2
        );
    }
    // The two-entry reads: the driver's entry and `common`'s at the surviving
    // document.
    for query in [
        "common AND (lone OR missing)",
        "common AND (missing OR (lone OR absent))",
        "common AND (lone^2 OR absent)",
        "common AND (lone OR miss*)",
    ] {
        assert_eq!(work(&graph, "sk", query, Join::Cost), (2, 1), "{query:?}");
    }
}

/// A mandatory OR group's live alternatives drive the intersection as one
/// union: the union's documents are the candidates and the required `common`
/// list is sought to them, once per candidate. Each row pins the answer to
/// the sequential merge's, bit for bit, and the reads to the alternatives'
/// entries plus one `common` seek per candidate.
#[test]
fn a_mandatory_or_group_drives_from_its_alternatives_union() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    for (index, query, expected) in [
        // `lone` (1 entry) and `needle` (4) union into five candidates.
        ("sk", "common AND (lone OR needle)", (10, 5)),
        // Two disjoint four-document alternatives: eight candidates.
        ("sk", "(needle OR twin) AND common", (16, 8)),
        // `half` admits only the even candidates; the union still drives.
        ("sk", "half AND (needle OR twin)", (12, 4)),
        // Document 7 carries both terms: nine entries union into eight.
        ("sk", "common AND (needle OR pin)", (17, 8)),
        // A boosted, dead-alternative group lands on the same union.
        ("sk", "+common +(pin^2 needle missing)^3", (17, 8)),
        // A repeated term opens its list twice: thirteen entries.
        ("sk", "common AND (needle OR needle^2 OR pin)", (21, 8)),
        // Two fields: each leaf unions its field cursors.
        ("sk2", "text:common AND (needle OR pin)", (21, 8)),
    ] {
        let sequential = scan_with(&graph, index, query, Join::Sequential);
        let actual = scan_with(&graph, index, query, Join::Cost);
        assert_eq!((actual.0, actual.1), expected, "{query:?}");
        assert_eq!(
            actual.2, sequential.2,
            "{query:?}: ids, order and score bits"
        );
        assert_eq!(
            scan_with(&graph, index, query, Join::Leapfrog).2,
            sequential.2,
            "{query:?}"
        );
    }
}

/// A mandatory OR group earns no seek when its union is dense or cannot
/// seek: a large union beside `common`, or a wildcard alternative, keeps the
/// sequential merge. Both answer what the leapfrog answers.
#[test]
fn a_dense_or_non_seekable_union_keeps_the_sequential_merge() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    for query in [
        // The union (1,004 entries) is no cheaper than reading through.
        "common AND (needle OR half)",
        // A wildcard alternative leaves the union off the spine.
        "common AND (lone* OR absent)",
    ] {
        let sequential = scan_with(&graph, "sk", query, Join::Sequential);
        assert_eq!(
            scan_with(&graph, "sk", query, Join::Cost),
            sequential,
            "{query:?}"
        );
        assert_eq!(
            scan_with(&graph, "sk", query, Join::Leapfrog).2,
            sequential.2,
            "{query:?}"
        );
    }
}

/// A lone live alternative that cannot seek is left off the spine rather
/// than making the whole query ineligible: the stated required leaves keep
/// the leapfrog they earned, and the answer is the sequential merge's.
#[test]
fn a_non_seekable_lone_live_alternative_keeps_the_stated_spine() {
    let g = skewed_store();
    let graph = ExecGraph::read(&g);
    // `twin*` matches a term but cannot seek; `edgein` and `common` still
    // justify the leapfrog (182 entries against 2,000).
    let query = "edgein AND common AND (twin* OR absent)";
    let sequential = scan_with(&graph, "sk", query, Join::Sequential);
    let cost = scan_with(&graph, "sk", query, Join::Cost);
    assert!(
        cost.0 < sequential.0,
        "the stated spine keeps the leapfrog: {cost:?} vs {sequential:?}"
    );
    assert_eq!(cost.2, sequential.2, "{query:?}: ids, order and score bits");
}
