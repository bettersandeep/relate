//! The canonical known-function registry: every function name the engine
//! accepts on lowered IR, advertised (`KNOWN_FUNCTIONS`, the `SHOW
//! FUNCTIONS` source) or unadvertised (`UNADVERTISED_FUNCTIONS`, e.g. the
//! lowering's internal renames), plus the advertised grammar-form rows
//! (`SYNTAX_FORM_FUNCTIONS`) `SHOW FUNCTIONS` also lists but no plain call
//! reaches. The planner binds against [`is_known_function`], so a callable
//! name `SHOW FUNCTIONS` advertises can no longer be rejected by the binder
//! (and vice versa). Unknown calls are rejected by the planner on the
//! lowered IR (`UnknownFunction`).
//!
//! A registry name can additionally be gated behind an ADR-0371 preview
//! feature ([`PREVIEW_FUNCTIONS`], ADR-0497): it stays in the registry so
//! an admitted call binds, but [`validate_function_admission`] rejects it
//! — as an ordinary unknown function — unless the store enabled its flag,
//! and `SHOW FUNCTIONS` filters its row the same way. The table is empty
//! while every approved name has shipped.

use relate_core::{PreviewFeature, PreviewFeatures};
use relate_error::{EngineError, ErrorKind};
use relate_parser::{Expr, ExprKind, Statement};

use crate::ast::tree::{contains_call_matching, walk_statement_tree, SubqueryDescent};

/// The preview gate's rejection, byte-identical to
/// [`relate_core::Error::unknown_function`]'s pinned 42N48 text: the
/// gate must reject exactly like the binder, so a caller cannot tell the
/// two apart.
fn unknown_function_error(name: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::UnknownFunction,
        relate_error::unknown_function_detail(name),
    )
}

/// Known built-in function names: the advertised callable rows.
///
/// Entries must be lowercase: `is_known_function` lowercases the call name
/// before the lookup, so a mixed-case entry can never match a real call (it
/// would be advertised but always rejected). The user-facing casing is a
/// rendering fact, owned by the executor's registry keys (the display
/// spellings of ADR-0497 §11) — never by this matching table.
pub const KNOWN_FUNCTIONS: &[&str] = &[
    "id",
    "elementid",
    "db.namefromelementid",
    "normalize",
    "labels",
    "type",
    "keys",
    "properties",
    "size",
    "isempty",
    "length",
    "head",
    "tail",
    "last",
    "reverse",
    "range",
    "coalesce",
    "tostring",
    "tostringlist",
    "uuid",
    "uuid.mostsignificantbits",
    "uuid.leastsignificantbits",
    "randomuuid",
    "tointeger",
    "tofloat",
    "toboolean",
    "tolower",
    "toupper",
    "upper",
    "lower",
    "trim",
    "ltrim",
    "rtrim",
    "btrim",
    "replace",
    "substring",
    "split",
    "left",
    "right",
    "abs",
    "ceil",
    "floor",
    "round",
    "sqrt",
    "sign",
    "rand",
    "exists",
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "collect",
    "stdev",
    "stdevp",
    "percentilecont",
    "percentiledisc",
    "collect_list",
    "stdev_samp",
    "stdev_pop",
    // The GQL spellings of the two standard-deviation aggregates.
    "stddev_samp",
    "stddev_pop",
    "percentile_cont",
    "percentile_disc",
    "nodes",
    "relationships",
    "startnode",
    "endnode",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "atan2",
    "log",
    "log10",
    "exp",
    "cot",
    "cosh",
    "coth",
    "sinh",
    "tanh",
    "haversin",
    "isnan",
    "timestamp",
    "degrees",
    "radians",
    "date",
    "datetime",
    "localdatetime",
    "localtime",
    "time",
    "duration",
    "format",
    "point",
    "point.distance",
    "vector",
    "vector_dimension_count",
    "vector.similarity.cosine",
    "vector.similarity.euclidean",
    "vector_distance",
    "vector_norm",
    "tofloatlist",
    "tobooleanlist",
    "tointegerlist",
    "point.withinbbox",
    "datetime.fromepoch",
    "datetime.fromepochmillis",
    "date.truncate",
    "datetime.truncate",
    "localdatetime.truncate",
    "localtime.truncate",
    "time.truncate",
    "duration.between",
    "duration.inmonths",
    "duration.indays",
    "duration.inseconds",
    "pi",
    "e",
    "tobooleanornull",
    "tofloatornull",
    "tointegerornull",
    "tostringornull",
    "char_length",
    "character_length",
    "nullif",
    "valuetype",
    "linenumber",
    "file",
    "string.join",
    "string.regexreplace",
    "string.indexof",
    // GQL function aliases
    "ceiling",
    "ln",
    "local_time",
    "local_datetime",
    "zoned_time",
    "zoned_datetime",
    "duration_between",
    "path_length",
    // GQL collection functions
    "coll.flatten",
    "coll.sort",
    "coll.indexof",
    "coll.insert",
    "coll.remove",
    "coll.max",
    "coll.min",
    "coll.distinct",
    // The reference release 2026.11 ships these names: default surface.
    "coll.zip",
    "coll.hasanyof",
    "coll.hasallof",
    "coll.hasnoneof",
    // GQL compliance functions
    "cardinality",
    "property_exists",
];

