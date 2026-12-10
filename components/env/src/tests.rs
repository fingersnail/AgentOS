extern crate std;

use alloc::{vec, vec::Vec};
use core::sync::atomic::Ordering;

use super::*;
use iface_environment::{
    Access, BindingMissing, EnvironmentError, Implementor, Interface, Parameter, Region, Signature,
    Target, TargetKind, ValueType,
};
use iface_kernel::Value;
use iface_object::{ContentHash, ObjectData, ObjectId, Objects};

mod component;
mod fixtures;
mod shared_files;
mod tools;
use fixtures::MemoryObjects;

std::thread_local! {
    pub(crate) static NEXT_SLOT_RESERVATION: core::cell::Cell<Option<usize>> = const { core::cell::Cell::new(None) };
}

fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}

fn region(object: &ObjectId, offset: u64, length: u64) -> Target {
    Target::Region(Region {
        object: object.clone(),
        offset,
        length,
    })
}

#[test]
fn image_mappings_keep_published_slots_and_their_original_backing_across_edits() {
    let mut table = BindingTable::default();
    let paths = ["/local", "/bin/a", "/bin/b", "/bin/c", "/bin/d", "/after"];
    let mount = iface_environment::TOOL_VOLUME_FILE_KIND;
    for (i, path) in paths.iter().enumerate() {
        let slot = table.declare(path, TargetKind::Region, Some(path)).unwrap();
        let kind = if (1..=4).contains(&i) { mount } else { "bytes" };
        table.bind(slot, region(&id(kind, i as u128), i as u64, i as u64)).unwrap();
    }
    table.share_volume(None).unwrap();
    let before = table.image_regions().unwrap();
    let replaced = table.find("/bin/b").unwrap();
    table.bind(replaced, region(&id("bytes", 20), 7, 0)).unwrap();
    let removed = table.find("/bin/c").unwrap();
    table.remove(removed).unwrap();
    table.boundary();
    let after = table.image_regions().unwrap();
    assert!(alloc::sync::Arc::ptr_eq(before.mounted.as_ref().unwrap(), after.mounted.as_ref().unwrap()));
    let values = |snapshot: &iface_environment::ImageRegionMappings| snapshot.entries()
        .map(|(s, r, i)| (s, r.object.random, r.offset, r.length, i)).collect::<Vec<_>>();
    assert_eq!(values(&before), vec![(0,0,0,0,None),(1,1,1,1,Some(0)),(2,2,2,2,Some(1)),
        (3,3,3,3,Some(2)),(4,4,4,4,Some(3)),(5,5,5,5,None)]);
    assert_eq!(values(&after), vec![(0,0,0,0,None),(1,1,1,1,Some(0)),(2,20,7,0,None),
        (4,4,4,4,Some(3)),(5,5,5,5,None)]);
}

#[test]
fn shared_volume_paths_follow_private_directory_renames_and_saved_removals() {
    use iface_environment::FileEntry;
    let mut parent = BindingTable::default();
    for (i, path) in ["/tools/a", "/tools/b"].iter().enumerate() {
        let slot = parent.declare(path, TargetKind::Region, Some(path)).unwrap();
        parent.bind(slot, region(&id(iface_environment::TOOL_VOLUME_FILE_KIND, i as u128), 0, 1)).unwrap();
    }
    let base = parent.share_volume(None).unwrap();
    let mut child = BindingTable::restore(parent.save(), Some(base.clone()));
    child.rename_path("/tools", "/moved", None).unwrap();
    child.unlink_file("/moved/a", None).unwrap();
    let other = child.declare("replacement", TargetKind::Region, Some("/tools/a")).unwrap();
    child.bind(other, region(&id("bytes", 99), 0, 1)).unwrap();
    let mut restored = BindingTable::restore(child.save(), Some(base));
    assert_eq!(restored.lookup_path("/tools/a"), FileEntry::File(restored.resolve(other).unwrap().clone()));
    assert_eq!(restored.lookup_path("/tools/b"), FileEntry::Absent);
    assert_eq!(restored.lookup_path("/moved/a"), FileEntry::Absent);
    assert!(matches!(restored.lookup_path("/moved/b"), FileEntry::File(_)));
    use iface_environment::DirectoryChild;
    let listed = restored.directory_children("/tools/").unwrap();
    let replacement = DirectoryChild::Binding(restored.resolve(other).unwrap().clone());
    assert_eq!(listed.len(), 1);
    assert_eq!(listed.get("a"), Some(&replacement));
    let moved = restored.directory_children("/moved/").unwrap();
    assert_eq!(moved.keys().map(|s| s.as_str()).collect::<Vec<_>>(), ["b"]);
    assert_eq!(restored.directory_children("/").unwrap().get("moved"), Some(&DirectoryChild::Directory));
    assert!(parent.directory_children("/moved/").unwrap().is_empty());
    assert!(matches!(parent.lookup_path("/tools/b"), FileEntry::File(_)));
    assert_eq!(parent.lookup_path("/moved"), FileEntry::Absent);
}

