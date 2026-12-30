//! The ending-summary notifications policy (ADR-0363 decision 11): the list
//! rides only the SUCCESS that ends the result — the PULL or DISCARD with
//! `has_more == false` — beside the plan pair, never RUN SUCCESS. The entry
//! pairs and their order come from the engine's typed Neo4j-shaped entry
//! function, so the vocabulary, the five keys, their wire order and the
//! remedy folded into `description` are spelled once in `relate-model`.
//! The Bolt 5.2 filter keys shape the list here (ADR-0484 decision 8): the
//! statement's config drops entries below the minimum severity and in
//! disabled categories before the entry is built.
//!
//! The same filtered list also becomes the `statuses` key (ADR-0941): the
//! GQL status entries a driver reads for `gql_status_objects`, led by the
//! one result status. Both keys are built from the one filtered list, so
//! the legacy entry and the status entry cannot disagree, and a statement
//! with no notifications builds neither on 4.4 and 5.4.
//!
//! Bolt 6.0 changes the shape behind two capabilities (ADR-1018 decisions
//! 7 and 8): the ending SUCCESS carries `statuses` alone, always, even
//! with no notification; and each notification entry carries the six GQL
//! keys instead of the five legacy ones. 4.4 and 5.4 keep their bytes.

use relate_model::wire::{
    notification_keys, notification_to_neo4j_entries, status_keys, GqlStatusClass, Notification,
};

use crate::dialect::Dialect;
use crate::fields::NotificationConfig;
use crate::packstream::Pack;

/// The entry shape inside a `statuses` list (ADR-0941, ADR-1018 decision
/// 8), read from the dialect's one capability axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryShape {
    /// 5.4's five keys: `gql_status`, `status_description`,
    /// `neo4j_code`, `title` and a `diagnostic_record` carrying Neo4j's
    /// `OPERATION`/`OPERATION_CODE`/`CURRENT_SCHEMA` defaults.
    Legacy,
    /// 6.0's six keys: `gql_status`, `neo4j_code`, `description`,
    /// `status_description`, `title` and a `diagnostic_record` carrying
    /// the server's `_classification`/`_severity`.
    Gql,
}

impl EntryShape {
    fn of(dialect: Dialect) -> EntryShape {
        if dialect.uses_gql_notification_keys() {
            EntryShape::Gql
        } else {
            EntryShape::Legacy
        }
    }
}

/// One notification's ending-summary map, packed directly from the engine's
/// ordered `(key, value)` entries: `code`, `title`, `description`,
/// `severity`, `category`, with the effective remedy folded into
/// `description`. No JSON object is built or re-read, so the engine's entry
/// order is the wire order.
fn notification_entry(notification: &Notification) -> Pack {
    Pack::Map(
        notification_to_neo4j_entries(notification)
            .into_iter()
            .map(|(key, value)| (Pack::String(key.into()), Pack::String(value)))
            .collect(),
    )
}

/// The one result status a `statuses` list carries (ADR-0941 decision 3):
/// a driver that reads `statuses` adds none of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResultStatus {
    /// `00000`: the result returned rows.
    Success,
    /// `02000`: the result has columns and returned no rows.
    NoData,
    /// `00001`: the statement returns no columns.
    Omitted,
}

impl ResultStatus {
    /// The status of a result with `columns` columns that did or did not
    /// return a row.
    pub(crate) fn of(columns: usize, rows_returned: bool) -> ResultStatus {
        match (columns, rows_returned) {
            (0, _) => ResultStatus::Omitted,
            (_, false) => ResultStatus::NoData,
            _ => ResultStatus::Success,
        }
    }

    /// The GQLSTATUS value and its description, as Neo4j words them.
    fn gql(self) -> (&'static str, &'static str) {
        match self {
            ResultStatus::Success => ("00000", "note: successful completion"),
            ResultStatus::NoData => ("02000", "note: no data"),
            ResultStatus::Omitted => ("00001", "note: successful completion - omitted result"),
        }
    }
}

fn pack_string(value: &str) -> Pack {
    Pack::String(value.into())
}

/// A status entry's `diagnostic_record`: Neo4j's three default keys, then
/// the notification's `_severity` and `_classification` when it has them.
fn diagnostic_record(notification: Option<&Notification>) -> Pack {
    let mut record = vec![
        (pack_string(status_keys::OPERATION), pack_string("")),
        (pack_string(status_keys::OPERATION_CODE), pack_string("0")),
        (pack_string(status_keys::CURRENT_SCHEMA), pack_string("/")),
    ];
    if let Some(notification) = notification {
        record.push((
            pack_string(status_keys::SEVERITY),
            pack_string(notification.severity().as_str()),
        ));
        record.push((
            pack_string(status_keys::CLASSIFICATION),
            pack_string(notification.category().as_str()),
        ));
    }
    Pack::Map(record)
}

/// The result status's entry: no `neo4j_code` or `title`, as Neo4j sends
/// it. 5.4 carries the default diagnostic record; 6.0's entry is exactly
/// `{gql_status, status_description}` (ADR-1018 decision 7).
fn result_status_entry(status: ResultStatus, shape: EntryShape) -> (GqlStatusClass, Pack) {
    let (gql_status, description) = status.gql();
    let mut entries = vec![
        (
            pack_string(notification_keys::GQL_STATUS),
            pack_string(gql_status),
        ),
        (
            pack_string(status_keys::STATUS_DESCRIPTION),
            pack_string(description),
        ),
    ];
    if shape == EntryShape::Legacy {
        entries.push((
            pack_string(status_keys::DIAGNOSTIC_RECORD),
            diagnostic_record(None),
        ));
    }
    (GqlStatusClass::of(gql_status), Pack::Map(entries))
}

