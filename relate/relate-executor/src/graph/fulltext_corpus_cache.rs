//! Graph-level cross-statement cache for fulltext inverted corpora (ADR-0781),
//! the fulltext twin of the packed vector matrix (ADR-0705).
//!
//! Each fulltext index shape `(entity kind, covered labels/types, properties
//! in definition order, index analyzer)` gets one lazy slot holding an
//! immutable `Arc<Corpus>` built at a committed snapshot timestamp beside a
//! shared timestamped [`DirtySpan`]:
//!
//! - **Built lazily** by the first committed read over that shape, at the
//!   reader's snapshot. Once published, readers clone the `Arc<Corpus>` under
//!   the read lock and scan completely lock-free.
//! - **Invalidated selectively by write-dirt.** Entity and label mutation
//!   seams call [`Graph::fulltext_note_write`] / [`Graph::fulltext_note_node_write`]
//!   strictly after installing the new version (apply-before-dirty), stamping
//!   only slots whose entity kind, covered labels/types, and (for property
//!   edits) indexed properties match. Writes to other labels, other
//!   relationship types, other properties, or no-op removals leave cached
//!   slots clean.
//! - **Served only when exact.** A reader takes the slot when it has no
//!   pending scratch writes and its snapshot is at or after the cached
//!   corpus's `built_ts` with no unapplied dirty write visible to it. A cold
//!   slot declines while a write window is active or the store head is past
//!   the reader's snapshot (so a behind-head first build cannot publish a
//!   corpus missing an untracked write); a warm slot never rewinds for an
//!   older pinned snapshot. Declined readers fall back to the per-statement
//!   `CorpusMemo`.
//! - **Graph-level memory accounting.** Held outside `Graph::used_bytes`
//!   (ADR-0042) beside lazy postings, key statistics, and vector matrices —
//!   never charged to per-statement ADR-0463/0657 meters. Dropped on matching
//!   `DROP INDEX` (`fulltext_drop_detail`) and on `Indexes::clear` (reopen,
//!   restore, aborted write).
//!
//! - **Read stale by the delta path.** A warm slot with dirt whose journal
//!   still names every pending write hands its stale corpus and the edited
//!   nodes to one reader kind ([`Graph::fulltext_delta_corpus`], ADR-0973),
//!   counting each such read against the dirt's refresh allowance — the one
//!   place a read mutates slot state.
//!
//! Lock order: `cached` (`RwLock`) -> (graph read locks during build, or
//! `fulltext_corpora` shard on cold-slot decline cleanup) -> `dirty` (`Mutex`,
//! briefly). Write hooks drop any `nodes` guard and resolve names from the
//! interner first, then iterate `fulltext_corpora` and briefly take `dirty`;
//! they never take `cached` or hold `dirty` across any other lock.

use std::sync::{Arc, Mutex, RwLock};

use dashmap::mapref::entry::Entry;
use relate_core::NodeId;
use relate_model::EntityKind;

use crate::fulltext_corpus::{Corpus, FulltextCorpusKey};
use crate::redo::{IndexDetailSpec, IndexKindSpec};

#[cfg(any(test, feature = "test-hooks"))]
use super::build_counter::SharedCounter;
use super::dirty_span::DirtySpan;
use super::fulltext_edit_journal::{EditJournal, PendingWrite};
use super::Graph;

#[cfg(any(test, feature = "test-hooks"))]
static BUILDS: SharedCounter = SharedCounter::new();

#[cfg(any(test, feature = "test-hooks"))]
static SERVED: SharedCounter = SharedCounter::new();

#[cfg(any(test, feature = "test-hooks"))]
fn push_joined<T: AsRef<str>>(out: &mut String, items: &[T]) {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push('\0');
        }
        out.push_str(item.as_ref());
    }
}

