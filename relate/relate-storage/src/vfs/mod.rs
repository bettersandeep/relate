//! Synchronous virtual filesystem for WAL and snapshots (ADR-0072).

mod batch;
mod bounded;
mod bundle;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod host;
mod memory;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native;

use std::fmt::Write as _;
use std::io::SeekFrom;

use relate_core::{Error, Result};

pub(crate) use batch::atomic_write_batch;

/// Whether an I/O error proves a probed engine file cannot be present —
/// plain absence, or a path component that is a regular file (a `.rl`
/// bundle's store root is the file itself, so a path under it can never
/// resolve). Every other error is a present-but-unreadable file and
/// fails closed. Backend-neutral I/O classification, so it lives with the
/// filesystem backends: the native VFS applies it to `exists` and
/// `list_dir`, and the codec probes and the native adoption import it
/// from here.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn benign_absence(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) const IO_WORKER_CAP: usize = 8;

#[cfg(not(target_arch = "wasm32"))]
const IO_WORKER_STRIPE: usize = 16;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn io_workers(items: usize) -> usize {
    let avail = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(IO_WORKER_CAP);
    let stripes = items.div_ceil(IO_WORKER_STRIPE);
    avail.min(stripes).max(1)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn io_workers(_items: usize) -> usize {
    1
}

#[cfg(test)]
pub(crate) use bounded::CappedSink;
#[cfg(any(test, parquet_codec))]
pub(crate) use bounded::CappedVfsWriter;
pub(crate) use bounded::{BoundedSink, Refusal};
pub use bundle::BundleVfs;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use bundle::HostAdmit;
pub use memory::MemoryVfs;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::lease::NativeLease;
#[cfg(not(target_arch = "wasm32"))]
pub use native::NativeVfs;

/// The canonical decision every backend's `remove_dir_all` runs once:
/// the path's validated segments — empty exactly when the spelling
/// resolves to the root, which refuses ([`Vfs::empty_namespace`] is the
/// root's own operation). The value hands the canonical spelling on, so
/// no caller re-splits the raw path it validated.
pub fn removal_segments(path: &str) -> Result<Vec<&str>> {
    let segments = virtual_segments(path)?;
    if segments.is_empty() {
        return Err(Error::storage(
            "the VFS root is not a removable entry; empty_namespace is the root's operation",
        ));
    }
    Ok(segments)
}

/// The one removal selection the backends run over their keys: a single
/// key, the listed keys, the family at a canonical path, or the whole
/// namespace — derived once from [`removal_segments`], never re-split
/// from a raw spelling at a call site. Public so an out-of-crate
/// backend (`OpfsVfs`) consumes the same selection its merged siblings
/// do instead of re-deriving prefix matching.
pub enum Removal<'a> {
    /// The bare key and every `path/`-prefixed child — the root carried
    /// alone, the child test derived from it, so the two halves of the
    /// family cannot disagree.
    Family(String),
    /// Exactly this key.
    Key(&'a str),
    /// Exactly the listed keys.
    Keys(&'a [String]),
    /// Every key.
    All,
}

impl Removal<'_> {
    /// The family selection at a canonical path.
    pub fn family(segments: &[&str]) -> Self {
        Self::Family(segments.join("/"))
    }

    /// The selection's membership test.
    pub fn selects(&self, key: &str) -> bool {
        match self {
            Self::Family(path) => {
                key == path
                    || key
                        .strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            Self::Key(path) => key == *path,
            Self::Keys(paths) => paths.iter().any(|path| path == key),
            Self::All => true,
        }
    }
}

/// The bundle extension this engine writes (ADR-0517 §5).
pub const BUNDLE_EXTENSION: &str = "rl";

/// The v0.16-and-earlier bundle extension, still accepted so every existing
/// single-file bundle keeps opening (ADR-0517 §5).
pub const LEGACY_BUNDLE_EXTENSION: &str = "cl";

/// Whether `path` names a single-file bundle: its last component ends in
/// [`BUNDLE_EXTENSION`] or the legacy [`LEGACY_BUNDLE_EXTENSION`].
pub fn is_bundle_path(path: &std::path::Path) -> bool {
    let raw = path.as_os_str().to_string_lossy();
    let trimmed = raw.trim_end_matches(['/', '\\']);
    std::path::Path::new(trimmed).extension().is_some_and(|e| {
        e.eq_ignore_ascii_case(BUNDLE_EXTENSION) || e.eq_ignore_ascii_case(LEGACY_BUNDLE_EXTENSION)
    })
}

/// The entry's own shape (lstat semantics: the entry itself, never the
/// target of a symlink) — one typed fact instead of two independent bools
/// whose other combinations are nonsense. Backends construct the variant;
/// walkers match it totally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsEntryKind {
    File,
    Dir,
    /// A symlink/junction/reparse point. Walkers refuse such entries
    /// before any read, write, or delete through them.
    Symlink,
    /// Any other host entry shape (FIFO, socket, device): never admitted
    /// where a plain file or directory shape is required. The native
    /// backend reports it; the virtual backends never construct it.
    Other,
}

/// The entry shapes `Vfs::metadata` reports —
/// [`File`](Self::File), [`Dir`](Self::Dir),
/// [`Symlink`](Self::Symlink) (junction/reparse included), and
/// [`Other`](Self::Other) (FIFO, socket, device: never admitted where a
/// plain shape is required). The native backend classifies all four;
/// the virtual backends construct only `File` and `Dir`.
///
/// ```
/// use relate_storage::{VfsEntryKind, VfsMeta};
///
/// // The one spelling of each entry shape, and the derived predicates
/// // a walker consults.
/// let note = VfsMeta::file(42, None);
/// assert_eq!(note.kind, VfsEntryKind::File);
/// assert!(note.is_dir() == false && note.is_symlink() == false && note.is_other() == false);
///
/// let fifo = VfsMeta::other(0);
/// assert_eq!(fifo.kind, VfsEntryKind::Other);
/// assert!(fifo.is_other());
/// ```
#[derive(Clone, Copy)]
pub struct VfsMeta {
    pub kind: VfsEntryKind,
    pub len: u64,
    /// The entry's modification time (nanoseconds since the epoch) when
    /// the backend reports one; virtual backends report `None`.
    pub mtime: Option<u64>,
}

impl VfsMeta {
    /// A regular file entry of `len` bytes with its modification time
    /// when the backend reports one.
    pub fn file(len: u64, mtime: Option<u64>) -> Self {
        Self {
            kind: VfsEntryKind::File,
            len,
            mtime,
        }
    }

    /// A plain directory entry.
    pub fn dir() -> Self {
        Self {
            kind: VfsEntryKind::Dir,
            len: 0,
            mtime: None,
        }
    }

    /// A symlink/junction entry reporting its own length, never its
    /// target's shape.
    pub fn symlink(len: u64) -> Self {
        Self {
            kind: VfsEntryKind::Symlink,
            len,
            mtime: None,
        }
    }

    /// A host entry of any other non-plain shape (FIFO, socket, device)
    /// reporting its own length. Consumers refuse it exactly like a
    /// symlink: never a read, write, or delete through it.
    pub fn other(len: u64) -> Self {
        Self {
            kind: VfsEntryKind::Other,
            len,
            mtime: None,
        }
    }

    /// Whether the entry is a directory — derived from [`Self::kind`],
    /// the one shape fact, never an independent bool.
    pub fn is_dir(&self) -> bool {
        self.kind == VfsEntryKind::Dir
    }

    /// Whether the entry itself is a symlink/junction/reparse point —
    /// derived from [`Self::kind`].
    pub fn is_symlink(&self) -> bool {
        self.kind == VfsEntryKind::Symlink
    }

    /// Whether the entry is neither a plain file, a directory, nor a
    /// symlink — a FIFO, socket, or device — derived from
    /// [`Self::kind`].
    pub fn is_other(&self) -> bool {
        self.kind == VfsEntryKind::Other
    }
}

/// Whether any virtual-namespace key sits beneath `path` — the one
/// directory-shape test the virtual backends share.
pub(crate) fn is_virtual_prefix<'a>(mut keys: impl Iterator<Item = &'a str>, path: &str) -> bool {
    let prefix = format!("{path}/");
    keys.any(|key| key.starts_with(&prefix))
}

