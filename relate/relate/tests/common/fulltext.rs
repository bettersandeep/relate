//! The fulltext test family's shared scaffolding, used by the fulltext
//! integration-test modules (`fulltext_search_semantics.rs`,
//! `fulltext_folding.rs`, `fulltext_query_strictness.rs`, and
//! `fulltext_phrases.rs`): the one spelling of each entry-point statement
//! (the SEARCH-clause prefix and the `queryNodes` call), the two
//! entry-point wrappers over them, the entry-point agreement helper, the
//! ranked-hit extractors, and the shared query-syntax rejection checks.

use super::rows::{assert_syntax_error, run, run_with_params};
use super::values::{params, string};

/// Every result row as a `(String, f64)` score pair — the ranked-hit
/// shape the fulltext test crates assert on (name plus score, best
/// first).
pub fn scored(result: &relate::QueryResult) -> Vec<(String, f64)> {
    result
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (relate::Value::String(name), relate::Value::Float(score)) => {
                (name.to_string(), *score)
            }
            other => panic!("expected (STRING, FLOAT), got {other:?}"),
        })
        .collect()
}

/// The names of scored hits in ranked order.
pub fn scored_names(hits: &[(String, f64)]) -> Vec<String> {
    hits.iter().map(|(name, _)| name.clone()).collect()
}

/// The names of scored hits, sorted — the order-free equality the
/// fulltext entry-point agreement checks use.
pub fn sorted_names(hits: &[(String, f64)]) -> Vec<String> {
    let mut names = scored_names(hits);
    names.sort();
    names
}

/// The `WITH ANALYZER` slot of a SEARCH clause in its three forms. A
/// NULL value is no override — the query follows the index's own
/// analyzer (ADR-0636) — but it is its own expression form, so it is a
/// variant beside the absent clause, not a spelling of it.
#[derive(Clone, Copy)]
pub enum AnalyzerOverride<'a> {
    /// No `WITH ANALYZER` clause.
    Absent,
    /// `WITH ANALYZER null`.
    Null,
    /// `WITH ANALYZER '<name>'`.
    Named(&'a str),
}

impl AnalyzerOverride<'_> {
    fn clause(self) -> String {
        match self {
            Self::Absent => String::new(),
            Self::Null => " WITH ANALYZER null".to_string(),
            Self::Named(name) => format!(" WITH ANALYZER '{name}'"),
        }
    }
}

/// How a SEARCH clause spells its query operand: a quoted literal, or the
/// `$q` parameter the caller binds. A spelling variant is a variant, not a
/// second statement template.
#[derive(Clone, Copy)]
pub enum QuerySource<'a> {
    /// `'<query>'` inline in the statement.
    Literal(&'a str),
    /// `$q`; the caller binds the parameter.
    Param,
}

impl QuerySource<'_> {
    fn operand(self) -> String {
        match self {
            Self::Literal(query) => format!("'{query}'"),
            Self::Param => "$q".to_string(),
        }
    }

    /// The parameter map this spelling needs for `query`: `$q` bound for
    /// `Param`, nothing for an inline literal.
    fn bindings(self, query: &str) -> std::collections::BTreeMap<String, relate::Value> {
        match self {
            Self::Literal(_) => Default::default(),
            Self::Param => params(&[("q", string(query))]),
        }
    }
}

/// The SEARCH-clause statement prefix for one fulltext query operand — the
/// one spelling of the clause the family issues; the caller appends its own
/// projection. `analyzer` is the `WITH ANALYZER` slot; `Absent` omits the
/// clause, so the query follows the index's own analyzer (ADR-0636).
pub fn search_statement_from(
    label: &str,
    index: &str,
    source: QuerySource<'_>,
    analyzer: AnalyzerOverride<'_>,
    limit: u32,
) -> String {
    let analyzer = analyzer.clause();
    let operand = source.operand();
    format!(
        "MATCH (n:{label}) \
         SEARCH n IN (FULLTEXT INDEX {index} FOR {operand}{analyzer} LIMIT {limit})"
    )
}

