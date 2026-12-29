//! The plan cache's admission stages (ADR-0503), extracted from
//! `dispatch.rs` to keep that file under the repository's file-size
//! budget: the lookup stages, the under-guard hit admission, and the
//! insert. The admission *sequence* — where these stages sit among the
//! health gate, the parse and the plan gates, with the
//! insert-eligibility predicate beside its caller — lives in
//! `Connection::admit_statement` (`admission.rs`); this module owns what
//! each stage does.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use web_time::Instant;

use relate_front::validate::StatementPolicy;
use relate_parser::PreambleMode;

use super::Connection;
use crate::gate::ResultStamp;
use crate::plan_bytes::entry_bytes;
use crate::plan_cache::{EntryHandles, Extracted, HitPayload};
use crate::token_budget::PlanHold;
use crate::{Result, Value};

/// Whether this admission consults the plan cache (ADR-0503): the query
/// paths look up and insert; `explain_plan` bypasses both, so the plan
/// tree keeps spelling the statement as written (its seek lines' own
/// contract). `EXPLAIN`/`PROFILE`-prefixed statements need no bypass —
/// their templates carry the prefix, so they can never hit an entry, and
/// eligibility never inserts one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CacheUse {
    /// The normal query path: lookup, and insert when eligible.
    Query,
    /// The plan-tree path: no lookup, no insert.
    Bypass,
    /// The cache-hit inline route's probe (ADR-0663): stage 1 of the
    /// lookup only — the raw string, a map probe that cannot recurse
    /// with statement nesting. Stage 2's normalizer is part of the
    /// front: it walks the statement to its nesting depth (ADR-0257's
    /// cap the bound), the recursion the query worker's 64 MiB stack
    /// exists for — the probe never runs it on the caller's thread. A
    /// probe miss is the ordinary cold path: the worker's full admission
    /// re-runs every stage, including the normalizer, on its own stack.
    /// Probe-only: `admit_statement` is never called with it (the probe
    /// drops its cold tail instead of running it).
    RawProbe,
}

/// What the plan-cache lookup stages (ADR-0503) resolved to, before any
/// publication guard: stage 1 (the raw string) and stage 2 (the
/// auto-parameterized template) run without the guard — only the
/// footprint and epoch check needs it, and only a hit pays for it.
#[derive(Debug)]
pub(super) enum Lookup {
    /// A live entry, as the one hit payload ([`HitPayload`]: the entry's
    /// shared handles — template, lowered AST, compiled plan, token
    /// footprint and its stamps — and this statement's extracted literal
    /// values, all pointer clones of the entry's own storage, so stage 3
    /// never re-finds the entry and an eviction after the lookup cannot
    /// invalidate the hit; the values are the entry's own shared slice
    /// on a raw hit, the normalizer's fresh vector on a template hit).
    Hit(HitPayload),
    /// No entry yet, but the statement normalized cleanly: the insert
    /// seed.
    Miss(InsertSeed),
    /// No cache participation — a bypass, a reserved-prefix caller, or a
    /// non-cacheable statement: no lookup hit, and no insert later.
    Skip,
}

/// The insert seed a seed-bearing miss hands the uncached tail
/// (ADR-0503): the lookup's template, optional spliced statement text
/// (`None` when no literals were replaced and the caller's original text
/// parses directly), and the extracted literals (values and authored
/// spellings) — everything
/// [`Connection::publish_cache_entry`] needs beyond the admission's own
/// facts. A bypass or a skip carries no seed (`None`): no insert.
#[derive(Debug)]
pub(super) struct InsertSeed {
    pub(super) template: String,
    pub(super) rewritten: Option<String>,
    /// The extracted literals (ADR-0718): the insert's raw record
    /// remembers them so its raw hits never normalize. Shared: the
    /// compiled plan this seed produces runs with them too (its columns
    /// carry the placeholders), so the admission and the pending insert
    /// clone one Arc, not the slice.
    pub(super) extracted: Arc<[Extracted]>,
}

/// The effective parameters of a statement (ADR-0503): either borrowing
/// the caller's map directly when no auto-parameters were extracted, or
/// holding the merged map when literal extraction produced auto-parameters.
#[derive(Debug)]
pub(super) enum EffectiveParams {
    Caller,
    Merged(BTreeMap<String, Value>),
}

impl EffectiveParams {
    fn from_caller(params: &BTreeMap<String, Value>, extracted: &[Extracted]) -> Self {
        if extracted.is_empty() {
            Self::Caller
        } else {
            Self::Merged(effective_params(params, extracted))
        }
    }