#[test]
fn borrowed_directory_entries_preserve_lexical_order_and_implied_directories() {
    let mut table = BindingTable::default();
    for path in ["/a", "/a.0", "/a-z", "/a/first", "/a/second", "/a0/z"] {
        table.declare(path, TargetKind::Region, Some(path)).unwrap();
    }
    let mut rows = Vec::new();
    table.visit_directory_children("/", &mut |name, binding| {
        rows.push((alloc::string::String::from(name), binding.is_some()));
        Ok(())
    }).unwrap();
    assert_eq!(rows, [("a", false), ("a-z", true), ("a.0", true), ("a0", false)].map(|(n, f)| (n.into(), f)));
}

#[test]
fn shared_volume_rows_keep_slot_order_and_private_edits() {
    let mount = || {
        let mut table = BindingTable::default();
        table.declare("before", TargetKind::Interface, None).unwrap();
        for (i, path) in ["/bin/a", "/bin/b"].into_iter().enumerate() {
            let slot = table.declare(path, TargetKind::Region, Some(path)).unwrap();
            table.bind(slot, region(&id(iface_environment::TOOL_VOLUME_FILE_KIND, i as u128), 0, 1)).unwrap();
        }
        table.declare("after", TargetKind::Interface, None).unwrap();
        table
    };
    let mut left = mount();
    let mut right = mount();
    let original = left.save();
    let base = left.share_volume(None).unwrap();
    assert!(alloc::sync::Arc::ptr_eq(&base, &right.share_volume(Some(&base)).unwrap()));
    assert_eq!(left.save(), original);
    let slot = left.find("/bin/a").unwrap();
    left.remove(slot).unwrap();
    left.boundary();
    assert!(left.resolve(slot).is_err());
    assert_eq!(right.find("/bin/a"), Ok(slot));
    assert_eq!(left.find("after"), Ok(3));
    assert_eq!(left.declare("new", TargetKind::Region, None), Ok(4));
    assert_eq!(right.save(), original);
    assert_eq!(BindingSnapshot::decode(&left.save().encode().unwrap()).unwrap(), left.save());
    let mut edited = original;
    let other_source = id(iface_environment::TOOL_VOLUME_FILE_KIND, 444);
    edited.entries[slot as usize].binding.target = region(&other_source, 0, 1);
    let restored = BindingTable::restore(edited.clone(), Some(base.clone()));
    assert_eq!(restored.save(), edited);
    assert_eq!(restored.indexed_targets().into_iter().collect::<Vec<_>>(), [other_source]);

    // A different name at the same slot makes the entire template inapplicable.
    edited.entries[slot as usize].binding.name = "another name".into();
    let restored = BindingTable::restore(edited.clone(), Some(base));
    assert_eq!(restored.find("another name"), Ok(slot));
    assert!(restored.find("/bin/a").is_err());
    assert_eq!(restored.save(), edited);
}

#[test]
fn filling_an_open_slot_can_extend_a_clean_reverse_index() {
    let mut table = BindingTable::default();
    let first = table.declare("first", TargetKind::Region, None).unwrap();
    let second = table.declare("second", TargetKind::Region, None).unwrap();
    let source = id("sample", 7);
    table.bind(first, region(&source, 0, 1)).unwrap();
    assert_eq!(table.take_added_slot(), Some(first));
    assert!(table.index_dirty);

    // Two changes before reconciliation must account for both slots.
    table.bind(second, region(&id("sample", 8), 0, 1)).unwrap();
    assert_eq!(table.take_added_slot(), None);
    assert_eq!(table.indexed_targets().len(), 2);
}

