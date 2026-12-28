use std::sync::Arc;

use relate_core::{Error, Result};

use crate::vfs::{Vfs, VfsFile, VfsOpen};

use super::scan::ScannedSegment;
use super::{SegmentMagic, WalCursor};

const POISONED_ERR: &str = "uncertain WAL outcome; close and reopen";
const READ_ONLY_ERR: &str = "database is read-only";
const RELEASED_HISTORY_ERR: &str = "the WAL source was released (an ephemeral open): the record \
    history below the loaded LSN left with it";

/// A segment's standing against the durability barrier (ADR-0077): a
/// non-durable VFS has no barrier to issue, and a durable VFS segment
/// carries the two facts a barrier settles — whether its directory entry is
/// synced and whether a barrier covers its appended bytes. One value serves
/// the active segment and every framed closed segment, so a barrier is owed
/// exactly when the value says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Durability {
    /// A non-durable VFS: no barrier exists to issue.
    Volatile,
    /// A durable VFS segment's two durability facts.
    Durable {
        dir_synced: bool,
        bytes_synced: bool,
    },
}

impl Durability {
    /// A segment adopted at open: the previous process may have closed it
    /// with a relaxed rotation or died before its barrier, so a durable VFS
    /// adopts it with neither fact settled (ADR-1011).
    pub(super) fn adopted(durable: bool) -> Self {
        Self::created(durable, false)
    }

    /// A fresh segment whose directory entry a barriered rotation synced
    /// (`dir_synced`); its bytes are not covered yet.
    pub(super) fn created(durable: bool, dir_synced: bool) -> Self {
        if durable {
            Self::Durable {
                dir_synced,
                bytes_synced: false,
            }
        } else {
            Self::Volatile
        }
    }

    /// Whether a barrier is owed to this segment's bytes.
    pub(super) fn needs_barrier(self) -> bool {
        matches!(
            self,
            Self::Durable {
                bytes_synced: false,
                ..
            }
        )
    }

    fn needs_dir_sync(self) -> bool {
        matches!(
            self,
            Self::Durable {
                dir_synced: false,
                ..
            }
        )
    }

    /// The segment with its directory-entry fact set to `dir_synced`.
    fn with_dir(self, dir_synced: bool) -> Self {
        match self {
            Self::Durable { bytes_synced, .. } => Self::Durable {
                dir_synced,
                bytes_synced,
            },
            Self::Volatile => Self::Volatile,
        }
    }

    /// The segment with its bytes fact set to `bytes_synced`.
    fn with_bytes(self, bytes_synced: bool) -> Self {
        match self {
            Self::Durable { dir_synced, .. } => Self::Durable {
                dir_synced,
                bytes_synced,
            },
            Self::Volatile => Self::Volatile,
        }
    }

    /// The segment after the syncs it was owed: `dir_synced` and `barriered`
    /// say which facts the call settled.
    fn after_sync(self, dir_synced: bool, barriered: bool) -> Self {
        match self {
            Self::Durable {
                dir_synced: had_dir,
                bytes_synced: had_bytes,
            } => self
                .with_dir(had_dir || dir_synced)
                .with_bytes(had_bytes || barriered),
            Self::Volatile => Self::Volatile,
        }
    }

    /// The segment after its directory entry was synced.
    fn with_dir_synced(self) -> Self {
        self.after_sync(true, false)
    }

    /// The segment after a barrier covered its bytes.
    fn barriered(self) -> Self {
        self.after_sync(false, true)
    }

    fn is_volatile(self) -> bool {
        matches!(self, Self::Volatile)
    }

    /// The segment after an append: its bytes are no longer covered.
    pub(super) fn appended(self) -> Self {
        self.with_bytes(false)
    }

    /// Whether the segment's directory entry is synced and its bytes are
    /// covered (or none is needed).
    #[cfg(test)]
    pub(super) fn is_synced(self) -> bool {
        match self {
            Self::Volatile => true,
            Self::Durable {
                dir_synced,
                bytes_synced,
            } => dir_synced && bytes_synced,
        }
    }
}

/// The high-water mark of a closed segment that delivered frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SegmentHigh {
    pub(super) max_lsn: u64,
    pub(super) commit_ts: u64,
}

/// One closed segment in the WAL's inventory: its scanned high-water mark
/// (frameless when `None`) and its durability standing. `ensure_durable`
/// barriers every unsynced framed segment before it barriers the active one
/// (ADR-1011).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ClosedSegment {
    pub(super) seg_id: u32,
    pub(super) high: Option<SegmentHigh>,
    pub(super) durability: Durability,
}