/// Classify a virtual (non-durable) namespace entry: a file hit by exact
/// name, a directory when any entry sits beneath it, otherwise missing —
/// the one policy every virtual backend's `metadata` reports. The
/// namespace keys are passed as an iterator, scanned only on a miss: a
/// file hit returns before the prefix test runs.
pub(crate) fn virtual_entry_meta<'a>(
    file_len: Option<u64>,
    keys: impl Iterator<Item = &'a str>,
    path: &str,
) -> Result<VfsMeta> {
    if let Some(len) = file_len {
        return Ok(VfsMeta::file(len, None));
    }
    if is_virtual_prefix(keys, path) {
        return Ok(VfsMeta::dir());
    }
    Err(Error::io(format!("missing {path}")))
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "predates the lint")]
pub struct VfsOpen {
    pub create: bool,
    /// Atomically create a new file, even if a dangling symlink occupies the name.
    pub create_new: bool,
    pub truncate: bool,
    pub append: bool,
    pub write: bool,
    pub read: bool,
}

impl VfsOpen {
    /// Whether this open reads the object without writing it — the one
    /// read-open classification a recording [`Vfs`] logs its opens by. Stated
    /// against [`Self::read_only`], the flag set's one home, so a seventh flag
    /// participates by construction instead of being re-split here.
    pub fn reads_only(&self) -> bool {
        *self == Self::read_only()
    }

