//! The `Wal` constructor family: the writable and read-only opens — every
//! store-open form takes the resolved per-record payload cap (ADR-0650),
//! with [`Wal::open`] the ad-hoc default-cap form — and the in-memory
//! handle. Split from the root module so the log's open-policy cluster
//! (segment inventory, torn-tail trim, the payload cap) has its own home
//! beside `encoded`/`rotation`/`scan`.

use std::sync::Arc;

use super::*;

impl Wal {
    /// Open for append at `payload_cap` (the store's resolved value,
    /// ADR-0650; an ad-hoc open passes
    /// [`Error::WAL_PAYLOAD_CAP_BYTES`]), returning the handle plus the
    /// open-time report: the torn tails this open trimmed (ADR-0114's
    /// tolerated cases). The trims are open-time output, not handle state —
    /// the opener that wants to report the durability event takes them from
    /// the return; every other caller uses [`open`](Self::open), which
    /// drops them.
    pub fn open_with_report(
        vfs: Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        payload_cap: u64,
    ) -> Result<(Self, Vec<TrimmedTail>)> {
        Self::open_notifying(vfs, prefix, checkpoint_lsn, payload_cap, &mut |_| {})
    }

    /// [`open_with_report`](Self::open_with_report) that also hands each
    /// trim to `on_trim` the moment it is durable — before any later step of
    /// this open can fail. A trim rewrites the torn segment for good, so an
    /// open that fails afterwards (here, or in the caller's replay and
    /// migration steps) would otherwise lose the durability event: a retry
    /// finds no torn tail left to report. The returned list is the same
    /// trims the callback saw.
    pub fn open_notifying(
        vfs: Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        payload_cap: u64,
        on_trim: &mut dyn FnMut(&TrimmedTail),
    ) -> Result<(Self, Vec<TrimmedTail>)> {
        check_payload_cap(payload_cap, "WAL payload cap")?;
        vfs.create_dir_all(prefix)?;
        let mut ids = list_segment_ids(&*vfs, prefix)?;
        if ids.is_empty() {
            ids.push(FIRST_SEGMENT_ID);
            // A brand-new store holds no ontology: `MDBWAL01` (ADR-0120 §4)
            // — the empty-segment construction
            // [`write_empty_segment`] owns.
            write_empty_segment(&*vfs, prefix)?;
        }
        let current_id = *ids.last().unwrap();
        // Tolerated-tail trims are applied only after every segment has been
        // scanned without error: a hard failure must leave all WAL bytes
        // untouched (ADR-0114).
        let mut scan = scan_segments(&*vfs, prefix, &ids, checkpoint_lsn, ScanMode::Writable)?;
        let mut trimmed_tails = Vec::new();
        for (path, end) in &scan.trims {
            let discarded_bytes = replace_torn_tail(&*vfs, path, *end)?;
            let tail = TrimmedTail {
                path: path.clone(),
                discarded_bytes,
            };
            on_trim(&tail);
            trimmed_tails.push(tail);
        }
        let active_path = segment_path(prefix, current_id);
        let file = open_positioned(&*vfs, &active_path, scan.current_bytes)?;
        let trimmed_active = scan.trimmed_active;
        let durable = vfs.durable();
        let state = WalState::Writable(WritableWal {
            source: WalSource::new(vfs, prefix, std::mem::take(&mut scan.closed)),
            seg_id: current_id,
            health: WritableHealth::Active(WritableSegment {
                file,
                active_magic: scan.current_magic,
                // An open cannot know whether the previous process barriered
                // the frames it adopts or synced the directory entry, so a
                // durable VFS adopts the segment as unsynced and the first
                // barrier covers it; a non-durable VFS has no barrier to issue
                // (ADR-1011).
                durability: Durability::adopted(durable),
            }),
        });
        let mut wal = Self::from_scan(scan, state, payload_cap);
        if trimmed_active {
            wal.rotate_away_from_trimmed_active()?;
        }
        Ok((wal, trimmed_tails))
    }

    /// [`open_with_report`](Self::open_with_report) for callers that do not
    /// report the trimmed tails: the report is dropped, the handle is the
    /// same. The ad-hoc default-cap form (ADR-0650) — a store-configured
    /// open passes its resolved cap to
    /// [`open_with_report`](Self::open_with_report) instead.
    pub fn open(vfs: Arc<dyn Vfs>, prefix: &str, checkpoint_lsn: u64) -> Result<Self> {
        Ok(Self::open_with_report(vfs, prefix, checkpoint_lsn, Error::WAL_PAYLOAD_CAP_BYTES)?.0)
    }

