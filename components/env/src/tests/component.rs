use super::{fixtures::Fixture, *};
use alloc::boxed::Box;
use iface_activity::{Activities, ResumeState, State, WaitCondition};
use iface_environment::{BindingAccess, Environments, ForkMode};
use iface_event::{Cause, Event};
use iface_kernel::{CallContext, CallError, CallOutcome};
use iface_object::{ObjectError, ObjectStore, ReferenceKind};
use std::{sync::mpsc, thread, time::Duration};

#[test]
fn watched_mount_probes_and_sparse_snapshots() {
    let f = Fixture::new();
    f.env.watch_deletions().unwrap();
    let env = f.env.create().unwrap();
    let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 4096);
    let target = region(&source, 0, 4096);
    for n in 0..3 {
        let path = alloc::format!("/usr/lib/pkg/module{n}.py");
        let slot = f.env.declare(&env, &path, TargetKind::Region, Some(&path)).unwrap();
        f.env.bind(&env, slot, target.clone()).unwrap();
    }
    f.env.finish_tool_volume_mount(&env).unwrap();
    let path = "/usr/lib/pkg/module1.py";
    let observed = f.env.observe_file_path(&env, path).unwrap();
    assert!(matches!(observed.entry, iface_environment::FileEntry::File(b) if b.target == target));
    let slot = f.env.find(&env, path).unwrap();
    let private = f.object("bytes", 4);
    f.env.bind(&env, slot, region(&private, 0, 4)).unwrap();
    f.env.boundary(&env).unwrap();
    let bindings = f.env.image_region_mappings(&env).unwrap();
    assert_eq!(bindings.local.len(), 1);
    assert_eq!(bindings.local[0].0, slot);
    assert_eq!(bindings.mounted.unwrap().len(), 3);
    f.env.remove(&env, slot).unwrap();
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.image_region_mappings(&env).unwrap().removed, vec![slot]);
    assert_eq!(f.env.probe_file_path(&env, path, None).unwrap(), iface_environment::FileEntry::Absent);
}

#[test]
fn probing_below_a_file_preserves_its_binding_and_accepts_real_late_paths() {
    use iface_environment::{FileEntry, FilePathError};
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let file = f.env.declare(&env, "archive", TargetKind::Region, Some("/lib/archive")).unwrap();
    for name in [None, Some("late")] {
        assert_eq!(
            f.env.probe_file_path(&env, "/lib/archive/pkg/file", name),
            Err(FilePathError::NotDirectory),
        );
    }
    assert_eq!(f.env.find(&env, "late"), Err(EnvironmentError::Unknown));
    assert!(matches!(f.env.lookup_file(&env, "/lib/archive"), Ok(FileEntry::File(b)) if b.slot == file));
    let late = f.env.probe_file_path(&env, "/missing/pkg/file", Some("late")).unwrap();
    assert!(matches!(&late, FileEntry::File(b) if b.target == Target::Open(TargetKind::Region)));
    assert_eq!(f.env.probe_file_path(&env, "/missing/pkg/file", Some("raced")), Ok(late));
    assert_eq!(f.env.find(&env, "raced"), Err(EnvironmentError::Unknown));

    // An explicitly assembled Agent namespace can already contain children.
    // Its projected directory is traversable even if a prefix also has a slot.
    f.env.declare(&env, "child", TargetKind::Region, Some("/lib/archive/child")).unwrap();
    assert_eq!(f.env.probe_file_path(&env, "/lib/archive", None), Ok(FileEntry::Directory));
    assert!(matches!(f.env.probe_file_path(&env, "/lib/archive/child", None), Ok(FileEntry::File(_))));
}

#[test]
fn missing_open_is_published_by_first_bind_in_each_environment() {
    use iface_environment::FileEntry;
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let demand = f.env.declare(&env, "demand", TargetKind::Region, Some("/lib/demand")).unwrap();
    let path = "/lib/optional/pkg/file";
    let first = f.env.probe_open_path(&env, path, "missing", None).unwrap();
    let FileEntry::File(ref binding) = first else { panic!("missing open needs a slot") };
    let slot = binding.slot;
    assert_eq!(f.env.resolve(&env, slot).unwrap(), *binding);
    assert_eq!(f.env.describe_binding(&env, slot).unwrap().binding, *binding);
    assert_eq!(f.env.resolve_many(&env, &[slot]).unwrap(), [binding.clone()]);
    assert!(f.env.list(&env).unwrap().iter().any(|info| info.binding == *binding));
    assert_eq!(f.env.probe_open_path(&env, path, "other", Some(0o640)), Ok(first.clone()));
    assert_eq!(f.env.declare(&env, "missing", TargetKind::Region, Some(path)), Ok(slot));

    let shared = f.env.fork(&env, ForkMode::Shared).unwrap();
    let trial = f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap();
    let restored = f.env.restore_version(&f.env.save(&env).unwrap()).unwrap();
    let backing = f.object("data", 8);
    for copy in [&shared, &restored, &trial, &env] {
        for missing in [path, "/lib/optional", "/lib/optional/pkg"] {
            assert_eq!(f.env.lookup_file(copy, missing), Ok(FileEntry::Absent));
            assert_eq!(f.env.probe_file_path(copy, missing, None), Ok(FileEntry::Absent));
        }
        assert_eq!(f.env.directory_inode(copy, "/lib/optional/pkg").unwrap(), None);
        let visible = f.env.file_view(copy).unwrap();
        assert!(visible.iter().any(|b| b.slot == demand && b.target == Target::Open(TargetKind::Region)));
        assert!(!visible.iter().any(|b| b.slot == slot));
        assert_eq!(f.env.probe_open_path(copy, path, "retry", None), Ok(first.clone()));
        f.env.bind(copy, slot, region(&backing, 0, 8)).unwrap();
        assert!(f.env.file_view(copy).unwrap().iter().any(|b| b.slot == slot));
        assert_eq!(f.env.lookup_file(copy, "/lib/optional/pkg"), Ok(FileEntry::Directory));
        let dir = f.env.directory_inode(copy, "/lib/optional/pkg").unwrap().unwrap();
        let restored = f.env.restore_version(&f.env.save(copy).unwrap()).unwrap();
        assert_eq!(f.env.directory_inode(&restored, "/lib/optional/pkg").unwrap(), Some(dir));
        assert_eq!(f.env.file_mode(copy, path), Ok(Some(0o640)));
    }
    f.objects.delete(&backing).unwrap();
    assert!(matches!(f.env.lookup_file(&env, path), Ok(FileEntry::File(b))
        if b.slot == slot && b.target == Target::Open(TargetKind::Region)));
}

#[test]
fn external_open_respects_local_ownership_and_parent_permissions_before_reserving() {
    use iface_environment::{FileEntry, FilePathError, LocalDirectory};
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/local", 0o755).unwrap();
    f.env.set_local_directory(&env, "/local", Some(LocalDirectory { quota_bytes: Some(4096) })).unwrap();
    assert_eq!(f.env.probe_external_open(&env, "/local/new", Some(0o600)), Ok(FileEntry::Absent));
    assert!(f.env.find(&env, "linux.path/local/new").is_err());
    f.env.mkdir(&env, "/shared", 0o555).unwrap();
    let path = "/shared/new";
    assert_eq!(f.env.probe_external_open(&env, path, Some(0o644)), Err(FilePathError::PermissionDenied));
    let first = f.env.probe_external_open(&env, path, None).unwrap();
    assert!(matches!(&first, FileEntry::File(b) if b.name == "linux.path/shared/new"));
    assert_eq!(f.env.probe_external_open(&env, path, None), Ok(first));
    assert_eq!(f.env.probe_file_path(&env, path, None), Ok(FileEntry::Absent));
}

#[test]
fn an_unpublished_open_does_not_occupy_a_file_or_directory_name() {
    use iface_environment::FileEntry;
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let backing = f.object("data", 4);
    for path in ["/dir", "/file", "/renamed/leaf", "/implicit"] {
        f.env.probe_open_path(&env, path, path, None).unwrap();
    }
    f.env.declare(&env, "child", TargetKind::Region, Some("/implicit/child")).unwrap();
    f.env.mkdir(&env, "/dir", 0o700).unwrap();
    let file = f.env.declare(&env, "published", TargetKind::Region, Some("/file")).unwrap();
    let leaf = f.env.declare(&env, "leaf", TargetKind::Region, Some("/old/leaf")).unwrap();
    f.env.rename_path(&env, "/old", "/renamed").unwrap();
    let restored = f.env.restore_version(&f.env.save(&env).unwrap()).unwrap();
    for path in ["/dir", "/file", "/renamed/leaf", "/implicit"] {
        let old = f.env.find(&restored, path).unwrap();
        f.env.bind(&restored, old, region(&backing, 0, 4)).unwrap();
        assert_eq!(f.env.resolve(&restored, old).unwrap().path, None);
    }
    assert_eq!(f.env.lookup_file(&restored, "/dir"), Ok(FileEntry::Directory));
    assert!(matches!(f.env.lookup_file(&restored, "/file"), Ok(FileEntry::File(b)) if b.slot == file));
    assert!(matches!(f.env.lookup_file(&restored, "/renamed/leaf"), Ok(FileEntry::File(b)) if b.slot == leaf));
}

#[test]
fn failed_delete_preserves_live_edits_and_releases_the_environment() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f.env.declare(&env, "unsaved", TargetKind::Region, None).unwrap();
    let other = f.env.create().unwrap();
    let other_slot = f.env.declare(&other, "other", TargetKind::Region, None).unwrap();
    let (entered, pending) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    *f.store.before_delete.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        Err(ObjectError::Storage)
    }));
    thread::scope(|scope| {
        let deleting = scope.spawn(|| f.env.destroy(&env));
        pending.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(f.env.find(&env, "unsaved"), Err(EnvironmentError::Busy));
        assert_eq!(f.env.remove(&env, slot), Err(EnvironmentError::Busy));
        assert_eq!(f.env.find(&other, "other"), Ok(other_slot));
        resume.send(()).unwrap();
        assert_eq!(deleting.join().unwrap(), Err(EnvironmentError::Exhausted));
    });
    assert_eq!(f.env.find(&env, "unsaved"), Ok(slot));
    f.env.destroy(&env).unwrap();
    assert_eq!(f.env.find(&env, "unsaved"), Err(EnvironmentError::Unknown));
}

#[test]
fn first_read_of_a_version_copy_cannot_reinstall_a_deleted_table() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f.env.declare(&env, "saved", TargetKind::Region, None).unwrap();
    let saved = f.env.save(&env).unwrap();
    let copy = f.env.restore_version(&saved).unwrap();
    let (captured, pending) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    *f.store.after_read.lock().unwrap() = Some(Box::new(move || {
        captured.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    }));
    thread::scope(|scope| {
        let reading = scope.spawn(|| f.env.find(&copy, "saved"));
        pending.recv_timeout(Duration::from_secs(5)).unwrap();
        f.env.destroy(&copy).unwrap();
        resume.send(()).unwrap();
        assert_eq!(reading.join().unwrap(), Err(EnvironmentError::Unknown));
    });
    assert_eq!(f.env.find(&env, "saved"), Ok(slot));
}

fn field<'a>(event: &'a Event, name: &str) -> &'a Value {
    &event
        .attributes
        .iter()
        .find(|a| a.name == name)
        .unwrap()
        .value
}

#[test]
fn retaining_eight_mib_of_published_stdout_does_not_read_the_retained_body() {
    use core::sync::atomic::Ordering::Relaxed;
    let f = Fixture::new();
    let base = f
        .objects
        .create(
            TRIAL_REGION_KIND,
            ObjectData {
                bytes: vec![],
                references: vec![],
            },
        )
        .unwrap();
    let stdout = vec![b'x'; 8 * 1024 * 1024];
    let update =
        iface_environment::region_insert::encode(&base.id, base.version, [(0, stdout.as_slice())]);
    let version = f.objects.update(&base.id, update).unwrap();
    let reads = f.store.retained_reads.load(Relaxed);
    let revision = iface_object::ObjectVersion {
        id: base.id,
        version,
    };
    let lease = f.objects.retain_version(&revision).unwrap();
    assert_eq!(f.store.retained_reads.load(Relaxed), reads);
    assert_eq!(lease.read().unwrap().data.bytes, stdout);
    assert_eq!(f.store.retained_reads.load(Relaxed), reads + 1);
}

#[test]
fn region_insertions_preserve_old_revisions_and_reject_stale_offsets() {
    use iface_environment::region_insert::encode;

    let f = Fixture::new();
    let mut bytes = vec![b'p'; 4096];
    bytes.push(b'B');
    let base = f
        .objects
        .create(
            TRIAL_REGION_KIND,
            ObjectData {
                bytes: bytes.clone(),
                references: vec![],
            },
        )
        .unwrap();
    let edits = encode(
        &base.id,
        base.version,
        [(4096, &b"A"[..]), (4097, &b"C"[..])],
    );
    assert!(edits.bytes.len() < 64);
    let head = f.objects.update(&base.id, edits.clone()).unwrap();
    let result = f.objects.read(&base.id, None).unwrap().data;
    assert_eq!(&result.bytes[..4096], &bytes[..4096]);
    assert_eq!(&result.bytes[4096..], b"ABC");
    assert!(result.references.is_empty());
    assert_eq!(
        f.objects
            .read(&base.id, Some(base.version))
            .unwrap()
            .data
            .bytes,
        bytes
    );
    assert_eq!(
        f.objects.update(&base.id, edits),
        Err(ObjectError::Conflict)
    );
    for offsets in [[4100, 4101], [9, 8]] {
        let edits = encode(&base.id, head, offsets.map(|i| (i, &b"x"[..])));
        assert_eq!(
            f.objects.update(&base.id, edits),
            Err(ObjectError::InvalidData)
        );
    }
    assert_eq!(
        f.objects.read(&base.id, None).unwrap().revision.version,
        head
    );
}

#[test]
fn file_creation_initializes_only_the_winning_effective_slice() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    for env in [&parent, &trial] {
        let slot = f.env.declare(env, "new", TargetKind::Region, Some("/new")).unwrap();
        let region = Region { object: f.object("bytes", 8), offset: 0, length: 8 };
        let seen = core::cell::RefCell::new(None);
        f.env.fill_new_file(env, slot, region.clone(), &|r| {
            assert!(seen.replace(Some(r.clone())).is_none());
        }).unwrap();
        let effective = seen.into_inner().unwrap();
        assert_eq!(effective.object != region.object, env == &trial);
        assert_eq!(Target::Region(effective), f.env.resolve(env, slot).unwrap().target);
        f.env.fill_new_file(env, slot, region.clone(), &|_| panic!("duplicate initialization")).unwrap();
        let other = Region { object: f.object("bytes", 8), ..region };
        assert_eq!(f.env.fill_new_file(env, slot, other, &|_| panic!("losing writer")),
            Err(EnvironmentError::Busy));
    }
}

