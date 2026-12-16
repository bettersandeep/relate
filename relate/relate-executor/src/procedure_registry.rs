//! Canonical built-in procedure signature registry: the single table of
//! argument/return-column names and types for every procedure the engine
//! executes or lists.
//!
//! Five consumers share this table so they cannot drift apart (e.g. the
//! vector `query` argument typed `ANY` in one place and `LIST<FLOAT>` in
//! another):
//!
//! - `exec::procedure_rows::builtin_procedure_rows` — the executor's `CALL`
//!   dispatch (arg names/types, yield columns, arity, and the rows);
//! - `relate::Database`'s compile-time `validate_calls` (same shapes);
//! - `relate`'s namespace write classification (`writes`, ADR-0116 §4);
//! - `show_catalog::procedure_catalog_rows` — the `SHOW PROCEDURES` catalog
//!   (CIP-84/CIP-113/CIP-157 display, which additionally reads the
//!   description/mode/deprecation fields);
//! - `procedure_gate::procedure_preview_feature` — the preview-feature
//!   mapping of the `db.ontology.*` family (ADR-0378).

use crate::catalog_meta::{DeprecatedBy, ProcArgMeta};

/// Which row producer a row-declaring executable signature carries: the
/// registry owns the fact, so a signature that declares return columns but
/// names no producer cannot be written without the table saying so, and the
/// producer table cannot drift into a second name-keyed list.
///
/// The variants are listed in the same order as their arms in the `produce`
/// dispatch (`exec::procedure_rows`); keeping the two in step is a
/// readability convention, not an enforced invariant.
///
/// Crate-internal: no reader outside this crate names a producer, matching
/// `args`/`returns`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RowProducer {
    ApocAlgoDijkstra,
    ApocAlgoKShortestPaths,
    TxGetMetaData,
    /// A void signature's producer: runs per bound row for its effect.
    TxSetMetaData,
    DbmsComponents,
    DbPing,
    DbCheckpoint,
    DbAwaitIndex,
    DbLabels,
    DbRelationshipTypes,
    DbPropertyKeys,
    DbInfo,
    DbmsInfo,
    DbmsShowCurrentUser,
    DbmsConfig,
    DbmsLicenseAgreementDetails,
    DbmsListCapabilities,
    FulltextAnalyzers,
    DbStatsRetrieve,
    SchemaNodeTypeProperties,
    SchemaRelTypeProperties,
    SchemaVisualization,
    ApocMetaSchema,
}

