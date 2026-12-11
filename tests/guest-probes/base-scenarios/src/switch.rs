use crate::samples::{self, Clock};
use agent_assembly::Registry;
use agent_base::{
    apic::{self, Ipi},
    carriers,
    sync::ThreadLock,
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use iface_platform::{Carriers, Locked};

const CPU: u32 = 1;
struct Exchange {
    ready: AtomicBool,
    sent: AtomicUsize,
    seen: AtomicUsize,
    start: AtomicU64,
    times: Vec<AtomicU64>,
    saves: Vec<AtomicU64>,
}

// Keep the delivery worker off CPU while the hardware accepts each IPI.
// The complete backlog must then run on the reserved worker in one CPU lane.
fn check_delivery() {
    use iface_platform::Interrupt;
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    fn callback(irq: Interrupt) {
        assert!(carriers::on_interrupt_worker());
        assert_eq!(irq.cpu, CPU);
        RUNS.fetch_add(1, Release);
    }
    let source = Ipi::register(callback).unwrap();
    ThreadLock::new(()).with(|_| {
        for n in 1..=64 {
            source.send(CPU).unwrap();
            while source.receipts() != n {
                core::hint::spin_loop();
            }
        }
        assert_eq!(RUNS.load(Acquire), 0);
    });
    while RUNS.load(Acquire) < 64 {
        carriers::yield_now();
    }
    assert_eq!(RUNS.load(Acquire), 64);
}

pub fn run(r: &Registry) {
    let service = r.require::<Arc<dyn Carriers>>();
    samples::record_on(r, CPU, |rows| {
        let count = rows.len();
        let pair = Arc::new(Exchange {
            ready: AtomicBool::new(false),
            sent: AtomicUsize::new(0),
            seen: AtomicUsize::new(0),
            start: AtomicU64::new(0),
            times: (0..count).map(|_| AtomicU64::new(0)).collect(),
            saves: (0..count).map(|_| AtomicU64::new(0)).collect(),
        });
        let reader = pair.clone();
        service
            .dispatch(
                CPU,
                Box::new(move || {
                    let clock = Clock::calibrate();
                    reader.ready.store(true, Release);
                    for i in 0..count {
                        loop {
                            carriers::yield_now();
                            let end = apic::tsc();
                            if reader.sent.load(Acquire) == i + 1 {
                                let elapsed = clock.elapsed(reader.start.load(Relaxed), end);
                                reader.times[i].store(elapsed, Relaxed);
                                reader.seen.store(i + 1, Release);
                                break;
                            }
                        }
                    }
                }),
            )
            .unwrap();
        let sender = pair.clone();
        service
            .dispatch(
                CPU,
                Box::new(move || {
                    while !sender.ready.load(Acquire) {
                        carriers::yield_now();
                    }
                    for i in 0..count {
                        sender.start.store(apic::tsc(), Relaxed);
                        sender.sent.store(i + 1, Release);
                        while sender.seen.load(Acquire) != i + 1 {
                            carriers::yield_now();
                        }
                    }
                    // Same CPU and carrier, real interrupt with IF enabled. An ordinary
                    // thread lock pins this section against scheduler preemption.
                    check_delivery();
                    let irq = Ipi::echo().unwrap();
                    let pin = ThreadLock::new(());
                    for value in &sender.saves {
                        pin.with(|_| {
                            let old = irq.receipts();
                            let saves = irq.fpu_saves();
                            irq.send(CPU).unwrap();
                            while irq.receipts() == old {
                                core::hint::spin_loop();
                            }
                            value.store(irq.fpu_saves() - saves, Relaxed);
                        });
                    }
                }),
            )
            .unwrap();
        carriers::run_until_idle();
        assert_eq!(pair.seen.load(Acquire), count);
        for (i, row) in rows.iter_mut().enumerate() {
            *row = [pair.times[i].load(Relaxed), pair.saves[i].load(Relaxed)];
        }
    });
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-switch", run);
}
