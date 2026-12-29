//! Feedback submit orchestration (ADR-0588 §1, ADR-0728): authorization,
//! validation, one send, one local receipt — in that order, so nothing
//! touches the network before the report has passed every local check.
//!
//! The send itself is the [`Sender`] seam. The CLI implements it over
//! [`crate::client::Client`]; tests implement it as a mock that records
//! calls, which is what proves a rejected or unauthorized report is never
//! sent.

use std::borrow::Cow;
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Serialize, Serializer};

use crate::authorization::{Authorization, FeedbackConsent};
use crate::ids;
use crate::outcome::{
    LocalRejectionReason, Outcome, OutcomeDetail, Reason, ReceiptStatus, ReceiptedDetail,
    SendFailure, SkipReason,
};
use crate::policy;
use crate::receipt::{self, ReceiptEntry};
use crate::report::{Context, Input, Payload};

/// The one send seam: the CLI's Mixpanel client, or a test mock.
pub trait Sender {
    /// POST one validated payload to `endpoint`, the destination the
    /// consent record names; returns `Ok(())` when confirmed or why it failed.
    fn send(&self, endpoint: &str, payload: &Payload) -> Result<(), SendFailure>;
}

/// Everything one submit needs that the caller owns.
pub struct Request<'a> {
    /// The config directory holding the consent record and the receipts.
    pub dir: &'a Path,
    pub input: &'a Input,
    pub context: &'a Context,
    pub now: DateTime<Utc>,
}

/// The submit result document, serialized to stdout by the command.
#[derive(Debug, Clone)]
pub struct OutcomeDoc {
    pub(crate) request_id: String,
    pub(crate) elapsed_ms: u64,
    pub(crate) dropped_fields: Vec<&'static str>,
    pub(crate) receipt: ReceiptStatus,
    pub(crate) detail: OutcomeDetail,
}

impl OutcomeDoc {
    /// The flat wire reason, derived from [`Self::detail`].
    pub fn reason(&self) -> Reason {
        self.detail.reason()
    }

    /// The coarse outcome, derived from [`Self::reason`].
    pub fn outcome(&self) -> Outcome {
        self.reason().outcome()
    }

    /// The receipt write error, if recording the local receipt failed.
    pub fn receipt_error(&self) -> Option<&str> {
        self.receipt.error()
    }

    /// Whether a local receipt was recorded for this submit.
    pub fn receipt_recorded(&self) -> bool {
        self.receipt.path().is_some()
    }

    /// Wire view of this outcome document with `receipt_path` omitted (`null`),
    /// so network surfaces (MCP) never disclose host filesystem paths (ADR-0260).
    pub fn without_receipt_path(&self) -> RedactedOutcomeDoc<'_> {
        RedactedOutcomeDoc(self)
    }

    fn serialize_wire<S: Serializer>(
        &self,
        serializer: S,
        include_receipt_path: bool,
    ) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            outcome: Outcome,
            reason: Reason,
            message: &'static str,
            request_id: &'a str,
            report_id: Option<&'a str>,
            elapsed_ms: u64,
            violations: &'a [policy::Violation],
            dropped_fields: &'a [&'static str],
            payload: Option<&'a Payload>,
            receipt_path: Option<Cow<'a, str>>,
        }
        let reason = self.reason();
        Wire {
            outcome: reason.outcome(),
            reason,
            message: reason.message(),
            request_id: &self.request_id,
            report_id: self.detail.report_id(),
            elapsed_ms: self.elapsed_ms,
            violations: self.detail.violations(),
            dropped_fields: &self.dropped_fields,
            payload: self.detail.confirmed_payload(),
            receipt_path: include_receipt_path
                .then(|| self.receipt.path().map(Path::to_string_lossy))
                .flatten(),
        }
        .serialize(serializer)
    }
}

/// Wire projection of [`OutcomeDoc`] with `receipt_path` always `null`.
pub struct RedactedOutcomeDoc<'a>(&'a OutcomeDoc);

impl Serialize for RedactedOutcomeDoc<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_wire(serializer, false)
    }
}

/// The wire document: `outcome` and `report_id` are emitted from `detail`, so
/// the serialized pair cannot disagree.
impl Serialize for OutcomeDoc {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize_wire(serializer, true)
    }
}