/// Static signature and catalog metadata of a built-in procedure.
pub struct ProcSignature {
    pub name: &'static str,
    pub description: &'static str,
    pub mode: &'static str,
    pub works_on_system: bool,
    pub admin: bool,
    /// Formal parameters. Required parameters come first; a parameter with
    /// a `default` may be omitted by the caller (CIP-113's
    /// `name = default :: type` rendering). Crate-internal (the parameter
    /// type is); a cross-crate caller reads [`Self::parameters`].
    pub(crate) args: &'static [ProcArgMeta],
    /// Return columns (`YIELD` names/types). Crate-internal; a cross-crate
    /// caller reads [`Self::return_columns`].
    pub(crate) returns: &'static [ProcArgMeta],
    /// The replacement when the procedure is deprecated (CIP-157's
    /// `deprecatedBy`); `None` means not deprecated. One fact, so a bool and
    /// its replacement cannot disagree.
    pub deprecated_by: Option<DeprecatedBy>,
    /// True when `CALL` can actually execute it (as opposed to a
    /// catalog-only entry pinned by CIP-84/CIP-113/CIP-157 scenarios that no
    /// scenario calls).
    pub executable: bool,
    /// True when `SHOW PROCEDURES` lists it.
    pub listed: bool,
    /// The row producer a row-declaring executable signature carries; `None`
    /// for a void signature, a catalog-only entry, a diverted procedure
    /// (whose `CALL` path is a dedicated executor — see `divert_call`) and
    /// a compat callable (ADR-0699: the query front-end rewrites its `CALL`
    /// into a Cypher body before lowering — `relate_front`'s
    /// `compat_callables` table owns the membership, and the dispatch
    /// declines it by name). One fact with the return columns: a
    /// row-declaring signature answers through exactly one of the three —
    /// a producer arm here, a diverted call path, or the front-end
    /// rewrite that lowers it away before the executor ever sees it.
    /// A void signature carries a producer only for the call's own contract
    /// errors (`db.awaitIndex` refuses an unknown index name); its rows are
    /// empty by construction.
    pub(crate) rows: Option<RowProducer>,
    /// True when a `CALL` mutates the graph or catalog (ADR-0116 §4) — the
    /// write classification `relate`'s namespace rules read, so there is
    /// one table (`mode` does not encode this: DBMS-mode entries such as
    /// `dbms.components` and `tx.setMetaData` are not graph/catalog writes).
    pub writes: bool,
    /// True when a `CALL` writes the store's files without touching the
    /// graph or catalog (`db.checkpoint`, ADR-0839). Kept apart from
    /// [`Self::writes`] so the statement's graph-effect fact (the zero-effect
    /// note, ADR-0402) never counts it: the call reads as a write to the
    /// query type and the READ access mode, and as no graph write attempt.
    pub writes_files: bool,
    /// True when the procedure's commit is a store-level commit of its own
    /// (ADR-0120 §3) — the `db.ontology.set` / `db.ontology.drop` store ops,
    /// which push a store-level redo and require the implicit-only /
    /// no-mixed-writes gates; the in-overlay `db.ontology.apply` write is
    /// not one. The store-op classification reads this table the same way
    /// the write classification reads `writes`.
    pub store_level: bool,
}

impl ProcSignature {
    /// The common entry: a listed, executable read procedure with no
    /// description, catalog flags or deprecation. The builders below name
    /// only what a row changes from it, so the table states each entry's
    /// deviations instead of restating ten fields per row.
    pub(crate) const fn read(name: &'static str) -> Self {
        Self {
            name,
            description: "",
            mode: "READ",
            works_on_system: false,
            admin: false,
            args: &[],
            returns: &[],
            deprecated_by: None,
            executable: true,
            listed: true,
            writes: false,
            writes_files: false,
            store_level: false,
            rows: None,
        }
    }

    /// A listed procedure whose mode is `"DBMS"`. The system-database
    /// capability is a separate fact — the corpus lists `tx.setMetaData` as
    /// DBMS-mode but not system-database-capable (ADR-0497 §6) — so each
    /// entry states [`Self::works_on_system`] itself.
    pub(crate) const fn dbms(name: &'static str) -> Self {
        let mut sig = Self::read(name);
        sig.mode = "DBMS";
        sig
    }

    /// A listed procedure whose mode is `"WRITE"`. The `writes` flag is a
    /// separate fact: a catalog-only entry carries the mode without being
    /// callable, so it can mutate nothing.
    pub(crate) const fn write(name: &'static str) -> Self {
        let mut sig = Self::read(name);
        sig.mode = "WRITE";
        sig
    }

    /// A listed procedure whose mode is `"SCHEMA"`. The [`Self::writes`]
    /// flag is a separate fact, as on [`Self::write`]: a schema-mode
    /// procedure that mutates the store still routes its statements to the
    /// write path through `writes`, while the mode itself is only the
    /// catalog rendering.
    pub(crate) const fn schema(name: &'static str) -> Self {
        let mut sig = Self::read(name);
        sig.mode = "SCHEMA";
        sig
    }

    /// The row producer this signature's rows come from.
    pub(crate) const fn rows(mut self, rows: RowProducer) -> Self {
        self.rows = Some(rows);
        self
    }

