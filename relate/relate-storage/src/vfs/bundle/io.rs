//! The container's backing (ADR-0835): read-only backings (`ReadOnlyIo`)
//! and the one writable access form (`WritableAccess`), whose backing is
//! either the native host file (`WritableHostFile`) or the in-memory
//! export destination (ADR-0935).
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Seek, SeekFrom, Write};

use relate_core::{Error, Result};

#[cfg(not(target_arch = "wasm32"))]
use super::super::host::host_durability_barrier;
use super::Extent;
use super::{PAGE, PAGE_U64};

pub(super) const BYTES_BACKING_READ_ONLY: &str =
    "a .rl bundle opened from bytes is read-only by construction";

#[cfg(not(target_arch = "wasm32"))]
pub(super) const HOST_BACKING_READ_ONLY: &str = "a read-only .rl bundle cannot be modified";

const PUBLICATION_FAILED_MSG: &str =
    ".rl publication failed; reopen to select the durable generation";

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct LockedHostFile(File);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for LockedHostFile {
    fn drop(&mut self) {
        let _ = crate::file_lock::unlock(&self.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl LockedHostFile {
    pub(super) fn new(file: File) -> Self {
        Self(file)
    }

    fn file(&self) -> &File {
        &self.0
    }

    fn file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

pub(super) enum ReadOnlyIo {
    #[cfg(not(target_arch = "wasm32"))]
    HostLocked(LockedHostFile),
    #[cfg(not(target_arch = "wasm32"))]
    HostPeek(File),
    Bytes(Box<[u8]>),
}

impl ReadOnlyIo {
    pub(super) fn read_only_error(&self) -> Error {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostLocked(_) | Self::HostPeek(_) => Error::storage(HOST_BACKING_READ_ONLY),
            Self::Bytes(_) => Error::storage(BYTES_BACKING_READ_ONLY),
        }
    }

    pub(super) fn len(&self) -> Result<u64> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostLocked(file) => Ok(file.file().metadata()?.len()),
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostPeek(file) => Ok(file.metadata()?.len()),
            Self::Bytes(bytes) => Ok(bytes.len() as u64),
        }
    }

    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostLocked(file) => {
                let f = file.file_mut();
                f.seek(SeekFrom::Start(pos))?;
                f.read_exact(buf).map_err(Into::into)
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostPeek(file) => {
                file.seek(SeekFrom::Start(pos))?;
                file.read_exact(buf).map_err(Into::into)
            }
            Self::Bytes(bytes) => read_window(bytes, pos, buf),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host(&self) -> &File {
        match self {
            Self::HostLocked(file) => file.file(),
            Self::HostPeek(file) => file,
            Self::Bytes(_) => panic!("host fixtures are host-only"),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct WritableHostFile(LockedHostFile);

#[cfg(not(target_arch = "wasm32"))]
impl WritableHostFile {
    pub(super) fn new(file: File) -> Self {
        Self(LockedHostFile::new(file))
    }

    pub(super) fn len(&self) -> Result<u64> {
        Ok(self.0.file().metadata()?.len())
    }

    pub(super) fn set_len(&mut self, len: u64) -> Result<()> {
        self.0.file_mut().set_len(len).map_err(Into::into)
    }

    pub(super) fn durability_barrier(&self) -> Result<()> {
        host_durability_barrier(self.0.file())
    }

    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        let f = self.0.file_mut();
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(buf).map_err(Into::into)
    }

    pub(super) fn write_all_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
        let f = self.0.file_mut();
        f.seek(SeekFrom::Start(pos))?;
        f.write_all(data).map_err(Into::into)
    }

    #[cfg(test)]
    pub(super) fn host(&self) -> &File {
        self.0.file()
    }

    #[cfg(test)]
    pub(super) fn host_mut(&mut self) -> &mut File {
        self.0.file_mut()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DirtyState {
    Clean,
    Dirty,
}

pub(super) struct WritableState {
    pub(super) dirty: DirtyState,
    pub(super) selected: Vec<Extent>,
    pub(super) retired: Vec<Extent>,
}

impl WritableState {
    /// The state a fresh writable access starts in: clean, nothing
    /// selected, nothing retired.
    fn fresh() -> Self {
        Self {
            dirty: DirtyState::Clean,
            selected: Vec::new(),
            retired: Vec::new(),
        }
    }
}

pub(super) enum WritePhase {
    Live(WritableState),
    Failed,
}

/// A writable access: the backing a publish writes into and the explicit
/// publication [`WritePhase`] it is in. One form for both backings, so a
/// writable access models one state machine — the backing kind is the
/// [`WritableBacking`] variant, never a second access form.
pub(super) struct WritableAccess {
    pub(super) backing: WritableBacking,
    pub(super) phase: WritePhase,
}

impl WritableAccess {
    fn fresh(backing: WritableBacking) -> Self {
        Self {
            backing,
            phase: WritePhase::Live(WritableState::fresh()),
        }
    }
}

/// The backing behind a [`WritableAccess`]: the native host file, or the
/// target-neutral in-memory export destination (ADR-0935) — the only
/// writable backing a wasm32 build has.
pub(super) enum WritableBacking {
    #[cfg(not(target_arch = "wasm32"))]
    Host(WritableHostFile),
    Memory(Vec<u8>),
}

impl WritableBacking {
    fn len(&self) -> Result<u64> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => file.len(),
            Self::Memory(bytes) => Ok(bytes.len() as u64),
        }
    }

    fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => file.read_exact_at(pos, buf),
            Self::Memory(bytes) => read_window(bytes, pos, buf),
        }
    }

    pub(super) fn set_len(&mut self, len: u64) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => file.set_len(len),
            Self::Memory(bytes) => {
                let len = usize::try_from(len)
                    .map_err(|_| Error::storage(".rl memory backing length overflow"))?;
                bytes.resize(len, 0);
                Ok(())
            }
        }
    }

    pub(super) fn write_all_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => file.write_all_at(pos, data),
            Self::Memory(bytes) => write_window(bytes, pos, data),
        }
    }

    pub(super) fn write_page(&mut self, page: u32, data: &[u8; PAGE]) -> Result<()> {
        self.write_all_at(u64::from(page) * PAGE_U64, data)
    }

    pub(super) fn durability_barrier(&self) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => file.durability_barrier(),
            Self::Memory(_) => Ok(()),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host_mut(&mut self) -> &mut File {
        match self {
            Self::Host(file) => file.host_mut(),
            Self::Memory(_) => panic!("fault injection is host-only"),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn host(&self) -> &File {
        match self {
            Self::Host(file) => file.host(),
            Self::Memory(_) => panic!("host fixtures are host-only"),
        }
    }
}

pub(super) enum BundleAccess {
    ReadOnly(ReadOnlyIo),
    Writable(WritableAccess),
}

impl BundleAccess {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn writable(file: WritableHostFile) -> Self {
        Self::Writable(WritableAccess::fresh(WritableBacking::Host(file)))
    }

    /// A fresh writable in-memory export destination (ADR-0935): the
    /// destination a store exports into, opened by
    /// [`BundleVfs::new_in_memory`](super::BundleVfs::new_in_memory).
    pub(super) fn memory() -> Self {
        Self::Writable(WritableAccess::fresh(WritableBacking::Memory(Vec::new())))
    }

    pub(super) fn len(&self) -> Result<u64> {
        match self {
            Self::ReadOnly(ro) => ro.len(),
            Self::Writable(access) => access.backing.len(),
        }
    }

    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            Self::ReadOnly(ro) => ro.read_exact_at(pos, buf),
            Self::Writable(access) => access.backing.read_exact_at(pos, buf),
        }
    }

    pub(super) fn read_page(&mut self, page: u32) -> Result<[u8; PAGE]> {
        let mut buf = [0u8; PAGE];
        self.read_exact_at(u64::from(page) * PAGE_U64, &mut buf)?;
        Ok(buf)
    }

    pub(super) fn writable_mut(&mut self) -> Result<(&mut WritableBacking, &mut WritableState)> {
        match self {
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
            Self::Writable(WritableAccess {
                backing,
                phase: WritePhase::Live(state),
            }) => Ok((backing, state)),
            Self::Writable(WritableAccess {
                phase: WritePhase::Failed,
                ..
            }) => Err(Error::storage(PUBLICATION_FAILED_MSG)),
        }
    }

    pub(super) fn check_writable(&mut self) -> Result<()> {
        self.writable_mut().map(|_| ())
    }

    pub(super) fn is_selected(&self, page: u32, count: u32) -> bool {
        let end = u64::from(page) + u64::from(count);
        let selected = match self {
            Self::ReadOnly(_) => return false,
            Self::Writable(WritableAccess {
                phase: WritePhase::Live(state),
                ..
            }) => &state.selected,
            Self::Writable(WritableAccess {
                phase: WritePhase::Failed,
                ..
            }) => return false,
        };
        selected.iter().any(|e| {
            u64::from(page) < u64::from(e.page) + u64::from(e.count) && u64::from(e.page) < end
        })
    }

    pub(super) fn fail_publication(&mut self) -> Result<()> {
        match self {
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
            Self::Writable(access) => {
                access.phase = WritePhase::Failed;
                Ok(())
            }
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host(&self) -> &File {
        match self {
            Self::ReadOnly(ro) => ro.host(),
            Self::Writable(access) => access.backing.host(),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn replace_writable_file(&mut self, next: File) -> Result<()> {
        match self {
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
            Self::Writable(WritableAccess {
                backing: WritableBacking::Host(file),
                ..
            }) => {
                *file = WritableHostFile::new(next);
                Ok(())
            }
            Self::Writable(WritableAccess {
                backing: WritableBacking::Memory(_),
                ..
            }) => panic!("fault injection is host-only"),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn is_publication_failed(&self) -> bool {
        matches!(
            self,
            Self::Writable(WritableAccess {
                phase: WritePhase::Failed,
                ..
            })
        )
    }

    /// The export destination's container image, taken by move (ADR-0935):
    /// a publish wrote into this exact buffer, so handing it back whole
    /// avoids the second full copy a re-read would make. Only the live
    /// [`WritableBacking::Memory`] form — the destination
    /// [`BundleVfs::new_in_memory`](super::BundleVfs::new_in_memory), its
    /// one constructor, builds — is an image of itself, and the crate
    /// root's `export_bundle_image` seam (the one caller) consumes the
    /// owned destination. A [`WritePhase::Failed`] destination's bytes are
    /// the torn ones a failed publication left, so it refuses with that
    /// state's own publication-failure verdict; any other backing refuses
    /// rather than fabricating an image.
    pub(super) fn into_image(self) -> Result<Vec<u8>> {
        match self {
            Self::ReadOnly(_) => Err(non_image()),
            Self::Writable(WritableAccess {
                phase: WritePhase::Failed,
                ..
            }) => Err(Error::storage(PUBLICATION_FAILED_MSG)),
            Self::Writable(WritableAccess {
                backing: WritableBacking::Memory(bytes),
                phase: WritePhase::Live(_),
            }) => Ok(bytes),
            // The host file is never the export destination (its one
            // constructor is the in-memory form); naming it keeps this
            // dispatch exhaustive, so a new backing form is a compile
            // error here rather than an image handed back by accident.
            #[cfg(not(target_arch = "wasm32"))]
            Self::Writable(WritableAccess {
                backing: WritableBacking::Host(_),
                phase: WritePhase::Live(_),
            }) => Err(non_image()),
        }
    }
}

/// The one refusal text [`BundleAccess::into_image`] raises for a backing
/// that is not the in-memory export destination — shared by the arms so
/// the policy cannot drift by site.
fn non_image() -> Error {
    Error::storage(
        "a .rl bundle backing that is not the in-memory export destination has no image to hand back",
    )
}

/// The in-memory window write the export destination performs: the offset
/// conversion and the end arithmetic fail as the one offset-overflow
/// refusal, and the buffer grows (zero-filling the gap) to cover the
/// write, exactly a host file's sparse write.
fn write_window(bytes: &mut Vec<u8>, pos: u64, data: &[u8]) -> Result<()> {
    let overflow = || Error::storage(".rl memory backing offset overflow");
    let start = usize::try_from(pos).map_err(|_| overflow())?;
    let end = start.checked_add(data.len()).ok_or_else(overflow)?;
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[start..end].copy_from_slice(data);
    Ok(())
}

/// The in-memory window read the export destination performs: the offset
/// conversion, the end arithmetic, and the bounds check all fail as the
/// same `eof`.
fn read_window(bytes: &[u8], pos: u64, buf: &mut [u8]) -> Result<()> {
    let eof = || {
        Error::from(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "eof",
        ))
    };
    let start = usize::try_from(pos).map_err(|_| eof())?;
    let end = start.checked_add(buf.len()).ok_or_else(eof)?;
    let slice = bytes.get(start..end).ok_or_else(eof)?;
    buf.copy_from_slice(slice);
    Ok(())
}
