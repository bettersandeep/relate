//! The whole-population entity-count snapshot the GRAPH COUNTS payload
//! serves — a read-side presentation seam over the count bundle
//! (`count_state.rs` keeps the state, its bumps, rebuilds and probes, per
//! ADR-0387's one-module decision, and the family's one window
//! `windowed_read` — this sibling adds no state of its own). One module
//! owns the whole snapshot: collect (through the shared window), resolve
//! (the interner's one id→text lookup, per id), order (by name), and the
//! bounded retry — the `degree_stats.rs` shape of a sibling that reads
//! maintained state without owning it. The snapshot carries the exact
//! live node and relationship totals and one count per label and per
//! relationship type carrying live entities; no scan, no walk, no new
//! bookkeeping.

use relate_names::LabelId;

use super::count_state::CountProbe;

/// How many guarded read attempts one GRAPH COUNTS entity-count read makes
/// before the call fails: an attempt declines only while a commit is
/// mid-apply, so the budget only runs out against a stuck writer — and a
/// stuck writer must fail the read rather than hang it.
const ENTITY_COUNTS_READ_ATTEMPTS: usize = 128;
/// The backoff's bounds: doubling from 50 µs to a 5 ms cap, the whole
/// budget is about 600 ms of patience — a routine grouped apply lands
/// well inside it even on a loaded machine, and the read still fails in
/// bounded time.
const ENTITY_COUNTS_BACKOFF_START: std::time::Duration = std::time::Duration::from_micros(50);
const ENTITY_COUNTS_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_millis(5);

/// One entity kind's counts as the GRAPH COUNTS snapshot carries them:
/// the exact live total and one `(token, count)` per label/type carrying
/// live entities. Generic over the token key, so the guarded snapshot's
/// raw ids (`TokenCounts<u32>`) and the payload's resolved names
/// (`TokenCounts<String>`) are one shape — a field change lands once.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TokenCounts<K> {
    pub(crate) total: u64,
    pub(crate) per_token: Vec<(K, u64)>,
}

/// Exact whole-population live node and relationship totals.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EntityTotals {
    pub nodes: u64,
    pub relationships: u64,
}

/// The entity-count snapshot, both kinds: nodes and relationships.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct EntityCounts<L = String, T = String> {
    pub(crate) nodes: TokenCounts<L>,
    pub(crate) relationships: TokenCounts<T>,
}

impl EntityCounts<LabelId, relate_names::RelTypeId> {
    /// The guarded snapshot's one id→name step: node labels resolve through
    /// the label dictionary and relationship types through their own
    /// dictionary (ADR-0900). Each kind keeps its own resolver.
    fn named(
        self,
        resolve_label: impl Fn(LabelId) -> String,
        resolve_type: impl Fn(relate_names::RelTypeId) -> String,
    ) -> EntityCounts<String, String> {
        EntityCounts {
            nodes: named_tokens(self.nodes, &resolve_label),
            relationships: named_tokens(self.relationships, &resolve_type),
        }
    }
}

/// One kind's raw map as the snapshot's `TokenCounts`: the total and the
/// map's `(id, count)` pairs — the one conversion both kinds' collections
/// share.
fn token_counts_from<K: Copy>(
    total: u64,
    counts: &std::collections::HashMap<K, u64>,
) -> TokenCounts<K> {
    TokenCounts {
        total,
        per_token: counts.iter().map(|(&id, &count)| (id, count)).collect(),
    }
}

/// Resolve one kind's ids through its dictionary and order the entries by
/// name, so the payload's order is deterministic. Per id, never a
/// positional zip: there is no length contract left to violate, and an id
/// collected under the bundle's guard always resolves (the dictionaries are
/// append-only).
fn named_tokens<K>(counts: TokenCounts<K>, resolve: impl Fn(K) -> String) -> TokenCounts<String> {
    let mut per_token: Vec<(String, u64)> = counts
        .per_token
        .into_iter()
        .map(|(id, count)| (resolve(id), count))
        .collect();
    per_token.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    TokenCounts {
        total: counts.total,
        per_token,
    }
}

impl super::Graph {
    /// The guarded entity-count snapshot: both kinds' totals and maps read
    /// under the family's one window (`windowed_read`), declined while a
    /// commit is mid-apply (the maintained counts are already bumped, not
    /// yet published). The window predicate is the base write flag alone —
    /// a caller's own pending writes are not a decline: the counts describe
    /// the last committed state, like Neo4j's own section reader, which
    /// opens its own transaction. Both totals read through the probe
    /// family's whole-population arms, so the snapshot's totals are one
    /// spelling — the counting operator's.
    fn probe_totals_under(&self, stats: &super::count_state::CountStats) -> EntityTotals {
        EntityTotals {
            nodes: self.probe_count_under(CountProbe::AllNodes, stats),
            relationships: self.probe_count_under(CountProbe::AllRels, stats),
        }
    }

    fn windowed_entity_counts(&self) -> Option<EntityCounts<LabelId, relate_names::RelTypeId>> {
        self.windowed_read(
            || !self.in_write_window(),
            |stats| {
                let totals = self.probe_totals_under(stats);
                Some(EntityCounts {
                    nodes: token_counts_from(totals.nodes, &stats.label_counts),
                    relationships: token_counts_from(
                        totals.relationships,
                        &stats.rel.rel_type_counts,
                    ),
                })
            },
        )
    }

    fn retry_count_read<T>(
        &self,
        cancel: Option<&relate_core::CancelToken>,
        mut attempt: impl FnMut() -> Option<T>,
    ) -> relate_core::Result<T> {
        let mut backoff = ENTITY_COUNTS_BACKOFF_START;
        for _ in 0..ENTITY_COUNTS_READ_ATTEMPTS {
            relate_core::check_cancelled(cancel)?;
            if let Some(value) = attempt() {
                return Ok(value);
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(ENTITY_COUNTS_BACKOFF_CAP);
        }
        Err(relate_core::Error::execution(
            "graph counts: the count state stayed mid-commit for the whole read window",
        ))
    }

    /// Exact live node and relationship totals from the maintained count state,
    /// retried across the bounded window if a commit is mid-apply.
    pub fn live_entity_totals(&self) -> relate_core::Result<EntityTotals> {
        self.retry_count_read(None, || {
            self.windowed_read(
                || !self.in_write_window(),
                |stats| Some(self.probe_totals_under(stats)),
            )
        })
    }

    /// The whole-population entity counts one GRAPH COUNTS call serves:
    /// the exact live totals plus one `(name, count)` per label and per
    /// relationship type carrying live entities, name-ordered. The guarded
    /// snapshot is retried while a commit is mid-apply — a window a
    /// routine grouped apply holds for milliseconds, so the retries sleep
    /// with a doubling backoff rather than spin (a yield-only loop would
    /// neither cover the window nor give the applier's core air), polling
    /// the caller's cancellation token between attempts through the one
    /// canonical check so a cancelled statement stops paying the budget
    /// (ADR-0111's between-units rule); a commit still in flight past the
    /// whole window fails the call with a typed error (the
    /// [`Graph::pin_now`] shape): a stuck writer must not hang the read,
    /// and torn counts are never reported.
    pub(crate) fn graph_entity_counts(
        &self,
        cancel: Option<&relate_core::CancelToken>,
    ) -> relate_core::Result<EntityCounts<String, String>> {
        let raw = self.retry_count_read(cancel, || self.windowed_entity_counts())?;
        Ok(raw.named(
            |id| self.interner.label_name(id).to_string(),
            |id| self.interner.rel_type_name(id).to_string(),
        ))
    }
}
