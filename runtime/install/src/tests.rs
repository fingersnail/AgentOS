extern crate std;
mod capacity;
use super::*;
use agent_assembly::RunUntilIdle;
use alloc::{string::String, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_platform::{Carriers, PlatformError};
use iface_serial::SerialError;
use std::cell::Cell;
use std::sync::Mutex;
use std::thread;

std::thread_local! {
    static TEST_CARRIER_KEY: Cell<u64> = const { Cell::new(0) };
}

fn test_carrier_key() -> u64 {
    TEST_CARRIER_KEY.with(Cell::get)
}

#[derive(Default)]
struct Host {
    now: AtomicU64,
    serial: Mutex<Vec<u8>>,
}

#[test]
fn source_waits_recheck_state_and_resume_a_continuation_only_once() {
    use iface_activity::State;
    use iface_event::EventSource;
    use iface_object::ObjectVersion;
    let r = boot(&Arc::new(Host::default()), None);
    let activities = r.require::<Arc<dyn Activities>>();
    let events = r.require::<Arc<dyn Events>>();
    let object = |n| ObjectId {
        kind: "test".into(),
        random: n,
    };
    let key = |n| EventSource {
        kind: "object.updated".into(),
        source: object(n),
    };
    let resume = || ResumeState::System {
        step: 2,
        saved: Vec::new(),
    };
    let create = || {
        activities
            .create(Start {
                agent: object(0),
                program: ObjectVersion {
                    id: object(1),
                    version: 1,
                },
                environment: object(2),
                input: None,
                cause: None,
                parent: None,
                resume: resume(),
            })
            .unwrap()
    };
    let publish = |source: u128, seq: u128| {
        events
            .publish(Event {
                id: object(100 + seq),
                source: object(source),
                kind: "object.updated".into(),
                related: Vec::new(),
                time_ns: 0,
                cause: None,
                attributes: Vec::new(),
                content: Value::Unit,
            })
            .unwrap()
    };
    let a = create();
    let b = create();
    let updates = events.unobserved_publications("object.updated").unwrap();
    let unobserved_before = updates.is_unobserved();
    assert_eq!(activities.next(0).unwrap().id, a);
    assert_eq!(activities.next(0).unwrap().id, b);
    publish(7, 0);
    let first = activities.wait_for_events(&a, resume(), &[key(7)]).unwrap();
    // The caller's post-registration predicate observes the prior update.
    assert!(activities.interrupt_wait(&a, &first));
    assert_eq!(activities.next(0).unwrap().id, a);
    let current = activities
        .wait_for_events(&a, resume(), &[key(7), key(9), key(7)])
        .unwrap();
    let other = activities.wait_for_events(&b, resume(), &[key(8)]).unwrap();
    assert!(!activities.interrupt_wait(&a, &first));
    let edges = activities.graph().dependencies;
    assert_eq!(edges.len(), 3);
    assert!(edges.contains(&(a.clone(), object(7))));
    assert!(edges.contains(&(a.clone(), object(9))));
    assert!(edges.contains(&(b.clone(), object(8))));
    publish(9, 1);
    publish(7, 2);
    publish(9, 3);
    assert_eq!(activities.ready_queue(), [a.clone()]);
    assert_eq!(
        activities.get(&b).unwrap().state,
        State::Waiting(other.clone())
    );
    assert!(!activities.interrupt_wait(&a, &current));
    activities.cancel(&b).unwrap();
    publish(8, 4);
    assert_eq!(activities.next(0).unwrap().id, a);
    assert!(activities.next(0).is_none());
    assert!(activities.graph().dependencies.is_empty());
    assert_eq!(updates.is_unobserved(), unobserved_before);
}

#[test]
fn releasing_a_writable_borrow_resumes_only_its_object_waiters() {
    use iface_activity::{ActivityError, State, WaitCondition};
    use iface_object::{BytePin, ObjectData, ObjectVersion};
    let r = boot(&Arc::new(Host::default()), None);
    let objects = r.require::<Arc<dyn Objects>>();
    let activities = r.require::<Arc<dyn Activities>>();
    objects
        .register(Box::new(StoredType::new(
            "borrow-test",
            r.require::<Arc<dyn ObjectStore>>().clone(),
        )))
        .unwrap();
    let pin = || {
        let revision = objects
            .create(
                "borrow-test",
                ObjectData {
                    bytes: alloc::vec![1],
                    references: Vec::new(),
                },
            )
            .unwrap();
        BytePin {
            source: revision.clone(),
            target: revision,
            write: true,
        }
    };
    let x = pin();
    let y = pin();
    let position = || ResumeState::System {
        step: 2,
        saved: alloc::vec![9],
    };
    let ids: Vec<_> = (0..3)
        .map(|_| {
            activities
                .create(Start {
                    agent: x.target.id.clone(),
                    program: ObjectVersion {
                        id: x.target.id.clone(),
                        version: 1,
                    },
                    environment: y.target.id.clone(),
                    input: None,
                    cause: None,
                    parent: None,
                    resume: position(),
                })
                .unwrap()
        })
        .collect();
    for id in &ids {
        assert_eq!(activities.next(0).unwrap().id, *id);
    }
    let first = objects.clone().borrow_pages_for(&x, &ids[0]).unwrap();
    let second = objects.clone().borrow_pages_for(&y, &ids[1]).unwrap();
    let released = WaitCondition::BorrowReleased {
        object: y.target.id.clone(),
        holder: ids[1].clone(),
    };
    let ended = WaitCondition::Activity(ids[1].clone());
    activities
        .wait(&ids[0], position(), released.clone())
        .unwrap();
    activities.wait(&ids[2], position(), ended.clone()).unwrap();
    assert_eq!(
        activities.wait(
            &ids[1],
            position(),
            WaitCondition::BorrowReleased {
                object: x.target.id.clone(),
                holder: ids[0].clone()
            }
        ),
        Err(ActivityError::DependencyCycle)
    );
    assert!(activities.signal(&released).is_empty());
    second.release();
    assert_eq!(activities.next(0).unwrap().id, ids[0]);
    assert_eq!(
        activities.get(&ids[2]).unwrap().state,
        State::Waiting(ended)
    );
    let second = objects.clone().borrow_pages_for(&y, &ids[1]).unwrap();
    activities
        .wait(&ids[0], position(), released.clone())
        .unwrap();
    drop(second);
    assert_eq!(activities.next(0).unwrap().id, ids[0]);
    activities.wait(&ids[0], position(), released).unwrap();
    assert_eq!(activities.ready_queue(), [ids[0].clone()]);
    drop(first);
    assert_eq!(objects.borrow_holder(&x.target.id), None);
}
impl Clock for Host {
    fn now_ns(&self) -> u64 {
        self.now.fetch_add(1, Ordering::Relaxed)
    }
}

impl Entropy for Host {
    fn fill(&self, dst: &mut [u8]) -> Result<(), PlatformError> {
        dst.copy_from_slice(&u128::from(self.now_ns()).to_le_bytes());
        Ok(())
    }
}

impl SerialDevice for Host {
    fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
        self.serial.lock().unwrap().extend_from_slice(bytes);
        Ok(())
    }

    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}

