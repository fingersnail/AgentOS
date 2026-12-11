use super::d52_flow::{finish_capture, sample};
use agent_assembly::Registry;
use agent_base::{carriers, machine::print, smp, sync::ThreadLock, timing};
use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_activity::{Activities, EndState, State, WaitCondition};
use iface_event::{Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::Value;
use iface_measure::Measurements;
use iface_object::{ObjectId, ObjectStore};
use iface_platform::{BootFiles, Carriers, Clock, Locked};

const JOBS: usize = 12;

fn token(index: usize) -> ObjectId {
    ObjectId {
        kind: "subscription".into(),
        random: index as u128 + 1,
    }
}

struct Job {
    index: usize,
    mode: String,
    stage: AtomicUsize,
    entered: AtomicBool,
    total: Arc<AtomicUsize>,
    clock: Arc<dyn Clock>,
    entries: Arc<Vec<(AtomicU64, AtomicUsize)>>,
    activities: Arc<dyn Activities>,
}

impl Harness for Job {
    fn step(&self, input: Input) -> Result<Step, String> {
        let entered_at = self.clock.now_ns();
        assert!(
            !self.entered.swap(true, Ordering::AcqRel),
            "one activity entered concurrently"
        );
        let key = token(self.index);
        let state = match self.stage.fetch_add(1, Ordering::AcqRel) {
            0 => {
                let on = match self.mode.as_str() {
                    "wake-subscription" => WaitCondition::Event { subscription: key },
                    "wake-child" => {
                        let mut start = self.activities.get(&input.caller.activity).unwrap().start;
                        start.parent = Some(input.caller.activity.clone());
                        let child = self.activities.create(start).unwrap();
                        WaitCondition::Activity(child)
                    }
                    _ => WaitCondition::InterfaceReply(key),
                };
                Continuation::Wait(on)
            }
            1 => {
                let (stamp, cpu) = &self.entries[self.index];
                cpu.store(smp::current() as usize, Ordering::Relaxed);
                stamp.store(entered_at, Ordering::Release);
                if self.mode == "wake-chain" && self.index + 1 < JOBS {
                    self.activities
                        .signal(&WaitCondition::InterfaceReply(token(self.index + 1)));
                }
                self.total.fetch_add(1, Ordering::Release);
                Continuation::Finished
            }
            _ => panic!("duplicate activity entry"),
        };
        self.entered.store(false, Ordering::Release);
        Ok(agent_services::system::step(state))
    }
}

fn scheduler(r: &Registry, mode: &str, busy: bool) {
    let acts = r.require::<Arc<dyn Activities>>();
    let previous = super::ready::manual_claims(acts.as_ref(), true);
    let clock = r.require::<Arc<dyn Clock>>();
    let events = r.require::<Arc<dyn Events>>();
    let host = r.require::<Arc<dyn HarnessHost>>();
    let measure = r.require::<Arc<dyn Measurements>>();
    let total = Arc::new(AtomicUsize::new(0));
    let entries = Arc::new(
        (0..JOBS)
            .map(|_| (AtomicU64::new(0), AtomicUsize::new(0)))
            .collect::<Vec<_>>(),
    );
    let mut ids = Vec::new();
    let mut children = Vec::new();
    let mut owners = Vec::new();
    for index in 0..JOBS {
        let job = Job {
            index,
            mode: mode.into(),
            stage: AtomicUsize::new(0),
            entered: AtomicBool::new(false),
            total: total.clone(),
            clock: clock.clone(),
            entries: entries.clone(),
            activities: acts.clone(),
        };
        let owner =
            agent_services::system::mount(r, &format!("d52-slot-{index}"), Arc::new(job)).unwrap();
        host.send(&owner, &owner, None, Value::U64(index as u64))
            .unwrap();
        let id = host.wake_one().unwrap().expect("initial activation");
        // Drive only setup. Once a job is parked the measured wake must run unaided.
        let deadline = clock.now_ns() + 1_000_000_000;
        let on = loop {
            if let State::Waiting(on) = acts.get(&id).unwrap().state {
                break on;
            }
            if let Some(claim) = acts.next(0) {
                assert_eq!(claim.id, id);
                acts.execute(&claim).unwrap();
            }
            assert!(clock.now_ns() < deadline, "initial activation never parked");
            carriers::yield_now();
        };
        if let WaitCondition::Activity(child) = on {
            acts.ready(&child).unwrap();
            assert_eq!(acts.next(0).unwrap().id, child);
            children.push(child);
        }
        if mode == "wake-subscription" {
            events
                .subscribe(Subscription {
                    id: token(index),
                    owner: owner.clone(),
                    delivery: Delivery::Inbox,
                    coalesce: false,
                    filter: Filter {
                        kind: Some("d52.wake".into()),
                        scope: ObjectScope::Source(owner.clone()),
                        attributes: vec![],
                        semantic: None,
                    },
                })
                .unwrap();
        }
        ids.push(id);
        owners.push(owner);
    }
    if mode.starts_with("wake-") {
        super::ready::manual_claims(acts.as_ref(), false);
    }
    let cpus = smp::count();
    let release = Arc::new(AtomicBool::new(false));
    if busy {
        let occupied = Arc::new(AtomicUsize::new(0));
        for cpu in 1..cpus {
            let occupied = occupied.clone();
            let release = release.clone();
            r.require::<Arc<dyn Carriers>>()
                .dispatch(
                    cpu,
                    Box::new(move || {
                        occupied.fetch_add(1, Ordering::Release);
                        while !release.load(Ordering::Acquire) {
                            carriers::yield_now();
                        }
                    }),
                )
                .unwrap();
        }
        while occupied.load(Ordering::Acquire) != cpus as usize - 1 {
            carriers::yield_now();
        }
    }
    measure.enable(true);
    for cpu in 0..cpus {
        measure.drain(cpu, 8192);
    }
    timing::start(32768);
    let begin = clock.now_ns();
    let order: Vec<_> = (0..JOBS).map(|i| i * 5 % JOBS).collect();
    for &i in &order {
        match mode {
            "wake-chain" if i == 0 => {
                acts.signal(&WaitCondition::InterfaceReply(token(0)));
            }
            "wake-chain" => (),
            "wake-child" => acts
                .finish(&children[i], EndState::Completed(None))
                .unwrap(),
            "wake-subscription" => {
                events
                    .publish(Event {
                        id: ObjectId {
                            kind: "event".into(),
                            random: (i + 1) as u128,
                        },
                        kind: "d52.wake".into(),
                        source: owners[i].clone(),
                        related: vec![],
                        time_ns: clock.now_ns(),
                        cause: None,
                        attributes: vec![],
                        content: Value::Unit,
                    })
                    .unwrap();
            }
            "dispatch" => {
                acts.signal(&WaitCondition::InterfaceReply(token(i)));
            }
            _ => unreachable!(),
        }
    }
    if mode == "dispatch" {
        // One eligibility lane makes FIFO observable even with multiple CPUs.
        // Concurrent claims of a running activity must fail until it yields.
        for &index in &order {
            if let Some(a) = acts.next_for_carrier(0) {
                if total.load(Ordering::Acquire) == 0 {
                    assert_eq!(a.id, ids[index]);
                }
                assert!(!acts.ready_queue().contains(&a.id));
                acts.execute(&a).unwrap();
            }
        }
    }
    let deadline = clock.now_ns() + 500_000_000;
    while total.load(Ordering::Acquire) < JOBS && clock.now_ns() < deadline {
        carriers::yield_now();
    }
    finish_capture();
    release.store(true, Ordering::Release);
    if mode.starts_with("wake-") {
        let end = clock.now_ns();
        if let Some(turns) = r
            .require::<Arc<dyn ObjectStore>>()
            .commit_probe()
            .and_then(|p| p.turns())
        {
            turns.span("finish", &ids[0], None, begin, end, 0);
        }
        print(format_args!("d52 wake-window {begin} {end}\n"));
    }
    measure.enable(false);
    let mut transitions = Vec::new();
    for cpu in 0..cpus {
        let batch = measure.drain(cpu, 8192);
        assert_eq!(batch.lost, 0);
        for row in batch.records {
            if let Some(index) = ids.iter().position(|id| Some(id) == row.activity.as_ref()) {
                if row.kind.starts_with("activity.wait.") || row.kind == "activity.state.running" {
                    transitions.push((row.time_ns, index, row.kind, row.cpu));
                }
            }
        }
    }
    transitions.sort_by_key(|r| r.0);
    let mut first = vec![None; JOBS];
    let mut claimed = Vec::new();
    for (ns, i, kind, _) in transitions {
        if kind.starts_with("activity.wait.") {
            first[i] = Some(ns);
        } else if let Some(ready) = first[i].take() {
            let (stamp, cpu) = &entries[i];
            let entered = stamp.load(Ordering::Acquire);
            if entered != 0 {
                let cpu = cpu.load(Ordering::Relaxed);
                sample("ready_to_harness_ns", entered.checked_sub(ready).unwrap());
                print(format_args!(
                    "d52 interval {ready} {entered} {cpu} {:x}\n",
                    ids[i].random
                ));
            }
            claimed.push(i);
        }
    }
    let n = total.load(Ordering::Acquire);
    sample("resumed", n as u64);
    if mode == "dispatch" {
        assert_eq!(n, JOBS, "lost a ready activity");
        assert_eq!(claimed, order, "ready/claim FIFO");
        let contender = acts.create(acts.get(&ids[0]).unwrap().start).unwrap();
        acts.ready(&contender).unwrap();
        let claims = Arc::new(AtomicUsize::new(0));
        let winner = claims.clone();
        let acts = acts.clone();
        let tried = AtomicUsize::new(0);
        super::parallel(r, move |cpu| {
            let claim = acts.next(cpu as u32);
            if let Some(activity) = &claim {
                assert_eq!(activity.id, contender);
                assert_eq!(winner.fetch_add(1, Ordering::AcqRel), 0, "duplicate claim");
            }
            super::rendezvous(&tried, super::LANES);
            if let Some(activity) = claim {
                acts.finish(&activity.id, EndState::Completed(None))
                    .unwrap();
            }
        });
        assert_eq!(claims.load(Ordering::Acquire), 1);
    } else if n != JOBS {
        print(format_args!(
            "d52 missing autonomous carrier entry ({n}/{JOBS} resumed)\n"
        ));
    } else if claimed.len() != n {
        print(format_args!(
            "d52 missing ready-to-entry timestamps ({}/{n})\n",
            claimed.len()
        ));
    }
    super::ready::manual_claims(acts.as_ref(), previous);
}

fn stack(r: &Registry) {
    let last = Arc::new(ThreadLock::new(None));
    let record = r.require::<Arc<dyn Carriers>>();
    timing::start(8192);
    for pass in 0..2 {
        let last = last.clone();
        record
            .dispatch(
                0,
                Box::new(move || {
                    let state = d52_registers::sample(pass == 0);
                    assert_eq!(smp::current(), 0);
                    let top = (state.sp + 4095) & !4095;
                    if pass == 0 {
                        last.with(|slot| *slot = Some(state));
                    } else {
                        let first = last.with(|s| s.unwrap());
                        assert_eq!(
                            top,
                            (first.sp + 4095) & !4095,
                            "carrier stack was not reused"
                        );
                        assert_eq!(
                            (state.x87, state.mxcsr, state.xmm15),
                            (first.x87, first.mxcsr, first.xmm15),
                            "new carrier inherited FP/SSE state"
                        );
                        assert_eq!((first.x87, first.mxcsr), (0x37f, 0x1f80));
                        // Host inspects the mapped stack and the immediately adjacent guard while live.
                        let size = if cfg!(debug_assertions) {
                            128 * 1024
                        } else {
                            64 * 1024
                        };
                        print(format_args!("d52 stack {top:x} {size}\n"));
                    }
                }),
            )
            .unwrap();
        carriers::run_until_idle();
    }
    finish_capture();
    super::host_gate(r);
}

pub fn run(r: &Registry) {
    let spec = r.require::<Arc<dyn BootFiles>>().get("test-d52").unwrap();
    let mut words = core::str::from_utf8(spec).unwrap().split_whitespace();
    let mode = words.next().unwrap();
    if mode == "stack" {
        stack(r);
    } else {
        scheduler(r, mode, words.any(|word| word == "busy"));
    }
    print(format_args!("test-d52-scheduler: ok\n"));
}
