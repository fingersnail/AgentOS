//! Four CPL3 contexts share one root. CPU 0 handles its own munmap syscall.
use super::{CODE, DATA, STACK, event, fault, new_space, symbols};
use agent_assembly::Registry;
use agent_base::{apic::LocalCpu, carriers, machine, smp, timing};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use iface_domain::{
    Access, AddressSpace, Execution, Exit, PAGE_SIZE, Protection, RegionMode, Registers,
};
use iface_platform::{Carriers, Clock};

const CONTROL: u64 = 0x700000;
const CPUS: u32 = 4;
const ALL: u32 = (1 << CPUS) - 1;
const FS: usize = 0x100;
const GS: usize = 0x200;

fn execution(space: &Arc<dyn AddressSpace>, cpu: u32) -> Box<dyn Execution> {
    let offset = symbols::DOMAIN_SAMPLE_THREAD;
    let id = u64::from(cpu);
    space
        .clone()
        .execution(Registers {
            rip: CODE + offset as u64,
            rsp: STACK + (id + 1) * PAGE_SIZE as u64,
            r8: id,
            r12: CONTROL,
            r13: DATA,
            fs_base: CONTROL + FS as u64 + id * 8,
            gs_base: CONTROL + GS as u64 + id * 8,
            ..Registers::default()
        })
        .unwrap()
}

fn removed_page(exec: &mut dyn Execution, cpu: u32) {
    fault(exec, DATA + u64::from(cpu), Access::Read, false);
    let regs = exec.registers();
    let offset = u64::from(cpu) * 8;
    assert_eq!(regs.fs_base, CONTROL + FS as u64 + offset);
    assert_eq!(regs.gs_base, CONTROL + GS as u64 + offset);
    assert_eq!(
        regs.rsp,
        STACK + (u64::from(cpu) + 1) * PAGE_SIZE as u64 - 8
    );
}

fn replacement(exec: &mut dyn Execution, cpu: u32) {
    let id = u64::from(cpu);
    let status = ((0x60 + id) << 16) | ((0x40 + id) << 8) | (0xa0 + id);
    assert_eq!(event(exec), Exit::Finished { status });
}

pub(crate) fn run(r: &Registry) {
    run_round(r, None);
}

pub(super) fn smp_witness(r: &Registry) {
    run_round(r, Some(0));
    // The shared user barrier holds the three peers on the old mapping.
    // An intervening IRQ may legitimately take a peer off the active mask.
    for round in 1..=8 {
        if run_round(r, Some(round)) {
            machine::print(format_args!("domain-unmap-strong rounds={round}\n"));
            return;
        }
    }
    panic!("missing full remote shootdown witness in eight rounds");
}

