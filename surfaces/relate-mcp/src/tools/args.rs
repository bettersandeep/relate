//! Shared MCP `tools/call` payload extractors: one absence rule (`null` and
//! absent both fold through [`present`] / [`object_or_empty`]) and one typed
//! [`ToolError::invalid_params`] vocabulary across built-in and ontology tools.

use std::time::Duration;

use relate_wire::mcp;
use serde_json::{Map, Value as Json};

use super::ToolError;

/// The canonical empty JSON object — the one static the optional-object
/// reads fold absence into, so absent and empty answer alike wherever a
/// map-shaped member is optional.
static EMPTY_OBJECT: std::sync::LazyLock<Map<String, Json>> = std::sync::LazyLock::new(Map::new);

/// Extract an optional JSON object from `value`, delegating the absence/`null`
/// fold to [`mcp::object_member`] and folding `None` into [`EMPTY_OBJECT`].
pub(crate) fn object_or_empty<'v>(
    label: &str,
    value: Option<&'v Json>,
) -> Result<&'v Map<String, Json>, ToolError> {
    Ok(mcp::object_member(label, value)
        .map_err(ToolError::invalid_params)?
        .unwrap_or(&EMPTY_OBJECT))
}

/// Extract an optional object member from `arguments`, folding absent/`null`
/// into [`EMPTY_OBJECT`].
pub(super) fn member_or_empty<'v>(
    arguments: &'v Map<String, Json>,
    key: &str,
) -> Result<&'v Map<String, Json>, ToolError> {
    object_or_empty(key, arguments.get(key))
}

/// Read an optional argument, folding absent or JSON `null` to `None` — the
/// vocabulary's single absence rule across every scalar and array extractor.
fn present<'v>(arguments: &'v Map<String, Json>, key: &str) -> Option<&'v Json> {
    arguments.get(key).filter(|v| !v.is_null())
}

/// Parse an optional argument through [`present`], refusing wrong-typed values
/// with `"<label>" must be <expect>`.
fn optional<'v, T>(
    arguments: &'v Map<String, Json>,
    key: &str,
    label: &str,
    expect: &str,
    read: impl FnOnce(&'v Json) -> Option<T>,
) -> Result<Option<T>, ToolError> {
    let Some(value) = present(arguments, key) else {
        return Ok(None);
    };
    read(value)
        .map(Some)
        .ok_or_else(|| ToolError::invalid_params(format!("\"{label}\" must be {expect}")))
}

/// Extract an optional array member (`null` or absent → `None`), refusing any
/// non-array value with `"<label>" must be an array`.
pub(super) fn optional_array_arg<'v>(
    arguments: &'v Map<String, Json>,
    key: &str,
    label: &str,
) -> Result<Option<&'v [Json]>, ToolError> {
    optional(arguments, key, label, "an array", |value| {
        value.as_array().map(Vec::as_slice)
    })
}

/// Extract a required array member, refusing absence/`null` with
/// `missing array "<key>"` and non-arrays with `"<key>" must be an array`.
pub(super) fn required_array_arg<'v>(
    arguments: &'v Map<String, Json>,
    key: &str,
) -> Result<&'v [Json], ToolError> {
    optional_array_arg(arguments, key, key)?
        .ok_or_else(|| ToolError::invalid_params(format!("missing array \"{key}\"")))
}

/// Extract an optional array-of-strings argument (`null` or absent → empty
/// `Vec`), refusing non-arrays or non-string elements with
/// `"<key>" must be an array of strings`.
pub fn optional_string_array_arg(
    arguments: &Map<String, Json>,
    key: &str,
) -> Result<Vec<String>, ToolError> {
    Ok(
        optional(arguments, key, key, "an array of strings", |value| {
            value
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
        })?
        .unwrap_or_default(),
    )
}

/// Extract a call object's required string `"name"` and optional nested
/// `"arguments"` object (defaulting to [`EMPTY_OBJECT`]) — shared by
/// `tools/call` params and the meta-tools (`run_read_tool` / `run_write_tool`).
pub(crate) fn call_object_parts(
    object: &Map<String, Json>,
) -> Result<(&str, &Map<String, Json>), ToolError> {
    let name = required_string_arg(object, mcp::ARG_NAME)?;
    let arguments = member_or_empty(object, mcp::ARG_ARGUMENTS)?;
    Ok((name, arguments))
}

