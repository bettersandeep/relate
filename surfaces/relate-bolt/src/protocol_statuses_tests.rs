//! The ending SUCCESS's `statuses` list at Bolt 5.4 (ADR-0941): Neo4j's GQL
//! status entries beside the unchanged legacy `notifications` list, led by
//! the one result status, ordered by Neo4j's precedence, built only when
//! the statement has notifications and only on a 5.x connection.

use std::time::Duration;

use relate_model::wire::{Notification, NotificationKind};

use crate::dialect::Dialect;
use crate::fields::NotificationConfig;
use crate::packstream::Pack;
use crate::protocol_notification_summary::{notification_summary_pairs, ResultStatus};
use crate::requests::Message;
use crate::testutil::{
    connected_client_at_with, drain_all, field, keys, read_msg, send_run, success_map,
    two_label_db, TWO_LABEL_CARTESIAN,
};
use crate::value_codec::ValueCodec;
use crate::version::BoltVersion;

/// The WARNING/UNRECOGNIZED trigger profiled: a node pattern naming a
/// label the catalog does not hold, so the result has a column and no rows.
const UNKNOWN_LABEL_READ: &str = "PROFILE MATCH (n:NotALabel) RETURN n";

/// The cartesian trigger profiled: the patterns return their one row, so
/// the result carries rows beside an informational notification.
const CARTESIAN_READ: &str = "PROFILE MATCH (a:Person), (b:City) RETURN a, b";

/// The ending SUCCESS of `cypher` on a fresh `version` session over the
/// shared two-label store.
fn ending_at(version: BoltVersion, cypher: &str) -> Pack {
    let mut client = connected_client_at_with(two_label_db(), version, vec![]);
    send_run(&mut client, cypher);
    success_map(read_msg(&mut client));
    drain_all(&mut client, Message::Pull).1
}

/// A list-valued key off `pack`, named loudly when absent.
fn list<'a>(pack: &'a Pack, key: &str) -> &'a [Pack] {
    match pack.get(key) {
        Some(Pack::List(items)) => items,
        other => panic!("`{key}` is a list on the ending summary, got {other:?}: {pack:?}"),
    }
}

/// The `gql_status` of every entry, in wire order.
fn statuses_of(ending: &Pack) -> Vec<String> {
    list(ending, "statuses")
        .iter()
        .map(|entry| field(entry, "gql_status").to_owned())
        .collect()
}