/// [`search_statement_from`] with the query spelled inline.
pub fn search_statement(
    label: &str,
    index: &str,
    query: &str,
    analyzer: AnalyzerOverride<'_>,
    limit: u32,
) -> String {
    search_statement_from(label, index, QuerySource::Literal(query), analyzer, limit)
}

/// `(id, score bits)` rows in answer order — the bit-identical differential
/// shape over a `RETURN id, score` projection.
pub fn score_bits(rows: &[Vec<relate::Value>]) -> Vec<(i64, u64)> {
    rows.iter()
        .map(|row| match (&row[0], &row[1]) {
            (relate::Value::Int(id), relate::Value::Float(s)) => (*id, s.to_bits()),
            other => panic!("expected (int id, float score), got {other:?}"),
        })
        .collect()
}

/// The `db.index.fulltext.queryNodes` statement prefix — the one spelling
/// of the procedure call; the caller appends its own projection. The
/// procedure has no analyzer form: the index's own analyzer always
/// analyzes its query.
pub fn procedure_statement(index: &str, query: &str) -> String {
    format!("CALL db.index.fulltext.queryNodes('{index}', '{query}')")
}

/// The SEARCH-clause scan of one fulltext query over `(label, index,
/// property)`: ranked `(name, score)` pairs, best first, name-ascending
/// within a score. `analyzer` is the `WITH ANALYZER` override; `None`
/// runs the index's own analyzer.
pub fn fulltext_search(
    c: &mut relate::Connection,
    label: &str,
    index: &str,
    property: &str,
    limit: u32,
    query: &str,
    analyzer: AnalyzerOverride<'_>,
) -> Vec<(String, f64)> {
    let result = run(
        c,
        &format!(
            "{} \
             SCORE AS score RETURN n.{property} AS name, score ORDER BY score DESC, name ASC",
            search_statement(label, index, query, analyzer, limit)
        ),
    );
    scored(&result)
}

/// The `db.index.fulltext.queryNodes` scan of the same query: every hit,
/// ranked the same way — no analyzer form exists on this side.
pub fn fulltext_procedure(
    c: &mut relate::Connection,
    index: &str,
    property: &str,
    query: &str,
) -> Vec<(String, f64)> {
    let result = run(
        c,
        &format!(
            "{} \
             YIELD node, score RETURN node.{property} AS name, score ORDER BY score DESC, name ASC",
            procedure_statement(index, query)
        ),
    );
    scored(&result)
}

/// The one entry-point-agreement policy of the fulltext test family: both
/// entry points must answer the same ranked `(name, score)` pairs. The
/// clause's `limit` is a paging window that must cover the query's whole
/// answer here — the procedure returns every hit — so a window too small
/// fails loudly instead of truncating the comparison. No analyzer slot:
/// the procedure has no `WITH ANALYZER` form, so an override cannot
/// agree. Returns the hits so a caller can read the scores; name-only
/// checks derive through [`scored_names`] (ranked) or [`sorted_names`]
/// (order-free).
pub fn fulltext_agree(
    c: &mut relate::Connection,
    label: &str,
    index: &str,
    property: &str,
    limit: u32,
    query: &str,
) -> Vec<(String, f64)> {
    let clause = fulltext_search(
        c,
        label,
        index,
        property,
        limit,
        query,
        AnalyzerOverride::Absent,
    );
    let procedure = fulltext_procedure(c, index, property, query);
    assert!(
        procedure.len() <= limit as usize,
        "{label} {index} {query}: LIMIT {limit} truncates the {} procedure hits",
        procedure.len()
    );
    assert_eq!(clause, procedure, "{label} {index} {query}");
    clause
}

/// Assert each `(query, expected)` pair returns the same sorted `property`
/// names through both the SEARCH clause and `queryNodes` on `(label, index)`.
pub fn assert_agree_on_both_paths(
    c: &mut relate::Connection,
    (label, index): (&str, &str),
    property: &str,
    limit: u32,
    cases: &[(&str, &[&str])],
) {
    for &(query, expected) in cases {
        assert_eq!(
            sorted_names(&fulltext_agree(c, label, index, property, limit, query)),
            expected,
            "{query}"
        );
    }
}

