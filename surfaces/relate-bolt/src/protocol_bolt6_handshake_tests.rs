//! The manifest-v1 handshake (ADR-1018 decision 2): a first-slot
//! `00 00 01 FF` is answered with the version menu — the marker, the
//! offered count, one singleton entry per spoken version, the server
//! capability mask — and the client's exact choice picks the version the
//! session then speaks. The pre-auth exchange is bounded before any parse
//! (ADR-1018 decision 3): the entry count, the VarInt length and the
//! choice against the offered list; every breach closes the connection
//! inside the ADR-0141 deadline.
use super::*;
use crate::packstream::Pack;
use crate::requests::Message;
use crate::testutil::{
    assert_closes, connect, drain_all, expected_manifest, failure_map, field, hello_extra_at, keys,
    manifest_offer, map, read_msg, send_run, send_struct, spawn_handler, spawn_handler_recorded,
    success_map,
};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Write the manifest offer on `client`, read and check the menu reply, and
/// return the client positioned after the menu — the preamble both manifest
/// clients share.
fn read_manifest_menu(mut client: TcpStream) -> TcpStream {
    client.write_all(&manifest_offer()).unwrap();
    client.flush().unwrap();
    let mut reply = vec![0u8; expected_manifest().len()];
    client.read_exact(&mut reply).unwrap();
    assert_eq!(reply, expected_manifest(), "the manifest reply");
    client
}

/// Connect, ask for the manifest, and read and check the reply; returns
/// the client, positioned after the menu.
fn manifest_client(db: Arc<Database>) -> TcpStream {
    read_manifest_menu(connect(spawn_handler(db, ConnConfig::default())))
}

/// [`manifest_client`] over a recorded fixture — a fresh in-memory database:
/// returns the client, positioned after the menu, beside the fixture's
/// handle so a breach test can read the server's error.
fn manifest_client_recorded() -> (TcpStream, std::thread::JoinHandle<Option<String>>) {
    let (addr, handler) = spawn_handler_recorded(
        Arc::new(Database::open(":memory:").unwrap()),
        ConnConfig::default(),
    );
    (read_manifest_menu(connect(addr)), handler)
}

/// Assert the recorded fixture reported a server breach carrying `needle`:
/// the one spelling of the join / expect / contains tail the rejection
/// tests share.
fn assert_server_breach(handler: std::thread::JoinHandle<Option<String>>, needle: &str) {
    let error = handler
        .join()
        .unwrap()
        .expect("the breach is a server error");
    assert!(error.contains(needle), "unexpected server error: {error}");
}

#[test]
fn bolt6_handshake_answers_the_marker_with_the_spoken_menu() {
    let mut client = manifest_client(Arc::new(Database::open(":memory:").unwrap()));
    // The client's exact 4.4 choice, then its empty capability mask.
    client.write_all(&[0x00, 0x00, 0x04, 0x04, 0x00]).unwrap();
    client.flush().unwrap();
    // The session serves at the chosen 4.4: a 4.4 HELLO succeeds.
    send_struct(
        &mut client,
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V4_4, vec![])],
    );
    success_map(read_msg(&mut client));
}

#[test]
fn bolt6_handshake_reads_the_exact_5_4_choice() {
    let mut client = manifest_client(Arc::new(Database::open(":memory:").unwrap()));
    client.write_all(&[0x00, 0x00, 0x04, 0x05, 0x00]).unwrap();
    client.flush().unwrap();
    // The 5.4 HELLO requires `bolt_agent` (ADR-0484 decision 3), so this
    // succeeding pins the session version, not only the choice's bytes.
    send_struct(
        &mut client,
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V5_4, vec![])],
    );
    success_map(read_msg(&mut client));
}

