use super::begin;
use agent_assembly::Registry;
use agent_base::{
    machine::print,
    sha256::{Digest, Sha256},
};
use agent_runtime::Runtime;
use alloc::{format, sync::Arc, vec::Vec};
use iface_activity::Activities;
use iface_context::{Contexts, Part, Segment};
use iface_kernel::Value;
use iface_object::{AgentPaging, ObjectRecord, ReferenceKind};
use iface_platform::BootFiles;

fn digest(row: &ObjectRecord) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(row.revision.id.random.to_le_bytes());
    hash.update(row.revision.id.kind.as_bytes());
    hash.update(row.revision.version.to_le_bytes());
    hash.update(row.data.bytes.len().to_le_bytes());
    hash.update(&row.data.bytes);
    for reference in &row.data.references {
        hash.update([u8::from(reference.kind == ReferenceKind::Strong)]);
        hash.update(reference.target.random.to_le_bytes());
        hash.update(reference.target.kind.len().to_le_bytes());
        hash.update(reference.target.kind.as_bytes());
    }
    hash.finalize().into()
}

fn context_payload(contexts: &dyn Contexts, row: &ObjectRecord, index: usize) -> usize {
    let snapshot = contexts.snapshot(&row.revision.id).unwrap();
    let expected = Part::Text(format!("{index:04x}").repeat(16384));
    assert!(
        snapshot
            .segments
            .iter()
            .any(|s| matches!(&s.segment, Segment::Open(tail) if tail.parts.contains(&expected))),
        "owner {index}: restored open context content"
    );
    snapshot.bytes().max(row.data.bytes.len())
}

fn sample(r: &Registry, name: &str, phase: &str, work: serde_json::Value) {
    print(format_args!(
        "d57 checkpoint {name} {phase}\nd57 workload {work}\n"
    ));
    if name == "swap-release" {
        r.run("d57-heap-usage");
    }
    r.run("d55-swap-usage");
}

pub(super) fn run(r: &Registry) {
    let name =
        core::str::from_utf8(r.require::<Arc<dyn BootFiles>>().get("d57-mode").unwrap()).unwrap();
    let counters: &[&str] = if name == "swap-release" {
        &["d57-heap-usage", "d55-swap-usage"]
    } else {
        &["d55-swap-usage"]
    };
    begin(r, name, counters);
    let _claims = crate::manual_fixture(r);
    let rt = r.require::<Arc<Runtime>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let acts = r.require::<Arc<dyn Activities>>();
    let controller = crate::member(r, "d57-control");
    let _keep = rt.image(&controller).unwrap();
    let owners: Vec<_> = (0..16)
        .map(|i| {
            let owner = crate::member(r, &format!("d57-sleep-{i}"));
            let ctx = rt.description(&owner).unwrap().context;
            // Inline open-context bytes belong to the measured working set.
            contexts
                .append(&ctx, Part::Text(format!("{i:04x}").repeat(16384)))
                .unwrap();
            owner
        })
        .collect();
    let pins: Vec<_> = owners.iter().map(|o| rt.image(o).unwrap()).collect();
    rt.reclaim(0, 0).unwrap(); // settle unrelated owners while the cohort is pinned
    let mut image_bytes = 0;
    let mut context_bytes = 0;
    let hashes: Vec<_> = pins
        .iter()
        .enumerate()
        .map(|(index, image)| {
            image_bytes += image.agent.data.bytes.len();
            context_bytes += context_payload(contexts.as_ref(), &image.context, index);
            (digest(&image.agent), digest(&image.context))
        })
        .collect();
    drop(pins);
    let resident = || {
        owners
            .iter()
            .filter(|o| pager.resident_bytes(o) > 0)
            .count()
    };
    let charged: usize = owners.iter().map(|o| pager.resident_bytes(o)).sum();
    sample(
        r,
        name,
        "warm",
        serde_json::json!({"agents":16,"resident":resident(),"image_bytes":image_bytes,"context_bytes":context_bytes,"resident_bytes":charged}),
    );
    let evictions = rt.reclaim(0, 0).unwrap();
    let evicted = evictions
        .iter()
        .filter(|e| owners.contains(&e.agent))
        .count();
    drop(evictions);
    sample(
        r,
        name,
        "idle",
        serde_json::json!({"agents":16,"resident":resident(),"evicted":evicted}),
    );
    let mut verified = 0;
    for (index, (owner, expected)) in owners.iter().zip(hashes).enumerate() {
        rt.send(&controller, owner, None, Value::Unit).unwrap();
        let id = rt.wake_one().unwrap().unwrap();
        let task = acts.next(0).unwrap();
        assert_eq!((&task.id, &task.start.agent), (&id, owner));
        let image = rt.image(owner).unwrap();
        assert_eq!((digest(&image.agent), digest(&image.context)), expected);
        context_payload(contexts.as_ref(), &image.context, index);
        drop(image);
        rt.run_step(&id).unwrap();
        verified += 1;
    }
    sample(
        r,
        name,
        "awake",
        serde_json::json!({"agents":16,"verified":verified}),
    );
    print(format_args!("d57 {name}: ok\n"));
}
