//! Paged id-indexed slots for the four core stores (ADR-0532, ADR-1024).
//!
//! Each store holds a bounded directory of fixed-size [`ID_PAGE_SIZE`] (1,024)
//! pages. A lookup is a shift, a mask, and two array indexes under a short read
//! lock. Each live page grows its slot vector on the `dense_reserved` ladder
//! (ADR-0617) up to 1,024 slots (zero slack on full pages), and frees its slot
//! buffer immediately when its last occupied slot is removed.
//!
//! An id at or above [`crate::memory::ID_MAX_PAGED_IDS`] — or whose reservation
//! cannot be allocated — is one side-map entry, so a wide id never reserves a
//! large directory.
//!
//! Do not call back into the same store while one of its guards is alive,
//! including from [`IdVec::for_each`]: the lock is not re-entrant.

use std::collections::HashMap;
use std::mem::{replace, size_of};
use std::ops::{Deref, DerefMut};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use relate_core::Result;

use crate::memory::{
    grow_dense_reserved, id_page_coords, id_vec_bytes, overflow_entry_bytes, PagedPlacement,
    PagedSpan, ID_PAGE_MASK, ID_PAGE_SHIFT, ID_PAGE_SIZE,
};

/// One fixed-capacity page of up to [`ID_PAGE_SIZE`] slots. An empty page holds
/// `slots.is_empty()` (zero heap allocation) and `live == 0`.
#[derive(Debug)]
struct Page<T> {
    slots: Vec<Option<T>>,
    live: u16,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            live: 0,
        }
    }
}

const _: () = assert!(ID_PAGE_SIZE <= u16::MAX as usize);

impl<T> Page<T> {
    fn slot_bytes(&self) -> u64 {
        id_vec_bytes(self.slots.len(), slot::<T>())
    }

    fn dec_live_by(&mut self, n: u16) {
        self.live = self
            .live
            .checked_sub(n)
            .expect("live count tracks occupied slots");
    }

    /// Release the slot buffer when the page has no live entries left,
    /// returning the freed byte reservation (`0` if still occupied).
    fn release_if_empty(&mut self) -> u64 {
        if self.live == 0 && !self.slots.is_empty() {
            let freed = self.slot_bytes();
            self.slots = Vec::new();
            freed
        } else {
            0
        }
    }
}

/// `None` is a hole: a deleted id, or an id below the highest one stored.
#[derive(Debug)]
pub(super) struct IdVec<T> {
    slots: RwLock<Store<T>>,
}

#[derive(Debug)]
struct Store<T> {
    pages: Vec<Page<T>>,
    /// Exact sum of `p.slot_bytes()` across `pages`, maintained incrementally
    /// so [`IdVec::array_bytes`] stays O(1).
    page_slot_bytes: u64,
    /// High-water `idx + 1` of paged inserts (holes included).
    span: usize,
    overflow: HashMap<i64, T>,
}

impl<T> Default for Store<T> {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            page_slot_bytes: 0,
            span: 0,
            overflow: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy)]
enum Loc {
    Paged { page: usize, slot: usize },
    Overflow(i64),
}

/// A read guard for one occupied slot.
pub(super) struct IdRef<'a, T> {
    guard: RwLockReadGuard<'a, Store<T>>,
    loc: Loc,
}

/// A batch read guard over the entire store, acquired once per morsel so
/// multi-thread scans avoid per-node `RwLock::read()` contention.
pub(super) struct IdReadGuard<'a, T>(RwLockReadGuard<'a, Store<T>>);

impl<T> IdReadGuard<'_, T> {
    #[inline]
    pub(super) fn get(&self, id: &i64) -> Option<&T> {
        let idx = index(*id)?;
        let loc = occupied(&self.0, *id, idx)?;
        self.0.read_at(&loc)
    }
}

impl<T> Deref for IdRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard.read_at(&self.loc).expect("the slot is occupied")
    }
}

/// A write guard for one occupied slot.
pub(super) struct IdMut<'a, T> {
    guard: RwLockWriteGuard<'a, Store<T>>,
    loc: Loc,
}

