use super::{Registry, Samples, object, steps::Action};
use alloc::{boxed::Box, collections::BTreeSet, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use iface_activity::{Activities, EndState, ReleaseWhen, ResumeState, Start, State};
use iface_context::{Contexts, SegmentKind};
use iface_environment::{
    Builtins, Environments, Implementor, Interface, Parameter, Signature, Target, ValueType,
    WordBuiltin,
};
use iface_event::direct::{
    DIRECT_REASONS, DirectAgentCalls, DirectFallback, PreparedCall, SynchronousEntry,
};
use iface_event::{Cause, Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{HarnessHost, Input};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::{ObjectId, ObjectVersion, Objects};
use iface_platform::{Carriers, Clock, Locked};
use iface_program::{Entry, Program, Programs};
use iface_stream::{Edit, Exit, ProgramStreams};
use iface_system_agent::{SharedState, SystemServices};

const BEGIN: &str = "m8.call.begin";
const END: &str = "m8.call.end";
const SOURCE: &str = ".entry e\n.exit done\n.interface begin () -> (u64)\n.interface ask (u64) -> (u64)\n.interface end (u64) -> ()\ne:\ncall begin () -> (r8)\ncall ask (r8) -> (r9)\ncall end (r9) -> ()\nexit done";

// Only the selected stream contributes to a sample. Setup serializes arming and
// disarming around one complete call, including both cross-carrier handoffs.
#[derive(Default)]
struct CallEndpoints {
    armed: AtomicBool,
    caller_hi: AtomicU64,
    caller_lo: AtomicU64,
    dispatch: AtomicU64,
    ready: AtomicU64,
    writeback: AtomicU64,
}

impl CallEndpoints {
    fn arm(&self, id: &ObjectId) {
        self.caller_hi.store((id.random >> 64) as u64, Relaxed);
        self.caller_lo.store(id.random as u64, Relaxed);
        self.dispatch.store(0, Relaxed);
        self.ready.store(0, Relaxed);
        self.writeback.store(0, Relaxed);
        self.armed.store(true, Release);
    }

    fn matches(&self, id: &ObjectId) -> bool {
        self.armed.load(Acquire)
            && id.random as u64 == self.caller_lo.load(Relaxed)
            && (id.random >> 64) as u64 == self.caller_hi.load(Relaxed)
    }
}

impl iface_activity::AgentCallObserver for CallEndpoints {
    fn dispatched(&self, id: &ObjectId, at: u64) {
        if self.matches(id) {
            assert_eq!(
                self.dispatch.swap(at, Release),
                0,
                "duplicate Agent dispatch"
            );
        }
    }

    fn written_back(&self, id: &ObjectId, at: u64) {
        if self.matches(id) {
            assert_ne!(
                self.dispatch.load(Acquire),
                0,
                "writeback without Agent dispatch"
            );
            assert_eq!(
                self.writeback.swap(at, Release),
                0,
                "duplicate Agent writeback"
            );
        }
    }
}

pub fn install_call_observer(r: &mut Registry) {
    let cfg = r.require::<Arc<dyn iface_platform::BootConfig>>();
    if cfg.get("probe.samples.setup").or_else(|| cfg.get("M8_SETUP")) == Some("agents=10000 fanout=64") {
        let ends = Arc::new(CallEndpoints::default());
        r.provide(ends.clone() as Arc<dyn iface_activity::AgentCallObserver>);
        r.provide(ends);
    }
}

struct Probes {
    cpu: fn() -> u32,
    clock: Arc<dyn Clock>,
    token: AtomicU64,
    start: AtomicU64,
    end_at: AtomicU64,
    admitted: AtomicU64,
    receiver_claim: AtomicU64,
    result: AtomicU64,
    begin_cpu: AtomicU32,
    end_cpu: AtomicU32,
}

impl Probes {
    fn begin(&self) -> u64 {
        let token = self.token.load(Relaxed);
        self.begin_cpu.store((self.cpu)(), Relaxed);
        self.start.store(self.clock.now_ns(), Relaxed);
        token
    }
    fn end(&self, result: u64) {
        let end = self.clock.now_ns();
        self.end_cpu.store((self.cpu)(), Relaxed);
        self.result.store(result, Relaxed);
        self.end_at.store(end, Release);
    }
}

impl KernelInterface for Probes {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        match (call.name.as_str(), call.arguments.as_slice()) {
            (BEGIN, []) => Ok(CallOutcome::Returned(vec![Value::U64(self.begin())])),
            (END, [Value::U64(result)]) => {
                self.end(*result);
                Ok(CallOutcome::Returned(vec![]))
            }
            _ => Err(CallError::InvalidArguments),
        }
    }
}

impl WordBuiltin for Probes {
    fn invoke_words(
        &self,
        _: &ObjectId,
        _: &ObjectId,
        args: &[u64],
        out: &mut [u64],
    ) -> Result<(), CallError> {
        match (args, out) {
            ([], [result]) => *result = self.begin(),
            ([result], []) => self.end(*result),
            _ => return Err(CallError::InvalidArguments),
        }
        Ok(())
    }
}

fn attribute<'a>(event: &'a Event, key: &str) -> &'a Value {
    &event
        .attributes
        .iter()
        .find(|attr| attr.name == key)
        .expect("call attribute")
        .value
}

