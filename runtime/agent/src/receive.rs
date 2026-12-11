//! Coalesced admission of accepted wakes. The event service signals after enqueue.
use super::*;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, Ordering};
use iface_event::WAKE_PARTITIONS;
use iface_platform::{Carriers, CpuId};

const PENDING: u8 = 1;
const ACTIVE: u8 = 2;
const BURST_REARM_SPINS: usize = 128;

#[derive(Default)]
#[repr(align(64))]
struct Lane(AtomicU8);

pub use iface_event::{WakeObserver, WakeSubmission};

/// Keeps failures while admitting a wake distinct from failures produced after
/// the accepted event has started executing.
#[derive(Debug)]
pub enum WakeFailure {
    Admission(RuntimeError),
    Execution { activity: ObjectId, error: String },
}

struct ReservedWake {
    receipt: admission::Receipt,
    timing: Option<(Arc<dyn WakeObserver>, CpuId, u64, u64)>,
}

enum Activation {
    Reserved(ReservedWake),
    Prepared(ObjectId),
}

#[derive(Default)]
struct Activations {
    queue: VecDeque<Activation>,
    running: bool,
}

impl Activations {
    fn next(&mut self) -> Option<Activation> {
        let next = self.queue.pop_front();
        if next.is_none() {
            self.running = false;
            // The worker has observed an empty queue while holding its lane
            // lock. Keep an ordinary burst, release only a large allocation.
            const RETAINED: usize = 16;
            if self.queue.capacity() >= 2 * RETAINED {
                self.queue.shrink_to(RETAINED);
            }
        }
        next
    }
}

pub struct WakeReceiver {
    submission: Option<WakeSubmission>,
    runtime: Weak<Runtime>,
    carriers: Arc<dyn Carriers>,
    lanes: Vec<Lane>,
    // One mailbox per publishing CPU also excludes reentry. It holds the real
    // activity ID until an independent receiver carrier can dispatch it.
    direct: Vec<ThreadLock<Option<(usize, ObjectId)>>>,
    kick: ThreadLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    retry: AtomicU16,
    activations: Vec<ThreadLock<Activations>>,
    activation_retry: AtomicU16,
    independent_executor: AtomicBool,
    yield_cpu: fn(),
    report: Box<dyn Fn(WakeFailure) + Send + Sync>,
    observing: AtomicBool,
    observer: agent_base::sync::ThreadLock<Option<Arc<dyn WakeObserver>>>,
}

impl Runtime {
    pub fn enable_wake_receiver(
        self: &Arc<Self>,
        carriers: Arc<dyn Carriers>,
        cpus: usize,
        yield_cpu: fn(),
        submission: Option<WakeSubmission>,
        report: impl Fn(WakeFailure) + Send + Sync + 'static,
    ) -> Arc<WakeReceiver> {
        let receiver = Arc::new(WakeReceiver {
            submission,
            runtime: Arc::downgrade(self),
            carriers,
            lanes: (0..cpus.clamp(1, WAKE_PARTITIONS))
                .map(|_| Lane::default())
                .collect(),
            direct: (0..cpus.clamp(1, WAKE_PARTITIONS))
                .map(|_| ThreadLock::new(None))
                .collect(),
            kick: ThreadLock::new(None),
            retry: AtomicU16::new(0),
            activations: (0..cpus.clamp(1, WAKE_PARTITIONS))
                .map(|_| ThreadLock::new(Activations::default()))
                .collect(),
            activation_retry: AtomicU16::new(0),
            independent_executor: AtomicBool::new(false),
            yield_cpu,
            report: Box::new(report),
            observing: AtomicBool::new(false),
            observer: agent_base::sync::ThreadLock::new(None),
        });
        let consumer = receiver.clone();
        let notice: iface_event::WakeReceiverNotice = Arc::new(move |mask| consumer.notify(mask));
        self.host.deliveries.set_receiver(notice.clone());
        self.services.events.set_wake_receiver(notice);
        receiver
    }
}

impl Drop for WakeReceiver {
    fn drop(&mut self) {
        if let Some(kick) = self.kick.with(Option::take) {
            kick();
        }
    }
}

struct Observation<'a>(&'a WakeReceiver);
impl iface_event::WakeObservation for Observation<'_> {}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        self.0.observer.with(|slot| {
            self.0.observing.store(false, Ordering::Release);
            slot.take()
        });
    }
}

