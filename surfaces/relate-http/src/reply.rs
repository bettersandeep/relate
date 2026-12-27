//! The shared reply machinery every Query API route family consumes: the
//! `Reply` type and its constructors, the error envelopes and their
//! GQLSTATUS mapping, the negotiated response media type, and the one
//! statement executor (`run_on`) with its success envelope. Lives below the
//! routers: `query_api` (the auto-commit route) and `tx` (the
//! managed-transaction routes) both import it; it imports neither.

use serde_json::{json, Map, Value as Json};

use relate::{
    client_message, error_info, log_internal_original, query_stats_to_wire, Error, ErrorStage,
    QueryResult,
};
use relate_error::{GQLSTATUS_GENERAL, GQLSTATUS_SYNTAX};
use relate_model::wire::{self, WireStatsSnapshot};

use crate::http::{is_query_family, APPLICATION_JSON, VND_NEO4J_QUERY};
use crate::typed_params::{request_params, RequestDialect};
use crate::v2_envelope::{DataBlock, Member, ReplyBody};
use crate::v2_json::{refuse_entities_without_element_ids, Form};
use crate::v2_plan;

/// The outcome of dispatching one request: an HTTP status and the JSON body.
pub struct Reply {
    /// The HTTP status.
    pub status: u16,
    /// The reply body: its top-level members in wire order (ADR-0386 §3) —
    /// the success envelope's `data` first and then its tail, or one
    /// whole-object reply's members as its constructor inserted them.
    pub body: ReplyBody,
    /// The response content type: `application/json` everywhere except a
    /// successful query answer negotiated to the Neo4j Query API v2 media
    /// type from the request's Accept header.
    pub content_type: &'static str,
    /// Extra response headers (the `WWW-Authenticate` challenge on a 401).
    pub extra_headers: Vec<(String, String)>,
}

impl Reply {
    /// A reply whose body is one whole JSON object: an error envelope, the
    /// discovery document, a bookmarks-only transaction answer.
    pub(crate) fn json(status: u16, body: ReplyBody) -> Self {
        Self::json_as(status, body, ResponseMediaType::Json)
    }

    /// A whole JSON object as a reply. `serde_json::Map` iterates in
    /// construction order (ADR-0634), so the body's member order is the
    /// caller's insertion order. Used by an embedding host's extension
    /// routes (ADR-0428).
    pub fn from_json(status: u16, value: Json) -> Self {
        let body = match value {
            Json::Object(map) => ReplyBody::new(map),
            other => ReplyBody::new([("value", other)]),
        };
        Self::json(status, body)
    }

    /// A reply in the negotiated media type (a successful query answer);
    /// [`Self::json`] is the plain-JSON spelling. The constructor, not a
    /// field-by-field build, is how every reply is made.
    pub(crate) fn json_as(status: u16, body: ReplyBody, media_type: ResponseMediaType) -> Self {
        Self {
            status,
            body,
            content_type: media_type.content_type(),
            extra_headers: Vec::new(),
        }
    }
}

/// A dispatched request's answer (ADR-0682): a reply whose body is built,
/// or an auto-commit statement the server runs while it writes the reply,
/// streaming its rows as the engine's batches arrive (`crate::streamed`).
pub(crate) enum Answer {
    /// The reply, body and all.
    Ready(Reply),
    /// The statement not yet run, with the extra response headers its reply
    /// will carry (the CORS echo the dispatcher adds).
    Pending {
        statement: Box<PendingStatement>,
        extra_headers: Vec<(String, String)>,
    },
}

impl Answer {
    /// An answer whose statement runs when the reply is written.
    pub(crate) fn pending(statement: PendingStatement) -> Self {
        Self::Pending {
            statement: Box::new(statement),
            extra_headers: Vec::new(),
        }
    }

    /// The extra response headers the reply will carry, either state.
    pub(crate) fn extra_headers_mut(&mut self) -> &mut Vec<(String, String)> {
        match self {
            Self::Ready(reply) => &mut reply.extra_headers,
            Self::Pending { extra_headers, .. } => extra_headers,
        }
    }