    pub(super) fn as_map<'a>(
        &'a self,
        caller: &'a BTreeMap<String, Value>,
    ) -> &'a BTreeMap<String, Value> {
        match self {
            Self::Caller => caller,
            Self::Merged(merged) => merged,
        }
    }
}

/// What a cache hit resolved to (stage 3's outcome): the shared plan,
/// its stamp, the already-built effective parameter map — the caller
/// merges nothing, clones nothing — the hit's plan-cache outcome
/// (LABS-1120: which stage served, and whether admission re-planned), and
/// the entry's template, the key the execution's plan grade is recorded
/// against (ADR-0687 decision 6).
pub(super) struct CacheHit {
    pub(super) plan: crate::plan_coherence::AdmittedPlan,
    pub(super) stamp: ResultStamp,
    pub(super) effective: EffectiveParams,
    pub(super) outcome: crate::PlanCacheOutcome,
    pub(super) template: Arc<str>,
    pub(super) hop_bounds: Arc<[relate_parser::parser::ResolvedHopParam]>,
    pub(super) plan_facts: crate::plan_cache::PlanFacts,
}

/// The parameterized compile a cacheable miss executes and, when the
/// pool has room, retains. It carries the entry's own handles — the
/// template, AST, plan, footprint, stamps and statistics stamp as one
/// bundle, built once in [`Connection::compile_parameterized`] — so the
/// publish is a move, never a field-by-field transcription of a parallel
/// declaration: a new `EntryHandles` field rides through by construction.
pub(super) struct PendingCache {
    pub(super) handles: EntryHandles,
    pub(super) text: String,
    /// The seed's extracted literals (ADR-0718), moved: the raw record
    /// the publish builds remembers them.
    pub(super) extracted: Arc<[Extracted]>,
    pub(super) bytes: u64,
}

/// What ADR-0687's admission check decided for one cache hit — the
/// taxonomy the epoch, absent-name and footprint rules resolve to before
/// any work runs.
enum HitAdmission {
    /// Under safe mode, a schema-DDL epoch advance may have dropped a
    /// uniqueness constraint that admitted a single-node lookup (REL8-3443):
    /// evict the cache and fall back to uncached admission.
    Evict,
    /// No footprint token changed since the plan: serve it as carried.
    Serve,
    /// A footprint number changed with drift inside
    /// [`crate::plan_footprint::DRIFT_FACTOR`]: serve the plan and
    /// re-stamp the entry at the current generation — clean.
    Restamp,
    /// Wholesale change (the epoch moved), the per-key statistics the plan
    /// read changing (ADR-0700), a commit since an absent-name resolution,
    /// moved value-selectivity buckets (ADR-0712), or a dirty entry whose
    /// measured grade reached its factor (ADR-0687 decision 6): rebuild the
    /// plan from the carried AST.
    Replan { values_moved: bool },
    /// A footprint number changed with drift at or past the factor:
    /// serve the plan and mark the entry dirty — the plan grade decides a
    /// later re-plan (ADR-0687 decisions 5-6).
    MarkDirty,
}

impl Connection {
    /// The plan-cache lookup stages (ADR-0503): stage 1 — the raw string
    /// against each entry's last raw hit, no normalizer pass; stage 2 —
    /// the auto-parameterized template, the real key, from the
    /// lexer-level normalizer. Both run without the publication guard —
    /// only the footprint and epoch check of stage 3 needs it, and only a
    /// hit pays for it — and each lock section is a short data operation:
    /// the normalizer's tokenize runs between them, never under a lock.
    pub(super) fn cache_lookup(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        preview: relate_core::PreviewFeatures,
    ) -> Lookup {
        // A caller parameter map carrying the reserved prefix disables the
        // cache for the statement entirely — no stage, not even the raw
        // lookup: the caller can never collide with the engine's own
        // placeholder names, and a raw hit would otherwise serve a cached,
        // auto-parameterized plan beside a caller map the design excludes.
        if relate_parser::params_carry_reserved_prefix(params) {
            return Lookup::Skip;
        }
        // The consulting modes, every variant named — a fourth
        // `CacheUse` fails this match instead of silently falling into
        // a lookup stage (the module's own exhaustiveness convention).
        // The probe's arm (ADR-0663) is stage 1 only, never the
        // normalizing stage 2; a miss is `Skip`: for the probe that is
        // simply "cold" (its caller drops the tail), and the probe is
        // never the inserting path.
        match cache {
            // The plan-tree path: no lookup, no insert. The match owns
            // the bypass answer — one home, ahead of the guard above
            // only in position, never in effect (both return `Skip`).
            CacheUse::Bypass => Lookup::Skip,
            CacheUse::RawProbe => self
                .raw_lookup(cypher, params)
                .map_or(Lookup::Skip, Lookup::Hit),
            CacheUse::Query => {
                // Stage 1: the raw string.
                if let Some(raw) = self.raw_lookup(cypher, params) {
                    return Lookup::Hit(raw);
                }
                self.lookup_template(cypher, params, preview)
            }
        }
    }

