//! Plan types and the `plan` entry point: consume a lowered `Query`,
//! validate it, and build the `LogicalPlan` the executor interprets
//! (ADR-0009), with MATCH rewrites applied after bind (ADR-0024). The
//! plan-descent seam set (the walks and their derived predicates) lives
//! in [`walk`], reachable through this module's re-exports.

use relate_core::Result;
use relate_ir::{Clause, Expr, Query, ValueClause};
use relate_names::TokenResolver;

use crate::names::stage_output_names;
use crate::order::{plan_part_match_strategies, MatchStrategy};
use crate::pattern::pattern_contains_dynamic_operands;
use crate::rewrite;
use crate::stats::{NoPatternStats, PatternStats, StatsMemo};
use crate::validate::chain::{validate_query_with_env, ConcludingScope, StageSeed};

mod walk;

pub use walk::{
    plan_any_clause, plan_missing_parameters, plan_missing_parameters_where, plan_parameter_names,
    query_any_clause, try_walk_plan_exprs, walk_plan, walk_plan_clauses, walk_plan_parts,
    walk_query_parts,
};
pub(crate) use walk::{
    plan_any_expr, plan_any_part_level_clause, plan_terminal_return_exprs, query_any_expr,
    walk_plan_value_defs,
};

/// One `UNION` arm of a plan stage: the part's clause pipeline with its
/// brace-isolated VALUE definitions and index-aligned planned `MATCH`
/// strategies.
#[derive(Debug, Clone)]
pub struct PlanPart {
    pub value_defs: Vec<ValueClause>,
    pub clauses: Vec<Clause>,
    pub planned_matches: Vec<Option<MatchStrategy>>,
}

impl PlanPart {
    /// Look up the planned [`MatchStrategy`] for `clause_idx` in this part.
    pub fn match_strategy(&self, clause_idx: usize) -> Option<&MatchStrategy> {
        self.planned_matches
            .get(clause_idx)
            .and_then(Option::as_ref)
    }
}

/// Logical plan is a pipeline of clauses (plus UNION).
///
/// Built by `plan`, which consumes the lowered `Query`: the plan owns the
/// clause vectors moved out of it (no deep clone), so the rewrite pass
/// mutates them in place.
#[derive(Debug, Clone)]
pub struct LogicalPlan {
    pub value_defs: Vec<ValueClause>,
    pub parts: Vec<PlanPart>,
    pub union_all: Vec<bool>,
    pub next: Option<Box<LogicalPlan>>,
    /// The authored spellings of the statement's alias-resolved function
    /// calls, one entry per call site — carried from the lowered
    /// statement's top-level `Query` by [`plan_stages`] (the lowering
    /// fills only a top-level `Query`, so the record lands on exactly the
    /// top-level plan). The statement-scoped notification derivation
    /// reads it (the lowering's alias rewrite erases these spellings from
    /// the clauses); execution never does, and every nested `NEXT`-stage
    /// plan carries an empty list — the top-level plan holds the whole
    /// statement's occurrences.
    pub authored_alias_calls: Vec<relate_names::FunctionName>,
    /// The statement's resolved `USE` target (ADR-0116 §3), lifted into the
    /// plan by [`plan`]: `Some(namespace)` when any `USE` clause is present
    /// (all `USE` clauses in one statement must agree), `None` when the
    /// statement carries none and the session namespace applies. Resolution
    /// failures (unknown name 42N00, composite-only selector 42N72, distinct
    /// targets 42NA5, unresolvable element id 42NA7) are `plan` errors.
    /// Always `None` on nested `NEXT`-stage plans; the top-level plan's
    /// resolution walks the whole statement.
    pub use_target: Option<relate_core::ListedNamespace>,
}