    /// The answer as a whole reply: a pending statement runs to completion
    /// and its collected reply is returned. The seam the in-process callers
    /// use — tests that read [`Reply::body`], and a reply outside the
    /// negotiated seam — while the server streams instead.
    pub(crate) fn materialize(self) -> Reply {
        match self {
            Self::Ready(reply) => reply,
            Self::Pending {
                statement,
                mut extra_headers,
            } => {
                let mut collected = statement.collect();
                collected.extra_headers.append(&mut extra_headers);
                collected
            }
        }
    }
}

impl From<Reply> for Answer {
    fn from(reply: Reply) -> Self {
        Self::Ready(reply)
    }
}

/// An auto-commit statement the route admitted and the writer will run
/// (ADR-0682): the connection, the folded request, and the negotiated
/// form of its answer.
pub(crate) struct PendingStatement {
    pub(crate) conn: relate::Connection,
    pub(crate) statement: String,
    pub(crate) params: std::collections::BTreeMap<String, relate::Value>,
    pub(crate) include_counters: bool,
    pub(crate) media_type: ResponseMediaType,
    /// The statement's resolved budget (ADR-0692).
    pub(crate) limit: Option<relate::StatementLimit>,
}

impl PendingStatement {
    /// The collecting run: the whole answer materialized, then framed like
    /// any other reply.
    pub(crate) fn collect(self) -> Reply {
        let Self {
            mut conn,
            statement,
            params,
            include_counters,
            media_type,
            limit,
        } = self;
        conn.set_statement_limit(limit);
        match conn.query_with_params(&statement, params) {
            Ok(result) => collected(result, include_counters, media_type),
            Err(e) => run_error(&e),
        }
    }
}

/// A finished statement's collected reply: the success envelope, or the
/// error reply its refusal became.
pub(crate) fn collected(
    result: QueryResult,
    include_counters: bool,
    media_type: ResponseMediaType,
) -> Reply {
    success_envelope(result, include_counters, media_type, 200).unwrap_or_else(|reply| reply)
}

/// A finished statement's collected reply whose `data.values` rows were
/// already serialized into valid raw JSON array bytes during the streaming
/// threshold check.
pub(crate) fn collected_raw(
    result: QueryResult,
    include_counters: bool,
    media_type: ResponseMediaType,
    raw_values: Vec<u8>,
) -> Reply {
    let mut members = match success_tail(&result, include_counters, media_type) {
        Ok(members) => members,
        Err(e) => return run_error(&e),
    };
    members.insert(
        0,
        (
            "data".to_string(),
            Member::Data(DataBlock::pre_encoded(result.header.columns, raw_values)),
        ),
    );
    Reply::json_as(200, ReplyBody::new(members), media_type)
}

/// The GQLSTATUS code for an unauthenticated request (Neo4j's unauthorized
/// code).
const UNAUTHORIZED_CODE: &str = "42NFF";

/// An authentication failure: the canonical HTTP recipe from `relate_auth`
/// plus the GQLSTATUS code (unauthorized for a rejected credential, general
/// when the backend is unavailable). The one value the admission gate's
/// rejection and the Query API's auth reply both unpack.
pub(crate) struct AuthFailure {
    pub(crate) failure: relate_auth::HttpAuthFailure,
    pub(crate) code: &'static str,
}

impl AuthFailure {
    pub(crate) fn new(auth: &relate_auth::AuthConfig, err: relate_auth::AuthError) -> Self {
        let code = match err {
            relate_auth::AuthError::Rejected => UNAUTHORIZED_CODE,
            relate_auth::AuthError::Unavailable => GQLSTATUS_GENERAL,
        };
        Self {
            failure: auth.http_failure(err),
            code,
        }
    }

    /// The failure in the Query API error envelope, challenge header included.
    pub(crate) fn into_reply(self) -> Reply {
        let mut reply = error_envelope(self.failure.status, self.code, self.failure.message);
        reply.extra_headers.extend(self.failure.challenge);
        reply
    }
}

impl crate::admission::RejectionWire {
    /// The answer in the Query API error envelope, extra headers included.
    pub(crate) fn into_reply(self) -> Reply {
        let mut reply = error_envelope(self.status, self.code, &self.message);
        reply.extra_headers = self.extra_headers;
        reply
    }
}

