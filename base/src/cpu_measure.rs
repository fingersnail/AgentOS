//! Opt-in scheduler counters. The IRQ closes an idle interval before it can
//! switch carriers, even if the interrupted HLT frame resumes much later.
use crate::{
    apic::{self, LocalCpu},
    smp,
    sync::{CacheLine, IrqSpinLock, ThreadLock},
    wake,
};
use core::sync::atomic::{AtomicU8, Ordering};
use iface_measure::CpuCounters;
use iface_platform::{Clock, Locked};

#[derive(Default)]
struct Row {
    totals: CpuCounters,
    halt_since: Option<u64>,
    collecting: bool,
    #[cfg(feature = "diagnostics")]
    irq: InterruptCounts,
}

#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct InterruptCounts {
    deferred: u64,
    first_defer: Option<u64>,
    delay_ns: u64,
    max_delay_ns: u64,
    timer_resumes: u64,
    wake_ipis: u64,
    ipi_observers: u64,
    allocations: u64,
    busy_dispatches: u64,
}

#[cfg(feature = "diagnostics")]
fn interrupt_counts(cpu: u32, update: impl FnOnce(&mut InterruptCounts)) {
    if ACTIVE.load(Ordering::Relaxed) & (1 << TIMELINE) != 0 {
        ROWS[cpu as usize].0.with(|slots| {
            if let Some(row) = slots[TIMELINE].as_mut().filter(|row| row.collecting) {
                update(&mut row.irq);
            }
        });
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn deferred(cpu: u32) {
    interrupt_counts(cpu, |c| {
        c.deferred += 1;
        c.first_defer.get_or_insert_with(now);
    });
}

#[cfg(feature = "diagnostics")]
pub(crate) fn resumed(cpu: u32, vector: u8) {
    interrupt_counts(cpu, |c| {
        if let Some(start) = c.first_defer.take() {
            let delay = now().saturating_sub(start);
            c.delay_ns += delay;
            c.max_delay_ns = c.max_delay_ns.max(delay);
            c.timer_resumes += u64::from(vector == apic::TIMER_VECTOR);
        }
    });
}

#[cfg(feature = "diagnostics")]
pub(crate) fn ipi_observer(cpu: u32) {
    interrupt_counts(cpu, |c| c.ipi_observers += 1);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn irq_allocation(cpu: u32) {
    interrupt_counts(cpu, |c| c.allocations += 1);
}

#[cfg(feature = "diagnostics")]
pub(crate) fn busy_dispatch(cpu: u32) {
    interrupt_counts(cpu, |c| c.busy_dispatches += 1);
}

impl Row {
    fn enter(&mut self, now: u64) {
        if self.halt_since.is_none() {
            self.halt_since = Some(now);
            self.totals.halt_count += 1;
        }
    }

    fn leave(&mut self, now: u64) {
        if let Some(start) = self.halt_since.take() {
            self.totals.halt_ns += now.saturating_sub(start);
        }
    }

    fn snapshot(&self, now: u64) -> CpuCounters {
        let mut totals = self.totals;
        if self.collecting {
            totals.sample_ns = now;
            if let Some(start) = self.halt_since {
                totals.halt_ns += now.saturating_sub(start);
            }
        }
        totals
    }
}

// The recorder and the diagnostic timeline can have overlapping windows.
const RECORDER: usize = 0;
#[cfg(feature = "diagnostics")]
const TIMELINE: usize = 1;
// The supervisor syscall stub reads this byte before a scalar return so a
// recorder or timeline enabled on another CPU takes effect during a long run.
#[unsafe(export_name = "base_cpu_measure_active")]
static ACTIVE: AtomicU8 = AtomicU8::new(0);
static CONTROL: ThreadLock<()> = ThreadLock::new(());
static ROWS: [CacheLine<IrqSpinLock<[Option<Row>; 2]>>; smp::MAX_CPUS] = [const {
    CacheLine(crate::sync::irq_lock!([None, None], crate::wake::interrupt))
}; smp::MAX_CPUS];

fn now() -> u64 {
    LocalCpu
        .tsc_parameters()
        .expect("clock initialized")
        .nanoseconds(apic::tsc())
}

pub fn enable(collect: bool) {
    let changed = configure(RECORDER, collect, false);
    #[cfg(feature = "workload-trace")]
    if changed {
        crate::memory::CarrierStack::measurement_window(collect);
    }
    #[cfg(not(feature = "workload-trace"))]
    let _ = changed;
}

fn configure(window: usize, collect: bool, restart: bool) -> bool {
    CONTROL.with(|_| {
        let bit = 1 << window;
        let active = ACTIVE.load(Ordering::Acquire);
        if (active & bit != 0) == collect && !restart {
            return false;
        }
        if collect {
            ACTIVE.store(active | bit, Ordering::Release);
        }
        for cpu in 0..smp::count() {
            ROWS[cpu as usize].0.with(|slots| {
                let slot = &mut slots[window];
                let stamp = now();
                if collect {
                    let mut row = Row {
                        collecting: true,
                        ..Row::default()
                    };
                    row.totals.window_start_ns = stamp;
                    #[cfg(feature = "diagnostics")]
                    {
                        row.irq.wake_ipis = wake::counts(cpu).received.get();
                    }
                    // The CPU may already be asleep when collection starts.
                    if wake::in_hlt(cpu) {
                        row.enter(stamp);
                    }
                    *slot = Some(row);
                } else if let Some(row) = slot {
                    row.leave(stamp);
                    row.totals.sample_ns = stamp;
                    #[cfg(feature = "diagnostics")]
                    {
                        row.irq.wake_ipis = wake::counts(cpu)
                            .received
                            .get()
                            .wrapping_sub(row.irq.wake_ipis);
                    }
                    row.collecting = false;
                }
            });
        }
        if !collect {
            ACTIVE.store(active & !bit, Ordering::Release);
        }
        true
    })
}

fn read(window: usize, cpu: u32) -> Option<CpuCounters> {
    ROWS.get(cpu as usize)?.0.with(|slots| {
        slots[window].as_ref().map(|row| {
            row.snapshot(if row.collecting {
                now()
            } else {
                row.totals.sample_ns
            })
        })
    })
}

pub fn snapshot(cpu: u32) -> Option<CpuCounters> {
    read(RECORDER, cpu)
}

#[inline]
fn update(cpu: usize, operation: impl FnOnce(&mut [Option<Row>; 2])) {
    if ACTIVE.load(Ordering::Acquire) != 0 {
        ROWS[cpu].0.with(operation);
    }
}

pub(crate) fn switched(cpu: usize) {
    update(cpu, |slots| {
        for row in slots.iter_mut().flatten().filter(|row| row.collecting) {
            row.totals.carrier_switches += 1;
        }
    });
}

pub(crate) fn halt_enter(cpu: u32) {
    update(cpu as usize, |slots| {
        let stamp = now();
        for row in slots.iter_mut().flatten().filter(|row| row.collecting) {
            row.enter(stamp);
        }
    });
}

pub(crate) fn halt_exit(cpu: u32) {
    update(cpu as usize, |slots| {
        let stamp = now();
        for row in slots.iter_mut().flatten().filter(|row| row.collecting) {
            row.leave(stamp);
        }
    });
}

#[cfg(feature = "diagnostics")]
pub(crate) fn start_timing() {
    configure(TIMELINE, true, true);
}

/// Attach per-CPU idle fractions to diagnostic captures without recording each IRQ.
#[cfg(feature = "diagnostics")]
pub(crate) fn finish_timing(samples: &mut alloc::vec::Vec<crate::timing::Sample>) {
    use crate::timing::Sample;
    if !configure(TIMELINE, false, false) {
        return;
    }
    let mut switches = 0;
    let mut last = 0;
    let mut irq = InterruptCounts::default();
    for cpu in 0..smp::count() {
        let row = read(TIMELINE, cpu).expect("frozen timing window");
        let elapsed = row.sample_ns - row.window_start_ns;
        if elapsed > 0 {
            let ppm = u128::from(row.halt_ns) * 1_000_000 / u128::from(elapsed);
            samples.push(Sample {
                name: crate::timing::tracepoint::sched::HALT_PPM,
                ns: row.sample_ns,
                a: ppm as u64,
                b: cpu.into(),
            });
        }
        switches += row.carrier_switches;
        last = last.max(row.sample_ns);
        let dispatches = ROWS[cpu as usize].0.with(|slots| {
            let c = &slots[TIMELINE].as_ref().unwrap().irq;
            irq.deferred += c.deferred;
            irq.delay_ns += c.delay_ns;
            irq.max_delay_ns = irq.max_delay_ns.max(c.max_delay_ns);
            irq.timer_resumes += c.timer_resumes;
            irq.wake_ipis += c.wake_ipis;
            irq.ipi_observers += c.ipi_observers;
            irq.allocations += c.allocations;
            c.busy_dispatches
        });
        samples.push(Sample {
            name: crate::timing::tracepoint::sched::BUSY_DISPATCHES,
            ns: row.sample_ns,
            a: dispatches,
            b: cpu.into(),
        });
    }
    for (name, a) in [
        (crate::timing::tracepoint::sched::DEFERRED_SWITCHES, irq.deferred),
        (crate::timing::tracepoint::sched::DEFERRED_TOTAL_NS, irq.delay_ns),
        (crate::timing::tracepoint::sched::DEFERRED_MAX_NS, irq.max_delay_ns),
        (crate::timing::tracepoint::sched::WAITED_FOR_TICK, irq.timer_resumes),
        (crate::timing::tracepoint::sched::WAKE_IPIS, irq.wake_ipis),
        (crate::timing::tracepoint::sched::IPI_OBSERVERS, irq.ipi_observers),
        (crate::timing::tracepoint::sched::IRQ_ALLOCATIONS, irq.allocations),
    ] {
        samples.push(Sample {
            name,
            ns: last,
            a,
            b: 0,
        });
    }
    samples.push(Sample {
        name: crate::timing::tracepoint::sched::CARRIER_SWITCHES,
        ns: last,
        a: switches,
        b: 0,
    });
}