#[test]
fn conditional_fills_preserve_published_and_queued_targets() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "file", TargetKind::Region, Some("/file"))
        .unwrap();
    let target = |id| {
        Target::Region(Region {
            object: id,
            offset: 0,
            length: 4,
        })
    };
    let first = target(f.object("bytes", 4));
    let second = target(f.object("bytes", 4));
    f.env.fill_if_open(&env, slot, first.clone()).unwrap();
    f.env.fill_if_open(&env, slot, first.clone()).unwrap();
    assert_eq!(
        f.env.fill_if_open(&env, slot, second.clone()),
        Err(EnvironmentError::Busy)
    );
    let trial = f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap();
    f.env.fill_if_open(&trial, slot, first.clone()).unwrap();
    f.env.bind(&env, slot, second.clone()).unwrap();
    assert_eq!(
        f.env.fill_if_open(&env, slot, first),
        Err(EnvironmentError::Busy)
    );
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, second);
}

#[test]
fn directory_setgid_is_inherited_in_the_live_table_and_survives_snapshot() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/work", 0o755).unwrap();
    f.env.chmod(&env, "/work", 0o2775).unwrap();
    f.env.mkdir(&env, "/work/first", 0o750).unwrap();
    f.env.chmod(&env, "/work", 0o755).unwrap();
    f.env.mkdir(&env, "/work/plain", 0o750).unwrap();
    f.env.mkdir(&env, "/work/first/nested", 0o700).unwrap();
    f.env.declare(&env, "leaf", TargetKind::Region, Some("/work/leaf")).unwrap();
    assert!(f.env.chmod(&env, "/work/leaf", 0o2775).is_err());
    for mode in [0o1775, 0o4775, 0o7777, u16::MAX] {
        assert!(f.env.chmod(&env, "/work", mode).is_err());
        assert!(f.env.mkdir(&env, "/work/invalid", mode).is_err());
    }
    let saved = f.env.save(&env).unwrap();
    let data = f.objects.read(&env, Some(saved.version)).unwrap().data;
    let snapshot = BindingSnapshot::decode(&data).unwrap();
    assert_eq!(snapshot, BindingSnapshot::decode(&snapshot.encode().unwrap()).unwrap());
    let child = f.env.fork(&env, ForkMode::Shared).unwrap();
    for (path, expected) in [
        ("/work", 0o755), ("/work/first", 0o2750),
        ("/work/first/nested", 0o2700), ("/work/plain", 0o750),
    ] {
        assert_eq!(f.env.file_mode(&child, path).unwrap(), Some(expected));
    }
}

#[test]
fn file_modes_and_empty_directories_survive_snapshot_fork_and_slot_removal() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/work", 0o700).unwrap();
    let slot = f
        .env
        .declare(&env, "data", TargetKind::Region, Some("/work/data"))
        .unwrap();
    f.env.chmod(&env, "/work/data", 0o640).unwrap();
    assert!(f.env.parents_searchable(&env, "/work/data").unwrap());
    assert!(!f.env.parents_searchable(&env, "/work/data/child").unwrap());
    f.env.chmod(&env, "/work", 0o600).unwrap();
    assert!(!f.env.parents_searchable(&env, "/work/data").unwrap());
    assert!(f.env.parents_searchable(&env, "/workbench/data").unwrap());
    f.env.chmod(&env, "/work", 0o700).unwrap();
    let saved = f.env.save(&env).unwrap();
    let bytes = f.objects.read(&env, Some(saved.version)).unwrap().data;
    let snapshot = BindingSnapshot::decode(&bytes).unwrap();
    assert_eq!(
        snapshot,
        BindingSnapshot::decode(&snapshot.encode().unwrap()).unwrap()
    );
    let child = f.env.fork(&env, ForkMode::Shared).unwrap();
    f.env.chmod(&child, "/work", 0o755).unwrap();
    assert_eq!(f.env.file_mode(&env, "/work").unwrap(), Some(0o700));
    assert_eq!(f.env.file_mode(&child, "/work/data").unwrap(), Some(0o640));
    f.env.remove(&env, slot).unwrap();
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.file_mode(&env, "/work/data").unwrap(), None);
    assert_eq!(
        f.env.lookup_file(&env, "/work").unwrap(),
        iface_environment::FileEntry::Directory
    );
}

#[test]
fn cached_region_reads_follow_the_store_head_and_preserve_older_versions() {
    let f = Fixture::new();
    let id = f.object(TRIAL_REGION_KIND, 4);
    assert_eq!(f.objects.read(&id, None).unwrap().data.bytes, [0; 4]);
    let data = ObjectData {
        bytes: vec![7; 4],
        references: vec![],
    };
    // A tracked byte lease can commit directly through the backing store.
    let version = f.store.write(&id, data).unwrap();
    assert_eq!(f.objects.read(&id, None).unwrap().revision.version, version);
    assert_eq!(f.objects.read(&id, None).unwrap().data.bytes, [7; 4]);
    assert_eq!(f.objects.read(&id, Some(1)).unwrap().data.bytes, [0; 4]);
    f.store.delete(&id).unwrap();
    assert_eq!(f.objects.read(&id, Some(1)), Err(ObjectError::NotFound));
}

#[test]
fn mapping_a_live_trial_descriptor_does_not_flatten_its_source() {
    use core::sync::atomic::Ordering::Relaxed;
    let f = Fixture::new();
    let file = f.object(TRIAL_REGION_KIND, 1024 * 1024);
    let source = f.env.mapping_pin(&file).unwrap().target;
    let descriptor = f.objects.create(TRIAL_REGION_KIND, ObjectData {
        bytes: source.version.to_le_bytes().to_vec(),
        references: vec![iface_object::Reference {
            target: file.clone(),
            kind: ReferenceKind::Ordinary,
        }],
    }).unwrap();
    let before = f.store.paging_bytes.load(Relaxed);
    for _ in 0..4 {
        assert_eq!(f.env.mapping_pin(&descriptor.id).unwrap().source, source);
    }
    assert_eq!(f.store.paging_bytes.load(Relaxed) - before, 0);
}

#[test]
fn mapping_pin_tracks_live_heads_and_checks_frozen_descriptor_sources() {
    let f = Fixture::new();
    let file = f.object(TRIAL_REGION_KIND, 8192);
    let indirect = f.object(TRIAL_REGION_KIND, 4096);
    let old = f.env.mapping_pin(&file).unwrap().target;
    assert_eq!(f.env.mapping_pin(&indirect).unwrap().source.id, indirect);
    // External updates bypass the provider's metadata cache.
    f.store
        .write(
            &indirect,
            ObjectData {
                bytes: old.version.to_le_bytes().to_vec(),
                references: vec![iface_object::Reference {
                    target: file.clone(),
                    kind: ReferenceKind::Ordinary,
                }],
            },
        )
        .unwrap();
    let latest = f
        .store
        .write(
            &file,
            ObjectData {
                bytes: vec![1; 8192],
                references: vec![],
            },
        )
        .unwrap();
    let pin = f.env.mapping_pin(&indirect).unwrap();
    assert_eq!(pin.source, old);
    assert_eq!(pin.target.id, indirect);
    assert_eq!(f.env.mapping_pin(&file).unwrap().source.version, latest);
    f.store.delete(&file).unwrap();
    assert!(f.env.mapping_pin(&indirect).is_err());
    assert!(f.env.mapping_pin(&file).is_err());
}

fn pc(pc: u64) -> ResumeState {
    ResumeState::Linux {
        pc,
        registers: vec![1, 2, 3],
    }
}

fn input() -> Access {
    Access::Memory {
        offset: 1,
        length: 2,
        write: true,
    }
}

#[test]
fn missing_access_parks_exact_instruction_and_fill_wakes_only_the_matching_environment() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let peer = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "input", TargetKind::Region, Some("/in"))
        .unwrap();
    let peer_slot = f
        .env
        .declare(&peer, "input", TargetKind::Region, None)
        .unwrap();
    let activity = id("activity", 42);
    f.activities.running(&activity, &env, pc(0));
    let expected = BindingMissing {
        environment: env.clone(),
        activity: activity.clone(),
        name: "input".into(),
        expected: TargetKind::Region,
        access: input(),
    };
    assert_eq!(
        f.env.access(&env, slot, &activity, pc(88), input()),
        Ok(BindingAccess::Waiting(expected))
    );
    let wait = WaitCondition::Binding {
        environment: env.clone(),
        name: "input".into(),
    };
    assert_eq!(
        f.activities.get(&activity).unwrap().state,
        State::Waiting(wait.clone())
    );
    assert_eq!(f.activities.get(&activity).unwrap().resume, pc(88));
    let notice = f.events.events.lock().unwrap().last().unwrap().clone();
    assert_eq!(notice.kind, ENVIRONMENT_MISSING);
    assert_eq!(notice.source, env);
    assert_eq!(notice.related, vec![activity.clone()]);
    assert_eq!(notice.cause, Some(Cause::Activity(activity.clone())));
    assert_eq!(notice.time_ns, 17);
    assert_eq!(field(&notice, "name"), &Value::Text("input".into()));
    assert_eq!(field(&notice, "expected"), &Value::Text("region".into()));
    assert_eq!(field(&notice, "offset"), &Value::U64(1));
    assert_eq!(field(&notice, "length"), &Value::U64(2));
    assert_eq!(field(&notice, "write"), &Value::Bool(true));

    let target = region(&f.object("data", 6), 3, 3);
    f.env.bind(&peer, peer_slot, target.clone()).unwrap();
    assert_eq!(
        f.activities.get(&activity).unwrap().state,
        State::Waiting(wait)
    );
    f.env.bind(&env, slot, target).unwrap();
    assert_eq!(f.activities.get(&activity).unwrap().state, State::Ready);
    assert_eq!(
        f.env.access(&env, slot, &activity, pc(88), input()),
        Ok(BindingAccess::Bound(f.env.resolve(&env, slot).unwrap()))
    );
    let overflow = Access::Memory {
        offset: u64::MAX,
        length: 1,
        write: false,
    };
    assert_eq!(
        f.env.access(&env, slot, &activity, pc(88), overflow),
        Err(EnvironmentError::OutOfBounds)
    );
}

#[test]
fn fill_between_lookup_and_wait_registration_does_not_lose_the_wakeup() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "late", TargetKind::Region, None)
        .unwrap();
    let a = id("activity", 7);
    f.activities.running(&a, &env, pc(1));
    let service = f.env.clone();
    let env_id = env.clone();
    let bytes = f.object("bytes", 3);
    *f.activities.before_wait.lock().unwrap() = Some(Box::new(move || {
        service.bind(&env_id, slot, region(&bytes, 0, 3)).unwrap();
    }));
    assert!(matches!(
        f.env.access(&env, slot, &a, pc(2), input()),
        Ok(BindingAccess::Waiting(_))
    ));
    let resumed = f.activities.get(&a).unwrap();
    assert_eq!(resumed.state, State::Ready);
    assert_eq!(resumed.resume, pc(2));
    assert!(matches!(
        f.env.access(&env, slot, &a, pc(2), input()),
        Ok(BindingAccess::Bound(_))
    ));
}

#[test]
fn binding_events_follow_visibility_and_retry_uses_the_original_event_id() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.events.fail_next.store(true, Ordering::Relaxed);
    let slot = f
        .env
        .declare(&env, "file", TargetKind::Region, Some("/file"))
        .unwrap();
    assert!(f.events.events.lock().unwrap().is_empty());
    f.env.flush_events().unwrap();
    {
        let attempts = f.events.attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
    }
    let first = region(&f.object("bytes", 4), 1, 3);
    f.env.bind(&env, slot, first.clone()).unwrap();
    f.env
        .bind(&env, slot, region(&f.object("bytes", 8), 0, 8))
        .unwrap();
    f.env.remove(&env, slot).unwrap();
    assert!(f.env.file_view(&env).unwrap().is_empty());
    assert_eq!(f.env.lookup_file(&env, "/file").unwrap(), iface_environment::FileEntry::Absent);
    assert_eq!(f.events.events.lock().unwrap().len(), 2);
    f.env.boundary(&env).unwrap();
    assert!(f.env.file_view(&env).unwrap().is_empty());
    assert_eq!(
        f.env.lookup_file(&env, "/file").unwrap(),
        iface_environment::FileEntry::Absent
    );
    let events = f.events.events.lock().unwrap();
    assert!(
        events
            .iter()
            .all(|e| e.kind == BINDING_CHANGED && e.source == env)
    );
    let removed = events.last().unwrap();
    assert_eq!(field(removed, "before"), &Value::Text(alloc::format!("{}", crate::tools::target_json(&first, None))));
    assert_eq!(field(removed, "after"), &Value::Unit);
    let operations: Vec<_> = events
        .iter()
        .map(|e| field(e, "operation").clone())
        .collect();
    assert_eq!(
        operations,
        ["declared", "filled", "removed"].map(|s| Value::Text(s.into()))
    );
}

#[test]
fn call_missing_preserves_typed_arguments_and_bound_kernel_receives_the_original_caller() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "echo", TargetKind::Interface, None)
        .unwrap();
    let caller = CallContext {
        agent: id("agent", 8),
        activity: id("activity", 9),
    };
    f.activities.running(&caller.activity, &env, pc(9));
    let args = vec![Value::Text("ok".into()), Value::U64(12)];
    assert_eq!(
        f.env.invoke(&caller, &env, slot, args.clone()),
        Ok(CallOutcome::Pending(caller.activity.clone()))
    );
    let missing = f.events.events.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        field(&missing, "expected"),
        &Value::Text("interface".into())
    );
    assert_eq!(field(&missing, "argument.0"), &args[0]);
    assert_eq!(field(&missing, "argument.1"), &args[1]);
    let interface = Interface {
        signature: Signature {
            parameters: vec![
                Parameter {
                    name: "s".into(),
                    kind: ValueType::Text,
                },
                Parameter {
                    name: "n".into(),
                    kind: ValueType::U64,
                },
            ],
            returns: vec![ValueType::Text, ValueType::U64],
        },
        implementor: Implementor::Kernel { name: "kernel.echo".into() },
    };
    f.env
        .bind(&env, slot, Target::Interface(interface))
        .unwrap();
    assert_eq!(
        f.activities.get(&caller.activity).unwrap().state,
        State::Ready
    );
    assert_eq!(
        f.env.invoke(&caller, &env, slot, vec![Value::Unit]),
        Err(CallError::InvalidArguments)
    );
    assert_eq!(
        f.env.invoke(&caller, &env, slot, args.clone()),
        Ok(CallOutcome::Returned(args))
    );
    let calls = f.kernel.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, caller);
    assert_eq!(calls[0].1.name, "kernel.echo");
}