/// The 400 envelope for a body that does not parse: one mapping both
/// routers (the auto-commit route and the tx routes) consult.
pub(crate) fn invalid_request_body(e: serde_json::Error) -> Reply {
    error_envelope(400, GQLSTATUS_SYNTAX, &format!("invalid request body: {e}"))
}

/// The error envelope `{"errors":[{"code","message"}]}` (ADR-0232 §3),
/// mirroring the Bolt trust-boundary sanitization of ADR-0260: internal-class
/// errors are genericized, everything else passes its message through.
/// `metrics` is the optional receipt member on the error object.
pub(crate) fn error_envelope(status: u16, code: &str, message: &str) -> Reply {
    errors_reply(status, error_json(code, message, None, None))
}

fn errors_reply(status: u16, error: Json) -> Reply {
    Reply::json(status, ReplyBody::new([errors_member(error)]))
}

/// The `errors` member carrying one entry: the whole error reply's one
/// member, and the in-band tail a streamed body ends with when its
/// statement fails after the head (`crate::streamed`).
pub(crate) fn errors_member(error: Json) -> (String, Member) {
    ("errors".to_string(), Member::Json(json!([error])))
}

/// One `errors[]` entry: the code and message, the optional `metrics`
/// receipt member, and the optional `position` of a located error
/// (ADR-0824) — absent, never null, when the error is unlocated.
fn error_json(
    code: &str,
    message: &str,
    metrics: Option<Json>,
    position: Option<&relate::Position>,
) -> Json {
    let mut error = json!({"code": code, "message": message});
    if let Some(metrics) = metrics {
        error["metrics"] = metrics;
    }
    if let Some(p) = position {
        error["position"] = json!({"line": p.line, "column": p.column, "offset": p.offset});
    }
    error
}

/// The request-side 400 envelope (the general code): the one constructor
/// every request-decode rejection rides — the dialect resolver, the
/// parameter fold and the tx READ guard alike.
pub(crate) fn bad_request(message: &str) -> Reply {
    error_envelope(400, GQLSTATUS_GENERAL, message)
}

/// The client message for an engine error at this boundary, with the
/// internal class's original logged server-side first (Bolt and the C ABI
/// boundary log theirs too; ADR-0260, OPLANE_REQ-00340359) — the one
/// helper `run_error` and `namespace_connect_failure` consult. The Cow
/// keeps the internal class's fixed message borrowed.
fn logged_client_message(e: &Error) -> std::borrow::Cow<'_, str> {
    log_internal_original(e, "http");
    client_message(e)
}

/// The namespace-connect failure mapping, one helper: a `connect_namespace`
/// error is the engine's code and the message its classification allows
/// across (ADR-0260 — the internal class is genericized, so a storage
/// path never rides the envelope) under a 404 — consulted by the
/// auto-commit arm and the tx begin route alike.
pub(crate) fn namespace_connect_failure(e: &Error) -> Reply {
    // The route's 404 answers the caller-facing classes (an unknown
    // namespace is the client's own doing); an internal-class failure
    // during connect is the server's own, and files exactly as
    // `run_error` files it (500, genericized) — one engine-error policy.
    let info = error_info(e);
    match info.stage {
        ErrorStage::Internal => run_error(e),
        ErrorStage::Compile | ErrorStage::Runtime => {
            error_envelope(404, info.gql_status, &client_message(e))
        }
    }
}

/// Run one statement on `conn` and build its Reply in the negotiated
/// media type. The one statement executor for the auto-commit route and
/// the tx routes; the result carries the outcome as the type — `Ok` the
/// success envelope, `Err` the error envelope — so no consumer re-detects
/// it from the wire status. `success_status` is the route's own success
/// code (200 auto-commit, 201 for the tx begin), so every reply is born
/// with its final status and no caller edits the field afterwards.
pub(crate) fn run_on(
    conn: &mut relate::Connection,
    statement: &str,
    parameters: Option<Map<String, Json>>,
    include_counters: bool,
    media_type: ResponseMediaType,
    dialect: RequestDialect,
    success_status: u16,
) -> Result<Reply, Reply> {
    // The request's dialect (ADR-0425, resolved at the route) picks the
    // fold through the one dispatcher beside the enum; the 400 mapping is
    // this route's.
    // A class-less request-side decode rejection (not ParameterMissing,
    // which the engine reports for an unbound $name): the route's
    // GQLSTATUS_GENERAL per the stated one-constant policy.
    let params =
        request_params(dialect, parameters.as_ref()).map_err(|message| bad_request(&message))?;
    match conn.query_with_params(statement, params) {
        // The one success-reply constructor: its `data` is `fields` then
        // `values`, the order both reply writers emit (ADR-0386 §3), and
        // the one negotiated media type drives the value encoding and the
        // content type the reply advertises.
        Ok(result) => success_envelope(result, include_counters, media_type, success_status),
        Err(e) => Err(run_error(&e)),
    }
}

