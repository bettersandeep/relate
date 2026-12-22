//! The corrected posting stream (ADR-0973): one exact term's stale list read
//! through a delta overlay ([`super::super::delta`]).

use super::super::delta::{AddedPosting, TermDelta};
use super::bm25_score;
use crate::fulltext_corpus::{DocTfIter, FieldStats};

/// What scores one corrected entry: the alternative's weight and the field's
/// corrected `idf` and average length (a fresh corpus's figures).
#[derive(Clone, Copy)]
pub(in super::super) struct Scoring {
    pub(in super::super) weight: f64,
    pub(in super::super) idf: f64,
    pub(in super::super) avgdl: f64,
}

/// A stale posting list with every edited document's entry skipped.
struct SkipEdited<'a> {
    base: DocTfIter<'a>,
    /// The edited documents, ascending.
    edited: &'a [u32],
    at: usize,
}

impl Iterator for SkipEdited<'_> {
    type Item = (u32, u32);

    fn next(&mut self) -> Option<(u32, u32)> {
        for (doc, tf) in self.base.by_ref() {
            self.at += self.edited[self.at..].partition_point(|&edited| edited < doc);
            if self.edited.get(self.at) != Some(&doc) {
                return Some((doc, tf));
            }
        }
        None
    }
}

/// One exact alternative's weighted BM25 per carrying document, as a fresh
/// corpus would give it: the stale list with every edited document's entry
/// skipped and the edited documents' fresh entries merged in at their
/// document positions, scored with the corrected figures. (The two heads are
/// kept by hand: `Peekable` would make the source invariant in its lifetime.)
pub(in super::super) struct CorrectedList<'a> {
    pub(super) df: usize,
    stale: SkipEdited<'a>,
    stale_head: Option<(u32, u32)>,
    fresh: std::vec::IntoIter<AddedPosting>,
    fresh_head: Option<AddedPosting>,
    scoring: Scoring,
    stat: &'a FieldStats,
}

impl<'a> CorrectedList<'a> {
    /// `stale` is the field's stored list for the term (`None` when the stale
    /// field has none), `edited` the overlay's edited documents, `term`
    /// the corrected frequency and their new entries.
    pub(in super::super) fn new(
        stale: Option<DocTfIter<'a>>,
        edited: &'a [u32],
        term: TermDelta,
        scoring: Scoring,
        stat: &'a FieldStats,
    ) -> Self {
        let mut stale = SkipEdited {
            base: stale.unwrap_or_else(DocTfIter::empty),
            edited,
            at: 0,
        };
        let stale_head = stale.next();
        let mut fresh = term.added.into_iter();
        let fresh_head = fresh.next();
        Self {
            df: term.df,
            stale,
            stale_head,
            fresh,
            fresh_head,
            scoring,
            stat,
        }
    }
    pub(super) fn seek_ge(&mut self, target: u32) {
        if self.stale_head.is_some_and(|(doc, _)| doc < target) {
            self.stale.base.seek_ge(target);
            self.stale_head = self.stale.next();
        }
        if self.fresh_head.is_some_and(|entry| entry.doc < target) {
            let skip = self
                .fresh
                .as_slice()
                .partition_point(|entry| entry.doc < target);
            self.fresh_head = self.fresh.nth(skip);
        }
    }
}

impl Iterator for CorrectedList<'_> {
    type Item = (u32, f64);

    fn next(&mut self) -> Option<(u32, f64)> {
        let Scoring { weight, idf, avgdl } = self.scoring;
        let take_stale = match (self.stale_head, self.fresh_head) {
            (None, None) => return None,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((doc, _)), Some(fresh)) => doc < fresh.doc,
        };
        if take_stale {
            let (doc, tf) = self.stale_head?;
            self.stale_head = self.stale.next();
            let dl = self.stat.doc_len(doc);
            Some((doc, bm25_score(weight, idf, f64::from(tf), dl, avgdl)))
        } else {
            let fresh = self.fresh_head?;
            self.fresh_head = self.fresh.next();
            let dl = f64::from(fresh.len);
            Some((
                fresh.doc,
                bm25_score(weight, idf, f64::from(fresh.tf), dl, avgdl),
            ))
        }
    }
}