impl LogicalPlan {
    /// Whether every `USE` clause of the statement is nested (inside a
    /// `CALL` subquery, a `WHEN` branch, an expression subquery, …) and
    /// none heads a part of the statement itself (ADR-0116 §3). The outer
    /// statement then targets the session namespace, so a nested
    /// [`Self::use_target`] that differs from it is a second graph in one
    /// query (42NA5); the facade compares it with the session namespace,
    /// the planner being session-agnostic. Derived from the plan, never
    /// stored beside `use_target`.
    pub fn use_is_nested_only(&self) -> bool {
        self.use_target.is_some()
            && !plan_any_part_level_clause(self, |clause| matches!(clause, Clause::Use { .. }))
    }

    /// Whether this plan is one flat part with no `NEXT` stage and no
    /// `VALUE` definitions — no `UNION` arms, no stage chain, no
    /// scope-constant prelude. The planner-side mirror of
    /// `relate_ir::Query::is_single_flat_part`, consulted by
    /// [`Self::single_part`] and every whole-statement gate (the
    /// create-only batch gate, the ADR-0116 §2 admin classifier), so the
    /// VALUE exclusion is stated once and the fast paths derive from it.
    pub(crate) fn is_single_flat_part(&self) -> bool {
        self.value_defs.is_empty()
            && self.next.is_none()
            && self.parts.len() == 1
            && self.parts[0].value_defs.is_empty()
    }

    /// Look up the planned [`MatchStrategy`] for `clause_idx` in `part_idx` of
    /// this stage, if one was selected.
    pub fn match_strategy(&self, part_idx: usize, clause_idx: usize) -> Option<&MatchStrategy> {
        self.parts.get(part_idx)?.match_strategy(clause_idx)
    }

    /// Look up the cached [`crate::order::CachedWcojPlan`] for `clause_idx` in
    /// `part_idx` of this stage, if WCOJ was selected.
    pub fn wcoj_plan(
        &self,
        part_idx: usize,
        clause_idx: usize,
    ) -> Option<&crate::order::CachedWcojPlan> {
        self.match_strategy(part_idx, clause_idx)
            .and_then(MatchStrategy::wcoj_plan)
    }

    /// Every stage of this plan, top-level first: the plan itself, then each
    /// `NEXT` stage. The one place the stage-level recursion lives — the
    /// stage-level walk ([`plan_output_names`]) and the facade's per-stage
    /// charges ride it; part-level walks ride [`Self::parts`].
    pub(crate) fn stages(&self) -> impl Iterator<Item = &LogicalPlan> {
        std::iter::successors(Some(self), |stage| stage.next.as_deref())
    }

    /// Every part of every stage, top-level first: the one place the
    /// stage→parts flatten lives, yielding the part bundle — its
    /// brace-isolated VALUE definitions ([`PlanPart::value_defs`]) beside
    /// its clause pipeline, never the clause slice alone, so a
    /// definitions-aware traversal rides the same enumeration a
    /// clause-only one does. The part-level walks ([`walk_plan`],
    /// [`walk_plan_parts`], [`walk_plan_value_defs`]) and the namespaces
    /// classifiers ([`crate::namespaces::is_show_databases_with_next`])
    /// ride it; a clause-only reader takes the part's `clauses` slice.
    pub(crate) fn parts(&self) -> impl Iterator<Item = &PlanPart> {
        self.stages().flat_map(|stage| stage.parts.iter())
    }

    /// The plan's one part, when it has exactly one with no `UNION`, no
    /// `NEXT`, and no `VALUE` definitions — the whole-statement shape a fast
    /// path requires (a bulk write, an EXISTS probe, the create-only batch
    /// gate). [`Self::is_single_flat_part`]'s guard holds `parts.len() ==
    /// 1`, so the one part is indexed directly.
    pub fn single_part(&self) -> Option<&[Clause]> {
        self.is_single_flat_part()
            .then(|| self.parts[0].clauses.as_slice())
    }

