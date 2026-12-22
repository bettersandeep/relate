//! `SHOW` command surface: the two default lookup indexes every store
//! carries, the catalog's name ordering, and a store-only constraint's
//! position in the `AS GRAPH` view. Expected values are live Neo4j
//! 2026.10.1's (`SHOW INDEXES`, `SHOW ALL FUNCTIONS` and
//! `SHOW CURRENT GRAPH TYPE AS GRAPH` probed against bolt://localhost:7687).

use crate::common;

use common::fixtures::connection;
use common::values::string;
use relate::Value;

/// Live Neo4j 2026.10.1 lists both default lookup indexes on a fresh
/// database, relationship first: `index_1b9dcc97` (RELATIONSHIP) then
/// `index_460996c0` (NODE), both ONLINE at 100.0 %, provider
/// `token-lookup-1.0`, no token lists, no owning constraint, no read
/// statistics.
#[test]
fn default_lookup_indexes_are_listed() {
    let mut c = connection();
    let rows = common::rows::rows(
        &mut c,
        "SHOW INDEXES \
         YIELD name, state, populationPercent, type, entityType, labelsOrTypes, \
         properties, indexProvider, owningConstraint, lastRead, readCount \
         RETURN name, state, populationPercent, type, entityType, labelsOrTypes, \
         properties, indexProvider, owningConstraint, lastRead, readCount",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                string("index_1b9dcc97"),
                string("ONLINE"),
                Value::Float(100.0),
                string("LOOKUP"),
                string("RELATIONSHIP"),
                Value::Null,
                Value::Null,
                string("token-lookup-1.0"),
                Value::Null,
                Value::Null,
                Value::Int(0),
            ],
            vec![
                string("index_460996c0"),
                string("ONLINE"),
                Value::Float(100.0),
                string("LOOKUP"),
                string("NODE"),
                Value::Null,
                Value::Null,
                string("token-lookup-1.0"),
                Value::Null,
                Value::Null,
                Value::Int(0),
            ],
        ]
    );
}

/// `SHOW LOOKUP INDEXES` projects the defaults (the `YIELD *` columns
/// included) and a kind-filtered SHOW of another kind leaves them out.
#[test]
fn show_lookup_indexes_projects_the_defaults() {
    let mut c = connection();
    let rows = common::rows::rows(
        &mut c,
        "SHOW LOOKUP INDEXES YIELD * \
         RETURN name, createStatement, failureMessage",
    );
    assert_eq!(
        rows,
        vec![
            vec![
                string("index_1b9dcc97"),
                string("CREATE LOOKUP INDEX `index_1b9dcc97` FOR ()-[r]-() ON EACH type(r)"),
                string(""),
            ],
            vec![
                string("index_460996c0"),
                string("CREATE LOOKUP INDEX `index_460996c0` FOR (n) ON EACH labels(n)"),
                string(""),
            ],
        ]
    );

    c.query("CREATE RANGE INDEX my_index FOR (n:L) ON (n.p)")
        .unwrap();
    let rows = common::rows::rows(&mut c, "SHOW RANGE INDEXES YIELD name RETURN name");
    assert_eq!(rows, vec![vec![string("my_index")]]);
}

/// Live Neo4j cross-joins `SHOW INDEXES` (three rows on a store with one
/// range index) with `SHOW RANGE INDEXES` (one row): each index row
/// repeats once per right-hand row.
#[test]
fn show_indexes_cross_joined_with_show_range_indexes_repeats_each_row() {
    let mut c = connection();
    c.query("CREATE INDEX my_index FOR (n:L) ON (n.p)").unwrap();
    let rows = common::rows::rows(
        &mut c,
        "SHOW INDEXES YIELD type, entityType \
         SHOW RANGE INDEXES YIELD name AS range \
         RETURN type, entityType, range ORDER BY type, entityType",
    );
    assert_eq!(
        rows,
        vec![
            vec![string("LOOKUP"), string("NODE"), string("my_index")],
            vec![string("LOOKUP"), string("RELATIONSHIP"), string("my_index")],
            vec![string("RANGE"), string("NODE"), string("my_index")],
        ]
    );
}

/// `readCount` and `lastRead` of one named index, as `SHOW INDEXES` reports them.
fn index_reads(c: &mut relate::Connection, name: &str) -> Vec<Vec<Value>> {
    common::rows::rows(
        c,
        &format!(
            "SHOW INDEXES YIELD name, readCount, lastRead \
             WHERE name = '{name}' RETURN readCount, lastRead IS NULL AS never"
        ),
    )
}

