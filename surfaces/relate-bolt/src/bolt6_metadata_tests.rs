//! Bolt 6.0 session metadata and notification keys (ADR-1018 decisions 5,
//! 7 and 8): the HELLO/LOGON/BEGIN/RUN metadata keys and the `statuses`
//! entry shapes at 6.0, pinned against the probe transcripts under
//! `tests/compat/scripts/reference/v6.0/`, with 4.4 and 5.4 unchanged.
//!
//! The tests drive the session's own dispatch at [`BoltVersion::V6_0`]
//! directly, so each metadata shape is pinned without the handshake; the
//! 6.0 negotiation itself is pinned by `bolt6_offer`.

use relate::Database;

use crate::dialect::Dialect;
use crate::fields::NOTIFICATIONS_DISABLED_CLASSIFICATIONS;
use crate::packstream::{decode, encode, Pack};
use crate::protocol::ConnConfig;
use crate::requests::Message;
use crate::session::{Flow, Session};
use crate::testutil::{field, hello_extra_at, keys, map, success_map};
use crate::version::BoltVersion;

/// The server identity and advertised address the probe transcripts record
/// (`hello-logon-6-0.bolt`), so a reply map lines up with the probe apart
/// from the values the server genuinely owns.
fn probe_config() -> ConnConfig {
    ConnConfig {
        server_identity: "Neo4j/2026.11.0".into(),
        local_address: "localhost:7687".into(),
        ..ConnConfig::default()
    }
}

/// A session at `version` over a fresh in-memory store, with the probe's
/// identity configured.
fn session_at(version: BoltVersion) -> (Session, ConnConfig) {
    let db = Database::open(":memory:").unwrap();
    let config = probe_config();
    let conn = db.connect().unwrap();
    (Session::new(conn, &config, version), config)
}

/// Encode `messages` as request payloads, dispatch them through the
/// session, and decode every framed reply the session wrote — the one
/// exchange body the metadata tests share.
fn exchange(session: Session, config: &ConnConfig, messages: Vec<Pack>) -> (Session, Vec<Pack>) {
    let payloads = messages
        .into_iter()
        .map(|message| encode(&message).expect("a test request encodes"))
        .collect();
    let mut out = Vec::new();
    let session = match session
        .serve_batch(&mut out, payloads, config)
        .expect("the session answers")
    {
        Flow::Continue(session) => session,
        Flow::Close => panic!("the session closed on a valid exchange"),
    };
    (session, decode_replies(&out))
}

/// Every framed reply in `framed`, in wire order.
fn decode_replies(mut framed: &[u8]) -> Vec<Pack> {
    let mut replies = Vec::new();
    while !framed.is_empty() {
        let payload = crate::framing::read_message(&mut framed).expect("a framed reply");
        replies.push(decode(&payload).expect("a decodable reply"));
    }
    replies
}

fn hello(version: BoltVersion) -> Pack {
    Pack::Struct {
        tag: Message::Hello.signature(),
        fields: vec![hello_extra_at(version, vec![])],
    }
}

/// LOGON `{"scheme": "none"}`, which authenticates under the fixtures'
/// auth-none config.
fn logon_none() -> Pack {
    Pack::Struct {
        tag: Message::Logon.signature(),
        fields: vec![map(vec![("scheme", Pack::String("none".into()))])],
    }
}

fn begin(entries: Vec<(&str, Pack)>) -> Pack {
    Pack::Struct {
        tag: Message::Begin.signature(),
        fields: vec![map(entries)],
    }
}

fn run(cypher: &str, extra: Vec<(&str, Pack)>) -> Pack {
    Pack::Struct {
        tag: Message::Run.signature(),
        fields: vec![Pack::String(cypher.into()), Pack::Map(vec![]), map(extra)],
    }
}

fn pull_all() -> Pack {
    Pack::Struct {
        tag: Message::Pull.signature(),
        fields: vec![map(vec![("n", Pack::Int(-1))])],
    }
}

/// The session past HELLO and LOGON at a 5.x version.
fn opened_at(version: BoltVersion) -> (Session, ConnConfig) {
    let (session, config) = session_at(version);
    let (session, _) = exchange(session, &config, vec![hello(version)]);
    let (session, _) = exchange(session, &config, vec![logon_none()]);
    (session, config)
}

/// The metadata map of the one reply in `reply`.
fn sole_success(reply: Pack) -> Vec<(Pack, Pack)> {
    success_map(reply)
}

