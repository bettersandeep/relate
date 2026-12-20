//! `db.index.fulltext.snippetNode`: marked excerpts and match spans for one
//! node, re-analyzed from the stored text with the index analyzer.
use crate::common;
use common::fixtures::connection;
use common::fulltext::{search_statement, AnalyzerOverride};
use common::rows::{assert_rejected, run};
use relate::Value;
use std::collections::BTreeSet;

const CALL: &str = "CALL db.index.fulltext.snippetNode";

fn docs() -> relate::Connection {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:Doc {title:'relate engine', body:'a query for relate and the engine'}), \
         (:Other {title:'relate'})",
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title, n.body]",
    );
    c
}

/// One snippet row: its field, snippet, and spans.
struct Hit {
    field: String,
    snippet: String,
    spans: Vec<(usize, usize)>,
}

fn spans_of(value: &Value) -> Vec<(usize, usize)> {
    let Value::List(spans) = value else {
        panic!("{value:?}")
    };
    spans
        .iter()
        .map(|span| {
            let Value::List(pair) = span else {
                panic!("{span:?}")
            };
            (
                pair[0].as_int().unwrap() as usize,
                pair[1].as_int().unwrap() as usize,
            )
        })
        .collect()
}

fn hits(c: &mut relate::Connection, call: &str) -> Vec<Hit> {
    run(
        c,
        &format!("{call} YIELD field, snippet, spans RETURN field, snippet, spans"),
    )
    .rows
    .iter()
    .map(|row| Hit {
        field: row[0].as_string().unwrap().to_owned(),
        snippet: row[1].as_string().unwrap().to_owned(),
        spans: spans_of(&row[2]),
    })
    .collect()
}

/// The hits of `query` on the one `Doc` node whose `title` is `title`.
fn hits_for(c: &mut relate::Connection, index: &str, query: &str, title: &str) -> Vec<Hit> {
    hits(
        c,
        &format!("MATCH (n:Doc {{title:'{title}'}}) {CALL}('{index}', '{query}', n)"),
    )
}

/// The stored text of `property` of the node titled `title`.
fn stored(c: &mut relate::Connection, property: &str, title: &str) -> String {
    let rows = run(
        c,
        &format!("MATCH (n:Doc {{title:'{title}'}}) RETURN n.{property}"),
    )
    .rows;
    rows[0][0].as_string().unwrap().to_owned()
}

fn marked<'t>(text: &'t str, hit: &Hit) -> Vec<&'t str> {
    hit.spans.iter().map(|&(s, e)| &text[s..e]).collect()
}

#[test]
fn the_registry_row_and_the_produced_cells_share_one_signature() {
    let mut c = docs();
    let rows = run(
        &mut c,
        "SHOW PROCEDURES YIELD name, signature WHERE name = 'db.index.fulltext.snippetNode' \
         RETURN name, signature",
    )
    .rows;
    assert_eq!(rows.len(), 1, "SHOW PROCEDURES gains exactly one row");
    let signature = rows[0][1].as_string().unwrap();
    for column in [
        "field :: STRING",
        "snippet :: STRING",
        "spans :: LIST<LIST<INTEGER>>",
    ] {
        assert!(signature.contains(column), "{signature}");
    }
    let result = run(
        &mut c,
        &format!("MATCH (n:Doc) {CALL}('ft', 'relate', n) YIELD field, snippet, spans RETURN field, snippet, spans"),
    );
    assert_eq!(
        common::rows::column_names(&result),
        ["field", "snippet", "spans"]
    );
    for row in &result.rows {
        assert!(matches!(&row[0], Value::String(_)));
        assert!(matches!(&row[1], Value::String(_)));
        assert!(matches!(&row[2], Value::List(_)));
    }
}

