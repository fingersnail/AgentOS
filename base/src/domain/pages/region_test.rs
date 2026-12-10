use super::*;
use crate::sync::ThreadLock;
use alloc::{boxed::Box, vec};
use iface_object::{
    ChangeSink, ObjectChange, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectVersion,
    Objects, TypeProvider, Version,
};
use iface_platform::{Entropy, Locked, PlatformError};

// Test provider for a single live region. The manager mediates all object
// operations; the provider owns the same pages it lends to both address spaces.
struct Region {
    pages: [Arc<RegionPage>; 2],
    current: ThreadLock<Option<ObjectVersion>>,
}

impl TypeProvider for Region {
    fn kind(&self) -> &str {
        "test-region"
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.update(id, data)
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        if data.bytes.len() != self.pages.len() * PAGE || !data.references.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        self.current.with(|current| {
            if current.as_ref().is_some_and(|r| &r.id != id) {
                return Err(ObjectError::NotFound);
            }
            let version = current.as_ref().map_or(1, |r| r.version + 1);
            for (cell, value) in self.pages.iter().flat_map(|p| &p.0).zip(data.bytes) {
                cell.store(value, Ordering::Relaxed);
            }
            *current = Some(ObjectVersion {
                id: id.clone(),
                version,
            });
            Ok(version)
        })
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.current.with(|current| {
            let revision = current
                .as_ref()
                .filter(|r| &r.id == id && version.is_none_or(|v| v == r.version))
                .ok_or(ObjectError::NotFound)?
                .clone();
            let bytes = self
                .pages
                .iter()
                .flat_map(|p| &p.0)
                .map(|c| c.load(Ordering::Relaxed))
                .collect();
            Ok(ObjectRecord {
                revision,
                data: ObjectData {
                    bytes,
                    references: vec![],
                },
            })
        })
    }
    fn delete(&self, _: &ObjectId) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        Ok(self.current.with(|r| r.iter().cloned().collect()))
    }
}

struct Fixture;
impl Entropy for Fixture {
    fn fill(&self, dst: &mut [u8]) -> Result<(), PlatformError> {
        dst.fill(1);
        Ok(())
    }
}
impl ChangeSink for Fixture {
    fn changed(&self, _: ObjectChange) {}
}

#[test]
fn cow_reuses_only_an_exclusively_owned_frame() {
    let va = PAGE as u64;
    let source = crate::domain::zeroed_page();
    let address = source.as_ptr().addr();
    let mut map = Map::new().unwrap();
    map.map_region(
        va,
        PAGE,
        Protection::ReadWrite,
        RegionMode::CopyOnWrite,
        &[source],
    )
    .unwrap();
    assert!(map.cow_fault(va).unwrap().is_some());
    let frozen = map.take_written(va, PAGE).unwrap();
    assert_eq!(frozen[0].page.as_ptr().addr(), address);
    let observer = Arc::downgrade(&frozen[0].page);
    drop(frozen);
    assert!(map.cow_fault(va).unwrap().is_some());
    assert!(observer.upgrade().is_none());
    assert_ne!(
        map.take_written(va, PAGE).unwrap()[0].page.as_ptr().addr(),
        address
    );
}

#[test]
fn exhausted_private_copy_leaves_the_mapping_and_sibling_usable() {
    let va = PAGE as u64;
    let source = crate::domain::zeroed_page();
    crate::domain::write_region(&source, 0, b"A").unwrap();
    let mut first = Map::new().unwrap();
    let mut sibling = Map::new().unwrap();
    for map in [&mut first, &mut sibling] {
        map.map_region(va, PAGE, Protection::ReadWrite, RegionMode::CopyOnWrite, core::slice::from_ref(&source)).unwrap();
    }
    assert!(matches!(first.cow_fault_with(va, |_| Err(Error::Exhausted)), Err(Error::Exhausted)));
    assert!(first.take_written(va, PAGE).unwrap().is_empty());
    sibling.write(va, b"B").unwrap();
    let mut byte = [0];
    first.read(va, &mut byte).unwrap();
    assert_eq!(&byte, b"A");
    first.write(va, b"C").unwrap();
    sibling.read(va, &mut byte).unwrap();
    assert_eq!(&byte, b"B");
}

