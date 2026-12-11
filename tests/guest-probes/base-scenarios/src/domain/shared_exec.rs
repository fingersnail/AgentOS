use super::{DATA, STACK, TEMPLATE, event, fault, new_space, symbols, task};
use agent_assembly::Registry;
use agent_base::machine;
use alloc::{sync::Arc, vec::Vec};
use iface_domain::{
    Access, AddressSpace, Domains, Error, ExecutablePage, Exit, PAGE_SIZE, Protection, Registers,
};
use iface_platform::MemoryAccounting;

pub(super) fn execute(space: &Arc<dyn AddressSpace>, status: u64) {
    let mut exec = space
        .clone()
        .execution(Registers {
            rip: DATA,
            rsp: STACK + PAGE_SIZE as u64,
            rdi: status,
            ..Registers::default()
        })
        .unwrap();
    assert_eq!(event(exec.as_mut()), Exit::Finished { status });
}

pub(crate) fn run(r: &Registry) {
    let source = r
        .require::<Arc<dyn iface_domain::RegionPageAllocator>>()
        .zeroed();
    let bytes = &TEMPLATE[symbols::DOMAIN_SAMPLE_FINISH..symbols::DOMAIN_SAMPLE_FINISH_END];
    r.require::<Arc<dyn iface_domain::RegionPageAllocator>>()
        .write_range(&source, 0, bytes)
        .unwrap();
    let original = source.as_ptr().addr();
    let page = ExecutablePage::seal(source).ok().unwrap();
    assert_eq!(original, page.as_ptr().addr());
    let weak = Arc::downgrade(&page);
    let a = new_space(r);
    let b = new_space(r);
    let pins = core::slice::from_ref(&page);
    for space in [&a, &b] {
        space.map_executable(DATA, PAGE_SIZE, pins).unwrap();
        execute(space, 73);
    }
    let mut writer = task(
        &a,
        symbols::DOMAIN_SAMPLE_WRITE,
        Registers {
            rsi: DATA,
            ..Default::default()
        },
    );
    fault(writer.as_mut(), DATA, Access::Write, true);
    assert_eq!(a.write(DATA, &[0]), Err(Error::Permission));
    assert_eq!(
        a.protect(DATA, PAGE_SIZE, Protection::ReadWrite),
        Err(Error::Permission)
    );
    a.unmap(DATA, PAGE_SIZE).unwrap();
    execute(&b, 91);

    let accounting = r.require::<Arc<dyn MemoryAccounting>>();
    let domains = r.require::<Arc<dyn Domains>>();
    let spaces: Vec<_> = (0..32).map(|_| domains.create().unwrap()).collect();
    let baseline = accounting.snapshot().frame_bytes;
    for space in &spaces {
        space
            .map(DATA, PAGE_SIZE, Protection::ReadExecute, bytes)
            .unwrap();
    }
    let private = accounting.snapshot().frame_bytes - baseline;
    for space in &spaces {
        space.unmap(DATA, PAGE_SIZE).unwrap();
    }
    let baseline = accounting.snapshot().frame_bytes;
    for space in &spaces {
        space.map_executable(DATA, PAGE_SIZE, pins).unwrap();
    }
    let shared = accounting.snapshot().frame_bytes - baseline;
    assert_eq!(private - shared, (spaces.len() * PAGE_SIZE) as u64);
    drop(spaces);
    drop(page);
    b.unmap(DATA, PAGE_SIZE).unwrap();
    assert!(weak.upgrade().is_none());
    machine::print(format_args!(
        "domain-shared-exec: spaces=32 private_frame_bytes={private} shared_frame_bytes={shared} write_fault=true final_pin=released\n"
    ));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("domain-shared-exec", run);
}
