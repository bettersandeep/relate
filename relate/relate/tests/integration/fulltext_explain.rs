//! Single-hit explanations compared with the public FULLTEXT ranking.
use crate::common;
use common::fixtures::connection;
use common::fulltext::{search_statement, AnalyzerOverride};
use common::rows::{assert_rejected, run};
use relate::Value;

fn docs() -> relate::Connection {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:Doc {title:'relate', body:'query'}), \
        (:Doc {title:'query', body:'relate'}), (:Other {title:'relate'})",
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title,n.body]",
    );
    c
}

/// The SEARCH prefix over `label` nodes, via the suite's one spelling.
fn search(label: &str, index: &str, query: &str, limit: u32) -> String {
    search_statement(label, index, query, AnalyzerOverride::Absent, limit)
}

fn float(value: &Value) -> f64 {
    let Value::Float(score) = value else {
        panic!("{value:?}")
    };
    *score
}

#[test]
fn swapped_fields_explain_the_two_to_one_ranking() {
    let mut c = docs();
    let rows = run(&mut c, &format!("{} SCORE AS ranked \
        CALL db.index.fulltext.explainNode('ft', 'title:relate^2 OR body:relate', n) \
        YIELD clause, field, term, tf, df, boost, fieldScore, contribution, score \
        RETURN n.title, clause, field, term, tf, df, boost, fieldScore, contribution, score, ranked \
        ORDER BY ranked DESC", search("Doc", "ft", "title:relate^2 OR body:relate", 2))).rows;
    assert_eq!(rows.len(), 2);
    for (row, (title, clause, field, boost)) in rows
        .iter()
        .zip([("relate", 1, "title", 2.0), ("query", 2, "body", 1.0)])
    {
        assert_eq!(row[0].as_string(), Some(title));
        assert_eq!(row[1], Value::Int(clause));
        assert_eq!(row[2].as_string(), Some(field));
        assert_eq!(row[3].as_string(), Some("relate"));
        assert_eq!(
            row[4..7],
            [Value::Int(1), Value::Int(1), Value::Float(boost)]
        );
        assert!((float(&row[7]) - 0.31506690025452055).abs() < 1e-15);
        assert_eq!(float(&row[7]) * boost, float(&row[8]));
        assert_eq!(row[8], row[9]);
        assert_eq!(float(&row[9]).to_bits(), float(&row[10]).to_bits());
    }
}

#[test]
fn repeated_terms_keep_clause_ordinals_and_field_statistics() {
    let mut c = docs();
    run(
        &mut c,
        "CREATE (:Doc {title:'relate relate', body:'relate query'}), (:Doc {body:'relate'})",
    );
    let rows = run(
        &mut c,
        &format!(
            "{} SCORE AS ranked \
        WITH n, ranked WHERE n.title = 'relate relate' \
        CALL db.index.fulltext.explainNode('ft','missing OR RELATE^1.7 OR title:relate', n) \
        YIELD clause, field, term, tf, df, boost, fieldScore, contribution, score \
        RETURN clause, field, term, tf, df, boost, fieldScore, contribution, score, ranked",
            search("Doc", "ft", "missing OR RELATE^1.7 OR title:relate", 4)
        ),
    )
    .rows;
    assert_eq!(rows.len(), 3);
    for (row, (clause, field, tf, df, boost)) in rows.iter().zip([
        (2, "title", 2, 2, 1.7),
        (2, "body", 1, 3, 1.7),
        (3, "title", 2, 2, 1.0),
    ]) {
        assert_eq!(row[0], Value::Int(clause));
        assert_eq!(row[1].as_string(), Some(field));
        assert_eq!(row[2].as_string(), Some("relate"));
        assert_eq!(
            row[3..6],
            [Value::Int(tf), Value::Int(df), Value::Float(boost)]
        );
        assert_eq!(float(&row[6]) * boost, float(&row[7]));
        assert_eq!(float(&row[8]).to_bits(), float(&row[9]).to_bits());
    }
    assert_eq!(
        (float(&rows[0][6]) + float(&rows[1][6])) * 1.7 + float(&rows[2][6]),
        float(&rows[0][8])
    );
}

#[test]
fn only_current_index_members_with_matches_have_rows() {
    let mut c = docs();
    let query = "MATCH (n) CALL db.index.fulltext.explainNode('ft','title:relate', n) \
                 YIELD score RETURN n.title, score";
    assert_eq!(run(&mut c, query).rows.len(), 1);
    c.begin().unwrap();
    run(
        &mut c,
        "MATCH (n:Doc {title:'relate'}) SET n.title = 'absent'",
    );
    assert!(run(&mut c, query).rows.is_empty());
    c.rollback().unwrap();
    assert_eq!(run(&mut c, query).rows.len(), 1);
    assert!(run(
        &mut c,
        "CALL db.index.fulltext.explainNode('ft','relate',null)"
    )
    .rows
    .is_empty());
}