#[test]
fn frozen_file_mapping_preserves_committed_bytes_through_private_writes() {
    let va = PAGE as u64;
    let working = crate::domain::zeroed_page();
    crate::domain::write_region(&working, 0, b"abc").unwrap();
    let frozen = iface_domain::ReadOnlyPage::seal(working).ok().unwrap();
    let input = core::slice::from_ref(&frozen);
    let mut shared = Map::new().unwrap();
    assert_eq!(
        shared.map_frozen_region(va, PAGE, Protection::ReadWrite, RegionMode::Shared, input),
        Err(Error::Permission)
    );
    shared
        .map_frozen_region(va, PAGE, Protection::Read, RegionMode::Shared, input)
        .unwrap();
    assert_eq!(
        shared.protect(va, PAGE, Protection::ReadWrite),
        Err(Error::Permission)
    );
    let mut private = Map::new().unwrap();
    private
        .map_frozen_region(
            va,
            PAGE,
            Protection::ReadWrite,
            RegionMode::CopyOnWrite,
            input,
        )
        .unwrap();
    private.write(va, b"xyz").unwrap();
    let mut buf = [0; 3];
    private.read(va, &mut buf).unwrap();
    assert_eq!(&buf, b"xyz");
    shared.read(va, &mut buf).unwrap();
    assert_eq!(&buf, b"abc");
    assert_eq!(frozen.byte(0), b'a');
}

#[test]
fn cow_preserves_source_bytes_and_the_unwritten_tail() {
    let va = PAGE as u64;
    let source = crate::domain::zeroed_page();
    let mut original = [0; PAGE];
    for (n, byte) in original[..PAGE / 2].iter_mut().enumerate() {
        *byte = (n % 251 + 1) as u8;
    }
    crate::domain::write_region(&source, 0, &original[..PAGE / 2]).unwrap();
    let mut map = Map::new().unwrap();
    map.map_region(
        va,
        PAGE,
        Protection::ReadWrite,
        RegionMode::CopyOnWrite,
        core::slice::from_ref(&source),
    )
    .unwrap();
    map.write(va + PAGE as u64 - 1, &[0xa5]).unwrap();

    let mut observed = [0; PAGE];
    crate::domain::read_region(&source, 0, &mut observed).unwrap();
    assert_eq!(observed, original);
    original[PAGE - 1] = 0xa5;
    let written = map.take_written(va, PAGE).unwrap();
    assert_eq!(written.len(), 1);
    crate::domain::read_region(&written[0].page, 0, &mut observed).unwrap();
    assert_eq!(observed, original);
}

