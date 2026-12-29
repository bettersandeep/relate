//! Statement admission (ADR-0248, ADR-0259; the plan-cache stages and
//! the `Admission` bundle they produce, ADR-0503): the one admission
//! sequence every statement path enters — health and failed-transaction
//! gates, the plan-cache lookup stages, the parse-and-plan tail, the
//! admission gates — extracted from `dispatch.rs` so that module keeps
//! the reservation → dispatch epilogue its own doc describes and this
//! one owns everything before it. The cache itself lives in `cache.rs`,
//! the EXPLAIN/PROFILE render in `render.rs`.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use web_time::Instant;

use relate_front::parse_and_lower_statement_with_policy_and_params;
use relate_front::validate::StatementPolicy;
use relate_parser::PreambleMode;
use relate_planner::{is_database_admin_command, plan_contains_dynamic_operands, QueryType};

use super::cache::{CacheHit, CacheUse, EffectiveParams, InsertSeed, Lookup};
use super::reservation::PlanOrigin;
use super::Connection;
use crate::gate::ResultStamp;
use crate::plan_bytes::plan_bytes;
use crate::plan_cache::{Extracted, HitPayload, MAX_CACHED_STATEMENT_BYTES};
use crate::{CancelToken, Error, Result, Value};

/// What [`Connection::admit_statement`] resolves: the parsed preamble
/// mode plus the gated, classified logical plan — one bundle so
/// `run_query` and `explain_plan` share the single admission sequence —
/// the always-on PARSE / PLAN stage durations of the admission
/// (LABS-832), the first two arms of the phase split, and the statement's
/// clock: `started` (ADR-0221, one measurement around the whole
/// statement) and the commit-timing policy's opt-in flag, both read at
/// the top of the one admission sequence so every statement path — the
/// worker body and the ADR-0504 fast path — stamps identical timing.
/// The third arm — EXECUTE — is measured by the statement's dispatch (or
/// the EXPLAIN render), and the complete split is constructed only at the
/// stamping tail, where the result header takes it.
pub(super) struct Admission {
    pub(super) facts: AdmittedFacts,
    /// Where this plan came from and how its bytes are charged against the
    /// workspace pool.
    pub(super) origin: PlanOrigin,
}

/// The immutable execution facts of an admitted statement, borrowed by
/// dispatch and rendering without destructuring and reassembling fields.
pub(super) struct AdmittedFacts {
    /// ADR-0221: one measurement around the whole statement body —
    /// parse, plan, gates, dispatch — stamped onto every result.
    pub(super) started: Instant,
    /// The commit-timing policy's opt-in flag (the write path derives
    /// its parse instant from `started` under this flag; LABS-832's
    /// always-on split lives in the `parse`/`plan` durations instead).
    /// Carrying the flag rather than a second instant holds the
    /// invariant `t_parse == started` by construction.
    pub(super) timing_on: bool,
    /// The statement preamble. `EXPLAIN` and `PROFILE` are mutually
    /// exclusive — the parser rejects a second one — so the admission
    /// carries one mode. Either non-execute mode renders instead of
    /// inserting a cache entry, and a hit is always [`PreambleMode::Execute`].
    pub(super) preamble: PreambleMode,
    /// The plan-derived administration fact, resolved once at admission
    /// (ADR-0116 §2): the EXPLAIN arm, the PROFILE epilogue, the dispatch
    /// target selection and the notification view all read this one value
    /// instead of re-deriving it from the plan.
    pub(super) admin: bool,
    /// The admitted plan paired with its coherence stamps (ADR-0503).
    pub(super) plan: crate::plan_coherence::AdmittedPlan,
    pub(super) stamp: ResultStamp,
    /// The admission's measured timing facts (LABS-832 + LABS-1120) as the
    /// one carrier — the PARSE / PLAN durations, the fine sub-split and
    /// the plan-cache outcome — never loose same-typed fields beside it,
    /// so the facts cannot drift between shapes on the way to the
    /// stamping tail.
    pub(super) timing: crate::phase_timing::AdmissionTiming,
    /// ADR-0503: the statement's effective parameters — either borrowing
    /// the caller's own map or holding the merged auto-parameter map.
    pub(super) effective: EffectiveParams,
    /// The statement's extracted literals (ADR-0718), whose authored
    /// spellings the naming path substitutes; empty on every
    /// original-text compile (such a plan never carries a placeholder —
    /// the reserved-prefix caller check excludes the one spelling that
    /// could, and an empty list substitutes nothing, so no `None` variant
    /// is needed). Shared from the cache channel that already carried
    /// them.
    pub(super) extracted: Arc<[Extracted]>,
    /// Precomputed post-explain gates facts for the admitted plan.
    pub(super) post_explain: crate::plan_cache::PostExplainFacts,
    /// Pre-rewrite notification inputs captured at admission when this
    /// statement will render notifications; empty otherwise.
    pub(super) pre_rewrite_notices: crate::statement_notifications::PreRewriteNotices,
}