fn reads(count: i64, never: bool) -> Vec<Vec<Value>> {
    vec![vec![Value::Int(count), Value::Bool(never)]]
}

/// A declared index counts the lookups it serves (ADR-0957): `readCount`
/// starts at 0 with a null `lastRead`, one seek is one count however many
/// rows it returns, and a statement that no index serves adds nothing.
#[test]
fn a_range_index_counts_the_seeks_it_serves() {
    let mut c = connection();
    c.query("CREATE INDEX person_age FOR (n:Person) ON (n.age)")
        .unwrap();
    c.query("UNWIND range(1, 20) AS i CREATE (:Person {age: i})")
        .unwrap();
    assert_eq!(
        index_reads(&mut c, "person_age"),
        reads(0, true),
        "an unread index"
    );
    c.query("MATCH (n:Person) WHERE n.age > 5 RETURN count(n)")
        .unwrap();
    c.query("MATCH (n:Person {age: 7}) RETURN n").unwrap();
    assert_eq!(
        index_reads(&mut c, "person_age"),
        reads(2, false),
        "one count per seek"
    );
    c.query("MATCH (n:Person) RETURN count(n)").unwrap();
    assert_eq!(
        index_reads(&mut c, "person_age"),
        reads(2, false),
        "a scan no index serves adds nothing"
    );
}

/// `trackedSince` is never null: an unused index and a lookup index (which has
/// no counter) both report a time, as Neo4j's column does (ADR-0957).
#[test]
fn tracked_since_is_never_null() {
    let mut c = connection();
    c.query("CREATE INDEX person_age FOR (n:Person) ON (n.age)")
        .unwrap();
    let rows = common::rows::rows(
        &mut c,
        "SHOW INDEXES YIELD name, trackedSince RETURN count(*) AS total, \
         count(trackedSince) AS tracked",
    );
    assert_eq!(rows, vec![vec![Value::Int(3), Value::Int(3)]]);
}

/// An aborted write rebuilds the declared indexes' postings, but not their
/// history: the reads an index has served survive a rollback (ADR-0957).
#[test]
fn a_rolled_back_write_keeps_the_reads_an_index_served() {
    let mut c = connection();
    c.query("CREATE INDEX person_age FOR (n:Person) ON (n.age)")
        .unwrap();
    c.query("CREATE (:Person {age: 1})").unwrap();
    c.query("MATCH (n:Person {age: 1}) RETURN n").unwrap();
    assert_eq!(index_reads(&mut c, "person_age"), reads(1, false));
    c.begin().unwrap();
    c.query("CREATE (:Person {age: 2})").unwrap();
    c.rollback().unwrap();
    assert_eq!(
        index_reads(&mut c, "person_age"),
        reads(1, false),
        "the rollback rebuilt the postings and kept the count"
    );
}

/// A fulltext index counts the queries it serves (ADR-0957): one per `SEARCH`
/// or `db.index.fulltext.query*` call, whatever it matches or returns; a query
/// that never parses, `EXPLAIN` and a scan of the label add nothing.
#[test]
fn a_fulltext_index_counts_the_queries_it_serves() {
    let mut c = connection();
    c.query("CREATE FULLTEXT INDEX doc_ft FOR (d:Doc) ON EACH [d.body]")
        .unwrap();
    c.query("UNWIND range(1, 20) AS i CREATE (:Doc {body: 'alpha beta ' + toString(i)})")
        .unwrap();
    assert_eq!(index_reads(&mut c, "doc_ft"), reads(0, true), "unread");
    c.query("MATCH (d:Doc) SEARCH d IN (FULLTEXT INDEX doc_ft FOR 'alpha' LIMIT 50) RETURN d")
        .unwrap();
    assert_eq!(index_reads(&mut c, "doc_ft"), reads(1, false), "one SEARCH");
    c.query("CALL db.index.fulltext.queryNodes('doc_ft', 'beta') YIELD node RETURN node")
        .unwrap();
    c.query("CALL db.index.fulltext.queryNodes('doc_ft', 'nomatchatall') YIELD node RETURN node")
        .unwrap();
    assert_eq!(
        index_reads(&mut c, "doc_ft"),
        reads(3, false),
        "a procedure call and a query that matches nothing count too"
    );
    c.query("CALL db.index.fulltext.queryNodes('doc_ft', 'alpha AND') YIELD node RETURN node")
        .unwrap_err();
    c.query(
        "EXPLAIN MATCH (d:Doc) SEARCH d IN (FULLTEXT INDEX doc_ft FOR 'alpha' LIMIT 5) RETURN d",
    )
    .unwrap();
    c.query("MATCH (d:Doc) RETURN count(d)").unwrap();
    assert_eq!(
        index_reads(&mut c, "doc_ft"),
        reads(3, false),
        "a syntax error, EXPLAIN and a scan no index serves add nothing"
    );
}