#[test]
fn completed_reply_survives_late_wait_and_belongs_to_one_caller() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let worker = f.object("agent", 0);
    let caller = CallContext {
        agent: id("agent", 1),
        activity: id("activity", 42),
    };
    f.activities.running(&caller.activity, &env, pc(20));
    let slot = f
        .env
        .declare(&env, "answer", TargetKind::Interface, None)
        .unwrap();
    f.env
        .bind(
            &env,
            slot,
            Target::Interface(Interface {
                signature: Signature {
                    parameters: vec![],
                    returns: vec![ValueType::U64],
                },
                implementor: Implementor::Agent(worker.clone()),
            }),
        )
        .unwrap();
    let CallOutcome::Pending(request) = f.env.invoke(&caller, &env, slot, vec![]).unwrap() else {
        panic!("pending agent call")
    };
    let on = WaitCondition::InterfaceReply(request.clone());
    f.env
        .reply(&caller.activity, &request, &worker, &[Value::U64(42)])
        .unwrap();
    f.activities
        .wait(&caller.activity, pc(22), on.clone())
        .unwrap();
    assert_eq!(
        f.activities.get(&caller.activity).unwrap().state,
        State::Waiting(on.clone())
    );
    let other = id("activity", 43);
    assert!(!f.env.reply_ready(&other, &request));
    assert_eq!(f.env.take_reply_result(&other, &request), None);
    assert!(
        !f.env
            .reply_ready(&caller.activity, &id("interface-reply", 0))
    );
    assert!(f.env.reply_ready(&caller.activity, &request));
    assert_eq!(f.activities.signal(&on), [caller.activity.clone()]);
    assert_eq!(
        f.env.take_reply_result(&caller.activity, &request),
        Some(Ok(vec![Value::U64(42)]))
    );
    assert!(!f.env.reply_ready(&caller.activity, &request));
    assert_eq!(f.env.take_reply_result(&caller.activity, &request), None);
}

#[test]
fn deletion_tracking_only_retains_targets_until_their_last_binding_reopens() {
    let f = Fixture::new();
    let backing = f.object("region", 8);
    let mut bindings = Vec::new();
    for _ in 0..2 {
        let env = f.env.create().unwrap();
        let slot = f
            .env
            .declare(&env, "shared", TargetKind::Region, None)
            .unwrap();
        f.env.bind(&env, slot, region(&backing, 0, 8)).unwrap();
        bindings.push((env, slot));
    }
    for number in 0..10_000 {
        f.env.object_deleted(&id("unrelated", number));
    }
    assert_eq!(f.env.pending_deletion_count(), 0);
    f.objects.delete(&backing).unwrap();
    f.env.object_deleted(&backing);
    assert_eq!(f.env.pending_deletion_count(), 0);
    for (env, slot) in bindings {
        assert_eq!(
            f.env.resolve(&env, slot).unwrap().target,
            Target::Open(TargetKind::Region)
        );
    }
}

#[test]
fn deleted_current_and_queued_implementors_reopen_even_without_notifications() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let agent = f.object("agent", 0);
    let device = f.object("device", 0);
    let flow = f.object("flow", 0);
    let callee = f.env.create().unwrap();
    let interface = |implementor| {
        Target::Interface(Interface {
            signature: Signature {
                parameters: vec![],
                returns: vec![],
            },
            implementor,
        })
    };
    let slot = f
        .env
        .declare(&env, "call", TargetKind::Interface, None)
        .unwrap();
    f.env
        .bind(&env, slot, interface(Implementor::Agent(agent.clone())))
        .unwrap();
    f.env
        .bind(&env, slot, interface(Implementor::Device(device.clone())))
        .unwrap();
    f.objects.delete(&agent).unwrap();
    f.objects.delete(&device).unwrap();
    let open = Target::Open(TargetKind::Interface);
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, open);
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, open);
    f.env
        .bind(
            &env,
            slot,
            interface(Implementor::Stream {
                flow,
                entry: ContentHash([0; 32]),
                environment: callee.clone(),
            }),
        )
        .unwrap();
    f.env.save(&env).unwrap();
    f.env.destroy(&callee).unwrap();
    let activity = id("activity", 73);
    f.activities.running(&activity, &env, pc(4));
    assert!(matches!(
        f.env.access(&env, slot, &activity, pc(4), Access::Call(vec![])),
        Ok(BindingAccess::Waiting(_))
    ));
}

#[test]
fn historical_versions_reuse_published_bindings_in_a_new_environment() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "impl", TargetKind::Interface, Some("/impl"))
        .unwrap();
    let stream = Target::Interface(Interface {
        signature: Signature {
            parameters: vec![],
            returns: vec![ValueType::Unit],
        },
        implementor: Implementor::Stream {
            flow: f.object("flow", 0),
            entry: ContentHash([5; 32]),
            environment: f.env.create().unwrap(),
        },
    });
    f.env.bind(&env, slot, stream.clone()).unwrap();
    let first = f.env.save(&env).unwrap();
    f.env.remove(&env, slot).unwrap();
    let after_removal = f.env.save(&env).unwrap();
    let read = |version| f.objects.read(&env, Some(version)).unwrap().data;
    let active_data = read(first.version);
    assert_ne!(read(after_removal.version), active_data);
    assert!(
        active_data
            .references
            .iter()
            .all(|r| r.kind == ReferenceKind::Ordinary)
    );
    assert_eq!(active_data.references.len(), 2);
    f.env.boundary(&env).unwrap();
    let deleted = f.env.save(&env).unwrap();
    f.store.collect();
    assert_eq!(f.objects.read(&env, Some(1)), Err(ObjectError::NotFound));
    assert_eq!(read(first.version), active_data);
    assert_ne!(read(deleted.version), active_data);

    assert_eq!(
        f.env.find(&env, "impl"),
        Err(EnvironmentError::Unknown)
    );
    assert_eq!(
        f.env.declare(&env, "impl", TargetKind::Interface, None),
        Ok(slot)
    );
    let copy = f.env.restore_version(&first).unwrap();
    assert_ne!(copy, env);
    assert_eq!(f.env.resolve(&copy, slot).unwrap().target, stream);
    assert_eq!(
        f.env.file_view(&copy).unwrap()[0].path.as_deref(),
        Some("/impl")
    );
    f.env.destroy(&env).unwrap();
    assert_eq!(
        f.env.file_view(&env),
        Err(EnvironmentError::Unknown)
    );
    assert_eq!(f.env.resolve(&copy, slot).unwrap().target, stream);
    let mut invalid = active_data.clone();
    invalid.references[0].kind = ReferenceKind::Strong;
    assert_eq!(
        f.objects.update(&copy, invalid),
        Err(ObjectError::InvalidData)
    );
    let mut truncated = active_data;
    truncated.bytes.pop();
    assert_eq!(
        f.objects.create(ENVIRONMENT_KIND, truncated),
        Err(ObjectError::InvalidData)
    );
}

#[test]
fn ordinary_and_trial_forks_isolate_only_trial_writes_including_late_bindings() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let backing = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: b"abcd".to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let a = f
        .env
        .declare(&parent, "a", TargetKind::Region, Some("/a"))
        .unwrap();
    f.env.bind(&parent, a, region(&backing, 0, 4)).unwrap();
    let shared = f.env.fork(&parent, ForkMode::Shared).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let read = |env| {
        let mut dst = [0; 4];
        f.env.read_region(env, a, 0, &mut dst).unwrap();
        dst
    };
    f.env.write_region(&shared, a, 1, b"X").unwrap();
    assert_eq!(read(&parent), *b"aXcd");
    assert_eq!(read(&trial), *b"abcd");
    let alias = f
        .env
        .declare(&trial, "alias", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&trial, alias, region(&backing, 2, 1)).unwrap();
    f.env.write_region(&trial, alias, 0, b"Y").unwrap();
    assert_eq!(read(&trial), *b"abYd");
    assert_eq!(read(&parent), *b"aXcd");
    let other = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: b"wxyz".to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    f.env.bind(&trial, a, region(&other, 0, 4)).unwrap();
    assert_eq!(read(&trial), *b"wxyz");
    f.env.boundary(&trial).unwrap();
    f.env.write_region(&trial, a, 1, b"Q").unwrap();
    assert_eq!(read(&trial), *b"wQyz");
    assert_eq!(f.objects.read(&other, None).unwrap().data.bytes, b"wxyz");
    let again = f.env.restore_version(&f.env.save(&trial).unwrap()).unwrap();
    assert_eq!(read(&again), *b"wQyz");
    let child = f.env.fork(&trial, ForkMode::TrialCopyOnWrite).unwrap();
    f.env.bind(&child, alias, region(&other, 0, 1)).unwrap();
    f.env.boundary(&child).unwrap();
    f.env.write_region(&child, alias, 0, b"Z").unwrap();
    assert_eq!(read(&child), *b"ZQyz");
    assert_eq!(read(&trial), *b"wQyz");
    let shared_trial = f.env.fork(&trial, ForkMode::Shared).unwrap();
    f.env.destroy(&trial).unwrap();
    assert_eq!(read(&shared_trial), *b"wQyz");
    assert_eq!(read(&again), *b"wQyz");
    assert_eq!(read(&child), *b"ZQyz");
}

#[test]
fn nested_trial_pins_survive_collection_and_release_on_materialization() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let root = f.object(TRIAL_REGION_KIND, 1);
    let slot = f.env.declare(&parent, "data", TargetKind::Region, None).unwrap();
    f.env.bind(&parent, slot, region(&root, 0, 1)).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let nested = f.env.fork(&trial, ForkMode::TrialCopyOnWrite).unwrap();
    let Target::Region(private) = f.env.resolve(&trial, slot).unwrap().target else {
        panic!("trial region")
    };
    let descriptor = f.objects.read(&private.object, None).unwrap().revision;
    let lease = f.objects.retain_version(&descriptor).unwrap();
    for byte in 1..=4 {
        f.env.write_region(&parent, slot, 0, &[byte]).unwrap();
        f.env.write_region(&trial, slot, 0, &[byte + 4]).unwrap();
    }
    f.store.collect();
    let mut frozen = [255];
    f.env.read_region(&nested, slot, 0, &mut frozen).unwrap();
    assert_eq!(frozen, [0]);
    assert_eq!(f.objects.read(&root, Some(2)), Err(ObjectError::NotFound));
    f.env.write_region(&nested, slot, 0, &[99]).unwrap();
    f.store.collect();
    assert_eq!(f.store.read(&root, Some(1)).unwrap().data.bytes, [0]);
    drop(lease);
    f.store.collect();
    assert_eq!(f.objects.read(&root, Some(1)), Err(ObjectError::NotFound));
    assert_eq!(f.objects.read(&private.object, Some(descriptor.version)), Err(ObjectError::NotFound));
}

#[test]
fn page_lease_releases_the_source_after_a_direct_store_commit() {
    let f = Fixture::new();
    let source = f.object(TRIAL_REGION_KIND, 1);
    let private = crate::region::pin_latest(f.objects.as_ref(), &source).unwrap();
    let descriptor = f.objects.read(&private, None).unwrap().revision;
    let lease = f.objects.retain_version(&descriptor).unwrap();
    let data = ObjectData { bytes: vec![42], references: vec![] };
    for _ in 0..3 {
        f.objects.update(&source, data.clone()).unwrap();
    }
    // Page publication writes the target through its byte backing.
    f.store.write(&private, data).unwrap();
    f.store.collect();
    assert_eq!(f.store.read(&source, Some(1)).unwrap().data.bytes, [0]);
    drop(lease);
    f.store.collect();
    assert_eq!(f.objects.read(&source, Some(1)), Err(ObjectError::NotFound));
}

#[test]
fn restoring_a_version_reopens_a_slot_if_its_descriptor_was_deleted() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let region_id = f
        .objects
        .create(
            TRIAL_REGION_KIND,
            ObjectData {
                bytes: vec![7],
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let slot = f
        .env
        .declare(&env, "result", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&env, slot, region(&region_id, 0, 1)).unwrap();
    let saved = f.env.save(&env).unwrap();
    f.objects.delete(&region_id).unwrap();
    let copy = f.env.restore_version(&saved).unwrap();
    assert_eq!(
        f.env.resolve(&copy, slot).unwrap().target,
        Target::Open(TargetKind::Region)
    );
}

#[test]
fn failure_to_create_a_trial_environment_rolls_back_its_descriptors() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let data = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: vec![1],
                references: vec![],
            },
        )
        .unwrap();
    let slot = f
        .env
        .declare(&parent, "a", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&parent, slot, region(&data.id, 0, 1)).unwrap();
    *f.objects.fail_create.lock().unwrap() = Some(ENVIRONMENT_KIND.into());
    assert_eq!(
        f.env.fork(&parent, ForkMode::TrialCopyOnWrite),
        Err(EnvironmentError::Exhausted)
    );
    assert!(f.objects.list(crate::TRIAL_REGION_KIND).unwrap().is_empty());
    assert_eq!(f.objects.list(ENVIRONMENT_KIND).unwrap().len(), 1);
    assert_eq!(
        f.env.resolve(&parent, slot).unwrap().target,
        region(&data.id, 0, 1)
    );
}

#[test]
fn conditional_region_write_recomputes_against_the_winning_revision() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let bytes = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: b"00".to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let slot = f
        .env
        .declare(&parent, "pair", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&parent, slot, region(&bytes, 0, 2)).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    for env in [&trial, &parent] {
        let writer = f.env.clone();
        let env_id = env.clone();
        *f.objects.before_conditional_update.lock().unwrap() = Some(Box::new(move || {
            writer.write_region(&env_id, slot, 1, b"B").unwrap();
        }));
        f.env.write_region(env, slot, 0, b"A").unwrap();
        let mut dst = [0; 2];
        f.env.read_region(env, slot, 0, &mut dst).unwrap();
        assert_eq!(dst, *b"AB");
        if env == &trial {
            assert_eq!(f.objects.read(&bytes, None).unwrap().data.bytes, b"00");
        }
    }
}

