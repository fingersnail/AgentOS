use agent_assembly::{Registry, RunUntilIdle};
use alloc::{format, sync::Arc, vec::Vec};
use iface_context::{Contexts, SegmentKind};
use iface_object::ObjectStore;
use iface_platform::{Carriers, Clock};
use iface_serial::SerialDevice;

fn trace(r: &Registry, scene: &str, kind: &str, fields: core::fmt::Arguments<'_>) {
    let now = r.require::<Arc<dyn Clock>>().now_ns();
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            format!("m2 {scene} {{\"kind\":\"{kind}\",\"time_ns\":\"{now}\",{fields}}}\n")
                .as_bytes(),
        )
        .expect("scene trace");
}
fn end(r: &Registry, scene: &str) {
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("m2 {scene} end\n").as_bytes())
        .unwrap();
}

pub(super) fn context_snapshot_burst(r: &Registry) {
    use iface_context::Part;
    use iface_object::{ObjectError, Objects};

    let contexts = r.require::<Arc<dyn Contexts>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let store = r.require::<Arc<dyn ObjectStore>>();
    let carriers = r.require::<Arc<dyn Carriers>>();
    let id = contexts.create(SegmentKind::User).unwrap();
    contexts
        .append(&id, Part::Text("snapshot burst".into()))
        .unwrap();
    let hash = contexts.seal(&id, SegmentKind::Model).unwrap();
    let last = contexts.snapshot_pinned(&id).unwrap();

    let mut batches = Vec::new();
    for _ in 0..16 {
        let mut pins = Vec::new();
        for _ in 0..8 {
            pins.push(contexts.snapshot_pinned(&id).unwrap());
        }
        batches.push(pins);
    }
    let clock = r.require::<Arc<dyn Clock>>();
    let start = clock.now_ns();
    for (i, pins) in batches.into_iter().enumerate() {
        carriers
            .dispatch_any(i as u32 % r.require::<iface_system_agent::SystemServices>().cpus, alloc::boxed::Box::new(move || drop(pins)))
            .unwrap();
    }
    (r.require::<RunUntilIdle>().0)();
    let elapsed = clock.now_ns() - start;
    objects.delete(&id).unwrap();
    assert!(
        store.get_block(hash).is_ok(),
        "remaining snapshot lost its sealed segment"
    );
    drop(last);
    assert_eq!(store.get_block(hash), Err(ObjectError::NotFound));
    let scene = "context-snapshot-burst";
    trace(r, scene, "released", format_args!("\"readers\":128,\"elapsed_ns\":{elapsed}"));
    end(r, scene);
}