/// Collision-free process-wide test-hook key preserving the full corpus cache
/// identity `(entity, labels, properties, analyzer)`, shared between the
/// graph cache bump sites and the `take_fulltext_corpus_*` readers so no test
/// ever spells a separator or aliases two distinct corpora on the same labels.
#[cfg(any(test, feature = "test-hooks"))]
fn format_counter_key<L: AsRef<str>, P: AsRef<str>>(
    entity: EntityKind,
    labels: &[L],
    properties: &[P],
    analyzer: &str,
) -> String {
    let kind = match entity {
        EntityKind::Node => "node",
        EntityKind::Relationship => "rel",
    };
    let mut out = String::from(kind);
    out.push('\x1f');
    push_joined(&mut out, labels);
    out.push('\x1f');
    push_joined(&mut out, properties);
    out.push('\x1f');
    out.push_str(analyzer);
    out
}

#[cfg(any(test, feature = "test-hooks"))]
fn counter_key(key: &FulltextCorpusKey) -> String {
    format_counter_key(
        key.entity,
        &key.labels,
        &key.properties,
        key.analyzer.as_str(),
    )
}

/// Take the number of graph-level fulltext corpus builds (cold builds and
/// post-invalidation rebuilds) for the exact corpus shape `(entity, labels,
/// properties, analyzer)`, resetting it. Behind `test-hooks` so integration
/// tests pin caching and selective invalidation across `QueryWorker` threads
/// without wall-clock.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn take_fulltext_corpus_builds(
    entity: EntityKind,
    labels: &[&str],
    properties: &[&str],
    analyzer: &str,
) -> u64 {
    BUILDS.take(&format_counter_key(entity, labels, properties, analyzer))
}

/// Take the number of fulltext scans served by the graph-level corpus cache
/// for the exact corpus shape `(entity, labels, properties, analyzer)`,
/// resetting it.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn take_fulltext_corpus_serves(
    entity: EntityKind,
    labels: &[&str],
    properties: &[&str],
    analyzer: &str,
) -> u64 {
    SERVED.take(&format_counter_key(entity, labels, properties, analyzer))
}

#[cfg(any(test, feature = "test-hooks"))]
fn note_built(key: &FulltextCorpusKey) {
    BUILDS.bump(&counter_key(key));
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn note_built(_key: &FulltextCorpusKey) {}

#[cfg(any(test, feature = "test-hooks"))]
fn note_served(key: &FulltextCorpusKey) {
    SERVED.bump(&counter_key(key));
}

#[cfg(not(any(test, feature = "test-hooks")))]
fn note_served(_key: &FulltextCorpusKey) {}

/// What kind of entity mutation is invalidating fulltext corpus slots.
#[derive(Clone, Copy)]
pub(super) enum FulltextWriteScope<'a> {
    /// Population membership change (create, delete, or actually-added /
    /// actually-removed labels): invalidates every matching entity-kind slot
    /// covering any class in the written set.
    Population,
    /// Property set or removal: invalidates only matching entity-kind slots
    /// covering both a class in the written set and this property name.
    Property(&'a str),
}

impl FulltextCorpusKey {
    /// Whether an entity mutation on `(entity, classes, scope)` can change the
    /// documents or indexed field text represented by this cached corpus.
    fn covers_write(
        &self,
        entity: EntityKind,
        classes: &[Arc<str>],
        scope: FulltextWriteScope<'_>,
    ) -> bool {
        let scope_matches = match scope {
            FulltextWriteScope::Population => true,
            FulltextWriteScope::Property(prop) => self.properties.iter().any(|p| p == prop),
        };
        self.entity == entity
            && scope_matches
            && self
                .labels
                .iter()
                .any(|covered| classes.iter().any(|written| written.as_ref() == covered))
    }
}

#[derive(Debug)]
struct CachedCorpus {
    built_ts: u64,
    corpus: Arc<Corpus>,
}

/// A warm slot's stale corpus with the one set of nodes that can differ from
/// it: every write after the corpus was built is a property edit of a node in
/// `edited`.
pub(crate) struct StaleCorpus {
    pub(crate) corpus: Arc<Corpus>,
    pub(crate) edited: Vec<NodeId>,
}

/// The pending-write state of one slot: the commit-timestamp span and the
/// journal of the nodes it can have changed. The journal lives exactly as
/// long as the span.
#[derive(Clone, Debug)]
struct FulltextDirt {
    span: DirtySpan,
    edits: EditJournal,
    /// Hits served from the stale corpus plus the journal since the dirt
    /// began (ADR-0973): the bounded refresh policy's one counter.
    delta_serves: u32,
}

/// Delta serves one dirt allows before the next hit rebuilds (ADR-0973): the
/// stale corpus and the per-query retokenization are held for at most this
/// many hits, so a rebuild's cost amortizes over them and a journal never
/// serves indefinitely.
pub(crate) const DELTA_SERVES_BEFORE_REFRESH: u32 = 32;

impl FulltextDirt {
    fn first(ts: u64, write: PendingWrite) -> Self {
        Self {
            span: DirtySpan::single(ts),
            edits: EditJournal::first(write),
            delta_serves: 0,
        }
    }

    fn note_write(&mut self, ts: u64, write: PendingWrite) {
        self.span.note_write(ts);
        self.edits.note(write);
    }

    /// What survives a build at `built_ts`: writes after it, with the journal
    /// that named them (a superset of the nodes they touched).
    fn clear_up_to(self, built_ts: u64) -> Option<Self> {
        let Self {
            span,
            edits,
            delta_serves,
        } = self;
        span.clear_up_to(built_ts).map(|span| Self {
            span,
            edits,
            delta_serves,
        })
    }
}

/// One fulltext index shape's cached corpus and write-dirt state.
#[derive(Debug, Default)]
pub(super) struct FulltextCorpusSlot {
    dirty: Mutex<Option<FulltextDirt>>,
    cached: RwLock<Option<CachedCorpus>>,
}

/// Typed cold-slot ownership returned by [`Graph::acquire_fulltext_slot`]:
/// only the reader that inserted a fresh cold slot owns the right to remove it
/// on decline, so a behind-head bystander never detaches an active head
/// builder's slot.
enum SlotLookup {
    Existing(Arc<FulltextCorpusSlot>),
    Inserted(Arc<FulltextCorpusSlot>),
}

impl SlotLookup {
    fn slot(&self) -> &Arc<FulltextCorpusSlot> {
        match self {
            Self::Existing(slot) | Self::Inserted(slot) => slot,
        }
    }
}

/// Why the cache runs a build: the slot was empty (`Cold`) or held a corpus a
/// write had outdated (`Rebuild`) — the distinction PROFILE reports
/// (ADR-0930).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheBuild {
    Cold,
    Rebuild,
}