    pub fn create_truncate() -> Self {
        Self {
            create: true,
            create_new: false,
            truncate: true,
            append: false,
            write: true,
            read: true,
        }
    }

    pub fn append_create() -> Self {
        Self {
            create: true,
            create_new: false,
            truncate: false,
            append: true,
            write: true,
            read: false,
        }
    }

    /// Open an existing file for writing at a position the caller sets: no
    /// creation, no truncation, and no `O_APPEND`. Every write goes where the
    /// handle's own position is (set with [`VfsFile::seek`], advanced by each
    /// write), never where the operating system last believed the file ended
    /// (ADR-1076). [`Self::append_create`] keeps the kernel-chosen end-of-file
    /// position.
    pub fn write_existing() -> Self {
        Self {
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            write: true,
            read: false,
        }
    }

    /// Whether this open is a log writer's handle: the kernel-appended form
    /// ([`Self::append_create`]) or the engine-positioned form
    /// ([`Self::write_existing`]). Stated against the two constructors, so a
    /// test double that injects faults into log writes recognises both by one
    /// predicate instead of one flag (ADR-1076).
    pub fn is_log_writer(&self) -> bool {
        *self == Self::append_create() || *self == Self::write_existing()
    }

    pub fn read_only() -> Self {
        Self {
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            write: false,
            read: true,
        }
    }

    pub fn read_write() -> Self {
        Self {
            create: false,
            create_new: false,
            truncate: false,
            append: false,
            write: true,
            read: true,
        }
    }

    pub fn create_new() -> Self {
        Self {
            create: false,
            create_new: true,
            truncate: false,
            append: false,
            write: true,
            read: true,
        }
    }
}