impl Carriers for Host {
    fn dispatch(&self, cpu: CpuId, step: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError> {
        if cpu != 0 {
            return Err(PlatformError::InvalidCpu);
        }
        step();
        Ok(())
    }
}

fn boot_with_carrier_key(
    host: &Arc<Host>,
    disk: Option<Arc<dyn BlockDevice>>,
    carrier_key: fn() -> u64,
) -> Registry {
    let mut r = Registry::default();
    r.provide::<Arc<dyn Clock>>(host.clone());
    r.provide::<Arc<dyn Entropy>>(host.clone());
    r.provide::<Arc<dyn Carriers>>(host.clone());
    r.provide::<Arc<dyn SerialDevice>>(host.clone());
    r.provide(carrier_key);
    r.provide(RunUntilIdle(|| {}));
    if let Some(disk) = disk {
        r.provide(disk);
    }
    install(&mut r);
    r
}

fn boot(host: &Arc<Host>, disk: Option<Arc<dyn BlockDevice>>) -> Registry {
    boot_with_carrier_key(host, disk, test_carrier_key)
}

fn boot_with_object_gc(
    host: &Arc<Host>,
    disk: Option<Arc<dyn BlockDevice>>,
    setting: &'static str,
) -> Registry {
    struct ObjectGc(&'static str);
    impl iface_platform::BootConfig for ObjectGc {
        fn get(&self, name: &str) -> Option<&str> {
            (name == "OBJECT_GC").then_some(self.0)
        }
    }
    let mut r = Registry::default();
    r.provide::<Arc<dyn Clock>>(host.clone());
    r.provide::<Arc<dyn Entropy>>(host.clone());
    r.provide::<Arc<dyn Carriers>>(host.clone());
    r.provide::<Arc<dyn SerialDevice>>(host.clone());
    r.provide(test_carrier_key as fn() -> u64);
    r.provide::<Arc<dyn iface_platform::BootConfig>>(Arc::new(ObjectGc(setting)));
    r.provide(RunUntilIdle(|| {}));
    if let Some(disk) = disk {
        r.provide(disk);
    }
    install(&mut r);
    r
}

fn test_swap_device() -> Arc<dyn BlockDevice> {
    Arc::new(media::Ram(agent_base::sync::ThreadLock::new(Vec::new())))
}

#[test]
fn pressure_reclaim_stops_after_enough_unpinned_image_bytes_are_freed() {
    let mut r = boot(&Arc::new(Host::default()), Some(test_swap_device()));
    agent_env::install(&mut r);
    let working = r.require::<Arc<dyn iface_object::AgentWorkingSet>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let [pinned, older, newer] = ["pinned", "older", "newer"].map(|name| {
        system::mount(&r, name, Arc::new(Finish)).unwrap()
    });
    let pin = working.image(&pinned).unwrap();
    drop(working.image(&older).unwrap());
    drop(working.image(&newer).unwrap());

    let evictions = working.reclaim(u64::MAX, 1).unwrap();
    assert_eq!(evictions.len(), 1);
    assert_eq!(evictions[0].agent, older);
    assert!(evictions[0].bytes >= 1);
    assert!(pager.resident_bytes(&pinned) > 0);
    assert_eq!(pager.resident_bytes(&older), 0);
    assert!(pager.resident_bytes(&newer) > 0);

    drop(pin);
    let idle = working.reclaim(0, 0).unwrap();
    let owners: Vec<_> = idle.into_iter().map(|eviction| eviction.agent).collect();
    assert_eq!(owners, [pinned, newer]);
}

#[test]
fn resident_wake_visits_survive_writes_to_other_objects() {
    use iface_object::{ObjectData, Reference, ReferenceKind};

    let r = boot(&Arc::new(Host::default()), None);
    let store = r.require::<Arc<dyn ObjectStore>>();
    let pager = r.require::<Arc<dyn AgentPaging>>();
    let id = |kind: &str, random| ObjectId {
        kind: kind.into(),
        random,
    };
    let owner = id("agent", 8121);
    let context = id("context", 8122);
    let other = id("scratch", 8123);
    let data = |byte| ObjectData {
        bytes: alloc::vec![byte],
        references: Vec::new(),
    };
    let mut root = data(0);
    root.references.push(Reference {
        target: context.clone(),
        kind: ReferenceKind::Ordinary,
    });
    store.write(&context, data(1)).unwrap();
    store.write(&owner, root).unwrap();
    drop(pager.page_in(&owner, &context, 0).unwrap());
    assert!(pager.try_with_resident(&owner, &mut |_| true));

    let mut hits = 0;
    for value in 0..=u8::MAX {
        store.write(&other, data(value)).unwrap();
        hits += usize::from(
            pager.try_with_resident(&owner, &mut |image| image.context.revision.version == 1),
        );
    }
    assert_eq!(hits, 256);
    store.write(&context, data(2)).unwrap();
    assert!(!pager.try_with_resident(&owner, &mut |_| true));
    assert_eq!(
        pager
            .page_in(&owner, &context, 0)
            .unwrap()
            .context
            .revision
            .version,
        2
    );
}

#[test]
fn releasing_resident_views_only_reenters_the_cache_for_a_waiting_replacement() {
    use iface_object::{ObjectData, ObjectError};
    use objstore::paging::{Pager, WorkingSet};

    struct CountedCache(Mutex<WorkingSet>, Arc<AtomicU64>);
    impl Locked<WorkingSet> for CountedCache {
        fn with<R>(&self, visit: impl FnOnce(&mut WorkingSet) -> R) -> R {
            self.1.fetch_add(1, Ordering::Relaxed);
            visit(&mut self.0.lock().unwrap())
        }
    }

    let r = boot(&Arc::new(Host::default()), None);
    let store = r.require::<Arc<dyn ObjectStore>>();
    let locks = Arc::new(AtomicU64::new(0));
    let pager = Pager::new(
        store.clone(),
        r.require::<Arc<dyn Clock>>().clone(),
        Arc::new(Quiet),
        |cache| CountedCache(Mutex::new(cache), locks.clone()),
    );
    let id = |kind: &str, random| ObjectId {
        kind: kind.into(),
        random,
    };
    let owner = id("agent", 8131);
    let context = id("context", 8132);
    let activity = id("activity", 8133);
    let data = |byte| ObjectData {
        bytes: alloc::vec![byte],
        references: Vec::new(),
    };
    let mut root = data(0);
    root.references.push(iface_object::Reference {
        target: context.clone(),
        kind: iface_object::ReferenceKind::Ordinary,
    });
    store.write(&context, data(1)).unwrap();
    store.write(&owner, root).unwrap();
    let mut release_locks = 0;
    for _ in 0..256 {
        let pin = pager.page_in(&owner, &context, 0).unwrap();
        let before = locks.load(Ordering::Relaxed);
        drop(pin);
        release_locks += locks.load(Ordering::Relaxed) - before;
    }
    assert_eq!(release_locks, 0, "cache locks during 256 final unpins");

    let pin = pager.page_in(&owner, &context, 0).unwrap();
    let other = pin.clone();
    assert_eq!(store.write(&context, data(2)).unwrap(), 2);
    assert_eq!(
        pager.page_in(&owner, &context, 0),
        Err(ObjectError::Conflict)
    );
    let signals = Arc::new(AtomicU64::new(0));
    let received = signals.clone();
    assert!(
        pager
            .wait_for_image(
                &owner,
                &activity,
                Arc::new(move || {
                    received.fetch_add(1, Ordering::Relaxed);
                })
            )
            .unwrap()
    );
    drop(pin);
    assert_eq!(signals.load(Ordering::Relaxed), 0);
    drop(other);
    assert_eq!(signals.load(Ordering::Relaxed), 1);
    assert_eq!(
        pager
            .page_in(&owner, &context, 0)
            .unwrap()
            .context
            .revision
            .version,
        2
    );
}

#[test]
fn boot_collects_old_versions_by_default_and_honors_explicit_settings() {
    use alloc::vec;
    use iface_object::{ObjectData, ObjectError, ObjectStore};

    for setting in [None, Some("0"), Some("1")] {
        let host = Arc::new(Host::default());
        let r = match setting {
            Some(value) => boot_with_object_gc(&host, None, value),
            None => boot(&host, None),
        };
        let store = r.require::<Arc<dyn ObjectStore>>();
        let id = ObjectId {
            kind: "gc-test".into(),
            random: 1,
        };
        let versions = [1, 2, 3].map(|byte| {
            let data = ObjectData {
                bytes: vec![byte],
                references: Vec::new(),
            };
            store.write(&id, data).unwrap()
        });
        let read = |version| {
            store
                .read(&id, Some(version))
                .map(|record| record.data.bytes)
        };
        assert_eq!(read(versions[2]), Ok(vec![3]));
        assert_eq!(read(versions[1]), Ok(vec![2]));
        let oldest = if setting == Some("0") {
            Ok(vec![1])
        } else {
            Err(ObjectError::NotFound)
        };
        assert_eq!(read(versions[0]), oldest, "OBJECT_GC={setting:?}");
    }
}

#[test]
fn independent_object_changes_publish_while_a_group_is_open() {
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    use iface_object::ObjectData;

    let host = Arc::new(Host::default());
    TEST_CARRIER_KEY.with(|key| key.set(1));
    let r = boot(&host, None);
    let objects = r.require::<Arc<dyn Objects>>();
    let events = r.require::<Arc<dyn Events>>();
    let audit = ObjectId {
        kind: "group-audit".into(),
        random: 1,
    };
    events
        .subscribe(Subscription {
            id: ObjectId {
                kind: "subscription".into(),
                random: 1,
            },
            owner: audit.clone(),
            filter: Filter {
                kind: Some("object.created".into()),
                scope: ObjectScope::Any,
                attributes: Vec::new(),
                semantic: None,
            },
            delivery: Delivery::Inbox,
            coalesce: false,
        })
        .unwrap();
    // The subscription object's creation event can match this broad filter;
    // discard setup traffic before opening the object group.
    events.drain(&audit, Delivery::Inbox, 8);

    let data = |byte| ObjectData {
        bytes: alloc::vec![byte],
        references: Vec::new(),
    };
    let mut grouped = None;
    objects
        .try_batch_changes(&mut || {
            grouped = Some(objects.create("program-result", data(1)).unwrap().id);

            // Park this carrier's group while another carrier on the same
            // host CPU commits independently.
            let other_objects = objects.clone();
            let other_events = events.clone();
            let other_audit = audit.clone();
            let (independent, delivered) = thread::scope(|scope| {
                scope
                    .spawn(move || {
                        TEST_CARRIER_KEY.with(|key| key.set(2));
                        let independent = other_objects
                            .create(
                                "program-result",
                                ObjectData {
                                    bytes: alloc::vec![2],
                                    references: Vec::new(),
                                },
                            )
                            .unwrap()
                            .id;
                        let delivered = other_events.drain(&other_audit, Delivery::Inbox, 8);

                        // Object revisions stay available from volatile memory
                        // while another carrier's publication group is open.
                        let record = other_objects.read(&independent, None).unwrap();
                        assert_eq!(record.data.bytes, [2]);
                        (independent, delivered)
                    })
                    .join()
                    .unwrap()
            });
            assert_eq!(
                delivered
                    .iter()
                    .map(|event| event.source.clone())
                    .collect::<Vec<_>>(),
                [independent]
            );
        })
        .unwrap();
    let delivered = events.drain(&audit, Delivery::Inbox, 8);
    assert_eq!(
        delivered
            .iter()
            .map(|event| event.source.clone())
            .collect::<Vec<_>>(),
        [grouped.unwrap()]
    );
}

#[test]
fn an_object_group_cannot_end_on_another_carrier_key() {
    TEST_CARRIER_KEY.with(|key| key.set(11));
    let r = boot(&Arc::new(Host::default()), None);
    let objects = r.require::<Arc<dyn Objects>>();
    let result = objects.try_batch_changes(&mut || {
        TEST_CARRIER_KEY.with(|key| key.set(12));
    });
    assert_eq!(result, Err(ObjectError::InvalidData));
}

#[test]
fn nested_object_change_groups_get_independent_publication_boundaries() {
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    use iface_object::ObjectData;

    TEST_CARRIER_KEY.with(|key| key.set(21));
    let r = boot(&Arc::new(Host::default()), None);
    let objects = r.require::<Arc<dyn Objects>>();
    let events = r.require::<Arc<dyn Events>>();
    let audit = ObjectId {
        kind: "nested-group-audit".into(),
        random: 21,
    };
    events
        .subscribe(Subscription {
            id: ObjectId {
                kind: "subscription".into(),
                random: 21,
            },
            owner: audit.clone(),
            filter: Filter {
                kind: Some("object.created".into()),
                scope: ObjectScope::Any,
                attributes: Vec::new(),
                semantic: None,
            },
            delivery: Delivery::Inbox,
            coalesce: false,
        })
        .unwrap();
    events.drain(&audit, Delivery::Inbox, 8);

    let data = |byte| ObjectData {
        bytes: alloc::vec![byte],
        references: Vec::new(),
    };
    let mut outer = None;
    let mut inner = None;
    objects
        .try_batch_changes(&mut || {
            outer = Some(objects.create("program-result", data(1)).unwrap().id);
            objects
                .try_batch_changes(&mut || {
                    inner = Some(objects.create("program-result", data(2)).unwrap().id);
                })
                .unwrap();
            let delivered = events.drain(&audit, Delivery::Inbox, 8);
            assert_eq!(
                delivered
                    .iter()
                    .map(|event| event.source.clone())
                    .collect::<Vec<_>>(),
                [inner.clone().unwrap()]
            );
        })
        .unwrap();
    let delivered = events.drain(&audit, Delivery::Inbox, 8);
    assert_eq!(
        delivered
            .iter()
            .map(|event| event.source.clone())
            .collect::<Vec<_>>(),
        [outer.unwrap()]
    );
}

#[test]
fn concurrent_watches_install_one_policy_and_wake_once_per_expiration() {
    use agent_organizer::{Organization, Policy};
    use iface_context::SegmentKind;
    use iface_model::{ModelError, ModelIo, Request};

    struct UnusedModel;
    impl ModelIo for UnusedModel {
        fn take_result(&self, _: &iface_kernel::CallContext, _: &ObjectId) -> Option<iface_model::Outcome> {
            None
        }
        fn submit_with(&self, _: Request, _: iface_model::SubmitOptions) -> Result<ObjectId, ModelError> {
            panic!("enrollment must not run the model");
        }
        fn cancel(&self, _: &ObjectId) -> Result<(), ModelError> {
            Ok(())
        }
    }

    let mut r = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut r);
    r.provide::<Arc<dyn ModelIo>>(Arc::new(UnusedModel));
    agent_organizer::install(&mut r);
    let organizer = r.require::<Arc<Organization>>();
    let ctx = r
        .require::<Arc<dyn Contexts>>()
        .create(SegmentKind::System)
        .unwrap();
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for period_ns in 1..=8 {
            let (start, ctx) = (&start, &ctx);
            scope.spawn(move || {
                start.wait();
                organizer
                    .watch(
                        ctx,
                        Policy {
                            segments: 5,
                            bytes: 100,
                            cached_prefix: 1,
                            period_ns,
                        },
                    )
                    .unwrap();
            });
        }
    });
    let objects = r.require::<Arc<dyn Objects>>();
    let ids = objects.list("organizer-policy").unwrap();
    assert_eq!(ids.len(), 1);
    let policy = objects.read(&ids[0].id, None).unwrap();
    assert_eq!(policy.data.references[1].target, ctx);
    let owner = &policy.data.references[0].target;
    let bus = r.require::<Arc<dyn Events>>();
    let subscriptions = bus.subscriptions(owner);
    for kind in [iface_context::CONTEXT_GROWTH, iface_event::TIMER_EXPIRED] {
        let matching: Vec<_> = subscriptions
            .iter()
            .filter(|s| s.filter.kind.as_deref() == Some(kind))
            .collect();
        assert_eq!(matching.len(), 1);
        assert_eq!(
            matching[0].filter.scope,
            iface_event::ObjectScope::Source(ctx.clone())
        );
        if kind == iface_context::CONTEXT_GROWTH {
            assert_eq!(matching[0].id.random, ids[0].id.random);
        }
    }
    let drain = || bus.drain(owner, iface_event::Delivery::Wake, 10);
    assert!(drain().is_empty());
    let timers = &r.require::<Arc<system::BoundSystem>>().periodic;
    let period = u64::from_le_bytes(policy.data.bytes[24..32].try_into().unwrap());
    let late = 1_000_000;
    timers.release(late);
    let first = drain();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].kind, iface_event::TIMER_EXPIRED);
    assert_eq!(first[0].source, ctx);
    timers.release(late + period - 1);
    assert!(drain().is_empty());
    timers.release(late + period);
    assert_eq!(drain().len(), 1);
}

