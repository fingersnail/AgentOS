//! Scheduler notifications and the final work check before each guest HLT.
#[cfg(feature = "workload-trace")]
use crate::wake_trace::{self, Kind};
use crate::{apic, carriers, kvm_wait, smp};
use core::{
    arch::asm,
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::*},
};
use iface_platform::BootConfig;

const RUNNING: u8 = 0;
const ARMING: u8 = 1;
const IN_HLT: u8 = 2;
const POLL: u8 = 1;
const ELIDE: u8 = 2;
const MULTICAST: u8 = 4;
const OWNER_YIELD: u8 = 8;
static OPTIONS: AtomicU8 = AtomicU8::new(0);

pub(crate) fn configure(config: &dyn BootConfig) {
    // Only SMP guests have a lock owner on another vCPU to yield to.
    let mut flags = if smp::count() > 1 { OWNER_YIELD } else { 0 };
    for (key, bit) in [
        ("BASE_IDLE_POLL", POLL),
        ("BASE_IPI_ELIDE", ELIDE),
        ("BASE_PV_IPI", MULTICAST),
        ("BASE_LOCK_YIELD", OWNER_YIELD),
    ] {
        match config.get(key) {
            Some("1") => flags |= bit,
            Some("0") => flags &= !bit,
            None => {}
            _ => panic!("invalid {key}, expected 0 or 1"),
        }
    }
    if flags & ELIDE != 0 && smp::count() > 1 {
        apic::enable_scheduler_checks();
    }
    OPTIONS.store(flags, Release);
}

pub(crate) fn owner_yield_enabled() -> bool {
    OPTIONS.load(Relaxed) & OWNER_YIELD != 0
}

pub fn configured() -> u8 {
    OPTIONS.load(Acquire)
}

pub fn elision_enabled() -> bool {
    configured() & ELIDE != 0
}

// Statistics are absent from production CPU rows. The parked and requested
// flags below are scheduler state and are present in every build.
pub struct Counter {
    #[cfg(feature = "diagnostics")]
    value: core::sync::atomic::AtomicU64,
}

impl Counter {
    const ZERO: Self = Self {
        #[cfg(feature = "diagnostics")]
        value: core::sync::atomic::AtomicU64::new(0),
    };
    #[inline]
    fn add(&self, _value: u64) {
        #[cfg(feature = "diagnostics")]
        self.value.fetch_add(_value, Relaxed);
    }
    #[cfg(feature = "diagnostics")]
    pub fn get(&self) -> u64 {
        self.value.load(Relaxed)
    }
}

#[repr(align(64))]
pub struct Counts {
    pub remote: Counter,
    pub local: Counter,
    pub received: Counter,
    pub halts: Counter,
    elided: Counter,
    polls: Counter,
    hits: Counter,
    pv_batches: Counter,
    pv_targets: Counter,
    pv_fallbacks: Counter,
    #[cfg(feature = "diagnostics")]
    owner_yields: Counter,
    poll_us: AtomicU8,
    parked: AtomicU8,
    requested: AtomicBool,
    preempt: AtomicBool,
}

static COUNTS: [Counts; smp::MAX_CPUS] = [const {
    Counts {
        remote: Counter::ZERO,
        local: Counter::ZERO,
        received: Counter::ZERO,
        halts: Counter::ZERO,
        elided: Counter::ZERO,
        polls: Counter::ZERO,
        hits: Counter::ZERO,
        pv_batches: Counter::ZERO,
        pv_targets: Counter::ZERO,
        pv_fallbacks: Counter::ZERO,
        #[cfg(feature = "diagnostics")]
        owner_yields: Counter::ZERO,
        poll_us: AtomicU8::new(2),
        parked: AtomicU8::new(RUNNING),
        requested: AtomicBool::new(false),
        preempt: AtomicBool::new(false),
    }
}; smp::MAX_CPUS];

pub fn counts(cpu: u32) -> &'static Counts {
    &COUNTS[cpu as usize]
}

// The request and parked flags belong to the same target CPU. The publisher
// touches both and idle already has this cache line. Switching on one CPU
// must not invalidate the request observed by unrelated idle CPUs.
pub(crate) fn request_carrier(cpu: u32) -> bool {
    !counts(cpu).requested.swap(true, SeqCst)
}

pub(crate) fn clear_carrier_request(cpu: u32) {
    let requested = &counts(cpu).requested;
    if requested.load(Relaxed) {
        // The scheduler checks the event generations immediately afterwards.
        // A racing publisher must either be seen there or leave a request set.
        requested.store(false, SeqCst);
    }
}