impl<T> Deref for IdMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard.read_at(&self.loc).expect("the slot is occupied")
    }
}

impl<T> DerefMut for IdMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard
            .read_mut_at(&self.loc)
            .expect("the slot is occupied")
    }
}

pub(super) enum Entry<'a, T> {
    Occupied(Occupied<'a, T>),
    Vacant(Vacant<'a, T>),
}

pub(super) struct Occupied<'a, T> {
    guard: RwLockWriteGuard<'a, Store<T>>,
    loc: Loc,
}

impl<'a, T> Occupied<'a, T> {
    pub(super) fn get_mut(&mut self) -> &mut T {
        self.guard
            .read_mut_at(&self.loc)
            .expect("the slot is occupied")
    }
}

pub(super) struct Vacant<'a, T> {
    guard: RwLockWriteGuard<'a, Store<T>>,
    loc: Loc,
}

impl<'a, T> Vacant<'a, T> {
    pub(super) fn insert(&mut self, value: T) -> &mut T {
        self.guard.write_at(&self.loc, Some(value));
        self.guard
            .read_mut_at(&self.loc)
            .expect("the slot was just filled")
    }
}

impl<'a, T: Default> Entry<'a, T> {
    pub(super) fn or_default(&mut self) -> &mut T {
        match self {
            Self::Occupied(slot) => slot.get_mut(),
            Self::Vacant(slot) => slot.insert(T::default()),
        }
    }
}

fn index(id: i64) -> Option<usize> {
    usize::try_from(id).ok()
}

/// The dense slot stride — the one number the placement gate's growth and
/// the floor's charge must price identically (ADR-0617, ADR-1024).
pub(super) fn slot<T>() -> u64 {
    size_of::<Option<T>>() as u64
}

/// The page-directory entry stride — priced identically by [`IdVec::array_bytes`]
/// and [`PagedPlacement::classify`].
pub(super) fn page_dir_stride<T>() -> u64 {
    size_of::<Page<T>>() as u64
}

/// Where an occupied id lives. A paged hole does not hide a side-map entry:
/// growth can extend a page past an id that was placed aside when its
/// reservation did not fit.
#[inline]
fn occupied<T>(store: &Store<T>, id: i64, idx: usize) -> Option<Loc> {
    if let Some((page, slot)) = id_page_coords(idx) {
        if let Some(p) = store.pages.get(page) {
            if slot < p.slots.len() && p.slots[slot].is_some() {
                return Some(Loc::Paged { page, slot });
            }
        }
    }
    if store.overflow.contains_key(&id) {
        Some(Loc::Overflow(id))
    } else {
        None
    }
}

/// Grow the directory and target page to cover `idx` under the one
/// [`PagedPlacement`] policy. Returns `Some((page, slot))` when placed in a
/// page, or `None` when `idx` belongs in the overflow side map.
fn try_grow<T>(store: &mut Store<T>, idx: usize) -> Option<(usize, usize)> {
    let (page_idx, slot_idx) = id_page_coords(idx)?;
    let cur_page_len = store.pages.get(page_idx).map_or(0, |p| p.slots.len());
    match PagedPlacement::classify(
        store.pages.len(),
        cur_page_len,
        idx,
        page_dir_stride::<T>(),
        slot::<T>(),
    ) {
        PagedPlacement::Inside => {
            store.span = store.span.max(idx + 1);
            Some((page_idx, slot_idx))
        }
        PagedPlacement::Grew {
            dir_len, page_len, ..
        } => {
            if dir_len > store.pages.len()
                && !grow_dense_reserved(&mut store.pages, dir_len, Page::default)
            {
                return None;
            }
            let page = &mut store.pages[page_idx];
            if page_len > page.slots.len() {
                let before = page.slot_bytes();
                if !grow_dense_reserved(&mut page.slots, page_len, || None) {
                    return None;
                }
                let after = page.slot_bytes();
                store.page_slot_bytes = store.page_slot_bytes + after - before;
            }
            store.span = store.span.max(idx + 1);
            Some((page_idx, slot_idx))
        }
        PagedPlacement::SideEntry => None,
    }
}