#[test]
fn overlapping_saves_refresh_a_stale_capture_after_a_version_conflict() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "input", TargetKind::Region, None)
        .unwrap();
    f.env
        .bind(&env, slot, region(&id("bytes", 1), 0, 3))
        .unwrap();
    let writer = f.env.clone();
    let env_id = env.clone();
    *f.objects.before_conditional_update.lock().unwrap() = Some(Box::new(move || {
        writer.remove(&env_id, slot).unwrap();
        writer.boundary(&env_id).unwrap();
        writer.save(&env_id).unwrap();
    }));
    let saved = f.env.save(&env).unwrap();
    let restored = f.env.restore_version(&saved).unwrap();
    assert_eq!(
        f.env.resolve(&restored, slot),
        Err(EnvironmentError::Unknown)
    );
}

#[test]
fn path_miss_and_destroy_release_an_outstanding_wait() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "file", TargetKind::Region, Some("/file"))
        .unwrap();
    let activity = id("activity", 1);
    f.activities.running(&activity, &env, pc(3));
    assert_eq!(
        f.env.access(
            &env,
            slot,
            &activity,
            pc(3),
            Access::OpenPath("/other".into())
        ),
        Err(EnvironmentError::InvalidPath)
    );
    assert_eq!(
        f.activities.get(&activity).unwrap().state,
        State::Running { cpu: 0 }
    );
    let path = Access::OpenPath("/file".into());
    assert!(matches!(
        f.env.access(&env, slot, &activity, pc(3), path),
        Ok(BindingAccess::Waiting(_))
    ));
    assert_eq!(
        field(f.events.events.lock().unwrap().last().unwrap(), "path"),
        &Value::Text("/file".into())
    );
    f.env.destroy(&env).unwrap();
    assert_eq!(f.activities.get(&activity).unwrap().state, State::Ready);
    assert_eq!(f.env.resolve(&env, slot), Err(EnvironmentError::Unknown));
}

#[test]
fn complete_unrelated_deletions_preserve_the_native_binding_revision() {
    let f = Fixture::new();
    f.env.watch_deletions().unwrap();
    let env = f.env.create().unwrap();
    let slot = f.env.declare(&env, "live", TargetKind::Region, None).unwrap();
    f.env.bind(&env, slot, region(&f.object("bytes", 8), 0, 8)).unwrap();
    let before = f.env.boundary_revision(&env).unwrap();
    f.events.inbox.lock().unwrap().push(Event {
        id: id("event", 9), kind: "object.deleted".into(), source: id("unused", 2),
        related: vec![], time_ns: 0, cause: None, attributes: vec![], content: Value::Unit,
    });
    f.env.resolve(&env, slot).unwrap();
    assert!(before.current());
}

#[test]
fn evicted_deletion_reopens_a_binding_after_an_unrelated_batch() {
    let f = Fixture::new();
    f.env.watch_deletions().unwrap();
    let env = f.env.create().unwrap();
    let backing = f.object("bytes", 8);
    let slot = f
        .env
        .declare(&env, "bytes", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&env, slot, region(&backing, 0, 8)).unwrap();
    f.env.boundary(&env).unwrap();
    f.objects.delete(&backing).unwrap();
    // Only the last 32 unrelated notifications survived the burst.
    f.events.inbox_overflow.store(true, core::sync::atomic::Ordering::Relaxed);
    for n in 8..40 {
        f.events.inbox.lock().unwrap().push(Event {
            id: id("event", n),
            kind: "object.deleted".into(),
            source: id("other", n),
            related: vec![],
            time_ns: 0,
            cause: None,
            attributes: vec![],
            content: Value::Unit,
        });
    }
    assert_eq!(
        f.env.resolve(&env, slot).unwrap().target,
        Target::Open(TargetKind::Region)
    );
}

#[test]
fn watched_boundaries_resolve_submitted_slots_without_provider_scans() {
    use core::sync::atomic::Ordering::Relaxed;
    let f = Fixture::new();
    f.env.watch_deletions().unwrap();
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "bytes", TargetKind::Region, None)
        .unwrap();
    let target = Target::Region(Region {
        object: f.object("bytes", 8),
        offset: 0,
        length: 8,
    });
    f.env.bind(&env, slot, target.clone()).unwrap();
    let hash = iface_object::ContentHash([9; 32]);
    f.env
        .remember_fragment_slots(&env, hash, vec![slot])
        .unwrap();
    let reads = f.objects.reads.load(Relaxed);
    let lists = f.objects.lists.load(Relaxed);
    let other = f.env.create().unwrap();
    let alias = f
        .env
        .declare(&other, "alias", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&other, alias, target.clone()).unwrap();
    for _ in 0..64 {
        f.env.boundary(&env).unwrap();
        let bindings = f.env.fragment_bindings(&env, hash).unwrap().unwrap();
        assert_eq!(bindings[0].target, target);
    }
    assert_eq!(f.objects.reads.load(Relaxed), reads);
    assert_eq!(f.objects.lists.load(Relaxed), lists);
    f.env.remove(&env, slot).unwrap();
    f.env.boundary(&env).unwrap();
    assert!(f.env.fragment_bindings(&env, hash).unwrap().is_none());
    assert_eq!(
        f.env
            .declare(&env, "bytes", TargetKind::Region, None)
            .unwrap(),
        slot
    );
    assert_eq!(
        f.env.fragment_bindings(&env, hash).unwrap().unwrap()[0].target,
        Target::Open(TargetKind::Region)
    );
    let Target::Region(region) = &target else {
        unreachable!()
    };
    f.objects.delete(&region.object).unwrap();
    f.env.object_deleted(&region.object);
    f.env.bind(&other, alias, target).unwrap();
    f.env.boundary(&other).unwrap();
    assert_eq!(
        f.env.resolve(&other, alias).unwrap().target,
        Target::Open(TargetKind::Region)
    );
}

#[test]
fn resident_table_reads_skip_the_registry_and_observe_late_inbox_deletions() {
    use core::sync::atomic::Ordering::Relaxed;
    let f = Fixture::new();
    let backing = f.object("region", 8);
    let env = f.env.create().unwrap();
    let slot = f
        .env
        .declare(&env, "bytes", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&env, slot, region(&backing, 0, 8)).unwrap();
    f.env.watch_deletions().unwrap();
    f.env.boundary(&env).unwrap();
    let locks = f.registry_locks.load(Relaxed);
    let drains = f.events.drains.load(Relaxed);
    assert!(f.env.boundary_revision(&env).is_some());
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.find(&env, "bytes").unwrap(), slot);
    assert_eq!(
        (
            f.registry_locks.load(Relaxed),
            f.events.drains.load(Relaxed)
        ),
        (locks, drains)
    );
    f.events.inbox.lock().unwrap().push(Event {
        id: id("event", 511),
        kind: "object.deleted".into(),
        source: backing,
        related: vec![],
        time_ns: 1,
        cause: None,
        attributes: vec![],
        content: Value::Unit,
    });
    assert_eq!(
        f.env.resolve(&env, slot).unwrap().target,
        Target::Open(TargetKind::Region)
    );
    assert_eq!(f.events.drains.load(Relaxed), drains + 1);
}

#[test]
fn native_boundary_revision_tracks_only_its_provider_table() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let other = f.env.create().unwrap();
    let before = f.env.boundary_revision(&env).unwrap();
    let other_before = f.env.boundary_revision(&other).unwrap();
    assert!(before.current());
    assert!(before.same_snapshot(&f.env.boundary_revision(&env).unwrap()));
    assert!(!before.same_snapshot(&other_before));

    let slot = f.env.declare(&env, "native", TargetKind::Region, None).unwrap();
    f.env.watch_deletions().unwrap();
    let backing = f.object("region", 8);
    f.env.bind(&env, slot, region(&backing, 0, 8)).unwrap();
    f.env.boundary(&env).unwrap();

    let after = f.env.boundary_revision(&env).unwrap();
    assert!(!before.current());
    assert!(after.current() && other_before.current());
    assert_eq!(before.native_operand().0, after.native_operand().0);
    assert_ne!(before.native_operand().1, after.native_operand().1);
}

#[test]
fn deleting_recipient_resolves_delivered_and_capacity_blocked_requests_once() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let worker = f.object("agent", 0);
    let slot = f.env.declare(&env, "worker", TargetKind::Interface, None).unwrap();
    let interface = Interface {
        signature: Signature { parameters: vec![], returns: vec![ValueType::U64] },
        implementor: Implementor::Agent(worker.clone()),
    };
    f.env.bind(&env, slot, Target::Interface(interface)).unwrap();
    let start = |number| {
        let caller = CallContext {
            agent: id("agent", 1),
            activity: id("activity", number),
        };
        f.activities.running(&caller.activity, &env, pc(5));
        let CallOutcome::Pending(request) = f.env.invoke(&caller, &env, slot, vec![]).unwrap() else {
            panic!("expected an outstanding call");
        };
        f.activities.wait(&caller.activity, pc(6), WaitCondition::InterfaceReply(request.clone())).unwrap();
        (caller.activity, request)
    };
    let (finished, success) = start(50);
    let delivered = start(51);
    f.env.reply(&finished, &success, &worker, &[Value::U64(9)]).unwrap();
    f.events.at_capacity.store(true, core::sync::atomic::Ordering::Relaxed);
    let blocked = start(52);
    let watch = f.events.capacity_watch.lock().unwrap().clone().unwrap();
    assert!(watch.upgrade().is_some());

    // Delete during another call's first publication. A later transport failure
    // must not replace the terminal result already delivered by deletion.
    let deleting_env = f.env.clone();
    let deleting_objects = f.objects.clone();
    let recipient = worker.clone();
    *f.events.before_publish_failure.lock().unwrap() = Some(Box::new(move || {
        deleting_objects.delete(&recipient).unwrap();
        deleting_env.object_deleted(&recipient);
    }));
    f.events.at_capacity.store(false, Ordering::Relaxed);
    f.events.fail_next.store(true, Ordering::Relaxed);
    let caller = CallContext {
        agent: id("agent", 1),
        activity: id("activity", 53),
    };
    f.activities.running(&caller.activity, &env, pc(5));
    assert_eq!(
        f.env.invoke(&caller, &env, slot, vec![]),
        Err(CallError::Failed("receiving Agent was deleted".into())),
    );
    f.env.object_deleted(&worker);
    assert!(watch.upgrade().is_none());
    assert_eq!(f.env.take_reply_result(&finished, &success), Some(Ok(vec![Value::U64(9)])));
    for (activity, request) in [delivered, blocked] {
        assert_eq!(f.activities.get(&activity).unwrap().state, State::Ready);
        assert!(f.env.reply(&activity, &request, &worker, &[Value::U64(1)]).is_err());
        assert!(matches!(f.env.take_reply_result(&activity, &request), Some(Err(CallError::Failed(_)))));
        assert_eq!(f.env.take_reply_result(&activity, &request), None);
    }
}

#[test]
fn real_agent_call_edges_balance_at_every_terminal_request_boundary() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let worker = f.object("agent", 0);
    let slot = f.env.declare(&env, "callee", TargetKind::Interface, None).unwrap();
    f.env.bind(&env, slot, Target::Interface(Interface {
        signature: Signature { parameters: vec![], returns: vec![] },
        implementor: Implementor::Agent(worker.clone()),
    })).unwrap();
    let caller = CallContext { agent: id("agent", 1), activity: id("activity", 42) };
    let pair = || {
        let changes = core::mem::take(&mut *f.activities.graph.0.lock().unwrap());
        assert_eq!(changes, [(worker.random, caller.agent.random, true), (worker.random, caller.agent.random, false)]);
    };
    let pending = || {
        let CallOutcome::Pending(req) = f.env.invoke(&caller, &env, slot, vec![]).unwrap() else { panic!("pending callee") };
        req
    };
    f.activities.running(&caller.activity, &env, pc(1));
    let req = pending();
    let mut reads = 0;
    iface_event::ActivityPublicationWait::with_call_subscribers(f.env.as_ref(), &[worker.random], &mut |edges| {
        assert_eq!(edges, [(worker.random,caller.agent.random)]);
        reads += 1;
    });
    assert_eq!(reads,1);
    f.env.reply(&caller.activity, &req, &worker, &[]).unwrap();
    assert!(f.env.take_reply_result(&caller.activity, &req).is_some());
    pair();
    let req = pending();
    f.activities.cancel(&caller.activity).unwrap();
    assert!(f.env.take_reply_result(&caller.activity, &req).is_none());
    pair();
    f.activities.running(&caller.activity, &env, pc(2));
    f.events.fail_next.store(true, core::sync::atomic::Ordering::Relaxed);
    assert!(f.env.invoke(&caller, &env, slot, vec![]).is_err());
    pair();
    let req = pending();
    f.objects.delete(&worker).unwrap();
    f.env.object_deleted(&worker);
    assert!(matches!(f.env.take_reply_result(&caller.activity, &req), Some(Err(_))));
    pair();
}