fn answer(n: u64) -> u64 {
    n + 1
}

struct Answer;
impl KernelInterface for Answer {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let [Value::U64(n)] = call.arguments.as_slice() else {
            return Err(CallError::InvalidArguments);
        };
        Ok(CallOutcome::Returned(vec![Value::U64(answer(*n))]))
    }
}
impl WordBuiltin for Answer {
    fn invoke_words(
        &self,
        _: &ObjectId,
        _: &ObjectId,
        args: &[u64],
        out: &mut [u64],
    ) -> Result<(), CallError> {
        let ([n], [result]) = (args, out) else {
            return Err(CallError::InvalidArguments);
        };
        *result = answer(*n);
        Ok(())
    }
}

struct MeasuredEntry {
    entry: iface_system_agent::direct::WordEntry,
    receipt: Arc<SharedState<Option<Receipt>>>,
    clock: Arc<dyn Clock>,
    cpu: fn() -> u32,
}
impl SynchronousEntry for MeasuredEntry {
    fn prepare(
        &self,
        callee: &CallContext,
        environment: &ObjectId,
        event: &Arc<Event>,
    ) -> Result<PreparedCall, DirectFallback> {
        let leaf = self.entry.prepare(callee, environment, event)?;
        assert_eq!(
            attribute(event, "recipient"),
            &Value::Object(callee.agent.clone())
        );
        let (clock, receipt, event, cpu) = (
            self.clock.clone(),
            self.receipt.clone(),
            event.clone(),
            self.cpu,
        );
        Ok(Box::new(move || {
            let entered = clock.now_ns();
            let result = leaf();
            let replied = clock.now_ns();
            receipt.with(|slot| {
                assert!(
                    slot.replace(Receipt {
                        entered,
                        reply_begin: replied,
                        replied,
                        event: (*event).clone(),
                        cpu: cpu()
                    })
                    .is_none()
                )
            });
            result
        }))
    }
}

struct Receipt {
    entered: u64,
    reply_begin: u64,
    replied: u64,
    event: Event,
    cpu: u32,
}

#[derive(Clone)]
struct Driver {
    probes: Arc<Probes>,
    host: Arc<dyn HarnessHost>,
    activities: Arc<dyn Activities>,
    cpu: fn() -> u32,
}

impl Driver {
    fn execute(&self, id: &ObjectId) -> u64 {
        let running = self
            .activities
            .next_shared((self.cpu)())
            .expect("ready activity");
        self.execute_claim(id, &running)
    }

    fn execute_claim(&self, id: &ObjectId, running: &iface_activity::Activity) -> u64 {
        let claimed = self.probes.clock.now_ns();
        assert_eq!(
            &running.id, id,
            "unexpected activity on the measured carrier"
        );
        self.activities
            .execute(running)
            .expect("execute measured activity");
        claimed
    }
    fn respond(&self) -> bool {
        let Some(callee) = self.host.wake_one().expect("receiver admission") else {
            return false;
        };
        self.probes
            .admitted
            .store(self.probes.clock.now_ns(), Relaxed);
        self.probes
            .receiver_claim
            .store(self.execute(&callee), Release);
        true
    }
}

#[repr(align(64))]
#[derive(Default)]
struct Signal(AtomicUsize);

