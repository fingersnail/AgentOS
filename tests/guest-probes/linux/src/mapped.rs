use super::*;
use iface_environment::{ForkMode, Slot};
use iface_object::ObjectRecord;
use alloc::boxed::Box;
use agent_base::sync::ThreadLock;
use iface_platform::Locked;

const ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mapped"));

struct Fixture<'a> {
    scene: Scene<'a>,
    program: ObjectVersion,
    region: ObjectVersion,
    first: Slot,
    second: Slot,
}
impl Fixture<'_> {
    fn start(&self, env: &ObjectId, mode: &str, first: Slot, second: Slot) -> ObjectId {
        self.launch_args(
            env,
            vec![
                "mapped".into(),
                mode.into(),
                first.to_string(),
                second.to_string(),
            ],
        )
    }
    fn launch_args(&self, env: &ObjectId, argv: Vec<String>) -> ObjectId {
        let args: Vec<_> = argv.iter().map(String::as_str).collect();
        self.scene.start(env, &self.program, &args)
    }
    fn launch(&self, mode: &str) -> ObjectId {
        self.start(&self.scene.environment, mode, self.first, self.second)
    }
    fn until(&self, id: &ObjectId, test: impl Fn(&State) -> bool) {
        let svc = &self.scene.svc;
        for _ in 0..4096 {
            let state = svc.activities.get(id).unwrap().state;
            if test(&state) {
                return;
            }
            if matches!(state, State::Ended(_)) {
                panic!("unexpected Linux result {:?} {:?}", state, self.scene.result(id));
            }
            let next = svc.activities.next((svc.cpu)()).expect("runnable activity");
            svc.activities.execute(&next).unwrap();
        }
        panic!(
            "Linux activity stalled {:?}",
            svc.activities.get(id).unwrap().state
        );
    }
    fn wait_path(&self, id: &ObjectId) {
        self.until(id, |s| {
            matches!(s, State::Waiting(WaitCondition::Binding { .. }))
        });
    }
    fn finish(&self, id: &ObjectId, expected: i32) {
        self.until(id, |s| matches!(s, State::Ended(_)));
        assert_eq!(self.scene.result(id).0, i64::from(expected));
    }
    fn fill(&self, id: &ObjectId) {
        let svc = &self.scene.svc;
        let State::Waiting(WaitCondition::Binding { environment, name }) =
            svc.activities.get(id).unwrap().state
        else {
            panic!("expected missing path")
        };
        let slot = svc.env.find(&environment, &name).unwrap();
        svc.env
            .bind(
                &environment,
                slot,
                Target::Region(Region {
                    object: self.region.id.clone(),
                    offset: 0,
                    length: 1,
                }),
            )
            .unwrap();
    }
    fn latest(&self) -> ObjectRecord {
        self.scene.svc.objects.read(&self.region.id, None).unwrap()
    }
    fn restore(&self, saved: &ObjectVersion) -> ObjectId {
        let values = self.scene.call(
            "env.restore",
            vec![Value::Object(self.scene.environment.clone()), Value::U64(saved.version)],
        );
        let [Value::Object(copy)] = values.as_slice() else { panic!("restored environment") };
        copy.clone()
    }
    fn command_status(&self, id: &ObjectId) -> Arc<iface_harness::CommandStatus> {
        self.scene.svc.activities.attachment(id).unwrap().downcast().unwrap()
    }
    fn output(&self, activity: &ObjectId) -> ObjectId {
        let values = self
            .scene
            .call("linux.output", vec![Value::Object(activity.clone())]);
        let [Value::Object(id)] = values.as_slice() else {
            panic!("output region")
        };
        id.clone()
    }
}

fn fixture<'a>(r: &'a Registry, name: &'static str) -> (Fixture<'a>, ObjectId) {
    let scene = Scene::stepped(r, name);
    let svc = &scene.svc;
    let region = svc
        .objects
        .create(
            REGION,
            ObjectData {
                bytes: vec![0x5a; 8192],
                references: vec![],
            },
        )
        .unwrap();
    let first = svc
        .env
        .declare(
            &scene.environment,
            "window",
            TargetKind::Region,
            Some("/mapped"),
        )
        .unwrap();
    svc.env
        .bind(
            &scene.environment,
            first,
            Target::Region(Region {
                object: region.id.clone(),
                offset: 17,
                length: 4200,
            }),
        )
        .unwrap();
    let second_id = scene.file("second", "/second", &[0x55; 64]);
    let second = svc.env.find(&scene.environment, "second").unwrap();
    let f = Fixture {
        program: scene.import(ELF),
        region,
        scene,
        first,
        second,
    };

    (f, second_id)
}