/// One notification's 5.4 status entry (ADR-0941 decision 2): its
/// specific `gql_status`, the legacy description text as
/// `status_description`, the legacy `code` as `neo4j_code`, its `title`,
/// and the diagnostic record carrying severity and category. No
/// `_position`: the front-end keeps no source spans.
fn notification_status_entry(notification: &Notification) -> (GqlStatusClass, Pack) {
    (
        notification.gql_status_class(),
        Pack::Map(vec![
            (
                pack_string(notification_keys::GQL_STATUS),
                pack_string(notification.gql_status()),
            ),
            (
                pack_string(status_keys::STATUS_DESCRIPTION),
                Pack::String(notification.folded_description()),
            ),
            (
                pack_string(status_keys::NEO4J_CODE),
                pack_string(notification.code()),
            ),
            (
                pack_string(notification_keys::TITLE),
                pack_string(notification.title()),
            ),
            (
                pack_string(status_keys::DIAGNOSTIC_RECORD),
                diagnostic_record(Some(notification)),
            ),
        ]),
    )
}

/// One notification's 6.0 status entry (ADR-1018 decision 8): the six GQL
/// keys, in the probe's order — `gql_status`, `neo4j_code`, `description`,
/// `status_description`, `title`, `diagnostic_record`. `description` is
/// the instance detail and `status_description` the same text with the
/// effective remedy folded in (ADR-0363 decision 12), the engine's two
/// facts under the probe's two keys.
fn gql_notification_status_entry(notification: &Notification) -> (GqlStatusClass, Pack) {
    (
        notification.gql_status_class(),
        Pack::Map(vec![
            (
                pack_string(notification_keys::GQL_STATUS),
                pack_string(notification.gql_status()),
            ),
            (
                pack_string(status_keys::NEO4J_CODE),
                pack_string(notification.code()),
            ),
            (
                pack_string(notification_keys::DESCRIPTION),
                Pack::String(notification.description().to_owned()),
            ),
            (
                pack_string(status_keys::STATUS_DESCRIPTION),
                Pack::String(notification.folded_description()),
            ),
            (
                pack_string(notification_keys::TITLE),
                pack_string(notification.title()),
            ),
            (
                pack_string(status_keys::DIAGNOSTIC_RECORD),
                gql_diagnostic_record(notification),
            ),
        ]),
    )
}

/// A 6.0 status entry's `diagnostic_record` (ADR-1018 decision 8): the
/// server's `_classification` and `_severity`, the driver filling Neo4j's
/// `OPERATION`/`OPERATION_CODE`/`CURRENT_SCHEMA` defaults. No
/// `_position`: the front-end keeps no source spans (ADR-1018 decision 6
/// emits one only where a position is known).
fn gql_diagnostic_record(notification: &Notification) -> Pack {
    Pack::Map(vec![
        (
            pack_string(status_keys::CLASSIFICATION),
            pack_string(notification.category().as_str()),
        ),
        (
            pack_string(status_keys::SEVERITY),
            pack_string(notification.severity().as_str()),
        ),
    ])
}

/// The ending summary's `statuses` list: the result status and one entry
/// per kept notification, ordered by Neo4j's precedence (no data, warnings,
/// success, informational) with the result status leading its group and
/// notification order kept within a group.
fn statuses_pack(kept: &[&Notification], status: ResultStatus, shape: EntryShape) -> Pack {
    let mut entries: Vec<(GqlStatusClass, Pack)> = Vec::with_capacity(kept.len() + 1);
    entries.push(result_status_entry(status, shape));
    entries.extend(match shape {
        EntryShape::Legacy => kept
            .iter()
            .map(|n| notification_status_entry(n))
            .collect::<Vec<_>>(),
        EntryShape::Gql => kept
            .iter()
            .map(|n| gql_notification_status_entry(n))
            .collect::<Vec<_>>(),
    });
    entries.sort_by_key(|(class, _)| *class);
    Pack::List(entries.into_iter().map(|(_, entry)| entry).collect())
}

/// The ending summary's notification keys (ADR-0363 decision 11, filtered
/// by the statement's ADR-0484 decision 8 config; ADR-0941, ADR-1018
/// decisions 7 and 8), read from the dialect's capabilities:
///
/// - 4.4 and 5.4: nothing when the result carries no notifications or the
///   filter dropped them all — both keys are omitted — else the legacy
///   `notifications` list, unchanged (exactly `code`, `title`,
///   `description`, `severity`, `category`, remedy folded into
///   `description`, no `position`), and on 5.4 the `statuses` list beside
///   it, led by the result's own status.
/// - 6.0: the `statuses` list alone, always present even with no kept
///   notification, led by the result's own status.
pub(crate) fn notification_summary_pairs(
    notifications: &[Notification],
    config: &NotificationConfig,
    dialect: Dialect,
    status: ResultStatus,
) -> Vec<(Pack, Pack)> {
    let kept: Vec<&Notification> = notifications.iter().filter(|n| config.keeps(n)).collect();
    let shape = EntryShape::of(dialect);
    if dialect.carries_statuses_summary() {
        return vec![(
            Pack::String(notification_keys::STATUSES.into()),
            statuses_pack(&kept, status, shape),
        )];
    }
    if kept.is_empty() {
        return Vec::new();
    }
    let mut pairs = vec![(
        Pack::String(notification_keys::NOTIFICATIONS.into()),
        Pack::List(kept.iter().map(|n| notification_entry(n)).collect()),
    )];
    if dialect.carries_gql_statuses() {
        pairs.push((
            Pack::String(notification_keys::STATUSES.into()),
            statuses_pack(&kept, status, shape),
        ));
    }
    pairs
}