#[test]
fn path_edits_keep_open_regions_and_preserve_saved_and_forked_names() {
    use iface_environment::{FileEntry, FilePathError};
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/tmp", 0o777).unwrap();
    f.env.mkdir(&env, "/tmp/dir", 0o711).unwrap();
    let slot = f
        .env
        .declare(&env, "source", TargetKind::Region, Some("/tmp/dir/file"))
        .unwrap();
    let original = Target::Region(Region {
        object: f.object("bytes", 4),
        offset: 0,
        length: 4,
    });
    f.env.bind(&env, slot, original.clone()).unwrap();
    f.env.chmod(&env, "/tmp/dir/file", 0o600).unwrap();
    let child = f.env.fork(&env, ForkMode::Shared).unwrap();
    let saved = f.env.save(&env).unwrap();
    assert_eq!(f.env.rmdir(&env, "/tmp/dir"), Err(FilePathError::NotEmpty));
    assert_eq!(
        f.env.rename_path(&env, "/tmp/dir", "/tmp/dir/nested"),
        Err(FilePathError::InvalidPath)
    );
    assert_eq!(
        f.env.lookup_file(&env, "/tmp/new/file").unwrap(),
        FileEntry::Absent
    );
    f.env.mkdir(&env, "/tmp/new", 0o700).unwrap();
    f.env.rename_path(&env, "/tmp/dir", "/tmp/new").unwrap();
    assert_eq!(f.env.file_mode(&env, "/tmp/new").unwrap(), Some(0o711));
    assert_eq!(f.env.file_mode(&env, "/tmp/new/file").unwrap(), Some(0o600));
    assert_eq!(
        f.env.lookup_file(&env, "/tmp/dir").unwrap(),
        FileEntry::Absent
    );
    f.env.unlink_file(&child, "/tmp/dir/file").unwrap();
    assert_eq!(
        f.env.lookup_file(&child, "/tmp/dir/file").unwrap(),
        FileEntry::Absent
    );
    assert!(
        matches!(f.env.lookup_file(&env, "/tmp/new/file").unwrap(), FileEntry::File(b) if b.target == original)
    );
    f.env.unlink_file(&env, "/tmp/new/file").unwrap();
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, original);
    f.env.rmdir(&env, "/tmp/new").unwrap();
    let bytes = f.objects.read(&env, Some(saved.version)).unwrap().data;
    let mut snapshot = BindingTable::from_snapshot(BindingSnapshot::decode(&bytes).unwrap());
    assert!(
        matches!(snapshot.lookup_path("/tmp/dir/file"), FileEntry::File(b) if b.target == original)
    );
}

#[test]
fn renaming_over_an_open_path_publishes_one_directory_state() {
    use iface_environment::FileEntry;
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let target = |name, path| {
        let slot = f
            .env
            .declare(&env, name, TargetKind::Region, Some(path))
            .unwrap();
        let file = Target::Region(Region {
            object: f.object("bytes", 4),
            offset: 0,
            length: 4,
        });
        f.env.bind(&env, slot, file.clone()).unwrap();
        (slot, file)
    };
    let (_a, first) = target("from", "/work/a");
    let (b, old) = target("to", "/work/b");
    let service = f.env.clone();
    let id = env.clone();
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let gate = start.clone();
    let watcher = thread::spawn(move || {
        gate.wait();
        for _ in 0..100 {
            let view = service.file_view(&id).unwrap();
            let a = FileEntry::lookup(&view, "/work/a");
            let b = FileEntry::lookup(&view, "/work/b");
            let FileEntry::File(b) = b else {
                panic!("replacement disappeared")
            };
            match a {
                FileEntry::File(a) => {
                    assert_eq!(a.target, first);
                    assert_eq!(b.target, old);
                }
                FileEntry::Absent => assert_eq!(b.target, first),
                _ => panic!("unexpected source type"),
            }
        }
    });
    start.wait();
    f.env.rename_path(&env, "/work/a", "/work/b").unwrap();
    watcher.join().unwrap();
    assert!(f.env.resolve(&env, b).unwrap().path.is_none());
    f.env.unlink_file(&env, "/work/b").unwrap();
    assert_eq!(
        f.env.lookup_file(&env, "/work").unwrap(),
        FileEntry::Directory
    );
}

#[test]
fn staged_outputs_share_live_quota_and_publish_all_or_none() {
    use alloc::string::String;
    use iface_environment::{FileEntry, FilePathError, LocalDirectory};
    let f = Fixture::new();
    let view = f.env.create().unwrap();
    let a = f.object("bytes", 1);
    let b = f.object("bytes", 1);
    let reserve = |writer, p: &str, n| f.env.reserve_local_output(&view, writer, p, n);
    let absent = |p: &str| assert_eq!(f.env.lookup_file(&view, p), Ok(FileEntry::Absent));
    f.env.mkdir(&view, "/w", 0o700).unwrap();
    assert_eq!(reserve(&a, "/w/a", 1), Err(FilePathError::Unsupported));
    f.env.set_local_directory(&view, "/w", Some(LocalDirectory { quota_bytes: Some(9) })).unwrap();
    assert!(reserve(&a, "/w/../bad", 1).is_err());
    reserve(&a, "/w/a", 4).unwrap();
    reserve(&a, "/w/b", 5).unwrap();
    absent("/w/a");
    assert!(reserve(&b, "/w/c", 1).is_err());
    f.env.cancel_local_outputs(&view, &a, Some("/w/b"));
    reserve(&b, "/w/c", 5).unwrap();
    assert!(reserve(&a, "/w/b", 5).is_err());
    f.env.cancel_local_outputs(&view, &b, None);
    reserve(&a, "/w/b", 5).unwrap();
    let region = |n| Region { object: f.object("bytes", n), offset: 0, length: n as u64 };
    let mut files = alloc::collections::BTreeMap::from([
        (String::from("/w/a"), (0o640, region(4))),
        (String::from("/w/b"), (0o600, region(6))),
    ]);
    assert!(f.env.publish_local_outputs(&view, &a, &files, &|| false).is_err());
    absent("/w/a");
    files.get_mut("/w/b").unwrap().1 = region(5);
    assert!(f.env.publish_local_outputs(&view, &a, &files, &|| true).is_err());
    absent("/w/a");
    f.env.chmod(&view, "/w", 0o500).unwrap();
    assert_eq!(f.env.publish_local_outputs(&view, &a, &files, &|| false), Err(FilePathError::PermissionDenied));
    absent("/w/a");
    f.env.chmod(&view, "/w", 0o700).unwrap();
    f.env.mkdir(&view, "/w/b", 0o700).unwrap();
    assert!(f.env.publish_local_outputs(&view, &a, &files, &|| false).is_err());
    absent("/w/a");
    f.env.cancel_local_outputs(&view, &a, None);
    let (_, file) = files.remove_entry("/w/b").unwrap();
    files.insert("/w/d".into(), file);
    reserve(&b, "/w/a", 4).unwrap();
    reserve(&b, "/w/d", 5).unwrap();
    f.env.publish_local_outputs(&view, &b, &files, &|| false).unwrap();
    for (p, (mode, r)) in files {
        let FileEntry::File(binding) = f.env.lookup_file(&view, &p).unwrap() else { panic!() };
        assert_eq!(binding.target, Target::Region(r));
        assert_eq!(f.env.file_mode(&view, &p), Ok(Some(mode)));
    }
    assert!(reserve(&a, "/w/e", 1).is_err());
}

#[test]
fn local_creation_publishes_one_winner_and_inherits_only_published_policy() {
    use iface_environment::{FileEntry, FilePathError, LocalCreate, LocalDirectory};
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let rule = LocalDirectory {
        quota_bytes: Some(1 << 20),
    };
    f.env.mkdir(&env, "/work", 0o755).unwrap();
    f.env
        .set_local_directory(&env, "/work", Some(rule))
        .unwrap();
    f.env.mkdir(&env, "/work/sub", 0o755).unwrap();
    assert_eq!(
        f.env.local_directory(&env, "/work/sub/new").unwrap(),
        Some(rule)
    );
    assert_eq!(
        f.env.local_directory(&env, "/workbench/file").unwrap(),
        None
    );
    let region = |n| Region {
        object: f.object("bytes", n),
        offset: 0,
        length: n as u64,
    };
    assert_eq!(
        f.env
            .create_local_file(&env, "/outside", 0o600, region(4))
            .unwrap(),
        LocalCreate::Outside
    );
    assert_eq!(
        f.env
            .create_local_file(&env, "/work/absent/file", 0o600, region(4)),
        Err(FilePathError::Missing)
    );
    let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let gate = gate.clone();
        let service = f.env.clone();
        let id = env.clone();
        let prepared = region(4);
        workers.push(thread::spawn(move || {
            gate.wait();
            service
                .create_local_file(&id, "/work/sub/one", 0o640, prepared)
                .unwrap()
        }));
    }
    let results: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, LocalCreate::Created(_)))
            .count(),
        1
    );
    assert!(results.contains(&LocalCreate::Occupied));
    assert_eq!(f.env.file_mode(&env, "/work/sub/one").unwrap(), Some(0o640));
    let snapshot = f.env.save(&env).unwrap();
    f.env.set_local_directory(&env, "/work", None).unwrap();
    assert_eq!(
        f.env.local_directory(&env, "/work/sub/new").unwrap(),
        Some(rule)
    );
    let trial = f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap();
    assert!(matches!(
        f.env
            .create_local_file(&trial, "/work/sub/trial", 0o600, region(4))
            .unwrap(),
        LocalCreate::Created(_)
    ));
    assert_eq!(
        f.env.lookup_file(&env, "/work/sub/trial").unwrap(),
        FileEntry::Absent
    );
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.local_directory(&env, "/work/sub/new").unwrap(), None);
    assert!(matches!(
        f.env.lookup_file(&env, "/work/sub/one").unwrap(),
        FileEntry::File(_)
    ));
    let record = f.objects.read(&env, Some(snapshot.version)).unwrap();
    let restored = BindingTable::from_snapshot(BindingSnapshot::decode(&record.data).unwrap());
    assert_eq!(restored.local_policy("/work/new"), Some(rule));
}

#[test]
fn growing_a_local_window_preserves_other_environments_and_queued_bindings() {
    use iface_environment::{FilePathError, LocalDirectory};
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/work", 0o755).unwrap();
    f.env.set_local_directory(&env, "/work", Some(LocalDirectory { quota_bytes: None })).unwrap();
    let slot = f.env.declare(&env, "input", TargetKind::Region, Some("/work/input")).unwrap();
    let other = f.env.declare(&env, "other", TargetKind::Region, Some("/work/other")).unwrap();
    let original = Region { object: f.object("bytes", 17), offset: 6, length: 7 };
    let dedicated = Region { object: f.object("bytes", 11), offset: 0, length: 11 };
    f.env.bind(&env, slot, Target::Region(original.clone())).unwrap();
    f.env.bind(&env, other, Target::Region(original.clone())).unwrap();
    let peer = f.env.fork(&env, ForkMode::Shared).unwrap();
    f.env.bind(&env, other, Target::Region(dedicated.clone())).unwrap();
    assert_eq!(f.env.grow_local_file(&env, slot, &original, 14), Err(FilePathError::InvalidPath));
    f.env.replace_local_file_backing(&env, slot, &original, dedicated.clone()).unwrap();
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, Target::Region(dedicated.clone()));
    assert_eq!(f.env.resolve(&peer, slot).unwrap().target, Target::Region(original.clone()));
    assert_eq!(f.env.resolve(&env, other).unwrap().target, Target::Region(dedicated.clone()));
    assert_eq!(f.env.replace_local_file_backing(&env, slot, &original, dedicated.clone()), Err(FilePathError::Busy));
    assert_eq!(f.env.replace_local_file_backing(&env, other, &original, dedicated.clone()), Err(FilePathError::Busy));
    f.env.boundary(&env).unwrap();
    assert_eq!(f.env.resolve(&env, other).unwrap().target, Target::Region(dedicated.clone()));
    f.objects.update(&dedicated.object, ObjectData { bytes: vec![0; 22], references: Vec::new() }).unwrap();
    f.env.grow_local_file(&env, slot, &dedicated, 22).unwrap();
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, Target::Region(Region { length: 22, ..dedicated.clone() }));
    f.env.unlink_file(&env, "/work/input").unwrap();
    let grown = Region { length: 22, ..dedicated };
    assert_eq!(f.env.grow_local_file(&env, slot, &grown, 44), Err(FilePathError::Missing));
}

fn local_window(f: &Fixture, env: &ObjectId, path: &str) -> iface_environment::OpenLocalFile {
    let iface_environment::FileEntry::File(b) = f.env.lookup_file(env, path).unwrap() else {
        panic!("expected a named binding");
    };
    let Target::Region(r) = b.target else { panic!("expected a file") };
    f.env.open_local_file(env, b.slot, &r).unwrap().unwrap()
}

fn new_files(f: &Fixture, quota: u64, names: &[&str]) -> ObjectId {
    use iface_environment::{LocalCreate, LocalDirectory};
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/work", 0o755).unwrap();
    f.env.set_local_directory(&env, "/work", Some(LocalDirectory { quota_bytes: Some(quota) })).unwrap();
    for path in names {
        let backing = Region { object: f.object("bytes", 4096), offset: 0, length: 4096 };
        assert!(matches!(f.env.create_local_file(&env, path, 0o600, backing), Ok(LocalCreate::Created(_))));
    }
    env
}

fn publish_eof(f: &Fixture, env: &ObjectId, writer: &ObjectId, file: &iface_environment::OpenLocalFile, eof: u64) {
    f.env.reserve_local_eof(env, file.id, writer, eof).unwrap();
    f.env.publish_local_files(env, writer, &[iface_environment::LocalFileUpdate {
        file: file.id, expected: file.backing.clone(), backing: file.backing.clone(), eof,
    }]).unwrap();
}

#[test]
fn trial_and_saved_files_keep_eof_and_charge_aliases_once() {
    use iface_environment::FilePathError;
    let f = Fixture::new();
    let env = new_files(&f, 10, &["/work/data", "/work/next"]);
    let writer = f.object("writer", 0);
    let file = local_window(&f, &env, "/work/data");
    let alias = f.env.declare(&env, "alias", TargetKind::Region, Some("/work/alias")).unwrap();
    f.env.bind(&env, alias, Target::Region(file.backing.clone())).unwrap();
    let other_name = local_window(&f, &env, "/work/alias");
    assert_eq!(other_name.id, file.id);
    publish_eof(&f, &env, &writer, &file, 7);
    f.env.close_local_file(&env, file.id);
    f.env.close_local_file(&env, other_name.id);
    let saved = f.env.save(&env).unwrap();
    let restored = f.env.restore_version(&saved).unwrap();
    let trial = f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap();
    for copy in [&restored, &trial] {
        let data = local_window(&f, copy, "/work/data");
        let same = local_window(&f, copy, "/work/alias");
        assert_eq!((data.id, data.eof, data.backing.length), (same.id, 7, 4096));
        assert_eq!(same.eof, 7);
        if copy == &trial { assert_ne!(file.backing.object, data.backing.object); }
        let other = local_window(&f, copy, "/work/next");
        assert_eq!(f.env.reserve_local_eof(copy, other.id, &writer, 4), Err(FilePathError::Environment(EnvironmentError::Exhausted)));
        f.env.reserve_local_eof(copy, other.id, &writer, 3).unwrap();
        f.env.cancel_local_eof(copy, other.id, &writer);
        for id in [data.id, same.id, other.id] { f.env.close_local_file(copy, id); }
    }
}

