//! The Bolt 6.0 scaffold (ADR-1018 decision 4): the `V6_0` version and
//! dialect variants exist with the complete capability list, and every
//! capability answers as the pre-6.0 dialect did on 4.4 and 5.4. The 6.0
//! negotiation is pinned by `bolt6_offer_tests`.

use crate::dialect::Dialect;
use crate::version::BoltVersion;

/// Every capability ADR-1018 decision 4 names, with its answer on
/// `dialect`.
fn capabilities(dialect: Dialect) -> [(&'static str, bool); 8] {
    [
        (
            "carries_protocol_version",
            dialect.carries_protocol_version(),
        ),
        (
            "carries_advertised_address",
            dialect.carries_advertised_address(),
        ),
        ("carries_session_db", dialect.carries_session_db()),
        ("carries_gql_failure", dialect.carries_gql_failure()),
        (
            "carries_statuses_summary",
            dialect.carries_statuses_summary(),
        ),
        (
            "uses_gql_notification_keys",
            dialect.uses_gql_notification_keys(),
        ),
        ("carries_vector", dialect.carries_vector()),
        (
            "carries_unsupported_type",
            dialect.carries_unsupported_type(),
        ),
    ]
}

/// The capability list is the 6.0 difference: off on both 4.4 patch
/// states and on 5.4, on at 6.0.
#[test]
fn bolt6_scaffold_capabilities_are_v6_0_only() {
    for dialect in [Dialect::plain_44(), Dialect::utc_44(), Dialect::at_5_4()] {
        for (name, answer) in capabilities(dialect) {
            assert!(!answer, "{name} must stay off at {dialect:?}");
        }
    }
    let at_6_0 = Dialect::at_6_0();
    assert_eq!(at_6_0.version(), BoltVersion::V6_0);
    for (name, answer) in capabilities(at_6_0) {
        assert!(answer, "{name} is a 6.0 capability");
    }
}

/// The dialect answers 4.4 and 5.4 relied on before 6.0 existed are
/// unchanged: the scaffold adds answers, it flips none.
#[test]
fn bolt6_scaffold_44_and_54_answers_are_unchanged() {
    assert!(!Dialect::plain_44().speaks_5x());
    assert!(Dialect::at_5_4().speaks_5x());
    assert!(!Dialect::plain_44().carries_gql_statuses());
    assert!(Dialect::at_5_4().carries_gql_statuses());
    assert!(!Dialect::plain_44().element_ids());
    assert!(Dialect::at_5_4().element_ids());
    assert!(!Dialect::plain_44().utc_datetime_structures());
    assert!(Dialect::utc_44().utc_datetime_structures());
    assert!(Dialect::at_5_4().utc_datetime_structures());
    assert_eq!(
        Dialect::at_5_4().negotiate_patches(crate::patches::BoltPatches::utc()),
        None
    );
}
