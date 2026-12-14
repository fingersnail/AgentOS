//! Private process ownership across cancellation and failed child publication.
use super::*;
mod host;
use host::Fixture;

#[test]
fn reserved_processes_are_reclaimed_on_every_failed_publication() {
    let f = Fixture::new();
    let svc = f.linux.as_ref();
    let activities = &svc.activities;
    let version = f.program.clone();
    let counts = || {
        (
            svc.tasks.with(|all| all.len()),
            svc.processes.with(|all| all.len()),
        )
    };
    for mode in ["drop", "cancel", "complete", "foreign"] {
        let before = counts();
        let source = f.start(&f.context, &f.env, &version);
        let mut start = activities.get_shared(&source).unwrap().start.clone();
        let process = svc.take(&source).unwrap();
        activities.cancel(&source).unwrap();
        assert_eq!(counts(), before);
        let regions = process.image.regions.clone();
        regions.with(|r| assert_eq!(r.owner.take(), Some(source)));
        let group = process.threads.clone();
        let tid = process.pid;

        let mut control = activities
            .get_shared(&f.context.activity)
            .unwrap()
            .start
            .clone();
        control.parent = Some(f.context.activity.clone());
        let parent = activities.create(control).unwrap();
        assert_eq!(activities.next((svc.cpu)()).unwrap().id, parent);
        start.parent = Some(parent.clone());
        let mut token = activities.reserve_creation(start.clone()).unwrap();
        let id = token.id().clone();
        if mode == "foreign" {
            token = ActivityReservation::new(id.clone(), start, &Arc::new(()));
        }
        let child = svc.prepare_child(token, process);
        assert!(activities.get(&id).is_err());
        assert_eq!(counts(), (before.0 + 1, before.1 + 1));
        assert_eq!(svc.tasks.with(|all| all.group(group.id).count()), 1);
        assert!(regions.with(|r| r.owner.as_ref() == Some(&id)));
        match mode {
            "drop" => drop(child),
            "cancel" | "complete" => {
                if mode == "cancel" {
                    activities.cancel(&parent).unwrap();
                } else {
                    activities
                        .finish(&parent, EndState::Completed(None))
                        .unwrap();
                }
                let usage = activities.activity_usage().unwrap();
                assert!(child.publish(None).is_err());
                assert_eq!(activities.activity_usage().unwrap(), usage);
            }
            _ => assert!(child.publish(None).is_err()),
        }
        assert_eq!(counts(), before);
        assert!(svc.tasks.with(|all| all.get(&tid).is_none()
            && all.by_activity(&id).is_none()
            && all.group(group.id).count() == 0));
        assert!(regions.with(|r| r.owner.is_none()));
        assert!(activities.get(&id).is_err());
        assert_eq!(Arc::strong_count(&group), 1);
        if matches!(mode, "drop" | "foreign") {
            activities.cancel(&parent).unwrap();
        }
    }
}

#[test]
fn cancelled_carrier_does_not_reenter_userspace_or_republish_its_process() {
    let f = Fixture::new();
    let id = f.start(&f.context, &f.env, &f.program);
    let linux = &f.linux;
    assert_eq!(linux.activities.next(0).unwrap().id, id);
    let process = linux.take(&id).unwrap();
    let space = Arc::downgrade(&process.image.space);
    linux.activities.cancel(&id).unwrap();
    // The host execution panics on entry. The carrier still owns the image
    // even though the cancellation finalizer already removed its task.
    linux.advance(&id, process, None).unwrap();
    assert!(space.upgrade().is_none());
    assert!(linux.processes.with(|all| all.is_empty()));
    assert!(linux.tasks.with(|all| all.is_empty()));
}

