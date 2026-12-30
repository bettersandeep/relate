//! The leapfrog candidate stream (ADR-0951, ADR-1031, ADR-1074): when a
//! query's required units ([`EvalGroup::required_units`]: the `Must` spine, a
//! mandatory group's only live alternative, and a mandatory group's several
//! live alternatives as one union) are all seekable posting lists, the merge
//! visits only the documents every required unit carries. It leapfrogs the
//! required units, rarest first: the rarest unit proposes a document, each
//! other required unit seeks to it ([`Source::next_ge`]), and a unit that
//! lands past it raises the proposal for the whole round. A unit of several
//! leaves proposes a document any one of them carries; every other cursor (a
//! `Should` or `MustNot` clause, an alternative outside the union) is read at
//! the surviving documents only.
//!
//! It chooses which documents the merge looks at, nothing else: at a
//! surviving document the `(cursor, addend)` pairs are the ones
//! [`super::merge`]'s sequential frontier yields there, in the same
//! cursor order, and the fold, the boolean evaluation, the top window and
//! the filter gate are shared code, so ids, order and score bits are
//! identical. A cost comparison decides per query whether seeking pays;
//! queries without a seekable required spine (OR-only, a required
//! wildcard or phrase) keep the sequential frontier.

use super::bool_tree::{Cursor, EvalGroup};
use crate::overlay::ExecGraph;
use relate_core::Result;

/// Which candidate stream a merge uses. Production passes [`Join::Cost`];
/// a test pins one of the others.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Join {
    /// The cost comparison decides per query.
    Cost,
    /// The sequential frontier, whatever the query shape.
    Sequential,
    /// Leapfrog whenever the query is eligible, ignoring the cost gate.
    Leapfrog,
}

/// A cursor's position: no entry read yet, sitting on an entry, or past
/// the end of its stream.
#[derive(Clone, Copy)]
enum Head {
    Unread,
    At(u32, f64),
    End,
}

/// The candidate stream of one leapfrog merge.
pub(super) struct Leapfrog {
    heads: Vec<Head>,
    /// Each required unit's cursor indexes, rarest unit first; a unit's
    /// cursors union and the units intersect.
    required: Vec<Vec<usize>>,
    /// Whether each cursor belongs to a required leaf; every other cursor is
    /// read at surviving documents only. The per-cursor state (`heads`, the
    /// `required` index, this flag: at most 33 bytes) sits inside the
    /// footprint `compile` charged per cursor for the frontier (a 24-byte
    /// head plus a 16-byte heap slot this stream never uses; ADR-0463).
    is_required: Vec<bool>,
    /// The next candidate document is at least this; `None` once the
    /// document space is spent.
    next_target: Option<u32>,
    reads: u64,
}

