//! Pin the activity and its recipient to CPU 1. CPU 0 never claims a timed step.
use agent_assembly::Registry;
use agent_base::{apic::LocalCpu, carriers, machine, smp};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_activity::{Activities, EndState, ResumeState, ScheduleHint, Start, WaitCondition};
use iface_environment::{Builtins, Environments};
use iface_kernel::{Call, CallContext, CallOutcome, Value};
use iface_measure::Measurements;
use iface_object::{ObjectId, ObjectVersion};
use iface_platform::{BootConfig, BootFiles, Carriers, Clock, PlatformError};

const TARGET: u32 = 1;
static RECIPIENT: carriers::Event = carriers::Event::new();

struct Session {
    activities: Arc<dyn Activities>,
    id: ObjectId,
    condition: WaitCondition,
    pending: AtomicBool,
    stop: AtomicBool,
    armed: AtomicBool,
    parked_done: AtomicBool,
    background_done: AtomicBool,
    completed: AtomicU64,
    returned: carriers::Event,
    claim_steal: [AtomicU64; 2],
}

fn endpoint_steal() -> [u64; 2] {
    [0, TARGET].map(|cpu| carriers::target_steal_ns(cpu).unwrap_or(u64::MAX))
}

fn wait_for(phase: &str, mut ready: impl FnMut() -> bool) {
    let deadline = LocalCpu.now_ns() + 5_000_000_000;
    loop {
        for _ in 0..1024 {
            if ready() {
                return;
            }
            core::hint::spin_loop();
        }
        assert!(
            LocalCpu.now_ns() < deadline,
            "dispatch {phase} timed out: target {:?}",
            carriers::target_state(TARGET)
        );
    }
}

fn resume() -> ResumeState {
    ResumeState::System {
        step: 0,
        saved: Vec::new(),
    }
}

impl Session {
    fn claim(&self, submitted: Option<u64>, new: bool) {
        assert_eq!(smp::current(), TARGET);
        let task = if new {
            self.activities.claim_submitted_carrier(TARGET, submitted)
        } else {
            self.activities.next(TARGET)
        }
        .expect("addressed recipient found no activity");
        for (saved, ns) in self.claim_steal.iter().zip(endpoint_steal()) {
            saved.store(ns, Ordering::Relaxed);
        }
        assert_eq!(task.id, self.id);
        self.activities
            .wait(&self.id, resume(), self.condition.clone())
            .unwrap();
        self.completed.fetch_add(1, Ordering::Release);
    }

    fn parked(self: Arc<Self>) {
        let mut seen = RECIPIENT.generation();
        self.armed.store(true, Ordering::Release);
        loop {
            let generation = RECIPIENT.generation();
            if self.stop.load(Ordering::Acquire) {
                self.parked_done.store(true, Ordering::Release);
                return;
            }
            if self.pending.load(Ordering::Acquire) && RECIPIENT.generation() != seen {
                self.claim(None, false);
                seen += 1;
            } else {
                assert!(RECIPIENT.wait(generation));
            }
        }
    }
}

// Use linux.import and linux.run so the background traverses the regular ELF
// loader, Linux executor, user page tables and interrupt return path.
fn background(
    r: &Registry,
    s: Arc<Session>,
    ctx: CallContext,
    env: ObjectId,
    automatic: bool,
) -> ObjectId {
    let builtins = r.require::<Arc<dyn Builtins>>();
    let object = |name: &str, arguments: Vec<Value>| {
        let CallOutcome::Returned(values) = builtins
            .invoke(
                &ctx,
                Call {
                    name: name.into(),
                    arguments,
                },
            )
            .unwrap()
        else {
            panic!("unexpected pending {name}")
        };
        let [Value::Object(id)] = values.as_slice() else {
            panic!("missing result for {name}")
        };
        id.clone()
    };
    let elf = r
        .require::<Arc<dyn BootFiles>>()
        .get("program")
        .expect("busy ELF");
    let program = object("linux.import", vec![Value::Bytes(elf.to_vec())]);
    if automatic {
        // The scheduler selects the owner of each step at its Ready transition,
        // including the initial one created by linux.run.
        s.activities.set_manual_claims(false);
    }
    let id = object(
        "linux.run",
        vec![
            Value::Object(env),
            Value::Text(alloc::format!("{program}")),
            Value::Text("[\"/busy\"]".into()),
            Value::Text("[]".into()),
            Value::Bool(false),
        ],
    );
    if automatic {
        s.activities
            .hint(ScheduleHint {
                activity: id.clone(),
                priority: 0,
                cpu: Some(TARGET),
            })
            .unwrap();
        s.activities.delegate_to_executor(&id);
        return id;
    }
    let child = id.clone();
    LocalCpu
        .dispatch(
            TARGET,
            Box::new(move || {
                while !s.stop.load(Ordering::Acquire) {
                    // The background carrier owns only the competing Linux process. Its
                    // normal slice returns on preemption. The addressed recipient owns
                    // the probe activity, including the case where its IPI arrives late.
                    if s.pending.load(Ordering::Acquire) {
                        carriers::yield_now();
                        continue;
                    }
                    if let Some(work) = s.activities.next(TARGET) {
                        assert_eq!(work.id, child);
                        s.activities.execute(&work).unwrap();
                    }
                    carriers::yield_to_ready();
                }
                s.background_done.store(true, Ordering::Release);
            }),
        )
        .unwrap();
    id
}

