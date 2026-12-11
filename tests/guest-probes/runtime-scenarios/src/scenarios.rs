use agent_assembly::{Registry, RunUntilIdle};
use agent_runtime::Runtime;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use iface_activity::Activities;
use iface_context::{Contexts, SegmentKind};
use iface_object::{ObjectId, ObjectStore, ObjectVersion};
use iface_platform::{Carriers, Clock, MemoryAccounting};
use iface_program::Programs;
use iface_serial::SerialDevice;

pub(super) fn environment(r: &Registry) -> ObjectId {
    super::bind_environments(r)
        .expect("mount environments")
        .create()
        .expect("create environment")
}
pub(super) fn echo(r: &Registry) {
    let _claims = ManualClaims::new(r);
    let scene = crate::echo::Scenario {
        activities: r.require::<Arc<dyn Activities>>().clone(),
        programs: r.require::<Arc<dyn Programs>>().as_ref(),
        context: r
            .require::<Arc<dyn Contexts>>()
            .create(SegmentKind::System)
            .unwrap(),
        environment: environment(r),
        carriers: r.require::<Arc<dyn Carriers>>().as_ref(),
        cpu: 0,
        serial: r.require::<Arc<dyn SerialDevice>>().as_ref(),
        payload: "echo from A",
    };
    crate::echo::run(
        r.require::<Arc<Runtime>>(),
        scene,
        r.require::<RunUntilIdle>().0,
    )
    .expect("echo activity");
}
/// A step-driven scenario owns both wake admission and each subsequent activity claim.
pub(super) struct ManualClaims<'a>(&'a dyn Activities, bool);
impl<'a> ManualClaims<'a> {
    pub(super) fn new(r: &'a Registry) -> Self {
        let activities = r.require::<Arc<dyn Activities>>().as_ref();
        Self(activities, activities.set_manual_claims(true))
    }
}
impl Drop for ManualClaims<'_> {
    fn drop(&mut self) {
        self.0.set_manual_claims(self.1);
    }
}
pub(super) fn id(id: &ObjectId) -> String {
    format!("{:032x}", id.random)
}
pub(super) fn trace(r: &Registry, scene: &str, kind: &str, fields: core::fmt::Arguments<'_>) {
    let now = r.require::<Arc<dyn Clock>>().now_ns();
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!("m2 {scene} {{\"kind\":\"{kind}\",\"time_ns\":\"{now}\",{fields}}}\n")
                .as_bytes(),
        )
        .expect("scene trace");
}
pub(super) fn end(r: &Registry, scene: &str) {
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("m2 {scene} end\n").as_bytes())
        .unwrap();
}

pub(super) fn d55_activity_usage(r: &Registry) {
    let usage = r
        .require::<Arc<dyn Activities>>()
        .activity_usage()
        .expect("activity scheduler usage");
    let entries: Vec<_> = usage
        .entries
        .iter()
        .map(|entry| {
            let activity = &entry.activity;
            serde_json::json!({
                "id": format!("{:?}", activity.id),
                "agent": format!("{:?}", activity.start.agent),
                "program": format!("{:?}", activity.start.program),
                "parent": activity.start.parent.as_ref().map(|id| format!("{:?}", id)),
                "cause": activity.start.cause.as_ref().map(|id| format!("{:?}", id)),
                "state": format!("{:?}", activity.state),
                "category": entry.category.map(|category| format!("{category:?}")),
                "release_requested": entry.release_requested,
                "waiting_for_parent": entry.waiting_for_parent,
                "active_carriers": entry.active_carriers,
                "child_records": entry.child_records,
            })
        })
        .collect();
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!(
                "d55 activity-usage {{\"records\":{},\"children\":{},\"entries\":{}}}\n",
                usage.records,
                usage.children,
                serde_json::to_string(&entries).expect("activity usage JSON")
            )
            .as_bytes(),
        )
        .expect("activity usage output");
    end(r, "d55-activity-usage");
}

pub(super) fn d55_swap_usage(r: &Registry) {
    let used = r
        .get::<Arc<dyn iface_object::SwapStore>>()
        .map_or(0, |swap| swap.used_bytes());
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("d55 swap-usage {{\"used_bytes\":{used}}}\n").as_bytes())
        .expect("D55 swap usage output");
}