/// Function names the binder accepts on lowered IR but which are *not* part
/// of the user-facing registry (`KNOWN_FUNCTIONS`, the `SHOW FUNCTIONS`
/// source): the binder accepts each one, while `SHOW FUNCTIONS` never lists
/// it. Admission rule: a name belongs here when it is either a form the
/// engine itself produces (the lowered internals) or an engine-only
/// user-writable function outside the Cypher-25 corpus (`bar`, ADR-0542).
/// Members:
///
/// - `graph.byname` -- valid only as a `USE` graph selector; it is listed
///   by `SHOW FUNCTIONS` through the executor's catalog-only entries, not
///   through `KNOWN_FUNCTIONS`.
/// - the `graph.*` composite-only selector calls (`graph.names`,
///   `graph.byElementId`, `graph.propertiesByName`) -- known via
///   relate-core's `GRAPH_SELECTOR_FUNCTIONS` (the planner's per-name rule
///   answers them with the composite-only refusal, not UnknownFunction),
///   never listed; the one table is read, not re-spelled.
/// - `string.interp` -- the interpolated string literal's lowered
///   form (`s'...{expr}...'`); users write the literal, never the call.
/// - `trim_spec` -- the comma spelling of the GQL trim special form
///   `trim(trimSpecification [, trimCharacterString], input)`; users write
///   `trim`/`ltrim`/`rtrim`/`btrim` (or the `... FROM ...` spelling), never
///   this internal name.
/// - `trim_leading`/`trim_trailing` -- the `trim(LEADING ...)` /
///   `trim(TRAILING ...)` lowering's target names (ADR-0497): the parser
///   compiles the special form to them, and the catalogue spellings users
///   write are `ltrim`/`rtrim`. Because the parser produces the same call
///   node either way, moving the spellings here is what removes their
///   `SHOW FUNCTIONS` rows while the lowering's own form keeps binding.
/// - `bar` -- the engine-only text bar `bar(value, min, max, width)`
///   (ADR-0542's admission class): user-writable and callable in every
///   build, but not in the Cypher-25 corpus, so never a `SHOW FUNCTIONS`
///   row.
pub(crate) const UNADVERTISED_FUNCTIONS: &[&str] = &[
    "bar",
    "graph.byname",
    "string.interp",
    "trim_spec",
    "trim_leading",
    "trim_trailing",
];

/// Advertised catalogue rows whose only call shape is their own grammar
/// form — the list-predicate quantifiers (`any(x IN list WHERE p)`),
/// `reduce`, `allReduce` (ADR-0497's add: its form parses to its own
/// AST node) and the shortest-path pair. `SHOW FUNCTIONS` lists them beside
/// [`KNOWN_FUNCTIONS`], but they are not callable names: a plain call
/// spelling (`any(1)`, which the parser leaves a function call when no
/// `x IN` follows) names no function, so the binder refuses it as unknown.
/// Each name sits in exactly one of the two tables.
pub const SYNTAX_FORM_FUNCTIONS: &[&str] = &[
    "all",
    "allreduce",
    "allshortestpaths",
    "any",
    "none",
    "reduce",
    "shortestpath",
    "single",
];

/// Every function-name gate enabled, derived from [`PREVIEW_FUNCTIONS`]
/// itself: the one fixture the admission, listing and registry-coverage
/// tests start from, so a newly gated name is added in one place.
pub fn every_name_gate() -> PreviewFeatures {
    PREVIEW_FUNCTIONS
        .iter()
        .fold(PreviewFeatures::none(), |set, gated| {
            set.with_feature(gated.feature)
        })
}