pub(super) struct WalSource {
    pub(super) vfs: Arc<dyn Vfs>,
    pub(super) prefix: String,
    pub(super) closed: Vec<ClosedSegment>,
    pub(super) page_hint: Option<WalCursor>,
}

impl WalSource {
    /// Adopt the scanned inventory: the open cannot know what the previous
    /// process barriered, so every closed row starts at
    /// [`Durability::adopted`] (ADR-1011).
    pub(super) fn new(vfs: Arc<dyn Vfs>, prefix: &str, scanned: Vec<ScannedSegment>) -> Self {
        let durability = Durability::adopted(vfs.durable());
        let closed = scanned
            .into_iter()
            .map(|seg| ClosedSegment {
                seg_id: seg.seg_id,
                high: seg.high,
                durability,
            })
            .collect();
        Self {
            vfs,
            prefix: prefix.to_string(),
            closed,
            page_hint: None,
        }
    }

    /// Sync the WAL directory `dir` and mark every closed row's directory
    /// entry synced: the directory-entry half of the barrier step.
    fn sync_entries(&mut self, dir: &str) -> Result<()> {
        self.vfs.sync_dir(dir)?;
        for seg in &mut self.closed {
            seg.durability = seg.durability.with_dir_synced();
        }
        Ok(())
    }

    /// Barrier every framed closed segment no barrier has covered yet, in
    /// segment order: a barrier must never make a later frame durable above
    /// an earlier unsynced one (INV-DUR-3(3), ADR-1011).
    fn barrier_closed(&mut self) -> Result<()> {
        for seg in &mut self.closed {
            if seg.high.is_none() || !seg.durability.needs_barrier() {
                continue;
            }
            let path = super::scan::segment_path(&self.prefix, seg.seg_id);
            self.vfs
                .open(&path, VfsOpen::read_write())?
                .durability_barrier()?;
            seg.durability = seg.durability.barriered();
        }
        Ok(())
    }
}

pub(super) struct WritableSegment {
    pub(super) file: Box<dyn VfsFile>,
    pub(super) active_magic: SegmentMagic,
    pub(super) durability: Durability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BarrierMode {
    Always,
    IfNeeded,
    /// No barrier at all: a relaxed rotation's close, which leaves the
    /// closed segment's barrier to the next one that is issued.
    Never,
}

pub(super) enum WritableHealth {
    Active(WritableSegment),
    Poisoned,
}

pub(super) struct WritableWal {
    pub(super) source: WalSource,
    pub(super) seg_id: u32,
    pub(super) health: WritableHealth,
}

impl WritableWal {
    pub(super) fn poison(&mut self) {
        self.health = WritableHealth::Poisoned;
    }

    pub(super) fn with_active<T>(
        &mut self,
        f: impl FnOnce(&mut WritableSegment) -> Result<T>,
    ) -> Result<T> {
        self.with_writable(|_, seg| f(seg))
    }

    /// The active segment's step with the closed-segment inventory in reach:
    /// the one poisoned gate and poison-on-error policy every writable
    /// transition shares.
    fn with_writable<T>(
        &mut self,
        f: impl FnOnce(&mut WalSource, &mut WritableSegment) -> Result<T>,
    ) -> Result<T> {
        match &mut self.health {
            WritableHealth::Active(seg) => match f(&mut self.source, seg) {
                Ok(val) => Ok(val),
                Err(err) => {
                    self.poison();
                    Err(err)
                }
            },
            WritableHealth::Poisoned => Err(WalState::poisoned_error()),
        }
    }

    pub(super) fn install_segment(
        &mut self,
        next_id: u32,
        next_file: Box<dyn VfsFile>,
        magic: SegmentMagic,
        dir_synced: bool,
    ) -> Result<()> {
        let durable = self.source.vfs.durable();
        self.with_writable(|_, seg| {
            drop(std::mem::replace(&mut seg.file, next_file));
            seg.active_magic = magic;
            seg.durability = Durability::created(durable, dir_synced);
            Ok(())
        })?;
        self.seg_id = next_id;
        Ok(())
    }

    /// The active segment's durability standing, `None` on a poisoned WAL.
    pub(super) fn active_durability(&self) -> Option<Durability> {
        match &self.health {
            WritableHealth::Active(seg) => Some(seg.durability),
            WritableHealth::Poisoned => None,
        }
    }

