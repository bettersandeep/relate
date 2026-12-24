//! The delta tier's fold pass (ADR-0551 / ADR-0599 / ADR-0608): selecting
//! chunks due for sealing or orphan-tombstone reclamation, merging delta hops
//! into their sealed arena stream under the GC horizon, and updating the
//! two-pass stability baseline for below-knee chunks.

use relate_names::RelTypeId;

use crate::UsedSet;

use super::super::{reclaim, SealedRegion, Tombstone};
use super::{cmp_ts_desc, ChunkRef, ChunkVec, TypedAdj};

/// What a fold pass does with one selected chunk — the decision the
/// selection makes, handed to the fold so the two never re-derive it.
#[derive(Clone, Copy, Debug)]
enum FoldAction {
    /// Merge the chunk's delta into its sealed stream, reclaiming what the
    /// horizon frees.
    Fold,
    /// The below-floor zero-hop region: reclaim only the tombstones that
    /// name no position any more, leaving delta hops in place.
    Reclaim,
}

/// One chunk a fold pass takes: its type, and the action the fold takes on
/// it — the pair [`TypedAdj::due_chunks`] hands to [`TypedAdj::fold_due`].
#[derive(Clone, Copy, Debug)]
pub(super) struct FoldCandidate {
    pub(super) type_id: RelTypeId,
    action: FoldAction,
}

/// Per-chunk work classification shared by [`TypedAdj::due_chunks`],
/// [`TypedAdj::note_stable`], and [`TypedAdj::has_fold_work`].
#[derive(Clone, Copy, Debug)]
enum ChunkWork {
    None,
    NoteBaseline,
    Act(FoldAction),
}

/// Classify `chunk` at `horizon` against its optional sealed region (ADR-0551):
/// a never-sealed chunk at the floor (knee or adaptive held stability), a delta
/// past 25% of the sealed hops, a tombstone reclaimable at the GC horizon, or
/// a never-sealed chunk inside the stability band whose length should be noted.
fn classify_chunk(
    chunk: ChunkRef<'_>,
    sealed: Option<SealedRegion<'_>>,
    horizon: u64,
) -> ChunkWork {
    let type_id = chunk.type_id;
    let sealed_len = TypedAdj::sealed_len(sealed, type_id);
    if sealed.is_some_and(|region| region.reclaimable(type_id, horizon)) {
        // A tombstone reclaimable at the horizon folds, even on a zero-hop
        // chunk; a zero-hop region below the fold floor only reclaims orphan
        // tombstones without sealing the delta hops.
        return ChunkWork::Act(if sealed_len == 0 && !chunk.floor_admits_fold() {
            FoldAction::Reclaim
        } else {
            FoldAction::Fold
        });
    }
    if sealed_len > 0 {
        return if chunk.hops.len() * 4 > sealed_len {
            ChunkWork::Act(FoldAction::Fold)
        } else {
            ChunkWork::None
        };
    }
    // Never-sealed (or zero-hop tombstone-only) chunk: the floor gates the
    // first seal, and chunks below the knee in the stability band note their
    // length for the next pass.
    if chunk.floor_admits_fold() {
        ChunkWork::Act(FoldAction::Fold)
    } else if chunk.in_stability_band() {
        ChunkWork::NoteBaseline
    } else {
        ChunkWork::None
    }
}

/// The tombstones that still name a position: one whose id is in `sealed_ids`
/// (when a sealed stream exists), or a delete's tombstone whose live delta hop
/// it will hide once that hop folds in. The reclaim arm passes `None` for
/// `sealed_ids` because nothing is sealed for a zero-hop region.
fn live_tombstones(
    tombstones: Vec<Tombstone>,
    sealed_ids: Option<&UsedSet>,
    delta_ids: &UsedSet,
) -> Vec<Tombstone> {
    tombstones
        .into_iter()
        .filter(|t| {
            sealed_ids.is_some_and(|ids| ids.contains(&t.id))
                || (t.deleted.is_some() && delta_ids.contains(&t.id))
        })
        .collect()
}

impl TypedAdj {
    /// The chunks the pass folds at `horizon`, each with the action the
    /// fold takes on it. The caller takes the node's sealed region only
    /// when this is non-empty, so a node that never folds has no entry.
    pub(super) fn due_chunks(
        &self,
        sealed: Option<SealedRegion<'_>>,
        horizon: u64,
    ) -> Vec<FoldCandidate> {
        self.chunks
            .iter()
            .filter_map(|c| match classify_chunk(c, sealed, horizon) {
                ChunkWork::Act(action) => Some(FoldCandidate {
                    type_id: c.type_id,
                    action,
                }),
                ChunkWork::None | ChunkWork::NoteBaseline => None,
            })
            .collect()
    }

    /// Note every banded never-sealed chunk's current length as its stability
    /// baseline — the value the next pass's classification compares against.
    pub(super) fn note_stable(&mut self, sealed: Option<SealedRegion<'_>>) {
        let Some(chunks) = self.chunks.as_heap_slice_mut() else {
            return;
        };
        for chunk in chunks {
            if matches!(
                classify_chunk(ChunkRef::from_chunk(chunk), sealed, 0),
                ChunkWork::NoteBaseline
            ) {
                chunk.set_baseline(chunk.hops.len());
            }
        }
    }

    /// Whether this node has anything to do at `horizon`: chunks the fold
    /// would take, or stability baselines to note — one non-allocating walk.
    pub(crate) fn has_fold_work(&self, sealed: Option<SealedRegion<'_>>, horizon: u64) -> bool {
        self.chunks
            .iter()
            .any(|c| !matches!(classify_chunk(c, sealed, horizon), ChunkWork::None))
    }