fn grant_endpoint(authorization: Authorization) -> Result<String, SkipReason> {
    match authorization {
        Authorization::Authorized { endpoint, .. } => Ok(endpoint),
        Authorization::Expired => Err(SkipReason::AuthorizationExpired),
        Authorization::Missing | Authorization::Declined => Err(SkipReason::NotEnabled),
    }
}

/// Run the submit pipeline. Consent and validation run before
/// [`Sender::send`], and only a validated, authorized report reaches it.
pub fn submit(request: &Request<'_>, sender: &dyn Sender) -> OutcomeDoc {
    let started = Instant::now();
    let endpoint =
        match grant_endpoint(FeedbackConsent::load(request.dir).authorization(request.now)) {
            Ok(endpoint) => endpoint,
            Err(reason) => {
                return finished(
                    ids::uuid_v4(),
                    elapsed_ms(started),
                    Vec::new(),
                    ReceiptStatus::NotWritten,
                    OutcomeDetail::Skipped(reason),
                );
            }
        };

    let checked = policy::check(request.input, request.context);
    let policy_hit = checked.is_policy_violation();
    let (request_id, detail) = match checked.result {
        Ok(payload) => {
            let request_id = payload.request_id.clone();
            let detail = match sender.send(&endpoint, &payload) {
                Ok(()) => ReceiptedDetail::Sent {
                    payload: Box::new(payload),
                },
                Err(SendFailure::NotConfigured) => ReceiptedDetail::NotConfigured,
                Err(SendFailure::Attempt(reason)) => ReceiptedDetail::AttemptFailed {
                    reason,
                    payload: Box::new(payload),
                },
            };
            (request_id, detail)
        }
        Err(violations) => {
            let reason = if policy_hit {
                LocalRejectionReason::PolicyViolation
            } else {
                LocalRejectionReason::InvalidInput
            };
            (
                checked.request_id,
                ReceiptedDetail::Rejected { reason, violations },
            )
        }
    };
    receipted(
        request.dir,
        request.now,
        &endpoint,
        request_id,
        elapsed_ms(started),
        checked.dropped,
        detail,
    )
}

fn receipted(
    dir: &Path,
    time: DateTime<Utc>,
    destination: &str,
    request_id: String,
    elapsed_ms: u64,
    dropped_fields: Vec<&'static str>,
    detail: ReceiptedDetail,
) -> OutcomeDoc {
    let receipt = receipt::append(
        dir,
        &ReceiptEntry {
            time,
            request_id: &request_id,
            destination,
            elapsed_ms,
            detail: &detail,
        },
    );
    finished(
        request_id,
        elapsed_ms,
        dropped_fields,
        receipt,
        OutcomeDetail::Receipted(detail),
    )
}