struct Case<'a> {
    driver: Driver,
    direct: Arc<dyn DirectAgentCalls>,
    probes: Arc<Probes>,
    endpoints: Arc<CallEndpoints>,
    serial: &'a dyn iface_serial::SerialDevice,
    receipt: Arc<SharedState<Option<Receipt>>>,
    programs: &'a dyn Programs,
    bus: Arc<dyn Events>,
    carriers: &'a dyn Carriers,
    stream: ObjectVersion,
    env: ObjectId,
    caller: CallContext,
    receiver: ObjectId,
}

impl Case<'_> {
    fn resume_caller(&self, id: &ObjectId) -> u64 {
        // Only the caller's Ready transition authorizes this carrier to claim.
        // Polling the queue sooner could take the receiver's manual activity.
        while self.endpoints.ready.load(Acquire) == 0 {
            core::hint::spin_loop();
        }
        let cpu = (self.driver.cpu)();
        loop {
            // The Ready observer runs under the row lock, before queue insertion.
            if let Some(running) = self.driver.activities.next_shared(cpu) {
                return self.driver.execute_claim(id, &running);
            }
            core::hint::spin_loop();
        }
    }

    fn phase(&self, index: usize, other_cpu: u32, observers: &[ObjectId], rows: &mut [[u64; 8]]) {
        let here = (self.driver.cpu)();
        let cross = index % 2 == 1;
        self.direct
            .place(&self.receiver, Some(if cross { other_cpu } else { here }))
            .unwrap();
        let before = self.direct.counts();
        let mut direct_intervals = Vec::new();
        let done = Arc::new(Signal::default());
        if cross {
            let ends = self.endpoints.clone();
            assert!(self.driver.activities.set_ready_observer(Some(Arc::new(
                move |activity, at, _| {
                    if ends.matches(&activity.id) {
                        assert_eq!(ends.ready.swap(at, Release), 0, "duplicate caller Ready");
                    }
                },
            ))));
            let (done, driver, bus) = (done.clone(), self.driver.clone(), self.bus.clone());
            let lane = iface_event::wake_partition(&self.receiver);
            let count = rows.len();
            self.carriers
                .dispatch(
                    other_cpu,
                    Box::new(move || {
                        let wakes = bus.partitioned_wakes().expect("receiver inbox index");
                        for n in 1..=count {
                            // The published head is a hint. Only a successful wake_one
                            // claims the real delivery, even if the sender is still running.
                            while wakes.first_sequence(lane).is_none() || !driver.respond() {
                                core::hint::spin_loop();
                            }
                            done.0.store(n, Release);
                        }
                    }),
                )
                .expect("pin the receiver carrier");
        }
        let expected_cpu = if cross { other_cpu } else { here };
        let mut intervals = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter_mut().enumerate() {
            let token = self.probes.token.fetch_add(1, Relaxed) + 1;
            self.probes.end_at.store(0, Relaxed);
            let id = self
                .programs
                .run(&self.caller, &self.stream, &self.env, None)
                .unwrap();
            self.endpoints.arm(&id);
            self.driver.execute(&id);
            let parked = self.probes.clock.now_ns();
            let returned_inline = self.probes.end_at.load(Acquire) != 0;
            let caller_claim = if returned_inline {
                assert!(!cross, "pinned receiver ran on caller");
                None
            } else if cross {
                Some(self.resume_caller(&id))
            } else {
                assert!(self.driver.respond(), "receiver wake");
                Some(self.driver.execute(&id))
            };
            self.endpoints.armed.store(false, Release);
            let dispatch = self.endpoints.dispatch.load(Acquire);
            let writeback = self.endpoints.writeback.load(Acquire);
            assert_ne!(dispatch, 0, "missing Agent dispatch");
            if cross {
                // The receiver can still be recording this call or exiting its
                // executor. Join after writeback, before consuming the shared receipt.
                while done.0.load(Acquire) != i + 1 {
                    core::hint::spin_loop();
                }
            }
            let receipt = self
                .receipt
                .with(Option::take)
                .expect("Agent received the call");
            let event = receipt.event;
            let valid = event.source == self.caller.agent
                && event.related == [self.receiver.clone()]
                && event.cause == Some(Cause::Activity(id.clone()))
                && attribute(&event, "argument.0") == &Value::U64(token)
                && self.probes.result.load(Relaxed) == token + 1;
            if let Some(caller_claim) = caller_claim {
                // Across carriers, the receiver can enter and reply before the caller
                // registers its wait. Its Ready transition then follows the stream's
                // early-reply recheck. Measure both paths from their actual endpoints.
                let resume_from = if cross {
                    let ready = self.endpoints.ready.load(Acquire);
                    assert!(ready >= receipt.reply_begin);
                    ready
                } else {
                    receipt.replied
                };
                let admitted = self.probes.admitted.load(Relaxed);
                let receiver_claim = self.probes.receiver_claim.load(Acquire);
                let spans = [
                    (self.probes.start.load(Relaxed), dispatch),
                    (dispatch, event.time_ns),
                    (event.time_ns, parked),
                    (if cross { event.time_ns } else { parked }, admitted),
                    (admitted, receiver_claim),
                    (receiver_claim, receipt.entered),
                    (receipt.entered, receipt.reply_begin),
                    (receipt.reply_begin, receipt.replied),
                    (resume_from, caller_claim),
                    (caller_claim, writeback),
                    (writeback, self.probes.end_at.load(Acquire)),
                ];
                let durations = spans.map(|(start, end)| {
                    end.checked_sub(start)
                        .expect("Agent call span out of order")
                });
                intervals.push(durations);
            } else {
                let points = [
                    dispatch,
                    event.time_ns,
                    receipt.entered,
                    receipt.replied,
                    writeback,
                ];
                direct_intervals.push(core::array::from_fn::<_, 4, _>(|n| {
                    points[n + 1]
                        .checked_sub(points[n])
                        .expect("out-of-order direct call")
                }));
            }
            row[index] = writeback - dispatch;
            row[6] += u64::from(!valid);
            row[7] += u64::from(
                self.probes.begin_cpu.load(Relaxed) != here
                    || self.probes.end_cpu.load(Relaxed) != here
                    || receipt.cpu != expected_cpu,
            );
            if !observers.is_empty() {
                let count = observers.iter().filter(|owner| {
                    let messages = self.bus.drain(owner, Delivery::Inbox, 2);
                    matches!(&messages[..], [message] if message.id == event.id && message.content == event.content)
                }).count() as u64;
                row[5] = if index == 2 { count } else { row[5].min(count) };
            }
            assert!(matches!(
                self.driver.activities.get_shared(&id).unwrap().state,
                State::Ended(EndState::Completed(_))
            ));
            self.driver
                .activities
                .release(&id, ReleaseWhen::Now)
                .unwrap();
        }
        if cross {
            self.driver.activities.set_ready_observer(None);
        }
        // Quantiles are exported outside all measured intervals, including
        // every sample in this boot. Cross-carrier spans can overlap: both
        // publication spans begin at the request event's creation timestamp.
        let names = [
            "native_before_dispatch",
            "request_setup",
            if cross {
                "request_to_caller_return"
            } else {
                "publish_and_park"
            },
            if cross {
                "request_to_admission"
            } else {
                "handoff_and_admission"
            },
            "receiver_claim",
            "receiver_entry",
            "receiver_read_arguments",
            if cross {
                "reply_call"
            } else {
                "reply_and_signal"
            },
            if cross {
                "ready_to_caller_claim"
            } else {
                "return_handoff_and_claim"
            },
            "resume_and_writeback",
            "native_after_writeback",
        ];
        let after = self.direct.counts();
        let hits = after.0 - before.0;
        assert_eq!(hits, direct_intervals.len() as u64);
        self.serial
            .write(alloc::format!("m8-direct {index} hit {hits}\n").as_bytes())
            .unwrap();
        for (i, reason) in DIRECT_REASONS.iter().enumerate() {
            self.serial
                .write(
                    alloc::format!(
                        "m8-direct {index} {reason:?} {}\n",
                        after.1[i] - before.1[i]
                    )
                    .as_bytes(),
                )
                .unwrap();
        }
        assert_eq!(
            intervals.len() as u64,
            after
                .1
                .iter()
                .zip(before.1)
                .map(|(a, b)| a - b)
                .sum::<u64>()
        );
        Self::parts(
            self.serial,
            index,
            "m8-direct-part",
            &direct_intervals,
            [
                "request_setup",
                "admission_and_binding",
                "callee_entry_return",
                "complete_and_writeback",
            ],
        );
        Self::parts(self.serial, index, "m8-call-part", &intervals, names);
    }

    fn parts<const N: usize>(
        serial: &dyn iface_serial::SerialDevice,
        index: usize,
        prefix: &str,
        intervals: &[[u64; N]],
        names: [&str; N],
    ) {
        if intervals.is_empty() {
            return;
        }
        for (field, name) in names.iter().enumerate() {
            let mut values: Vec<_> = intervals.iter().map(|sample| sample[field]).collect();
            values.sort_unstable();
            let n = values.len();
            let rank = |q: usize| values[(n * q).div_ceil(100) - 1];
            serial
                .write(
                    alloc::format!("{prefix} {index} {name} {n} {} {}\n", rank(50), rank(99))
                        .as_bytes(),
                )
                .unwrap();
        }
    }
}

