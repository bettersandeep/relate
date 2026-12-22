//! The read counter every declared index carries (ADR-0957): how many
//! lookups the index served, when it last served one, and since when it has
//! been counting. One lookup is one count — never one per row.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use relate_names::{LabelId, PropKeyId};

use super::Graph;
use crate::redo::{IndexDetailSpec, IndexKindSpec};

/// Microseconds since the Unix epoch, the one clock the counters read.
fn now_micros() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

/// When this process began tracking index reads: the `trackedSince` of an
/// index that carries no counter, so the column is never null (Neo4j's
/// contract) and never changes between two `SHOW INDEXES`. Every counter's
/// own start is read from the same first clock reading when it is created
/// first.
pub(crate) fn tracking_began() -> i64 {
    static BEGAN: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *BEGAN.get_or_init(now_micros)
}

/// The counters of one declared index. A count is an observability figure:
/// a concurrent reader may lag a running statement by one lookup, and no
/// other memory is ordered against it. The one guarantee is that a reader who
/// sees a nonzero count also sees a last-read time (see [`Self::record`]).
#[derive(Debug)]
pub(crate) struct IndexReads {
    count: AtomicU64,
    /// Microseconds since the epoch of the last lookup; `0` until the first.
    last_read: AtomicI64,
    since: AtomicI64,
}

impl Default for IndexReads {
    fn default() -> Self {
        // The process's tracking epoch never postdates a counter's start.
        tracking_began();
        Self {
            count: AtomicU64::new(0),
            last_read: AtomicI64::new(0),
            since: AtomicI64::new(now_micros()),
        }
    }
}

/// A point-in-time read of one index's [`IndexReads`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IndexReadStats {
    pub(crate) count: u64,
    /// Microseconds since the epoch of the last lookup, `None` if never read.
    pub(crate) last_read: Option<i64>,
    /// Microseconds since the epoch at which the counter started.
    pub(crate) since: i64,
}

impl IndexReads {
    /// Count one lookup served by this index.
    pub(crate) fn record(&self) {
        // The time first, then the count with `Release`: a reader that loads
        // the count with `Acquire` and sees it nonzero sees a last read.
        self.last_read.store(now_micros(), Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Release);
    }

    /// Carry a counter across a rebuild of its index's postings (an aborted
    /// write rebuilds every pair): the rebuilt index keeps its history.
    pub(super) fn restore(&self, carried: IndexReadStats) {
        self.since.store(carried.since, Ordering::Relaxed);
        self.last_read
            .store(carried.last_read.unwrap_or(0), Ordering::Relaxed);
        self.count.store(carried.count, Ordering::Release);
    }

    pub(crate) fn stats(&self) -> IndexReadStats {
        let count = self.count.load(Ordering::Acquire);
        let last = self.last_read.load(Ordering::Relaxed);
        IndexReadStats {
            count,
            last_read: (last != 0).then_some(last),
            since: self.since.load(Ordering::Relaxed),
        }
    }
}

/// A declared index that counts the lookups it serves (ADR-0957). The three
/// pair-keyed kinds implement it, and every serve site records through
/// [`Self::record_read`] (holding the index) or [`Graph::record_range_read`]
/// (holding ids), so the counter is reached by one trait and not by field.
pub(super) trait CountedIndex {
    fn reads(&self) -> &IndexReads;

    /// Count one lookup this index served.
    fn record_read(&self) {
        self.reads().record();
    }
}

/// Every counter in one declared-index map, by pair, to carry over a rebuild.
pub(super) fn carry_reads<St: CountedIndex>(
    pairs: &super::CoreMap<(LabelId, PropKeyId), St>,
) -> Vec<((LabelId, PropKeyId), IndexReadStats)> {
    pairs
        .iter()
        .map(|e| (*e.key(), e.value().reads().stats()))
        .collect()
}

/// Put carried counters back on the rebuilt pairs; a pair the rebuild no
/// longer holds (its index was dropped) is not restored.
pub(super) fn restore_reads<St: CountedIndex>(
    pairs: &super::CoreMap<(LabelId, PropKeyId), St>,
    carried: Vec<((LabelId, PropKeyId), IndexReadStats)>,
) {
    for (pair, stats) in carried {
        if let Some(st) = pairs.get(&pair) {
            st.reads().restore(stats);
        }
    }
}