    /// The procedure works on the system database.
    pub(crate) const fn works_on_system(mut self) -> Self {
        self.works_on_system = true;
        self
    }

    /// A description for the catalog row.
    pub(crate) const fn described(mut self, description: &'static str) -> Self {
        self.description = description;
        self
    }

    /// The procedure requires admin privileges.
    pub(crate) const fn admin(mut self) -> Self {
        self.admin = true;
        self
    }

    /// A `CALL` mutates the graph or catalog (ADR-0116 §4).
    pub(crate) const fn writes(mut self) -> Self {
        self.writes = true;
        self
    }

    /// A `CALL` writes the store's files, not the graph (ADR-0839).
    pub(crate) const fn writes_files(mut self) -> Self {
        self.writes_files = true;
        self
    }

    /// The procedure's commit is a store-level commit of its own (ADR-0120 §3).
    pub(crate) const fn store_level(mut self) -> Self {
        self.store_level = true;
        self
    }

    /// The procedure's formal parameters.
    pub(crate) const fn args(mut self, args: &'static [ProcArgMeta]) -> Self {
        self.args = args;
        self
    }

    /// The procedure's return columns.
    pub(crate) const fn returns(mut self, returns: &'static [ProcArgMeta]) -> Self {
        self.returns = returns;
        self
    }

    /// The replacement when the procedure is deprecated (CIP-157).
    pub(crate) const fn deprecated_by(mut self, by: DeprecatedBy) -> Self {
        self.deprecated_by = Some(by);
        self
    }

    /// Whether `CALL` can actually execute it.
    pub(crate) const fn executable(mut self, executable: bool) -> Self {
        self.executable = executable;
        self
    }

    /// Whether `SHOW PROCEDURES` lists it.
    pub(crate) const fn listed(mut self, listed: bool) -> Self {
        self.listed = listed;
        self
    }
}

impl ProcSignature {
    /// Number of leading parameters without a default — the minimum arity a
    /// `CALL` may pass. (`args` lists required parameters first.)
    pub fn required_args(&self) -> usize {
        self.args.iter().take_while(|a| a.default.is_none()).count()
    }

    /// The formal parameters as `(name, declared type)` pairs, required
    /// parameters first — a caller outside this crate's view of `args`
    /// (`ProcArgMeta` is crate-internal). The compile-time `CALL`
    /// validation reads this.
    pub fn parameters(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        self.args.iter().map(|arg| (arg.name, arg.type_str))
    }

    /// The `YIELD` column names, in signature order — a caller outside this
    /// crate's view of `returns`.
    pub fn return_columns(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.returns.iter().map(|ret| ret.name)
    }

    /// Whether the procedure produces no rows — a unit procedure such as
    /// `tx.setMetaData`, `db.createLabel` or `db.awaitIndexes` declares no
    /// return columns. The one void fact: the clause engine's terminal-call
    /// check and the row-producer dispatch both read it instead of each
    /// re-deriving it from `returns`.
    pub(crate) fn is_void(&self) -> bool {
        self.returns.is_empty()
    }
}

mod proc_type;
mod signatures;

pub use proc_type::{kind_matches_proc_type, proc_argument_type_detail};
pub(crate) use proc_type::{matches_normalized_type, normalize_proc_type};
pub use signatures::BUILTIN_PROCEDURE_SIGNATURES;

/// Looks up a built-in procedure signature by name, case-sensitively.
/// Casing sensitivity: built-in *function* names are
/// case-insensitive, but built-in *procedure* names are case-sensitive --
/// `CALL DB.LABELS()` is an UnknownProcedure error, only the exact declared
/// casing (`CALL db.labels()`) resolves. The validator must agree.
pub fn builtin_procedure_signature(name: &str) -> Option<&'static ProcSignature> {
    BUILTIN_PROCEDURE_SIGNATURES
        .iter()
        .find(|sig| sig.name == name)
}