#[test]
fn subscription_lifecycle_notifies_once_through_either_entry_point() {
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    let r = boot(&Arc::new(Host::default()), None);
    let bus = r.require::<Arc<dyn Events>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let owner = ObjectId {
        kind: "owner".into(),
        random: 8,
    };
    let audit = ObjectId {
        kind: "audit".into(),
        random: 9,
    };
    let id = |random| ObjectId {
        kind: "subscription".into(),
        random,
    };
    bus.subscribe(Subscription {
        id: id(100),
        owner: audit.clone(),
        filter: Filter {
            kind: None,
            scope: ObjectScope::Related(owner.clone()),
            attributes: Vec::new(),
            semantic: None,
        },
        delivery: Delivery::Inbox,
        coalesce: false,
    })
    .unwrap();
    let first = Subscription::messages_to(id(101), owner.clone());
    bus.subscribe(first.clone()).unwrap();
    assert!(bus.subscribe(first.clone()).is_err());
    let data = agent_os_event::persistent::encode(&first).unwrap();
    let second = objects.create("subscription", data.clone()).unwrap().id;
    objects.update(&second, data).unwrap();
    bus.unsubscribe(&first.id).unwrap();
    bus.retire_owner(&owner).unwrap();
    bus.retire_owner(&owner).unwrap();
    assert!(bus.subscriptions(&owner).is_empty());
    assert_eq!(objects.read(&second, None), Err(ObjectError::NotFound));
    let history: Vec<_> = bus
        .drain(&audit, Delivery::Inbox, 20)
        .into_iter()
        .map(|e| (e.kind, e.source, e.content))
        .collect();
    assert_eq!(
        history,
        [
            ("object.created".into(), first.id.clone(), Value::U64(1)),
            ("object.created".into(), second.clone(), Value::U64(1)),
            ("object.updated".into(), second.clone(), Value::U64(2)),
            ("object.deleted".into(), first.id, Value::U64(1)),
            ("object.deleted".into(), second, Value::U64(2)),
        ]
    );
}

#[test]
fn installed_object_and_timer_events_reach_the_semantic_matcher_once() {
    use core::num::NonZeroU64;
    use iface_event::{Decision, Delivery, Filter, ObjectScope, PeriodicEvents, Subscription};
    use iface_object::ObjectData;

    let host = Arc::new(Host::default());
    let r = boot(&host, None);
    let objects = r.require::<Arc<dyn Objects>>();
    let events = r.require::<Arc<dyn Events>>();
    let data = ObjectData { bytes: Vec::new(), references: Vec::new() };
    let source = objects.create("program-result", data.clone()).unwrap().id;
    let owner = ObjectId { kind: "agent".into(), random: 41 };
    let matcher = ObjectId { kind: "agent".into(), random: 42 };
    events.bind_matcher(&matcher).unwrap();
    events.subscribe(Subscription {
        id: ObjectId { kind: "subscription".into(), random: 43 },
        owner: owner.clone(),
        filter: Filter {
            kind: None,
            scope: ObjectScope::Source(source.clone()),
            attributes: Vec::new(),
            semantic: Some("relevant".into()),
        },
        delivery: Delivery::Inbox,
        coalesce: false,
    }).unwrap();

    let check = |kind| {
        let notices = events.drain(&matcher, Delivery::Wake, 2);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].kind, iface_event::SEMANTIC_BATCH);
        let Value::U64(ticket) = notices[0].content else { panic!("missing matcher ticket") };
        let batch = events.take_batch(ticket).unwrap();
        assert_eq!(batch.event.source, source);
        assert_eq!(batch.event.kind, kind);
        assert_eq!(batch.candidates.len(), 1);
        assert!(events.drain(&owner, Delivery::Inbox, 1).is_empty());
        events.decide(batch.candidates.into_iter().next().unwrap(), Decision::Match).unwrap();
        let delivered = events.drain(&owner, Delivery::Inbox, 2);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].id, batch.event.id);
        assert!(events.take_batch(ticket).is_none());
    };
    objects.update(&source, data).unwrap();
    check("object.updated");
    r.require::<Arc<dyn PeriodicEvents>>().arm(&source, NonZeroU64::new(1).unwrap());
    r.require::<Arc<system::BoundSystem>>().periodic.release(host.now_ns() + 1);
    check(iface_event::TIMER_EXPIRED);
}

