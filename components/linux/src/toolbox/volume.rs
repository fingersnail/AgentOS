//! Immutable file objects backed by the optional third virtio block device.
use super::*;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_block::BlockDevice;
use iface_domain::{PAGE_SIZE, ReadOnlyPage};
use iface_object::RegionPages;

pub(crate) use iface_environment::TOOL_VOLUME_FILE_KIND as KIND;
const REVISION: u64 = 1;
const SECTOR: usize = 512;
const MAX_INDEX: usize = 32 << 20;

#[derive(Clone)]
pub(crate) struct Volume(Arc<Medium>);

struct Medium {
    disk: Arc<dyn BlockDevice>,
    catalog: ServiceState<Option<Arc<Catalog>>>,
}

pub(super) struct Catalog {
    pub paths: BTreeMap<String, Region>,
    files: BTreeMap<u128, Arc<File>>,
}

pub(crate) struct File {
    disk: Arc<dyn BlockDevice>,
    offset: u64,
    pub len: usize,
    pages: ServiceState<BTreeMap<usize, Arc<ReadOnlyPage>>>,
    has_cached_pages: AtomicBool,
}

fn block_buffer(len: usize) -> Result<Vec<u8>, ObjectError> {
    let aligned = len.checked_next_multiple_of(SECTOR).ok_or(ObjectError::Exhausted)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(aligned).map_err(|_| ObjectError::OutOfMemory)?;
    bytes.resize(aligned, 0);
    Ok(bytes)
}

impl File {
    pub fn page(&self, index: usize) -> Result<Arc<ReadOnlyPage>, ObjectError> {
        let start = index
            .checked_mul(PAGE_SIZE)
            .filter(|&n| n < self.len)
            .ok_or(ObjectError::InvalidData)?;
        self.pages.with(|pages| {
            if let Some(page) = pages.get(&index) {
                return Ok(page.clone());
            }
            let mut data = [0u8; PAGE_SIZE];
            let sector = (self.offset + start as u64) / SECTOR as u64;
            self.disk
                .read_blocks(sector, &mut data)
                .map_err(|_| ObjectError::Storage)?;
            let page = RegionPages::sealed_from_bytes(&data[..(self.len - start).min(PAGE_SIZE)])?;
            if pages.is_empty() {
                self.has_cached_pages.store(true, Ordering::Release);
            }
            pages.insert(index, page.clone());
            Ok(page)
        })
    }

    pub fn read(&self, mut offset: usize, mut dst: &mut [u8]) -> Result<(), ObjectError> {
        if offset
            .checked_add(dst.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(ObjectError::InvalidData);
        }
        // A page-aligned pread of exactly one page should reuse the same
        // reclaimable page as mmap and smaller reads. Stream larger extents
        // directly to avoid keeping a second copy of bulk loads.
        if dst.len() > PAGE_SIZE || (dst.len() == PAGE_SIZE && !offset.is_multiple_of(PAGE_SIZE)) {
            return self.copy_extents(offset, dst);
        }
        while !dst.is_empty() {
            let at = offset % PAGE_SIZE;
            let n = dst.len().min(PAGE_SIZE - at);
            self.page(offset / PAGE_SIZE)?
                .read_range(at, &mut dst[..n])
                .map_err(|_| ObjectError::Storage)?;
            offset += n;
            dst = &mut dst[n..];
        }
        Ok(())
    }

    // Copy cold extents straight to the caller. An ELF load already owns the
    // entire destination buffer; installing a second set of pages pins it twice.
    fn copy_extents(&self, mut offset: usize, mut dst: &mut [u8]) -> Result<(), ObjectError> {
        while !dst.is_empty() {
            let index = offset / PAGE_SIZE;
            let next = self.pages.with(|pages| {
                pages.range(index..).next().map(|(&i, page)| (i, page.clone()))
            });
            let n = if let Some((i, page)) = &next && *i == index {
                let at = offset % PAGE_SIZE;
                let n = (PAGE_SIZE - at).min(dst.len());
                page.read_range(at, &mut dst[..n]).map_err(|_| ObjectError::Storage)?;
                n
            } else {
                let gap = next.map_or(dst.len(), |(i, _)| (i * PAGE_SIZE - offset).min(dst.len()));
                let at = offset % SECTOR;
                let sector = (self.offset + offset as u64) / SECTOR as u64;
                if at == 0 && gap >= SECTOR {
                    let n = gap - gap % SECTOR;
                    self.disk.read_blocks(sector, &mut dst[..n]).map_err(|_| ObjectError::Storage)?;
                    n
                } else {
                    let n = (SECTOR - at).min(gap);
                    let mut bytes = [0; SECTOR];
                    self.disk.read_blocks(sector, &mut bytes).map_err(|_| ObjectError::Storage)?;
                    dst[..n].copy_from_slice(&bytes[at..at + n]);
                    n
                }
            };
            offset += n;
            dst = &mut dst[n..];
        }
        Ok(())
    }

