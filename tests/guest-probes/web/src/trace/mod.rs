//! Q1 replay uses the clock for arrivals, recorded edges for routing and a
//! fixed Harness for each activated Agent. The serial witness is emitted by
//! that Harness from the event it actually received.
mod attempts;
pub(super) use attempts::ModelPublications;
mod counters;
pub(super) use counters::model_mark;
mod plan;
mod routes;
mod timing;
mod worker;

use super::err;
use web_agent_assembly::Dispatch;
use agent_assembly::Registry;
use alloc::{
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    format,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::cmp::Reverse;
use iface_context::{Contexts, SegmentKind};
use iface_environment::Environments;
use iface_event::{Cause, MESSAGE_KIND};
use iface_harness::HarnessHost;
use iface_kernel::Value;
use iface_measure::Measurements;
use iface_object::{ObjectId, ObjectStore, Objects};
use iface_platform::{BootConfig, BootFiles, MechanismSwitches, MemoryAccounting};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;
use routes::{Bus, Graph, Topology, attribute};
use serde_json::{Value as Json, json};
use timing::{Intervals, Timing};
use worker::{Observation, Recipe, Worker};

const MEMORY_SAMPLE_NS: u64 = 10_000_000;

fn enabled_by_default(config: &dyn BootConfig, name: &str) -> bool {
    match config.get(name) {
        None | Some("1") => true,
        Some("0") => false,
        _ => panic!("{name} must be 0 or 1"),
    }
}

fn row(serial: &dyn SerialDevice, value: Json) {
    serial
        .write(format!("q1 trace {value}\n").as_bytes())
        .unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Arrival {
    Event(usize),
    Message(usize),
    External(usize),
}

#[derive(Clone, Copy)]
struct ArrivalTime {
    planned_ns: u64,
    dependency: &'static str,
}

fn planned_ns(start: u64, offset_ms: u64) -> u64 {
    start.saturating_add(offset_ms.saturating_mul(1_000_000))
}

struct Template<'g, 'a> {
    group: &'g plan::Group<'a>,
    graph: Graph<'g, 'a>,
    timeline: Vec<(u64, Arrival)>,
    on_step: BTreeMap<&'a str, Vec<usize>>,
    recipes: Vec<Arc<Recipe>>,
}
impl<'g, 'a> Template<'g, 'a> {
    fn new(group: &'g plan::Group<'a>, measured: bool) -> Self {
        let mut timeline = Vec::new();
        timeline.extend(
            group
                .events
                .iter()
                .enumerate()
                .map(|(i, e)| (e.at_ms, Arrival::Event(i))),
        );
        timeline.extend(
            group
                .messages
                .iter()
                .enumerate()
                .map(|(i, m)| (m.at_ms, Arrival::Message(i))),
        );
        let mut on_step = BTreeMap::<_, Vec<_>>::new();
        let mut recipes = Vec::new();
        for (i, t) in group.turns.iter().enumerate() {
            recipes.push(Arc::new(Recipe::read(t, measured)));
            if let Some(s) = t.trigger_step_id {
                on_step.entry(s).or_default().push(i);
            } else if t.trigger_message_id.is_none() {
                timeline.push((t.at_ms, Arrival::External(i)));
            }
        }
        timeline.sort_unstable();
        Self {
            group,
            graph: Graph::new(group),
            timeline,
            on_step,
            recipes,
        }
    }
}
struct Replica<'a> {
    template: usize,
    instance: Arc<str>,
    offset: u64,
    topology: Topology<'a>,
}
type TurnKey = (usize, usize);

struct Replay<'g, 'a> {
    worker: Arc<Worker>,
    bus: Bus,
    templates: Vec<Template<'g, 'a>>,
    replicas: Vec<Replica<'a>>,
    // IDs in the published tables are global within a generation. Keep one
    // template index, including for messages crossing the selected groups.
    agents: BTreeMap<&'a str, usize>,
    turns: BTreeMap<&'a str, (usize, usize)>,
    messages: BTreeMap<&'a str, (usize, usize)>,
    placement: BTreeMap<(&'a str, usize), usize>,
    // A single clock cursor per copy avoids expanding the event plan 100 times.
    next: BinaryHeap<Reverse<(u64, usize, usize)>>,
    started: BTreeMap<TurnKey, ObjectId>,
    deferred: BTreeMap<TurnKey, Vec<(usize, Arrival, u64)>>,
    expected: usize,
    context_create_ns: u64,
    edges: usize,
}

impl<'g, 'a> Replay<'g, 'a> {
    fn mount(r: &Registry, plan: &'g plan::Plan<'a>, worker: Arc<Worker>) -> Self {
        let mut bus = Bus::new(r);
        let host = r.require::<Arc<dyn HarnessHost>>();
        let program = r
            .require::<Arc<dyn Programs>>()
            .register(Program {
                entry: Entry::Builtin("q1.trace".into()),
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .unwrap();
        host.register(&program, worker.clone()).unwrap();
        let env = r.require::<Arc<dyn Environments>>().create().unwrap();
        let contexts = r.require::<Arc<dyn Contexts>>();
        let objects = r.require::<Arc<dyn Objects>>();
        let mut templates = Vec::new();
        let mut names = BTreeMap::new();
        let mut turns = BTreeMap::new();
        let mut agents = BTreeMap::new();
        let mut messages = BTreeMap::new();
        for (&name, group) in &plan.groups {
            let i = templates.len();
            names.insert(name, i);
            for agent in &group.agents {
                agents.insert(agent.agent_id, i);
            }
            for (t, turn) in group.turns.iter().enumerate() {
                turns.insert(turn.turn_id, (i, t));
                if turn.trigger_step_id.is_none()
                    && let Some(m) = turn.trigger_message_id
                {
                    messages.insert(m, (i, t));
                }
            }
            let measured = plan.regression_groups.contains(&name)
                || plan.evidence.get(name).is_some_and(|v| v.complete);
            templates.push(Template::new(group, measured));
        }
        let mut placement = BTreeMap::new();
        let mut replicas = Vec::new();
        let mut expected = 0;
        let mut next = BinaryHeap::new();
        let mut registered = 0;
        let mut context_create_ns = 0;
        let mut next_report = 500;
        for (c, copy) in plan.copies.iter().enumerate() {
            let index = names[copy.template];
            let template = &templates[index];
            let instance: Arc<str> = copy.instance.into();
            let g = template.group;
            let mut nodes = BTreeMap::new();
            for batch in g.agents.chunks(64) {
                objects
                    .try_batch_changes(&mut || {
                        for a in batch {
                            let clock_start = worker.clock.now_ns();
                            let context = contexts.create(SegmentKind::User).unwrap();
                            context_create_ns += worker.clock.now_ns() - clock_start;
                            let owner = host.create(program.clone(), context, env.clone()).unwrap();
                            worker.name(owner.clone(), instance.clone(), a.agent_id);
                            nodes.insert(a.agent_id, owner);
                        }
                    })
                    .expect("register trace agents");
            }
            let mut topology = None;
            let mut nodes = Some(nodes);
            objects
                .try_batch_changes(&mut || {
                    topology = Some(Topology::mount(g, nodes.take().unwrap(), &mut bus));
                })
                .expect("register trace wires");
            replicas.push(Replica {
                template: index,
                instance,
                offset: copy.offset_ms,
                topology: topology.unwrap(),
            });
            placement.insert((copy.instance, index), c);
            registered += g.agents.len();
            if registered >= next_report {
                row(
                    &*worker.serial,
                    json!({"kind":"setup","agents":registered,"copies":c+1,
                    "guest_bytes":r.require::<Arc<dyn MemoryAccounting>>().snapshot().used_bytes}),
                );
                next_report += 500;
            }
            expected += g.turns.len();
            if let Some((at, _)) = template.timeline.first() {
                next.push(Reverse((copy.offset_ms.saturating_add(*at), c, 0)));
            }
        }
        Self {
            worker,
            bus,
            templates,
            replicas,
            agents,
            turns,
            messages,
            placement,
            next,
            started: BTreeMap::new(),
            deferred: BTreeMap::new(),
            expected,
            context_create_ns,
            edges: 0,
        }
    }
    fn location(&self, c: usize, template: usize) -> Option<usize> {
        self.placement
            .get(&(&*self.replicas[c].instance, template))
            .copied()
    }
    fn agent(&self, c: usize, name: &str) -> Option<&ObjectId> {
        let r = self.location(c, *self.agents.get(name)?)?;
        self.replicas[r].topology.nodes.get(name)
    }
    fn deliver(
        &mut self,
        c: usize,
        turn: usize,
        source: &ObjectId,
        recipient: &ObjectId,
        cause: Option<Cause>,
        arrival: ArrivalTime,
        message: Option<&str>,
        step: Option<&str>,
    ) {
        let replica = &self.replicas[c];
        let recipe = &self.templates[replica.template].recipes[turn];
        let ticket = self
            .worker
            .admit(c, replica.instance.clone(), recipe.clone(), arrival);
        let attributes = message
            .map(|s| attribute("message", s))
            .into_iter()
            .chain(step.map(|s| attribute("step", s)))
            .collect();
        self.bus.publish(
            MESSAGE_KIND,
            source,
            Some(recipient),
            cause,
            attributes,
            Value::U64(ticket),
        );
    }
    fn arrival(&mut self, c: usize, arrival: Arrival, planned_ns: u64) {
        let replica = &self.replicas[c];
        let t = &self.templates[replica.template];
        let g = t.group;
        let source_turn = match arrival {
            Arrival::Event(i) => g.events[i].cause_turn_id,
            Arrival::Message(i) => g.messages[i].sender_turn_id,
            Arrival::External(_) => None,
        };
        let time = ArrivalTime {
            planned_ns,
            dependency: match arrival {
                Arrival::Event(_) => "step",
                Arrival::Message(_) if source_turn.is_some() => "sender_turn",
                Arrival::Message(i)
                    if g.messages[i].sender_agent_id.is_some()
                        || g.messages[i].sender_kind == Some("agent") =>
                {
                    "unknown_sender_turn"
                }
                _ => "none",
            },
        };
        let source_turn = source_turn
            .and_then(|s| self.turns.get(s))
            .and_then(|&(n, i)| self.location(c, n).map(|r| (r, i)));
        let cause = if let Some(key) = source_turn {
            let Some(id) = self.started.get(&key) else {
                self.deferred
                    .entry(key)
                    .or_default()
                    .push((c, arrival, planned_ns));
                return;
            };
            Some(Cause::Activity(id.clone()))
        } else {
            None
        };
        match arrival {
            Arrival::External(i) => {
                let owner = replica.topology.nodes[g.turns[i].agent_id].clone();
                self.deliver(
                    c,
                    i,
                    &replica.topology.origin.clone(),
                    &owner,
                    None,
                    time,
                    None,
                    None,
                );
            }
            Arrival::Message(i) => {
                let m = &g.messages[i];
                let source = m
                    .sender_agent_id
                    .and_then(|s| self.agent(c, s))
                    .unwrap_or(&replica.topology.origin)
                    .clone();
                let recipient = m.receiver_agent_id.and_then(|s| self.agent(c, s)).cloned();
                let target = self
                    .messages
                    .get(m.message_id)
                    .and_then(|&(n, j)| self.location(c, n).map(|r| (r, j)));
                if let Some((r, j)) = target {
                    self.deliver(
                        r,
                        j,
                        &source,
                        &recipient.expect("recorded receiver"),
                        cause,
                        time,
                        Some(m.message_id),
                        None,
                    );
                } else if let Some(owner) = recipient {
                    replica
                        .topology
                        .silent(&mut self.bus, &source, &owner, cause, m.message_id);
                } else {
                    self.bus.publish(
                        "q1.outgoing",
                        &source,
                        None,
                        cause,
                        vec![],
                        Value::Text(m.message_id.into()),
                    );
                }
            }
            Arrival::Event(i) => {
                let mut reached = Vec::new();
                self.edges += self.replicas[c].topology.route(
                    &t.graph,
                    &g.events[i],
                    &mut self.bus,
                    cause,
                    |s, event| {
                        if let Some(turns) = t.on_step.get(s.step_id) {
                            for turn in turns {
                                reached.push((
                                    *turn,
                                    s.node,
                                    s.woken_message_id,
                                    s.step_id,
                                    event.clone(),
                                ));
                            }
                        }
                    },
                );
                for (turn, node, message, step, event) in reached {
                    let owner = self.agent(c, node).expect("recorded step receiver").clone();
                    self.deliver(
                        c,
                        turn,
                        &event,
                        &owner,
                        Some(Cause::Event(event.clone())),
                        time,
                        message,
                        Some(step),
                    );
                }
            }
        }
    }
    fn due(&mut self, start: u64, now: u64) -> bool {
        let mut arrived = false;
        // Give dispatched activations a carrier between batches of simultaneous inputs.
        for _ in 0..32 {
            let Some(&Reverse((time, c, i))) = self.next.peek() else {
                break;
            };
            let planned_ns = planned_ns(start, time);
            if planned_ns > now {
                break;
            }
            self.next.pop();
            let replica = &self.replicas[c];
            let items = &self.templates[replica.template].timeline;
            if let Some(&(at, _)) = items.get(i + 1) {
                self.next.push(Reverse((replica.offset.saturating_add(at), c, i + 1)));
            }
            self.arrival(c, items[i].1, planned_ns);
            arrived = true;
        }
        arrived
    }
}

#[derive(Default)]
struct Samples {
    wake: Vec<u64>,
    finish: Vec<u64>,
    recorded_models: Intervals,
    measured_count: usize,
    placeholder_segments: usize,
    missing_model_time: usize,
    timing: Timing,
    turn_system: Vec<u64>,
    turn_model_sum: u64,
    turn_tool_sum: u64,
    max_closure_error: u64,
    tools: usize,
    missing_tools: usize,
    failed_tools: usize,
    incomplete: usize,
    failed: usize,
    shifted: BTreeSet<(usize, Arc<str>)>,
    peak_bytes: u64,
}
fn percentiles(points: &mut [u64]) -> Json {
    points.sort_unstable();
    let at = |p: usize| {
        (points.len() * p)
            .div_ceil(100)
            .checked_sub(1)
            .map(|i| points[i])
    };
    json!({"p50":at(50),"p99":at(99)})
}
// With the host sampler attached, both snapshots take place outside the
// guest workload clock. Regular scenario runs do not require a serial peer.
fn window_boundary(serial: &dyn SerialDevice, marker: &[u8], reply: u8) {
    serial.write(marker).unwrap();
    while serial.try_read().unwrap() != Some(reply) {
        core::hint::spin_loop();
    }
}

pub(super) fn run(r: &Registry) {
    let worker = Arc::new(Worker::new(r));
    let serial = &*worker.serial;
    serial.write(b"q1 trace: start\n").unwrap();
    let setup = worker.clock.now_ns();
    let mem = r.require::<Arc<dyn MemoryAccounting>>();
    let store = r.require::<Arc<dyn ObjectStore>>();
    let footprint = || {
        let m = mem.snapshot();
        json!({"guest_bytes":m.used_bytes,"kernel_image_bytes":m.kernel_image_bytes,
               "heap_allocated_bytes":m.heap_allocated_bytes,"heap_reserved_bytes":m.heap_reserved_bytes,
               "frame_bytes":m.frame_bytes,"volume_used_bytes":store.allocated_bytes()})
    };
    let boot_footprint = footprint();
    let boot = r.require::<Arc<dyn BootFiles>>();
    let plan: plan::Plan =
        serde_json::from_slice(boot.get("q1-trace.json").expect("trace boot input"))
            .expect("trace schema");
    assert_eq!(plan.schema, 1);
    let digest = plan.digest();
    assert_eq!(digest, plan.route_plan_sha256);
    row(
        serial,
        json!({"kind":"setup","stage":"parsed","copies":plan.copies.len(),
        "guest_bytes":mem.snapshot().used_bytes,"capacity_bytes":mem.capacity_bytes()}),
    );
    let config = r.require::<Arc<dyn BootConfig>>();
    let cpu_profile = config.profile() == Some(iface_platform::parameters::Profile::Cpu);
    #[cfg(not(target_os = "none"))]
    assert!(!cpu_profile, "trace CPU profiling requires the guest kernel");
    let periodic_memory = enabled_by_default(config.as_ref(), "TRACE_MEMORY_SAMPLE");
    let event_measure = enabled_by_default(config.as_ref(), "TRACE_EVENT_MEASURE");
    let mut samples = Samples::default();
    if periodic_memory {
        samples.peak_bytes = mem.snapshot().used_bytes;
    }
    let mut replay = Replay::mount(r, &plan, worker.clone());
    let inbox = worker.clone();
    assert!(
        replay
            .bus
            .events
            .observe_wake_deliveries(Some(Arc::new(move |event, _| {
                if event.kind == MESSAGE_KIND
                    && event.id.kind == "q1.event"
                    && let Value::U64(ticket) = event.content
                {
                    inbox.inbox(ticket, inbox.clock.now_ns());
                }
            })))
    );
    let mount_footprint = footprint();
    row(
        serial,
        json!({"kind":"mount","before":boot_footprint,"after":mount_footprint}),
    );
    let mut attempts = attempts::Attempts::new(Arc::clone(r.require()));
    let measure = r.require::<Arc<dyn Measurements>>();
    let mut policy = counters::PolicyCounts::default();
    measure.enable(event_measure);
    let effective = r
        .require::<Arc<dyn MechanismSwitches>>()
        .effective()
        .unwrap();
    let sample_steal = r
        .get::<Arc<dyn iface_platform::BootConfig>>()
        .is_some_and(|cfg| cfg.get("TRACE_STEAL_WINDOW") == Some("1"));
    let before = worker.io.counters();
    let report = |policy: &counters::PolicyCounts, after, rank| {
        let mut counts = policy.report(before, after, rank);
        counts["event_measurements_enabled"] = event_measure.into();
        if !event_measure {
            // These fields come solely from the recorder. Wire and sealed-read
            // counters in the same report remain available on a CPU-only run.
            for key in ["scheduler_decisions", "peak_wait_edges", "policy_batches",
                        "placement_hints", "dependency_hints", "lost_measurements"] {
                counts[key] = Json::Null;
            }
        }
        counts
    };
    #[cfg(target_os = "none")]
    if cpu_profile {
        agent_base::profile::advance("trace_setup", true);
    }
    if sample_steal {
        window_boundary(serial, b"q1-window begin\n", b'B');
    }
    let timeout_ms = r.require::<Arc<dyn iface_platform::BootConfig>>()
        .get("TRACE_REPLAY_TIMEOUT_MS").map_or(3_600_000, |s| s.parse::<u64>().expect("trace deadline in ms"));
    let rank_start = r.get::<Arc<dyn iface_activity::Activities>>()
        .map(|activities| (activities, activities.subscription_reorders()));
    let start = worker.clock.now_ns();
    let deadline = start.saturating_add(timeout_ms.saturating_mul(1_000_000));
    let mut timed_out = false;
    let mut next_sample = start;
    let mut last_sample = start;
    let mut memory_samples = 0u64;
    let mut max_sample_gap_ns = 0;
    let mut next_report = start;
    let mut deferred_progress = None;
    let dispatch = r.require::<Dispatch>();
    loop {
        let now = worker.clock.now_ns();
        let arrived = replay.due(start, now);
        // Bare-metal executors dispatch on publication and on timer/model
        // completion. Draining every carrier here can delay an unrelated arrival.
        let dispatch_result = if cfg!(target_os = "none") {
            dispatch.take_error()
        } else {
            dispatch.finish()
        };
        if let Err(message) = dispatch_result {
            row(
                serial,
                json!({"kind":"error","elapsed_ns":now-start,"message":message,
                "completed_turns":samples.finish.len(),"wakes":samples.wake.len(),
                "guest_bytes":mem.snapshot().used_bytes}),
            );
            worker.flush_output();
            panic!("trace carrier failed: {message}");
        }
        #[cfg(target_os = "none")]
        let observed = worker.progress.generation();
        let observations = worker.observations();
        // With the guest sampler disabled, collect policy records at real
        // arrivals and worker completions. An idle trace needs no alarm for this.
        if event_measure && !periodic_memory && (arrived || !observations.is_empty()) {
            policy.drain(measure.as_ref());
        }
        attempts.drain(&worker, false);
        for obs in observations {
            match obs {
                Observation::Entered {
                    copy,
                    turn,
                    activity,
                    latency,
                } => {
                    samples.wake.push(latency);
                    let key = (copy, replay.turns[&*turn].1);
                    assert!(
                        replay.started.insert(key, activity).is_none(),
                        "duplicate turn wake"
                    );
                    for (c, a, planned_ns) in replay.deferred.remove(&key).unwrap_or_default() {
                        replay.arrival(c, a, planned_ns);
                    }
                }
                Observation::Finished {
                    latency,
                    model_ns,
                    tool_ns,
                    system_ns,
                } => {
                    samples.turn_model_sum += model_ns;
                    samples.turn_tool_sum += tool_ns;
                    samples.max_closure_error = samples
                        .max_closure_error
                        .max(latency.abs_diff(model_ns + tool_ns + system_ns));
                    samples.finish.push(latency);
                    samples.turn_system.push(system_ns);
                }
                Observation::Tool {
                    start,
                    end,
                    recorded,
                    failed,
                } => {
                    samples.timing.tools.insert(start, end);
                    samples.tools += 1;
                    samples.missing_tools += usize::from(!recorded);
                    samples.failed_tools += usize::from(failed);
                }
                Observation::Failed => {
                    samples.failed += 1;
                }
                Observation::Model {
                    request,
                    copy,
                    turn,
                    start,
                    end,
                    evidence,
                    valid,
                } => {
                    // The host fixture assigns an ordinal to each wire request.
                    // An extra attempt shifts subsequent responses in this turn.
                    let key = (copy, turn);
                    if attempts.retried_requests.remove(&request) {
                        samples.shifted.insert(key.clone());
                    }
                    attempts.model_interval(&request, start);
                    samples.timing.models.insert(start, end);
                    let aligned = valid && !samples.shifted.contains(&key);
                    if aligned && evidence.placeholder {
                        samples.timing.placeholders.insert(start, end);
                        samples.placeholder_segments += 1;
                    }
                    samples.missing_model_time += usize::from(!aligned || !evidence.timed);
                    if aligned && evidence.eligible && evidence.timed && !evidence.placeholder {
                        samples.recorded_models.insert(start, end);
                        samples.measured_count += 1;
                    } else {
                        samples.incomplete += 1;
                    }
                }
            }
        }
        if periodic_memory && now >= next_sample {
            if event_measure {
                policy.drain(measure.as_ref());
            }
            let sampled_at = worker.clock.now_ns();
            samples.peak_bytes = samples.peak_bytes.max(mem.snapshot().used_bytes);
            max_sample_gap_ns = max_sample_gap_ns.max(sampled_at - last_sample);
            memory_samples += 1;
            last_sample = sampled_at;
            next_sample = sampled_at.saturating_add(MEMORY_SAMPLE_NS);
        }
        if now >= next_report {
            let observed_at = worker.clock.now_ns();
            let progress = json!({"kind":"progress","elapsed_ns":observed_at-start,"effective":effective,
                "mechanism_counts":report(&policy,worker.io.counters(),None),
                "context_create_ns":replay.context_create_ns,"first_token_ns":percentiles(&mut attempts.first_token),
                "first_token_samples":attempts.first_token.len(),
                "observed_wall":samples.timing.partition(start,observed_at,worker.open_models(observed_at).into_iter()),
                "replay_tool_backend":"timer", "tool_phases":samples.tools,"missing_tool_durations":samples.missing_tools,"recorded_tool_failures":samples.failed_tools,"completed_turns":samples.finish.len(),
                "wakes":samples.wake.len(),"edges":replay.edges,"guest_peak_bytes":periodic_memory.then_some(samples.peak_bytes),
                "turns":replay.expected,"failed_turns":samples.failed,"model_attempts":attempts.count,
                "volume_used_bytes":store.allocated_bytes(),"turn_system_ns":percentiles(&mut samples.turn_system),
                "model_segments":samples.measured_count+samples.incomplete,
                "placeholder_segments":samples.placeholder_segments,"unverified_model_times":samples.missing_model_time});
            // The host consumes one latest-progress record. Preserve the initial
            // status immediately and export the latest periodic snapshot after
            // the replay boundary, alongside the per-turn records.
            if next_report == start {
                row(serial, progress);
            } else {
                deferred_progress = Some(progress);
            }

            next_report = now + 10_000_000_000;
        }
        if replay.next.is_empty()
            && replay.deferred.is_empty()
            && samples.finish.len() + samples.failed == replay.expected
        {
            // The last Harness can still be returning its terminal continuation.
            dispatch.finish().unwrap_or_else(|message| {
                worker.flush_output();
                panic!("finish trace dispatch: {message}");
            });
            break;
        }
        if now >= deadline {
            timed_out = true;
            row(serial, json!({"kind":"error","message":"trace replay deadline","elapsed_ns":now-start,
                "completed_turns":samples.finish.len(),"failed_turns":samples.failed,"planned_turns":replay.expected}));
            break;
        }
        #[cfg(target_os = "none")]
        {
            let next_arrival = replay
                .next
                .peek()
                .map_or(u64::MAX, |Reverse((ms, _, _))| planned_ns(start, *ms));
            let mut until = next_arrival.min(deadline);
            if periodic_memory {
                until = until.min(next_sample).min(next_report);
            }
            // A ticket queued behind its Agent's current turn cannot run yet.
            // Producers signal after publishing observations. Sampling before the
            // drain also covers a completion just before Event registers us.
            while worker.progress.generation() == observed && worker.clock.now_ns() < until {
                worker.progress.wait_until_ns(observed, until);
            }
        }
    }
    let elapsed = worker.clock.now_ns() - start;
    let rank_changes = rank_start.map(|(activities, start)| {
        activities.subscription_reorders().wrapping_sub(start)
    });
    replay.bus.events.observe_wake_deliveries(None);
    if sample_steal {
        window_boundary(serial, b"q1-window end\n", b'E');
    }
    #[cfg(target_os = "none")]
    if cpu_profile {
        agent_base::profile::finish("trace_replay");
    }
    attempts.drain(&worker, true);
    let end = start + elapsed;
    let model_wall = samples.recorded_models.within(start, end);
    let observed_wall = samples.timing.partition(start, end, core::iter::empty());
    let complete = !timed_out &&
        samples.missing_model_time == 0 && samples.failed == 0 && samples.missing_tools == 0;
    if event_measure {
        measure.enable(false);
        policy.drain(measure.as_ref());
    }
    let after = worker.io.counters();
    let mut summary = json!({"kind":"summary","route_plan_sha256":digest,"completed_turns":samples.finish.len(),
        "wait_behavior":if periodic_memory { "event-deadline-10ms" } else { "event-deadline" },
        "tool_replay_behavior":"recorded-tool-overlap-v1","wake_output":"after-summary","replay_start_ns":start,
        "guest_memory_sampling":{"enabled":periodic_memory,"target_period_ns":periodic_memory.then_some(MEMORY_SAMPLE_NS),"samples":memory_samples,
            "max_gap_ns":periodic_memory.then_some(max_sample_gap_ns)},
        "context_create_ns":replay.context_create_ns,"first_token_ns":percentiles(&mut attempts.first_token),
        "first_token_samples":attempts.first_token.len(),"mechanism_counts":report(&policy,after,rank_changes),"footprint":footprint(),"effective":effective,"elapsed_ns":elapsed,"setup_ns":start-setup,"guest_peak_bytes":periodic_memory.then_some(samples.peak_bytes),
        "model_segments_measured":samples.measured_count,"model_segments_excluded":samples.incomplete,
        "placeholder_segments":samples.placeholder_segments,"unverified_model_times":samples.missing_model_time,
        "failed_turns":samples.failed,"timed_out":timed_out,"model_attempts":attempts.count,"retries":attempts.retries,
        "wire_model_requests":after.model_io_requests+after.direct_requests-before.model_io_requests-before.direct_requests,
        "attempts_without_usage":attempts.unknown_usage,"exceptional_attempts":attempts.exceptions,
        "turn_totals":{"wall_ns":samples.finish.iter().sum::<u64>(),
            "model_wait_ns":samples.turn_model_sum,"tool_exclusive_ns":samples.turn_tool_sum,
            "system_ns":samples.turn_system.iter().sum::<u64>(),
            "max_closure_error_ns":samples.max_closure_error},
        "wall":complete.then_some(&observed_wall),"observed_wall":&observed_wall,
        "turn_system_ns":percentiles(&mut samples.turn_system),
        "replay_tool_backend":"timer", "tool_phases":samples.tools,"missing_tool_durations":samples.missing_tools,"recorded_tool_failures":samples.failed_tools,
        "measured_model_wall_ns":model_wall,"other_wall_ns":(!timed_out && samples.incomplete==0 && samples.failed==0).then(||elapsed-model_wall),
        "wake_ns":percentiles(&mut samples.wake),"turn_ns":percentiles(&mut samples.finish),"edges":replay.edges});
    summary["model_terminals"] = json!({
        "completed": attempts.completed_requests,
        "failed": attempts.failed_requests,
    });
    row(serial, summary);
    if let Some(progress) = deferred_progress {
        row(serial, progress);
    }
    worker.flush_output();
    serial.write(b"bench-q1-trace: ok\n").unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unattributed_turns_enter_the_external_timeline() {
        let g: plan::Group = serde_json::from_str(r#"{
            "agents":[],"components":[],"wires":[],"steps":[],"events":[],"messages":[],"route_plan":{},
            "turns":[{"turn_id":"T1","agent_id":"A","at_ms":8,"phases":[]},
                     {"turn_id":"T2","agent_id":"A","at_ms":12,"trigger_message_id":"M","phases":[]},
                     {"turn_id":"T3","agent_id":"A","at_ms":15,"trigger_message_id":"N","trigger_step_id":"S","phases":[]}]}"#).unwrap();
        let t = Template::new(&g, false);
        assert!(matches!(&t.timeline[..], [(8, Arrival::External(0))]));
        assert_eq!(t.on_step["S"], [2]);
    }
    #[test]
    fn nearest_rank_is_defined_only_for_observed_turns() {
        assert_eq!(percentiles(&mut []), json!({"p50":null,"p99":null}));
        assert_eq!(percentiles(&mut [1, 500]), json!({"p50":1,"p99":500}));
    }
}