/// Admission-resolved metadata bundled into one carrier for
/// [`AdmittedFacts::stage`].
struct AdmittedMetadata {
    timing: crate::phase_timing::AdmissionTiming,
    effective: EffectiveParams,
    extracted: Arc<[Extracted]>,
    post_explain: crate::plan_cache::PostExplainFacts,
    pre_rewrite_notices: crate::statement_notifications::PreRewriteNotices,
}

impl AdmittedFacts {
    /// The one `AdmittedFacts` construction (ADR-0503): derives `admin` once
    /// from `plan.logical` (ADR-0116 §2) so both admission paths — cache hits
    /// and the uncached tail — share one spelling and cannot drift.
    fn stage(
        clocks: AdmitClocks,
        preamble: PreambleMode,
        plan: crate::plan_coherence::AdmittedPlan,
        stamp: ResultStamp,
        meta: AdmittedMetadata,
    ) -> Self {
        let admin = is_database_admin_command(&plan.logical);
        Self {
            started: clocks.started,
            timing_on: clocks.timing_on,
            preamble,
            admin,
            plan,
            stamp,
            timing: meta.timing,
            effective: meta.effective,
            extracted: meta.extracted,
            post_explain: meta.post_explain,
            pre_rewrite_notices: meta.pre_rewrite_notices,
        }
    }

    /// Effective parameter map for this statement: the merged auto-parameter
    /// map when present, otherwise the caller's undisturbed map.
    pub(super) fn params<'a>(
        &'a self,
        caller: &'a BTreeMap<String, Value>,
    ) -> &'a BTreeMap<String, Value> {
        self.effective.as_map(caller)
    }
}

impl Connection {
    /// The one statement-admission sequence (ADR-0259): the health gate,
    /// the failed-transaction gate, parse + front-end lowering, then the
    /// plan gates and classification — and the statement's clock, armed
    /// at the top so `started` covers every stage below (ADR-0221).
    /// `run_query` and `explain_plan`'s worker body both enter here — one
    /// canonical entry, so no statement path can skip a gate. Errors
    /// surface through the caller's usual epilogue (the transaction fails
    /// there).
    pub(super) fn admit_statement(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
    ) -> Result<Admission> {
        self.admit_under(
            cypher,
            params,
            cache,
            started,
            SafeRules::Enforce,
            RenderIntent::IfPreamble,
        )
    }

    /// [`Self::admit_statement`] for a statement that runs under `token`
    /// (ADR-0979): the token is armed for the admission's walks only — never
    /// for execution, whose runtime walks must not read a pruned result —
    /// and a cancellation observed during admission fails it here, before
    /// any consumer sees the admission. The one admission every running
    /// statement enters: the worker body, a stale-plan retry and the
    /// asserted-stack fast path.
    pub(super) fn admit_running(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
        token: &CancelToken,
    ) -> Result<Admission> {
        self.bounded_planning(token, |conn| {
            conn.admit_statement(cypher, params, cache, started)
        })
    }