    /// Scan an existing WAL without creating segments or trimming a torn tail
    /// (ADR-0136) at `payload_cap` (the store's resolved value, ADR-0650; an
    /// ad-hoc open passes [`Error::WAL_PAYLOAD_CAP_BYTES`]). Incomplete
    /// frames at the end of the active segment are ignored. A WAL with no
    /// segment is an error; [`open_readonly_checkpointed`](Self::open_readonly_checkpointed)
    /// admits it for a store with a published checkpoint.
    pub fn open_readonly(
        vfs: Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        payload_cap: u64,
    ) -> Result<Self> {
        Self::open_readonly_policy(vfs, prefix, checkpoint_lsn, payload_cap, false)
    }

    /// [`open_readonly`](Self::open_readonly) for a store with a published
    /// checkpoint (ADR-0884): a WAL with no segment is an empty log at the
    /// checkpoint instead of an error.
    pub fn open_readonly_checkpointed(
        vfs: Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        payload_cap: u64,
    ) -> Result<Self> {
        Self::open_readonly_policy(vfs, prefix, checkpoint_lsn, payload_cap, true)
    }

    /// The one read-only open: `checkpointed` is the single policy input,
    /// decided from the one segment listing below.
    fn open_readonly_policy(
        vfs: Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        payload_cap: u64,
        checkpointed: bool,
    ) -> Result<Self> {
        check_payload_cap(payload_cap, "WAL payload cap")?;
        let ids = list_segment_ids(&*vfs, prefix)?;
        if ids.is_empty() {
            if !checkpointed {
                return Err(Error::storage("read-only open requires an existing WAL"));
            }
            return Ok(Self::open_readonly_segmentless(
                vfs,
                prefix,
                checkpoint_lsn,
                payload_cap,
            ));
        }
        let current_id = *ids.last().unwrap();
        let mut scan = scan_segments(&*vfs, prefix, &ids, checkpoint_lsn, ScanMode::ReadOnly)?;
        let active_path = segment_path(prefix, current_id);
        let _ = vfs.open(&active_path, VfsOpen::read_only())?;
        let cursor = scan.cursor.take().unwrap_or(WalCursor {
            lsn: scan.lsn,
            seg_id: current_id,
            offset: scan.current_bytes.max(MAGIC.len() as u64),
            commit_ts: scan.last_commit_ts,
        });
        let state = WalState::ReadOnly(ReadOnlyWal {
            source: WalSource::new(vfs, prefix, std::mem::take(&mut scan.closed)),
            follow_cursor: Some(cursor),
        });
        Ok(Self::from_scan(scan, state, payload_cap))
    }

    fn open_readonly_segmentless(
        vfs: Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        payload_cap: u64,
    ) -> Self {
        Self {
            state: WalState::ReadOnly(ReadOnlyWal {
                source: WalSource::new(vfs, prefix, Vec::new()),
                follow_cursor: None,
            }),
            lsn: checkpoint_lsn,
            bytes: 0,
            commits: 0,
            last_commit_ts: 0,
            payload_cap,
            new_segment_magic: SegmentMagic::written_for(false),
            #[cfg(test)]
            barrier_calls: 0,
        }
    }

    fn open_memory() -> Result<Self> {
        Self::open(Arc::new(MemoryVfs::new()), MEMORY_WAL_PREFIX, 0)
    }

    pub fn memory() -> Self {
        Self::open_memory()
            .expect("invariant: a fresh MemoryVfs cannot fail to seed and open an empty WAL")
    }

    fn from_scan(scan: SegmentScan, state: WalState, payload_cap: u64) -> Self {
        Self {
            state,
            lsn: scan.lsn,
            bytes: scan.current_bytes,
            commits: scan.current_commits,
            last_commit_ts: scan.last_commit_ts,
            payload_cap,
            new_segment_magic: SegmentMagic::written_for(scan.current_magic.holds_ontology()),
            #[cfg(test)]
            barrier_calls: 0,
        }
    }
}

const MEMORY_WAL_PREFIX: &str = "wal";

pub(crate) fn empty_memory_wal_vfs() -> Result<(Arc<dyn Vfs>, &'static str)> {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    Wal::open(Arc::clone(&vfs), MEMORY_WAL_PREFIX, 0)?;
    Ok((vfs, MEMORY_WAL_PREFIX))
}
