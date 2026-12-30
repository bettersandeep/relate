//! The two wire refusals that answer a FAILURE instead of a dropped
//! connection: a request nested past the engine's value depth (recoverable)
//! and a message past the wire cap (a reply, a half-close, a bounded drain,
//! then the close). Every test reads the reply through a raw socket.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use relate_core::MAX_WIRE_MESSAGE_BYTES;

use crate::failures::{RefusalClass, REQUEST_INVALID_CODE};
use crate::packstream::{chunk_message, decode, struct_msg};
use crate::requests::Message;
use crate::testutil::{
    assert_closes, connected_client, failure_map, field, read_msg, send_reset, success_map,
};

/// The deepest value the engine accepts, and so the deepest the wire does.
const VALUE_LEVELS: usize = relate::MAX_VALUE_DEPTH as usize;

/// A RUN of `RETURN $p AS p` whose parameter `p` is a list nested `depth`
/// levels, hand-encoded: the client encoder shares the limit under test.
fn run_echo_payload(depth: usize) -> Vec<u8> {
    let mut payload = vec![0xB3, Message::Run.signature(), 0x8E];
    payload.extend_from_slice(b"RETURN $p AS p");
    payload.extend_from_slice(&[0xA1, 0x81, b'p']);
    payload.extend(std::iter::repeat_n(0x91, depth));
    payload.push(0xC0);
    payload.push(0xA0);
    payload
}

fn send_payload(client: &mut TcpStream, payload: &[u8]) {
    client.write_all(&chunk_message(payload)).unwrap();
    client.flush().unwrap();
}

#[test]
fn every_refusal_class_maps_to_a_client_error_and_a_gql_status() {
    for class in RefusalClass::ALL {
        assert_eq!(
            class.failure().code(),
            REQUEST_INVALID_CODE,
            "{class:?} is a ClientError"
        );
        let (status, description) = class.failure().gql();
        assert_eq!(status.len(), 5, "{class:?} has a five-character GQL status");
        assert!(
            !description.is_empty(),
            "{class:?} has a status description"
        );
    }
    assert_ne!(
        RefusalClass::RequestTooNested.message(),
        RefusalClass::MessageTooLarge.message()
    );
}

#[test]
fn a_nesting_breach_answers_a_failure_and_the_connection_serves_the_next_request() {
    let mut client = connected_client();
    send_payload(&mut client, &run_echo_payload(VALUE_LEVELS + 1));
    let failure = failure_map(read_msg(&mut client));
    assert_eq!(field(&failure, "code"), REQUEST_INVALID_CODE);
    assert_eq!(
        field(&failure, "message"),
        RefusalClass::RequestTooNested.message()
    );
    // The failed state: the next request is ignored until RESET.
    send_payload(&mut client, &run_echo_payload(1));
    crate::testutil::assert_ignored(&mut client, "a request in the failed state");
    send_reset(&mut client);
    success_map(read_msg(&mut client));
    send_payload(&mut client, &run_echo_payload(VALUE_LEVELS));
    success_map(read_msg(&mut client));
}

#[test]
fn a_parameter_nested_exactly_to_the_cap_is_echoed_back_on_the_fast_path() {
    // The fixture's connection thread carries the worker stack and runs the
    // statement itself (the connection-thread fast path), so the 500-level
    // decode, evaluation, encode and drop all run on that stack.
    let mut client = connected_client();
    send_payload(&mut client, &run_echo_payload(VALUE_LEVELS));
    success_map(read_msg(&mut client));
    let (records, _) = crate::testutil::drain_all(&mut client, Message::Pull);
    assert_eq!(records.len(), 1);
}

#[test]
fn a_vector_at_the_cap_adds_no_level_beyond_its_container() {
    // A vector is a leaf in the engine's depth rule and one string on the
    // wire: a list nested to the cap holding a vector is accepted, so a
    // vector counts exactly as the scalar it replaces. A representation
    // that gives it a structure level of its own must count that level here.
    let mut client = connected_client();
    crate::testutil::send_run(
        &mut client,
        &format!(
            "RETURN reduce(l = [vector([1.0, 2.0], 2, FLOAT32)], i IN range(1, {}) | [l]) AS v",
            VALUE_LEVELS - 1
        ),
    );
    success_map(read_msg(&mut client));
    let (records, _) = crate::testutil::drain_all(&mut client, Message::Pull);
    assert_eq!(records.len(), 1);
}