/// Run one rejected query through both the SEARCH clause and `queryNodes`,
/// asserting both fail with a typed syntax error, and return their errors.
fn syntax_errors_on_both_paths(
    c: &mut relate::Connection,
    (label, index): (&str, &str),
    query: &str,
) -> (relate::Error, relate::Error) {
    let search_err = c
        .query(&format!(
            "{} RETURN n.name",
            search_statement(label, index, query, AnalyzerOverride::Absent, 5)
        ))
        .expect_err(query);
    assert_syntax_error(&search_err);
    let proc_err = c
        .query(&format!(
            "{} YIELD node RETURN node.name",
            procedure_statement(index, query)
        ))
        .expect_err(query);
    assert_syntax_error(&proc_err);
    (search_err, proc_err)
}

/// Each query is a syntax error through the SEARCH clause and through
/// `queryNodes` on `(label, index)` — the shared rejection check of the
/// fulltext query-syntax test crates, over the same statement builders.
pub fn assert_syntax_error_on_both_paths(
    c: &mut relate::Connection,
    target: (&str, &str),
    queries: &[&str],
) {
    for query in queries {
        syntax_errors_on_both_paths(c, target, query);
    }
}

/// Each `(query, offending)` pair fails with a typed syntax error naming
/// `` `{offending}` `` on both the SEARCH clause and `queryNodes` (ADR-0805).
pub fn assert_syntax_error_naming_char_on_both_paths(
    c: &mut relate::Connection,
    target: (&str, &str),
    cases: &[(&str, char)],
) {
    for &(query, offending) in cases {
        let needle = format!("`{offending}`");
        let (search_err, proc_err) = syntax_errors_on_both_paths(c, target, query);
        assert!(
            search_err.to_string().contains(&needle),
            "{query} via SEARCH missing {needle}: {search_err}"
        );
        assert!(
            proc_err.to_string().contains(&needle),
            "{query} via queryNodes missing {needle}: {proc_err}"
        );
    }
}

/// One PROFILEd SEARCH over `label`'s fulltext `index` (`LIMIT 10`): the
/// scan's work facts and the `(n.id, score)` answer rows. A `Param` source
/// binds `query` as `$q`; a `Literal` source spells its own text inline.
pub fn profile_search(
    c: &mut relate::Connection,
    label: &str,
    index: &str,
    query: &str,
    source: QuerySource<'_>,
) -> (relate::FulltextScanCounters, Vec<Vec<relate::Value>>) {
    let text = format!(
        "PROFILE {} SCORE AS s RETURN n.id AS id, s",
        search_statement_from(label, index, source, AnalyzerOverride::Absent, 10)
    );
    let result = run_with_params(c, &text, source.bindings(query));
    (super::plan::fulltext_scan(&result), result.rows)
}

/// The seed of the generated fulltext corpus, so both differential suites
/// read the same documents for the same parameters.
const GENERATED_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Deterministic xorshift step so the generated corpus is reproducible.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// A space-joined sentence of `1..=max_words` words drawn from `words`.
fn sentence(state: &mut u64, words: &[&str], max_words: u64) -> String {
    let len = 1 + xorshift(state) % max_words;
    (0..len)
        .map(|_| words[(xorshift(state) % words.len() as u64) as usize])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the generated corpus the fulltext differential suites query: 60
/// `Doc` nodes carrying `id` and three sentence properties (`title`,
/// `body`, `tags`, each of up to `max_words` words from `words`), and the
/// three-field FULLTEXT index `index` over them, in property order.
pub fn generated_docs(c: &mut relate::Connection, index: &str, words: &[&str], max_words: u64) {
    let mut state = GENERATED_SEED;
    for id in 0..60 {
        let (title, body, tags) = (
            sentence(&mut state, words, max_words),
            sentence(&mut state, words, max_words),
            sentence(&mut state, words, max_words),
        );
        run(
            c,
            &format!("CREATE (:Doc {{id:{id}, title:'{title}', body:'{body}', tags:'{tags}'}})"),
        );
    }
    run(
        c,
        &format!("CREATE FULLTEXT INDEX {index} FOR (n:Doc) ON EACH [n.title, n.body, n.tags]"),
    );
}
