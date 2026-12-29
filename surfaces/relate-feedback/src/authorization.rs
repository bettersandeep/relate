//! The feedback authorization record (ADR-0588 §1): the person's consent to
//! free-text reports — the destination it was granted for and its absolute
//! deadline — persisted under the `feedback` object in `config.json`.

use std::path::Path;

use chrono::{DateTime, Duration, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::state;

/// The authorization an accepted report grants, in days.
pub const DEFAULT_AUTHORIZATION_DAYS: i64 = 30;

/// The longest authorization a person may grant: a farther-ahead expiry is
/// treated as no authorization rather than trusted.
pub const MAX_AUTHORIZATION_DAYS: i64 = 90;

/// The persisted feedback consent record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FeedbackConsent {
    /// No consent decision recorded (or cleared via disable/revoke).
    #[default]
    Unset,
    /// The person answered the ask with no.
    Declined,
    /// A grant for a specific destination until a UTC deadline.
    Granted {
        /// The destination the person consented to; the submit pipeline sends
        /// there, never to an endpoint the environment names later.
        endpoint: String,
        /// UTC instant; the person's authorization runs until then.
        authorized_until: DateTime<Utc>,
    },
}

#[derive(Serialize)]
struct FeedbackConsentWireRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<&'a str>,
    #[serde(rename = "authorized-until", skip_serializing_if = "Option::is_none")]
    authorized_until: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    declined: bool,
}

#[derive(Deserialize)]
struct FeedbackConsentWire {
    endpoint: Option<String>,
    #[serde(rename = "authorized-until")]
    authorized_until: Option<String>,
    #[serde(default)]
    declined: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Serialize for FeedbackConsent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            Self::Unset => FeedbackConsentWireRef {
                endpoint: None,
                authorized_until: None,
                declined: false,
            },
            Self::Declined => FeedbackConsentWireRef {
                endpoint: None,
                authorized_until: None,
                declined: true,
            },
            Self::Granted {
                endpoint,
                authorized_until,
            } => FeedbackConsentWireRef {
                endpoint: Some(endpoint.as_str()),
                authorized_until: Some(
                    authorized_until.to_rfc3339_opts(SecondsFormat::AutoSi, true),
                ),
                declined: false,
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FeedbackConsent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = FeedbackConsentWire::deserialize(deserializer)?;
        match (wire.declined, wire.endpoint, wire.authorized_until) {
            (true, _, _) => Ok(Self::Declined),
            (false, None, None) => Ok(Self::Unset),
            (false, Some(endpoint), Some(raw_until)) => {
                let authorized_until = DateTime::parse_from_rfc3339(&raw_until)
                    .map_err(|_| serde::de::Error::custom("invalid RFC3339 authorized-until"))?
                    .with_timezone(&Utc);
                Ok(Self::Granted {
                    endpoint,
                    authorized_until,
                })
            }
            (false, Some(_), None) | (false, None, Some(_)) => Err(serde::de::Error::custom(
                "incomplete feedback grant: endpoint and authorized-until must both be set",
            )),
        }
    }
}

/// What the record says about sending a report right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authorization {
    /// A live authorization within the allowed horizon, carrying the
    /// destination and the deadline it was proved against — the caller prints
    /// that deadline, never the raw string.
    Authorized {
        until: DateTime<Utc>,
        endpoint: String,
    },
    /// The person explicitly declined agent feedback.
    Declined,
    /// No authorization was ever granted (or the stored value is unusable,
    /// including one farther ahead than [`MAX_AUTHORIZATION_DAYS`]).
    Missing,
    /// An authorization existed but has passed.
    Expired,
}

impl Authorization {
    /// Whether this verdict authorizes sending a feedback report right now.
    pub fn is_authorized(&self) -> bool {
        matches!(self, Self::Authorized { .. })
    }
}

impl FeedbackConsent {
    /// Load the record from `config.json`; a missing, unreadable, corrupt or
    /// partial file yields the absent record (and `save` refuses to
    /// overwrite one it could not parse).
    pub fn load(dir: &Path) -> Self {
        let Ok(config) = state::load_config(dir) else {
            return Self::default();
        };
        let feedback = config.get("feedback").cloned().unwrap_or_default();
        serde_json::from_value(feedback).unwrap_or_default()
    }

