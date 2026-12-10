use std::collections::BTreeSet;

use iface_object::{
    ChangeKind, ObjectChange, ObjectData, ObjectError, ObjectId, Objects, Reference, ReferenceKind,
};

fn data(bytes: &[u8], references: Vec<Reference>) -> ObjectData {
    ObjectData {
        bytes: bytes.to_vec(),
        references,
    }
}

fn reference(target: &ObjectId, kind: ReferenceKind) -> Reference {
    Reference {
        target: target.clone(),
        kind,
    }
}

/// The assembly registers a mutable type and captures its ChangeSink notifications.
pub fn lifecycle(objects: &dyn Objects, kind: &str, changes: impl Fn() -> Vec<ObjectChange>) {
    let leaf = objects.create(kind, data(b"leaf", vec![])).unwrap();
    let child = objects
        .create(
            kind,
            data(b"child", vec![reference(&leaf.id, ReferenceKind::Strong)]),
        )
        .unwrap();
    let shared = objects.create(kind, data(b"shared", vec![])).unwrap();
    let refs = vec![
        reference(&child.id, ReferenceKind::Strong),
        reference(&shared.id, ReferenceKind::Ordinary),
    ];
    let parent = objects.create(kind, data(b"parent", refs.clone())).unwrap();
    let v2 = objects
        .update(&parent.id, data(b"v2", refs.clone()))
        .unwrap();
    let v3 = objects.update(&parent.id, data(b"v3", refs)).unwrap();
    assert!(parent.version < v2 && v2 < v3);
    let latest = objects.read(&parent.id, None).unwrap();
    assert_eq!(latest.revision.version, v3);
    assert_eq!(latest.data.bytes, b"v3");

    objects.delete(&parent.id).unwrap();
    for removed in [&parent.id, &child.id, &leaf.id] {
        assert_eq!(objects.read(removed, None), Err(ObjectError::NotFound));
    }
    assert_eq!(
        objects.read(&shared.id, None).unwrap().data.bytes,
        b"shared"
    );
    let again = objects.create(kind, data(b"parent", vec![])).unwrap();
    let all = [&leaf, &child, &shared, &parent, &again];
    let ids: BTreeSet<_> = all.iter().map(|v| &v.id).collect();
    assert_eq!(
        ids.len(),
        all.len(),
        "IDs must survive deletion without reuse"
    );
    let log = changes();
    // Order across different objects during cascade is unspecified.
    for created in all {
        assert_eq!(created.id.kind, kind);
        let history: Vec<_> = log.iter().filter(|c| c.revision.id == created.id).collect();
        let mut expected = vec![ChangeKind::Created];
        if created == &parent {
            expected.extend([ChangeKind::Updated, ChangeKind::Updated]);
        }
        if created == &parent || created == &child || created == &leaf {
            expected.push(ChangeKind::Deleted);
        }
        assert_eq!(history.iter().map(|c| c.kind).collect::<Vec<_>>(), expected);
        assert_eq!(history[0].revision, *created);
        if created == &parent {
            assert_eq!(
                (history[1].revision.version, history[2].revision.version),
                (v2, v3)
            );
        }
    }
}