/// A Pack map's entries, named loudly otherwise.
fn entries(pack: &Pack) -> &[(Pack, Pack)] {
    match pack {
        Pack::Map(entries) => entries,
        other => panic!("expected a map, got {other:?}"),
    }
}

/// One map entry off `metadata`, by key.
fn entry<'a>(metadata: &'a [(Pack, Pack)], key: &str) -> &'a Pack {
    metadata
        .iter()
        .find(|(k, _)| k.as_str() == Some(key))
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("missing `{key}` in {metadata:?}"))
}

/// The HELLO SUCCESS at 6.0 is `{server, protocol_version, connection_id,
/// hints}` in the probe's order, `protocol_version` the `"6.0"` the
/// `hello-logon-6-0.bolt` transcript records; at 5.4 the key is absent.
#[test]
fn hello_success_carries_protocol_version_at_6_0_only() {
    let (session, config) = session_at(BoltVersion::V6_0);
    let (_, replies) = exchange(session, &config, vec![hello(BoltVersion::V6_0)]);
    let metadata = sole_success(replies.into_iter().next().expect("the HELLO SUCCESS"));
    assert_eq!(
        keys(&metadata),
        ["server", "protocol_version", "connection_id", "hints"],
        "the probe's HELLO SUCCESS key order"
    );
    assert_eq!(
        field(&Pack::Map(metadata), "protocol_version"),
        "6.0",
        "the probe's protocol_version"
    );

    let (session, config) = session_at(BoltVersion::V5_4);
    let (_, replies) = exchange(session, &config, vec![hello(BoltVersion::V5_4)]);
    assert_eq!(
        keys(&sole_success(
            replies.into_iter().next().expect("the HELLO SUCCESS")
        )),
        ["server", "connection_id", "hints"],
        "a 5.4 HELLO SUCCESS keeps its keys"
    );
}

/// The LOGON SUCCESS at 6.0 is `{advertised_address}` — the connection's
/// own address, the key `hello-logon-6-0.bolt` records; 5.4 answers `{}`.
#[test]
fn logon_success_carries_advertised_address_at_6_0_only() {
    for (version, expected) in [
        (BoltVersion::V6_0, vec!["advertised_address"]),
        (BoltVersion::V5_4, Vec::new()),
    ] {
        let (session, config) = session_at(version);
        let (session, _) = exchange(session, &config, vec![hello(version)]);
        let (_, replies) = exchange(session, &config, vec![logon_none()]);
        let metadata = sole_success(replies.into_iter().next().expect("the LOGON SUCCESS"));
        assert_eq!(keys(&metadata), expected, "LOGON SUCCESS at {version:?}");
        if version == BoltVersion::V6_0 {
            assert_eq!(
                field(&Pack::Map(metadata), "advertised_address"),
                "localhost:7687"
            );
        }
    }
}

/// BEGIN and the autocommit RUN carry `db` at 6.0 — `transaction-6-0.bolt`
/// and `autocommit-6-0.bolt` — while the in-transaction RUN carries `qid`
/// alone; 5.4 sends `{}` and its ADR-0309 RUN keys.
#[test]
fn begin_and_run_success_carry_db_at_6_0_only() {
    let (session, config) = opened_at(BoltVersion::V6_0);
    let (session, replies) = exchange(session, &config, vec![begin(vec![])]);
    let metadata = sole_success(replies.into_iter().next().expect("the BEGIN SUCCESS"));
    assert_eq!(keys(&metadata), ["db"]);
    assert_eq!(field(&Pack::Map(metadata), "db"), "neo4j");

    let (_, replies) = exchange(session, &config, vec![run("RETURN 1 AS n", vec![])]);
    assert_eq!(
        keys(&sole_success(
            replies.into_iter().next().expect("the RUN SUCCESS")
        )),
        ["fields", "columnTypes", "t_first", "qid"],
        "a RUN inside the started transaction names qid, never db"
    );

    let (session, config) = opened_at(BoltVersion::V6_0);
    let (_, replies) = exchange(session, &config, vec![run("RETURN 1 AS n", vec![])]);
    let metadata = sole_success(replies.into_iter().next().expect("the RUN SUCCESS"));
    assert_eq!(
        keys(&metadata),
        ["fields", "columnTypes", "t_first", "db"],
        "an autocommit RUN SUCCESS names db"
    );
    assert_eq!(
        entry(&metadata, "fields"),
        &Pack::List(vec![Pack::String("n".into())])
    );
    assert_eq!(field(&Pack::Map(metadata), "db"), "neo4j");

    let (session, config) = opened_at(BoltVersion::V5_4);
    let (_, replies) = exchange(session, &config, vec![begin(vec![])]);
    assert_eq!(
        keys(&sole_success(
            replies.into_iter().next().expect("the BEGIN SUCCESS")
        )),
        Vec::<&str>::new(),
        "a 5.4 BEGIN SUCCESS is the empty map"
    );
    let (session, config) = opened_at(BoltVersion::V5_4);
    let (_, replies) = exchange(session, &config, vec![run("RETURN 1 AS n", vec![])]);
    assert_eq!(
        keys(&sole_success(
            replies.into_iter().next().expect("the RUN SUCCESS")
        )),
        ["fields", "columnTypes", "t_first"],
        "a 5.4 autocommit RUN SUCCESS keeps its keys"
    );
}