pub(crate) fn carrier_requested(cpu: u32) -> bool {
    counts(cpu).requested.load(SeqCst)
}

/// Bring an online CPU out of user execution, or have its next domain entry
/// return `Exit::Preempted` before executing a user instruction. Requests
/// may share one return to the kernel. Safe with interrupts masked or locks
/// held, even when every carrier slot is occupied. An offline CPU is ignored.
pub fn preempt(cpu: iface_platform::CpuId) {
    if cpu < smp::count() {
        counts(cpu).preempt.store(true, SeqCst);
        send(1 << cpu);
    }
}

// Only domain entry and a WAKE interrupt from user mode consume this flag.
// A kernel interrupt or carrier switch between publication and entry keeps it.
pub(crate) fn take_preempt(cpu: u32) -> bool {
    let flag = &counts(cpu).preempt;
    flag.load(Acquire) && flag.swap(false, AcqRel)
}

#[cfg(feature = "diagnostics")]
pub const METRICS: [&str; 12] = [
    "remote-ipi",
    "local-ipi",
    "received-ipi",
    "halts",
    "lock-yields",
    "elided-ipi",
    "idle-polls",
    "poll-hits",
    "pv-batches",
    "pv-targets",
    "pv-fallbacks",
    "owner-yields",
];
#[cfg(feature = "diagnostics")]
pub type Totals = [u64; METRICS.len()];
#[cfg(feature = "diagnostics")]
pub fn totals() -> Totals {
    let mut sum = [0; METRICS.len()];
    for cpu in 0..smp::count() {
        let c = counts(cpu);
        for (total, value) in sum.iter_mut().zip([
            c.remote.get(),
            c.local.get(),
            c.received.get(),
            c.halts.get(),
            kvm_wait::yields(cpu as usize),
            c.elided.get(),
            c.polls.get(),
            c.hits.get(),
            c.pv_batches.get(),
            c.pv_targets.get(),
            c.pv_fallbacks.get(),
            c.owner_yields.get(),
        ]) {
            *total += value;
        }
    }
    sum
}

#[cfg(feature = "diagnostics")]
pub(crate) fn record_owner_yield() {
    counts(smp::current()).owner_yields.add(1);
}
pub fn halted(cpu: u32) -> bool {
    counts(cpu).parked.load(SeqCst) != RUNNING
}

pub fn in_hlt(cpu: u32) -> bool {
    counts(cpu).parked.load(SeqCst) == IN_HLT
}

pub(crate) fn interrupt(cpu: u32, vector: u8) -> bool {
    // An IRQ may transfer control to a worker before the HLT frame resumes.
    let row = counts(cpu);
    let previous = row.parked.swap(RUNNING, SeqCst);
    if previous == IN_HLT {
        crate::cpu_measure::halt_exit(cpu);
    }
    #[cfg(feature = "diagnostics")]
    let parked = previous != RUNNING;
    #[cfg(feature = "workload-trace")]
    if parked || vector == smp::WAKE_VECTOR {
        wake_trace::mark(Kind::Irq, vector.into(), parked.into());
    }
    #[cfg(feature = "diagnostics")]
    if cpu == 0 && vector == apic::TIMER_VECTOR {
        crate::diagnostics::observe_local_timer(parked);
    }
    if vector == smp::WAKE_VECTOR {
        row.received.add(1);
    }
    previous == IN_HLT
}

// Stable HLT-site values for WAKELOG1. Zero denotes an older, unlabelled capture.
#[repr(u64)]
pub(crate) enum IdleSite {
    Secondary = 1,
    Event = 2,
    Condition = 3,
    Drain = 4,
}

