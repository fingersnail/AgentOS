use super::*;

#[test]
fn prepared_volatile_bytes_publish_once_and_share_the_promoted_revision() {
    use iface_object::VolatileBytes;
    let rows = MemoryType::new("region", HostLock::new);
    let id = ObjectId { kind: "region".into(), random: 5 };
    let head = ObjectVersion {
        id: id.clone(),
        version: rows.create(&id, data(b"old bytes")).unwrap(),
    };
    drop(rows.prepare_byte_install(&head, data(b"uncommitted")).unwrap());
    assert_eq!(rows.current_version(&id), Ok(1));
    let old = rows.read_pages(&head).unwrap();
    let contents = links(&[&id], &[]);
    let install = rows.prepare_byte_install(&head, contents.clone()).unwrap();
    assert_eq!(rows.read(&id, None).unwrap().data.bytes, b"old bytes");
    install();
    let next = ObjectVersion { id: id.clone(), version: 2 };
    let first = rows.read_pages(&next).unwrap();
    let second = rows.read_pages(&next).unwrap();
    assert!(Arc::ptr_eq(first.pages.page(0).unwrap(), second.pages.page(0).unwrap()));
    assert_eq!(first.into_data(), contents);
    assert_eq!(rows.read(&id, None).unwrap().data, contents);
    assert_eq!(old.pages.to_bytes(), b"old bytes");
    assert!(matches!(rows.prepare_byte_install(&head, data(b"stale")), Err(ObjectError::Conflict)));
}

#[test]
fn page_lease_shares_revisions_and_excludes_competing_writers_until_release() {
    use alloc::collections::BTreeMap;
    use iface_object::{BytePin, PAGE_SIZE, RegionPages};

    let changes = Arc::new(Changes::default());
    let objects = setup(1..=3, changes.clone());
    provider(&objects, "region");
    let mut initial = data(&vec![7; PAGE_SIZE * 2 + 3]);
    let child = objects.create("region", data(b"child")).unwrap();
    initial.references = links(&[], &[&child.id]).references;
    let target = objects.create("region", initial.clone()).unwrap();
    let parent = objects.create("region", links(&[&target.id], &[])).unwrap();
    let pin = BytePin {
        target: target.clone(),
        source: target.clone(),
        write: true,
    };
    let committed = objects.region_pages(&target).unwrap();
    let mut lease = objects.clone().borrow_pages(&pin).unwrap();
    assert!(Arc::ptr_eq(committed.pages(), lease.view().pages()));
    changes.0.lock().unwrap().clear();

    assert_eq!(
        objects.update(&target.id, data(b"full")),
        Err(ObjectError::Conflict)
    );
    assert_eq!(
        objects.update_if_version(&target.id, 1, data(b"cas")),
        Err(ObjectError::Conflict)
    );
    assert!(matches!(
        objects.clone().borrow_pages(&pin),
        Err(ObjectError::Conflict)
    ));
    assert_eq!(
        objects.with_bytes(&[pin.clone()], &mut |_| panic!()),
        Err(ObjectError::Conflict)
    );
    assert_eq!(objects.delete(&parent.id), Err(ObjectError::Conflict));
    assert!(objects.read(&parent.id, None).is_ok());

    let empty = BTreeMap::new();
    assert_eq!(lease.commit(&empty), Ok(1));
    let first = RegionPages::page_from_bytes(&vec![11; PAGE_SIZE]).unwrap();
    let second = RegionPages::page_from_bytes(&vec![19; PAGE_SIZE]).unwrap();
    let edits = BTreeMap::from([(0, first.clone()), (1, second)]);
    assert_eq!(objects.read(&target.id, None).unwrap().data, initial);
    assert_eq!(lease.commit(&edits), Ok(2));
    let second_version = objects.region_pages(lease.revision()).unwrap();
    first.0[0].store(77, Ordering::Relaxed);
    assert_eq!(second_version.pages()[0].byte(0), 11);
    assert_eq!(
        objects.region_pages(lease.revision()).unwrap().pages()[0].byte(0),
        11
    );
    assert!(Arc::ptr_eq(
        &committed.pages()[2],
        &second_version.pages()[2]
    ));
    assert_eq!(second_version.to_bytes()[PAGE_SIZE], 19);
    assert_eq!(committed.to_bytes(), initial.bytes);
    assert_eq!(
        objects.read(&target.id, None).unwrap().data.references,
        initial.references
    );

    let tail = RegionPages::page_from_bytes(&[29; 9]).unwrap();
    let invalid = BTreeMap::from([
        (0, RegionPages::page_from_bytes(&[]).unwrap()),
        (3, tail.clone()),
    ]);
    assert_eq!(lease.commit(&invalid), Err(ObjectError::InvalidData));
    assert_eq!(lease.commit(&BTreeMap::from([(2, tail)])), Ok(3));
    assert_eq!(lease.commit(&empty), Ok(3));
    assert_eq!(lease.view().len(), initial.bytes.len());
    assert_eq!(lease.view().pages()[2].byte(3), 0);
    assert!(Arc::ptr_eq(
        &second_version.pages()[0],
        &lease.view().pages()[0]
    ));
    let latest = lease.revision().clone();
    let abandoned = RegionPages::page_from_bytes(b"local").unwrap();
    abandoned.0[0].store(77, Ordering::Relaxed);
    drop(lease);
    let read = objects.read(&target.id, None).unwrap();
    assert_eq!(read.revision, latest);
    assert_eq!(read.data.bytes[0], 11);
    assert_eq!(&read.data.bytes[PAGE_SIZE * 2..], &[29; 3]);
    assert_eq!(objects.read(&target.id, Some(1)).unwrap().data, initial);

    assert_eq!(
        changes
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.kind, c.revision.version))
            .collect::<Vec<_>>(),
        [(ChangeKind::Updated, 2), (ChangeKind::Updated, 3)]
    );
    assert!(matches!(
        objects.clone().borrow_pages(&pin),
        Err(ObjectError::Conflict)
    ));
    let current = BytePin {
        target: latest.clone(),
        source: latest,
        write: false,
    };
    let mut reader = objects.clone().borrow_pages(&current).unwrap();
    assert_eq!(reader.commit(&edits), Err(ObjectError::Unsupported));
    reader.release();
    objects.delete(&parent.id).unwrap();
}

