//! WAL: every commit is a record here, then applied to the graph (ADR-0014).
//! Filesystem WAL is segmented (ADR-0020): append the open file, checkpoint
//! deletes closed segments with `max_lsn <= checkpoint_lsn`.

use web_time::Instant;

use relate_core::{Error, Result};
use relate_engine_api::RedoOp;

use crate::vfs::{MemoryVfs, Vfs, VfsOpen};

pub(crate) use crate::version::wal::SegmentMagic;

/// WAL segment identity header. Shared with native ownership admission so a
/// segment is recognized by one byte string (ADR-0090). The marker lives in
/// the store-version registry (ADR-0127); re-exported for existing sites.
pub use crate::version::wal::CURRENT_MAGIC as MAGIC;
/// Magic of a segment created while the store holds an ontology
/// (ADR-0120 §4), beside [`MAGIC`] on the crate's public path so a fixture
/// that stamps it re-points with the registry. Re-exported for the scanner's
/// corruption check and tests.
#[doc(hidden)]
pub use crate::version::wal::ONTOLOGY_MAGIC;
pub const CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
pub const CHECKPOINT_COMMITS: u64 = 10_000;
/// Rotation thresholds for a private `:memory:` store's WAL: every WAL byte
/// sits in process RAM (and grows WASM linear memory monotonically), and a
/// private `:memory:` store's recycle-only checkpoints drop closed segments
/// in O(1) without a dump.
pub(crate) const MEMORY_CHECKPOINT_BYTES: u64 = 256 * 1024;
pub(crate) const MEMORY_CHECKPOINT_COMMITS: u64 = 256;

pub use relate_engine_api::CommitRecord as WalRecord;

/// The one commit-timestamp advance rule: a record's timestamp is a real
/// one (neither `0` nor the `u64::MAX` sentinel) strictly after the last the
/// log holds. Preflight, append and the segment scan all consult it, each
/// rendering its own refusal.
pub(crate) fn commit_ts_advances(last: u64, commit_ts: u64) -> bool {
    commit_ts != 0 && commit_ts != u64::MAX && commit_ts > last
}

/// Check every redo node/relationship ID, relationship endpoint and pull
/// identity local ID is in `0..i64::MAX` — the one validation, shared by
/// the encoder, the segment scan and [`Wal::validate_redo_ids`].
pub(crate) fn validate_redo_ids(ops: &[RedoOp]) -> Result<()> {
    for op in ops {
        op.validate_ids()?;
    }
    Ok(())
}

/// Where the log stands: the position the next record must advance. A
/// group preflight carries one forward record by record, so each record is
/// checked against its predecessor in the group rather than only against
/// the log's own tip, which only the append moves.
#[derive(Clone, Copy)]
struct Tip {
    lsn: u64,
    commit_ts: u64,
}

impl Tip {
    /// The tip after a record at `lsn` and `commit_ts`.
    fn after(lsn: u64, commit_ts: u64) -> Self {
        Self { lsn, commit_ts }
    }

    /// The LSN the next record takes.
    fn next_lsn(self) -> Result<u64> {
        self.lsn
            .checked_add(1)
            .ok_or_else(|| Error::storage("WAL LSN overflow"))
    }

    fn admits_lsn(self, lsn: u64) -> bool {
        self.lsn.checked_add(1) == Some(lsn)
    }

    fn admits_commit_ts(self, commit_ts: u64) -> bool {
        commit_ts_advances(self.commit_ts, commit_ts)
    }
}

pub struct WalPreflight {
    lsn: u64,
    commit_ts: u64,
    encoded: StampedOps,
}

impl WalPreflight {
    /// The commit timestamp this proof was stamped with.
    pub fn commit_ts(&self) -> u64 {
        self.commit_ts
    }
}

/// Split of [`Wal::append_commit`]: JSON+write vs durable `sync_all`.
#[derive(Debug, Clone, Copy)]
pub struct AppendCommitStats {
    pub lsn: u64,
    pub encode_write_ns: u64,
    pub sync_ns: u64,
}

