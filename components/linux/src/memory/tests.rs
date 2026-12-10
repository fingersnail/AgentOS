extern crate std;

use super::*;
use core::sync::atomic::Ordering::Relaxed;
use iface_domain::{Execution, Registers};
use std::sync::Mutex;

struct Pages;

impl RegionPageAllocator for Pages {
    fn zeroed(&self) -> Arc<RegionPage> {
        Arc::default()
    }
}

struct SinglePageSpace {
    address: u64,
    mode: RegionMode,
    page: Mutex<Option<Arc<RegionPage>>>,
}

impl AddressSpace for SinglePageSpace {
    fn map_region(
        &self,
        address: u64,
        length: usize,
        protection: Protection,
        mode: RegionMode,
        backing: &[Arc<RegionPage>],
    ) -> Result<(), Error> {
        assert_eq!((address, length), (self.address, PAGE_SIZE));
        assert_eq!(
            (protection, mode),
            (Protection::ReadWrite, self.mode)
        );
        assert_eq!(backing.len(), 1);
        let mut page = self.page.lock().unwrap();
        if page.is_some() {
            return Err(Error::Overlap);
        }
        *page = Some(backing[0].clone());
        Ok(())
    }

    fn map(&self, _: u64, _: usize, _: Protection, _: &[u8]) -> Result<(), Error> {
        unreachable!()
    }
    fn unmap(&self, va: u64, len: usize) -> Result<(), Error> {
        assert_eq!((va, len), (self.address, PAGE_SIZE));
        self.page.lock().unwrap().take().ok_or(Error::Unmapped)?;
        Ok(())
    }
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), Error> {
        unreachable!()
    }
    fn write(&self, _: u64, _: &[u8]) -> Result<(), Error> {
        unreachable!()
    }
    fn take_written(
        &self,
        address: u64,
        length: usize,
    ) -> Result<Vec<iface_domain::WrittenPage>, Error> {
        assert_eq!((address, length), (self.address, PAGE_SIZE));
        Ok(Vec::new())
    }
    fn execution(self: Arc<Self>, _: Registers) -> Result<Box<dyn Execution>, Error> {
        unreachable!()
    }
    fn destroy(&self) -> Result<(), Error> {
        unreachable!()
    }
}

#[test]
fn mprotect_releases_memory_while_draining_a_running_user() {
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };
    let start = 0x400000;
    let range = start..start + PAGE;
    let page: Arc<RegionPage> = Arc::default();
    let mut memory = Memory::new(Arc::default(), Arc::new(Pages));
    memory
        .reserve(range.clone(), Some(Protection::ReadWrite), false)
        .unwrap();
    memory.installed.insert(start, Frame::Data(page.clone()));
    let memory = ThreadLock::new(memory);
    let space = SinglePageSpace {
        mode: RegionMode::Shared,
        address: start,
        page: Mutex::new(Some(page)),
    };
    let gate = crate::gate::Gate::new();
    thread::scope(|scope| {
        let user = gate.user();
        let protection =
            scope.spawn(|| Memory::protect(&memory, &space, &gate, range.clone(), None));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !gate.waiting_for_drain() {
            assert!(
                !protection.is_finished() && Instant::now() < deadline,
                "mprotect did not wait for the user"
            );
            thread::yield_now();
        }
        let (sent, received) = mpsc::channel();
        let mm = &memory;
        scope.spawn(move || {
            let old = mm.with(|m| m.area(start).unwrap().protection);
            sent.send(old).unwrap();
        });
        let old = received.recv_timeout(Duration::from_secs(3));
        drop(user);
        assert_eq!(old.unwrap(), Some(Protection::ReadWrite));
        protection.join().unwrap().unwrap();
    });
    assert!(space.page.into_inner().unwrap().is_none());
    assert!(
        memory
            .with(|m| m.area(start).unwrap().protection.is_none() && m.saved.contains_key(&start))
    );
}