#[test]
fn shared_readers_and_fifo_writers_cannot_overtake_a_registered_holder() {
    use iface_object::BytePin;
    use std::sync::Mutex;

    let objects = setup(1..=4, Arc::new(Changes::default()));
    provider(&objects, "region");
    let target = objects.create("region", data(b"shared")).unwrap();
    let read = BytePin {
        source: target.clone(),
        target: target.clone(),
        write: false,
    };
    let write = BytePin {
        write: true,
        ..read.clone()
    };
    let holders: Vec<_> = (2..=4)
        .map(|random| ObjectId {
            kind: "activity".into(),
            random,
        })
        .collect();
    let order = Arc::new(Mutex::new(Vec::new()));
    let a = objects.clone().borrow_pages(&read).unwrap();
    let b = objects
        .clone()
        .borrow_pages_for(&read, &holders[2])
        .unwrap();
    assert!(Arc::ptr_eq(a.view().pages(), b.view().pages()));
    for (n, pin) in [&write, &read, &write].into_iter().enumerate() {
        let order = order.clone();
        objects
            .wait_for_pages(
                pin,
                &holders[n],
                Arc::new(move || order.lock().unwrap().push(n)),
            )
            .unwrap();
    }
    assert!(matches!(
        objects.clone().borrow_pages(&read),
        Err(ObjectError::Conflict)
    ));
    drop(a);
    assert!(order.lock().unwrap().is_empty());
    drop(b);
    assert_eq!(*order.lock().unwrap(), [0]);
    assert!(matches!(
        objects.clone().borrow_pages_for(&read, &holders[1]),
        Err(ObjectError::Conflict)
    ));
    let writer = objects
        .clone()
        .borrow_pages_for(&write, &holders[0])
        .unwrap();
    assert_eq!(objects.borrow_holder(&target.id), Some(holders[0].clone()));
    drop(writer);
    assert_eq!(*order.lock().unwrap(), [0, 1]);
    objects.cancel_page_wait(&target.id, &holders[1]);
    assert_eq!(*order.lock().unwrap(), [0, 1, 2]);
    objects
        .clone()
        .borrow_pages_for(&write, &holders[2])
        .unwrap()
        .release();
    objects.with_bytes(&[read], &mut |_| {}).unwrap();
}

