use super::*;
use crate::cli::tests::shell_services;
use crate::tests::{test_registry, wake_start};
use iface_environment::LocalDirectory;
use wagent_native_core::Timer;

#[test]
fn assigned_workspace_intersects_native_and_machine_capacity() {
    let n = wagent_native_core::WORKSPACE_BYTES as u64;
    assert_eq!(workspace_quota(None, false), None);
    assert_eq!(workspace_quota(Some(n - 1), false), Some(n - 1));
    assert_eq!(workspace_quota(Some(n), false), Some(n));
    assert_eq!(workspace_quota(Some(n + 1), false), Some(n));
    assert_eq!(workspace_quota(Some(n + 1), true), Some(n + 1));
}

#[test]
fn private_output_expires_on_detach_and_rolls_back_all_charges() {
    let registry = test_registry();
    let services = shell_services(&registry);
    let env = services.env.create().unwrap();
    let start = wake_start(&env);
    let caller = CallContext {
        agent: start.agent.clone(),
        activity: services.activities.create(start.clone()).unwrap(),
    };
    let cli = CommandLine::install(services).unwrap();
    let group = Group::new(start.agent.clone(), caller.activity.clone(), false);
    let stop = Arc::new(AtomicBool::new(false));
    let mut view = View {
        output: RefCell::new(None),
        cli: &cli,
        start: &start,
        caller: &caller,
        deadline: u64::MAX,
        interrupted: &stop,
        group: &group,
        signal: None,
        pid: core::num::NonZeroU32::MIN,
        audit: RefCell::new(None),
    };
    assert_eq!(view.deadline_ns(), Some(u64::MAX));
    assert_eq!(view.execution_deadline_ns(), Some(view.deadline));
    assert!(view.file_output().is_none());
    assert_eq!(view.workspace_bytes(), None);
    cli.s
        .env
        .set_local_directory(
            &env,
            "/",
            Some(LocalDirectory {
                quota_bytes: Some(8194),
            }),
        )
        .unwrap();
    let absent = |p: &str| assert_eq!(cli.s.env.lookup_file(&env, p), Ok(FileEntry::Absent));
    let file = |n| NativeFile {
        mode: 0o640,
        data: vec![9; n],
    };
    assert_eq!(view.workspace_bytes(), Some(8194));
    let delta = wagent_native_core::NativeResponse {
        v: 1,
        writes: BTreeMap::from([("/x".into(), file(8193)), ("/y".into(), file(2))]),
        ..Default::default()
    };
    assert!(view.commit_files(delta, true).is_err());
    absent("/x");
    absent("/y");
    let sink = view.file_output().unwrap();
    assert!(sink.stage("/../x", 0o600, vec![]).is_err());
    assert!(
        view.take_pending_files()
            .unwrap()
            .unwrap()
            .publish(BTreeMap::new())
            .is_err()
    );
    assert!(sink.stage("/x", 0o600, vec![]).is_err());
    let sink = view.file_output().unwrap();
    let stale = sink.stage("/x", 0o600, vec![1; 8194]).unwrap();
    let mut span = [0; 3];
    stale.read_exact_at(4095, &mut span).unwrap();
    assert_eq!(span, [1; 3]);
    assert!(stale.read_exact_at(u64::MAX, &mut span).is_err());
    sink.discard("/x").unwrap();
    sink.stage("/x", 0o600, vec![2; 8193]).unwrap();
    assert!(stale.read_exact_at(0, &mut span).is_err());
    absent("/x");
    let batch = view.take_pending_files().unwrap().unwrap();
    assert!(
        batch
            .publish(BTreeMap::from([("/y".into(), file(2))]))
            .is_err()
    );
    absent("/x");
    absent("/y");

    let sink = view.file_output().unwrap();
    let pages = sink.stage("/x", 0o600, vec![3; 8194]).unwrap();
    let backing = view.output.borrow().as_ref().unwrap().borrow().files["/x"]
        .1
        .object
        .clone();
    stop.store(true, Ordering::Release);
    assert!(pages.read_exact_at(0, &mut span).is_err());
    assert!(
        view.take_pending_files()
            .unwrap()
            .unwrap()
            .publish(BTreeMap::new())
            .is_err()
    );
    stop.store(false, Ordering::Release);
    assert!(cli.s.objects.read(&backing, None).is_err());
    absent("/x");

    let sink = view.file_output().unwrap();
    let staged = sink.stage("/x", 0o600, vec![4; 8193]).unwrap();
    let batch = view.take_pending_files().unwrap().unwrap();
    assert!(staged.read_exact_at(0, &mut span).is_err());
    batch
        .publish(BTreeMap::from([("/y".into(), file(1))]))
        .unwrap();
    for (path, mode, expected) in [("/x", 0o600, vec![4; 8193]), ("/y", 0o640, vec![9])] {
        let FileEntry::File(binding) = cli.s.env.lookup_file(&env, path).unwrap() else {
            panic!()
        };
        let Target::Region(r) = binding.target else {
            panic!()
        };
        assert_eq!(cli.s.env.file_mode(&env, path), Ok(Some(mode)));
        assert_eq!(r.length as usize, expected.len());
        assert_eq!(
            cli.s.objects.read(&r.object, None).unwrap().data.bytes,
            expected
        );
    }
    view.deadline = 0;
    assert!(view.file_output().is_none());
}
