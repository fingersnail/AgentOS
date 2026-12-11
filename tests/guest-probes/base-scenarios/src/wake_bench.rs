//! One publisher, one stamped carrier. The pre-HLT gate holds the otherwise
//! very short idle transition open so the producer can select it reproducibly.
use agent_base::{
    apic::{self, LocalCpu},
    carriers, diagnostics, machine, smp, wake,
};
use alloc::{boxed::Box, vec::Vec};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::*},
};
use iface_platform::{Carriers, Clock, Interrupt, Interrupts, Locked, TimerMode};

const SAMPLES: usize = 128;
static READY: AtomicBool = AtomicBool::new(false);
static RELEASE: AtomicBool = AtomicBool::new(false);
static PUBLISHED: AtomicU64 = AtomicU64::new(0);
static PARKED_AT_PUBLISH: AtomicBool = AtomicBool::new(false);
static ENTRY: AtomicU64 = AtomicU64::new(0);
static TIMER: AtomicBool = AtomicBool::new(false);
fn submit(cpu: u32) {
    fn stamp(cpu: u32) {
        PARKED_AT_PUBLISH.store(wake::halted(cpu), Relaxed);
        PUBLISHED.store(apic::tsc(), Release);
    }
    diagnostics::dispatch_observed(cpu, Box::new(|| ENTRY.store(apic::tsc(), Release)), stamp)
        .unwrap();
}

fn timer(interrupt: Interrupt) {
    if interrupt.vector == apic::TIMER_VECTOR && TIMER.swap(false, AcqRel) {
        submit(0);
    }
}

fn until(mut ready: impl FnMut() -> bool) {
    let start = apic::tsc();
    while !ready() {
        assert!(
            apic::tsc() - start < apic::timer_rates_hz().0 * 3,
            "wake probe timed out"
        );
        spin_loop();
    }
}

fn prepare_remote(cpu: u32, state: &str) {
    match state {
        "running" => {
            RELEASE.store(false, Relaxed);
            LocalCpu
                .dispatch(
                    cpu,
                    Box::new(|| {
                        READY.store(true, Release);
                        while !RELEASE.load(Acquire) {
                            spin_loop();
                        }
                    }),
                )
                .unwrap();
            until(|| READY.load(Acquire));
        }
        "idle" => {
            diagnostics::arm_idle_pause(cpu);
            // This is a control interrupt, outside the measurement interval.
            diagnostics::send_wake(1 << cpu);
            until(diagnostics::idle_paused);
        }
        _ => {
            let quiet = apic::timer_rates_hz().0 / 4000;
            let mut last = apic::tsc();
            let mut count = wake::counts(cpu).halts.get();
            until(|| {
                let current = wake::counts(cpu).halts.get();
                if !wake::halted(cpu) || current != count {
                    last = apic::tsc();
                    count = current;
                }
                apic::tsc() - last >= quiet
            });
        }
    }
}

fn local_trial(state: &str) {
    if state == "running" {
        submit(0);
        carriers::yield_now();
    } else {
        // A single vCPU has no remote producer. A local timer delivers the
        // notification to a polling or halted boot carrier in these two cases.
        diagnostics::arm_timer_observation(0);
        TIMER.store(true, Release);
        LocalCpu.arm(0, 500_000, TimerMode::OneShot).unwrap();
        if state == "halted" {
            carriers::idle_until(|| ENTRY.load(Acquire) != 0);
        } else {
            // A one-shot deadline leaves no later tick to switch from this
            // polling carrier to the job submitted by the interrupt worker.
            until(|| {
                carriers::yield_to_ready();
                ENTRY.load(Acquire) != 0
            });
        }
    }
}

fn check_busy_target() {
    // The first carrier cannot return until the second runs. With its public
    // timer disarmed, only the private reschedule check can service an elided
    // IPI on this busy target.
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static RESUMED: AtomicBool = AtomicBool::new(false);
    LocalCpu
        .dispatch(
            1,
            Box::new(|| {
                LocalCpu.disarm(1).unwrap();
                ACTIVE.store(true, Release);
                until(|| RESUMED.load(Acquire));
                LocalCpu.arm(1, 2_000_000, TimerMode::Periodic).unwrap();
            }),
        )
        .unwrap();
    until(|| ACTIVE.load(Acquire));
    LocalCpu
        .dispatch(1, Box::new(|| RESUMED.store(true, Release)))
        .unwrap();
    carriers::run_until_idle();
    machine::print(format_args!("wake-busy-disarmed: ok\n"));
}

pub(crate) fn idle(_: &agent_assembly::Registry) {
    // The host samples ten complete seconds after the marker. Leave enough
    // time on either side for serial delivery and the last process sample.
    let stop = LocalCpu.now_ns() + 12_000_000_000;
    machine::print(format_args!(
        "bench-carrier-idle: begin {}\n",
        wake::configured()
    ));
    carriers::idle_until(|| LocalCpu.now_ns() >= stop);
    machine::print(format_args!("bench-carrier-idle: ok\n"));
}