#[test]
fn declare_assigns_stable_typed_slots_and_an_optional_path() {
    let mut table = BindingTable::default();
    let input = table.declare("输入", TargetKind::Region, None).unwrap();
    assert_eq!(
        table.resolve(input).unwrap().target,
        Target::Open(TargetKind::Region)
    );
    assert_eq!(
        table.declare("输入", TargetKind::Region, Some("/in")),
        Ok(input)
    );
    assert_eq!(table.find("输入"), Ok(input));
    assert_eq!(
        table.declare("输入", TargetKind::Interface, None),
        Err(EnvironmentError::TypeMismatch)
    );
    assert_eq!(
        table.declare("other", TargetKind::Region, Some("/in")),
        Err(EnvironmentError::InvalidPath)
    );
    assert_eq!(
        table.declare("other", TargetKind::Region, Some("in")),
        Err(EnvironmentError::InvalidPath)
    );
    assert_eq!(table.find("other"), Err(EnvironmentError::Unknown));
    assert_ne!(
        input,
        table.declare("排序", TargetKind::Interface, None).unwrap()
    );
    assert_eq!(
        table.file_view().collect::<Vec<_>>(),
        vec![table.resolve(input).unwrap()]
    );
}

#[test]
fn builtin_edits_and_slot_numbers_are_private_to_each_environment() {
    let mut template = BindingTable::default();
    let slot = template.declare("kernel", TargetKind::Interface, None).unwrap();
    let signature = Signature { parameters: vec![], returns: vec![] };
    let kernel = Target::Interface(Interface {
        signature: signature.clone(),
        implementor: Implementor::Kernel { name: "kernel".into() },
    });
    template.bind(slot, kernel.clone()).unwrap();
    let slots = template.into_builtin_slots();
    let sibling = BindingTable::with_builtins(slots.clone());
    let mut table = BindingTable::with_builtins(slots);
    table.declare("kernel", TargetKind::Interface, Some("/k")).unwrap();
    let agent = id("agent", 8);
    let replacement = Target::Interface(Interface {
        signature,
        implementor: Implementor::Agent(agent.clone()),
    });
    table.bind(slot, replacement.clone()).unwrap();
    assert_eq!(table.resolve(slot).unwrap().target, replacement);
    assert!(table.indexed_targets().contains(&agent));
    table.boundary();
    let local = table.declare("local", TargetKind::Region, None).unwrap();
    assert_eq!(local, slot + 1);
    let saved = BindingSnapshot::decode(&table.save().encode().unwrap()).unwrap();
    for copy in [table.fork(), BindingTable::from_snapshot(saved)] {
        assert_eq!(copy.resolve(slot).unwrap().target, replacement);
        assert_eq!(copy.resolve(slot).unwrap().path.as_deref(), Some("/k"));
        assert_eq!(copy.find("local"), Ok(local));
    }
    table.remove(slot).unwrap();
    table.boundary();
    assert!(table.find("kernel").is_err());
    assert!(table.file_view().next().is_none());
    assert_eq!(table.declare("kernel", TargetKind::Interface, None), Ok(slot));
    assert_eq!(sibling.resolve(slot).unwrap().target, kernel);
    assert!(sibling.file_view().next().is_none());
    assert!(sibling.find("local").is_err());
    assert!(sibling.indexed_targets().is_empty());
}

