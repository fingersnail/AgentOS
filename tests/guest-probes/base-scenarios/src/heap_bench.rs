//! Local and cross-CPU allocator measurements. Timing and contention run separately.
use agent_assembly::Registry;
use agent_base::{
    apic::{cycles_ns, tsc},
    carriers, machine, smp,
};
use agent_base::{diagnostics, sync::ThreadLock};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering::*, compiler_fence};
use iface_platform::{Carriers, Locked};

const BATCH: usize = 32;
const ROUNDS: usize = 128;
// u128 has the original 16-byte layout on x86_64. Boxes carry ownership across CPUs.
type Batch = [Option<Box<[core::mem::MaybeUninit<u128>]>>; BATCH];
const _: () = assert!(core::mem::align_of::<u128>() == 16);
struct Team {
    count: usize,
    arrivals: AtomicUsize,
    epoch: AtomicUsize,
    transfer: Vec<ThreadLock<Batch>>,
}

impl Team {
    fn wait(&self) {
        let epoch = self.epoch.load(Acquire);
        if self.arrivals.fetch_add(1, AcqRel) + 1 == self.count {
            self.arrivals.store(0, Relaxed);
            self.epoch.fetch_add(1, Release);
        } else {
            while self.epoch.load(Acquire) == epoch {
                core::hint::spin_loop();
            }
        }
    }
}

fn stamp() -> u64 {
    compiler_fence(SeqCst);
    let ticks = tsc();
    compiler_fence(SeqCst);
    ticks
}

fn worker(team: &Team, cpu: usize) {
    let mut clocks = core::array::from_fn::<_, 65, _>(|_| {
        let t = stamp();
        stamp() - t
    });
    clocks.sort_unstable();
    let ns = |ticks: u64| cycles_ns(ticks.saturating_sub(clocks[32]));
    let mut buffers: Batch = [const { None }; BATCH];
    for size in [16, 48, 96, 256, 512, 1024, 2048, 4096] {
        for remote in [false, true] {
            if remote && team.count == 1 {
                continue;
            }
            let mut alloc_ticks = [0; ROUNDS];
            let mut free_ticks = [0; ROUNDS];
            let mut elapsed = 0;
            let before = diagnostics::heap_locks(cpu);
            // First pass warms the magazines and page mappings, second measures
            // throughput, third samples single operations, last counts lock contention.
            for pass in 0..4 {
                team.wait();
                if cpu == 0 {
                    diagnostics::count_heap_locks(pass == 3);
                }
                team.wait();
                let begin = stamp();
                for round in 0..if pass == 0 { 8 } else { ROUNDS } {
                    for (i, slot) in buffers.iter_mut().enumerate() {
                        let sample = pass == 2 && i == round % BATCH;
                        let start = if sample { stamp() } else { 0 };
                        let buffer =
                            core::hint::black_box(Box::<[u128]>::new_uninit_slice(size / 16));
                        if sample {
                            alloc_ticks[round] = stamp() - start;
                        }
                        *slot = Some(buffer);
                    }
                    if remote {
                        team.transfer[cpu].with(|outgoing| core::mem::swap(&mut buffers, outgoing));
                        team.wait();
                        team.transfer[(cpu + 1) % team.count]
                            .with(|incoming| core::mem::swap(&mut buffers, incoming));
                    }
                    for (i, slot) in buffers.iter_mut().enumerate() {
                        let buffer = slot.take().unwrap();
                        let sample = pass == 2 && i == round % BATCH;
                        let start = if sample { stamp() } else { 0 };
                        drop(buffer);
                        if sample {
                            free_ticks[round] = stamp() - start;
                        }
                    }
                    if remote {
                        team.wait();
                    }
                }
                if pass == 1 {
                    elapsed = cycles_ns(stamp() - begin);
                }
            }
            team.wait();
            if cpu == 0 {
                diagnostics::count_heap_locks(false);
            }
            team.wait();
            let after = diagnostics::heap_locks(cpu);
            alloc_ticks.sort_unstable();
            free_ticks.sort_unstable();
            machine::print(format_args!(
                "heap-sample: cores={} cpu={cpu} bytes={size} remote={} alloc_ns={} alloc_p99={} free_ns={} free_p99={} ops={} elapsed_ns={elapsed} locks={} waits={}\n",
                team.count,
                usize::from(remote),
                ns(alloc_ticks[ROUNDS / 2]),
                ns(alloc_ticks[ROUNDS * 99 / 100]),
                ns(free_ticks[ROUNDS / 2]),
                ns(free_ticks[ROUNDS * 99 / 100]),
                2 * BATCH * ROUNDS,
                after.0 - before.0,
                after.1 - before.1
            ));
        }
    }
}

pub(crate) fn run(r: &Registry) {
    let count = smp::count() as usize;
    let team = Arc::new(Team {
        count,
        arrivals: AtomicUsize::new(0),
        epoch: AtomicUsize::new(0),
        transfer: (0..count)
            .map(|_| ThreadLock::new([const { None }; BATCH]))
            .collect(),
    });
    let dispatch = r.require::<Arc<dyn Carriers>>();
    for cpu in 1..count {
        let group = team.clone();
        dispatch
            .dispatch(cpu as u32, Box::new(move || worker(&group, cpu)))
            .unwrap();
    }
    worker(&team, 0);
    carriers::run_until_idle();
    machine::print(format_args!("bench-heap: ok\n"));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("bench-heap", run);
}
