use super::*;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use iface_platform::{Carriers, Locked};
use agent_base::sync::ThreadLock;
use alloc::boxed::Box;
use iface_activity::Activity;

pub(super) mod sampling;
use sampling::{Counts, Sampling, Workers};

#[derive(serde::Deserialize)]
struct Case {
    #[serde(default)]
    load: Option<load::Workload>,
    argv: Vec<String>,
    envp: Vec<String>,
    files: BTreeMap<String, String>,
    late: BTreeMap<String, usize>,
    /// Each value is a byte window in the single immutable boot file "library".
    #[serde(default)]
    library: BTreeMap<String, [u64; 2]>,
    /// Writable slices of the same fixture object, used to exercise logical file identity.
    #[serde(default)]
    local_windows: BTreeMap<String, [u64; 2]>,
    #[serde(default)]
    late_files: BTreeMap<String, String>,
    #[serde(default)]
    stdin_path: Option<String>,
    #[serde(default)]
    cancel_threads: bool,
    #[serde(default)]
    paired: bool,
    #[serde(default)]
    profile: bool,
    #[serde(default)]
    workers: u32,
    #[serde(default)]
    d52: Option<String>,
    #[serde(default)]
    d53: Option<String>,
}

pub(super) fn run(r: &Registry) {
    let s = Scene::stepped(r, "linux-compat");
    let files = r.require::<Arc<dyn BootFiles>>();
    let data = files.get("program").expect("host program");
    let case: Case = serde_json::from_slice(files.get("case").expect("case manifest")).unwrap();
    if !case.library.is_empty() {
        let bytes = files.get("library").expect("library bindings");
        let library = s
            .svc
            .objects
            .create(
                "linux-readonly-file",
                ObjectData {
                    bytes: bytes.to_vec(),
                    references: vec![],
                },
            )
            .unwrap()
            .id;
        for (path, &[offset, length]) in &case.library {
            assert!(
                offset
                    .checked_add(length)
                    .is_some_and(|end| end <= bytes.len() as u64)
            );
            s.bind_region(
                path,
                path,
                Region {
                    object: library.clone(),
                    offset,
                    length,
                },
            );
        }
    }
    if !case.local_windows.is_empty() {
        let bytes = files.get("window-source").expect("local file window source");
        let object = s.file("window-source", "/window-source", bytes);
        for (path, &[offset, length]) in &case.local_windows {
            assert!(offset.checked_add(length).is_some_and(|end| end <= bytes.len() as u64));
            s.bind_region(path, path, Region { object: object.clone(), offset, length });
        }
    }
    for path in case.late_files.keys() {
        s.svc
            .env
            .declare(&s.environment, path, TargetKind::Region, Some(path))
            .unwrap();
    }
    for (key, path) in &case.files {
        let bytes = files.get(key).expect("bound bytes");
        s.file(key, path, bytes);
    }
    if let Some(workload) = case.load {
        workload.run(&s, r, &case.envp);
        s.done();
        return;
    }
    let path = case
        .files
        .get("program")
        .map(String::as_str)
        .unwrap_or("/bin/case-program");
    if (case.paired || case.stdin_path.is_some()) && !case.files.contains_key("program") {
        s.file("case-program", path, data);
    }
    for round in 0..if case.paired { 2 } else { 1 } {
        run_once(
            r, &s,
            &case,
            data,
            path,
            round,
            r.require::<Arc<dyn Carriers>>().as_ref(),
            files.as_ref(),
        );
    }
    s.done();
}

const REDIRECT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/redirect-stdin"));

fn launch(s: &Scene<'_>, case: &Case, data: &[u8], path: &str) -> ObjectId {
    if let Some(input) = &case.stdin_path {
        let mut argv = vec!["redirect-stdin".into(), input.clone(), path.into()];
        argv.extend_from_slice(&case.argv);
        return s.start_program(&s.environment, &s.import(REDIRECT).id.to_string(), &argv, &case.envp, false);
    }
    let target = if case.paired || case.files.contains_key("program") {
        String::from(path)
    } else {
        s.import(data).id.to_string()
    };
    s.start_program(&s.environment, &target, &case.argv, &case.envp, false)
}