    /// Run `plan` — an admission or a plan-only body, anything that parses,
    /// lowers, binds and plans — with `token` armed as the thread's planning
    /// poll (ADR-0979). The cancellation is checked before the result is
    /// surfaced: a walk pruned mid-plan can leave an error of its own (a
    /// half-built plan failing validation), which must not mask the
    /// statement's cancellation or timeout.
    pub(super) fn bounded_planning<T>(
        &mut self,
        token: &CancelToken,
        plan: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let _planning = relate_core::arm_planning_poll(token);
        let planned = plan(self);
        relate_core::check_planning()?;
        planned
    }

    /// [`Self::admit_statement`] with safe mode's shape rules waived, for
    /// the plan-only caller that never runs the statement
    /// ([`Self::classify`]): the rules govern what runs, so a shape they
    /// refuse still plans, gates and classifies.
    pub(super) fn admit_waiving_safe_mode(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
    ) -> Result<Admission> {
        self.admit_under(
            cypher,
            params,
            cache,
            started,
            SafeRules::Waive,
            RenderIntent::Always,
        )
    }

    fn admit_under(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
        rules: SafeRules,
        render: RenderIntent,
    ) -> Result<Admission> {
        match self.admit_prefix(cypher, params, cache, started)? {
            Prefix::Hit(admission) => Ok(admission),
            Prefix::Cold {
                preview,
                tail,
                clocks,
            } => self.admit_uncached(cypher, params, preview, tail, clocks, rules, render),
        }
    }

    /// [`Self::admit_statement`]'s non-recursive half (ADR-0663): the
    /// clock, health and failed-transaction gates, the preview read, and
    /// the cache lookup with the hit admission — every stage that cannot
    /// recurse with statement nesting (a hit carries no front, ADR-0651;
    /// the parse-bearing tail is what the query worker exists for, its
    /// nesting cap tuned for the worker's stack). Shared by
    /// [`Self::admit_statement`] and the cache-hit inline route's probe
    /// ([`Self::admit_hit_only`]), so no admission gate can run on one
    /// path and be missed on the other.
    fn admit_prefix(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
    ) -> Result<Prefix> {
        // The clock is the caller's input, armed before the first gate so
        // the ADR-0221 total covers admission itself: `started` for every
        // result. A caller retrying a statement passes the first
        // attempt's clock so the caller-visible total spans both attempts
        // (REL8-1120).
        // The commit-timing window opens with the statement; the flag is
        // the policy opt-in, and the write path derives the instant from
        // `started` under it — no second clock reading exists.
        let timing_on = self.inner.timing_on.load(Ordering::Relaxed);
        self.inner.check_healthy()?;
        // The failed-transaction gate: the one spelling of the refusal
        // (txn.rs), every statement path's own.
        if let Some(txn) = self.txn.open() {
            txn.refuse_if_failed()?;
        }
        // ADR-0371: the store's RELATE_PREVIEW-resolved set threads
        // into the parse -- a gated preview construct (CIP-278 COMBINE)
        // fails closed with the authored disabled-feature error here,
        // before anything of it plans or executes. Frozen on `Shared` at open,
        // so admission reads it directly without acquiring a publication read guard.
        let preview = self.inner.resolved.preview.features();
        // ADR-0503: the lookup decides only the uncached tail's seed —
        // every variant named, so a variant added later fails to compile
        // here instead of silently falling into a catch-all. A hit stages
        // its admission directly in [`Self::admit_hit`] and returns it; a
        // miss seeds the insert; a skip enters the tail with no seed. One
        // tail call serves the last two alike.
        let clocks = AdmitClocks { started, timing_on };
        let tail = match self.cache_lookup(cypher, params, cache, preview) {
            Lookup::Hit(hit) => {
                // The cache-hit inline route's containment rule
                // (ADR-0663, widened with ADR-0718): precomputed on the
                // entry's handles. A probe hit that fails is the probe's
                // cold — the worker's full admission re-runs every stage
                // and serves the hit on its own stack. A probe hit that
                // passes is the inline route's own (the observable the
                // route's tests read); a query-mode hit below is the
                // worker's and counts nothing.
                if cache == CacheUse::RawProbe && !hit.handles.inline_safe() {
                    return Ok(Prefix::Cold {
                        preview,
                        tail: UncachedTail::Bypassed,
                        clocks,
                    });
                }
                match self.admit_hit(cypher, params, hit, clocks)? {
                    Some(admission) => {
                        // A probe hit that passed the rule AND admitted
                        // is the inline route's own — the observable the
                        // route's tests read. A query-mode hit is the
                        // worker's and counts nothing; a literal-shape
                        // rejection below never ran inline and counts
                        // nothing either.
                        #[cfg(all(test, not(target_arch = "wasm32")))]
                        if cache == CacheUse::RawProbe {
                            self.hit_inline_statements += 1;
                        }
                        return Ok(Prefix::Hit(admission));
                    }
                    None => UncachedTail::RejectedHit,
                }
            }
            Lookup::Miss(seed) => UncachedTail::SeededMiss(seed),
            Lookup::Skip => UncachedTail::Bypassed,
        };
        Ok(Prefix::Cold {
            preview,
            tail,
            clocks,
        })
    }