#[test]
fn lease_admission_and_conflict_waits_do_not_queue_behind_object_operations() {
    use iface_object::BytePin;
    use std::{sync::mpsc, time::Duration};

    let objects = setup(1..=3, Arc::new(Changes::default()));
    provider(&objects, "region");
    let target = objects.create("region", data(b"published")).unwrap();
    let read = BytePin {
        source: target.clone(),
        target: target.clone(),
        write: false,
    };
    let write = BytePin {
        write: true,
        ..read.clone()
    };
    let holder = ObjectId {
        kind: "activity".into(),
        random: 8,
    };
    let first = objects.clone().borrow_pages(&read).unwrap();
    let page = first.view().pages()[0].clone();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let queue_manager = objects.clone();
    let queue_id = target.id.clone();
    let queued_operation = std::thread::spawn(move || {
        queue_manager.ordered_backing([&queue_id], || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
    });
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

    let (read_tx, read_rx) = mpsc::channel();
    let reader = objects.clone();
    let read_pin = read.clone();
    let shared = std::thread::spawn(move || {
        let result = reader.clone().borrow_pages(&read_pin).map(|lease| {
            let same_page = Arc::ptr_eq(&page, &lease.view().pages()[0]);
            drop(lease);
            same_page
        });
        read_tx.send(result).unwrap();
    });
    let shared_result = read_rx.recv_timeout(Duration::from_secs(1));
    if shared_result.is_err() {
        release_tx.send(()).unwrap();
        queued_operation.join().unwrap();
        let _ = read_rx.recv_timeout(Duration::from_secs(1));
        shared.join().unwrap();
        panic!("shared lease waited for the operation turn");
    }
    shared.join().unwrap();
    let same_page = shared_result.unwrap().unwrap();

    let (wake_tx, wake_rx) = mpsc::channel();
    objects
        .wait_for_pages(&write, &holder, Arc::new(move || wake_tx.send(()).unwrap()))
        .unwrap();
    let (conflict_tx, conflict_rx) = mpsc::channel();
    let contender = objects.clone();
    let conflict_pin = write.clone();
    let conflict_holder = holder.clone();
    let conflict = std::thread::spawn(move || {
        let result = contender.borrow_pages_for(&conflict_pin, &conflict_holder);
        conflict_tx
            .send(matches!(result, Err(ObjectError::Conflict)))
            .unwrap();
    });
    let conflict_result = conflict_rx.recv_timeout(Duration::from_secs(1));
    if conflict_result.is_err() {
        release_tx.send(()).unwrap();
        queued_operation.join().unwrap();
        let _ = conflict_rx.recv_timeout(Duration::from_secs(1));
        conflict.join().unwrap();
        panic!("conflicting lease waited for the operation turn");
    }
    conflict.join().unwrap();
    let rejected = conflict_result.unwrap();
    drop(first);
    wake_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    release_tx.send(()).unwrap();
    queued_operation.join().unwrap();
    assert!(same_page);
    assert!(rejected);
}

#[test]
fn active_mutations_defer_waiter_wakes_and_reject_new_leases() {
    use iface_object::BytePin;
    use std::sync::mpsc;

    let objects = setup(1..=2, Arc::new(Changes::default()));
    provider(&objects, "region");
    let target = objects.create("region", data(b"mutating")).unwrap();
    let read = BytePin {
        source: target.clone(),
        target: target.clone(),
        write: false,
    };
    let write = BytePin {
        write: true,
        ..read.clone()
    };
    let holder = ObjectId {
        kind: "activity".into(),
        random: 9,
    };
    assert!(
        objects
            .registry
            .with(|r| r.borrowed.begin_mutation(&target.id))
    );

    let (wake_tx, wake_rx) = mpsc::channel();
    objects
        .wait_for_pages(&write, &holder, Arc::new(move || wake_tx.send(()).unwrap()))
        .unwrap();
    assert!(wake_rx.try_recv().is_err());
    assert!(matches!(
        objects.clone().borrow_pages(&read),
        Err(ObjectError::Conflict)
    ));

    let wake = objects
        .registry
        .with(|r| r.borrowed.end_mutation(&target.id))
        .unwrap();
    wake();
    wake_rx.recv().unwrap();
    objects
        .clone()
        .borrow_pages_for(&write, &holder)
        .unwrap()
        .release();
}

#[test]
fn shared_atomic_stops_keep_live_writes_and_freeze_each_dirty_step_once() {
    use core::sync::atomic::Ordering::SeqCst;
    use iface_object::{AtomicPageAdmission, BytePin};

    let objects = setup(1..=3, Arc::new(Changes::default()));
    provider(&objects, "region");
    let original = objects.create("region", data(&[0; 16])).unwrap();
    let other = objects.create("region", data(&[0; 16])).unwrap();
    let pin = BytePin {
        target: original.clone(),
        source: original.clone(),
        write: true,
    };
    let copy = BytePin {
        target: other.clone(),
        source: other.clone(),
        ..pin.clone()
    };
    let grant = |p: &BytePin| {
        let AtomicPageAdmission::Granted(step) = objects
            .clone()
            .begin_atomic_pages(core::slice::from_ref(p), None)
            .unwrap()
        else {
            panic!("unexpected contention")
        };
        step
    };
    let owner = grant(&pin);
    let peer = grant(&pin);
    let private = grant(&copy);
    owner.with_operands(&mut |w| assert_eq!(w[0].writable().unwrap()[0].fetch_add(1, SeqCst), 0));
    peer.with_operands(&mut |w| assert_eq!(w[0].writable().unwrap()[0].fetch_add(1, SeqCst), 1));
    private.with_operands(&mut |w| assert_eq!(w[0].writable().unwrap()[0].fetch_add(9, SeqCst), 0));

    let mut bytes = [0; 8];
    assert!(
        objects
            .read_active_region(&original.id, 0, &mut bytes)
            .unwrap()
    );
    assert_eq!(u64::from_le_bytes(bytes), 2);
    let read_pin = BytePin {
        write: false,
        ..pin.clone()
    };
    assert!(matches!(
        objects
            .clone()
            .begin_atomic_pages(&[read_pin.clone()], None),
        Err(ObjectError::Unsupported)
    ));
    let AtomicPageAdmission::Granted(mixed) = objects
        .clone()
        .begin_atomic_pages(&[read_pin.clone(), copy.clone()], None)
        .unwrap()
    else {
        panic!("expected a read operand alongside an atomic writer");
    };
    mixed.with_operands(&mut |ops| {
        assert!(ops[0].writable().is_none());
        assert_eq!(ops[0].load(0), Some(2));
        assert!(ops[1].writable().is_some());
    });
    assert_eq!(
        mixed.publish(&[BTreeSet::from([0]), BTreeSet::new()]),
        Err(ObjectError::Unsupported)
    );
    drop(mixed);
    let reader = objects.clone().borrow_pages(&read_pin).unwrap();
    assert_eq!(reader.view().to_bytes()[0], 2);
    assert_eq!(objects.region_pages(&original).unwrap().to_bytes()[0], 0);
    assert!(matches!(
        objects.clone().borrow_pages(&pin),
        Err(ObjectError::Conflict)
    ));

    let first_page = [BTreeSet::from([0])];
    owner.publish(&first_page).unwrap();
    let first = objects.read(&original.id, None).unwrap().revision;
    let frozen = objects.retain_version(&first).unwrap();
    assert_eq!(first.version, original.version + 1);
    // Resume after an internal stop. The earlier increment remains visible.
    peer.with_operands(&mut |w| assert_eq!(w[0].writable().unwrap()[0].swap(3, SeqCst), 2));
    assert_eq!(reader.view().to_bytes()[0], 2);
    assert_eq!(frozen.read().unwrap().data.bytes[0], 2);
    assert_eq!(
        peer.publish(&[BTreeSet::from([5])]),
        Err(ObjectError::InvalidData)
    );
    peer.publish(&first_page).unwrap();
    private.publish(&first_page).unwrap();
    assert_eq!(frozen.read().unwrap().data.bytes[0], 2);
    assert_eq!(objects.read(&other.id, None).unwrap().data.bytes[0], 9);
    drop((owner, peer, reader, private));

    let head = objects.read(&original.id, None).unwrap();
    assert_eq!(head.revision.version, original.version + 2);
    assert_eq!(head.data.bytes[0], 3);
    let current = BytePin {
        target: head.revision.clone(),
        source: head.revision,
        write: true,
    };
    let mapping = objects.clone().borrow_pages(&current).unwrap();
    assert_eq!(mapping.view().to_bytes()[0], 3);
    assert!(matches!(
        objects
            .clone()
            .begin_atomic_pages(&[current], None)
            .unwrap(),
        AtomicPageAdmission::Contended(_)
    ));
}

#[test]
fn retained_read_revokes_for_waiting_writer_and_keeps_the_entered_version() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use iface_object::BytePin;
    let objects = setup(1..=4, Arc::new(Changes::default()));
    provider(&objects, "region");
    let target = objects.create("region", data(b"A")).unwrap();
    let read = BytePin {
        target: target.clone(),
        source: target.clone(),
        write: false,
    };
    let write = BytePin {
        write: true,
        ..read.clone()
    };
    let reader = ObjectId {
        kind: "activity".into(),
        random: 38,
    };
    let writer = ObjectId {
        kind: "activity".into(),
        random: 39,
    };
    let mut saved = None;
    let first = objects
        .clone()
        .borrow_pages_retained(&read, &reader, &mut saved)
        .unwrap();
    let pages = first.view().clone();
    drop(first);
    let active = objects
        .clone()
        .borrow_pages_retained(&read, &reader, &mut saved)
        .unwrap();
    assert!(Arc::ptr_eq(active.view().pages(), pages.pages()));
    let wakes = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        let notified = wakes.clone();
        let objects = &objects;
        let write = &write;
        let writer = &writer;
        scope
            .spawn(move || {
                assert!(matches!(
                    objects.clone().borrow_pages_for(write, writer),
                    Err(ObjectError::Conflict)
                ));
                objects
                    .wait_for_pages(
                        write,
                        writer,
                        Arc::new(move || {
                            notified.fetch_add(1, Ordering::SeqCst);
                        }),
                    )
                    .unwrap();
            })
            .join()
            .unwrap();
    });
    for _ in 0..16 {
        assert!(matches!(
            objects
                .clone()
                .borrow_pages_retained(&read, &reader, &mut saved),
            Err(ObjectError::Conflict)
        ));
    }
    assert_eq!(active.view().to_bytes(), b"A");
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
    drop(active);
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let mut change = objects.clone().borrow_pages_for(&write, &writer).unwrap();
    let mut dirty = alloc::collections::BTreeMap::new();
    let page = iface_object::RegionPages::page_from_bytes(b"B").unwrap();
    dirty.insert(0, page);
    let version = change.commit(&dirty).unwrap();
    drop(change);
    assert!(matches!(
        objects
            .clone()
            .borrow_pages_retained(&read, &reader, &mut saved),
        Err(ObjectError::Conflict)
    ));
    let current = iface_object::ObjectVersion {
        id: target.id,
        version,
    };
    let pin = BytePin {
        target: current.clone(),
        source: current,
        write: false,
    };
    assert_eq!(
        objects
            .clone()
            .borrow_pages_retained(&pin, &reader, &mut saved)
            .unwrap()
            .view()
            .to_bytes(),
        b"B"
    );
}

