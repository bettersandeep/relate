//! The JSON-RPC 2.0 records both wires of this crate speak — the extension
//! mount's MCP stdio wire ([`crate::mcp`], ADR-0442) and the folder codec
//! wire ([`crate::codec`], ADR-0834): the request and response records with
//! their strict decode, and the error codes.
//!
//! Decode is strict and fail-closed (the code-shape rules): an unknown
//! field, a missing `method`, a non-string `jsonrpc` or a foreign protocol
//! version fails loudly, naming what it saw — never a skipped message.
//!
//! A record's payload (a request's `params`, a response's `result`) is a
//! [`Value`] by default; a wire that knows the payload's type reads it
//! typed straight from the line instead, so a large message never builds
//! a whole-message JSON tree first.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The JSON-RPC version every request and response carries — the one
/// spelling both sides send and both decoders require.
pub const JSONRPC_VERSION: &str = "2.0";

/// JSON-RPC 2.0 `Parse error`: the line was not valid JSON.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC 2.0 `Invalid Request`: valid JSON that is not a request, or a
/// request this transport does not accept.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC 2.0 `Method not found`.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC 2.0 `Invalid params` — also the application-refusal code the
/// MCP mount uses for an unknown tool, a cap exceeded, and every malformed
/// `tools/call` payload.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC 2.0 `Internal error`: the codec wire answers it in place of
/// a result past the message cap, and the product MCP server uses it for
/// server-side failures on `tools/list` and `resources/read`.
pub const INTERNAL_ERROR: i64 = -32603;
/// MCP `Resource not found` error code for an unknown `resources/read` URI.
pub const RESOURCE_NOT_FOUND: i64 = -32002;

/// One JSON-RPC 2.0 request (or notification, when `id` is absent), its
/// `params` read as `P`.
///
/// Decode is strict and fail-closed (the code-shape rules): an unknown
/// field, a missing `method`, or a non-string `jsonrpc` fails the decode
/// loudly, naming what it saw — never a skipped message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "P: Deserialize<'de>"))]
pub struct Request<P = Value> {
    /// The protocol version; must be [`JSONRPC_VERSION`].
    pub jsonrpc: String,
    /// The correlation id; absent on a notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// The method name.
    pub method: String,
    /// The method's parameters; absent when it carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<P>,
}

impl Request {
    /// This request as one wire line (no terminator).
    pub fn to_line(&self) -> String {
        // A request is plain serde data: serialization cannot fail.
        serde_json::to_string(self).expect("a JSON-RPC request serializes")
    }
}

/// Why [`decode_request`] refused a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// The line is not a strict JSON-RPC request: serde's own refusal,
    /// verbatim.
    Malformed {
        /// The decoder's refusal.
        detail: String,
    },
    /// The line carried another `jsonrpc` value than [`JSONRPC_VERSION`].
    UnsupportedVersion {
        /// The version the line declared.
        version: String,
    },
}

/// Decode one line into a [`Request`], strict and fail-closed.
pub fn decode_request(line: &[u8]) -> Result<Request, RequestError> {
    decode_request_as(line)
}

/// [`decode_request`] with the `params` read as `P` straight from the line.
pub(crate) fn decode_request_as<'de, P: Deserialize<'de>>(
    line: &'de [u8],
) -> Result<Request<P>, RequestError> {
    let request: Request<P> =
        serde_json::from_slice(line).map_err(|e| RequestError::Malformed {
            detail: e.to_string(),
        })?;
    if request.jsonrpc != JSONRPC_VERSION {
        return Err(RequestError::UnsupportedVersion {
            version: request.jsonrpc,
        });
    }
    Ok(request)
}

impl RequestError {
    /// The JSON-RPC error code this refusal answers with: a line the strict
    /// decode could not read is a parse error, a foreign `jsonrpc` value an
    /// invalid request. The one mapping both MCP surfaces answer with.
    pub fn code(&self) -> i64 {
        match self {
            Self::Malformed { .. } => PARSE_ERROR,
            Self::UnsupportedVersion { .. } => INVALID_REQUEST,
        }
    }
}

impl fmt::Display for RequestError {
    /// The refusal wording both MCP surfaces send: the pinned text the
    /// extension spec's error table promises, never a second phrasing.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { detail } => write!(f, "malformed JSON-RPC message: {detail}"),
            Self::UnsupportedVersion { version } => {
                write!(f, "unsupported JSON-RPC version '{version}'")
            }
        }
    }
}

/// One JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    /// The error code.
    pub code: i64,
    /// The error message.
    pub message: String,
}

/// One JSON-RPC 2.0 response, its `result` read as `R`: exactly one of
/// `result` and `error` is set.
///
/// Decode is strict; the exactly-one rule is enforced by [`Self::into_result`]
/// (serde cannot express an either-or over two optional fields without
/// silently accepting both).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "R: Deserialize<'de>"))]
pub struct Response<R = Value> {
    /// The protocol version; [`JSONRPC_VERSION`].
    pub jsonrpc: String,
    /// The correlation id echoed from the request.
    pub id: Value,
    /// The success payload; absent on an error response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<R>,
    /// The error payload; absent on a success response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    /// A success response answering `id`.
    pub fn success(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// An error response answering `id`.
    pub fn error(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }

    /// This response as one wire line (no terminator).
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("a JSON-RPC response serializes")
    }
}