/// The preview-gated function names, lowercase as the registry spells them
/// (ADR-0497 §4): the one list every consumer derives from the table, so a
/// gated entry is added or dropped in one place. `SHOW FUNCTIONS` renders
/// the display spellings (`coll.hasAnyOf`), so a comparison against
/// catalogue rows must be case-insensitive.
pub fn gated_function_names() -> impl Iterator<Item = &'static str> {
    PREVIEW_FUNCTIONS.iter().map(|gated| gated.name)
}

/// One preview-gated function name (ADR-0497 §4): the feature that admits
/// it. A gated name is catalogue surface exactly while its feature is
/// enabled.
struct PreviewFunction {
    feature: PreviewFeature,
    name: &'static str,
}

/// The preview-gated function names (ADR-0497 §4): each is admitted only
/// while its feature is enabled. The one name -> feature owner — admission
/// ([`validate_function_admission`]) and listing
/// ([`function_passes_name_gate`]) both read it, so a name cannot be
/// rejected while advertised or admitted
/// while unlisted. A row lasts while its function is preview-only: it is
/// deleted when the function ships in a reference release (the registry row
/// then becomes default surface). The table is intentionally empty now,
/// every approved name having shipped, and the machinery around it is kept
/// for future preview-gated functions.
const PREVIEW_FUNCTIONS: &[PreviewFunction] = &[];

/// The gated name's row, if `name` is preview-gated (case-insensitive, like
/// every function-call match; the unadvertised lowering internals are never
/// gated).
fn gated_function(name: &str) -> Option<&'static PreviewFunction> {
    PREVIEW_FUNCTIONS
        .iter()
        .find(|gated| gated.name.eq_ignore_ascii_case(name))
}

/// Whether `name` passes the preview-name gate under `preview` (ADR-0497
/// §4): every name that is not preview-gated does; a gated name does only
/// while its feature is enabled. This is the listing side of the same table
/// the admission gate reads. It says nothing about whether the name exists —
/// a caller deciding catalogue membership asks `KNOWN_FUNCTIONS` (see the
/// executor's `advertised_function_names`).
pub fn function_passes_name_gate(name: &str, preview: PreviewFeatures) -> bool {
    match gated_function(name) {
        Some(gated) => preview.enabled(gated.feature),
        None => true,
    }
}

/// Whether `expr`'s subtree calls a preview-gated name `preview` leaves
/// closed — the one deferral the static type rules take ahead of their
/// own verdicts, so the admission gate's `UnknownFunction` answers first
/// (subqueries stay opaque: their bodies are the gate's own walk).
pub(crate) fn contains_closed_gated_call(expr: &Expr, preview: PreviewFeatures) -> bool {
    contains_call_matching(
        expr,
        |name| !function_passes_name_gate(name, preview),
        SubqueryDescent::Opaque,
    )
}

