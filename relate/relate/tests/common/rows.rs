//! The runner-and-reader family: the statement runners (`run` and its
//! refused/parameterized twins, the plan-cache warm-up loop), the row,
//! scalar, column and notification readers over a result, and the
//! error-class assertions over a collected error — one run per facet,
//! never a second execution for the class.

use std::collections::BTreeMap;

use super::fixtures::connection;

pub fn err_text<T>(result: relate::Result<T>) -> String {
    // `err().expect` over `unwrap_err`: no `T: Debug` bound, so callers
    // never force-fit their Ok type.
    result.err().expect("expected an error").to_string()
}

/// Project a QueryResult into rows represented as maps from column name to Value.
pub fn rows_by_column(result: &relate::QueryResult) -> Vec<BTreeMap<String, relate::Value>> {
    result
        .rows
        .iter()
        .map(|row| {
            assert_eq!(
                row.len(),
                result.header.columns.len(),
                "row width must match header columns"
            );
            result
                .header
                .columns
                .iter()
                .cloned()
                .zip(row.iter().cloned())
                .collect()
        })
        .collect()
}

/// Assert that `query` is rejected with an error whose rendering contains
/// `needle`, over a caller-owned connection. The error is returned, so a
/// caller asserting a further facet (its class) reads the same run.
pub fn assert_rejected(conn: &mut relate::Connection, query: &str, needle: &str) -> relate::Error {
    assert_rejected_with_params(conn, query, BTreeMap::new(), needle)
}

/// [`assert_rejected`] for a statement that binds `params` -- the
/// parameterised half of the pair, both built over [`refused`].
pub fn assert_rejected_with_params(
    conn: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, relate::Value>,
    needle: &str,
) -> relate::Error {
    let error = refused(conn, query, params);
    let rendered = error.to_string();
    assert!(
        rendered.contains(needle),
        "{query}\n  expected {needle:?}, got: {rendered}"
    );
    error
}

/// Assert that `query` fails closed with the authored preview-gate error for
/// `feature` (ADR-0371) — the one closed-side assertion every gated-feature
/// test binary shares, over a caller-owned connection: the expected text
/// comes from [`relate_core::preview_feature_disabled_text`], the engine's
/// single source of the message, so no fixture re-spells it. Returns the
/// rendered error, so a caller pins further properties of the same run
/// instead of re-running the query.
pub fn assert_preview_closed_on(
    connection: &mut relate::Connection,
    feature: relate_core::PreviewFeature,
    query: &str,
) -> String {
    let expected = relate_core::preview_feature_disabled_text(feature);
    let rendered = refused_literal(connection, query).to_string();
    assert!(
        rendered.contains(&expected),
        "{query}: expected the authored preview error {expected:?}, got {rendered}"
    );
    rendered
}

/// [`assert_preview_closed_on`] on a fresh connection — the common case.
pub fn assert_preview_closed(feature: relate_core::PreviewFeature, query: &str) {
    assert_preview_closed_on(&mut connection(), feature, query);
}

/// The one typed decode of "the refusal is the expression allocation
/// cap": the statement must fail with the expression-capacity variant,
/// never matched off the rendered text.
pub fn refused_expression_cap(conn: &mut relate::Connection, statement: &str) -> relate::Error {
    let error = refused_literal(conn, statement);
    assert!(
        matches!(
            &error,
            relate::Error::Capacity {
                kind: relate::CapacityKind::Expression,
                ..
            }
        ),
        "the statement must be refused on the expression cap: {error}"
    );
    error
}

/// The one typed decode of "the refusal is the workspace pool": the
/// statement must fail with the concurrent-logical-workspace limit, named
/// by its constant — never matched off the rendered text.
pub fn refused_workspace_limit(conn: &mut relate::Connection, statement: &str) -> relate::Error {
    let error = refused_literal(conn, statement);
    assert!(
        matches!(
            &error,
            relate::Error::ResourceLimit { name, .. }
                if *name == relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT
        ),
        "the statement must be refused on the workspace pool: {error}"
    );
    error
}

/// The commit-side sibling of [`refused_workspace_limit`]: `error` is the
/// retryable (ADR-0333) refusal of the concurrent-logical-workspace pool,
/// named by its constant and flag — never matched off the rendered text.
pub fn assert_retryable_workspace_refusal(error: &relate::Error) {
    assert!(
        matches!(
            error,
            relate::Error::ResourceLimit {
                name: relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
                retryable: true,
                ..
            }
        ),
        "expected the retryable workspace-pool refusal: {error:?}"
    );
}

