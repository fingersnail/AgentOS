use super::Sample;
use crate::sync::{IrqGuard, ThreadLock};
use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    ptr,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering::*},
};
use iface_platform::Locked;

#[cfg(target_os = "none")]
use crate::smp::MAX_CPUS;
#[cfg(not(target_os = "none"))]
const MAX_CPUS: usize = 1;

#[repr(align(64))]
struct Lane {
    slots: Box<[UnsafeCell<MaybeUninit<Sample>>]>,
    used: AtomicUsize,
    lost: AtomicUsize,
}

// Each admission claims a distinct slot. Export only begins after all
// producers that could have loaded this capture pointer leave their lanes.
unsafe impl Sync for Lane {}

impl Lane {
    fn new(capacity: usize) -> Self {
        let slots = (0..capacity)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect();
        Self {
            slots,
            used: AtomicUsize::new(0),
            lost: AtomicUsize::new(0),
        }
    }

    fn reserve(&self) -> Option<*mut MaybeUninit<Sample>> {
        if self.used.load(Relaxed) >= self.slots.len() {
            return None;
        }
        // Only overflow from another CPU normally contends with this writer.
        let index = self.used.fetch_add(1, Relaxed);
        self.slots.get(index).map(UnsafeCell::get)
    }
}

struct Capture {
    lanes: Box<[Lane]>,
    full: AtomicBool,
}

impl Capture {
    fn new(capacity: usize, cpus: usize) -> Self {
        let lanes = (0..cpus)
            .map(|cpu| Lane::new(capacity / cpus + usize::from(cpu < capacity % cpus)))
            .collect();
        Self {
            lanes,
            full: AtomicBool::new(capacity == 0),
        }
    }
    fn record(&self, cpu: usize, sample: Sample) {
        let local = &self.lanes[cpu];
        if !self.full.load(Relaxed) {
            // Share spare slots only when the producing CPU has filled its own
            // ring. start(capacity) has always promised one aggregate budget.
            let slot = local.reserve().or_else(|| {
                self.lanes[cpu + 1..]
                    .iter()
                    .chain(&self.lanes[..cpu])
                    .find_map(Lane::reserve)
            });
            if let Some(slot) = slot {
                unsafe { (*slot).write(sample) };
                return;
            }
            self.full.store(true, Relaxed);
        }
        local.lost.fetch_add(1, Relaxed);
    }
    fn finish(self) -> (Vec<Sample>, usize) {
        let used = |lane: &Lane| lane.used.load(Relaxed).min(lane.slots.len());
        let mut rows = Vec::with_capacity(self.lanes.iter().map(used).sum());
        let mut lost = 0;
        for lane in self.lanes {
            let count = used(&lane);
            lost += lane.lost.into_inner();
            for cell in lane.slots.into_vec().into_iter().take(count) {
                rows.push(unsafe { cell.into_inner().assume_init() });
            }
        }
        rows.sort_by_key(|sample| sample.ns);
        (rows, lost)
    }
}

#[repr(align(64))]
struct Writers(AtomicUsize);
static WRITERS: [Writers; MAX_CPUS] = [const { Writers(AtomicUsize::new(0)) }; MAX_CPUS];
static ACTIVE: AtomicPtr<Capture> = AtomicPtr::new(ptr::null_mut());
static CONTROL: ThreadLock<()> = ThreadLock::new(());

fn detach() -> Option<Box<Capture>> {
    let old = ACTIVE.swap(ptr::null_mut(), SeqCst);
    if old.is_null() {
        return None;
    }
    for writer in &WRITERS {
        while writer.0.load(SeqCst) != 0 {
            core::hint::spin_loop();
        }
    }
    Some(unsafe { Box::from_raw(old) })
}

pub fn start(capacity: usize) {
    #[cfg(target_os = "none")]
    let cpus = crate::smp::count() as usize;
    #[cfg(not(target_os = "none"))]
    let cpus = 1;
    let capture = Box::new(Capture::new(capacity, cpus));
    CONTROL.with(|_| {
        drop(detach());
        #[cfg(target_os = "none")]
        crate::cpu_measure::start_timing();
        ACTIVE.store(Box::into_raw(capture), SeqCst);
    });
}

pub fn finish() -> (Vec<Sample>, usize) {
    let (capture, summary) = CONTROL.with(|_| {
        let capture = detach();
        #[cfg(target_os = "none")]
        let summary = {
            let mut rows = Vec::new();
            crate::cpu_measure::finish_timing(&mut rows);
            rows
        };
        #[cfg(not(target_os = "none"))]
        let summary = Vec::new();
        (capture, summary)
    });
    let (mut rows, lost) = capture.map_or_else(Default::default, |c| c.finish());
    rows.extend(summary);
    (rows, lost)
}

#[inline]
pub fn active() -> bool {
    !ACTIVE.load(Relaxed).is_null()
}
#[inline]
pub fn now() -> u64 {
    #[cfg(target_os = "none")]
    if active() {
        return iface_platform::Clock::now_ns(&crate::apic::LocalCpu);
    }
    0
}
#[inline]
pub fn mark(name: &'static str, a: u64, b: u64) {
    at(now(), name, a, b)
}
#[inline]
pub fn at(ns: u64, name: &'static str, a: u64, b: u64) {
    if ns == 0 || !active() {
        return;
    }
    // A window closer must never wait for a writer preempted on its own CPU.
    let _irq = IrqGuard::new();
    #[cfg(target_os = "none")]
    let cpu = crate::smp::current() as usize;
    #[cfg(not(target_os = "none"))]
    let cpu = 0;
    WRITERS[cpu].0.fetch_add(1, SeqCst);
    let ptr = ACTIVE.load(SeqCst);
    if let Some(capture) = unsafe { ptr.as_ref() } {
        capture.record(cpu, Sample { name, ns, a, b });
    }
    WRITERS[cpu].0.fetch_sub(1, SeqCst);
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn skewed_and_concurrent_producers_keep_the_entire_shared_budget() {
        for cpus in [1, 4, 8] {
            let capture = Capture::new(73, cpus);
            std::thread::scope(|s| {
                for n in 0..4 {
                    let capture = &capture;
                    s.spawn(move || {
                        for i in 0..40 {
                            let ns = 40 * n + i + 1;
                            capture.record(
                                n as usize % cpus,
                                Sample {
                                    name: "marker",
                                    ns,
                                    a: ns,
                                    b: 0,
                                },
                            );
                        }
                    });
                }
            });
            let (rows, lost) = capture.finish();
            assert_eq!((rows.len(), lost), (73, 87));
            assert!(rows.windows(2).all(|pair| pair[0].ns < pair[1].ns));
            assert!(rows.iter().all(|row| row.ns == row.a));
        }
    }
}
