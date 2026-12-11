//! Coordination workload. The population, subscription index, paging and wake queue
//! are the same services used by the other boot entries.
use super::*;
use crate::agent_scenes::random;
use agent_base::sha256::{Digest, Sha256};
use iface_activity::{CarrierService, carrier::{ContentionMetrics, Phase}};
use iface_harness::HarnessHost;
use iface_object::AgentWorkingSet;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    vec,
};
use iface_context::SegmentKind;
use iface_event::{Attribute, Delivery, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, Input, Step};
use probe_trace_stream::BenchTrace;
use iface_model::{ModelCounters, ModelIo};
use iface_object::ObjectVersion;
use iface_platform::{BootConfig, MemoryAccounting};
use iface_program::Program;
use serde_json::{Value as Json, json};
mod context;
#[cfg(target_os = "none")]
pub(super) mod parked;
mod subscription;
mod wait;
mod window;
mod workers;

struct Config<'a> {
    case: &'a str,
    params: Json,
    seed: i64,
    variant: &'a str,
    agents: usize,
    subscriptions: usize,
    fanout: usize,
    rate: u64,
    groups: usize,
    burst: usize,
}
impl<'a> Config<'a> {
    fn read(boot: &'a dyn BootConfig) -> Self {
        let get = |key| boot.get(key).expect("missing benchmark setting");
        let params: Json = serde_json::from_str(get("BENCH_PARAMS")).expect("benchmark parameters");
        let n = |key: &str| usize::try_from(params[key].as_u64().expect(key)).unwrap();
        let cfg = Self {
            case: get("BENCH_CASE"),
            seed: get("BENCH_SEED").parse().unwrap(),
            variant: get("BENCH_VARIANT"),
            agents: n("agents"),
            subscriptions: n("subscriptions"),
            fanout: n("fanout"),
            rate: n("rate") as u64,
            groups: n("events"),
            burst: n("burst"),
            params,
        };
        assert!(
            cfg.fanout > 0
                && cfg.fanout <= cfg.agents
                && cfg.subscriptions > 0
                && cfg.rate > 0
                && cfg.burst > 0
        );
        cfg
    }
    fn parked_groups(&self) -> bool {
        self.case == "q2-cpus" && self.params["dispatch"] != "oneshot"
    }