pub(crate) fn mapped(r: &Registry) {
    let (f, second_id) = fixture(r, "linux-mapped");
    let published = check_sync(&f);
    check_rollback(&f, &published);
    check_readers_and_writers(&f);
    check_cycle_and_windows(&f, &second_id);
    check_shared_snapshots(&f, r);
    check_window_growth(&f);
    check_promoted_snapshots(&f, r);
    f.scene.done();
}

fn check_promoted_snapshots(f: &Fixture<'_>, registry: &Registry) {
    use iface_environment::{FileEntry, LocalLink};

    let env = &f.scene.environment;
    let service = &f.scene.svc.env;
    service.mkdir(env, "/ordinary", 0o755).unwrap();
    service.set_local_directory(env, "/ordinary", Some(Default::default())).unwrap();
    f.scene.file("ordinary-live", "/ordinary/live", &[0x55; 8192]);
    assert_eq!(service.link_local_file(env, "/ordinary/live", "/ordinary/alias"), Ok(LocalLink::Linked));
    let slot = service.find(env, "ordinary-live").unwrap();
    let FileEntry::File(alias) = service.lookup_file(env, "/ordinary/alias").unwrap() else {
        panic!("missing ordinary file alias")
    };
    let is_shared = || {
        let Target::Region(region) = service.resolve(env, slot).unwrap().target else {
            panic!("missing ordinary file")
        };
        let (handle, shared) = service.open_local_file_with_sharing(env, slot, &region).unwrap().unwrap();
        service.close_local_file(env, handle.id);
        shared
    };
    let read = |environment: &ObjectId| {
        let mut data = vec![0; 8192];
        service.read_region(environment, slot, 0, &mut data).unwrap();
        data
    };

    let writer = f.launch("promoted-writer");
    f.wait_path(&writer);
    assert!(!is_shared());
    f.finish(&f.launch("promoted-peer"), 0);
    assert!(is_shared());
    f.fill(&writer);
    f.wait_path(&writer);

    let saved = service.save(env).unwrap();
    let copies = [
        service.fork(env, ForkMode::Shared).unwrap(),
        service.fork(env, ForkMode::TrialCopyOnWrite).unwrap(),
        f.restore(&saved),
        f.restore(&saved),
    ];
    let mut expected = vec![0x55; 8192];
    expected[..2].copy_from_slice(b"xy");
    expected[4096] = b'p';
    for (copy, marker) in copies.iter().zip(b"1234") {
        assert_eq!(service.resolve(copy, slot).unwrap().target, service.resolve(copy, alias.slot).unwrap().target);
        assert!(read(copy) == expected);
        service.write_region(copy, alias.slot, 0, &[*marker]).unwrap();
    }
    f.fill(&writer);
    f.wait_path(&writer);
    for (copy, marker) in copies.iter().zip(b"1234") {
        expected[0] = *marker;
        assert!(read(copy) == expected);
        service.destroy(copy).unwrap();
    }
    expected[..3].copy_from_slice(b"xy!");
    assert!(read(env) == expected);
    service.release_save(&saved).unwrap();
    f.scene.line("promoted ordinary file and hard link isolated in shared fork, trial and two restores");
    if check_concurrent_snapshots(f, registry, &writer, slot) {
        f.scene.line("six promoted ordinary file snapshots restored complete two-page writes");
    }
    f.scene.svc.activities.cancel(&writer).unwrap();
}

