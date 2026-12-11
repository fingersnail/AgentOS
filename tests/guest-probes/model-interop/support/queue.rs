use super::*;
use std::collections::BTreeSet;

struct Metered {
    starts: Arc<Mutex<Vec<(u128, u64)>>>,
    clock: Arc<ManualClock>,
    first_error: Option<ModelError>,
}
struct UsageStream;
impl ProviderStream for UsageStream {
    fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
        Ok(Some(Chunk::Finished(Usage {
            input_tokens: 5,
            cached_input_tokens: 2,
            output_tokens: 20,
        }.into())))
    }
}
impl Provider for Metered {
    fn start(&self, request: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
        let mut starts = self.starts.lock().unwrap();
        starts.push((request.caller.agent.random, self.clock.now_ns()));
        if starts.len() == 1
            && let Some(error) = &self.first_error
        {
            return Err(error.clone());
        }
        Ok(Box::new(UsageStream))
    }
}

#[test]
fn queued_and_retried_prompts_hold_the_submitted_snapshot_until_completion() {
    let sys = System::new();
    let clock = Arc::new(ManualClock::default());
    let starts = Arc::new(Mutex::new(vec![]));
    let sched = sys.with_clock(
        Arc::new(Metered {
            starts: starts.clone(),
            clock: clock.clone(),
            first_error: Some(ModelError::Transport),
        }),
        Policy::default(),
        clock.clone(),
    );
    let req = sys.request(1);
    let snapshot = sys.contexts.snapshot(&req.context.context).unwrap();
    let owner = Arc::new(());
    let weak = Arc::downgrade(&owner);
    let revision = iface_object::ObjectVersion {
        id: req.context.context.clone(),
        version: snapshot.version,
    };
    let pin = iface_object::VersionHandle::new(revision, || unreachable!()).with_lease(owner);
    let caller = req.caller.clone();
    let request = sched
        .submit_with(
            req,
            SubmitOptions {
                sources: vec![Arc::new(iface_context::PinnedSnapshot::with_pin(snapshot, pin))],
                interval: None,
            },
        )
        .unwrap();
    assert!(weak.upgrade().is_some());
    while sched.poll().unwrap() {}
    assert_eq!(starts.lock().unwrap().len(), 1);
    assert!(weak.upgrade().is_some());
    clock
        .0
        .store(Policy::default().backoff_ns, Ordering::Relaxed);
    while sched.poll().unwrap() {}
    assert_eq!(starts.lock().unwrap().len(), 2);
    assert!(weak.upgrade().is_none());
    assert!(sched.take_result(&caller, &request).unwrap().is_ok());
}

#[test]
fn retry_after_stops_the_whole_fifo_and_restores_the_original_order() {
    let sys = System::new();
    let clock = Arc::new(ManualClock::default());
    let starts = Arc::new(Mutex::new(vec![]));
    let provider = Metered {
        starts: starts.clone(),
        clock: clock.clone(),
        first_error: Some(ModelError::RateLimited {
            retry_after_ns: Some(1_000_000_000),
        }),
    };
    let sched = sys.with_clock(Arc::new(provider), Policy::default(), clock.clone());
    for n in 0..4 {
        sched.submit(sys.request(n)).unwrap();
    }
    while sched.poll().unwrap() {}
    clock.0.store(999_999_999, Ordering::Relaxed);
    while sched.poll().unwrap() {}
    assert_eq!(*starts.lock().unwrap(), [(0, 0)]);
    clock.0.store(1_000_000_000, Ordering::Relaxed);
    while sched.poll().unwrap() {}
    assert_eq!(
        starts
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.0)
            .collect::<Vec<_>>(),
        [0, 0, 1, 2, 3]
    );
    for n in 0..4 {
        assert_eq!(sched.usage(&id("agent", n)).output_tokens, 20);
    }
}

#[test]
fn a_transport_retry_leaves_other_requests_ready_for_dispatch() {
    let sys = System::new();
    let clock = Arc::new(ManualClock::default());
    let starts = Arc::new(Mutex::new(vec![]));
    let provider = Metered {
        starts: starts.clone(),
        clock: clock.clone(),
        first_error: Some(ModelError::Transport),
    };
    let policy = Policy {
        in_flight: 1,
        ..Policy::default()
    };
    let retry_at = policy.backoff_ns;
    let sched = sys.with_clock(Arc::new(provider), policy, clock.clone());
    for n in 0..3 {
        sched.submit(sys.request(n)).unwrap();
    }
    while sched.poll().unwrap() {}
    assert_eq!(*starts.lock().unwrap(), [(0, 0), (1, 0), (2, 0)]);
    clock.0.store(retry_at, Ordering::Relaxed);
    while sched.poll().unwrap() {}
    assert_eq!(starts.lock().unwrap().last(), Some(&(0, retry_at)));
    for n in 0..3 {
        assert_eq!(sched.usage(&id("agent", n)).output_tokens, 20);
    }
}