#[test]
fn dormant_read_credentials_do_not_delay_mutation_and_cancel_only_their_holder() {
    use iface_object::BytePin;
    let objects = setup(1..=4, Arc::new(Changes::default()));
    provider(&objects, "region");
    let target = objects.create("region", data(b"A")).unwrap();
    let read = BytePin {
        target: target.clone(),
        source: target.clone(),
        write: false,
    };
    let write = BytePin {
        write: true,
        ..read.clone()
    };
    let holder = |n| ObjectId {
        kind: "activity".into(),
        random: n,
    };
    let (one, two) = (holder(50), holder(51));
    let mut a = None;
    let mut b = None;
    drop(
        objects
            .clone()
            .borrow_pages_retained(&read, &one, &mut a)
            .unwrap(),
    );
    drop(
        objects
            .clone()
            .borrow_pages_retained(&read, &two, &mut b)
            .unwrap(),
    );
    objects.cancel_page_wait(&target.id, &one);
    assert!(crate::pages::retained::reuse(&objects, &read, &one, &mut a).is_none());
    assert!(crate::pages::retained::reuse(&objects, &read, &two, &mut b).is_some());
    // A frame explicitly revokes its read even while it still owns the handle.
    b.as_ref().unwrap().revoke();
    assert!(crate::pages::retained::reuse(&objects, &read, &two, &mut b).is_none());
    drop(
        objects
            .clone()
            .borrow_pages_retained(&read, &one, &mut a)
            .unwrap(),
    );
    let writer = objects.clone().borrow_pages_for(&write, &two).unwrap();
    assert!(matches!(
        objects.clone().borrow_pages_retained(&read, &one, &mut a),
        Err(ObjectError::Conflict)
    ));
    drop(writer);
    drop(
        objects
            .clone()
            .borrow_pages_retained(&read, &one, &mut a)
            .unwrap(),
    );
    assert!(crate::pages::retained::reuse(&objects, &read, &two, &mut a).is_none());
    drop(
        objects
            .clone()
            .borrow_pages_retained(&read, &one, &mut a)
            .unwrap(),
    );
    objects.update(&target.id, data(b"C")).unwrap();
    assert!(matches!(
        objects.clone().borrow_pages_retained(&read, &one, &mut a),
        Err(ObjectError::Conflict)
    ));
    assert!(
        !objects
            .registry
            .with(|r| r.borrowed.contains_key(&target.id))
    );
}

