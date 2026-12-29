//! The plan-only statement paths (ADR-0344, ADR-0773): `explain_plan`'s
//! tree and `classify`'s gate-classification result, both admitted and
//! rendered without executing — extracted from `mod.rs` so that module
//! keeps the query/transaction spine its doc describes and this one owns
//! the shared plan-only ladder: one worker dispatch, one epilogue, and the
//! two bodies that differ.

use std::collections::BTreeMap;

use super::cache::CacheUse;
use super::render::RenderFacts;
use super::Connection;
use crate::{CancelToken, QueryResult, Result, Value};

impl Connection {
    /// Plan a statement and return its plan tree (ADR-0344) without
    /// executing it — the `EXPLAIN` plan as a structured `PlanNode`, for
    /// callers that render it themselves: the CLI's terminal-width
    /// rendering, tooling, and the later `PROFILE` phases. Admission is
    /// [`Self::admit_statement`]'s one sequence (health and
    /// failed-transaction gates, parse, lower, plan, the compile-time
    /// gates) on the connection's 64 MiB worker (ADR-0259), never the
    /// caller's stack. No parameters are bound: a parameterised statement
    /// plans without values, exactly as `EXPLAIN` does (the
    /// parameter-completeness gate is the run's, ADR-0308). A statement
    /// that cannot be planned fails with the same typed error `EXPLAIN`
    /// reports, and a planned write leaves the graph untouched.
    pub fn explain_plan(&mut self, cypher: &str) -> Result<crate::PlanNode> {
        self.explain_plan_under(cypher, &CancelToken::new())
    }

    /// [`Self::explain_plan`] under `token`: the connection's statement
    /// deadline and cancel handle are armed over it, and the planning walks
    /// poll it (ADR-0979), so a plan-only statement is bounded like a
    /// running one.
    pub(super) fn explain_plan_under(
        &mut self,
        cypher: &str,
        token: &CancelToken,
    ) -> Result<crate::PlanNode> {
        let _armed = self.arm_polled_sources(token);
        let result = self.dispatch_plan_only(|conn| conn.plan_body(cypher, token));
        self.plan_only_epilogue(result, cypher, token)
    }

    /// Classify a statement without executing it (ADR-0773): the
    /// plan-derived query type ([`crate::QueryType`], ADR-0162/ADR-0332), the structured plan
    /// tree and the plan-time notifications (ADR-0363) of the statement
    /// **as sent** — the `EXPLAIN` run's result shape with no `EXPLAIN`
    /// keyword wrapped around the caller's text, so a syntax error echoes
    /// the caller's own statement with the caret at the caller's own
    /// column, exactly the text [`Self::query`] reports for it. This is
    /// the access gate's classifier: the MCP tools and the HTTP `READ`
    /// transaction gate through it before running a statement.
    ///
    /// Admission is [`Self::admit_statement`]'s one sequence on the
    /// connection's 64 MiB worker (ADR-0259), never the caller's stack —
    /// with `params` bound, so the plan is exactly the run's (a
    /// parameter-typed dynamic name is validated against the bound values,
    /// LABS-709). Every parsed preamble plans and never executes: a
    /// caller-typed `EXPLAIN` plans its inner statement, and a
    /// caller-typed `PROFILE` takes the same plan-only path — classifying
    /// `PROFILE CREATE (n)` leaves the graph untouched, like any planned
    /// write. A statement that cannot be planned fails with the same typed
    /// error [`Self::query`] reports.
    ///
    /// ```
    /// use std::collections::BTreeMap;
    /// use relate::{Database, QueryType, Value};
    ///
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    ///
    /// // A read classifies `r` and carries its plan tree.
    /// let classified = conn
    ///     .classify("MATCH (n:Person) RETURN n", BTreeMap::new())
    ///     .unwrap();
    /// assert_eq!(classified.header.query_type, QueryType::Read);
    /// assert!(classified.plan.is_some());
    ///
    /// // A PROFILE-prefixed write classifies as the write it wraps — and
    /// // never executes.
    /// let classified = conn
    ///     .classify("PROFILE CREATE (n:Person)", BTreeMap::new())
    ///     .unwrap();
    /// assert_eq!(classified.header.query_type, QueryType::Write);
    /// let count = conn
    ///     .query("MATCH (n:Person) RETURN count(n) AS c")
    ///     .unwrap();
    /// assert_eq!(count.rows[0][0], Value::Int(0));
    ///
    /// // A syntax error echoes the statement as sent, caret included —
    /// // the same text a plain run reports.
    /// let classified = conn
    ///     .classify("MATCH (n RETURN n", BTreeMap::new())
    ///     .unwrap_err()
    ///     .to_string();
    /// let ran = conn.query("MATCH (n RETURN n").unwrap_err().to_string();
    /// assert_eq!(classified, ran);
    /// assert!(!classified.contains("EXPLAIN"));
    /// ```
    pub fn classify(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
    ) -> Result<QueryResult> {
        self.classify_under(cypher, params, &CancelToken::new())
    }