/// Position after the last WAL frame a follower or record reader has consumed.
#[derive(Clone, Copy, Debug)]
pub struct WalCursor {
    pub lsn: u64,
    pub seg_id: u32,
    pub offset: u64,
    pub commit_ts: u64,
}

/// Outcome of one read-only WAL poll (ADR-0137).
#[derive(Debug)]
pub enum WalCatchUp {
    /// No complete frame past the cursor.
    Idle,
    /// Contiguous frames the caller should apply, in LSN order.
    ///
    /// `cursor` is the position after the last record. It is not stored on
    /// the WAL until [`Wal::commit_follow_cursor`]; a failed apply must
    /// leave the previous cursor in place.
    Records {
        records: Vec<WalRecord>,
        cursor: WalCursor,
    },
    /// The cursor cannot be continued. Reload the snapshot and WAL.
    Gap,
}

/// One torn WAL tail trimmed at open (ADR-0114's tolerated cases): the
/// segment and how many bytes of it recovery discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimmedTail {
    pub path: String,
    pub discarded_bytes: u64,
}

pub struct Wal {
    state: WalState,
    pub lsn: u64,
    pub bytes: u64,
    pub commits: u64,
    last_commit_ts: u64,
    new_segment_magic: SegmentMagic,
    payload_cap: u64,
    #[cfg(test)]
    barrier_calls: u64,
}

/// The largest per-record payload cap the WAL frame format can encode:
/// a record's length field is 32 bits (`u32::from_le_bytes` in the
/// scanner, `payload.len() as u32` at the append), so a cap above this
/// would admit records whose persisted length truncates and the store
/// could never reopen. The one bound, owned beside the frame code it
/// protects — the open-time resolver and every capped constructor
/// consult it (ADR-0650).
pub const MAX_RECORD_PAYLOAD: u64 = u32::MAX as u64;

/// Refuse a payload cap the frame format cannot encode (ADR-0650), so a
/// direct caller of a cap-taking constructor cannot hand the append path a
/// truncating bound — `source` names what the caller configured (this
/// crate's constructors pass "WAL payload cap"; the facade's open-time
/// resolver passes its knob's field/env spelling). One check, one refusal
/// sentence, both layers.
pub fn check_payload_cap(cap: u64, source: &str) -> Result<()> {
    if cap > MAX_RECORD_PAYLOAD {
        return Err(Error::semantic(format!(
            "invalid {source}: a WAL record's length field is 32 bits, \
             so the cap cannot exceed {MAX_RECORD_PAYLOAD} bytes (got {cap} bytes)"
        )));
    }
    Ok(())
}

impl Wal {
    /// The per-record WAL payload cap this handle enforces (ADR-0650) —
    /// the resolved `wal_payload_limit` the store opened with.
    pub fn payload_cap(&self) -> u64 {
        self.payload_cap
    }

    /// Check every redo node/relationship ID, relationship endpoint and pull
    /// identity local ID is in `0..i64::MAX` before persisting or applying a
    /// batch. Invalid IDs return `Error::Storage`; no WAL or graph state is changed.
    ///
    /// ```
    /// use relate_engine_api::RedoOp;
    /// use relate_storage::Wal;
    /// let ops = [RedoOp::CreateNode {
    ///     id: -1, labels: Default::default(), properties: Default::default(),
    /// }];
    /// assert!(Wal::validate_redo_ids(&ops).is_err());
    /// ```
    pub fn validate_redo_ids(ops: &[RedoOp]) -> Result<()> {
        validate_redo_ids(ops)
    }

    /// The log's current position, which a record must advance.
    fn tip(&self) -> Tip {
        Tip::after(self.lsn, self.last_commit_ts)
    }