    /// Stage 1 of the cache lookup: the raw string against each entry's
    /// last raw text — the one spelling of the raw lookup, shared by the
    /// query path and the probe's raw-only resolution (ADR-0663).
    fn raw_lookup(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
    ) -> Option<crate::plan_cache::HitPayload> {
        crate::plan_cache::lock(&self.inner).lookup_raw(cypher, params)
    }

    /// Stage 2 of the cache lookup: the auto-parameterized template.
    fn lookup_template(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        preview: relate_core::PreviewFeatures,
    ) -> Lookup {
        // Stage 2: the template, normalized without any lock held. The
        // participation rule (the reserved-prefix caller check above) is
        // decided here and only here — the front's normalize is a pure
        // mapping. Both declines are one guard-chain shape: a statement
        // the normalizer refuses as non-cacheable, and one whose payload
        // literal fails the value-depth bound (ADR-0462) — the uncached
        // tail compiles the original text and reports the error the
        // uncached run reports, never a silently over-deep value riding
        // the payload (REL8-1120).
        let relate_parser::NormalizeOutcome::Normalized(normalized) =
            relate_front::normalize_statement(cypher, preview)
        else {
            return Lookup::Skip;
        };
        // Release the plan-cache mutex immediately after probing the map,
        // before splicing or converting extracted literal values.
        let hit = crate::plan_cache::lock(&self.inner).find_template(&normalized.template, params);
        let rewritten = match (&hit, normalized.has_replacements()) {
            (None, true) => Some(normalized.splice_rewritten()),
            _ => None,
        };
        let (template, literals) = normalized.into_parts();
        let Some(extracted) = crate::plan_cache::extracted(literals) else {
            return Lookup::Skip;
        };
        match hit {
            Some(handles) => Lookup::Hit(HitPayload {
                handles,
                extracted,
                stage: crate::PlanCacheOutcome::HitTemplate,
            }),
            None => Lookup::Miss(InsertSeed {
                template,
                rewritten,
                extracted,
            }),
        }
    }