    /// The cache-hit inline route's probe (ADR-0663): the admission
    /// prefix with the probe's cache mode — stage 1 of the lookup only,
    /// never the normalizing stage 2, whose recursion belongs to the
    /// query worker's stack — answering only a raw hit the prefix's
    /// containment check admitted. Everything cold or declined returns
    /// `None` and stays the query worker's, its parse recursion the
    /// thing the worker's 64 MiB stack exists for. The prefix is the
    /// one shared spelling: no admission stage can run on one path and
    /// be missed on the other.
    // The cache-hit fast path is the native query worker's; wasm32 runs
    // every statement inline.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn admit_hit_only(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        started: Instant,
    ) -> Result<Option<Admission>> {
        match self.admit_prefix(cypher, params, CacheUse::RawProbe, started)? {
            Prefix::Hit(admission) => Ok(Some(admission)),
            // A `Cold` here is every declined outcome alike — a raw
            // miss, a bypass, a reserved-prefix caller map, a hit the
            // containment rule refused, or a hit rejected for
            // literal-shape safety — and the probe drops the tail: the
            // worker's own admission re-runs every stage and reports
            // whatever the uncached run reports.
            Prefix::Cold { .. } => Ok(None),
        }
    }

    /// The cache-hit admission path (ADR-0503 stage 3): the entry's
    /// handles ride out of the lookup, so an eviction after it cannot
    /// fail the hit (the Arcs keep the plan valid; freshness is the
    /// footprint, epoch and grade checks under the guard), and the caller
    /// receives the already-merged effective map (it merges nothing). The
    /// lookup was the whole PARSE window, so the fine sub-split stamps the
    /// true zero and the outcome explains it; the hit verification below
    /// (the value-dependent class set, [`plan_has_bound_value_dependent_site`])
    /// runs inside the PLAN window —
    /// armed before it, closed after — so its cost stays measured in the
    /// coarse `plan` duration, never hidden from the envelope.
    fn admit_hit(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        hit: HitPayload,
        clocks: AdmitClocks,
    ) -> Result<Option<Admission>> {
        let (parse, plan_started) = if hit.stage == crate::PlanCacheOutcome::HitRawFastPath {
            (Duration::ZERO, clocks.started)
        } else {
            let after_parse = Instant::now();
            (after_parse.duration_since(clocks.started), after_parse)
        };
        // The extracted literals stay the hit payload's own Arc — handed
        // to the admission below, never echoed through the CacheHit (the
        // caller already owned what the echo would return).
        let extracted = Arc::clone(&hit.extracted);
        let Some(CacheHit {
            plan,
            stamp,
            effective,
            outcome,
            template,
            hop_bounds,
            plan_facts,
        }) = self.admit_from_cache(hit.handles, hit.stage, &extracted, params)?
        else {
            return Ok(None);
        };
        if outcome != hit.stage {
            self.inner
                .has_pending_key_stats
                .store(true, Ordering::Release);
        }
        if hit.stage != crate::PlanCacheOutcome::HitRawFastPath {
            crate::plan_cache::lock(&self.inner).note_raw(
                &template,
                &hop_bounds,
                cypher,
                &extracted,
            );
        }
        // A shared plan was compiled for one literal value. The five
        // value-dependent classes that survive to a hit each have exactly
        // one owner — the bound float/integer site and the UNWIND/FOR
        // element binding (REL8-2618), the typed-builtin argument a
        // parameter or a value-pinned alias feeds (REL8-2835), and the
        // subscript over a value-decided list (ADR-0789), are vetoed
        // here by the one targeted check below, and the bound-list
        // type-analysis class is tripped by dispatch's optimistic-hit
        // retry — while every other class the front could reject on
        // values is closed before this point.
        // ADR-0651 §Decision is the one ledger: it names every class and
        // its owner (the insert gate, the typed auto-parameter names, the
        // constructor guard, the normalizer's depth cap and the payload
        // boundary's guard close the rest).
        let literal_rejected = relate_planner::plan_has_bound_value_dependent_site_with_sites(
            &plan.logical,
            plan_facts.hit_veto_sites,
            effective.as_map(params),
        );
        if literal_rejected {
            // LABS-1120: the hit was rejected for literal-shape safety —
            // the statement runs an original compile, so no cached plan
            // served it: the outcome reports the miss that the run was.
            // (The rejection itself never reaches a result: a statement
            // whose literals fail the shape rules fails its own original
            // compile too, and an admission failure carries no result
            // header.) `None` is the rejection; the tail decision is the
            // caller's — it owns every uncached tail alike.
            return Ok(None);
        }
        Ok(Some(Admission {
            facts: AdmittedFacts::stage(
                clocks,
                PreambleMode::Execute,
                plan,
                stamp,
                AdmittedMetadata {
                    timing: crate::phase_timing::AdmissionTiming {
                        parse,
                        plan: plan_started.elapsed(),
                        stages: relate_front::ParseStages::ZERO,
                        plan_cache: outcome,
                    },
                    effective,
                    extracted,
                    post_explain: plan_facts.post_explain,
                    pre_rewrite_notices: crate::statement_notifications::PreRewriteNotices::default(
                    ),
                },
            ),
            origin: PlanOrigin::Hit {
                template,
                hop_bounds,
            },
        }))
    }

    /// The uncached admission tail (ADR-0259's parse-and-plan stages, with
    /// ADR-0503's parameterized compile): a seed-bearing miss compiles the
    /// rewritten statement once and, when that plan is eligible, that is
    /// the plan that runs. The cache insert itself waits until the
    /// statement has reserved workspace. Anything that does not
    /// participate — or whose rewritten compile fails — compiles the
    /// original text once.
    #[allow(clippy::too_many_arguments)]
    fn admit_uncached(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        preview: relate_core::PreviewFeatures,
        tail: UncachedTail,
        clocks: AdmitClocks,
        rules: SafeRules,
        render: RenderIntent,
    ) -> Result<Admission> {
        self.inner
            .has_pending_key_stats
            .store(true, Ordering::Release);
        let cache = tail.outcome();
        let safe_mode = self.inner.resolved.safe_mode && rules == SafeRules::Enforce;
        let (unique_node_keys, safe_epoch) = if safe_mode {
            let read = self.inner.read_guard()?;
            let epoch =
                crate::plan_coherence::PlanStamps::read_under_guard(&self.inner, &read).epoch;
            let keys: Vec<relate_front::validate::UniqueNodeKey> = self
                .inner
                .graph
                .get(&read)
                .named_constraints()
                .into_iter()
                .filter(|c| !c.relationship && !c.properties.is_empty() && c.enforces_uniqueness())
                .map(|c| relate_front::validate::UniqueNodeKey {
                    label: c.label,
                    properties: c.properties,
                })
                .collect();
            (Arc::from(keys), Some(epoch))
        } else {
            (Arc::from([]), None)
        };
        let policy = StatementPolicy {
            safe_mode,
            max_traversal_depth: self.inner.resolved.max_traversal_depth,
            unique_node_keys,
        };
        if let UncachedTail::SeededMiss(seed) = tail {
            if let Some(admission) = self.seeded_admission(
                cypher,
                preview,
                policy.clone(),
                params,
                seed,
                clocks,
                safe_epoch,
            )? {
                return Ok(admission);
            }
        }
        // ADR-0699: the guarded front-end parse — the store predicate is
        // the helper's, so a store-registered procedure is never shadowed
        // by a compat-callables table entry.
        let parsed = self
            .parse_with_store_predicate(cypher, preview, policy, params)
            .map_err(|refusal| {
                self.refusal_or_access_mode(cypher, preview, params, safe_mode, refusal)
            })?;
        let after_parse = Instant::now();
        let parse = after_parse.duration_since(clocks.started);
        let plan_started = after_parse;
        let mode = parsed.preamble;
        let pre_rewrite_notices = render.capture_pre_rewrite_notices(mode, &parsed.query);
        // LABS-832: the PLAN phase — binding, logical planning and the
        // admission classification, measured always-on. ADR-1009: safe mode's
        // whole-store-write provenance check runs inside planner validation
        // (waived for `EXPLAIN` and `classify`, matching the front-end rules).
        let plan_safe_mode = safe_mode && mode != PreambleMode::Explain;
        let (admitted_plan, stamp) = self
            .plan_gate_classify(parsed.query, params, plan_safe_mode)
            .map_err(|refusal| {
                self.refusal_or_access_mode(cypher, preview, params, plan_safe_mode, refusal)
            })?;
        let plan_dur = plan_started.elapsed();
        let bytes = plan_bytes(&admitted_plan.logical);
        let post_explain = crate::plan_cache::PostExplainFacts::from_plan(&admitted_plan.logical);
        Ok(Admission {
            facts: AdmittedFacts::stage(
                clocks,
                mode,
                admitted_plan,
                stamp,
                AdmittedMetadata {
                    timing: crate::phase_timing::AdmissionTiming {
                        parse,
                        plan: plan_dur,
                        stages: parsed.stages,
                        plan_cache: cache,
                    },
                    effective: EffectiveParams::Caller,
                    extracted: Arc::from([]),
                    post_explain,
                    pre_rewrite_notices,
                },
            ),
            origin: PlanOrigin::Statement(bytes),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn seeded_admission(
        &self,
        cypher: &str,
        preview: relate_core::PreviewFeatures,
        policy: StatementPolicy,
        params: &BTreeMap<String, Value>,
        seed: InsertSeed,
        clocks: AdmitClocks,
        safe_epoch: Option<u64>,
    ) -> Result<Option<Admission>> {
        let Some(compiled) =
            self.compile_parameterized(cypher, preview, policy, params, seed, clocks.started)?
        else {
            return Ok(None);
        };
        // If a concurrent schema DDL advanced the epoch between snapshotting
        // safe-mode constraints and planning, decline caching so a dropped
        // uniqueness constraint can never be stamped as fresh.
        if safe_epoch.is_some_and(|epoch| compiled.plan.coherence.stamps.epoch != epoch) {
            return Ok(None);
        }
        let hop_bounds_use_auto_param = compiled
            .pending
            .handles
            .hop_bounds
            .iter()
            .any(|b| relate_parser::name_is_auto_parameter(&b.name));
        let seed_extracted = Arc::clone(&compiled.pending.extracted);
        let post_explain = compiled.pending.handles.plan_facts.post_explain.clone();
        // Seeded cache misses come only from `CacheUse::Use` callers, never
        // from unconditional-render `classify` (`CacheUse::Bypass`).
        let pre_rewrite_notices = RenderIntent::IfPreamble
            .capture_pre_rewrite_notices(compiled.preamble, &compiled.pending.handles.query);
        let admission = Admission {
            facts: AdmittedFacts::stage(
                clocks,
                compiled.preamble,
                compiled.plan,
                compiled.stamp,
                AdmittedMetadata {
                    timing: crate::phase_timing::AdmissionTiming {
                        parse: compiled.parse,
                        plan: compiled.plan_dur,
                        stages: compiled.stages,
                        plan_cache: crate::PlanCacheOutcome::Miss,
                    },
                    effective: compiled.effective,
                    extracted: seed_extracted,
                    post_explain,
                    pre_rewrite_notices,
                },
            ),
            origin: PlanOrigin::Cacheable(Box::new(compiled.pending)),
        };
        Ok(
            cache_insert_eligible(&admission, cypher, hop_bounds_use_auto_param)
                .then_some(admission),
        )
    }

    /// ADR-0699: the one front-end parse with the store predicate, shared
    /// by the uncached admission tail and the plan-cache compile, so a
    /// procedure the store registered (ADR-0116 §10) is never shadowed by
    /// a compat-callables table entry and neither site re-derives the
    /// pairing by hand. The publication read guard covers the cheap
    /// per-entry registry probe only — never the parse itself (the
    /// tokenize/parse stage runs between lock sections), so commit
    /// publication, follow reload and checkpoint writes are not blocked
    /// by a statement's parse. A registration racing the snapshot takes
    /// effect at the next statement's parse. Each caller keeps its own
    /// error policy around the call (`?` in the admission tail, the
    /// swallow-to-uncached `let … else` in the cache compile).
    pub(super) fn parse_with_store_predicate(
        &self,
        cypher: &str,
        preview: relate_core::PreviewFeatures,
        policy: StatementPolicy,
        params: &BTreeMap<String, Value>,
    ) -> Result<relate_front::LoweredStatement> {
        let snapshot = {
            let read = self.inner.read_guard()?;
            // The guard-held facade exposes the registry probe directly
            // (GraphCell -> LiveQuery -> the engine -> Graph), so the
            // helper reads it without the explicit `graph()` accessor.
            relate_front::compat_callables::registration_snapshot(&|name| {
                self.inner.graph.get(&read).has_procedure(name)
            })
        };
        parse_and_lower_statement_with_policy_and_params(cypher, preview, policy, params, &|name| {
            relate_front::compat_callables::registered_in(name, snapshot)
        })
    }

    /// The error a failed parse-and-lower answers with. Safe mode's shape
    /// rules run inside the front, ahead of the plan and its gates, so a
    /// statement that writes and breaks a rule (`CREATE (n)`) is refused
    /// by policy before the session's access mode is asked. This asks
    /// it: when safe mode is on, the statement parses without the rules
    /// and its plan writes on a session that may not, the access-mode
    /// refusal replaces the policy's. Every other refusal, a real syntax
    /// error included, is returned as it came. Error path only: a
    /// statement that parses pays nothing here.
    fn refusal_or_access_mode(
        &self,
        cypher: &str,
        preview: relate_core::PreviewFeatures,
        params: &BTreeMap<String, Value>,
        safe_mode: bool,
        refusal: Error,
    ) -> Error {
        if !safe_mode {
            return refusal;
        }
        let unsafened = StatementPolicy::unsafened(self.inner.resolved.max_traversal_depth);
        self.parse_with_store_predicate(cypher, preview, unsafened, params)
            .ok()
            .and_then(|parsed| self.write_access_refusal(parsed.query, params))
            .unwrap_or(refusal)
    }
}

/// Whether an admission enforces safe mode's shape rules. Only a statement
/// that is planned and never run waives them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SafeRules {
    Enforce,
    Waive,
}

/// Whether the caller of admission will render statement notifications
/// regardless of the parsed preamble (`classify` renders bare statements;
/// normal runs render only on `EXPLAIN`/`PROFILE`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderIntent {
    IfPreamble,
    Always,
}