    /// Release this read-only WAL's source VFS and handles (LABS-903).
    ///
    /// Preserves the loaded LSN, counters, last commit timestamp, and ontology
    /// magic while dropping the source segment inventory. Reads below the
    /// loaded LSN refuse, caught-up reads answer empty, `poll_follow` answers
    /// `Idle`, and writes continue to refuse. Writable handles cannot release.
    pub fn release_source(&mut self) -> Result<()> {
        self.state.release()
    }

    pub fn append_commit(&mut self, commit_ts: u64, ops: &[RedoOp]) -> Result<u64> {
        Ok(self.append_commit_with_stats(commit_ts, ops)?.lsn)
    }

    /// Encode + write vs `sync_all` (0 ns on the in-process WAL).
    pub fn append_commit_with_stats(
        &mut self,
        commit_ts: u64,
        ops: &[RedoOp],
    ) -> Result<AppendCommitStats> {
        let written = self.append_record(commit_ts, ops)?;
        let sync_ns = self.sync()?;
        Ok(AppendCommitStats {
            lsn: written.lsn,
            encode_write_ns: written.encode_write_ns,
            sync_ns,
        })
    }

    /// Append a WAL record without `sync_all` (ADR-0019 group commit).
    pub fn append_record(&mut self, commit_ts: u64, ops: &[RedoOp]) -> Result<AppendCommitStats> {
        self.ensure_writable()?;
        let proof = self.preflight_record(self.tip().next_lsn()?, commit_ts, ops)?;
        self.append_preflighted(proof)
    }

    /// Append a previously validated, encoded record.
    pub fn append_preflighted(&mut self, proof: WalPreflight) -> Result<AppendCommitStats> {
        let active_magic = self.state.writable_active()?.active_magic;
        let WalPreflight {
            lsn,
            commit_ts,
            encoded,
        } = proof;
        let tip = self.tip();
        if !tip.admits_lsn(lsn) || !tip.admits_commit_ts(commit_ts) {
            return Err(Error::storage("stale WAL preflight proof"));
        }
        let ontology_op = encoded.ontology_op();
        if !active_magic.admits(ontology_op) {
            self.rotate_to_admitting_magic(ontology_op)?;
        }
        let t0 = Instant::now();
        let encode_ns = encoded.encode_ns();
        let payload = encoded.payload();
        let len = payload.len() as u32;
        let crc = crc32fast::hash(payload);
        self.state.active_writable_mut()?.with_active(|seg| {
            seg.file.write_all(&crc.to_le_bytes())?;
            seg.file.write_all(&len.to_le_bytes())?;
            seg.file.write_all(payload)?;
            seg.durability = seg.durability.appended();
            Ok(())
        })?;
        self.lsn = lsn;
        self.bytes += 8 + payload.len() as u64;
        let encode_write_ns = encode_ns + t0.elapsed().as_nanos() as u64;
        self.commits += 1;
        self.last_commit_ts = commit_ts;
        Ok(AppendCommitStats {
            lsn: self.lsn,
            encode_write_ns,
            sync_ns: 0,
        })
    }

    /// Validate and encode the exact prospective record once, returning an owned proof.
    ///
    /// ```
    /// use relate_storage::Wal;
    /// let mut wal = Wal::memory();
    /// let ops = [];
    /// let proof = wal.preflight_record(1, 1, &ops).unwrap();
    /// assert_eq!(wal.lsn, 0); // preflight never appends
    /// assert_eq!(wal.append_preflighted(proof).unwrap().lsn, 1);
    /// wal.sync().unwrap();
    /// assert_eq!(wal.replay(0).unwrap().len(), 1);
    /// ```
    pub fn preflight_record(
        &self,
        lsn: u64,
        commit_ts: u64,
        ops: &[RedoOp],
    ) -> Result<WalPreflight> {
        self.preflight_encoded(
            lsn,
            commit_ts,
            EncodedOps::encode_unmetered(ops, self.payload_cap)?,
        )
    }