pub trait Vfs: Send + Sync {
    fn durable(&self) -> bool;
    fn create_dir_all(&self, path: &str) -> Result<()>;
    /// Create parents for an atomic write, persisting new directory entries if needed.
    /// Durable implementations must override this fail-closed default.
    fn create_dir_all_for_atomic(&self, path: &str) -> Result<()> {
        if self.durable() {
            return Err(Error::storage(
                "durable VFS must implement create_dir_all_for_atomic",
            ));
        }
        self.create_dir_all(path)
    }
    fn list_dir(&self, path: &str) -> Result<Vec<String>>;
    /// Presence probe that fails closed: `Ok(false)` means the path is
    /// genuinely absent (NotFound-class); any other stat failure (EACCES,
    /// EIO, ...) is an `Err`, never folded into "absent". A caller that can
    /// tolerate an unreadable path must say so by handling the `Err`.
    fn exists(&self, path: &str) -> Result<bool>;
    fn metadata(&self, path: &str) -> Result<VfsMeta>;
    fn open(&self, path: &str, opts: VfsOpen) -> Result<Box<dyn VfsFile>>;
    /// `None` means the name was occupied; the existing object was not opened.
    /// Implementations of `open` must honor `create_new` atomically. Native
    /// overrides this fallback to recognize dangling symlink collisions too.
    fn open_exclusive(&self, path: &str) -> Result<Option<Box<dyn VfsFile>>> {
        match self.open(path, VfsOpen::create_new()) {
            Ok(file) => Ok(Some(file)),
            Err(e) => match self.exists(path) {
                Ok(true) => Ok(None),
                // the open failure is the cause; a failing probe adds nothing
                Ok(false) | Err(_) => Err(e),
            },
        }
    }
    fn remove_file(&self, path: &str) -> Result<()>;
    /// Remove several files as one logical batch. The default removes each
    /// path in turn; durable implementations may publish the whole batch with
    /// a single catalog generation and barrier pair (Bundle). Callers validate
    /// every path before calling.
    fn remove_files(&self, paths: &[String]) -> Result<()> {
        for path in paths {
            self.remove_file(path)?;
        }
        Ok(())
    }
    /// Remove the entry at `path` and, for a directory, its whole
    /// family beneath. The root is not an entry: a path whose canonical
    /// segments are empty refuses — [`Vfs::empty_namespace`] is the
    /// root's own operation.
    fn remove_dir_all(&self, path: &str) -> Result<()>;

    /// Remove every entry under the VFS root, keeping the root itself —
    /// a caller-supplied root is the caller's, never something the
    /// engine removes (a failed publish's destination cleanup,
    /// ADR-0836). The default removes each entry through
    /// [`Vfs::remove_dir_all`]'s entry-or-family contract; a backend
    /// that can empty atomically overrides.
    fn empty_namespace(&self) -> Result<()> {
        for entry in self.list_dir("")? {
            self.remove_dir_all(&entry)?;
        }
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> Result<()>;
    /// Persist a renamed entry in this virtual directory. Durable implementations
    /// must override this fail-closed default (Bundle uses virtual barriers).
    fn sync_dir(&self, _path: &str) -> Result<()> {
        if self.durable() {
            Err(Error::storage("durable VFS must implement sync_dir"))
        } else {
            Ok(())
        }
    }

    /// Move this opener's `.relate.writer` lease out, once.
    /// `None` for a read-only open, a non-native VFS, or a lease already taken.
    #[cfg(not(target_arch = "wasm32"))]
    fn take_writer_lease(&self) -> Option<crate::WriterLease> {
        None
    }
}

pub trait VfsFile: Send {
    fn write_all(&mut self, buf: &[u8]) -> Result<()>;
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()>;
    fn seek(&mut self, pos: SeekFrom) -> Result<u64>;
    fn sync_all(&mut self) -> Result<()>;
    /// Cheapest correct durability barrier (ADR-0077). Defaults to [`sync_all`].
    fn durability_barrier(&mut self) -> Result<()> {
        self.sync_all()
    }
    fn set_len(&mut self, len: u64) -> Result<()>;
    fn len(&self) -> Result<u64>;

    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    fn stream_position(&mut self) -> Result<u64> {
        self.seek(SeekFrom::Current(0))
    }
}

pub(crate) fn virt_parent(path: &str) -> Option<&str> {
    let i = path.rfind('/')?;
    if i == 0 {
        None
    } else {
        Some(&path[..i])
    }
}

/// The one virtual-path segment policy: empty and `.` segments are
/// skipped, a `..` segment or a backslash anywhere refuses. The native
/// VFS resolves host paths through it, and the store config's
/// `folder.ontology` locator canonicalizes through it (ADR-0719), so a
/// spelling the VFS would open as one file never compares as a second.
pub(crate) fn virtual_segments(virt: &str) -> Result<Vec<&str>> {
    let mut segments = Vec::new();
    for part in virt.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains('\\') {
            return Err(Error::storage(format!("invalid virtual path {virt}")));
        }
        segments.push(part);
    }
    Ok(segments)
}

