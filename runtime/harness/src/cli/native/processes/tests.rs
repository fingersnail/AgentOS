use super::*;
use crate::cli::tests::shell_services;
use crate::tests::{test_registry, wake_start};

#[test]
fn package_tasks_have_separate_claims_and_single_use_replies() {
    extern crate std;
    let registry = test_registry();
    let services = shell_services(&registry);
    let activities = services.activities.clone();
    activities.set_manual_claims(true);
    let start = wake_start(&services.env.create().unwrap());
    let caller = CallContext {
        agent: start.agent.clone(),
        activity: activities.create(start.clone()).unwrap(),
    };
    assert_eq!(activities.next_shared(0).unwrap().id, caller.activity);
    let cli = CommandLine::install(services).unwrap();
    let events = Arc::new(ThreadLock::new(Vec::new()));
    let saved = events.clone();
    cli.observe_native_dispatch(Arc::new(move |e| saved.with(|v| v.push(e))));
    let group = Group::new(start.agent.clone(), caller.activity.clone(), false);
    let stop = Arc::new(AtomicBool::new(false));
    let mut trace = DispatchLog::new("parent");
    let view = View {
        output: RefCell::new(None),
        cli: &cli,
        start: &start,
        caller: &caller,
        deadline: u64::MAX,
        interrupted: &stop,
        group: &group,
        signal: None,
        pid: NonZeroU32::MIN,
        audit: RefCell::new(Some(&mut trace)),
    };
    let run = || {
        let child = activities.next_for_carrier(0).unwrap();
        assert_eq!(child.start.parent.as_ref(), Some(&caller.activity));
        assert_eq!(child.start.input.as_ref(), Some(&group.job));
        assert!(matches!(child.resume, ResumeState::System { step: 2, .. }));
        assert!(!group.execute(&cli, &child, &caller, u64::MAX, &stop));
        activities
            .finish(&child.id, EndState::Completed(None))
            .unwrap();
        child.id
    };
    let ran = Arc::new(AtomicBool::new(false));
    let called = ran.clone();
    let pid = view
        .submit(Box::new(move |ctx| {
            assert!(ctx.timer.unwrap().child_activities().is_none());
            assert!(!(ctx.cancelled)());
            called.store(true, Ordering::Release);
            NativeResponse {
                v: 1,
                status: 7,
                stdout: ctx.pid.unwrap().get().to_le_bytes().to_vec(),
                ..Default::default()
            }
        }))
        .unwrap();
    let second = view
        .submit(Box::new(|_| panic!("cancelled before claim")))
        .unwrap();
    assert_ne!(pid, second);
    assert!(!ran.load(Ordering::Acquire));
    assert_eq!(group.list().len(), 2);
    assert!(view.wait_child(Some(pid.get())).is_err());
    view.cancel(second);
    view.cancel(second);
    assert_ne!(run(), run());
    assert!(ran.load(Ordering::Acquire));
    view.cancel(pid);
    let reply = ChildActivities::reap(&view, pid).unwrap();
    assert_eq!(reply.status, 7);
    assert_eq!(reply.stdout, pid.get().to_le_bytes());
    assert_eq!(
        ChildActivities::reap(&view, second),
        Err(ChildError::Cancelled)
    );
    assert_eq!(
        ChildActivities::reap(&view, pid),
        Err(ChildError::Unavailable)
    );
    assert!(group.list().is_empty());
    events.with(|v| {
        assert_eq!(v.len(), 2);
        let worker = v.iter().find(|e| e["child_pid"] == pid.get()).unwrap();
        assert_eq!(worker["events"][1]["tool"], "native.task");
        assert_eq!(worker["events"][2]["status"], 7);
        let cancelled = v.iter().find(|e| e["child_pid"] == second.get()).unwrap();
        assert_eq!(cancelled["events"].as_array().unwrap().len(), 2);
        assert_eq!(cancelled["events"][1]["status"], 130);
    });
    let ctx = NativeContext {
        timer: Some(&view),
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let running = ctx
        .submit_child(Box::new(move |ctx| {
            tx.send(()).unwrap();
            while !(ctx.cancelled)() {
                std::thread::yield_now();
            }
            NativeResponse {
                v: 1,
                ..Default::default()
            }
        }))
        .unwrap();
    let third = running.pid();
    std::thread::scope(|s| {
        let handle = s.spawn(run);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        drop(running);
        handle.join().unwrap();
    });
    assert!(group.list().is_empty());
    let owner = trace.close(0);
    assert_eq!(
        owner["child_pids"],
        json!([pid.get(), second.get(), third.get()])
    );
    assert_eq!(owner["events"][1]["tool"], "wait");
    assert_eq!(owner["events"][2]["status"], 7);
    assert_eq!(owner["events"][8]["status"], 130);
}

#[test]
fn malformed_or_oversized_child_deltas_cannot_be_published() {
    assert_eq!(
        task_reply(NativeResponse::default()),
        Err(ChildError::Failed)
    );
    let mut r = NativeResponse {
        v: 1,
        stdout: vec![0; MAX_BYTES],
        ..Default::default()
    };
    r.removes.push("/x".into());
    assert_eq!(task_reply(r), Err(ChildError::Limit));
}
