//! Compact chunk storage for [`TypedAdj`]: stores a single empty sealed chunk
//! inline (0 heap bytes) while keeping `size_of::<TypedAdj>() == 24` and
//! `size_of::<Option<TypedAdj>>() == 24` via `NonNull`'s null niche.

use std::fmt;
use std::mem::ManuallyDrop;
#[cfg(test)]
use std::ops::Index;
use std::ptr::NonNull;

use relate_names::RelTypeId;

#[cfg(test)]
use super::{resolve, Hop};
use super::{AdjHop, ChunkStability, DeltaChunk, COMPACTION_DELTA_FLOOR, STABILITY_SEAL_FLOOR};

/// Sentinel `cap` value encoding an inline single empty sealed chunk.
/// A live `Vec<DeltaChunk>` never reaches `usize::MAX` capacity because
/// `DeltaChunk` is non-ZST and Rust allocations are bounded by `isize::MAX`.
const SEALED_SINGLE_CAP: usize = usize::MAX;

const _: () = assert!(std::mem::size_of::<DeltaChunk>() > 0);

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<super::TypedAdj>() == 24);
    assert!(std::mem::size_of::<Option<super::TypedAdj>>() == 24);
};

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<DeltaChunk>;
};

/// Read-only view of one chunk entry, whether stored inline as a sealed
/// single-type placeholder or backed by a heap `DeltaChunk`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChunkRef<'a> {
    pub type_id: RelTypeId,
    pub hops: &'a [AdjHop],
    absent: u32,
    stability: ChunkStability,
}

impl<'a> ChunkRef<'a> {
    #[inline]
    pub(super) fn empty(type_id: RelTypeId) -> Self {
        Self {
            type_id,
            hops: &[],
            absent: 0,
            stability: ChunkStability::Unnoted,
        }
    }

    #[inline]
    pub(super) fn from_chunk(chunk: &'a DeltaChunk) -> Self {
        Self {
            type_id: chunk.type_id,
            hops: &chunk.hops,
            absent: chunk.absent_len(),
            stability: chunk.stability(),
        }
    }

    #[inline]
    pub(crate) fn absent_len(&self) -> u32 {
        self.absent
    }

    #[inline]
    pub(super) fn in_stability_band(&self) -> bool {
        self.hops.len() >= STABILITY_SEAL_FLOOR && self.hops.len() < COMPACTION_DELTA_FLOOR
    }

    #[inline]
    pub(super) fn floor_admits_fold(&self) -> bool {
        self.hops.len() >= COMPACTION_DELTA_FLOOR
            || (self.in_stability_band() && self.stability.is_held_at(self.hops.len()))
    }

    #[cfg(test)]
    pub(super) fn to_hops(self) -> Vec<Hop> {
        (0..self.hops.len())
            .map(|i| resolve(self.hops, self.absent, i))
            .collect()
    }
}

/// Iterator over [`ChunkVec`] yielding [`ChunkRef`] entries in first-seen type
/// order.
pub(crate) enum ChunkIter<'a> {
    SealedSingle(Option<RelTypeId>),
    Heap(std::slice::Iter<'a, DeltaChunk>),
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = ChunkRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::SealedSingle(slot) => slot.take().map(ChunkRef::empty),
            Self::Heap(iter) => iter.next().map(ChunkRef::from_chunk),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len();
        (len, Some(len))
    }
}

impl ExactSizeIterator for ChunkIter<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::SealedSingle(slot) => usize::from(slot.is_some()),
            Self::Heap(iter) => iter.len(),
        }
    }
}

/// Per-node chunk list: either an inline single empty sealed chunk (0 heap
/// bytes, `cap == SEALED_SINGLE_CAP`, `len == type_id.raw() as usize`) or a
/// heap `Vec<DeltaChunk>` (`cap != SEALED_SINGLE_CAP`).
///
/// `ptr` is always `NonNull`, preserving the null niche so
/// `size_of::<Option<ChunkVec>>() == 24`.
pub(crate) struct ChunkVec {
    ptr: NonNull<DeltaChunk>,
    len: usize,
    cap: usize,
}

// SAFETY: `ChunkVec` owns its heap `Vec<DeltaChunk>` (or stores an inline
// `RelTypeId` with no heap allocation), and `DeltaChunk` is `Send`.
unsafe impl Send for ChunkVec {}

// SAFETY: `ChunkVec` exposes shared references only to immutable `DeltaChunk`
// elements (or copies an inline `RelTypeId`), and `DeltaChunk` is `Sync`.
unsafe impl Sync for ChunkVec {}