#[test]
fn failed_demand_page_can_be_retried_without_exposing_a_mapping() {
    use core::sync::atomic::AtomicBool;
    struct PagesUnderPressure(AtomicBool);
    impl RegionPageAllocator for PagesUnderPressure {
        fn zeroed(&self) -> Arc<RegionPage> {
            panic!("demand faults must use the fallible allocator")
        }
        fn page_with_prefix(&self, bytes: &[u8]) -> Result<Arc<RegionPage>, Error> {
            assert!(bytes.is_empty());
            if self.0.load(Relaxed) {
                Err(Error::Exhausted)
            } else {
                Ok(Arc::default())
            }
        }
    }
    let address = 0x400000;
    for shared in [false, true] {
        let allocator = Arc::new(PagesUnderPressure(AtomicBool::new(true)));
        let mut memory = Memory::new(Arc::default(), allocator.clone());
        memory.reserve(address..address + PAGE, Some(Protection::ReadWrite), shared).unwrap();
        let memory = Arc::new(ThreadLock::new(memory));
        let space = SinglePageSpace { address, mode: RegionMode::Shared, page: Mutex::default() };
        let mut lane = FaultPages::default();
        assert_eq!(lane.handle(&memory, &space, address, Access::Write, &*allocator), Err(Error::Exhausted));
        assert!(space.page.lock().unwrap().is_none());
        assert_eq!(memory.with(|m| m.resident_count()), 0);
        allocator.0.store(false, Relaxed);
        assert_eq!(lane.handle(&memory, &space, address, Access::Write, &*allocator), Ok(Resolution::FirstWrite));
        assert!(space.page.lock().unwrap().is_some());
    }
}

#[test]
fn pending_fault_resumes_on_the_page_installed_by_a_sibling() {
    let start = 0x400000;
    let space = SinglePageSpace {
        mode: RegionMode::Shared,
        address: start,
        page: Mutex::default(),
    };
    let mut memory = Memory::new(Arc::default(), Arc::new(Pages));
    memory
        .reserve(start..start + PAGE, Some(Protection::ReadWrite), false)
        .unwrap();

    // Both threads trapped before either installed the page. Handle the sibling's fault first.
    let mut pages = FaultPages::default();
    assert_eq!(
        memory.fault(&space, start + 7, Access::Write, &mut pages),
        Ok(Resolution::FirstWrite)
    );
    let page = space.page.lock().unwrap().clone().unwrap();
    page.0[7].store(42, Relaxed);
    pages.prepare(start + 19, Access::Write, &Pages);
    assert!(pages.spare.is_some());
    assert_eq!(
        memory.fault(&space, start + 19, Access::Write, &mut pages),
        Ok(Resolution::Mapped)
    );
    assert!(pages.spare.is_some());
    assert_eq!(page.0[7].load(Relaxed), 42);
    assert_eq!(
        memory.fault(&space, start + 19, Access::Execute, &mut pages),
        Err(Error::Permission)
    );
}

#[test]
fn a_lane_cannot_install_into_a_replaced_mapping() {
    let start = 0x400000;
    let bounds = start..start + 2 * PAGE;
    let first = start..start + PAGE;
    let space = SinglePageSpace {
        mode: RegionMode::Shared,
        address: start,
        page: Mutex::default(),
    };
    let mm = Arc::new(ThreadLock::new(Memory::new(
        Arc::default(),
        Arc::new(Pages),
    )));
    let mut lane = FaultPages::default();
    mm.with(|m| m.reserve(bounds.clone(), Some(Protection::ReadWrite), false))
        .unwrap();
    assert_eq!(
        lane.handle(&mm, &space, start, Access::Write, &Pages),
        Ok(Resolution::FirstWrite)
    );
    let old = space.page.lock().unwrap().clone().unwrap();
    old.0[0].store(42, Relaxed);
    mm.with(|m| {
        assert_eq!(m.resident_count(), 1);
        assert_eq!(m.resident(start + PAGE), Some(false));
        m.unmap(&space, first.clone()).unwrap();
        m.reserve(first.clone(), Some(Protection::Read), false)
            .unwrap();
    });
    assert_eq!(
        lane.handle(&mm, &space, start, Access::Write, &Pages),
        Err(Error::Permission)
    );
    assert!(space.page.lock().unwrap().is_none());
    mm.with(|m| {
        m.unmap(&space, first.clone()).unwrap();
        m.reserve(first, Some(Protection::ReadWrite), false)
            .unwrap();
    });
    assert_eq!(
        lane.handle(&mm, &space, start, Access::Write, &Pages),
        Ok(Resolution::FirstWrite)
    );
    let new = space.page.lock().unwrap().clone().unwrap();
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(new.0[0].load(Relaxed), 0);
    // An exec can install another mm without yielding the carrier first.
    let other = Arc::new(ThreadLock::new(Memory::new(
        Arc::default(),
        Arc::new(Pages),
    )));
    assert_eq!(
        lane.handle(&other, &space, start, Access::Write, &Pages),
        Ok(Resolution::Outside)
    );
}