#[test]
fn existing_object_two_spaces_partial_unmap_and_pin_lifetime() {
    let pages = [crate::domain::zeroed_page(), crate::domain::zeroed_page()];
    let objects = objects::Manager::new(Arc::new(Fixture), Arc::new(Fixture), ThreadLock::new);
    objects
        .register(Box::new(Region {
            pages: pages.clone(),
            current: ThreadLock::new(None),
        }))
        .unwrap();
    let id = objects
        .create(
            "test-region",
            ObjectData {
                bytes: vec![7; 2 * PAGE],
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let va = PAGE as u64;
    let mut a = Map::new().unwrap();
    let mut b = Map::new().unwrap();
    let pins = Arc::strong_count(&pages[0]);
    {
        let mut private = Map::new().unwrap();
        private
            .map_region(
                va,
                2 * PAGE,
                Protection::ReadWrite,
                RegionMode::CopyOnWrite,
                &pages,
            )
            .unwrap();
        assert_eq!(
            private.leaves[&va].frame.physical_address(),
            pages[0].as_ptr().addr()
        );
        assert!(private.take_written(va, 2 * PAGE).unwrap().is_empty());
        let last = va + PAGE as u64;
        private.write(last, &[7]).unwrap(); // A same-value store also dirties a page.
        private.write(last + 1, &[9]).unwrap();
        assert_eq!(objects.read(&id, None).unwrap().data.bytes[PAGE + 1], 7);
        private.runners.store(1, Ordering::Relaxed);
        assert!(matches!(
            private.take_written(va, 2 * PAGE),
            Err(Error::Busy)
        ));
        private.runners.store(0, Ordering::Relaxed);
        let frozen = private.take_written(va, 2 * PAGE).unwrap();
        assert_eq!(frozen.len(), 1);
        assert_eq!(frozen[0].address, last);
        assert_eq!(frozen[0].page.0[1].load(Ordering::Relaxed), 9);
        assert!(private.take_written(va, 2 * PAGE).unwrap().is_empty());
        assert!(private.cow_fault(last).unwrap().is_some());
        private.write(last + 1, &[11]).unwrap();
        assert_eq!(frozen[0].page.0[1].load(Ordering::Relaxed), 9);
        assert_eq!(
            private.take_written(last, PAGE).unwrap()[0].page.0[1].load(Ordering::Relaxed),
            11
        );
        private.unmap(va, 2 * PAGE).unwrap();
    }
    assert_eq!(
        a.map_region(va, PAGE, Protection::Read, RegionMode::Shared, &pages),
        Err(Error::InvalidRange)
    );
    assert_eq!(
        a.map_region(
            va,
            2 * PAGE,
            Protection::ReadExecute,
            RegionMode::Shared,
            &pages
        ),
        Err(Error::Permission)
    );
    a.map_region(
        va,
        2 * PAGE,
        Protection::ReadWrite,
        RegionMode::Shared,
        &pages,
    )
    .unwrap();
    b.map_region(va, 2 * PAGE, Protection::Read, RegionMode::Shared, &pages)
        .unwrap();
    assert_eq!(
        a.map_region(va, 2 * PAGE, Protection::Read, RegionMode::Shared, &pages),
        Err(Error::Overlap)
    );
    assert_eq!(Arc::strong_count(&pages[0]), pins + 2);

    let at = va + PAGE as u64 - 1;
    let mut observed = [0; 2];
    a.read(at, &mut observed).unwrap();
    assert_eq!(observed, [7; 2]);
    a.write(at, b"ab").unwrap();
    let mut data = objects.read(&id, None).unwrap().data;
    assert_eq!(&data.bytes[PAGE - 1..=PAGE], b"ab");
    data.bytes[PAGE - 1..=PAGE].copy_from_slice(b"cd");
    objects.update(&id, data).unwrap();
    b.read(at, &mut observed).unwrap();
    assert_eq!(&observed, b"cd");
    assert_eq!(b.write(at, b"xx"), Err(Error::Permission));

    a.unmap(va, PAGE).unwrap();
    assert_eq!(Arc::strong_count(&pages[0]), pins + 1);
    assert_eq!(Arc::strong_count(&pages[1]), pins + 2);
    assert_eq!(a.write(at, b"xx"), Err(Error::Unmapped));
    drop(a);
    b.unmap(va, 2 * PAGE).unwrap();
    assert!(pages.iter().all(|p| Arc::strong_count(p) == pins));
    assert_eq!(
        &objects.read(&id, None).unwrap().data.bytes[PAGE - 1..=PAGE],
        b"cd"
    );
}

#[test]
fn bulk_region_transfer_uses_one_aligned_data_page_and_checks_the_full_range() {
    let a = crate::domain::zeroed_page();
    let b = crate::domain::zeroed_page();
    assert_eq!(a.as_ptr().addr() % PAGE, 0);
    assert!(size_of::<RegionPage>() < PAGE);
    crate::domain::write_region(&a, PAGE - 2, b"ab").unwrap();
    assert_eq!(
        crate::domain::write_region(&a, PAGE - 1, b"xx"),
        Err(Error::InvalidRange)
    );
    crate::domain::copy_region(&a, &b);
    let mut out = [0; 2];
    crate::domain::read_region(&b, PAGE - 2, &mut out).unwrap();
    assert_eq!(&out, b"ab");
    assert_eq!(
        crate::domain::read_region(&b, usize::MAX, &mut out),
        Err(Error::InvalidRange)
    );
}

#[test]
fn cow_repair_counts_only_the_local_tagged_invalidation() {
    let first = iface_domain::ExecutionFaultCounters::default();
    let sibling = iface_domain::ExecutionFaultCounters::default();
    super::InvalidationCounts {
        remote_ipis: 3,
        local_tagged_pages: 0,
    }
    .record_repair(&first);
    assert_eq!(first.cow_local_pcid_flushes(), 0);
    super::InvalidationCounts {
        remote_ipis: 2,
        local_tagged_pages: 1,
    }
    .record_repair(&first);
    assert_eq!(first.repaired_user_faults(), 2);
    assert_eq!(first.cow_local_pcid_flushes(), 1);
    assert_eq!(sibling.repaired_user_faults(), 0);
    assert_eq!(sibling.cow_local_pcid_flushes(), 0);
}
