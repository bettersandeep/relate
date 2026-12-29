//! The statement gates that read a statement's namespace and ontology
//! shape (ADR-0116 §2/§3/§4, ADR-0121 §3, ADR-0227 §1, ADR-0378,
//! ADR-0830): the ontology-procedure gates, the `USE` administration and
//! nesting gates, the system-session gate and the namespace gate. Split from
//! the plan entry points in the parent module, which call them in order.

use super::PlanCallNames;
use crate::connection::Connection;
use crate::procedures::call_is_write;
use crate::Error;
use relate_core::{ce_messages, ListedNamespace};
use relate_executor::is_ontology_store_op;
use relate_planner::{
    admin_command_heads_statement, composed_show_current_user, composed_show_databases,
    composed_system_offence, is_database_admin_command, is_write, unsupported_system_clause_names,
    LogicalPlan, SystemComposition,
};

impl Connection {
    /// The ontology-procedure statement gates (ADR-0121 §3, ADR-0227 §1,
    /// amended by ADR-0667), enforced at compile time — the layer that
    /// sees the whole statement — under the same read guard as the other
    /// gates. `calls` is [`plan_call_names`]'s one collection:
    /// [`PlanCallNames::ontology`] is its ontology subset, in walk order,
    /// and the other-write predicate below runs over
    /// [`PlanCallNames::all`], so neither check re-walks the plan. The
    /// transaction-mixing rule (set/drop/apply as schema updates) is NOT
    /// here: it reads the statement's own classes and the open
    /// transaction's history, so it lives at the classification tail —
    /// the class derivation and [`Self::mixing_gate_error`] in
    /// [`Self::gates_classify_under_guard`].
    pub(super) fn ontology_gate_error(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        logical: &LogicalPlan,
        namespace: ListedNamespace,
        calls: &PlanCallNames,
    ) -> Option<Error> {
        if calls.ontology.is_empty() {
            return None;
        }
        // ADR-0227 §1: each procedure acts on the session/USE-target
        // database, which must be `neo4j`; this arm is what every
        // procedure hits on `system` once the 42N17 standalone-call shape
        // passes.
        if namespace != ListedNamespace::Neo4j {
            return Some(ce_messages::ontology_neo4j_only());
        }
        // The no-mixed-writes arm below applies to a statement calling a
        // store op; a statement whose ontology call is only `apply` (or
        // `get`) runs it only through the other-write predicate's own
        // `apply` count.
        if !calls
            .ontology
            .iter()
            .any(|name| is_ontology_store_op(name.as_str()))
        {
            return None;
        }
        // ADR-0121 §3: a statement calling set/drop may not write anything
        // else (the 42N03 text). "Anything else" is a data/schema write
        // (`is_write`'s procedure predicate is write-blind, so the set/drop
        // call itself is not counted) or another write procedure — the
        // predicate below excludes the two ontology store ops themselves
        // but counts the in-overlay `apply` (it writes `neo4j`). It runs
        // per name over the collected list rather than a precomputed bool
        // list: `call_is_write` reads the store's live procedure registry.
        let other_write_procedure = |name: &str| {
            !is_ontology_store_op(name) && call_is_write(self.inner.graph.get(read), name)
        };
        if is_write(logical)
            || calls
                .all
                .iter()
                .any(|name| other_write_procedure(name.as_str()))
        {
            return Some(ce_messages::cross_database_write());
        }
        None
    }

    /// ADR-0116 §2, amended 2026-11-04: the 42N79 auto-routing gate. A
    /// `USE` clause targeting any non-system namespace on a statement
    /// headed by a database-administration command (the §2 supported set,
    /// [`relate_planner::admin_command_heads_statement`]) is rejected
    /// with CE's `The `USE` clause is not required for administration
    /// commands. …` (GQLSTATUS 42N79, `Neo.ClientError.Statement.
    /// SyntaxError`). The complement is deliberate:
    /// - `USE system` + administration command stays accepted — live CE
    ///   rejects even that spelling for `ALTER DATABASE`, but Relate
    ///   keeps the whole `USE system` + §2 surface runnable (the
    ///   composable-SHOW contract the harness's `USE system SHOW DEFAULT
    ///   DATABASE … SHOW DATABASES …` scenario pins; recorded in ADR-0116
    ///   §2's Later references).
    /// - Statements without a `USE` clause never hit this gate: their
    ///   routing is the session's, so the off-system composed-form
    ///   boundary (Neo4j's 51N28) belongs to `namespace_gate_error`
    ///   below, which knows the namespace they resolved to (ADR-0590).
    pub(super) fn admin_use_gate_error(&self, logical: &LogicalPlan) -> Option<Error> {
        let target = logical.use_target?;
        if target == ListedNamespace::System || !admin_command_heads_statement(logical) {
            return None;
        }
        Some(ce_messages::use_clause_with_administration_command())
    }

