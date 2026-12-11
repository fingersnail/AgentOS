use super::{DATA, TEMPLATE, event, fault, new_space, read_value, shared_exec, symbols, task};
use agent_assembly::Registry;
use agent_base::{machine, memory::scatter_backed_region};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use iface_domain::{
    Access, AddressSpace, Execution, Exit, PAGE_SIZE, Protection, ReadOnlyPage, RegionMode,
    RegionPageAllocator, Registers,
};

fn writer(space: &Arc<dyn AddressSpace>) -> Box<dyn Execution> {
    task(
        space,
        symbols::DOMAIN_SAMPLE_WRITE,
        Registers {
            rsi: DATA,
            ..Registers::default()
        },
    )
}

fn check(r: &Registry, scattered: bool) {
    let pages = r.require::<Arc<dyn RegionPageAllocator>>();
    let space = new_space(r);
    let shared = pages.zeroed();
    assert_eq!(scatter_backed_region(&shared), scattered);
    pages.write_range(&shared, 0, &[37]).unwrap();
    space
        .map_region(
            DATA,
            PAGE_SIZE,
            Protection::ReadWrite,
            RegionMode::Shared,
            core::slice::from_ref(&shared),
        )
        .unwrap();
    assert_eq!(read_value(&space), 37);
    assert_eq!(event(writer(&space).as_mut()), Exit::Finished { status: 0 });
    let mut byte = [0];
    pages.read_range(&shared, 0, &mut byte).unwrap();
    assert_eq!(byte, [1]);
    space.protect(DATA, PAGE_SIZE, Protection::Read).unwrap();
    assert_eq!(read_value(&space), 1);
    fault(writer(&space).as_mut(), DATA, Access::Write, true);
    space.unmap(DATA, PAGE_SIZE).unwrap();

    pages.write_range(&shared, 0, &[53]).unwrap();
    let frozen = ReadOnlyPage::seal(shared).ok().unwrap();
    space
        .map_frozen_region(
            DATA,
            PAGE_SIZE,
            Protection::Read,
            RegionMode::CopyOnWrite,
            core::slice::from_ref(&frozen),
        )
        .unwrap();
    assert_eq!(read_value(&space), 53);
    space
        .protect(DATA, PAGE_SIZE, Protection::ReadWrite)
        .unwrap();
    assert_eq!(event(writer(&space).as_mut()), Exit::Finished { status: 0 });
    assert_eq!(read_value(&space), 1);
    let snapshot = space.take_written(DATA, PAGE_SIZE).unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(scatter_backed_region(&snapshot[0].page), scattered);
    space.write(DATA, &[89]).unwrap();
    assert_eq!(read_value(&space), 89);
    pages.read_range(&snapshot[0].page, 0, &mut byte).unwrap();
    assert_eq!(byte, [1]);
    assert_eq!(frozen.byte(0), 53);
    space.unmap(DATA, PAGE_SIZE).unwrap();

    let code = &TEMPLATE[symbols::DOMAIN_SAMPLE_FINISH..symbols::DOMAIN_SAMPLE_FINISH_END];
    let working = pages.page_with_prefix(code).unwrap();
    assert_eq!(scatter_backed_region(&working), scattered);
    let executable = ReadOnlyPage::seal(working).ok().unwrap();
    space
        .map_executable(DATA, PAGE_SIZE, core::slice::from_ref(&executable))
        .unwrap();
    shared_exec::execute(&space, 73);
    space.protect(DATA, PAGE_SIZE, Protection::Read).unwrap();
    assert_eq!(read_value(&space), u64::from(code[0]));
    space
        .protect(DATA, PAGE_SIZE, Protection::ReadExecute)
        .unwrap();
    shared_exec::execute(&space, 91);
}

pub(super) fn run(r: &Registry) {
    check(r, false);
    let fragmented = crate::heap::fragment();
    // Recycle a real allocation larger than every remaining physical run.
    // Keep earlier direct-map slots occupied until page allocations use that extent.
    let mut extent = Vec::<u8>::new();
    extent.try_reserve_exact(fragmented.bytes).unwrap();
    drop(extent);
    let pages = r.require::<Arc<dyn RegionPageAllocator>>();
    let mut direct = Vec::new();
    loop {
        let page = pages.zeroed();
        if scatter_backed_region(&page) {
            break;
        }
        direct.push(page);
        assert!(direct.len() < fragmented.bytes / PAGE_SIZE);
    }
    check(r, true);
    machine::print(format_args!(
        "domain-heap-pages: shared read-only cow executable ok on direct and scatter heap pages\n"
    ));
}
