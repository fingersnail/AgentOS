use super::*;
use iface_environment::ForkMode;

pub(crate) fn run(r: &Registry) {
    let scene = Scene::stepped(r, "linux-pty-namespace");
    let svc = &scene.svc;
    let source = &scene.environment;
    let program = scene.import(include_bytes!(concat!(env!("OUT_DIR"), "/pty")));
    let start = |env: &ObjectId, role: &str| scene.start(env, &program, &["pty", role]);
    let finish = |env: &ObjectId, role: &str| {
        let activity = start(env, role);
        scene.drive(activity);
    };

    let parent = start(source, "source");
    let gate = loop {
        match svc.activities.get(&parent).unwrap().state {
            State::Waiting(WaitCondition::Binding { environment, name }) => {
                assert_eq!(environment, *source);
                let slot = svc.env.find(source, &name).unwrap();
                assert_eq!(
                    svc.env.resolve(source, slot).unwrap().path.as_deref(),
                    Some("/pty-synchronize")
                );
                break slot;
            }
            State::Ended(status) => {
                panic!("source exited before holding both terminals: {status:?}")
            }
            _ => {
                let ready = svc
                    .activities
                    .next((svc.cpu)())
                    .expect("runnable PTY owner");
                svc.activities.execute(&ready).unwrap();
            }
        }
    };

    let shared = svc.env.fork(source, ForkMode::Shared).unwrap();
    let trial = svc.env.fork(source, ForkMode::TrialCopyOnWrite).unwrap();
    let saved = svc.env.save(source).unwrap();
    finish(&shared, "copy");
    finish(&trial, "copy");
    for _ in 0..2 {
        let values = scene.call(
            "env.restore",
            vec![Value::Object(source.clone()), Value::U64(saved.version)],
        );
        let [Value::Object(env)] = values.as_slice() else {
            panic!("env.restore")
        };
        finish(env, "copy");
    }
    let object = scene.file("pty-gate-data", "/pty-gate-data", b"u");
    let region = Region {
        object,
        offset: 0,
        length: 1,
    };
    svc.env
        .bind(source, gate, Target::Region(region.clone()))
        .unwrap();
    scene.drive(parent);

    let occupied = svc.env.create().unwrap();
    if svc.env.lookup_file(&occupied, "/dev").unwrap() != iface_environment::FileEntry::Directory {
        svc.env.mkdir(&occupied, "/dev", 0o755).unwrap();
    }
    let slot = svc
        .env
        .declare(
            &occupied,
            "user-device",
            TargetKind::Region,
            Some("/dev/ptmx"),
        )
        .unwrap();
    svc.env
        .bind(&occupied, slot, Target::Region(region))
        .unwrap();
    finish(&occupied, "occupied");
    scene.line(
        "derive, trial and two restores reopen independent terminal zero; user binding preserved",
    );
    scene.done();
}
