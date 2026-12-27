//! The hybrid adjacency codec (ADR-0551, after ADR-0206; header dropped
//! by ADR-0599): one sealed chunk's ts-DESC hop stream as parallel
//! bit-packed streams.
//!
//! Layout: a ts-presence bitmap (1 bit per hop), the ts stream (first
//! present value raw `i64`, then non-negative gaps — ts is non-increasing
//! — in 128-value blocks), and the id stream (first id raw, then zigzag
//! deltas in 64-value blocks). The hop count is no longer a leading `u32`
//! header: it rides the arena's 12-byte entry, so the stream the entry's
//! `off` points at starts with the bitmap (and the first raw id leads the
//! id stream, as before). Decoding re-emits hops in the original order, so
//! newest-first iteration is byte-identical.
//!
//! The paged format ([`super::pages`]) shares this section walk: it lays
//! the same bitmap, ts and id streams down, but hoists each packed
//! section's bit width into its page header's table instead of leading the
//! stream with it. The width seam ([`WidthReader`] / [`WidthWriter`]) is
//! the one point the two formats differ; [`encode_stream`],
//! [`stream_len_with`] and [`decode_stream`] are written once over it.
//!
//! Scalar only: ADR-0206 measured the NEON block decoder at 0.72–1.07x the
//! scalar reader, and the experiment copy under
//! `testing/relate-datasets/src/codec` stays pinned as its reference.

use super::bitpack::{bit_width, unzigzag, zigzag, BitReader, BitWriter};
use super::Hop;

/// ts-gap block size.
pub(crate) const TS_BLOCK: usize = 128;
/// zigzag-delta block size for the id stream.
pub(crate) const ID_BLOCK: usize = 64;

/// Where a stream's packed sections read their bit widths from: the chunk
/// codec keeps each width inline ahead of its block, the paged format
/// hoists them into its page header's table. The one seam the shared
/// section walk is parameterized by.
pub(crate) trait WidthReader {
    /// The next section's width from the stream at `rest`, with the number
    /// of bytes the width itself occupies there — `1` inline, `0` from a
    /// table.
    fn take(&mut self, rest: &[u8]) -> (u32, usize);
}

/// Where a stream's packed sections write their bit widths to — inline
/// ahead of the block, or collected into a table. The write half of the
/// width seam.
pub(crate) trait WidthWriter {
    /// Append one packed section to `out`: the width, then the packed bytes.
    fn put(&mut self, width: u32, packed: &[u8], out: &mut Vec<u8>);
}

/// The chunk codec's inline widths: each section leads with its width byte.
struct Inline;

impl WidthReader for Inline {
    fn take(&mut self, rest: &[u8]) -> (u32, usize) {
        (rest[0] as u32, 1)
    }
}

impl WidthWriter for Inline {
    fn put(&mut self, width: u32, packed: &[u8], out: &mut Vec<u8>) {
        out.push(width as u8);
        out.extend_from_slice(packed);
    }
}

/// Encode one chunk's hop stream, without the leading hop-count header.
/// `hops` must already be in `cmp_ts_desc` order.
pub(crate) fn encode_chunk(hops: &[Hop]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_stream(hops, &mut out, &mut Inline);
    out
}

/// Encode `hops`' ts-DESC stream — the presence bitmap, the ts stream and
/// the id stream — appending the packed sections through `widths`. The one
/// encoder the chunk codec (inline widths) and the paged format (widths
/// hoisted into the page header's table) route through.
pub(crate) fn encode_stream(hops: &[Hop], out: &mut Vec<u8>, widths: &mut impl WidthWriter) {
    // (a) ts-presence bitmap.
    let mut bitmap = vec![0u8; hops.len().div_ceil(8)];
    for (i, hop) in hops.iter().enumerate() {
        if hop.ts.is_some() {
            bitmap[i / 8] |= 1 << (i % 8);
        }
    }
    out.extend_from_slice(&bitmap);

    // (b) ts stream: first value raw, gaps bit-packed per block.
    let present: Vec<i64> = hops.iter().filter_map(|h| h.ts).collect();
    if let Some((&first, rest)) = present.split_first() {
        out.extend_from_slice(&first.to_le_bytes());
        let mut gaps = Vec::with_capacity(rest.len());
        let mut prev = first;
        for &ts in rest {
            // ts is non-increasing, so the gap is non-negative; wrapping
            // subtraction keeps an i64::MAX..i64::MIN span exact in u64.
            gaps.push(ts_gap(prev, ts));
            prev = ts;
        }
        for block in gaps.chunks(TS_BLOCK) {
            let width = bit_width(
                block
                    .iter()
                    .copied()
                    .max()
                    .expect("chunks() yields non-empty blocks"),
            );
            let mut w = BitWriter::new();
            for &gap in block {
                w.write(gap, width);
            }
            widths.put(width, &w.finish(), out);
        }
    }

    // (c) id stream: first id raw, zigzag deltas bit-packed per block.
    if let Some((&head, tail)) = hops.split_first() {
        out.extend_from_slice(&(head.id as u64).to_le_bytes());
        let mut deltas = Vec::with_capacity(tail.len());
        let mut prev = head.id;
        for hop in tail {
            deltas.push(zigzag(hop.id.wrapping_sub(prev)));
            prev = hop.id;
        }
        for block in deltas.chunks(ID_BLOCK) {
            let width = bit_width(
                block
                    .iter()
                    .copied()
                    .max()
                    .expect("chunks() yields non-empty blocks"),
            );
            let mut w = BitWriter::new();
            for &delta in block {
                w.write(delta, width);
            }
            widths.put(width, &w.finish(), out);
        }
    }
}