/// Caller masks local interrupts around the condition check. Return a true
/// condition directly to the caller, since evaluating it may consume an event.
pub(crate) fn idle(cpu: u32, _site: IdleSite, mut done: impl FnMut() -> bool) -> bool {
    let row = counts(cpu);
    if done() {
        return true;
    }
    if carriers::idle_work(cpu) {
        carriers::yield_now();
        return false;
    }
    let flags = OPTIONS.load(Acquire);
    if flags & POLL != 0 {
        let us = row.poll_us.load(Relaxed);
        let budget = (apic::timer_rates_hz().0 / 1_000_000) * u64::from(us);
        let start = apic::tsc();
        row.polls.add(1);
        loop {
            let ready = done();
            if ready || row.requested.load(SeqCst) {
                row.hits.add(1);
                row.poll_us.store((2 * us).min(16), Relaxed);
                if !ready {
                    carriers::yield_now();
                }
                return ready;
            }
            if apic::tsc().wrapping_sub(start) >= budget {
                break;
            }
            spin_loop();
        }
        row.poll_us.store((us / 2).max(1), Relaxed);
    }
    // Paired with the publisher's SeqCst request (or JOBS decrement) before
    // its parked load. Either it sends the IPI or we observe its condition.
    row.parked.store(ARMING, SeqCst);
    let ready = done();
    // A producer either sees our registration and sends a wake, or the
    // SeqCst movable-mask load in idle_work observes its queued carrier.
    let work = !ready && (row.requested.load(SeqCst) || carriers::idle_work(cpu));
    if !ready && !work {
        row.halts.add(1);
        #[cfg(feature = "workload-trace")]
        wake_trace::mark(Kind::Hlt, _site as u64, 0);
        apic::scheduler_idle(cpu, true);
        row.parked.store(IN_HLT, SeqCst);
        crate::cpu_measure::halt_enter(cpu);
        unsafe { asm!("sti", "hlt", "cli", options(nostack)) };
        // NMI translation invalidations and spurious interrupts bypass the
        // regular APIC handler. Bound those HLT exits at their first return.
        if row.parked.swap(RUNNING, SeqCst) == IN_HLT {
            apic::scheduler_idle(cpu, false);
            crate::cpu_measure::halt_exit(cpu);
            #[cfg(feature = "workload-trace")]
            wake_trace::mark(Kind::Resume, 0, 0);
        }
    } else {
        row.parked.store(RUNNING, SeqCst);
    }
    if !ready && (work || carriers::idle_work(cpu)) {
        carriers::yield_now();
    }
    ready
}

/// Work is already visible in the target's carrier request or the idle condition.
pub(crate) fn notify(mut targets: u32) {
    if elision_enabled() {
        let here = smp::current();
        let mut remote = targets & !(1 << here);
        let mut skipped = 0u32;
        while remote != 0 {
            let cpu = remote.trailing_zeros();
            if !halted(cpu) && !crate::domain::in_user(cpu) {
                skipped |= 1 << cpu;
            }
            remote &= remote - 1;
        }
        counts(here).elided.add(skipped.count_ones().into());
        targets &= !skipped;
    }
    if targets != 0 {
        send(targets);
    }
}

static PENDING: AtomicU32 = AtomicU32::new(0);

pub(crate) fn send(mut targets: u32) {
    let here = smp::current();
    let row = counts(here);
    if targets & (1 << here) != 0 {
        targets &= !(1 << here);
        row.local.add(1);
        #[cfg(feature = "workload-trace")]
        wake_trace::mark(Kind::Ipi, u64::from(1u32 << here), 0);
        apic::send_ipi(here, smp::WAKE_VECTOR.into());
    }
    if targets == 0 {
        return;
    }
    let _irq = crate::sync::IrqGuard::new();
    if OPTIONS.load(Relaxed) & MULTICAST != 0 && kvm_wait::has_pv_ipi() {
        // Only the sender changing an empty mask into a nonempty mask drains
        // it. Each concurrent add is either in its swap or starts a new batch.
        if PENDING.fetch_or(targets, AcqRel) != 0 {
            return;
        }
        targets = PENDING.swap(0, AcqRel);
        if targets.count_ones() > 1 {
            row.pv_batches.add(1);
            #[cfg(feature = "workload-trace")]
            let sent_at = wake_trace::ipi_stamp(targets);
            if kvm_wait::send_ipi(targets, smp::WAKE_VECTOR) {
                #[cfg(feature = "workload-trace")]
                wake_trace::at(sent_at, Kind::Ipi, targets.into(), 1);
                row.pv_targets.add(targets.count_ones().into());
                row.remote.add(targets.count_ones().into());
                return;
            }
            row.pv_fallbacks.add(1);
        }
    }
    row.remote.add(targets.count_ones().into());
    while targets != 0 {
        #[cfg(feature = "workload-trace")]
        wake_trace::mark(Kind::Ipi, u64::from(1u32 << targets.trailing_zeros()), 0);
        apic::send_ipi(targets.trailing_zeros(), smp::WAKE_VECTOR.into());
        targets &= targets - 1;
    }
}