    /// Persist the record under the `feedback` key, keeping every other
    /// `config.json` key.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        // A record of two optional strings always serializes: a failure is an
        // invariant break, not a value error.
        let value = serde_json::to_value(self).expect("a consent record serializes");
        state::update_config(dir, move |config| {
            config.insert("feedback".to_string(), value);
        })
    }

    /// Store an accepted authorization: the endpoint the person consented
    /// to, and an expiry [`DEFAULT_AUTHORIZATION_DAYS`] ahead — the one
    /// window the grant offers, so the record's writer and its reader state
    /// the same horizon. Returns the deadline it recorded, so the caller
    /// prints the value rather than re-reading the raw field.
    pub fn authorize(&mut self, now: DateTime<Utc>, endpoint: String) -> DateTime<Utc> {
        let until = (now + Duration::days(DEFAULT_AUTHORIZATION_DAYS))
            .with_nanosecond(0)
            .expect("zero nanoseconds is valid");
        *self = Self::Granted {
            endpoint,
            authorized_until: until,
        };
        until
    }

    /// Record an explicit decline, clearing any prior grant.
    pub fn decline(&mut self) {
        *self = Self::Declined;
    }

    /// The record's verdict at `now`.
    pub fn authorization(&self, now: DateTime<Utc>) -> Authorization {
        match self {
            Self::Unset => Authorization::Missing,
            Self::Declined => Authorization::Declined,
            Self::Granted {
                endpoint,
                authorized_until,
            } => {
                if *authorized_until > now + Duration::days(MAX_AUTHORIZATION_DAYS) {
                    return Authorization::Missing;
                }
                if *authorized_until < now {
                    return Authorization::Expired;
                }
                Authorization::Authorized {
                    until: *authorized_until,
                    endpoint: endpoint.clone(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPOINT: &str = "https://api.mixpanel.com/track";

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn feedback_consent_roundtrips_through_config_json() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut record = FeedbackConsent::default();
        record.authorize(now(), ENDPOINT.to_string());
        record.save(dir).unwrap();
        assert_eq!(FeedbackConsent::load(dir), record);
        state::save_config_telemetry(dir, false).unwrap();
        assert_eq!(FeedbackConsent::load(dir), record);
    }

    #[test]
    fn a_decline_roundtrips_and_a_grant_clears_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let declined = FeedbackConsent::Declined;
        declined.save(dir).unwrap();
        assert_eq!(FeedbackConsent::load(dir), declined);
        assert_eq!(declined.authorization(now()), Authorization::Declined);

        let mut record = FeedbackConsent::load(dir);
        record.authorize(now(), ENDPOINT.to_string());
        assert_ne!(
            record,
            FeedbackConsent::Declined,
            "a grant clears the decline"
        );
        record.save(dir).unwrap();
        assert_ne!(FeedbackConsent::load(dir), FeedbackConsent::Declined);
    }

    #[test]
    fn a_missing_or_corrupt_record_is_not_authorized() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(
            FeedbackConsent::load(dir).authorization(now()),
            Authorization::Missing
        );
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("config.json"), "{ not json").unwrap();
        assert_eq!(
            FeedbackConsent::load(dir).authorization(now()),
            Authorization::Missing
        );
        let mut record = FeedbackConsent::default();
        record.authorize(now(), ENDPOINT.to_string());
        assert!(record.save(dir).is_err());
        assert_eq!(
            FeedbackConsent::load(dir).authorization(now()),
            Authorization::Missing
        );
    }

    #[test]
    fn an_unusable_stored_deadline_is_no_authorization() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("config.json"),
            format!(
                r#"{{"feedback":{{"endpoint":"{ENDPOINT}","authorized-until":"not a date"}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(FeedbackConsent::load(tmp.path()), FeedbackConsent::Unset);
        assert_eq!(
            FeedbackConsent::load(tmp.path()).authorization(now()),
            Authorization::Missing
        );
    }

    #[test]
    fn authorization_expires() {
        let mut record = FeedbackConsent::default();
        let until = record.authorize(now(), ENDPOINT.to_string());
        assert_eq!(
            record.authorization(now()),
            Authorization::Authorized {
                until,
                endpoint: ENDPOINT.to_string()
            },
            "the verdict carries the destination and the deadline it proved"
        );
        let later = now() + Duration::days(DEFAULT_AUTHORIZATION_DAYS + 1);
        assert_eq!(record.authorization(later), Authorization::Expired);
    }

    #[test]
    fn an_expiry_beyond_the_allowed_horizon_is_no_authorization() {
        let deadline = |days: i64| FeedbackConsent::Granted {
            endpoint: ENDPOINT.to_string(),
            authorized_until: now() + Duration::days(days),
        };
        assert_eq!(
            deadline(MAX_AUTHORIZATION_DAYS).authorization(now()),
            Authorization::Authorized {
                until: now() + Duration::days(MAX_AUTHORIZATION_DAYS),
                endpoint: ENDPOINT.to_string(),
            },
            "the named limit is the last accepted deadline"
        );
        assert_eq!(
            deadline(MAX_AUTHORIZATION_DAYS + 1).authorization(now()),
            Authorization::Missing
        );
    }

    #[test]
    fn accepting_again_renews_the_authorization() {
        let mut record = FeedbackConsent::default();
        record.authorize(now(), ENDPOINT.to_string());
        let later = now() + Duration::days(DEFAULT_AUTHORIZATION_DAYS + 1);
        assert_eq!(record.authorization(later), Authorization::Expired);
        let until = record.authorize(later, ENDPOINT.to_string());
        assert_eq!(
            record.authorization(later),
            Authorization::Authorized {
                until,
                endpoint: ENDPOINT.to_string()
            }
        );
    }

    #[test]
    fn each_consent_state_roundtrips_through_wire_json() {
        let mut granted = FeedbackConsent::Unset;
        let until = granted.authorize(now(), ENDPOINT.to_string());
        let subsec_until = now() + Duration::milliseconds(250);
        let subsec = FeedbackConsent::Granted {
            endpoint: ENDPOINT.to_string(),
            authorized_until: subsec_until,
        };
        let cases = [
            (FeedbackConsent::Unset, serde_json::json!({})),
            (
                FeedbackConsent::Declined,
                serde_json::json!({"declined": true}),
            ),
            (
                granted,
                serde_json::json!({
                    "endpoint": ENDPOINT,
                    "authorized-until": until.to_rfc3339_opts(SecondsFormat::Secs, true)
                }),
            ),
            (
                subsec,
                serde_json::json!({
                    "endpoint": ENDPOINT,
                    "authorized-until": subsec_until.to_rfc3339_opts(SecondsFormat::AutoSi, true)
                }),
            ),
        ];
        for (state, wire) in cases {
            assert_eq!(serde_json::to_value(&state).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<FeedbackConsent>(wire).unwrap(),
                state
            );
        }
    }

    #[test]
    fn legacy_declined_and_incomplete_records_obey_wire_contract() {
        assert_eq!(
            serde_json::from_value::<FeedbackConsent>(serde_json::json!({"declined": false}))
                .unwrap(),
            FeedbackConsent::Unset
        );
        let until = (now() + Duration::days(DEFAULT_AUTHORIZATION_DAYS))
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        for legacy_declined in [
            serde_json::json!({
                "declined": true,
                "endpoint": ENDPOINT,
                "authorized-until": until
            }),
            serde_json::json!({"declined": true, "endpoint": ENDPOINT}),
            serde_json::json!({"declined": true, "authorized-until": until}),
        ] {
            let parsed = serde_json::from_value::<FeedbackConsent>(legacy_declined.clone())
                .expect("legacy declined record with leftover grant fields must stay Declined");
            assert_eq!(parsed, FeedbackConsent::Declined, "{legacy_declined}");
        }

        for invalid in [
            serde_json::json!({"endpoint": ENDPOINT}),
            serde_json::json!({"authorized-until": until}),
            serde_json::json!({"endpoint": ENDPOINT, "authorized-until": "not-rfc3339"}),
        ] {
            assert!(
                serde_json::from_value::<FeedbackConsent>(invalid.clone()).is_err(),
                "invalid wire state must fail deserialization: {invalid}"
            );
        }
    }

    #[test]
    fn consent_state_transitions_clear_prior_state() {
        let mut record = FeedbackConsent::Unset;
        let until = record.authorize(now(), ENDPOINT.to_string());
        assert_eq!(
            record,
            FeedbackConsent::Granted {
                endpoint: ENDPOINT.to_string(),
                authorized_until: until,
            }
        );

        record.decline();
        assert_eq!(record, FeedbackConsent::Declined);
        assert_eq!(record.authorization(now()), Authorization::Declined);
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({"declined": true})
        );
    }
}
