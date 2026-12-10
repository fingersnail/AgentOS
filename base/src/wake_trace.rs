//! Diagnostic per-vCPU timeline in the same clock as activity ready intervals.
//! Stack tops identify live carriers. An address can be used by another carrier
//! only after the earlier carrier claimed its work and retired.
use crate::{
    apic::LocalCpu,
    machine, smp,
    sync::{IrqSpinLock, ThreadLock},
    wake,
};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use iface_platform::{Clock, Locked};

#[repr(u64)]
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Start = 1,
    Enqueue,
    Ipi,
    Hlt,
    Irq,
    Resume,
    Claim,
}
static ACTIVE: AtomicBool = AtomicBool::new(false);
type TraceRows = (Vec<[u64; 4]>, usize);
static QUEUE_ACTIVE: AtomicBool = AtomicBool::new(false);
static QUEUES: [ThreadLock<TraceRows>; smp::MAX_CPUS] =
    [const { ThreadLock::new((Vec::new(), 0)) }; smp::MAX_CPUS];
static ROWS: [IrqSpinLock<TraceRows>; smp::MAX_CPUS] =
    [const { crate::sync::irq_lock!((Vec::new(), 0), crate::wake::interrupt) }; smp::MAX_CPUS];
static STEAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static STEAL: [IrqSpinLock<TraceRows>; smp::MAX_CPUS] =
    [const { crate::sync::irq_lock!((Vec::new(), 0), crate::carriers::switch) }; smp::MAX_CPUS];

pub(crate) fn start_steal() {
    for row in &STEAL[..smp::count() as usize] {
        row.with(|state| state.0 = Vec::with_capacity(262144));
    }
    STEAL_ACTIVE.store(true, Ordering::Release);
}

// Take endpoint readings on the same guest clock as WAKELOG1. At publication
// the eventual claimant is unknown, so sample every possible destination.
fn sample_steal(ns: u64, mut targets: u32) {
    if ns == 0 || !STEAL_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    STEAL[smp::current() as usize].with(|(rows, lost)| {
        if !STEAL_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        while targets != 0 {
            let target = targets.trailing_zeros();
            targets &= targets - 1;
            if let Some(wait) = crate::kvm_wait::steal_ns(target) {
                if rows.len() < rows.capacity() {
                    rows.push([ns, u64::from(target), wait, 0]);
                } else {
                    *lost += 1;
                }
            }
        }
    });
}

pub(crate) fn ipi_stamp(targets: u32) -> u64 {
    let ns = stamp();
    sample_steal(ns, targets);
    ns
}

/// Pair each scheduler endpoint with the KVM counter for the CPU that claims
/// it. At Ready the claimant is unknown, so sample every online CPU there.
pub fn record_scheduler_steal(time_ns: u64, cpu: u32, kind: &str) {
    if !STEAL_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let targets = match kind {
        "activity.carrier.enter" => 1u32 << cpu,
        "activity.carrier.ready" => u32::MAX >> (32 - smp::count()),
        _ => return,
    };
    sample_steal(time_ns, targets);
}

/// The first scheduler to remove a movable carrier from its donor queue owns
/// it, even if preempted before the trampoline. Pinned carriers lack this row.
pub(crate) fn reserved(stack: usize, donor: usize) {
    if STEAL_ACTIVE.load(Ordering::Relaxed) {
        let ns = stamp();
        sample_steal(ns, u32::MAX >> (32 - smp::count()));
        if ns != 0 {
            push(
                &STEAL[smp::current() as usize],
                &STEAL_ACTIVE,
                [ns, stack as u64, donor as u64, 1],
            );
        }
    }
}

pub(crate) fn start_queues() {
    for row in &QUEUES[..smp::count() as usize] {
        row.with(|state| state.0 = Vec::with_capacity(32768));
    }
    QUEUE_ACTIVE.store(true, Ordering::Release);
}

/// Record the scheduler timestamp and producing CPU, even when notification
/// delivery happens later on a different CPU.
pub fn record_activity_queue(cpu: u32, ns: u64, activity: u128) {
    if QUEUE_ACTIVE.load(Ordering::Acquire) {
        push(
            &QUEUES[cpu as usize],
            &QUEUE_ACTIVE,
            [ns, activity as u64, (activity >> 64) as u64, 0],
        );
    }
}

