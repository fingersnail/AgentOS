use crate::{
    scenarios::{end, environment, id, trace},
};
use agent_assembly::Registry;
use agent_base::sha256::{Digest, Sha256};
use agent_base::sync::ThreadLock;
use agent_runtime::{AgentSpec, Runtime};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use iface_activity::Activities;
use iface_context::{Contexts, Part, SegmentKind};
use iface_event::{Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_object::{
    AgentImage, AgentPaging, ObjectData, ObjectId, ObjectVersion, Objects, ReferenceKind,
};
use iface_platform::{Clock, Entropy, Locked};
use iface_program::{Entry, Program, Programs};

const PROGRAM: &str = "agent-wake-probe";

struct WakeLog(ThreadLock<Option<Input>>);
impl Harness for WakeLog {
    fn step(&self, input: Input) -> Result<Step, String> {
        if input.events.len() != 1 || input.events[0].kind != "object.updated" {
            return Err("expected one object update".into());
        }
        self.0.with(|slot| {
            assert!(slot.is_none());
            *slot = Some(input);
        });
        Ok(Step {
            calls: Vec::new(),
            continuation: Continuation::Finished,
        })
    }
}
fn log() -> Arc<WakeLog> {
    Arc::new(WakeLog(ThreadLock::new(None)))
}
fn data(bytes: &[u8]) -> ObjectData {
    ObjectData {
        bytes: bytes.to_vec(),
        references: Vec::new(),
    }
}
fn resource(r: &Registry, kind: &str) -> ObjectId {
    let objects = r.require::<Arc<dyn Objects>>();
    let provider = objects::StoredType::new(kind, r.require::<Arc<dyn iface_object::ObjectStore>>().clone());
    match objects.register(alloc::boxed::Box::new(provider)) {
        Ok(()) | Err(iface_object::ObjectError::AlreadyExists) => {}
        Err(e) => panic!("register wake target: {e:?}"),
    }
    objects.create(kind, data(b"origin")).unwrap().id
}
fn program(r: &Registry, wakes: &Arc<WakeLog>) -> ObjectVersion {
    let rev = r
        .require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin(PROGRAM.into()),
            interfaces: Vec::new(),
            origin: None,
            previous: None,
        })
        .unwrap();
    r.require::<Arc<Runtime>>()
        .register_harness(&rev, wakes.clone())
        .unwrap();
    rev
}
pub(super) fn random(r: &Registry, kind: &str) -> ObjectId {
    ObjectId::generate(kind, r.require::<Arc<dyn Entropy>>().as_ref()).unwrap()
}
fn subscribe(
    r: &Registry,
    owner: &ObjectId,
    target: &ObjectId,
    delivery: Delivery,
) -> Subscription {
    let sub = Subscription {
        id: random(r, "subscription"),
        owner: owner.clone(),
        filter: Filter {
            kind: Some("object.updated".into()),
            scope: ObjectScope::Source(target.clone()),
            attributes: Vec::new(),
            semantic: None,
        },
        delivery,
        coalesce: delivery == Delivery::Wake,
    };
    r.require::<Arc<dyn Events>>()
        .subscribe(sub.clone())
        .unwrap();
    sub
}
fn update(r: &Registry, target: &ObjectId, seq: u8) -> Event {
    // Observe the object manager's actual published ID independently of the
    // target Agents' wake queue. Reading the witness cannot consume their event.
    let witness = random(r, "scene-observer");
    let sub = subscribe(r, &witness, target, Delivery::Inbox);
    r.require::<Arc<dyn Objects>>()
        .update(target, data(&[seq]))
        .unwrap();
    let events = r.require::<Arc<dyn Events>>();
    let mut seen = events.drain(&witness, Delivery::Inbox, 2);
    assert_eq!(seen.len(), 1);
    events.unsubscribe(&sub.id).unwrap();
    seen.pop().unwrap()
}
fn fingerprint(image: &AgentImage) -> String {
    let mut digest = Sha256::new();
    let object = |digest: &mut Sha256, id: &ObjectId| {
        digest.update((id.kind.len() as u64).to_le_bytes());
        digest.update(id.kind.as_bytes());
        digest.update(id.random.to_le_bytes());
    };
    for record in [&image.agent, &image.context] {
        object(&mut digest, &record.revision.id);
        digest.update(record.revision.version.to_le_bytes());
        digest.update((record.data.bytes.len() as u64).to_le_bytes());
        digest.update(&record.data.bytes);
        digest.update((record.data.references.len() as u64).to_le_bytes());
        for reference in &record.data.references {
            object(&mut digest, &reference.target);
            digest.update([u8::from(reference.kind == ReferenceKind::Strong)]);
        }
    }
    iface_object::ContentHash(digest.finalize().into()).to_string()
}

fn execute(r: &Registry, activity: &ObjectId, wakes: &WakeLog) -> Input {
    let acts = r.require::<Arc<dyn Activities>>();
    let claim = acts.next_shared(0).expect("admitted wake");
    assert_eq!(&claim.id, activity);
    let runtime = r.require::<Arc<Runtime>>();
    runtime.run_claimed(&claim).unwrap();
    assert_eq!(runtime.active_count(&claim.start.agent), 0);
    wakes.0.with(Option::take).expect("Harness input")
}