fn finished(
    request_id: String,
    elapsed_ms: u64,
    dropped_fields: Vec<&'static str>,
    receipt: ReceiptStatus,
    detail: OutcomeDetail,
) -> OutcomeDoc {
    OutcomeDoc {
        request_id,
        elapsed_ms,
        dropped_fields,
        receipt,
        detail,
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::authorization::MAX_AUTHORIZATION_DAYS;
    use crate::outcome::AttemptFailure;
    use crate::report::MAX_TEXT_BYTES;
    use crate::test_support::{context, receipt_lines, MockSender};

    const ENDPOINT: &str = "https://api.mixpanel.com/track";

    fn input() -> Input {
        Input {
            category: "unclear_error".to_string(),
            expected: "the info command to print the version".to_string(),
            observed: "it printed help instead".to_string(),
            ..Input::default()
        }
    }

    fn authorize(dir: &Path, now: DateTime<Utc>, endpoint: &str) {
        let mut record = FeedbackConsent::default();
        record.authorize(now, endpoint.to_string());
        record.save(dir).unwrap();
    }

    fn run<'a>(
        dir: &'a Path,
        input: &'a Input,
        now: DateTime<Utc>,
        sender: &dyn Sender,
    ) -> OutcomeDoc {
        let context = context();
        submit(
            &Request {
                dir,
                input,
                context: &context,
                now,
            },
            sender,
        )
    }

    fn assert_skipped(doc: &OutcomeDoc, reason: SkipReason, dir: &Path, sender: &MockSender) {
        assert_eq!(doc.outcome(), Outcome::Skipped, "{reason:?}");
        assert_eq!(doc.reason(), Reason::Skipped(reason));
        assert_eq!(sender.calls(), 0, "zero client calls");
        assert!(
            !receipt::receipts_path(dir).exists(),
            "a skip writes no receipt"
        );
    }

    #[test]
    fn a_report_without_recorded_consent_is_never_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input(), Utc::now(), &sender);
        assert_skipped(&doc, SkipReason::NotEnabled, tmp.path(), &sender);
    }

    #[test]
    fn an_expired_authorization_is_never_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(
            tmp.path(),
            now - chrono::Duration::days(MAX_AUTHORIZATION_DAYS + 1),
            ENDPOINT,
        );
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input(), now, &sender);
        assert_skipped(&doc, SkipReason::AuthorizationExpired, tmp.path(), &sender);
    }

    #[test]
    fn every_validation_rule_rejects_before_a_send() {
        struct ValidationCase {
            input: Input,
            reason: LocalRejectionReason,
            detector: policy::Detector,
        }
        fn case(
            category: &str,
            expected: &str,
            observed: &str,
            reason: LocalRejectionReason,
            detector: policy::Detector,
        ) -> ValidationCase {
            ValidationCase {
                input: Input {
                    category: category.to_string(),
                    expected: expected.to_string(),
                    observed: observed.to_string(),
                    ..input()
                },
                reason,
                detector,
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, ENDPOINT);
        let base = input();
        let over_long = "x".repeat(MAX_TEXT_BYTES + 1);
        let cases = [
            case(
                "bogus_category",
                &base.expected,
                "plain expected text",
                LocalRejectionReason::InvalidInput,
                policy::Detector::InvalidInput,
            ),
            case(
                "friction",
                &base.expected,
                "mail dev@example.com",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::Email,
            ),
            case(
                "friction",
                &base.expected,
                "see https://evil.example/x",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::Url,
            ),
            case(
                "friction",
                &base.expected,
                "connect db.example:5432",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::HostPort,
            ),
            case(
                "friction",
                &base.expected,
                "server 10.0.0.1",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::IpAddress,
            ),
            case(
                "friction",
                &base.expected,
                "read /etc/passwd",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::FilePath,
            ),
            case(
                "friction",
                &base.expected,
                "imported users.csv",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::DataFilename,
            ),
            case(
                "friction",
                &base.expected,
                "token=abc123",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::Secret,
            ),
            case(
                "friction",
                &base.expected,
                "MATCH (n:Person) RETURN n",
                LocalRejectionReason::PolicyViolation,
                policy::Detector::Cypher,
            ),
            case(
                &base.category,
                &over_long,
                &base.observed,
                LocalRejectionReason::InvalidInput,
                policy::Detector::TooLong,
            ),
            case(
                &base.category,
                &base.expected,
                &over_long,
                LocalRejectionReason::InvalidInput,
                policy::Detector::TooLong,
            ),
        ];

        for item in cases {
            let sender = MockSender::new(Ok(()));
            let doc = run(tmp.path(), &item.input, now, &sender);
            assert_eq!(doc.outcome(), Outcome::Rejected, "{:?}", item.detector);
            assert_eq!(
                doc.reason(),
                Reason::Rejected(item.reason),
                "{:?}",
                item.detector
            );
            assert_eq!(doc.detail.violations()[0].detector, item.detector);
            assert_eq!(doc.detail.violations().len(), 1);
            assert_eq!(sender.calls(), 0);
        }
        assert!(
            receipt::receipts_path(tmp.path()).exists(),
            "every rejection is receipted"
        );
    }

    #[test]
    fn a_redaction_hit_is_rejected_before_any_send() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, ENDPOINT);
        let mut input = input();
        input.observed = "the error mentioned dev@example.com".to_string();
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input, now, &sender);
        assert_eq!(doc.outcome(), Outcome::Rejected);
        assert_eq!(
            doc.reason(),
            Reason::Rejected(LocalRejectionReason::PolicyViolation)
        );
        assert_eq!(doc.detail.violations()[0].detector, policy::Detector::Email);
        assert_eq!(sender.calls(), 0);
        let lines = receipt_lines(tmp.path());
        assert!(lines[0]["payload"].is_null(), "{:?}", lines[0]);
    }

    #[test]
    fn an_authorized_clean_report_is_sent_once_and_receipted() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, ENDPOINT);
        let mut input = input();
        input.error_code = Some("not_a_code".to_string());
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input, now, &sender);
        assert_eq!(doc.outcome(), Outcome::Sent);
        assert_eq!(doc.reason(), Reason::Sent);
        assert_eq!(sender.calls(), 1);
        assert_eq!(doc.detail.report_id(), Some(doc.request_id.as_str()));
        assert_eq!(
            doc.detail.confirmed_payload().unwrap().expected,
            input.expected
        );
        assert_eq!(doc.dropped_fields, ["error_code"]);
        assert!(doc.receipt.path().is_some());
        assert!(doc.receipt_error().is_none());
        let lines = receipt_lines(tmp.path());
        assert_eq!(lines[0]["payload"]["expected"], input.expected);
    }

    #[test]
    fn send_failures_keep_payload_off_outcome_and_receipt_transmitted_only() {
        struct FailureCase {
            failure: SendFailure,
            expects_receipt_payload: bool,
        }
        let now = Utc::now();
        let cases = [
            FailureCase {
                failure: SendFailure::Attempt(AttemptFailure::Unreachable),
                expects_receipt_payload: true,
            },
            FailureCase {
                failure: SendFailure::NotConfigured,
                expects_receipt_payload: false,
            },
        ];
        for case in cases {
            let tmp = tempfile::tempdir().unwrap();
            authorize(tmp.path(), now, ENDPOINT);
            let sender = MockSender::new(Err(case.failure));
            let doc = run(tmp.path(), &input(), now, &sender);
            assert_eq!(doc.outcome(), Outcome::Failed);
            assert_eq!(doc.reason(), Reason::Failed(case.failure));
            assert_eq!(doc.detail.report_id(), None);
            assert!(doc.detail.confirmed_payload().is_none());
            assert!(doc.receipt.path().is_some());
            let parsed = &receipt_lines(tmp.path())[0];
            assert_eq!(
                parsed["payload"].is_object(),
                case.expects_receipt_payload,
                "{:?}: {parsed}",
                case.failure
            );
        }
    }

    #[test]
    fn receipt_write_failure_is_recorded_without_failing_submit() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, ENDPOINT);
        fs::create_dir_all(receipt::receipts_path(tmp.path())).unwrap();
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input(), now, &sender);
        assert_eq!(doc.outcome(), Outcome::Sent);
        assert!(doc.receipt.path().is_none());
        assert!(doc.receipt_error().is_some());
        let wire = serde_json::to_value(&doc).unwrap();
        assert!(wire["receipt_path"].is_null());
    }

    struct SlowSender;

    impl Sender for SlowSender {
        fn send(&self, _endpoint: &str, _payload: &Payload) -> Result<(), SendFailure> {
            std::thread::sleep(std::time::Duration::from_millis(20));
            Ok(())
        }
    }

    #[test]
    fn elapsed_ms_covers_the_send_in_the_outcome_and_the_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, ENDPOINT);
        let report = input();
        let doc = run(tmp.path(), &report, now, &SlowSender);
        assert_eq!(doc.outcome(), Outcome::Sent);
        assert!(
            doc.elapsed_ms >= 20,
            "the send itself must be measured: {} ms",
            doc.elapsed_ms
        );
        let receipt = &receipt_lines(tmp.path())[0];
        assert!(
            receipt["elapsed_ms"].as_u64().unwrap() >= 20,
            "the receipt carries the send time: {receipt}"
        );
    }

    #[test]
    fn the_outcome_document_carries_the_reasons_message_and_wire_shape() {
        let doc = finished(
            "id".to_string(),
            0,
            Vec::new(),
            ReceiptStatus::NotWritten,
            OutcomeDetail::Receipted(ReceiptedDetail::AttemptFailed {
                reason: AttemptFailure::Timeout,
                payload: Box::new(crate::test_support::payload()),
            }),
        );
        let wire = serde_json::to_value(&doc).unwrap();
        assert_eq!(wire["outcome"], "unknown");
        assert_eq!(wire["reason"], "timeout");
        assert_eq!(
            wire["message"],
            Reason::Failed(SendFailure::Attempt(AttemptFailure::Timeout)).message()
        );
        assert_eq!(wire["request_id"], "id");
        assert!(wire["report_id"].is_null());
        assert_eq!(wire["elapsed_ms"], 0);
        assert_eq!(wire["violations"], serde_json::json!([]));
        assert_eq!(wire["dropped_fields"], serde_json::json!([]));
        assert!(wire["payload"].is_null());
        assert!(wire["receipt_path"].is_null());
    }

    #[test]
    fn outcome_doc_wire_shape_matches_every_phase_variant() {
        struct PhaseCase {
            doc: OutcomeDoc,
            outcome: &'static str,
            reason: &'static str,
            report_id: Option<String>,
            expects_payload: bool,
            expects_receipt: bool,
            expects_violations: bool,
        }
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();

        let skipped_doc = run(tmp.path(), &input(), now, &MockSender::new(Ok(())));
        authorize(tmp.path(), now, ENDPOINT);

        let mut bad = input();
        bad.observed = "mail dev@example.com".to_string();
        let rejected_doc = run(tmp.path(), &bad, now, &MockSender::new(Ok(())));
        let sent_doc = run(tmp.path(), &input(), now, &MockSender::new(Ok(())));
        let sent_id = sent_doc.request_id.clone();
        let not_configured_doc = run(
            tmp.path(),
            &input(),
            now,
            &MockSender::new(Err(SendFailure::NotConfigured)),
        );
        let attempt_failed_doc = run(
            tmp.path(),
            &input(),
            now,
            &MockSender::new(Err(SendFailure::Attempt(AttemptFailure::ServerRejected))),
        );

        let cases = [
            PhaseCase {
                doc: skipped_doc,
                outcome: "skipped",
                reason: "not_enabled",
                report_id: None,
                expects_payload: false,
                expects_receipt: false,
                expects_violations: false,
            },
            PhaseCase {
                doc: rejected_doc,
                outcome: "rejected",
                reason: "policy_violation",
                report_id: None,
                expects_payload: false,
                expects_receipt: true,
                expects_violations: true,
            },
            PhaseCase {
                doc: sent_doc,
                outcome: "sent",
                reason: "sent",
                report_id: Some(sent_id),
                expects_payload: true,
                expects_receipt: true,
                expects_violations: false,
            },
            PhaseCase {
                doc: not_configured_doc,
                outcome: "failed",
                reason: "not_configured",
                report_id: None,
                expects_payload: false,
                expects_receipt: true,
                expects_violations: false,
            },
            PhaseCase {
                doc: attempt_failed_doc,
                outcome: "rejected",
                reason: "server_rejected",
                report_id: None,
                expects_payload: false,
                expects_receipt: true,
                expects_violations: false,
            },
        ];

        for case in cases {
            let wire = serde_json::to_value(&case.doc).unwrap();
            assert_eq!(wire["outcome"], case.outcome, "{}", case.reason);
            assert_eq!(wire["reason"], case.reason, "{}", case.reason);
            assert_eq!(
                wire["report_id"].as_str(),
                case.report_id.as_deref(),
                "{}",
                case.reason
            );
            assert_eq!(
                wire["payload"].is_object(),
                case.expects_payload,
                "{}",
                case.reason
            );
            assert_eq!(
                wire["receipt_path"].is_string(),
                case.expects_receipt,
                "{}",
                case.reason
            );
            assert_eq!(
                !wire["violations"].as_array().unwrap().is_empty(),
                case.expects_violations,
                "{}",
                case.reason
            );
        }
    }

    #[test]
    fn submit_sends_to_the_endpoint_recorded_at_enable_time() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, "http://127.0.0.1:9/recorded");
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input(), now, &sender);
        assert_eq!(doc.outcome(), Outcome::Sent);
        assert_eq!(
            sender.endpoint().as_deref(),
            Some("http://127.0.0.1:9/recorded")
        );
        let receipt = &receipt_lines(tmp.path())[0];
        assert_eq!(receipt["destination"], "http://127.0.0.1:9/recorded");
    }

    #[test]
    fn without_receipt_path_omits_host_path_while_keeping_wire_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        authorize(tmp.path(), now, ENDPOINT);
        let sender = MockSender::new(Ok(()));
        let doc = run(tmp.path(), &input(), now, &sender);
        assert!(doc.receipt_recorded());
        let full = serde_json::to_value(&doc).unwrap();
        let redacted = serde_json::to_value(doc.without_receipt_path()).unwrap();
        assert!(full["receipt_path"].is_string());
        assert!(redacted["receipt_path"].is_null());
        for key in [
            "outcome",
            "reason",
            "message",
            "request_id",
            "report_id",
            "elapsed_ms",
            "violations",
            "dropped_fields",
            "payload",
        ] {
            assert_eq!(redacted[key], full[key], "field {key}");
        }
    }
}