#[test]
fn retained_reads_also_exclude_atomic_steps_and_mismatched_bindings() {
    use iface_object::{AtomicPageAdmission, BytePin};
    let objects = setup(1..=5, Arc::new(Changes::default()));
    provider(&objects, "region");
    let first = objects.create("region", data(b"A")).unwrap();
    let second = objects.create("region", data(b"B")).unwrap();
    let pin = |r: &iface_object::ObjectVersion| BytePin {
        target: r.clone(),
        source: r.clone(),
        write: false,
    };
    let a = pin(&first);
    let b = pin(&second);
    let holder = ObjectId {
        kind: "activity".into(),
        random: 70,
    };
    let writer = ObjectId {
        kind: "activity".into(),
        random: 71,
    };
    let mut cache = None;
    drop(
        objects
            .clone()
            .borrow_pages_retained(&a, &holder, &mut cache)
            .unwrap(),
    );
    let b_lease = objects
        .clone()
        .borrow_pages_retained(&b, &holder, &mut cache)
        .unwrap();
    assert_eq!(b_lease.view().to_bytes(), b"B");
    drop(b_lease);
    let held = objects
        .clone()
        .borrow_pages_retained(&b, &holder, &mut cache)
        .unwrap();
    let pins = [BytePin {
        write: true,
        ..b.clone()
    }];
    assert!(matches!(
        objects
            .clone()
            .begin_atomic_pages(&pins, Some(&writer))
            .unwrap(),
        AtomicPageAdmission::Contended(_)
    ));
    drop(held);
    assert!(matches!(
        objects
            .clone()
            .begin_atomic_pages(&pins, Some(&writer))
            .unwrap(),
        AtomicPageAdmission::Granted(_)
    ));
    assert!(crate::pages::retained::reuse(&objects, &b, &holder, &mut cache).is_none());
}

