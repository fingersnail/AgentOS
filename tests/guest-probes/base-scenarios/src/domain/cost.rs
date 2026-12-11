//! Measure complete user-visible fault/return intervals and their kernel repair.
use super::{DATA, event, new_space, symbols, task};
use agent_assembly::Registry;
use agent_base::{
    apic::{LocalCpu, cycles_ns, tsc},
    carriers, machine, smp,
};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::sync::atomic::Ordering;
use iface_domain::{
    Access, AddressSpace, Domains, Exit, PAGE_SIZE as P, Protection, RegionMode, RegionPage,
    Registers,
};
use iface_measure::Measurements;
use iface_platform::{Carriers, Clock};

const N: usize = 129;
const BATCH: usize = 32;
const CONTROL: u64 = 0x700000;
const NAMES: [&str; 13] = [
    "syscall",
    "zero",
    "cow",
    "committed",
    "map_region_page",
    "mprotect",
    "munmap",
    "create",
    "destroy",
    "switch",
    "zero_resolve",
    "committed_resolve",
    "timer",
];
fn finish(exit: Exit) -> u64 {
    let Exit::Finished { status } = exit else {
        panic!("unexpected cost probe exit {exit:?}")
    };
    status
}
fn cost(start: u64) -> u64 {
    cycles_ns(tsc() - start)
}

fn print_samples(name: &str, line: &[u64; N]) {
    machine::print(format_args!("domain-cost: {name}"));
    for ns in line {
        machine::print(format_args!(" {ns}"));
    }
    machine::print(format_args!("\n"));
}