    /// [`Self::classify`] under `token` (the [`Self::explain_plan_under`]
    /// shape): the gate classification the HTTP `READ` transaction and the
    /// MCP tools run is bounded by the statement deadline too.
    pub(super) fn classify_under(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
        token: &CancelToken,
    ) -> Result<QueryResult> {
        let _armed = self.arm_polled_sources(token);
        let result = self.dispatch_plan_only(|conn| conn.classify_body(cypher, &params, token));
        self.plan_only_epilogue(result, cypher, token)
    }

    /// The one worker dispatch of a plan-only body (`explain_plan`,
    /// `classify`): spawn the connection worker on first use, then run
    /// there (the `dispatch_query` shape: parse/lower/plan recurse
    /// proportionally to input nesting, so they run on the 64 MiB worker).
    /// Planning admits no read and reports no progress: the wait is
    /// untimed (ADR-0312), so no heartbeat is armed.
    #[cfg(not(target_arch = "wasm32"))]
    fn dispatch_plan_only<T: Send>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T> + Send,
    ) -> Result<T> {
        Self::run_on_worker(self.worker_slot(), || body(self), None)?
    }

    /// wasm32 has no threads. The host stack is whatever the environment gave us.
    #[cfg(target_arch = "wasm32")]
    fn dispatch_plan_only<T>(&mut self, body: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        body(self)
    }

    /// The one plan-only epilogue (`explain_plan`, `classify`): same
    /// epilogue as `run_cancellable` — a panicking worker may have left an
    /// explicit transaction's scratch in an unknown state; fail it like
    /// any other query error. Planning admits no read, so the health check
    /// always applies.
    fn plan_only_epilogue<T>(
        &mut self,
        result: Result<T>,
        statement: &str,
        token: &CancelToken,
    ) -> Result<T> {
        if result.is_err() {
            self.fail_txn();
        }
        self.inner.check_healthy()?;
        // ADR-0824: the one place a plan-only error learns its position.
        // A cancellation the statement deadline caused is its timeout.
        result.map_err(|mut error| {
            self.rewrite_deadline(token, &mut error);
            error.resolve_position(statement)
        })
    }

    /// The plan body, run on the connection's worker thread (ADR-0259):
    /// the one admission sequence, then the tree build — the estimates
    /// (ADR-0218) read from the store under a read guard, like the
    /// admission's own planning above. ADR-0503: this path bypasses the
    /// plan cache (no lookup, no insert) so the tree keeps spelling the
    /// statement as written — a cached, auto-parameterized plan would
    /// render `$__AUTO_*__` in its seek lines.
    fn plan_body(&mut self, cypher: &str, token: &CancelToken) -> Result<crate::PlanNode> {
        let params = BTreeMap::new();
        let admission = self.admit_running(
            cypher,
            &params,
            CacheUse::Bypass,
            web_time::Instant::now(),
            token,
        )?;
        let read = self.inner.read_guard()?;
        let stats = crate::stats::GraphPatternStats::new(self.inner.graph.get(&read), &params);
        Ok(crate::plan_node::plan_tree(&admission.facts.plan.logical, &stats).root)
    }

    /// The classify body, run on the connection's worker thread (the
    /// `plan_body` shape): the one admission sequence over the bare
    /// statement — the plan cache bypassed, so the tree keeps spelling the
    /// statement as written (ADR-0503) — then the plan-only EXPLAIN render
    /// for whatever preamble the parse classified. A `PROFILE` preamble
    /// included: classification plans the profiled statement through the
    /// same render, it never runs it.
    fn classify_body(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        token: &CancelToken,
    ) -> Result<QueryResult> {
        // Classification never runs the statement, so safe mode's shape
        // rules, which govern running, do not bind it: a shape they refuse
        // still reports its query type.
        let admission = self.bounded_planning(token, |conn| {
            conn.admit_waiving_safe_mode(cypher, params, CacheUse::Bypass, web_time::Instant::now())
        })?;
        self.explain_run(cypher, params, &RenderFacts::from(&admission))
    }
}