/// [`virtual_segments`] for a path that must name a file under a root —
/// the complete root-relative rule in one name: an absolute path, or a
/// segment carrying `:` (a drive prefix such as `C:`, or an alternate
/// data stream), which a host join would resolve outside the root,
/// refuses too.
pub(crate) fn root_relative_segments(path: &str) -> Result<Vec<&str>> {
    let segments = virtual_segments(path)?;
    if path.starts_with('/') || segments.iter().any(|segment| segment.contains(':')) {
        return Err(Error::storage(format!("invalid root-relative path {path}")));
    }
    Ok(segments)
}

pub(crate) fn virt_join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// 16 bytes from the OS CSPRNG. The single source of name/token randomness
/// for exclusive temp files, shard generations, pull-identity objects and
/// reset tombstones (ADR-0098/0087/0090). Failures share one storage error.
pub(crate) fn random_bytes_16() -> Result<[u8; 16]> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| Error::storage(format!("OS randomness: {e}")))?;
    Ok(bytes)
}

/// The width of [`hex_16`]'s output — 16 bytes as two characters each —
/// consulted by the encoder capacity, the decoder length check, and
/// [`TEMP_SUFFIX_BYTES`].
const HEX_16_CHARS: usize = 32;

/// Render 16 bytes as 32 lowercase hex characters.
pub(crate) fn hex_16(bytes: [u8; 16]) -> String {
    let mut out = String::with_capacity(HEX_16_CHARS);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to String cannot fail");
    }
    out
}