#[test]
fn reserved_and_unlinked_bytes_follow_the_writer_and_last_open_reference() {
    let f = Fixture::new();
    let env = new_files(&f, 10, &["/work/one", "/work/two"]);
    let w = f.object("writer", 1);
    let first = local_window(&f, &env, "/work/one");
    let mapping = local_window(&f, &env, "/work/one");
    let other = local_window(&f, &env, "/work/two");
    publish_eof(&f, &env, &w, &first, 7);
    f.env.reserve_local_eof(&env, first.id, &w, 10).unwrap();
    assert!(f.env.reserve_local_eof(&env, other.id, &w, 1).is_err());
    f.env.cancel_local_eof(&env, first.id, &w);
    f.env.reserve_local_eof(&env, other.id, &w, 3).unwrap();
    f.env.cancel_local_eof(&env, other.id, &w);
    f.env.reserve_local_eof(&env, first.id, &w, 4).unwrap();
    assert!(f.env.reserve_local_eof(&env, other.id, &w, 4).is_err());
    publish_eof(&f, &env, &w, &first, 4);
    f.env.unlink_file(&env, "/work/one").unwrap();
    f.env.close_local_file(&env, first.id);
    assert!(f.env.reserve_local_eof(&env, other.id, &w, 7).is_err());
    f.env.close_local_file(&env, mapping.id);
    publish_eof(&f, &env, &w, &other, 10);
    f.env.close_local_file(&env, other.id);
}

#[test]
fn grouped_file_publication_checks_all_members_and_retains_a_replaced_description() {
    use iface_environment::{FileEntry, LocalFileUpdate};
    let f = Fixture::new();
    let env = new_files(&f, 100, &["/work/one", "/work/two"]);
    let w = f.object("writer", 0);
    let first = local_window(&f, &env, "/work/one");
    let second = local_window(&f, &env, "/work/two");
    let FileEntry::File(binding) = f.env.lookup_file(&env, "/work/one").unwrap() else { panic!() };
    let replacement = Region { object: f.object("bytes", 4), offset: 0, length: 4 };
    f.env.bind(&env, binding.slot, Target::Region(replacement.clone())).unwrap();
    f.env.boundary(&env).unwrap();
    let mut updates = [(&first, 7), (&second, 2)].map(|(file, eof)| {
        f.env.reserve_local_eof(&env, file.id, &w, eof).unwrap();
        LocalFileUpdate { file: file.id, expected: file.backing.clone(), backing: file.backing.clone(), eof }
    });
    updates[1].eof = 3;
    assert!(f.env.publish_local_files(&env, &w, &updates).is_err());
    let unchanged = local_window(&f, &env, "/work/two");
    assert_eq!(unchanged.eof, 0);
    f.env.close_local_file(&env, unchanged.id);
    updates[1].eof = 2;
    f.env.publish_local_files(&env, &w, &updates).unwrap();
    let current = local_window(&f, &env, "/work/one");
    assert_ne!(first.id, current.id);
    assert_eq!((current.backing, current.eof), (replacement, 4));
    assert_eq!(local_window(&f, &env, "/work/two").eof, 2);
    // The old file is still open and consumes its seven published bytes.
    assert!(f.env.reserve_local_eof(&env, second.id, &w, 90).is_err());
    f.env.close_local_file(&env, first.id);
    assert!(f.env.reserve_local_eof(&env, second.id, &w, 90).is_ok());
}

#[test]
fn local_links_keep_identity_count_and_distinguish_nested_declarations() {
    use iface_environment::{FilePathError, LocalDirectory, LocalLink};
    let f = Fixture::new();
    let env = new_files(&f, 16, &["/work/input"]);
    let source = local_window(&f, &env, "/work/input");
    let stat = |file| f.env.local_file_links(&env, file).unwrap().unwrap();
    let initial = stat(source.id);
    assert_eq!(initial.count, 1);
    f.env.mkdir(&env, "/work/sub", 0o755).unwrap();
    f.env.mkdir(&env, "/work/nested", 0o755).unwrap();
    f.env.set_local_directory(&env, "/work/nested", Some(LocalDirectory { quota_bytes: Some(16) })).unwrap();
    assert_eq!(f.env.link_local_file(&env, "/work/input", "/work/nested/out"), Ok(LocalLink::CrossDevice));
    assert_eq!(f.env.link_local_file(&env, "/work/input", "/outside"), Ok(LocalLink::CrossDevice));
    assert_eq!(f.env.link_local_file(&env, "/work/input", "/work/sub/out"), Ok(LocalLink::Linked));
    assert_eq!(f.env.link_local_file(&env, "/work/input", "/work/sub/out"), Ok(LocalLink::Occupied));
    let alias = local_window(&f, &env, "/work/sub/out");
    assert_eq!(source.id, alias.id);
    assert_eq!(stat(source.id).inode, initial.inode);
    assert_eq!(stat(alias.id).count, 2);
    f.env.chmod(&env, "/work/sub/out", 0o640).unwrap();
    assert_eq!(f.env.file_mode(&env, "/work/input").unwrap(), Some(0o640));
    f.env.chmod(&env, "/work/sub", 0o555).unwrap();
    assert_eq!(f.env.link_local_file(&env, "/work/input", "/work/sub/denied"), Err(FilePathError::PermissionDenied));
    f.env.unlink_file(&env, "/work/input").unwrap();
    assert_eq!(stat(alias.id).count, 1);
    f.env.close_local_file(&env, source.id);
    f.env.close_local_file(&env, alias.id);
    let reopened = local_window(&f, &env, "/work/sub/out");
    assert_eq!(stat(reopened.id).inode, initial.inode);
    f.env.chmod(&env, "/work/sub", 0o755).unwrap();
    f.env.unlink_file(&env, "/work/sub/out").unwrap();
    assert_eq!(stat(reopened.id).count, 0);
    f.env.close_local_file(&env, reopened.id);
}

#[test]
fn file_timestamps_follow_links_open_files_and_environment_versions() {
    use iface_environment::{
        FileTime, FileTimeEdit, FileTimeTarget as At, FileTimes, LocalFileUpdate,
    };

    let f = Fixture::new();
    let env = new_files(&f, 10, &["/work/source"]);
    let file = local_window(&f, &env, "/work/source");
    f.env
        .link_local_file(&env, "/work/source", "/work/alias")
        .unwrap();
    let saved_before = f.env.save(&env).unwrap();
    let accessed = FileTime {
        seconds: -17,
        nanoseconds: 42,
    };
    let modified = FileTime::from_unix_ns(3_123_456_789);
    let later = FileTime::from_unix_ns(7_765_432_100);
    let edited = FileTimeEdit {
        accessed: Some(accessed),
        modified: None,
        changed: later,
    };
    f.env
        .set_file_times(&env, At::Path("/work"), edited)
        .unwrap();
    f.env
        .set_file_times(&env, At::Open(file.id), edited)
        .unwrap();

    // A writer's publication can finish after a more recent metadata update.
    let writer = f.object("writer", 3);
    f.env.reserve_local_eof(&env, file.id, &writer, 3).unwrap();
    let update = LocalFileUpdate {
        file: file.id,
        expected: file.backing.clone(),
        backing: file.backing.clone(),
        eof: 3,
    };
    f.env
        .publish_local_files_at(&env, &writer, &[update], &[Some(modified)])
        .unwrap();
    let expected = FileTimes {
        accessed,
        modified,
        changed: later,
    };
    let unchanged = f.env.restore_version(&saved_before).unwrap();
    assert_eq!(
        f.env
            .file_times(&unchanged, At::Path("/work/source"))
            .unwrap(),
        FileTimes::default()
    );
    let saved = f.env.save(&env).unwrap();
    for child in [
        f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap(),
        f.env.restore_version(&saved).unwrap(),
    ] {
        f.env.rename_path(&child, "/work", "/renamed").unwrap();
        assert_eq!(
            f.env
                .file_times(&child, At::Path("/renamed"))
                .unwrap()
                .accessed,
            accessed
        );
        assert_eq!(
            f.env
                .file_times(&child, At::Path("/renamed/alias"))
                .unwrap(),
            expected
        );
        f.env
            .set_file_times(
                &child,
                At::Path("/renamed/source"),
                FileTimeEdit {
                    modified: Some(later),
                    ..edited
                },
            )
            .unwrap();
        assert_eq!(
            f.env
                .file_times(&child, At::Path("/renamed/alias"))
                .unwrap()
                .modified,
            later
        );
    }
    f.env.unlink_file(&env, "/work/source").unwrap();
    f.env.unlink_file(&env, "/work/alias").unwrap();
    assert_eq!(f.env.file_times(&env, At::Open(file.id)).unwrap(), expected);
    f.env.close_local_file(&env, file.id);
    assert!(f.env.file_times(&env, At::Open(file.id)).is_err());
}

fn pending_call_fixture() -> (Fixture, ObjectId, iface_environment::Slot, ObjectId, CallContext) {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let worker = f.object("agent", 0);
    let slot = f.env.declare(&env, "callee", TargetKind::Interface, None).unwrap();
    f.env.bind(&env, slot, Target::Interface(Interface {
        signature: Signature { parameters: vec![], returns: vec![] },
        implementor: Implementor::Agent(worker.clone()),
    })).unwrap();
    let caller = CallContext { agent: id("agent", 1), activity: id("activity", 42) };
    f.activities.running(&caller.activity, &env, pc(1));
    (f, env, slot, worker, caller)
}

#[test]
fn unrelated_lookups_take_no_extra_registry_locks_for_a_pending_request() {
    use core::sync::atomic::Ordering::Relaxed;
    let (f, env, slot, _, caller) = pending_call_fixture();
    let lookups = || {
        let before = f.registry_locks.load(Relaxed);
        for _ in 0..1024 {
            assert_eq!(f.env.find(&env, "callee").unwrap(), slot);
        }
        f.registry_locks.load(Relaxed) - before
    };
    let idle = lookups();
    assert!(matches!(f.env.invoke(&caller, &env, slot, vec![]), Ok(CallOutcome::Pending(_))));
    let pending = lookups();
    std::println!("lookup_registry_locks calls=1024 idle={idle} pending={pending}");
    assert_eq!(pending, idle);
}

#[test]
fn overlapping_request_keeps_an_unconsumed_reply_out_of_recipient_deletion() {
    let (f, env, slot, worker, caller) = pending_call_fixture();
    let invoke = || {
        let CallOutcome::Pending(id) = f.env.invoke(&caller, &env, slot, vec![]).unwrap()
        else { panic!("pending Agent call") };
        id
    };
    let first = invoke();
    f.env.reply(&caller.activity, &first, &worker, &[]).unwrap();
    let second = invoke();
    assert_ne!(first, second);
    Environments::recipient_deleted(f.env.as_ref(), &worker);
    assert_eq!(f.env.take_reply_result(&caller.activity, &first), Some(Ok(vec![])));
    assert!(matches!(f.env.take_reply_result(&caller.activity, &second), Some(Err(_))));
    assert_eq!(f.env.retained_request_count(), 0);
}

#[test]
fn maintenance_rotates_through_backlog_without_disturbing_a_live_reply() {
    let (f, env, slot, worker, caller) = pending_call_fixture();
    for _ in 0..49 {
        assert!(matches!(f.env.invoke(&caller, &env, slot, vec![]), Ok(CallOutcome::Pending(_))));
    }
    let other = CallContext { activity: id("activity", 43), ..caller.clone() };
    f.activities.running(&other.activity, &env, pc(1));
    let CallOutcome::Pending(request) = f.env.invoke(&other, &env, slot, vec![]).unwrap() else { panic!("pending") };
    f.env.reap_ended_callers();
    f.activities.cancel(&caller.activity).unwrap();
    f.env.reap_ended_callers();
    assert!((34..=35).contains(&f.env.retained_request_count()));
    f.env.reply(&other.activity, &request, &worker, &[]).unwrap();
    assert!(f.env.take_reply_result(&other.activity, &request).is_some());
    for _ in 0..3 { f.env.reap_ended_callers(); }
    assert_eq!(f.env.retained_request_count(), 0);
}

#[test]
fn promoted_files_remain_shared_after_last_close_and_rename() {
    let f = Fixture::new();
    let env = new_files(&f, 8192, &["/work/data", "/work/other"]);
    let opened = |path| {
        let iface_environment::FileEntry::File(b) = f.env.lookup_file(&env, path).unwrap() else {
            panic!("missing local file")
        };
        let Target::Region(r) = b.target else { panic!("expected local region") };
        f.env.open_local_file_with_sharing(&env, b.slot, &r).unwrap().unwrap()
    };
    let (file, shared) = opened("/work/data");
    assert!(!shared);
    f.env.promote_local_file(&env, file.id, None).unwrap();
    f.env.close_local_file(&env, file.id);
    f.env.rename_path(&env, "/work/data", "/work/renamed").unwrap();
    let (renamed, shared) = opened("/work/renamed");
    assert!(shared);
    f.env.close_local_file(&env, renamed.id);
    let (other, shared) = opened("/work/other");
    assert!(!shared);
    f.env.close_local_file(&env, other.id);
}

#[test]
fn directory_identity_survives_moves_forks_and_storage_but_not_removal() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    let ino = |env: &ObjectId, name: &str| f.env.directory_inode(env, name).unwrap();
    assert_eq!(ino(&env, "/"), Some(1));
    assert_eq!(ino(&env, "/missing"), None);
    let slot = f.env.declare(&env, "header", TargetKind::Region, Some("/usr/include/arch/header")).unwrap();
    let usr = ino(&env, "/usr").unwrap();
    let arch = ino(&env, "/usr/include/arch").unwrap();
    assert_ne!(usr, arch);
    assert_ne!(arch, u64::from(slot) + 3);
    f.env.mkdir(&env, "/empty", 0o700).unwrap();
    let empty = ino(&env, "/empty").unwrap();
    let shared = f.env.fork(&env, ForkMode::Shared).unwrap();
    let trial = f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap();
    let version = f.env.save(&env).unwrap();
    let saved = f.env.restore_version(&version).unwrap();
    f.env.rename_path(&env, "/usr", "/moved").unwrap();
    assert_eq!(ino(&env, "/moved"), Some(usr));
    assert_eq!(ino(&env, "/moved/include/arch"), Some(arch));
    f.env.remove(&env, slot).unwrap();
    assert_eq!(ino(&env, "/moved/include/arch"), None);
    f.env.declare(&env, "next", TargetKind::Region, Some("/moved/include/arch/new")).unwrap();
    assert_ne!(ino(&env, "/moved/include/arch"), Some(arch));
    f.env.rmdir(&env, "/empty").unwrap();
    f.env.mkdir(&env, "/empty", 0o700).unwrap();
    assert_ne!(ino(&env, "/empty"), Some(empty));
    for id in [shared, trial, saved] {
        assert_eq!(ino(&id, "/usr/include/arch"), Some(arch));
        assert_eq!(ino(&id, "/empty"), Some(empty));
        assert_eq!(ino(&id, "/moved"), None);
    }
}