pub(crate) fn run(_: &agent_assembly::Registry) {
    let n = smp::count();
    if n == 1 {
        apic::observe_timer(timer).unwrap();
    }
    let steal = || {
        (0..n)
            .map(|cpu| carriers::target_steal_ns(cpu).unwrap_or(0))
            .sum::<u64>()
    };
    for state in ["running", "idle", "halted"] {
        let mut samples = Vec::with_capacity(SAMPLES);
        let window_start = apic::tsc();
        let steal_start = steal();
        let mut rejected = 0;
        while samples.len() < SAMPLES {
            let i = samples.len();
            let cpu = if n == 1 { 0 } else { 1 + i as u32 % (n - 1) };
            let target = wake::counts(cpu);
            let sender = wake::counts(0);
            READY.store(false, Relaxed);
            ENTRY.store(0, Relaxed);
            PUBLISHED.store(0, Relaxed);
            let before_setup = target.halts.get();
            if n > 1 {
                prepare_remote(cpu, state);
            }
            let sent = sender.remote.get();
            let local = sender.local.get();
            let halts = target.halts.get();
            let stolen = steal();
            if n == 1 {
                local_trial(state);
            } else {
                submit(cpu);
                if state == "idle" {
                    diagnostics::release_idle_pause();
                } else {
                    RELEASE.store(true, Release);
                }
            }
            until(|| ENTRY.load(Acquire) != 0);
            let halted_at_request = if n == 1 && state != "running" {
                diagnostics::timer_arrived_halted(0)
            } else {
                PARKED_AT_PUBLISH.load(Relaxed)
            };
            // An intervening scheduler interrupt can change the selected state
            // while the producer obtains a stack. Classify at queue publication.
            if halted_at_request != (state == "halted") {
                rejected += 1;
                assert!(rejected <= SAMPLES * 4, "target state did not stabilize");
                carriers::run_until_idle();
                continue;
            }
            let elapsed = ENTRY
                .load(Acquire)
                .checked_sub(PUBLISHED.load(Acquire))
                .expect("unsynchronized TSC");
            samples.push((
                cpu,
                apic::cycles_ns(elapsed),
                sender.remote.get() - sent,
                sender.local.get() - local,
                target.halts.get() - halts,
                halts - before_setup,
                halted_at_request,
                steal() - stolen,
            ));
            carriers::run_until_idle();
        }
        let window_ns = apic::cycles_ns(apic::tsc() - window_start);
        let window_steal = steal() - steal_start;
        machine::print(format_args!("wake-rejected {state} {rejected}\n"));
        machine::print(format_args!(
            "wake-window {state} {window_ns} {window_steal}\n"
        ));
        for (cpu, ns, remote, local, halts, setup_halts, parked, stolen) in samples {
            machine::print(format_args!(
                "wake-sample {state} {cpu} {ns} {remote} {local} {halts} {setup_halts} {} {stolen}\n",
                u8::from(parked)
            ));
        }
    }
    if n > 1 && wake::elision_enabled() {
        check_busy_target();
    }
    if n > 2 {
        // One control-vector delivery to each secondary, independent of carrier
        // admission. This exercises a multi-bit mask even on a quiet guest.
        let before: Vec<_> = (1..n).map(|cpu| wake::counts(cpu).received.get()).collect();
        let mask = u32::MAX >> (32 - n) & !1;
        let first = wake::totals();
        diagnostics::send_wake(mask);
        until(|| {
            (1..n)
                .zip(&before)
                .all(|(cpu, old)| wake::counts(cpu).received.get() > *old)
        });
        let last = wake::totals();
        for ((name, start), stop) in wake::METRICS.iter().zip(first).zip(last) {
            machine::print(format_args!("wake-multicast {name} {}\n", stop - start));
        }
    }
    machine::print(format_args!("bench-carrier-wake: ok\n"));
}

/// Snapshot at the canonical serial boundaries. Print after the host resumes
/// the VM and acknowledges the end, outside the measured interval.
pub(crate) struct WindowSerial;
enum Window {
    Idle,
    AwaitBegin,
    Measuring(u64, wake::Totals),
    Complete(u64, wake::Totals),
}
static WINDOW: agent_base::sync::ThreadLock<Window> =
    agent_base::sync::ThreadLock::new(Window::Idle);

impl iface_serial::SerialDevice for WindowSerial {
    fn write(&self, bytes: &[u8]) -> Result<(), iface_serial::SerialError> {
        match bytes {
            b"q2-window begin\n" => WINDOW.with(|v| *v = Window::AwaitBegin),
            b"q2-window end\n" => WINDOW.with(|v| {
                if let Window::Measuring(start, first) = v {
                    let elapsed = apic::cycles_ns(apic::tsc() - *start);
                    let mut counts = wake::totals();
                    for (last, before) in counts.iter_mut().zip(first) {
                        *last -= *before;
                    }
                    *v = Window::Complete(elapsed, counts);
                }
            }),
            _ => {}
        }
        machine::Serial.write(bytes)
    }

    fn try_read(&self) -> Result<Option<u8>, iface_serial::SerialError> {
        let byte = machine::Serial.try_read()?;
        if byte == Some(b'B') {
            WINDOW.with(|v| {
                if matches!(v, Window::AwaitBegin) {
                    *v = Window::Measuring(apic::tsc(), wake::totals());
                }
            });
        } else if byte == Some(b'E') {
            let window = WINDOW.with(|v| core::mem::replace(v, Window::Idle));
            if let Window::Complete(ns, counts) = window {
                machine::print(format_args!("base-profile wake wall {ns} 0\n"));
                machine::print(format_args!(
                    "base-profile wake wake-options {} 0\n",
                    wake::configured()
                ));
                for (name, count) in wake::METRICS.iter().zip(counts) {
                    machine::print(format_args!("base-profile wake {name} {count} 0\n"));
                }
            }
        }
        Ok(byte)
    }
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("bench-carrier-wake", run);
    r.scenario("bench-carrier-idle", idle);
}