#[test]
fn terminating_during_backoff_keeps_the_original_attempt_number() {
    for cancel in [false, true] {
        let sys = System::new();
        let clock = Arc::new(ManualClock::default());
        let starts = Arc::new(Mutex::new(vec![]));
        let sched = sys.with_clock(
            Arc::new(Metered {
                starts: starts.clone(),
                clock: clock.clone(),
                first_error: Some(ModelError::Transport),
            }),
            Policy {
                backoff_ns: 100,
                timeout_ns: 50,
                ..Policy::default()
            },
            clock.clone(),
        );
        let req = sys.request(1);
        let job = sched.submit(req.clone()).unwrap();
        sys.watch(&job, &req.caller.agent);
        let retry = sys.until(&sched, &req.caller.agent, MODEL_RETRY);
        assert_eq!(field(retry.last().unwrap(), "attempt"), 1);
        assert_eq!(sched.poll_width(), 0);
        assert_eq!(sched.next_poll_ns(), Some(50));
        if cancel {
            sched.cancel(&job).unwrap();
        } else {
            clock.0.store(50, Ordering::Relaxed);
        }
        let failed = sys.until(&sched, &req.caller.agent, MODEL_FAILED);
        let terminal = failed.last().unwrap();
        assert_eq!(field(terminal, "attempt"), 1);
        assert_eq!(text_field(terminal, "phase"), Some("backoff"));
        assert_eq!(
            text_field(terminal, "failure_reason"),
            Some(if cancel { "cancelled" } else { "deadline" })
        );
        assert!(
            !terminal
                .attributes
                .iter()
                .any(|a| a.name == "request_bytes_written")
        );
        assert_eq!(*starts.lock().unwrap(), [(1, 0)]);
    }
}

#[test]
fn requests_and_reported_tokens_each_bound_dispatch_at_their_own_rate() {
    for (rpm, tpm, interval) in [
        (4, 0, 15_000_000_000),
        (0, 50, 30_000_000_000),
        (4, 50, 30_000_000_000),
    ] {
        let sys = System::new();
        let clock = Arc::new(ManualClock::default());
        let starts = Arc::new(Mutex::new(vec![]));
        let provider = Metered {
            starts: starts.clone(),
            clock: clock.clone(),
            first_error: None,
        };
        let sched = sys.with_clock(
            Arc::new(provider),
            Policy {
                requests_per_minute: rpm,
                tokens_per_minute: tpm,
                ..Policy::default()
            },
            clock.clone(),
        );
        for n in 0..4 {
            sched.submit(sys.request(n)).unwrap();
        }
        for n in 0..4 {
            clock.0.store(n * interval, Ordering::Relaxed);
            while sched.poll().unwrap() {}
            clock.0.store((n + 1) * interval - 1, Ordering::Relaxed);
            while sched.poll().unwrap() {}
            assert_eq!(starts.lock().unwrap().len(), n as usize + 1);
        }
        assert_eq!(starts.lock().unwrap().last().unwrap().1, 3 * interval);
    }
}

#[derive(Default)]
struct Gates {
    started: Vec<u128>,
    ready: BTreeSet<u128>,
}
struct ProviderGates(Arc<Mutex<Gates>>);
struct WaitingStream(u128, Arc<Mutex<Gates>>);
impl Provider for ProviderGates {
    fn start(&self, req: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
        let owner = req.caller.agent.random;
        self.0.lock().unwrap().started.push(owner);
        Ok(Box::new(WaitingStream(owner, self.0.clone())))
    }
}
impl ProviderStream for WaitingStream {
    fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
        Ok(self.1.lock().unwrap().ready.remove(&self.0).then(|| {
            Chunk::Finished(Usage {
                output_tokens: 1,
                ..Usage::default()
            }.into())
        }))
    }
}