impl<R> Response<R> {
    /// The response's outcome, enforcing the exactly-one rule: `Ok(result)`
    /// for a success, `Err(error)` for an error, and a decode refusal for
    /// both or neither.
    pub fn into_result(self) -> Result<R, ResponseError> {
        match (self.jsonrpc.as_str(), self.result, self.error) {
            (JSONRPC_VERSION, Some(result), None) => Ok(result),
            (JSONRPC_VERSION, None, Some(error)) => Err(ResponseError::Rpc(error)),
            (JSONRPC_VERSION, Some(_), Some(_)) => Err(ResponseError::Shape(
                "the response carries both result and error".to_string(),
            )),
            (JSONRPC_VERSION, None, None) => Err(ResponseError::Shape(
                "the response carries neither result nor error".to_string(),
            )),
            (version, _, _) => Err(ResponseError::Shape(format!(
                "unsupported JSON-RPC version '{version}'"
            ))),
        }
    }
}

/// Why a [`Response`] could not be turned into an outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseError {
    /// The peer answered with a JSON-RPC error.
    Rpc(RpcError),
    /// The response is not a well-formed JSON-RPC 2.0 response.
    Shape(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_request_decodes_strictly_and_correlates_its_id() {
        let request = decode_request(br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).unwrap();
        assert_eq!(request.id, Some(json!(7)));
        assert_eq!(request.method, "ping");
        assert_eq!(request.params, None);
        let refused =
            decode_request(br#"{"jsonrpc":"2.0","id":1,"method":"x","extra":1}"#).unwrap_err();
        assert!(matches!(refused, RequestError::Malformed { .. }));
        let refused = decode_request(br#"{"jsonrpc":"1.0","id":1,"method":"x"}"#).unwrap_err();
        assert_eq!(
            refused,
            RequestError::UnsupportedVersion {
                version: "1.0".to_string()
            }
        );
    }

    /// The refusal text and code are the wire's, one home for both MCP
    /// surfaces: a body omitting `jsonrpc` never decodes, and a foreign
    /// version answers `-32600`.
    #[test]
    fn a_request_without_the_jsonrpc_member_is_refused_with_the_pinned_text() {
        let refused = decode_request(br#"{"id":7,"method":"ping"}"#).unwrap_err();
        assert_eq!(refused.code(), PARSE_ERROR);
        assert_eq!(
            refused.to_string(),
            "malformed JSON-RPC message: missing field `jsonrpc` at line 1 column 24"
        );
        let refused = decode_request(br#"{"jsonrpc":"1.0","id":1,"method":"x"}"#).unwrap_err();
        assert_eq!(refused.code(), INVALID_REQUEST);
        assert_eq!(refused.to_string(), "unsupported JSON-RPC version '1.0'");
    }

    #[test]
    fn a_response_enforces_exactly_one_outcome() {
        let ok = Response::success(json!(1), json!({"counts": {}}));
        assert_eq!(ok.clone().into_result(), Ok(json!({"counts": {}})));
        let err = Response::error(json!(1), INVALID_PARAMS, "nope");
        assert_eq!(
            err.clone().into_result(),
            Err(ResponseError::Rpc(RpcError {
                code: INVALID_PARAMS,
                message: "nope".to_string()
            }))
        );
        let both = Response {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: json!(1),
            result: Some(json!({})),
            error: Some(RpcError {
                code: 1,
                message: "x".to_string(),
            }),
        };
        assert!(matches!(both.into_result(), Err(ResponseError::Shape(_))));
    }

    /// A typed response reads its result straight from the line and keeps
    /// the exactly-one rule; a result of the wrong shape fails the decode.
    #[test]
    fn a_typed_response_reads_its_result_without_a_tree() {
        let line = Response::success(json!(1), json!([1, 2])).to_line();
        let typed: Response<Vec<u8>> = serde_json::from_str(&line).unwrap();
        assert_eq!(typed.into_result(), Ok(vec![1, 2]));
        let line = Response::error(json!(1), INVALID_PARAMS, "nope").to_line();
        let typed: Response<Vec<u8>> = serde_json::from_str(&line).unwrap();
        assert!(matches!(typed.into_result(), Err(ResponseError::Rpc(_))));
        let both = r#"{"jsonrpc":"2.0","id":1,"result":[1],"error":{"code":1,"message":"x"}}"#;
        let typed: Response<Vec<u8>> = serde_json::from_str(both).unwrap();
        assert!(matches!(typed.into_result(), Err(ResponseError::Shape(_))));
        let line = Response::success(json!(1), json!({"a": 1})).to_line();
        assert!(serde_json::from_str::<Response<Vec<u8>>>(&line).is_err());
    }
}