pub(super) fn many(r: &Registry) {
    let _claims = super::scenarios::ManualClaims::new(r);
    let name = "agent-wake-1000";
    let rt = r.require::<Arc<Runtime>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let target = resource(r, "wake-target");
    let decoy = resource(r, "wake-target");
    let wakes = log();
    let program = program(r, &wakes);
    let env = environment(r);
    let root = contexts.create(SegmentKind::System).unwrap();
    contexts
        .append(&root, Part::Text("shared sealed prefix".into()))
        .unwrap();
    contexts.seal(&root, SegmentKind::User).unwrap();
    contexts
        .append(&root, Part::Text("independent open tail".into()))
        .unwrap();
    let mut agents = Vec::new();
    let mut subscribers = BTreeMap::new();
    let mut before = 0usize;
    for i in 0..1000 {
        let owner = rt
            .create(AgentSpec {
                program: program.clone(),
                context: contexts.fork(&root).unwrap(),
                environment: env.clone(),
                private: Vec::new(),
            })
            .unwrap();
        let image = rt.image(&owner).unwrap();
        let selected = matches!(i, 17 | 341 | 803);
        subscribe(
            r,
            &owner,
            if selected { &target } else { &decoy },
            Delivery::Wake,
        );
        if selected {
            subscribers.insert(owner.clone(), fingerprint(&image));
        }
        before += rt.resident_bytes(&owner);
        agents.push(owner);
    }
    let selected: Vec<_> = subscribers.keys().map(id).collect();
    trace(
        r,
        name,
        "subscribed",
        format_args!(
            "\"sleepers\":{},\"target\":\"{}\",\"subscribers\":{:?},\"resident_bytes\":{before}",
            agents.len(),
            id(&target),
            selected
        ),
    );
    let stats = pager.paging_totals().expect("paging counters");
    let evicted = rt.reclaim(0, 0).unwrap();
    assert_eq!(evicted.len(), agents.len());
    for out in &evicted {
        if let Some(state) = subscribers.get(&out.agent) {
            trace(
                r,
                name,
                "evicted",
                format_args!(
                    "\"agent\":\"{}\",\"state_hash\":\"{}\",\"duration_ns\":\"{}\"",
                    id(&out.agent),
                    state,
                    out.duration_ns
                ),
            );
        }
    }
    let resident: Vec<_> = agents
        .iter()
        .map(|agent| rt.resident_bytes(agent))
        .collect();
    let after = resident.iter().sum::<usize>();
    let images_after = pager.total_resident_bytes();
    assert!(after < before && images_after == 0 && resident.iter().all(|&bytes| bytes > 0));
    for (owners, bytes) in agents.chunks(32).zip(resident.chunks(32)) {
        let owners: Vec<_> = owners.iter().map(id).collect();
        trace(
            r,
            name,
            "sleeper-memory",
            format_args!("\"agents\":{:?},\"resident_bytes\":{:?}", owners, bytes),
        );
    }
    let mut burst = Vec::new();
    for n in 0..3 {
        let event = update(r, &target, n);
        trace(
            r,
            name,
            "published",
            format_args!(
                "\"target\":\"{}\",\"event\":\"{}\",\"event_kind\":\"object.updated\"",
                id(&event.source),
                id(&event.id)
            ),
        );
        burst.push(event);
    }
    let expected = burst.last().unwrap();
    let mut actual = BTreeSet::new();
    let mut extra = 0;
    let mut max_latency = 0;
    loop {
        let start = pager.paging_totals().expect("paging counters");
        let Some(activity) = rt.wake_one().unwrap() else {
            break;
        };
        let now = clock.now_ns();
        let owner = r
            .require::<Arc<dyn Activities>>()
            .get(&activity)
            .unwrap()
            .start
            .agent;
        let duration = pager.paging_totals().expect("paging counters").load_ns - start.load_ns;
        let image = rt.image(&owner).unwrap();
        let state = fingerprint(&image);
        drop(image);
        trace(
            r,
            name,
            "restored",
            format_args!(
                "\"agent\":\"{}\",\"state_hash\":\"{state}\",\"duration_ns\":\"{duration}\"",
                id(&owner)
            ),
        );
        let input = execute(r, &activity, &wakes);
        if subscribers.get(&owner) != Some(&state) || !actual.insert(owner.clone()) {
            extra += 1;
        }
        assert_eq!(input.caller.agent, owner);
        assert_eq!(&input.events[0], expected);
        let latency = now.saturating_sub(input.events[0].time_ns);
        max_latency = max_latency.max(latency);
        trace(
            r,
            name,
            "wake",
            format_args!(
                "\"agent\":\"{}\",\"activity\":\"{}\",\"target\":\"{}\",\"events\":[\"{}\"],\"latency_ns\":\"{latency}\"",
                id(&owner),
                id(&activity),
                id(&input.events[0].source),
                id(&input.events[0].id)
            ),
        );
    }
    let missed = subscribers
        .keys()
        .filter(|agent| !actual.contains(*agent))
        .count();
    let end_stats = pager.paging_totals().expect("paging counters");
    trace(
        r,
        name,
        "summary",
        format_args!(
            "\"resident_before\":{before},\"resident_after\":{after},\"image_bytes_after\":{images_after},\"false_wakes\":{extra},\"missed_wakes\":{missed},\"evictions\":{},\"eviction_ns\":\"{}\",\"loads\":{},\"load_ns\":\"{}\",\"max_wake_ns\":\"{max_latency}\"",
            end_stats.evictions - stats.evictions,
            end_stats.eviction_ns - stats.eviction_ns,
            end_stats.loads - stats.loads,
            end_stats.load_ns - stats.load_ns
        ),
    );
    assert_eq!((extra, missed), (0, 0));
    assert_eq!(end_stats.loads - stats.loads, subscribers.len() as u64);
    end(r, name);
}
