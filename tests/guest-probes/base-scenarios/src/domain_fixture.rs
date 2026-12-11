use agent_assembly::Registry;
use agent_base::apic::LocalCpu;
use alloc::{boxed::Box, sync::Arc};
use iface_domain::{AddressSpace, Domains, Execution, Exit, PAGE_SIZE, Protection, Registers};
use iface_platform::Clock;

#[allow(dead_code)]
pub(crate) mod symbols {
    include!(concat!(env!("OUT_DIR"), "/domain_offsets.rs"));
}
pub(crate) const TEMPLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/domain.bin"));
pub(crate) const CODE: u64 = 0x400000;
pub(crate) const DATA: u64 = 0x600000;
pub(crate) const STACK: u64 = 0x7fff_ffff_0000;

pub(crate) fn new_space(r: &Registry) -> Arc<dyn AddressSpace> {
    let s = r.require::<Arc<dyn Domains>>().create().unwrap();
    assert!(TEMPLATE.len() <= PAGE_SIZE);
    s.map(CODE, PAGE_SIZE, Protection::ReadExecute, TEMPLATE)
        .unwrap();
    s.map(STACK, PAGE_SIZE, Protection::ReadWrite, &[]).unwrap();
    s
}
pub(crate) fn task(
    space: &Arc<dyn AddressSpace>,
    offset: usize,
    regs: Registers,
) -> Box<dyn Execution> {
    let pc = CODE + offset as u64;
    space
        .clone()
        .execution(Registers {
            rip: pc,
            rsp: STACK + PAGE_SIZE as u64,
            ..regs
        })
        .unwrap()
}
pub(crate) fn event(t: &mut dyn Execution) -> Exit {
    let start = LocalCpu.now_ns();
    loop {
        let exit = t.run().unwrap();
        if exit != Exit::Preempted {
            return exit;
        }
        assert!(
            LocalCpu.now_ns() - start < 2_000_000_000,
            "user program did not reach its next exit"
        );
    }
}