impl RenderIntent {
    fn capture_pre_rewrite_notices(
        self,
        preamble: PreambleMode,
        query: &relate_ir::Query,
    ) -> crate::statement_notifications::PreRewriteNotices {
        if self == Self::Always || preamble != PreambleMode::Execute {
            crate::statement_notifications::PreRewriteNotices::collect(query)
        } else {
            crate::statement_notifications::PreRewriteNotices::default()
        }
    }
}

/// The clock facts `admit_statement` arms before its first gate, bundled
/// so they thread to the uncached tail and the one construction as one
/// named carrier — the connection module's convention for stage
/// hand-offs (`DispatchCtx`, `TxnRun`) — instead of loose same-typed
/// positionals whose swap would compile (found in review).
#[derive(Clone, Copy)]
struct AdmitClocks {
    started: Instant,
    timing_on: bool,
}

/// The admission prefix's resolution (ADR-0663): a hit that admitted —
/// the statement can run now, nothing recursive ran and none will — or
/// the cold tail with the facts [`Connection::admit_uncached`] needs.
/// Modelled as exactly the reachable states, the `UncachedTail`
/// convention: a nullable `Admission` beside a tail would compile but
/// cannot occur (a hit never reaches the tail).
enum Prefix {
    Hit(Admission),
    Cold {
        preview: relate_core::PreviewFeatures,
        tail: UncachedTail,
        clocks: AdmitClocks,
    },
}