impl ChunkVec {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            ptr: NonNull::dangling(),
            len: 0,
            cap: 0,
        }
    }

    #[inline]
    pub(crate) fn sealed_single(type_id: RelTypeId) -> Self {
        Self {
            ptr: NonNull::dangling(),
            len: type_id.raw() as usize,
            cap: SEALED_SINGLE_CAP,
        }
    }

    fn from_vec(v: Vec<DeltaChunk>) -> Self {
        let mut v = ManuallyDrop::new(v);
        let cap = v.capacity();
        debug_assert!(cap != SEALED_SINGLE_CAP);
        // SAFETY: `Vec::as_mut_ptr` is always non-null (dangling when cap == 0).
        let ptr = unsafe { NonNull::new_unchecked(v.as_mut_ptr()) };
        Self {
            ptr,
            len: v.len(),
            cap,
        }
    }

    fn into_vec(self) -> Vec<DeltaChunk> {
        let this = ManuallyDrop::new(self);
        if this.cap == SEALED_SINGLE_CAP {
            let mut v = vec![DeltaChunk::empty(RelTypeId::from_raw(this.len as u32))];
            crate::memory::fit_reserved(&mut v);
            v
        } else {
            // SAFETY: `ptr`, `len`, and `cap` came from a live `Vec<DeltaChunk>`.
            unsafe { Vec::from_raw_parts(this.ptr.as_ptr(), this.len, this.cap) }
        }
    }

    #[inline]
    pub(crate) fn sealed_single_type(&self) -> Option<RelTypeId> {
        (self.cap == SEALED_SINGLE_CAP).then(|| RelTypeId::from_raw(self.len as u32))
    }

    #[inline]
    fn as_heap_slice(&self) -> &[DeltaChunk] {
        debug_assert!(self.cap != SEALED_SINGLE_CAP);
        // SAFETY: when `cap != SEALED_SINGLE_CAP`, `ptr` and `len` name a live
        // `Vec<DeltaChunk>` allocation (or dangling + 0).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub(super) fn as_heap_slice_mut(&mut self) -> Option<&mut [DeltaChunk]> {
        if self.cap == SEALED_SINGLE_CAP {
            return None;
        }
        // SAFETY: when `cap != SEALED_SINGLE_CAP`, `ptr` and `len` name a live
        // `Vec<DeltaChunk>` allocation (or dangling + 0) with unique access.
        Some(unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) })
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        if self.cap == SEALED_SINGLE_CAP {
            1
        } else {
            self.len
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        if self.cap == SEALED_SINGLE_CAP {
            0
        } else {
            self.cap
        }
    }

    #[inline]
    pub(crate) fn get(&self, idx: usize) -> Option<ChunkRef<'_>> {
        if let Some(tid) = self.sealed_single_type() {
            (idx == 0).then(|| ChunkRef::empty(tid))
        } else {
            self.as_heap_slice().get(idx).map(ChunkRef::from_chunk)
        }
    }

    #[inline]
    pub(crate) fn iter(&self) -> ChunkIter<'_> {
        if let Some(tid) = self.sealed_single_type() {
            ChunkIter::SealedSingle(Some(tid))
        } else {
            ChunkIter::Heap(self.as_heap_slice().iter())
        }
    }

    /// Run `f` on the materialized heap `Vec<DeltaChunk>`. Unwind-safe: if `f`
    /// panics, `self` is left empty and the temporary `Vec` drops cleanly.
    pub(super) fn with_vec_mut<R>(&mut self, f: impl FnOnce(&mut Vec<DeltaChunk>) -> R) -> R {
        let mut v = std::mem::take(self).into_vec();
        let out = f(&mut v);
        *self = Self::from_vec(v);
        out
    }

    /// Release the heap `Vec<DeltaChunk>` when the node holds zero chunks or a
    /// single completely empty sealed chunk (`hops.is_empty()` and
    /// `absent_len() == 0`).
    pub(super) fn compact_if_sealed_single(&mut self) {
        if self.cap == SEALED_SINGLE_CAP {
            return;
        }
        if self.len == 0 {
            if self.cap != 0 {
                *self = Self::new();
            }
            return;
        }
        if self.len == 1 {
            let chunk = &self.as_heap_slice()[0];
            if chunk.hops.is_empty() && chunk.absent_len() == 0 {
                let type_id = chunk.type_id;
                *self = Self::sealed_single(type_id);
            }
        }
    }
}

impl Default for ChunkVec {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ChunkVec {
    fn drop(&mut self) {
        if self.cap != SEALED_SINGLE_CAP && self.cap != 0 {
            // SAFETY: `ptr`, `len`, and `cap` came from a live `Vec<DeltaChunk>`.
            let _ = unsafe { Vec::from_raw_parts(self.ptr.as_ptr(), self.len, self.cap) };
        }
    }
}

impl Clone for ChunkVec {
    fn clone(&self) -> Self {
        if let Some(tid) = self.sealed_single_type() {
            Self::sealed_single(tid)
        } else {
            let mut v = self.as_heap_slice().to_vec();
            crate::memory::fit_reserved(&mut v);
            Self::from_vec(v)
        }
    }
}

impl fmt::Debug for ChunkVec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> IntoIterator for &'a ChunkVec {
    type Item = ChunkRef<'a>;
    type IntoIter = ChunkIter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
impl Index<usize> for ChunkVec {
    type Output = DeltaChunk;

    #[inline]
    fn index(&self, idx: usize) -> &Self::Output {
        assert!(
            self.cap != SEALED_SINGLE_CAP,
            "cannot index DeltaChunk directly on an inline sealed single chunk"
        );
        &self.as_heap_slice()[idx]
    }
}