#[test]
fn growth_is_a_multicast_event_with_the_committed_revision() {
    use iface_context::{CONTEXT_GROWTH, Part, SegmentKind};
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    let r = boot(&Arc::new(Host::default()), None);
    let contexts = r.require::<Arc<dyn Contexts>>();
    let events = r.require::<Arc<dyn Events>>();
    let ctx = contexts.create(SegmentKind::User).unwrap();
    let owners = [21, 22].map(|random| ObjectId {
        kind: "observer".into(),
        random,
    });
    for owner in &owners {
        events
            .subscribe(Subscription {
                id: ObjectId {
                    kind: "subscription".into(),
                    random: owner.random,
                },
                owner: owner.clone(),
                filter: Filter {
                    kind: Some(CONTEXT_GROWTH.into()),
                    scope: ObjectScope::Source(ctx.clone()),
                    attributes: Vec::new(),
                    semantic: None,
                },
                delivery: Delivery::Inbox,
                coalesce: false,
            })
            .unwrap();
    }
    contexts.append(&ctx, Part::Text("first".into())).unwrap();
    contexts.seal(&ctx, SegmentKind::Model).unwrap();
    let writer = ObjectId {
        kind: "model".into(),
        random: 3,
    };
    contexts.begin_output(&ctx, &writer).unwrap();
    contexts
        .append_output(&ctx, &writer, Part::Text("a".into()))
        .unwrap();
    contexts
        .append_output(&ctx, &writer, Part::Text("bcd".into()))
        .unwrap();
    let expected = [(1, 5), (2, 5), (2, 5), (2, 6), (2, 9)];
    for owner in &owners {
        let growth = events.drain(owner, Delivery::Inbox, 10);
        assert_eq!(growth.len(), expected.len());
        for (i, (event, (segments, bytes))) in growth.iter().zip(expected).enumerate() {
            let values: Vec<_> = event
                .attributes
                .iter()
                .map(|a| (a.name.as_str(), a.value.clone()))
                .collect();
            assert!(values.contains(&("segments", Value::U64(segments))));
            assert!(values.contains(&("bytes", Value::U64(bytes))));
            assert!(values.contains(&("version", Value::U64(i as u64 + 2))));
        }
    }
}

#[test]
fn fork_inherits_context_and_bindings_and_cascades_only_private_resources() {
    use iface_context::{Part, SegmentKind};
    use iface_environment::{Environments, TargetKind};
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    use iface_harness::{Continuation, Harness, Input, Step};
    use iface_kernel::{AGENT_FORK, Call, CallContext, CallOutcome};
    use iface_object::ObjectData;
    use iface_program::Program;
    struct Done;
    impl Harness for Done {
        fn step(&self, _: Input) -> Result<Step, String> {
            Ok(Step {
                calls: Vec::new(),
                continuation: Continuation::Finished,
            })
        }
    }
    let host = Arc::new(Host::default());
    let r = boot_with_object_gc(&host, Some(test_swap_device()), "1");
    let objects = r.require::<Arc<dyn Objects>>();
    let store = r.require::<Arc<dyn iface_object::ObjectStore>>();
    let ctx = r.require::<Arc<dyn Contexts>>();
    let bus = r.require::<Arc<dyn Events>>();
    let environments: Arc<dyn Environments> = Arc::new(
        agent_env::EnvironmentComponent::register(
            agent_env::EnvironmentServices {
                objects: objects.clone(),
                store: r.require::<Arc<dyn ObjectStore>>().clone(),
                events: bus.clone(),
                activities: r.require::<Arc<dyn Activities>>().clone(),
                kernel: r.require::<Arc<dyn KernelInterface>>().clone(),
                clock: host.clone(),
                entropy: host.clone(),
            },
            ThreadLock::new,
        )
        .unwrap(),
    );
    (r.require::<Arc<dyn Fn(Arc<dyn Environments>) + Send + Sync>>())(environments.clone());
    let context = ctx.create(SegmentKind::System).unwrap();
    ctx.append(&context, Part::Text("sealed".into())).unwrap();
    ctx.seal(&context, SegmentKind::User).unwrap();
    ctx.append(&context, Part::Text("open".into())).unwrap();
    let env = environments.create().unwrap();
    let slot = environments
        .declare(&env, "data", TargetKind::Region, None)
        .unwrap();
    let program = r
        .require::<Arc<dyn Programs>>()
        .register(Program {
            entry: Entry::Builtin("test".into()),
            interfaces: Vec::new(),
            origin: None,
            previous: None,
        })
        .unwrap();
    let rt = r.require::<Arc<Runtime>>();
    rt.register_harness(&program, Arc::new(Done)).unwrap();
    objects
        .register(Box::new(StoredType::new("private", store.clone())))
        .unwrap();
    let private = objects
        .create(
            "private",
            ObjectData {
                bytes: Vec::new(),
                references: Vec::new(),
            },
        )
        .unwrap()
        .id;
    let parent = rt
        .create(agent_runtime::AgentSpec {
            program,
            context: context.clone(),
            environment: env.clone(),
            private: alloc::vec![private.clone()],
        })
        .unwrap();
    let subscription = ObjectId {
        kind: "subscription".into(),
        random: u128::MAX,
    };
    bus.subscribe(Subscription {
        id: subscription.clone(),
        owner: parent.clone(),
        filter: Filter {
            kind: Some("custom".into()),
            scope: ObjectScope::Any,
            attributes: Vec::new(),
            semantic: None,
        },
        delivery: Delivery::Wake,
        coalesce: true,
    })
    .unwrap();
    let caller = CallContext {
        agent: parent.clone(),
        activity: ObjectId {
            kind: "activity".into(),
            random: 0,
        },
    };
    let CallOutcome::Returned(values) = rt
        .invoke(
            &caller,
            Call {
                name: AGENT_FORK.into(),
                arguments: alloc::vec![Value::Object(parent.clone())],
            },
        )
        .unwrap()
    else {
        panic!("fork suspended")
    };
    let [Value::Object(child)] = values.as_slice() else {
        panic!("missing child")
    };
    let spec = rt.description(child).unwrap();
    assert_ne!(child, &parent);
    assert_eq!(bus.subscriptions(child).len(), 1);
    assert_eq!(
        ctx.view(&context, &[0, 1]).unwrap().segments,
        ctx.view(&spec.context, &[0, 1]).unwrap().segments
    );
    ctx.append(&spec.context, Part::Text("child only".into()))
        .unwrap();
    let child_context_block = ctx.seal(&spec.context, SegmentKind::Model).unwrap();
    let context_before_pageout = ctx.context_usage(&spec.context).unwrap();
    assert!(
        context_before_pageout
            .segments
            .iter()
            .any(|segment| segment.sealed && segment.bytes > 0)
    );
    assert_ne!(
        ctx.view(&context, &[1]).unwrap().segments,
        ctx.view(&spec.context, &[1]).unwrap().segments
    );
    assert_eq!(environments.find(&spec.environment, "data").unwrap(), slot);
    environments
        .declare(&spec.environment, "child only", TargetKind::Region, None)
        .unwrap();
    assert!(environments.find(&env, "child only").is_err());
    let pinned = rt.image(child).unwrap();
    assert!(rt.reclaim(0, 0).unwrap().is_empty());
    drop(pinned);
    assert!(rt.reclaim(u64::MAX, 0).unwrap().is_empty());
    assert_eq!(rt.reclaim(u64::MAX, 1).unwrap()[0].agent, *child);
    let pager = r.require::<Arc<dyn AgentPaging>>();
    assert_eq!(pager.resident_bytes(child), 0);
    // A direct context read faults the shared manifest and its blocks back in.
    assert_eq!(
        ctx.context_usage(&spec.context).unwrap(),
        context_before_pageout
    );
    assert!(store.get_block(child_context_block).is_ok());
    // The host test carrier executes inline. The cold read has completed
    // when send returns, before a worker has even requested this wake.
    rt.send(&parent, child, None, Value::U64(7)).unwrap();
    assert!(pager.resident_bytes(child) > 0);
    assert!(rt.reclaim(0, usize::MAX).unwrap().is_empty());
    assert_eq!(bus.drain(child, Delivery::Wake, 1).len(), 1);
    let pinned = rt.image(child).unwrap();
    rt.delete(child).unwrap();
    assert!(pager.resident_bytes(child) > 0);
    drop(pinned);
    rt.reap_deleted().unwrap();
    assert_eq!(pager.resident_bytes(child), 0);
    assert!(bus.subscriptions(child).is_empty());
    for id in [spec.context, spec.environment] {
        assert_eq!(objects.read(&id, None), Err(ObjectError::NotFound));
    }
    assert!(objects.read(&private, None).is_ok());
    assert_eq!(bus.subscriptions(&parent).len(), 2);
    rt.delete(&parent).unwrap();
    assert_eq!(objects.read(&private, None), Err(ObjectError::NotFound));
    assert_eq!(
        objects.read(&subscription, None),
        Err(ObjectError::NotFound)
    );
    assert!(ctx.view(&context, &[0]).is_ok() && environments.find(&env, "data").is_ok());
}

#[test]
fn deleting_an_installed_agent_wakes_its_interface_caller() {
    use iface_activity::{State, WaitCondition};
    use iface_environment::{Implementor, Interface, Invocation, Signature};
    use iface_kernel::{CallContext, CallError, CallOutcome};

    let mut registry = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut registry);
    let env = bind_environments(&registry).unwrap();
    let runtime = registry.require::<Arc<Runtime>>();
    let activities = registry.require::<Arc<dyn Activities>>();
    activities.set_manual_claims(true);
    let caller = system::mount(&registry, "interface-caller", Arc::new(Finish)).unwrap();
    let receiver = system::mount(&registry, "interface-receiver", Arc::new(Finish)).unwrap();
    runtime.send(&caller, &caller, None, Value::Unit).unwrap();
    let activity = runtime.wake_one().unwrap().unwrap();
    let running = activities.next_shared(0).unwrap();
    assert_eq!(running.id, activity);
    let context = CallContext {
        agent: caller,
        activity: activity.clone(),
    };
    let target = Interface {
        signature: Signature {
            parameters: Vec::new(),
            returns: Vec::new(),
        },
        implementor: Implementor::Agent(receiver.clone()),
    };
    let Invocation::Outcome(CallOutcome::Pending(request)) =
        env.prepare_call(&context, target, Vec::new()).unwrap()
    else {
        panic!("pending call")
    };
    activities
        .wait(
            &activity,
            running.resume.clone(),
            WaitCondition::InterfaceReply(request.clone()),
        )
        .unwrap();
    runtime.delete(&receiver).unwrap();
    // The scheduler must observe the wake before another caller enters the environment.
    assert_eq!(activities.get(&activity).unwrap().state, State::Ready);
    assert_eq!(
        env.take_reply_result(&activity, &request),
        Some(Err(CallError::Failed("receiving Agent was deleted".into())))
    );
    assert_eq!(env.take_reply_result(&activity, &request), None);
}

