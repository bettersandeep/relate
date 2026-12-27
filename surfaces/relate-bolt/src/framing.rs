//! Bolt chunk framing: the 16 MiB message cap and the idle deadline
//! (ADR-0110), NOOP chunks between messages (ADR-0316), and the server's
//! batched reader that frames every message already received (ADR-0317).
//!
//! [`chunk`] is the one chunk-header rule. The server's [`Framer`] and the
//! exact one-message [`read_message`] (test clients, the compat harness)
//! both apply it, so a NOOP means the same thing on both sides.

use std::io::{Error, ErrorKind, Read};
use std::time::{Duration, Instant};

use crate::transport::{arm_or_timeout, SocketTimeouts};

/// The total payload cap of one incoming Bolt message, across all chunks.
pub(crate) const MAX_MESSAGE_BYTES: usize = relate_core::MAX_WIRE_MESSAGE_BYTES;

/// Bytes the server asks for per socket read. One read returns whatever has
/// arrived, up to this, so a pipelined write lands in one batch.
const READ_BYTES: usize = 64 * 1024;

/// The most bytes the connection buffer may hold: one message up to the
/// payload cap, plus one read's worth of bytes behind it (ADR-0317's "one
/// partial message plus one read"). A client that keeps the head message
/// incomplete while streaming — reachable pre-HELLO, since framing runs
/// before the auth gate — fails the connection with `InvalidData` instead
/// of growing the buffer without bound.
const MAX_PENDING_BYTES: usize = MAX_MESSAGE_BYTES + READ_BYTES;

/// A message passed the wire cap: the typed payload of the `InvalidData`
/// error the framer raises, so the connection loop answers it with a FAILURE
/// ([`crate::failures::RefusalClass::MessageTooLarge`]) rather than closing
/// silently like every other framing error.
#[derive(Debug)]
pub(crate) struct MessageTooLarge {
    limit: usize,
}

impl std::fmt::Display for MessageTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bolt message exceeds {} bytes", self.limit)
    }
}

impl std::error::Error for MessageTooLarge {}

/// Whether `e` is the framer's [`MessageTooLarge`].
pub(crate) fn is_message_too_large(e: &Error) -> bool {
    e.get_ref()
        .is_some_and(|inner| inner.is::<MessageTooLarge>())
}

/// What one chunk header means where it was read.
#[derive(Debug, PartialEq, Eq)]
enum Chunk {
    /// An empty chunk where a message would start: a NOOP (ADR-0316).
    Noop,
    /// An empty chunk after a message's body: the message is complete.
    End,
    /// A body chunk of this many bytes.
    Body(usize),
}

/// The one chunk-header rule: header `size`, read after `framed` payload
/// bytes of the current message under `max_message_bytes`. A body chunk that
/// would push the message past `max_message_bytes` fails before its body is
/// allocated or read.
fn chunk(size: u16, framed: usize, max_message_bytes: usize) -> std::io::Result<Chunk> {
    let n = usize::from(size);
    if n == 0 {
        return Ok(if framed == 0 { Chunk::Noop } else { Chunk::End });
    }
    if n > max_message_bytes.saturating_sub(framed) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            MessageTooLarge {
                limit: max_message_bytes,
            },
        ));
    }
    Ok(Chunk::Body(n))
}

/// Read exactly one chunked Bolt message, skipping NOOP chunks before it
/// (ADR-0316). It reads no byte past the message, so a caller can read the
/// next one with a fresh call. The client-side reader: test helpers and the
/// compat harness read server replies through it.
pub fn read_message<R: Read>(stream: &mut R) -> Result<Vec<u8>, Error> {
    read_message_counting_noops(stream).map(|(_, payload)| payload)
}

/// [`read_message`] plus the number of NOOP chunks skipped before the
/// message: the shape the keep-alive tests assert (ADR-0312) without
/// re-implementing the chunk rule.
pub(crate) fn read_message_counting_noops<R: Read>(
    stream: &mut R,
) -> Result<(usize, Vec<u8>), Error> {
    let mut noops = 0;
    let mut payload = Vec::new();
    loop {
        let mut header = [0u8; 2];
        stream.read_exact(&mut header)?;
        match chunk(u16::from_be_bytes(header), payload.len(), MAX_MESSAGE_BYTES)? {
            Chunk::Noop => noops += 1,
            Chunk::End => return Ok((noops, payload)),
            Chunk::Body(n) => {
                let old_len = payload.len();
                payload.resize(old_len + n, 0);
                stream.read_exact(&mut payload[old_len..])?;
            }
        }
    }
}

/// The server's buffered message reader (ADR-0317): bytes are read into a
/// connection buffer, and each [`Framer::next_batch`] returns every
/// complete message in it.
pub(crate) struct Framer {
    /// Bytes received and not yet framed into a message.
    pending: Vec<u8>,
    /// The socket read buffer.
    read: Box<[u8]>,
    /// Where framing of the head message (the message at the front of
    /// `pending`) stopped. Carried across [`Framer::next_batch`] calls so a
    /// trickled message resumes at its last parsed chunk instead of being
    /// re-parsed from its start on every read.
    scan: Scan,
}

/// The parse state of the head message: either between messages ([`Scan::Idle`])
/// or mid-message with at least one complete body chunk ([`Scan::Partial`]).
/// The cursor offset is derived from `bodies.last().end`; `payload_len` keeps
/// the cap check O(1) across many chunks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Scan {
    #[default]
    Idle,
    Partial {
        payload_len: usize,
        bodies: Vec<std::ops::Range<usize>>,
    },
}