/// The cache lookup's resolution for the uncached tail (LABS-1120),
/// modelled as exactly the reachable states — never a nullable pair, in
/// which a seed beside a non-`Miss` outcome would compile but cannot
/// occur: only a seed-bearing miss carries a seed; a hit rejected for
/// literal-shape safety and a bypass both compile the original text with
/// no insert.
enum UncachedTail {
    /// A seed-bearing miss (ADR-0503 stage 2): the tail compiles the
    /// rewritten statement, and when eligible that plan runs and inserts.
    SeededMiss(InsertSeed),
    /// A hit rejected for literal-shape safety: the original text
    /// compiles, nothing inserts — no cached plan served, so the outcome
    /// is `miss`.
    RejectedHit,
    /// The cache was not consulted (the plan-tree bypass, a caller
    /// parameter map carrying the reserved prefix, a non-cacheable
    /// statement): the original text compiles, nothing inserts.
    Bypassed,
}

impl UncachedTail {
    /// The plan-cache outcome the tail stamps.
    fn outcome(&self) -> crate::PlanCacheOutcome {
        match self {
            Self::SeededMiss(_) | Self::RejectedHit => crate::PlanCacheOutcome::Miss,
            Self::Bypassed => crate::PlanCacheOutcome::Bypassed,
        }
    }
}