#[derive(Default)]
struct Stamps {
    ready: Option<u64>,
    running: Option<(u64, u64)>,
}

impl Stamps {
    fn drain(&mut self, measure: &dyn Measurements, id: &ObjectId) {
        for cpu in [0, TARGET] {
            loop {
                let batch = measure.drain(cpu, 256);
                assert_eq!(batch.lost, 0, "activity measurement overflow");
                if batch.records.is_empty() {
                    break;
                }
                for r in batch.records {
                    if r.activity.as_ref() != Some(id) {
                        continue;
                    }
                    match r.kind {
                        "activity.wait.event" => {
                            assert_eq!(r.cpu, 0);
                            assert!(self.ready.replace(r.time_ns).is_none());
                        }
                        "activity.state.running" => {
                            assert_eq!(r.cpu, TARGET);
                            assert!(self.running.replace((r.time_ns, r.value)).is_none());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn finish(mut self, measure: &dyn Measurements, id: &ObjectId) -> (u64, u64) {
        let deadline = LocalCpu.now_ns() + 5_000_000_000;
        loop {
            self.drain(measure, id);
            // Notifications have a single publisher outside the activity lock. The
            // recipient can release its carrier before that publisher drains its batch.
            if let (Some(ready), Some((ran, elapsed))) = (self.ready, self.running) {
                assert_eq!(ran.checked_sub(ready), Some(elapsed));
                return (ready, ran);
            }
            assert!(
                LocalCpu.now_ns() < deadline,
                "timed out awaiting committed activity measurements: ready={:?}, running={:?}",
                self.ready,
                self.running
            );
            carriers::yield_now();
        }
    }
}

pub(super) fn run(r: &Registry) {
    assert_eq!(smp::current(), 0);
    assert!(smp::count() >= 2);
    let config = r.require::<Arc<dyn BootConfig>>();
    let mode = config.get("DISPATCH_TARGET").unwrap_or("busy");
    let busy = match mode {
        "busy" => true,
        "halted" => false,
        _ => panic!("DISPATCH_TARGET"),
    };
    let background_mode = config.get("DISPATCH_BACKGROUND").unwrap_or("manual");
    let automatic = match background_mode {
        "manual" => false,
        "auto" if busy => true,
        _ => panic!("DISPATCH_BACKGROUND"),
    };
    let route = config.get("DISPATCH_RECIPIENT").unwrap_or("new");
    let new = match route {
        "new" => true,
        "parked" => false,
        _ => panic!("DISPATCH_RECIPIENT"),
    };
    let samples: u64 = config
        .get("DISPATCH_SAMPLES")
        .unwrap_or("1024")
        .parse()
        .unwrap();
    assert!((1..=16384).contains(&samples));
    let acts = r.require::<Arc<dyn Activities>>();
    // Keep the synthetic parent and recipient unbound. The recipient always
    // claims the timed step, even with an automatically dispatched competitor.
    let previous = acts.set_manual_claims(true);
    let measure = r.require::<Arc<dyn Measurements>>();
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let object = |kind: &str| ObjectId {
        kind: kind.into(),
        random: 1,
    };
    let owner = object("agent");
    let start = Start {
        agent: owner.clone(),
        program: ObjectVersion {
            id: object("program"),
            version: 1,
        },
        environment: env.clone(),
        input: None,
        cause: None,
        parent: None,
        resume: resume(),
    };
    let parent = acts.create(start.clone()).unwrap();
    assert_eq!(acts.next(0).unwrap().id, parent);
    let id = acts.create(start).unwrap();
    assert_eq!(acts.next(0).unwrap().id, id);
    let condition = WaitCondition::Event {
        subscription: object("dispatch-event"),
    };
    acts.wait(&id, resume(), condition.clone()).unwrap();
    acts.hint(ScheduleHint {
        activity: id.clone(),
        priority: 1,
        cpu: Some(TARGET),
    })
    .unwrap();
    let session = Arc::new(Session {
        activities: acts.clone(),
        id,
        condition,
        pending: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        armed: AtomicBool::new(false),
        parked_done: AtomicBool::new(false),
        background_done: AtomicBool::new(false),
        completed: AtomicU64::new(0),
        returned: carriers::Event::new(),
        claim_steal: [const { AtomicU64::new(u64::MAX) }; 2],
    });
    if !new {
        let s = session.clone();
        LocalCpu
            .dispatch(TARGET, Box::new(move || s.parked()))
            .unwrap();
        // With no competing Linux activity yet, HLT proves the recipient parked.
        wait_for("recipient park", || {
            session.armed.load(Ordering::Acquire) && carriers::target_state(TARGET).1
        });
    }
    let linux = busy.then(|| {
        background(
            r,
            session.clone(),
            CallContext {
                agent: owner,
                activity: parent.clone(),
            },
            env,
            automatic,
        )
    });
    measure.enable(true);
    let mut rows = Vec::with_capacity(samples as usize);
    for i in 1..=samples {
        wait_for("target state", || {
            let matches = |(user, halted)| if busy { user } else { halted };
            if matches(carriers::target_state(TARGET)) {
                session.pending.store(true, Ordering::Release);
                // A slice can return between the first observation and arming the
                // gate. In that case let it re-enter before raising the event.
                if matches(carriers::target_state(TARGET)) {
                    return true;
                }
                session.pending.store(false, Ordering::Release);
            }
            false
        });
        let before = endpoint_steal();
        let sent = LocalCpu.now_ns();
        assert_eq!(acts.signal(&session.condition), [session.id.clone()]);
        let mut refusals = 0u32;
        let mut stamps = Stamps::default();
        if new {
            let submitted = acts.carrier_timestamp();
            loop {
                let observed = session.returned.generation();
                let s = session.clone();
                match LocalCpu.dispatch(
                    TARGET,
                    Box::new(move || {
                        s.claim(submitted, true);
                        s.returned.signal();
                    }),
                ) {
                    Ok(()) => break,
                    Err(PlatformError::Busy) => {
                        refusals += 1;
                        // A claim can finish before its stack is retired on TARGET.
                        // A refused submission sends no IPI. Let the busy Linux
                        // step leave user mode so earlier carriers can return.
                        agent_base::wake::preempt(TARGET);
                        // If its notification already arrived, or unrelated carriers
                        // hold the slots, park until the timer like the activity dispatcher.
                        assert!(
                            LocalCpu.now_ns() - sent < 5_000_000_000,
                            "carrier capacity unavailable at sample {i}, Busy={refusals}, returns={observed}"
                        );
                        stamps.drain(measure.as_ref(), &session.id);
                        assert!(session.returned.wait_for_ms(observed, 1));
                    }
                    Err(err) => panic!("directed dispatch failed at sample {i}: {err:?}"),
                }
            }
        } else {
            RECIPIENT.signal();
        }
        wait_for("recipient claim", || {
            session.completed.load(Ordering::Acquire) == i
        });
        let (ready, ran) = stamps.finish(measure.as_ref(), &session.id);
        assert!(sent <= ready && ready <= ran);
        let stolen = core::array::from_fn::<_, 2, _>(|cpu| {
            let after = session.claim_steal[cpu].load(Ordering::Relaxed);
            if after == u64::MAX || before[cpu] == u64::MAX {
                u64::MAX
            } else {
                after
                    .checked_sub(before[cpu])
                    .expect("steal clock regressed")
            }
        });
        rows.push((sent, ready, ran, stolen, refusals));
        session.pending.store(false, Ordering::Release);
    }
    measure.enable(false);
    session.stop.store(true, Ordering::Release);
    if !new {
        RECIPIENT.signal();
    }
    // Only the two probe workers belong to this trial. System services may
    // stay parked for the lifetime of the kernel.
    wait_for("workers to stop", || {
        (new || session.parked_done.load(Ordering::Acquire))
            && (!busy || automatic || session.background_done.load(Ordering::Acquire))
    });
    if let Some(linux) = linux {
        acts.cancel(&linux).unwrap();
    }
    acts.cancel(&session.id).unwrap();
    acts.finish(&parent, EndState::Completed(None)).unwrap();
    acts.set_manual_claims(previous);
    machine::print(format_args!("dispatch-background {background_mode}\n"));
    let busy: u64 = rows.iter().map(|row| u64::from(row.4)).sum();
    machine::print(format_args!("dispatch-capacity {mode} {route} {busy}\n"));
    for (i, (sent, ready, ran, [sender_steal, target_steal], refusals)) in
        rows.into_iter().enumerate()
    {
        if refusals != 0 {
            machine::print(format_args!(
                "dispatch-busy {mode} {route} {i} {refusals}\n"
            ));
        }
        machine::print(format_args!(
            "dispatch-sample {mode} {route} {i} {sent} {ready} {ran} {sender_steal} {target_steal}\n"
        ));
    }
    machine::print(format_args!("bench-activity-dispatch: ok\n"));
}
