//! One fixed carrier per vCPU. Pool every acquisition and time the entire makespan.
use agent_assembly::Registry;
use agent_base::{
    apic::{cycles_ns, timer_rates_hz, tsc},
    carriers, diagnostics,
    diagnostics::{Adaptive, Mcs},
    machine, smp,
    sync::ThreadLock,
};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*},
};
use iface_platform::{Carriers, Locked};

const OPERATIONS: usize = 256;
#[derive(Clone, Copy)]
enum Algorithm {
    Ttas,
    Ticket,
    Mcs,
    Backoff,
    McsPv,
    Adaptive,
}
impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Self::Ttas => "ttas",
            Self::Ticket => "ticket",
            Self::Mcs => "mcs",
            Self::Backoff => "backoff",
            Self::McsPv => "mcs-pv",
            Self::Adaptive => "adaptive",
        }
    }
}
struct Batch {
    yields: u64,
    start: u64,
    end: u64,
    samples: Vec<u64>,
}
struct Team {
    n: usize,
    arrivals: AtomicUsize,
    phase: AtomicUsize,
    held: AtomicBool,
    next: AtomicU32,
    serving: AtomicU32,
    mcs: Mcs,
    adaptive: Adaptive,
    batches: ThreadLock<Vec<Batch>>,
}
impl Team {
    fn barrier(&self) {
        let phase = self.phase.load(Acquire);
        if self.arrivals.fetch_add(1, AcqRel) + 1 == self.n {
            self.arrivals.store(0, Relaxed);
            self.phase.fetch_add(1, Release);
        } else {
            while self.phase.load(Acquire) == phase {
                spin_loop();
            }
        }
    }
    fn with(&self, algorithm: Algorithm, f: impl FnOnce()) {
        match algorithm {
            Algorithm::Adaptive => self.adaptive.with(|_| f()),
            Algorithm::Ttas | Algorithm::Backoff => {
                let mut delay = 1;
                while self
                    .held
                    .compare_exchange_weak(false, true, Acquire, Relaxed)
                    .is_err()
                {
                    while self.held.load(Relaxed) {
                        for _ in 0..delay {
                            spin_loop();
                        }
                        if matches!(algorithm, Algorithm::Backoff) {
                            delay = (delay * 2).min(64);
                        }
                    }
                }
                f();
                self.held.store(false, Release);
            }
            Algorithm::Ticket => {
                let n = self.next.fetch_add(1, Relaxed);
                while self.serving.load(Acquire) != n {
                    spin_loop();
                }
                f();
                self.serving.store(n.wrapping_add(1), Release);
            }
            Algorithm::Mcs | Algorithm::McsPv => {
                self.mcs.with(
                    matches!(algorithm, Algorithm::McsPv) && diagnostics::pv_wait_enabled(),
                    |_| f(),
                );
            }
        }
    }
}

fn worker(team: &Team, cpu: usize) {
    for hold in [0, 256, 2048] {
        let ticks = timer_rates_hz().0 * hold / 1_000_000_000;
        for kind in [
            Algorithm::Ttas,
            Algorithm::Ticket,
            Algorithm::Mcs,
            Algorithm::Backoff,
            Algorithm::McsPv,
            Algorithm::Adaptive,
        ] {
            let mut samples = Vec::with_capacity(OPERATIONS);
            team.barrier();
            let (start, end, yielded) = diagnostics::without_interrupts(|| {
                let yields = diagnostics::pv_yields(cpu);
                let start = tsc();
                for _ in 0..OPERATIONS {
                    let request = tsc();
                    let mut acquired = 0;
                    team.with(kind, || {
                        acquired = tsc();
                        if ticks != 0 {
                            while tsc() - acquired < ticks {
                                core::hint::black_box(());
                            }
                        }
                    });
                    samples.push(acquired - request);
                }
                let end = tsc();
                let yielded = diagnostics::pv_yields(cpu) - yields;
                (start, end, yielded)
            });
            team.batches.with(|list| {
                list.push(Batch {
                    yields: yielded,
                    start,
                    end,
                    samples,
                })
            });
            team.barrier();
            if cpu == 0 {
                let mut batches = team.batches.with(core::mem::take);
                let begin = batches.iter().map(|r| r.start).min().unwrap();
                let end = batches.iter().map(|r| r.end).max().unwrap();
                let yields: u64 = batches.iter().map(|r| r.yields).sum();
                let mut all: Vec<_> = batches.drain(..).flat_map(|r| r.samples).collect();
                all.sort_unstable();
                let len = all.len();
                machine::print(format_args!(
                    "lock-sample {} {} {} {} {} {} {} {} {}\n",
                    kind.name(),
                    hold,
                    len,
                    cycles_ns(end - begin),
                    cycles_ns(all[len / 2]),
                    cycles_ns(all[(len * 99).div_ceil(100) - 1]),
                    cycles_ns(all[len - 1]),
                    diagnostics::pv_wait_enabled() as u8,
                    yields
                ));
            }
            team.barrier();
        }
    }
}

pub(crate) fn run(r: &Registry) {
    let n = smp::count() as usize;
    let team = Arc::new(Team {
        n,
        arrivals: AtomicUsize::new(0),
        phase: AtomicUsize::new(0),
        held: AtomicBool::new(false),
        next: AtomicU32::new(0),
        serving: AtomicU32::new(0),
        mcs: Mcs::new(),
        adaptive: Adaptive::new(),
        batches: ThreadLock::new(Vec::with_capacity(n)),
    });
    let dispatch = r.require::<Arc<dyn Carriers>>();
    for cpu in 1..n {
        let group = team.clone();
        dispatch
            .dispatch(cpu as u32, Box::new(move || worker(&group, cpu)))
            .unwrap();
    }
    worker(&team, 0);
    carriers::run_until_idle();
    machine::print(format_args!("bench-locks: ok\n"));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("bench-locks", run);
}