    /// Stage 3 of the cache lookup (ADR-0503, ADR-0687, ADR-0700), under
    /// the publication read guard: admit the plan the lookup carried — the
    /// full-invalidation epoch must match and, when the plan read the
    /// per-key statistics, the statistics epoch must match too; a
    /// footprint number changed since the plan is judged by its
    /// cardinality drift (inside the threshold the entry is re-stamped and
    /// serves clean, at or past it the entry is marked dirty and serves),
    /// and a dirty entry re-plans once its measured plan grade degraded —
    /// while an epoch mismatch, a statistics publication past the entry's
    /// stamp, or an absent-name commit re-plans from the carried AST
    /// (Neo4j's replan-on-stats-drift equivalent) — and run the admission
    /// gates on the resulting plan, per statement, exactly as a fresh one.
    /// The entry's handles were carried out of the lookup, so no re-find
    /// happens here and no eviction can fail the hit: the `Arc`s keep the
    /// plan valid past eviction, and freshness is the footprint, epoch,
    /// statistics and grade checks, not the entry's presence. Every
    /// plan-cache lock section is a short data operation — the re-plan
    /// runs between them, never under the lock (another connection's
    /// lookup must never queue behind a re-plan).
    pub(super) fn admit_from_cache(
        &self,
        handles: EntryHandles,
        stage: crate::PlanCacheOutcome,
        extracted: &[Extracted],
        params: &BTreeMap<String, Value>,
    ) -> Result<Option<CacheHit>> {
        let read = self.inner.read_guard()?;
        // The effective parameters: the caller's map plus this statement's
        // extracted literal values (Caller when no auto-parameters were extracted,
        // avoiding a BTreeMap clone on the hit path).
        let effective = EffectiveParams::from_caller(params, extracted);
        let effective_ref = effective.as_map(params);
        let stamps = crate::plan_coherence::PlanStamps::read_under_guard(&self.inner, &read);
        let current = stamps.generation;
        // The per-key statistics epoch (ADR-0700), read under the same
        // publication read guard the stamps were taken under.
        let key_stats_epoch_now = self.inner.graph.get(&read).key_stats_epoch();
        let stats_fresh = handles.stamp.key_stats_fresh(key_stats_epoch_now);
        let admission =
            self.decide_hit_admission(&read, &handles, stamps, stats_fresh, effective_ref);
        let EntryHandles {
            template,
            hop_bounds,
            query,
            mut plan,
            mut physical,
            footprint,
            churn,
            gate_facts,
            mut plan_facts,
            // The statistics stamp, dirty flag, grade and entry stamps were
            // already judged by `decide_hit_admission` above on the whole bundle.
            ..
        } = handles;
        // LABS-1120: the outcome starts as the lookup's hit flavor (the
        // payload's own typed value) and is overwritten only by a re-plan
        // below — the two facts that made this hit what it is, derived
        // once, here.
        let mut outcome = stage;
        let mut has_absent_tokens = footprint.absent;
        let stamp = match admission {
            HitAdmission::Evict => {
                crate::plan_cache::lock(&self.inner).clear();
                return Ok(None);
            }
            HitAdmission::Serve => {
                self.gates_classify_cached_under_guard(&read, &plan, effective_ref, gate_facts)?
            }
            HitAdmission::Restamp => {
                // The plan still serves and is clean: re-stamp the entry
                // at the current generation. The recorded numbers stay the
                // plan-time ones, so gradual drift accumulates.
                crate::plan_cache::lock(&self.inner).restamp(&template, &hop_bounds, current);
                self.gates_classify_cached_under_guard(&read, &plan, effective_ref, gate_facts)?
            }
            HitAdmission::MarkDirty => {
                // The drift reached the threshold: the plan still serves,
                // and the dirty mark is what the plan grade re-plans on
                // (ADR-0687 decisions 5-6).
                crate::plan_cache::lock(&self.inner).mark_dirty(&template, &hop_bounds, current);
                self.gates_classify_cached_under_guard(&read, &plan, effective_ref, gate_facts)?
            }
            HitAdmission::Replan { values_moved } => {
                // Rebuild from the carried AST against fresh stats; the
                // entry refreshes its plan, footprint, generation, epoch
                // and statistics stamp only if it is still present —
                // outside every lock. The plan and the footprint are read
                // under the same guard, so the counts are the ones this
                // re-plan was priced with, and the statistics stamp rides
                // out of that same planning call (a re-plan that read no
                // statistics records `None`, ADR-0700 decision 2).
                // A re-plan for moved values spends the template's budget;
                // the one that exhausts it plans from the distribution and
                // records no buckets (ADR-0712 decision 5).
                let churn = if values_moved {
                    churn.spent_one()
                } else {
                    churn
                };
                let pricing = if churn.volatile() {
                    crate::stats::ValuePricing::Distribution
                } else {
                    crate::stats::ValuePricing::FromValues
                };
                let (replanned, key_stats_epoch, stamp, gate_facts) = self
                    .plan_and_classify_under_guard(
                        &read,
                        (*query).clone(),
                        effective_ref,
                        pricing,
                        self.inner.resolved.safe_mode,
                    )?;
                let replanned = Arc::new(replanned);
                let footprint =
                    Arc::new(self.footprint_under_guard(&read, &replanned, effective_ref, pricing));
                has_absent_tokens = footprint.absent;
                let replanned_physical = self.compile_physical(&read, &replanned);
                plan_facts = crate::plan_cache::lock(&self.inner)
                    .update_plan(
                        &template,
                        &hop_bounds,
                        Arc::clone(&replanned),
                        replanned_physical.clone(),
                        footprint,
                        // The stamps read before the re-plan, so a commit or a
                        // publication landing while it was built moves past
                        // the entry and re-plans it once more.
                        crate::plan_coherence::EntryStamp::new(stamps, key_stats_epoch),
                        churn,
                        gate_facts,
                    )
                    .unwrap_or_else(|| crate::plan_cache::PlanFacts::derive(&replanned, &query));
                plan = replanned;
                physical = replanned_physical;
                outcome = crate::PlanCacheOutcome::Replan;
                stamp
            }
        };
        // The effective map rides out with the plan: the caller merges
        // nothing, clones nothing — the one derivation happened here. The
        // template and hop bounds ride out too: the execution that follows
        // records its plan grade against this entry (ADR-0687 decision 6).
        Ok(Some(CacheHit {
            plan: crate::plan_coherence::AdmittedPlan::with_physical(
                plan,
                crate::plan_coherence::PlanCoherence {
                    stamps,
                    has_absent_tokens,
                },
                physical,
            ),
            stamp,
            effective,
            outcome,
            template,
            hop_bounds,
            plan_facts,
        }))
    }

