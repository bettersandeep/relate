//! A clause keyword is a property name in schema DDL, as it is in
//! expressions (`RETURN n.BY`): `CYPHER 25 EXPLAIN` plans a representative
//! DDL form per index kind and the constraint form (7 of the parser unit
//! test's 16 forms: the remaining forms differ only in syntax the parser
//! tests cover, and each integration form costs one planning pass per
//! keyword), for every clause keyword spelling and a neutral control.

use crate::common;

use relate_parser::token::{lookup_keyword, CLAUSE_KEYWORDS};

use common::fixtures::connection;

#[test]
fn explain_ddl_accepts_keyword_property_names() {
    let forms: [fn(&str) -> String; 7] = [
        |p| format!("CREATE INDEX FOR (n:L) ON (n.{p})"),
        |p| format!("CREATE INDEX FOR ()-[r:T]-() ON (r.{p})"),
        |p| format!("CREATE TEXT INDEX FOR (n:L) ON (n.{p})"),
        |p| format!("CREATE FULLTEXT INDEX FOR (n:L) ON EACH [n.a, n.{p}]"),
        |p| format!("CREATE INDEX ON :L({p})"),
        |p| format!("CREATE CONSTRAINT FOR (n:L) REQUIRE n.{p} IS UNIQUE"),
        |p| format!("CREATE VECTOR INDEX FOR (n:L) ON (n.{p}) OPTIONS {{}}"),
    ];
    let mut words: Vec<String> = CLAUSE_KEYWORDS
        .iter()
        .map(|&ty| {
            let spelling = format!("{ty:?}");
            assert_eq!(lookup_keyword(&spelling), ty, "{spelling}");
            spelling
        })
        .collect();
    words.push("zz".to_string());
    let mut conn = connection();
    for form in forms {
        for word in &words {
            let statement = format!("CYPHER 25 EXPLAIN {}", form(word));
            if let Err(e) = conn.query(&statement) {
                panic!("{statement}: {e}");
            }
        }
    }
}