/// The ending SUCCESS of `cypher` at `version`, drained to the end.
fn ending(session: Session, config: &ConnConfig, cypher: &str) -> Vec<(Pack, Pack)> {
    let (_, replies) = exchange(session, config, vec![run(cypher, vec![]), pull_all()]);
    success_map(replies.into_iter().last().expect("the ending SUCCESS"))
}

/// The ending's `statuses` entries, each as its own `(key, value)` list.
fn status_entries(ending: &[(Pack, Pack)]) -> Vec<Vec<(Pack, Pack)>> {
    match entry(ending, "statuses") {
        Pack::List(entries) => entries.iter().map(entry_map).collect(),
        other => panic!("statuses is a list: {other:?}"),
    }
}

fn entry_map(entry: &Pack) -> Vec<(Pack, Pack)> {
    match entry {
        Pack::Map(entries) => entries.clone(),
        other => panic!("a status entry is a map: {other:?}"),
    }
}

/// The ending SUCCESS at 6.0 carries `statuses` and no legacy
/// `notifications`, always — even a result with no notification — led by
/// the two-key result status (`autocommit-6-0.bolt`).
#[test]
fn statuses_is_always_present_at_6_0_and_legacy_notifications_is_not() {
    let (session, config) = opened_at(BoltVersion::V6_0);
    let ending = ending(session, &config, "RETURN 1 AS n");
    assert!(
        !ending
            .iter()
            .any(|(key, _)| key.as_str() == Some("notifications")),
        "6.0 carries no legacy notifications: {ending:?}"
    );
    let statuses = status_entries(&ending);
    assert_eq!(statuses.len(), 1, "the result status alone: {statuses:?}");
    assert_eq!(keys(&statuses[0]), ["gql_status", "status_description"]);
    assert_eq!(
        field(&Pack::Map(statuses[0].clone()), "gql_status"),
        "00000"
    );
    assert_eq!(
        field(&Pack::Map(statuses[0].clone()), "status_description"),
        "note: successful completion"
    );

    let (session, config) = opened_at(BoltVersion::V5_4);
    let (_, replies) = exchange(
        session,
        &config,
        vec![run("RETURN 1 AS n", vec![]), pull_all()],
    );
    let ending = success_map(replies.into_iter().last().expect("the ending SUCCESS"));
    assert!(
        !ending
            .iter()
            .any(|(key, _)| matches!(key.as_str(), Some("statuses" | "notifications"))),
        "a 5.4 result without notifications carries neither key: {ending:?}"
    );
}