/// The tool name and the validated arguments object of one `tools/call`
/// params value — the one extraction both surfaces run before they
/// dispatch. Absent or `null` arguments fold to the empty map here, once (the
/// vocabulary's one absence rule); a non-object is refused with the shared
/// `"arguments" must be an object`.
pub fn call_parts(params: Option<&Json>) -> Result<(&str, &Map<String, Json>), ToolError> {
    // Both halves borrowed: an absent params object folds into the empty map,
    // which has no "name" either, so absence and empty answer the same refusal.
    let params = object_or_empty("params", params)?;
    call_object_parts(params)
}

/// Parse an optional non-negative `timeout_seconds` argument.
pub(crate) fn parse_timeout_seconds(
    arguments: &Map<String, Json>,
) -> Result<Option<Duration>, ToolError> {
    optional(
        arguments,
        mcp::ARG_TIMEOUT_SECONDS,
        mcp::ARG_TIMEOUT_SECONDS,
        "a non-negative number",
        |value| {
            let seconds = value.as_f64()?;
            Duration::try_from_secs_f64(seconds).ok()
        },
    )
}

/// Parse a required string argument, refusing absence/`null` with
/// `missing string "<key>"` and non-strings with `"<key>" must be a string`.
pub fn required_string_arg<'a>(
    arguments: &'a Map<String, Json>,
    key: &str,
) -> Result<&'a str, ToolError> {
    optional_string_arg(arguments, key)?
        .ok_or_else(|| ToolError::invalid_params(format!("missing string \"{key}\"")))
}

/// Parse an optional signed integer argument (`null` or absent → `None`).
pub(crate) fn optional_integer_arg(
    arguments: &Map<String, Json>,
    key: &str,
) -> Result<Option<i64>, ToolError> {
    optional(arguments, key, key, "an integer", Json::as_i64)
}

/// Parse an optional string argument (`null` or absent → `None`).
pub(crate) fn optional_string_arg<'a>(
    arguments: &'a Map<String, Json>,
    key: &str,
) -> Result<Option<&'a str>, ToolError> {
    optional(arguments, key, key, "a string", Json::as_str)
}

/// Parse an optional string argument (`null` or absent → `None`), refusing any
/// string exceeding `max_bytes` bytes with `"<key>" must be at most N bytes`.
pub(crate) fn optional_string_arg_capped<'a>(
    arguments: &'a Map<String, Json>,
    key: &str,
    max_bytes: usize,
) -> Result<Option<&'a str>, ToolError> {
    let Some(value) = optional_string_arg(arguments, key)? else {
        return Ok(None);
    };
    if value.len() > max_bytes {
        return Err(ToolError::invalid_params(format!(
            "\"{key}\" must be at most {max_bytes} bytes"
        )));
    }
    Ok(Some(value))
}

/// Parse an optional string argument into a typed value, folding parse
/// failures into [`ToolError::InvalidParams`].
pub(crate) fn optional_parsed_arg<'a, T, E: std::fmt::Display>(
    arguments: &'a Map<String, Json>,
    key: &str,
    parse: impl Fn(&'a str) -> Result<T, E>,
) -> Result<Option<T>, ToolError> {
    optional_string_arg(arguments, key)?
        .map(|raw| parse(raw).map_err(|err| ToolError::invalid_params(err.to_string())))
        .transpose()
}

/// Parse an optional positive integer argument (`null` or absent → `None`).
pub(crate) fn optional_positive_usize_arg(
    arguments: &Map<String, Json>,
    key: &str,
) -> Result<Option<usize>, ToolError> {
    let Some(n) = optional(arguments, key, key, "a positive integer", |value| {
        value.as_u64().filter(|n| *n > 0)
    })?
    else {
        return Ok(None);
    };
    usize::try_from(n)
        .map(Some)
        .map_err(|_| ToolError::invalid_params(format!("\"{key}\" exceeds this platform's limit")))
}