#[test]
fn an_oversize_message_answers_a_failure_to_a_client_still_sending_then_closes() {
    let mut client = connected_client();
    let mut writer = client.try_clone().unwrap();
    // A statement padded past the cap, written to the end after the server
    // has already refused: the half-close and the drain mean the client
    // finishes its write and reads the FAILURE instead of meeting a reset.
    let sender = std::thread::spawn(move || {
        let mut payload = vec![0xB3, Message::Run.signature(), 0xD2];
        let pad = MAX_WIRE_MESSAGE_BYTES + 4096;
        payload.extend_from_slice(
            &u32::try_from(pad)
                .expect("the padded length fits a PackStream u32")
                .to_be_bytes(),
        );
        payload.resize(payload.len() + pad, b' ');
        writer.write_all(&chunk_message(&payload))
    });
    client
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let failure = failure_map(read_msg(&mut client));
    assert_eq!(field(&failure, "code"), REQUEST_INVALID_CODE);
    assert_eq!(
        field(&failure, "message"),
        RefusalClass::MessageTooLarge.message()
    );
    // The write side ends cleanly (EOF, not a reset) while the client's
    // remaining bytes are still being read.
    let mut buf = [0u8; 1];
    assert_eq!(client.read(&mut buf).expect("a clean end of stream"), 0);
    sender
        .join()
        .unwrap()
        .expect("the client's whole write is drained, never reset");
    assert_closes(&mut client, "the connection is closed after the refusal");
}

/// The same value through a session served over a WebSocket on a thread
/// carrying the production connection stack: the adapter adds no recursion,
/// and the 500-level decode and echo run on that thread.
#[test]
fn a_parameter_nested_exactly_to_the_cap_is_echoed_back_over_a_websocket() {
    use tungstenite::client::IntoClientRequest;
    use tungstenite::Message as Ws;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::Builder::new()
        .stack_size(crate::server::CONNECTION_STACK_BYTES)
        .spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let config = crate::protocol::ConnConfig {
                caller_thread_carries_worker_stack: true,
                ..Default::default()
            };
            crate::websocket::serve_websocket(
                stream,
                &crate::websocket::WsConfig::default(),
                crate::testutil::memory_db(),
                config,
                None,
            )
        })
        .unwrap();
    let client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let request = "ws://localhost/".into_client_request().unwrap();
    let (mut ws, _) = tungstenite::client(request, client).expect("client handshake");
    let mut inbound = Vec::new();
    let mut next = |ws: &mut tungstenite::WebSocket<TcpStream>, want: usize| loop {
        if inbound.len() >= want {
            return inbound.drain(..want).collect::<Vec<u8>>();
        }
        match ws.read().expect("a reply") {
            Ws::Binary(bytes) => inbound.extend_from_slice(&bytes),
            other => panic!("unexpected frame {other:?}"),
        }
    };
    // Version negotiation: magic, then Bolt 4.4 in the first slot.
    let mut hello = vec![0x60, 0x60, 0xB0, 0x17, 0, 0, 4, 4];
    hello.extend_from_slice(&[0; 12]);
    ws.send(Ws::Binary(hello.into())).unwrap();
    assert_eq!(next(&mut ws, 4), vec![0, 0, 4, 4]);
    let hello = struct_msg(
        Message::Hello.signature(),
        vec![crate::testutil::hello_extra(vec![])],
    );
    ws.send(Ws::Binary(hello.into())).unwrap();
    let mut message = |ws: &mut tungstenite::WebSocket<TcpStream>| {
        // One chunked message: read chunks until the empty terminator.
        let mut payload = Vec::new();
        loop {
            let header = next(ws, 2);
            let n = usize::from(u16::from_be_bytes([header[0], header[1]]));
            if n == 0 {
                return decode(&payload).unwrap();
            }
            payload.extend(next(ws, n));
        }
    };
    success_map(message(&mut ws));
    ws.send(Ws::Binary(
        chunk_message(&run_echo_payload(VALUE_LEVELS)).into(),
    ))
    .unwrap();
    success_map(message(&mut ws));
    drop(ws);
    // The server ends because the client closed, not on a decode failure.
    let served = server.join().unwrap();
    assert!(served.is_ok(), "the session ended cleanly: {served:?}");
}
