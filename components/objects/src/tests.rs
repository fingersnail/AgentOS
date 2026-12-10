extern crate std;

mod pages;

use super::*;
use alloc::{sync::Weak, vec};
use core::sync::atomic::{AtomicBool, Ordering};
use iface_kernel::CallContext;
use iface_object::{ChangeKind, ContentHash, Reference, ReferenceKind};
use iface_platform::PlatformError;
use iface_program::{Entry, Origin, Program, Programs};
use std::{sync::Mutex, thread};

struct HostLock<T>(Mutex<T>);
impl<T> HostLock<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
}
impl<T> Locked<T> for HostLock<T> {
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        Some(f(&mut *self.0.try_lock().ok()?))
    }
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

struct Rng(Mutex<VecDeque<u128>>);
impl Entropy for Rng {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        let value = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(PlatformError::Unavailable)?;
        bytes.copy_from_slice(&value.to_le_bytes());
        Ok(())
    }
}

#[derive(Default)]
struct Changes(Mutex<Vec<ObjectChange>>);
impl ChangeSink for Changes {
    fn changed(&self, change: ObjectChange) {
        self.0.lock().unwrap().push(change);
    }
}

type TestManager = Manager<HostLock<Registry>>;

fn setup(random: impl IntoIterator<Item = u128>, sink: Arc<dyn ChangeSink>) -> Arc<TestManager> {
    Arc::new(Manager::new(
        Arc::new(Rng(Mutex::new(random.into_iter().collect()))),
        sink,
        HostLock::new,
    ))
}

fn provider(manager: &TestManager, kind: &str) {
    manager
        .register(Box::new(MemoryType::new(kind, HostLock::new)))
        .unwrap();
}

fn data(bytes: &[u8]) -> ObjectData {
    ObjectData {
        bytes: bytes.to_vec(),
        references: Vec::new(),
    }
}
fn links(strong: &[&ObjectId], ordinary: &[&ObjectId]) -> ObjectData {
    let mut object = data(b"links");
    for (kind, targets) in [
        (ReferenceKind::Strong, strong),
        (ReferenceKind::Ordinary, ordinary),
    ] {
        for &target in targets {
            object.references.push(Reference {
                kind,
                target: target.clone(),
            });
        }
    }
    object
}

#[test]
fn current_version_tracks_the_visible_head_during_group_publication() {
    let manager = setup([1], Arc::new(Changes::default()));
    provider(&manager, "item");
    let first = manager.create("item", data(b"old")).unwrap();
    let second = manager.update(&first.id, data(b"new")).unwrap();

    // The provider has installed the new body, but its group has not published yet.
    manager.registry.with(|r| r.publishing.insert(first.id.clone(), second));
    assert_eq!(manager.current_version(&first.id), Ok(first.version));
    assert_eq!(manager.read(&first.id, None).unwrap().revision, first);
    manager.registry.with(|r| r.publishing.remove(&first.id));
    assert_eq!(manager.current_version(&first.id), Ok(second));
    manager.delete(&first.id).unwrap();
    assert_eq!(manager.current_version(&first.id), Err(ObjectError::NotFound));
}