impl Leapfrog {
    /// The leapfrog plan for this query, or `None` for the sequential
    /// frontier: an ineligible query shape, a pinned sequential join, or
    /// a cost comparison that favours reading every list through.
    pub(super) fn plan(eval: &EvalGroup, cursors: &[Cursor<'_>], join: Join) -> Option<Self> {
        let rarest = match join {
            Join::Sequential => return None,
            Join::Cost | Join::Leapfrog => rarest_first(eval, cursors)?,
        };
        if join == Join::Cost && !seeking_is_cheaper(cursors, &rarest) {
            return None;
        }
        let required = rarest.units;
        let mut is_required = vec![false; cursors.len()];
        for &at in required.iter().flatten() {
            is_required[at] = true;
        }
        Some(Self {
            heads: vec![Head::Unread; cursors.len()],
            required,
            is_required,
            next_target: Some(0),
            reads: 0,
        })
    }

    /// Move cursor `at` to its first entry at or past `target` (a head
    /// already there stays put) and report that entry's document.
    fn at_or_after(&mut self, cursors: &mut [Cursor<'_>], at: usize, target: u32) -> Option<u32> {
        match self.heads[at] {
            Head::At(doc, _) if doc >= target => return Some(doc),
            Head::End => return None,
            Head::At(..) | Head::Unread => {}
        }
        let (entry, reads) = cursors[at].stream.next_ge(target);
        self.reads += reads;
        match entry {
            Some((doc, addend)) => {
                self.heads[at] = Head::At(doc, addend);
                Some(doc)
            }
            None => {
                self.heads[at] = Head::End;
                None
            }
        }
    }

    /// The first document at or past `target` any cursor of required unit
    /// `unit` carries.
    fn unit_at_or_after(
        &mut self,
        cursors: &mut [Cursor<'_>],
        unit: usize,
        target: u32,
    ) -> Option<u32> {
        let mut first = None;
        for i in 0..self.required[unit].len() {
            let at = self.required[unit][i];
            if let Some(doc) = self.at_or_after(cursors, at, target) {
                first = Some(first.map_or(doc, |best: u32| best.min(doc)));
            }
        }
        first
    }

    /// The next document every required unit carries, with every matching
    /// `(cursor, addend)` pair (ascending by cursor) in `at_doc`.
    /// Cancellation is polled once per proposal round, the engine's
    /// sampled hot-loop cadence (`ExecGraph::cancel_tick`).
    pub(super) fn take_next(
        &mut self,
        graph: &ExecGraph<'_>,
        cursors: &mut [Cursor<'_>],
        at_doc: &mut Vec<(usize, f64)>,
    ) -> Result<Option<u32>> {
        at_doc.clear();
        let Some(mut candidate) = self.next_target else {
            return Ok(None);
        };
        'round: loop {
            graph.cancel_tick()?;
            for unit in 0..self.required.len() {
                let Some(doc) = self.unit_at_or_after(cursors, unit, candidate) else {
                    self.next_target = None;
                    return Ok(None);
                };
                if doc > candidate {
                    candidate = doc;
                    continue 'round;
                }
            }
            break;
        }
        // One ascending pass over the cursors: a required cursor already sits
        // at or past the candidate, any other is sought to it first.
        for at in 0..cursors.len() {
            let doc = if self.is_required[at] {
                match self.heads[at] {
                    Head::At(doc, _) => Some(doc),
                    Head::Unread | Head::End => None,
                }
            } else {
                self.at_or_after(cursors, at, candidate)
            };
            if let (Some(doc), Head::At(_, addend)) = (doc, self.heads[at]) {
                if doc == candidate {
                    at_doc.push((at, addend));
                }
            }
        }
        self.next_target = candidate.checked_add(1);
        Ok(Some(candidate))
    }

    /// The entries the streams yielded, a read-through source's every entry
    /// included: seek-skipped entries are never read and not counted
    /// (ADR-0951).
    pub(super) fn reads(&self) -> u64 {
        self.reads
    }
}

/// The required units' cursors, rarest first. It is both the ranking result
/// and what the cost gate weighs: the first unit is the driver, and
/// `driver_df`, the figure that picked it, is also the number of driver
/// steps the gate charges.
struct Rarest {
    /// Each required unit's cursor indexes, rarest unit first.
    units: Vec<Vec<usize>>,
    /// The driver (rarest) unit's summed document frequency.
    driver_df: usize,
}

/// The required units ordered rarest first (document frequency summed over
/// the unit's cursors, ties to the lowest leaf index, so a query's two
/// spellings drive identically); `None` unless the query has a required
/// unit and every cursor of it can seek. A leaf is live when a cursor
/// opened for it, which is what lets a mandatory group's one live
/// alternative - or the union of its several - count as required; a unit
/// with a non-seekable leaf is either dropped by
/// [`EvalGroup::required_units`] (a lone or several-alternative group) or
/// fails the whole-query eligibility here (a `Must` leaf), which is what
/// keeps a non-seekable alternative from costing the stated spine the
/// leapfrog it earns. Cursors are bucketed by leaf in one pass: the
/// compiled query hands the merge a flat cursor slice, and carrying each
/// leaf's span through `merge` would widen the shared signature for a
/// grouping this one pass recovers.
fn rarest_first(eval: &EvalGroup, cursors: &[Cursor<'_>]) -> Option<Rarest> {
    let mut by_leaf: Vec<Vec<usize>> = Vec::new();
    for (at, cursor) in cursors.iter().enumerate() {
        if by_leaf.len() <= cursor.leaf {
            by_leaf.resize_with(cursor.leaf + 1, Vec::new);
        }
        by_leaf[cursor.leaf].push(at);
    }
    let units_required = eval.required_units(
        &|leaf| by_leaf.get(leaf).is_some_and(|at| !at.is_empty()),
        &|leaf| {
            by_leaf.get(leaf).is_some_and(|at| {
                !at.is_empty()
                    && at
                        .iter()
                        .all(|&at| cursors[at].stream.seekable_df().is_some())
            })
        },
    );
    let mut units = Vec::new();
    for unit in units_required {
        let mut at_all = Vec::new();
        let mut df = 0usize;
        let mut first_leaf = usize::MAX;
        for leaf in unit {
            first_leaf = first_leaf.min(leaf);
            // `rank_streamed` ends a scan whose required leaf has no cursor
            // before any candidate stream opens, so every required leaf is
            // here; a union unit is built from live leaves alone.
            let at = by_leaf
                .get_mut(leaf)
                .map(std::mem::take)
                .expect("a required leaf without a cursor ends the scan before a stream opens");
            for &cursor in &at {
                df = df.checked_add(cursors[cursor].stream.seekable_df()?)?;
            }
            at_all.extend(at);
        }
        units.push((df, first_leaf, at_all));
    }
    units.sort_by_key(|&(df, leaf, _)| (df, leaf));
    let &(driver_df, _, _) = units.first()?;
    Some(Rarest {
        units: units.into_iter().map(|(_, _, at)| at).collect(),
        driver_df,
    })
}

/// The cost comparison behind the choice, in posting entries touched: the
/// sequential merge reads every list through; leapfrog takes one driver
/// step per driver entry plus one binary search per seeking cursor per
/// candidate. Cursors that cannot seek (wildcard unions, phrases) read
/// through either way and cancel out of the comparison. No cutoff
/// constant: the crossover falls out of the lists' sizes (a driver
/// `log2(df)` times smaller than the rest).
fn seeking_is_cheaper(cursors: &[Cursor<'_>], rarest: &Rarest) -> bool {
    let mut merge = 0.0;
    let mut seeks = 0.0;
    for cursor in cursors {
        let Some(df) = cursor.stream.seekable_df() else {
            continue;
        };
        merge += df as f64;
        seeks += (df.max(1) as f64).log2();
    }
    // The driver unit's own cursors advance step by step, not by seek.
    for &at in &rarest.units[0] {
        if let Some(df) = cursors[at].stream.seekable_df() {
            seeks -= (df.max(1) as f64).log2();
        }
    }
    rarest.driver_df as f64 * (1.0 + seeks) < merge
}