#[test]
fn indexed_file_lookup_matches_the_published_file_view_across_a_boundary_and_restore() {
    use iface_environment::FileEntry;
    let mut table = BindingTable::default();
    let paths = ["/bin", "/bin-helper", "/bin/工具", "/bin/工具箱", "/data/x"];
    for path in paths {
        table.declare(path, TargetKind::Region, Some(path)).unwrap();
    }
    let compare = |table: &mut BindingTable| {
        for path in paths
            .into_iter()
            .chain(["", "/", "/bi", "/bin/", "/data", "/absent"])
        {
            assert_eq!(
                table.lookup_path(path),
                FileEntry::lookup(table.file_view(), path),
                "{path}"
            );
        }
    };
    for path in ["/bin/工具", "/bin/工具箱"] {
        table.remove(table.find(path).unwrap()).unwrap();
    }
    compare(&mut table);
    compare(&mut table.fork());
    assert!(matches!(table.lookup_path("/bin"), FileEntry::File(_)));
    table.boundary();
    assert!(matches!(table.lookup_path("/bin"), FileEntry::File(_)));
    compare(&mut table);
    let mut restored = BindingTable::from_snapshot(table.save());
    restored
        .declare("new", TargetKind::Region, Some("/bin/工具"))
        .unwrap();
    compare(&mut restored);
    assert_eq!(restored.lookup_path("/bin"), FileEntry::Directory);
}

#[test]
fn device_path_creation_respects_existing_bindings_and_survives_rename_and_save() {
    use iface_environment::FileEntry;
    let mut table = BindingTable::default();
    let interface = Interface {
        signature: Signature::new(vec![Parameter::new("length", ValueType::U64)], vec![ValueType::Bytes]),
        implementor: Implementor::Kernel { name: "linux.urandom".into() },
    };
    let old = table.declare("input", TargetKind::Region, Some("/dev/random")).unwrap();
    assert!(!table.bind_device("/dev/random", interface.clone()).unwrap().0);
    assert!(matches!(table.lookup_path("/dev/random"), FileEntry::File(b) if b.slot == old));
    assert!(table.bind_device("/dev/urandom", interface.clone()).unwrap().0);
    assert!(!table.bind_device("/dev/urandom", interface.clone()).unwrap().0);
    table.rename_path("/dev/urandom", "/dev/moved", None).unwrap();
    assert!(table.bind_device("/dev/urandom", interface.clone()).unwrap().0);
    let saved = BindingSnapshot::decode(&table.save().encode().unwrap()).unwrap();
    for mut child in [table.fork(), BindingTable::from_snapshot(saved)] {
        let FileEntry::File(a) = child.lookup_path("/dev/moved") else { panic!("missing renamed device") };
        let FileEntry::File(b) = child.lookup_path("/dev/urandom") else { panic!("missing new device") };
        assert_ne!(a.slot, b.slot);
        assert_eq!(a.target, Target::Interface(interface.clone()));
        assert_eq!(a.target, b.target);
        child.unlink_file("/dev/moved", None).unwrap();
        assert_eq!(child.lookup_path("/dev/moved"), FileEntry::Absent);
        assert!(matches!(table.lookup_path("/dev/moved"), FileEntry::File(_)));
    }
}

#[test]
fn all_interface_implementors_and_their_signatures_survive_save() {
    let mut table = BindingTable::default();
    let targets = [
        Implementor::Kernel { name: "read".into() },
        Implementor::Stream {
            flow: id("flow", 1),
            entry: ContentHash([3; 32]),
            environment: id("environment", 2),
        },
        Implementor::Agent(id("agent", 3)),
        Implementor::Device(id("device", 4)),
    ];
    let slot = table
        .declare("operation", TargetKind::Interface, None)
        .unwrap();
    for implementor in targets {
        let target = Target::Interface(Interface {
            signature: Signature {
                parameters: vec![Parameter {
                    name: "size".into(),
                    kind: ValueType::U64,
                }],
                returns: vec![ValueType::Bytes],
            },
            implementor,
        });
        table.bind(slot, target.clone()).unwrap();
        table.boundary();
        assert_eq!(
            BindingTable::from_snapshot(
                BindingSnapshot::decode(&table.save().encode().unwrap()).unwrap()
            )
            .resolve(slot)
            .unwrap()
            .target,
            target
        );
    }
    assert_eq!(
        table.bind(slot, region(&id("bytes", 1), 0, 1)),
        Err(EnvironmentError::TypeMismatch)
    );
}