    /// ADR-0116 §3: a statement whose every `USE` is nested runs its own
    /// clauses on the session namespace, so a nested target that differs
    /// from it is a second graph in one query (42NA5, naming the nested
    /// target). A `system` session's own clause whitelist judges the outer
    /// statement first, as live does (`CALL` is not a system clause); a
    /// `neo4j` session has no whitelist, and its composed-SHOW rule must
    /// not read the nested statement's SHOW as the outer's.
    pub(super) fn nested_use_gate_error(&self, logical: &LogicalPlan) -> Option<Error> {
        if !logical.use_is_nested_only() {
            return None;
        }
        let nested = logical
            .use_target
            .filter(|target| *target != self.namespace)?;
        if self.namespace == ListedNamespace::System {
            if let Some(whitelist) = self.system_session_gate_error(logical) {
                return Some(whitelist);
            }
        }
        Some(ce_messages::multiple_graphs(nested.namespace().as_str()))
    }

    /// ADR-0116 §4, the `system` namespace's own verdict on a statement, in
    /// order: a `WITH` composing a SHOW command is rejected first, with CE's
    /// composability text (42NA9) — CE's front-end composability check
    /// precedes its plan-level clause whitelist, and live CE reports the
    /// combined `… WITH … MATCH …` shape with the composability text too;
    /// then `SHOW CURRENT GRAPH TYPE` beside another command (its 42001
    /// `NotAllowedOnSystemDatabase` composition); then a `CALL` beside a
    /// schema catalog (42NA9 again). Only a part with none of these
    /// offences falls through to the 42N17 whitelist. Database-administration
    /// commands are exempt (ADR-0116 §2). The one spelling both
    /// [`Self::namespace_gate_error`]'s `system` arm and the nested-`USE` gate
    /// ([`Self::nested_use_gate_error`], a `system` session answers its
    /// whitelist before a second graph) take.
    pub(super) fn system_session_gate_error(&self, logical: &LogicalPlan) -> Option<Error> {
        if is_database_admin_command(logical) {
            return None;
        }
        composed_system_offence(logical)
            .map(|offence| match offence {
                SystemComposition::ClausesNotAllowed(c) => {
                    ce_messages::clauses_not_allowed_on_system_database(c)
                }
                SystemComposition::GraphTypeNotAlone => {
                    ce_messages::graph_type_composed_on_system_database()
                }
                SystemComposition::SchemaCatalog => {
                    ce_messages::schema_catalog_on_system_database()
                }
            })
            .or_else(|| {
                unsupported_system_clause_names(logical)
                    .map(|c| ce_messages::unsupported_system_clauses(&c))
            })
    }

    /// ADR-0116 §4 namespace gates: on a `system` session only SHOW
    /// commands, supported administration commands and standalone procedure
    /// calls run (42N17); and off `system` a composed administration
    /// command is CE's 51N28 (ADR-0590). Both are
    /// plan-based — CE raises them at semantic-check time — so
    /// `plan_gate_classify` enforces this gate once, above the EXPLAIN
    /// early-return and the dispatch split; database-administration
    /// commands are exempt (ADR-0116 §2). The exemption is computed from
    /// the plan (`is_database_admin_command(logical)`, a pure function of
    /// the `LogicalPlan` the gate already takes), once per arm.
    pub(super) fn namespace_gate_error(
        &self,
        logical: &LogicalPlan,
        namespace: ListedNamespace,
    ) -> Option<Error> {
        match namespace {
            // ADR-0116 §4: the `system` namespace's own ordered verdict
            // (it carries the §2 admin-command exemption itself).
            ListedNamespace::System => self.system_session_gate_error(logical),
            // ADR-0590: off `system`, a composed administration command is
            // CE's 51N28 — the command belongs to the namespace this gate
            // resolved as *not* that one, whether the routing came from a
            // `USE` clause or from the session. (The explicit-`USE` spelling
            // was already answered 42N79 by `admin_use_gate_error` above, and
            // a `system` target is answered by §4's whitelist arm.)
            ListedNamespace::Neo4j => composed_show_databases(logical)
                .or_else(|| composed_show_current_user(logical))
                .filter(|_| !is_database_admin_command(logical))
                .map(ce_messages::administration_command_needs_system_database),
        }
    }
}
