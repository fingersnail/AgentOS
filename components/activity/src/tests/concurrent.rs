use super::*;
use std::sync::Barrier;

#[test]
fn returned_yield_and_concurrent_claim_keep_one_executor() {
    struct Yielding {
        entered: Barrier,
        leave: Barrier,
        active: AtomicBool,
        calls: AtomicUsize,
    }
    impl EntryExecutor for Yielding {
        fn launch(
            &self,
            _: &CallContext,
            _: &ObjectVersion,
            _: &Entry,
            _: &ObjectId,
            _: Option<&ObjectId>,
        ) -> Result<ObjectId, ObjectError> {
            unreachable!()
        }
        fn execute(&self, _: &Activity) -> Result<(), String> {
            unreachable!()
        }
        fn execute_step(&self, a: &Activity) -> Result<ExecutorStep, String> {
            assert!(
                !self.active.swap(true, SeqCst),
                "overlapping executor calls"
            );
            let step = if self.calls.fetch_add(1, SeqCst) == 0 {
                self.entered.wait();
                self.leave.wait();
                ExecutorStep::Yield(position(81))
            } else {
                assert_eq!(a.resume, position(81));
                ExecutorStep::Committed
            };
            self.active.store(false, SeqCst);
            Ok(step)
        }
    }
    let (d, _) = setup();
    let exec = Arc::new(Yielding {
        entered: Barrier::new(2),
        leave: Barrier::new(2),
        active: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    d.register_category(ExecutorClass::BUILTIN, exec.clone())
        .unwrap();
    let id = d.create(start(None)).unwrap();
    let first = d.next(0).unwrap();
    thread::scope(|scope| {
        let old = scope.spawn(|| d.execute(&first));
        exec.entered.wait();
        assert!(d.next(1).is_none());
        assert!(d.execute(&first).is_err());
        exec.leave.wait();
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let second = loop {
            if let Some(a) = d.next(1) {
                break a;
            }
            assert!(std::time::Instant::now() < limit, "lost returned yield");
            thread::yield_now();
        };
        assert_eq!(second.id, id);
        d.execute(&second).unwrap();
        old.join().unwrap().unwrap();
    });
    assert_eq!(exec.calls.load(SeqCst), 2);
    assert!(d.next(2).is_none());
}

fn interleave(seed: usize, lane: usize) {
    let mut x = (seed as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15) ^ lane as u64;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    for _ in 0..((x ^ (x >> 27)) & 7) {
        thread::yield_now();
    }
}

#[test]
fn randomized_cross_shard_waits_reject_the_closing_edge_and_interrupt_exactly_one() {
    const LANES: usize = 8;
    for seed in 0..32 {
        let (d, _) = setup();
        let ids: Vec<_> = (0..LANES).map(|_| d.create(start(None)).unwrap()).collect();
        for id in &ids {
            assert_eq!(d.next(0).unwrap().id, *id);
        }
        let gate = Barrier::new(LANES);
        let results = thread::scope(|scope| {
            let mut joins = Vec::new();
            for (lane, id) in ids.iter().enumerate() {
                let target = ids[(lane + 1) % LANES].clone();
                let on = if (lane + seed) % 2 == 0 {
                    WaitCondition::Activity(target)
                } else {
                    WaitCondition::BorrowReleased {
                        object: super::id("object", lane as u128),
                        holder: target,
                    }
                };
                let (d, gate) = (&d, &gate);
                joins.push(scope.spawn(move || {
                    gate.wait();
                    interleave(seed, lane);
                    let registered = d.wait(id, position(lane as u64), on.clone());
                    (on, registered)
                }));
            }
            joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            results
                .iter()
                .filter(|(_, r)| *r == Err(ActivityError::DependencyCycle))
                .count(),
            1
        );
        assert_eq!(d.graph().dependencies.len(), LANES - 1);
        for (id, (on, result)) in ids.iter().zip(results) {
            if result.is_ok() {
                assert!(!d.interrupt_wait(id, &WaitCondition::Timer { deadline_ns: 50 }));
                assert!(d.interrupt_wait(id, &on));
                assert!(!d.interrupt_wait(id, &on));
            } else {
                assert_eq!(d.get(id).unwrap().state, State::Running { cpu: 0 });
            }
        }
        assert_eq!(d.ready_queue().len(), LANES - 1);
        assert!(d.graph().dependencies.is_empty());
    }
}

#[test]
fn racing_lease_release_targeted_interrupt_and_finish_preserve_each_waiter() {
    for seed in 0..32 {
        let (d, _) = setup();
        let ids: Vec<_> = (0..4).map(|_| d.create(start(None)).unwrap()).collect();
        for id in &ids {
            assert_eq!(d.next(0).unwrap().id, *id);
        }
        let lease = WaitCondition::BorrowReleased {
            object: id("object", 55),
            holder: ids[0].clone(),
        };
        for id in &ids[1..3] {
            d.wait(id, position(1), lease.clone()).unwrap();
        }
        d.wait(
            &ids[3],
            position(2),
            WaitCondition::Activity(ids[0].clone()),
        )
        .unwrap();
        assert!(
            d.signal(&WaitCondition::BorrowReleased {
                object: id("object", 56),
                holder: ids[0].clone()
            })
            .is_empty()
        );
        let gate = Barrier::new(3);
        thread::scope(|scope| {
            let release = scope.spawn(|| {
                gate.wait();
                interleave(seed, 0);
                d.signal(&lease)
            });
            let interrupt = scope.spawn(|| {
                gate.wait();
                interleave(seed, 1);
                d.interrupt_wait(&ids[1], &lease)
            });
            let end = scope.spawn(|| {
                gate.wait();
                interleave(seed, 2);
                d.finish(&ids[0], EndState::Completed(None)).unwrap();
            });
            let released = release.join().unwrap();
            assert!(released.contains(&ids[2]));
            assert!(!released.contains(&ids[3]));
            assert_ne!(released.contains(&ids[1]), interrupt.join().unwrap());
            end.join().unwrap();
        });
        let mut ready = d.ready_queue();
        ready.sort();
        let mut expected = ids[1..].to_vec();
        expected.sort();
        assert_eq!(ready, expected);
        assert!(d.graph().dependencies.is_empty());
    }
}

#[test]
fn prolonged_parallel_dispatch_preserves_fifo_within_priority_and_cpu() {
    const LANES: usize = 8;
    const ROUNDS: usize = 3072;
    let (d, host) = setup();
    host.measurements_off.store(true, SeqCst);
    let gate = Barrier::new(LANES);
    let rows: Vec<_> = (0..LANES)
        .map(|lane| {
            (0..3)
                .map(|_| {
                    let id = d.create(start(None)).unwrap();
                    d.hint(ScheduleHint {
                        activity: id.clone(),
                        priority: 7,
                        cpu: Some(lane as CpuId),
                    })
                    .unwrap();
                    id
                })
                .collect::<Vec<_>>()
        })
        .collect();
    thread::scope(|scope| {
        for (lane, ids) in rows.iter().enumerate() {
            let (d, gate) = (&d, &gate);
            scope.spawn(move || {
                gate.wait();
                for round in 0..ROUNDS {
                    if round % 17 == 0 {
                        interleave(round, lane);
                    }
                    let a = d.next(lane as CpuId).unwrap();
                    assert_eq!(a.id, ids[round % ids.len()]);
                    // This carrier owns one claim. Each peer can have at most
                    // one claim missing from the fixed population as we sample.
                    if round % 17 == 0 {
                        assert!((LANES * 2..LANES * 3).contains(&d.ready_count()));
                    }
                    assert_eq!(
                        d.get(&a.id).unwrap().state,
                        State::Running { cpu: lane as CpuId }
                    );
                    d.yield_ready(&a.id, position(round as u64)).unwrap();
                }
            });
        }
    });
    assert_eq!(d.ready_queue().len(), LANES * 3);
    assert_eq!(d.ready_count(), LANES * 3);
}

#[test]
fn concurrent_deadlines_publish_the_current_minimum_after_each_round() {
    use iface_platform::{InterruptHandler, TimerMode};
    #[derive(Default)]
    struct Alarm(AtomicU64);
    impl Interrupts for Alarm {
        fn register(&self, _: u8, _: InterruptHandler) -> Result<(), PlatformError> {
            unreachable!()
        }
        fn arm(&self, _: CpuId, _: u64, _: TimerMode) -> Result<(), PlatformError> {
            unreachable!()
        }
        fn disarm(&self, _: CpuId) -> Result<(), PlatformError> {
            unreachable!()
        }
        fn wake_at(&self, cpu: CpuId, at: u64) -> Result<(), PlatformError> {
            assert_eq!(cpu, 2);
            self.0.store(at, SeqCst);
            Ok(())
        }
    }
    let (d, _) = setup_clock(0);
    let alarm = Arc::new(Alarm::default());
    let d = Arc::try_unwrap(d)
        .ok()
        .unwrap()
        .with_alarm_guard(HostLock(Mutex::new(())))
        .with_deadline_cpus(alarm.clone(), 2..=2);
    for seed in 0..24 {
        for enable in [true, false] {
            thread::scope(|scope| {
                for lane in 0..8 {
                    let d = &d;
                    scope.spawn(move || {
                        interleave(seed, lane);
                        let on = WaitCondition::Activity(id("activity", lane as u128));
                        d.set_wait_deadline(&on, enable.then_some(100 + lane as u64))
                            .unwrap();
                    });
                }
            });
            assert_eq!(alarm.0.load(SeqCst), if enable { 100 } else { u64::MAX });
        }
    }
}