#[test]
fn returning_to_the_current_binding_emits_no_boundary_change() {
    let mut table = BindingTable::default();
    let slot = table.declare("data", TargetKind::Region, Some("/data")).unwrap();
    let first = region(&id("data", 1), 0, 2);
    table.bind(slot, first.clone()).unwrap();
    table.bind(slot, region(&id("data", 2), 0, 2)).unwrap();
    table.remove(slot).unwrap();
    table.bind(slot, first.clone()).unwrap();
    assert!(table.boundary().is_empty());
    assert_eq!(table.resolve(slot).unwrap().target, first);
    assert_eq!(table.resolve(slot).unwrap().path.as_deref(), Some("/data"));
}

#[test]
fn fills_are_immediate_and_ordered_edits_visit_only_dirty_slots() {
    let mut table = BindingTable::default();
    let a = table.declare("a", TargetKind::Region, Some("/a")).unwrap();
    let b = table.declare("b", TargetKind::Region, None).unwrap();
    let first = region(&id("data", 1), 0, 2);
    let last = region(&id("data", 2), 1, 3);
    assert_eq!(
        table.bind(a, first.clone()),
        Ok(Some(BindingChange { slot: a, before: Some(Target::Open(TargetKind::Region)), after: Some(first.clone()) }))
    );
    assert_eq!(table.bind(a, last.clone()), Ok(None));
    table.remove(a).unwrap();
    assert_eq!(table.bind(a, last.clone()), Ok(None));
    assert_eq!(
        table.bind(b, first.clone()),
        Ok(Some(BindingChange { slot: b, before: Some(Target::Open(TargetKind::Region)), after: Some(first.clone()) }))
    );
    let child = table.fork();
    assert_eq!(child.resolve(a).unwrap().target, last);
    assert_eq!(table.resolve(a).unwrap().target, last);
    assert_eq!(
        table.boundary(),
        vec![BindingChange { slot: a, before: Some(first.clone()), after: Some(last.clone()) }]
    );
    assert_eq!(table.resolve(a).unwrap().target, last);
    assert_eq!(table.file_view().next().unwrap().path.as_deref(), Some("/a"));
    assert!(table.boundary().is_empty());
    assert_eq!(child.file_view().next().unwrap().path.as_deref(), Some("/a"));
    assert_eq!(child.resolve(a).unwrap().target, last);

    let c = table.declare("c", TargetKind::Region, None).unwrap();
    table.remove(c).unwrap();
    assert_eq!(table.bind(c, last.clone()), Ok(None));
    assert_eq!(
        table.resolve(c).unwrap().target,
        last
    );
    assert_eq!(
        table.boundary(),
        vec![BindingChange { slot: c, before: Some(Target::Open(TargetKind::Region)), after: Some(last.clone()) }]
    );
    assert_eq!(table.resolve(c).unwrap().target, last);
}

#[test]
fn missing_describes_memory_calls_and_the_original_name_after_deletion() {
    let env = id("environment", 5);
    let activity = id("activity", 6);
    let mut table = BindingTable::default();
    let a = table
        .declare("input", TargetKind::Region, Some("/input"))
        .unwrap();
    let b = table.declare("sort", TargetKind::Interface, None).unwrap();
    let read = Access::Memory {
        offset: 5,
        length: 2,
        write: false,
    };
    let call = Access::Call(vec![Value::U64(8), Value::Text("key".into())]);
    for (slot, name, expected, access) in [
        (a, "input", TargetKind::Region, read.clone()),
        (b, "sort", TargetKind::Interface, call),
    ] {
        assert_eq!(
            table.missing(&env, &activity, slot, access.clone()),
            Ok(Some(BindingMissing {
                environment: env.clone(),
                activity: activity.clone(),
                name: name.into(),
                expected,
                access,
            }))
        );
    }
    assert_eq!(
        table.missing(&env, &activity, b, read.clone()),
        Err(EnvironmentError::TypeMismatch)
    );
    table.bind(a, region(&id("data", 1), 0, 10)).unwrap();
    assert_eq!(table.missing(&env, &activity, a, read.clone()), Ok(None));
    table.remove(a).unwrap();
    assert_eq!(table.find("input"), Err(EnvironmentError::Unknown));
    table.boundary();
    assert_eq!(table.find("input"), Err(EnvironmentError::Unknown));
    let mut restored = BindingTable::from_snapshot(table.save());
    assert_ne!(
        restored.declare("other", TargetKind::Region, None).unwrap(),
        a
    );
    assert_eq!(
        restored
            .missing(&env, &activity, a, read)
            .unwrap()
            .unwrap()
            .name,
        "input"
    );
    assert_eq!(restored.declare("input", TargetKind::Region, None), Ok(a));
}