/// The entry's `diagnostic_record` as `(key, value)` pairs in wire order.
fn record_of(entry: &Pack) -> Vec<(String, String)> {
    let Some(Pack::Map(pairs)) = entry.get("diagnostic_record") else {
        panic!("a status entry carries a diagnostic_record map: {entry:?}");
    };
    pairs
        .iter()
        .map(|(key, value)| {
            (
                key.as_str().expect("record key is a string").to_owned(),
                value.as_str().expect("record value is a string").to_owned(),
            )
        })
        .collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// A result that returned a row and carries one informational notification:
/// the list is the success status, then the notification's entry, each in
/// Neo4j's entry shape (a profiled statement here, which streams its row;
/// an EXPLAIN has no columns and so reports the omitted result).
#[test]
fn an_informational_notification_follows_the_result_status() {
    let ending = ending_at(BoltVersion::V5_4, CARTESIAN_READ);
    assert_eq!(statuses_of(&ending), ["00000", "03N90"], "{ending:?}");
    let entries = list(&ending, "statuses");

    let success = &entries[0];
    assert_eq!(
        field(success, "status_description"),
        "note: successful completion"
    );
    assert!(success.get("neo4j_code").is_none() && success.get("title").is_none());
    assert_eq!(
        record_of(success),
        pairs(&[
            ("OPERATION", ""),
            ("OPERATION_CODE", "0"),
            ("CURRENT_SCHEMA", "/")
        ])
    );

    let cartesian = &entries[1];
    assert_eq!(
        field(cartesian, "neo4j_code"),
        "Neo.ClientNotification.Statement.CartesianProduct"
    );
    assert_eq!(field(cartesian, "title"), "Cartesian product");
    assert_eq!(
        record_of(cartesian),
        pairs(&[
            ("OPERATION", ""),
            ("OPERATION_CODE", "0"),
            ("CURRENT_SCHEMA", "/"),
            ("_severity", "INFORMATION"),
            ("_classification", "PERFORMANCE"),
        ])
    );
    assert!(
        !record_of(cartesian)
            .iter()
            .any(|(key, _)| key == "_position"),
        "the front-end keeps no source spans: {cartesian:?}"
    );
}

/// The status entry and the legacy entry come from one notification: the
/// description text, the code, the title, the severity and the category
/// agree field for field.
#[test]
fn a_status_entry_agrees_with_its_legacy_entry() {
    let ending = ending_at(BoltVersion::V5_4, CARTESIAN_READ);
    let legacy = &list(&ending, "notifications")[0];
    let status = list(&ending, "statuses")
        .iter()
        .find(|entry| entry.get("neo4j_code").is_some())
        .expect("one status entry carries the notification");
    assert_eq!(field(status, "neo4j_code"), field(legacy, "code"));
    assert_eq!(field(status, "title"), field(legacy, "title"));
    assert_eq!(
        field(status, "status_description"),
        field(legacy, "description")
    );
    let record = record_of(status);
    assert!(record.contains(&("_severity".to_owned(), field(legacy, "severity").to_owned())));
    assert!(record.contains(&(
        "_classification".to_owned(),
        field(legacy, "category").to_owned()
    )));
}

/// A warning over a result that has a column and no rows: no data leads,
/// then the warning (Neo4j's precedence), and the warning's own specific
/// status — not a generic `01N42` — is the one a driver reads.
#[test]
fn a_warning_over_no_rows_follows_no_data() {
    let ending = ending_at(BoltVersion::V5_4, UNKNOWN_LABEL_READ);
    assert_eq!(statuses_of(&ending), ["02000", "01N50"], "{ending:?}");
    assert_eq!(
        field(&list(&ending, "statuses")[0], "status_description"),
        "note: no data"
    );
    let warning = &list(&ending, "statuses")[1];
    assert!(record_of(warning).contains(&("_severity".to_owned(), "WARNING".to_owned())));
}

/// A statement that returns no columns reports the omitted-result status,
/// after the warning (success sorts after warnings).
#[test]
fn a_statement_without_columns_reports_the_omitted_result() {
    let ending = ending_at(BoltVersion::V5_4, "EXPLAIN MATCH (n:NotALabel) SET n.x = 1");
    assert_eq!(statuses_of(&ending), ["01N50", "00001"], "{ending:?}");
    assert_eq!(
        field(&list(&ending, "statuses")[1], "status_description"),
        "note: successful completion - omitted result"
    );
}

/// A statement with no notifications sends no `statuses` key and no
/// `notifications` key: no empty or malformed list.
#[test]
fn a_statement_without_notifications_sends_no_statuses() {
    let ending = ending_at(BoltVersion::V5_4, "RETURN 1 AS n");
    assert!(ending.get("statuses").is_none(), "{ending:?}");
    assert!(ending.get("notifications").is_none(), "{ending:?}");
}

/// A 4.4 connection's summary is exactly what it was: the legacy list is
/// there and `statuses` is not.
#[test]
fn a_4_4_connection_gets_no_statuses() {
    let ending = ending_at(BoltVersion::V4_4, CARTESIAN_READ);
    assert!(ending.get("notifications").is_some(), "{ending:?}");
    assert!(ending.get("statuses").is_none(), "{ending:?}");
}

/// The legacy list is the same bytes on both versions and the five keys
/// stay exactly `code`, `title`, `description`, `severity`, `category`.
#[test]
fn the_legacy_list_is_unchanged_by_the_statuses_key() {
    let at_5_4 = ending_at(BoltVersion::V5_4, TWO_LABEL_CARTESIAN);
    let at_4_4 = ending_at(BoltVersion::V4_4, TWO_LABEL_CARTESIAN);
    assert_eq!(at_5_4.get("notifications"), at_4_4.get("notifications"));
    let Some(Pack::Map(entry)) = list(&at_5_4, "notifications").first() else {
        panic!("the legacy list carries the cartesian entry: {at_5_4:?}");
    };
    let keys = keys(entry);
    assert_eq!(
        keys,
        ["code", "title", "description", "severity", "category"]
    );
}

/// The key sits after the legacy list and before the plan pair, so the
/// summary's key order is the legacy one with `statuses` inserted.
#[test]
fn the_statuses_key_follows_the_legacy_list() {
    let Pack::Map(entries) = ending_at(BoltVersion::V5_4, CARTESIAN_READ) else {
        panic!("the ending summary is a map");
    };
    let keys = keys(&entries);
    let at = |name: &str| keys.iter().position(|key| *key == name).unwrap();
    assert_eq!(at("statuses"), at("notifications") + 1, "{keys:?}");
}

/// The result status follows the result's columns and rows (ADR-0941
/// decision 3), whichever the statement is.
#[test]
fn the_result_status_follows_the_columns_and_rows() {
    assert_eq!(ResultStatus::of(0, false), ResultStatus::Omitted);
    assert_eq!(ResultStatus::of(0, true), ResultStatus::Omitted);
    assert_eq!(ResultStatus::of(2, false), ResultStatus::NoData);
    assert_eq!(ResultStatus::of(2, true), ResultStatus::Success);
}

/// The list's order is Neo4j's precedence for every mix: no data, then
/// warnings, then success (the result status and the `00NA*` schema notes,
/// the result status first), then informational — and a result with rows
/// leads its group with `00000`.
#[test]
fn the_list_orders_by_precedence_and_keeps_notification_order_in_a_class() {
    let notifications = [
        Notification::new(NotificationKind::CartesianProduct, "a"),
        Notification::new(NotificationKind::SchemaIndexOrConstraintAlreadyExists, "b"),
        Notification::new(NotificationKind::UnknownLabelWarning, "c"),
        Notification::new(NotificationKind::UnknownLabelWarning, "d"),
    ];
    let order = |status| {
        let pairs = notification_summary_pairs(
            &notifications,
            &NotificationConfig::default(),
            Dialect::V5_4,
            status,
        );
        statuses_of(&Pack::Map(pairs))
    };
    assert_eq!(
        order(ResultStatus::Success),
        ["01N50", "01N50", "00000", "00NA0", "03N90"]
    );
    assert_eq!(
        order(ResultStatus::NoData),
        ["02000", "01N50", "01N50", "00NA0", "03N90"]
    );
    assert_eq!(
        order(ResultStatus::Omitted),
        ["01N50", "01N50", "00001", "00NA0", "03N90"]
    );
}

/// A 4.4 dialect, which carries no `statuses`, gets the legacy list alone.
#[test]
fn a_four_four_dialect_gets_the_legacy_list_alone() {
    let notifications = [Notification::new(NotificationKind::CartesianProduct, "a")];
    let pairs = notification_summary_pairs(
        &notifications,
        &NotificationConfig::default(),
        Dialect::plain_44(),
        ResultStatus::Success,
    );
    let names = keys(&pairs);
    assert_eq!(names, ["notifications"]);
}

/// A streamed result reaches the ending summary with its rows already
/// written, so `result.rows` is empty whether or not rows were returned:
/// the caller's `rows_returned` decides the result status, not the result.
/// A profiled unknown-label read has a column, no rows and a warning.
#[test]
fn the_result_status_follows_the_callers_rows_returned_fact() {
    let db = two_label_db();
    let mut conn = db.connect().unwrap();
    let result = conn.query(UNKNOWN_LABEL_READ).unwrap();
    assert!(result.rows.is_empty() && !result.header.columns.is_empty());
    let codec = ValueCodec::new(Dialect::V5_4, result.header.namespace);
    let statuses = |rows_returned| {
        let metadata = crate::summary::ending(
            &result,
            Duration::ZERO,
            codec,
            &NotificationConfig::default(),
            rows_returned,
        )
        .unwrap();
        statuses_of(&Pack::Map(metadata))
    };
    assert_eq!(statuses(false), ["02000", "01N50"]);
    assert_eq!(statuses(true), ["01N50", "00000"]);
}