#[test]
fn symlink_names_move_atomically_and_saved_views_keep_their_own_identity() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    f.env.mkdir(&parent, "/work", 0o700).unwrap();
    assert!(f.env.file_symlinks(&parent).unwrap().is_none());
    f.env.probe_external_open(&parent, "/absent", None).unwrap();
    f.env.probe_external_open(&parent, "/work/link", None).unwrap();
    f.env.probe_external_open(&parent, "/work/link/hidden", None).unwrap();
    assert!(f.env.create_symlink(&parent, "/work/link", b"../raw-\xff").unwrap());
    assert!(!f.env.create_symlink(&parent, "/work/link", b"other").unwrap());
    assert!(f.env.mkdir(&parent, "/work/link", 0o700).is_err());
    let view = f.env.file_symlinks(&parent).unwrap().unwrap();
    let identity = view["/work/link"].inode;
    let directory = f.env.directory_inode(&parent, "/work").unwrap().unwrap();
    assert_ne!(identity, directory);
    assert_eq!(f.env.directory_inode(&parent, "/work/link").unwrap(), None);
    let child = f.env.fork(&parent, ForkMode::Shared).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let saved = f.env.save(&parent).unwrap();
    f.env.rename_path(&parent, "/work", "/next").unwrap();
    assert_eq!(f.env.file_symlinks(&parent).unwrap().unwrap()["/next/link"].inode, identity);
    assert!(f.env.rmdir(&parent, "/next").is_err());
    f.env.unlink_file(&parent, "/next/link").unwrap();
    assert!(f.env.file_symlinks(&parent).unwrap().is_none());
    assert!(f.env.create_symlink(&parent, "/next/link", b"new").unwrap());
    assert_ne!(f.env.file_symlinks(&parent).unwrap().unwrap()["/next/link"].inode, identity);
    for inherited in [child, trial] {
        assert_eq!(f.env.file_symlinks(&inherited).unwrap().unwrap(), view);
    }
    let data = f.objects.read(&parent, Some(saved.version)).unwrap().data;
    let restored = BindingTable::from_snapshot(BindingSnapshot::decode(&data).unwrap());
    assert!(restored.waiting.slot("/absent").is_some());
    assert_eq!(restored.nodes.inode("/work"), Some(directory));
    assert_eq!(restored.nodes.inode("/work/link"), Some(identity));
    assert!(restored.waiting.slot("/work/link").is_none());
    assert!(restored.waiting.slot("/work/link/hidden").is_none());
    assert_eq!(restored.symlinks.unwrap(), view);
    assert_eq!(view["/work/link"].target, b"../raw-\xff");
}

#[test]
fn file_link_observers_follow_publication_and_environment_lifetime() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let observer = f.env.file_link_state(&parent).unwrap();
    let reader = f.env.file_link_state(&parent).unwrap();
    let child = f.env.fork(&parent, ForkMode::Shared).unwrap();
    let inherited = f.env.file_link_state(&child).unwrap();
    assert!(reader.known_empty() && inherited.known_empty());
    f.env.probe_external_open(&parent, "/later", None).unwrap();
    assert!(reader.known_empty());
    thread::scope(|threads| {
        let writer = threads.spawn(|| f.env.create_symlink(&parent, "/later", b"real"));
        assert!(writer.join().unwrap().unwrap());
        assert!(!reader.known_empty());
        assert_eq!(f.env.file_symlinks(&parent).unwrap().unwrap()["/later"].target, b"real");
    });
    assert!(!observer.known_empty());
    assert!(inherited.known_empty());
    f.env.destroy(&child).unwrap();
    assert!(!inherited.known_empty());
    assert!(f.env.file_symlinks(&child).is_err());
}

#[test]
fn listing_interfaces_preserves_docs_and_leaves_trial_files_shared() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 4);
    let inode = f.env.declare(&parent, "tool-file", TargetKind::Region, Some("/tool")).unwrap();
    f.env.bind(&parent, inode, region(&source, 0, 4)).unwrap();
    f.env.finish_tool_volume_mount(&parent).unwrap();
    f.env.declare(&parent, "pending", TargetKind::Interface, None).unwrap();
    let worker = f.object("agent", 0);
    for name in ["second", "first"] {
        let slot = f.env.declare(&parent, name, TargetKind::Interface, None).unwrap();
        let interface = Interface {
            signature: Signature { parameters: vec![], returns: vec![ValueType::U64] },
            implementor: Implementor::Agent(worker.clone()),
        };
        let doc = iface_environment::CallDoc { description: name.into(), parameters: vec![] };
        f.env.bind_documented(&parent, slot, Target::Interface(interface), Some(doc)).unwrap();
    }
    let expected: Vec<_> = f.env.list(&parent).unwrap().into_iter()
        .filter(|info| matches!(info.binding.target, Target::Interface(_))).collect();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    assert_eq!(f.env.interface_bindings(&trial).unwrap(), expected);
    let observed = f.env.observe_native_file(&trial, "/tool").unwrap();
    assert!(matches!(observed, iface_environment::FileEntry::File(binding)
        if binding.target == region(&source, 0, 4)));
    let reserved = f.env.probe_open_path(&trial, "/new", "pending-file", None).unwrap();
    assert_eq!(f.env.observe_native_file(&trial, "/new").unwrap(), reserved);
    assert_eq!(f.env.lookup_file(&trial, "/new").unwrap(), iface_environment::FileEntry::Absent);
    assert_eq!(f.env.observe_native_file(&trial, "/absent").unwrap(), iface_environment::FileEntry::Absent);
    assert!(f.objects.list(crate::TRIAL_REGION_KIND).unwrap().is_empty());
    let files = f.env.list(&trial).unwrap();
    assert!(files.iter().any(|info| info.binding.slot == inode &&
        matches!(&info.binding.target, Target::Region(r) if r.object != source)));
    assert_eq!(f.objects.list(crate::TRIAL_REGION_KIND).unwrap().len(), 1);
}

#[test]
fn repeated_private_captures_edit_only_the_ownership_suffix() {
    use core::sync::atomic::Ordering::Relaxed;
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let mut slots = Vec::new();
    for name in ["first", "second"] {
        let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 4);
        let slot = f.env.declare(&parent, name, TargetKind::Region, Some(&alloc::format!("/{name}"))).unwrap();
        f.env.bind(&parent, slot, region(&source, 0, 4)).unwrap();
        slots.push(slot);
    }
    f.env.finish_tool_volume_mount(&parent).unwrap();
    for _ in 0..16 {
        let child = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
        for &slot in &slots {
            f.env.write_region(&child, slot, 0, &[7]).unwrap();
        }
    }
    let full = f.objects.full_env_updates.load(Relaxed);
    let bytes = f.objects.full_env_bytes.load(Relaxed);
    let suffix = f.objects.suffix_updates.load(Relaxed);
    let private = f.objects.list(TRIAL_REGION_KIND).unwrap().len();
    std::println!("two_writes sessions=16 private_objects={private} full_updates={full} full_body_bytes={bytes} suffix_updates={suffix}");
    assert_eq!(private, 32);
    assert_eq!((full, bytes, suffix), (0, 0, 32));
}

#[test]
fn large_environment_ownership_updates_preserve_old_revisions_and_binding_links() {
    let f = Fixture::new();
    let source = f.object("data", 4);
    let private = f.object(crate::TRIAL_REGION_KIND, 4);
    let mut table = BindingTable::default();
    let name = "library-binding-".repeat(12);
    for i in 0..400 {
        let slot = table.declare(&alloc::format!("{name}{i}"), TargetKind::Region, None).unwrap();
        table.bind(slot, region(&source, 0, 4)).unwrap();
    }
    let table_data = table.save().encode().unwrap();
    assert!(table_data.bytes.len() >= 64 * 1024);
    let mut initial = table_data.clone();
    initial.references.push(iface_object::Reference { kind: ReferenceKind::Strong, target: private.clone() });
    let first = f.objects.create(crate::ENVIRONMENT_KIND, initial.clone()).unwrap();
    let pin = f.objects.retain_version(&first).unwrap();
    // The fixture store keeps the stored bytes when it releases the source Arc.
    f.store.last_immutable.lock().unwrap().take();
    *f.objects.before_conditional_update.lock().unwrap() =
        Some(Box::new(|| panic!("ownership edit fell back to a full snapshot write")));

    f.env.retain_region(&first.id, &private).unwrap();
    let now = f.objects.read(&first.id, None).unwrap();
    assert_eq!(now.revision.version, first.version + 1);
    assert_eq!(now.data, table_data);
    assert_eq!(pin.read().unwrap().data, initial);
    f.env.retain_region(&first.id, &private).unwrap();
    assert_eq!(f.objects.current_version(&first.id).unwrap(), now.revision.version);
    assert_eq!(f.objects.replace_reference_suffix(&first.id, first.version, Vec::new()), Err(ObjectError::Conflict));
    assert_eq!(f.objects.replace_reference_suffix(&first.id, now.revision.version, vec![now.data.references[0].clone()]),
        Err(ObjectError::InvalidData));
    assert_eq!(f.objects.read(&first.id, None).unwrap(), now);
}

#[test]
fn ownership_allocation_failure_rolls_back_private_file_capture_and_allows_retry() {
    use iface_environment::{FileEntry, FilePathError};
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let file = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 4);
    let slot = f.env.declare(&parent, "tool", TargetKind::Region, Some("/tool")).unwrap();
    f.env.bind(&parent, slot, region(&file, 0, 4)).unwrap();
    f.env.finish_tool_volume_mount(&parent).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let before = f.objects.read(&trial, None).unwrap();
    *f.objects.next_suffix_error.lock().unwrap() = Some(ObjectError::OutOfMemory);
    assert_eq!(f.env.probe_file_path(&trial, "/tool", None),
        Err(FilePathError::Environment(EnvironmentError::OutOfMemory)));
    assert_eq!(f.objects.read(&trial, None).unwrap(), before);
    assert!(f.objects.list(TRIAL_REGION_KIND).unwrap().is_empty());

    let found = f.env.probe_file_path(&trial, "/tool", None).unwrap();
    assert!(matches!(found, FileEntry::File(binding) if binding.slot == slot
        && matches!(binding.target, Target::Region(ref r) if r.object != file)));
    assert_eq!(f.objects.list(TRIAL_REGION_KIND).unwrap().len(), 1);
    assert_eq!(f.env.resolve(&parent, slot).unwrap().target, region(&file, 0, 4));
}

#[test]
fn immutable_volume_observation_and_trial_writable_aliases() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 4);
    let target = region(&source, 0, 4);
    let file = f.env.declare(&parent, "tool", TargetKind::Region, Some("/tool")).unwrap();
    let alias = f.env.declare(&parent, "alias", TargetKind::Region, Some("/alias")).unwrap();
    for slot in [file, alias] { f.env.bind(&parent, slot, target.clone()).unwrap(); }
    f.env.finish_tool_volume_mount(&parent).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let other = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let before = f.objects.read(&trial, None).unwrap().revision;
    for (path, slot) in [("/tool", file), ("/alias", alias)] {
        let seen = f.env.observe_file_path(&trial, path).unwrap();
        assert!(seen.private_on_write);
        assert!(matches!(seen.entry, iface_environment::FileEntry::File(b) if b.slot == slot && b.target == target));
    }
    assert_eq!(f.objects.read(&trial, None).unwrap().revision, before);
    assert!(f.objects.list(crate::TRIAL_REGION_KIND).unwrap().is_empty());
    let mappings = f.env.observe_region_mappings(&trial).unwrap();
    assert!(mappings.trial_volume_epoch.is_some());
    let captured = &mappings.entries.iter().find(|(slot, _)| *slot == file).unwrap().1;
    assert_eq!(captured.object, source);
    let write = iface_environment::PinRequest { object: source.clone(), write: true };
    assert!(!iface_environment::RegionPins::same_page_targets(&*f.env, &trial, &other, &[write]));
    assert!(f.env.observe_file_view(&other).unwrap().iter().all(|b| b.target == target));
    let read = |env, slot| {
        let mut buf = [0; 4];
        f.env.read_region(env, slot, 0, &mut buf).unwrap();
        buf
    };
    assert_eq!(read(&trial, file), [0; 4]);
    assert!(f.objects.list(TRIAL_REGION_KIND).unwrap().is_empty());

    f.env.write_region(&trial, alias, 1, &[7]).unwrap();
    assert_eq!(f.objects.list(TRIAL_REGION_KIND).unwrap().len(), 1);
    let private = f.env.capture_writable_region(&trial, captured, mappings.trial_volume_epoch).unwrap();
    assert_ne!(private.object, source);
    assert_eq!(f.env.resolve(&trial, file).unwrap().target, Target::Region(private.clone()));
    let nested = f.env.fork(&trial, ForkMode::TrialCopyOnWrite).unwrap();
    f.env.remove(&trial, file).unwrap();
    f.env.boundary(&trial).unwrap();
    f.env.write_resolved_region(&private, 2, &[9]).unwrap();
    assert_eq!(read(&trial, alias), [0, 7, 9, 0]);
    assert_eq!(read(&nested, alias), [0, 7, 0, 0]);
    assert_eq!(read(&parent, alias), [0; 4]);
    assert_eq!(read(&other, alias), [0; 4]);
    let seen = f.env.observe_file_path(&trial, "/alias").unwrap();
    assert!(!seen.private_on_write);
    assert!(matches!(seen.entry, iface_environment::FileEntry::File(b) if b.target == Target::Region(private.clone())));
    let refs = f.objects.read(&trial, None).unwrap().data.references;
    assert_eq!(refs.iter().filter(|r| r.kind == ReferenceKind::Strong && r.target == private.object).count(), 1);
    // The host fixture delegates each deletion to the provider directly. Apply
    // the strong edge that the object manager traverses when deleting a trial.
    f.env.destroy(&trial).unwrap();
    f.objects.delete(&private.object).unwrap();
    assert_eq!(read(&other, file), [0; 4]);
}