#[test]
fn registry_routes_crud_and_retries_collisions_with_live_and_deleted_ids() {
    let changes = Arc::new(Changes::default());
    let manager = setup([u128::MAX, u128::MAX, 2, u128::MAX, 2, 3], changes.clone());
    assert_eq!(
        manager.create("agent", data(b"unknown")),
        Err(ObjectError::UnknownType)
    );
    provider(&manager, "agent");
    assert_eq!(
        manager.register(Box::new(MemoryType::new("agent", HostLock::new))),
        Err(ObjectError::AlreadyExists)
    );
    let first = manager.create("agent", data(b"old")).unwrap();
    let second = manager.create("agent", data(b"second")).unwrap();
    assert_eq!(first.id.random, u128::MAX);
    assert_eq!(second.id.random, 2);
    assert_eq!(manager.update(&first.id, data(b"new")), Ok(2));
    assert_eq!(manager.read(&first.id, Some(1)).unwrap().data, data(b"old"));
    assert_eq!(manager.read(&first.id, None).unwrap().data, data(b"new"));
    assert_eq!(manager.read(&first.id, Some(0)), Err(ObjectError::NotFound));
    manager.delete(&first.id).unwrap();
    let third = manager.create("agent", data(b"third")).unwrap();
    assert_eq!(third.id.random, 3);
    assert_eq!(
        manager.list("agent").unwrap(),
        vec![second.clone(), third.clone()]
    );
    assert_eq!(
        manager.update(&first.id, data(b"stale")),
        Err(ObjectError::NotFound)
    );
    assert_eq!(
        manager.create("agent", data(b"no entropy")),
        Err(ObjectError::Exhausted)
    );
    let v2 = ObjectVersion {
        id: first.id.clone(),
        version: 2,
    };
    let actual: Vec<_> = changes
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|c| (c.kind, c.revision.clone()))
        .collect();
    assert_eq!(
        actual,
        vec![
            (ChangeKind::Created, first),
            (ChangeKind::Created, second),
            (ChangeKind::Updated, v2.clone()),
            (ChangeKind::Deleted, v2),
            (ChangeKind::Created, third)
        ]
    );
}

#[test]
fn cascade_follows_current_strong_edges_once_across_types_and_cycles() {
    let changes = Arc::new(Changes::default());
    let manager = setup(1..16, changes.clone());
    provider(&manager, "agent");
    provider(&manager, "workspace");
    let ordinary = manager.create("workspace", data(b"shared")).unwrap().id;
    let leaf = manager.create("workspace", data(b"leaf")).unwrap().id;
    let left = manager
        .create("workspace", links(&[&leaf], &[]))
        .unwrap()
        .id;
    let right = manager
        .create("workspace", links(&[&leaf], &[]))
        .unwrap()
        .id;
    let root = manager
        .create("agent", links(&[&ordinary], &[]))
        .unwrap()
        .id;
    manager
        .update(&root, links(&[&left, &right], &[&ordinary]))
        .unwrap();
    manager.update(&leaf, links(&[&root], &[])).unwrap();
    manager.delete(&root).unwrap();
    assert_eq!(manager.read(&ordinary, None).unwrap().data, data(b"shared"));
    assert_eq!(manager.list("workspace").unwrap().len(), 1);
    assert_eq!(manager.delete(&root), Err(ObjectError::NotFound));
    let deleted: Vec<_> = changes
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.kind == ChangeKind::Deleted)
        .map(|c| c.revision.id.clone())
        .collect();
    assert_eq!(deleted, vec![leaf, left, right, root]);
}

struct FailsOnce {
    inner: MemoryType<HostLock<Histories>>,
    fail: AtomicBool,
}
impl TypeProvider for FailsOnce {
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.inner.create(id, data)
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.inner.update(id, data)
    }
    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.inner.read(id, version)
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.inner.list()
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        if self.fail.swap(false, Ordering::Relaxed) {
            return Err(ObjectError::Storage);
        }
        self.inner.delete(id)
    }
}

#[test]
fn retry_after_a_provider_failure_deletes_remaining_children_and_owner() {
    let changes = Arc::new(Changes::default());
    let manager = setup(1..8, changes.clone());
    provider(&manager, "item");
    manager
        .register(Box::new(FailsOnce {
            inner: MemoryType::new("other", HostLock::new),
            fail: AtomicBool::new(true),
        }))
        .unwrap();
    let first = manager.create("item", data(b"first")).unwrap().id;
    let second = manager.create("other", data(b"second")).unwrap().id;
    let owner = manager
        .create("item", links(&[&first, &second], &[]))
        .unwrap()
        .id;
    assert_eq!(manager.delete(&owner), Err(ObjectError::Storage));
    assert_eq!(manager.read(&first, None), Err(ObjectError::NotFound));
    assert!(manager.read(&owner, None).is_ok());
    manager.delete(&owner).unwrap();
    let deleted: Vec<_> = changes
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.kind == ChangeKind::Deleted)
        .map(|c| c.revision.id.clone())
        .collect();
    assert_eq!(deleted, vec![first, second, owner]);
}