/// Where `id` sits under an already held write lock: its occupied location,
/// or the vacant location the placement policy gives it.
enum Placed {
    Occupied(Loc),
    Vacant(Loc),
}

fn place<T>(store: &mut Store<T>, id: i64, idx: usize) -> Placed {
    if let Some(loc) = occupied(store, id, idx) {
        return Placed::Occupied(loc);
    }
    match try_grow(store, idx) {
        Some((page, slot)) => Placed::Vacant(Loc::Paged { page, slot }),
        None => Placed::Vacant(Loc::Overflow(id)),
    }
}

impl Placed {
    fn loc(self) -> Loc {
        match self {
            Self::Occupied(loc) | Self::Vacant(loc) => loc,
        }
    }
}

/// The occupied paged slots in `range` (clamped to `store.span`), in id order,
/// skipping empty pages in O(1).
fn walk_dense<T>(store: &Store<T>, range: std::ops::Range<usize>, mut f: impl FnMut(i64, &T)) {
    let end = range.end.min(store.span);
    if range.start >= end {
        return;
    }
    let first_page = range.start >> ID_PAGE_SHIFT;
    let last_page = ((end - 1) >> ID_PAGE_SHIFT).min(store.pages.len().saturating_sub(1));
    for page_idx in first_page..=last_page {
        let page = &store.pages[page_idx];
        if page.live == 0 {
            continue;
        }
        let page_base = page_idx << ID_PAGE_SHIFT;
        let lo = range.start.saturating_sub(page_base);
        let hi = (end - page_base).min(page.slots.len());
        for slot_idx in lo..hi {
            if let Some(value) = &page.slots[slot_idx] {
                let id = i64::try_from(page_base + slot_idx).expect("a paged id fits i64");
                f(id, value);
            }
        }
    }
}

/// Every overflow side-map entry.
fn walk_overflow<T>(store: &Store<T>, mut f: impl FnMut(i64, &T)) {
    for (id, value) in &store.overflow {
        f(*id, value);
    }
}

impl<T> Store<T> {
    #[inline]
    fn read_at(&self, loc: &Loc) -> Option<&T> {
        match *loc {
            Loc::Paged { page, slot } => self.pages[page].slots[slot].as_ref(),
            Loc::Overflow(id) => self.overflow.get(&id),
        }
    }

    #[inline]
    fn read_mut_at(&mut self, loc: &Loc) -> Option<&mut T> {
        match *loc {
            Loc::Paged { page, slot } => self.pages[page].slots[slot].as_mut(),
            Loc::Overflow(id) => self.overflow.get_mut(&id),
        }
    }

    /// Store `value` at `loc` and return the value it held. When clearing the
    /// last live slot in a page, frees the page's slot buffer immediately and
    /// decrements `page_slot_bytes`.
    fn write_at(&mut self, loc: &Loc, value: Option<T>) -> Option<T> {
        match *loc {
            Loc::Paged { page, slot } => {
                let p = &mut self.pages[page];
                let inserting = value.is_some();
                let prev = replace(&mut p.slots[slot], value);
                match (prev.is_some(), inserting) {
                    (false, true) => p.live += 1,
                    (true, false) => {
                        p.dec_live_by(1);
                        self.page_slot_bytes -= p.release_if_empty();
                    }
                    _ => {}
                }
                prev
            }
            Loc::Overflow(id) => match value {
                Some(value) => self.overflow.insert(id, value),
                None => self.overflow.remove(&id),
            },
        }
    }

    fn array_bytes(&self) -> u64 {
        id_vec_bytes(self.pages.len(), page_dir_stride::<T>())
            + self.page_slot_bytes
            + self.overflow.len() as u64 * overflow_entry_bytes(size_of::<T>() as u64)
    }
}

impl<T> Default for IdVec<T> {
    fn default() -> Self {
        Self {
            slots: RwLock::new(Store::default()),
        }
    }
}