/// An engine error as an error-envelope Reply. The classification is
/// consulted once: the code and the message are the engine's
/// (ADR-0502 §2 — `gql_status`, and [`logged_client_message`], which
/// genericizes the internal class per ADR-0260 / OPLANE_REQ-00340359 and
/// logs its original server-side); the HTTP status is this transport's
/// own presentation — variant overrides for the capacity and
/// backpressure families, the stage for everything else, with the
/// internal class (engine-internal, IO, storage, locked) as the server's
/// own failure (500).
pub(crate) fn run_error(e: &Error) -> Reply {
    let (status, error) = engine_error(e);
    errors_reply(status, error)
}

/// An engine error as its HTTP status and its `errors[]` entry: the one
/// mapping both the error reply and the in-band tail of a streamed body
/// (`crate::streamed`) write.
pub(crate) fn engine_error(e: &Error) -> (u16, Json) {
    let info = error_info(e);
    // A located error maps as the error it wraps (ADR-0800).
    let status = match e.unlocated() {
        Error::Capacity { .. } => 507,
        // The statement deadline (ADR-0692): the request timed out.
        Error::TimedOut { .. } => 408,
        Error::ResourceLimit {
            name: Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
            ..
        }
        | Error::ResourceLimit {
            retryable: true, ..
        } => 429,
        _ => match info.stage {
            ErrorStage::Internal => 500,
            ErrorStage::Compile | ErrorStage::Runtime => 400,
        },
    };
    let message = logged_client_message(e);
    let metrics = e.receipt().map(|receipt| {
        let mut metrics = json!({
            "peakLogicalBytes": receipt.peak_logical_bytes,
        });
        // `retryable` is not otherwise visible on the wire: the status
        // mapping folds `concurrent-logical-workspace-limit` and every
        // retryable `ResourceLimit` into the same 429, so a host that must
        // count retryable and non-retryable logical-workspace refusals
        // separately (ADR-0440) cannot derive the bit from status alone.
        // The classification's own bit is the single source. Additive
        // field; an older reader ignores it.
        metrics["retryable"] = json!(info.retryable);
        metrics
    });
    (
        status,
        error_json(info.gql_status, &message, metrics, e.position()),
    )
}

/// One parsed `Accept` entry: which servable family it names, if any.
/// Parameters (`;q=…`) are stripped and discarded — weights are read for
/// nothing here (see [`negotiated_media_type`]).
enum AcceptEntry {
    /// The Query API v2 media type or a versioned `…vN.N+json`/`+jsonl`
    /// variant (the same typed envelope).
    Neo4jQuery,
    /// `application/json` or a wildcard.
    Json,
    /// Anything else — parsed but never served.
    Other,
}

impl AcceptEntry {
    fn parse(entry: &str) -> Self {
        let media_type = crate::http::lowercased_media_type(entry);
        // The one family prefix, derived from the constant: the media type
        // itself, or a versioned variant of it (`.vN.N+json` / `+jsonl`).
        // A versioned variant is answered with the Query API v2 media
        // type — the same typed envelope; Browser's client REQUIRES that
        // content type (it rejects `application/json` with "Wrong
        // content-type") and then decodes with its typed (`{"$type":…}`)
        // codec, so the body carries the typed encoding under this type
        // (LABS-376).
        if is_query_family(&media_type) {
            return Self::Neo4jQuery;
        }
        match media_type.as_str() {
            APPLICATION_JSON | "*/*" | "application/*" => Self::Json,
            _ => Self::Other,
        }
    }
}

