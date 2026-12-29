---
type: adr
area: engine
claim: 40f1ca46648f8dca91a99aa182b2f21dfa7c8b3f
date: 2026-12-29
deciders: Relate maintainers
name: 1076-wal-writes-are-engine-positioned
status: accepted
tags:
  - storage
  - wal
  - durability
title: The WAL writer positions its own writes instead of asking the kernel to append
REFERENCES:
  - "[[adr/0019-group-commit-shared-fsync]]"
  - "[[adr/0077-embedded-durability-boundary]]"
  - "[[adr/1008-a-follower-never-shows-a-frame-the-writer-has-not-synced]]"
  - "[[adr/1011-wal-recovery-recovers-torn-segments]]"
---

# ADR-1076: The WAL writer positions its own writes instead of asking the kernel to append

## Context

A WAL segment is opened for appending with the `O_APPEND` flag
([ADR-0019](./0019-group-commit-shared-fsync.md)). With `O_APPEND` the
operating system, not the engine, chooses the offset of every write: the end
of the file as the kernel last learned it. The engine tracks the same
position itself (the scan's resume offset on open, the byte counter after each
frame) but never tells the file.

A fault-injection run of the follower lane (a writer, followers that read the
same log, and a power-off that drops unsynced pages) on a FUSE file system
under a newer kernel recorded what that leaves unchecked. The file system's
operation log shows the writer's frames arriving at their correct offsets
until one frame whose three writes (checksum, length, payload) arrived at
offsets 0, 4 and 8 of a segment that already held 2303 bytes; the next frame
arrived at 2303 again. The frame overwrote the segment's magic and the start
of its first frame. The same shape was seen on a second segment of the same
run. Each time the write followed a follower's polling cycle (read the
manifest, read the segment from offset 0, list the log directory), and
nothing else touched the segment in between. The kernel had reset the size it
used for the append position to 0 for one frame, so the position it chose was
wrong although the engine's own position was right.

The result is a segment whose first eight bytes are frame bytes, not a magic.
Recovery refuses it as an unknown magic, correctly: it is neither a short nor
a zero-filled header, and the frames behind it cannot be trusted to be what
they claim to be. The store does not open. Nothing was lost to a power-off:
the write was already misplaced before it.

A power-off loses only the bytes the writer had not synced
([ADR-1008](./1008-a-follower-never-shows-a-frame-the-writer-has-not-synced.md),
[ADR-1011](./1011-wal-recovery-recovers-torn-segments.md)), and reopen
succeeds after any such loss. A write at the wrong offset is a different
failure: it destroys bytes the writer had already synced. The engine can make
it impossible by never asking the kernel where to write.

## Decision

1. **The WAL writer positions its own writes.** A WAL segment is opened for
   writing without `O_APPEND` (a new `VfsOpen::write_existing`: write, no
   creation, no append, no truncate) and positioned once with
   `seek(SeekFrom::Start(offset))` to the offset the engine already tracks:
   the scan's resume offset on open, and the magic length on a fresh or
   rotated segment. Every later write goes where the handle's own position
   is, which the engine advanced by the bytes it wrote.
2. **`VfsOpen::append_create` stays.** Other writers of other files, and the
   tests that build a log by hand, keep using it. The WAL's open is the one
   caller that changes. Every `Vfs` implementation (native, memory, bundle,
   OPFS, and the crash-injection wrapper) already supports a write handle
   with its own position; none changes behaviour.
3. **A segment that is not where the engine's position says is not
   silently accepted.** Opening and positioning a segment is one operation:
   if the file's length differs from the position the engine tracks, the open
   fails as a storage error naming the segment and both lengths, instead of
   writing over bytes the engine did not account for or past a hole.
4. **The torn-frame model is unchanged.** A frame is still three writes
   (checksum, length, payload) followed by a barrier at the sync points of
   [ADR-0077](./0077-embedded-durability-boundary.md). A crash can still
   leave a prefix of the frame, and recovery trims it as before. Writing a
   frame as one call is a separate, independent change and is not part of this
   decision.

## Consequences

- A kernel or file system that reports a stale size to an `O_APPEND` write
  can no longer misplace a frame. The engine's position is the only one used.
- The WAL requires that exactly one writer owns the segment, which the
  writer lease already guarantees. A second process that appended behind the
  writer's back would, before, have landed at the end of the file and now
  lands inside the writer's region. The lease is the contract; this decision
  makes no weaker promise about foreign writers than before (they were never
  admitted).
- Opening the log for write now checks that the file's length equals the
  offset the scan tracked. A file system that reports a stale size at open
  time makes that open fail with a typed storage error naming both lengths,
  where it used to write in the wrong place: a new, safer way for a writable
  open to fail.
- The crash-injection wrapper records each write with the offset the handle
  held, so a model-checked crash image now carries the engine's own
  offsets and reproduces a misplaced write as a plain overwrite event.
- No on-disk format change, no change to the commit path's number of system
  calls, no new dependency.
- Breaking change to a public surface: none. `VfsOpen::write_existing` and
  the predicate `VfsOpen::is_log_writer` (true for both log-writer opens, so a
  test double that injects faults into log writes recognises either) are
  additions; `append_create` and its meaning are unchanged.

## Alternatives considered

- **Keep `O_APPEND` and pin the test rig.** The rig can be made to avoid the
  trigger (an older image, or a mount option), but the engine would still
  depend on the file system's idea of a file's size at the moment of every
  write, which an embedded engine cannot promise its host. Rejected as the
  only measure; the rig finding is recorded separately.
- **`pwrite` at the tracked offset.** Equivalent in effect, and it would add a
  positional write to the `VfsFile` trait for every implementation. On Linux,
  `pwrite` on a descriptor opened with `O_APPEND` ignores the offset and
  appends, so it would still need the append flag cleared. A handle with its
  own position gives the same guarantee with the existing trait.
- **Verify the size after each write.** An extra `fstat` per frame to detect a
  misplaced write after the fact. Rejected: it detects the loss of synced
  bytes only after they are overwritten.
