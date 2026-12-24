//! Core values, errors, and identifiers for Relate.

/// The byte bound of one wire message every surface frames around — the
/// value Bolt's chunked framing caps a message at and the C ABI's params
/// builder caps one `put_string` value at (single-sourced so the two
/// surfaces can never disagree). Fixed constant, no knob (ADR-0514).
pub const MAX_WIRE_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

mod arity;
pub mod atomic64;
mod auto_literal;
mod byte_order_mark;
mod cancel;
mod cancellable_lock;
pub mod ce_messages;
mod convert;
mod convert_walk;
pub mod deadline;
mod declared_returns;
/// The builtin-name determinism rows — the statement-fixedness answer
/// and the aggregate-argument pair — the one home the planner, the
/// executor's registry and the front's aggregate-argument probe all
/// read.
mod determinism;
mod dynamic;
mod env_value;
mod error;
/// The shared error-kind vocabulary (ADR-0502 §2 moved it here from
/// `relate-error`, which re-exports it): the finest TCK-aligned
/// [`ErrorKind`], the eight [`TckErrorClass`]es, and the two detail
/// helpers both error channels render through.
mod error_kinds;
pub mod file_identity;
/// The one path-glob matcher (ADR-0804, ADR-0837).
pub mod glob;
pub mod integer_args;
#[doc(hidden)]
pub mod invariant;
mod list_returns;
mod literal;
mod load_pool;
mod memory_limit;
mod namespace;
mod output_safety;
mod path_construct;
mod plan_sample;
mod planning_poll;
mod point_construct;
mod presence_bits;
mod preview;
mod query_threads;
mod static_input_table;
mod static_input_types;
mod static_operand_table;
pub mod temporal;
mod token_name;
pub mod tokens;
mod traversal;
mod typename;
mod value;