#[test]
fn concurrent_updates_assign_sequential_versions_and_deliver_changes_in_that_order() {
    let changes = Arc::new(Changes::default());
    let manager = setup([1], changes.clone());
    provider(&manager, "agent");
    let id = manager.create("agent", data(b"start")).unwrap().id;
    thread::scope(|scope| {
        let mut updates = Vec::new();
        for value in 0..24 {
            let manager = &manager;
            let id = &id;
            updates.push(scope.spawn(move || (value, manager.update(id, data(&[value])).unwrap())));
        }
        for update in updates {
            let (value, version) = update.join().unwrap();
            assert_eq!(
                manager.read(&id, Some(version)).unwrap().data,
                data(&[value])
            );
        }
    });
    assert_eq!(
        changes
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.revision.version)
            .collect::<Vec<_>>(),
        (1..=25).collect::<Vec<_>>()
    );
}

#[test]
fn unexecuted_writes_keep_the_version_and_reported_same_value_writes_commit_once() {
    use iface_object::BytePin;
    let changes = Arc::new(Changes::default());
    let objects = setup(1..=3, changes.clone());
    provider(&objects, "bytes");
    let a = objects.create("bytes", data(b"A")).unwrap();
    let b = objects.create("bytes", data(b"B")).unwrap();
    let pins = [a.clone(), b.clone()].map(|target| BytePin {
        source: target.clone(),
        target,
        write: true,
    });
    objects.with_bytes(&pins, &mut |_| {}).unwrap();
    assert_eq!(objects.read(&a.id, None).unwrap().revision, a);
    assert_eq!(objects.read(&b.id, None).unwrap().revision, b);
    objects
        .with_bytes_tracked(&pins, &mut |bytes, written| {
            bytes[1][0] = b'B';
            written[1] = true;
        })
        .unwrap();
    assert_eq!(objects.read(&a.id, None).unwrap().revision, a);
    assert_eq!(objects.read(&b.id, None).unwrap().revision.version, 2);
    assert_eq!(
        changes
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind == ChangeKind::Updated)
            .count(),
        1
    );
}

#[test]
fn byte_pins_exclude_updates_and_entire_cascades_and_publish_once() {
    use iface_object::BytePin;
    let changes = Arc::new(Changes::default());
    let objects = setup(1..=6, changes.clone());
    provider(&objects, "bytes");
    let a = objects.create("bytes", data(b"1")).unwrap();
    let b = objects.create("bytes", data(b"2")).unwrap();
    let owner = objects
        .create("bytes", links(&[&a.id, &b.id], &[]))
        .unwrap();
    let pins = [a.clone(), b.clone()].map(|target| BytePin {
        source: target.clone(),
        target,
        write: true,
    });
    objects
        .with_bytes(&pins, &mut |buf| {
            assert_eq!(
                objects.update(&b.id, data(b"3")),
                Err(ObjectError::Conflict)
            );
            assert_eq!(objects.delete(&owner.id), Err(ObjectError::Conflict));
            assert_eq!(
                objects.with_bytes(&pins, &mut |_| panic!("double entry")),
                Err(ObjectError::Conflict)
            );
            buf[0][0] = b'A';
            buf[1][0] = b'B';
            assert_eq!(objects.read(&a.id, None).unwrap().data, data(b"1"));
        })
        .unwrap();
    assert_eq!(objects.read(&a.id, None).unwrap().data, data(b"A"));
    assert_eq!(objects.read(&b.id, None).unwrap().data, data(b"B"));
    assert_eq!(
        objects.with_bytes(&pins, &mut |_| panic!("stale entry")),
        Err(ObjectError::Conflict)
    );
    let mut reversed = pins.clone();
    reversed.reverse();
    assert_eq!(
        objects.with_bytes(&reversed, &mut |_| panic!("unordered")),
        Err(ObjectError::InvalidData)
    );
    assert_eq!(
        changes
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind == ChangeKind::Updated)
            .count(),
        2
    );
}