#[test]
fn shared_atomic_regions_resolve_trial_copies_independently() {
    use iface_environment::{
        AtomicAdmission, ForkMode, PinRequest, Region, RegionPins, Target, TargetKind, WrittenPages,
    };
    use iface_object::ObjectData;

    let mut registry = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut registry);
    let envs = bind_environments(&registry).unwrap();
    let pins = registry.require::<Arc<dyn RegionPins>>();
    let objects = registry.require::<Arc<dyn Objects>>();
    let original = objects
        .create(
            agent_env::TRIAL_REGION_KIND,
            ObjectData {
                bytes: alloc::vec![0; 16],
                references: Vec::new(),
            },
        )
        .unwrap();
    let parent = envs.create().unwrap();
    let slot = envs
        .declare(&parent, "counter", TargetKind::Region, None)
        .unwrap();
    envs.bind(
        &parent,
        slot,
        Target::Region(Region {
            object: original.id.clone(),
            offset: 0,
            length: 16,
        }),
    )
    .unwrap();
    envs.boundary(&parent).unwrap();
    let trial = envs.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
    let open = |env: &ObjectId| {
        let request = PinRequest {
            object: original.id.clone(),
            write: true,
        };
        let AtomicAdmission::Granted(step) = pins.begin_atomic_step(env, &[request], None).unwrap()
        else {
            panic!("expected access to the effective region");
        };
        step
    };
    let read = |env: &ObjectId| {
        let mut bytes = [0; 8];
        envs.read_region(env, slot, 0, &mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    };
    let child_step = open(&trial);
    child_step
        .with_words(&mut |w| {
            w[0][0].fetch_add(9, Ordering::SeqCst);
        })
        .unwrap();
    assert_eq!((read(&parent), read(&trial)), (0, 9));
    let parent_step = open(&parent);
    parent_step
        .with_words(&mut |w| {
            w[0][0].fetch_add(4, Ordering::SeqCst);
        })
        .unwrap();
    assert_eq!((read(&parent), read(&trial)), (4, 9));
    assert_eq!(objects.region_pages(&original).unwrap().to_bytes()[0], 0);
    let written = [WrittenPages::from([0])];
    child_step.publish(&written).unwrap();
    parent_step.publish(&written).unwrap();
    drop((child_step, parent_step));
    assert_eq!((read(&parent), read(&trial)), (4, 9));
    assert_eq!(objects.region_pages(&original).unwrap().to_bytes()[0], 0);
}

#[test]
fn replied_caller_consumes_once_while_the_receiver_still_owns_its_turn() {
    receiver_handoff(false);
}

#[test]
fn unclaimed_ready_caller_does_not_hold_the_receivers_next_root() {
    receiver_handoff(true);
}

fn receiver_handoff(leave_ready: bool) {
    use alloc::vec;
    use iface_activity::{State, WaitCondition};
    use iface_environment::{
        Environments, Implementor, Interface, Invocation, Signature, ValueType,
    };
    use iface_harness::{Continuation, Harness, Input, Step};
    use iface_event::capacity::{WaitTarget, WaitTargets};
    use iface_kernel::{CallContext, CallOutcome};
    struct Respond(Arc<dyn Environments>);
    impl Harness for Respond {
        fn step(&self, input: Input) -> Result<Step, String> {
            let [event] = input.events.as_slice() else {
                panic!("expected call")
            };
            let (Some(iface_event::Cause::Activity(caller)), Value::Object(request)) =
                (&event.cause, &event.content)
            else {
                panic!("expected reply handle")
            };
            self.0
                .reply(caller, request, &input.caller.agent, &[Value::U64(42)])
                .unwrap();
            assert!(
                self.0
                    .reply(caller, request, &input.caller.agent, &[Value::U64(43)])
                    .is_err()
            );
            Ok(system::step(Continuation::Finished))
        }
    }
    let mut r = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut r);
    let env = bind_environments(&r).unwrap();
    let rt = r.require::<Arc<Runtime>>();
    let acts = r.require::<Arc<dyn Activities>>();
    acts.set_manual_claims(true);
    let owner = system::mount(&r, "return caller", Arc::new(Finish)).unwrap();
    let recipient = system::mount(&r, "return recipient", Arc::new(Respond(env.clone()))).unwrap();
    rt.send(&owner, &owner, None, Value::Unit).unwrap();
    let caller = rt.wake_one().unwrap().unwrap();
    let running = acts.next_shared(0).unwrap();
    assert_eq!(running.id, caller);
    let context = CallContext {
        agent: owner.clone(),
        activity: caller.clone(),
    };
    let interface = Interface {
        signature: Signature {
            parameters: Vec::new(),
            returns: alloc::vec![ValueType::U64],
        },
        implementor: Implementor::Agent(recipient.clone()),
    };
    let Invocation::Outcome(CallOutcome::Pending(request)) =
        env.prepare_call(&context, interface, vec![]).unwrap()
    else {
        panic!("expected pending Agent call")
    };
    acts.wait(
        &caller,
        running.resume.clone(),
        WaitCondition::InterfaceReply(request.clone()),
    )
    .unwrap();
    assert_eq!(rt.waiting_on(&caller), WaitTarget::Reply {
        request: request.clone(), target: None,
    });
    let receiver = rt.wake_one().unwrap().unwrap();
    assert_eq!(rt.waiting_on(&caller), WaitTarget::Reply {
        request: request.clone(), target: Some(receiver.clone()),
    });
    let next_message = rt.send(&owner, &recipient, None, Value::Unit).unwrap();
    let receiving = acts.next_shared(0).unwrap();
    assert_eq!(receiving.id, receiver);
    acts.execute(&receiving).unwrap();

    assert_eq!(acts.get(&caller).unwrap().state, State::Ready);
    assert!(matches!(
        acts.get(&receiver).unwrap().state,
        State::Running { .. }
    ));
    assert!(rt.wake_one().unwrap().is_none());
    if leave_ready {
        rt.reclaim_idle().unwrap();
        assert_eq!(acts.get(&caller).unwrap().state, State::Ready);
    } else {
        let resumed = acts.next_shared(0).unwrap();
        assert_eq!(resumed.id, caller);
        assert!(matches!(
            acts.get(&receiver).unwrap().state,
            State::Running { .. }
        ));
        assert_eq!(env.take_reply_result(&caller, &request), Some(Ok(vec![Value::U64(42)])));
        assert_eq!(env.take_reply_result(&caller, &request), None);
        acts.execute(&resumed).unwrap();
    }
    let next = rt
        .wake_one()
        .unwrap()
        .expect("next receiver turn after cleanup");
    assert_eq!(acts.get(&next).unwrap().start.cause, Some(next_message));
    if leave_ready {
        assert_eq!(env.take_reply_result(&caller, &request), Some(Ok(vec![Value::U64(42)])));
        assert_eq!(env.take_reply_result(&caller, &request), None);
    }
    assert!(rt.wake_one().unwrap().is_none());
}

#[test]
fn public_program_run_dispatches_builtin_and_harness_children() {
    use iface_activity::{EndState, State};
    use iface_kernel::{CallContext, Value};
    use iface_program::Program;
    let mut r = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut r);
    let owner = system::mount(&r, "program.parent", Arc::new(Finish)).unwrap();
    let rt = r.require::<Arc<Runtime>>();
    let spec = rt.description(&owner).unwrap();
    let acts = r.require::<Arc<dyn Activities>>();
    let programs = r.require::<Arc<dyn Programs>>();
    rt.send(&owner, &owner, None, Value::Unit).unwrap();
    let parent = rt.wake_one().unwrap().unwrap();
    assert_eq!(acts.next(0).unwrap().id, parent);
    let caller = CallContext {
        agent: owner,
        activity: parent,
    };
    let builtin = programs
        .register(Program {
            entry: Entry::Builtin("clock.now".into()),
            interfaces: Vec::new(),
            origin: None,
            previous: None,
        })
        .unwrap();
    let a = programs
        .run(&caller, &builtin, &spec.environment, None)
        .unwrap();
    let b = programs
        .run(&caller, &spec.program, &spec.environment, None)
        .unwrap();
    for id in [&a, &b] {
        let running = acts.next(0).unwrap();
        assert_eq!(&running.id, id);
        assert_eq!(running.start.parent.as_ref(), Some(&caller.activity));
        acts.execute(&running).unwrap();
    }
    let State::Ended(EndState::Completed(Some(result))) = acts.get(&a).unwrap().state else {
        panic!("builtin result")
    };
    let bytes = r
        .require::<Arc<dyn Objects>>()
        .read(&result, None)
        .unwrap()
        .data
        .bytes;
    assert!(matches!(
        serde_json::from_slice::<Vec<Value>>(&bytes)
            .unwrap()
            .as_slice(),
        [Value::U64(_)]
    ));
    assert_eq!(
        acts.get(&b).unwrap().state,
        State::Ended(EndState::Completed(None))
    );
}