    /// [`Wal::preflight_record`] over an existing encoding.
    ///
    /// ```
    /// use relate_core::tokens::WorkspaceCharge;
    /// use relate_storage::{EncodedOps, Wal};
    /// let mut wal = Wal::memory();
    /// let mut charge = WorkspaceCharge::empty();
    /// let encoded = EncodedOps::encode(&[], &mut charge, wal.payload_cap()).unwrap();
    /// let proof = wal.preflight_encoded(1, 1, encoded).unwrap();
    /// assert_eq!(wal.append_preflighted(proof).unwrap().lsn, 1);
    /// ```
    pub fn preflight_encoded(
        &self,
        lsn: u64,
        commit_ts: u64,
        encoded: EncodedOps,
    ) -> Result<WalPreflight> {
        self.preflight_after(self.tip(), lsn, commit_ts, encoded)
    }

    /// Preflight a group of encodings in order, numbering them from the log's tip.
    ///
    /// ```
    /// use relate_core::Error;
    /// use relate_storage::{EncodedOps, Wal};
    /// let wal = Wal::memory();
    /// let encode = || EncodedOps::encode_unmetered(&[], Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    /// assert!(wal.preflight_group([(5, encode()), (5, encode())]).is_err());
    /// assert_eq!(wal.preflight_group([(5, encode()), (6, encode())]).unwrap().len(), 2);
    /// ```
    pub fn preflight_group(
        &self,
        records: impl IntoIterator<Item = (u64, EncodedOps)>,
    ) -> Result<Vec<WalPreflight>> {
        let mut tip = self.tip();
        let records = records.into_iter();
        let mut proofs = Vec::with_capacity(records.size_hint().0);
        for (commit_ts, encoded) in records {
            let lsn = tip.next_lsn()?;
            proofs.push(self.preflight_after(tip, lsn, commit_ts, encoded)?);
            tip = Tip::after(lsn, commit_ts);
        }
        Ok(proofs)
    }

    fn preflight_after(
        &self,
        tip: Tip,
        lsn: u64,
        commit_ts: u64,
        encoded: EncodedOps,
    ) -> Result<WalPreflight> {
        self.ensure_writable()?;
        if !tip.admits_lsn(lsn) {
            return Err(Error::storage("WAL LSN must advance"));
        }
        if !tip.admits_commit_ts(commit_ts) {
            return Err(Error::storage(format!(
                "WAL commit timestamp {commit_ts} must advance past {} and be below u64::MAX",
                tip.commit_ts
            )));
        }
        let stamped = encoded.stamp(lsn, commit_ts);
        let len = stamped.payload().len() as u64;
        if len > self.payload_cap {
            return Err(Error::capacity_wal_payload(len, self.payload_cap));
        }
        Ok(WalPreflight {
            lsn,
            commit_ts,
            encoded: stamped,
        })
    }

    fn ensure_writable(&self) -> Result<()> {
        self.state.writable_active().map(|_| ())
    }

    #[cfg(test)]
    pub(super) fn active_magic(&self) -> Option<SegmentMagic> {
        self.state.active_magic()
    }

    #[cfg(test)]
    pub(super) fn active_seg_id(&self) -> Option<u32> {
        self.state.active_seg_id()
    }

    #[cfg(test)]
    pub(super) fn follow_cursor(&self) -> Option<WalCursor> {
        self.state.follow_cursor()
    }

    #[cfg(test)]
    pub(super) fn is_synced(&self) -> bool {
        self.state.is_synced()
    }

    #[cfg(test)]
    pub(super) fn set_page_hint(&mut self, hint: Option<WalCursor>) {
        self.state.set_page_hint(hint);
    }

    /// Durability barrier. No-op (0 ns) for a non-durable VFS.
    pub fn sync(&mut self) -> Result<u64> {
        let writable = self.state.active_writable_mut()?;
        let t1 = Instant::now();
        let (barrier_issued, _durability) = writable.ensure_durable(BarrierMode::Always)?;
        if !barrier_issued {
            return Ok(0);
        }
        #[cfg(test)]
        {
            self.barrier_calls += 1;
        }
        Ok(t1.elapsed().as_nanos() as u64)
    }

