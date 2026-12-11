use agent_assembly::Registry;
use agent_base::machine::print;
use agent_runtime::Runtime;
use alloc::{format, sync::Arc, vec::Vec};
use iface_activity::Activities;
use iface_context::{Contexts, Part, SegmentKind};
use iface_kernel::Value;
use iface_object::AgentPaging;
use iface_platform::{BootFiles, Clock};

fn evictions(pager: &dyn AgentPaging) -> u64 {
    pager.paging_totals().expect("paging counters").evictions
}

pub fn publish(r: &Registry) {
    let file = r
        .require::<Arc<dyn BootFiles>>()
        .get("d55-workload")
        .unwrap();
    let mode = core::str::from_utf8(file).unwrap().trim();
    let clock = r.require::<Arc<dyn Clock>>();
    let pager = r.require::<Arc<dyn AgentPaging>>().as_ref();
    let before = evictions(pager);
    let begin = clock.now_ns();
    match mode {
        "object" => super::d53_storage::manifest(r, 256),
        "stream" => super::sessions::run(r),
        "harness" => r.run("harness-model"),
        _ => panic!("unknown D55 workload"),
    }
    let end = clock.now_ns();
    let evictions = evictions(pager) - before;
    print(format_args!(
        "d55 publish {mode} {begin} {end} {evictions}\n"
    ));
}

pub fn memory(r: &Registry) {
    let pager = r.require::<Arc<dyn AgentPaging>>().as_ref();
    let before = evictions(pager);
    r.run("bench-q1-trace");
    let outs = evictions(pager) - before;
    print(format_args!("d55 trace swap_outs={outs}\n"));
}

pub fn resident(r: &Registry) {
    let rt = r.require::<Arc<Runtime>>();
    let pager = r.require::<Arc<dyn AgentPaging>>().as_ref();
    let before = evictions(pager);
    let owners: Vec<_> = (0..16)
        .map(|i| super::member(r, &format!("d55-idle-{i}")))
        .collect();
    for owner in &owners {
        drop(rt.image(owner).unwrap());
        assert!(pager.resident_bytes(owner) > 0);
    }
    rt.reclaim(0, 0).unwrap();
    let live = owners
        .iter()
        .filter(|id| pager.resident_bytes(id) > 0)
        .count();
    let outs = evictions(pager) - before;
    print(format_args!(
        "d55 resident {} {live} {outs}\n",
        owners.len()
    ));
}

fn usage(r: &Registry, round: usize, phase: &str) {
    print(format_args!("d55 checkpoint {round} {phase}\n"));
    r.run("d55-swap-usage");
}

pub fn swap(r: &Registry) {
    let _claims = super::manual_fixture(r);
    let rt = r.require::<Arc<Runtime>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let acts = r.require::<Arc<dyn Activities>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let sender = super::member(r, "d55-controller");
    // Keep the controller image warm across each census so only this cohort changes.
    let _controller = rt.image(&sender).unwrap();
    let owners: Vec<_> = (0..16)
        .map(|i| super::member(r, &format!("d55-swap-{i}")))
        .collect();
    let mut contexts_before = Vec::new();
    for (i, owner) in owners.iter().enumerate() {
        let id = rt.description(owner).unwrap().context;
        let payload = format!("D55 owner {i}: {}", "abcdefgh".repeat(256));
        contexts.append(&id, Part::Text(payload.clone())).unwrap();
        let hash = contexts.seal(&id, SegmentKind::User).unwrap();
        contexts_before.push((hash, payload));
        drop(rt.image(owner).unwrap());
    }
    // Settle unrelated idle owners before sampling the allocator baseline.
    let warm: Vec<_> = owners
        .iter()
        .map(|owner| rt.image(owner).unwrap())
        .collect();
    rt.reclaim(0, 0).unwrap();
    usage(r, 0, "baseline");
    drop(warm);
    for round in 1..=4 {
        let mut expected = Vec::new();
        for owner in &owners {
            let image = rt.image(owner).unwrap();
            expected.push((image.agent.clone(), image.context.clone()));
        }
        rt.reclaim(0, 0).unwrap();
        assert!(owners.iter().all(|id| pager.resident_bytes(id) == 0));
        usage(r, round, "cold");
        if round == 4 {
            for owner in &owners {
                rt.delete(owner).unwrap();
            }
            rt.reap_deleted().unwrap();
            usage(r, round, "deleted");
            break;
        }
        for (i, owner) in owners.iter().enumerate() {
            let image = rt.image(owner).unwrap();
            assert_eq!(
                (&image.agent, &image.context),
                (&expected[i].0, &expected[i].1)
            );
            let (hash, payload) = &contexts_before[i];
            assert_eq!(
                contexts.resolve(*hash).unwrap().parts,
                [Part::Text(payload.clone())]
            );
            drop(image);
            rt.send(&sender, owner, None, Value::Unit).unwrap();
            let activity = rt.wake_one().unwrap().unwrap();
            let next = acts.next(0).unwrap();
            assert_eq!((&next.id, &next.start.agent), (&activity, owner));
            rt.run_step(&activity).unwrap();
            print(format_args!("d55 restored {round} {i}\n"));
        }
        usage(r, round, "awake");
    }
    print(format_args!("d55 swap: ok\n"));
}
