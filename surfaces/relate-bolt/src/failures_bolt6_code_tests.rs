//! Code-only FAILUREs at Bolt 6.0 (ADR-1018 decision 6): the session's own
//! refusals — a bad credential, a malformed request, a capped or abandoned
//! result — carry the GQL shape engine failures do, while 4.4 and 5.4 keep
//! their exact classic bytes.

use std::sync::Arc;

use crate::auth::AuthConfig;
use crate::dialect::Dialect;
use crate::failures::{
    failure_metadata, send_failure_with_code, CodeFailure, RefusalClass, REQUEST_INVALID_CODE,
    UNAUTHORIZED_CODE,
};
use crate::packstream::{try_struct_msg, Pack};
use crate::protocol::ConnConfig;
use crate::requests::Message;
use crate::session::LOGON_UNAUTHORIZED;
use crate::testutil::{
    failure_map, field, handshaken_at, hello_extra_at, read_msg, send_logon, send_struct,
    success_map,
};
use crate::version::BoltVersion;

/// The raw FAILURE message `send_failure_with_code` writes.
fn wire_bytes(failure: CodeFailure, message: &str, dialect: Dialect) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    send_failure_with_code(&mut buf, failure, message, dialect).unwrap();
    buf
}

/// The metadata map of that FAILURE as decoded from the wire.
fn wire_metadata(failure: CodeFailure, message: &str, dialect: Dialect) -> Pack {
    failure_map(read_msg(&mut &wire_bytes(failure, message, dialect)[..]))
}

fn keys(fields: &Pack) -> Vec<&str> {
    let Pack::Map(entries) = fields else {
        panic!("failure metadata is a map: {fields:?}");
    };
    entries
        .iter()
        .map(|(k, _)| k.as_str().expect("a FAILURE key is a string"))
        .collect()
}

/// The class `_classification` names for each failure: the code's Neo4j
/// class (CLIENT_ERROR for every client code, DATABASE_ERROR for the
/// genericized internal one).
const CLASSIFICATION: [(CodeFailure, &str); 5] = [
    (CodeFailure::Unauthorized, "CLIENT_ERROR"),
    (CodeFailure::RequestInvalid, "CLIENT_ERROR"),
    (CodeFailure::TransactionOutOfMemory, "CLIENT_ERROR"),
    (CodeFailure::TransactionTimedOut, "CLIENT_ERROR"),
    (CodeFailure::UnknownError, "DATABASE_ERROR"),
];

/// ADR-1018 decision 6: every code-only FAILURE at 6.0 carries the five GQL
/// keys in order and never the classic `code`.
#[test]
fn every_code_failure_carries_the_six_zero_failure_shape() {
    for (failure, classification) in CLASSIFICATION {
        let fields = wire_metadata(failure, "boom", Dialect::at_6_0());
        assert_eq!(
            keys(&fields),
            [
                "neo4j_code",
                "message",
                "gql_status",
                "description",
                "diagnostic_record",
            ],
            "{failure:?}"
        );
        assert_eq!(field(&fields, "neo4j_code"), failure.code(), "{failure:?}");
        assert_eq!(field(&fields, "message"), "boom", "{failure:?}");
        let (status, description) = failure.gql();
        assert_eq!(field(&fields, "gql_status"), status, "{failure:?}");
        assert_eq!(field(&fields, "description"), description, "{failure:?}");
        let Some(Pack::Map(diagnostic)) = fields.get("diagnostic_record") else {
            panic!("{failure:?} carries a diagnostic_record map: {fields:?}");
        };
        assert_eq!(
            keys(&Pack::Map(diagnostic.clone())),
            ["_classification"],
            "{failure:?}"
        );
        assert_eq!(
            field(&Pack::Map(diagnostic.clone()), "_classification"),
            classification,
            "{failure:?}"
        );
        assert!(
            fields.get("code").is_none(),
            "{failure:?} carries no classic code key: {fields:?}"
        );
    }
}

/// The 4.4 and 5.4 wire stays exactly the classic `{code, message}` pair —
/// the same bytes the classic builder encodes, not merely the same values.
#[test]
fn the_classic_dialects_keep_the_code_then_message_bytes() {
    for dialect in [Dialect::plain_44(), Dialect::utc_44(), Dialect::at_5_4()] {
        for failure in CodeFailure::ALL {
            let expected = try_struct_msg(
                0x7F,
                vec![Pack::Map(failure_metadata(failure.code(), "boom"))],
            )
            .unwrap();
            assert_eq!(
                wire_bytes(failure, "boom", dialect),
                expected,
                "{failure:?} at {dialect:?}"
            );
        }
    }
}

/// Both wire refusals are the request-shape failure, so their 6.0 FAILURE
/// carries `Request.Invalid` under the refusal table's `42000`.
#[test]
fn every_refusal_class_answers_the_request_invalid_gql_shape() {
    for class in RefusalClass::ALL {
        let fields = wire_metadata(class.failure(), &class.message(), Dialect::at_6_0());
        assert_eq!(field(&fields, "neo4j_code"), REQUEST_INVALID_CODE);
        assert_eq!(field(&fields, "gql_status"), "42000");
        assert_eq!(field(&fields, "message"), class.message(), "{class:?}");
        let Some(Pack::Map(diagnostic)) = fields.get("diagnostic_record") else {
            panic!("{class:?} carries a diagnostic_record map: {fields:?}");
        };
        assert_eq!(
            field(&Pack::Map(diagnostic.clone()), "_classification"),
            "CLIENT_ERROR",
            "{class:?}"
        );
    }
}

/// The wire path a client actually meets: a 6.0 session sends a bad
/// credential in LOGON and receives the GQL unauthorized FAILURE (the shape
/// the official driver hydrates into an `AuthError`, not the unknown-error
/// fallback a classic `{code, message}` FAILURE produces at 6.0).
#[test]
fn a_six_zero_logon_with_bad_credentials_answers_the_gql_unauthorized_failure() {
    let config = ConnConfig {
        auth: Arc::new(AuthConfig::Basic {
            user: "relate".into(),
            password: "token".into(),
        }),
        ..Default::default()
    };
    let mut client = handshaken_at(config, BoltVersion::V6_0);
    send_struct(
        &mut client,
        Message::Hello.signature(),
        vec![hello_extra_at(BoltVersion::V6_0, vec![])],
    );
    success_map(read_msg(&mut client));
    send_logon(
        &mut client,
        vec![
            ("scheme", Pack::String("basic".into())),
            ("principal", Pack::String("relate".into())),
            ("credentials", Pack::String("wrong".into())),
        ],
    );
    let fields = failure_map(read_msg(&mut client));
    assert_eq!(field(&fields, "neo4j_code"), UNAUTHORIZED_CODE);
    assert_eq!(field(&fields, "gql_status"), "42NFF");
    assert_eq!(field(&fields, "message"), LOGON_UNAUTHORIZED);
    assert!(
        fields.get("code").is_none(),
        "6.0 carries no classic code key: {fields:?}"
    );
    let Some(Pack::Map(diagnostic)) = fields.get("diagnostic_record") else {
        panic!("the unauthorized FAILURE carries a diagnostic_record: {fields:?}");
    };
    assert_eq!(
        field(&Pack::Map(diagnostic.clone()), "_classification"),
        "CLIENT_ERROR"
    );
    // The failed LOGON is DEFUNCT (ADR-0484 decision 4): the server closes
    // the connection with nothing after the FAILURE.
    assert!(
        crate::testutil::try_read_msg(&mut client).is_err(),
        "the connection is closed after the unauthorized FAILURE"
    );
}