impl iface_event::WakeMeasurements for WakeReceiver {
    fn subscribe(&self, observer: Arc<dyn WakeObserver>) -> Option<Box<dyn iface_event::WakeObservation + '_>> {
        self.observer.with(|slot| {
            if slot.is_some() {
                return None;
            }
            *slot = Some(observer);
            self.observing.store(true, Ordering::Release);
            Some(Box::new(Observation(self)) as Box<dyn iface_event::WakeObservation>)
        })
    }
}

impl WakeReceiver {
    /// The platform supplies a nonblocking signal for an independent carrier
    /// which calls retry_pending. Publishers never submit or run that work inline.
    pub fn enable_prepared_wakes(&self, kick: Arc<dyn Fn() + Send + Sync>) {
        self.kick.with(|stored| *stored = Some(kick));
        if let Some(rt) = self.runtime.upgrade() {
            rt.direct_wakes.store(true, Ordering::Release);
        }
    }

    /// The receiver may claim and execute bound work on its own carrier.
    /// Explicit-carrier hosts retain their deferred activation queue.
    pub fn enable_executor_dispatch(&self) {
        self.independent_executor.store(true, Ordering::Release);
    }

    fn notify(self: &Arc<Self>, mut partitions: u16) {
        let mut slots = 0u16;
        if partitions.count_ones() == 1
            && let Some(rt) = self.runtime.upgrade()
        {
            let partition = partitions.trailing_zeros() as usize;
            if !rt.services.activities.manual_claims_enabled()
                && rt.host.owners[partition]
                    .has_prepared
                    .load(Ordering::Acquire)
                && !self.observing.load(Ordering::Acquire)
                && let Some(lifecycle) = &rt.lifecycle
            {
                let cpu = (lifecycle.current_cpu)() as usize % self.lanes.len();
                if let Some(kick) = self.kick.try_with(|k| k.clone()).flatten()
                    && self.direct[cpu].try_with(|d| {
                        rt.try_transfer_wake(partition, iface_activity::WakeConsumer::Automatic, d)
                    }) == Some(true)
                {
                    if self.lanes[cpu].0.fetch_or(PENDING, Ordering::AcqRel) & ACTIVE == 0 {
                        self.retry.fetch_or(1 << cpu, Ordering::Release);
                        kick();
                    }
                    return;
                }
            }
        }
        while partitions != 0 {
            let i = partitions.trailing_zeros() as usize % self.lanes.len();
            slots |= 1 << i;
            partitions &= partitions - 1;
        }
        // Queue one receiver per selected lane. A receiver on the publisher's
        // CPU runs on its own carrier, including when the publisher yields.
        let parallel = slots.count_ones() > 1;
        let mut coalesced = 0;
        while slots != 0 {
            let i = slots.trailing_zeros() as usize;
            slots &= slots - 1;
            if self.lanes[i].0.fetch_or(PENDING, Ordering::AcqRel) & ACTIVE == 0 {
                self.submit(i, parallel);
            } else {
                coalesced += 1;
            }
        }
        if agent_base::timing::active() {
            use agent_base::timing::{mark, tracepoint::agent};
            mark(agent::EVICTED_TO_LANE, coalesced, 0);
            let in_flight = self.lanes
                .iter()
                .filter(|lane| lane.0.load(Ordering::Acquire) & ACTIVE != 0)
                .count();
            mark(agent::LANES_IN_FLIGHT, in_flight as u64, 0);
        }
    }