#[test]
fn text_job_uses_model_wait_without_persistent_subscription() {
    use iface_activity::WaitCondition;
    use iface_context::{Part, SegmentKind};
    use iface_harness::Continuation;
    use iface_kernel::CallContext;
    use iface_model::{ModelError, ModelIo, Request};

    struct Reply {
        caller: CallContext,
        retained: Mutex<Option<iface_model::Outcome>>,
        cancels: AtomicU64,
    }
    impl ModelIo for Reply {
        fn submit_with(&self, request: Request, _: iface_model::SubmitOptions) -> Result<ObjectId, ModelError> {
            Ok(ObjectId {
                kind: "model-request".into(),
                random: request.context.context.random,
            })
        }
        fn take_result(&self, caller: &CallContext, _: &ObjectId) -> Option<iface_model::Outcome> {
            assert_eq!(caller, &self.caller);
            self.retained.lock().unwrap().take()
        }
        fn cancel(&self, _: &ObjectId) -> Result<(), ModelError> {
            self.cancels.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let host = Arc::new(Host::default());
    let mut r = boot(&host, None);
    let caller = CallContext {
        agent: ObjectId {
            kind: "agent".into(),
            random: 3,
        },
        activity: ObjectId {
            kind: "activity".into(),
            random: 4,
        },
    };
    let io = Arc::new(Reply {
        caller: caller.clone(),
        retained: Mutex::new(Some(Ok(Vec::new()))),
        cancels: AtomicU64::new(0),
    });
    let model_io: Arc<dyn ModelIo> = io.clone();
    r.provide::<Arc<dyn ModelIo>>(model_io);
    let model = system::TextModel::new(&r, "test").unwrap();
    let contexts = r.require::<Arc<dyn Contexts>>();
    let events = r.require::<Arc<dyn Events>>();
    let start = |timeout_ns| {
        let scratch = contexts.create(SegmentKind::System).unwrap();
        let job = model
            .submit_in(
                scratch.clone(),
                &caller,
                "prompt",
                "input".into(),
                timeout_ns,
            )
            .unwrap();
        assert!(events.subscriptions(&scratch).is_empty());
        contexts
            .append(&scratch, Part::Text("reply".into()))
            .unwrap();
        (scratch, job)
    };
    let (_, mut completed) = start(10_000);
    assert_eq!(completed.poll(), Ok(Some("reply".into())));
    drop(completed);

    *io.retained.lock().unwrap() = Some(Err(ModelError::Transport));
    let (_, mut failed) = start(10_000);
    assert_eq!(failed.poll(), Err("model failed Transport".into()));
    drop(failed);

    let cancels_before_timeout = io.cancels.load(Ordering::Relaxed);
    *io.retained.lock().unwrap() = None;
    let (_, mut timed_out) = start(100_000);
    assert_eq!(timed_out.poll(), Ok(None));
    assert!(matches!(
        timed_out.wait().continuation,
        Continuation::Wait(WaitCondition::Model(_))
    ));
    host.now.fetch_add(100_001, Ordering::Relaxed);
    assert_eq!(timed_out.poll(), Err("model timeout".into()));
    assert_eq!(
        io.cancels.load(Ordering::Relaxed),
        cancels_before_timeout + 1
    );
    drop(timed_out);
    assert_eq!(
        io.cancels.load(Ordering::Relaxed),
        cancels_before_timeout + 1
    );

    let (_, mut arrived_after_deadline) = start(100_000);
    assert_eq!(arrived_after_deadline.poll(), Ok(None));
    host.now.fetch_add(100_001, Ordering::Relaxed);
    *io.retained.lock().unwrap() = Some(Ok(Vec::new()));
    assert_eq!(arrived_after_deadline.poll(), Ok(Some("reply".into())));
    drop(arrived_after_deadline);
}

struct Finish;

#[test]
fn bound_system_services_work_after_leaving_boot_assembly() {
    use iface_kernel::CallContext;
    use iface_system_agent::SystemServices;
    struct Capture(Mutex<Vec<Record>>);
    impl Measurements for Capture {
        fn enable(&self, _: bool) {}
        fn record(&self, record: Record) {
            self.0.lock().unwrap().push(record);
        }
        fn drain(&self, _: u32, _: usize) -> Batch {
            Batch {
                records: core::mem::take(&mut *self.0.lock().unwrap()),
                lost: 0,
            }
        }
    }
    let clock = Arc::new(Host::default());
    let capture = Arc::new(Capture(Mutex::default()));
    let services = {
        let mut r = Registry::default();
        r.provide::<Arc<dyn Clock>>(clock.clone());
        r.provide::<Arc<dyn Entropy>>(clock.clone());
        r.provide::<Arc<dyn Carriers>>(clock.clone());
        r.provide::<Arc<dyn SerialDevice>>(clock.clone());
        r.provide::<fn() -> u32>(|| 3);
        r.provide::<Arc<dyn Measurements>>(capture.clone());
        install(&mut r);
        agent_env::install(&mut r);
        r.require::<SystemServices>().clone()
    };
    let owner = services
        .host
        .mount("bound.system", Arc::new(Finish))
        .unwrap();
    let (program, env) = services.host.describe(&owner).unwrap();
    assert_eq!(env.kind, "environment");
    let state = services.state(0usize);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..100 {
                    state.with(|n| *n += 1);
                }
            });
        }
    });
    let count = state.with(|n| *n);
    assert_eq!(count, 400);
    let caller = CallContext {
        agent: owner.clone(),
        activity: env,
    };
    let before = services.trace.now_ns();
    services
        .trace
        .record("bound.test", &caller, &program.id, count as u64);
    let records = capture.drain(3, usize::MAX).records;
    let recorded = records.last().unwrap();
    assert_eq!(
        (
            recorded.kind,
            recorded.cpu,
            recorded.time_ns,
            recorded.value
        ),
        ("bound.test", 3, before + 1, 400)
    );
}

impl iface_harness::Harness for Finish {
    fn step(&self, _: iface_harness::Input) -> Result<iface_harness::Step, alloc::string::String> {
        Ok(system::step(iface_harness::Continuation::Finished))
    }
}

#[test]
fn finished_harness_parks_between_sends_to_a_full_receiver() {
    use iface_activity::{State, WaitCondition};
    use iface_harness::{Continuation, Harness, Input, Step};
    use iface_kernel::Call;

    struct SendTwice(ObjectId, AtomicU64);
    impl Harness for SendTwice {
        fn step(&self, _: Input) -> Result<Step, String> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Ok(Step {
                calls: [51, 52]
                    .into_iter()
                    .map(|n| Call {
                        name: "agent.send".into(),
                        arguments: alloc::vec![Value::Object(self.0.clone()), Value::U64(n)],
                    })
                    .collect(),
                continuation: Continuation::Finished,
            })
        }
    }

    let mut r = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut r);
    let activities = r.require::<Arc<dyn Activities>>();
    activities.set_manual_claims(true);
    let rt = r.require::<Arc<Runtime>>();
    let events = r.require::<Arc<dyn Events>>();
    let receiver = system::mount(&r, "full-receiver", Arc::new(Finish)).unwrap();
    let harness = Arc::new(SendTwice(receiver.clone(), AtomicU64::default()));
    let sender = system::mount(&r, "sending-harness", harness.clone()).unwrap();
    rt.send(&sender, &sender, None, Value::Unit).unwrap();
    let id = rt.wake_one().unwrap().unwrap();
    for n in 0..32 {
        rt.send(&sender, &receiver, None, Value::U64(n)).unwrap();
    }
    for n in 0..2 {
        let active = activities.next_shared(0).unwrap();
        assert_eq!(active.id, id);
        rt.run_claimed(&active).unwrap();
        assert!(matches!(
            activities.get_shared(&id).unwrap().state,
            State::Waiting(WaitCondition::InterfaceReply(_))
        ));
        let wake = events.drain(&receiver, iface_event::Delivery::Wake, 1);
        assert_eq!(wake[0].content, Value::U64(n));
    }
    let active = activities.next_shared(0).unwrap();
    assert_eq!(active.id, id);
    rt.run_claimed(&active).unwrap();
    assert_eq!(harness.1.load(Ordering::Relaxed), 1);
    let wakes = events.drain(&receiver, iface_event::Delivery::Wake, 40);
    assert!(
        wakes
            .into_iter()
            .map(|e| e.content)
            .eq((2..32).chain([51, 52]).map(Value::U64))
    );
}