    /// Whether the statement has the standalone call shape: the
    /// [`single_part`](Self::single_part) whole-statement shape whose one
    /// substantive clause ([`clause_kind::sole_query_clause`]; a leading
    /// `USE` routes and does not count: `USE system CALL db.info()` is
    /// standalone) is a `CALL`. A lone clause of any other kind — a `WHEN`,
    /// a `FOREACH`, a naked `CALL { … }` — is not the standalone call, and
    /// the calls inside its body are in-query. Any other part — a `UNION`
    /// arm, a `NEXT` part, a longer clause list — is in-query too. The
    /// plan side's spelling of the front end's `CallSite::of_statement`.
    pub fn is_standalone_call_shape(&self) -> bool {
        self.single_part()
            .and_then(crate::clause_kind::sole_query_clause)
            .is_some_and(|clause| matches!(clause, Clause::Call { .. }))
    }
}

/// The output column names of a planned statement (ADR-0319): the names the
/// final stage's `RETURN`/`YIELD`/`SHOW` exports, through the same
/// output-name analysis semantic validation uses. The engine reports them
/// for a statement whose execution failed, so a surface can still announce
/// its columns. A planned statement already passed the UNION
/// column-agreement check, so the `Err` arm is that check's error; callers
/// that hold a `plan`-produced statement share the one expect policy
/// ([`plan_output_names_expect`]).
pub fn plan_output_names(plan: &LogicalPlan) -> Result<Vec<String>> {
    plan.stages().try_fold(Vec::new(), |names, stage| {
        stage_output_names(
            stage.parts.iter().map(|part| part.clauses.as_slice()),
            names,
            crate::names::no_excluded_imports(),
        )
    })
}

/// [`plan_output_names`] for a caller that holds a planned statement: the
/// `Err` arm is the UNION column-agreement check, which `plan` already ran,
/// so a planned statement's output names always derive. The one expect for
/// that invariant, shared with the facade's `ExecutionFailure::staged`
/// (ADR-0319, ADR-0332).
pub fn plan_output_names_expect(plan: &LogicalPlan) -> Vec<String> {
    plan_output_names(plan).expect("a planned statement's UNION columns agree")
}