    /// Composed freshness and drift decision for one cache hit (ADR-0687,
    /// ADR-0700, ADR-0712), under the caller's publication read guard.
    /// Compile a cached [`relate_executor::PhysicalPlan`] against the current
    /// committed schema snapshot for the fresh-compile and re-plan paths.
    fn compile_physical(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        plan: &relate_planner::LogicalPlan,
    ) -> Option<Arc<relate_executor::PhysicalPlan>> {
        let graph: &relate_executor::Graph = self.inner.graph.get(read);
        let schema = graph.schema_snapshot_arc();
        relate_executor::try_compile_physical(plan, graph, &schema).map(Arc::new)
    }

    /// Evaluates the unconditional epoch/stats/grade checks first, serves
    /// immediately when no commit landed since compile and no value buckets
    /// are recorded (skipping `GraphPatternStats::new` and
    /// `lock_token_changes`), and otherwise checks value buckets, absent-name
    /// commits, and token-change drift.
    fn decide_hit_admission(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        handles: &EntryHandles,
        current_stamps: crate::plan_coherence::PlanStamps,
        stats_fresh: bool,
        effective_ref: &BTreeMap<String, Value>,
    ) -> HitAdmission {
        if handles.stamp.plan.epoch != current_stamps.epoch {
            return if self.inner.resolved.safe_mode {
                HitAdmission::Evict
            } else {
                HitAdmission::Replan {
                    values_moved: false,
                }
            };
        }
        if !stats_fresh || (handles.dirty && handles.grade.degraded()) {
            return HitAdmission::Replan {
                values_moved: false,
            };
        }
        if handles.footprint.buckets.is_empty()
            && handles.stamp.plan.generation == current_stamps.generation
        {
            return HitAdmission::Serve;
        }
        let stats = crate::stats::GraphPatternStats::new(self.inner.graph.get(read), effective_ref);
        if !handles.churn.volatile() && handles.footprint.values_moved(&handles.plan, &stats) {
            return HitAdmission::Replan { values_moved: true };
        }
        if handles.footprint.absent {
            return if handles.stamp.plan.generation == current_stamps.generation {
                HitAdmission::Serve
            } else {
                HitAdmission::Replan {
                    values_moved: false,
                }
            };
        }
        let newest_change = {
            let table = self.inner.lock_token_changes();
            handles.footprint.newest_change(&table)
        };
        if newest_change > handles.stamp.plan.generation {
            if handles.footprint.drift_past_threshold(&stats) {
                HitAdmission::MarkDirty
            } else {
                HitAdmission::Restamp
            }
        } else {
            HitAdmission::Serve
        }
    }

