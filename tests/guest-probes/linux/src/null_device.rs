use super::*;
use iface_environment::ForkMode;

pub(crate) fn run(r: &Registry) {
    let scene = Scene::stepped(r, "linux-null-bindings");
    let svc = &scene.svc;
    let env = &scene.environment;
    let program = scene.import(include_bytes!(concat!(env!("OUT_DIR"), "/null-device")));
    let probe = |env: &ObjectId, role: &str| {
        let activity = scene.start(env, &program, &["null-device", role]);
        scene.drive(activity);
    };
    assert_eq!(
        svc.env.lookup_file(env, "/dev/null").unwrap(),
        iface_environment::FileEntry::Absent
    );
    probe(env, "first");
    for mode in [ForkMode::Shared, ForkMode::TrialCopyOnWrite] {
        probe(&svc.env.fork(env, mode).unwrap(), "inherited");
    }
    let save = svc.env.save(env).unwrap();
    let values = scene.call(
        "env.restore",
        vec![Value::Object(env.clone()), Value::U64(save.version)],
    );
    let [Value::Object(restored)] = values.as_slice() else {
        panic!("env.restore")
    };
    probe(restored, "inherited");
    let custom = svc.env.create().unwrap();
    if svc.env.lookup_file(&custom, "/dev").unwrap() != iface_environment::FileEntry::Directory {
        svc.env.mkdir(&custom, "/dev", 0o755).unwrap();
    }
    let object = scene.file("null-user-data", "/null-user-data", b"u");
    let slot = svc
        .env
        .declare(&custom, "user-null", TargetKind::Region, Some("/dev/null"))
        .unwrap();
    svc.env
        .bind(
            &custom,
            slot,
            Target::Region(Region {
                object,
                offset: 0,
                length: 1,
            }),
        )
        .unwrap();
    probe(&custom, "user");
    scene.line("shared and trial forks and restore preserve null; user binding wins");
    scene.done();
}
