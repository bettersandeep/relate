use super::*;
use relate_names::SmallName;

#[test]
fn test_parse_delete() {
    let stmt = parse("MATCH (n) DELETE n").unwrap();
    assert_eq!(stmt.clauses.len(), 2);
    match &stmt.clauses[1] {
        Clause::Delete(d) => {
            assert!(!d.detach);
            assert_eq!(d.expressions.len(), 1);
        }
        _ => panic!("expected delete"),
    }
}

#[test]
fn test_parse_detach_delete() {
    let stmt = parse("MATCH (n) DETACH DELETE n").unwrap();
    match &stmt.clauses[1] {
        Clause::Delete(d) => {
            assert!(d.detach);
        }
        _ => panic!("expected delete"),
    }
}

#[test]
fn test_parse_nodetach_delete() {
    // CIP-122: NODETACH DELETE is semantically a plain (non-detaching)
    // delete -- same as omitting the keyword.
    let stmt = parse("MATCH (n) NODETACH DELETE n").unwrap();
    match &stmt.clauses[1] {
        Clause::Delete(d) => {
            assert!(!d.detach);
            assert_eq!(d.expressions.len(), 1);
        }
        _ => panic!("expected delete"),
    }
}

#[test]
fn test_parse_nodetach_delete_case_insensitive() {
    let stmt = parse("MATCH (n) nodetach delete n").unwrap();
    match &stmt.clauses[1] {
        Clause::Delete(d) => assert!(!d.detach),
        _ => panic!("expected delete"),
    }
}

#[test]
fn test_parse_nodetach_still_usable_as_identifier() {
    // NODETACH is a contextual keyword, only meaningful directly before
    // DELETE -- it must remain usable as an ordinary variable name.
    let stmt = parse("MATCH (nodetach:Person) RETURN nodetach.name AS name").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(m) => match &m.pattern[0].elements[0] {
            PatternElement::Node(np) => {
                assert_eq!(np.variable, Some("nodetach".into()));
            }
            _ => panic!("expected node pattern"),
        },
        _ => panic!("expected match"),
    }
}

#[test]
fn test_parse_detach_nodetach_combo_is_error() {
    // Syntax restricts to `DETACH | NODETACH` (an "or") -- combining
    // both keywords on one DELETE is invalid.
    assert!(parse("MATCH (n) DETACH NODETACH DELETE n").is_err());
}

#[test]
fn test_parse_nodetach_without_delete_is_error() {
    assert!(parse("MATCH (n) NODETACH RETURN n").is_err());
}

#[test]
fn test_parse_set() {
    let stmt = parse("MATCH (n) SET n.name = 'Alice', n:Person").unwrap();
    match &stmt.clauses[1] {
        Clause::Set(s) => {
            assert_eq!(s.items.len(), 2);
            // First item: property set
            assert!(matches!(s.items[0].kind, SetItemKind::Property { .. }));
            // Second item: label set
            assert_eq!(
                s.items[1].kind,
                SetItemKind::Labels(LabelSet {
                    variable: "n".into(),
                    labels: vec![LabelExpr::Label("Person".into())],
                    syntax: LabelSetSyntax::Colon,
                })
            );
        }
        _ => panic!("expected set"),
    }
}

#[test]
fn test_parse_remove() {
    let stmt = parse("MATCH (n) REMOVE n.name, n:Person").unwrap();
    match &stmt.clauses[1] {
        Clause::Remove(r) => {
            assert_eq!(r.items.len(), 2);
        }
        _ => panic!("expected remove"),
    }
}