/// The first column of every row, decoded by `decode`; a wrong kind panics
/// with the value. The one body behind the typed extractors below.
fn first_column_as<T>(
    result: &relate::QueryResult,
    what: &str,
    decode: impl Fn(&relate::Value) -> Option<T>,
) -> Vec<T> {
    result
        .rows
        .iter()
        .map(|row| {
            decode(&row[0]).unwrap_or_else(|| panic!("expected a {what} column, got {:?}", row[0]))
        })
        .collect()
}

/// The first column of every result row as a `String` — the shape the
/// title/name/note assertions of the SEARCH and procedure test crates all
/// spelled inline.
pub fn first_column_strings(result: &relate::QueryResult) -> Vec<String> {
    first_column_as(result, "string", |value| match value {
        relate::Value::String(text) => Some(text.to_string()),
        _ => None,
    })
}

/// The first column of every result row as a `bool`.
pub fn first_column_bools(result: &relate::QueryResult) -> Vec<bool> {
    first_column_as(result, "boolean", |value| match value {
        relate::Value::Bool(flag) => Some(*flag),
        _ => None,
    })
}

/// The first column of every result row as an `i64`.
pub fn first_column_ints(result: &relate::QueryResult) -> Vec<i64> {
    first_column_as(result, "integer", |value| match value {
        relate::Value::Int(number) => Some(*number),
        _ => None,
    })
}

/// [`run`] `query`, then its first column as `i64`s ([`first_column_ints`]).
pub fn column_ints(connection: &mut relate::Connection, query: &str) -> Vec<i64> {
    first_column_ints(&run(connection, query))
}

/// The `readCount` of the index named `name`; panics naming the index when
/// `SHOW INDEXES` lists no such row.
pub fn index_read_count(connection: &mut relate::Connection, name: &str) -> i64 {
    column_ints(
        connection,
        &format!("SHOW INDEXES YIELD name, readCount WHERE name = '{name}' RETURN readCount"),
    )
    .first()
    .copied()
    .unwrap_or_else(|| panic!("SHOW INDEXES lists no index named {name}"))
}

/// [`run`] `query`, then its first column as `String`s ([`first_column_strings`]).
pub fn column_strings(connection: &mut relate::Connection, query: &str) -> Vec<String> {
    first_column_strings(&run(connection, query))
}

/// The result's column names in header order.
pub fn column_names(result: &relate::QueryResult) -> Vec<&str> {
    result.header.columns.iter().map(String::as_str).collect()
}

/// The first column of every result row as a `Value` — the Value twin of
/// [`first_column_strings`], the shape the LABS-1584 gap-4 visibility
/// assertions spelled inline four times over.
pub fn first_column(result: &relate::QueryResult) -> Vec<relate::Value> {
    result.rows.iter().map(|row| row[0].clone()).collect()
}

/// The notification kinds of one result, in list order — the shared
/// helper of the notification test files.
pub fn kinds(result: &relate::QueryResult) -> Vec<relate_model::wire::NotificationKind> {
    result
        .notifications()
        .iter()
        .map(relate::Notification::kind)
        .collect()
}

/// The result's notifications of `kind`, in list order — the one
/// filter-by-kind spelling the notification test files share (Relate may
/// warn more than Neo4j, so tests assert on their target kind, never on
/// the whole list).
pub fn notifications_of_kind(
    result: &relate::QueryResult,
    kind: relate_model::wire::NotificationKind,
) -> Vec<&relate::Notification> {
    result
        .notifications()
        .iter()
        .filter(|notification| notification.kind() == kind)
        .collect()
}

/// Whether the result carries a notification of `kind` — the typed predicate
/// the notification test files share. The vocabulary is a typed enum
/// (ADR-0363), so tests discriminate by kind rather than by wire code.
pub fn has_notification(
    result: &relate::QueryResult,
    kind: relate_model::wire::NotificationKind,
) -> bool {
    !notifications_of_kind(result, kind).is_empty()
}

/// The result's one notification of `kind` — the guarded accessor for the
/// "exactly one notice, and it says X" shape. A count other than one panics
/// listing the whole notification list, so the failure names what the engine
/// raised instead of an index-out-of-bounds.
pub fn only_notification(
    result: &relate::QueryResult,
    kind: relate_model::wire::NotificationKind,
) -> &relate::Notification {
    let matches = notifications_of_kind(result, kind);
    match matches.as_slice() {
        [only] => only,
        _ => panic!(
            "expected exactly one {kind:?} notification, got {}: {:?}",
            matches.len(),
            result.notifications()
        ),
    }
}