    /// The node's whole fold pass at `horizon`, under the caller's write
    /// guard: select, fold, then note the survivors' lengths for the next
    /// pass's adaptive floor.
    pub(crate) fn fold_at(&mut self, sealed: SealedRegion<'_>, horizon: u64) {
        let candidates = self.due_chunks(Some(sealed), horizon);
        self.fold_due(sealed, &candidates, horizon);
        self.note_stable(Some(sealed));
    }

    /// Fold the selected chunks. Returns whether anything was folded.
    pub(super) fn fold_due(
        &mut self,
        sealed: SealedRegion<'_>,
        candidates: &[FoldCandidate],
        horizon: u64,
    ) -> bool {
        let mut changed = false;
        for candidate in candidates {
            // A selected chunk is still present when its turn comes:
            // `fold_chunk` removes only the chunk it just folded, and the
            // selection holds each type id once.
            let ci = self
                .chunks
                .iter()
                .position(|c| c.type_id == candidate.type_id)
                .expect("a selected chunk is still present");
            changed |= match candidate.action {
                FoldAction::Reclaim => self.reclaim_orphans(sealed, ci),
                FoldAction::Fold => self.fold_chunk(sealed, ci, horizon),
            };
        }
        changed
    }

    /// Fold the chunk at `ci` into its sealed stream. An empty delta with
    /// no reclaimable tombstone is a true no-op (no re-encode, ADR-0551).
    fn fold_chunk(&mut self, sealed: SealedRegion<'_>, ci: usize, horizon: u64) -> bool {
        let (type_id, mut delta) = if let Some(type_id) = self.chunks.sealed_single_type() {
            debug_assert_eq!(ci, 0);
            (type_id, Vec::new())
        } else {
            let type_id = self.chunks.get(ci).expect("selected chunk exists").type_id;
            let delta = self.chunks.with_vec_mut(|chunks| chunks[ci].take_hops());
            (type_id, delta)
        };
        let (mut hops, tombstones) = (sealed.decoded(type_id), sealed.tombstones(type_id));
        if hops.is_empty() && delta.is_empty() && tombstones.is_empty() {
            self.chunks.compact_if_sealed_single();
            return false;
        }
        let (sealed_hops, sealed_tombstones) = (hops.len(), tombstones.len());
        let kept = reclaim(&mut hops, &mut delta, tombstones, horizon);
        let sealed_ids: UsedSet = hops.iter().map(|h| h.id).collect();
        let delta_ids: UsedSet = delta.iter().map(|h| h.id).collect();
        let kept = live_tombstones(kept, Some(&sealed_ids), &delta_ids);
        let reclaimed = hops.len() != sealed_hops || kept.len() != sealed_tombstones;
        if delta.is_empty() && !reclaimed {
            self.chunks.compact_if_sealed_single();
            return false;
        }
        // A tombstone whose sealed stamp is below its delete stamp cannot
        // fold with the id's live delta hop: it would hide the hop from
        // every reader at or after the sealed stamp, while a reader between
        // the two stamps still needs it (a reposition, or a delete that
        // followed one). A delete that superseded the sealed position itself
        // hides the hop no earlier than its own delete, so the hop folds in
        // under its tombstone.
        let blocked_by_reposition = kept
            .iter()
            .any(|t| t.deleted != Some(t.xmax) && delta_ids.contains(&t.id));
        if blocked_by_reposition {
            // The reclaim still applies to the sealed stream; only the delta
            // hops wait for their own delete stamp and stay delta.
            let written = reclaimed && sealed.put_chunk(type_id, &hops, kept);
            self.chunks
                .with_vec_mut(|chunks| chunks[ci].set_hops(delta));
            self.chunks.compact_if_sealed_single();
            return written;
        }
        hops.extend_from_slice(&delta);
        hops.sort_unstable_by(cmp_ts_desc);
        if !sealed.put_chunk(type_id, &hops, kept) {
            // Tier walls refused the append (ADR-0599): hand the original
            // delta hops back untouched so sealed hops are never duplicated.
            if !delta.is_empty() {
                self.chunks
                    .with_vec_mut(|chunks| chunks[ci].set_hops(delta));
            }
            self.chunks.compact_if_sealed_single();
            return false;
        }
        if self.chunks.sealed_single_type().is_some() {
            if hops.is_empty() {
                // Fully reclaimed: the type's iteration slot goes with it.
                self.chunks = ChunkVec::new();
            }
        } else {
            self.chunks.with_vec_mut(|chunks| {
                if hops.is_empty() {
                    // Fully reclaimed: the type's iteration slot goes with it.
                    chunks.remove(ci);
                } else {
                    // Consumed into the sealed stream: reset the stability baseline so
                    // any future growth must hold its new length across two passes.
                    chunks[ci].mark_sealed();
                }
            });
            self.chunks.compact_if_sealed_single();
        }
        true
    }

    /// The reclaim arm's work ([`FoldAction::Reclaim`]): a zero-hop region
    /// is a never-sealed type that only recorded tombstones, so below the
    /// floor the fold reclaims only tombstones that name no position any more,
    /// leaving the delta hops untouched in place.
    fn reclaim_orphans(&mut self, sealed: SealedRegion<'_>, ci: usize) -> bool {
        let chunk = self.chunks.get(ci).expect("selected chunk exists");
        let type_id = chunk.type_id;
        let tombstones = sealed.tombstones(type_id);
        let sealed_tombstones = tombstones.len();
        let delta_ids: UsedSet = chunk.hops.iter().map(|h| h.id).collect();
        let kept = live_tombstones(tombstones, None, &delta_ids);
        if kept.len() == sealed_tombstones {
            return false;
        }
        sealed.put_chunk(type_id, &[], kept)
    }
}