/// The counter of `pair` in one declared-index map, whatever its kind.
pub(super) fn pair_stats<St: CountedIndex>(
    pairs: &super::CoreMap<(LabelId, PropKeyId), St>,
    pair: &(LabelId, PropKeyId),
) -> Option<IndexReadStats> {
    pairs.get(pair).map(|st| st.reads().stats())
}

/// Count one lookup on `(lid, kid)` in `pairs`, for a serve site that holds
/// ids and no index guard (the ordered walks, the extremum and fold reads, an
/// `IN` seek, the nearest walk). A pair that vanished is not counted.
fn record_pair_read<St: CountedIndex>(
    pairs: &super::CoreMap<(LabelId, PropKeyId), St>,
    lid: LabelId,
    kid: PropKeyId,
) {
    if let Some(st) = pairs.get(&(lid, kid)) {
        st.record_read();
    }
}

impl Graph {
    /// Count one lookup served by the declared range index over `(lid, kid)`.
    pub(super) fn record_range_read(&self, lid: LabelId, kid: PropKeyId) {
        record_pair_read(&self.indexes.range_pairs, lid, kid);
    }

    /// Count one lookup served by the declared POINT index over `(lid, kid)`:
    /// one per served nearest page, wherever the page's caller is (the
    /// unfiltered arm or a filtered page's widening rounds).
    pub(crate) fn record_point_read(&self, lid: LabelId, kid: PropKeyId) {
        record_pair_read(&self.indexes.point_pairs, lid, kid);
    }

    /// Count one query the fulltext index `name` served (ADR-0957): one per
    /// parsed query statement against the index, never per posting read or
    /// document scored. An index with no counter (created in a still-pending
    /// write, so not yet applied here) is not counted, as a range index
    /// whose pair is not built is not.
    pub(crate) fn record_fulltext_read(&self, name: &str) {
        if let Some(reads) = self.indexes.fulltext_reads.get(name) {
            reads.record();
        }
    }

    /// The counter of the fulltext index `name`, `None` when it has none.
    pub(crate) fn fulltext_read_stats(&self, name: &str) -> Option<IndexReadStats> {
        self.indexes
            .fulltext_reads
            .get(name)
            .map(|reads| reads.stats())
    }

    /// Start counting the fulltext index `name`; an index already counting
    /// keeps its history.
    pub(super) fn track_fulltext_reads(&self, name: &str, detail: &IndexDetailSpec) {
        if detail.kind == IndexKindSpec::Fulltext {
            self.indexes
                .fulltext_reads
                .entry(name.to_string())
                .or_default();
        }
    }

    /// Make the counters match the catalog's fulltext indexes after a
    /// whole-graph rebuild or a checkpoint restore (which installs the
    /// catalog without replaying it): every fulltext index has a counter,
    /// and a counter no index owns is gone. Existing counters keep their
    /// history.
    pub(super) fn reconcile_fulltext_reads(&self, catalog: &[(String, IndexDetailSpec)]) {
        let fulltext: std::collections::HashSet<&str> = catalog
            .iter()
            .filter(|(_, detail)| detail.kind == IndexKindSpec::Fulltext)
            .map(|(name, _)| name.as_str())
            .collect();
        for name in &fulltext {
            self.indexes
                .fulltext_reads
                .entry((*name).to_string())
                .or_default();
        }
        self.indexes
            .fulltext_reads
            .retain(|name, _| fulltext.contains(name.as_str()));
    }

    /// Stop counting the dropped index `name`: a re-created index starts
    /// again from zero.
    pub(super) fn untrack_fulltext_reads(&self, name: &str) {
        self.indexes.fulltext_reads.remove(name);
    }
}

// The per-site tests live beside the other graph tests; declared here so the
// shared test root stays under its size ratchet.
#[cfg(test)]
#[path = "tests/index_reads.rs"]
mod site_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_counter_is_zero_and_never_read() {
        let stats = IndexReads::default().stats();
        assert_eq!(stats.count, 0);
        assert_eq!(stats.last_read, None);
        assert!(stats.since > 0);
    }

    #[test]
    fn each_record_is_one_count_and_stamps_the_last_read() {
        let reads = IndexReads::default();
        reads.record();
        reads.record();
        let stats = reads.stats();
        assert_eq!(stats.count, 2);
        assert!(stats.last_read.is_some_and(|t| t >= stats.since));
    }
}