/// ADR-0210: whether the plan carries `CALL { … } IN TRANSACTIONS`
/// anywhere (top level or nested in a `CALL { }` body — the nested form
/// is rejected by [`crate::validate`], so in practice this is the
/// top-level batched subquery). The facade's auto-commit write path uses
/// this to attach the per-batch commit sink.
pub fn plan_contains_in_transactions(plan: &LogicalPlan) -> bool {
    plan_any_clause(plan, &mut crate::clause_kind::clause_is_in_transactions)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CreateOnlyState {
    NoneSeen,
    HasCreate,
    Refused,
}

impl CreateOnlyState {
    pub(crate) fn step(self, role: crate::clause_kind::CreateOnlyRole) -> Self {
        match (self, role) {
            (Self::Refused, _) | (_, crate::clause_kind::CreateOnlyRole::Refuse) => Self::Refused,
            (_, crate::clause_kind::CreateOnlyRole::Create) => Self::HasCreate,
            (state, crate::clause_kind::CreateOnlyRole::Neutral) => state,
        }
    }

    pub(crate) fn is_eligible(self) -> bool {
        matches!(self, Self::HasCreate)
    }
}

/// Whether `plan` may join a pipelined write batch (ADR-0642): the
/// statement's only mutating clause is `CREATE`, it produces no rows, and it
/// is a single part with no `UNION` and no `NEXT`. The Bolt session opens one
/// commit for a framed message batch's run of these, so the statement shape
/// is the conservative gate, not a performance hint.
///
/// Deny by default: a clause outside the allowed read set — a second write
/// flavor (`MERGE`, `SET`, `REMOVE`, `DELETE`, `FOREACH`, `LOAD CSV`), a
/// `CALL` (a write procedure is a mutation this fold cannot see), a
/// `CALL { … }` subquery, a `WHEN`/`ELSE` branch, schema DDL — refuses the
/// plan, as does a `RETURN` (a batched statement's result rows would be held
/// past its statement boundary). The walk is the full descent
/// ([`walk_plan_clauses`]), so a write nested in any position counts.
pub fn plan_is_create_only(plan: &LogicalPlan) -> bool {
    if plan.single_part().is_none() {
        return false;
    }
    let mut state = CreateOnlyState::NoneSeen;
    walk_plan_clauses(plan, &mut |clause| {
        state = state.step(crate::clause_kind::clause_create_only_role(clause));
    });
    state.is_eligible()
}

/// Whether a plan references any **dynamic name operand** — a dynamic
/// label (`LabelExpr::Dynamic`, in a pattern's label expressions or a
/// label predicate) or a dynamic property key (`Expr::DynamicProperty`).
/// ADR-0503's insert gate reads this: the front validates such operands
/// against bound *values* at lowering time (LABS-709 — the check has a
/// content half, an empty or null-byte name, beyond its type half), and a
/// cache hit skips lowering, so a plan carrying one must not be cached —
/// the statement stays uncached, never silently unvalidated.
pub fn plan_contains_dynamic_operands(plan: &LogicalPlan) -> bool {
    // The clause half: MATCH patterns in both representations, one
    // predicate over the canonical clause walk. The expression half: the
    // canonical expression walk — `DynamicProperty`, label predicates,
    // and the pattern-carrying expression positions (`PatternPred`,
    // `ShortestPath`) whose inner paths are pattern
    // payloads too.
    plan_any_clause(plan, &mut |clause| {
        matches!(
            clause,
            Clause::Match { patterns, .. }
                if patterns.iter().any(pattern_contains_dynamic_operands)
        )
    }) || plan_any_expr(plan, &mut |expr| match expr {
        Expr::DynamicProperty { .. } => true,
        Expr::LabelPredicate { label_expr, .. } => !label_expr.is_dynamic_free(),
        // A pattern payload is a dynamic-operand surface the same way a
        // MATCH pattern is; the variant set lives in the accessor, which
        // answers once here — no payload, no dynamic operands.
        other => other
            .pattern_path()
            .is_some_and(pattern_contains_dynamic_operands),
    })
}

/// Bind AST to a logical plan (ADR-0009), then rewrite MATCH (ADR-0024).
///
/// Takes ownership of the query: the clauses are moved into the plan, not
/// cloned.
/// `is_write_procedure` classifies `CALL` targets for the write rules
/// (IN TRANSACTIONS composition, writes in subquery expressions): the
/// procedure registry lives in the executor, so the facade injects the
/// canonical predicate rather than the planner hardcoding names.
pub fn plan(
    query: Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<LogicalPlan> {
    plan_with_stats(query, is_write_procedure, &NoPatternStats)
}

/// [`plan`] with cardinality hints for MATCH ordering (ADR-0218).
///
/// `stats` is consulted while rewriting each MATCH, through ADR-0508's
/// per-statement consult memo: the one wrapper built here de-duplicates
/// the greedy order loop's repeated consults for the whole plan call and
/// is dropped at return, which is the memo's entire invalidation story.
/// Missing counts fall back to the fixed endpoint ranks. `NoPatternStats`
/// is what [`plan`] passes, so callers that have no graph keep the
/// rank-only order.
pub fn plan_with_stats(
    query: Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    stats: &dyn PatternStats,
) -> Result<LogicalPlan> {
    let memo = StatsMemo::new(stats);
    plan_checked(query, is_write_procedure, &memo, None, false)
}

/// [`plan_with_stats`] with token resolution against `resolver` (ADR-0541):
/// validation runs first over uniform `Token::Unresolved` expressions (so
/// structural comparisons in validation never face mixed resolved/unresolved
/// `Expr::Property::key_id` fields and invalid queries fail before paying
/// for token lookup), then labels, relationship types and property keys are
/// resolved once before stage planning and MATCH rewriting read them. The
/// ids ride the compiled plan; the caller's statement tree stays id-free.
pub fn plan_with_tokens(
    query: Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    stats: &dyn PatternStats,
    resolver: &dyn TokenResolver,
) -> Result<LogicalPlan> {
    plan_with_tokens_and_safe_mode(query, is_write_procedure, stats, resolver, false)
}

/// [`plan_with_tokens`] with ADR-1009's safe-mode whole-store-write provenance
/// check enabled when `safe_mode` is `true`.
pub fn plan_with_tokens_and_safe_mode(
    query: Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    stats: &dyn PatternStats,
    resolver: &dyn TokenResolver,
    safe_mode: bool,
) -> Result<LogicalPlan> {
    let memo = StatsMemo::new(stats);
    plan_checked(query, is_write_procedure, &memo, Some(resolver), safe_mode)
}

/// Validate one statement, optionally resolve its tokens against `resolver`,
/// bind it to a plan (ADR-0009), rewrite its MATCH parts (ADR-0024), and lift
/// its top-level `USE` target (ADR-0116 §3/§10). `stats` is whatever the
/// caller holds; the production callers ([`plan_with_stats`] and
/// [`plan_with_tokens`]) pass a per-statement [`StatsMemo`] (ADR-0508), which
/// the assembly recursion below threads unchanged — the memo's lifetime is
/// the whole statement's plan call, never re-wrapped per stage.
///
/// Validation is the validate layer's whole-chain walk, run once here
/// through the same driver a `CALL { … }` body uses — so the one
/// chain-advance policy (which names flow into each `NEXT` stage, which
/// exclusion set carries, which 42I25 fact threads) stays the validate
/// layer's, and the planner's assembly recursion never re-enters it: the
/// assembly reads no scope, and each stage validates exactly once, as
/// before.
pub(crate) fn plan_checked(
    mut query: Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    stats: &dyn PatternStats,
    resolver: Option<&dyn TokenResolver>,
    safe_mode: bool,
) -> Result<LogicalPlan> {
    validate_query_with_env(
        &query,
        StageSeed::statement_with_safe_mode(safe_mode),
        is_write_procedure,
        ConcludingScope::Judged,
    )?;
    if let Some(resolver) = resolver {
        crate::resolve::resolve_query(&mut query, resolver);
    }
    let mut plan = plan_stages(query, stats, false);
    // ADR-0116 §3/§10: lift the statement's `USE` target into the plan.
    // Resolution walks the whole statement (UNION arms, CALL subqueries,
    // WHEN branches, expression subqueries, NEXT stages), so it runs once,
    // on the top-level plan.
    plan.use_target = crate::use_target::resolve_use_target(&plan)?;
    Ok(plan)
}

/// The part-level facts the one per-part rewrite pipeline reads, named at
/// the call instead of two positional mode booleans: `entering_rows`
/// states whether this stage's parts receive the previous stage's rows
/// (the stage's chain position, threaded down the recursion from
/// [`plan_stages`]), and `has_value_consts` is the VALUE-constant fact
/// the const-`WITH` elision reads — whether the part's stage or the part
/// itself carries VALUE definitions, the fact that declines the elision
/// outright.
#[derive(Clone, Copy)]
struct PartFacts {
    entering_rows: bool,
    has_value_consts: bool,
}

/// The planner's stage recursion: rewrite each stage's parts
/// ([`rewrite_part_pipeline`], the one per-part rewrite entry) and
/// assemble the `NEXT` chain into the `LogicalPlan` (ADR-0009).
/// Infallible by construction — the whole-chain validation in
/// [`plan_checked`] has already accepted every stage, and the rewrite is
/// total — so the recursion carries no scope and returns no `Result`.
/// Each part's VALUE definitions ride inside its [`PlanPart`],
/// brace-isolated from its `UNION` siblings. `entering_rows` states
/// whether this stage's parts receive the previous stage's rows — the
/// first stage's do not — the fact the pipeline's entering-row-free
/// rewrites read.
fn plan_stages(query: Query, stats: &dyn PatternStats, entering_rows: bool) -> LogicalPlan {
    // `authored_alias_calls` flows to this stage's plan unchanged: the
    // lowering fills only a statement's top-level `Query` (every nested
    // body lowers with an empty list), so the record lands on exactly the
    // top-level plan with no policy here — a nested stage's stays empty.
    let Query {
        value_defs,
        parts,
        union_all,
        next,
        authored_alias_calls,
    } = query;
    let stage_has_value_defs = !value_defs.is_empty();
    let parts: Vec<PlanPart> = parts
        .into_iter()
        .map(|mut part| {
            rewrite_part_pipeline(
                &mut part.clauses,
                PartFacts {
                    entering_rows,
                    has_value_consts: stage_has_value_defs || !part.value_defs.is_empty(),
                },
                stats,
            );
            let planned_matches = plan_part_match_strategies(&part.clauses, stats);
            PlanPart {
                value_defs: part.value_defs,
                clauses: part.clauses,
                planned_matches,
            }
        })
        .collect();
    let next = next.map(|next| Box::new(plan_stages(*next, stats, true)));
    LogicalPlan {
        value_defs,
        parts,
        union_all,
        next,
        authored_alias_calls,
        use_target: None,
    }
}

/// The one per-part rewrite pipeline — every rewrite a planned part's
/// clause list passes through, in order, from the one place that owns
/// the part loop ([`plan_stages`]): OPTIONAL MATCH anti-join fusion, bare-node
/// absorption, volatile match-key hoisting, entering-row-free rewrites
/// (optional degree-count subquery, `WITH`-bound `UNWIND` hoist, leading
/// const-`WITH` elision, length-only path rewrite, id-order drop), MATCH
/// rewrites (`rewrite::rewrite_part`, ADR-0024), cost-gated pass-through
/// `WITH` erasure and comma-pattern-to-chain merge (`REL8-2351`, re-running
/// `rewrite::rewrite_part` when a clause changes), and terminal pass-through
/// `WITH` elision before `RETURN` (ADR-0847). `facts.entering_rows` gates the
/// row-free passes; `facts.has_value_consts` is the VALUE-constant fact the
/// const-`WITH` elision reads.
fn rewrite_part_pipeline(clauses: &mut Vec<Clause>, facts: PartFacts, stats: &dyn PatternStats) {
    // The OPTIONAL MATCH anti-join fusion (REL8-317) runs on the raw part
    // shape, unconditionally — rows entering the part or not — and ahead
    // of every other part rewrite.
    crate::optional_anti_join::fuse_optional_match_anti_join(clauses);
    // A bare node part a relationship part reuses is that node's constraint,
    // so the clause is one pattern: the strategy and the aggregate path fold
    // that serve the one-pattern spelling serve the comma spelling.
    crate::bare_node_parts::absorb_bare_node_parts(clauses);
    // A statement-volatile key evaluates once per entering row (ADR-0851); the
    // pass gates itself on `entering_rows` and on a downstream `*`.
    crate::volatile_keys::hoist_volatile_match_keys(clauses, facts.entering_rows);
    if !facts.entering_rows {
        crate::optional_degree_count::rewrite_optional_match_count_to_subquery(clauses);
        // A `WITH`-bound pure list generator whose every read is an
        // `UNWIND` streams through the generator instead of building the
        // list (REL8-3263) — ahead of the part rewrite so the unwound
        // shape the later passes read is the hoisted one. Row-entering
        // parts are out: a dropped leading `WITH` would re-expose the
        // entering scope's names to a `*` expansion past it.
        crate::unwind_hoist::hoist_unwind_generators(clauses);
        crate::const_with::propagate_and_elide_leading_const_with(clauses, facts.has_value_consts);
        crate::path_length::rewrite_length_only_paths(clauses);
        crate::scan_order::drop_id_order_over_node_scan(clauses);
    }
    rewrite::rewrite_part(clauses, stats);
    let erased_with = !facts.entering_rows
        && crate::passthrough_with::erase_passthrough_with_between_matches(clauses, stats);
    let merged_chains = crate::comma_chain_merge::merge_comma_patterns_to_chain(clauses, stats);
    if erased_with || merged_chains {
        rewrite::rewrite_part(clauses, stats);
    }
    crate::rewrite_scopes::elide_passthrough_with_before_return(clauses);
}

#[cfg(test)]
mod next_seed_tests {
    /// A NEXT stage sees the chain's inherited names — a `CALL (a) { … }`
    /// body's imports, or a `WHEN` branch's outer variables — as well as
    /// the previous stage's columns: the chained statement keeps the
    /// imported names visible in every one of its parts.
    #[test]
    fn next_stage_carries_inherited_names() {
        crate::plan_of(
            "LET a = 1 \
             CALL (a) { WHEN true THEN LET b = 2 RETURN b NEXT RETURN a + b AS x } \
             RETURN a, x",
        );
    }

    /// An explicit `GROUP BY` moves ORDER BY and WHERE after grouping, so
    /// they may aggregate (Neo4j `GroupByAcceptance` [15] and [19]).
    #[test]
    fn explicit_group_by_allows_order_by_and_where_aggregation() {
        for query in [
            "UNWIND [1, 2] AS a RETURN a, count(*) AS c GROUP BY a ORDER BY sum(a)",
            "UNWIND [1, 2] AS a WITH a, count(*) AS c GROUP BY a WHERE sum(a) > 1 RETURN c",
        ] {
            crate::plan_of(query);
        }
    }

    /// A mid-chain NEXT stage must not re-project an imported name: that
    /// shadows the enclosing binding the chain keeps visible (the
    /// redeclaration the chain rejects, 42N07).
    #[test]
    fn next_stage_reprojecting_an_import_is_rejected() {
        let text = crate::rejection(
            "LET a = 1 \
             CALL (a) { LET b = 2 RETURN a, b NEXT RETURN a + b AS x } \
             RETURN a, x",
        );
        assert!(
            text.contains("VariableShadowing") || text.contains("already declared in outer scope"),
            "{text}"
        );
    }
}

#[cfg(test)]
mod create_only_tests {
    use super::*;
    use crate::plan_of;

    fn create_only(cypher: &str) -> bool {
        plan_is_create_only(&plan_of(cypher))
    }

    #[test]
    fn creates_of_every_matched_shape_are_eligible() {
        for cypher in [
            "CREATE (n)",
            "CREATE (:A)-[:R]->(:B)",
            "UNWIND $rows AS r CREATE (:N {id: r.id})",
            "MATCH (a:A {id: 1}) MATCH (b:B {id: 2}) CREATE (a)-[:R]->(b)",
            "UNWIND $rows AS r MATCH (u:User {id: r.u}) CREATE (u)-[:R]->(:N)",
            "UNWIND $rows AS x WITH x MATCH (n {id: x}) CREATE (:N {v: x})",
            "MATCH (n) WITH n CREATE (m)",
        ] {
            assert!(create_only(cypher), "{cypher}");
        }
    }

    #[test]
    fn every_other_write_flavor_is_refused() {
        for cypher in [
            "MATCH (n) SET n.x = 1",
            "MERGE (n:N {id: 1})",
            "MATCH (n) DELETE n",
            "MATCH (n) REMOVE n.x",
            "FOREACH (x IN [1] | CREATE (n))",
            "CREATE INDEX i FOR (n:N) ON (n.p)",
            "CREATE CONSTRAINT c FOR (n:N) REQUIRE n.id IS UNIQUE",
            "CALL { CREATE (n) } IN TRANSACTIONS",
            "CALL db.labels()",
        ] {
            assert!(!create_only(cypher), "{cypher}");
        }
    }

    #[test]
    fn a_statement_without_a_create_is_refused() {
        for cypher in ["RETURN 1 AS n", "MATCH (n) RETURN n"] {
            assert!(!create_only(cypher), "{cypher}");
        }
    }

    #[test]
    fn a_result_returning_create_and_a_multi_part_plan_are_refused() {
        for cypher in [
            "CREATE (n) RETURN n",
            "CREATE (n) UNION CREATE (m)",
            "CREATE (n) NEXT RETURN 1",
        ] {
            assert!(!create_only(cypher), "{cypher}");
        }
    }

    #[test]
    fn create_only_state_transitions() {
        use crate::clause_kind::CreateOnlyRole;

        assert!(!CreateOnlyState::NoneSeen.is_eligible());
        assert!(CreateOnlyState::HasCreate.is_eligible());
        assert!(!CreateOnlyState::Refused.is_eligible());

        let state = CreateOnlyState::NoneSeen
            .step(CreateOnlyRole::Neutral)
            .step(CreateOnlyRole::Create)
            .step(CreateOnlyRole::Neutral);
        assert_eq!(state, CreateOnlyState::HasCreate);

        let refused = state
            .step(CreateOnlyRole::Refuse)
            .step(CreateOnlyRole::Create);
        assert_eq!(refused, CreateOnlyState::Refused);
    }

    #[test]
    fn planned_match_couples_wcoj_strategy_with_cached_plan() {
        let cyclic = plan_of("MATCH (a)-[:R]->(b)-[:R]->(c)-[:R]->(a) RETURN a");
        assert!(matches!(
            cyclic.match_strategy(0, 0),
            Some(MatchStrategy::WcojIntersect(_))
        ));
        assert!(cyclic.wcoj_plan(0, 0).is_some());

        let acyclic = plan_of("MATCH (a)-[:R]->(b) RETURN a");
        assert_eq!(
            acyclic.match_strategy(0, 0),
            Some(&MatchStrategy::MorselPipeline)
        );
        assert!(acyclic.wcoj_plan(0, 0).is_none());
    }
}

/// The plan keeps the statement's alias-rewrite record (the `use_target`
/// lift's shape): the top-level plan carries the lowered statement's
/// whole list, a nested `NEXT` stage carries an empty one, and a plan
/// never invents a record its statement did not lower with.
#[cfg(test)]
mod authored_alias_lift_tests {
    use crate::plan_of;

    fn lifted(cypher: &str) -> Vec<String> {
        plan_of(cypher)
            .authored_alias_calls
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn the_top_level_plan_carries_the_statements_record() {
        assert_eq!(
            lifted("UNWIND [1.0] AS x RETURN stdev_pop(x), STDEV_SAMP(x)"),
            ["stdev_pop", "STDEV_SAMP"]
        );
        // A subquery body's occurrences ride the statement's one record.
        assert_eq!(
            lifted("UNWIND [1.0] AS x CALL () { RETURN stdev_pop(1) AS i } RETURN i"),
            ["stdev_pop"]
        );
        assert_eq!(
            lifted("UNWIND [1.0] AS x RETURN stDevP(x)"),
            Vec::<String>::new()
        );
    }

    /// A kept `NEXT` stage never carries the statement's record: the
    /// lift lands on the top-level plan alone, so a stage boundary the
    /// fusion pass leaves in place holds an empty list while the
    /// statement's occurrences — the nested body's included — stay on
    /// the top.
    #[test]
    fn a_kept_next_stage_carries_no_record_of_its_own() {
        let plan = plan_of("CALL () { CREATE (:X {v: stdev_pop(1)}) } NEXT RETURN 1");
        assert_eq!(plan.authored_alias_calls.len(), 1);
        let nested = plan
            .next
            .as_ref()
            .expect("the unit CALL-ended stage is kept");
        assert!(
            nested.authored_alias_calls.is_empty(),
            "a nested stage never carries the statement's record"
        );
    }
}