#[test]
fn unsupported_shapes_are_errors_even_for_a_non_member() {
    let mut c = docs();
    for query in [
        "rel*",
        "relate~1",
        "\"relate query\"",
        "+relate",
        "foo AND bar",
        "foo NOT bar",
        "(foo OR bar)",
    ] {
        assert_rejected(&mut c, &format!("MATCH (n:Other) CALL db.index.fulltext.explainNode('ft','{query}',n) YIELD score RETURN score"), "exact");
    }
    run(
        &mut c,
        "CREATE FULLTEXT INDEX relFt FOR ()-[r:R]-() ON EACH [r.note]",
    );
    assert_rejected(&mut c, "MATCH (n:Doc) CALL db.index.fulltext.explainNode('relFt','relate',n) YIELD score RETURN score", "WrongIndexType");
    assert_rejected(
        &mut c,
        "CALL db.index.fulltext.explainNode('ft','relate',0)",
        "NODE",
    );
}

#[test]
fn the_index_analyzer_supplies_the_scored_term() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE FULLTEXT INDEX en FOR (n:Doc) ON EACH [n.body] \
        OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
    );
    run(&mut c, "CREATE (:Doc {body:'a refund was issued'})");
    let rows = run(
        &mut c,
        &format!(
            "{} SCORE AS ranked \
        CALL db.index.fulltext.explainNode('en', 'refunds', n) \
        YIELD term, score RETURN term, score, ranked",
            search("Doc", "en", "refunds", 1)
        ),
    )
    .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_string(), Some("refund"));
    assert_eq!(float(&rows[0][1]).to_bits(), float(&rows[0][2]).to_bits());
}

#[test]
fn a_large_explanation_obeys_the_expression_cap() {
    let mut c = common::fixtures::expression_capped(64 << 10);
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title]",
    );
    run(&mut c, "CREATE (:Doc {title:'relate'})");
    let query = |terms: &str| {
        format!(
            "MATCH (n:Doc) CALL db.index.fulltext.explainNode('ft','{terms}',n) \
        YIELD score RETURN count(score)"
        )
    };
    common::rows::refused_expression_cap(&mut c, &query(&"relate ".repeat(512)));
    assert_eq!(run(&mut c, &query("relate")).rows[0][0], Value::Int(1));
}

/// Differential: over a generated three-field corpus and every supported
/// query shape, the explained total is SEARCH's score to the bit, the same
/// nodes match, and the row contributions add up to that total.
#[test]
fn explained_totals_equal_search_scores_over_a_generated_corpus() {
    let mut c = connection();
    common::fulltext::generated_docs(
        &mut c,
        "gen",
        &["alpha", "beta", "gamma", "delta", "omega", "sigma"],
        4,
    );
    let mut explained_rows = 0;
    for query in [
        "alpha",
        "alpha beta",
        "alpha alpha^3 gamma",
        "title:alpha^2.5 OR body:beta",
        "tags:omega OR title:sigma^0.5 OR delta",
        "absent OR sigma^1.7 OR body:sigma",
    ] {
        let ranked = run(
            &mut c,
            &format!(
                "{} SCORE AS s RETURN n.id, s ORDER BY n.id",
                search("Doc", "gen", query, 100)
            ),
        )
        .rows;
        let rows = run(
            &mut c,
            &format!(
                "MATCH (n:Doc) CALL db.index.fulltext.explainNode('gen', '{query}', n) \
                 YIELD contribution, score RETURN n.id, contribution, score ORDER BY n.id"
            ),
        )
        .rows;
        explained_rows += rows.len();
        let mut at = 0;
        for hit in &ranked {
            let mut sum = 0.0;
            let mut total = None;
            while at < rows.len() && rows[at][0] == hit[0] {
                sum += float(&rows[at][1]);
                total = Some(float(&rows[at][2]));
                at += 1;
            }
            let total = total.unwrap_or_else(|| panic!("{query}: no rows for {:?}", hit[0]));
            assert_eq!(total.to_bits(), float(&hit[1]).to_bits(), "{query}");
            assert!((sum - total).abs() <= 1e-12 * total.max(1.0), "{query}");
        }
        assert_eq!(at, rows.len(), "{query}: a node SEARCH did not return");
    }
    assert!(explained_rows > 100);
}

#[test]
fn an_uncommitted_node_is_explained_like_search_sees_it() {
    let mut c = docs();
    c.begin().unwrap();
    run(&mut c, "CREATE (:Doc {title:'relate relate', body:'x'})");
    let rows = run(
        &mut c,
        &format!(
            "{} SCORE AS s \
         CALL db.index.fulltext.explainNode('ft', 'relate', n) YIELD tf, score \
         WHERE n.body = 'x' RETURN tf, score, s",
            search("Doc", "ft", "relate", 9)
        ),
    )
    .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Value::Int(2));
    assert_eq!(float(&rows[0][1]).to_bits(), float(&rows[0][2]).to_bits());
    c.rollback().unwrap();
}

#[test]
fn a_missing_or_non_fulltext_index_is_an_error() {
    let mut c = docs();
    run(&mut c, "CREATE INDEX plain FOR (n:Doc) ON (n.title)");
    for name in ["nope", "plain"] {
        assert_rejected(
            &mut c,
            &format!(
                "MATCH (n:Doc) CALL db.index.fulltext.explainNode('{name}','relate',n) \
                 YIELD score RETURN score"
            ),
            name,
        );
    }
}