    /// Whether durable bytes have been appended since the last barrier.
    pub fn needs_sync(&self) -> bool {
        self.state.needs_sync()
    }

    /// Replay every record with `lsn > from_lsn` from the segment files.
    pub fn replay(&self, from_lsn: u64) -> Result<Vec<WalRecord>> {
        let source = self.state.source()?;
        replay_dir(&*source.vfs, &source.prefix, from_lsn)
    }

    pub(crate) fn for_each_after(
        &self,
        from_lsn: u64,
        mut apply: impl FnMut(WalRecord) -> Result<()>,
    ) -> Result<()> {
        let (source, active_seg_id) = self.state.live_inventory()?;
        scan_after_inventory(
            &*source.vfs,
            &source.prefix,
            active_seg_id,
            &source.closed,
            from_lsn,
            &mut apply,
        )
    }

    /// Records with `lsn > from_lsn`, at most `limit`.
    pub fn records_after(&mut self, from_lsn: u64, limit: usize) -> Result<Vec<WalRecord>> {
        if limit == 0 || from_lsn >= self.lsn {
            return Ok(Vec::new());
        }
        let (source, active_seg_id) = self.state.live_inventory_mut()?;
        records_after_inventory(
            SegmentInventory {
                vfs: &*source.vfs,
                prefix: &source.prefix,
                active_seg_id,
                closed: &source.closed,
                page_hint: &mut source.page_hint,
            },
            from_lsn,
            limit,
        )
    }

    /// Read complete frames the writer appended after this handle's cursor (ADR-0137).
    ///
    /// One poll returns at most [`FOLLOW_BATCH_RECORDS`] records (ADR-0555); a
    /// longer backlog arrives over successive polls, each batch committed
    /// before the next is read.
    pub fn poll_follow(&mut self, checkpoint_lsn: u64) -> Result<WalCatchUp> {
        let outcome = match self.state.follow_source()? {
            FollowSource::Released => return Ok(WalCatchUp::Idle),
            FollowSource::Live { source, cursor } => {
                let ids = list_segment_ids(&*source.vfs, &source.prefix)?;
                follow_walk(&FollowContext {
                    vfs: &*source.vfs,
                    prefix: &source.prefix,
                    ids: &ids,
                    cursor,
                    lsn: self.lsn,
                    last_commit_ts: self.last_commit_ts,
                    checkpoint_lsn,
                    batch_limit: FOLLOW_BATCH_RECORDS,
                })?
            }
        };
        match outcome {
            FollowOutcome::Records { records, next } => Ok(WalCatchUp::Records {
                records,
                cursor: next,
            }),
            FollowOutcome::Idle { next } => {
                if let Some(cursor) = next {
                    self.commit_follow_cursor(cursor)?;
                }
                Ok(WalCatchUp::Idle)
            }
            FollowOutcome::Gap => Ok(WalCatchUp::Gap),
        }
    }

    /// Store the position a poll reports once every record in that batch has been applied.
    pub fn commit_follow_cursor(&mut self, cursor: WalCursor) -> Result<()> {
        let (lsn, commit_ts) = self.state.commit_follow_cursor(cursor)?;
        self.lsn = lsn;
        self.last_commit_ts = commit_ts;
        Ok(())
    }

    /// Whether the WAL crossed its rotation bound for a bare handle: the
    /// small memory bounds on a non-durable VFS, the durable bounds
    /// otherwise. A store that knows its ownership asks
    /// [`should_checkpoint_for`](Self::should_checkpoint_for) instead.
    pub fn should_checkpoint(&self) -> bool {
        self.should_checkpoint_for(!self.state.vfs_durable())
    }