/// The response media type negotiated from an `Accept` header. The rule is
/// order-insensitive: any `application/vnd.neo4j.query` entry (or a
/// versioned `…vN.N+json`/`+jsonl` variant) selects the typed media type;
/// otherwise any `application/json` or wildcard entry selects plain JSON;
/// otherwise the request gets a 406. Entry order and `;q=…` weights are
/// read for nothing — unlike the sibling `Accept-Encoding` parse, which
/// honors `q=0` for gzip — a deliberate simplification: the two servable
/// media types are equivalent renderings of the same envelope, so a weight
/// or order could only force the other rendering of identical content. No
/// `Accept` header (or an empty one) means the client takes anything:
/// `application/json`, so curl-style clients keep working. Neo4j Browser's
/// actual list (`vnd.neo4j.query.v1.0+jsonl, vnd.neo4j.query,
/// application/json`) negotiates to [`ResponseMediaType::Neo4jQuery`].
pub(crate) fn negotiated_media_type(accept: Option<&str>) -> Option<ResponseMediaType> {
    let accept = accept.unwrap_or("");
    if accept.trim().is_empty() {
        return Some(ResponseMediaType::Json);
    }
    // Two order-insensitive folds: any vnd-family entry selects the typed
    // media type; otherwise any json/wildcard entry selects plain JSON;
    // otherwise 406.
    let mut saw_json = false;
    for entry in accept.split(',') {
        match AcceptEntry::parse(entry) {
            AcceptEntry::Neo4jQuery => return Some(ResponseMediaType::Neo4jQuery),
            AcceptEntry::Json => saw_json = true,
            AcceptEntry::Other => {}
        }
    }
    saw_json.then_some(ResponseMediaType::Json)
}

/// The 406: the request named nothing servable — the message names the set
/// [`ResponseMediaType`] owns.
pub(crate) fn not_acceptable() -> Reply {
    error_envelope(
        406,
        GQLSTATUS_GENERAL,
        &format!("not acceptable: this server responds {APPLICATION_JSON} or {VND_NEO4J_QUERY}"),
    )
}

// The media type lives beside the value encoding it selects (v2_json),
// re-exported here so the reply's own public path is unchanged.
pub use crate::v2_json::ResponseMediaType;

/// The success envelope: the one constructor of a success reply
/// (ADR-0386 §3). `data` comes first — `data.fields` and the materialized
/// `data.values` rows — then the tail in wire order: the structured plan of
/// an EXPLAIN/PROFILE run (`queryPlan`/`profiledQueryPlan`, ADR-0344/0345,
/// ADR-0357), `counters`, `notifications` (ADR-0363 decision 12) and
/// `bookmarks`, with the tx routes' `transaction` block appended last by
/// [`ReplyBody::insert_member`].
///
/// The rows are moved in as the engine's own values and encoded one at a
/// time by the writer (ADR-0675), so no body-sized JSON tree is ever built.
/// The negotiated media type decides the value encoding here, beside the
/// content type the reply advertises. Fails on the plan-wire budget refusal
/// (ADR-0628) or on a row value the wire cannot carry (an entity whose
/// namespace has no element-id segment, refused before the writer starts) —
/// an error Reply through the one engine-error policy either way, the
/// statement itself having executed.
fn success_envelope(
    result: QueryResult,
    include_counters: bool,
    media_type: ResponseMediaType,
    success_status: u16,
) -> Result<Reply, Reply> {
    let form = Form {
        media_type,
        namespace: Some(result.header.namespace),
    };
    refuse_entities_without_element_ids(result.header.namespace, &result.rows)
        .map_err(|e| run_error(&e))?;
    let mut members =
        success_tail(&result, include_counters, media_type).map_err(|e| run_error(&e))?;
    // Rows stay the engine's values and are encoded one at a time by the
    // writer (ADR-0675). The tail only borrowed the result, so the
    // columns and rows move out once, here, and `data` leads the body:
    // `fields` then `values`, the order the block's own `Serialize` fixes
    // (ADR-0386 §3, pinned by the stream tests' `{"data":{"fields"` prefix).
    let QueryResult { header, rows, .. } = result;
    members.insert(
        0,
        (
            "data".to_string(),
            Member::Data(DataBlock::new(header.columns, rows, form)),
        ),
    );
    Ok(Reply::json_as(
        success_status,
        ReplyBody::new(members),
        media_type,
    ))
}