fn check_shared_snapshots(f: &Fixture<'_>, registry: &Registry) {
    let svc = &f.scene.svc;
    let env = &f.scene.environment;
    for dir in ["/dev", "/dev/shm"] {
        if svc.env.lookup_file(env, dir).unwrap() == iface_environment::FileEntry::Absent {
            svc.env.mkdir(env, dir, 0o755).unwrap();
        }
    }
    svc.env.set_local_directory(env, "/dev/shm", Some(Default::default())).unwrap();
    let object = svc.objects.create(REGION, ObjectData {
        bytes: vec![0x55; 17 + 8192 + 23], references: Vec::new(),
    }).unwrap().id;
    f.scene.bind_region("live-pages", "/dev/shm/live", Region {
        object: object.clone(), offset: 17, length: 8192,
    });
    let slot = svc.env.find(env, "live-pages").unwrap();
    let bytes = |id: &ObjectId| {
        let mut out = vec![0; 8192];
        svc.env.read_region(id, slot, 0, &mut out).unwrap();
        out
    };
    let writer = f.launch("snapshot-writer");
    f.wait_path(&writer);
    let saved = svc.env.save(env).unwrap();
    let a = f.restore(&saved);
    let b = f.restore(&saved);
    let mut expected = vec![b'm'; 8192];
    expected[0] = b'x';
    expected[4096] = b'y';
    assert!(bytes(&a) == expected && bytes(&b) == expected);
    svc.env.write_region(&a, slot, 0, b"A").unwrap();
    svc.env.write_region(&b, slot, 4096, b"B").unwrap();
    assert_eq!((bytes(&a)[4096], bytes(&b)[0]), (b'y', b'x'));
    assert!(bytes(env) == expected);
    let source = svc.objects.read(&object, None).unwrap();
    assert_eq!(&source.data.bytes[..17], &[0x55; 17]);
    assert_eq!(&source.data.bytes[17 + 8192..], &[0x55; 23]);
    svc.env.release_save(&saved).unwrap();
    svc.env.destroy(&a).unwrap();
    svc.env.destroy(&b).unwrap();
    f.scene.line("live fd and MAP_SHARED pages restored twice with isolated writes");

    if check_concurrent_snapshots(f, registry, &writer, slot) {
        f.scene.line("six snapshots during two-page guest writes each restored one complete write");
    }
    svc.activities.cancel(&writer).unwrap();
}

fn check_concurrent_snapshots(f: &Fixture<'_>, registry: &Registry, writer: &ObjectId, slot: Slot) -> bool {
    #[cfg(target_os = "none")]
    if agent_base::smp::count() > 1 {
        let svc = &f.scene.svc;
        while !svc.measure.drain((svc.cpu)(), 2048).records.is_empty() {}
        f.fill(writer);
        f.scene.until_syscall(writer, "linux.syscall.sched_yield.count", 4096);
        let revisions = Arc::new(ThreadLock::new(Vec::new()));
        let result = revisions.clone();
        let service = svc.env.clone();
        let source = f.scene.environment.clone();
        let other_cpu = if (svc.cpu)() == 0 { 1 } else { 0 };
        registry.require::<Arc<dyn iface_platform::Carriers>>().dispatch(other_cpu, Box::new(move || {
            let captured: Vec<_> = (0..6).map(|_| service.save(&source).unwrap()).collect();
            result.with(|out| *out = captured);
        })).unwrap();
        f.until(writer, |_| revisions.with(|v| !v.is_empty()));
        for saved in revisions.with(core::mem::take) {
            let copy = f.restore(&saved);
            let mut data = vec![0; 8192];
            svc.env.read_region(&copy, slot, 0, &mut data).unwrap();
            assert!(matches!(data[0], b'A' | b'B') && data.iter().all(|b| *b == data[0]));
            svc.env.release_save(&saved).unwrap();
            svc.env.destroy(&copy).unwrap();
        }
        return true;
    }
    false
}

fn check_window_growth(f: &Fixture<'_>) {
    let svc = &f.scene.svc;
    let env = &f.scene.environment;
    let prefix = 4096 + 17;
    let source = svc.objects.create(REGION, ObjectData {
        bytes: vec![b'z'; prefix + 8192 + 23],
        references: Vec::new(),
    }).unwrap().id;
    let window = Region { object: source.clone(), offset: prefix as u64, length: 8192 };
    f.scene.bind_region("grow-window", "/dev/shm/grow", window.clone());
    svc.env.link_local_file(env, "/dev/shm/grow", "/dev/shm/grow-link").unwrap();
    let peer = svc.env.create().unwrap();
    let peer_slot = svc.env.declare(&peer, "original", TargetKind::Region, None).unwrap();
    svc.env.bind(&peer, peer_slot, Target::Region(window.clone())).unwrap();
    f.finish(&f.launch("grow-window"), 0);
    let file = |path| {
        let iface_environment::FileEntry::File(b) = svc.env.lookup_file(env, path).unwrap() else { panic!("file") };
        let Target::Region(r) = b.target else { panic!("region") };
        r
    };
    let grown = file("/dev/shm/grow");
    assert_eq!(grown, file("/dev/shm/grow-link"));
    assert!(grown.object != source && grown.offset == 0 && grown.length >= 8230);
    let data = svc.objects.read(&grown.object, None).unwrap().data.bytes;
    assert_eq!((data[0], data[100], data[4096], data[8229]), (b'a', b'c', b'b', b'g'));
    assert!(data[8192..8229].iter().all(|&byte| byte == 0));
    assert_eq!(svc.env.resolve(&peer, peer_slot).unwrap().target, Target::Region(window));
    assert!(svc.objects.read(&source, None).unwrap().data.bytes.iter().all(|&byte| byte == b'z'));
    svc.env.destroy(&peer).unwrap();
    f.scene.line("bounded file growth preserved shared mappings, hard links and the original window");
}

