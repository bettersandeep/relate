//! Single-file container VFS (ADR-0074). One host file presents the same
//! virtual tree as Native/Memory.

use std::collections::BTreeMap;
#[cfg(test)]
use std::fs::{File, OpenOptions};
use std::io::SeekFrom;
#[cfg(test)]
use std::io::{Read, Seek, Write};
#[cfg(test)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use relate_core::{Error, Result};

mod alloc;
mod catalog;
mod host;
mod io;
mod page;

use super::{
    is_virtual_prefix, removal_segments, virtual_entry_meta, Removal, Vfs, VfsFile, VfsMeta,
    VfsOpen,
};
use alloc::{alloc_pages, free_pages, merge_adjacent_freelist};
use catalog::{pages_for, persist, wal_tail_hint};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use host::HostAdmit;
use io::{BundleAccess, ReadOnlyIo};
use io::{DirtyState, WritePhase};
use page::{
    append_extent, drop_inode, ensure_inode, inode_capacity, read_bytes, truncate_inode,
    write_bytes,
};

pub(crate) use crate::version::bundle::CURRENT_MAGIC as MAGIC;
pub(crate) use crate::version::bundle::CURRENT_VERSION as VERSION;
const PAGE: usize = 4096;
const PAGE_U64: u64 = PAGE as u64;
const MAX_CATALOG_LEN: usize = 16 * 1024 * 1024;
const SUPER_A: u32 = 0;
const SUPER_B: u32 = 1;

const OFF_MAGIC: usize = 0;
const OFF_VERSION: usize = 8;
const OFF_PAGE_SIZE: usize = 12;
const OFF_GENERATION: usize = 16;
const OFF_CATALOG_ROOT: usize = 24;
const OFF_CATALOG_LEN: usize = 28;
const OFF_FILE_PAGES: usize = 32;
const OFF_WAL_INODE: usize = 36;
const OFF_WAL_LEN: usize = 40;
const OFF_CHECKSUM: usize = 48;

pub(super) fn is_wal_path(path: &str) -> bool {
    path == "wal" || path.starts_with("wal/")
}

#[derive(Clone)]
struct Extent {
    page: u32,
    count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CatalogLocation {
    root: u32,
    len: u32,
}

impl CatalogLocation {
    fn new(root: u32, len: u32) -> Result<Self> {
        if root < 2 || len == 0 || (len as usize) > MAX_CATALOG_LEN {
            return Err(Error::storage(
                "invalid .rl catalog root or length (16 MiB maximum)",
            ));
        }
        Ok(Self { root, len })
    }

    fn root(self) -> u32 {
        self.root
    }

    fn len(self) -> u32 {
        self.len
    }

    fn extent(self) -> Extent {
        Extent {
            page: self.root,
            count: self.len.div_ceil(PAGE as u32),
        }
    }
}

#[derive(Clone)]
struct Inode {
    id: u32,
    len: u64,
    extents: Vec<Extent>,
}

struct Bundle {
    access: BundleAccess,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    superblock_version: u32,
    generation: u64,
    next_page: u32,
    next_inode: u32,
    inodes: BTreeMap<String, Inode>,
    freelist: Vec<Extent>,
    catalog: Option<CatalogLocation>,
    #[cfg(test)]
    fail_at: Option<&'static str>,
    #[cfg(test)]
    io_counts: IoCounts,
}

impl Bundle {
    fn blank(access: BundleAccess) -> Bundle {
        Bundle {
            access,
            superblock_version: VERSION,
            generation: 0,
            next_page: 2,
            next_inode: 1,
            inodes: BTreeMap::new(),
            freelist: Vec::new(),
            catalog: None,
            #[cfg(test)]
            fail_at: None,
            #[cfg(test)]
            io_counts: IoCounts::default(),
        }
    }

    fn select_current(&mut self) {
        let state = match &mut self.access {
            BundleAccess::ReadOnly(_) => return,
            BundleAccess::Writable(access) => match &mut access.phase {
                WritePhase::Live(state) => state,
                WritePhase::Failed => return,
            },
        };
        state.selected.clear();
        if let Some(loc) = self.catalog {
            state.selected.push(loc.extent());
        }
        for inode in self.inodes.values() {
            state.selected.extend(inode.extents.iter().cloned());
        }
    }

    fn writable(&mut self) -> Result<()> {
        self.access.check_writable()
    }

    fn mark_dirty(&mut self) -> Result<()> {
        self.access.writable_mut()?.1.dirty = DirtyState::Dirty;
        Ok(())
    }

    pub(super) fn run_writable_publication<T>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.writable()?;
        match op(self) {
            Ok(value) => Ok(value),
            Err(err) => {
                self.access.fail_publication()?;
                Err(err)
            }
        }
    }

    fn inode_len(&self, path: &str) -> u64 {
        self.inodes.get(path).map_or(0, |i| i.len)
    }