#[test]
#[ignore = "isolated timing of repeated holder entry"]
fn measure_scoped_and_retained_region_reads() {
    use iface_object::BytePin;
    let objects = setup(1..=3, Arc::new(Changes::default()));
    provider(&objects, "region");
    let target = objects.create("region", data(b"existing region")).unwrap();
    let pin = BytePin {
        target: target.clone(),
        source: target,
        write: false,
    };
    let holder = ObjectId {
        kind: "activity".into(),
        random: 37,
    };
    let mut cache = None;
    drop(
        objects
            .clone()
            .borrow_pages_retained(&pin, &holder, &mut cache)
            .unwrap(),
    );
    for (pair, order) in [[false, true], [true, false], [true, false], [false, true]]
        .into_iter()
        .enumerate()
    {
        for retained in order {
            let mut samples = Vec::with_capacity(10_000);
            for _ in 0..10_000 {
                let start = std::time::Instant::now();
                let lease = if retained {
                    objects
                        .clone()
                        .borrow_pages_retained(&pin, &holder, &mut cache)
                } else {
                    objects.clone().borrow_pages_for(&pin, &holder)
                }
                .unwrap();
                core::hint::black_box(lease.view());
                drop(lease);
                samples.push(start.elapsed().as_nanos());
            }
            samples.sort_unstable();
            std::println!(
                "region-read pair={} retained={} n={} p50_ns={} p99_ns={}",
                pair + 1,
                retained,
                samples.len(),
                samples[4_999],
                samples[9_899]
            );
        }
    }
}