    fn submit(self: &Arc<Self>, i: usize, parallel: bool) {
        let Some(rt) = self.runtime.upgrade() else {
            return;
        };
        if rt.services.activities.manual_claims_enabled() {
            self.retry.fetch_or(1 << i, Ordering::Release);
            return;
        }
        let state = &self.lanes[i].0;
        if state
            .compare_exchange(PENDING, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if let Some(submit) = &self.submission {
            let worker = self.clone();
            submit(i, Box::new(move || worker.run(i, rt)));
            return;
        }
        let cpu = i as CpuId;
        let admission = |runtime| -> Box<dyn FnOnce() + Send> {
            let worker = self.clone();
            Box::new(move || {
                worker.run(i, runtime);
            })
        };
        // Prefer distinct CPUs for a batch. Admission has no affinity, so a
        // full preferred CPU can hand its work to a peer on this notification.
        let result = if parallel {
            match self.carriers.dispatch(cpu, admission(rt.clone())) {
                Err(iface_platform::PlatformError::Busy) => {
                    self.carriers.dispatch_any(cpu, admission(rt))
                }
                result => result,
            }
        } else {
            self.carriers.dispatch_any(cpu, admission(rt))
        };
        if result.is_err() {
            self.defer(i);
        }
    }

    fn defer(&self, i: usize) {
        self.lanes[i].0.store(PENDING, Ordering::Release);
        self.retry.fetch_or(1 << i, Ordering::Release);
    }

    /// Called by the platform when refused submissions or busy recipients can progress.
    pub fn retry_pending(self: &Arc<Self>) {
        if self.activation_retry.load(Ordering::Relaxed) != 0 {
            let mut mask = self.activation_retry.swap(0, Ordering::AcqRel);
            while mask != 0 {
                let lane = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                self.start_activation(lane);
            }
        }
        if self.retry.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut retry = self.retry.swap(0, Ordering::AcqRel);
        while retry != 0 {
            let i = retry.trailing_zeros() as usize;
            retry &= retry - 1;
            self.submit(i, false);
        }
    }

    // The receipt retains the owner's dequeue permit while the image is read.
    // A refused carrier leaves the same receipt in the queue for a later retry.
    fn start_activation(self: &Arc<Self>, lane: usize) {
        let start = self.activations[lane].with(|work| {
            if work.running || work.queue.is_empty() {
                return false;
            }
            work.running = true;
            true
        });
        if !start {
            return;
        }
        let worker = self.clone();
        if self
            .carriers
            .dispatch_any(lane as CpuId, Box::new(move || worker.activate_lane(lane)))
            .is_err()
        {
            self.activations[lane].with(|work| work.running = false);
            self.activation_retry.fetch_or(1 << lane, Ordering::Release);
        }
    }

    fn activate_lane(self: &Arc<Self>, lane: usize) {
        let Some(rt) = self.runtime.upgrade() else {
            return;
        };
        loop {
            let next = self.activations[lane].with(Activations::next);
            let Some(wake) = next else { return };
            let cpu = rt.lifecycle.as_ref().map_or(0, |l| (l.current_cpu)());
            self.activate(&rt, cpu, lane, wake);
        }
    }

    fn activate(self: &Arc<Self>, rt: &Runtime, cpu: CpuId, lane: usize, wake: Activation) {
        let id = match wake {
            Activation::Prepared(id) => id,
            Activation::Reserved(wake) => {
                let partition = wake.receipt.lane;
                let result = rt.activate_reserved(wake.receipt, &mut |_| {});
                if result.is_ok()
                    && rt.services.events.has_reservable_wake(partition)
                {
                    self.notify(1 << partition);
                }
                match result {
                    Ok(Some(id)) => {
                        if let Some((sink, cpu, requested, locked)) = wake.timing {
                            sink.admitted(cpu, &id, requested, locked);
                        }
                        id
                    }
                    Ok(None) => return,
                    Err(error) => {
                        self.lanes[lane].0.fetch_or(PENDING, Ordering::AcqRel);
                        self.retry.fetch_or(1 << lane, Ordering::Release);
                        if !matches!(error, RuntimeError::Object(ObjectError::Conflict)) {
                            (self.report)(WakeFailure::Admission(error));
                        }
                        return;
                    }
                }
            }
        };
        if let Some(activity) = rt.services.activities.delegate_on_carrier(&id, cpu)
            && let Err(error) =
                contention::execution(cpu, || rt.services.activities.execute(&activity))
        {
            (self.report)(WakeFailure::Execution {
                activity: activity.id.clone(),
                error,
            });
        }
    }

    // Release the receiver slot before image IO or executing a continuation.
    // Another owner can run even if this step blocks. When no one takes the
    // slot, this carrier can claim another receipt without a new submission.
    fn serve(
        self: &Arc<Self>,
        rt: &Runtime,
        cpu: CpuId,
        receiver: usize,
        partition: usize,
        wake: Activation,
    ) -> bool {
        let lane = match &wake {
            Activation::Reserved(w) => iface_event::wake_partition(&w.receipt.owner),
            Activation::Prepared(_) => receiver,
        } % self.lanes.len();
        if !self.independent_executor.load(Ordering::Acquire) {
            self.enqueue(lane, wake);
            return true;
        }
        let state = &self.lanes[receiver].0;
        let notified = state.swap(0, Ordering::AcqRel) & PENDING != 0;
        let events = &rt.services.events;
        let mut pending = if events.has_reservable_wake(partition) {
            1 << partition
        } else {
            0
        };
        // A peer can claim the work that set PENDING before this handoff.
        // Disarm first so a later publisher can submit its own worker.
        // Preserve blocked heads, held retries and a mailbox being filled.
        if notified
            && (pending != 0
                || self.direct[receiver].try_with(|slot| slot.is_some()).unwrap_or(true)
                || rt.host.deliveries.has_held()
                || (0..WAKE_PARTITIONS).any(|i| events.first_sequence(i).is_some()))
        {
            pending |= 1 << receiver;
        }
        if pending != 0 {
            self.notify(pending);
        }
        self.activate(rt, cpu, lane, wake);
        state
            .compare_exchange(0, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn enqueue(self: &Arc<Self>, lane: usize, wake: Activation) {
        self.activations[lane].with(|work| work.queue.push_back(wake));
        self.start_activation(lane);
    }

    fn run(self: &Arc<Self>, i: usize, rt: Arc<Runtime>) -> usize {
        let cpu = rt.lifecycle.as_ref().map_or(0, |l| (l.current_cpu)());
        let observer = self.observer.with(|sink| sink.clone());
        let timing = observer
            .as_ref()
            .and_then(|sink| sink.started(cpu).map(|at| (sink, at)));
        let receipts = self.drain(i, &rt, cpu, timing.map(|(sink, _)| sink));
        if let Some((sink, at)) = timing {
            sink.finished(cpu, at);
        }
        receipts
    }

    fn drain(
        self: &Arc<Self>,
        i: usize,
        rt: &Runtime,
        cpu: CpuId,
        observer: Option<&Arc<dyn WakeObserver>>,
    ) -> usize {
        let mut receipts = 0;
        let state = &self.lanes[i].0;
        loop {
            state.fetch_and(!PENDING, Ordering::AcqRel);
            let first = receipts;
            loop {
                // Both the prepared mailbox and the ordinary queue consume
                // this carrier's admission quantum.
                if receipts != first && (receipts - first) % 8 == 0 {
                    (self.yield_cpu)();
                }
                if rt.services.activities.manual_claims_enabled() {
                    self.defer(i);
                    return receipts;
                }
                if let Some((partition, id)) = self.direct[i].with(Option::take) {
                    receipts += 1;
                    if !self.serve(rt, cpu, i, partition, Activation::Prepared(id)) {
                        return receipts;
                    }
                    continue;
                }
                if let Err(error) = rt.reap_deleted() {
                    (self.report)(WakeFailure::Admission(error));
                    self.defer(i);
                    return receipts;
                }
                let clock = observer.map(|_| rt.services.clock.as_ref());
                let requested = clock.map_or(0, Clock::now_ns);
                let Some(receipt) = rt.reserve_wake(clock, &mut BTreeSet::new()) else {
                    break;
                };
                let partition = receipt.lane;
                let timing = observer.map(|sink| (sink.clone(), cpu, requested, receipt.locked));
                receipts += 1;
                if !self.serve(
                    rt,
                    cpu,
                    i,
                    partition,
                    Activation::Reserved(ReservedWake { receipt, timing }),
                ) {
                    return receipts;
                }
            }
            if rt.host.deliveries.pending(rt.services.events.as_ref()) {
                self.defer(i);
                return receipts;
            }
            // Consecutive publication groups can reuse a productive carrier.
            // Only watch this lane's notification bit during the bounded grace.
            if receipts - first > 1 {
                for _ in 0..BURST_REARM_SPINS {
                    if state.load(Ordering::Acquire) != ACTIVE {
                        break;
                    }
                    core::hint::spin_loop();
                }
            }
            // A publication racing disarm either marked this carrier or saw an
            // idle slot and submitted its successor. Both transitions use one word.
            if state
                .compare_exchange(ACTIVE, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return receipts;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_skips_a_consumed_notice_and_resubmits_a_waiting_mailbox_once() {
        let (rt, host) = super::super::tests::setup();
        let jobs = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let submissions = jobs.clone();
        let receiver = rt.enable_wake_receiver(
            host,
            1,
            || {},
            Some(Arc::new(move |_, step| submissions.lock().unwrap().push_back(step))),
            |e| panic!("{e:?}"),
        );
        receiver.enable_executor_dispatch();
        let id = |random| ObjectId {
            kind: "activity".into(),
            random,
        };

        // The last receipt was already claimed when its notification arrived.
        receiver.lanes[0].0.store(ACTIVE, Ordering::Release);
        receiver.notify(1);
        assert!(receiver.serve(&rt, 0, 0, 0, Activation::Prepared(id(1))));
        assert!(jobs.lock().unwrap().is_empty());

        // A publisher still holding the mailbox lock can finish the transfer
        // after handoff. The old carrier must allow its successor to start.
        receiver.notify(1);
        let (done, handed_off) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let result = receiver.direct[0].with(|slot| {
                scope.spawn(|| {
                    done.send(receiver.serve(&rt, 0, 0, 0, Activation::Prepared(id(2)))).unwrap();
                });
                let result = handed_off.recv_timeout(std::time::Duration::from_secs(5));
                *slot = Some((0, id(3)));
                result
            });
            assert_eq!(result, Ok(false));
        });
        let job = jobs.lock().unwrap().pop_front().unwrap();
        assert_eq!(job(), 1);
        assert!(jobs.lock().unwrap().is_empty());
        assert_eq!(receiver.lanes[0].0.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_continuously_refilled_prepared_mailbox_yields_every_eight_receipts() {
        use core::sync::atomic::AtomicUsize;
        use iface_platform::PlatformError;

        struct Refill {
            receiver: ThreadLock<Weak<WakeReceiver>>,
            processed: AtomicUsize,
        }
        impl Carriers for Refill {
            fn dispatch(
                &self,
                _: CpuId,
                step: Box<dyn FnOnce() + Send>,
            ) -> Result<(), PlatformError> {
                step();
                let count = self.processed.fetch_add(1, Ordering::Relaxed) + 1;
                if count < 17 {
                    let receiver = self.receiver.with(|r| r.upgrade()).unwrap();
                    receiver.direct[0].with(|pending| *pending = Some((0, activity(count))));
                }
                Ok(())
            }
        }
        fn activity(index: usize) -> ObjectId {
            ObjectId { kind: "activity".into(), random: index as u128 }
        }
        static YIELDS: AtomicUsize = AtomicUsize::new(0);
        let runtime = super::super::tests::setup().0;
        let carriers = Arc::new(Refill {
            receiver: ThreadLock::new(Weak::new()),
            processed: AtomicUsize::new(0),
        });
        let receiver = runtime.enable_wake_receiver(carriers.clone(), 1, || {
            YIELDS.fetch_add(1, Ordering::Relaxed);
        }, None, |error| panic!("{error:?}"));
        carriers.receiver.with(|r| *r = Arc::downgrade(&receiver));
        receiver.direct[0].with(|pending| *pending = Some((0, activity(0))));
        receiver.lanes[0].0.store(ACTIVE, Ordering::Release);
        assert_eq!(receiver.drain(0, &runtime, 0, None), 17);
        assert_eq!(carriers.processed.load(Ordering::Relaxed), 17);
        assert_eq!(YIELDS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn activation_drain_preserves_fifo_and_releases_only_oversized_idle_buffers() {
        let mut work = Activations::default();
        for count in [8, 64, 8] {
            let before = work.queue.capacity();
            work.running = true;
            for random in 0..count {
                work.queue.push_back(Activation::Prepared(ObjectId {
                    kind: "activity".into(),
                    random,
                }));
            }
            let peak = work.queue.capacity();
            for random in 0..count {
                let Some(Activation::Prepared(id)) = work.next() else {
                    panic!()
                };
                assert_eq!(id.random, random);
                assert!(work.running);
                assert_eq!(work.queue.capacity(), peak);
            }
            assert!(work.next().is_none());
            assert!(!work.running);
            if count == 64 {
                assert_eq!(work.queue.capacity(), 16);
            } else {
                assert_eq!(work.queue.capacity(), peak);
                assert!(peak >= before);
            }
        }
    }
}