    fn record(&self, revision: ObjectVersion) -> Result<ObjectRecord, ObjectError> {
        let mut bytes = block_buffer(self.len)?;
        self.copy_extents(0, &mut bytes)?;
        bytes.truncate(self.len);
        Ok(ObjectRecord {
            revision,
            data: ObjectData {
                bytes,
                references: Vec::new(),
            },
        })
    }
}

impl Volume {
    pub(super) fn discard_unused_pages(&self) {
        // A pressure sweep must not mount the volume or read its directory.
        let Some(catalog) = self.0.catalog.with(|entry| entry.clone()) else { return };
        for file in catalog.files.values() {
            if file.has_cached_pages.load(Ordering::Acquire) {
                file.pages.with(|pages| {
                    pages.retain(|_, page| Arc::strong_count(page) > 1);
                    file.has_cached_pages.store(!pages.is_empty(), Ordering::Release);
                });
            }
        }
    }

    pub fn new(disk: Arc<dyn BlockDevice>) -> Self {
        Self(Arc::new(Medium {
            disk,
            catalog: ServiceState::new(None),
        }))
    }

    pub(super) fn catalog(&self) -> Result<Arc<Catalog>, ObjectError> {
        self.0.catalog.with(|entry| {
            if let Some(cat) = entry {
                return Ok(cat.clone());
            }
            let cat = Arc::new(Catalog::load(&self.0.disk)?);
            *entry = Some(cat.clone());
            Ok(cat)
        })
    }

    pub fn file(&self, id: &ObjectId) -> Result<Arc<File>, ObjectError> {
        if id.kind != KIND {
            return Err(ObjectError::NotFound);
        }
        self.catalog()?
            .files
            .get(&id.random)
            .cloned()
            .ok_or(ObjectError::NotFound)
    }

    pub fn revision(&self, id: &ObjectId) -> Result<VersionHandle, ObjectError> {
        self.retain_version(&ObjectVersion {
            id: id.clone(),
            version: REVISION,
        })
    }
}

impl Catalog {
    fn load(disk: &Arc<dyn BlockDevice>) -> Result<Self, ObjectError> {
        let invalid = ObjectError::InvalidData;
        if disk.block_size() != SECTOR {
            return Err(invalid);
        }
        let mut header = [0; SECTOR];
        disk.read_blocks(0, &mut header)
            .map_err(|_| ObjectError::Storage)?;
        let at = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let size = u64::from_le_bytes(header[16..24].try_into().unwrap());
        if &header[..8] != b"AGTOOLS1"
            || at < PAGE_SIZE as u64
            || !at.is_multiple_of(PAGE_SIZE as u64)
            || size == 0
            || size > MAX_INDEX as u64
            || (at / SECTOR as u64)
                .checked_add(size.div_ceil(SECTOR as u64))
                .is_none_or(|n| n > disk.block_count())
        {
            return Err(invalid);
        }
        let mut index = block_buffer(size as usize)?;
        disk.read_blocks(at / SECTOR as u64, &mut index)
            .map_err(|_| ObjectError::Storage)?;
        index.truncate(size as usize);
        if Sha256::digest(&index)[..] != header[24..56] {
            return Err(invalid);
        }
        let records: Vec<(String, u64, usize, String)> =
            serde_json::from_slice(&index).map_err(|_| ObjectError::InvalidData)?;
        let mut paths = BTreeMap::new();
        let mut files = BTreeMap::new();
        let mut previous_end = PAGE_SIZE as u64;
        for (path, offset, len, sha) in records {
            let end = offset
                .checked_add(len as u64)
                .ok_or(ObjectError::InvalidData)?;
            if !valid_path(&path)
                || !offset.is_multiple_of(PAGE_SIZE as u64)
                || offset < previous_end
                || end > at
                || sha.len() != 64
                || !sha.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(invalid);
            }
            previous_end = end;
            // The catalog digest binds all paths, extents and payload fingerprints.
            let mut hash = Sha256::new();
            hash.update(&header[24..56]);
            hash.update(path.as_bytes());
            let key = u128::from_le_bytes(hash.finalize()[..16].try_into().unwrap());
            let region = Region {
                object: ObjectId {
                    kind: KIND.into(),
                    random: key,
                },
                offset: 0,
                length: len as u64,
            };
            let file = Arc::new(File {
                disk: disk.clone(),
                offset,
                len,
                pages: ServiceState::new(BTreeMap::new()),
                has_cached_pages: AtomicBool::new(false),
            });
            if paths.insert(path, region).is_some() || files.insert(key, file).is_some() {
                return Err(invalid);
            }
        }
        if paths.keys().any(|p| {
            p.match_indices('/')
                .skip(1)
                .any(|(i, _)| paths.contains_key(&p[..i]))
        }) {
            return Err(invalid);
        }
        Ok(Self { paths, files })
    }
}

