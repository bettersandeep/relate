//! The statically-typed builtin-argument suites' one assertion home: the
//! compile-time-rejection verdict both the front-end suite
//! (`builtin_static_argument_types`) and the plan-cache hit-veto suite
//! (`builtin_static_argument_template_hits`) assert through. Lives here,
//! in the shared module, so no suite reaches into a sibling test file —
//! a `crate::<sibling>` path is the merged layout's own crate-root
//! marker, and the merge guard keeps files that carry one separate. The
//! run and the class read are the parent module's canonical ones
//! ([`super::rows::refused`], [`super::rows::assert_error_class`]); this helper adds
//! only the sentence assertion, and [`type_mismatch`] is the suites' one
//! spelling of the literal-row sentence.

use std::collections::BTreeMap;

use relate::Value;

/// The compile-time mismatch sentence for a literal or scoped argument,
/// hand-spelled once (a pin never composes its expectation from the
/// production helper it pins): live's `expected` phrase for the slot and
/// the argument's actual `kind`.
pub(crate) fn type_mismatch(expected: &str, kind: &str) -> String {
    format!("Type mismatch: expected {expected} but was {kind}")
}

/// The compile-time mismatch sentence for a bound parameter argument,
/// hand-spelled once beside [`type_mismatch`].
pub(crate) fn param_type_mismatch(param: &str, expected: &str, kind: &str) -> String {
    format!("Type mismatch for parameter '{param}': expected {expected} but was {kind}")
}

/// The 22N27 sentence for a statically known non-list argument of a
/// list-argument `coll.*` call, hand-spelled once beside [`type_mismatch`]:
/// the function's name, the argument's index and its UPPER wire `kind`.
pub(crate) fn list_rejection(function: &str, index: usize, kind: &str) -> String {
    format!(
        "Invalid input '{kind}' for argument at index {index} of function {function}(). \
         Expected to be LIST."
    )
}

/// One statement's compile-time verdict: the front's type-mismatch
/// rejection carrying `sentence` (asserted as a substring — the
/// parameter and cache-hit rows quote the sentence while the
/// surrounding wording varies), under the SyntaxError class, with
/// `params` the statement's own bound parameters (empty for the
/// literal rows). The plan-cache suites' hit-veto rows share this one
/// assertion home.
pub(crate) fn assert_compile_time_rejected(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, Value>,
    sentence: &str,
) {
    let error = super::rows::refused(conn, statement, params);
    assert!(
        error.to_string().contains(sentence),
        "{statement}: expected the compile-time sentence `{sentence}`, got: {error}"
    );
    super::rows::assert_error_class(&error, "SyntaxError", statement);
}
