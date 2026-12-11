use agent_assembly::Registry;
use agent_base::{
    apic::{self, LocalCpu},
    carriers, machine, smp,
    sync::ThreadLock,
};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use iface_domain::{
    Access, AddressSpace, Error, Execution, Exit, PAGE_SIZE, Protection, RegionMode,
    RegionPageAllocator, Registers,
};
use iface_measure::Measurements;
use iface_platform::{Carriers, Clock, Locked};
pub(super) mod cost;
mod heap_pages;
mod scalars;
pub(super) mod shared_exec;
pub(super) mod threads;

use crate::domain_fixture::{CODE, DATA, STACK, TEMPLATE, event, new_space, symbols, task};
static SUPERVISOR_PROBE: u8 = 23;

fn fault(t: &mut dyn Execution, address: u64, access: Access, present: bool) {
    assert_eq!(
        event(t),
        Exit::PageFault {
            address,
            access,
            present
        }
    );
}

pub(crate) fn preempt(r: &Registry) {
    use iface_platform::{Interrupts, PlatformError};
    assert!(smp::count() >= 2);
    let cpu = smp::current();
    let space = new_space(r);
    let control = r.require::<Arc<dyn RegionPageAllocator>>().zeroed();
    control.0[0].store(1, Ordering::Relaxed);
    control.0[1].store(37, Ordering::Relaxed);
    space
        .map_region(
            DATA,
            PAGE_SIZE,
            Protection::ReadWrite,
            RegionMode::Shared,
            core::slice::from_ref(&control),
        )
        .unwrap();
    let mut user = task(
        &space,
        symbols::DOMAIN_COST_WARM,
        Registers {
            r12: DATA,
            r13: DATA + 1,
            ..Registers::default()
        },
    );
    LocalCpu.disarm(cpu).unwrap();
    let resume = Arc::new(carriers::Event::new());
    let parked = Arc::new(AtomicU32::new(0));
    let mut queued = 0;
    loop {
        let release = resume.clone();
        let ready = parked.clone();
        match LocalCpu.dispatch(
            cpu,
            Box::new(move || {
                ready.fetch_add(1, Ordering::Release);
                release.wait(0);
            }),
        ) {
            Ok(()) => queued += 1,
            Err(PlatformError::Busy) => break,
            Err(error) => panic!("filling carriers: {error:?}"),
        }
    }
    assert!(queued > 0);
    carriers::idle_until(|| parked.load(Ordering::Acquire) == queued);
    assert_eq!(
        LocalCpu.dispatch(cpu, Box::new(|| {})),
        Err(PlatformError::Busy)
    );

    // The local IPI can be serviced in kernel mode before run. The entry
    // must still return with the user registers and shared marker untouched.
    agent_base::diagnostics::without_interrupts(|| {
        agent_base::wake::preempt(cpu);
    });
    let rip = user.registers().rip;
    assert_eq!(user.run().unwrap(), Exit::Preempted);
    assert_eq!(user.registers().rip, rip);
    assert_eq!(control.0[8].load(Ordering::Acquire), 0);

    // The existing ring-3 sample echoes the first control byte into byte 8,
    // then spins. Its store proves the remote request arrives after entry.
    let witness = control.clone();
    LocalCpu
        .dispatch(
            (cpu + 1) % smp::count(),
            Box::new(move || {
                while witness.0[8].load(Ordering::Acquire) == 0 {
                    core::hint::spin_loop();
                }
                agent_base::diagnostics::without_interrupts(|| {
                    agent_base::wake::preempt(cpu);
                });
            }),
        )
        .unwrap();
    assert_eq!(user.run().unwrap(), Exit::Preempted);
    assert_eq!(control.0[8].load(Ordering::Acquire), 1);
    control.0[0].store(255, Ordering::Release);
    assert_eq!(event(user.as_mut()), Exit::Finished { status: 0 });
    resume.signal();
    carriers::run_until_idle();
    machine::print(format_args!(
        "domain-preempt: {} slots full, before entry and in user mode ok\n",
        queued
    ));
}
fn read_value(s: &Arc<dyn AddressSpace>) -> u64 {
    let mut t = task(
        s,
        symbols::DOMAIN_SAMPLE_READ,
        Registers {
            rsi: DATA,
            ..Registers::default()
        },
    );
    match event(t.as_mut()) {
        Exit::Finished { status } => status,
        e => panic!("user load: {e:?}"),
    }
}