#[test]
fn test_parse_return_with_alias() {
    let stmt = parse("MATCH (n) RETURN n.name AS name").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => {
            assert_eq!(r.items[0].alias, Some("name".into()));
        }
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_order_by() {
    let stmt = parse("MATCH (n) RETURN n ORDER BY n.name DESC").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => {
            assert_eq!(r.order_by.len(), 1);
            assert!(r.order_by[0].descending);
        }
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_skip_limit() {
    let stmt = parse("MATCH (n) RETURN n SKIP 5 LIMIT 10").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => {
            assert!(r.skip.is_some());
            assert!(r.limit.is_some());
        }
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_with() {
    let stmt = parse("MATCH (n) WITH n.name AS name WHERE name = 'Alice' RETURN name").unwrap();
    match &stmt.clauses[1] {
        Clause::With(w) => {
            assert_eq!(w.items.len(), 1);
            assert!(w.where_expr.is_some());
        }
        _ => panic!("expected with"),
    }
}

#[test]
fn test_parse_unwind() {
    let stmt = parse("UNWIND [1, 2, 3] AS x RETURN x").unwrap();
    match &stmt.clauses[0] {
        Clause::Unwind(u) => {
            assert_eq!(u.alias, "x");
        }
        _ => panic!("expected unwind"),
    }
}

#[test]
fn clause_starter_table_covers_the_dispatch() {
    // `CLAUSE_STARTER_TOKENS` (token.rs) is the derived clause-starter
    // vocabulary every lookahead consults; the grammar authority is the
    // clause dispatch (`parse_clause_inner`). This pin keeps the table on
    // the dispatch's side: every table row's keyword, alone at clause
    // position, parses *past* the dispatch (its clause body fails with a
    // clause-specific error) -- never the dispatch's default
    // `unexpected token` arm. A row the dispatch does not handle fails
    // here; the reverse direction (a dispatch arm without a row) is the
    // review discipline the round-5 LOAD/DROP drift motivated the table
    // for.
    use crate::token::CLAUSE_STARTER_TOKENS;
    for ty in CLAUSE_STARTER_TOKENS {
        let spelling = format!("{ty:?}").to_lowercase();
        let generic = format!("unexpected token {spelling:?}");
        if let Err(err) = parse(&spelling) {
            assert_ne!(
                err.message, generic,
                "{spelling} is in the starter table but not the clause dispatch"
            );
        }
    }
}

#[test]
fn test_parse_union() {
    let stmt = parse("MATCH (n:A) RETURN n UNION MATCH (n:B) RETURN n").unwrap();
    assert!(stmt.union.is_some());
    assert!(!stmt.union.as_ref().unwrap().all);
}

#[test]
fn test_parse_union_all() {
    let stmt = parse("MATCH (n:A) RETURN n UNION ALL MATCH (n:B) RETURN n").unwrap();
    assert!(stmt.union.as_ref().unwrap().all);
}

#[test]
fn test_parse_union_distinct() {
    // `UNION DISTINCT` is a synonym of plain UNION's set
    // semantics -- represented identically as `all: false` so the
    // existing ALL/non-ALL consistency check rejects mixing it with
    // `UNION ALL` for free.
    let stmt = parse("MATCH (n:A) RETURN n UNION DISTINCT MATCH (n:B) RETURN n").unwrap();
    assert!(!stmt.union.as_ref().unwrap().all);
}

#[test]
fn test_parse_union_distinct_chain_mixed_with_plain_union() {
    // A RegularQuery may freely mix
    // plain UNION and UNION DISTINCT throughout.
    let stmt = parse("RETURN 1 AS x UNION DISTINCT RETURN 2 AS x UNION RETURN 3 AS x").unwrap();
    assert!(!stmt.union.as_ref().unwrap().all);
    let second = &stmt.union.as_ref().unwrap().statement;
    assert!(!second.union.as_ref().unwrap().all);
}

#[test]
fn test_parse_optional_match() {
    let stmt = parse("OPTIONAL MATCH (n) RETURN n").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(m) => assert!(m.optional),
        _ => panic!("expected match"),
    }
}

// ---- CIP-79: USING INDEX/JOIN/SCAN planner hints ----

#[test]
fn test_using_index_hint_is_parsed_and_ignored() {
    let stmt =
        parse("MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = 30 RETURN n").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(m) => {
            assert!(m.where_expr.is_some());
            // The plain spelling carries its own kind and renders it
            // back. It has no row in the typed table below: its bare
            // introducer word already is the hint, so only the typed
            // kinds have a missing-INDEX refusal and a shared row set.
            assert_eq!(m.using_index.len(), 1);
            assert_eq!(m.using_index[0].kind, IndexHintKind::Index);
            assert_eq!(m.using_index[0].kind.as_written(), "INDEX");
        }
        other => panic!("expected Match clause, got {other:?}"),
    }
    // `USING INDEX SEEK` records its own kind variant on the plain spelling.
    let seek_stmt = parse("MATCH (n:Person) USING INDEX SEEK n:Person(age) RETURN n").unwrap();
    match &seek_stmt.clauses[0] {
        Clause::Match(m) => {
            assert_eq!(m.using_index.len(), 1);
            assert_eq!(m.using_index[0].kind, IndexHintKind::IndexSeek);
            assert_eq!(m.using_index[0].kind.as_written(), "INDEX SEEK");
        }
        other => panic!("expected Match clause, got {other:?}"),
    }
}

/// One row per typed index-hint spelling: (bare introducer word, query,
/// kind, kind-as-written) — the typed vocabulary stated once and shared
/// by the typed-kind tests below (parse-with-kind, the missing-INDEX
/// refusal, the multi-property tail), so a new kind adds a row here and
/// every test picks it up. The plain `INDEX` spelling has no row — its
/// bare introducer word already is the hint — and is pinned in
/// `test_using_index_hint_is_parsed_and_ignored` above.
const TYPED_INDEX_HINTS: [(&str, &str, IndexHintKind, &str); 3] = [
    (
        "RANGE",
        "MATCH (n:Person) USING RANGE INDEX n:Person(age) WHERE n.age = 30 RETURN n",
        IndexHintKind::RangeIndex,
        "RANGE INDEX",
    ),
    // The LABS-1608 repro's shape (a CONTAINS predicate).
    (
        "TEXT",
        "MATCH (n:L1) USING TEXT INDEX n:L1(p1) WHERE n.p1 CONTAINS 'a' RETURN n",
        IndexHintKind::TextIndex,
        "TEXT INDEX",
    ),
    // The REL8-3187 repro's shape (a point equality predicate).
    (
        "POINT",
        "MATCH (n:PtC) USING POINT INDEX n:PtC(v) WHERE n.v = point({x: 1.0, y: 2.0}) RETURN n",
        IndexHintKind::PointIndex,
        "POINT INDEX",
    ),
];

/// The typed index hints — `USING RANGE INDEX`, `USING TEXT INDEX`, and
/// `USING POINT INDEX` — parse into the same index-hint list with their
/// kind recorded.
#[test]
fn test_typed_index_hints_are_parsed_with_their_kind() {
    let assert_kind = |query: &str, kind: IndexHintKind, as_written: &str| {
        let stmt = parse(query).unwrap();
        match &stmt.clauses[0] {
            Clause::Match(m) => {
                assert_eq!(m.using_index.len(), 1, "{query}");
                assert_eq!(m.using_index[0].kind, kind, "{query}");
                assert_eq!(m.using_index[0].kind.as_written(), as_written, "{query}");
            }
            other => panic!("{query}: expected Match clause, got {other:?}"),
        }
    };
    for (_, query, kind, as_written) in TYPED_INDEX_HINTS {
        assert_kind(query, kind, as_written);
    }
    // Lowercase typed hint spelling parses identically.
    assert_kind(
        "MATCH (n:PtC) using point index n:PtC(v) WHERE n.v = point({x: 1, y: 2}) RETURN n",
        IndexHintKind::PointIndex,
        "POINT INDEX",
    );
}

/// A typed spelling without its INDEX word names no hint — the parser's
/// own refusal at the missing keyword, not the Display rendering (which
/// echoes the source line and caret).
#[test]
fn test_typed_index_hint_without_the_index_word_is_rejected() {
    for (introducer, _, _, _) in TYPED_INDEX_HINTS {
        let error = parse(&format!(
            "MATCH (n:Person) USING {introducer} n:Person(age) RETURN n"
        ))
        .unwrap_err();
        assert!(
            error.message.starts_with("expected INDEX"),
            "{introducer}: the error should name the missing INDEX: {}",
            error.message
        );
    }
}

/// An unknown introducer word after USING is refused naming every kind,
/// POINT INDEX included — the fallthrough's expected-list rendering.
#[test]
fn test_unknown_using_introducer_lists_every_kind() {
    let error = parse("MATCH (n:Person) USING bogus n:Person(age) RETURN n").unwrap_err();
    assert!(
        error
            .message
            .contains("INDEX, RANGE INDEX, TEXT INDEX, POINT INDEX, JOIN, or SCAN after USING"),
        "the rendered list names every kind: {}",
        error.message
    );
}

/// The multi-property tail parses for the typed spellings too — the
/// plain INDEX hint's own tail shape, shared by every kind.
#[test]
fn test_typed_index_hint_multi_property_tail_parses() {
    for (_, _, _, as_written) in TYPED_INDEX_HINTS {
        assert!(
            parse(&format!(
                "MATCH (n:Person) USING {as_written} n:Person(name, age) \
                 WHERE n.age = 30 RETURN n"
            ))
            .is_ok(),
            "{as_written}"
        );
    }
}

#[test]
fn test_using_scan_is_parsed_and_join_hints_are_retained() {
    assert!(parse("MATCH (n:Person) USING SCAN n:Person RETURN n").is_ok());
    // The JOIN hints are retained, one per `USING JOIN ON`, keys in
    // written order: the planner never fulfils one, so the plan-time
    // notification reports each.
    let stmt =
        parse("MATCH (a:A), (b:B) USING JOIN ON a, b WHERE a.id = b.id RETURN a, b").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(m) => {
            let keys = m
                .using_join
                .iter()
                .map(|hint| {
                    hint.variables
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            assert_eq!(keys, [vec!["a".to_string(), "b".to_string()]]);
        }
        other => panic!("expected Match clause, got {other:?}"),
    }
}

#[test]
fn test_using_join_without_on_is_rejected() {
    // `ON` is mandatory in the CIP-79 production `USING JOIN ON <var>...`
    // (live Neo4j rejects the bare form); the parser expects it.
    let err = parse("MATCH (a:A), (b:B) USING JOIN a, b WHERE a.id = b.id RETURN a, b")
        .expect_err("USING JOIN without ON must not parse");
    // The parser's own refusal message, not the Display rendering (which
    // echoes the source line and caret).
    assert!(
        err.message.starts_with("expected ON"),
        "the error should name the missing ON: {}",
        err.message
    );
}

#[test]
fn test_parse_explain() {
    let stmt = parse("EXPLAIN MATCH (n) RETURN n").unwrap();
    assert_eq!(stmt.preamble, PreambleMode::Explain);
}

#[test]
fn test_parse_profile() {
    let stmt = parse("PROFILE MATCH (n) RETURN n").unwrap();
    assert_eq!(stmt.preamble, PreambleMode::Profile);
}

#[test]
fn test_parse_foreach() {
    let stmt = parse("FOREACH (x IN [1, 2, 3] | CREATE (n {val: x}))").unwrap();
    match &stmt.clauses[0] {
        Clause::Foreach(f) => {
            assert_eq!(f.variable, "x");
            assert_eq!(f.clauses.len(), 1);
        }
        _ => panic!("expected foreach"),
    }
}

#[test]
fn test_parse_with_star_then_more_items() {
    // CIP-101/CIP-118: `WITH *, expr AS x` must not stop at the star.
    let stmt = parse("MATCH (n) WITH *, n.name AS x RETURN x").unwrap();
    match &stmt.clauses[1] {
        Clause::With(w) => {
            assert_eq!(w.items.len(), 2);
            assert!(w.items[0].all);
            assert!(!w.items[1].all);
            assert_eq!(w.items[1].alias.as_ref(), Some(&SmallName::from_name("x")));
        }
        _ => panic!("expected with"),
    }
}

#[test]
fn test_parse_return_star_then_more_items() {
    let stmt = parse("MATCH (n) RETURN *, n.name AS x").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => {
            assert_eq!(r.items.len(), 2);
            assert!(r.items[0].all);
            assert!(!r.items[1].all);
        }
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_return_star_alone_still_works() {
    let stmt = parse("MATCH (n) RETURN *").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => {
            assert_eq!(r.items.len(), 1);
            assert!(r.items[0].all);
        }
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_return_all_modifier() {
    // `RETURN ALL <items>` is an explicit, semantically no-op
    // spelling of plain RETURN -- `distinct: false`, same as omitting
    // the keyword entirely.
    let with_all = parse("MATCH (n) RETURN ALL n.prop AS prop").unwrap();
    let without = parse("MATCH (n) RETURN n.prop AS prop").unwrap();
    assert_eq!(with_all, without);
    match &with_all.clauses[1] {
        Clause::Return(r) => assert!(!r.distinct),
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_with_all_modifier() {
    let with_all = parse("MATCH (n) WITH ALL n.prop AS prop RETURN prop").unwrap();
    let without = parse("MATCH (n) WITH n.prop AS prop RETURN prop").unwrap();
    assert_eq!(with_all, without);
    match &with_all.clauses[1] {
        Clause::With(w) => assert!(!w.distinct),
        _ => panic!("expected with"),
    }
}

#[test]
fn test_parse_return_all_star_is_not_confused_with_all_quantifier() {
    // `RETURN ALL *` (ALL modifier + star item) must not be mistaken
    // for the `all(...)` quantifier, and `RETURN all(x IN ...)` (the
    // quantifier as the sole/first return item) must not be mistaken
    // for the ALL modifier -- disambiguated by whether `ALL` is
    // immediately followed by `(`.
    let stmt = parse("UNWIND [1, 2] AS x RETURN ALL *").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => {
            assert_eq!(r.items.len(), 1);
            assert!(r.items[0].all);
            assert!(!r.distinct);
        }
        _ => panic!("expected return"),
    }

    let quantifier_stmt = parse("RETURN all(x IN [1, 2, 3] WHERE x > 0) AS r").unwrap();
    match &quantifier_stmt.clauses[0] {
        Clause::Return(r) => {
            assert_eq!(r.items.len(), 1);
            assert!(!r.items[0].all);
            assert!(matches!(&r.items[0].expr.kind, ExprKind::Quantifier(_)));
        }
        _ => panic!("expected return"),
    }

    // REL8-4053: `RETURN ALL(1)` and `MATCH (n:ALL) RETURN ALL(n)` are the
    // `ALL` set quantifier followed by a parenthesized expression, not a
    // call to an unknown `ALL()` function.
    assert_eq!(
        parse("RETURN ALL(1)").unwrap(),
        parse("RETURN (1)").unwrap()
    );
    assert_eq!(
        parse("MATCH (n:ALL) RETURN ALL(n)").unwrap(),
        parse("MATCH (n:ALL) RETURN (n)").unwrap()
    );
}

#[test]
fn test_parse_return_all_distinct_is_a_syntax_error() {
    // CIP-199: ALL and DISTINCT are mutually exclusive on one
    // RETURN/WITH -- after consuming ALL, DISTINCT is not a valid
    // return item, so this is naturally rejected without any explicit
    // mutual-exclusion check.
    assert!(parse("MATCH (n) RETURN ALL DISTINCT n.prop AS prop").is_err());
    assert!(parse("MATCH (n) WITH ALL DISTINCT n.prop AS prop RETURN prop").is_err());
}

#[test]
fn test_parse_distinct() {
    let stmt = parse("MATCH (n) RETURN DISTINCT n").unwrap();
    match &stmt.clauses[1] {
        Clause::Return(r) => assert!(r.distinct),
        _ => panic!("expected return"),
    }
}

#[test]
fn test_parse_load_csv() {
    let stmt = parse("LOAD CSV WITH HEADERS FROM 'file.csv' AS row RETURN row").unwrap();
    match &stmt.clauses[0] {
        Clause::LoadCSV(l) => {
            assert!(l.with_headers);
            assert_eq!(l.alias, "row");
        }
        _ => panic!("expected load csv"),
    }
}

#[test]
fn test_load_csv_field_terminator_must_be_a_string_literal() {
    let stmt = parse("LOAD CSV FROM 'file.tsv' AS row FIELDTERMINATOR '\\t' RETURN row").unwrap();
    match &stmt.clauses[0] {
        Clause::LoadCSV(l) => assert_eq!(l.field_terminator.as_deref(), Some("\t")),
        other => panic!("expected load csv, got {other:?}"),
    }
    for q in [
        "LOAD CSV FROM 'file.tsv' AS row FIELDTERMINATOR 1 RETURN row",
        "LOAD CSV FROM 'file.tsv' AS row FIELDTERMINATOR $sep RETURN row",
    ] {
        let err = parse(q).expect_err("non-literal FIELDTERMINATOR must fail the parse");
        assert!(
            err.message
                .starts_with("expected a string literal after FIELDTERMINATOR"),
            "{q:?}: {}",
            err.message
        );
    }
}

#[test]
fn test_parse_yield_all() {
    let stmt = parse("CALL db.labels() YIELD *").unwrap();
    match &stmt.clauses[0] {
        Clause::CallProcedure(c) => {
            assert_eq!(c.yields, YieldList::Star);
        }
        _ => panic!("expected call procedure"),
    }
}

#[test]
fn test_parse_error_position() {
    let err = parse("MATCH (n) BLAH").unwrap_err();
    assert!(err.message.contains("BLAH"));
}

#[test]
fn test_parse_set_merge_props() {
    let stmt = parse("MATCH (n) SET n += {age: 30}").unwrap();
    match &stmt.clauses[1] {
        Clause::Set(s) => {
            assert!(matches!(
                &s.items[0].kind,
                SetItemKind::Variable {
                    variable,
                    op: VariableSetOp::Merge,
                    ..
                } if variable == "n"
            ));
        }
        _ => panic!("expected set"),
    }
}

#[test]
fn test_parse_with_distinct() {
    let stmt = parse("MATCH (n) WITH DISTINCT n RETURN n").unwrap();
    match &stmt.clauses[1] {
        Clause::With(w) => assert!(w.distinct),
        _ => panic!("expected with"),
    }
}

// ---- CIP-141 USE, CIP-206 LET, CIP-140 FINISH ----

#[test]
fn test_use_clause_parses_as_noop() {
    let stmt = parse("WITH 'g' AS g USE graph.byName(g) RETURN 1 AS x").unwrap();
    match &stmt.clauses[1] {
        Clause::Use(uc) => match &uc.graph_expr.kind {
            ExprKind::FunctionCall(fc) => assert_eq!(fc.name, "graph.byName"),
            other => panic!("expected function call, got {other:?}"),
        },
        other => panic!("expected Use clause, got {other:?}"),
    }
}

/// The static name a `USE` spells, in the dotted text the planner's rule
/// renders; a computed expression spells none (the scope walk's variable
/// check keys on that).
#[test]
fn test_use_clause_static_graph_name_text() {
    for (target, expected) in [
        ("neo4j", Some("neo4j")),
        ("composite.constituent", Some("composite.constituent")),
        ("'neo4j'", Some("neo4j")),
        ("(neo4j)", Some("neo4j")),
        ("((system))", Some("system")),
        ("(composite.g)", Some("composite.g")),
        ("graph.byName(g)", None),
        ("g['k']", None),
        ("1 + 1", None),
    ] {
        let stmt = parse(&format!("USE {target} RETURN 1 AS x")).unwrap();
        let Clause::Use(uc) = &stmt.clauses[0] else {
            panic!("expected Use clause for {target}");
        };
        assert_eq!(uc.static_graph_name().as_deref(), expected, "{target}");
    }
}

#[test]
fn test_let_clause_desugars_to_with_star() {
    let stmt = parse("LET x = 1 + 1 RETURN x").unwrap();
    match &stmt.clauses[0] {
        Clause::With(wc) => {
            assert_eq!(wc.items.len(), 2);
            assert!(wc.items[0].all);
            assert_eq!(wc.items[1].alias.as_ref(), Some(&SmallName::from_name("x")));
        }
        other => panic!("expected With clause, got {other:?}"),
    }
}

#[test]
fn test_let_clause_multiple_bindings() {
    let stmt = parse("LET x = 1, y = 2 RETURN x, y").unwrap();
    match &stmt.clauses[0] {
        Clause::With(wc) => {
            assert_eq!(wc.items.len(), 3);
            assert_eq!(wc.items[1].alias.as_ref(), Some(&SmallName::from_name("x")));
            assert_eq!(wc.items[2].alias.as_ref(), Some(&SmallName::from_name("y")));
        }
        other => panic!("expected With clause, got {other:?}"),
    }
}

#[test]
fn test_finish_clause_parses() {
    let stmt = parse("MATCH (n) FINISH").unwrap();
    assert_eq!(stmt.clauses.len(), 2);
    assert!(matches!(stmt.clauses[1], Clause::Finish(_)));
}

// ---- CIP-168 standalone ORDER BY / OFFSET / SKIP / LIMIT ----

#[test]
fn test_standalone_order_by_page_parses() {
    let stmt = parse("MATCH (n) ORDER BY n.name SKIP 1 LIMIT 3 RETURN n").unwrap();
    match &stmt.clauses[1] {
        Clause::StandaloneOrderBy(sc) => {
            assert_eq!(sc.stages.len(), 3);
            assert!(matches!(sc.stages[0], PageStage::OrderBy(_)));
            assert!(matches!(sc.stages[1], PageStage::Skip(_)));
            assert!(matches!(sc.stages[2], PageStage::Limit(_)));
        }
        other => panic!("expected StandaloneOrderBy clause, got {other:?}"),
    }
}

#[test]
fn test_standalone_page_preserves_written_stage_order() {
    // Deviation: Neo4j accepts LIMIT before OFFSET/ORDER BY and applies
    // stages sequentially in the order written, not a fixed grammar
    // order -- the AST must record that order.
    let stmt = parse("MATCH (n) LIMIT 3 OFFSET 1 RETURN n").unwrap();
    match &stmt.clauses[1] {
        Clause::StandaloneOrderBy(sc) => {
            assert_eq!(sc.stages.len(), 2);
            assert!(matches!(sc.stages[0], PageStage::Limit(_)));
            assert!(matches!(sc.stages[1], PageStage::Skip(_)));
        }
        other => panic!("expected StandaloneOrderBy clause, got {other:?}"),
    }
}

#[test]
fn test_offset_is_a_skip_synonym_everywhere() {
    // Standalone clause.
    match &parse("MATCH (n) OFFSET 1 RETURN n").unwrap().clauses[1] {
        Clause::StandaloneOrderBy(sc) => assert!(matches!(sc.stages[0], PageStage::Skip(_))),
        other => panic!("expected StandaloneOrderBy clause, got {other:?}"),
    }
    // Attached to WITH.
    match &parse("MATCH (n) WITH n OFFSET 1 RETURN n").unwrap().clauses[1] {
        Clause::With(wc) => assert!(wc.skip.is_some()),
        other => panic!("expected With clause, got {other:?}"),
    }
    // Attached to RETURN.
    match &parse("MATCH (n) RETURN n OFFSET 1").unwrap().clauses[1] {
        Clause::Return(rc) => assert!(rc.skip.is_some()),
        other => panic!("expected Return clause, got {other:?}"),
    }
    // `offset` used as a property name (non-reserved) keeps working.
    assert!(parse("MATCH (n) RETURN n.offset AS x").is_ok());
}

/// CIP-236: the four spellings of `<group by clause>` plus the two
/// disambiguation guards (a parenthesized key must not parse as the empty
/// grouping set; `all(...)` must not parse as the `ALL` keyword).
#[test]
fn test_group_by_spec_forms() {
    // Keys.
    assert_eq!(
        return_group_by("UNWIND [1,1,2] AS x RETURN x, count(*) AS c GROUP BY x"),
        Some(GroupBySpec::Keys(vec![Expr::unspanned(
            ExprKind::Variable("x".into())
        )]))
    );

    // Empty grouping set: as the clause tail, and before ORDER BY.
    assert_eq!(
        return_group_by("UNWIND [1,2] AS x RETURN count(*) AS c GROUP BY ()"),
        Some(GroupBySpec::Empty)
    );
    assert_eq!(
        return_group_by("UNWIND [1,2] AS x RETURN count(*) AS c GROUP BY () ORDER BY c"),
        Some(GroupBySpec::Empty)
    );

    // ALL.
    assert_eq!(
        return_group_by("UNWIND [1,2] AS x RETURN x, count(*) AS c GROUP BY ALL"),
        Some(GroupBySpec::All)
    );

    // `(x)` is a parenthesized key, not the empty grouping set.
    let paren = return_group_by("UNWIND [1,2] AS x RETURN x + 0 AS k, count(*) AS c GROUP BY (x)");
    assert_eq!(
        paren,
        Some(GroupBySpec::Keys(vec![Expr::unspanned(ExprKind::Paren(
            Box::new(Expr::unspanned(ExprKind::Variable("x".into())))
        ))]))
    );

    // `all(...)` is a function call named `all`, not the ALL grouping set.
    let all_call =
        return_group_by("UNWIND [1,2] AS x RETURN all(x) AS a, count(*) AS c GROUP BY all(x)");
    match all_call {
        Some(GroupBySpec::Keys(keys)) => {
            assert_eq!(keys.len(), 1);
            match &keys[0].kind {
                ExprKind::FunctionCall(f) => {
                    assert_eq!(f.name.with_str(str::to_ascii_lowercase), "all")
                }
                other => panic!("expected all(...) function call, got {other:?}"),
            }
        }
        other => panic!("expected a single key, got {other:?}"),
    }
}

/// `GROUP BY ()` immediately before a subquery's closing brace
/// is the empty grouping set -- `RightBrace` must end the grouping-key
/// clause. Without it the `()` parses as a parenthesized key and fails.
#[test]
fn test_group_by_empty_before_load_csv_and_drop() {
    // Round-5 review: the clause-boundary list missed LOAD and DROP, so
    // `GROUP BY ()` before them mis-parsed as a parenthesized key.
    for q in [
        "UNWIND [1,2] AS x WITH count(*) AS c GROUP BY () LOAD CSV FROM 'x.csv' AS row RETURN row",
        "UNWIND [1,2] AS x WITH count(*) AS c GROUP BY () DROP INDEX nope",
    ] {
        let stmt = parse(q).unwrap();
        let grouped = stmt
            .clauses
            .iter()
            .find_map(|c| match c {
                Clause::With(w) => Some(w.group_by.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(grouped, Some(GroupBySpec::Empty), "query: {q}");
    }
}

#[test]
fn test_group_by_empty_before_subquery_close() {
    let stmt =
        parse("CALL { UNWIND [1,2] AS x RETURN count(*) AS c GROUP BY () } RETURN c").unwrap();
    let Clause::CallSubquery(call) = &stmt.clauses[0] else {
        panic!("expected CallSubquery as the first clause");
    };
    let Clause::Return(inner) = call.statement.clauses.last().unwrap() else {
        panic!("expected the subquery to end in RETURN");
    };
    assert_eq!(inner.group_by, Some(GroupBySpec::Empty));
}

// A SET/REMOVE property target may start with `[` -- the real TCK shape
// `SET [x IN ns WHERE x.num = 1][0].num = -1` (Set7 [8]) targets the first
// element of a list comprehension, exactly like the already-accepted
// `head(ns).num` / unparenthesized function-call targets.
#[test]
fn test_set_remove_target_starting_with_list_comprehension() {
    for q in [
        "MATCH (n:N) WITH collect(n) AS ns SET [x IN ns WHERE x.num = 1][0].num = -1 RETURN ns",
        "MATCH (n:N) WITH collect(n) AS ns REMOVE [x IN ns WHERE x.num = 1][0].num RETURN ns",
        "MATCH (n:N) WITH collect(n) AS ns SET [n][0].num = 1 RETURN ns",
    ] {
        assert!(parse(q).is_ok(), "{q} must parse");
    }
}

// Every SHOW command takes the YIELD paging sub-grammar between its YIELD
// list and its trailing WHERE; live Neo4j accepts
// `ORDER BY … SKIP … LIMIT … WHERE …` in that order for all of them.
#[test]
fn test_show_family_paging_before_where() {
    let stmt = parse(
        "SHOW PROCEDURES YIELD name AS nm ORDER BY nm SKIP 1 LIMIT 5 \
         WHERE nm CONTAINS 'Index' RETURN *",
    )
    .unwrap();
    let Clause::ShowProcedures(show) = &stmt.clauses[0] else {
        panic!("expected ShowProcedures");
    };
    assert_eq!(show.stages.len(), 3);
    assert!(show.where_expr.is_some());

    for q in [
        "SHOW SETTINGS YIELD name ORDER BY name LIMIT 1",
        "SHOW FUNCTIONS YIELD name SKIP 2",
        "SHOW DATABASES YIELD name ORDER BY name",
        "SHOW ROLES YIELD role LIMIT 1",
        "SHOW SERVERS YIELD name SKIP 1",
        "SHOW USERS YIELD user ORDER BY user",
        "SHOW TRANSACTIONS YIELD transactionId LIMIT 1",
    ] {
        assert!(parse(q).is_ok(), "{q} must parse");
    }
}

// `EXECUTABLE [BY <user> | BY CURRENT USER]` sits between the command word
// and YIELD; a quoted string is not a user (live Neo4j 42I06).
#[test]
fn test_show_procedures_and_functions_executable_tail() {
    // The bare `EXECUTABLE` form filters nothing, so it parses to the same
    // `None` as writing no selector at all.
    let stmt = parse("SHOW PROCEDURES EXECUTABLE YIELD name").unwrap();
    let Clause::ShowProcedures(show) = &stmt.clauses[0] else {
        panic!("expected ShowProcedures");
    };
    assert_eq!(show.executable, None);

    let stmt = parse("SHOW FUNCTIONS EXECUTABLE BY bob YIELD name").unwrap();
    let Clause::ShowFunctions(show) = &stmt.clauses[0] else {
        panic!("expected ShowFunctions");
    };
    assert_eq!(show.executable, Some(ExecutableBy::User("bob".into())));

    let stmt = parse("SHOW PROCEDURES EXECUTABLE BY CURRENT USER YIELD name").unwrap();
    let Clause::ShowProcedures(show) = &stmt.clauses[0] else {
        panic!("expected ShowProcedures");
    };
    assert_eq!(show.executable, Some(ExecutableBy::Current));

    assert!(parse("SHOW PROCEDURES EXECUTABLE BY 'bob' YIELD name").is_err());
}

// A relationship LOOKUP index also accepts the EACH-less `ON type(r)`
// spelling (live Neo4j 2026.09); the node form still requires EACH.
#[test]
fn test_relationship_lookup_index_accepts_each_less_on() {
    assert!(parse("CREATE LOOKUP INDEX my_index FOR ()-[r]-() ON type(r)").is_ok());
    assert!(parse("CREATE LOOKUP INDEX my_index FOR ()-[r]-() ON EACH type(r)").is_ok());
    assert!(parse("CREATE LOOKUP INDEX my_index FOR (n) ON labels(n)").is_err());
    assert!(parse("CREATE FULLTEXT INDEX ft FOR (n:L) ON (n.p)").is_err());
}