    fn bucket(&self, group: usize) -> u64 {
        (i128::from(self.seed) + group as i128)
            .rem_euclid(self.agents.div_ceil(self.fanout) as i128) as u64
    }
}
struct Receiver {
    entries: ThreadLock<Vec<(Input, u64, Option<Start>)>>,
    window: Option<Vec<window::Lane>>,
    activities: alloc::sync::Weak<dyn Activities>,
    capture_chain_start: bool,
    clock: Arc<dyn Clock>,
    cpu: fn() -> CpuId,
}
impl Harness for Receiver {
    fn step(&self, input: Input) -> Result<Step, String> {
        let entered = self.clock.now_ns();
        // A wake root can be reclaimed as soon as Finished is returned.
        // Read its identity here while the carrier still owns the activity.
        let activity = || {
            self.activities
                .upgrade()
                .expect("benchmark activity service")
                .get_shared(&input.caller.activity)
                .expect("running receiver activity")
        };
        if let Some(lanes) = &self.window {
            let [event] = input.events.as_slice() else {
                panic!("one causal event per wake")
            };
            assert_eq!(activity().start.cause.as_ref(), Some(&event.id));
            lanes[(self.cpu)() as usize].record(window::Wake {
                owner: input.caller.agent.random,
                activity: input.caller.activity.random,
                event: event.id.random,
                entered,
            });
        } else {
            let start = self.capture_chain_start.then(|| activity().start.clone());
            self.entries
                .with(|entries| entries.push((input, entered, start)));
        }
        Ok(system::step(Continuation::Finished))
    }
}
struct Work<'a> {
    r: &'a Registry,
    cfg: &'a Config<'a>,
    host: &'a dyn HarnessHost,
    images: &'a dyn AgentWorkingSet,
    bus: &'a dyn Events,
    clock: &'a dyn Clock,
    trace: &'a dyn BenchTrace,
    program: ObjectVersion,
    receiver: Arc<Receiver>,
    home: ObjectId,
    root: ObjectId,
    ctx: &'a dyn Contexts,
    swap_enabled: bool,
    shared_context: bool,
    restored: BTreeMap<usize, [u8; 32]>,
    working_bytes: usize,
    dispatches: usize,
    model_before: ModelCounters,
    // Preallocate the observer's identity table before taking either memory sample.
    members: Vec<(u128, usize)>,
}
impl<'a> Work<'a> {
    fn new(r: &'a Registry, cfg: &'a Config) -> Self {
        let programs = r.require::<Arc<dyn Programs>>();
        let program = programs
            .register(Program {
                entry: Entry::Builtin("bench.q2.receiver".into()),
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .unwrap();
        let host = r.require::<Arc<dyn HarnessHost>>();
        let receiver = Arc::new(Receiver {
            activities: Arc::downgrade(r.require::<Arc<dyn Activities>>()),
            capture_chain_start: cfg.params["chain"].is_number(),
            entries: ThreadLock::new(Vec::with_capacity(cfg.fanout)),
            window: (cfg.params["continuous"] == 1)
                .then(|| (0..cpu_count()).map(|_| window::Lane::new()).collect()),
            clock: r.require::<Arc<dyn Clock>>().clone(),
            cpu: r.get::<fn() -> CpuId>().copied().unwrap_or(|| 0),
        });
        host.register(&program, receiver.clone()).unwrap();
        let ctx = r.require::<Arc<dyn Contexts>>().as_ref();
        let root_kind = if cfg.params["working_bytes"].is_number() {
            SegmentKind::User
        } else {
            SegmentKind::System
        };
        let root = ctx.create(root_kind).unwrap();
        if let Some(size) = cfg.params["prefix_bytes"].as_u64() {
            ctx.append(&root, iface_context::Part::Text("x".repeat(size as usize)))
                .unwrap();
            ctx.seal(&root, SegmentKind::User).unwrap();
        }
        Self {
            r,
            cfg,
            host: host.as_ref(),
            images: r.require::<Arc<dyn AgentWorkingSet>>().as_ref(),
            receiver,
            program,
            bus: r.require::<Arc<dyn Events>>().as_ref(),
            clock: r.require::<Arc<dyn Clock>>().as_ref(),
            trace: r.require::<Arc<dyn BenchTrace>>().as_ref(),
            root,
            ctx,
            swap_enabled: mechanism_enabled(r, iface_platform::parameters::SWAP),
            shared_context: mechanism_enabled(r, iface_platform::parameters::CONTEXT_SHARING),
            restored: BTreeMap::new(),
            working_bytes: 0,
            dispatches: 0,
            model_before: model_counters(r),
            home: r.require::<Arc<dyn iface_environment::Environments>>().create().unwrap(),
            members: Vec::with_capacity(cfg.agents),
        }
    }
    fn record(&self, row: Json) {
        self.trace
            .record(&row)
            .expect("record coordination observation");
    }
    fn transport(&self) -> (u64, u64, u64) {
        let after = model_counters(self.r);
        (
            after.connections - self.model_before.connections,
            after.tls_handshakes - self.model_before.tls_handshakes,
            after.prefix_cache_hits - self.model_before.prefix_cache_hits,
        )
    }
    fn register(&mut self) -> (usize, usize) {
        let objects = self.r.require::<Arc<dyn Objects>>();
        let mut total = (0, 0);
        // Bound the notification queue and commit a group of registrations
        // with one durable barrier before constructing the next group.
        for first in (0..self.cfg.agents).step_by(64) {
            objects
                .try_batch_changes(&mut || {
                    let (sleeping, registered) =
                        self.register_range(first..(first + 64).min(self.cfg.agents));
                    total.0 += sleeping;
                    total.1 += registered;
                })
                .expect("commit registrations");
        }
        total
    }
    fn register_range(&mut self, members: core::ops::Range<usize>) -> (usize, usize) {
        let objects = self.r.require::<Arc<dyn Objects>>();
        let pager = self.r.require::<Arc<dyn AgentPaging>>();
        let mut registered = 0;
        let mut sleeping = 0;
        for i in members {
            let owner = self
                .host
                .create(self.program.clone(), self.member_context(i), self.home.clone())
                .unwrap();
            let mut initial = self.bus.subscriptions(&owner);
            assert_eq!(initial.len(), 1);
            let default = initial.pop().unwrap().id;
            for slot in 0..self.cfg.subscriptions {
                let filter = Filter {
                    kind: Some(
                        if slot == 0 {
                            "bench.q2"
                        } else {
                            "bench.q2.unpublished"
                        }
                        .into(),
                    ),
                    scope: ObjectScope::Any,
                    attributes: vec![Attribute {
                        name: "bucket".into(),
                        value: Value::U64(if slot == 0 {
                            (i / self.cfg.fanout) as u64
                        } else {
                            slot as u64
                        }),
                    }],
                    semantic: None,
                };
                let sub = Subscription {
                    id: if slot == 0 {
                        default.clone()
                    } else {
                        random(self.r, "subscription")
                    },
                    owner: owner.clone(),
                    delivery: Delivery::Wake,
                    coalesce: true,
                    filter,
                };
                if slot == 0 {
                    objects
                        .update(&default, agent_os_event::persistent::encode(&sub).unwrap())
                        .unwrap();
                } else {
                    self.bus.subscribe(sub).unwrap();
                }
            }
            registered += self.bus.subscriptions(&owner).len();
            self.members.push((owner.random, i));
            if self.cfg.params["working_bytes"].is_number() {
                self.working_bytes += self.working_page(&owner).len();
            } else {
                assert_eq!(pager.resident_bytes(&owner), 0);
            }
            sleeping += usize::from(self.images.idle(&owner));
        }
        (sleeping, registered)
    }

    fn evict_candidates(&self) -> (usize, usize) {
        let first = self.cfg.bucket(0) as usize * self.cfg.fanout;
        let count =
            self.cfg.agents * self.cfg.params["evict_percent"].as_u64().unwrap_or(0) as usize / 100;
        for offset in 0..count {
            let (random, _) = self.members[(first + offset) % self.members.len()];
            let evicted = self
                .images
                .hibernate(&ObjectId {
                    kind: "agent".into(),
                    random,
                })
                .unwrap();
            assert_eq!(evicted.is_some(), self.swap_enabled);
        }
        (first, count)
    }
    fn run_recipients(&self, profile: bool) -> (usize, BTreeMap<ObjectId, window::Claim>) {
        let carrier_service = self.r.require::<Arc<dyn CarrierService>>();
        let lanes = cpu_count().min(self.cfg.fanout as u32);
        let results = Arc::new(ThreadLock::new(Vec::new()));
        for cpu in 1..lanes {
            let (service, results) = (carrier_service.clone(), results.clone());
            let carriers = self.r.require::<Arc<dyn iface_platform::Carriers>>();
            let dispatched = carriers.dispatch(
                cpu,
                Box::new(move || {
                    let lane = run_lane(service.as_ref(), cpu, profile);
                    results.with(|out| out.push(lane));
                }),
            );
            if let Err(error) = dispatched {
                assert_eq!(error, iface_platform::PlatformError::Busy);
            }
        }
        let (mut count, mut claims) = run_lane(carrier_service.as_ref(), 0, profile);
        if lanes > 1 {
            (self.r.require::<agent_assembly::RunUntilIdle>().0)();
            results.with(|out| {
                for (n, others) in out.drain(..) {
                    count += n;
                    claims.extend(others);
                }
            });
        }
        (count, claims)
    }

    fn exercise(&mut self) -> BTreeSet<(usize, usize)> {
        let profile = (self.cfg.params["lock_profile"] == 1)
            .then(|| self.r.require::<Arc<dyn ContentionMetrics>>());
        let capacity = self.cfg.params["capacity"] == 1;
        self.members.sort_unstable();
        #[cfg(target_os = "none")]
        let parked = self
            .cfg
            .parked_groups()
            .then(|| self.r.require::<Arc<parked::GroupCarriers>>());
        #[cfg(target_os = "none")]
        let mut admissions = parked.map_or(0, |pool| pool.admissions());
        #[cfg(not(target_os = "none"))]
        let mut admissions = if self.cfg.parked_groups() {
            self.bus.delivery_counts().delivered as usize
        } else {
            0
        };
        #[cfg(target_os = "none")]
        agent_base::profile::advance("sleep", true);
        let start = self.clock.now_ns();
        let mut causes = BTreeMap::new();
        let mut processed = BTreeSet::new();
        for group in 0..self.cfg.groups {
            let expected = self.cfg.parked_groups().then(|| {
                let first = self.cfg.bucket(group) as usize * self.cfg.fanout;
                self.cfg.fanout.min(self.cfg.agents - first)
            });
            let due = start + (group as u64) * 1_000_000_000 / self.cfg.rate;
            while self.clock.now_ns() < due {
                core::hint::spin_loop();
            }
            let source = random(self.r, "bench-publisher");
            if let Some(metrics) = profile {
                metrics.select(Phase::Publish);
            }
            let merged_before = (self.cfg.burst > 1).then(|| self.bus.delivery_counts().merged);
            let sent = self.clock.now_ns();
            for _ in 0..self.cfg.burst {
                let id = random(self.r, "event");
                causes.insert(id.clone(), group);
                self.bus
                    .publish(Event {
                        id,
                        kind: "bench.q2".into(),
                        source: source.clone(),
                        related: vec![],
                        attributes: vec![Attribute {
                            name: "bucket".into(),
                            value: Value::U64(self.cfg.bucket(group)),
                        }],
                        cause: None,
                        time_ns: sent,
                        content: Value::U64(group as u64),
                    })
                    .unwrap();
            }
            let matched = capacity.then(|| self.clock.now_ns());
            if let Some(metrics) = profile {
                metrics.select(Phase::Drain);
            }
            let count = if let Some(_matched_owners) = expected {
                let idle = self.r.require::<agent_assembly::RunUntilIdle>().0;
                #[cfg(target_os = "none")]
                let total = parked.unwrap().drain(admissions + _matched_owners, idle);
                #[cfg(not(target_os = "none"))]
                let total = {
                    idle();
                    self.bus.delivery_counts().delivered as usize
                };
                let count = total - admissions;
                admissions = total;
                count
            } else {
                // Publication may race real receiver carriers. After a burst,
                // each matching copy was either coalesced or must reach Harness.
                let first = self.cfg.bucket(group) as usize * self.cfg.fanout;
                let owners = self.cfg.fanout.min(self.cfg.agents - first);
                let merged =
                    merged_before.map_or(0, |before| self.bus.delivery_counts().merged - before);
                let target = (owners * self.cfg.burst)
                    .checked_sub(merged as usize)
                    .expect("merged group deliveries");
                let idle = self.r.require::<agent_assembly::RunUntilIdle>().0;
                loop {
                    idle();
                    let completed = self.receiver.entries.with(|entries| entries.len());
                    if completed >= target {
                        break completed;
                    }
                    #[cfg(target_os = "none")]
                    agent_base::carriers::yield_now();
                }
            };
            let drained = capacity.then(|| self.clock.now_ns());
            if let Some(metrics) = profile {
                metrics.select(Phase::Off);
            }
            if let Some(expected) = expected {
                assert_eq!(count, expected, "one admission per matching group member");
            }
            if let (Some(matched), Some(drained)) = (matched, drained) {
                self.record(
                    json!({"kind":"service-window", "group":group, "published":self.cfg.burst,
                    "wakes":count, "publish_ns":matched-sent, "service_ns":drained-sent}),
                );
            }
            self.dispatches += count;
            // Complete every recipient on its carrier before the coordinator writes
            // to the trace volume, hashes working pages or creates dependency chains.
            self.record(json!({"kind":"published", "group":group, "copies":self.cfg.burst, "due_ns":due, "time_ns":sent}));
            let mut inputs = self.receiver.entries.with(core::mem::take);
            assert_eq!(
                inputs.len(),
                count,
                "one Harness entry per admitted activity"
            );
            let mut chains = Vec::new();
            for (input, entered, chain_start) in inputs.drain(..) {
                let [event] = input.events.as_slice() else {
                    panic!("one causal event per activation")
                };
                let g = causes[&event.id];
                let index = self
                    .members
                    .binary_search_by_key(&input.caller.agent.random, |m| m.0)
                    .unwrap();
                let agent = self.members[index].1;
                self.record(json!({"kind":"wake","group":g,"agent":agent,"time_ns":entered}));
                if processed.insert((g, agent))
                    && let Some(start) = chain_start
                {
                    chains.push((g, agent, start));
                }
                if self.cfg.params["working_bytes"].is_number()
                    && !self.restored.contains_key(&agent)
                {
                    let bytes = self.working_page(&input.caller.agent);
                    self.restored.insert(agent, Sha256::digest(bytes).into());
                }
            }
            self.receiver.entries.with(|entries| *entries = inputs);
            for (g, agent, start) in chains {
                self.dispatches += self.wait_chain(g, agent, &start);
            }
            if !self.cfg.params["working_bytes"].is_number() {
                self.images.reclaim(0, 0).unwrap();
            }
        }
        if let Some(metrics) = profile {
            for (phase, name) in [(Phase::Publish, "publish"), (Phase::Drain, "drain")] {
                for (i, layer) in metrics.layers().iter().enumerate() {
                    let [calls, overlap, handoffs, wait, held] = metrics.totals(phase, i);
                    self.record(json!({"kind":"lock-profile","phase":name,"layer":layer,
                        "calls":calls,"overlap":overlap,"handoffs":handoffs,"wait_ns":wait,"held_ns":held}));
                }
            }
        }
        processed
    }
}
fn run_lane(service: &dyn CarrierService, cpu: CpuId, profile: bool) -> (usize, BTreeMap<ObjectId, window::Claim>) {
    let mut claims = BTreeMap::new();
    let mut count = 0;
    let mut record = |id, requested, locked| {
        claims.insert(
            id,
            window::Claim {
                cpu,
                requested,
                locked,
            },
        );
    };
    loop {
        let (admitted, executed) = service
            .service_carrier(cpu, profile.then_some(&mut record))
            .unwrap();
        count += admitted;
        if admitted == 0 && executed == 0 {
            break;
        }
    }
    (count, claims)
}

fn model_counters(r: &Registry) -> ModelCounters {
    r.get::<Arc<dyn ModelIo>>()
        .map(|io| io.counters())
        .unwrap_or_default()
}

pub(super) fn run(r: &Registry) {
    run_configured(r, None)
}

pub fn observe_windows(r: &Registry, rounds: usize, observe: fn(&Registry, usize, usize, usize, usize, usize)) {
    run_configured(r, Some((rounds, observe)))
}

type WindowObserver = fn(&Registry, usize, usize, usize, usize, usize);

fn run_configured(r: &Registry, windows: Option<(usize, WindowObserver)>) {
    let cfg = Config::read(r.require::<Arc<dyn BootConfig>>().as_ref());
    // The explicit grouped-window control still claims activities itself.
    // Ordinary M5 uses the receiver installed for all kernel workloads.
    let manual_window = cfg.params["continuous"] == 1 && cfg.params["pipeline"] != 1;
    let _claims = manual_window.then(|| scenarios::ManualClaims::new(r));
    let switches = r.get::<Arc<dyn iface_platform::MechanismSwitches>>();
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let mut work = Work::new(r, &cfg);
    let memory = r.require::<Arc<dyn MemoryAccounting>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let swap = r.get::<Arc<dyn iface_object::SwapStore>>();
    let swap_before = swap.as_ref().map_or(0, |s| s.used_bytes()) as u64;
    let memory_before = memory.snapshot();
    let ram_before = memory_before.used_bytes;
    let private_before = work.ctx.private_fork_bytes();
    let (sleeping, registered) = work.register();
    if let Some((rounds, observe)) = windows {
        for round in 1..=rounds {
            work.reset_window();
            let seen = work.window();
            let mut expected = 0;
            for group in 0..work.cfg.groups {
                let first = work.cfg.bucket(group) as usize * work.cfg.fanout;
                for agent in first..(first + work.cfg.fanout).min(work.cfg.agents) {
                    assert!(
                        seen.contains(&(group, agent)),
                        "missing Q2 wake {group}/{agent}"
                    );
                    expected += 1;
                }
            }
            assert_eq!(seen.len(), expected);
            assert_eq!(work.dispatches, expected);
            drop(seen);
            (work.r.require::<agent_assembly::RunUntilIdle>().0)();
            observe(r, round, work.cfg.agents, work.cfg.groups, work.cfg.fanout, expected);
        }
        return;
    }
    let registered_heap_bytes =
        memory.snapshot().heap_allocated_bytes as i128 - memory_before.heap_allocated_bytes as i128;
    let paging = pager.paging_totals().expect("paging counters");
    let (first, candidates) = work.evict_candidates();
    let ram_after = memory.snapshot().used_bytes;
    let swap_after = swap.as_ref().map_or(0, |s| s.used_bytes()) as u64;
    let (copied, refs) = if cfg.params["prefix_bytes"].is_number() {
        work.read_contexts()
    } else {
        (0, 0)
    };
    work.record(
        json!({"kind":"sleep","sleeping":sleeping,"registered":registered,
        "swap_before_bytes":swap_before,"swap_after_bytes":swap_after,"ram_before":ram_before,"ram_after":ram_after}),
    );
    #[cfg(target_os = "none")]
    agent_base::profile::advance("register", false);
    let changes = if cfg.case == "q2-subscription-order" {
        work.subscription_order()
    } else {
        0
    };
    let delivery = work.bus.delivery_counts();
    let cycles_before = work.bus.capacity_cycle_counts();
    let processed = if cfg.params["continuous"] == 1 {
        work.window()
    } else {
        work.exercise()
    };
    if cfg.case == "q2-cpus" {
        if cfg.parked_groups() {
            #[cfg(target_os = "none")]
            work.r.require::<Arc<parked::GroupCarriers>>().record(&work);
            #[cfg(not(target_os = "none"))]
            work.record(json!({"kind":"receiver-dispatch","entry":"host"}));
        } else {
            work.record(json!({"kind":"receiver-dispatch","entry":"oneshot"}));
        }
    }
    if cfg.case != "q2-cpus" && !manual_window {
        work.record(json!({"kind":"receiver-dispatch","entry":"installed"}));
    }
    let observed = work.bus.delivery_counts();
    let cycles = work.bus.capacity_cycle_counts();
    let check_steps: BTreeMap<_, _> = cycles.check_steps.iter().filter_map(|(&steps, &count)| {
        let checks = count - cycles_before.check_steps.get(&steps).copied().unwrap_or(0);
        (checks > 0).then_some((steps, checks))
    }).collect();
    let excess_by_owner: BTreeMap<_, _> = cycles.max_excess.iter()
        .map(|(owner, depth)| (owner.to_string(), *depth)).collect();
    let page_end = pager.paging_totals().expect("paging counters");
    if cfg.params["working_bytes"].is_number() {
        let mut content = Sha256::new();
        for block in work.restored.values() {
            content.update(block);
        }
        work.record(
            json!({"kind":"pressure","working_set_bytes":work.working_bytes,
            "first_candidate":first,"candidate_count":candidates,"readers":work.restored.len(),
            "restored_sha256":iface_object::ContentHash(content.finalize().into()).to_string()}),
        );
    }
    let (connections, tls, cache) = work.transport();
    let effective = switches.map(|s| s.effective().unwrap()).unwrap_or_default();
    let private_fork_bytes = work.ctx.private_fork_bytes() - private_before;
    let costs = json!({"copied_bytes":copied as u64 + private_fork_bytes,"read_copied_bytes":copied,
        "private_fork_bytes":private_fork_bytes,"registered_heap_bytes":registered_heap_bytes as i64,
        "shared_prefix_refs":refs,"ram_bytes":ram_after-ram_before,
        "swap_bytes":swap_after.saturating_sub(swap_before),"connections":connections,"tls_handshakes":tls,"prefix_cache_hits":cache,
        "index_lookups":observed.index_lookups-delivery.index_lookups,"linear_tests":observed.linear_tests-delivery.linear_tests,
        "merged_events":observed.merged-delivery.merged,"delivered_events":observed.delivered-delivery.delivered,
        "dropped_inbox_events":observed.dropped-delivery.dropped,
        "capacity_cycle_publications":cycles.admitted_publications-cycles_before.admitted_publications,
        "capacity_cycle_max_excess":excess_by_owner.values().copied().max().unwrap_or(0),
        "capacity_cycle_steps":check_steps.iter().map(|(steps, n)| *steps as u64 * n).sum::<u64>(),
        "swap_outs":page_end.evictions-paging.evictions,"swap_ins":page_end.loads-paging.loads,
        "swap_out_ns":page_end.eviction_ns-paging.eviction_ns,"swap_in_ns":page_end.load_ns-paging.load_ns,
        "subscription_rank_changes":changes,"dispatches":work.dispatches});
    work.record(json!({"kind":"mechanisms","effective":effective,"costs":costs,
        "capacity_cycles":{"max_excess_by_owner_since_boot":excess_by_owner,"check_steps":check_steps}}));
    let mut result = Sha256::new();
    for (group, agent) in processed {
        result.update(format!("{group}:{agent}\n").as_bytes());
    }
    #[cfg(target_os = "none")]
    agent_base::profile::finish("wake");
    work.record(json!({"kind":"outcome","result":iface_object::ContentHash(result.finalize().into()).to_string(),"reply":"","input_tokens":0,"output_tokens":0}));
    let summary = work.trace.finish();
    let end = json!({"case":cfg.case,"params":cfg.params,"seed":cfg.seed,"variant":cfg.variant,"switches":switches.map(|s| s.overrides().unwrap()).unwrap_or_default(),
        "channel":summary.channel,"count":summary.count,"lost":summary.lost});
    serial
        .write(format!("m5 end {end}\nbench-q2: ok\n").as_bytes())
        .unwrap();
}