/// The success envelope's members after `data`, in wire order (ADR-0386
/// §3): the plan, `counters`, `notifications`, `bookmarks` and the timing
/// block. Shared by the collected reply and the streamed body's tail
/// (`crate::streamed`), so both carry the same bytes. Fails on the
/// plan-wire budget refusal (ADR-0628).
#[expect(
    clippy::redundant_type_annotations,
    reason = "annotation kept for readers"
)]
pub(crate) fn success_tail(
    result: &QueryResult,
    include_counters: bool,
    media_type: ResponseMediaType,
) -> Result<Vec<(String, Member)>, Error> {
    let mut members: Vec<(String, Member)> = Vec::with_capacity(8);
    // The structured plan of an EXPLAIN/PROFILE statement (ADR-0344/0345,
    // ADR-0357) rides the envelope in the Neo4j Query API v2 field shape —
    // `queryPlan` for EXPLAIN, `profiledQueryPlan` for PROFILE — through
    // the engine's one decoration (`PlanNode::to_neo4j_value`, root-shaped
    // and adding the Neo4j-facing root args) and the same value encoding
    // the row values use. Absent on plain runs. The whole v2
    // translation lives in [`crate::v2_plan`], beside the value encoding.
    if let Some(tree) = result.plan_root() {
        // ADR-0628's plan-wire budget: a plan past it files through the one
        // engine-error policy (the typed Capacity refusal, a 507) — the
        // statement already executed; the error text states only its plan
        // document is refused.
        // Plan arguments carry no entities: the walk gets an entity-free
        // form, so an entity there is refused rather than borrowing the
        // statement's namespace.
        let plan_form = Form {
            media_type,
            namespace: None,
        };
        let (key, node) = v2_plan::plan_field(tree, plan_form)?;
        members.push((key.to_string(), node.into()));
    }
    let stats: WireStatsSnapshot = query_stats_to_wire(&result.stats);
    if include_counters || stats_updated_graph(&stats) {
        members.push((
            wire::COUNTERS_KEY.to_string(),
            wire::stats_to_wire_json(&stats).into(),
        ));
    }
    // ADR-0363 decision 12: the EXPLAIN/PROFILE notifications in the
    // Neo4j shape, through the engine serializer — the remedy folds into
    // `description`, and no `remedy`, `gql_status`, `operator_id` or
    // `position` key is emitted (there is no position value, so the slot
    // is omitted, never null). The whole key is absent on an empty list.
    if !result.notifications().is_empty() {
        members.push((
            wire::notification_keys::NOTIFICATIONS.to_string(),
            Json::Array(
                result
                    .notifications()
                    .iter()
                    .map(wire::notification_to_neo4j_json)
                    .collect(),
            )
            .into(),
        ));
    }
    members.push(("bookmarks".to_string(), Json::Array(Vec::new()).into()));
    // LABS-1120: the statement's timing block rides the reply after the
    // Neo4j Query API v2 members — one keyed `timings` object (the model's
    // one builder, the same nested form the CLI machine modes carry) with
    // the `planCache` outcome beside it. Namespaced Relate extension keys,
    // absent in the reference server's shape: clients that ignore unknown
    // members are unaffected (the official drivers' hydrators drop unknown
    // keys), and the alternative — no phase visibility on this surface —
    // is what LABS-1120 set out to fix.
    let timings = relate::timing_stamp_ms(result);
    members.push(("timings".to_string(), timings.to_timings_json().into()));
    members.push((
        "planCache".to_string(),
        Json::String(timings.plan_cache.into()).into(),
    ));
    Ok(members)
}

/// Whether any mutation counter is nonzero (the statement updated the graph).
fn stats_updated_graph(stats: &WireStatsSnapshot) -> bool {
    wire::STAT_COUNTERS
        .iter()
        .any(|counter| (counter.count)(stats) != 0)
}

#[cfg(test)]
mod tests {
    use relate::{ExecutionReceipt, TokenOutcome, INTERNAL_MESSAGE};

