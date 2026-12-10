use iface_context::{Contexts, OpenSegment, Part, Segment, SegmentKind};

fn text(value: &str) -> Part {
    Part::Text(value.into())
}

pub fn fork_and_stable_prefix(contexts: &dyn Contexts) {
    let parent = contexts.create(SegmentKind::System).unwrap();
    contexts.append(&parent, text("统计规则")).unwrap();
    let system = contexts.seal(&parent, SegmentKind::User).unwrap();
    contexts.append(&parent, text("同一输入")).unwrap();
    let user = contexts.seal(&parent, SegmentKind::Model).unwrap();
    contexts.append(&parent, text("开始")).unwrap();
    let child = contexts.fork(&parent).unwrap();
    assert_ne!(parent, child);
    let original = contexts.view(&parent, &[0, 1, 2]).unwrap().segments;
    assert_eq!(
        contexts.view(&child, &[0, 1, 2]).unwrap().segments,
        original
    );
    let prefix = [
        Segment::Sealed {
            kind: SegmentKind::System,
            hash: system,
        },
        Segment::Sealed {
            kind: SegmentKind::User,
            hash: user,
        },
    ];
    assert_eq!(&original[..2], &prefix);
    contexts.append(&child, text("副本")).unwrap();
    contexts.append(&parent, text("主本")).unwrap();
    for (id, suffix) in [(&parent, "主本"), (&child, "副本")] {
        let view = contexts.view(id, &[0, 1, 2]).unwrap();
        assert_eq!(view.context, *id);
        assert_eq!(view.stable_prefix_len(), 2);
        assert_eq!(
            contexts.view(id, &[0, 2, 1]).unwrap().stable_prefix_len(),
            1
        );
        assert_eq!(&view.segments[..2], &prefix);
        assert_eq!(
            view.segments[2..],
            [Segment::Open(OpenSegment {
                kind: SegmentKind::Model,
                parts: vec![text("开始"), text(suffix)],
            })]
        );
        assert_eq!(
            contexts.view(id, &[1, 0]).unwrap().segments,
            [prefix[1].clone(), prefix[0].clone()]
        );
    }
    assert_eq!(
        contexts.resolve(system).unwrap(),
        OpenSegment {
            kind: SegmentKind::System,
            parts: vec![text("统计规则")]
        }
    );
    assert_eq!(
        contexts.resolve(user).unwrap(),
        OpenSegment {
            kind: SegmentKind::User,
            parts: vec![text("同一输入")]
        }
    );
}