fn check_sync(f: &Fixture<'_>) -> ObjectVersion {
    let shared = f.launch("sync");
    f.wait_path(&shared);
    let at_wait = f.latest();
    assert_eq!(at_wait.revision.version, f.region.version + 1);
    assert_eq!(&at_wait.data.bytes[17..20], b"ACD");
    assert_eq!(at_wait.data.bytes[17 + 4160], b'B');
    assert_eq!(at_wait.data.bytes[16], 0x5a);
    assert_eq!(at_wait.data.bytes[17 + 4200], 0x5a);
    f.fill(&shared);
    f.finish(&shared, 0);
    let published = f.latest();
    assert_eq!(published.revision.version, f.region.version + 5);
    assert_eq!(&published.data.bytes[22..26], b"MFUE");
    f.scene
        .line("wait, msync, fsync, munmap, exit and bounded file aliases ok");
    published.revision
}

fn check_rollback(f: &Fixture<'_>, published: &ObjectVersion) {
    let svc = &f.scene.svc;
    let cancelled = f.launch("cancel");
    f.scene.until_syscall(&cancelled, "linux.syscall.sched_yield.count", 4096);
    assert_eq!(&f.latest().revision, published);
    svc.activities.cancel(&cancelled).unwrap();
    assert_eq!(&f.latest().revision, published);
    assert!(svc.objects.borrow_holder(&f.region.id).is_none());
    f.scene
        .line("preemption and cancellation preserve committed bytes");

    let trial = svc
        .env
        .fork(&f.scene.environment, ForkMode::TrialCopyOnWrite)
        .unwrap();
    let Target::Region(private) = svc.env.resolve(&trial, f.first).unwrap().target else {
        panic!("trial region")
    };
    let descriptor = svc.objects.read(&private.object, None).unwrap();
    assert!(!descriptor.data.references.is_empty());
    let child = f.start(&trial, "trial", f.first, f.second);
    f.finish(&child, 0);
    let materialized = svc.objects.read(&private.object, None).unwrap();
    assert!(materialized.data.references.is_empty());
    assert_eq!(
        materialized.revision.version,
        descriptor.revision.version + 1
    );
    assert_eq!(materialized.data.bytes[18], b'T');
    assert_eq!(&f.latest().revision, published);
    f.scene
        .line("trial first write materializes only the private object");
}

fn check_readers_and_writers(f: &Fixture<'_>) {
    let svc = &f.scene.svc;
    let reader = f.launch("read");
    f.wait_path(&reader);
    svc.env
        .write_region(&f.scene.environment, f.first, 9, b"N")
        .unwrap();
    f.fill(&reader);
    f.finish(&reader, 0);
    assert_eq!(f.latest().data.bytes[26], b'N');
    f.scene
        .line("read-only snapshot refresh and private COW ok");

    let holder = f.launch("holder");
    f.wait_path(&holder);
    let writer = f.launch("file");
    f.finish(&writer, 0);
    let waiter = f.launch("waiter");
    let lease_wait = State::Waiting(WaitCondition::BorrowReleased {
        object: f.region.id.clone(),
        holder: holder.clone(),
    });
    f.until(&waiter, |s| s == &lease_wait);
    assert!(
        svc.activities
            .graph()
            .dependencies
            .contains(&(waiter.clone(), holder.clone()))
    );
    let output = svc.objects.read(&f.output(&waiter), None).unwrap();
    let tid: i32 = core::str::from_utf8(&output.data.bytes).unwrap().trim().parse().unwrap();
    let sender = f.launch_args(
        &f.scene.environment,
        vec!["mapped".into(), "signal".into(), tid.to_string()],
    );
    f.finish(&sender, 0);
    f.until(&waiter, |s| s == &lease_wait);
    f.fill(&holder);
    f.wait_path(&holder);
    f.finish(&waiter, 0);
    f.fill(&holder);
    f.finish(&holder, 0);
    assert_eq!(f.latest().data.bytes[17], b'W');
    f.scene
        .line("borrow wait interrupted by signal and resumed on munmap while holder alive");
    f.scene
        .line("external reader sees commit, writer gets EBUSY, mapping waits for owner");
}