#[test]
fn fifo_refills_on_the_completing_poll_and_cancels_an_undispatched_request() {
    let sys = System::new();
    let gates = Arc::new(Mutex::new(Gates::default()));
    let sched = sys.with_provider(
        Arc::new(ProviderGates(gates.clone())),
        Policy {
            capacity: 5,
            in_flight: 2,
            ..Policy::default()
        },
    );
    let mut requests = Vec::new();
    for n in 0..5 {
        let req = sys.request(n);
        let owner = req.caller.clone();
        requests.push((owner, sched.submit(req).unwrap()));
    }
    assert!(gates.lock().unwrap().started.is_empty());
    assert_eq!(sched.submit(sys.request(5)), Err(ModelError::QueueFull));
    while sched.poll().unwrap() {}
    assert_eq!(gates.lock().unwrap().started, [0, 1]);
    sched.cancel(&requests[3].1).unwrap();
    while sched.poll().unwrap() {}
    assert_eq!(
        sched.take_result(&requests[3].0, &requests[3].1),
        Some(Err(ModelError::Cancelled))
    );
    gates.lock().unwrap().ready.insert(1);
    loop {
        assert!(sched.poll().unwrap());
        if sched.take_result(&requests[1].0, &requests[1].1).is_some() {
            break;
        }
    }
    assert_eq!(gates.lock().unwrap().started, [0, 1, 2]);
    gates.lock().unwrap().ready.extend([0, 2, 4]);
    while sched.poll().unwrap() {}
    assert_eq!(gates.lock().unwrap().started, [0, 1, 2, 4]);
    for n in [0, 2, 4] {
        let (owner, id) = &requests[n];
        assert!(sched.take_result(owner, id).unwrap().is_ok());
        assert!(sched.take_result(owner, id).is_none());
        assert_eq!(sched.usage(&owner.agent).output_tokens, 1);
    }
}

#[test]
fn independent_polls_share_the_wire_limit_while_jobs_are_off_the_queue() {
    use std::sync::{Condvar, mpsc};
    use std::time::Duration;

    struct Paused {
        starts: mpsc::Sender<u128>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Provider for Paused {
        fn start(&self, req: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
            self.starts.send(req.caller.agent.random).unwrap();
            let (gate, wake) = &*self.gate;
            let (open, _) = wake
                .wait_timeout_while(gate.lock().unwrap(), Duration::from_secs(5), |open| !*open)
                .unwrap();
            assert!(*open, "provider was never released");
            Ok(Box::new(UsageStream))
        }
    }

    let sys = System::new();
    let (starts, entered) = mpsc::channel();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let sched = sys.with_provider(
        Arc::new(Paused {
            starts,
            gate: gate.clone(),
        }),
        Policy {
            in_flight: 2,
            ..Policy::default()
        },
    );
    for owner in 0..3 {
        sched.submit(sys.request(owner)).unwrap();
    }
    assert_eq!(sched.poll_width(), 2);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| sched.poll().unwrap());
        }
        let first = entered.recv_timeout(Duration::from_secs(2));
        let second = entered.recv_timeout(Duration::from_secs(2));
        let idle = if first.is_ok() && second.is_ok() {
            Some(sched.poll())
        } else {
            None
        };
        let leaked = entered.try_recv();
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let mut pair = [first.unwrap(), second.unwrap()];
        pair.sort();
        assert_eq!(pair, [0, 1]);
        assert_eq!(idle, Some(Ok(false)));
        assert!(leaked.is_err());
    });
    while sched.poll().unwrap() {}
    assert_eq!(entered.try_iter().collect::<Vec<_>>(), [2]);
}

type Wake = Box<dyn FnOnce() + Send>;
#[derive(Default)]
struct Wire {
    wakers: std::collections::BTreeMap<u128, Wake>,
    reads: std::collections::BTreeMap<u128, usize>,
    data: BTreeSet<u128>,
}
struct Transport(Arc<Mutex<Wire>>);
struct Stream(u128, Arc<Mutex<Wire>>);
impl Provider for Transport {
    fn start(&self, req: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
        Ok(Box::new(Stream(req.caller.agent.random, self.0.clone())))
    }
}
impl ProviderStream for Stream {
    fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
        let mut wire = self.1.lock().unwrap();
        *wire.reads.entry(self.0).or_default() += 1;
        Ok(wire
            .data
            .remove(&self.0)
            .then_some(Chunk::Finished(Usage::default().into())))
    }
    fn arm_ready(&mut self, wake: Wake) -> Option<u64> {
        let mut wire = self.1.lock().unwrap();
        if self.0 == 3 {
            wire.data.insert(3);
            drop(wire);
            wake(); // The connection became readable during registration.
        } else {
            wire.wakers.insert(self.0, wake);
        }
        Some(u64::MAX)
    }
}