/// One read of an id store's slot placement — the census harness's view
/// (research-only, ADR-0476).
#[cfg(feature = "research")]
#[derive(Debug, Clone, Copy)]
pub(super) struct SlotCounts {
    /// Logical paged span, holes included; side-map ids are not in it.
    pub span: usize,
    /// Occupied paged slots.
    pub occupied: usize,
    /// Side-map entries (ids past the page directory cap).
    pub side: usize,
}

#[cfg(feature = "research")]
impl SlotCounts {
    /// Occupied slots, paged and side map together.
    pub fn len(&self) -> usize {
        self.occupied + self.side
    }

    /// Logical paged span, holes included.
    pub fn span(&self) -> usize {
        self.span
    }
}

impl<T> IdVec<T> {
    #[allow(dead_code)]
    fn new() -> Self {
        Self::default()
    }

    /// Occupied slots, paged and side map together.
    #[allow(dead_code)]
    pub(super) fn len(&self) -> usize {
        let store = self.slots.read().expect("id store lock");
        store
            .pages
            .iter()
            .map(|p| usize::from(p.live))
            .sum::<usize>()
            + store.overflow.len()
    }

    /// Logical paged span (`max_paged_idx + 1`), holes included. Side-map ids
    /// are not in it.
    pub(super) fn span(&self) -> usize {
        self.slots.read().expect("id store lock").span
    }

    /// Compact paged-span seed for admission estimation (`DenseSpans`).
    pub(super) fn paged_span(&self) -> PagedSpan {
        let store = self.slots.read().expect("id store lock");
        PagedSpan {
            dir_len: store.pages.len(),
            tail_len: store.pages.last().map_or(0, |p| p.slots.len()),
        }
    }

    /// Current slot-vector length of `page_idx` (0 when absent or freed).
    pub(super) fn page_len(&self, page_idx: usize) -> usize {
        self.slots
            .read()
            .expect("id store lock")
            .pages
            .get(page_idx)
            .map_or(0, |p| p.slots.len())
    }

    /// O(1) one-sided upper bound on live entries: paged span (holes included)
    /// plus side-map entries, with no slot iteration.
    pub(super) fn upper_len(&self) -> usize {
        let store = self.slots.read().expect("id store lock");
        store.span + store.overflow.len()
    }

    /// The census harness's one read of the slot placement (research-only).
    #[cfg(feature = "research")]
    pub(super) fn slot_counts(&self) -> SlotCounts {
        let store = self.slots.read().expect("id store lock");
        SlotCounts {
            span: store.span,
            occupied: store.pages.iter().map(|p| usize::from(p.live)).sum(),
            side: store.overflow.len(),
        }
    }

    /// Reserved directory + live-page slot bytes, plus one side-map entry per
    /// overflow id. O(1).
    pub(super) fn array_bytes(&self) -> u64 {
        self.slots.read().expect("id store lock").array_bytes()
    }

    pub(super) fn contains_key(&self, id: &i64) -> bool {
        let Some(idx) = index(*id) else {
            return false;
        };
        let store = self.slots.read().expect("id store lock");
        occupied(&store, *id, idx).is_some()
    }

    #[allow(dead_code)]
    pub(super) fn is_empty(&self) -> bool {
        let store = self.slots.read().expect("id store lock");
        store.overflow.is_empty() && store.pages.iter().all(|p| p.live == 0)
    }