fn run_once(r: &Registry, s: &Scene<'_>, case: &Case, data: &[u8], path: &str, round: usize, carriers: &dyn Carriers, boot: &dyn BootFiles) {
    let svc = &s.svc;
    let activities = &svc.activities;
    let observer = r.get::<MissingBindingObserver>();
    let mut checkpoint = 0;
    let cpus = case.workers.max(1);
    svc.measure.enable(case.d53.is_none() || case.profile);
    for cpu in 0..cpus { while svc.measure.drain(cpu, 256).records.len() == 256 {} }
    let vm = (case.d52.is_some() || case.d53.is_some()).then(|| vm_counts::Window::start(r));
    let detail = case.profile.then(profile::Capture::start);
    let start = svc.clock.now_ns();
    let id = launch(s, case, data, path);
    if case.d53.as_deref() == Some("fork-cow") { vm_counts::watch(&id); }
    let sample = Sampling::with_futexes(case.cancel_threads);
    let mut counts = Counts::default();
    let workers = Workers::start(carriers, svc, &id, cpus, &sample);
    let mut missing = Vec::new();
    let output = case.cancel_threads.then(|| {
        let values = s.call("linux.output", vec![Value::Object(id.clone())]);
        let [Value::Object(output)] = values.as_slice() else { panic!("missing stdout") };
        output.clone()
    });
    loop {
        counts.drain(svc, &sample, &id, cpus);
        if matches!(activities.get_shared(&id).unwrap().state, State::Ended(_)) {
            workers.join(&mut counts);
            counts.drain(svc, &sample, &id, cpus);
            let elapsed = svc.clock.now_ns() - start;
            let detail = detail.map(|capture| capture.finish(elapsed));
            let (status, output) = s.result(&id);
            let bytes = svc.objects.read(&output, None).unwrap().data.bytes;
            let mut row = json!({"status":status,"bytes":bytes,"syscalls":counts.calls,"enosys":counts.enosys,
                "guest_ns":elapsed,"missing":missing,"dropped":counts.dropped,"rx_pages":counts.rx_pages,"errors":counts.errors,
                "round":round,"profile":detail});
            if let Some(window) = vm {
                let (values, reason) = window.finish(case.d53.as_deref() == Some("fork-cow"));
                row[if case.d53.is_some() { "d53" } else { "d52" }] = values;
                if let Some(reason) = reason { row["unobserved_cow_window"] = reason.into(); }
            }
            s.line(&row.to_string());
            break;
        }
        for event in s.events.drain(&s.context.agent, Delivery::Inbox, 64) {
            if event.kind != "environment.missing" { continue; }
            let Some(Value::Text(path)) = event.attributes.iter().find(|a| a.name == "path").map(|a| &a.value) else { continue };
            for target in &event.related {
                if let Ok(Activity {state: State::Waiting(WaitCondition::Binding { environment, name }), ..}) = activities.get(target) {
                    assert_eq!(environment, s.environment);
                    let intercepted = observer.is_some_and(|observer| (observer.0)(r, path, &mut checkpoint));
                    if !intercepted {
                        missing.push(path.clone());
                        if let Some(len) = case.late.get(path) {
                            s.file(&name, path, &vec![0; *len]);
                            continue;
                        }
                        if let Some(key) = case.late_files.get(path) {
                            s.file(&name, path, boot.get(key).expect("late dependency"));
                            continue;
                        }
                    }
                    s.call("linux.deny_path", vec![Value::Object(target.clone())]);
                }
            }
        }
        if let Some(output) = &output && let Some(tids) = sample.parked(s, &id) {
            let bytes = svc.objects.read(output, None).unwrap().data.bytes;
            if !bytes.is_empty() {
                workers.join(&mut counts);
                activities.cancel(&id).unwrap();
                assert!(tids.iter().all(|tid| matches!(activities.get(tid).map(|a| a.state),
                    Ok(State::Ended(EndState::Cancelled)) | Err(iface_activity::ActivityError::Unknown))));
                s.line(&json!({"cancelled":tids.len(),"bytes":bytes,"syscalls":counts.calls,
                    "enosys":counts.enosys,"dropped":counts.dropped,"guest_ns":svc.clock.now_ns()-start}).to_string());
                break;
            }
        }
        if let Some(task) = activities.next((svc.cpu)()) {
            let _span = profile::clock(svc).span("linux.profile.phase.carrier.dispatch");
            activities.execute(&task).unwrap();
        } else {
            let _idle = profile::clock(svc).span("linux.profile.phase.carrier.idle");
            let deadline = start + if case.library.is_empty() { 10_000_000_000 } else { 120_000_000_000 };
            agent_base::carriers::idle_until(|| !activities.ready_queue().is_empty() || svc.clock.now_ns() >= deadline
                || cpus > 1 && (matches!(activities.get(&id).map(|a| a.state), Ok(State::Ended(_))) || case.cancel_threads));
            assert!(svc.clock.now_ns() < deadline, "Linux tasks stalled: {:?} {:?}", counts.calls, counts.enosys);
        }
    }
}