/// The menu now offers 6.0 (ADR-1018 decision 1), and a manifest client
/// choosing it runs a query end to end at 6.0: the HELLO SUCCESS carries
/// `protocol_version` "6.0" (decision 5) and the ending SUCCESS is the
/// `statuses`-only summary (decision 7).
#[test]
fn bolt6_offer_manifest_client_negotiates_6_0_and_runs_a_query() {
    let mut client = manifest_client(Arc::new(Database::open(":memory:").unwrap()));
    // The client's exact 6.0 choice, then its empty capability mask.
    client.write_all(&[0x00, 0x00, 0x00, 0x06, 0x00]).unwrap();
    client.flush().unwrap();
    send_struct(
        &mut client,
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V6_0, vec![])],
    );
    let hello = Pack::Map(success_map(read_msg(&mut client)));
    assert_eq!(
        field(&hello, "protocol_version"),
        "6.0",
        "a 6.0 HELLO SUCCESS names the negotiated version"
    );

    // The 6.0 session rides the 5.x LOGON gate; `"none"` authenticates under
    // the fixture's auth-none config.
    send_struct(
        &mut client,
        Message::Logon.signature(),
        vec![map(vec![("scheme", Pack::String("none".into()))])],
    );
    success_map(read_msg(&mut client));

    // One successful query: the row answers, and the ending SUCCESS is the
    // `statuses`-only summary.
    send_run(&mut client, "RETURN 1 AS n");
    success_map(read_msg(&mut client));
    let (mut records, ending) = drain_all(&mut client, Message::Pull);
    assert_eq!(records.len(), 1, "one row");
    assert_eq!(records.remove(0)[0], Pack::Int(1));
    // `drain_all` yields the ending summary as its metadata map.
    let Pack::Map(summary) = ending else {
        panic!("the ending summary is a metadata map");
    };
    let summary_keys = keys(&summary);
    assert!(
        summary_keys.contains(&"statuses"),
        "the 6.0 ending SUCCESS carries statuses: {summary_keys:?}"
    );
    assert!(
        !summary_keys.contains(&"notifications"),
        "the 6.0 ending SUCCESS carries no legacy notifications: {summary_keys:?}"
    );
}

/// A failing statement at 6.0 answers the GQL-shaped FAILURE (ADR-1018
/// decision 6): `neo4j_code`, `gql_status`, `description` and
/// `diagnostic_record`, never the classic `code`.
#[test]
fn bolt6_offer_manifest_client_reports_a_failing_query_in_the_gql_shape() {
    let mut client = manifest_client(Arc::new(Database::open(":memory:").unwrap()));
    client.write_all(&[0x00, 0x00, 0x00, 0x06, 0x00]).unwrap();
    client.flush().unwrap();
    send_struct(
        &mut client,
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V6_0, vec![])],
    );
    success_map(read_msg(&mut client));
    send_struct(
        &mut client,
        Message::Logon.signature(),
        vec![map(vec![("scheme", Pack::String("none".into()))])],
    );
    success_map(read_msg(&mut client));

    // `$missing` names no supplied parameter: the RUN fails.
    send_run(&mut client, "RETURN $missing AS x");
    let failure = failure_map(read_msg(&mut client));
    let Pack::Map(entries) = &failure else {
        unreachable!("failure_map yields a map")
    };
    let failure_keys = keys(entries);
    for key in [
        "neo4j_code",
        "message",
        "gql_status",
        "description",
        "diagnostic_record",
    ] {
        assert!(
            failure_keys.contains(&key),
            "the 6.0 FAILURE carries {key}: {failure_keys:?}"
        );
    }
    assert!(
        !failure_keys.contains(&"code"),
        "the 6.0 FAILURE never carries the classic code: {failure_keys:?}"
    );
    assert_eq!(
        field(&failure, "neo4j_code"),
        "Neo.ClientError.Statement.ParameterMissing"
    );
}

/// A legacy four-slot exchange naming 4.4 or 5.4 still negotiates that
/// version: offering 6.0 changes no legacy client's reply (ADR-1018
/// decision 1, "4.4 and 5.4 stay byte-identical").
#[test]
fn bolt6_offer_legacy_exchange_still_gets_4_4_or_5_4() {
    for (slots, reply, version) in [
        (
            [[0x00, 0x00, 0x04, 0x04], [0x00; 4], [0x00; 4], [0x00; 4]],
            [0x00, 0x00, 0x04, 0x04],
            BoltVersion::V4_4,
        ),
        (
            [[0x00, 0x04, 0x04, 0x05], [0x00; 4], [0x00; 4], [0x00; 4]],
            [0x00, 0x00, 0x04, 0x05],
            BoltVersion::V5_4,
        ),
    ] {
        let db = Arc::new(Database::open(":memory:").unwrap());
        let mut client = connect(spawn_handler(db, ConnConfig::default()));
        let mut offer = vec![0x60, 0x60, 0xB0, 0x17];
        offer.extend_from_slice(slots.as_flattened());
        client.write_all(&offer).unwrap();
        client.flush().unwrap();
        let mut answered = [0u8; 4];
        client.read_exact(&mut answered).unwrap();
        assert_eq!(answered, reply, "legacy proposal {slots:02X?}");
        // The reply names the version the session speaks: its HELLO succeeds.
        send_struct(
            &mut client,
            Message::Hello.signature(),
            vec![hello_extra_at(version, vec![])],
        );
        success_map(read_msg(&mut client));
    }
}

