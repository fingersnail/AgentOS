use crate::domain_fixture::{DATA, event, new_space, symbols, task};
use agent_assembly::Registry;
use agent_base::{apic::cycles_ns, smp};
use alloc::sync::Arc;
use core::sync::atomic::Ordering;
use iface_domain::{
    Domains, Exit, PAGE_SIZE, Protection, RegionMode, RegionPageAllocator, Registers,
};

pub(crate) fn run(r: &Registry) {
    let space = new_space(r);
    let domains = r.require::<Arc<dyn Domains>>();
    let allocator = r.require::<Arc<dyn RegionPageAllocator>>();
    let cpu = smp::current();
    let counters = || domains.cow_counters(cpu).expect("COW counters");
    let first_write = || {
        let mut user = task(
            &space,
            symbols::DOMAIN_COST_TICK,
            Registers {
                rsi: DATA,
                r14: 2,
                ..Default::default()
            },
        );
        // The user fixture times the store from before the page fault through
        // its successful retry. Mapping, task setup and teardown are outside.
        let Exit::Finished { status: cycles } = event(user.as_mut()) else {
            panic!("COW write did not finish")
        };
        cycles_ns(cycles)
    };
    let map = |page: &Arc<iface_domain::RegionPage>| {
        space
            .map_region(
                DATA,
                PAGE_SIZE,
                Protection::ReadWrite,
                RegionMode::CopyOnWrite,
                core::slice::from_ref(page),
            )
            .unwrap()
    };
    crate::samples::collect(r, || {
        let page = allocator.zeroed();
        map(&page);
        drop(page);
        let before = counters();
        first_write();
        let exclusive = counters();
        assert_eq!(exclusive.exclusive_faults - before.exclusive_faults, 1);
        space.unmap(DATA, PAGE_SIZE).unwrap();

        let retained = allocator.zeroed();
        map(&retained);
        let shared_ns = first_write();
        let after = counters();
        assert_eq!(retained.0[0].load(Ordering::Relaxed), 0);
        let written = space.take_written(DATA, PAGE_SIZE).unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].page.0[0].load(Ordering::Relaxed), 1);
        space.unmap(DATA, PAGE_SIZE).unwrap();
        // Only this CPU runs the space. Every real remote IPI from either
        // repair therefore targets a CPU outside the address space.
        [
            exclusive.copies - before.copies,
            after.ipis - before.ipis,
            after.copies - exclusive.copies,
            shared_ns,
        ]
    });
}
