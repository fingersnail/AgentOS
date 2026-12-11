use agent_base::{
    apic::{LocalCpu, TIMER_VECTOR},
    carriers,
    entropy::HardwareEntropy,
    machine,
    platform::*,
};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicU32, Ordering};

static TICKS: AtomicU32 = AtomicU32::new(0);
fn timer_tick(irq: Interrupt) {
    if irq.cpu != 0 {
        return;
    }
    assert_eq!(irq.vector, TIMER_VECTOR);
    TICKS.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn run(_: &agent_assembly::Registry) {
    LocalCpu.disarm(0).unwrap();
    LocalCpu.register(TIMER_VECTOR, timer_tick).unwrap();
    let entries = agent_base::apic::timer_interrupts(0);
    LocalCpu.arm(0, 1_000_000, TimerMode::OneShot).unwrap();
    let start = LocalCpu.now_ns();
    // The acknowledged IRQ queues a callback on this CPU's reserved worker.
    // With the periodic quantum disarmed, the boot carrier must let it run.
    while TICKS.load(Ordering::Relaxed) == 0 {
        assert!(
            LocalCpu.now_ns() - start < 1_000_000_000,
            "one-shot not delivered"
        );
        carriers::yield_to_ready();
    }
    let fired = LocalCpu.now_ns();
    assert!(agent_base::apic::timer_interrupts(0) > entries);
    machine::print(format_args!("irq: cpu=0 vector={TIMER_VECTOR}\n"));
    while LocalCpu.now_ns() - fired < 5_000_000 {
        carriers::yield_to_ready();
    }
    assert_eq!(TICKS.load(Ordering::Relaxed), 1, "one-shot count");

    // The wake source can replace or cancel its deadline without invoking the
    // registered quantum callback, even when periodic preemption is disarmed.
    use core::sync::atomic::AtomicU64;
    static FIRED: AtomicU64 = AtomicU64::new(0);
    LocalCpu.disarm(0).unwrap();
    agent_base::apic::observe_timer(|irq| {
        if irq.cpu == 0 && irq.vector == TIMER_VECTOR {
            let _ =
                FIRED.compare_exchange(0, LocalCpu.now_ns(), Ordering::Release, Ordering::Relaxed);
        }
    })
    .unwrap();
    let now = LocalCpu.now_ns();
    let due = now + 4_000_000;
    agent_base::diagnostics::without_interrupts(|| {
        LocalCpu.wake_at(0, now + 2_000_000).unwrap();
        LocalCpu.wake_at(0, due).unwrap();
    });
    while FIRED.load(Ordering::Acquire) == 0 {
        assert!(LocalCpu.now_ns() < due + 1_000_000_000);
        carriers::yield_to_ready();
    }
    assert!(FIRED.load(Ordering::Acquire) >= due);
    FIRED.store(0, Ordering::Release);
    let cancel = LocalCpu.now_ns() + 2_000_000;
    agent_base::diagnostics::without_interrupts(|| {
        LocalCpu.wake_at(0, cancel).unwrap();
        LocalCpu.wake_at(0, u64::MAX).unwrap();
    });
    while LocalCpu.now_ns() < cancel + 1_000_000 {
        carriers::yield_to_ready();
    }
    assert_eq!(FIRED.load(Ordering::Acquire), 0);
    assert_eq!(TICKS.load(Ordering::Relaxed), 1);

    deferred_poll_with_full_queue();
    wait_after_unlock();

    let turn = Arc::new(AtomicU32::new(0));
    LocalCpu.arm(0, 1_000_000, TimerMode::Periodic).unwrap();
    for parity in [0, 1] {
        let turn = turn.clone();
        LocalCpu
            .dispatch(
                0,
                Box::new(move || {
                    for round in 0..3 {
                        let expected = 2 * round + parity;
                        // Only a timer interrupt can remove a spinning worker from CPU.
                        while turn.load(Ordering::Acquire) != expected {
                            core::hint::spin_loop();
                        }
                        machine::print(format_args!("carrier: worker={parity} round={round}\n"));
                        turn.store(expected + 1, Ordering::Release);
                    }
                }),
            )
            .unwrap();
    }
    carriers::run_until_idle();
    assert_eq!(turn.load(Ordering::Acquire), 6);
    assert!(TICKS.load(Ordering::Relaxed) > 1);
    // Retired jobs release their slot and guarded stack. Dispatch more new
    // steps than can fit simultaneously to exercise reclamation.
    for _ in 0..40 {
        LocalCpu.dispatch(0, Box::new(|| {})).unwrap();
        carriers::run_until_idle();
    }
    let mut random = [0; 17];
    HardwareEntropy.fill_hardware(&mut random).expect("RDRAND");
    machine::print(format_args!("carriers: ok\n"));
}

/// With CPU 0's quantum disabled, its boot carrier is the only possible
/// producer. It observes the registration only after the consumer parks.
fn wait_after_unlock() {
    static READY: agent_base::sync::ThreadLock<bool> = agent_base::sync::ThreadLock::new(false);
    static EVENT: carriers::Event = carriers::Event::new();
    static WAITS: AtomicU32 = AtomicU32::new(0);
    static RESUMED: AtomicU32 = AtomicU32::new(0);
    LocalCpu
        .dispatch(
            0,
            Box::new(|| {
                assert_eq!(agent_base::smp::current(), 0);
                loop {
                    let generation = EVENT.generation();
                    if READY.with(|ready| *ready) {
                        break;
                    }
                    WAITS.fetch_add(1, Ordering::Relaxed);
                    assert!(EVENT.wait(generation));
                    RESUMED.fetch_add(1, Ordering::Relaxed);
                }
            }),
        )
        .unwrap();
    carriers::idle_until(|| EVENT.waiting_on(0));
    READY.with(|ready| *ready = true);
    let woken = EVENT.signal_waiters();
    carriers::run_until_idle();
    let waits = WAITS.load(Ordering::Relaxed);
    let resumed = RESUMED.load(Ordering::Relaxed);
    assert_eq!((waits, woken, resumed), (1, 1, 1));
    machine::print(format_args!(
        "same-cpu wait: cpu=0 waits={waits} woken={woken} resumed={resumed}\n"
    ));
}

/// A Busy submitter can hand work to the interrupt worker with the timer off,
/// even when all ordinary carriers need that work to finish.
fn deferred_poll_with_full_queue() {
    static RELEASE: carriers::Event = carriers::Event::new();
    static POLLS: AtomicU32 = AtomicU32::new(0);
    let retry = agent_base::apic::DeferredPoll::register(|| {
        POLLS.fetch_add(1, Ordering::Relaxed);
        RELEASE.signal();
    })
    .unwrap();
    let seen = RELEASE.generation();
    agent_base::diagnostics::without_interrupts(|| {
        loop {
            let waiter = Box::new(move || {
                while RELEASE.generation() == seen {
                    RELEASE.wait(seen);
                }
            });
            match LocalCpu.dispatch(0, waiter) {
                Ok(()) => {}
                Err(PlatformError::Busy) => break,
                Err(error) => panic!("dispatch on CPU 0: {error:?}"),
            }
        }
        retry.schedule();
        retry.schedule();
    });
    carriers::run_until_idle();
    assert_eq!(POLLS.load(Ordering::Relaxed), 1);
}

/// Every ordinary slot on CPU 1 is held by a sleeping pinned job. A movable
/// job must still be able to run on another CPU before those waiters are freed.
pub(super) fn movable_with_full_preferred_cpu() {
    static RELEASE: carriers::Event = carriers::Event::new();
    let seen = RELEASE.generation();
    let started = Arc::new(AtomicU32::new(0));
    let mut submitted = 0;
    let until = LocalCpu.now_ns() + 10_000_000_000;
    while submitted < carriers::CAPACITY as u32 {
        let started = started.clone();
        let job = Box::new(move || {
            started.fetch_add(1, Ordering::Release);
            while RELEASE.generation() == seen {
                RELEASE.wait(seen);
            }
        });
        match LocalCpu.dispatch(1, job) {
            Ok(()) => submitted += 1,
            Err(PlatformError::Busy) => {
                // An earlier job may have returned while CPU 1 still owns its retiring stack.
                assert!(LocalCpu.now_ns() < until, "only {submitted} pinned jobs fit");
                carriers::yield_to_ready();
            }
            Err(error) => panic!("fill pinned slots: {error:?}"),
        }
    }
    let until = LocalCpu.now_ns() + 10_000_000_000;
    while started.load(Ordering::Acquire) != submitted || !agent_base::wake::halted(1) {
        assert!(LocalCpu.now_ns() < until, "pinned jobs did not park");
        carriers::yield_to_ready();
    }
    let ran = Arc::new(AtomicU32::new(u32::MAX));
    let recorded = ran.clone();
    let result = LocalCpu.dispatch_any(1, Box::new(move || {
        recorded.store(agent_base::smp::current(), Ordering::Release);
    }));
    if result.is_ok() {
        let until = LocalCpu.now_ns() + 10_000_000_000;
        while ran.load(Ordering::Acquire) == u32::MAX && LocalCpu.now_ns() < until {
            carriers::yield_to_ready();
        }
    }
    let cpu = ran.load(Ordering::Acquire);
    RELEASE.signal();
    carriers::run_until_idle();
    assert!(result.is_ok() && cpu != 1 && cpu != u32::MAX, "movable submission {result:?} on CPU {cpu}");
    machine::print(format_args!("full preferred CPU: {submitted} parked on 1, movable ran on {cpu}\n"));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("carriers", run);
}