#[test]
fn fork_shares_elf_index_until_one_process_unmaps_its_original_bytes() {
    let address = 0x400000;
    let page: Arc<RegionPage> = Arc::default();
    let space = SinglePageSpace {
        mode: RegionMode::Shared,
        address,
        page: Mutex::new(Some(page.clone())),
    };
    let mut parent = Memory::new(Arc::default(), Arc::new(Pages));
    parent
        .reserve(address..address + PAGE, Some(Protection::ReadWrite), false)
        .unwrap();
    parent.initial(address, Frame::Data(page));
    let mut child = parent.fork(&space).unwrap();
    assert!(Arc::ptr_eq(&parent.initial, &child.initial));
    child
        .unmap(&space, address + PAGE..address + 2 * PAGE)
        .unwrap();
    assert!(Arc::ptr_eq(&parent.initial, &child.initial));
    child.unmap(&space, address..address + PAGE).unwrap();
    assert!(child.initial.get(&address).is_none());
    assert!(parent.initial.contains_key(&address));
}

#[test]
fn separate_execs_and_forks_share_image_pages_until_a_private_fault() {
    let start = 0x400000;
    let address = start + PAGE;
    let last: Arc<RegionPage> = Arc::default();
    last.0[0].store(0x5a, Relaxed);
    let pages = Arc::new(ImagePages::Data(alloc::vec![Arc::default(), last.clone()]));
    let exec = || {
        let mut memory = Memory::new(Arc::default(), Arc::new(Pages));
        memory.reserve_image(start..start + 3 * PAGE, Protection::ReadWrite, pages.clone()).unwrap();
        memory
    };
    let mut parent = exec();
    let mut separate = exec();
    let file = SinglePageSpace {
        address,
        mode: RegionMode::CopyOnWrite,
        page: Mutex::new(None),
    };
    let mut child = parent.fork(&file).unwrap();
    // One pin in the prepared segment and one held by this test; adding new
    // address spaces only increments the segment index's reference count.
    assert_eq!(Arc::strong_count(&last), 2);
    let mut faults = FaultPages::default();
    separate.unmap(&file, start..address).unwrap();
    for memory in [&mut separate, &mut child, &mut parent] {
        assert_eq!(memory.fault(&file, address, Access::Read, &mut faults), Ok(Resolution::Mapped));
        assert!(Arc::ptr_eq(file.page.lock().unwrap().as_ref().unwrap(), &last));
        memory.discard(&file, address..address + PAGE).unwrap();
    }
    child.unmap(&file, address..address + PAGE).unwrap();
    child.reserve(address..address + PAGE, Some(Protection::ReadWrite), false).unwrap();
    let anonymous = SinglePageSpace {
        address,
        mode: RegionMode::Shared,
        page: Mutex::new(None),
    };
    assert_eq!(
        child.fault(&anonymous, address, Access::Write, &mut faults),
        Ok(Resolution::FirstWrite)
    );
    assert_eq!(anonymous.page.lock().unwrap().as_ref().unwrap().0[0].load(Relaxed), 0);
    assert_eq!(last.0[0].load(Relaxed), 0x5a);
}