pub(crate) fn basic(r: &Registry) {
    let measure = r.require::<Arc<dyn Measurements>>();
    measure.enable(true);
    let s = new_space(r);
    let mut t = task(
        &s,
        symbols::DOMAIN_SAMPLE_START,
        Registers {
            r12: DATA,
            fs_base: DATA,
            ..Registers::default()
        },
    );
    let Exit::Syscall { number, args } = event(t.as_mut()) else {
        panic!("expected syscall");
    };
    assert_eq!(number, 0x71);
    assert_eq!(args[1..], [17, 7, 11, 13, 17]);
    let mut text = [0; 17];
    s.read(args[0], &mut text).unwrap();
    assert_eq!(&text, b"hello from ring 3");
    machine::print(format_args!(
        "domain-basic: ring=3 text={} return=17\n",
        core::str::from_utf8(&text).unwrap()
    ));
    let mut fresh = task(&s, symbols::DOMAIN_SAMPLE_FRESH, Registers::default());
    assert_eq!(event(fresh.as_mut()), Exit::Finished { status: 0 });
    t.set_registers(Registers {
        rax: 17,
        ..t.registers()
    })
    .unwrap();
    assert!(matches!(
        event(t.as_mut()),
        Exit::Syscall { number: 0x74, .. }
    ));
    let faults = t.fault_counters();
    let fresh_faults = fresh.fault_counters();
    fault(t.as_mut(), DATA, Access::Write, false);
    assert_eq!(faults.repaired_user_faults(), 0);
    let start = LocalCpu.now_ns();
    let committed = r
        .require::<Arc<dyn iface_domain::RegionPageAllocator>>()
        .zeroed();
    s.map_region(
        DATA,
        PAGE_SIZE,
        Protection::ReadWrite,
        RegionMode::CopyOnWrite,
        core::slice::from_ref(&committed),
    )
    .unwrap();
    agent_base::domain::record(
        measure.as_ref(),
        "domain.page_fault.ns",
        LocalCpu.now_ns() - start,
    );
    assert_eq!(event(t.as_mut()), Exit::UnsupportedInt80);
    t.set_registers(Registers {
        rax: (-38i64) as u64,
        ..t.registers()
    })
    .unwrap();
    assert_eq!(event(t.as_mut()), Exit::Finished { status: 0x5a });
    let repaired = faults.repaired_user_faults();
    let flushes = faults.cow_local_pcid_flushes();
    assert_eq!(repaired, 1);
    assert_eq!(flushes, u64::from(agent_base::domain::mode_settings().0));
    assert_eq!(fresh_faults.repaired_user_faults(), 0);
    assert_eq!(fresh_faults.cow_local_pcid_flushes(), 0);
    machine::print(format_args!("domain-basic: repaired={repaired} cow_local_pcid_flushes={flushes}\n"));
    let written = s.take_written(DATA, PAGE_SIZE).unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].address, DATA);
    assert_eq!(written[0].page.0[0].load(Ordering::Relaxed), 0x5a);
    assert_eq!(committed.0[0].load(Ordering::Relaxed), 0);
    assert!(s.take_written(DATA, PAGE_SIZE).unwrap().is_empty());
    let roundtrip = apic::cycles_ns(t.registers().r13);
    agent_base::domain::record(measure.as_ref(), "domain.syscall.roundtrip.ns", roundtrip);
    assert_eq!(t.run(), Err(Error::Finished));
    machine::print(format_args!(
        "domain-basic: fault=write present=false resumed=true fpu=ok int80=unsupported\n"
    ));

    let high = agent_base::diagnostics::supervisor_alias(&SUPERVISOR_PROBE);
    let mut denied = task(
        &s,
        symbols::DOMAIN_SAMPLE_READ,
        Registers {
            rsi: high,
            ..Registers::default()
        },
    );
    fault(denied.as_mut(), high, Access::Read, true);
    let mut readonly = task(
        &s,
        symbols::DOMAIN_SAMPLE_WRITE,
        Registers {
            rsi: CODE,
            ..Registers::default()
        },
    );
    fault(readonly.as_mut(), CODE, Access::Write, true);
    s.protect(DATA, PAGE_SIZE, Protection::Read).unwrap();
    let mut protected = task(
        &s,
        symbols::DOMAIN_SAMPLE_WRITE,
        Registers {
            rsi: DATA + 1,
            ..Registers::default()
        },
    );
    fault(protected.as_mut(), DATA + 1, Access::Write, true);
    s.protect(DATA, PAGE_SIZE, Protection::ReadWrite).unwrap();
    assert!(matches!(event(protected.as_mut()), Exit::Finished { .. }));
    let mut nx = s
        .clone()
        .execution(Registers {
            rip: DATA,
            rsp: STACK + 4096,
            ..Registers::default()
        })
        .unwrap();
    fault(nx.as_mut(), DATA, Access::Execute, true);
    let mut ud = task(&s, symbols::DOMAIN_SAMPLE_UD, Registers::default());
    assert_eq!(
        event(ud.as_mut()),
        Exit::Exception {
            vector: 6,
            error: 0
        }
    );
    machine::print(format_args!(
        "domain-basic: supervisor=denied rx_write=denied rw_execute=denied exception=6\n"
    ));

    let other = new_space(r);
    other
        .map(DATA, PAGE_SIZE, Protection::Read, &[0x39])
        .unwrap();
    assert_eq!((read_value(&s), read_value(&other)), (0x5a, 0x39));
    assert!(matches!(
        other.clone().execution(Registers {
            rip: u64::MAX,
            ..Registers::default()
        }),
        Err(Error::InvalidRegisters)
    ));
    other.destroy().unwrap();
    assert_eq!(other.read(DATA, &mut [0]), Err(Error::Destroyed));
    machine::print(format_args!("domain-basic: same_va first=90 second=57\n"));

    s.write(DATA, &[0]).unwrap();
    let mut spin = task(
        &s,
        symbols::DOMAIN_SAMPLE_SPIN,
        Registers {
            rsi: DATA,
            ..Registers::default()
        },
    );
    loop {
        assert_eq!(spin.run().unwrap(), Exit::Preempted);
        if spin.registers().rdi != 0 {
            break;
        }
    }
    let before = spin.registers().rdi;
    let ran = Arc::new(AtomicBool::new(false));
    let peer = ran.clone();
    let target = s.clone();
    let allocator = r.require::<Arc<dyn RegionPageAllocator>>().clone();
    r.require::<Arc<dyn Carriers>>()
        .dispatch(
            0,
            Box::new(move || {
                // Hold 128 KiB of independent region pages across an address-space update.
                let pages: alloc::vec::Vec<_> = (0..32).map(|_| allocator.zeroed()).collect();
                for (i, page) in pages.iter().enumerate() {
                    assert!(page.as_ptr().addr().is_multiple_of(PAGE_SIZE));
                    assert!(page.0.iter().all(|byte| byte.load(Ordering::Relaxed) == 0));
                    page.0[0].store(i as u8, Ordering::Relaxed);
                }
                for (i, page) in pages.iter().enumerate() {
                    assert_eq!(page.0[0].load(Ordering::Relaxed), i as u8);
                }
                target.write(DATA, &[1]).unwrap();
                peer.store(true, Ordering::Release);
            }),
        )
        .unwrap();
    carriers::run_until_idle();
    assert!(ran.load(Ordering::Acquire));
    machine::print(format_args!(
        "domain-basic: 32 aligned zero pages on carrier\n"
    ));
    assert!(matches!(event(spin.as_mut()),Exit::Finished{status} if status>=before));
    machine::print(format_args!(
        "domain-basic: preempted=true other_activity=ran resumed=true\n"
    ));

    let mut immediate = task(&s, symbols::DOMAIN_SAMPLE_FINISH, Registers::default());
    let now = LocalCpu.now_ns();
    assert_eq!(event(immediate.as_mut()), Exit::Finished { status: 0 });
    agent_base::domain::record(
        measure.as_ref(),
        "domain.enter_exit.ns",
        LocalCpu.now_ns() - now,
    );
    measure.enable(false);
    let batch = measure.drain(0, 2048);
    assert_eq!(batch.lost, 0);
    let sample = |kind| {
        batch
            .records
            .iter()
            .find(|r| r.kind == kind)
            .expect("domain measurement")
            .value
    };
    let (enter, syscall, pf) = (
        sample("domain.enter_exit.ns"),
        sample("domain.syscall.roundtrip.ns"),
        sample("domain.page_fault.ns"),
    );
    assert!(enter > 0 && syscall > 0 && pf > 0 && sample("domain.run.ns") > 0);
    machine::print(format_args!(
        "domain-basic: enter_exit_ns={enter} syscall_roundtrip_ns={syscall} page_fault_ns={pf}\ndomain-basic: ok\n"
    ));
}