/// Whether the procedure behind `name` declares no return columns — the one
/// void-procedure fact, so the `CALL` contract validator and the
/// redundant-`OPTIONAL` notification detector cannot drift.
///
/// `registered` is the caller's own lookup of a user-registered procedure,
/// which shadows the built-in: it answers from its `yield_names`, the
/// built-in from the one signature table. A name that is neither is not a
/// procedure, and is not void.
pub fn is_void_procedure(registered: Option<&crate::graph::Procedure>, name: &str) -> bool {
    if let Some(procedure) = registered {
        return procedure.yield_names.is_empty();
    }
    builtin_procedure_signature(name).is_some_and(ProcSignature::is_void)
}

/// Whether `name` names one of the `db.ontology.*` procedures (ADR-0121 as
/// amended by ADR-0227). Derived from the one table so the facade's
/// compile-time gates (no-mixed-writes, transaction-mixing, target
/// namespace) and the executor's `CALL` dispatch cannot drift apart.
pub fn is_ontology_procedure(name: &str) -> bool {
    builtin_procedure_signature(name)
        .is_some_and(|signature| signature.name.starts_with("db.ontology."))
}

/// Whether `name` names a `db.ontology.*` write procedure (`set`, `drop`,
/// `apply` — ADR-0121 as amended by ADR-0227): registered with the
/// prefix AND flagged `writes`, both read from the one table.
pub fn is_ontology_write_procedure(name: &str) -> bool {
    builtin_procedure_signature(name)
        .is_some_and(|signature| signature.writes && signature.name.starts_with("db.ontology."))
}

/// The one name of the checkpoint procedure (ADR-0557). The executor only
/// answers its rows; the checkpoint itself is the facade's store-level act
/// (`relate::Database::checkpoint`), run before the statement executes, so
/// the facade's gate and dispatch and this registry row key on one name.
pub const CHECKPOINT_PROCEDURE: &str = "db.checkpoint";

/// Whether `name` names a store-level ontology op (`db.ontology.set` /
/// `db.ontology.drop`, ADR-0120 §3) as opposed to the in-overlay `apply`
/// write or the `get` read. Derived from the one table the way
/// [`is_ontology_write_procedure`] is: the procedure's signature is flagged
/// [`ProcSignature::store_level`].
pub fn is_ontology_store_op(name: &str) -> bool {
    builtin_procedure_signature(name).is_some_and(|signature| signature.store_level)
}

/// Whether `CALL name` **could** write — the namespace gate's question: a
/// store-registered procedure or a built-in flagged `writes` or
/// `writes_files` (the store's files, `db.checkpoint`, ADR-0839) in the
/// canonical signature registry (ADR-0116 §4). The gate must never admit a
/// callable to a read view, so registration alone counts.
///
/// Its consumer is the facade's namespace write gate (`relate::gate`,
/// which injects this as the `is_write_procedure` closure the planner's
/// `is_write` and `plan` take — the planner cannot depend on this registry).
/// The ADR-0402 effect asks the narrower question, `call_writes_store`,
/// which counts `writes` only: a files write is no graph write attempt.
pub fn call_is_write(graph: &crate::graph::Graph, name: &str) -> bool {
    graph.has_procedure(name)
        || builtin_procedure_signature(name)
            .is_some_and(|signature| signature.writes || signature.writes_files)
}

/// Whether `CALL name` writes the store — the ADR-0402 effect question. Only
/// a writes-flagged built-in does; a store-registered procedure
/// ([`crate::graph::Procedure`]) is a static row table and cannot mutate the
/// store, so calling it is no write attempt. [`mutates_store`] applies it
/// clause by clause, so [`plan_mutates_store`] is the one exported form.
pub(crate) fn call_writes_store(name: &str) -> bool {
    builtin_procedure_signature(name).is_some_and(|signature| signature.writes)
}