    pub(super) fn read_guard(&self) -> IdReadGuard<'_, T> {
        IdReadGuard(self.slots.read().expect("id store lock"))
    }

    pub(super) fn get(&self, id: &i64) -> Option<IdRef<'_, T>> {
        let idx = index(*id)?;
        let guard = self.slots.read().expect("id store lock");
        let loc = occupied(&guard, *id, idx)?;
        Some(IdRef { guard, loc })
    }

    pub(super) fn get_mut(&self, id: &i64) -> Option<IdMut<'_, T>> {
        let idx = index(*id)?;
        let guard = self.slots.write().expect("id store lock");
        let loc = occupied(&guard, *id, idx)?;
        Some(IdMut { guard, loc })
    }

    pub(super) fn insert(&self, id: i64, value: T) -> Option<T> {
        let idx = index(id).expect("id fits an index");
        let mut store = self.slots.write().expect("id store lock");
        let loc = place(&mut store, id, idx).loc();
        store.write_at(&loc, Some(value))
    }

    /// Drop the value, freeing the page's slot buffer immediately if this was
    /// its last live entry.
    pub(super) fn remove(&self, id: &i64) -> Option<T> {
        let idx = index(*id)?;
        let mut store = self.slots.write().expect("id store lock");
        let loc = occupied(&store, *id, idx)?;
        store.write_at(&loc, None)
    }

    /// Drop the value when `pred` holds, checked under the same write lock as
    /// the removal; frees the page if it becomes empty.
    pub(super) fn remove_if(&self, id: &i64, pred: impl FnOnce(&T) -> bool) -> Option<T> {
        let idx = index(*id)?;
        let mut store = self.slots.write().expect("id store lock");
        let loc = occupied(&store, *id, idx)?;
        if !store.read_at(&loc).is_some_and(pred) {
            return None;
        }
        store.write_at(&loc, None)
    }

    pub(super) fn retain(&self, mut f: impl FnMut(&i64, &mut T) -> bool) {
        let mut store = self.slots.write().expect("id store lock");
        for page_idx in 0..store.pages.len() {
            if store.pages[page_idx].live == 0 {
                continue;
            }
            let page_base = page_idx << ID_PAGE_SHIFT;
            let page = &mut store.pages[page_idx];
            let mut removed = 0u16;
            for (slot_idx, slot) in page.slots.iter_mut().enumerate() {
                let Some(val) = slot.as_mut() else {
                    continue;
                };
                let id = i64::try_from(page_base + slot_idx).expect("a paged id fits i64");
                if !f(&id, val) {
                    *slot = None;
                    removed += 1;
                }
            }
            page.dec_live_by(removed);
            store.page_slot_bytes -= page.release_if_empty();
        }
        let ids: Vec<i64> = store.overflow.keys().copied().collect();
        for id in ids {
            let keep = f(
                &id,
                store
                    .overflow
                    .get_mut(&id)
                    .expect("the side entry is present"),
            );
            if !keep {
                store.overflow.remove(&id);
            }
        }
    }

    pub(super) fn clear(&self) {
        let mut store = self.slots.write().expect("id store lock");
        // Drop all buffers so a wiped store holds zero resident memory.
        *store = Store::default();
    }

    /// Walk occupied slots under the read lock. The closure must not call
    /// back into this store.
    pub(super) fn for_each(&self, mut f: impl FnMut(i64, &T)) {
        let store = self.slots.read().expect("id store lock");
        walk_dense(&store, 0..store.span, &mut f);
        walk_overflow(&store, f);
    }

    /// Walk the occupied paged slots whose index is in `range`, under one
    /// read lock — the split-friendly half of [`IdVec::for_each`].
    pub(super) fn for_each_dense(&self, range: std::ops::Range<usize>, f: impl FnMut(i64, &T)) {
        walk_dense(&self.slots.read().expect("id store lock"), range, f);
    }

    /// Walk the overflow side map under the read lock.
    pub(super) fn for_each_overflow(&self, f: impl FnMut(i64, &T)) {
        walk_overflow(&self.slots.read().expect("id store lock"), f);
    }

    pub(super) fn entry(&self, id: i64) -> Entry<'_, T> {
        let idx = index(id).expect("id fits an index");
        let mut guard = self.slots.write().expect("id store lock");
        match place(&mut guard, id, idx) {
            Placed::Occupied(loc) => Entry::Occupied(Occupied { guard, loc }),
            Placed::Vacant(loc) => Entry::Vacant(Vacant { guard, loc }),
        }
    }

    /// Install a batch of slots under one write lock, all or nothing, passing
    /// each row's id to `admit` and mapping each payload with `map_value`
    /// during installation so callers do not allocate a second vector.
    pub(super) fn install_batch<U>(
        &self,
        rows: Vec<(i64, U)>,
        mut admit: impl FnMut(i64, Option<&T>) -> Result<()>,
        mut map_value: impl FnMut(U) -> T,
    ) -> Result<()> {
        let mut store = self.slots.write().expect("id store lock");
        for (id, _) in &rows {
            let idx = index(*id).expect("id fits an index");
            let previous = occupied(&store, *id, idx);
            admit(*id, previous.and_then(|loc| store.read_at(&loc)))?;
        }
        for (id, value) in rows {
            let idx = index(id).expect("id fits an index");
            let loc = place(&mut store, id, idx).loc();
            store.write_at(&loc, Some(map_value(value)));
        }
        Ok(())
    }

    /// Occupied ids, copied so the caller can re-enter the store.
    pub(super) fn keys(&self) -> Vec<i64> {
        let mut keys = Vec::new();
        self.for_each(|id, _| keys.push(id));
        keys
    }

    /// Fill `out` with up to `chunk_size` paged ids in ascending (`*cursor..bound`)
    /// or descending (`bound..*cursor`) order whose slot satisfies `keep`,
    /// advancing `*cursor` past the scanned slice and skipping empty pages in O(1).
    pub(super) fn fill_chunk_in_range_dir(
        &self,
        cursor: &mut usize,
        bound: usize,
        chunk_size: usize,
        descending: bool,
        mut keep: impl FnMut(&T) -> bool,
        out: &mut Vec<i64>,
    ) {
        out.clear();
        let target = chunk_size.max(1);
        let store = self.slots.read().expect("id store lock");
        let span = store.span;
        if descending {
            let mut idx = (*cursor).min(span);
            while idx > bound && out.len() < target {
                let page_idx = (idx - 1) >> ID_PAGE_SHIFT;
                let page_base = page_idx << ID_PAGE_SHIFT;
                let page = &store.pages[page_idx];
                if page.live == 0 {
                    idx = page_base.max(bound);
                    continue;
                }
                let lo = bound.saturating_sub(page_base);
                let mut slot_idx = (idx - page_base).min(page.slots.len());
                while slot_idx > lo && out.len() < target {
                    slot_idx -= 1;
                    if page.slots[slot_idx].as_ref().is_some_and(&mut keep) {
                        out.push(i64::try_from(page_base + slot_idx).expect("a paged id fits i64"));
                    }
                }
                idx = page_base + slot_idx;
            }
            *cursor = idx;
        } else {
            let limit = bound.min(span);
            while *cursor < limit && out.len() < target {
                let page_idx = *cursor >> ID_PAGE_SHIFT;
                let page_base = page_idx << ID_PAGE_SHIFT;
                let page = &store.pages[page_idx];
                if page.live == 0 {
                    *cursor = (page_base + ID_PAGE_SIZE).min(limit);
                    continue;
                }
                let hi = (limit - page_base).min(page.slots.len());
                let mut slot_idx = *cursor & ID_PAGE_MASK;
                while slot_idx < hi && out.len() < target {
                    if page.slots[slot_idx].as_ref().is_some_and(&mut keep) {
                        out.push(i64::try_from(page_base + slot_idx).expect("a paged id fits i64"));
                    }
                    slot_idx += 1;
                }
                *cursor = if slot_idx >= hi {
                    (page_base + ID_PAGE_SIZE).min(limit)
                } else {
                    page_base + slot_idx
                };
            }
            if *cursor >= limit {
                *cursor = (*cursor).max(bound);
            }
        }
    }

    /// Whether the overflow side-map currently holds any entry.
    pub(super) fn has_overflow(&self) -> bool {
        !self
            .slots
            .read()
            .expect("id store lock")
            .overflow
            .is_empty()
    }

    /// Collect all overflow side-map ids satisfying `keep` into `out`,
    /// sorted ascending.
    pub(super) fn collect_overflow(&self, mut keep: impl FnMut(&T) -> bool, out: &mut Vec<i64>) {
        out.clear();
        let store = self.slots.read().expect("id store lock");
        if store.overflow.is_empty() {
            return;
        }
        for (&id, value) in &store.overflow {
            if keep(value) {
                out.push(id);
            }
        }
        drop(store);
        out.sort_unstable();
    }
}

#[cfg(test)]
mod tests;