#[test]
fn staged_extent_is_private_cancellable_and_publishes_with_the_group() {
    use alloc::collections::BTreeMap;
    use iface_object::{BytePin, LeaseWrite, PAGE_SIZE, RegionPages};

    let objects = setup(1..=2, Arc::new(Changes::default()));
    provider(&objects, "region");
    let first = objects.create("region", data(b"abc")).unwrap();
    let second = objects.create("region", data(b"b")).unwrap();
    let pin = |v: &ObjectVersion, write| BytePin {
        target: v.clone(),
        source: v.clone(),
        write,
    };
    let mut saved = None;
    let reader = ObjectId {
        kind: "activity".into(),
        random: 20,
    };
    let frozen = objects
        .clone()
        .borrow_pages_retained(&pin(&first, false), &reader, &mut saved)
        .unwrap();
    let old = frozen.view().clone();
    drop(frozen);
    assert!(saved.is_some());
    let zero_edits = BTreeMap::new();
    {
        let mut abandoned = objects.clone().borrow_pages(&pin(&first, true)).unwrap();
        abandoned.grow(PAGE_SIZE + 3).unwrap();
        assert_eq!(abandoned.view().len(), PAGE_SIZE + 3);
        assert_eq!(objects.read(&first.id, None).unwrap().data.bytes, b"abc");
    }
    assert_eq!(objects.read(&first.id, None).unwrap().revision, first);
    let mut one = objects.clone().borrow_pages(&pin(&first, true)).unwrap();
    let mut two = objects.clone().borrow_pages(&pin(&second, true)).unwrap();
    assert_eq!(one.grow(1), Err(ObjectError::InvalidData));
    one.grow(PAGE_SIZE + 5).unwrap();
    let invalid = BTreeMap::from([(1, RegionPages::page_from_bytes(b"x").unwrap())]);
    assert_eq!(
        objects.commit_page_leases(&mut [
            LeaseWrite {
                lease: &mut *one,
                pages: &zero_edits
            },
            LeaseWrite {
                lease: &mut *two,
                pages: &invalid
            },
        ]),
        Err(ObjectError::InvalidData)
    );
    assert_eq!(objects.read(&first.id, None).unwrap().revision, first);
    assert_eq!(objects.read(&second.id, None).unwrap().revision, second);
    let edits = BTreeMap::from([(0, RegionPages::page_from_bytes(b"B").unwrap())]);
    objects
        .commit_page_leases(&mut [
            LeaseWrite {
                lease: &mut *one,
                pages: &zero_edits,
            },
            LeaseWrite {
                lease: &mut *two,
                pages: &edits,
            },
        ])
        .unwrap();
    let current = objects.read(&first.id, None).unwrap().data.bytes;
    assert_eq!(&current[..3], b"abc");
    assert_eq!(current.len(), PAGE_SIZE + 5);
    assert!(current[3..].iter().all(|byte| *byte == 0));
    assert_eq!(objects.read(&second.id, None).unwrap().data.bytes, b"B");
    assert_eq!(old.to_bytes(), b"abc");
    assert_eq!(one.commit(&zero_edits).unwrap(), 2);
}
