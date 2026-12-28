//! Segment framing shared by writable recovery and read-only follow.
use std::io::{BufReader, Read, SeekFrom};

use relate_core::{Error, Result};
use relate_engine_api::RedoOp;

use crate::vfs::{atomic_write_stream, virt_join, virt_parent, Vfs, VfsFile, VfsOpen};

use super::{ClosedSegment, SegmentHigh, SegmentMagic, WalCursor, WalRecord, MAGIC};

/// The id of a brand-new WAL's first segment — the one name for the fact
/// `write_empty_segment` writes, `Wal::open`'s no-segment branch pushes,
/// and a source release's fresh inventory starts at.
pub(super) const FIRST_SEGMENT_ID: u32 = 1;

pub(super) fn segment_path(prefix: &str, id: u32) -> String {
    virt_join(prefix, &format!("{id:08}.log"))
}

pub(super) fn list_segment_ids(vfs: &dyn Vfs, prefix: &str) -> Result<Vec<u32>> {
    let mut ids = Vec::new();
    for name in vfs.list_dir(prefix)? {
        if let Some(id) = parse_seg_name(&name) {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

pub(crate) fn parse_seg_name(name: &str) -> Option<u32> {
    let s = name.strip_suffix(".log")?;
    if s.len() != 8 || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

pub(super) fn write_magic(vfs: &dyn Vfs, path: &str, magic: &[u8; 8], sync: bool) -> Result<()> {
    let mut file = vfs.open(path, VfsOpen::create_truncate())?;
    file.write_all(magic)?;
    // The magic is the segment's identity header — a metadata-only write to a
    // fresh file, not the commit barrier. `rotate` barriers the *old* data
    // segment via the `synced` check in `close_active_segment`; this syncs
    // the new segment's header so a crash after rotate can open it. Relaxed
    // (snapshot) rotation deliberately skips it: its stable-storage boundary
    // is the completed checkpoint, and `repair_magic` recovers a short or
    // zeroed unwritten header.
    if sync {
        file.sync_all()?;
        vfs.sync_dir(virt_parent(path).unwrap_or(""))?;
    }
    Ok(())
}

/// Write a brand-new empty first segment under `prefix` — the directory,
/// and the no-ontology magic (`MDBWAL03`, ADR-0120 §4) — the one
/// construction both a fresh store's open (`Wal::open`'s no-segment
/// branch) and a source release (`Wal::release_source`) build. Returns
/// the segment path it wrote, so a caller's append handle opens the
/// written value instead of re-deriving the path and id from the prefix.
/// The release path needs the construction as a WRITE, never as a scan:
/// `Wal::open` adopts whatever segment inventory already sits under
/// `prefix`, so a release onto a vfs that already holds that prefix must
/// not go through it.
pub(super) fn write_empty_segment(vfs: &dyn Vfs, prefix: &str) -> Result<String> {
    vfs.create_dir_all(prefix)?;
    if !prefix.is_empty() {
        vfs.sync_dir(virt_parent(prefix).unwrap_or(""))?;
    }
    let path = segment_path(prefix, FIRST_SEGMENT_ID);
    write_magic(vfs, &path, MAGIC, true)?;
    vfs.sync_dir(prefix)?;
    Ok(path)
}

/// Classification of a segment's leading 8-byte magic header, shared by
/// writable recovery, read-only open, `scan_dir`, and the live follower.
#[derive(Clone, Copy)]
pub(super) enum SegmentHeader {
    /// A complete, recognized WAL magic (`MDBWAL01`..`MDBWAL04`).
    Whole,
    /// Shorter than 8 bytes and empty or a proper prefix of `MAGIC` (a torn
    /// creation or relaxed rotation that cannot hold any frame).
    ShortPrefix,
    /// An all-zero unwritten header (`1..8` zero bytes or `[0u8; 8]` at offset
    /// 0, possibly followed by out-of-order unsynced bytes on an active
    /// segment after creation or relaxed rotation, ADR-1028).
    Zeroed,
    /// Any other short or unrecognized header — corruption everywhere.
    Invalid,
}

impl SegmentHeader {
    /// Whether a read walk (`scan_dir`, `walk_follow_segments`) skips this
    /// segment as holding no durable frames: a short magic prefix on any
    /// segment (ADR-1011) or an unwritten zeroed header on the active
    /// segment (ADR-1028).
    pub(super) fn skips_scan(self, active: bool) -> bool {
        match self {
            Self::ShortPrefix => true,
            Self::Zeroed => active,
            Self::Whole | Self::Invalid => false,
        }
    }
}

/// Atomically replace an interpretable unwritten active segment header with a
/// clean `MDBWAL03` magic (ADR-0120 §4: the segment holds no durable frames).
/// Uses atomic replacement rather than truncating in place and leaves the sync
/// to the next barrier.
fn repair_magic(vfs: &dyn Vfs, path: &str) -> Result<()> {
    crate::vfs::atomic_write(vfs, path, MAGIC)
}

/// Classify a segment's leading header once so every caller matches the
/// explicit `SegmentHeader` variants.
pub(super) fn classify_segment_header(vfs: &dyn Vfs, path: &str) -> Result<SegmentHeader> {
    let len = vfs.metadata(path)?.len;
    if len < MAGIC.len() as u64 {
        let body = crate::vfs::read_to_vec(vfs, path)?;
        return Ok(if MAGIC.starts_with(&body) {
            SegmentHeader::ShortPrefix
        } else if body.iter().all(|&b| b == 0) {
            SegmentHeader::Zeroed
        } else {
            SegmentHeader::Invalid
        });
    }
    let mut header = [0u8; 8];
    vfs.open(path, VfsOpen::read_only())?
        .read_exact(&mut header)?;
    Ok(if header == [0u8; 8] {
        SegmentHeader::Zeroed
    } else if SegmentMagic::decode(&header).is_some() {
        SegmentHeader::Whole
    } else {
        SegmentHeader::Invalid
    })
}

const SCAN_READ_BUF_BYTES: usize = 64 * 1024;

struct VfsReader {
    file: Box<dyn VfsFile>,
    remaining: u64,
    last_err: Option<Error>,
}

impl VfsReader {
    fn new(file: Box<dyn VfsFile>, remaining: u64) -> Self {
        Self {
            file,
            remaining,
            last_err: None,
        }
    }
}

impl Read for VfsReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = (buf.len() as u64).min(self.remaining) as usize;
        if n == 0 {
            return Ok(0);
        }
        match self.file.read_exact(&mut buf[..n]) {
            Ok(()) => {
                self.remaining -= n as u64;
                Ok(n)
            }
            Err(err) => {
                let msg = err.to_string();
                self.last_err = Some(err);
                Err(std::io::Error::other(msg))
            }
        }
    }
}

fn read_exact_buffered(reader: &mut BufReader<VfsReader>, buf: &mut [u8]) -> Result<()> {
    if let Err(err) = reader.read_exact(buf) {
        return Err(reader
            .get_mut()
            .last_err
            .take()
            .unwrap_or_else(|| Error::io(err.to_string())));
    }
    Ok(())
}

/// Whether every byte from the reader's current position to EOF (`left` bytes)
/// is zero - the all-zeros shape of an unsynced length extension on a closed
/// segment (ADR-1011). Read in bounded chunks on the heap; called only on the
/// closed-segment length-0 path of `scan_seg`.
fn tail_is_zero(reader: &mut BufReader<VfsReader>, mut left: u64) -> Result<bool> {
    let mut buf = vec![0u8; SCAN_READ_BUF_BYTES];
    while left > 0 {
        let size = left.min(buf.len() as u64) as usize;
        read_exact_buffered(reader, &mut buf[..size])?;
        if buf[..size].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        left -= size as u64;
    }
    Ok(true)
}

/// Open a WAL segment for writing at `at`, the offset the engine tracks
/// (ADR-1076): a handle without `O_APPEND`, positioned once, so no write
/// depends on the kernel's idea of where the file ends. A segment whose
/// length is not `at` is a typed storage error, never written past a hole or
/// over bytes the engine did not account for.
pub(super) fn open_positioned(vfs: &dyn Vfs, path: &str, at: u64) -> Result<Box<dyn VfsFile>> {
    let mut file = vfs.open(path, VfsOpen::write_existing())?;
    let len = file.len()?;
    if len != at {
        return Err(Error::storage(format!(
            "WAL segment {path} is {len} bytes, not the {at} bytes the log tracks"
        )));
    }
    file.seek(SeekFrom::Start(at))?;
    Ok(file)
}

/// Copy the intact prefix into an atomic replacement, returning the number of
/// bytes it discarded. Truncating the original in place could lose committed
/// records if reading or sync fails.
///
/// The discarded size is read from the handle that copies the prefix, so the
/// caller never re-derives it: a file shorter than the scanned prefix (a
/// truncation between the scan and the trim) is a typed error, not a wrapped
/// subtraction.
#[expect(clippy::large_stack_arrays, reason = "fixed buffer by design")]
pub(super) fn replace_torn_tail(vfs: &dyn Vfs, path: &str, end: u64) -> Result<u64> {
    atomic_write_stream(vfs, path, |destination| {
        // Scoped inside the producer: the source closes before the helper's
        // rename, including on Windows where open-file replacement fails.
        let mut source = vfs.open(path, VfsOpen::read_only())?;
        let total = source.len()?;
        let discarded = total.checked_sub(end).ok_or_else(|| {
            Error::storage(format!(
                "torn-tail trim of {path}: physical length {total} is below the scanned prefix {end}"
            ))
        })?;
        let mut left = end;
        let mut buf = [0u8; 64 * 1024];
        while left > 0 {
            let size = left.min(buf.len() as u64) as usize;
            source.read_exact(&mut buf[..size])?;
            destination.write_all(&buf[..size])?;
            left -= size as u64;
        }
        Ok(discarded)
    })
}

pub(super) fn replay_dir(vfs: &dyn Vfs, prefix: &str, from_lsn: u64) -> Result<Vec<WalRecord>> {
    let mut out = Vec::new();
    scan_dir(vfs, prefix, from_lsn, &mut |rec| {
        out.push(rec);
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn scan_dir(
    vfs: &dyn Vfs,
    prefix: &str,
    from_lsn: u64,
    on_record: &mut impl FnMut(WalRecord) -> Result<()>,
) -> Result<()> {
    let ids = list_segment_ids(vfs, prefix)?;
    let mut last_ts = 0;
    for id in &ids {
        let path = segment_path(prefix, *id);
        let active = Some(id) == ids.last();
        if classify_segment_header(vfs, &path)?.skips_scan(active) {
            continue;
        }
        scan_seg(
            vfs,
            &path,
            0,
            ScanWindow {
                from_lsn,
                limit: usize::MAX,
                last_ts: &mut last_ts,
            },
            SegSource { id: *id, active },
            &mut *on_record,
        )?;
    }
    Ok(())
}

pub(super) fn scan_after_inventory(
    vfs: &dyn Vfs,
    prefix: &str,
    active_seg_id: Option<u32>,
    closed: &[ClosedSegment],
    from_lsn: u64,
    on_record: &mut impl FnMut(WalRecord) -> Result<()>,
) -> Result<()> {
    let mut segs = Vec::new();
    for seg in closed {
        let Some(high) = &seg.high else {
            continue;
        };
        if high.max_lsn <= from_lsn {
            continue;
        }
        segs.push(seg.seg_id);
    }
    if let Some(active_id) = active_seg_id {
        segs.push(active_id);
    }
    segs.sort_unstable();
    segs.dedup();

    let mut last_ts = segs
        .first()
        .and_then(|first| {
            closed
                .iter()
                .rev()
                .filter(|seg| seg.seg_id < *first)
                .find_map(|seg| seg.high)
        })
        .map_or(0, |h| h.commit_ts);

    for seg_id in segs {
        let path = segment_path(prefix, seg_id);
        let active =
            Some(seg_id) == active_seg_id && !closed.iter().any(|seg| seg.seg_id == seg_id);
        if classify_segment_header(vfs, &path)?.skips_scan(active) {
            continue;
        }
        scan_seg(
            vfs,
            &path,
            0,
            ScanWindow {
                from_lsn,
                limit: usize::MAX,
                last_ts: &mut last_ts,
            },
            SegSource { id: seg_id, active },
            &mut *on_record,
        )?;
    }
    Ok(())
}

pub(super) struct SegmentInventory<'a> {
    pub(super) vfs: &'a dyn Vfs,
    pub(super) prefix: &'a str,
    pub(super) active_seg_id: Option<u32>,
    pub(super) closed: &'a [ClosedSegment],
    pub(super) page_hint: &'a mut Option<WalCursor>,
}

pub(super) fn records_after_inventory(
    f: SegmentInventory<'_>,
    from_lsn: u64,
    limit: usize,
) -> Result<Vec<WalRecord>> {
    let hint = f.page_hint.filter(|h| h.lsn == from_lsn);

    let mut segs = Vec::new();
    for seg in f.closed {
        let Some(high) = &seg.high else {
            continue;
        };
        if let Some(h) = hint {
            if seg.seg_id < h.seg_id {
                continue;
            }
        } else if high.max_lsn <= from_lsn {
            continue;
        }
        segs.push(seg.seg_id);
    }
    if let Some(active_id) = f.active_seg_id {
        if hint.map(|h| active_id >= h.seg_id).unwrap_or(true) {
            segs.push(active_id);
        }
    }
    segs.sort_unstable();
    segs.dedup();

    let mut out = Vec::new();
    let mut last_hint = None;
    let mut last_ts = segs
        .first()
        .and_then(|first| {
            f.closed
                .iter()
                .rev()
                .filter(|seg| seg.seg_id < *first)
                .find_map(|seg| seg.high)
        })
        .map_or(0, |h| h.commit_ts);
    for seg in segs {
        if out.len() >= limit {
            break;
        }
        let path = segment_path(f.prefix, seg);
        let remaining = limit - out.len();
        let start = match hint.filter(|h| h.seg_id == seg) {
            Some(h) => {
                let len = f.vfs.metadata(&path)?.len;
                if h.offset <= len {
                    last_ts = h.commit_ts;
                    h.offset
                } else {
                    *f.page_hint = None;
                    0
                }
            }
            None => 0,
        };
        let (recs, end) = read_seg_limited(
            f.vfs,
            &path,
            start,
            ScanWindow {
                from_lsn,
                limit: remaining,
                last_ts: &mut last_ts,
            },
            SegSource {
                id: seg,
                active: Some(seg) == f.active_seg_id,
            },
        )?;
        if let Some(h) = end {
            last_hint = Some(h);
        }
        out.extend(recs);
    }
    if let Some(h) = last_hint {
        *f.page_hint = Some(h);
    }
    Ok(out)
}

/// Records and the read cursor after the last delivered frame.
pub(super) type SegRead = (Vec<WalRecord>, Option<WalCursor>);

pub(super) struct SegScan {
    pub(super) hint: Option<WalCursor>,
    /// Offset where a tolerated tail starts: an incomplete frame at EOF on
    /// any segment (a relaxed rotate skips the barrier, so a torn suffix can
    /// land on a just-rotated closed segment too), or a complete final frame
    /// whose checksum failed on the active segment (a relaxed append). The
    /// same checksum failure in a closed segment is bitrot and stays a hard
    /// error; a checksum-valid frame whose payload does not decode is never
    /// tolerated anywhere (ADR-0114).
    pub(super) tail_at: Option<u64>,
    /// The segment's identity magic, read from its header on every scan
    /// (ADR-0120 §4 needs it per segment for the ontology-op corruption
    /// check, and `Wal` tracks the active segment's magic from it).
    pub(super) magic: SegmentMagic,
}

impl SegScan {
    /// The scan of a segment too short to hold its magic (a torn rotate the
    /// read-only walk skips): no cursor, no tolerated tail, the default
    /// `MDBWAL03` identity.
    fn frameless() -> Self {
        Self {
            hint: None,
            tail_at: None,
            magic: SegmentMagic::Current,
        }
    }
}

pub(super) struct SegSource {
    pub(super) id: u32,
    pub(super) active: bool,
}

pub(super) struct ScanWindow<'a> {
    pub(super) from_lsn: u64,
    pub(super) limit: usize,
    pub(super) last_ts: &'a mut u64,
}

pub(super) fn read_seg_limited(
    vfs: &dyn Vfs,
    path: &str,
    start_off: u64,
    window: ScanWindow<'_>,
    segment: SegSource,
) -> Result<SegRead> {
    if window.limit == 0 {
        return Ok((Vec::new(), None));
    }
    let mut out = Vec::new();
    let scan = scan_seg(vfs, path, start_off, window, segment, |rec| {
        out.push(rec);
        Ok(())
    })?;
    Ok((out, scan.hint))
}

// Shared framing/CRC/JSON decoder for summaries, startup replay, explicit
// materializing replay and bounded record reads. No Vec of records is needed
// until a caller explicitly requests one.
//
// A tolerated tail is reported via `tail_at`. An incomplete frame at EOF is
// tolerated on *any* segment: a relaxed (snapshot) rotation deliberately
// skips the barrier, so a crash can leave a torn suffix on a just-rotated
// closed segment as well as the active one. A complete last frame that fails
// its checksum is tolerated only on the active segment (a relaxed append);
// the same failure in a closed segment is bitrot, not a torn write. In both
// cases `open` trims the acknowledged prefix with `replace_torn_tail`. A
// complete frame whose checksum matches but whose payload does not decode
// was written completely by something this binary does not understand — in
// practice a newer Relate — so it is a hard error in every segment and
// position (ADR-0114); trimming it would silently drop a committed
// transaction.
pub(super) fn scan_seg(
    vfs: &dyn Vfs,
    path: &str,
    start_off: u64,
    window: ScanWindow<'_>,
    segment: SegSource,
    mut on_record: impl FnMut(WalRecord) -> Result<()>,
) -> Result<SegScan> {
    let mut f = vfs.open(path, VfsOpen::read_only())?;
    let file_len = f.len()?;
    if file_len < MAGIC.len() as u64 {
        return Err(Error::storage(format!("truncated WAL magic: {path}")));
    }
    // The magic is read on every scan, also when the caller seeks past the
    // header: the ADR-0120 §4 corruption check (an ontology op in a
    // non-`MDBWAL04` segment) needs it per segment.
    let mut header = [0u8; 8];
    let (mut reader, magic, mut pos) = if start_off == 0 {
        let mut reader = BufReader::with_capacity(SCAN_READ_BUF_BYTES, VfsReader::new(f, file_len));
        read_exact_buffered(&mut reader, &mut header)?;
        let Some(magic) = SegmentMagic::decode(&header) else {
            return Err(Error::storage(format!("invalid WAL magic: {path}")));
        };
        (reader, magic, MAGIC.len() as u64)
    } else {
        f.read_exact(&mut header)?;
        let Some(magic) = SegmentMagic::decode(&header) else {
            return Err(Error::storage(format!("invalid WAL magic: {path}")));
        };
        if start_off < MAGIC.len() as u64 || start_off > file_len {
            return Err(Error::storage(format!("invalid WAL offset: {path}")));
        }
        f.seek(SeekFrom::Start(start_off))?;
        let reader =
            BufReader::with_capacity(SCAN_READ_BUF_BYTES, VfsReader::new(f, file_len - start_off));
        (reader, magic, start_off)
    };
    let mut payload = Vec::new();
    let mut delivered = 0;
    let mut end = None;
    let tail_at = loop {
        if delivered >= window.limit {
            break None;
        }
        let remaining = file_len - pos;
        if remaining == 0 {
            break None;
        }
        let frame_start = pos;
        if remaining < 8 {
            // Incomplete frame header at EOF.
            break Some(frame_start);
        }
        let mut hdr = [0u8; 8];
        read_exact_buffered(&mut reader, &mut hdr)?;
        pos += 8;
        let crc = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        // A frame's validity bound is what the format can encode — the
        // 32-bit length field — never the store's per-open admission cap
        // (ADR-0650): a record written under a larger cap than a later
        // open's is still a valid frame, and refusing it here would brick
        // the store. An absurd length is caught by the file-length check
        // below as an incomplete payload (a torn tail), so only the
        // structurally invalid zero length is refused here.
        //
        // On the active segment, an all-zero 8-byte frame header at a frame
        // boundary is an unwritten zero page — either an unsynced length
        // extension to EOF (ADR-1011) or an out-of-order unsynced writeback
        // whose later page landed while the earlier header page stayed zeroed
        // (ADR-1028). On a closed segment, only a run of zero bytes to EOF
        // (ADR-1011) is tolerated so non-zero bytes behind a zeroed header in
        // a synced closed segment stay a hard corruption error. A length-0
        // header with a non-zero checksum field is always corruption.
        if len == 0 {
            if hdr == [0u8; 8] && (segment.active || tail_is_zero(&mut reader, file_len - pos)?) {
                break Some(frame_start);
            }
            return Err(Error::storage(format!(
                "invalid WAL payload length 0 in {path}"
            )));
        }
        let payload_end = pos
            .checked_add(len as u64)
            .ok_or_else(|| Error::storage(format!("WAL length overflow: {path}")))?;
        if payload_end > file_len {
            // Incomplete payload at EOF.
            break Some(frame_start);
        }
        payload.resize(len, 0);
        read_exact_buffered(&mut reader, &mut payload)?;
        pos = payload_end;
        if crc32fast::hash(&payload) != crc {
            if segment.active && pos == file_len {
                break Some(frame_start);
            }
            return Err(Error::storage("WAL checksum mismatch"));
        }
        let rec: WalRecord = serde_json::from_slice(&payload).map_err(|e| {
            Error::storage(format!(
                "undecodable WAL record at offset {frame_start} in {path}: \
                 may have been written by a newer Relate ({e})"
            ))
        })?;
        // ADR-0120 §4: an ontology op is only ever written to an ontology-
        // magic segment (`MDBWAL04`, or `MDBWAL02` before ADR-0735); decoded
        // from any other readable segment it is corruption, never replayed.
        if !magic.holds_ontology() && rec.ops.iter().any(RedoOp::is_ontology_op) {
            return Err(Error::storage(format!(
                "ontology op at offset {frame_start} in {path}, a WAL segment without an ontology magic"
            )));
        }
        if !super::commit_ts_advances(*window.last_ts, rec.commit_ts) {
            return Err(Error::storage(format!(
                "non-increasing or unsupported WAL commit timestamp {} after {} in {path}",
                rec.commit_ts, *window.last_ts
            )));
        }
        *window.last_ts = rec.commit_ts;
        super::validate_redo_ids(&rec.ops)?;
        if rec.lsn > window.from_lsn {
            end = Some(WalCursor {
                lsn: rec.lsn,
                seg_id: segment.id,
                offset: pos,
                commit_ts: rec.commit_ts,
            });
            on_record(rec)?;
            delivered += 1;
        }
    };
    Ok(SegScan {
        hint: end,
        tail_at,
        magic,
    })
}

/// How a scan treats what it finds. A writable recovery repairs a torn new
/// magic and records tolerated tails for the later trim; a read-only follow
/// skips a torn highest segment as frameless and never trims.
#[derive(Clone, Copy)]
pub(super) enum ScanMode {
    Writable,
    ReadOnly,
}

impl ScanMode {
    /// Whether this scan records a segment's tolerated tail for the later
    /// trim: the one policy the fold and the scan's report both read.
    fn records_trims(self) -> bool {
        match self {
            Self::Writable => true,
            Self::ReadOnly => false,
        }
    }
}

/// One closed segment's policy-free scan row: its id and the high-water
/// mark it delivered, if any. The WAL stamps the durability standing when it
/// adopts the inventory.
pub(super) struct ScannedSegment {
    pub(super) seg_id: u32,
    pub(super) high: Option<SegmentHigh>,
}

pub(super) struct SegmentScan {
    pub(super) closed: Vec<ScannedSegment>,
    pub(super) lsn: u64,
    pub(super) last_commit_ts: u64,
    /// Where the active segment's appended bytes resume: its tolerated tail
    /// or physical end (a frameless segment's physical length, which can be
    /// under the magic). The `Wal` byte counter's contract only; a
    /// follow cursor's resting offset is derived from it by the open.
    pub(super) current_bytes: u64,
    pub(super) current_commits: u64,
    pub(super) cursor: Option<WalCursor>,
    pub(super) trims: Vec<(String, u64)>,
    pub(super) trimmed_active: bool,
    /// Identity magic of the active (highest) segment. Defaults to
    /// `MDBWAL03` when the active segment was too short to scan (a
    /// read-only open skips it); such a WAL never appends.
    pub(super) current_magic: SegmentMagic,
}

/// The running recovery state every scanned segment folds into: the latest
/// read cursor — which carries the highest delivered LSN, so the recovered
/// LSN is derived from it, never stored beside it — and the tolerated tails
/// a writable recovery trims after the scan. One home for the fold, so the
/// closed-segment loop and the active segment absorb identically. The
/// running commit timestamp stays a local of the caller: `scan_seg` folds it
/// through the scan window's `last_ts` out-param.
struct Recovery {
    checkpoint_lsn: u64,
    mode: ScanMode,
    cursor: Option<WalCursor>,
    trims: Vec<(String, u64)>,
}

impl Recovery {
    fn new(checkpoint_lsn: u64, mode: ScanMode) -> Self {
        Self {
            checkpoint_lsn,
            mode,
            cursor: None,
            trims: Vec::new(),
        }
    }

    /// The recovered LSN: the last delivered record's, never below the
    /// checkpoint's.
    fn lsn(&self) -> u64 {
        self.cursor
            .map_or(self.checkpoint_lsn, |c| c.lsn.max(self.checkpoint_lsn))
    }

    /// Absorb one scanned segment: adopt its read cursor and, on writable
    /// recovery only, record a tolerated tail for the later trim. Reports
    /// whether a tail was recorded, so the caller never re-derives it.
    fn absorb(&mut self, scan: &SegScan, path: &str) -> bool {
        if let Some(hint) = scan.hint {
            self.cursor = Some(hint);
        }
        match scan.tail_at {
            Some(at) if self.mode.records_trims() => {
                self.trims.push((path.to_string(), at));
                true
            }
            _ => false,
        }
    }
}

/// Scan every segment once. Writable recovery repairs a torn new magic and
/// records tolerated tails for a later trim. Read-only follow skips a torn
/// highest segment as frameless and never trims.
pub(super) fn scan_segments(
    vfs: &dyn Vfs,
    prefix: &str,
    ids: &[u32],
    checkpoint_lsn: u64,
    mode: ScanMode,
) -> Result<SegmentScan> {
    let (&current_id, closed_ids) = ids
        .split_last()
        .ok_or_else(|| Error::storage("WAL segment list is empty"))?;
    let mut last_commit_ts = 0u64;
    let mut recovery = Recovery::new(checkpoint_lsn, mode);
    let closed = scan_closed_segments(vfs, prefix, closed_ids, &mut recovery, &mut last_commit_ts)?;
    let path = segment_path(prefix, current_id);
    // The one unwritten-header interpretability rule lives on scan_active_segment.
    let header_policy =
        if !closed_ids.is_empty() || current_id == FIRST_SEGMENT_ID || checkpoint_lsn > 0 {
            ActiveHeaderPolicy::TolerateUnwritten
        } else {
            ActiveHeaderPolicy::RequireMagic
        };
    let mut current_commits = 0u64;
    let scan = scan_active_segment(
        vfs,
        &path,
        current_id,
        header_policy,
        mode,
        &mut last_commit_ts,
        |rec| {
            if rec.lsn > checkpoint_lsn {
                current_commits += 1;
            }
        },
    )?;
    let trimmed_active = recovery.absorb(&scan, &path);
    // A frameless segment's physical length is where the active segment
    // resumes — exactly as a fully scanned segment resumes at its tolerated
    // tail, if any, or its physical end.
    let current_bytes = match scan.tail_at {
        Some(at) => at,
        None => vfs.metadata(&path)?.len,
    };
    Ok(SegmentScan {
        closed,
        lsn: recovery.lsn(),
        last_commit_ts,
        current_bytes,
        current_commits,
        cursor: recovery.cursor,
        trims: recovery.trims,
        trimmed_active,
        current_magic: scan.magic,
    })
}

/// Closed segments scan identically in both modes: no commit counting, no
/// active-tail bookkeeping. A closed segment shorter than the magic — empty
/// or a proper magic prefix — is a torn relaxed rotation: it can hold no
/// frame, so its inventory row is frameless (`high: None`) and it is never
/// scanned; any other short content stays `scan_seg`'s hard error. Each
/// scanned segment yields its inventory row (id, high-water mark when it
/// delivered frames).
fn scan_closed_segments(
    vfs: &dyn Vfs,
    prefix: &str,
    closed_ids: &[u32],
    recovery: &mut Recovery,
    last_commit_ts: &mut u64,
) -> Result<Vec<ScannedSegment>> {
    let mut closed = Vec::with_capacity(closed_ids.len());
    for &id in closed_ids {
        let path = segment_path(prefix, id);
        let high = match classify_segment_header(vfs, &path)? {
            SegmentHeader::ShortPrefix => None,
            SegmentHeader::Zeroed | SegmentHeader::Whole | SegmentHeader::Invalid => {
                let scan = scan_seg(
                    vfs,
                    &path,
                    0,
                    ScanWindow {
                        from_lsn: 0,
                        limit: usize::MAX,
                        last_ts: last_commit_ts,
                    },
                    SegSource { id, active: false },
                    |_| Ok(()),
                )?;
                recovery.absorb(&scan, &path);
                scan.hint.map(|hint| SegmentHigh {
                    max_lsn: hint.lsn,
                    commit_ts: hint.commit_ts,
                })
            }
        };
        closed.push(ScannedSegment { seg_id: id, high });
    }
    Ok(closed)
}

/// The active segment owns every mode-dependent distinction: a highest
/// segment shorter than the magic, empty or a proper magic prefix, holds no
/// frame and is interpretable as a torn creation or rotation artifact only
/// when a clean predecessor proves a torn rotate, it is the first segment (a
/// torn store creation), or a published checkpoint covers the missing
/// predecessors (recycled or entry-lost after publication). Writable recovery
/// repairs an interpretable one and read-only follow skips it as frameless.
/// Otherwise a sole short non-first segment without a checkpoint is refused:
/// without a manifest it means directory damage outside the crash model, and
/// opening as a fresh store would present an empty store where data may have
/// existed. Any non-prefix short content falls through to `scan_seg`'s
/// truncated-magic hard error. `on_record` sees every delivered record.
/// Whether an unwritten active-segment header (`ShortPrefix` or `Zeroed`) is
/// interpretable as a torn creation or rotation rather than directory damage.
#[derive(Clone, Copy)]
enum ActiveHeaderPolicy {
    TolerateUnwritten,
    RequireMagic,
}

fn scan_active_segment(
    vfs: &dyn Vfs,
    path: &str,
    id: u32,
    header_policy: ActiveHeaderPolicy,
    mode: ScanMode,
    last_commit_ts: &mut u64,
    mut on_record: impl FnMut(&WalRecord),
) -> Result<SegScan> {
    match (classify_segment_header(vfs, path)?, header_policy, mode) {
        (
            SegmentHeader::ShortPrefix | SegmentHeader::Zeroed,
            ActiveHeaderPolicy::RequireMagic,
            _,
        ) => {
            return Err(Error::storage(format!(
                "sole WAL segment {path} has an unwritten magic and no checkpoint covers the missing segments"
            )));
        }
        (
            SegmentHeader::ShortPrefix | SegmentHeader::Zeroed,
            ActiveHeaderPolicy::TolerateUnwritten,
            ScanMode::ReadOnly,
        ) => return Ok(SegScan::frameless()),
        (
            SegmentHeader::ShortPrefix | SegmentHeader::Zeroed,
            ActiveHeaderPolicy::TolerateUnwritten,
            ScanMode::Writable,
        ) => repair_magic(vfs, path)?,
        (SegmentHeader::Whole | SegmentHeader::Invalid, _, _) => {}
    }
    scan_seg(
        vfs,
        path,
        0,
        ScanWindow {
            from_lsn: 0,
            limit: usize::MAX,
            last_ts: last_commit_ts,
        },
        SegSource { id, active: true },
        |rec| {
            on_record(&rec);
            Ok(())
        },
    )
}