/// A `SEARCH` whose outer `WHERE` rejects the best-ranked candidates widens its
/// fetch and re-runs the query: the widening rounds are one read, not several
/// (ADR-0957).
#[test]
fn a_widening_search_is_one_read() {
    let mut c = connection();
    c.query("CREATE FULLTEXT INDEX doc_ft FOR (d:Doc) ON EACH [d.body]")
        .unwrap();
    c.query("UNWIND range(1, 40) AS i CREATE (:Doc {n: i, body: 'alpha ' + toString(i)})")
        .unwrap();
    let rows = common::rows::rows(
        &mut c,
        "MATCH (d:Doc) WHERE d.n > 35 \
         SEARCH d IN (FULLTEXT INDEX doc_ft FOR 'alpha' LIMIT 2) RETURN d.n",
    );
    assert_eq!(rows.len(), 2, "the window fills from the deep candidates");
    assert_eq!(index_reads(&mut c, "doc_ft"), reads(1, false));
}

/// The counter is per declared index: each fulltext index counts only the
/// queries addressed to it (ADR-0957).
#[test]
fn each_fulltext_index_counts_only_its_own_queries() {
    let mut c = connection();
    c.query("CREATE FULLTEXT INDEX ft_a FOR (d:Doc) ON EACH [d.body]")
        .unwrap();
    c.query("CREATE FULLTEXT INDEX ft_b FOR (d:Doc) ON EACH [d.title]")
        .unwrap();
    c.query("CREATE (:Doc {body: 'alpha', title: 'alpha'})")
        .unwrap();
    for _ in 0..2 {
        c.query("CALL db.index.fulltext.queryNodes('ft_a', 'alpha') YIELD node RETURN node")
            .unwrap();
    }
    assert_eq!(index_reads(&mut c, "ft_a"), reads(2, false));
    assert_eq!(index_reads(&mut c, "ft_b"), reads(0, true));
}

/// A fulltext index keeps its history across an aborted write's rebuild and
/// loses it when dropped: a re-created index starts again from zero (ADR-0957).
#[test]
fn a_fulltext_counter_survives_a_rollback_and_restarts_on_recreate() {
    let mut c = connection();
    let create = "CREATE FULLTEXT INDEX doc_ft FOR (d:Doc) ON EACH [d.body]";
    c.query(create).unwrap();
    c.query("CREATE (:Doc {body: 'alpha'})").unwrap();
    c.query("CALL db.index.fulltext.queryNodes('doc_ft', 'alpha') YIELD node RETURN node")
        .unwrap();
    c.begin().unwrap();
    c.query("CREATE (:Doc {body: 'beta'})").unwrap();
    c.rollback().unwrap();
    assert_eq!(index_reads(&mut c, "doc_ft"), reads(1, false));
    c.query("DROP INDEX doc_ft").unwrap();
    c.query(create).unwrap();
    assert_eq!(index_reads(&mut c, "doc_ft"), reads(0, true));
}

/// Live Neo4j lists `SHOW FUNCTIONS` in name order (`abs`, `acos`, then
/// `all`…), arity rows of one name adjacent.
#[test]
fn function_catalog_is_name_ordered() {
    let mut c = connection();
    let rows = common::rows::rows(&mut c, "SHOW ALL FUNCTIONS YIELD name RETURN name");
    let names: Vec<&str> = rows
        .iter()
        .map(|row| row[0].as_string().unwrap_or_else(|| panic!("{row:?}")))
        .collect();
    assert_eq!(&names[..2], &["abs", "acos"], "{names:?}");
    assert!(
        names.windows(2).all(|pair| pair[0] <= pair[1]),
        "not name-ordered: {names:?}"
    );
}