#[test]
fn environment_reply_between_harness_read_and_wait_registration_resumes_once() {
    use iface_activity::{ActivityError, WaitCondition};
    use iface_environment::{
        Environments, Implementor, Interface, Invocation, Signature, ValueType,
    };
    use iface_harness::{Continuation, Harness, Input, Step};
    use iface_kernel::CallOutcome;

    struct RoundTrip {
        env: Arc<dyn Environments>,
        request: Mutex<Option<ObjectId>>,
        target: ObjectId,
    }
    impl Harness for RoundTrip {
        fn step(&self, input: Input) -> Result<Step, String> {
            let activity = &input.caller.activity;
            let mut pending = self.request.lock().unwrap();
            if let Some(request) = pending.take() {
                assert_eq!(
                    self.env.take_reply_result(activity, &request),
                    Some(Ok(alloc::vec![Value::U64(42)]))
                );
                return Ok(system::step(Continuation::Finished));
            }
            let target = &self.target;
            let interface = Interface {
                signature: Signature {
                    parameters: Vec::new(),
                    returns: alloc::vec![ValueType::U64],
                },
                implementor: Implementor::Agent(target.clone()),
            };
            let Invocation::Outcome(CallOutcome::Pending(request)) = self
                .env
                .prepare_call(&input.caller, interface, Vec::new())
                .unwrap()
            else {
                panic!("expected pending call")
            };
            assert_eq!(self.env.take_reply_result(activity, &request), None);
            self.env
                .reply(activity, &request, target, &[Value::U64(42)])
                .unwrap();
            *pending = Some(request.clone());
            Ok(system::step(Continuation::Wait(
                WaitCondition::InterfaceReply(request),
            )))
        }
    }
    let mut r = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut r);
    let env = bind_environments(&r).unwrap();
    r.require::<Arc<dyn Activities>>().set_manual_claims(true);
    let target = system::mount(&r, "reply-race-target", Arc::new(Finish)).unwrap();
    let harness = Arc::new(RoundTrip {
        env,
        target,
        request: Mutex::default(),
    });
    let owner = system::mount(&r, "reply-race", harness.clone()).unwrap();
    let runtime = r.require::<Arc<Runtime>>();
    runtime.send(&owner, &owner, None, Value::Unit).unwrap();
    let id = runtime.wake_one().unwrap().unwrap();
    let activities = r.require::<Arc<dyn Activities>>();
    activities.execute(&activities.next(0).unwrap()).unwrap();
    assert!(harness.request.lock().unwrap().is_some());
    assert_eq!(activities.ready_queue(), [id.clone()]);
    activities.execute(&activities.next(0).unwrap()).unwrap();
    assert!(harness.request.lock().unwrap().is_none());
    assert_eq!(activities.get(&id), Err(ActivityError::Unknown));
    assert!(activities.ready_queue().is_empty());
}

#[test]
fn a_prepared_wake_transfers_once_and_loses_eligibility_on_update_or_eviction() {
    use iface_harness::{Continuation, Harness, Input, Step};
    type Job = Box<dyn FnOnce() + Send>;
    #[derive(Default)]
    struct Jobs(Mutex<alloc::collections::VecDeque<Job>>);
    impl Carriers for Jobs {
        fn dispatch(&self, _: CpuId, job: Job) -> Result<(), PlatformError> {
            self.0.lock().unwrap().push_back(job);
            Ok(())
        }
    }
    impl Jobs {
        fn run(&self) {
            loop {
                let job = self.0.lock().unwrap().pop_front();
                let Some(job) = job else { break };
                job();
            }
        }
    }
    #[derive(Default)]
    struct Received(Mutex<Vec<ObjectId>>);
    impl Harness for Received {
        fn step(&self, input: Input) -> Result<Step, String> {
            let [event] = input.events.as_slice() else {
                panic!("expected one accepted event")
            };
            self.0.lock().unwrap().push(event.id.clone());
            Ok(system::step(Continuation::Finished))
        }
    }
    let mut r = boot(&Arc::new(Host::default()), Some(test_swap_device()));
    agent_env::install(&mut r);
    let rt = r.require::<Arc<Runtime>>();
    let objects = r.require::<Arc<dyn Objects>>();
    let events = r.require::<Arc<dyn Events>>();
    let activities = r.require::<Arc<dyn Activities>>();
    let inputs = Arc::new(Received::default());
    let owner = system::mount(&r, "prepared-input", inputs.clone()).unwrap();
    let jobs = Arc::new(Jobs::default());
    let receiver =
        rt.enable_wake_receiver(jobs.clone(), 1, || {}, None, |error| panic!("{error:?}"));
    let signals = Arc::new(AtomicU64::new(0));
    let bell = signals.clone();
    receiver.enable_prepared_wakes(Arc::new(move || {
        bell.fetch_add(1, Ordering::Relaxed);
    }));
    let send = || rt.send(&owner, &owner, None, Value::Unit).unwrap();
    let mut expected = Vec::new();
    let consume = || {
        receiver.retry_pending();
        jobs.run();
    };
    for _ in 0..2 {
        expected.push(send());
        consume();
    }
    assert!(activities.ready_queue().is_empty());
    assert_eq!(*inputs.0.lock().unwrap(), expected);
    let charged = rt.resident_bytes(&owner);
    let direct = send();
    assert_eq!(signals.load(Ordering::Relaxed), 1);
    assert_eq!(*inputs.0.lock().unwrap(), expected);
    assert!(!events.has_pending_delivery(&owner));
    let queued = activities.ready_queue();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        activities.get(&queued[0]).unwrap().start.cause.as_ref(),
        Some(&direct)
    );
    expected.push(direct);
    consume();
    assert_eq!(*inputs.0.lock().unwrap(), expected);

    // A prepared turn can be ready when its context changes. Its successor
    // must revalidate the image before it can consume a new event directly.
    expected.push(send());
    assert!(!events.has_pending_delivery(&owner));
    let context = rt.description(&owner).unwrap().context;
    let store = r.require::<Arc<dyn ObjectStore>>();
    let body = store.read(&context, None).unwrap().data;
    store.write(&context, body).unwrap();
    consume();
    let prior = signals.load(Ordering::Relaxed);
    expected.push(send());
    assert_eq!(signals.load(Ordering::Relaxed), prior);
    assert!(events.has_pending_delivery(&owner));
    consume();
    assert_eq!(*inputs.0.lock().unwrap(), expected);

    let record = objects.read(&owner, None).unwrap();
    objects.update(&owner, record.data).unwrap();
    assert!(rt.resident_bytes(&owner) < charged);
    expected.push(send());
    assert!(events.has_pending_delivery(&owner));
    assert!(activities.ready_queue().is_empty());
    consume();
    assert_eq!(rt.resident_bytes(&owner), charged);
    assert!(rt.hibernate(&owner).unwrap().is_some());
    assert!(rt.resident_bytes(&owner) < charged);
    expected.push(send());
    assert!(activities.ready_queue().is_empty());
    consume();
    assert_eq!(*inputs.0.lock().unwrap(), expected);
    activities.set_manual_claims(true);
    expected.push(send());
    assert!(events.has_pending_delivery(&owner));
    assert!(activities.ready_queue().is_empty());
    activities.set_manual_claims(false);
    consume();
    assert_eq!(*inputs.0.lock().unwrap(), expected);
    // Replacing the program leaves the old revision readable for ordinary
    // activation, while a weak reservation on that revision cannot activate.
    let program = rt.description(&owner).unwrap().program;
    let programs = r.require::<Arc<dyn Programs>>();
    let mut replacement = programs.read(&program).unwrap();
    replacement.previous = Some(program.clone());
    programs.register(replacement).unwrap();
    let prior = signals.load(Ordering::Relaxed);
    expected.push(send());
    assert!(events.has_pending_delivery(&owner));
    assert!(activities.ready_queue().is_empty());
    assert_eq!(signals.load(Ordering::Relaxed), prior);
    consume();
    assert_eq!(*inputs.0.lock().unwrap(), expected);
    objects.delete(&owner).unwrap();
    rt.reap_deleted().unwrap();
    assert_eq!(rt.resident_bytes(&owner), 0);

    // This owner still has a valid program and an unused reservation at deletion.
    let other = system::mount(&r, "prepared-at-delete", inputs.clone()).unwrap();
    let wake_other = || {
        rt.send(&other, &other, None, Value::Unit).unwrap();
        consume();
    };
    wake_other();
    let first = rt.resident_bytes(&other);
    wake_other();
    let reserved = rt.resident_bytes(&other);
    assert!(reserved > first);
    objects.delete(&other).unwrap();
    assert!(rt.resident_bytes(&other) < reserved);
    rt.reap_deleted().unwrap();
    assert_eq!(rt.resident_bytes(&other), 0);
    assert!(activities.ready_queue().is_empty());
}