/// Whether every hop in an encoded `n`-hop stream carries an integer `ts`.
///
/// O(1), no decode: [`encode_chunk`] orders hops by `cmp_ts_desc`, which
/// places absent-`ts` hops first, and stores the presence bitmap starting at
/// bit 0 of `bytes[0]`. Thus `n == 0` or bit 0 being set proves every hop in
/// the chunk has a present integer `ts`.
#[inline]
pub(crate) fn all_ts_present(bytes: &[u8], n: usize) -> bool {
    n == 0 || (bytes[0] & 1) != 0
}

/// The encoded byte length of a chunk stream for `n` hops, starting at the
/// stream head: the bytes [`encode_chunk`] produced for the same hops. Walks
/// the block structure without decoding, so the arena can find the end of a
/// chunk's slice without an allocation.
pub(crate) fn stream_len(bytes: &[u8], n: usize) -> usize {
    stream_len_with(bytes, n, &mut Inline)
}

/// The byte length of one stream for `n` hops without decoding it, reading
/// each packed section's width through `widths` (inline for the codec, the
/// page header's table for the paged format).
pub(crate) fn stream_len_with(bytes: &[u8], n: usize, widths: &mut impl WidthReader) -> usize {
    let (bitmap, present, mut rest) = split_head(bytes, n);
    let mut consumed = bitmap.len();
    consumed += section_len(&mut rest, present, TS_BLOCK, widths);
    consumed += section_len(&mut rest, n, ID_BLOCK, widths);
    consumed
}

/// Split a stream's head for `n` hops: the ts-presence bitmap, the count of
/// present timestamps it encodes, and the bytes after it. The one head read
/// the length scan and the decoder share.
fn split_head(bytes: &[u8], n: usize) -> (&[u8], usize, &[u8]) {
    let (bitmap, rest) = bytes.split_at(n.div_ceil(8));
    let present = bitmap.iter().map(|b| b.count_ones() as usize).sum();
    (bitmap, present, rest)
}

/// The gap from the previous (larger or equal) timestamp `prev` down to
/// `ts`, as the unsigned value the bit-packer stores. Wrapping subtraction
/// keeps an `i64::MAX..i64::MIN` span exact in `u64`; [`ts_from_gap`] is its
/// inverse.
fn ts_gap(prev: i64, ts: i64) -> u64 {
    prev.wrapping_sub(ts) as u64
}

/// The timestamp `gap` below `prev`: the inverse of [`ts_gap`].
fn ts_from_gap(prev: i64, gap: u64) -> i64 {
    prev.wrapping_sub(gap as i64)
}

/// The byte length of one framed section of `count` values — the 8-byte raw
/// head, then the packed blocks of the remaining `count - 1` — advancing
/// `rest` past it. An empty section (`count == 0`) has no frame: zero bytes.
/// The one place the "a section exists iff `count > 0`" rule is enforced for
/// the length scan, as [`decode_section`] does for decoding.
fn section_len(
    rest: &mut &[u8],
    count: usize,
    block: usize,
    widths: &mut impl WidthReader,
) -> usize {
    if count == 0 {
        return 0;
    }
    *rest = &rest[8..];
    8 + walk_section(rest, count - 1, block, widths, |_, _, _| {})
}

/// Walk one stream's packed section — `count` values in blocks of `block` —
/// advancing `rest` past it and handing each block's width, packed bytes and
/// value count to `visit`; returns the bytes the section occupies. Each
/// block's width comes from `widths`, its packed length from the width and
/// the block's value count. The one block walk the length scan and both
/// decode loops share.
fn walk_section<'a>(
    rest: &mut &'a [u8],
    count: usize,
    block: usize,
    widths: &mut impl WidthReader,
    mut visit: impl FnMut(u32, &'a [u8], usize),
) -> usize {
    let mut consumed = 0;
    let mut remaining = count;
    while remaining > 0 {
        let take = remaining.min(block);
        let (width, skip) = widths.take(rest);
        let packed_len = (take * width as usize).div_ceil(8);
        visit(width, &rest[skip..skip + packed_len], take);
        consumed += skip + packed_len;
        *rest = &rest[skip + packed_len..];
        remaining -= take;
    }
    consumed
}