/// Live Neo4j renders a plain label's store-only constraints by property,
/// then kind (KEY before the property type), whatever their creation
/// order — here `KEY p1`, `:: INTEGER p1`, `KEY p2`.
#[test]
fn store_constraints_render_by_property_then_kind() {
    let mut c = connection();
    c.query("CREATE CONSTRAINT my_constraint1 FOR (n:L) REQUIRE (n.p1) IS :: INTEGER")
        .unwrap();
    c.query("CREATE CONSTRAINT my_constraint2 FOR (n:L) REQUIRE (n.p1) IS NODE KEY")
        .unwrap();
    c.query("CREATE CONSTRAINT my_constraint3 FOR (n:L) REQUIRE (n.p2) IS NODE KEY")
        .unwrap();

    // The composed form the corpus exercises: LIMIT 1 over SHOW SETTINGS
    // cross-joined with the graph-type node.
    let rows = common::rows::rows(
        &mut c,
        "SHOW SETTINGS YIELD name AS setting LIMIT 1 \
         SHOW CURRENT GRAPH TYPE AS GRAPH YIELD nodes \
         RETURN setting, nodes",
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], string("browser.allow_outgoing_connections"));
    let Value::List(nodes) = &rows[0][1] else {
        panic!("expected a nodes list, got {:?}", rows[0][1]);
    };
    assert_eq!(nodes.len(), 1, "{nodes:?}");
    let Value::Node(node) = &nodes[0] else {
        panic!("expected a virtual node, got {:?}", nodes[0]);
    };
    assert_eq!(node.labels(), &["NodeLabel".to_string()]);
    assert_eq!(
        node.properties().get("label"),
        Some(&string("L")),
        "{:?}",
        node.properties()
    );
    let Some(Value::List(constraints)) = node.properties().get("constraints") else {
        panic!("expected a constraints list, got {:?}", node.properties());
    };
    let texts: Vec<&str> = constraints
        .iter()
        .map(|value| value.as_string().unwrap_or_else(|| panic!("{value:?}")))
        .collect();
    assert_eq!(
        texts,
        vec![
            "CONSTRAINT my_constraint2 FOR (n:L) REQUIRE n.p1 IS KEY",
            "CONSTRAINT my_constraint1 FOR (n:L) REQUIRE n.p1 IS :: INTEGER",
            "CONSTRAINT my_constraint3 FOR (n:L) REQUIRE n.p2 IS KEY",
        ]
    );
}

#[test]
fn point_reads_count_served_nearest_pages_once() {
    let mut c = connection();
    c.query("UNWIND range(1,128) AS i CREATE (:Place {i:i,p:point({x:toFloat(i),y:0.0})})")
        .unwrap();
    c.query("CREATE POINT INDEX places FOR (p:Place) ON (p.p)")
        .unwrap();
    let q="MATCH (p:Place) RETURN p.i AS id, point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d,id LIMIT 3";
    c.query(&format!("EXPLAIN {q}")).unwrap();
    assert_eq!(index_reads(&mut c, "places"), reads(0, true));
    c.query(&format!("PROFILE {q}")).unwrap();
    assert_eq!(index_reads(&mut c, "places"), reads(1, false));
    c.query(q).unwrap();
    assert_eq!(index_reads(&mut c, "places"), reads(2, false));
    c.query(&q.replace("LIMIT 3", "LIMIT 150")).unwrap();
    assert_eq!(index_reads(&mut c, "places"), reads(2, false));
    // A walk that meets a leaf deleted since the drain remembers it and
    // retries; the retry is the same lookup and adds one count, not two.
    c.query("MATCH (p:Place) WHERE p.i = 1 DELETE p").unwrap();
    c.query(q).unwrap();
    assert_eq!(index_reads(&mut c, "places"), reads(3, false));
}

/// Two points, the nearer one deleted: the first walk spends its budget on
/// the remembered dead leaf and the second serves the survivor. That is one
/// lookup, so the counter moves once, not once per walk.
#[test]
fn point_reads_count_a_served_second_walk_once() {
    let mut c = connection();
    c.query("UNWIND range(1,2) AS i CREATE (:Place {i:i,p:point({x:toFloat(i),y:0.0})})")
        .unwrap();
    c.query("CREATE POINT INDEX places FOR (p:Place) ON (p.p)")
        .unwrap();
    c.query("MATCH (p:Place) WHERE p.i = 1 DELETE p").unwrap();
    let rows = common::rows::rows(
        &mut c,
        "MATCH (p:Place) RETURN p.i AS id, \
         point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d, id LIMIT 1",
    );
    assert_eq!(
        rows,
        vec![vec![Value::Int(2), Value::Float(2.0)]],
        "the survivor"
    );
    assert_eq!(index_reads(&mut c, "places"), reads(1, false));
}