#[test]
fn intersecting_object_groups_finish_in_opposite_source_order() {
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    use iface_object::ObjectData;
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    let r = boot(&Arc::new(Host::default()), None);
    let objects = r.require::<Arc<dyn Objects>>();
    let events = r.require::<Arc<dyn Events>>();
    let data = || ObjectData { bytes: alloc::vec![1], references: Vec::new() };
    let x = objects.create("program-result", data()).unwrap().id;
    let y = objects.create("program-result", data()).unwrap().id;
    let owner = ObjectId { kind: "group-audit".into(), random: 1 };
    for (i, source) in [x.clone(), y.clone()].into_iter().enumerate() {
        events.subscribe(Subscription {
            id: ObjectId { kind: "subscription".into(), random: 901 + i as u128 },
            owner: owner.clone(),
            delivery: Delivery::Inbox,
            coalesce: false,
            filter: Filter {
                kind: Some("object.updated".into()),
                scope: ObjectScope::Source(source),
                attributes: Vec::new(),
                semantic: None,
            },
        }).unwrap();
    }
    let before = objects.superseded_notifications();
    let sync = Arc::new(Barrier::new(2));
    let (finished, done) = mpsc::channel();
    let mut threads = Vec::new();
    for (carrier, a, b) in [(1, x.clone(), y.clone()), (2, y.clone(), x.clone())] {
        let (objects, sync, finished) = (objects.clone(), sync.clone(), finished.clone());
        threads.push(thread::spawn(move || {
            TEST_CARRIER_KEY.with(|key| key.set(carrier));
            objects.try_batch_changes(&mut || {
                assert_eq!(objects.update(&a, data()).unwrap(), 2);
                sync.wait();
                assert_eq!(objects.update(&b, data()).unwrap(), 3);
                // Both groups own two committed rows before either starts closing.
                sync.wait();
            }).unwrap();
            finished.send(()).unwrap();
        }));
    }
    for _ in 0..2 {
        done.recv_timeout(Duration::from_secs(5)).expect("both groups must close");
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let rows = events.drain(&owner, Delivery::Inbox, 8);
    let position = |source: &ObjectId, version| {
        rows.iter().position(|e| e.source == *source && e.content == Value::U64(version))
    };
    for (first, second) in [(&x, &y), (&y, &x)] {
        let last = position(first, 3).expect("latest object version");
        if let Some(earlier) = position(first, 2) {
            assert!(earlier < last);
            assert!(earlier < position(second, 3).unwrap());
        }
    }
    assert_eq!(rows.len() as u64 + objects.superseded_notifications() - before, 4);
}

#[test]
fn overlapping_object_groups_publish_monotone_versions_and_count_superseded_rows() {
    use iface_event::{Attribute, Delivery, Filter, ObjectScope, Subscription};
    use iface_object::ObjectData;
    let r = boot(&Arc::new(Host::default()), None);
    let objects = r.require::<Arc<dyn Objects>>();
    let bus = r.require::<Arc<dyn Events>>();
    let owner = ObjectId { kind: "audit".into(), random: 271 };
    objects.register(Box::new(objects::MemoryType::new("audited", ThreadLock::new))).unwrap();
    bus.subscribe(Subscription {
        id: ObjectId { kind: "subscription".into(), random: 984 },
        owner: owner.clone(), delivery: Delivery::Inbox, coalesce: false,
        filter: Filter { kind: None, scope: ObjectScope::Any,
            attributes: alloc::vec![Attribute{name:"object_type".into(),value:Value::Text("audited".into())}], semantic: None },
    }).unwrap();
    let data = || ObjectData { bytes: alloc::vec![7], references: Vec::new() };
    let create = || objects.create("audited", data()).unwrap().id;
    let x = create();
    let y = create();
    let z = create();
    let drain = || bus.drain(&owner, Delivery::Inbox, 32).into_iter()
        .map(|e| (e.source, e.kind, e.content)).collect::<Vec<_>>();
    assert_eq!(drain().len(),3);
    let before = objects.superseded_notifications();
    let updated = |id: &ObjectId, version| (id.clone(), String::from("object.updated"), Value::U64(version));
    let deleted = |id: &ObjectId, version| (id.clone(), String::from("object.deleted"), Value::U64(version));
    objects.try_batch_changes(&mut || {
        objects.update(&y, data()).unwrap();
        objects.update(&x, data()).unwrap();
        objects.try_batch_changes(&mut || { objects.update(&x, data()).unwrap(); }).unwrap();
        assert_eq!(drain(), [updated(&x,3)]);
        objects.update(&z, data()).unwrap();
    }).unwrap();
    assert_eq!(drain(), [updated(&y,2),updated(&z,2)]);
    objects.try_batch_changes(&mut || {
        objects.update(&x, data()).unwrap();
        objects.try_batch_changes(&mut || {objects.delete(&x).unwrap();}).unwrap();
        assert_eq!(drain(), [deleted(&x,4)]);
    }).unwrap();
    assert!(drain().is_empty());
    assert_eq!(objects.superseded_notifications()-before,2);
    objects.try_batch_changes(&mut || {
        objects.update(&y, data()).unwrap();
        objects.delete(&y).unwrap();
    }).unwrap();
    assert_eq!(drain(), [updated(&y,3),deleted(&y,3)]);
    assert_eq!(objects.superseded_notifications()-before,2);
}

#[test]
fn a_parked_object_listener_leaves_other_sources_publishable() {
    use iface_event::{Delivery, Filter, ObjectScope, Subscription};
    use iface_object::ObjectData;
    use std::{sync::mpsc, thread, time::Duration};
    let r = boot(&Arc::new(Host::default()), None);
    let objects = r.require::<Arc<dyn Objects>>().clone();
    let events = r.require::<Arc<dyn Events>>().clone();
    let data = || ObjectData { bytes: alloc::vec![1], references: Vec::new() };
    let x = objects.create("program-result", data()).unwrap().id;
    let y = objects.create("program-result", data()).unwrap().id;
    let subscribe = |n, source: ObjectId| {
        let owner = ObjectId { kind: "source-audit".into(), random: n };
        events.subscribe(Subscription {
            id: ObjectId {kind: "subscription".into(), random: n},
            owner: owner.clone(), delivery: Delivery::Inbox, coalesce: false,
            filter: Filter { kind: Some("object.updated".into()), scope: ObjectScope::Source(source),
                attributes: Vec::new(), semantic: None },
        }).unwrap();
        owner
    };
    let first = subscribe(451, x.clone());
    let second = subscribe(452, y.clone());
    let (entered, wait) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let held = Mutex::new(held);
    let watch = first.clone();
    events.set_delivery_listener(Arc::new(move |owners| {
        if owners.contains(&watch) {
            entered.send(()).unwrap();
            held.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }));
    events.watch_next_delivery(&first);
    thread::scope(|scope| {
        let objects_a = objects.clone();
        scope.spawn(move || { TEST_CARRIER_KEY.with(|k| k.set(451)); objects_a.update(&x, data()).unwrap(); });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        objects.update(&y, data()).unwrap();
        let rows = events.drain(&second, Delivery::Inbox, 1);
        release.send(()).unwrap();
        assert_eq!(rows.len(),1);
        assert_eq!(rows[0].source,y);
    });
}

#[test]
fn synchronous_agent_calls_use_the_original_request_once_on_hits_and_declines() {
    use iface_environment::{Implementor, Interface, Invocation, Signature, ValueType};
    use iface_event::direct::{DirectFallback, PreparedCall, SynchronousEntry};
    use iface_kernel::{CallContext, CallOutcome};
    struct Leaf(Arc<AtomicU64>, Arc<AtomicU64>, Arc<dyn Activities>);
    impl SynchronousEntry for Leaf {
        fn prepare(
            &self,
            callee: &CallContext,
            _: &ObjectId,
            _: &Arc<iface_event::Event>,
        ) -> Result<PreparedCall, DirectFallback> {
            match self.0.load(Ordering::Relaxed) {
                1 => return Err(DirectFallback::WouldWait),
                2 => self.2.cancel(&callee.activity).unwrap(),
                _ => (),
            }
            let count = self.1.clone();
            Ok(Box::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(alloc::vec![Value::U64(42)])
            }))
        }
    }
    let mut registry = boot(&Arc::new(Host::default()), None);
    agent_env::install(&mut registry);
    let env = bind_environments(&registry).unwrap();
    let rt = registry.require::<Arc<Runtime>>();
    let activities = registry.require::<Arc<dyn Activities>>();
    activities.set_manual_claims(true);
    let caller = system::mount(&registry, "sync caller", Arc::new(Finish)).unwrap();
    let receiver = system::mount(&registry, "sync receiver", Arc::new(Finish)).unwrap();
    rt.send(&caller, &caller, None, Value::Unit).unwrap();
    let activity = rt.wake_one().unwrap().unwrap();
    assert_eq!(activities.next_shared(0).unwrap().id, activity);
    let context = CallContext {
        agent: caller,
        activity,
    };
    let calls = registry.require::<Arc<dyn Events>>().direct_calls().unwrap();
    let callee_env = rt.description(&receiver).unwrap().environment;
    let block = Arc::new(AtomicU64::new(0));
    let executed = Arc::new(AtomicU64::new(0));
    calls
        .bind(
            &receiver,
            &callee_env,
            Arc::new(Leaf(block.clone(), executed.clone(), activities.clone())),
        )
        .unwrap();
    let invoke = || {
        env.prepare_call(
            &context,
            Interface {
                signature: Signature::new(Vec::new(), alloc::vec![ValueType::U64]),
                implementor: Implementor::Agent(receiver.clone()),
            },
            Vec::new(),
        )
    };
    assert!(
        matches!(invoke().unwrap(), Invocation::Outcome(CallOutcome::Returned(v)) if v == [Value::U64(42)])
    );
    let events = registry.require::<Arc<dyn Events>>();
    assert!(!events.has_pending_delivery(&receiver));
    block.store(1, Ordering::Relaxed);
    let Invocation::Outcome(CallOutcome::Pending(one)) = invoke().unwrap() else {
        panic!("would wait")
    };
    block.store(0, Ordering::Relaxed);
    let Invocation::Outcome(CallOutcome::Pending(two)) = invoke().unwrap() else {
        panic!("earlier request")
    };
    let messages = events.drain(&receiver, iface_event::Delivery::Wake, 3);
    assert_eq!(messages.len(), 2);
    for (e, id) in messages.iter().zip([&one, &two]) {
        assert_eq!(&e.content, &Value::Object(id.clone()));
        env.reply(&context.activity, id, &receiver, &[Value::U64(7)])
            .unwrap();
        assert!(
            env.take_reply_result(&context.activity, id)
                .unwrap()
                .is_ok()
        );
        assert!(env.take_reply_result(&context.activity, id).is_none());
    }
    assert!(matches!(
        invoke().unwrap(),
        Invocation::Outcome(CallOutcome::Returned(_))
    ));
    let (hits, declines) = calls.counts();
    assert_eq!(hits, 2);
    assert_eq!(declines[DirectFallback::Queued as usize], 1);
    assert_eq!(declines[DirectFallback::WouldWait as usize], 1);
    block.store(2, Ordering::Relaxed);
    assert!(invoke().is_err());
    assert!(!events.has_pending_delivery(&receiver));
    assert_eq!(executed.load(Ordering::Relaxed), 2);
}