fn check_cycle_and_windows(f: &Fixture<'_>, second_id: &ObjectId) {
    let svc = &f.scene.svc;
    let a = f.launch("a");
    f.wait_path(&a);
    let b = f.start(&f.scene.environment, "b", f.second, f.first);
    f.until(&b, |s| {
        s == &State::Waiting(WaitCondition::BorrowReleased {
            object: f.region.id.clone(),
            holder: a.clone(),
        })
    });
    let before = f.latest();
    f.fill(&a);
    f.finish(&a, 135);
    assert_eq!(f.command_status(&a).get().unwrap().code, -7);
    assert_eq!(f.latest().revision, before.revision);
    f.finish(&b, 0);
    assert_eq!(f.latest().data.bytes[21], b'b');
    assert_eq!(
        svc.objects.read(second_id, None).unwrap().data.bytes[3],
        b'b'
    );
    f.scene
        .line("dependency cycle terminates with SIGBUS and discards pending writes");
    f.finish(&f.launch("equal"), 0);
    let before = f.latest();
    let masked = f.launch("masked");
    f.finish(&masked, 135);
    assert_eq!(f.latest().revision, before.revision);
    let status = f.command_status(&masked);
    let diagnostic: Json = serde_json::from_slice(status.get().unwrap().diagnostic.as_deref().unwrap()).unwrap();
    assert_eq!(diagnostic["object"], f.region.id.to_string());
    assert!(diagnostic["pc"].as_u64().unwrap() != 0);
    let mut sizes: Vec<_> = diagnostic["windows"].as_array().unwrap().iter().map(|window| {
        assert_eq!(window["offset"], 17);
        window["length"].as_u64().unwrap()
    }).collect();
    sizes.sort_unstable();
    assert_eq!(sizes, [64, 4200]);
    f.scene.line(
        "equal aliases and disjoint bytes work; incompatible instruction records both windows",
    );
}

pub(crate) fn file_sync(r: &Registry) {
    let (f, _) = fixture(r, "linux-vfs-sync");
    let svc = &f.scene.svc;
    let before = f.latest();
    let writer = f.launch("vfs");
    let output = f.output(&writer);
    f.scene.until_syscall(&writer, "linux.syscall.sched_yield.count", 4096);
    assert_eq!(f.latest().revision, before.revision);
    f.wait_path(&writer);
    let synced = f.latest();
    assert_eq!(synced.revision.version, before.revision.version + 1);
    assert_eq!(&synced.data.bytes[17..20], b"abc");
    assert_eq!(
        svc.objects.read(&output, None).unwrap().data.bytes,
        b"pending"
    );
    f.fill(&writer);
    f.finish(&writer, 143);
    assert_eq!(f.latest().revision, synced.revision);
    assert_eq!(
        svc.objects.read(&output, None).unwrap().data.bytes,
        b"pending"
    );

    let writer = f.launch("zero-wait-writer");
    let output = f.output(&writer);
    f.until(&writer, |_| {
        !svc.objects
            .read(&output, None)
            .unwrap()
            .data
            .bytes
            .is_empty()
    });
    assert_eq!(f.latest().revision, synced.revision);
    let visible = svc.objects.read(&output, None).unwrap();
    svc.activities.cancel(&writer).unwrap();
    assert_eq!(
        svc.objects.read(&output, None).unwrap().revision,
        visible.revision
    );
    assert_eq!(f.latest().revision, synced.revision);
    let fork = f.launch("fork-writer");
    f.finish(&fork, 0);
    let written = f.latest();
    assert_eq!(written.revision.version, synced.revision.version + 2);
    assert_eq!(&written.data.bytes[17..22], b"child");
    f.scene.line(
        "buffered write, truncate, wait publication, fatal/cancel rollback and periodic output ok",
    );
    f.scene.done();
}