fn run_round(r: &Registry, round: Option<usize>) -> bool {
    assert_eq!(smp::count(), CPUS);
    assert_eq!(smp::current(), 0);
    let dispatcher = r.require::<Arc<dyn Carriers>>();
    let space = new_space(r);
    space
        .map(
            STACK + PAGE_SIZE as u64,
            (CPUS as usize - 1) * PAGE_SIZE,
            Protection::ReadWrite,
            &[],
        )
        .unwrap();
    let control = r
        .require::<Arc<dyn iface_domain::RegionPageAllocator>>()
        .zeroed();
    for i in 0..CPUS as usize {
        control.0[FS + i * 8].store(0x40 + i as u8, Ordering::Relaxed);
        control.0[GS + i * 8].store(0x60 + i as u8, Ordering::Relaxed);
    }
    space
        .map_region(
            CONTROL,
            PAGE_SIZE,
            Protection::ReadWrite,
            RegionMode::Shared,
            core::slice::from_ref(&control),
        )
        .unwrap();
    let old = r
        .require::<Arc<dyn iface_domain::RegionPageAllocator>>()
        .zeroed();
    let retired = Arc::downgrade(&old);
    space
        .map_region(
            DATA,
            PAGE_SIZE,
            Protection::ReadWrite,
            RegionMode::Shared,
            &[old],
        )
        .unwrap();

    let faulted = Arc::new(AtomicU32::new(0));
    let remapped = Arc::new(AtomicBool::new(false));
    let mut leader = execution(&space, 0);
    if round.is_some() {
        agent_base::domain::edit_witness::start(DATA as usize);
    }
    timing::start(1024);
    for cpu in 1..CPUS {
        let mut exec = execution(&space, cpu);
        let faulted = faulted.clone();
        let remapped = remapped.clone();
        dispatcher
            .dispatch(
                cpu,
                Box::new(move || {
                    assert_eq!(smp::current(), cpu);
                    removed_page(exec.as_mut(), cpu);
                    faulted.fetch_or(1 << cpu, Ordering::Release);
                    while !remapped.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                    replacement(exec.as_mut(), cpu);
                }),
            )
            .unwrap();
    }
    let Exit::Syscall { number: 11, args } = event(leader.as_mut()) else {
        panic!("expected munmap from the first shared context");
    };
    assert_eq!((args[0], args[1]), (DATA, PAGE_SIZE as u64));
    for i in 0..CPUS as usize {
        let neighbor = ((i + 1) % CPUS as usize) as u8;
        assert_eq!(control.0[16 + i].load(Ordering::Acquire), 0x40 + neighbor);
        assert_eq!(control.0[20 + i].load(Ordering::Acquire), 0x60 + neighbor);
    }
    assert!(retired.upgrade().is_some());
    let begin = LocalCpu.now_ns();
    space.unmap(args[0], args[1] as usize).unwrap();
    let end = LocalCpu.now_ns();
    assert!(retired.upgrade().is_none());
    // Publish permission to retry the warmed address only after unmap returns.
    control.0[2].store(1, Ordering::Release);
    let mut registers = leader.registers();
    registers.rax = 0;
    leader.set_registers(registers).unwrap();
    removed_page(leader.as_mut(), 0);
    faulted.fetch_or(1, Ordering::Release);
    let until = LocalCpu.now_ns() + 5_000_000_000;
    while faulted.load(Ordering::Acquire) != ALL {
        assert!(LocalCpu.now_ns() < until, "missing fault after munmap");
        core::hint::spin_loop();
    }
    let proof = round.map(|_| agent_base::domain::edit_witness::finish());
    space
        .map(
            DATA,
            PAGE_SIZE,
            Protection::ReadWrite,
            &[0xa0, 0xa1, 0xa2, 0xa3],
        )
        .unwrap();
    remapped.store(true, Ordering::Release);
    replacement(leader.as_mut(), 0);
    carriers::run_until_idle();

    let (samples, lost) = timing::finish();
    assert_eq!(lost, 0);
    if let (Some(round), Some(proof)) = (round, proof) {
        let remote = ALL & !1;
        let faults = faulted.load(Ordering::Acquire);
        machine::print(format_args!(
            "domain-unmap-round {round} generation={} sent={:#x} ack={:#x} checked={:#x} reload={:#x} faults={faults:#x} interrupts={:?}\n",
            proof.generation,
            proof.queued,
            proof.acknowledged,
            proof.checked,
            proof.reloaded,
            &proof.interrupts[..CPUS as usize],
        ));
        assert_ne!(proof.generation, 0, "missing page edit");
        assert_eq!(proof.queued & !remote, 0, "unexpected remote target");
        assert_eq!(
            proof.acknowledged, proof.queued,
            "inbox acknowledgement mismatch"
        );
        assert_eq!(faults, ALL, "missing fault on retired mapping");
        let deferred = remote & !proof.queued;
        assert_eq!(
            proof.checked & proof.reloaded & deferred,
            deferred,
            "missing generation check and fresh translation on deferred entry"
        );
        return proof.queued == remote;
    }
    let wait = samples
        .iter()
        .find(|s| s.name == "tlb.wait" && (begin..=end).contains(&s.ns))
        .expect("missing munmap shootdown time");
    assert_eq!(wait.a.count_ones(), CPUS - 1);
    machine::print(format_args!(
        "tlb-wait targets={} ns={}\n",
        wait.a.count_ones(),
        wait.b
    ));
    let mut cpus = 0u32;
    let mut peak = 0;
    for entry in samples.iter().filter(|s| s.name == "domain.enter") {
        cpus |= 1 << entry.a;
        peak = peak.max(entry.b);
    }
    assert_eq!((cpus, peak), (ALL, u64::from(CPUS)));
    let ack = samples
        .iter()
        .find(|s| s.name == "tlb.ack" && (begin..=end).contains(&s.ns))
        .expect("missing munmap acknowledgement");
    assert_eq!(ack.a, u64::from(ALL));
    machine::print(format_args!(
        "domain-threads: cpus={cpus:#x} peak={peak} munmap_ack={:#x} user_nmi={:#x} faults={:#x} tls_and_stacks=4 remapped=4\ndomain-threads: ok\n",
        ack.a,
        ack.b,
        faulted.load(Ordering::Acquire)
    ));
    true
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("domain-threads", run);
}