pub(super) fn d57_heap_usage(r: &Registry) {
    let used_bytes = r
        .require::<Arc<dyn MemoryAccounting>>()
        .snapshot()
        .heap_allocated_bytes;
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("d57 heap-usage {{\"used_bytes\":{used_bytes}}}\n").as_bytes())
        .expect("D57 heap usage output");
}

pub(super) fn d57_store_usage(r: &Registry) {
    let usage = r
        .require::<Arc<dyn ObjectStore>>()
        .store_usage()
        .expect("object store memory usage");
    let by_kind: Vec<_> = usage
        .by_kind
        .iter()
        .map(|kind| {
            serde_json::json!({
                "kind": kind.kind,
                "versions": kind.versions,
                "bytes": kind.bytes,
                "block_bytes": kind.block_bytes,
            })
        })
        .collect();
    let by_kind = serde_json::to_string(&by_kind).expect("store kind usage JSON");
    let context_owners = d57_context_owners(r);
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!(
                "d57 store-usage {{\"versions\":{},\"blocks\":{},\"block_bytes\":{},\"bytes\":{},\"by_kind\":{},\"contexts\":{}}}\n",
                usage.versions, usage.blocks, usage.block_bytes, usage.bytes, by_kind, context_owners
            )
            .as_bytes(),
        )
        .expect("D57 store usage output");
}

fn d57_context_owners(r: &Registry) -> String {
    use iface_activity::State;
    use iface_program::Entry;

    let store = r.require::<Arc<dyn ObjectStore>>();
    let programs = r.require::<Arc<dyn Programs>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let activity = r
        .require::<Arc<dyn Activities>>()
        .activity_usage()
        .expect("D57 activity ownership census");
    let mut owners = BTreeMap::<ObjectId, Vec<(String, String)>>::new();

    for revision in store.list("agent").unwrap_or_default() {
        let Ok(record) = store.read(&revision.id, None) else {
            continue;
        };
        let Some(program_ref) = record.data.references.first() else {
            continue;
        };
        let Some(context_ref) = record.data.references.get(1) else {
            continue;
        };
        let Some(version_bytes) = record.data.bytes.get(1..9) else {
            continue;
        };
        let Ok(version_bytes) = <[u8; 8]>::try_from(version_bytes) else {
            continue;
        };
        let program_version = u64::from_le_bytes(version_bytes);
        let program = programs.read(&ObjectVersion {
            id: program_ref.target.clone(),
            version: program_version,
        });
        let role = match program.map(|program| program.entry) {
            Ok(Entry::Builtin(name)) => name.strip_prefix("web.").unwrap_or(&name).to_string(),
            Ok(_) => "non-builtin".to_string(),
            Err(_) => "unknown".to_string(),
        };
        let records: Vec<_> = activity
            .entries
            .iter()
            .filter(|entry| entry.activity.start.agent == revision.id)
            .collect();
        let state = if records.iter().any(|entry| {
            entry.active_carriers != 0
                || matches!(
                    entry.activity.state,
                    State::Created | State::Ready | State::Running { .. }
                )
        }) {
            "active"
        } else if records
            .iter()
            .any(|entry| matches!(entry.activity.state, State::Ended(_)))
        {
            "just-finished"
        } else {
            "idle"
        };
        owners
            .entry(context_ref.target.clone())
            .or_default()
            .push((role, state.to_string()));
    }

    let mut groups = BTreeMap::<(String, String, String, String), (usize, usize, usize)>::new();
    let mut seen_context_groups = BTreeSet::new();
    let mut context_count = 0usize;
    let mut unowned_contexts = 0usize;
    let mut shared_contexts = 0usize;
    for revision in store.list("context").unwrap_or_default() {
        let id = revision.id;
        let Ok(usage) = contexts.context_usage(&id) else {
            continue;
        };
        context_count = context_count.saturating_add(1);
        let owner_rows = owners.get(&id).cloned().unwrap_or_default();
        if owner_rows.is_empty() {
            unowned_contexts = unowned_contexts.saturating_add(1);
        }
        let mut roles: Vec<_> = owner_rows.iter().map(|(role, _)| role.clone()).collect();
        roles.sort();
        roles.dedup();
        let role = match roles.as_slice() {
            [] => "unowned".to_string(),
            [role] => role.clone(),
            _ => {
                shared_contexts = shared_contexts.saturating_add(1);
                format!("shared:{}", roles.join("+"))
            }
        };
        let state = if owner_rows.is_empty() {
            "no-agent"
        } else if owner_rows.iter().any(|(_, state)| state == "active") {
            "active"
        } else if owner_rows.iter().any(|(_, state)| state == "just-finished") {
            "just-finished"
        } else {
            "idle"
        };
        for info in usage.segments {
            let mode = if info.sealed { "sealed" } else { "open" };
            let kind = match info.kind {
                SegmentKind::System => "system",
                SegmentKind::User => "user",
                SegmentKind::Model => "model",
                SegmentKind::Tool => "tool",
                SegmentKind::Reference => "reference",
            };
            let group = (
                role.clone(),
                state.to_string(),
                mode.to_string(),
                kind.to_string(),
            );
            let context_group = (
                id.clone(),
                group.0.clone(),
                group.1.clone(),
                group.2.clone(),
                group.3.clone(),
            );
            let (segments, bytes, contexts) = groups.entry(group).or_default();
            *segments = segments.saturating_add(1);
            *bytes = bytes.saturating_add(info.bytes);
            if seen_context_groups.insert(context_group) {
                *contexts = contexts.saturating_add(1);
            }
        }
    }
    let segments: Vec<_> = groups
        .into_iter()
        .map(|((role, state, mode, kind), (count, bytes, contexts))| {
            serde_json::json!({
                "role": role,
                "state": state,
                "mode": mode,
                "kind": kind,
                "segments": count,
                "bytes": bytes,
                "contexts": contexts,
            })
        })
        .collect();
    serde_json::to_string(&serde_json::json!({
        "context_objects": context_count,
        "unowned_contexts": unowned_contexts,
        "shared_contexts": shared_contexts,
        "segments": segments,
    }))
    .expect("D57 context ownership JSON")
}