/// ADR-0503's insert eligibility, read from the finished admission — the
/// one predicate that owns every exclusion, so "what gets cached?" has
/// one home: no `EXPLAIN`/`PROFILE` preamble, the statement text within
/// [`MAX_CACHED_STATEMENT_BYTES`] (the memory bound), a read-classified
/// statement (`r`, and not write-routed — an ontology write procedure can
/// classify `r`). The session's conservative exclusions (research note §7)
/// ride the classification itself: the planner folds a writing
/// `CALL { … }` body, a `CALL { … } IN TRANSACTIONS` (ADR-0820) and a
/// `FOREACH` as writes, so none can classify `r` — the exclusion is
/// enforced where it is owned, never re-encoded here.
/// Writes never insert; a write's commit advances the generation and stamps
/// the tokens it changed, so a reader whose footprint reads one re-decides
/// at that stamp, not every reader re-planning. One more exclusion, found
/// in review: a plan carrying a **dynamic name operand** (dynamic label or
/// property key) never inserts — the front validates such operands against
/// bound *values* at lowering time (LABS-709, with a content half an empty
/// or null-byte name beyond its type half), and a hit skips lowering, so
/// caching it would let a later statement's values escape that admission
/// check. Such statements stay uncached, never silently unvalidated. A plan
/// whose variable-length hop bound resolved from a synthetic auto-parameter
/// never inserts either (REL8-3435); caller-named hop bounds are keyed on the
/// cache entry so repeated depths reuse the plan safely.
pub(super) fn cache_insert_eligible(
    admission: &Admission,
    cypher: &str,
    hop_bounds_use_auto_param: bool,
) -> bool {
    admission.facts.preamble == PreambleMode::Execute
        && cypher.len() <= MAX_CACHED_STATEMENT_BYTES
        && admission.facts.stamp.qtype == QueryType::Read
        && !admission.facts.stamp.write_route
        && !plan_contains_dynamic_operands(&admission.facts.plan.logical)
        && !hop_bounds_use_auto_param
}