#[test]
fn one_row_per_matching_field_in_index_order_with_exact_spans() {
    let mut c = docs();
    let rows = hits_for(&mut c, "ft", "engine relate", "relate engine");
    assert_eq!(
        rows.iter().map(|h| h.field.as_str()).collect::<Vec<_>>(),
        ["title", "body"]
    );
    assert_eq!(rows[0].snippet, "<mark>relate</mark> <mark>engine</mark>");
    let body = stored(&mut c, "body", "relate engine");
    assert_eq!(marked(&body, &rows[1]), ["relate", "engine"]);
    assert_eq!(
        rows[1].snippet,
        "a query for <mark>relate</mark> and the <mark>engine</mark>"
    );
}

#[test]
fn a_field_qualifier_highlights_only_that_field() {
    let mut c = docs();
    let rows = hits_for(&mut c, "ft", "body:relate", "relate engine");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].field, "body");
    assert!(hits_for(&mut c, "ft", "nofield:relate", "relate engine").is_empty());
}

#[test]
fn every_boolean_shape_marks_the_same_leaf_terms() {
    let mut c = docs();
    let body = stored(&mut c, "body", "relate engine");
    let mut seen = BTreeSet::new();
    for query in [
        "relate engine",
        "relate OR engine",
        "relate AND engine",
        "+relate +engine",
        "(relate OR engine)^2",
        "relate^3 engine^0.5",
        "relate engine NOT absent",
        "relate engine -absent",
    ] {
        let rows = hits_for(&mut c, "ft", query, "relate engine");
        let body_row = rows.iter().find(|h| h.field == "body").unwrap();
        assert_eq!(marked(&body, body_row), ["relate", "engine"], "{query}");
        seen.insert(rows.len());
    }
    assert_eq!(seen, BTreeSet::from([2]));
}

#[test]
fn a_prohibited_clause_marks_nothing() {
    let mut c = docs();
    let body = stored(&mut c, "body", "relate engine");
    let rows = hits_for(&mut c, "ft", "relate NOT engine", "relate engine");
    let body_row = rows.iter().find(|h| h.field == "body").unwrap();
    assert_eq!(marked(&body, body_row), ["relate"]);
}

#[test]
fn unsupported_shapes_are_errors_even_for_a_non_member() {
    let mut c = docs();
    for query in [
        "rel*",
        "relate~1",
        "\"relate engine\"",
        "(relate OR \"a b\")",
        "x NOT re*",
    ] {
        assert_rejected(
            &mut c,
            &format!("MATCH (n:Other) {CALL}('ft', '{query}', n) YIELD field RETURN field"),
            "exact",
        );
    }
}

#[test]
fn null_arguments_and_non_members_have_no_rows() {
    let mut c = docs();
    for statement in [
        format!("{CALL}('ft', 'relate', null) YIELD field RETURN field"),
        format!("{CALL}('ft', null, null) YIELD field RETURN field"),
        format!("MATCH (n:Other) {CALL}('ft', 'relate', n) YIELD field RETURN field"),
        format!("MATCH (n:Doc) {CALL}('ft', 'absent', n) YIELD field RETURN field"),
        format!("MATCH (n:Doc) {CALL}('ft', 'NOT relate', n) YIELD field RETURN field"),
    ] {
        assert!(run(&mut c, &statement).rows.is_empty(), "{statement}");
    }
}