#[test]
fn saved_table_can_be_reused_after_destroying_a_live_environment() {
    let mut table = BindingTable::default();
    let slot = table.declare("input", TargetKind::Region, None).unwrap();
    let target = region(&id("bytes", 1), 0, 2);
    table.bind(slot, target.clone()).unwrap();
    let saved = table.save();
    table.remove(slot).unwrap();
    table.boundary();
    assert_ne!(saved, table.save());
    drop(table);
    let restored = BindingTable::from_snapshot(saved);
    assert_eq!(restored.resolve(slot).unwrap().target, target);
}

#[test]
fn shared_forks_alias_bytes_and_trial_forks_pin_versions_without_reading_bytes() {
    let objects = MemoryObjects::default();
    let bytes = objects
        .create(
            "bytes",
            ObjectData {
                bytes: b"abcdef".to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let mut parent = BindingTable::default();
    let wide = parent.declare("wide", TargetKind::Region, None).unwrap();
    let narrow = parent.declare("slice", TargetKind::Region, None).unwrap();
    parent.bind(wide, region(&bytes, 0, 6)).unwrap();
    parent.bind(narrow, region(&bytes, 2, 2)).unwrap();
    let shared = parent.fork();
    let trial = parent.fork_trial(&objects).unwrap();
    assert_eq!(objects.reads.load(Ordering::Relaxed), 0);
    let private = trial.region(wide).unwrap();
    assert_ne!(private.object, bytes);
    assert_eq!(trial.region(narrow).unwrap().object, private.object);
    assert_eq!(objects.list(TRIAL_REGION_KIND).unwrap().len(), 1);

    write_region(&objects, shared.region(narrow).unwrap(), 0, b"XY").unwrap();
    let read = |table: &BindingTable| {
        let mut dst = [0; 6];
        read_region(&objects, table.region(wide).unwrap(), 0, &mut dst).unwrap();
        dst
    };
    assert_eq!(read(&parent), *b"abXYef");
    assert_eq!(read(&trial), *b"abcdef");
    let nested = trial.fork_trial(&objects).unwrap();
    let trial_shared = trial.fork();
    write_region(&objects, trial.region(narrow).unwrap(), 1, b"Z").unwrap();
    assert_eq!(read(&trial_shared), *b"abcZef");
    assert_eq!(read(&parent), *b"abXYef");
    assert_eq!(read(&nested), *b"abcdef");
    assert!(
        objects
            .read(&private.object, None)
            .unwrap()
            .data
            .references
            .is_empty()
    );
}

#[test]
fn region_io_checks_view_arithmetic_and_backing_length_before_mutation() {
    let objects = MemoryObjects::default();
    let bytes = objects
        .create(
            "bytes",
            ObjectData {
                bytes: vec![1, 2, 3],
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let mut table = BindingTable::default();
    let slot = table.declare("short", TargetKind::Region, None).unwrap();
    assert_eq!(
        table.bind(slot, region(&bytes, u64::MAX, 1)),
        Err(EnvironmentError::OutOfBounds)
    );
    table.bind(slot, region(&bytes, 1, 3)).unwrap();
    let trial = table.fork_trial(&objects).unwrap();
    let r = trial.region(slot).unwrap();
    for (offset, src) in [(2, &[9][..]), (3, &[9][..]), (u64::MAX, &[9][..])] {
        assert_eq!(
            write_region(&objects, r, offset, src),
            Err(EnvironmentError::OutOfBounds)
        );
    }
    write_region(&objects, r, 2, &[]).unwrap();
    assert_eq!(objects.read(&r.object, None).unwrap().revision.version, 1);
    let mut dst = [7];
    assert_eq!(
        read_region(&objects, r, 2, &mut dst),
        Err(EnvironmentError::OutOfBounds)
    );
    assert_eq!(dst, [7]);
}
