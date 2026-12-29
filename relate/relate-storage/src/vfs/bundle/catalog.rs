//! On-disk v1 catalog/superblock selection, ownership and orphan recovery.
use super::*;

#[cfg(not(target_arch = "wasm32"))]
use super::io::WritableHostFile;

/// Initialize a fresh bundle over `access`: two superblock pages, no
/// catalog. Target-neutral — the writable host constructors and the
/// in-memory export destination (ADR-0935) both start here, and the
/// access's own write dispatch refuses a read-only backing.
pub(super) fn init_empty(mut access: BundleAccess) -> Result<Bundle> {
    access.writable_mut()?.0.set_len(PAGE_U64 * 2)?;
    let mut b = Bundle {
        generation: 1,
        ..Bundle::blank(access)
    };
    write_superblock(&mut b)?;
    b.contents_barrier()?;
    Ok(b)
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn load_existing(file: WritableHostFile) -> Result<Bundle> {
    let (mut bundle, _, host_len) = load_peek(BundleAccess::writable(file))?;
    let committed_len = u64::from(bundle.next_page) * PAGE_U64;
    if host_len != committed_len {
        bundle.access.writable_mut()?.0.set_len(committed_len)?;
    }
    Ok(bundle)
}

pub(super) fn load_peek(mut access: BundleAccess) -> Result<(Bundle, u32, u64)> {
    let host_len = access.len()?;
    let host_pages = host_len / PAGE_U64;
    if host_pages < 2 {
        let short = usize::try_from(host_len).expect("host length under two pages");
        let probe = short.min(MAGIC.len());
        let mut magic = [0; MAGIC.len()];
        access.read_exact_at(0, &mut magic[..probe])?;
        if probe < MAGIC.len() || magic[..probe] != MAGIC[..probe] {
            return Err(Error::storage(
                "not a Relate .rl bundle (missing magic MDBCLB01)",
            ));
        }
        return Err(Error::storage("truncated .rl superblock pages"));
    }
    let a = read_super(&mut access, SUPER_A)?;
    let sb = read_super(&mut access, SUPER_B)?;
    let chosen = match (a, sb) {
        (Some(a), Some(b)) => {
            if a.generation >= b.generation {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => {
            return Err(Error::storage(
                "not a Relate .rl bundle (missing magic MDBCLB01)",
            ));
        }
    };
    if chosen.file_pages < 2 || u64::from(chosen.file_pages) > host_pages {
        return Err(Error::storage(".rl file_pages outside physical file"));
    }
    let catalog = match (chosen.catalog_root, chosen.catalog_len) {
        (0, 0) => None,
        (root, len) => {
            let loc = CatalogLocation::new(root, len)?;
            let count = pages_for(u64::from(loc.len()))?;
            checked_range(loc.root(), count, chosen.file_pages)?;
            Some(loc)
        }
    };
    let mut bundle = Bundle {
        superblock_version: chosen.version,
        generation: chosen.generation,
        catalog,
        ..Bundle::blank(access)
    };
    if let Some(loc) = catalog {
        load_catalog(&mut bundle, loc, chosen.file_pages)?;
    }
    validate_ownership(&bundle, chosen.file_pages)?;
    apply_wal_tail(
        &mut bundle,
        chosen.wal_inode,
        chosen.wal_len,
        chosen.file_pages,
    )?;
    validate_ownership(&bundle, chosen.file_pages)?;
    reclaim_orphans(&mut bundle, chosen.file_pages)?;
    super::merge_adjacent_freelist(&mut bundle.freelist);
    #[cfg(not(target_arch = "wasm32"))]
    bundle.select_current();
    Ok((bundle, chosen.version, host_len))
}

pub(super) struct Super {
    generation: u64,
    version: u32,
    catalog_root: u32,
    catalog_len: u32,
    file_pages: u32,
    wal_inode: u32,
    wal_len: u64,
}

pub(super) fn read_super(access: &mut BundleAccess, page: u32) -> Result<Option<Super>> {
    let buf = access.read_page(page)?;
    let magic: [u8; 8] = buf[OFF_MAGIC..OFF_MAGIC + 8].try_into().unwrap();
    if &magic != MAGIC {
        return Ok(None);
    }
    let checksum = u32::from_le_bytes(buf[OFF_CHECKSUM..OFF_CHECKSUM + 4].try_into().unwrap());
    if crc32fast::hash(&buf[..OFF_CHECKSUM]) != checksum {
        return Ok(None);
    }
    let version = u32::from_le_bytes(buf[OFF_VERSION..OFF_VERSION + 4].try_into().unwrap());
    // The registry classifies magic and VERSION as one READABLE pair
    // (ADR-0127 Decision 2); a checksum-valid superblock of this container
    // magic with an unknown VERSION was written by a newer Relate.
    if matches!(
        crate::version::bundle::classify(&magic, version),
        crate::version::Classification::Unreadable(_)
    ) {
        return Err(Error::storage(format!(
            "unsupported .rl bundle version {version}"
        )));
    }
    let page_size = u32::from_le_bytes(buf[OFF_PAGE_SIZE..OFF_PAGE_SIZE + 4].try_into().unwrap());
    if page_size != PAGE as u32 {
        return Err(Error::storage(format!(
            "unsupported .rl page size {page_size}"
        )));
    }
    Ok(Some(Super {
        generation: u64::from_le_bytes(buf[OFF_GENERATION..OFF_GENERATION + 8].try_into().unwrap()),
        version,
        catalog_root: u32::from_le_bytes(
            buf[OFF_CATALOG_ROOT..OFF_CATALOG_ROOT + 4]
                .try_into()
                .unwrap(),
        ),
        catalog_len: u32::from_le_bytes(
            buf[OFF_CATALOG_LEN..OFF_CATALOG_LEN + 4]
                .try_into()
                .unwrap(),
        ),
        file_pages: u32::from_le_bytes(buf[OFF_FILE_PAGES..OFF_FILE_PAGES + 4].try_into().unwrap()),
        wal_inode: u32::from_le_bytes(buf[OFF_WAL_INODE..OFF_WAL_INODE + 4].try_into().unwrap()),
        wal_len: u64::from_le_bytes(buf[OFF_WAL_LEN..OFF_WAL_LEN + 8].try_into().unwrap()),
    }))
}

pub(super) fn write_superblock(b: &mut Bundle) -> Result<()> {
    let mut buf = [0u8; PAGE];
    buf[OFF_MAGIC..OFF_MAGIC + 8].copy_from_slice(MAGIC);
    buf[OFF_VERSION..OFF_VERSION + 4].copy_from_slice(&VERSION.to_le_bytes());
    buf[OFF_PAGE_SIZE..OFF_PAGE_SIZE + 4].copy_from_slice(&(PAGE as u32).to_le_bytes());
    buf[OFF_GENERATION..OFF_GENERATION + 8].copy_from_slice(&b.generation.to_le_bytes());
    let (catalog_root, catalog_len) = b.catalog.map_or((0, 0), |loc| (loc.root(), loc.len()));
    buf[OFF_CATALOG_ROOT..OFF_CATALOG_ROOT + 4].copy_from_slice(&catalog_root.to_le_bytes());
    buf[OFF_CATALOG_LEN..OFF_CATALOG_LEN + 4].copy_from_slice(&catalog_len.to_le_bytes());
    buf[OFF_FILE_PAGES..OFF_FILE_PAGES + 4].copy_from_slice(&b.next_page.to_le_bytes());
    let (wal_inode, wal_len) = wal_tail_hint(b);
    buf[OFF_WAL_INODE..OFF_WAL_INODE + 4].copy_from_slice(&wal_inode.to_le_bytes());
    buf[OFF_WAL_LEN..OFF_WAL_LEN + 8].copy_from_slice(&wal_len.to_le_bytes());
    let sum = crc32fast::hash(&buf[..OFF_CHECKSUM]);
    buf[OFF_CHECKSUM..OFF_CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
    let page = if b.generation % 2 == 1 {
        SUPER_A
    } else {
        SUPER_B
    };
    b.note_write(
        false,
        page,
        Some(("super_tear", &buf[..OFF_CHECKSUM])),
        None,
    )?;
    b.access.writable_mut()?.0.write_page(page, &buf)
}

fn encode_catalog_inodes(b: &Bundle) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(
        &u32::try_from(b.inodes.len())
            .map_err(|_| Error::storage(".rl catalog entry count overflow"))?
            .to_le_bytes(),
    );
    for (name, inode) in &b.inodes {
        let nb = name.as_bytes();
        out.extend_from_slice(
            &u32::try_from(nb.len())
                .map_err(|_| Error::storage(".rl catalog name too long"))?
                .to_le_bytes(),
        );
        out.extend_from_slice(nb);
        out.extend_from_slice(&inode.id.to_le_bytes());
        out.extend_from_slice(&inode.len.to_le_bytes());
        out.extend_from_slice(
            &u32::try_from(inode.extents.len())
                .map_err(|_| Error::storage(".rl extent count overflow"))?
                .to_le_bytes(),
        );
        for e in &inode.extents {
            out.extend_from_slice(&e.page.to_le_bytes());
            out.extend_from_slice(&e.count.to_le_bytes());
        }
        if out.len() > MAX_CATALOG_LEN {
            return Err(Error::storage(".rl catalog exceeds 16 MiB"));
        }
    }
    Ok(out)
}

fn append_catalog_tail(out: &mut Vec<u8>, b: &Bundle) -> Result<()> {
    out.extend_from_slice(
        &u32::try_from(b.freelist.len())
            .map_err(|_| Error::storage(".rl freelist count overflow"))?
            .to_le_bytes(),
    );
    for e in &b.freelist {
        out.extend_from_slice(&e.page.to_le_bytes());
        out.extend_from_slice(&e.count.to_le_bytes());
    }
    out.extend_from_slice(&b.next_inode.to_le_bytes());
    out.extend_from_slice(&b.next_page.to_le_bytes());
    if out.len() > MAX_CATALOG_LEN {
        return Err(Error::storage(".rl catalog exceeds 16 MiB"));
    }
    Ok(())
}

fn commit_catalog(b: &mut Bundle) -> Result<Vec<Extent>> {
    let mut bytes = encode_catalog_inodes(b)?;
    let tail_max = b
        .freelist
        .len()
        .checked_mul(8)
        .and_then(|n| n.checked_add(12))
        .and_then(|n| bytes.len().checked_add(n))
        .ok_or_else(|| Error::storage(".rl catalog length overflow"))?;
    if tail_max > MAX_CATALOG_LEN {
        return Err(Error::storage(".rl catalog exceeds 16 MiB"));
    }
    let npages = pages_for(tail_max as u64)?.max(1);
    let mut reclaim = Vec::new();
    if let Some(old) = b.catalog.map(CatalogLocation::extent) {
        reclaim.push(old);
    }
    let root = alloc_pages(b, npages)?;
    append_catalog_tail(&mut bytes, b)?;
    let used_pages = pages_for(bytes.len() as u64)?.max(1);
    let catalog_len =
        u32::try_from(bytes.len()).map_err(|_| Error::storage(".rl catalog length overflow"))?;
    bytes.resize(used_pages as usize * PAGE, 0);
    for i in 0..used_pages {
        let s = i as usize * PAGE;
        let page = root
            .checked_add(i)
            .ok_or_else(|| Error::storage(".rl catalog page overflow"))?;
        let data: &[u8; PAGE] = bytes[s..s + PAGE].try_into().expect("padded catalog page");
        b.note_write(
            false,
            page,
            Some(("catalog_tear", &data[..PAGE / 2])),
            Some("catalog_write"),
        )?;
        b.access.writable_mut()?.0.write_page(page, data)?;
    }
    if used_pages < npages {
        reclaim.push(Extent {
            page: root + used_pages,
            count: npages - used_pages,
        });
    }
    b.catalog = Some(CatalogLocation::new(root, catalog_len)?);
    b.access.writable_mut()?.1.dirty = DirtyState::Clean;
    Ok(reclaim)
}

pub(super) fn persist(b: &mut Bundle) -> Result<()> {
    b.run_writable_publication(|b| {
        let next_generation = b
            .generation
            .checked_add(1)
            .ok_or_else(|| Error::storage(".rl generation overflow"))?;
        let dirty = b.access.writable_mut()?.1.dirty == DirtyState::Dirty;
        let reclaim = if dirty {
            let pages = commit_catalog(b)?;
            b.contents_barrier()?;
            pages
        } else {
            Vec::new()
        };
        b.generation = next_generation;
        #[cfg(test)]
        b.fail("super_write")?;
        write_superblock(b)?;
        b.publication_barrier()?;

        b.select_current();
        let retired = std::mem::take(&mut b.access.writable_mut()?.1.retired);
        b.freelist.extend(retired);
        b.freelist.extend(reclaim);
        merge_adjacent_freelist(&mut b.freelist);
        Ok(())
    })
}

pub(super) fn wal_tail_hint(b: &Bundle) -> (u32, u64) {
    let mut best: Option<&Inode> = None;
    for (name, inode) in &b.inodes {
        if is_wal_path(name) && best.is_none_or(|i| inode.id >= i.id) {
            best = Some(inode);
        }
    }
    match best {
        Some(inode) => (inode.id, inode.len),
        None => (0, 0),
    }
}

pub(super) fn apply_wal_tail(
    b: &mut Bundle,
    wal_inode: u32,
    wal_len: u64,
    file_pages: u32,
) -> Result<()> {
    if file_pages < b.next_page {
        return Err(Error::storage(".rl catalog next_page exceeds file_pages"));
    }
    if wal_inode == 0 {
        if wal_len != 0 {
            return Err(Error::storage(".rl WAL length without inode"));
        }
        b.next_page = file_pages;
        return Ok(());
    }
    let path = b
        .inodes
        .iter()
        .find(|(_, inode)| inode.id == wal_inode)
        .map(|(name, _)| name.clone())
        .ok_or_else(|| Error::storage(".rl WAL inode missing"))?;
    if !is_wal_path(&path) {
        return Err(Error::storage(".rl WAL hint refers to non-WAL inode"));
    }
    let inode = b.inodes.get(&path).unwrap();
    let extra = file_pages - b.next_page;
    let cap = inode_capacity(inode)?
        .checked_add(u64::from(extra) * PAGE_U64)
        .ok_or_else(|| Error::storage(".rl WAL capacity overflow"))?;
    if wal_len < inode.len || wal_len > cap {
        return Err(Error::storage(".rl WAL length outside mapped pages"));
    }
    if extra > 0 {
        if let Some(inode) = b.inodes.get_mut(&path) {
            append_extent(&mut inode.extents, b.next_page, extra)?;
        }
        b.next_page = file_pages;
    }
    if let Some(inode) = b.inodes.get_mut(&path) {
        inode.len = wal_len;
    }
    Ok(())
}

pub(super) fn owned_ranges(b: &Bundle, file_pages: u32) -> Result<Vec<(u32, u32)>> {
    let mut ranges = vec![(0, 2)];
    if let Some(loc) = b.catalog {
        ranges.push(checked_range(
            loc.root(),
            pages_for(u64::from(loc.len()))?,
            file_pages,
        )?);
    }
    for inode in b.inodes.values() {
        let mut capacity = 0u64;
        for e in &inode.extents {
            ranges.push(checked_range(e.page, e.count, file_pages)?);
            capacity = capacity
                .checked_add(u64::from(e.count) * PAGE_U64)
                .ok_or_else(|| Error::storage(".rl inode capacity overflow"))?;
        }
        if inode.len > capacity {
            return Err(Error::storage(".rl inode length exceeds mapped extents"));
        }
    }
    for e in &b.freelist {
        ranges.push(checked_range(e.page, e.count, file_pages)?);
    }
    ranges.sort_unstable();
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(Error::storage(
                "overlapping .rl catalog, inode or freelist pages",
            ));
        }
    }
    Ok(ranges)
}

pub(super) fn validate_ownership(b: &Bundle, file_pages: u32) -> Result<()> {
    if b.next_page > file_pages {
        return Err(Error::storage(".rl next_page exceeds file_pages"));
    }
    owned_ranges(b, file_pages)?;
    Ok(())
}

pub(super) fn reclaim_orphans(b: &mut Bundle, file_pages: u32) -> Result<()> {
    let ranges = owned_ranges(b, file_pages)?;
    let mut end = 2;
    for (start, next) in ranges.into_iter().skip(1) {
        if start > end {
            b.freelist.push(Extent {
                page: end,
                count: start - end,
            });
        }
        end = next;
    }
    if end < file_pages {
        b.freelist.push(Extent {
            page: end,
            count: file_pages - end,
        });
    }
    b.next_page = file_pages;
    Ok(())
}

pub(super) fn checked_range(page: u32, count: u32, limit: u32) -> Result<(u32, u32)> {
    let end = page
        .checked_add(count)
        .ok_or_else(|| Error::storage(".rl page range overflow"))?;
    if page < 2 || count == 0 || end > limit {
        return Err(Error::storage(".rl page range outside file_pages"));
    }
    Ok((page, end))
}

pub(super) fn pages_for(len: u64) -> Result<u32> {
    u32::try_from(len / PAGE_U64 + u64::from(!len.is_multiple_of(PAGE_U64)))
        .map_err(|_| Error::storage(".rl page count overflow"))
}

pub(super) fn take_u32(i: &mut usize, bytes: &[u8]) -> Result<u32> {
    let v = u32::from_le_bytes(
        bytes
            .get(
                *i..(*i)
                    .checked_add(4)
                    .ok_or_else(|| Error::storage(".rl catalog offset overflow"))?,
            )
            .ok_or_else(|| Error::storage("truncated .rl catalog"))?
            .try_into()
            .unwrap(),
    );
    *i += 4;
    Ok(v)
}

pub(super) fn take_u64(i: &mut usize, bytes: &[u8]) -> Result<u64> {
    let v = u64::from_le_bytes(
        bytes
            .get(
                *i..(*i)
                    .checked_add(8)
                    .ok_or_else(|| Error::storage(".rl catalog offset overflow"))?,
            )
            .ok_or_else(|| Error::storage("truncated .rl catalog"))?
            .try_into()
            .unwrap(),
    );
    *i += 8;
    Ok(v)
}

pub(super) fn load_catalog(b: &mut Bundle, loc: CatalogLocation, file_pages: u32) -> Result<()> {
    let root = loc.root();
    let len = loc.len();
    let mut bytes = vec![0u8; len as usize];
    read_extent_bytes(&mut b.access, root, pages_for(u64::from(len))?, &mut bytes)?;
    let mut i = 0usize;
    let n = take_u32(&mut i, &bytes)?;
    // Each inode needs at least a name length, id, logical length and extent count.
    if u64::from(n) > (bytes.len() - i) as u64 / 20 {
        return Err(Error::storage(
            ".rl catalog inode count exceeds catalog bytes",
        ));
    }
    let mut seen_ids = std::collections::BTreeSet::new();
    for _ in 0..n {
        let nlen = take_u32(&mut i, &bytes)? as usize;
        let name = String::from_utf8(
            bytes
                .get(
                    i..i.checked_add(nlen)
                        .ok_or_else(|| Error::storage(".rl catalog offset overflow"))?,
                )
                .ok_or_else(|| Error::storage("truncated .rl catalog"))?
                .to_vec(),
        )
        .map_err(|e| Error::storage(e.to_string()))?;
        i += nlen;
        let id = take_u32(&mut i, &bytes)?;
        let ilen = take_u64(&mut i, &bytes)?;
        let ne = take_u32(&mut i, &bytes)?;
        if name.is_empty()
            || id == 0
            || id == u32::MAX
            || b.inodes.contains_key(&name)
            || !seen_ids.insert(id)
        {
            return Err(Error::storage("duplicate or invalid .rl inode name/id"));
        }
        if u64::from(ne) > (bytes.len() - i) as u64 / 8 {
            return Err(Error::storage(".rl extent count exceeds catalog bytes"));
        }
        let mut extents = Vec::with_capacity(ne as usize);
        for _ in 0..ne {
            let page = take_u32(&mut i, &bytes)?;
            let count = take_u32(&mut i, &bytes)?;
            checked_range(page, count, file_pages)?;
            extents.push(Extent { page, count });
        }
        b.inodes.insert(
            name,
            Inode {
                id,
                len: ilen,
                extents,
            },
        );
        b.next_inode = b.next_inode.max(id + 1);
    }
    let nf = take_u32(&mut i, &bytes)?;
    if u64::from(nf) > (bytes.len() - i) as u64 / 8 {
        return Err(Error::storage(".rl freelist count exceeds catalog bytes"));
    }
    for _ in 0..nf {
        let page = take_u32(&mut i, &bytes)?;
        let count = take_u32(&mut i, &bytes)?;
        checked_range(page, count, file_pages)?;
        b.freelist.push(Extent { page, count });
    }
    let next_inode = take_u32(&mut i, &bytes)?;
    let next_page = take_u32(&mut i, &bytes)?;
    if i != bytes.len() || next_inode < b.next_inode || next_page < 2 || next_page > file_pages {
        return Err(Error::storage(
            "invalid .rl catalog counters or trailing bytes",
        ));
    }
    if b.inodes
        .values()
        .flat_map(|inode| &inode.extents)
        .chain(&b.freelist)
        .any(|e| e.page + e.count > next_page)
    {
        return Err(Error::storage(
            ".rl catalog next_page precedes mapped pages",
        ));
    }
    b.next_inode = next_inode;
    // Catalog allocation itself follows serialization of next_page in the writer.
    b.next_page = next_page.max(
        root.checked_add(pages_for(u64::from(len))?)
            .ok_or_else(|| Error::storage(".rl catalog range overflow"))?,
    );
    Ok(())
}

pub(super) fn read_extent_bytes(
    access: &mut BundleAccess,
    root: u32,
    npages: u32,
    out: &mut [u8],
) -> Result<()> {
    if npages != pages_for(out.len() as u64)? || out.len() > MAX_CATALOG_LEN {
        return Err(Error::storage("invalid .rl catalog extent length"));
    }
    let mut done = 0usize;
    for i in 0..npages {
        let page = access.read_page(
            root.checked_add(i)
                .ok_or_else(|| Error::storage(".rl catalog page overflow"))?,
        )?;
        let n = PAGE.min(out.len() - done);
        out[done..done + n].copy_from_slice(&page[..n]);
        done += n;
        if done == out.len() {
            break;
        }
    }
    if done < out.len() {
        return Err(Error::storage("truncated .rl catalog"));
    }
    Ok(())
}