/// The replacement when `name` resolves to a deprecated built-in procedure,
/// `None` otherwise; the procedure-side twin of
/// [`crate::function_registry::builtin_function_deprecation`] and the one
/// lookup the query-notification detector reads. The registry's
/// `deprecated_by` field is the whole deprecation fact — `None` means not
/// deprecated — so the lookup is a field read, never a bridge between two
/// flags.
pub fn builtin_procedure_deprecation(name: &str) -> Option<DeprecatedBy> {
    builtin_procedure_signature(name)?.deprecated_by
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lookup reads the one registry: a deprecated entry yields its
    /// replacement (display text and syntactic form), a current entry and an
    /// unknown name yield `None`.
    #[test]
    fn procedure_deprecation_lookup_reads_the_registry() {
        assert_eq!(
            builtin_procedure_deprecation("db.index.vector.queryNodes"),
            Some(DeprecatedBy::clause("SEARCH"))
        );
        assert_eq!(builtin_procedure_deprecation("db.labels"), None);
        assert_eq!(builtin_procedure_deprecation("no.such.procedure"), None);
    }

    #[test]
    fn every_listed_procedure_has_a_signature() {
        // The catalog placeholder path is gone: every `SHOW PROCEDURES`
        // entry renders from this one table.
        let listed = BUILTIN_PROCEDURE_SIGNATURES
            .iter()
            .filter(|s| s.listed)
            .count();
        assert!(listed >= 27, "expected the full listed set, got {listed}");
    }

    #[test]
    fn vector_query_argument_is_list_of_float() {
        for name in [
            "db.index.vector.queryNodes",
            "db.index.vector.queryRelationships",
        ] {
            let sig = builtin_procedure_signature(name).unwrap();
            assert!(sig.executable);
            assert_eq!(sig.args[2].name, "query");
            assert_eq!(sig.args[2].type_str, "LIST<FLOAT>");
        }
    }

    /// The description marker every compat-callables signature row and
    /// front-table entry carries — the shared text the drift guard pins
    /// both ways: table entries must have matching rows (the forward
    /// walk), and a row carrying the marker without a table entry is an
    /// engine-side compat row the front no longer rewrites.
    const COMPAT_MARKER: &str = "Compatibility (ADR-0699)";

    /// ADR-0699 drift guard, both directions: every compat-callables
    /// table entry (`relate_front::compat_callables`) carries a matching
    /// signature row here — executable, listed, no shadowing producer,
    /// same parameters (names, types, default values), same yield
    /// columns, same description — and every row carrying the
    /// compatibility marker belongs to a table entry. Engine
    /// classification (`writes`, `executable`, `listed`) lives in this
    /// table alone; membership and bodies in the front table — this test
    /// is the pin between them.
    #[test]
    fn compat_rows_match_the_front_callables_table() {
        for entry in relate_front::compat_callables::COMPAT_CALLABLES {
            // Procedure-kind entries pin against this table's rows;
            // Function-kind entries (independent namespaces, ADR-0382)
            // pin the inverse — no procedure row may carry their name
            // until a function-signature home exists for them.
            if entry.kind == relate_parser::LocalCallableKind::Function {
                assert!(
                    builtin_procedure_signature(entry.name).is_none(),
                    "compat callable {} is Function-kind but has a procedure signature row; \
                     it needs a function-signature home, not this table's",
                    entry.name
                );
                continue;
            }
            let signature = builtin_procedure_signature(entry.name)
                .unwrap_or_else(|| panic!("compat callable {} has no signature row", entry.name));
            assert!(signature.executable, "{}", entry.name);
            assert!(signature.listed, "{}", entry.name);
            assert!(signature.rows.is_none(), "{}", entry.name);
            // The full per-position parameter shape — name, type, and the
            // default's VALUE — compared on both sides, so neither table
            // can drift a parameter (or a default's text) without the
            // other failing here.
            let expected: Vec<(&str, &str, Option<&str>)> = entry
                .params
                .iter()
                .map(|param| (param.name, param.ty, param.default))
                .collect();
            let declared: Vec<(&str, &str, Option<&str>)> = signature
                .args
                .iter()
                .map(|arg| (arg.name, arg.type_str, arg.default))
                .collect();
            assert_eq!(declared, expected, "{}", entry.name);
            let returns: Vec<&str> = signature.return_columns().collect();
            assert_eq!(returns, entry.returns, "{}", entry.name);
            assert_eq!(signature.description, entry.description, "{}", entry.name);
        }
        // The converse: an engine row carrying the compatibility marker
        // whose name the front table no longer rewrites is an orphaned
        // compat row — executable, listed, advertising a Cypher body
        // nothing performs.
        for signature in BUILTIN_PROCEDURE_SIGNATURES {
            if signature.description.contains(COMPAT_MARKER) {
                assert!(
                    relate_front::compat_callables::is_compat_callable(signature.name),
                    "{} carries the compatibility marker but is not a compat-callables \
                     table entry",
                    signature.name
                );
            }
        }
    }

    #[test]
    fn lookup_is_case_sensitive() {
        // CIP-230: built-in procedure names are case-sensitive (unlike
        // function names) -- only the exact declared casing resolves, so
        // `CALL DB.LABELS()`/`CALL Db.Labels()` are UnknownProcedure errors.
        assert!(builtin_procedure_signature("db.labels").is_some());
        assert!(builtin_procedure_signature("DB.LABELS").is_none());
        assert!(builtin_procedure_signature("Db.Labels").is_none());
        assert!(builtin_procedure_signature("no.such.procedure").is_none());
    }

    #[test]
    fn required_args_stop_at_first_defaulted_parameter() {
        let await_indexes = builtin_procedure_signature("db.awaitIndexes").unwrap();
        assert_eq!(await_indexes.args.len(), 1);
        assert_eq!(await_indexes.required_args(), 0);
        let labels = builtin_procedure_signature("db.labels").unwrap();
        assert_eq!(labels.required_args(), 0);
        let create_label = builtin_procedure_signature("db.createLabel").unwrap();
        assert_eq!(create_label.required_args(), 1);
    }

    /// ADR-0121/ADR-0227: the four ontology procedures — no database
    /// argument, `get` with the `"yaml"` default on `format`.
    #[test]
    fn is_ontology_procedure_matches_exactly_the_four() {
        for name in [
            "db.ontology.set",
            "db.ontology.get",
            "db.ontology.drop",
            "db.ontology.apply",
        ] {
            assert!(is_ontology_procedure(name), "{name}");
        }
        for name in [
            "db.labels",
            "db.ontology",
            "DB.ONTOLOGY.SET",
            "db.ontology.getx",
        ] {
            assert!(!is_ontology_procedure(name), "{name}");
        }
    }

    /// The write/store-op predicates derive from the one table: `get` is
    /// not a write, `apply` is a write but not a store op.
    #[test]
    fn ontology_write_and_store_op_predicates_split_the_four() {
        assert!(is_ontology_write_procedure("db.ontology.set"));
        assert!(is_ontology_write_procedure("db.ontology.drop"));
        assert!(is_ontology_write_procedure("db.ontology.apply"));
        assert!(!is_ontology_write_procedure("db.ontology.get"));
        assert!(!is_ontology_write_procedure("db.labels"));

        assert!(is_ontology_store_op("db.ontology.set"));
        assert!(is_ontology_store_op("db.ontology.drop"));
        assert!(!is_ontology_store_op("db.ontology.apply"));
        assert!(!is_ontology_store_op("db.ontology.get"));
        assert!(!is_ontology_store_op("db.createLabel"));
    }

    #[test]
    fn ontology_procedures_follow_the_revised_contract() {
        let set = builtin_procedure_signature("db.ontology.set").unwrap();
        assert!(set.executable && set.listed && set.writes && set.store_level);
        assert_eq!(set.mode, "SCHEMA");
        assert_eq!(
            set.args
                .iter()
                .map(|a| (a.name, a.type_str))
                .collect::<Vec<_>>(),
            [("ontology", "STRING")]
        );
        assert!(set.returns.is_empty());

        let get = builtin_procedure_signature("db.ontology.get").unwrap();
        assert!(get.executable && get.listed && !get.writes && !get.store_level);
        assert_eq!(get.mode, "READ");
        assert_eq!(get.args.len(), 1);
        assert_eq!(get.args[0].name, "format");
        assert_eq!(get.args[0].default, Some("\"yaml\""));
        assert_eq!(get.required_args(), 0);
        assert_eq!(
            get.returns
                .iter()
                .map(|r| (r.name, r.type_str))
                .collect::<Vec<_>>(),
            [("ontology", "STRING")]
        );

        let drop = builtin_procedure_signature("db.ontology.drop").unwrap();
        assert!(drop.executable && drop.listed && drop.writes && drop.store_level);
        assert_eq!(drop.mode, "SCHEMA");
        assert!(drop.args.is_empty() && drop.returns.is_empty());

        // The one row-producing write of the family (ADR-0667): `apply`
        // writes and answers its delta row, so it is neither void nor a
        // store op.
        let apply = builtin_procedure_signature("db.ontology.apply").unwrap();
        assert!(apply.executable && apply.listed && apply.writes && !apply.store_level);
        assert_eq!(apply.mode, "SCHEMA");
        assert!(apply.args.is_empty());
        assert_eq!(
            apply
                .returns
                .iter()
                .map(|r| (r.name, r.type_str))
                .collect::<Vec<_>>(),
            [
                ("ontology", "STRING"),
                ("constraintsCreated", "INTEGER"),
                ("constraintsDropped", "INTEGER"),
                ("skipped", "LIST<MAP<STRING, ANY>>"),
            ]
        );
    }

    #[test]
    fn writes_flag_marks_exactly_the_graph_or_catalog_mutating_builtins() {
        // ADR-0116 §4: this set is the single source of truth for the
        // write-procedure classification — a name added to or dropped from
        // the table must flip here, not in a second list.
        let writes: Vec<&str> = BUILTIN_PROCEDURE_SIGNATURES
            .iter()
            .filter(|s| s.writes)
            .map(|s| s.name)
            .collect();
        assert_eq!(
            writes,
            [
                "apoc.create.addLabels",
                "apoc.merge.relationship",
                "db.create.setNodeVectorProperty",
                "db.create.setRelationshipVectorProperty",
                "db.createLabel",
                "db.ontology.apply",
                "db.ontology.drop",
                "db.ontology.set"
            ]
        );
    }

    /// The corpus's `SHOW PROCEDURES` inventory, row by row (ADR-0497 §6):
    /// every listed row carries the metadata the catalog renders, and the two
    /// procedures the corpus has no row for are gone — `SHOW INDEXES` and
    /// `SHOW CONSTRAINTS` are those surfaces.
    #[test]
    fn listed_rows_carry_catalog_metadata_and_the_removed_procedures_are_absent() {
        for signature in BUILTIN_PROCEDURE_SIGNATURES
            .iter()
            .filter(|signature| signature.listed)
        {
            assert!(
                !signature.description.is_empty(),
                "{} is listed without a description",
                signature.name
            );
            assert!(
                !signature.mode.is_empty(),
                "{} is listed without a mode",
                signature.name
            );
        }
        for removed in ["db.indexes", "db.constraints"] {
            assert!(
                builtin_procedure_signature(removed).is_none(),
                "{removed} must leave the registry"
            );
        }
    }

    /// The policy's `add` rows are all registered with the mode the policy
    /// states: `db.stats.retrieve` is the one executable addition, the other
    /// five are listed-only inventory rows.
    ///
    /// The server-only families the policy originally added — cluster, routing,
    /// fleet management, CDC, sessions/connections/locks/pools/JMX/security/
    /// scheduler, usage statistics, server config, and the vector-property
    /// setters — are gone: Relate is a single-process embedded engine, so those
    /// rows advertised capabilities it cannot have (ADR-0557).
    #[test]
    fn added_procedures_are_registered_with_the_policys_mode() {
        let adds = [
            "db.clearQueryCaches",
            "db.createProperty",
            "db.createRelationshipType",
            "db.listLocks",
            "db.prepareForReplanning",
        ];
        for name in adds {
            let signature =
                builtin_procedure_signature(name).unwrap_or_else(|| panic!("{name} missing"));
            assert!(signature.listed, "{name} must be listed");
            assert!(!signature.executable, "{name} is catalog-only");
            assert!(!signature.description.is_empty(), "{name}");
        }
        let retrieve = builtin_procedure_signature("db.stats.retrieve").expect("registered");
        assert!(retrieve.listed && retrieve.executable);
        assert_eq!(retrieve.mode, "READ");
        assert_eq!(
            retrieve
                .returns
                .iter()
                .map(|ret| (ret.name, ret.type_str))
                .collect::<Vec<_>>(),
            [("section", "STRING"), ("data", "MAP")]
        );
    }

    /// ADR-0143: the Browser/Desktop-compat `dbms.*` procedures stay callable
    /// with the exact pinned return columns; ADR-0497 §6 makes every one of
    /// them but `dbms.clientConfig` and `dbms.licenseAgreementDetails` a
    /// listed `SHOW PROCEDURES` row, because the corpus inventories them.
    #[test]
    fn adr0143_procedures_keep_their_pinned_columns_and_corpus_listing() {
        let show_current_user =
            builtin_procedure_signature("dbms.showCurrentUser").expect("registered");
        assert!(show_current_user.executable);
        assert!(show_current_user.listed);
        assert!(show_current_user.args.is_empty());
        assert_eq!(
            show_current_user
                .returns
                .iter()
                .map(|r| (r.name, r.type_str))
                .collect::<Vec<_>>(),
            [
                ("username", "STRING"),
                ("roles", "LIST<STRING>"),
                ("flags", "LIST<STRING>")
            ]
        );

        // dbms.clientConfig and dbms.listConfig deliberately share one
        // return-column list: same names, same types, same order, no args.
        let client_config = builtin_procedure_signature("dbms.clientConfig").expect("registered");
        let list_config = builtin_procedure_signature("dbms.listConfig").expect("registered");
        assert!(client_config.executable && !client_config.listed);
        assert!(list_config.executable && list_config.listed);
        assert!(client_config.args.is_empty() && list_config.args.is_empty());
        assert!(std::ptr::eq(client_config.returns, list_config.returns));
        assert_eq!(
            client_config
                .returns
                .iter()
                .map(|r| (r.name, r.type_str))
                .collect::<Vec<_>>(),
            [
                ("name", "STRING"),
                ("description", "STRING"),
                ("value", "STRING"),
                ("dynamic", "BOOLEAN"),
                ("defaultValue", "STRING"),
                ("startupValue", "STRING"),
                ("explicitlySet", "BOOLEAN"),
                ("validValues", "STRING")
            ]
        );

        let license =
            builtin_procedure_signature("dbms.licenseAgreementDetails").expect("registered");
        assert!(license.executable);
        assert!(!license.listed);
        assert!(license.args.is_empty());
        assert_eq!(
            license
                .returns
                .iter()
                .map(|r| (r.name, r.type_str))
                .collect::<Vec<_>>(),
            [
                ("status", "STRING"),
                ("daysLeftOnTrial", "INTEGER"),
                ("totalTrialDays", "INTEGER")
            ]
        );
    }
}