#[test]
fn writable_volume_bindings_survive_shared_fork_save_and_target_deletion() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 2);
    let file = f.env.declare(&parent, "file", TargetKind::Region, Some("/file")).unwrap();
    f.env.bind(&parent, file, region(&source, 0, 2)).unwrap();
    f.env.finish_tool_volume_mount(&parent).unwrap();
    let trial = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let shared = f.env.fork(&trial, ForkMode::Shared).unwrap();
    let saved = f.env.save(&trial).unwrap();
    let restored = f.env.restore_version(&saved).unwrap();
    let binding = f.env.resolve(&shared, file).unwrap();
    let Target::Region(private) = binding.target else { panic!("private volume file") };
    assert_ne!(private.object, source);
    assert_eq!(f.env.file_view(&restored).unwrap()[0].target, Target::Region(private.clone()));
    f.env.write_region(&shared, file, 0, &[3]).unwrap();
    for env in [&trial, &restored] {
        let mut buf = [0];
        f.env.read_region(env, file, 0, &mut buf).unwrap();
        assert_eq!(buf, [3]);
    }
    f.objects.delete(&private.object).unwrap();
    for env in [&shared, &restored] {
        assert_eq!(f.env.resolve(env, file).unwrap().target, Target::Open(TargetKind::Region));
    }
    assert_eq!(f.env.resolve(&parent, file).unwrap().target, region(&source, 0, 2));
}

#[test]
fn delayed_volume_mapping_cannot_attach_to_a_replacement_after_deletion() {
    let f = Fixture::new();
    let root = f.env.create().unwrap();
    let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 1);
    let slot = f.env.declare(&root, "tool", TargetKind::Region, Some("/tool")).unwrap();
    f.env.bind(&root, slot, region(&source, 0, 1)).unwrap();
    f.env.finish_tool_volume_mount(&root).unwrap();
    let env = f.env.fork(&root, ForkMode::TrialCopyOnWrite).unwrap();
    let mapping = f.env.observe_region_mappings(&env).unwrap();
    let file = &mapping.entries[0].1;
    let selected = f.env.capture_writable_region(&env, file, mapping.trial_volume_epoch).unwrap();
    f.objects.delete(&selected.object).unwrap();
    assert_eq!(f.env.resolve(&env, slot).unwrap().target, Target::Open(TargetKind::Region));
    f.env.bind(&env, slot, region(&source, 0, 1)).unwrap();
    assert_eq!(
        f.env.capture_writable_region(&env, file, mapping.trial_volume_epoch),
        Err(EnvironmentError::Unknown),
    );
    let new = f.env.observe_region_mappings(&env).unwrap();
    assert_ne!(new.trial_volume_epoch, mapping.trial_volume_epoch);
    let replacement = f.env.capture_writable_region(&env, file, new.trial_volume_epoch).unwrap();
    assert_ne!(selected.object, replacement.object);
}

#[test]
fn first_capture_after_rebind_keeps_the_observed_volume_source() {
    let f = Fixture::new();
    let parent = f.env.create().unwrap();
    let env = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let source = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 2);
    let first = iface_environment::Region { object: source, offset: 0, length: 2 };
    assert_eq!(f.env.capture_writable_region(&env, &first, None), Err(EnvironmentError::Unknown));
    let slot = f.env.declare(&env, "file", TargetKind::Region, Some("/file")).unwrap();
    f.env.bind(&env, slot, Target::Region(first.clone())).unwrap();
    let observed = f.env.observe_region_mappings(&env).unwrap();
    let replacement = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 2);
    f.env.bind(&env, slot, region(&replacement, 0, 2)).unwrap();
    f.env.boundary(&env).unwrap();
    let captured = f.env.capture_writable_region(&env, &observed.entries[0].1, observed.trial_volume_epoch).unwrap();
    f.env.write_resolved_region(&captured, 0, &[8]).unwrap();
    let mut current = [1];
    f.env.read_region(&env, slot, 0, &mut current).unwrap();
    assert_eq!(current, [0]);
}

fn workspace_attachment(f: &Fixture, n: usize) -> (ObjectId, iface_environment::Slot, iface_object::ObjectVersion) {
    use iface_environment::LocalDirectory;
    let env = f.env.fork(&f.env.create().unwrap(), ForkMode::TrialCopyOnWrite).unwrap();
    f.env.set_local_directory(&env, "/", Some(LocalDirectory { quota_bytes: Some(16) })).unwrap();
    let id = f.object("bytes", n);
    let revision = iface_object::ObjectVersion { version: f.objects.current_version(&id).unwrap(), id };
    let source = Region::from_revision(f.objects.as_ref(), &revision, n as u64).unwrap();
    let slot = f.env.declare(&env, "input", TargetKind::Region, Some("/in")).unwrap();
    f.env.bind(&env, slot, Target::Region(source)).unwrap();
    f.env.boundary(&env).unwrap();
    f.env.chmod(&env, "/in", 0o444).unwrap();
    (env, slot, revision)
}

#[test]
fn workspace_inputs_require_revision_and_share_both_budgets() {
    use iface_environment::{FilePathError, LocalDirectory};
    let f = Fixture::new();
    let (env, slot, rev) = workspace_attachment(&f, 23);
    let writer = f.object("writer", 0);
    let other = f.object("writer", 0);
    let reserve = |n| f.env.reserve_local_output(&env, &writer, "/out", n);
    let full = Err(FilePathError::Environment(EnvironmentError::Exhausted));
    assert_eq!(reserve(1), full); // chmod alone grants nothing.
    let mut wrong = rev.clone();
    wrong.version += 1;
    assert!(f.env.grant_workspace(&env, 16, 39, &[(slot, wrong)]).is_err());
    assert_eq!(reserve(1), full);
    f.env.grant_workspace(&env, 16, 39, &[(slot, rev)]).unwrap();
    assert!(f.env.grant_workspace(&env, 50, 100, &[]).is_err());
    let source = local_window(&f, &env, "/in");
    assert!(!f.env.mapping_pin(&source.backing.object).unwrap().write);
    assert!(f.env.reserve_local_eof(&env, source.id, &writer, 0).is_err());
    assert!(f.env.write_region(&env, slot, 0, b"x").is_err());
    assert!(f.env.write_resolved_region(&source.backing, 0, b"x").is_err());
    assert!(f.env.bind(&env, slot, Target::Region(Region { length: 1, ..source.backing.clone() })).is_err());
    assert!(f.env.create_local_file(&env, "/bad", 0o600, source.backing.clone()).is_err());
    assert!(f.env.grow_local_file(&env, slot, &source.backing, 24).is_err());
    assert_eq!(f.env.chmod(&env, "/in", 0o644), Err(EnvironmentError::Exhausted));
    assert_eq!(f.env.file_mode(&env, "/in").unwrap(), Some(0o444));
    f.env.mkdir(&env, "/sub", 0o700).unwrap();
    f.env.set_local_directory(&env, "/sub", Some(LocalDirectory { quota_bytes: Some(100) })).unwrap();
    let backing = Region { object: f.object("bytes", 4096), offset: 0, length: 4096 };
    f.env.create_local_file(&env, "/sub/copy", 0o444, backing).unwrap();
    let copy = local_window(&f, &env, "/sub/copy");
    reserve(15).unwrap();
    f.env.reserve_local_eof(&env, copy.id, &other, 1).unwrap();
    assert_eq!(f.env.reserve_local_eof(&env, copy.id, &other, 2), full);
    f.env.cancel_local_outputs(&env, &writer, None);
    assert_eq!(f.env.reserve_local_eof(&env, copy.id, &other, 17), full);
    publish_eof(&f, &env, &other, &copy, 16);
    assert_eq!(reserve(1), full);
    f.env.unlink_file(&env, "/sub/copy").unwrap();
    assert_eq!(reserve(1), full);
    f.env.close_local_file(&env, copy.id);
    reserve(16).unwrap();
    f.env.cancel_local_outputs(&env, &writer, None);
    assert_eq!(reserve(17), full);
    f.env.close_local_file(&env, source.id);

    let (small, slot, rev) = workspace_attachment(&f, 23);
    f.env.grant_workspace(&small, 16, 24, &[(slot, rev)]).unwrap();
    assert_eq!(f.env.reserve_local_output(&small, &writer, "/x", 2), full);
    f.env.reserve_local_output(&small, &writer, "/x", 1).unwrap();
}

#[test]
fn workspace_promotion_is_once_per_backing_and_serialized_with_publication() {
    use iface_environment::{FileEntry, LocalDirectory, LocalLink};
    let f = Fixture::new();
    let (env, slot, rev) = workspace_attachment(&f, 6);
    f.env.grant_workspace(&env, 16, 100, &[(slot, rev)]).unwrap();
    let w = f.object("writer", 0);
    let other = f.object("writer", 0);
    assert_eq!(f.env.link_local_file(&env, "/in", "/alias"), Ok(LocalLink::Linked));
    f.env.rename_path(&env, "/in", "/renamed").unwrap();
    let reserve = |p: &str, n| f.env.reserve_local_output(&env, &w, p, n);
    reserve("/x", 5).unwrap();
    reserve("/y", 6).unwrap();
    assert_eq!(f.env.chmod(&env, "/alias", 0o644), Err(EnvironmentError::Exhausted));
    assert_eq!(f.env.file_mode(&env, "/renamed").unwrap(), Some(0o444));
    f.env.cancel_local_outputs(&env, &w, Some("/y"));
    f.env.chmod(&env, "/alias", 0o644).unwrap();
    assert_eq!(f.env.file_mode(&env, "/renamed").unwrap(), Some(0o644));
    let open = local_window(&f, &env, "/alias");
    assert!(f.env.mapping_pin(&open.backing.object).unwrap().write);
    f.env.close_local_file(&env, open.id);
    f.env.chmod(&env, "/renamed", 0o444).unwrap();
    reserve("/y", 5).unwrap();
    assert!(f.env.reserve_local_output(&env, &other, "/new", 1).is_err());
    let file = || (0o444, Region { object: f.object("bytes", 5), offset: 0, length: 5 });
    let files = alloc::collections::BTreeMap::from([("/x".into(), file()), ("/y".into(), file())]);
    assert!(f.env.publish_local_outputs(&env, &w, &files, &|| true).is_err());
    for p in ["/x", "/y"] { assert_eq!(f.env.lookup_file(&env, p), Ok(FileEntry::Absent)); }
    f.env.cancel_local_outputs(&env, &w, None);
    f.env.mkdir(&env, "/sub", 0o700).unwrap();
    f.env.set_local_directory(&env, "/sub", Some(LocalDirectory { quota_bytes: Some(30) })).unwrap();
    f.env.set_local_directory(&env, "/", Some(LocalDirectory { quota_bytes: Some(9) })).unwrap();
    assert!(reserve("/sub/file", 4).is_err());
    reserve("/sub/file", 3).unwrap();
}

#[test]
fn workspace_raw_copy_and_changed_parent_recheck_outstanding_eof() {
    use iface_environment::{LocalDirectory, LocalFileUpdate};
    let f = Fixture::new();
    let (env, slot, rev) = workspace_attachment(&f, 19);
    f.env.grant_workspace(&env, 16, 100, &[(slot, rev.clone())]).unwrap();
    let copy = f.env.declare(&env, "copy", TargetKind::Region, Some("/copy")).unwrap();
    let data = Region::from_revision(f.objects.as_ref(), &rev, 19).unwrap();
    assert_eq!(f.env.bind(&env, copy, Target::Region(data)), Err(EnvironmentError::Exhausted));
    f.env.mkdir(&env, "/low", 0o700).unwrap();
    f.env.set_local_directory(&env, "/low", Some(LocalDirectory { quota_bytes: Some(2) })).unwrap();
    let backing = Region { object: f.object("bytes", 4096), offset: 0, length: 4096 };
    f.env.create_local_file(&env, "/tmp", 0o600, backing).unwrap();
    let live = local_window(&f, &env, "/tmp");
    let w = f.object("writer", 0);
    f.env.reserve_local_eof(&env, live.id, &w, 3).unwrap();
    f.env.rename_path(&env, "/tmp", "/low/tmp").unwrap();
    let change = LocalFileUpdate {
        file: live.id, expected: live.backing.clone(), backing: live.backing.clone(), eof: 3,
    };
    assert!(f.env.publish_local_files(&env, &w, &[change]).is_err());
    assert_eq!(local_window(&f, &env, "/low/tmp").eof, 0);
    f.env.cancel_local_eof(&env, live.id, &w);
    publish_eof(&f, &env, &w, &live, 2);
    assert!(f.env.reserve_local_eof(&env, live.id, &w, 3).is_err());
}

#[test]
fn workspace_live_and_staged_writers_compete_for_the_same_last_byte() {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let f = Fixture::new();
    let (env, slot, rev) = workspace_attachment(&f, 25);
    f.env.set_local_directory(&env, "/", Some(iface_environment::LocalDirectory {
        quota_bytes: Some(LIMIT),
    })).unwrap();
    f.env.grant_workspace(&env, LIMIT, LIMIT + 100, &[(slot, rev)]).unwrap();
    let a = f.object("writer", 0);
    let b = f.object("writer", 0);
    f.env.create_local_file(&env, "/copy", 0o600, Region {
        object: f.object("bytes", 4096), offset: 0, length: 4096,
    }).unwrap();
    let file = local_window(&f, &env, "/copy");
    assert!(f.env.reserve_local_output(&env, &a, "/too-big", LIMIT + 1).is_err());
    f.env.reserve_local_output(&env, &a, "/prefix", LIMIT - 1).unwrap();
    let start = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let eof = scope.spawn(|| {
            start.wait();
            f.env.reserve_local_eof(&env, file.id, &b, 1)
        });
        start.wait();
        let staged = f.env.reserve_local_output(&env, &a, "/last", 1);
        assert_ne!(staged.is_ok(), eof.join().unwrap().is_ok());
    });
    f.env.cancel_local_outputs(&env, &a, None);
    f.env.cancel_local_eof(&env, file.id, &b);
    f.env.close_local_file(&env, file.id);
    f.env.reserve_local_output(&env, &a, "/all", LIMIT).unwrap();
    assert!(f.env.reserve_local_output(&env, &b, "/extra", 1).is_err());
    f.env.cancel_local_outputs(&env, &a, None);
}
