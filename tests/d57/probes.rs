use agent_assembly::Registry;
use agent_base::machine::print;
use alloc::{sync::Arc, vec};
use iface_activity::{Activities, State, WaitCondition};
use iface_environment::{Environments, Region, Target, TargetKind};
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_kernel::Value;
use iface_object::{ObjectData, ObjectError, ObjectId, ObjectStore, Objects};
use iface_stream::{Edit, Exit, ProgramStreams};
use stream::{InstalledStreamRuntime as Streams, Progress};

#[path = "swap.rs"]
mod swap;
#[path = "gateway_census.rs"]
mod gateway_census;

pub(super) fn install(r: &mut Registry) {
    r.provide(linux_guest_probes::MissingBindingObserver(|r, path, round| {
        if path != "/d57-check" { return false; }
        let phase = ["before", "1", "2", "3"][*round];
        let waited = *round * 1000;
        *round += 1;
        let results = r.require::<Arc<dyn ObjectStore>>().list("linux-result").unwrap().len();
        print(format_args!("d57 checkpoint linux-process {phase}\nd57 workload {{\"waited\":{waited},\"results\":{results}}}\n"));
        r.run("d57-heap-usage");
        r.run("d55-activity-usage");
        true
    }));
    gateway_census::install(r);
    r.scenario("test-d57-wake", wake);
    r.scenario("test-d57-gateway", gateway);
    r.scenario("d57-gateway-reclaim", gateway_reclaim);
    r.scenario("test-d57-page", page);
    r.scenario("test-d57-linux", linux);
    r.scenario("test-d57-swap", swap::run);
    r.scenario("test-d57-depth", depth);
}

fn begin(r: &Registry, name: &str, counters: &[&str]) {
    // Fail at the real registry lookup before starting a long workload.
    for entry in counters {
        r.run(entry);
    }
    print(format_args!("d57 begin {name}\n"));
}

fn wake(r: &Registry) {
    begin(
        r,
        "wake-windows",
        &["d57-store-usage", "d57-heap-usage", "d55-activity-usage"],
    );
    runtime_scenarios::bench_q2::observe_windows(r, 5, |r, round, agents, groups, fanout, wakes| {
        print(format_args!("d57 checkpoint wake-windows {round}\nd57 workload {{\"agents\":{agents},\"groups\":{groups},\"fanout\":{fanout},\"wakes\":{wakes}}}\n"));
        r.run("d57-heap-usage");
        r.run("d55-activity-usage");
        r.run("d57-store-usage");
    });
    print(format_args!("d57 wake-windows: ok\n"));
}

fn gateway(r: &Registry) {
    begin(
        r,
        "gateway-batches",
        &["d57-store-usage", "d57-heap-usage", "d55-activity-usage"],
    );
    r.run("m4-demo");
    print(format_args!("d57 gateway-batches: ok\n"));
}

// Sample only resident allocations here. Inspecting each Agent's logical
// context between reclaim and these counters would fault cold images back in.
fn gateway_footprint(r: &Registry, phase: &str) {
    let heap = r
        .require::<Arc<dyn iface_platform::MemoryAccounting>>()
        .snapshot()
        .heap_allocated_bytes;
    let (store, blocks) = r.require::<Arc<objstore::MemoryStore<agent_base::sync::ThreadLock<objstore::MemoryState>>>>()
        .usage_with_block_count("context");
    let context = store
        .by_kind
        .iter()
        .find(|row| row.kind == "context")
        .expect("gateway has a role context");
    print(format_args!(
        "d57 {phase}-reclaim {{\"heap_bytes\":{heap},\"store_bytes\":{},\"store_versions\":{},\"store_blocks\":{},\"context_blocks\":{},\"context_block_bytes\":{}}}\n",
        store.bytes, store.versions, store.blocks, blocks, context.block_bytes
    ));
}

fn gateway_reclaim(r: &Registry) {
    gateway_footprint(r, "before");
    let runtime = r.require::<Arc<agent_runtime::Runtime>>();
    drop(runtime.reclaim(0, 0).expect("D57 idle gateway reclaim"));
    gateway_footprint(r, "after");
}

fn linux(r: &Registry) {
    begin(
        r,
        "linux-process",
        &["d57-heap-usage", "d55-activity-usage"],
    );
    r.run("linux-compat");
    print(format_args!("d57 linux-process: ok\n"));
}

// A single claim stays on the test carrier until the step yields.
fn step(streams: &Streams, acts: &dyn Activities, id: &ObjectId) -> Progress {
    let progress = streams.step(id).unwrap();
    if matches!(progress, Progress::Yielded) {
        assert_eq!(acts.next(0).unwrap().id, *id);
    }
    progress
}