/// The activity row is locked across the first executor grant. A claim cannot
/// precede this stamp. Keep the grant distinct from the earlier Ready record.
pub fn record_executor_binding(activity: u128) {
    record_executor_marker(activity, 1);
}

/// The Linux continuation is saved at the original tail-yield site. Measure
/// through the next real claim even if publishing Ready happens later.
pub fn record_executor_yield(activity: u128) {
    record_executor_marker(activity, 17);
}

fn record_executor_marker(activity: u128, kind: u64) {
    if QUEUE_ACTIVE.load(Ordering::Relaxed) {
        let cpu = smp::current() as usize;
        push(
            &QUEUES[cpu],
            &QUEUE_ACTIVE,
            [
                LocalCpu.now_ns(),
                activity as u64,
                (activity >> 64) as u64,
                kind,
            ],
        );
    }
}

pub(crate) fn start() {
    for row in &ROWS[..smp::count() as usize] {
        row.with(|state| state.0 = Vec::with_capacity(131072));
    }
    ACTIVE.store(true, Ordering::Release);
    mark(Kind::Start, parked_mask().into(), 0);
}

fn parked_mask() -> u32 {
    (0..smp::count()).fold(0, |mask, cpu| mask | (u32::from(wake::halted(cpu)) << cpu))
}

pub(crate) fn enqueue(target: u32, stack: usize) {
    if ACTIVE.load(Ordering::Relaxed) {
        mark(
            Kind::Enqueue,
            stack as u64,
            u64::from(parked_mask()) << 32 | u64::from(target),
        );
    }
}

pub(crate) fn stamp() -> u64 {
    if ACTIVE.load(Ordering::Acquire) {
        LocalCpu.now_ns()
    } else {
        0
    }
}

pub(crate) fn mark(kind: Kind, a: u64, b: u64) {
    let ns = stamp();
    if ns != 0 && STEAL_ACTIVE.load(Ordering::Relaxed) {
        let targets = match kind {
            Kind::Enqueue | Kind::Claim => u32::MAX >> (32 - smp::count()),
            Kind::Ipi => a as u32,
            _ => 1 << smp::current(),
        };
        sample_steal(ns, targets);
    }
    at(ns, kind, a, b);
}

pub(crate) fn at(ns: u64, kind: Kind, a: u64, b: u64) {
    if ns == 0 {
        return;
    }
    push(
        &ROWS[smp::current() as usize],
        &ACTIVE,
        [ns, kind as u64, a, b],
    );
}

fn push(row: &impl Locked<TraceRows>, active: &AtomicBool, value: [u64; 4]) {
    row.with(|(events, lost)| {
        if !active.load(Ordering::Relaxed) {
            return;
        }
        if events.len() == events.capacity() {
            *lost += 1;
        } else {
            events.push(value);
        }
    });
}

pub(crate) fn finish() {
    if !ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let stop = LocalCpu.now_ns();
    let queues = QUEUE_ACTIVE.swap(false, Ordering::AcqRel);
    let steal = STEAL_ACTIVE.swap(false, Ordering::AcqRel);
    dump(&ROWS[..], 0xea, *b"WAKELOG1", stop);
    if queues {
        dump(&QUEUES[..], 0xeb, *b"RDYQUE01", stop);
    }
    if steal {
        dump(&STEAL[..], 0xec, *b"WKSTEAL1", stop);
    }
}

fn dump(rows: &[impl Locked<TraceRows>], port: u16, magic: [u8; 8], stop: u64) {
    let magic = u64::from_le_bytes(magic);
    for cpu in 0..smp::count() as usize {
        let (events, lost) = rows[cpu].with(core::mem::take);
        machine::debug_words(
            port,
            &[[magic, cpu as u64, events.len() as u64, lost as u64]],
        );
        machine::debug_words(port, &events);
    }
    machine::debug_words(port, &[[magic, u64::MAX, stop, 0]]);
}