/// How the cache answered: it served a corpus it already held (`Hit`), or it
/// built one — why, and the caller's own `work` record the build closure
/// returned beside the corpus (the build's PROFILE facts travel through the
/// cache untouched).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheServe<W> {
    Hit,
    Built(CacheBuild, W),
}

/// Four-way decision for one reader checking a cached slot at snapshot `ts`,
/// shared between the read-lock fast path and the write-lock re-check so
/// behind-head readers decline under the read lock without contending on the
/// exclusive write lock.
enum SlotCheck {
    /// Cached corpus is exact for `ts`: serve without rebuilding.
    Serve(Arc<Corpus>),
    /// Cached corpus was built past `ts`: decline without rewinding.
    Decline,
    /// Slot is warm (`Some`) but has unapplied relevant writes visible at `ts`;
    /// carries the stale corpus the edit journal's readers may consult.
    Rebuild(Arc<Corpus>),
    /// Slot is cold (`None`): no corpus has been built yet.
    Cold,
}

impl FulltextCorpusSlot {
    #[cfg(test)]
    fn has_pending_at(&self, ts: u64) -> bool {
        self.dirty
            .lock()
            .expect("fulltext corpus dirty lock poisoned")
            .as_ref()
            .is_some_and(|dirt| dirt.span.has_pending_at(ts))
    }

    fn check(&self, cached: Option<&CachedCorpus>, ts: u64) -> SlotCheck {
        let dirty = self
            .dirty
            .lock()
            .expect("fulltext corpus dirty lock poisoned");
        Self::check_dirt(cached, dirty.as_ref(), ts)
    }