#[test]
fn competing_region_writes_commit_once_and_retry_from_the_winning_version() {
    let changes = Arc::new(Changes::default());
    let manager = setup([1], changes.clone());
    provider(&manager, "region");
    let objects: &dyn Objects = manager.as_ref();
    let id = objects.create("region", data(&[0, 0])).unwrap().id;
    let barrier = std::sync::Barrier::new(2);
    let attempt = |offset: usize| {
        let record = objects.read(&id, None).unwrap();
        let mut patch = record.data;
        patch.bytes[offset] = 1;
        barrier.wait();
        objects.update_if_version(&id, record.revision.version, patch)
    };
    let results = thread::scope(|scope| {
        let first = scope.spawn(|| attempt(0));
        let second = scope.spawn(|| attempt(1));
        [first.join().unwrap(), second.join().unwrap()]
    });
    let retry_offset = match results {
        [Ok(2), Err(ObjectError::Conflict)] => 1,
        [Err(ObjectError::Conflict), Ok(2)] => 0,
        other => panic!("both calls observed version 1: {other:?}"),
    };
    let winning = objects.read(&id, None).unwrap();
    assert_eq!(winning.revision.version, 2);
    assert_eq!(winning.data.bytes[retry_offset], 0);
    assert_eq!(winning.data.bytes[1 - retry_offset], 1);
    let mut retry = winning.data;
    retry.bytes[retry_offset] = 1;
    assert_eq!(objects.update_if_version(&id, 2, retry), Ok(3));
    assert_eq!(objects.read(&id, None).unwrap().data.bytes, [1, 1]);
    assert_eq!(objects.read(&id, Some(1)).unwrap().data.bytes, [0, 0]);
    assert_eq!(objects.update(&id, data(b"direct")), Ok(4));
    assert_eq!(
        objects.update_if_version(&id, 3, data(b"stale")),
        Err(ObjectError::Conflict)
    );
    assert_eq!(objects.read(&id, None).unwrap().data.bytes, b"direct");
    let updates: Vec<_> = changes
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|change| change.kind == ChangeKind::Updated)
        .map(|change| change.revision.version)
        .collect();
    assert_eq!(updates, vec![2, 3, 4]);
    objects.delete(&id).unwrap();
    assert_eq!(
        objects.update_if_version(&id, 4, data(b"deleted")),
        Err(ObjectError::NotFound)
    );
}

#[derive(Default)]
struct ReactiveSink {
    objects: Mutex<Option<Weak<dyn Objects>>>,
    seen: Changes,
}
impl ChangeSink for ReactiveSink {
    fn changed(&self, change: ObjectChange) {
        if change.kind == ChangeKind::Created {
            let manager = self
                .objects
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .upgrade()
                .unwrap();
            manager
                .update(&change.revision.id, data(b"receiver update"))
                .unwrap();
        }
        self.seen.changed(change);
    }
}

#[test]
fn change_receiver_can_update_objects_during_notification() {
    let sink = Arc::new(ReactiveSink::default());
    let manager = setup([1], sink.clone());
    let objects: Arc<dyn Objects> = manager.clone();
    *sink.objects.lock().unwrap() = Some(Arc::downgrade(&objects));
    provider(&manager, "agent");
    let created = manager.create("agent", data(b"before")).unwrap();
    assert_eq!(manager.read(&created.id, None).unwrap().revision.version, 2);
    assert_eq!(
        sink.seen
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.kind)
            .collect::<Vec<_>>(),
        vec![ChangeKind::Created, ChangeKind::Updated]
    );
}