    /// Whether the WAL crossed its rotation bound. `private_memory` is the
    /// store's own fact (`StoreTarget::is_private_memory`): only a private
    /// `:memory:` store rotates at the small memory bounds; a caller-supplied
    /// VFS dumps on rotation and keeps the durable bounds (ADR-1048).
    pub fn should_checkpoint_for(&self, private_memory: bool) -> bool {
        let thresholds = state::CheckpointThresholds::for_store(private_memory);
        self.bytes >= thresholds.bytes || self.commits >= thresholds.commits
    }

    /// Closed segments still waiting for a dump to recycle them.
    pub fn closed_segments(&self) -> usize {
        self.state.closed().len()
    }

    pub fn has_closed_segments(&self) -> bool {
        self.closed_segments() > 0
    }

    /// Open segment has records, or a closed segment is waiting for dump.
    pub fn has_uncheckpointed(&self) -> bool {
        self.commits > 0 || self.has_closed_segments()
    }

    /// ADR-0120 §4: tell the WAL whether the store currently holds an ontology.
    pub fn set_ontology_held(&mut self, held: bool) {
        self.new_segment_magic = SegmentMagic::written_for(held);
    }

    /// Whether this WAL currently creates `MDBWAL04` segments (ADR-0120 §4).
    pub fn ontology_held(&self) -> bool {
        self.new_segment_magic.holds_ontology()
    }

    /// LSN and `commit_ts` of the latest framed closed segment, or the WAL
    /// tip when no closed segment delivered frames.
    pub fn checkpoint_pin(&self) -> (u64, u64) {
        self.state
            .closed()
            .iter()
            .rev()
            .find_map(|seg| seg.high)
            .map_or((self.lsn, self.last_commit_ts), |h| {
                (h.max_lsn, h.commit_ts)
            })
    }

    /// Delete closed segments with `lsn <= checkpoint_lsn`.
    pub fn recycle(&mut self, checkpoint_lsn: u64) -> Result<()> {
        self.state.active_writable_mut()?.recycle(checkpoint_lsn)
    }
}

mod encoded;
mod follow;
mod open;
mod rotation;
mod scan;
mod state;
use follow::{follow_walk, FollowContext, FollowOutcome, FOLLOW_BATCH_RECORDS};
pub(crate) use open::empty_memory_wal_vfs;
// The native ownership evidence reads this; no wasm32 module imports it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use scan::parse_seg_name;
use scan::*;
use state::{
    BarrierMode, ClosedSegment, Durability, FollowSource, ReadOnlyWal, SegmentHigh, WalSource,
    WalState, WritableHealth, WritableSegment, WritableWal,
};

use encoded::StampedOps;
pub use encoded::{EncodedOps, PayloadTally};

/// Whether `prefix` holds at least one WAL segment.
pub(crate) fn has_segments(vfs: &dyn Vfs, prefix: &str) -> Result<bool> {
    Ok(!list_segment_ids(vfs, prefix)?.is_empty())
}

/// Segment count under `prefix` (ADR-0165). Checkpoint recycles every
/// segment it covers, so each remaining segment may hold commits past the
/// last checkpoint — the cold `store_info` staleness hint. A missing prefix
/// reads as zero segments.
// The only caller is the wasm-gated `store_info`; on wasm32 storage builds
// this would be dead code.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn segment_count(vfs: &dyn Vfs, prefix: &str) -> Result<u32> {
    let ids = list_segment_ids(vfs, prefix)?;
    Ok(u32::try_from(ids.len()).unwrap_or(u32::MAX))
}

/// Total bytes occupied by WAL segment files under `target`'s WAL backing,
/// using the canonical segment-listing and naming rules.
pub fn wal_data_bytes(target: &crate::StoreTarget) -> Result<u64> {
    let (vfs, prefix) = target.wal_vfs();
    let mut total = 0u64;
    for seg_id in list_segment_ids(&*vfs, prefix)? {
        total = total.saturating_add(vfs.metadata(&segment_path(prefix, seg_id))?.len);
    }
    Ok(total)
}

#[cfg(test)]
#[path = "wal/tests.rs"]
mod tests;