/// Decode one framed section of `count` values — the raw 8-byte head, then
/// the packed blocks of the remaining `count - 1`, each value chained from
/// the previous by `step(prev, packed)` — advancing `rest` past it.
#[cfg(test)]
fn decode_section(
    rest: &mut &[u8],
    count: usize,
    block: usize,
    widths: &mut impl WidthReader,
    step: impl Fn(i64, u64) -> i64,
) -> Vec<i64> {
    let mut out = Vec::with_capacity(count);
    if count > 0 {
        // A stream holding `count` values always frames an 8-byte head; a
        // truncated stream is the one failure, and it fails here.
        let (raw, tail) = rest
            .split_first_chunk::<8>()
            .expect("codec: truncated section head");
        *rest = tail;
        let mut prev = i64::from_le_bytes(*raw);
        out.push(prev);
        walk_section(rest, count - 1, block, widths, |width, packed, take| {
            let mut r = BitReader::new(packed);
            for _ in 0..take {
                prev = step(prev, r.read(width));
                out.push(prev);
            }
        });
    }
    out
}

/// Stream every `RelId` of one inline-width chunk directly to `f` without
/// decoding timestamps or allocating on the heap. Skips the `ts` section using
/// [`section_len`] and decodes the `id` section in place.
#[inline]
pub(crate) fn for_each_chunk_id(bytes: &[u8], n: usize, mut f: impl FnMut(i64)) {
    if n == 0 {
        return;
    }
    let (_bitmap, present, mut rest) = split_head(bytes, n);
    section_len(&mut rest, present, TS_BLOCK, &mut Inline);
    let (raw, tail) = rest
        .split_first_chunk::<8>()
        .expect("codec: truncated section head");
    rest = tail;
    let mut prev = i64::from_le_bytes(*raw);
    f(prev);
    walk_section(
        &mut rest,
        n - 1,
        ID_BLOCK,
        &mut Inline,
        |width, packed, take| {
            if width == 0 {
                for _ in 0..take {
                    f(prev);
                }
                return;
            }
            let mut r = BitReader::new(packed);
            for _ in 0..take {
                prev = prev.wrapping_add(unzigzag(r.read(width)));
                f(prev);
            }
        },
    );
}

/// Stack-only streaming cursor over one inline-width framed section.
struct InlineSectionIter<'a, const BLOCK: usize> {
    rest: &'a [u8],
    remaining: usize,
    block_rem: usize,
    width: u32,
    reader: BitReader<'a>,
    prev: i64,
    has_head: bool,
}

impl<'a, const BLOCK: usize> InlineSectionIter<'a, BLOCK> {
    #[inline]
    fn new(bytes: &'a [u8], count: usize) -> Self {
        if count == 0 {
            return Self {
                rest: &[],
                remaining: 0,
                block_rem: 0,
                width: 0,
                reader: BitReader::new(&[]),
                prev: 0,
                has_head: false,
            };
        }
        let (raw, tail) = bytes
            .split_first_chunk::<8>()
            .expect("codec: truncated section head");
        Self {
            rest: tail,
            remaining: count - 1,
            block_rem: 0,
            width: 0,
            reader: BitReader::new(&[]),
            prev: i64::from_le_bytes(*raw),
            has_head: true,
        }
    }

    #[inline]
    fn next_with(&mut self, step: impl FnOnce(i64, u64) -> i64) -> Option<i64> {
        if self.has_head {
            self.has_head = false;
            return Some(self.prev);
        }
        if self.block_rem == 0 {
            if self.remaining == 0 {
                return None;
            }
            let take = self.remaining.min(BLOCK);
            let width = self.rest[0] as u32;
            let packed_len = (take * width as usize).div_ceil(8);
            self.reader = BitReader::new(&self.rest[1..1 + packed_len]);
            self.rest = &self.rest[1 + packed_len..];
            self.width = width;
            self.block_rem = take;
            self.remaining -= take;
        }
        self.block_rem -= 1;
        self.prev = step(self.prev, self.reader.read(self.width));
        Some(self.prev)
    }
}

/// Zero-allocation streaming decoder for one inline-width sealed chunk.
pub(crate) struct ChunkHopIter<'a> {
    bitmap: &'a [u8],
    idx: usize,
    ts_iter: InlineSectionIter<'a, TS_BLOCK>,
    id_iter: InlineSectionIter<'a, ID_BLOCK>,
}