    /// [`Self::check`] over dirt the caller already holds under the lock.
    fn check_dirt(
        cached: Option<&CachedCorpus>,
        dirt: Option<&FulltextDirt>,
        ts: u64,
    ) -> SlotCheck {
        let Some(cached) = cached else {
            return SlotCheck::Cold;
        };
        if cached.built_ts > ts {
            SlotCheck::Decline
        } else if dirt.is_some_and(|dirt| dirt.span.has_pending_at(ts)) {
            SlotCheck::Rebuild(Arc::clone(&cached.corpus))
        } else {
            SlotCheck::Serve(Arc::clone(&cached.corpus))
        }
    }

    fn note_write(&self, ts: u64, write: PendingWrite) {
        let mut dirty = self
            .dirty
            .lock()
            .expect("fulltext corpus dirty lock poisoned");
        match dirty.as_mut() {
            Some(dirt) => dirt.note_write(ts, write),
            None => *dirty = Some(FulltextDirt::first(ts, write)),
        }
    }

    fn clear_up_to(&self, built_ts: u64) {
        let mut dirty = self
            .dirty
            .lock()
            .expect("fulltext corpus dirty lock poisoned");
        *dirty = dirty.take().and_then(|dirt| dirt.clear_up_to(built_ts));
    }
}

/// The one serve policy: count the serve, hand back the shared corpus.
fn serve<W>(
    key: &FulltextCorpusKey,
    corpus: Arc<Corpus>,
    how: CacheServe<W>,
) -> relate_core::Result<Option<(Arc<Corpus>, CacheServe<W>)>> {
    note_served(key);
    Ok(Some((corpus, how)))
}

impl Graph {
    /// Whether a cold fulltext corpus build at snapshot `ts` must decline:
    /// either a write window is in flight or the store head has already moved
    /// past `ts`, so a newly registered slot may have missed writes that did
    /// not dirty-mark it.
    fn cannot_build_fulltext_at(&self, ts: u64) -> bool {
        self.in_write_window() || self.read_ts() > ts
    }

    /// Look up an existing slot or insert a fresh cold slot for `key`.
    ///
    /// Three-step probe order is deliberate:
    /// 1. `get(key)` avoids cloning `FulltextCorpusKey` on hot hits.
    /// 2. `cannot_build_fulltext_at(ts)` declines cold behind-head/in-write
    ///    reads before taking a `DashMap` write shard or allocating a slot.
    /// 3. `entry(key.clone())` handles the race where another reader inserted
    ///    between steps 1 and 3 (`Occupied`) versus installing our fresh slot
    ///    (`Vacant`).
    fn acquire_fulltext_slot(&self, key: &FulltextCorpusKey, ts: u64) -> Option<SlotLookup> {
        if let Some(existing) = self.indexes.caches.fulltext_corpora.get(key) {
            return Some(SlotLookup::Existing(Arc::clone(existing.value())));
        }
        if self.cannot_build_fulltext_at(ts) {
            return None;
        }
        match self.indexes.caches.fulltext_corpora.entry(key.clone()) {
            Entry::Occupied(entry) => Some(SlotLookup::Existing(Arc::clone(entry.get()))),
            Entry::Vacant(entry) => {
                let slot = Arc::default();
                entry.insert(Arc::clone(&slot));
                Some(SlotLookup::Inserted(slot))
            }
        }
    }

    /// Remove our freshly inserted cold slot from `fulltext_corpora` if it is
    /// still the registered instance for `key`; no-op for an `Existing` lookup
    /// so a bystander never detaches another reader's slot.
    fn detach_inserted_fulltext_slot(&self, key: &FulltextCorpusKey, lookup: &SlotLookup) {
        if let SlotLookup::Inserted(slot) = lookup {
            self.indexes
                .caches
                .fulltext_corpora
                .remove_if(key, |_, existing| Arc::ptr_eq(existing, slot));
        }
    }