/// The function-name admission gate (ADR-0497 §4): every call in the
/// statement tree whose name is preview-gated is rejected with the ordinary
/// [`UnknownFunction`](ErrorKind::UnknownFunction) rejection unless `preview`
/// enables its feature. The statement's parsed spellings are what the gate
/// reads, so the lowering's name rewrites (`stdev_samp` ->
/// `stDev`, `trim(LEADING ...)` -> `trim_leading`) cannot smuggle a gated
/// name past it; the aggregate alias table therefore needs no gate of its
/// own.
///
/// A call whose name is no registered function at all
/// ([`is_known_function`]) is rejected the same way, at the call's span:
/// the planner's binder keeps the same check as a backstop, but its IR
/// carries no span, so this is the layer that can locate the error
/// (ADR-0800).
///
/// The disabled form is deliberately not [`preview_feature_disabled_text`]'s
/// authored "set RELATE_PREVIEW" error: a name that must not exist
/// cannot be named in an error without advertising it, and 42N48 is what a
/// reference server answers for an unregistered name (ADR-0497 §4).
pub(crate) fn validate_function_admission(
    stmt: &Statement,
    preview: PreviewFeatures,
) -> Result<(), EngineError> {
    walk_statement_tree(
        stmt,
        &mut |_| Ok(()),
        &mut |_| Ok(()),
        &mut |expr| match &expr.kind {
            ExprKind::FunctionCall(call) => {
                let rejected = call
                    .name
                    .with_str(|n| !function_passes_name_gate(n, preview) || !is_known_function(n));
                if rejected {
                    Err(call
                        .name
                        .with_str(unknown_function_error)
                        .located(expr.span))
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        },
    )
}

/// True when `name` (any casing) is a function the engine accepts: every
/// advertised built-in (`KNOWN_FUNCTIONS`, which includes the aggregate
/// names and their GQL aliases) plus the unadvertised lowered-internal
/// names (`UNADVERTISED_FUNCTIONS`). The advertised grammar-form rows
/// (`SYNTAX_FORM_FUNCTIONS`) are not callable names, so they are not here. This is the single known-function
/// registry the planner binds against, so `SHOW FUNCTIONS` can no longer
/// advertise a name the binder rejects.
///
/// Preview-gated names stay in the registry so an admitted call binds; the
/// admission gate ([`validate_function_admission`]) is what hides them while
/// their feature is off, and it runs before the binder.
pub fn is_known_function(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    KNOWN_FUNCTIONS.contains(&lower.as_str())
        || UNADVERTISED_FUNCTIONS.contains(&lower.as_str())
        // The composite-only selectors' names: one predicate, relate-core's.
        || relate_core::is_graph_selector_function_name(&lower)
        // The clock-access spellings are vocabulary, not separate builtins:
        // their one source of truth is the temporal clock module.
        || relate_core::temporal::clock_access(&lower).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ADR-0497 disposition in one table: the names that stop being
    /// callable (`removed`) versus the spellings that move to the lowering's
    /// unadvertised set (`renamed_internal`) — pinned literally, so a
    /// registry edit that put one back fails here.
    /// The engine-only admission class (ADR-0542): binder-known, never
    /// advertised.
    #[test]
    fn engine_only_names_bind_but_are_not_advertised() {
        assert!(is_known_function("bar"));
        assert!(!KNOWN_FUNCTIONS.contains(&"bar"));
        assert!(UNADVERTISED_FUNCTIONS.contains(&"bar"));
    }

    #[test]
    fn the_removed_and_internalised_names_leave_the_registry() {
        for removed in [
            "apoc.coll.sort",
            "distance",
            "rels",
            "typename",
            "vector.add",
            "vector.subtract",
            "vector.cosinesimilarity",
            "vector.dimensions",
            "vector.normalize",
            "vector.manhattan",
            "vector.euclideandistance",
            "vector.dotproduct",
            "point.withindistance",
            "linestring",
            "polygon",
            "spatial.contains",
            "spatial.within",
            "spatial.intersects",
            "spatial.overlaps",
            "spatial.crosses",
            "spatial.touches",
            "spatial.area",
            "spatial.length",
            "spatial.centroid",
            "spatial.towkt",
            "spatial.fromwkt",
            "spatial.togeojson",
            "spatial.fromgeojson",
        ] {
            assert!(
                !is_known_function(removed),
                "{removed} must be an unknown function"
            );
            assert!(
                !KNOWN_FUNCTIONS.contains(&removed),
                "{removed} is advertised"
            );
        }
        // The trim special forms' internal targets: binder-known (the
        // parser lowers `trim(LEADING ...)` to them) but never advertised.
        for internal in ["trim_leading", "trim_trailing"] {
            assert!(is_known_function(internal), "{internal} must keep binding");
            assert!(
                !KNOWN_FUNCTIONS.contains(&internal),
                "{internal} must not be advertised"
            );
            assert!(UNADVERTISED_FUNCTIONS.contains(&internal));
        }
        // The canonical spellings the renames target are untouched.
        for canonical in [
            "ltrim",
            "rtrim",
            "relationships",
            "valuetype",
            "vector_dimension_count",
            "vector_norm",
            "vector.similarity.cosine",
            "vector_distance",
            "point.distance",
        ] {
            assert!(KNOWN_FUNCTIONS.contains(&canonical), "{canonical} lost");
        }
        // The two additions: `toBooleanList` is a callable row,
        // `allReduce` an advertised grammar form.
        assert!(KNOWN_FUNCTIONS.contains(&"tobooleanlist"));
        assert!(is_known_function("tobooleanlist"));
        assert!(SYNTAX_FORM_FUNCTIONS.contains(&"allreduce"));
    }

    /// The grammar-form rows never bind as a plain call, in any casing,
    /// and no name sits in both tables.
    #[test]
    fn grammar_form_rows_are_not_callable_names() {
        for name in SYNTAX_FORM_FUNCTIONS {
            assert!(!KNOWN_FUNCTIONS.contains(name), "{name} is in both tables");
            assert!(!is_known_function(name), "{name} binds as a plain call");
            assert!(!is_known_function(&name.to_ascii_uppercase()), "{name}");
        }
    }

    /// The collection functions the reference release 2026.11 ships are
    /// default surface: registry names, owned by no preview feature, listed
    /// under any preview set. The name-gate table is empty while every
    /// approved name has shipped, so no name is withheld.
    #[test]
    fn the_shipped_collection_functions_are_default_surface() {
        assert!(PREVIEW_FUNCTIONS.is_empty());
        assert_eq!(gated_function_names().count(), 0);
        for name in [
            "coll.zip",
            "coll.hasanyof",
            "coll.hasallof",
            "coll.hasnoneof",
        ] {
            assert!(KNOWN_FUNCTIONS.contains(&name), "{name}");
            assert!(is_known_function(name), "{name}");
            assert!(gated_function(name).is_none(), "{name}");
            assert!(
                function_passes_name_gate(name, PreviewFeatures::none()),
                "{name} must be listed with no opt-in"
            );
        }
        assert!(gated_function("stdev_samp").is_none());
        assert!(gated_function("stddev_samp").is_none());
        assert!(gated_function("stddev_pop").is_none());
        assert!(gated_function("db.labels").is_none());
    }

    /// The admission gate admits every call while the table is empty — at
    /// every nesting depth — so the shipped collection functions and the
    /// GQL standard-deviation spellings bind with no opt-in.
    #[test]
    fn the_admission_gate_admits_every_call_while_the_table_is_empty() {
        for query in [
            "RETURN coll.zip([1], [2])",
            "RETURN coll.hasAnyOf([1], [1])",
            "RETURN coll.hasAllOf([1], [1])",
            "RETURN coll.hasNoneOf([1], [2])",
            "CALL { RETURN coll.zip([1], [2]) AS z } RETURN z",
            "RETURN EXISTS { RETURN coll.zip([1], [2]) AS z } AS e",
            "RETURN coll.sort([2, 1])",
            "RETURN stddev_samp(1.0)",
            "RETURN stddev_pop(1.0)",
            "RETURN EXISTS { RETURN stddev_samp(1.0) AS s } AS e",
        ] {
            let stmt = relate_parser::parse(query).expect("the statement parses");
            assert!(
                validate_function_admission(&stmt, PreviewFeatures::none()).is_ok(),
                "{query} must be admitted with no opt-in"
            );
        }
    }

    // `is_known_function` lowercases the call name before `.contains()`,
    // so any KNOWN_FUNCTIONS entry that is not already lowercase can never
    // match a real call -- it would be an advertised-but-always-rejected
    // name (exactly the `vector.cosineSimilarity` regression that shipped a
    // capital `S`). This invariant test forbids that whole class of bug.
    #[test]
    fn every_known_function_entry_is_lowercase() {
        let offenders: Vec<&&str> = KNOWN_FUNCTIONS
            .iter()
            .filter(|name| **name != name.to_lowercase())
            .collect();
        assert!(
            offenders.is_empty(),
            "KNOWN_FUNCTIONS entries must be lowercase (the validator lowercases \
             the call name before lookup); unreachable entries: {offenders:?}"
        );
    }

    /// An unregistered function name is rejected at the call's span with the
    /// pinned text and class, in a nested subquery as well as at the top.
    #[test]
    fn an_unregistered_function_is_rejected_at_its_call() {
        for (query, start) in [
            ("RETURN nonexistentFn(1)", 7),
            ("RETURN 1 AS a, nonexistentfn(2) AS b", 15),
            ("CALL { RETURN nonexistentFn(1) AS z } RETURN z", 14),
        ] {
            let stmt = relate_parser::parse(query).expect("the statement parses");
            let error =
                validate_function_admission(&stmt, PreviewFeatures::none()).expect_err(query);
            assert_eq!(error.kind(), ErrorKind::UnknownFunction, "{query}");
            assert_eq!(
                error.to_string(),
                format!(
                    "UnknownFunction: unknown function {}()",
                    query[start..].split('(').next().unwrap()
                ),
                "{query}"
            );
            assert_eq!(
                error.span().map(|s| s.start()),
                Some(start as u32),
                "{query}"
            );
        }
    }
}