/// The complete messages framed from the buffer, and whether a NOOP was
/// skipped while framing them.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Framed {
    pub(crate) messages: Vec<Vec<u8>>,
    pub(crate) saw_noop: bool,
}

impl Scan {
    pub(crate) fn header_offset(&self, consumed: usize) -> usize {
        match self {
            Self::Idle => consumed,
            Self::Partial { bodies, .. } => bodies.last().map_or(consumed, |last| last.end),
        }
    }

    pub(crate) fn frame_pending_with_cap(
        &mut self,
        pending: &mut Vec<u8>,
        max_message_bytes: usize,
    ) -> std::io::Result<Framed> {
        let mut framed = Framed {
            messages: Vec::new(),
            saw_noop: false,
        };
        let mut consumed = 0;
        let mut scan = std::mem::take(self);
        let cap_error = loop {
            let header_at = scan.header_offset(consumed);
            let payload_len = match &scan {
                Scan::Idle => 0,
                Scan::Partial { payload_len, .. } => *payload_len,
            };
            let Some(header) = pending.get(header_at..header_at + 2) else {
                break None;
            };
            let size = u16::from_be_bytes([header[0], header[1]]);
            let ruled = match chunk(size, payload_len, max_message_bytes) {
                Ok(ruled) => ruled,
                Err(e) => break Some(e),
            };
            match ruled {
                Chunk::Noop => {
                    framed.saw_noop = true;
                    consumed = header_at + 2;
                    scan = Scan::Idle;
                }
                Chunk::End => {
                    if let Scan::Partial {
                        payload_len,
                        bodies,
                    } = scan
                    {
                        let mut payload = Vec::with_capacity(payload_len);
                        for body in &bodies {
                            payload.extend_from_slice(&pending[body.clone()]);
                        }
                        framed.messages.push(payload);
                        consumed = header_at + 2;
                    }
                    scan = Scan::Idle;
                }
                Chunk::Body(n) => {
                    let body = header_at + 2..header_at + 2 + n;
                    if body.end > pending.len() {
                        break None;
                    }
                    scan = match scan {
                        Scan::Idle => Scan::Partial {
                            payload_len: n,
                            bodies: vec![body],
                        },
                        Scan::Partial {
                            mut bodies,
                            payload_len,
                        } => {
                            bodies.push(body);
                            Scan::Partial {
                                payload_len: payload_len + n,
                                bodies,
                            }
                        }
                    };
                }
            }
        };
        if let Scan::Partial { bodies, .. } = &mut scan {
            for body in bodies {
                body.start -= consumed;
                body.end -= consumed;
            }
        }
        *self = scan;
        pending.drain(..consumed);
        if pending.is_empty() && pending.capacity() > READ_BYTES {
            pending.shrink_to(READ_BYTES);
        }
        match cap_error {
            Some(e) => Err(e),
            None => Ok(framed),
        }
    }
}

impl Framer {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::new(),
            read: vec![0u8; READ_BYTES].into_boxed_slice(),
            scan: Scan::default(),
        }
    }

    /// Wait for at least one complete message, then return every complete
    /// message already received (ADR-0317). `Ok(None)` is a clean end of
    /// stream at a message boundary.
    ///
    /// `idle` is the ADR-0110 idle timeout: the wait for a message must end
    /// within it, re-armed before every socket read, so a client trickling
    /// a byte per read window cannot hold a message open. A skipped NOOP is
    /// activity and starts a fresh window (ADR-0316). `None` disables it.
    pub(crate) fn next_batch<S: Read + SocketTimeouts + ?Sized>(
        &mut self,
        stream: &mut S,
        idle: Option<Duration>,
    ) -> std::io::Result<Option<Vec<Vec<u8>>>> {
        let mut deadline = idle.map(|d| Instant::now() + d);
        loop {
            let framed = self.frame_complete()?;
            if !framed.messages.is_empty() {
                return Ok(Some(framed.messages));
            }
            if framed.saw_noop {
                deadline = idle.map(|d| Instant::now() + d);
            }
            arm_or_timeout(stream, deadline)?;
            let n = stream.read(&mut self.read)?;
            if n == 0 {
                if self.pending.is_empty() {
                    return Ok(None);
                }
                return Err(ErrorKind::UnexpectedEof.into());
            }
            // The explicit buffer bound: checked before the bytes land, so
            // `pending` never holds more than [`MAX_PENDING_BYTES`]. A
            // client that keeps the head message incomplete while
            // streaming fails here (pre-HELLO included) instead of growing
            // the buffer.
            if self.pending.len() + n > MAX_PENDING_BYTES {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    format!("Bolt framing buffer exceeds {MAX_PENDING_BYTES} bytes"),
                ));
            }
            self.pending.extend_from_slice(&self.read[..n]);
        }
    }

    /// Frame every complete message at the front of the buffer and drop
    /// their bytes (and any NOOPs between them). A partial message stays
    /// buffered; its chunk headers are still checked against the cap, and
    /// its scan state ([`Scan`]) is carried to the next call, so its
    /// complete chunks are parsed once, not again on every read.
    ///
    /// A header that breaks the cap fails the call with `InvalidData`; the
    /// head stays at that header, so a caller that tries again reports it
    /// again instead of mis-framing.
    fn frame_complete(&mut self) -> std::io::Result<Framed> {
        self.scan
            .frame_pending_with_cap(&mut self.pending, MAX_MESSAGE_BYTES)
    }
}

#[cfg(test)]
#[path = "framing_tests.rs"]
mod tests;