    /// Compile the rewritten statement once (ADR-0503). `None` when that
    /// compile fails: the caller plans the original text instead, and the
    /// statement stays uncached. The generation is read under the same
    /// publication guard as the plan.
    pub(super) fn compile_parameterized(
        &self,
        cypher: &str,
        preview: relate_core::PreviewFeatures,
        policy: StatementPolicy,
        params: &BTreeMap<String, Value>,
        seed: InsertSeed,
        started: Instant,
    ) -> Result<Option<ParameterizedCompile>> {
        let InsertSeed {
            template,
            rewritten,
            extracted,
        } = seed;
        let effective = EffectiveParams::from_caller(params, &extracted);
        let effective_ref = effective.as_map(params);
        let source = rewritten.as_deref().unwrap_or(cypher);
        // ADR-0699: the guarded front-end parse, the same helper the
        // uncached admission tail uses — a store-registered procedure
        // (ADR-0116 §10) is never shadowed by a compat-callables table
        // entry in the cached compile either. A failed compile (including
        // a guard health error) declines the cache: the uncached tail
        // re-runs every stage and reports the error there.
        let policy_safe_mode = policy.safe_mode;
        let Ok(parsed) = self.parse_with_store_predicate(source, preview, policy, effective_ref)
        else {
            return Ok(None);
        };
        let after_parse = Instant::now();
        let parse = after_parse.duration_since(started);
        let plan_started = after_parse;
        let read = self.inner.read_guard()?;
        // ADR-0687: the generation and the epoch are read together under
        // one guard, so the entry records one coherent pair. ADR-0700: the
        // statistics stamp comes out of the same planning call, read under
        // that guard before the plan is built.
        let stamps = crate::plan_coherence::PlanStamps::read_under_guard(&self.inner, &read);
        let plan_safe_mode = policy_safe_mode && parsed.preamble != PreambleMode::Explain;
        let Ok((plan, key_stats_epoch, stamp, gate_facts)) = self.plan_and_classify_under_guard(
            &read,
            parsed.query.clone(),
            effective_ref,
            crate::stats::ValuePricing::FromValues,
            plan_safe_mode,
        ) else {
            return Ok(None);
        };
        // ADR-0687: the footprint is captured under the same guard the
        // plan was compiled under, so its counts are the plan's own.
        let footprint = Arc::new(self.footprint_under_guard(
            &read,
            &plan,
            effective_ref,
            crate::stats::ValuePricing::FromValues,
        ));
        let coherence = crate::plan_coherence::PlanCoherence {
            stamps,
            has_absent_tokens: footprint.absent,
        };
        let plan_dur = plan_started.elapsed();
        let physical = self.compile_physical(&read, &plan);
        // The entry's handles, built once here: the template converted, a
        // fresh plan's dirty/grade defaults set (a re-plan or an insert
        // starts the grade over — ADR-0687 decision 6: the first graded
        // execution records the baseline).
        let hop_bounds: Arc<[relate_parser::parser::ResolvedHopParam]> =
            parsed.hop_param_bounds.into();
        let handles = EntryHandles::compiled(
            template.into(),
            hop_bounds,
            Arc::new(parsed.query),
            Arc::new(plan),
            physical,
            footprint,
            crate::plan_coherence::EntryStamp::new(stamps, key_stats_epoch),
            crate::plan_cache::ValueChurn::default(),
            gate_facts,
        );
        let bytes = entry_bytes(
            &handles.template,
            &handles.hop_bounds,
            &handles.query,
            &handles.plan,
            handles.physical.as_deref(),
            cypher,
            &extracted,
            &handles.footprint,
        );
        let admitted_plan = crate::plan_coherence::AdmittedPlan::with_physical(
            Arc::clone(&handles.plan),
            coherence,
            handles.physical.clone(),
        );
        Ok(Some(ParameterizedCompile {
            preamble: parsed.preamble,
            plan: admitted_plan,
            stamp,
            parse,
            plan_dur,
            stages: parsed.stages,
            effective,
            pending: PendingCache {
                handles,
                text: cypher.to_owned(),
                extracted,
                bytes,
            },
        }))
    }

    /// Publish a parameterized plan onto the cache. `hold` is the cache
    /// ledger's reservation; `None` when admission is off. The pending
    /// insert carries the entry's own handles, so the publish is a move.
    pub(super) fn publish_cache_entry(&self, pending: PendingCache, hold: Option<PlanHold>) {
        let PendingCache {
            handles,
            text,
            extracted,
            bytes: _,
        } = pending;
        let mut cache = crate::plan_cache::lock(&self.inner);
        cache.insert(crate::plan_cache::PlanCacheEntry {
            handles,
            raw: crate::plan_cache::RawStatement {
                text: text.into(),
                extracted,
            },
            hold,
        });
    }
}

/// One successful parameterized compile, before eligibility decides
/// whether it is the plan that runs.
pub(super) struct ParameterizedCompile {
    pub(super) preamble: PreambleMode,
    pub(super) plan: crate::plan_coherence::AdmittedPlan,
    pub(super) stamp: ResultStamp,
    pub(super) parse: Duration,
    pub(super) plan_dur: Duration,
    /// The rewritten statement's PARSE fine sub-split (LABS-1120) — the
    /// compile's own parse, riding like the coarse durations do.
    pub(super) stages: relate_front::ParseStages,
    pub(super) effective: EffectiveParams,
    pub(super) pending: PendingCache,
}

/// The statement's effective parameters (ADR-0503): the caller's map plus
/// the extracted `$__AUTO_*__` values — the one derivation shared by the
/// insert (which plans the rewritten text under it) and every hit (whose
/// gates, replan and dispatch must reconstruct exactly that set).
fn effective_params(
    params: &BTreeMap<String, Value>,
    extracted: &[Extracted],
) -> BTreeMap<String, Value> {
    let mut effective = params.clone();
    effective.extend(
        extracted
            .iter()
            .map(|literal| (literal.placeholder().to_owned(), literal.value.clone())),
    );
    effective
}
