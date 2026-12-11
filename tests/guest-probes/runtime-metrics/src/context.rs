use super::{Registry, Samples, StorageTraffic};
use alloc::{format, sync::Arc, vec};
use core::sync::atomic::Ordering::Relaxed;
use iface_context::{ByteEstimate, Contexts, OpenSegment, Part, SegmentKind};
use iface_object::Objects;
use iface_platform::Clock;

pub(super) fn run(r: &Registry) {
    let mut samples = Samples::new(r);
    let contexts = r.require::<Arc<dyn Contexts>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let traffic = r.require::<Arc<StorageTraffic>>();
    let first = contexts.create(SegmentKind::System).unwrap();
    contexts
        .append(&first, Part::Text("Summarize the observations.".into()))
        .unwrap();
    contexts.seal(&first, SegmentKind::User).unwrap();
    let last = contexts.fork(&first).unwrap();
    let history = (1..100)
        .flat_map(|i| {
            [
                OpenSegment {
                    kind: SegmentKind::User,
                    parts: vec![Part::Text(format!("Inspect observation {i}."))],
                },
                OpenSegment {
                    kind: SegmentKind::Model,
                    parts: vec![Part::Text(format!("Reviewed observation {i}."))],
                },
            ]
        })
        .collect::<alloc::vec::Vec<_>>();
    contexts.append_history(&last, &history).unwrap();
    // Warm the sealed history as prior turns would have. Each measured turn
    // gets a new open input, exact revision and independently assembled view.
    let before = traffic.sealed_reads.load(Relaxed);
    for base in [&first, &last] {
        contexts
            .assemble(base, usize::MAX, 0, &ByteEstimate)
            .unwrap();
    }
    assert!(traffic.sealed_reads.load(Relaxed) > before);
    for n in 0..samples.count {
        let mut elapsed = [0; 2];
        let mut reads = 0;
        for i in [n % 2, 1 - n % 2] {
            let base = [&first, &last][i];
            let turn = contexts.fork(base).unwrap();
            contexts
                .append(&turn, Part::Text(format!("Current observation {n}.")))
                .unwrap();
            let before = traffic.sealed_reads.load(Relaxed);
            let start = clock.now_ns();
            let view = contexts
                .assemble(&turn, usize::MAX, 0, &ByteEstimate)
                .unwrap();
            elapsed[i] = clock.now_ns() - start;
            reads += traffic.sealed_reads.load(Relaxed) - before;
            assert_eq!(view.view.segments.len(), [2, 200][i]);
            objects.delete(&turn).unwrap();
        }
        samples.push([elapsed[1], elapsed[0], reads]);
    }
    samples.finish("m8-context");
}