fn report_mode() {
    let (pcid, shared_idt, fpu) = agent_base::domain::mode_settings();
    let fpu = ["copy", "direct", "xsaveopt"][fpu];
    machine::print(format_args!(
        "domain-mode: pcid={} idt={} fpu={fpu}\n",
        pcid,
        if shared_idt { "shared" } else { "reload" }
    ));
}
pub(crate) fn transitions(r: &Registry) {
    report_mode();
    r.require::<Arc<dyn Measurements>>().enable(false);
    let space = new_space(r);
    let mut first = task(&space, symbols::DOMAIN_COST_EDGES, Registers::default());
    let mut second = task(&space, symbols::DOMAIN_COST_EDGES, Registers::default());
    for (prefix, switch) in [("syscall", false), ("switch", true)] {
        let mut samples = [[0; N]; 3];
        for index in 0..N {
            let exit = event(first.as_mut());
            let caller = tsc();
            assert!(matches!(exit, Exit::Syscall { number: 0x76, .. }));
            let next = if switch {
                second.as_mut()
            } else {
                first.as_mut()
            };
            let resume = tsc();
            assert!(matches!(event(next), Exit::Syscall { number: 0x76, .. }));
            let entered = next.registers();
            let departure = if switch {
                first.registers().r12
            } else {
                entered.r14
            };
            samples[0][index] = cycles_ns(caller - departure);
            samples[1][index] = cycles_ns(resume - caller);
            samples[2][index] = cycles_ns(entered.r13 - resume);
        }
        for (stage, line) in ["exit", "dispatch", "enter"].iter().zip(&samples) {
            print_samples(&alloc::format!("{prefix}_{stage}"), line);
        }
    }
}
fn region(s: &Arc<dyn AddressSpace>, p: Protection, mode: RegionMode, pages: &[Arc<RegionPage>]) {
    s.map_region(DATA, P * pages.len(), p, mode, pages).unwrap();
}
fn warm(control: &RegionPage, generation: u8) {
    control.0[0].store(generation, Ordering::Release);
    let end = LocalCpu.now_ns() + 5_000_000_000;
    for cpu in 1..4 {
        while control.0[8 + cpu].load(Ordering::Acquire) != generation {
            assert!(
                LocalCpu.now_ns() < end,
                "domain readers did not warm the mapping"
            );
            core::hint::spin_loop();
        }
    }
}
pub(crate) fn run(r: &Registry) {
    report_mode();
    assert_eq!(smp::count(), 4);
    r.require::<Arc<dyn Measurements>>().enable(false);
    let mut samples = vec![[0u64; N]; NAMES.len()];
    let s = new_space(r);
    let domains = r.require::<Arc<dyn Domains>>();
    let backing: Vec<_> = (0..BATCH)
        .map(|_| {
            r.require::<Arc<dyn iface_domain::RegionPageAllocator>>()
                .zeroed()
        })
        .collect();
    backing[0].0[0].store(37, Ordering::Relaxed);
    let mut a = task(&s, symbols::DOMAIN_COST_SWITCH, Registers::default());
    let mut b = task(&s, symbols::DOMAIN_COST_SWITCH, Registers::default());
    for i in 0..N {
        for (row, op) in [(12, 3), (0, 0), (1, 2), (2, 2), (3, 1)] {
            if row == 2 {
                region(
                    &s,
                    Protection::ReadWrite,
                    RegionMode::CopyOnWrite,
                    &backing[..1],
                );
            }
            let mut exec = task(
                &s,
                symbols::DOMAIN_COST_TICK,
                Registers {
                    rsi: DATA,
                    r14: op,
                    ..Default::default()
                },
            );
            let mut exit = event(exec.as_mut());
            match row {
                0 => {
                    assert!(matches!(exit, Exit::Syscall { number: 0x76, .. }));
                    exit = event(exec.as_mut());
                }
                1 | 3 => {
                    assert_eq!(
                        exit,
                        Exit::PageFault {
                            address: DATA,
                            access: if row == 1 {
                                Access::Write
                            } else {
                                Access::Read
                            },
                            present: false
                        }
                    );
                    let start = tsc();
                    if row == 1 {
                        s.map(DATA, P, Protection::ReadWrite, &[]).unwrap();
                    } else {
                        region(&s, Protection::Read, RegionMode::Shared, &backing[..1]);
                    }
                    samples[if row == 1 { 10 } else { 11 }][i] = cost(start);
                    exit = event(exec.as_mut());
                }
                _ => {}
            }
            let ticks = finish(exit);
            samples[row][i] = cycles_ns(ticks);
            if (1..=3).contains(&row) {
                s.unmap(DATA, P).unwrap();
            }
        }
        let start = tsc();
        region(&s, Protection::Read, RegionMode::Shared, &backing);
        samples[4][i] = cost(start) / BATCH as u64;
        s.unmap(DATA, BATCH * P).unwrap();
        let start = tsc();
        let empty = domains.create().unwrap();
        samples[7][i] = cost(start);
        let start = tsc();
        empty.destroy().unwrap();
        drop(empty);
        samples[8][i] = cost(start);
        let start = tsc();
        for exec in [&mut a, &mut b] {
            assert!(matches!(
                event(exec.as_mut()),
                Exit::Syscall { number: 0x76, .. }
            ));
        }
        samples[9][i] = cost(start) / 2;
    }
    let control = r
        .require::<Arc<dyn iface_domain::RegionPageAllocator>>()
        .zeroed();
    s.map_region(
        CONTROL,
        P,
        Protection::ReadWrite,
        RegionMode::Shared,
        core::slice::from_ref(&control),
    )
    .unwrap();
    let dispatch = r.require::<Arc<dyn Carriers>>();
    for cpu in 1..4 {
        let mut exec = task(
            &s,
            symbols::DOMAIN_COST_WARM,
            Registers {
                r12: CONTROL,
                r13: DATA,
                r8: cpu as u64,
                ..Default::default()
            },
        );
        dispatch
            .dispatch(
                cpu,
                Box::new(move || {
                    loop {
                        // This reader spans every timed generation. The sender
                        // checks a deadline for each acknowledgement in warm().
                        let exit = exec.run().unwrap();
                        if exit != Exit::Preempted {
                            assert_eq!(finish(exit), 0);
                            break;
                        }
                    }
                }),
            )
            .unwrap();
    }
    for i in 0..N {
        region(&s, Protection::ReadWrite, RegionMode::Shared, &backing[..1]);
        warm(&control, (i * 2 % 254 + 1) as u8);
        let start = tsc();
        s.protect(DATA, P, Protection::Read).unwrap();
        samples[5][i] = cost(start);
        warm(&control, ((i * 2 + 1) % 254 + 1) as u8);
        let start = tsc();
        s.unmap(DATA, P).unwrap();
        samples[6][i] = cost(start);
    }
    control.0[0].store(255, Ordering::Release);
    carriers::run_until_idle();
    let mut clocks = samples[12];
    clocks.sort_unstable();
    let overhead = clocks[N / 2];
    for (i, mut line) in samples.into_iter().enumerate() {
        if i < 4 {
            for n in &mut line {
                *n = n.saturating_sub(overhead);
            }
        }
        print_samples(NAMES[i], &line);
    }
    machine::print(format_args!("bench-domain: ok\n"));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("bench-domain", run);
    r.scenario("bench-domain-transitions", transitions);
}