#[test]
fn program_registration_shares_object_versions_and_resolves_the_pinned_entry_for_launch() {
    let manager = setup(1..12, Arc::new(Changes::default()));
    provider(&manager, "source");
    let source = manager.create("source", data(b"source")).unwrap();
    let origin = Some(Origin {
        agent: source.id.clone(),
        context: source.clone(),
        segment: 7,
    });
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = calls.clone();
    let programs = ProgramRegistry::install(
        manager.clone(),
        Arc::new(move |caller, revision, program, environment, input| {
            captured.lock().unwrap().push((
                caller.clone(),
                revision.clone(),
                program.clone(),
                environment.clone(),
                input.cloned(),
            ));
            Ok(ObjectId {
                kind: "activity".into(),
                random: 77,
            })
        }),
        HostLock::new,
    )
    .unwrap();
    let builtin = Program {
        entry: Entry::Builtin("echo".into()),
        interfaces: vec!["send".into()],
        origin,
        previous: None,
    };
    let first = programs.register(builtin.clone()).unwrap();
    let stream = Program {
        entry: Entry::Stream {
            flow: source.id.clone(),
            fragment: ContentHash([1; 32]),
        },
        previous: Some(first.clone()),
        ..builtin.clone()
    };
    let second = programs.register(stream.clone()).unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(second.version, 2);
    assert_eq!(
        programs.register(stream.clone()),
        Err(ObjectError::Conflict)
    );
    let elf = Program {
        entry: Entry::Elf {
            image: ContentHash([2; 32]),
            entry: 0x4000,
        },
        previous: Some(second.clone()),
        ..builtin.clone()
    };
    let third = programs.register(elf.clone()).unwrap();
    assert_eq!(programs.read(&first), Ok(builtin));
    assert_eq!(programs.read(&third), Ok(elf));
    assert_eq!(manager.list("program").unwrap(), vec![third.clone()]);
    assert_eq!(
        manager.update(&third.id, data(b"bad metadata")),
        Err(ObjectError::InvalidData)
    );
    let caller = CallContext {
        agent: source.id.clone(),
        activity: source.id.clone(),
    };
    let launched = programs
        .run(&caller, &second, &source.id, Some(&source.id))
        .unwrap();
    assert_eq!(launched.kind, "activity");
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(
            caller,
            second,
            stream,
            source.id.clone(),
            Some(source.id.clone())
        )]
    );
    manager.delete(&third.id).unwrap();
    assert!(manager.read(&source.id, None).is_ok());
}

#[test]
fn a_waiting_provider_allows_an_unrelated_object_to_publish() {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;
    struct Slow {
        inner: MemoryType<HostLock<Histories>>,
        started: Sender<()>,
        release: Mutex<Receiver<()>>,
    }
    impl TypeProvider for Slow {
        fn independent_mutations(&self) -> bool {
            true
        }
        fn kind(&self) -> &str {
            self.inner.kind()
        }
        fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
            self.inner.create(id, data)
        }
        fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
            if id.random == 1 {
                self.started.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
            }
            self.inner.update(id, data)
        }
        fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
            self.inner.delete(id)
        }
        fn read(&self, id: &ObjectId, v: Option<Version>) -> Result<ObjectRecord, ObjectError> {
            self.inner.read(id, v)
        }
        fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
            self.inner.list()
        }
    }
    let manager = setup([1, 2], Arc::new(Changes::default()));
    let (started, wait) = channel();
    let (release, resume) = channel();
    manager
        .register(Box::new(Slow {
            inner: MemoryType::new("row", HostLock::new),
            started,
            release: Mutex::new(resume),
        }))
        .unwrap();
    let first = manager.create("row", data(b"a")).unwrap();
    let second = manager.create("row", data(b"b")).unwrap();
    thread::scope(|scope| {
        let slow = scope.spawn(|| manager.update(&first.id, data(b"first")));
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        let (ready, result) = channel();
        let other = &manager;
        scope.spawn(move || {
            ready
                .send(other.update(&second.id, data(b"second")))
                .unwrap()
        });
        let published = result.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        assert_eq!(slow.join().unwrap(), Ok(2));
        assert_eq!(published.unwrap(), Ok(2));
    });
}