pub(super) fn dispatch_smp(r: &Registry) {
    use crate::dispatch_smp::{Observation, Scene};
    use iface_activity::{Activities, EndState, ResumeState, Start, State, WaitCondition};
    let d = r.require::<Arc<dyn Activities>>().clone();
    let sample = Start {
        agent: ObjectId {
            kind: "scene".into(),
            random: 1,
        },
        program: ObjectVersion {
            id: ObjectId {
                kind: "builtin".into(),
                random: 2,
            },
            version: 1,
        },
        environment: environment(r),
        input: None,
        cause: None,
        parent: None,
        resume: ResumeState::System {
            step: 0,
            saved: Vec::new(),
        },
    };
    let scene = Scene {
        activities: d.clone(),
        carriers: r.require::<Arc<dyn Carriers>>().as_ref(),
        current_cpu: *r.require::<fn() -> u32>(),
    };
    let settle = r.require::<RunUntilIdle>().0;
    let name = "dispatch-smp";
    scene
        .run_observed_on(sample.clone(), crate::cpu_count(), settle, |o| match o {
            Observation::Dispatch(a, cpu) => trace(
                r,
                name,
                "dispatch",
                format_args!("\"activity\":\"{}\",\"cpu\":{cpu}", id(a)),
            ),
            Observation::Wait(a, on) => trace(
                r,
                name,
                "wait",
                format_args!("\"activity\":\"{}\",\"on\":\"{}\"", id(a), id(on)),
            ),
            Observation::Finished(a) => trace(
                r,
                name,
                "dependency-finished",
                format_args!("\"activity\":\"{}\"", id(a)),
            ),
            Observation::Released(a, on) => trace(
                r,
                name,
                "released",
                format_args!("\"activity\":\"{}\",\"on\":\"{}\"", id(a), id(on)),
            ),
        })
        .expect("hardware dispatch evidence");
    let clock = r.require::<Arc<dyn Clock>>();
    let timer = d.create(sample).unwrap();
    let active = d.next(0).unwrap();
    assert_eq!(active.id, timer);
    let deadline = clock.now_ns() + 3_000_000;
    d.wait(
        &timer,
        active.resume,
        WaitCondition::Timer {
            deadline_ns: deadline,
        },
    )
    .unwrap();
    // No call to next or signal while waiting. The hardware tick admits the
    // deferred carrier, which releases the timer wait even with an empty queue.
    while !matches!(d.get(&timer).unwrap().state, State::Ready) {
        settle();
        assert!(
            clock.now_ns() < deadline + 1_000_000_000,
            "timer interrupt did not release wait"
        );
        core::hint::spin_loop();
    }
    assert_eq!(d.next(0).unwrap().id, timer);
    d.finish(&timer, EndState::Completed(None)).unwrap();
    end(r, name);
}