pub(crate) fn multicore(r: &Registry) {
    assert_eq!(smp::count(), 4, "domain-smp requires --smp 4");
    // The comparison takes global frame snapshots. A finished AP carrier can
    // release its retired stack after run_until_idle returns on the BSP.
    shared_exec::run(r);
    let dispatcher = r.require::<Arc<dyn Carriers>>();
    let shared = new_space(r);
    shared
        .map(DATA, PAGE_SIZE, Protection::Read, &[0x42])
        .unwrap();
    let isolated = new_space(r);
    isolated
        .map(DATA, PAGE_SIZE, Protection::Read, &[0x17])
        .unwrap();
    let warmed = Arc::new(AtomicU32::new(0));
    let removed = Arc::new(AtomicBool::new(false));
    let faulted = Arc::new(AtomicU32::new(0));
    let migration = Arc::new(ThreadLock::new(None));

    for cpu in 1..4 {
        let mut t = task(
            &shared,
            symbols::DOMAIN_SAMPLE_SHARED,
            Registers {
                rsi: DATA,
                ..Registers::default()
            },
        );
        let (warmed, removed, faulted, migration) = (
            warmed.clone(),
            removed.clone(),
            faulted.clone(),
            migration.clone(),
        );
        dispatcher
            .dispatch(
                cpu,
                Box::new(move || {
                    assert_eq!(smp::current(), cpu);
                    let Exit::Syscall { number: 0x72, args } = event(t.as_mut()) else {
                        panic!("shared user page was not read");
                    };
                    assert_eq!(args[0], 0x42);
                    loop {
                        match t.run().unwrap() {
                            Exit::Preempted => {
                                if t.registers().r8 > 0 {
                                    warmed.fetch_or(1 << cpu, Ordering::Release);
                                }
                            }
                            Exit::PageFault {
                                address: DATA,
                                access: Access::Read,
                                present: false,
                            } => break,
                            exit => panic!("unexpected exit before shootdown: {exit:?}"),
                        }
                    }
                    let pc = t.registers().rip;
                    while !removed.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                    // Retry the identical instruction after CPU 0 has received every TLB ack.
                    fault(t.as_mut(), DATA, Access::Read, false);
                    assert_eq!(t.registers().rip, pc);
                    if cpu == 1 {
                        migration.with(|slot| *slot = Some(t));
                    }
                    faulted.fetch_or(1 << cpu, Ordering::Release);
                }),
            )
            .unwrap();
    }
    let until = LocalCpu.now_ns() + 5_000_000_000;
    while warmed.load(Ordering::Acquire) != 0b1110 {
        assert!(
            LocalCpu.now_ns() < until,
            "remote readers did not warm their translations"
        );
        core::hint::spin_loop();
    }
    assert_eq!(read_value(&isolated), 0x17);
    shared.unmap(DATA, PAGE_SIZE).unwrap();
    removed.store(true, Ordering::Release);
    carriers::run_until_idle();
    assert_eq!(faulted.load(Ordering::Acquire), 0b1110);
    for cpu in 1..4 {
        machine::print(format_args!(
            "domain-smp: cpu={cpu} old=66 after_unmap=fault present=false\n"
        ));
    }

    shared
        .map(DATA, PAGE_SIZE, Protection::Read, &[0x99])
        .unwrap();
    let mut saved = migration.with(|slot| slot.take().unwrap());
    let migrated = Arc::new(AtomicBool::new(false));
    let done = migrated.clone();
    dispatcher
        .dispatch(
            3,
            Box::new(move || {
                assert_eq!(smp::current(), 3);
                // XMM7 still holds the old byte; the retired load now reads the new mapping.
                assert_eq!(event(saved.as_mut()), Exit::Finished { status: 0x4299 });
                done.store(true, Ordering::Release);
            }),
        )
        .unwrap();
    carriers::run_until_idle();
    assert!(migrated.load(Ordering::Acquire));
    assert_eq!(read_value(&isolated), 0x17);
    assert_eq!(read_value(&shared), 0x99);
    threads::smp_witness(r);
    machine::print(format_args!(
        "domain-smp: migrated=1->3 fpu=66 remapped=153 isolated=23\ndomain-smp: ok\n"
    ));
}

pub(crate) fn linux_maps(r: &Registry) {
    agent_base::domain::mapping_stats::start();
    r.run("linux-compat");
    let stats = agent_base::domain::mapping_stats::finish();
    machine::print(format_args!(
        "tlb-counts invpcid_instructions={} full_invalidations={}\n",
        stats.invpcid_instructions, stats.full_invalidations
    ));
    machine::print(format_args!(
        "mapping-counts pages={} new_mapping_invalidations={} new_mapping_nmis={} spurious_resumed={}\n",
        stats.added_pages,
        stats.new_mapping_invalidations,
        stats.new_mapping_nmis,
        stats.spurious_resumed
    ));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("domain-basic", basic);
    r.scenario("domain-heap-pages", heap_pages::run);
    r.scenario("domain-scalar-returns", scalars::run);
    r.scenario("domain-preempt", preempt);
    r.scenario("domain-smp", multicore);
    r.scenario("bench-linux-mappings", linux_maps);
    cost::install(r);
    shared_exec::install(r);
    threads::install(r);
}