/// The one runner that requires `statement` to fail: `params` is always
/// passed through `query_with_params` (an empty map *is* the parameterless
/// call — `Connection::query` is exactly `query_with_params(cypher,
/// BTreeMap::new())`), so the class tables and the rejection assertions share
/// one run instead of each forking on an empty map.
pub fn refused(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
) -> relate::Error {
    // Statement-labelled, so a class table that iterates statements names
    // the one that unexpectedly succeeded.
    conn.query_with_params(statement, params)
        .err()
        .unwrap_or_else(|| panic!("`{statement}` unexpectedly succeeded"))
}

/// The openCypher TCK error *class* the language bindings expose for
/// `statement`'s failure (the `tck_class` slot of
/// [`relate::binding_error_metadata`]; the finer `kind` is not
/// returned). The one spelling the DDL class tables read.
pub fn error_class(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
) -> &'static str {
    binding_class_of(&refused(conn, statement, params))
}

/// The openCypher binding class of a raised error — the one
/// `binding_error_metadata(...).1` read in this module, which [`error_class`]
/// returns and [`assert_error_class`] asserts.
fn binding_class_of(error: &relate::Error) -> &'static str {
    relate::binding_error_metadata(error).1
}

/// The class of `statement` run without parameters (the literal
/// spellings) — the no-params half of [`error_class`], so the class-table
/// files share one default instead of each wrapping it again.
pub fn error_class_literal(conn: &mut relate::Connection, statement: &str) -> &'static str {
    binding_class_of(&refused_literal(conn, statement))
}

/// The refusal [`refused`] raises for a statement with no parameters: the
/// no-params half of the pair, so a caller that only needs the error (a
/// message assertion) names the statement on the unexpected-success path
/// exactly like the class tables do.
pub fn refused_literal(conn: &mut relate::Connection, statement: &str) -> relate::Error {
    refused(conn, statement, BTreeMap::new())
}

/// The one negative assertion for a statement the grouping walk must refuse:
/// [`assert_rejected`] for the `AmbiguousAggregationExpression` token, which
/// is matched in the rendered text because
/// the public `relate::Error` carries no kind — the rejection lowers to
/// `Error::Syntax(String)` at this boundary; the typed
/// `ErrorKind::AmbiguousAggregationExpression` is pinned one layer down, by
/// the front-end validation tests.
pub fn assert_ambiguous_aggregation(conn: &mut relate::Connection, query: &str) {
    assert_rejected(conn, query, "AmbiguousAggregationExpression");
}

/// The one assertion for a statement a CE rule must refuse: the error text
/// ends with the rule's pinned suffix (the class token included) and the
/// binding reports the matching class. The three plan-based namespace gates
/// share it, so a shape's expectation is one `(statement, suffix, class)`
/// row rather than a hand-rolled block per test. The error is returned for
/// a caller asserting a further facet (its GQLSTATUS) on the same run.
pub fn assert_ce_rejection(
    conn: &mut relate::Connection,
    statement: &str,
    expected_suffix: &str,
    expected_class: &str,
) -> relate::Error {
    assert_ce_rejection_with_params(
        conn,
        statement,
        BTreeMap::new(),
        expected_suffix,
        expected_class,
    )
}

/// [`assert_ce_rejection`] with a parameter map: the one body both spellings
/// share, so a parameterized rejection is still one
/// `(statement, params, suffix, class)` row (an empty map is the
/// parameterless call — `Connection::query` is exactly `query_with_params(cypher,
/// BTreeMap::new())`).
pub fn assert_ce_rejection_with_params(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
    expected_suffix: &str,
    expected_class: &str,
) -> relate::Error {
    // One execution, both facets: the error the statement produced, not a
    // second run of the same statement for its class. The class facet is
    // [`assert_error_class`]'s, so this module reads the class slot in one
    // place.
    let error = refused(conn, statement, params);
    let text = error.to_string();
    assert!(
        text.ends_with(expected_suffix),
        "wrong outcome for {statement:?}: {text:?} does not end with {expected_suffix:?}"
    );
    assert_error_class(&error, expected_class, statement);
    error
}