    /// Apply `mode`'s barrier to the active segment (and any closed segment
    /// still owed one), returning whether a barrier or directory sync was
    /// issued and the active segment's resulting durability standing.
    pub(super) fn ensure_durable(&mut self, mode: BarrierMode) -> Result<(bool, Durability)> {
        let seg_id = self.seg_id;
        self.with_writable(|source, seg| {
            let durability = seg.durability;
            let (barrier_owed, dir_sync_owed) = match mode {
                BarrierMode::Always => (!durability.is_volatile(), durability.needs_dir_sync()),
                BarrierMode::IfNeeded => (durability.needs_barrier(), durability.needs_dir_sync()),
                BarrierMode::Never => (false, false),
            };
            if !barrier_owed && !dir_sync_owed {
                return Ok((false, durability));
            }
            // A barrier must never make a later frame durable above an
            // earlier unsynced one (INV-DUR-3(3), ADR-1011): cover every
            // closed segment not yet barriered before the directory sync
            // that publishes the active segment's entry (a torn image of the
            // active segment must never be reachable while an earlier
            // segment's bytes are not durable), then the active segment. A
            // relaxed rotation closes a segment without a barrier and an
            // open cannot tell what the previous process barriered, so the
            // closed segments' barrier is deferred to here: the snapshot path
            // issues none.
            source.barrier_closed()?;
            if dir_sync_owed {
                let path = super::scan::segment_path(&source.prefix, seg_id);
                source.sync_entries(crate::vfs::virt_parent(&path).unwrap_or(""))?;
                seg.durability = seg.durability.with_dir_synced();
            }
            if barrier_owed {
                seg.file.durability_barrier()?;
                seg.durability = seg.durability.barriered();
            }
            Ok((true, seg.durability))
        })
    }

    pub(super) fn recycle(&mut self, checkpoint_lsn: u64) -> Result<()> {
        let (dead, live): (Vec<_>, Vec<_>) = self
            .source
            .closed
            .iter()
            .copied()
            .partition(|seg| seg.high.is_none_or(|h| h.max_lsn <= checkpoint_lsn));
        for seg in dead {
            let path = super::scan::segment_path(&self.source.prefix, seg.seg_id);
            if let Err(e) = self.source.vfs.remove_file(&path) {
                self.poison();
                return Err(e);
            }
        }
        self.source.closed = live;
        let seg_id = self.seg_id;
        let closed = &self.source.closed;
        self.source.page_hint = self
            .source
            .page_hint
            .filter(|c| c.seg_id == seg_id || closed.iter().any(|seg| seg.seg_id == c.seg_id));
        Ok(())
    }
}

pub(super) struct ReadOnlyWal {
    pub(super) source: WalSource,
    pub(super) follow_cursor: Option<WalCursor>,
}

pub(super) enum WalState {
    Writable(WritableWal),
    ReadOnly(ReadOnlyWal),
    Released,
}

pub(super) enum FollowSource<'a> {
    Live {
        source: &'a WalSource,
        cursor: Option<WalCursor>,
    },
    Released,
}

pub(super) struct CheckpointThresholds {
    pub(super) bytes: u64,
    pub(super) commits: u64,
}

impl CheckpointThresholds {
    /// The rotation bounds: a private `:memory:` store rotates early because
    /// its recycle-only checkpoints are O(1); every other store, durable VFS
    /// or caller-supplied, dumps on a rotation and so rotates at the durable
    /// bounds (ADR-1048).
    pub(super) fn for_store(private_memory: bool) -> Self {
        if private_memory {
            Self {
                bytes: super::MEMORY_CHECKPOINT_BYTES,
                commits: super::MEMORY_CHECKPOINT_COMMITS,
            }
        } else {
            Self {
                bytes: super::CHECKPOINT_BYTES,
                commits: super::CHECKPOINT_COMMITS,
            }
        }
    }
}