impl<'a> ChunkHopIter<'a> {
    #[inline]
    pub(crate) fn new(bytes: &'a [u8], n: usize) -> Self {
        if n == 0 {
            return Self {
                bitmap: &[],
                idx: 0,
                ts_iter: InlineSectionIter::new(&[], 0),
                id_iter: InlineSectionIter::new(&[], 0),
            };
        }
        let (bitmap, present, mut rest) = split_head(bytes, n);
        let ts_bytes = rest;
        section_len(&mut rest, present, TS_BLOCK, &mut Inline);
        Self {
            bitmap,
            idx: 0,
            ts_iter: InlineSectionIter::new(ts_bytes, present),
            id_iter: InlineSectionIter::new(rest, n),
        }
    }
}

impl Iterator for ChunkHopIter<'_> {
    type Item = Hop;

    #[inline]
    fn next(&mut self) -> Option<Hop> {
        let id = self
            .id_iter
            .next_with(|prev, v| prev.wrapping_add(unzigzag(v)))?;
        let i = self.idx;
        self.idx = i + 1;
        let ts = if (self.bitmap[i / 8] & (1 << (i % 8))) != 0 {
            Some(
                self.ts_iter
                    .next_with(ts_from_gap)
                    .expect("codec: ts stream short"),
            )
        } else {
            None
        };
        Some(Hop { ts, id })
    }
}

/// Decode one chunk encoded by [`encode_chunk`], whose hop count `n` rides
/// the arena entry; the hop stream comes back in the original chunk order.
pub(crate) fn decode_chunk(bytes: &[u8], n: usize) -> Vec<Hop> {
    let mut out = Vec::with_capacity(n);
    out.extend(ChunkHopIter::new(bytes, n));
    out
}

/// Decode one stream of `n` hops, reading each packed section's width
/// through `widths` (inline for the codec, the page header's table for the
/// paged format). The one decoder both formats route through.
#[cfg(test)]
pub(crate) fn decode_stream(bytes: &[u8], n: usize, widths: &mut impl WidthReader) -> Vec<Hop> {
    let (bitmap, present, mut rest) = split_head(bytes, n);

    // (a) ts stream, (b) id stream.
    let tss = decode_section(&mut rest, present, TS_BLOCK, widths, ts_from_gap);
    let ids = decode_section(&mut rest, n, ID_BLOCK, widths, |prev, v| {
        prev.wrapping_add(unzigzag(v))
    });

    // Zip the parallel streams back into hops, original order.
    let mut next_ts = tss.into_iter();
    ids.iter()
        .enumerate()
        .map(|(i, &id)| Hop {
            ts: (bitmap[i / 8] & (1 << (i % 8)) != 0)
                .then(|| next_ts.next().expect("codec: ts stream short")),
            id,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(hops: &[Hop]) {
        let mut bytes = encode_chunk(hops);
        assert_eq!(stream_len(&bytes, hops.len()), bytes.len());
        assert_eq!(decode_chunk(&bytes, hops.len()), hops);
        // Append trailing garbage to confirm streaming decoders never depend on
        // the slice being pre-truncated by `stream_len`.
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04]);
        let streamed_hops: Vec<Hop> = ChunkHopIter::new(&bytes, hops.len()).collect();
        assert_eq!(streamed_hops, hops);
        let mut streamed_ids = Vec::with_capacity(hops.len());
        for_each_chunk_id(&bytes, hops.len(), |id| streamed_ids.push(id));
        let want_ids: Vec<i64> = hops.iter().map(|h| h.id).collect();
        assert_eq!(streamed_ids, want_ids);
    }

    #[test]
    fn roundtrips_the_chunk_shapes_the_store_holds() {
        roundtrip(&[]);
        roundtrip(&[Hop { ts: None, id: 7 }]);
        roundtrip(&[Hop {
            ts: Some(42),
            id: i64::MAX,
        }]);
        // Missing-ts first, then ts DESC with equal-ts ties newest-first.
        let mut ordered: Vec<Hop> = (0..300)
            .map(|i| Hop {
                ts: if i % 4 == 0 { None } else { Some(1000 - i) },
                id: i,
            })
            .collect();
        ordered.sort_unstable_by(crate::adjacency::cmp_ts_desc);
        roundtrip(&ordered);
        // Block tails and the full i64 width.
        for n in [63usize, 64, 65, 127, 129] {
            let hops: Vec<Hop> = (0..n as i64)
                .map(|i| Hop {
                    ts: Some(i64::MAX - i),
                    id: i64::MIN + i,
                })
                .collect();
            roundtrip(&hops);
        }
    }
}