/// Assert `error` carries `expected` as its openCypher binding class — the
/// assertion every class check in this module delegates to, so the named
/// wrappers below spell a class name and the expectation label they report.
/// `context` is the statement (or other label) the failure message names, so
/// a failing class check reports what ran, not only what came back.
pub fn assert_error_class(error: &relate::Error, expected: &str, context: &str) {
    assert_eq!(binding_class_of(error), expected, "{context}: {error}");
}

/// Assert `error` carries the `ArgumentError` class (Neo4j's
/// `Neo.ClientError.General.InvalidArguments`).
pub fn assert_argument_error(error: &relate::Error) {
    assert_error_class(error, "ArgumentError", "expected an ArgumentError");
}

/// Assert `error` carries the `SyntaxError` class (Neo4j's
/// `Neo.ClientError.Statement.SyntaxError`).
pub fn assert_syntax_error(error: &relate::Error) {
    assert_error_class(error, "SyntaxError", "expected a SyntaxError");
}

/// The first cell of a one-row query, as the STRING it must be — the
/// one toString-extraction helper the temporal integration tests share.
pub fn text(conn: &mut relate::Connection, query: &str) -> String {
    match scalar_one(conn, query) {
        relate::Value::String(value) => value.to_string(),
        other => panic!("{query}: expected a STRING, got {other:?}"),
    }
}

/// Runs `query`, which must succeed.
pub fn run(connection: &mut relate::Connection, query: &str) -> relate::QueryResult {
    connection
        .query(query)
        .unwrap_or_else(|e| panic!("query failed: {e}\n{query}"))
}

/// [`run`] twice — the plan-cache warm-up loop the hit-veto suites
/// share: the second run of a template-bearing statement is the cached
/// one their twins probe.
pub fn warm_twice(connection: &mut relate::Connection, query: &str) {
    run(connection, query);
    run(connection, query);
}

/// The `(id, score bits)` rows of a `RETURN id, score` SEARCH answer, in
/// answer order — the differential suites' one answer reader, so the row
/// shape and its panic text live once.
pub fn answer_bits(
    connection: &mut relate::Connection,
    query: &str,
    params: &BTreeMap<String, relate::Value>,
) -> Vec<(i64, u64)> {
    score_bits(&run_with_params(connection, query, params.clone()).rows)
}

/// `(id, score bits)` rows in answer order — the bit-identical differential
/// shape over a `RETURN id, score` projection, the one row reader.
pub fn score_bits(rows: &[Vec<relate::Value>]) -> Vec<(i64, u64)> {
    rows.iter()
        .map(|row| match (&row[0], &row[1]) {
            (relate::Value::Int(id), relate::Value::Float(score)) => (*id, score.to_bits()),
            other => panic!("expected (int id, float score), got {other:?}"),
        })
        .collect()
}

/// [`answer_bits`] with the graph-level cache declined: an unrelated
/// uncommitted `(:scratch_label)` write makes every cached serve path
/// decline for this snapshot, then the transaction rolls back. The oracle a
/// differential suite compares a cached answer against.
pub fn declined_answer_bits(
    connection: &mut relate::Connection,
    query: &str,
    params: &BTreeMap<String, relate::Value>,
    scratch_label: &str,
) -> Vec<(i64, u64)> {
    connection.begin().unwrap();
    run(connection, &format!("CREATE (:{scratch_label})"));
    let rows = answer_bits(connection, query, params);
    connection.rollback().unwrap();
    rows
}

/// [`run`] with a parameter map — the `query_with_params` twin, so the
/// parameterized suites share one runner instead of each carrying a
/// bespoke unwrap closure.
pub fn run_with_params(
    connection: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, relate::Value>,
) -> relate::QueryResult {
    connection
        .query_with_params(query, params)
        .unwrap_or_else(|e| panic!("query failed: {e}\n{query}"))
}

/// Run `statement` and assert the omitted result shape: no rows, no
/// columns — what DDL and a `FINISH`-ended query answer.
pub fn assert_omitted(
    connection: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
) {
    let result = run_with_params(connection, statement, params);
    assert!(
        result.rows.is_empty(),
        "`{statement}`: expected zero rows, got {:?}",
        result.rows
    );
    assert!(
        result.header.columns.is_empty(),
        "`{statement}`: expected zero columns, got {:?}",
        result.header.columns
    );
}

/// The rows of `query`, which must succeed.
pub fn rows(connection: &mut relate::Connection, query: &str) -> Vec<Vec<relate::Value>> {
    run(connection, query).rows
}