impl TypeProvider for Volume {
    fn kind(&self) -> &str {
        KIND
    }
    fn current_version(&self, id: &ObjectId) -> Result<u64, ObjectError> {
        self.file(id).map(|_| REVISION)
    }
    fn create(&self, _: &ObjectId, _: ObjectData) -> Result<u64, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn update(&self, _: &ObjectId, _: ObjectData) -> Result<u64, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn delete(&self, _: &ObjectId) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn read(&self, id: &ObjectId, version: Option<u64>) -> Result<ObjectRecord, ObjectError> {
        if version.is_some_and(|v| v != REVISION) {
            return Err(ObjectError::NotFound);
        }
        self.file(id)?.record(ObjectVersion {
            id: id.clone(),
            version: REVISION,
        })
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        if revision.version != REVISION {
            return Err(ObjectError::NotFound);
        }
        let file = self.file(&revision.id)?;
        let key = revision.clone();
        Ok(VersionHandle::new(revision.clone(), move || {
            file.record(key.clone())
        }))
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        Ok(self
            .catalog()?
            .paths
            .values()
            .map(|r| ObjectVersion {
                id: r.object.clone(),
                version: REVISION,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicUsize};
    use iface_block::BlockError;

    struct Disk {
        data: Vec<u8>,
        reads: AtomicUsize,
        fail_once: AtomicBool,
    }

    impl BlockDevice for Disk {
        fn block_size(&self) -> usize {
            SECTOR
        }
        fn block_count(&self) -> u64 {
            (self.data.len() / SECTOR) as u64
        }
        fn read_blocks(&self, first: u64, dst: &mut [u8]) -> Result<(), BlockError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if !dst.len().is_multiple_of(SECTOR) {
                return Err(BlockError::Bounds);
            }
            if self.fail_once.swap(false, Ordering::Relaxed) {
                return Err(BlockError::Io);
            }
            let offset = first as usize * SECTOR;
            dst.copy_from_slice(
                self.data
                    .get(offset..offset + dst.len())
                    .ok_or(BlockError::Bounds)?,
            );
            Ok(())
        }
        fn write_blocks(&self, _: u64, _: &[u8]) -> Result<(), BlockError> {
            Err(BlockError::ReadOnly)
        }
    }

    fn medium(path: &str) -> Disk {
        let mut data = vec![0xab; 4 * PAGE_SIZE];
        let index = format!(r#"[["{path}",4096,4097,"{}"]]"#, "0".repeat(64));
        data[..8].copy_from_slice(b"AGTOOLS1");
        data[8..16].copy_from_slice(&(3 * PAGE_SIZE as u64).to_le_bytes());
        data[16..24].copy_from_slice(&(index.len() as u64).to_le_bytes());
        data[24..56].copy_from_slice(&Sha256::digest(index.as_bytes()));
        data[3 * PAGE_SIZE..][..index.len()].copy_from_slice(index.as_bytes());
        Disk {
            data,
            reads: AtomicUsize::new(0),
            fail_once: AtomicBool::new(false),
        }
    }

    #[test]
    fn catalog_reads_only_metadata_and_retries_a_failed_page() {
        let disk = Arc::new(medium("/lib/data"));
        let volume = Volume::new(disk.clone());
        let catalog = volume.catalog().unwrap();
        let id = &catalog.paths["/lib/data"].object;
        let a = volume.file(id).unwrap();
        let b = volume.file(id).unwrap();
        assert_eq!(disk.reads.load(Ordering::Relaxed), 2);
        disk.fail_once.store(true, Ordering::Relaxed);
        assert!(matches!(a.page(1), Err(ObjectError::Storage)));
        let last = a.page(1).unwrap();
        assert_eq!(last.byte(0), 0xab);
        assert_eq!(last.byte(1), 0);
        assert!(Arc::ptr_eq(&last, &b.page(1).unwrap()));
        assert!(a.read(PAGE_SIZE + 1, &mut [0]).is_err());
        assert_eq!(disk.reads.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn whole_file_reads_reuse_mappings_without_pinning_a_second_file() {
        let disk = Arc::new(medium("/lib/data"));
        let volume = Volume::new(disk.clone());
        volume.discard_unused_pages();
        assert_eq!(disk.reads.load(Ordering::Relaxed), 0);
        let id = volume.catalog().unwrap().paths["/lib/data"].object.clone();
        let file = volume.file(&id).unwrap();
        disk.fail_once.store(true, Ordering::Relaxed);
        assert!(matches!(volume.read(&id, None), Err(ObjectError::Storage)));
        let before = disk.reads.load(Ordering::Relaxed);
        let record = volume.read(&id, None).unwrap();
        assert_eq!(record.data.bytes, vec![0xab; PAGE_SIZE + 1]);
        assert_eq!(disk.reads.load(Ordering::Relaxed) - before, 1);
        assert!(file.pages.with(|p| p.is_empty()));

        let last = file.page(1).unwrap();
        let handle = volume.retain_version(&record.revision).unwrap();
        let before = disk.reads.load(Ordering::Relaxed);
        assert_eq!(handle.read().unwrap().data.bytes, record.data.bytes);
        assert_eq!(disk.reads.load(Ordering::Relaxed) - before, 1);
        assert!(Arc::ptr_eq(&last, &file.page(1).unwrap()));
        assert_eq!(file.pages.with(|p| p.len()), 1);

        let unused = Arc::downgrade(&file.page(0).unwrap());
        let reads = disk.reads.load(Ordering::Relaxed);
        volume.discard_unused_pages();
        assert!(unused.upgrade().is_none());
        assert!(Arc::ptr_eq(&last, &file.page(1).unwrap()));
        assert_eq!(disk.reads.load(Ordering::Relaxed), reads);
        assert_eq!(file.page(0).unwrap().byte(17), 0xab);
        assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 1);

        assert!(matches!(block_buffer(usize::MAX), Err(ObjectError::Exhausted)));
        assert!(block_buffer(0).unwrap().is_empty());
    }

    #[test]
    fn aligned_page_reads_share_one_disk_fetch_and_can_be_reclaimed() {
        let disk = Arc::new(medium("/lib/data"));
        let volume = Volume::new(disk.clone());
        let file = volume.file(&volume.catalog().unwrap().paths["/lib/data"].object).unwrap();
        let mut dst = vec![0; PAGE_SIZE];
        let before = disk.reads.load(Ordering::Relaxed);
        for _ in 0..128 {
            file.read(0, &mut dst).unwrap();
            assert!(dst.iter().all(|&byte| byte == 0xab));
        }
        assert_eq!(disk.reads.load(Ordering::Relaxed) - before, 1);
        volume.discard_unused_pages();
        file.read(0, &mut dst).unwrap();
        assert_eq!(disk.reads.load(Ordering::Relaxed) - before, 2);
    }

    #[test]
    fn bulk_range_reads_reuse_pins_and_leave_cold_tool_pages_on_disk() {
        let mut medium = medium("/lib/data");
        let region = &mut medium.data[PAGE_SIZE..2 * PAGE_SIZE + 1];
        for (i, byte) in region.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let expected = region[1..].to_vec();
        let disk = Arc::new(medium);
        let volume = Volume::new(disk.clone());
        let file = volume.file(&volume.catalog().unwrap().paths["/lib/data"].object).unwrap();
        let mut dst = vec![0; PAGE_SIZE];
        disk.fail_once.store(true, Ordering::Relaxed);
        assert!(matches!(file.read(1, &mut dst), Err(ObjectError::Storage)));
        file.read(1, &mut dst).unwrap();
        assert_eq!(dst, expected);
        assert!(file.pages.with(|pages| pages.is_empty()));
        let last = file.page(1).unwrap();
        file.read(1, &mut dst).unwrap();
        assert_eq!(dst, expected);
        assert!(Arc::ptr_eq(&last, &file.page(1).unwrap()));
        assert_eq!(file.pages.with(|pages| pages.len()), 1);
        assert!(matches!(file.read(2, &mut dst), Err(ObjectError::InvalidData)));
    }

    #[test]
    fn rejects_a_damaged_index_or_noncanonical_path() {
        let mut disk = medium("/lib/data");
        disk.data[24] ^= 1;
        assert!(matches!(
            Volume::new(Arc::new(disk)).catalog(),
            Err(ObjectError::InvalidData)
        ));
        let invalid = Volume::new(Arc::new(medium("/lib/../data")));
        assert!(matches!(invalid.catalog(), Err(ObjectError::InvalidData)));
    }
}