    /// Whether `slot` is still the registered entry for `key` (i.e. not
    /// evicted by `DROP INDEX`, `IndexCaches::clear`, or another decline).
    fn is_fulltext_slot_registered(
        &self,
        key: &FulltextCorpusKey,
        slot: &Arc<FulltextCorpusSlot>,
    ) -> bool {
        self.indexes
            .caches
            .fulltext_corpora
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing.value(), slot))
    }

    /// Post-install node-write hook: returns immediately when no fulltext
    /// corpus is cached, otherwise reads the newly installed version's labels
    /// via [`Self::live_label_ids`] (which drops the `nodes` guard before any
    /// interner or cache lock) and routes through [`Self::fulltext_note_write`].
    pub(super) fn fulltext_note_node_write(&self, id: NodeId, scope: FulltextWriteScope<'_>) {
        if self.indexes.caches.fulltext_corpora.is_empty() {
            return;
        }
        let label_ids = self.live_label_ids(id);
        self.fulltext_note_write_for(
            EntityKind::Node,
            &label_ids,
            |lid| Arc::from(self.interner.label_name(lid)),
            scope,
            Some(id),
        );
    }

    /// Record a committed entity or property write against every cached
    /// fulltext slot whose population or indexed property it can change.
    ///
    /// Free when no fulltext corpus has been cached. Interner reads complete
    /// before any `fulltext_corpora` shard or `dirty` lock is acquired.
    pub(super) fn fulltext_note_write<Id: Copy>(
        &self,
        entity: EntityKind,
        entity_classes: &[Id],
        name: impl Fn(Id) -> Arc<str>,
        scope: FulltextWriteScope<'_>,
    ) {
        self.fulltext_note_write_for(entity, entity_classes, name, scope, None);
    }

    fn fulltext_note_write_for<Id: Copy>(
        &self,
        entity: EntityKind,
        entity_classes: &[Id],
        name: impl Fn(Id) -> Arc<str>,
        scope: FulltextWriteScope<'_>,
        node: Option<NodeId>,
    ) {
        if entity_classes.is_empty() || self.indexes.caches.fulltext_corpora.is_empty() {
            return;
        }
        let names: Vec<Arc<str>> = entity_classes.iter().copied().map(name).collect();
        let ts = self.read_ts();
        // The journal can name only a node's property edit; every other write
        // (population, relationship) is `Other` whatever node id rides along.
        let write = match (scope, node) {
            (FulltextWriteScope::Property(_), Some(id)) => PendingWrite::NodeEdit(id),
            _ => PendingWrite::Other,
        };
        for entry in self.indexes.caches.fulltext_corpora.iter() {
            if entry.key().covers_write(entity, &names, scope) {
                entry.value().note_write(ts, write);
            }
        }
    }

    /// The slot's stale corpus and the nodes that can differ from it at `ts`,
    /// when the slot is warm, dirty at `ts`, and its journal has not
    /// overflowed (ADR-0954, ADR-0973). The read is a counted delta serve:
    /// the [`DELTA_SERVES_BEFORE_REFRESH`]th-plus request is declined so the
    /// next hit rebuilds and consumes the journal. A reader ranks over it
    /// through an overlay of the edited nodes, never scores a hit against the
    /// stale statistics alone. The caller owns the exact-base precondition
    /// (`ExecGraph::sees_exact_base_stats`), checked around this read.
    pub(crate) fn fulltext_delta_corpus(
        &self,
        key: &FulltextCorpusKey,
        ts: u64,
    ) -> Option<StaleCorpus> {
        let slot = Arc::clone(self.indexes.caches.fulltext_corpora.get(key)?.value());
        let cached = slot.cached.read().expect("fulltext corpus lock poisoned");
        let mut dirty = slot
            .dirty
            .lock()
            .expect("fulltext corpus dirty lock poisoned");
        let SlotCheck::Rebuild(corpus) =
            FulltextCorpusSlot::check_dirt(cached.as_ref(), dirty.as_ref(), ts)
        else {
            return None;
        };
        // `Rebuild` is only answered for a slot with dirt at `ts`.
        let dirt = dirty
            .as_mut()
            .expect("a slot checked as needing a rebuild holds dirt");
        let edited = dirt.edits.nodes()?.to_vec();
        if dirt.delta_serves >= DELTA_SERVES_BEFORE_REFRESH {
            return None;
        }
        dirt.delta_serves += 1;
        Some(StaleCorpus { corpus, edited })
    }

    /// Evict cached corpora matching a dropped fulltext index's shape unless
    /// another surviving fulltext index covers the same shape.
    pub(super) fn fulltext_drop_detail(&self, detail: &IndexDetailSpec) {
        if detail.kind != IndexKindSpec::Fulltext || self.indexes.caches.fulltext_corpora.is_empty()
        {
            return;
        }
        let matches_dropped = |entity: EntityKind, labels: &[String], properties: &[String]| {
            entity == detail.entity_kind()
                && labels == detail.labels
                && properties == detail.properties
        };
        let still_covered = self
            .theater
            .lock()
            .expect("fulltext corpus theater lock poisoned")
            .index_details
            .values()
            .any(|other| {
                other.kind == IndexKindSpec::Fulltext
                    && matches_dropped(other.entity_kind(), &other.labels, &other.properties)
            });
        if still_covered {
            return;
        }
        self.indexes
            .caches
            .fulltext_corpora
            .retain(|key, _| !matches_dropped(key.entity, &key.labels, &key.properties));
    }

    /// Fetch (or lazily build/rebuild) the cached fulltext corpus for `key` at
    /// committed snapshot `ts`, with how the cache answered. Returns `None` when the graph-level cache
    /// cannot serve `ts` exactly (a behind-head or in-write cold build, or a
    /// warm slot built past `ts`), in which case the caller falls back to its
    /// per-statement `CorpusMemo`.
    ///
    /// The caller guarantees `ts` is a committed snapshot with no uncommitted
    /// scratch writes of its own.
    pub(crate) fn cached_fulltext_corpus<W>(
        &self,
        key: &FulltextCorpusKey,
        ts: u64,
        build: impl FnOnce() -> relate_core::Result<(Corpus, W)>,
    ) -> relate_core::Result<Option<(Arc<Corpus>, CacheServe<W>)>> {
        let Some(lookup) = self.acquire_fulltext_slot(key, ts) else {
            return Ok(None);
        };
        let slot = lookup.slot();

        // Fast path: decide under the read lock — warm hits serve, behind-head
        // warm reads decline, and non-inserter behind-head/in-write cold reads
        // decline without taking the exclusive write lock or disturbing an
        // active head builder's cold slot.
        {
            let guard = slot.cached.read().expect("fulltext corpus lock poisoned");
            match slot.check(guard.as_ref(), ts) {
                SlotCheck::Serve(corpus) => return serve(key, corpus, CacheServe::Hit),
                SlotCheck::Decline => return Ok(None),
                // The cold-decline policy, spelled once in both paths: a
                // cold slot we cannot build now declines (the detach is a
                // no-op for a slot another reader owns).
                SlotCheck::Cold if self.cannot_build_fulltext_at(ts) => {
                    self.detach_inserted_fulltext_slot(key, &lookup);
                    return Ok(None);
                }
                SlotCheck::Rebuild(_) | SlotCheck::Cold => {}
            }
        }

        // Slow path: build or rebuild under the write lock so concurrent
        // cold/dirty readers for the same index share one build.
        let mut guard = slot.cached.write().expect("fulltext corpus lock poisoned");
        let kind = match slot.check(guard.as_ref(), ts) {
            SlotCheck::Serve(corpus) => return serve(key, corpus, CacheServe::Hit),
            SlotCheck::Decline => return Ok(None),
            SlotCheck::Cold => {
                if self.cannot_build_fulltext_at(ts) {
                    self.detach_inserted_fulltext_slot(key, &lookup);
                    return Ok(None);
                }
                if !self.is_fulltext_slot_registered(key, slot) {
                    return Ok(None);
                }
                CacheBuild::Cold
            }
            SlotCheck::Rebuild(_) => CacheBuild::Rebuild,
        };

        // The count records a build the cache performed: a cancelled or
        // failed build (the fallible closure, ADR-0832) never bumps it.
        let (corpus, work) = build()?;
        let corpus = Arc::new(corpus);
        note_built(key);
        slot.clear_up_to(ts);
        *guard = Some(CachedCorpus {
            built_ts: ts,
            corpus: Arc::clone(&corpus),
        });
        drop(guard);
        serve(key, corpus, CacheServe::Built(kind, work))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fulltext_corpus::Analyzer;

    fn empty_corpus(docs: Vec<i64>) -> Corpus {
        Corpus::new(docs, Vec::new())
    }

    /// The cache's answer without its provenance, for the tests that pin
    /// slot and serve behavior rather than PROFILE facts.
    fn cached(
        g: &Graph,
        key: &FulltextCorpusKey,
        ts: u64,
        build: impl FnOnce() -> relate_core::Result<Corpus>,
    ) -> relate_core::Result<Option<Arc<Corpus>>> {
        g.cached_fulltext_corpus(key, ts, || build().map(|corpus| (corpus, ())))
            .map(|served| served.map(|(corpus, _)| corpus))
    }

    fn node_key(label: &str, prop: &str) -> FulltextCorpusKey {
        FulltextCorpusKey {
            entity: EntityKind::Node,
            labels: vec![label.to_string()],
            properties: vec![prop.to_string()],
            analyzer: Analyzer::Standard,
        }
    }

    fn slot_count(g: &Graph) -> usize {
        g.indexes.caches.fulltext_corpora.len()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct CorpusCounters {
        builds: u64,
        serves: u64,
    }

    fn take_counters(key: &FulltextCorpusKey) -> CorpusCounters {
        let k = counter_key(key);
        CorpusCounters {
            builds: BUILDS.take(&k),
            serves: SERVED.take(&k),
        }
    }

    #[test]
    fn dirty_span_narrows_future_writes_and_preserves_during_build_writes() {
        let slot = FulltextCorpusSlot::default();
        assert!(!slot.has_pending_at(5));

        // Writes at ts=6 and ts=8; a build at ts=6 consumes <=6 and keeps >6.
        slot.note_write(6, PendingWrite::Other);
        slot.note_write(8, PendingWrite::Other);
        assert!(!slot.has_pending_at(5));
        assert!(slot.has_pending_at(6));
        slot.clear_up_to(6);
        assert!(!slot.has_pending_at(6));
        assert!(slot.has_pending_at(7));
        assert!(slot.has_pending_at(8));

        // A build at ts=8 clears everything when no newer write arrived.
        slot.clear_up_to(8);
        assert!(!slot.has_pending_at(8));
        assert!(!slot.has_pending_at(100));

        // A write arriving during build at ts=9 stays pending for ts=9 while
        // readers at ts=8 remain clean.
        slot.note_write(9, PendingWrite::Other);
        slot.clear_up_to(8);
        assert!(!slot.has_pending_at(8));
        assert!(slot.has_pending_at(9));
    }

    #[test]
    fn behind_head_cold_build_declines_without_allocating_a_slot() {
        let g = Graph::default();
        g.set_commit_ts(5);
        let key = node_key("FtBehindHeadCold", "title");
        let _ = take_counters(&key);

        assert!(cached(&g, &key, 3, || Ok(empty_corpus(vec![])))
            .unwrap()
            .is_none());
        assert_eq!(slot_count(&g), 0);
        assert_eq!(
            take_counters(&key),
            CorpusCounters {
                builds: 0,
                serves: 0,
            }
        );
    }

    #[test]
    fn bystander_hitting_a_head_builder_slot_does_not_evict_it() {
        let g = Graph::default();
        g.set_commit_ts(5);
        let key = node_key("FtColdBystander", "title");
        let _ = take_counters(&key);

        // Simulate an in-flight head builder having registered a cold slot.
        let lookup = g
            .acquire_fulltext_slot(&key, 5)
            .expect("head builder registers cold slot");
        let registered = Arc::clone(lookup.slot());
        assert_eq!(slot_count(&g), 1);

        assert!(cached(&g, &key, 3, || panic!("bystander must not build"))
            .unwrap()
            .is_none());
        assert_eq!(slot_count(&g), 1);
        assert!(g.is_fulltext_slot_registered(&key, &registered));
        assert_eq!(
            take_counters(&key),
            CorpusCounters {
                builds: 0,
                serves: 0,
            }
        );
    }

    /// ADR-0930: the cache reports how it answered — the first build of a
    /// slot is `Cold` and carries the build closure's own work record, the
    /// next read of the unchanged slot is a `Hit`.
    #[test]
    fn the_cache_reports_cold_then_hit() {
        let g = Graph::default();
        g.set_commit_ts(5);
        let key = node_key("FtServeProvenance", "title");
        let first = g
            .cached_fulltext_corpus(&key, 5, || Ok((empty_corpus(vec![1]), 7_u8)))
            .unwrap()
            .expect("head read caches");
        assert_eq!(first.1, CacheServe::Built(CacheBuild::Cold, 7_u8));
        let second = g
            .cached_fulltext_corpus(&key, 5, || -> relate_core::Result<(Corpus, u8)> {
                panic!("cache hit must not rebuild")
            })
            .unwrap()
            .expect("second head read hits");
        assert_eq!(second.1, CacheServe::Hit);
    }

    #[test]
    fn head_reader_builds_once_then_serves() {
        let g = Graph::default();
        g.set_commit_ts(5);
        let key = node_key("FtHeadBuildOnce", "title");
        let _ = take_counters(&key);

        let c1 = cached(&g, &key, 5, || Ok(empty_corpus(vec![1])))
            .unwrap()
            .expect("head read caches");
        let c2 = cached(&g, &key, 5, || panic!("cache hit must not rebuild"))
            .unwrap()
            .expect("second head read hits");
        assert!(Arc::ptr_eq(&c1, &c2));
        assert_eq!(
            take_counters(&key),
            CorpusCounters {
                builds: 1,
                serves: 2,
            }
        );
    }

    #[test]
    fn older_pinned_reader_declines_without_evicting_the_warm_slot() {
        let g = Graph::default();
        g.set_commit_ts(5);
        let key = node_key("FtOlderPinnedWarm", "title");
        let _ = take_counters(&key);

        let c1 = cached(&g, &key, 5, || Ok(empty_corpus(vec![1])))
            .unwrap()
            .expect("head read caches");
        assert_eq!(
            take_counters(&key),
            CorpusCounters {
                builds: 1,
                serves: 1,
            }
        );

        // Even while another reader holds the read lock, an older pinned reader
        // declines under the read lock without evicting the warm slot.
        let slot = Arc::clone(
            g.indexes
                .caches
                .fulltext_corpora
                .get(&key)
                .expect("warm slot registered")
                .value(),
        );
        let _held_read = slot
            .cached
            .read()
            .expect("read lock held by concurrent reader");
        assert!(
            cached(&g, &key, 3, || panic!("older reader must not build"))
                .unwrap()
                .is_none()
        );
        drop(_held_read);

        let c2 = cached(&g, &key, 5, || {
            panic!("warm slot must survive older decline")
        })
        .unwrap()
        .expect("warm slot still serves head");
        assert!(Arc::ptr_eq(&c1, &c2));
        assert_eq!(
            take_counters(&key),
            CorpusCounters {
                builds: 0,
                serves: 1,
            }
        );
    }

    #[test]
    fn drop_detail_and_rebuild_indexes_evict_cached_slots() {
        let g = Graph::default();
        let key = node_key("FtDropEvict", "title");
        let _ = cached(&g, &key, 0, || Ok(empty_corpus(vec![])))
            .unwrap()
            .expect("cached");
        assert_eq!(slot_count(&g), 1);

        let detail = IndexDetailSpec {
            kind: IndexKindSpec::Fulltext,
            relationship: false,
            labels: vec!["FtDropEvict".to_string()],
            properties: vec!["title".to_string()],
            with_properties: Vec::new(),
        };
        g.fulltext_drop_detail(&detail);
        assert_eq!(slot_count(&g), 0);

        let _ = cached(&g, &key, 0, || Ok(empty_corpus(vec![])))
            .unwrap()
            .expect("re-cached");
        assert_eq!(slot_count(&g), 1);
        g.rebuild_indexes();
        assert_eq!(slot_count(&g), 0);
    }

    #[test]
    fn caching_a_corpus_does_not_change_used_bytes_or_mint_interner_ids() {
        let g = Graph::default();
        let before = g.used_bytes();
        let key = node_key("FtUninternedLabel", "ft_uninterned_prop");
        let _ = cached(&g, &key, 0, || Ok(empty_corpus(vec![])))
            .unwrap()
            .expect("cached");
        assert_eq!(g.used_bytes(), before);
        assert!(g.label_id("FtUninternedLabel").is_none());
        assert!(g.prop_key_id("ft_uninterned_prop").is_none());
    }
}