#[test]
fn cancellation_disarms_a_deadline_in_either_registration_order() {
    for registered in [true, false] {
        let f = Fixture::new();
        let id = f.start(&f.context, &f.env, &f.program);
        let process = f.linux.take(&id).unwrap();
        let wake = &process.wake;
        if registered {
            assert!(wake.arm(Some(1_000_000)).unwrap());
        }
        f.linux.activities.cancel(&id).unwrap();
        if !registered {
            assert!(!wake.arm(Some(1_000_000)).unwrap());
        }
        assert!(!wake.armed.load(Ordering::SeqCst));
    }
}

#[test]
fn cancelling_a_tree_releases_its_address_spaces_and_file_mappings() {
    let f = Fixture::new();
    let parent = f.start(&f.context, &f.env, &f.program);
    let child = f.start(&CallContext { activity: parent.clone(), ..f.context.clone() }, &f.env, &f.program);
    let owners = f.linux.processes.with(|all| [&parent, &child].map(|id| {
        let image = &all[id].image;
        (Arc::downgrade(&image.space), Arc::downgrade(&image.regions))
    }));
    assert!(!owners[0].0.ptr_eq(&owners[1].0));
    f.linux.activities.cancel(&parent).unwrap();
    assert!(f.linux.processes.with(|p| p.is_empty()));
    assert!(f.linux.tasks.with(|tasks| tasks.is_empty()));
    for (space, mappings) in owners {
        assert!(space.upgrade().is_none() && mappings.upgrade().is_none());
    }
}

#[test]
fn shared_futex_keys_use_the_backing_file_and_logical_offset() {
    let host = Fixture::new();
    let backing_file = host.linux.objects.create(REGION, ObjectData { bytes: vec![0; 128], references: vec![] }).unwrap().id;
    let mut regions = mapping::Regions::empty(host.linux.mapper.clone());
    let start = 0x10000;
    assert!(matches!(regions.shared_word(start), Ok(None)));
    let backing = iface_environment::Region { object: backing_file.clone(), offset: 16, length: 64 };
    regions.insert(start, start, backing, mapping::Mode::SharedWrite).unwrap();
    assert!(matches!(regions.shared_word(start + 4), Ok(Some(threads::Key::Region(id, 20))) if id == backing_file));

    let unmapped_volume = iface_environment::Region {
        object: ObjectId { kind: iface_environment::TOOL_VOLUME_FILE_KIND.into(), random: 1 },
        offset: 0,
        length: 64,
    };
    let other = start + 0x2000;
    regions.insert(other, other, unmapped_volume, mapping::Mode::SharedWrite).unwrap();
    assert!(matches!(regions.shared_word(other), Err(14)), "unresolved shared futex acquired a private key");
}

#[test]
fn signal_zero_only_sees_processes_in_the_callers_environment() {
    let f = Fixture::new();
    let private = f.linux.env.create().unwrap();
    let a = f.start(&f.context, &f.env, &f.program);
    let b = f.start(&f.context, &private, &f.program);
    f.linux.processes.with(|all| {
        let (a, b) = (&all[&a], &all[&b]);
        assert_eq!(f.linux.send_signal(a, 62, a.pid, 0, 0), Ok(()));
        assert_eq!(f.linux.send_signal(a, 62, b.pid, 0, 0), Err(3));
        assert_eq!(f.linux.send_signal(b, 234, a.pid, a.pid, 0), Err(3));
    });
}

#[test]
fn resident_working_set_is_owned_by_the_retiring_process() {
    let f = Fixture::new();
    let id = f.start(&f.context, &f.env, &f.program);
    let p = f.linux.take(&id).unwrap();
    let heap = elf::page_end(p.image.heap).unwrap();
    let len = 16 << 20;
    let weak = Arc::downgrade(&p.image.memory);
    p.image.memory.with(|mm| {
        mm.prepare(&*p.image.space, p.image.thread.registers().rip, 1, iface_domain::Access::Execute).unwrap();
        let before = mm.resident_count();
        mm.reserve(heap..heap + len as u64, Some(iface_domain::Protection::ReadWrite), false).unwrap();
        mm.prepare(&*p.image.space, heap, len, iface_domain::Access::Write).unwrap();
        assert_eq!(mm.resident_count() - before, len / iface_domain::PAGE_SIZE);
    });
    f.linux.put(&id, p);
    f.linux.activities.cancel(&id).unwrap();
    assert!(weak.upgrade().is_none());
}