    #[cfg(test)]
    fn fail(&self, stage: &'static str) -> Result<()> {
        if self.fail_at == Some(stage) {
            Err(Error::storage(format!("injected {stage} failure")))
        } else {
            Ok(())
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn inject_tear(&mut self, stage: &str, page: u32, partial: &[u8]) -> Result<()> {
        if self.fail_at == Some(stage) {
            let (target, _) = self.access.writable_mut()?;
            let host = target.host_mut();
            host.seek(SeekFrom::Start(u64::from(page) * PAGE_U64))?;
            host.write_all(partial)?;
            return Err(Error::storage(format!("injected {stage} failure")));
        }
        Ok(())
    }

    /// The one place a page write's test instrumentation lives, the write
    /// side of [`barrier`](Self::barrier): every page-writing site — WAL
    /// data pages, catalog pages, the superblock — counts its write here
    /// (WAL writes among them), injects the page's tear where the site has
    /// one (`tear`, the stage name and the half page left behind), and
    /// raises the stage that refuses the write outright (`refuse`). A WAL
    /// data page's tear stage is numbered by write order
    /// (`wal_tear_<n>`); every other stage is used as given. The host-only
    /// half of the tear is gated once here, so no call site forks on
    /// `cfg(test)` or on the target.
    fn note_write(
        &mut self,
        wal: bool,
        page: u32,
        tear: Option<(&'static str, &[u8])>,
        refuse: Option<&'static str>,
    ) -> Result<()> {
        #[cfg(not(test))]
        let _ = (wal, page, tear, refuse);
        #[cfg(test)]
        {
            self.io_counts.writes += 1;
            if wal {
                self.io_counts.wal_writes += 1;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some((stage, partial)) = tear {
                let stage = if wal {
                    format!("{stage}_{}", self.io_counts.wal_writes)
                } else {
                    stage.to_string()
                };
                self.inject_tear(&stage, page, partial)?;
            }
            #[cfg(target_arch = "wasm32")]
            let _ = (page, tear);
            if let Some(stage) = refuse {
                self.fail(stage)?;
            }
        }
        Ok(())
    }

    fn data_page(&mut self, page: u32, data: &[u8; PAGE], wal: bool) -> Result<()> {
        self.note_write(
            wal,
            page,
            wal.then_some(("wal_tear", &data[..PAGE / 2])),
            None,
        )?;
        self.access.writable_mut()?.0.write_page(page, data)
    }

    fn barrier(&mut self, before: &'static str, after: &'static str) -> Result<()> {
        #[cfg(not(test))]
        let _ = (before, after);
        #[cfg(test)]
        {
            self.io_counts.barriers += 1;
            self.fail(before)?;
        }
        self.access.writable_mut()?.0.durability_barrier()?;
        #[cfg(test)]
        self.fail(after)?;
        Ok(())
    }

    fn contents_barrier(&mut self) -> Result<()> {
        self.barrier("contents_sync", "contents_sync_after")
    }

    fn publication_barrier(&mut self) -> Result<()> {
        self.barrier("super_sync", "super_sync_after")
    }
}

#[cfg(test)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct IoCounts {
    writes: usize,
    wal_writes: usize,
    barriers: usize,
    copies: usize,
}

struct Inner {
    bundle: Mutex<Bundle>,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, Bundle> {
        self.bundle.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct BundleVfs {
    inner: Arc<Inner>,
}

impl BundleVfs {
    fn lock(&self) -> std::sync::MutexGuard<'_, Bundle> {
        self.inner.lock()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn info(&self) -> Result<(u32, u64)> {
        let b = self.lock();
        Ok((b.superblock_version, b.access.len()?))
    }

    fn drop_where(&self, removal: Removal<'_>) -> Result<()> {
        let mut b = self.lock();
        b.writable()?;
        match &removal {
            Removal::Key(path) => {
                if b.inodes.contains_key(*path) {
                    drop_inode(&mut b, path)?;
                    persist(&mut b)?;
                }
                Ok(())
            }
            Removal::Keys(paths) => {
                let present: Vec<&String> = paths
                    .iter()
                    .filter(|path| b.inodes.contains_key(*path))
                    .collect();
                if present.is_empty() {
                    return Ok(());
                }
                for path in present {
                    drop_inode(&mut b, path)?;
                }
                persist(&mut b)
            }
            _ => {
                let names: Vec<_> = b
                    .inodes
                    .keys()
                    .filter(|k| removal.selects(k))
                    .cloned()
                    .collect();
                if names.is_empty() {
                    return Ok(());
                }
                for n in names {
                    drop_inode(&mut b, &n)?;
                }
                persist(&mut b)
            }
        }
    }

    fn rename_entry(&self, from: &str, to: &str) -> Result<()> {
        let mut b = self.lock();
        b.writable()?;
        let inode = b
            .inodes
            .remove(from)
            .ok_or_else(|| Error::io(format!("missing {from}")))?;
        if let Some(old) = b.inodes.remove(to) {
            for e in old.extents {
                free_pages(&mut b, e.page, e.count)?;
            }
        }
        b.inodes.insert(to.to_string(), inode);
        b.mark_dirty()?;
        persist(&mut b)?;
        Ok(())
    }
}

fn is_prefix(inodes: &BTreeMap<String, Inode>, path: &str) -> bool {
    is_virtual_prefix(inodes.keys().map(String::as_str), path)
}

impl Vfs for BundleVfs {
    fn durable(&self) -> bool {
        true
    }

    fn create_dir_all_for_atomic(&self, path: &str) -> Result<()> {
        self.create_dir_all(path)
    }

    fn create_dir_all(&self, _path: &str) -> Result<()> {
        Ok(())
    }

    fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        let b = self.lock();
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut names = Vec::new();
        for key in b.inodes.keys() {
            let rest = if prefix.is_empty() {
                key.as_str()
            } else if let Some(r) = key.strip_prefix(&prefix) {
                r
            } else {
                continue;
            };
            let name = rest.split('/').next().unwrap_or(rest);
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    fn exists(&self, path: &str) -> Result<bool> {
        let b = self.lock();
        Ok(b.inodes.contains_key(path) || is_prefix(&b.inodes, path))
    }

    fn metadata(&self, path: &str) -> Result<VfsMeta> {
        let b = self.lock();
        virtual_entry_meta(
            b.inodes.get(path).map(|inode| inode.len),
            b.inodes.keys().map(String::as_str),
            path,
        )
    }

    fn open(&self, path: &str, opts: VfsOpen) -> Result<Box<dyn VfsFile>> {
        let mut b = self.lock();
        if opts.create || opts.create_new || opts.truncate || opts.write || opts.append {
            b.writable()?;
        }
        if opts.create_new && (b.inodes.contains_key(path) || is_prefix(&b.inodes, path)) {
            return Err(Error::io(format!("already exists: {path}")));
        }
        ensure_inode(&mut b, path, opts.create || opts.create_new, opts.truncate)?;
        let pos = if opts.append {
            b.inodes.get(path).map(|i| i.len).unwrap_or(0)
        } else {
            0
        };
        Ok(Box::new(BundleFile {
            inner: Arc::clone(&self.inner),
            path: path.to_string(),
            pos,
            append: opts.append,
        }))
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.drop_where(Removal::Key(path))
    }

    fn remove_files(&self, paths: &[String]) -> Result<()> {
        self.drop_where(Removal::Keys(paths))
    }

    fn remove_dir_all(&self, path: &str) -> Result<()> {
        let removal = Removal::family(&removal_segments(path)?);
        self.drop_where(removal)
    }

    fn empty_namespace(&self) -> Result<()> {
        self.drop_where(Removal::All)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.rename_entry(from, to)
    }

    fn sync_dir(&self, _path: &str) -> Result<()> {
        Ok(())
    }
}

struct BundleFile {
    inner: Arc<Inner>,
    path: String,
    pos: u64,
    append: bool,
}

impl BundleFile {
    fn lock(&self) -> std::sync::MutexGuard<'_, Bundle> {
        self.inner.lock()
    }

    fn read_slice(&mut self, buf: &mut [u8]) -> Result<()> {
        let mut b = self.lock();
        let path = self.path.clone();
        let pos = self.pos;
        let next = read_bytes(&mut b, &path, pos, buf)?;
        drop(b);
        self.pos = next;
        Ok(())
    }

    fn seek_pos(&mut self, pos: SeekFrom) -> Result<u64> {
        let len = self.lock().inode_len(&self.path);
        let next = match pos {
            SeekFrom::Start(n) => n,
            SeekFrom::End(n) => len.saturating_add_signed(n),
            SeekFrom::Current(n) => self.pos.saturating_add_signed(n),
        };
        self.pos = next;
        Ok(self.pos)
    }

    fn file_len(&self) -> Result<u64> {
        Ok(self.lock().inode_len(&self.path))
    }
}

impl VfsFile for BundleFile {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        let mut b = self.lock();
        let path = self.path.clone();
        let append = self.append;
        let current_pos = self.pos;
        let next = b.run_writable_publication(|b| {
            let pos = if append {
                b.inode_len(&path)
            } else {
                current_pos
            };
            write_bytes(b, &path, pos, buf)
        })?;
        drop(b);
        self.pos = next;
        Ok(())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        self.read_slice(buf)
    }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.seek_pos(pos)
    }

    fn sync_all(&mut self) -> Result<()> {
        let mut b = self.lock();
        persist(&mut b)
    }

    fn set_len(&mut self, len: u64) -> Result<()> {
        let mut b = self.lock();
        b.writable()?;
        truncate_inode(&mut b, &self.path, len)?;
        drop(b);
        self.pos = self.pos.min(len);
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        self.file_len()
    }
}

#[cfg(test)]
mod tests;