/// The choice's capability VarInt is a u64: ten minimal bytes are the
/// accepted boundary of the VarInt cap.
#[test]
fn bolt6_handshake_accepts_a_ten_byte_capability_varint() {
    let mut client = manifest_client(Arc::new(Database::open(":memory:").unwrap()));
    client.write_all(&[0x00, 0x00, 0x04, 0x04]).unwrap();
    client
        .write_all(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01])
        .unwrap();
    client.flush().unwrap();
    send_struct(
        &mut client,
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V4_4, vec![])],
    );
    success_map(read_msg(&mut client));
}

/// The first message behind the choice is pipelined: one write carries the
/// whole exchange and the chunked HELLO, and the session reads the HELLO
/// after the choice.
#[test]
fn bolt6_handshake_reads_a_pipelined_first_message() {
    let db = Arc::new(Database::open(":memory:").unwrap());
    let mut client = connect(spawn_handler(db, ConnConfig::default()));
    let mut offer = manifest_offer();
    offer.extend_from_slice(&[0x00, 0x00, 0x04, 0x04, 0x00]);
    offer.extend_from_slice(&crate::packstream::struct_msg(
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V4_4, vec![])],
    ));
    client.write_all(&offer).unwrap();
    client.flush().unwrap();

    let mut reply = vec![0u8; expected_manifest().len()];
    client.read_exact(&mut reply).unwrap();
    assert_eq!(reply, expected_manifest(), "the manifest reply");
    success_map(read_msg(&mut client));
}

/// Ten continuation bytes: a u64 needs ten, so a tenth byte that still
/// asks for more is an overlong VarInt and the connection closes.
#[test]
fn bolt6_handshake_rejects_an_overlong_varint() {
    let (mut client, handler) = manifest_client_recorded();
    client.write_all(&[0x00, 0x00, 0x04, 0x04]).unwrap();
    client.write_all(&[0xFF; 10]).unwrap();
    client.flush().unwrap();
    assert_closes(&mut client, "an overlong manifest VarInt must close");
    assert_server_breach(handler, "manifest VarInt is longer than ten bytes");
}

/// `80 00` writes zero in two groups where one would do: a non-canonical
/// VarInt is refused, like a value the client spent more bytes on.
#[test]
fn bolt6_handshake_rejects_a_non_canonical_varint() {
    let (mut client, handler) = manifest_client_recorded();
    client
        .write_all(&[0x00, 0x00, 0x04, 0x04, 0x80, 0x00])
        .unwrap();
    client.flush().unwrap();
    assert_closes(&mut client, "a non-canonical manifest VarInt must close");
    assert_server_breach(handler, "manifest VarInt is not canonical");
}

/// The choice is four bytes exactly: a client that sends fewer and stops
/// writing leaves a truncated choice and the connection closes.
#[test]
fn bolt6_handshake_rejects_a_truncated_choice() {
    let mut client = manifest_client(Arc::new(Database::open(":memory:").unwrap()));
    client.write_all(&[0x00, 0x00]).unwrap();
    client.flush().unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    assert_closes(&mut client, "a truncated manifest choice must close");
}

/// A choice no offered entry names — 5.0, then Bolt 6.1 — closes without a
/// session (ADR-1018 decision 2: only a choice inside the menu serves).
#[test]
fn bolt6_handshake_rejects_a_choice_not_offered() {
    for choice in [[0x00, 0x00, 0x00, 0x05], [0x00, 0x00, 0x01, 0x06]] {
        let (mut client, handler) = manifest_client_recorded();
        client.write_all(&choice).unwrap();
        client.write_all(&[0x00]).unwrap();
        client.flush().unwrap();
        assert_closes(&mut client, "an unoffered manifest choice must close");
        assert_server_breach(handler, "is not an offered version");
    }
}

/// The ADR-0141 deadline spans the manifest: a client that reads the menu
/// and stalls before its choice is closed, and no session starts.
#[test]
fn bolt6_handshake_deadline_expiry_mid_manifest_starts_no_session() {
    let db = Arc::new(Database::open(":memory:").unwrap());
    let limits = ConnLimits {
        handshake_timeout: Some(Duration::from_millis(200)),
        idle_timeout: Some(Duration::from_secs(300)),
        ..ConnLimits::default()
    };
    let mut client = connect(spawn_handler(
        db,
        ConnConfig {
            limits,
            ..Default::default()
        },
    ));
    client.write_all(&manifest_offer()).unwrap();
    client.flush().unwrap();
    let mut reply = vec![0u8; expected_manifest().len()];
    client.read_exact(&mut reply).unwrap();
    assert_closes(
        &mut client,
        "a client stalled before its manifest choice must be closed by the handshake timeout",
    );
}