#[test]
fn unpublished_stdout_survives_retry_and_commits_once_across_writers() {
    let f = Fixture::new();
    let objects = &*f.linux.objects;
    let revision = objects.create(REGION, ObjectData { bytes: vec![], references: vec![] }).unwrap();
    let output = output::Output::new(revision, 1, f.linux.clock.clone());
    let sibling = output.child(2);
    output.append(b"retry").unwrap();
    assert!(objects.read(&output.id, None).unwrap().data.bytes.is_empty());
    output.append(b"!").unwrap();
    sibling.append(b" kept").unwrap();
    let failed = output.sync_with(objects, || Err(ObjectError::Storage));
    assert_eq!(failed.map_err(mapping::read_errno), Err(5));
    let first = objects.read(&output.id, None).unwrap();
    assert_eq!(first.data.bytes, b"retry!");
    output.sync(objects).unwrap();
    assert_eq!(objects.read(&output.id, None).unwrap().revision, first.revision);
    sibling.sync(objects).unwrap();
    assert_eq!(objects.read(&output.id, None).unwrap().data.bytes, b"retry! kept");
}

#[test]
fn separate_processes_share_the_sealed_entry_page() {
    let f = Fixture::new();
    let mut pages = Vec::new();
    let ids = [f.start(&f.context, &f.env, &f.program), f.start(&f.context, &f.env, &f.program)];
    for id in &ids {
        let p = f.linux.take(id).unwrap();
        let pc = p.image.thread.registers().rip;
        let mut text = Vec::new();
        p.image.memory.with(|mm| {
            mm.prepare(&*p.image.space, pc, 1, iface_domain::Access::Execute).unwrap();
            mm.launch_text(|frame| text.push(frame));
        });
        assert!(!text.is_empty());
        pages.push(text);
        f.linux.put(id, p);
    }
    assert_eq!(pages[0], pages[1]);
    for id in ids { f.linux.activities.cancel(&id).unwrap(); }
}

#[test]
fn cancellation_removes_parked_futex_tickets_and_pending_writer_data() {
    let f = Fixture::new();
    let parent = f.start(&f.context, &f.env, &f.program);
    let caller = CallContext { activity: parent.clone(), ..f.context.clone() };
    let mut ids = vec![parent.clone()];
    ids.extend((0..3).map(|_| f.start(&caller, &f.env, &f.program)));
    let mut tables = Vec::new();
    let mut stdout = None;
    for id in &ids {
        let mut p = f.linux.take(id).unwrap();
        let word = (p.image.thread.registers().rsp - 16) & !3;
        p.store(word, &[0; 4]).unwrap();
        assert!(matches!(p.futex_call(&f.linux, [word, 128, 0, 0, 0, 0]), Ok(Action::Park)));
        assert!(p.futex.is_some() && !p.private_futexes.is_empty());
        tables.push(p.private_futexes.clone());
        if id == &parent {
            p.stdout.append(b"ready\n").unwrap();
            assert_eq!(p.stdout.visible().read().unwrap(), b"ready\n");
            stdout = Some(p.stdout.id.clone());
        }
        f.linux.put(id, p);
    }
    f.linux.activities.cancel(&parent).unwrap();
    assert!(f.linux.tasks.with(|tasks| tasks.is_empty()));
    assert!(f.linux.processes.with(|all| all.is_empty()));
    assert!(tables.iter().all(|table| table.is_empty()) && f.linux.futexes.is_empty());
    assert!(f.linux.objects.read(&stdout.unwrap(), None).unwrap().data.bytes.is_empty());
}