#[test]
fn a_socket_wake_resumes_only_its_stream_and_parked_requests_keep_their_deadlines() {
    let sys = System::new();
    let wire = Arc::new(Mutex::new(Wire::default()));
    let clock = Arc::new(ManualClock::default());
    let sched = sys.with_clock(
        Arc::new(Transport(wire.clone())),
        Policy {
            in_flight: 4,
            timeout_ns: 1000,
            ..Policy::default()
        },
        clock.clone(),
    );
    let mut pending = Vec::new();
    for n in 0..4 {
        let req = sys.request(n);
        pending.push((req.caller.clone(), sched.submit(req).unwrap()));
    }
    for _ in 0..30 {
        sched.poll().unwrap();
    }
    assert!(
        sched
            .take_result(&pending[3].0, &pending[3].1)
            .unwrap()
            .is_ok()
    );
    assert_eq!(sched.poll_width(), 0);
    let wake = {
        let mut wire = wire.lock().unwrap();
        assert_eq!(wire.reads[&0], 1);
        assert_eq!(wire.reads[&1], 1);
        wire.data.insert(1);
        wire.wakers.remove(&1).unwrap()
    };
    wake();
    // A new admission can use the free permit from request 3. Its setup
    // must leave this socket wake for the first read-capable poll.
    let fresh = sys.request(4);
    let new_request = sched.submit(fresh).unwrap();
    sched.poll().unwrap();
    assert!(
        sched
            .take_result(&pending[1].0, &pending[1].1)
            .unwrap()
            .is_ok()
    );
    assert_eq!(wire.lock().unwrap().reads[&0], 1);
    sched.cancel(&new_request).unwrap();
    sched.poll().unwrap();
    sched.cancel(&pending[0].1).unwrap();
    sched.poll().unwrap();
    assert_eq!(
        sched
            .take_result(&pending[0].0, &pending[0].1)
            .unwrap()
            .err(),
        Some(ModelError::Cancelled)
    );
    clock.0.store(1001, Ordering::Release);
    assert!(sched.poll_width() > 0);
    sched.poll().unwrap();
    assert_eq!(
        sched
            .take_result(&pending[2].0, &pending[2].1)
            .unwrap()
            .err(),
        Some(ModelError::Transport)
    );
}

#[test]
fn a_partial_socket_wake_does_not_strand_a_completed_response() {
    let sys = System::new();
    let wire = Arc::new(Mutex::new(Wire::default()));
    let sched = sys.with_clock(
        Arc::new(Transport(wire.clone())),
        Policy::default(),
        Arc::new(ManualClock::default()),
    );
    sched.submit(sys.request(0)).unwrap();
    let ready = sys.request(1);
    let caller = ready.caller.clone();
    let request = sched.submit(ready).unwrap();
    while sched.poll().unwrap() {}

    // Only the second socket has a complete frame. Both notifications arrive
    // before the carrier is dispatched, and neither socket sends another byte.
    let (partial, complete) = {
        let mut wire = wire.lock().unwrap();
        wire.data.insert(1);
        (
            wire.wakers.remove(&0).unwrap(),
            wire.wakers.remove(&1).unwrap(),
        )
    };
    partial();
    complete();
    while sched.poll().unwrap() {}
    assert!(sched.take_result(&caller, &request).is_some_and(|r| r.is_ok()));
    assert!(wire.lock().unwrap().wakers.contains_key(&0));
}

#[test]
fn a_retry_records_both_attempts_against_the_submitting_cpu() {
    use iface_measure::{Batch, FixedRecord, Measurements, Record, TraceId};
    use std::sync::atomic::AtomicU32;
    static CPU: AtomicU32 = AtomicU32::new(2);

    #[derive(Default)]
    struct Attempts(Mutex<Vec<FixedRecord>>);
    impl Measurements for Attempts {
        fn enable(&self, _: bool) {}
        fn record(&self, _: Record) {
            panic!("the attempt allocated an owned measurement record");
        }
        fn record_fixed(&self, record: FixedRecord) {
            self.0.lock().unwrap().push(record);
        }
        fn drain(&self, _: u32, _: usize) -> Batch {
            unreachable!()
        }
    }

    let sys = System::new();
    let clock = Arc::new(ManualClock::default());
    let provider = Metered {
        starts: Default::default(),
        clock: clock.clone(),
        first_error: Some(ModelError::Transport),
    };
    let mut services = sys.services(Arc::new(provider), clock.clone());
    let attempts = Arc::new(Attempts::default());
    services.measurements = Some(attempts.clone());
    services.current_cpu = || CPU.load(Ordering::Relaxed);
    let policy = Policy::default();
    let sched = Scheduler::new(services, policy, HostLock::<State>::default());

    let mut request = sys.request(1);
    request.caller.activity.kind = "test-activity".into();
    let id = sched.submit(request).unwrap();
    CPU.store(7, Ordering::Relaxed);
    while sched.poll().unwrap() {}
    clock.0.store(policy.backoff_ns, Ordering::Relaxed);
    CPU.store(4, Ordering::Relaxed);
    while sched.poll().unwrap() {}
    let rows = attempts.0.lock().unwrap();
    assert_eq!(rows.len(), 2);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!((row.cpu, row.value), (2, i as u64 + 1));
        assert_eq!(row.kind, "model.request");
        assert_eq!(
            row.object,
            Some(TraceId {
                kind: "model-request",
                random: id.random
            })
        );
        assert_eq!(
            row.activity,
            Some(TraceId {
                kind: "test-activity",
                random: 1
            })
        );
        assert_eq!(row.cause, None);
    }
    assert!(rows[1].time_ns >= rows[0].time_ns + policy.backoff_ns);
}