/// A notification entry at 6.0 is the probe's six keys — `gql_status`,
/// `neo4j_code`, `description`, `status_description`, `title`,
/// `diagnostic_record` — its record carrying `_classification` and
/// `_severity` (`unknown-label-6-0.bolt`); 5.4 keeps the five-key legacy
/// entry beside the unchanged `notifications` list.
#[test]
fn notification_entries_use_the_gql_keys_at_6_0() {
    // PROFILE is the trigger: a plain run carries no statement-scoped
    // notification (ADR-0363, ADR-0876), the same trigger the 5.4 statuses
    // tests use.
    let cypher = "PROFILE MATCH (n:ThisLabelDoesNotExist) RETURN n";
    let (session, config) = opened_at(BoltVersion::V6_0);
    let statuses = status_entries(&ending(session, &config, cypher));
    assert_eq!(
        statuses.len(),
        2,
        "the result status and the warning: {statuses:?}"
    );
    assert_eq!(
        field(&Pack::Map(statuses[0].clone()), "gql_status"),
        "02000",
        "the result status of a columned, no-row result, the probe's pair"
    );

    let warning = Pack::Map(statuses[1].clone());
    assert_eq!(
        keys(entries(&warning)),
        [
            "gql_status",
            "neo4j_code",
            "description",
            "status_description",
            "title",
            "diagnostic_record"
        ]
    );
    assert_eq!(field(&warning, "gql_status"), "01N50");
    assert_eq!(
        field(&warning, "neo4j_code"),
        "Neo.ClientNotification.Statement.UnknownLabelWarning"
    );
    assert_eq!(field(&warning, "title"), "Unknown label");
    let record = entry_map(entry(entries(&warning), "diagnostic_record"));
    assert_eq!(keys(&record), ["_classification", "_severity"]);
    assert_eq!(
        field(&Pack::Map(record.clone()), "_classification"),
        "UNRECOGNIZED"
    );
    assert_eq!(field(&Pack::Map(record), "_severity"), "WARNING");

    let (session, config) = opened_at(BoltVersion::V5_4);
    let ending = ending(session, &config, cypher);
    let Pack::List(notifications) = entry(&ending, "notifications") else {
        panic!("a 5.4 result with a notification carries the legacy list: {ending:?}");
    };
    assert_eq!(
        keys(&entry_map(&notifications[0])),
        ["code", "title", "description", "severity", "category"],
        "the 5.4 five-key legacy entry is unchanged"
    );
    assert!(
        notifications.iter().all(|entry| !entry_map(entry)
            .iter()
            .any(|(key, _)| key.as_str() == Some("status_description"))),
        "the 6.0 entry keys never reach 5.4"
    );
}

/// The filter's 6.0 `notifications_disabled_classifications` key drops a
/// classification's entries (ADR-1018 decision 8); the same key is outside
/// the 5.4 vocabulary and filters nothing there.
#[test]
fn disabled_classifications_filter_at_6_0_only() {
    let cypher = "PROFILE MATCH (n:ThisLabelDoesNotExist) RETURN n";
    let disabled = || {
        vec![(
            NOTIFICATIONS_DISABLED_CLASSIFICATIONS,
            Pack::List(vec![Pack::String("UNRECOGNIZED".into())]),
        )]
    };
    let drain = |session: Session, config: &ConnConfig| {
        let (_, replies) = exchange(session, config, vec![run(cypher, disabled()), pull_all()]);
        success_map(replies.into_iter().last().expect("the ending SUCCESS"))
    };

    let (session, config) = opened_at(BoltVersion::V6_0);
    let ending = drain(session, &config);
    let statuses = status_entries(&ending);
    assert_eq!(
        statuses.len(),
        1,
        "only the result status survives: {statuses:?}"
    );

    let (session, config) = opened_at(BoltVersion::V5_4);
    let ending = drain(session, &config);
    let Pack::List(notifications) = entry(&ending, "notifications") else {
        panic!("the unknown key filters nothing at 5.4: {ending:?}");
    };
    assert_eq!(notifications.len(), 1, "{notifications:?}");
}

/// The capability table is the one gate for these differences: each one
/// reads a named capability, and the 6.0 answers are the facts the tests
/// above exercised.
#[test]
fn the_metadata_capabilities_answer_at_each_dialect() {
    for dialect in [Dialect::plain_44(), Dialect::at_5_4()] {
        assert!(!dialect.carries_protocol_version(), "{dialect:?}");
        assert!(!dialect.carries_advertised_address(), "{dialect:?}");
        assert!(!dialect.carries_session_db(), "{dialect:?}");
        assert!(!dialect.carries_statuses_summary(), "{dialect:?}");
        assert!(!dialect.uses_gql_notification_keys(), "{dialect:?}");
    }
    let at_6_0 = Dialect::at_6_0();
    assert!(at_6_0.carries_protocol_version());
    assert!(at_6_0.carries_advertised_address());
    assert!(at_6_0.carries_session_db());
    assert!(at_6_0.carries_statuses_summary());
    assert!(at_6_0.uses_gql_notification_keys());
}

// The 5.4 and 4.4 metadata bytes are pinned by the compat corpus replay
// (`cargo test -p relate-bolt --test bolt_compat`), which reads every
// replayed script's SUCCESS map verbatim.