pub(super) fn run(r: &Registry) {
    let mut samples = Samples::new(r);
    let cpu = samples.cpu;
    let services = r.require::<SystemServices>();
    let host = r.require::<Arc<dyn HarnessHost>>();
    let activities = r.require::<Arc<dyn Activities>>();
    let env = r.require::<Arc<dyn Environments>>();
    let streams = r.require::<Arc<dyn ProgramStreams>>();
    let programs = r.require::<Arc<dyn Programs>>();
    let bus = r.require::<Arc<dyn Events>>();
    let manual = activities.set_manual_claims(true);
    let receipt = Arc::new(services.state(None));
    let received = receipt.clone();
    let replies = env.clone();
    let reply_clock = r.require::<Arc<dyn Clock>>().clone();
    let receiver = services
        .host
        .mount(
            "m8-call-receiver",
            Arc::new(Action(move |input: Input| {
                let entered = reply_clock.now_ns();
                let mut events = input.events.into_iter();
                let event = events.next().expect("Agent call event");
                assert!(events.next().is_none());
                let Value::Object(activity) = attribute(&event, "activity") else {
                    panic!("caller")
                };
                let Value::Object(request) = attribute(&event, "request") else {
                    panic!("request")
                };
                let Value::U64(token) = attribute(&event, "argument.0") else {
                    panic!("argument")
                };
                assert_eq!(
                    attribute(&event, "recipient"),
                    &Value::Object(input.caller.agent.clone())
                );
                let reply_begin = reply_clock.now_ns();
                replies
                    .reply(
                        activity,
                        request,
                        &input.caller.agent,
                        &[Value::U64(answer(*token))],
                    )
                    .unwrap();
                let replied = reply_clock.now_ns();
                received.with(|slot| {
                    assert!(
                        slot.replace(Receipt {
                            event,
                            cpu: cpu(),
                            entered,
                            reply_begin,
                            replied
                        })
                        .is_none()
                    )
                });
            })),
        )
        .unwrap();
    let (native, environment) = services.host.describe(&receiver).unwrap();
    let direct = bus.direct_calls().expect("direct Agent calls");
    let name = "m8.call.answer";
    let signature = Signature::new(
        vec![Parameter::new("n", ValueType::U64)],
        vec![ValueType::U64],
    );
    r.require::<Arc<dyn Builtins>>()
        .register_word_call(name, signature.clone(), Arc::new(Answer))
        .unwrap();
    let slot = env
        .declare(
            &environment,
            name,
            iface_environment::TargetKind::Interface,
            None,
        )
        .unwrap();
    let interface = Interface {
        signature,
        implementor: Implementor::Kernel { name: name.into() },
    };
    env.bind(&environment, slot, Target::Interface(interface.clone()))
        .unwrap();
    direct
        .bind(
            &receiver,
            &environment,
            Arc::new(MeasuredEntry {
                entry: iface_system_agent::direct::WordEntry::new(env.clone(), slot, interface),
                receipt: receipt.clone(),
                clock: r.require::<Arc<dyn Clock>>().clone(),
                cpu,
            }),
        )
        .unwrap();
    let context = r
        .require::<Arc<dyn Contexts>>()
        .create(SegmentKind::System)
        .unwrap();
    let owner = host
        .create(native.clone(), context.clone(), environment.clone())
        .unwrap();
    let probes = Arc::new(Probes {
        cpu,
        clock: r.require::<Arc<dyn Clock>>().clone(),
        token: 0.into(),
        start: 0.into(),
        end_at: 0.into(),
        admitted: 0.into(),
        receiver_claim: 0.into(),
        result: 0.into(),
        begin_cpu: 0.into(),
        end_cpu: 0.into(),
    });
    let batch = streams.open_submission_batch().unwrap();
    let frag = streams
        .submit_scoped(&batch, SOURCE, &environment)
        .expect("submit caller stream");
    let flow = streams.create(frag.hash, &environment).unwrap();
    streams
        .edit(
            &flow,
            Edit::Disconnect {
                edge: Exit {
                    fragment: frag.hash,
                    number: 0,
                },
                end: true,
            },
        )
        .unwrap();
    for (name, builtin, parameters, returns) in [
        ("begin", Some(BEGIN), vec![], vec![ValueType::U64]),
        (
            "ask",
            None,
            vec![Parameter::new("n", ValueType::U64)],
            vec![ValueType::U64],
        ),
        (
            "end",
            Some(END),
            vec![Parameter::new("value", ValueType::U64)],
            vec![],
        ),
    ] {
        let signature = Signature::new(parameters, returns);
        let implementor = if let Some(kernel) = builtin {
            r.require::<Arc<dyn Builtins>>()
                .register_word_call(kernel, signature.clone(), probes.clone())
                .unwrap();
            Implementor::Kernel { name: kernel.into() }
        } else {
            Implementor::Agent(receiver.clone())
        };
        env.bind(
            &environment,
            env.find(&environment, name).unwrap(),
            Target::Interface(Interface {
                signature,
                implementor,
            }),
        )
        .unwrap();
    }
    let stream = programs
        .register(Program {
            entry: Entry::Stream {
                flow,
                fragment: frag.hash,
            },
            interfaces: vec![],
            origin: None,
            previous: None,
        })
        .unwrap();
    let parent = activities
        .create(Start {
            agent: owner.clone(),
            program: native.clone(),
            environment: environment.clone(),
            cause: None,
            parent: None,
            input: None,
            resume: ResumeState::System {
                step: 0,
                saved: vec![],
            },
        })
        .unwrap();
    assert_eq!(activities.next_shared(cpu()).unwrap().id, parent);
    let other_cpu = (cpu() + 1) % services.cpus;
    assert_ne!(other_cpu, cpu());
    let case = Case {
        direct,
        endpoints: r.require::<Arc<CallEndpoints>>().clone(),
        serial: r.require::<Arc<dyn iface_serial::SerialDevice>>().as_ref(),
        driver: Driver {
            probes: probes.clone(),
            host: host.clone(),
            activities: activities.clone(),
            cpu,
        },
        probes,
        receipt,
        programs: programs.as_ref(),
        bus: bus.clone(),
        carriers: r.require::<Arc<dyn Carriers>>().as_ref(),
        stream,
        env: environment.clone(),
        caller: CallContext {
            agent: owner.clone(),
            activity: parent.clone(),
        },
        receiver,
    };
    let mut rows = vec![[0; 8]; samples.count];
    case.phase(0, other_cpu, &[], &mut rows);
    case.phase(1, other_cpu, &[], &mut rows);
    let mut background = BTreeSet::new();
    for _ in 0..10_000 {
        let id = host
            .create(native.clone(), context.clone(), environment.clone())
            .unwrap();
        assert!(background.insert(id));
    }
    let registered = r.require::<Arc<dyn Objects>>().list("agent").unwrap();
    let count = registered
        .iter()
        .filter(|rev| background.contains(&rev.id))
        .count() as u64;
    let observers: Vec<_> = background.iter().take(64).cloned().collect();
    for (i, observer) in observers.iter().enumerate() {
        bus.subscribe(Subscription {
            id: object("subscription", 0x82510000 + i as u128),
            owner: observer.clone(),
            delivery: Delivery::Inbox,
            coalesce: false,
            filter: Filter {
                kind: Some(iface_event::MESSAGE_KIND.into()),
                scope: ObjectScope::Source(owner.clone()),
                attributes: vec![],
                semantic: None,
            },
        })
        .unwrap();
    }
    case.phase(2, other_cpu, &observers, &mut rows);
    case.phase(3, other_cpu, &observers, &mut rows);
    activities.release(&parent, ReleaseWhen::Now).unwrap();
    activities
        .finish(&parent, EndState::Completed(None))
        .unwrap();
    activities.set_manual_claims(manual);
    for mut row in rows {
        row[4] = count;
        samples.push(row);
    }
    samples.finish("m8-agent-call");
}
