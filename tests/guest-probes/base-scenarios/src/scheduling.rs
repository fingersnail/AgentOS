use crate::samples::{Clock, collect};
use agent_assembly::Registry;
use agent_base::{
    apic,
    carriers::{self, Event},
    wake,
};
use alloc::{boxed::Box, sync::Arc};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::*},
};
use iface_platform::Carriers;

const TARGET: u32 = 1;

pub fn idle(r: &Registry) {
    let hz = apic::timer_rates_hz().0;
    collect(r, || {
        while !wake::in_hlt(TARGET) {
            spin_loop();
        }
        let before = apic::timer_interrupts(TARGET);
        let end = apic::tsc() + hz;
        while apic::tsc() < end {
            spin_loop();
        }
        [apic::timer_interrupts(TARGET) - before]
    });
}

pub fn halt(r: &Registry) {
    static EVENT: Event = Event::new();
    static READY: AtomicU64 = AtomicU64::new(0);
    static ENTRY: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    r.require::<Arc<dyn Carriers>>()
        .dispatch(
            TARGET,
            Box::new(|| {
                loop {
                    let generation = EVENT.generation();
                    READY.fetch_add(1, Release);
                    if STOP.load(Acquire) {
                        return;
                    }
                    EVENT.wait(generation);
                    ENTRY.store(apic::tsc(), Release);
                }
            }),
        )
        .unwrap();
    let clock = Clock::calibrate();
    let quiet = apic::timer_rates_hz().0 / 50_000;
    let mut sequence = 0;
    collect(r, || {
        sequence += 1;
        while READY.load(Acquire) != sequence {
            spin_loop();
        }
        // Allow time for the advertised STI;HLT to retire. Restart the
        // settling interval if another timer or device takes the CPU out.
        loop {
            while !wake::in_hlt(TARGET) {
                spin_loop();
            }
            let end = apic::tsc() + quiet;
            while apic::tsc() < end && wake::in_hlt(TARGET) {
                spin_loop();
            }
            if wake::in_hlt(TARGET) {
                break;
            }
        }
        let start = apic::tsc();
        assert_eq!(EVENT.signal_waiters(), 1);
        let end = loop {
            let t = ENTRY.load(Acquire);
            if t >= start {
                break t;
            }
            spin_loop();
        };
        [clock.elapsed(start, end)]
    });
    STOP.store(true, Release);
    EVENT.signal();
    carriers::run_until_idle();
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-halt", halt);
    r.scenario("m8-idle", idle);
}
