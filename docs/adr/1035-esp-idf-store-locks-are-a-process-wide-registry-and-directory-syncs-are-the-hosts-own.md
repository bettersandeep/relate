---
type: adr
area: engine
claim: ab46bbfa02e9b099553e4ec0a2abc497df061d15
date: 2026-12-23
deciders: the maintainers
name: 1035-esp-idf-store-locks-are-a-process-wide-registry-and-directory-syncs-are-the-hosts-own
status: accepted
tags:
  - security
  - storage
  - portability
title: ESP-IDF store locks are a process-wide registry, and the directory barrier and no-follow opens are target seams
REFERENCES:
  - "[[adr/0097-exclusive-storage-ownership]]"
  - "[[adr/1026-64-bit-atomics-come-from-one-relate-core-seam]]"
---

# ADR-1035: ESP-IDF store locks, the directory barrier and no-follow opens are target seams

## Context

Store ownership ([ADR-0097](./0097-exclusive-storage-ownership.md)) rests on
advisory file locks: an exclusive lock for the writer, shared locks for live
openers ([ADR-0136](./0136-read-only-open.md)). Native hosts take them with
`flock` or `LockFileEx` through `fs4`, and contention surfaces as the typed
`Error::Locked`. A second writable open of the same store is refused, even
within one process, which keeps two writers from interleaving WAL appends and
checkpoints.

ESP-IDF (the ESP32 family) differs in three ways the storage crate met:

- It has no `flock`, and `fs4` does not build there. A firmware image runs one
  process, so no other process needs excluding, but two `Database` opens of one
  store inside that process must still conflict, or the single-writer guarantee
  silently disappears on that target.
- Its VFS refuses to open a directory as a file (`EISDIR`), so the directory
  fsync every native write path takes fails and a store cannot be opened.
- Its libc has no `O_NOFOLLOW`, and its filesystems (LittleFS, FatFs) have no
  symlinks to follow.

[ADR-1026](./1026-64-bit-atomics-come-from-one-relate-core-seam.md) took the
64-bit atomics gap; this record takes the rest of the storage and identity gaps.

## Decision

1. **One lock seam, `relate_storage::file_lock`,** takes and releases every lock
   in the storage crate. On native hosts it is `fs4`, unchanged. The lock-mode
   type lives there, below the lease code.
2. **On ESP-IDF the seam is a process-wide registry** keyed by the locked
   file's path. It follows `flock`'s rules: one exclusive holder or any number of
   shared holders, and a handle that locks again converts its own lock. A
   conflicting take reports the same would-block outcome `fs4` does, so the
   lease code maps it to `Error::Locked` on every target.
3. **Every path is normalized before it is registered or looked up:** made
   absolute against the working directory, `.` and `..` resolved, repeated
   separators collapsed, and ASCII letters folded to one case. ESP-IDF's
   filesystems have no symlinks, so this lexical form is canonical there, and
   folding case matches FAT. Two spellings of one file therefore always meet in
   the registry. A path that cannot be made absolute fails the take with a typed
   I/O error, never a lock on the unnormalized spelling.
4. **Releases are explicit,** as the lease code already does on every target. A
   holder whose descriptor closed without a release is dropped when the next
   taker finds it closed, as `flock` releases on close. A closed descriptor
   whose number was reused still counts as held: the take is refused rather than
   admitted.
5. **The registry's rules are tested on the host:** it is generic over the handle
   type, so the code the device runs is unit-tested without hardware,
   normalization included.
6. **One directory barrier,** `sync_host_directory`, replaces the two copies of
   "open the directory and fsync it". Unix opens and syncs the directory. On
   ESP-IDF it is a no-op: LittleFS and FatFs commit a directory entry with the
   file sync, rename or close that changed it. Other platforms have no directory
   fsync, as before.
7. **ESP-IDF opens take no `O_NOFOLLOW`:** the shared `file_identity::nofollow`
   helper is a no-op there, and the manifest probe routes through it.

## Alternatives considered

- **Grant every lock on ESP-IDF** (one process, nothing to exclude). Rejected: a
  second writable open would succeed there and be refused everywhere else, a
  silent weakening of ADR-0097.
- **Key by the path as given.** Rejected: `/data/graph` and `/data/./Graph` name
  one store on FAT and would not conflict.
- **`std::fs::canonicalize`.** Rejected: ESP-IDF's libc does not reliably provide
  `realpath`, and with no symlinks the lexical form is already canonical.
- **Key by file identity (device and inode).** Rejected: on an ESP32-S3,
  LittleFS reports device 0 and inode 0 for every file, so unrelated stores
  would conflict.
- **Lock files created with exclusive-create semantics.** Rejected: a crash
  leaves the file behind and locks the store until someone deletes it by hand.
- **Emulate the directory fsync with a file in the directory.** Rejected: it
  adds a write the filesystems do not need and hides the real guarantee.

## Consequences

- A second writable open of a store is refused with `Error::Locked` on ESP-IDF,
  as on native hosts, however its path is spelled. On a case-sensitive
  filesystem (LittleFS), two stores whose paths differ only by case refuse each
  other: a spurious refusal, never two writers on one store.
- The guarantee is process-wide; ESP-IDF runs one process, so that is the whole
  device. On an ESP32-S3 with LittleFS, a second writable open and an open
  through `/data/./graph` were both refused, and a reopen after the writer closed
  succeeded.
- **Scope of the no-op barrier:** it is taken for every ESP-IDF build, on the
  assumption that the filesystems a store lives on (LittleFS, FatFs; SPIFFS has
  no directories) commit a directory entry with the file operation. A new
  filesystem on that target needs the assumption checked before it holds a store.
- **Unverified:** that LittleFS and FatFs commit a directory entry with the file
  operation, as the no-op barrier assumes, has not been tested under power loss.
  File identity (device and inode) used for ownership checks may be zero for
  every file on FatFs; the lock registry does not depend on it.
- Native builds are unchanged: the seam delegates to `fs4` and the old directory
  fsync body.