/// The inverse of [`hex_16`]: 32 lowercase hex characters back to the 16
/// bytes they spell, `None` on any other shape (wrong length, non-hex,
/// uppercase). Validation and decoding are one pass, so a caller consumes
/// the validity fact instead of re-deriving it at the decode site. Two
/// consumers in every codec build: the Parquet shard-name parser decodes
/// the bytes, and the object-name grammar reads the same rule through
/// [`is_lower_hex_32`] for its shape check.
pub(crate) fn decode_hex_16(text: &str) -> Option<[u8; 16]> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    if text.len() != HEX_16_CHARS {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

/// 128-bit OS-random token as lowercase hex.
pub(crate) fn random_hex_16() -> Result<String> {
    Ok(hex_16(random_bytes_16()?))
}

/// Exactly 32 lowercase hexadecimal characters, the token shape that
/// [`hex_16`] and [`random_hex_16`] produce. The acceptance rule lives in
/// [`decode_hex_16`]; this is its shape-only reading, so the two cannot
/// drift.
pub(crate) fn is_lower_hex_32(text: &str) -> bool {
    decode_hex_16(text).is_some()
}

const TEMP_ATTEMPTS: usize = 8;

/// The temp-name mark shared by [`TEMP_SUFFIX_BYTES`] and [`temp_path`].
const TEMP_MARK: &str = ".tmp-";

/// The byte length of the temporary-name suffix [`temp_path`] appends,
/// pinned against `relate_model::folder_codec::ATOMIC_TEMP_SUFFIX_BYTES`.
#[cfg(test)]
const TEMP_SUFFIX_BYTES: usize = TEMP_MARK.len() + HEX_16_CHARS;

pub(crate) fn temp_path(path: &str) -> Result<String> {
    Ok(format!("{path}{TEMP_MARK}{}", random_hex_16()?))
}

/// Whether `entry` is exactly a temporary [`temp_path`] names for `dest`:
/// `dest` + the temp mark + 32 lowercase hex characters, nothing looser.
/// The one reading of the temporary-name shape, so a recognizer cannot
/// drift from the writer.
pub(crate) fn is_temp_of(entry: &str, dest: &str) -> bool {
    entry
        .strip_prefix(dest)
        .and_then(|rest| rest.strip_prefix(TEMP_MARK))
        .is_some_and(is_lower_hex_32)
}

/// Whether `entry` carries the exact [`temp_path`] suffix (`<non-empty>.tmp-<32hex>`)
/// for any destination name.
pub(crate) fn is_temp_path(entry: &str) -> bool {
    entry
        .rsplit_once(TEMP_MARK)
        .is_some_and(|(stem, hex)| !stem.is_empty() && is_lower_hex_32(hex))
}

/// Sync each distinct parent directory of `paths` in sorted order so removals
/// or renames inside those directories become durable before the next step.
pub(crate) fn sync_parents<P: AsRef<str>>(vfs: &dyn Vfs, paths: &[P]) -> Result<()> {
    let parents: std::collections::BTreeSet<&str> = paths
        .iter()
        .map(|path| virt_parent(path.as_ref()).unwrap_or(""))
        .collect();
    for parent in parents {
        vfs.sync_dir(parent)?;
    }
    Ok(())
}

fn cleanup_temp(vfs: &dyn Vfs, tmp: &str, original: Error) -> Error {
    // A failing rename can have published the inode already (notably Bundle).
    // Never remove the destination; touch the temp only if it still exists.
    let cleanup = vfs
        .exists(tmp)
        .and_then(|exists| if exists { vfs.remove_file(tmp) } else { Ok(()) });
    match cleanup {
        Ok(()) => original,
        Err(e) => Error::io(format!("{original}; temporary file cleanup failed: {e}")),
    }
}

/// Write to an exclusive, OS-random temp, sync and close it, rename, then
/// persist the containing directory on Native Unix (ADR-0098).
///
/// The handle is scoped so it is provably closed before the rename.
/// Two Windows rules force this exact shape (POSIX tolerates both
/// violations, so only the structure pins them):
///  * `sync_all` needs a write handle: FlushFileBuffers requires
///    GENERIC_WRITE, so a read-only open + `sync_all` fails with
///    "Access is denied" (os error 5) — hence create/truncate.
///  * renaming a file that still has an open handle fails with
///    os error 5 — hence the scope ends before `rename`.
pub fn atomic_write(vfs: &dyn Vfs, path: &str, bytes: &[u8]) -> Result<()> {
    atomic_write_stream(vfs, path, |file| file.write_all(bytes))
}

#[derive(Clone, Copy)]
pub(super) enum FileBarrier {
    SyncAll,
    DurabilityBarrier,
}

pub(super) fn write_temp_then_rename<R>(
    vfs: &dyn Vfs,
    path: &str,
    barrier: FileBarrier,
    produce: impl FnOnce(&mut dyn VfsFile) -> Result<R>,
) -> Result<R> {
    for _ in 0..TEMP_ATTEMPTS {
        let tmp = temp_path(path)?;
        let Some(mut file) = vfs.open_exclusive(&tmp)? else {
            continue;
        };
        let written = produce(&mut *file).and_then(|value| {
            match barrier {
                FileBarrier::SyncAll => file.sync_all(),
                FileBarrier::DurabilityBarrier => file.durability_barrier(),
            }
            .map(|()| value)
        });
        drop(file);
        let value = match written {
            Ok(value) => value,
            Err(e) => return Err(cleanup_temp(vfs, &tmp, e)),
        };
        if let Err(e) = vfs.rename(&tmp, path) {
            return Err(cleanup_temp(vfs, &tmp, e));
        }
        return Ok(value);
    }
    Err(Error::io(format!(
        "could not create an exclusive temporary file for {path} after {TEMP_ATTEMPTS} collisions"
    )))
}

/// Produce a replacement directly into an exclusive temporary file. The
/// producer finishes (and drops any source handles it owns) before rename;
/// its return value is the stream's own return value, so a producer with a
/// real output (the torn-tail trim's discarded byte count) carries it
/// through the type instead of a captured out-parameter.
/// Before publication, errors retain the original destination and clean up
/// the temporary file; directory-sync errors occur after publication.
pub(crate) fn atomic_write_stream<R>(
    vfs: &dyn Vfs,
    path: &str,
    produce: impl FnOnce(&mut dyn VfsFile) -> Result<R>,
) -> Result<R> {
    let parent = virt_parent(path).unwrap_or("");
    vfs.create_dir_all_for_atomic(parent)?;
    let value = write_temp_then_rename(vfs, path, FileBarrier::SyncAll, produce)?;
    vfs.sync_dir(parent).map(|()| value)
}

pub fn read_to_vec(vfs: &dyn Vfs, path: &str) -> Result<Vec<u8>> {
    let mut f = vfs.open(path, VfsOpen::read_only())?;
    let len = f.len()? as usize;
    let mut buf = vec![0u8; len];
    if len > 0 {
        f.read_exact(&mut buf)?;
    }
    Ok(buf)
}

#[cfg(test)]
mod batch_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sink_tests;