#[test]
fn typed_rejections() {
    let mut c = docs();
    run(
        &mut c,
        "CREATE FULLTEXT INDEX relFt FOR ()-[r:R]-() ON EACH [r.note]",
    );
    run(&mut c, "CREATE INDEX plain FOR (n:Doc) ON (n.title)");
    let node = "MATCH (n:Doc)";
    for (statement, needle) in [
        (
            format!("{node} {CALL}('relFt','relate',n)"),
            "WrongIndexType",
        ),
        (format!("{node} {CALL}('nope','relate',n)"), "nope"),
        (format!("{node} {CALL}('plain','relate',n)"), "plain"),
        (format!("{CALL}('ft','relate',0)"), "NODE"),
        (format!("{node} {CALL}('ft', 7, n)"), "STRING"),
        (format!("{node} {CALL}('ft','relate',n, 5)"), "MAP"),
        (
            format!("{node} {CALL}('ft','relate',n, {{bogus: 1}})"),
            "bogus",
        ),
        (
            format!("{node} {CALL}('ft','relate',n, {{fragmentSize: 0}})"),
            "positive INTEGER",
        ),
        (
            format!("{node} {CALL}('ft','relate',n, {{maxFragments: -1}})"),
            "positive INTEGER",
        ),
        (
            format!("{node} {CALL}('ft','relate',n, {{fragmentSize: 'x'}})"),
            "positive INTEGER",
        ),
        (
            format!("{node} {CALL}('ft','relate',n, {{preTag: 1}})"),
            "STRING",
        ),
        (
            format!("{node} {CALL}('ft','relate',n, {{analyzer: 'nonesuch'}})"),
            "nonesuch",
        ),
    ] {
        assert_rejected(
            &mut c,
            &format!("{statement} YIELD field RETURN field"),
            needle,
        );
    }
}

#[test]
fn options_shape_the_excerpt() {
    let mut c = connection();
    let long = format!("{} relate {}", "pad ".repeat(60), "tail ".repeat(60));
    run(
        &mut c,
        &format!("CREATE (:Doc {{title:'long', body:'{long}'}})"),
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body]",
    );
    let rows = hits(
        &mut c,
        &format!(
            "MATCH (n:Doc) {CALL}('ft', 'relate', n, \
             {{fragmentSize: 20, maxFragments: 1, preTag: '[[', postTag: ']]'}})"
        ),
    );
    assert_eq!(rows.len(), 1);
    assert!(rows[0].snippet.starts_with('…') && rows[0].snippet.ends_with('…'));
    assert!(rows[0].snippet.contains("[[relate]]"));
    assert!(rows[0].snippet.chars().count() <= 20 + 2 + "[[]]".len());
    let (start, end) = rows[0].spans[0];
    assert_eq!(&long[start..end], "relate");
    // An empty tag pair is a plain excerpt.
    let plain = hits(
        &mut c,
        &format!("MATCH (n:Doc) {CALL}('ft', 'relate', n, {{preTag: '', postTag: ''}})"),
    );
    assert!(!plain[0].snippet.contains('<'));
}

#[test]
fn source_text_is_escaped_and_only_the_markers_are_markup() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:Doc {title:'x', body:'a <b>relate</b> & \"q\" tail'})",
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body]",
    );
    let rows = hits_for(&mut c, "ft", "relate", "x");
    assert_eq!(
        rows[0].snippet,
        "a &lt;b&gt;<mark>relate</mark>&lt;/b&gt; &amp; &quot;q&quot; tail"
    );
}

/// A connection holding one `Doc` titled `t` with `body`, FULLTEXT-indexed
/// as `ft` under `analyzer`.
fn analyzed(analyzer: &str, body: &str) -> relate::Connection {
    let mut c = connection();
    run(
        &mut c,
        &format!(
            "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body] \
             OPTIONS {{indexConfig: {{`fulltext.analyzer`: '{analyzer}'}}}}"
        ),
    );
    run(
        &mut c,
        &format!("CREATE (:Doc {{title:'t', body:'{body}'}})"),
    );
    c
}

#[test]
fn the_english_analyzer_marks_the_original_surface_form() {
    let mut c = analyzed("english", "The Refunds were issued; refunding stops");
    let rows = hits_for(&mut c, "ft", "refund", "t");
    let body = stored(&mut c, "body", "t");
    assert_eq!(marked(&body, &rows[0]), ["Refunds", "refunding"]);
}

