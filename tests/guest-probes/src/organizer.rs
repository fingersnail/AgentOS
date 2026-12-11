use agent_assembly::Registry;
use agent_organizer::{Organization, Policy};
use alloc::{format, sync::Arc};
use iface_context::{Contexts, Part, Segment, SegmentKind};
use iface_system_agent::SystemServices;
use iface_context::ByteEstimate;
use iface_serial::SerialDevice;

pub fn run(r: &Registry) {
    verify(r, false);
}

pub fn timer(r: &Registry) {
    verify(r, true);
}

fn verify(r: &Registry, periodic: bool) {
    let ctx = r.require::<Arc<dyn Contexts>>();
    let service = r.require::<Arc<Organization>>();
    let id = ctx.create(SegmentKind::System).unwrap();
    let source = "User requested 7 samples.";
    ctx.append(&id, Part::Text("policy".into())).unwrap();
    ctx.seal(&id, SegmentKind::User).unwrap();
    ctx.append(&id, Part::Text(source.into())).unwrap();
    let user = ctx.seal(&id, SegmentKind::Model).unwrap();
    service
        .watch(
            &id,
            Policy {
                segments: if periodic { usize::MAX } else { 6 },
                bytes: usize::MAX,
                cached_prefix: 2,
                period_ns: if periodic { 10_000_000 } else { 60_000_000_000 },
            },
        )
        .unwrap();
    let history = [
        "Long observation: seven samples were requested.",
        "Measured seven samples at noon.",
        "All seven samples passed validation.",
    ];
    for line in history {
        ctx.append(&id, Part::Text(line.into())).unwrap();
        ctx.seal(&id, SegmentKind::Model).unwrap();
    }
    let before = ctx.snapshot(&id).unwrap();
    let view = || {
        ctx.assemble(&id, "policy".len() + source.len(), 2, &ByteEstimate)
            .unwrap()
            .view
    };
    let prefix = view();
    let trace = &r.require::<SystemServices>().trace;
    let start = trace.now_ns();
    let after = loop {
        r.require::<SystemServices>().host.tick();
        let current = ctx.snapshot(&id).unwrap();
        if current.segments.len() < before.segments.len() {
            break current;
        }
        assert!(
            trace.now_ns() - start < 15_000_000_000,
            "organizer deadline"
        );
    };
    assert_eq!(after.segments.len(), 4);
    assert!(after.bytes() < before.bytes());
    assert_eq!(prefix, view());
    assert_eq!(prefix.stable_prefix_len(), 2);
    assert_eq!(
        ctx.resolve(user).unwrap().parts,
        [Part::Text(source.into())]
    );
    let hashes = ctx.originals(&id, 2).unwrap();
    assert_eq!(hashes.len(), 3);
    for (&hash, line) in hashes.iter().zip(history) {
        assert_eq!(ctx.resolve(hash).unwrap().parts, [Part::Text(line.into())]);
    }
    let Segment::Sealed { hash, .. } = after.segments[2].segment else {
        panic!("sealed summary")
    };
    let summary = ctx.resolve(hash).unwrap();
    assert_eq!(summary.parts, [Part::Text("Seven samples passed.".into())]);
    let elapsed = trace.now_ns() - start;
    let serial = r.require::<Arc<dyn SerialDevice>>();
    serial.write(format!("context-organize: segments={}->{} bytes={}->{} elapsed_ns={elapsed} stable_prefix={} originals={} user=readable summary=Seven samples passed.\n",
        before.segments.len(), after.segments.len(), before.bytes(), after.bytes(), prefix.stable_prefix_len(), hashes.len()).as_bytes()).unwrap();
    if periodic {
        serial
            .write(b"context-organize: timer=compressed\n")
            .unwrap();
    }
    serial.write(b"context-organize: ok\n").unwrap();
}