fn page(r: &Registry) {
    begin(r, "stream-page", &["d57-heap-usage"]);
    let _claims = crate::manual_fixture(r);
    let owner = crate::member(r, "d57-page-owner");
    let envs = r.require::<Arc<dyn Environments>>();
    let streams = r.require::<Arc<Streams>>();
    let batch = streams.open_submission_batch().unwrap();
    let acts = r.require::<Arc<dyn Activities>>();
    let store = r.require::<Arc<dyn ObjectStore>>();
    let env = envs.create().unwrap();
    let slot = envs
        .declare(&env, "page", TargetKind::Region, None)
        .unwrap();
    let region = r
        .require::<Arc<dyn Objects>>()
        .create(
            "environment-region",
            ObjectData {
                bytes: vec![0; 4096],
                references: vec![],
            },
        )
        .unwrap()
        .id;
    envs.bind(
        &env,
        slot,
        Target::Region(Region {
            object: region.clone(),
            offset: 0,
            length: 4096,
        }),
    )
    .unwrap();
    envs.save(&env).unwrap();
    let fragment = streams.submit_scoped(&batch, ".entry e\n.exit next\ne:\nmov r8,[page+0]\nmov r9,1\nadd r8,r9\nmov [page+0],r8\nexit next", &env).unwrap().hash;
    let flow = streams.create(fragment, &env).unwrap();
    streams
        .edit(
            &flow,
            Edit::Redirect {
                edge: Exit {
                    fragment,
                    number: 0,
                },
                target: fragment,
            },
        )
        .unwrap();
    let id = streams.start(&flow, &env, &owner, None).unwrap();
    assert_eq!(acts.next(0).unwrap().id, id);
    let first = store.latest_version(&region).unwrap();
    for expected in [1u64, 100, 1000, 10000] {
        while store.latest_version(&region).unwrap() < first + expected {
            let p = step(streams, acts.as_ref(), &id);
            assert!(
                !matches!(p, Progress::Ended | Progress::Waiting),
                "page loop stopped"
            );
        }
        let latest = store.latest_version(&region).unwrap();
        assert_eq!(latest, first + expected);
        let mut word = [0; 8];
        envs.read_region(&env, slot, 0, &mut word).unwrap();
        let mut versions = 0;
        for revision in 1..=latest {
            match store.read(&region, Some(revision)) {
                Ok(_) => versions += 1,
                Err(ObjectError::NotFound) => (),
                Err(e) => panic!("read page revision {revision}: {e:?}"),
            }
        }
        print(format_args!(
            "d57 checkpoint stream-page {expected}\nd57 workload {{\"region\":\"{region}\",\"initial_revision\":{first},\"value\":{},\"revision\":{latest},\"versions\":{versions}}}\n",
            u64::from_le_bytes(word)
        ));
        r.run("d57-heap-usage");
    }
    print(format_args!("d57 stream-page: ok\n"));
}

fn depth(r: &Registry) {
    begin(r, "stream-depth", &[]);
    let _claims = crate::manual_fixture(r);
    let owner = crate::member(r, "d57-stack-owner");
    let acts = r.require::<Arc<dyn Activities>>();
    let events = r.require::<Arc<dyn Events>>();
    let env = r.require::<Arc<dyn Environments>>().create().unwrap();
    let streams = r.require::<Arc<Streams>>();
    let batch = streams.open_submission_batch().unwrap();
    let frag = streams
        .submit_scoped(
            &batch,
            ".entry e\n.exit child\n.exit next\ne:\ncall.edge child,next",
            &env,
        )
        .unwrap()
        .hash;
    let flow = streams.create(frag, &env).unwrap();
    streams
        .edit(
            &flow,
            Edit::Redirect {
                edge: Exit {
                    fragment: frag,
                    number: 0,
                },
                target: frag,
            },
        )
        .unwrap();
    events
        .subscribe(Subscription {
            id: ObjectId {
                kind: "subscription".into(),
                random: 57,
            },
            owner: owner.clone(),
            delivery: Delivery::Inbox,
            coalesce: false,
            filter: Filter {
                kind: Some("stream.fault".into()),
                scope: ObjectScope::Source(flow.clone()),
                attributes: vec![],
                semantic: None,
            },
        })
        .unwrap();
    let id = streams.start(&flow, &env, &owner, None).unwrap();
    assert_eq!(acts.next(0).unwrap().id, id);
    // Step at fragment boundaries. An old kernel returns a bounded failed observation.
    for _ in 0..4096 {
        if matches!(
            step(streams, acts.as_ref(), &id),
            Progress::Waiting | Progress::Ended
        ) {
            break;
        }
    }
    let paused = acts.get(&id).unwrap().state
        == State::Waiting(WaitCondition::StreamFault {
            activity: id.clone(),
        });
    let faults = events.drain(&owner, Delivery::Inbox, 64);
    let matching: alloc::vec::Vec<_> = faults
        .iter()
        .filter(|e| e.kind == "stream.fault" && e.source == flow && e.related.contains(&id))
        .collect();
    let reason = matching
        .first()
        .and_then(|event| match &event.content {
            Value::Text(reason) => Some(reason.as_str()),
            _ => None,
        })
        .unwrap_or("");
    let heartbeat = streams
        .submit_scoped(&batch, ".entry e\ne:\nmov r8,42\nret", &env)
        .unwrap()
        .hash;
    let other = streams.create(heartbeat, &env).unwrap();
    let other = streams.start(&other, &env, &owner, None).unwrap();
    assert_eq!(acts.next(0).unwrap().id, other);
    assert_eq!(streams.drive(&other).unwrap(), Progress::Ended);
    let value = streams.read_frame(&other).unwrap().registers[0];
    print(format_args!(
        "d57 checkpoint stream-depth fault\nd57 workload {}\nd57 stream-depth: ok\n",
        serde_json::json!({"paused":paused,"faults":matching.len(),"reason":reason,"heartbeat":value})
    ));
}