#[test]
fn the_folding_analyzer_marks_the_unfolded_original() {
    let mut c = analyzed("standard-folding", "un Résumé de ﬁne İstanbul");
    let body = stored(&mut c, "body", "t");
    let rows = hits_for(&mut c, "ft", "resume fine stanbul", "t");
    assert_eq!(marked(&body, &rows[0]), ["Résumé", "ﬁne", "stanbul"]);
    // The `İ` lowercases to two chars; the span after it still slices exactly.
    let rows = hits_for(&mut c, "ft", "istanbul OR stanbul", "t");
    assert_eq!(marked(&body, &rows[0]), ["stanbul"]);
}

#[test]
fn the_cjk_analyzer_marks_both_ideographs_of_a_bigram() {
    let mut c = analyzed("cjk", "全球数据库系统 ok");
    let body = stored(&mut c, "body", "t");
    let rows = hits_for(&mut c, "ft", "数据 OR 据库", "t");
    // Two overlapping bigrams are one marked run.
    assert_eq!(marked(&body, &rows[0]), ["数据库"]);
    assert_eq!(rows[0].snippet, "全球<mark>数据库</mark>系统 ok");
    let rows = hits_for(&mut c, "ft", "数据", "t");
    assert_eq!(marked(&body, &rows[0]), ["数据"]);
}

#[test]
fn a_string_list_property_yields_one_row_per_matching_element() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:Doc {title:'t', tags:['alpha beta', 'gamma', 'beta alpha']})",
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.tags]",
    );
    let rows = hits_for(&mut c, "ft", "alpha", "t");
    assert_eq!(
        rows.iter().map(|h| h.snippet.as_str()).collect::<Vec<_>>(),
        ["<mark>alpha</mark> beta", "beta <mark>alpha</mark>"]
    );
    assert_eq!(rows[1].spans, [(5, 10)]);
}

#[test]
fn an_uncommitted_write_is_highlighted_like_search_sees_it() {
    let mut c = docs();
    let call = format!("MATCH (n:Doc) {CALL}('ft', 'relate', n) YIELD snippet RETURN snippet");
    assert_eq!(run(&mut c, &call).rows.len(), 2);
    c.begin().unwrap();
    run(
        &mut c,
        "MATCH (n:Doc) SET n.title = 'gone', n.body = 'now only Relate here'",
    );
    let rows = run(&mut c, &call).rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0][0].as_string(),
        Some("now only <mark>Relate</mark> here")
    );
    c.rollback().unwrap();
    assert_eq!(run(&mut c, &call).rows.len(), 2);
}

#[test]
fn after_search_the_call_composes_with_the_ranked_node() {
    let mut c = docs();
    let rows = run(
        &mut c,
        &format!(
            "{} SCORE AS s CALL db.index.fulltext.snippetNode('ft', 'relate', n) \
             YIELD field, snippet RETURN n.title, field, snippet, s",
            search_statement("Doc", "ft", "relate", AnalyzerOverride::Absent, 5)
        ),
    )
    .rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][1].as_string(), Some("title"));
    assert!(matches!(rows[0][3], Value::Float(_)));
}

#[test]
fn the_excerpt_and_spans_are_bounded_by_the_options_not_the_text() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body]",
    );
    for words in [1_000, 100_000] {
        run(&mut c, "MATCH (n:Doc) DELETE n");
        run(
            &mut c,
            &format!(
                "CREATE (:Doc {{title:'t', body:'{}'}})",
                "relate ".repeat(words)
            ),
        );
        let rows = hits_for(&mut c, "ft", "relate", "t");
        assert_eq!(rows.len(), 1);
        // Default options: three fragments of at most 150 characters.
        assert!(
            rows[0].snippet.len() < 3 * (150 * 3 + 64),
            "{}",
            rows[0].snippet.len()
        );
        assert!(rows[0].spans.len() <= 3 * 150, "{}", rows[0].spans.len());
    }
}