#[test]
fn weak_program_revision_checks_residency_identity_and_latest_before_pin() {
    let rows = MemoryType::validated("program", |_, _, _| Ok(()), HostLock::new);
    let id = ObjectId {
        kind: "program".into(),
        random: 17,
    };
    let rev = ObjectVersion {
        id: id.clone(),
        version: rows.create(&id, data(b"one")).unwrap(),
    };
    let weak = rows.weak_version(&rev).unwrap();
    let mut saved = None;
    assert!(weak.try_with_pin(|pin| {
        saved = Some(pin);
        true
    }));
    assert!(weak.try_with_pin(|_| !weak.try_with_pin(|_| panic!("contended provider"))));
    let next = ObjectVersion {
        id: id.clone(),
        version: rows.update(&id, data(b"two")).unwrap(),
    };
    assert!(!weak.try_with_pin(|_| panic!("superseded revision")));
    let latest = rows.weak_version(&next).unwrap();
    rows.delete(&id).unwrap();
    assert!(!latest.try_with_pin(|_| panic!("deleted program")));
    rows.create(&id, data(b"three")).unwrap();
    assert!(!weak.try_with_pin(|_| panic!("reused identifier")));
    assert_eq!(
        saved.unwrap().downcast::<ObjectData>().unwrap().bytes,
        b"one"
    );
}

#[test]
fn a_collision_reported_after_issuance_is_returned_without_publishing() {
    let changes = Arc::new(Changes::default());
    let manager = setup([41, 42], changes.clone());
    manager.register(Box::new(MemoryType::validated("row", |id, _, _| {
        if id.random == 41 { Err(ObjectError::AlreadyExists) } else { Ok(()) }
    }, HostLock::new))).unwrap();

    assert_eq!(manager.create("row", data(b"first")), Err(ObjectError::AlreadyExists));
    assert!(manager.list("row").unwrap().is_empty());
    assert!(changes.0.lock().unwrap().is_empty());
    let next = manager.create("row", data(b"second")).unwrap();
    assert_eq!(next.id.random, 42);
    assert_eq!(changes.0.lock().unwrap().len(), 1);
}

#[test]
fn overlapping_staged_mutations_publish_on_their_own_carriers() {
    use std::{sync::mpsc, thread};
    struct PerCarrier(Mutex<Vec<(thread::ThreadId, u64)>>);
    impl ChangeSink for PerCarrier {
        fn staged(&self) -> Option<&dyn iface_object::StagedChanges> { Some(self) }
        fn changed(&self, _: ObjectChange) { unreachable!() }
    }
    impl iface_object::StagedChanges for PerCarrier {
        fn stage(&self, change: ObjectChange, _: Vec<ObjectId>) {
            self.0.lock().unwrap().push((thread::current().id(), change.revision.version));
        }
        fn begin_group(&self) {}
        fn end_group(&self) -> Result<(), ObjectError> { Ok(()) }
    }

    let sink = Arc::new(PerCarrier(Mutex::new(Vec::new())));
    let manager = setup([], sink.clone());
    let change = |version| ObjectChange {
        kind: iface_object::ChangeKind::Updated,
        revision: ObjectVersion { id: ObjectId { kind: "region".into(), random: version as u128 }, version },
    };
    let (queued, pending) = mpsc::channel();
    let (resume, held) = mpsc::channel();
    thread::scope(|scope| {
        let manager = &manager;
        let a = scope.spawn(move || {
            manager.mutate(|record| {
                record(change(1));
                queued.send(()).unwrap();
                held.recv().unwrap();
                Ok(())
            }).unwrap();
            thread::current().id()
        });
        pending.recv().unwrap();
        manager.mutate(|record| { record(change(2)); Ok(()) }).unwrap();
        resume.send(()).unwrap();
        let other = a.join().unwrap();
        assert_eq!(*sink.0.lock().unwrap(), vec![(thread::current().id(), 2), (other, 1)]);
    });
}