pub use arity::{
    builtin_arity, front_arity, ArityContract, CHAR_LENGTH_ARITY, FORMAT_ARITY,
    FUNCTION_REQUIRES_ONE_ARGUMENT, KEYS_ARITY, LENGTH_REQUIRES_A_PATH, NULLIF_ARITY,
    STRING_INDEXOF_ARITY, STRING_JOIN_ARITY, STRING_REGEXREPLACE_ARITY, VECTOR_ARITY,
};
pub use auto_literal::{auto_literal, AutoLiteralGuard};
pub use byte_order_mark::{strip_leading_bom, UTF8_BOM};
#[cfg(target_arch = "wasm32")]
pub use cancel::CancelSignal;
pub use cancel::{
    check_cancelled, current_memory_guard, CancelToken, MemoryGuardFn, MemoryGuardHandle,
};
pub use cancellable_lock::{CancellableGuard, CancellableLock, OnPanic};
pub use convert::{
    column_type_name, cypher_to_value, plan_value_to_cypher, value_to_cypher, MAX_PLAN_WIRE_DEPTH,
};
pub use declared_returns::{declared_return, static_call_return, DeclaredReturn, ListReturn};
pub use determinism::{is_aggregate_nondeterministic, is_statement_volatile};
pub use dynamic::{
    dynamic_label_names, dynamic_property_key, DynamicAccessError, DynamicNameToken,
};
pub use env_value::{is_blank_env_value, present_env_value, EnvValueNotUtf8};
pub use error::{
    expected_type_detail, invalid_argument_text, map_entity_mismatch_detail,
    negate_mismatch_detail, negative_page_bound_text, number_out_of_range_text,
    uniqueness_violation_detail, ArgumentFault, ArithmeticFailure, CapacityKind, Error, Result,
    TruncationCondition, NEGATIVE_PAGE_BOUND_DETAIL, SUBSCRIPT_LIST_OR_MAP_DETAIL,
};
pub use error_kinds::{
    duplicate_variable_detail, undefined_variable_detail, unknown_function_detail, ErrorKind,
    TckErrorClass,
};
pub use list_returns::{builtin_returns_list, list_returning_names};
pub use literal::{
    binary_operator_kind, negate_float, negate_number, shape_kind, unary_operator_kind,
    DecidedShape, LiteralValueKind, TOSTRING_TYPE_ERROR_DETAIL,
};
pub use load_pool::{
    current_load_threads, record_transient_lease, resolve_load_threads, run_load_tasks,
    with_load_scope, LoadThreads, OpenTransientTracker, TransientLease,
};
pub use memory_limit::{
    parse_expression_memory_limit, parse_memory_limit, parse_positive_memory_limit,
    require_positive_memory_limit,
};
pub use namespace::{
    is_graph_selector_function_name, node_element_id, parse_node_element_id, parse_rel_element_id,
    rel_element_id, ElementIdRef, ListedNamespace, Namespace, GRAPH_SELECTOR_FUNCTIONS,
    GRAPH_SELECTOR_FUNCTION_NAMES,
};
pub use output_safety::{escape_unsafe_output, is_unsafe_output_char, quote_message};
pub use path_construct::{
    is_valid_path_construct_arity, path_element_expected_name, path_element_is_node,
    PATH_CONSTRUCT_ARITY,
};
pub use plan_sample::{
    plan_sample_budget_override, resolve_plan_sample_budget, with_plan_sample_budget,
};
pub use planning_poll::{arm_planning_poll, check_planning, planning_pruned, PlanningPollGuard};
pub use point_construct::{point_from_map, Family, Srid};
pub use presence_bits::PresenceBits;
pub use preview::{
    preview_feature_disabled_text, DetectorKind, GateOwner, GateSite, ParseOption, ParsedPreview,
    PreviewFeature, PreviewFeatures, PreviewSource, PreviewSources, PreviewWarning,
    ResolvedPreview, ONTOLOGY_JSON_FILE, ONTOLOGY_YAML_FILE, PREVIEW_ENV_VAR, PREVIEW_FEATURES,
    STORE_CONFIG_FILE,
};
pub use query_threads::{resolve_query_threads, with_query_threads, QUERY_THREADS_ENV};
/// The source span an [`Error::Located`] carries (ADR-0800), and its
/// resolved position (ADR-0824).
pub use relate_model::{HasSpan, Position, SourceSpan, Span};
pub use static_input_types::{
    is_list_argument_function, static_in_list_rejection, static_input_rejection,
    static_input_signature, static_input_signatures, static_list_argument_rejection,
    static_path_element_rejection, static_regex_operand_rejection, static_subscript_fault,
    StaticArgKind, StaticInputSignature, SubscriptExpectation, SubscriptFault, SubscriptIndex,
    SubscriptPosition,
};
pub use temporal::{QueryClockGuard, Temporal, TransactionClock};
pub use token_name::{invalid_token_name_message, is_valid_token_name};
pub use tokens::{ExecutionReceipt, TokenEstimate, TokenOutcome};
pub use traversal::{
    require_traversal_depth, traversal_depth_exceeded_message, MAX_TRAVERSAL_DEPTH,
    MAX_TRAVERSAL_DEPTH_CEILING,
};
pub use typename::{
    bare_type_name, camel_value_name, expected_value_type_detail, property_value_type_name,
    value_type_name,
};
pub use value::{
    bytes_logical_bytes, crosses_bytes, crosses_uuid, logical_bytes_within,
    logical_bytes_within_memo, next_depth, pack_decoded_values, point_component,
    point_to_string_text, shared_payload_key, str_logical_bytes, tagged_str, uuid_hyphenated,
    uuid_parse, value_depth_exceeded, ExpansionMemo, Node, Path, PointValue, PropertyMap,
    Relationship, SharedDepthScope, TaggedStr, Value, ValueMap, VectorCoordKind, MAX_VALUE_DEPTH,
};

pub type NodeId = i64;
pub type RelId = i64;

/// Whether `id` belongs to a **virtual** entity — a graph-type
/// projection synthesized with a negative id and carried by its value alone
/// (it has no store entry). Persisted ids are non-negative
/// ([`validate_persisted_id`]), so the sign is the one virtual-entity test.
pub const fn is_virtual_id(id: i64) -> bool {
    id < 0
}

/// The single acceptance rule for a persisted local node or relationship ID.
///
/// The bound `0..i64::MAX` rejects a negative ID before it can seed a
/// next-write counter and reserves `i64::MAX` as the unsupported sentinel,
/// because installing a row advances the ID allocator. `what` labels the
/// caller's context in the returned storage error. See ADR-0096.
pub fn validate_persisted_id(id: i64, what: &str) -> Result<()> {
    if id < 0 || id == i64::MAX {
        return Err(Error::storage(format!(
            "{what} ID {id} is outside 0..i64::MAX"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_id_predicate_accepts_in_range_and_rejects_zero_nine_six() {
        for id in [0, 1, 42, i64::MAX - 1] {
            validate_persisted_id(id, "node").unwrap();
        }
        for id in [-1, i64::MIN, i64::MAX] {
            let error = validate_persisted_id(id, "node").unwrap_err();
            assert!(matches!(error, Error::Storage(_)), "{error}");
            assert_eq!(
                error.to_string(),
                format!("storage error: node ID {id} is outside 0..i64::MAX")
            );
        }
    }
}