/// The rows of `query` as sorted canonical (`{row:?}`) strings — the
/// order-insensitive comparison shape the equivalence suites share.
pub fn sorted_rows(connection: &mut relate::Connection, query: &str) -> Vec<String> {
    let mut out: Vec<String> = rows(connection, query)
        .iter()
        .map(|row| format!("{row:?}"))
        .collect();
    out.sort();
    out
}

/// The first cell of the first row of `query`, e.g. a `count(…)`.
pub fn scalar(connection: &mut relate::Connection, query: &str) -> relate::Value {
    rows(connection, query).remove(0).remove(0)
}

/// Asserts `rows` contains exactly one row and returns it — the one home of
/// the single-row policy for [`scalar_one`], [`row`], and [`row_with_params`].
fn take_single_row(mut rows: Vec<Vec<relate::Value>>, query: &str) -> Vec<relate::Value> {
    assert_eq!(rows.len(), 1, "{query}: expected one row");
    rows.remove(0)
}

/// [`scalar`], but asserts the query returns exactly one row.
pub fn scalar_one(connection: &mut relate::Connection, query: &str) -> relate::Value {
    take_single_row(rows(connection, query), query).remove(0)
}

/// [`scalar_one`] on a fresh empty-graph connection.
pub fn fresh_scalar_one(query: &str) -> relate::Value {
    scalar_one(&mut connection(), query)
}

/// Assert that `query` raises the integer division-by-zero error.
pub fn assert_division_by_zero(conn: &mut relate::Connection, query: &str) {
    assert_eq!(
        refused_literal(conn, query),
        relate::Error::arithmetic(relate::ArithmeticFailure::DivisionByZero),
        "{query}"
    );
}

/// The single-row integer `count(…)` of `query`, which must succeed.
pub fn count(connection: &mut relate::Connection, query: &str) -> i64 {
    scalar_one(connection, query)
        .as_int()
        .unwrap_or_else(|| panic!("{query}: expected an integer scalar"))
}

/// Every column of the exactly-one row (the all-columns twin of
/// `scalar_one`) — the shared extractor the comparison and temporal test
/// files had each copied (F-1-11, F-1-12 and F-1-50).
pub fn row(connection: &mut relate::Connection, query: &str) -> Vec<relate::Value> {
    take_single_row(rows(connection, query), query)
}

/// [`row`] with a parameter map — the `query_with_params` twin.
pub fn row_with_params(
    connection: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, relate::Value>,
) -> Vec<relate::Value> {
    take_single_row(run_with_params(connection, query, params).rows, query)
}

/// Run one comparison-case table: each tuple is `(a, b, eq, lt, gt,
/// distinct)`, and the one query shape asserts all four answers at once
/// (hoisted from `comparison_semantics.rs`; F-1-54).
pub fn assert_comparison_cases(
    c: &mut relate::Connection,
    cases: &[(&str, &str, bool, bool, bool, i64)],
) {
    for &(a, b, eq, lt, gt, distinct) in cases {
        let query = format!(
            "WITH {a} AS a, {b} AS b UNWIND [a, b] AS x \
             RETURN a = b AS eq, a < b AS lt, a > b AS gt, count(DISTINCT x) AS dc"
        );
        assert_eq!(
            row(c, &query),
            vec![
                relate::Value::Bool(eq),
                relate::Value::Bool(lt),
                relate::Value::Bool(gt),
                relate::Value::Int(distinct)
            ],
            "{a} vs {b}"
        );
    }
}

/// Run one `(statement, expected)` case table over a caller-owned
/// connection: each statement must answer exactly its one scalar, and a
/// failure names the statement.
pub fn assert_scalar_cases(conn: &mut relate::Connection, cases: &[(&str, relate::Value)]) {
    for (stmt, expected) in cases {
        assert_eq!(&scalar_one(conn, stmt), expected, "{stmt}");
    }
}

/// A `YIELD` of a column the procedure does not produce must fail
/// validation with an `UnknownProcedureOutput` error naming the column.
pub fn assert_unknown_output_fails(query: &str, unknown_column: &str) {
    let mut connection = connection();
    let error = refused_literal(&mut connection, query);
    assert!(
        error.to_string().contains("UnknownProcedureOutput"),
        "error should be an unknown-output validation error, got: {error}"
    );
    assert!(
        error.to_string().contains(unknown_column),
        "error should name the unknown column `{unknown_column}`, got: {error}"
    );
}