impl WalState {
    pub(super) fn follow_source(&self) -> Result<FollowSource<'_>> {
        match self {
            Self::Writable(_) => Err(Error::storage("follow poll requires a read-only WAL")),
            Self::Released => Ok(FollowSource::Released),
            Self::ReadOnly(ro) => Ok(FollowSource::Live {
                source: &ro.source,
                cursor: ro.follow_cursor,
            }),
        }
    }

    pub(super) fn vfs_durable(&self) -> bool {
        match self {
            Self::Writable(w) => w.source.vfs.durable(),
            Self::ReadOnly(ro) => ro.source.vfs.durable(),
            Self::Released => false,
        }
    }

    pub(super) fn poisoned_error() -> Error {
        Error::storage(POISONED_ERR)
    }

    pub(super) fn read_only_error() -> Error {
        Error::storage(READ_ONLY_ERR)
    }

    pub(super) fn released_history_error() -> Error {
        Error::storage(RELEASED_HISTORY_ERR)
    }

    pub(super) fn writable_active(&self) -> Result<&WritableSegment> {
        match self {
            Self::Writable(WritableWal {
                health: WritableHealth::Active(seg),
                ..
            }) => Ok(seg),
            Self::Writable(WritableWal {
                health: WritableHealth::Poisoned,
                ..
            }) => Err(Self::poisoned_error()),
            Self::ReadOnly(_) | Self::Released => Err(Self::read_only_error()),
        }
    }

    pub(super) fn active_writable_mut(&mut self) -> Result<&mut WritableWal> {
        match self {
            Self::Writable(w) => match w.health {
                WritableHealth::Active(_) => Ok(w),
                WritableHealth::Poisoned => Err(Self::poisoned_error()),
            },
            Self::ReadOnly(_) | Self::Released => Err(Self::read_only_error()),
        }
    }

    pub(super) fn source(&self) -> Result<&WalSource> {
        match self {
            Self::Writable(w) => Ok(&w.source),
            Self::ReadOnly(ro) => Ok(&ro.source),
            Self::Released => Err(Self::released_history_error()),
        }
    }

    pub(super) fn live_inventory(&self) -> Result<(&WalSource, Option<u32>)> {
        match self {
            Self::Writable(w) => Ok((&w.source, Some(w.seg_id))),
            Self::ReadOnly(ro) => Ok((&ro.source, ro.follow_cursor.map(|c| c.seg_id))),
            Self::Released => Err(Self::released_history_error()),
        }
    }

    pub(super) fn live_inventory_mut(&mut self) -> Result<(&mut WalSource, Option<u32>)> {
        match self {
            Self::Writable(w) => Ok((&mut w.source, Some(w.seg_id))),
            Self::ReadOnly(ro) => Ok((&mut ro.source, ro.follow_cursor.map(|c| c.seg_id))),
            Self::Released => Err(Self::released_history_error()),
        }
    }

    pub(super) fn closed(&self) -> &[ClosedSegment] {
        match self {
            Self::Writable(w) => &w.source.closed,
            Self::ReadOnly(ro) => &ro.source.closed,
            Self::Released => &[],
        }
    }

    pub(super) fn release(&mut self) -> Result<()> {
        match self {
            Self::Writable(_) => Err(Error::storage(
                "only a read-only WAL can release its source (an appender needs it)",
            )),
            Self::ReadOnly(_) | Self::Released => {
                *self = Self::Released;
                Ok(())
            }
        }
    }

    pub(super) fn commit_follow_cursor(&mut self, cursor: WalCursor) -> Result<(u64, u64)> {
        match self {
            Self::ReadOnly(ro) => {
                ro.follow_cursor = Some(cursor);
                Ok((cursor.lsn, cursor.commit_ts))
            }
            Self::Writable(_) | Self::Released => Err(Error::storage(
                "follow cursor commit requires a read-only WAL",
            )),
        }
    }

    fn active_durability(&self) -> Option<Durability> {
        match self {
            Self::Writable(w) => w.active_durability(),
            Self::ReadOnly(_) | Self::Released => None,
        }
    }

    pub(super) fn needs_sync(&self) -> bool {
        self.active_durability()
            .is_some_and(Durability::needs_barrier)
    }

    #[cfg(test)]
    pub(super) fn active_magic(&self) -> Option<SegmentMagic> {
        match self {
            Self::Writable(WritableWal {
                health: WritableHealth::Active(seg),
                ..
            }) => Some(seg.active_magic),
            Self::Writable(WritableWal {
                health: WritableHealth::Poisoned,
                ..
            })
            | Self::ReadOnly(_)
            | Self::Released => None,
        }
    }

    #[cfg(test)]
    pub(super) fn active_seg_id(&self) -> Option<u32> {
        match self {
            Self::Writable(w) => Some(w.seg_id),
            Self::ReadOnly(ro) => ro.follow_cursor.map(|c| c.seg_id),
            Self::Released => None,
        }
    }

    #[cfg(test)]
    pub(super) fn follow_cursor(&self) -> Option<WalCursor> {
        match self {
            Self::ReadOnly(ro) => ro.follow_cursor,
            Self::Writable(_) | Self::Released => None,
        }
    }

    #[cfg(test)]
    pub(super) fn is_synced(&self) -> bool {
        self.active_durability().is_some_and(Durability::is_synced)
    }

    #[cfg(test)]
    pub(super) fn set_page_hint(&mut self, hint: Option<WalCursor>) {
        match self {
            Self::Writable(w) => w.source.page_hint = hint,
            Self::ReadOnly(ro) => ro.source.page_hint = hint,
            Self::Released => {}
        }
    }
}
