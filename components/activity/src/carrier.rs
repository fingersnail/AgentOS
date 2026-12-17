//! Submit runnable continuations after the scheduler releases their rows.
use super::*;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicUsize, Ordering};

// The low bit owns the unstarted platform submission. The other bits count
// wakes that still need a carrier, including wakes received before entry.
const SUBMITTED: usize = 1;
const REQUEST: usize = 2;

#[derive(Default)]
#[repr(align(64))]
struct Lane(AtomicUsize);

/// A movable submission may start on any CPU. Pinned submissions use
/// separate lanes so an already movable carrier cannot absorb a pin request.
pub struct CarrierDispatch {
    carriers: Arc<dyn Carriers>,
    step: Box<dyn Fn() -> bool + Send + Sync>,
    yield_cpu: fn(),
    cursor: AtomicUsize,
    lanes: Vec<Lane>,
    retry: AtomicBool,
}
impl CarrierDispatch {
    pub(super) fn new(
        carriers: Arc<dyn Carriers>,
        cpus: usize,
        yield_cpu: fn(),
        step: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        assert!(cpus > 0);
        Arc::new(Self {
            carriers,
            step: Box::new(step),
            yield_cpu,
            cursor: AtomicUsize::new(0),
            lanes: (0..2 * cpus).map(|_| Lane::default()).collect(),
            retry: AtomicBool::new(false),
        })
    }

    pub(super) fn wake(self: &Arc<Self>, affinity: Option<CpuId>) {
        self.wake_on(affinity, None, None);
    }

    pub(super) fn wake_displaced(self: &Arc<Self>, affinity: Option<CpuId>, serving: CpuId) {
        self.wake_on(affinity, Some(serving), None);
    }

    fn wake_on(self: &Arc<Self>, affinity: Option<CpuId>, serving: Option<CpuId>, home: Option<CpuId>) {
        let cpus = self.lanes.len() / 2;
        if let Some(cpu) = affinity {
            if (cpu as usize) < cpus {
                self.mark(cpus + cpu as usize, cpu);
            }
            return;
        }
        // Start the first movable carrier near its ready lane. A busy home
        // can still be helped by other carriers as its entries become stealable.
        if let Some(cpu) = home.filter(|&cpu| (cpu as usize) < cpus) {
            let index = cpu as usize;
            if self.lanes[index].0
                .compare_exchange(0, SUBMITTED, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                self.dispatch_claimed(index, cpu);
                return;
            }
        }
        let first = self.cursor.fetch_add(1, Ordering::Relaxed) % cpus;
        // Prefer a free movable lane. Otherwise queue on the next rotating lane.
        for index in (first..cpus).chain(0..first) {
            let state = &self.lanes[index].0;
            if state.load(Ordering::Relaxed) == 0
                && state
                    .compare_exchange(0, SUBMITTED, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                self.dispatch_claimed(index, serving.unwrap_or(index as CpuId));
                return;
            }
        }
        self.mark(first, serving.unwrap_or(first as CpuId));
    }

    fn mark(self: &Arc<Self>, index: usize, preferred: CpuId) {
        if self.lanes[index].0.fetch_add(REQUEST, Ordering::AcqRel) & SUBMITTED == 0 {
            self.submit(index, preferred);
        }
    }

    fn submit(self: &Arc<Self>, index: usize, preferred: CpuId) {
        let state = &self.lanes[index].0;
        if state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (value >= REQUEST && value & SUBMITTED == 0).then(|| value - REQUEST + SUBMITTED)
            })
            .is_err()
        {
            return;
        }
        self.dispatch_claimed(index, preferred);
    }

    // A free movable lane grants the new wake its submission in one transition.
    // Both kinds of claim restore exactly one request if the platform refuses it.
    fn dispatch_claimed(self: &Arc<Self>, index: usize, preferred: CpuId) {
        let state = &self.lanes[index].0;
        let work = self.clone();
        let run = Box::new(move || work.run(index, preferred));
        let cpus = self.lanes.len() / 2;
        let result = if index < cpus {
            self.carriers.dispatch_any(preferred, run)
        } else {
            self.carriers.dispatch((index - cpus) as CpuId, run)
        };
        if result.is_err() {
            // Restore only this refused request. A racing producer may already
            // have queued additional work while the platform was deciding.
            state.fetch_add(REQUEST - SUBMITTED, Ordering::Release);
            self.retry.store(true, Ordering::Release);
        }
    }

    fn run(self: &Arc<Self>, index: usize, preferred: CpuId) {
        // A step can synchronously wait for a ready sibling. Hand off any
        // accumulated demand before entering the step, while preserving the
        // distinction between a pinned submission and a movable one.
        if self.lanes[index].0.fetch_and(!SUBMITTED, Ordering::AcqRel) >= REQUEST {
            self.submit(index, preferred);
        }
        // A worker can claim an earlier FIFO entry than the one that woke it.
        // Drain the eligible prefix on this CPU, including hard pins.
        while (self.step)() {
            (self.yield_cpu)();
        }
    }

    /// Retry submissions refused by the platform. Its timer vector supplies
    /// progress when every carrier slot was occupied by unrelated work.
    pub fn retry_refused(self: &Arc<Self>) {
        if self.retry.load(Ordering::Relaxed) && self.retry.swap(false, Ordering::AcqRel) {
            for (i, lane) in self.lanes.iter().enumerate() {
                if lane.0.load(Ordering::Acquire) >= REQUEST {
                    self.submit(i, (i % (self.lanes.len() / 2)) as CpuId);
                }
            }
        }
    }
}

pub(super) struct Request {
    pub affinity: Option<CpuId>,
    pub home: Option<CpuId>,
}
pub(super) type Requests = (Arc<CarrierDispatch>, Vec<Request>);
pub(super) fn submit(requests: Option<Requests>) {
    if let Some((dispatch, requests)) = requests {
        for request in requests {
            dispatch.wake_on(request.affinity, None, request.home);
        }
    }
}

impl<L: Locked<ActivityState> + Send + Sync + 'static> Dispatcher<L> {
    /// Install before admitting the first bound continuation.
    pub fn enable_carriers(
        self: &Arc<Self>,
        carriers: Arc<dyn Carriers>,
        cpus: usize,
        yield_cpu: fn(),
        report: impl Fn(String) + Send + Sync + 'static,
    ) -> Arc<CarrierDispatch> {
        let weak: Weak<Self> = Arc::downgrade(self);
        let driver = CarrierDispatch::new(carriers, cpus, yield_cpu, move || {
            let Some(d) = weak.upgrade() else {
                return false;
            };
            if let Err(error) = d.retry_notifications() {
                report(alloc::format!("{error:?}"));
                return true;
            }
            let cpu = (d.services.current_cpu)();
            let Some(activity) = d.claim(cpu, false, true) else {
                return false;
            };
            if let Err(error) = d.execute(&activity) {
                report(error);
            }
            // Returning already yields the stack. Do not enqueue it again
            // just to observe an empty automatic queue on its next turn.
            !d.simple.load(Ordering::Acquire)
                || d.pools.as_ref().is_none_or(|(p, _)| p.has_automatic())
                || d.notification_retry.load(Ordering::Acquire)
        });
        self.state.with(|s| s.dispatch = Some(driver.clone()));
        for row in &self.shards {
            row.with(|s| s.dispatch = Some(driver.clone()));
        }
        driver
    }
}