#[test]
fn a_large_output_obeys_the_expression_cap() {
    let mut c = common::fixtures::expression_capped(256 << 10);
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body]",
    );
    run(
        &mut c,
        &format!(
            "CREATE (:Doc {{title:'t', body:'{}'}})",
            "hit ".repeat(20_000)
        ),
    );
    let call = |options: &str| {
        format!("MATCH (n:Doc) {CALL}('ft', 'hit', n, {options}) YIELD spans RETURN size(spans)")
    };
    common::rows::refused_expression_cap(
        &mut c,
        &call("{fragmentSize: 10000000, maxFragments: 1}"),
    );
    assert!(run(&mut c, &call("{}")).rows[0][0].as_int().unwrap() > 0);
}

/// Differential: over a generated corpus and every flat-OR query shape,
/// the `(field, term)` pairs the snippet marks are exactly the pairs
/// `explainNode` reports for the same node and query.
#[test]
fn the_marked_field_term_set_equals_what_explain_node_reports() {
    let mut c = connection();
    common::fulltext::generated_docs(
        &mut c,
        "gen",
        &["Alpha", "beta", "GAMMA", "delta", "omega", "sigma"],
        5,
    );
    let mut compared = 0;
    for query in [
        "alpha",
        "alpha beta",
        "alpha^3 gamma",
        "title:alpha^2.5 OR body:beta",
        "tags:omega OR title:sigma^0.5 OR delta",
        "absent OR sigma^1.7 OR body:sigma",
    ] {
        let explained = run(
            &mut c,
            &format!(
                "MATCH (n:Doc) CALL db.index.fulltext.explainNode('gen', '{query}', n) \
                 YIELD field, term RETURN n.id, field, term"
            ),
        )
        .rows;
        let mut expected = BTreeSet::new();
        for row in &explained {
            expected.insert((
                row[0].as_int().unwrap(),
                row[1].as_string().unwrap().to_owned(),
                row[2].as_string().unwrap().to_owned(),
            ));
        }
        let snippets = run(
            &mut c,
            &format!(
                "MATCH (n:Doc) CALL db.index.fulltext.snippetNode('gen', '{query}', n, \
                 {{fragmentSize: 100000, maxFragments: 100000}}) \
                 YIELD field, spans RETURN n.id, n.title, n.body, n.tags, field, spans"
            ),
        )
        .rows;
        let mut actual = BTreeSet::new();
        for row in &snippets {
            let field = row[4].as_string().unwrap();
            let text = [("title", &row[1]), ("body", &row[2]), ("tags", &row[3])]
                .into_iter()
                .find_map(|(name, value)| (name == field).then_some(value))
                .unwrap_or_else(|| panic!("unexpected field {field}"))
                .as_string()
                .unwrap();
            for (start, end) in spans_of(&row[5]) {
                for term in text[start..end].split_whitespace() {
                    actual.insert((
                        row[0].as_int().unwrap(),
                        field.to_owned(),
                        term.to_lowercase(),
                    ));
                }
            }
        }
        compared += expected.len();
        assert_eq!(actual, expected, "{query}");
    }
    assert!(compared > 100);
}

/// The `docs/reference/cypher-syntax.md` example, statement for statement.
#[test]
fn the_documented_example_runs() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:Doc {title:'Refunds', body:'The refunds were issued after a long review of the order and its refunding rules'})",
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title, n.body] \
         OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
    );
    let rows = hits(
        &mut c,
        &format!("MATCH (n:Doc) {CALL}('ft', 'refund', n, {{fragmentSize: 40, maxFragments: 2}})"),
    );
    assert_eq!(rows[0].field, "title");
    assert_eq!(rows[0].snippet, "<mark>Refunds</mark>");
    assert_eq!(rows[1].field, "body");
    assert_eq!(
        rows[1].snippet,
        "The <mark>refunds</mark> were issued after a long rev… …r and its <mark>refunding</mark> rules"
    );
    let body = stored(&mut c, "body", "Refunds");
    assert_eq!(marked(&body, &rows[1]), ["refunds", "refunding"]);
}