    use super::*;
    use crate::v2_envelope::tests::body_json;

    fn peak_token_refusal(retryable: bool) -> Error {
        Error::resource_limit_with_receipt(
            Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
            16 * 4096,
            retryable,
            ExecutionReceipt {
                peak_logical_bytes: 20 * 4096,
                outcome: TokenOutcome::CapacityExceeded,
            },
        )
    }

    /// ADR-0440: `run_error`'s status/code mapping alone cannot distinguish
    /// a retryable logical-workspace refusal from a non-retryable one — both are
    /// 429 with the same message — so a client implementing embedded Relate
    /// that counts them separately reads `metrics.retryable`.
    #[test]
    fn a_retryable_peak_token_refusal_is_429_with_retryable_true_in_metrics() {
        let reply = run_error(&peak_token_refusal(true));
        assert_eq!(reply.status, 429);
        let metrics = &body_json(&reply)["errors"][0]["metrics"];
        assert_eq!(metrics["retryable"], true);
        assert_eq!(metrics["peakLogicalBytes"].as_u64(), Some(20 * 4096u64));
        assert!(metrics.get("tokenSchedule").is_none());
    }

    #[test]
    fn a_non_retryable_peak_token_refusal_is_still_429_but_retryable_false_in_metrics() {
        let reply = run_error(&peak_token_refusal(false));
        assert_eq!(reply.status, 429);
        assert_eq!(
            body_json(&reply)["errors"][0]["metrics"]["retryable"],
            false
        );
    }

    /// A `ResourceLimit` with no receipt (e.g. `WRITER_DRAINING`) has no
    /// `metrics` object at all, so it never gains a stray `retryable` key.
    #[test]
    fn a_receipt_less_resource_limit_has_no_metrics_object() {
        let reply = run_error(&Error::resource_limit(Error::WRITER_DRAINING, 0, true));
        assert_eq!(reply.status, 429);
        assert!(body_json(&reply)["errors"][0].get("metrics").is_none());
    }

    #[test]
    fn read_only_writer_refusal_is_42n18() {
        let read_only = Error::semantic(
            "WriteOnReadOnlyAccessDatabase: No write operations are allowed on this database.",
        );
        let reply = run_error(&read_only);
        assert_eq!(reply.status, 400);
        assert_eq!(body_json(&reply)["errors"][0]["code"], "42N18");
    }

    /// The internal class — storage/IO/locked failures, not just
    /// `Error::Internal` — is the server's own failure (500) and its
    /// message is the genericized one (ADR-0260, OPLANE_REQ-00340359):
    /// a storage error's file path never rides the envelope.
    #[test]
    fn internal_class_failures_are_500_with_the_genericized_message() {
        for e in [
            Error::storage("checkpoint /var/lib/relate/secret.rl failed"),
            Error::Locked("/var/lib/relate/secret.rl".into()),
            Error::internal("invariant broken"),
        ] {
            let reply = run_error(&e);
            assert_eq!(reply.status, 500, "{e}");
            let body = body_json(&reply);
            assert_eq!(body["errors"][0]["message"], INTERNAL_MESSAGE, "{e}");
            assert!(
                !body.to_string().contains("secret.rl"),
                "internal detail must not ride the envelope: {body}"
            );
        }
    }

    /// A namespace-connect failure is the route's 404 for the
    /// caller-facing classes, and files exactly as `run_error` files the
    /// internal class (500, genericized) — the connect path is the same
    /// trust boundary (OPLANE_REQ-00340359).
    #[test]
    fn namespace_connect_failure_genericizes_the_internal_class() {
        let e = Error::storage("open /var/lib/relate/secret.rl failed");
        let reply = namespace_connect_failure(&e);
        assert_eq!(reply.status, 500);
        let body = body_json(&reply);
        assert_eq!(body["errors"][0]["message"], INTERNAL_MESSAGE);
        assert!(!body.to_string().contains("secret.rl"));
        // The caller-facing classes keep the route's 404 and their code.
        let unknown = Error::parameters_missing(["nope"]);
        let reply = namespace_connect_failure(&unknown);
        assert_eq!(reply.status, 404);
    }
}
