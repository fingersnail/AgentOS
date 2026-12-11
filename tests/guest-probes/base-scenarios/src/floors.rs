use crate::samples::{Clock, collect};
use agent_assembly::Registry;
use agent_base::{apic::Ipi, carriers, virtio::Doorbell};
use alloc::{boxed::Box, sync::Arc};
use core::{
    hint::black_box,
    sync::atomic::{AtomicBool, Ordering::*},
};
use iface_platform::Carriers;

pub fn vmexit(r: &Registry) {
    let clock = Clock::calibrate();
    collect(r, || {
        [clock.measure(|| {
            black_box(core::arch::x86_64::__cpuid(black_box(0)));
        })]
    });
}

pub fn virtio(r: &Registry) {
    let tx = *r.require::<Doorbell>();
    let clock = Clock::calibrate();
    collect(r, || [clock.measure(|| tx.ring())]);
}

pub fn ipi(r: &Registry) {
    // Keep the echo target running. A halt exit is measured separately.
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static DONE: AtomicBool = AtomicBool::new(false);
    let ping = Ipi::echo().unwrap();
    r.require::<Arc<dyn Carriers>>()
        .dispatch(
            1,
            Box::new(|| {
                RUNNING.store(true, Release);
                while !DONE.load(Acquire) {
                    core::hint::spin_loop();
                }
            }),
        )
        .unwrap();
    while !RUNNING.load(Acquire) {
        core::hint::spin_loop();
    }
    let clock = Clock::calibrate();
    collect(r, || {
        let old = ping.receipts();
        [clock.measure(|| {
            ping.send(1).unwrap();
            while ping.receipts() == old {
                core::hint::spin_loop();
            }
        })]
    });
    DONE.store(true, Release);
    carriers::run_until_idle();
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-floor-vmexit", vmexit);
    r.scenario("m8-floor-ipi", ipi);
    r.scenario("m8-floor-virtio", virtio);
}
