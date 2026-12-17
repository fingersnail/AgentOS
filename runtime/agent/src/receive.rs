//! Coalesced admission of accepted wakes. The event service signals after enqueue.
use super::*;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use iface_event::WAKE_PARTITIONS;
use iface_platform::{Carriers, CpuId};

// Keep the originating event partitions in the low bits until handoff.
// PENDING can also mean a prepared mailbox or a retry without an index head.
const PENDING: u32 = 1 << WAKE_PARTITIONS;
const ACTIVE: u32 = PENDING << 1;
const BURST_REARM_SPINS: usize = 128;

// A successor must be posted before running a potentially blocking
// activation. Prefer a peer if a local reschedule interrupt could switch
// this carrier away inside dispatch. The successor remains movable.
fn preferred_cpu(lane: usize, serving: Option<CpuId>, cpus: usize) -> CpuId {
    if serving == Some(lane as CpuId) {
        ((lane + 1) % cpus) as CpuId
    } else {
        lane as CpuId
    }
}

fn next_receiver(slots: &mut u16, local: u16) -> usize {
    let remote = *slots & !local;
    let i = if remote == 0 { *slots } else { remote }.trailing_zeros() as usize;
    *slots &= !(1 << i);
    i
}

#[derive(Default)]
#[repr(align(64))]
struct Lane(AtomicU32);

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
    // Deferred event partitions, not carrier lanes. A manual consumer can
    // drain these before the switch back to automatic execution.
    manual: AtomicU16,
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
            manual: AtomicU16::new(0),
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

    fn notify(self: &Arc<Self>, partitions: u16) {
        let Some(rt) = self.runtime.upgrade() else {
            return;
        };
        if rt.services.activities.manual_claims_enabled() {
            self.manual.fetch_or(partitions, Ordering::Release);
            return;
        }
        if partitions.count_ones() == 1 {
            let partition = partitions.trailing_zeros() as usize;
            if rt.host.owners[partition].has_prepared.load(Ordering::Acquire)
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
        self.arm(&rt, partitions, None);
    }

    fn arm(self: &Arc<Self>, rt: &Runtime, mut partitions: u16, serving: Option<CpuId>) {
        let mut slots = 0u16;
        let mut notices = [0u16; WAKE_PARTITIONS];
        while partitions != 0 {
            let partition = partitions.trailing_zeros() as usize;
            let i = partition % self.lanes.len();
            notices[i] |= 1 << partition;
            slots |= 1 << i;
            partitions &= partitions - 1;
        }
        let parallel = slots.count_ones() > 1;
        // A local reschedule interrupt can run a whole continuation before
        // dispatch returns. Submit remote preferences first. The oldest
        // publication and the owner permit still decide admission.
        let local = if parallel && self.submission.is_none() {
            rt.lifecycle.as_ref().map_or(0, |l| {
                1u16.checked_shl((l.current_cpu)()).unwrap_or(0)
            })
        } else {
            0
        };
        let mut coalesced = 0;
        while slots != 0 {
            let i = next_receiver(&mut slots, local);
            let notice = PENDING | u32::from(notices[i]);
            if self.lanes[i].0.fetch_or(notice, Ordering::AcqRel) & ACTIVE == 0 {
                // Movable placement may fall back to the calling CPU. Keep
                // peer requests distinct until all have been posted. The
                // publisher's own slot can then be stolen by an idle peer.
                self.submit(i, parallel && local & (1 << i) == 0, serving);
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

    fn submit(self: &Arc<Self>, i: usize, prefer_distinct: bool, serving: Option<CpuId>) {
        let Some(rt) = self.runtime.upgrade() else {
            return;
        };
        if rt.services.activities.manual_claims_enabled() {
            self.retry.fetch_or(1 << i, Ordering::Release);
            return;
        }
        let state = &self.lanes[i].0;
        if state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                (v & (PENDING | ACTIVE) == PENDING).then_some((v & !PENDING) | ACTIVE)
            })
            .is_err()
        {
            return;
        }
        if let Some(submit) = &self.submission {
            let worker = self.clone();
            submit(i, Box::new(move || worker.run(i, rt)));
            return;
        }
        let cpu = preferred_cpu(i, serving, self.lanes.len());
        let admission = |runtime| -> Box<dyn FnOnce() + Send> {
            let worker = self.clone();
            Box::new(move || {
                worker.run(i, runtime);
            })
        };
        let result = if prefer_distinct {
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
        // Refusing a carrier must not collapse multiple partitions to one.
        let state = &self.lanes[i].0;
        state.update(Ordering::AcqRel, Ordering::Acquire, |v| (v | PENDING) & !ACTIVE);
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
        if self.retry.load(Ordering::Relaxed) != 0 {
            let mut retry = self.retry.swap(0, Ordering::AcqRel);
            while retry != 0 {
                let i = retry.trailing_zeros() as usize;
                retry &= retry - 1;
                self.submit(i, false, None);
            }
        }
        if self.manual.load(Ordering::Relaxed) != 0
            && let Some(rt) = self.runtime.upgrade()
            && !rt.services.activities.manual_claims_enabled()
        {
            // Detach before testing heads. A concurrent notice either belongs
            // to this batch, sets a fresh bit or goes through normal dispatch.
            // Failed admissions left the event queue but still own a permit.
            let mut pending = self.manual.swap(0, Ordering::Acquire);
            let mut live = pending & rt.host.deliveries.held_mask();
            pending &= !live;
            while pending != 0 {
                let i = pending.trailing_zeros() as usize;
                pending &= pending - 1;
                if rt.services.events.first_sequence(i).is_some() {
                    live |= 1 << i;
                }
            }
            if live != 0 {
                self.arm(&rt, live, None);
            }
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
                // Independent receivers hand off before activation. New
                // deliveries and release of blocked owner gates both notify.
                if result.is_ok()
                    && !self.independent_executor.load(Ordering::Acquire)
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
        // A reserved receipt already carries the partition chosen by the
        // index. A transferred activity stays on its prepared mailbox.
        let lane = match &wake {
            Activation::Reserved(_) => partition % self.lanes.len(),
            Activation::Prepared(_) => receiver,
        };
        if !self.independent_executor.load(Ordering::Acquire) {
            self.enqueue(lane, wake);
            return true;
        }
        let state = &self.lanes[receiver].0;
        let notices = state.swap(0, Ordering::AcqRel);
        let notified = notices & PENDING != 0;
        let events = &rt.services.events;
        // A batch can map several partitions to one carrier. This carrier
        // may also have taken an older head from a different lane. Check
        // only its signalled siblings and the partition it actually claimed.
        // A blocked image read or continuation must not strand its sibling.
        let mut check = notices as u16 | (1 << partition);
        let mut pending = 0;
        while check != 0 {
            let i = check.trailing_zeros() as usize;
            check &= check - 1;
            if events.has_reservable_wake(i) {
                pending |= 1 << i;
            }
        }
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
            // This handoff can cover a mailbox, even with no event head.
            // Keep its retry live across a concurrent switch to manual mode.
            self.arm(rt, pending, Some(cpu));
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
            let miss = loop {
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
                let receipt = match rt.reserve_wake(clock, &mut BTreeSet::new()) {
                    Ok(receipt) => receipt,
                    Err(miss) => break miss,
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
            };
            if rt.host.deliveries.pending(rt.services.events.as_ref(), miss) {
                self.defer(i);
                return receipts;
            }
            // Consecutive publication groups can reuse a productive carrier.
            // Only watch this lane's notification bit during the bounded grace.
            if receipts - first > 1 {
                for _ in 0..BURST_REARM_SPINS {
                    if state.load(Ordering::Acquire) & PENDING != 0 {
                        break;
                    }
                    core::hint::spin_loop();
                }
            }
            // A publication racing disarm either marked this carrier or saw an
            // idle slot and submitted its successor. Both transitions use one word.
            if state
                .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                    (v & PENDING == 0).then_some(0)
                })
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
    fn a_movable_successor_prefers_a_peer_without_changing_receiver_ownership() {
        for cpus in 1..=WAKE_PARTITIONS {
            for lane in 0..cpus {
                assert_eq!(preferred_cpu(lane, None, cpus), lane as CpuId);
                for cpu in 0..cpus as CpuId {
                    let target = preferred_cpu(lane, Some(cpu), cpus);
                    assert!(target < cpus as CpuId);
                    if cpus > 1 {
                        assert_ne!(target, cpu);
                    }
                    if lane != cpu as usize {
                        assert_eq!(target, lane as CpuId);
                    }
                }
            }
        }
    }

    #[test]
    fn batch_submission_visits_every_peer_before_the_publisher() {
        for cpu in 0..WAKE_PARTITIONS {
            let local = 1 << cpu;
            let mut slots = u16::MAX;
            for peer in (0..WAKE_PARTITIONS).filter(|&i| i != cpu) {
                assert_eq!(next_receiver(&mut slots, local), peer);
            }
            assert_eq!(next_receiver(&mut slots, local), cpu);
            assert_eq!(slots, 0);
        }
    }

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
