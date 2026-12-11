//! Direct component benchmark. The boot controller supplies a parent identity
//! and receives missing-binding events. Each root is a stream or a Linux ELF.
use super::*;
use agent_base::sync::ThreadLock;
use alloc::boxed::Box;
use iface_environment::{FileEntry, LocalDirectory, Slot};
use iface_platform::Locked;
use core::sync::atomic::Ordering;
mod isolation;
mod timing;
mod volume;
use core::sync::atomic::{AtomicU32, AtomicUsize};
use iface_platform::{Carriers, MemoryAccounting};

#[derive(serde::Deserialize)]
struct Recipe {
    name: String,
    #[serde(default)]
    workdir: Option<String>,
    files: BTreeMap<String, String>,
    paths: Vec<String>,
    #[serde(default)]
    scanner: String,
    #[serde(default)]
    logs: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    marker: String,
    /// A variable-size product reports its logical byte count after the marker.
    #[serde(default)]
    report_length: bool,
}

#[derive(serde::Deserialize)]
struct Batch {
    count: usize,
    first: usize,
    #[serde(default)]
    fault: bool,
    #[serde(default)]
    cpu_profile: bool,
    #[serde(default)]
    tool_volume_barrier: bool,
    recipes: Vec<Recipe>,
}

struct Job {
    env: ObjectId,
    root: ObjectId,
    recipe: Arc<Recipe>,
    submitted: u64,
    bound: u64,
    launched: u64,
    completed: u64,
    artifact: Option<String>,
}

#[derive(serde::Serialize)]
struct BundleFile<'a> {
    text: String,
    mode: &'a str,
}

#[derive(serde::Serialize)]
struct Bundle<'a> {
    #[serde(serialize_with = "ordered_files")]
    files: Vec<(&'a str, BundleFile<'a>)>,
    output_dir_mode: &'a str,
}

// The fixed provider emits files in the task's declared order.
fn ordered_files<S: serde::Serializer>(
    files: &[(&str, BundleFile<'_>)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(files.iter().map(|(name, file)| (name, file)))
}

fn region(linux: &Services, env: &ObjectId, name: &str, path: Option<&str>, bytes: &[u8]) -> Slot {
    let object = linux
        .objects
        .create(
            REGION,
            ObjectData {
                bytes: bytes.to_vec(),
                references: vec![],
            },
        )
        .unwrap()
        .id;
    let slot = linux
        .env
        .declare(env, name, TargetKind::Region, path)
        .unwrap();
    linux
        .env
        .bind(
            env,
            slot,
            Target::Region(Region {
                object,
                offset: 0,
                length: bytes.len() as u64,
            }),
        )
        .unwrap();
    slot
}

fn stream_root(scene: &Scene<'_>, env: &ObjectId, text: &str) -> ObjectId {
    let hash = scene
        .call(
            "stream.submit",
            vec![Value::Object(env.clone()), Value::Text(text.into())],
        )
        .remove(0);
    let flow = scene
        .call("stream.create", vec![hash, Value::Object(env.clone())])
        .remove(0);
    let Value::Object(root) = scene
        .call("stream.start", vec![flow, Value::Object(env.clone())])
        .remove(0)
    else {
        panic!("expected stream activity")
    };
    root
}

fn prepare(s: &Scene<'_>, recipe: Arc<Recipe>, tools: Option<&ObjectId>) -> Job {
    let linux = &s.svc;
    let submitted = linux.clock.now_ns();
    let env = match tools {
        Some(template) => linux
            .env
            .fork(template, iface_environment::ForkMode::Shared)
            .unwrap(),
        None => {
            let env = linux.env.create().unwrap();
            s.call("linux.mount_tools", vec![Value::Object(env.clone())]);
            env
        }
    };
    s.watch_missing(&env);
    for (i, (path, text)) in recipe.files.iter().enumerate() {
        region(
            linux,
            &env,
            &format!("file{i}"),
            Some(path),
            text.as_bytes(),
        );
    }
    if let Some(workdir) = recipe.workdir.as_deref().filter(|p| *p != "/app") {
        assert!(workdir.starts_with('/'));
        let policy = linux.env.local_directory(&env, "/app").unwrap().expect("mounted tool directory");
        for dir in iface_environment::path_ancestors(workdir).chain(core::iter::once(workdir)).filter(|d| *d != "/") {
            if linux.env.lookup_file(&env, dir).unwrap() == FileEntry::Absent {
                linux.env.mkdir(&env, dir, 0o755).unwrap();
            }
        }
        if linux.env.local_directory(&env, workdir).unwrap().is_none() {
            linux.env.set_local_directory(&env, workdir, Some(LocalDirectory { quota_bytes: policy.quota_bytes })).unwrap();
        }
    }
    if !recipe.scanner.is_empty() {
        region(linux, &env, "logs", None, recipe.logs.as_bytes());
        region(linux, &env, "counts", None, &[0; 24]);
    }
    let bound = linux.clock.now_ns();
    let root = if recipe.scanner.is_empty() {
        let argv = vec!["/bin/sh".into(), "-c".into(), recipe.command.clone()];
        let envp = [
            "PATH=/bin",
            "HOME=/app",
            "PYTHONHOME=/usr",
            "PYTHONDONTWRITEBYTECODE=1",
            "PYTHONHASHSEED=17",
            "LC_ALL=C",
            "TZ=UTC0",
        ]
        .map(String::from)
        .to_vec();
        s.start_program(&env, &argv[0], &argv, &envp, false)
    } else {
        stream_root(s, &env, &recipe.scanner)
    };
    Job {
        env,
        root,
        recipe,
        submitted,
        bound,
        launched: linux.clock.now_ns(),
        completed: 0,
        artifact: None,
    }
}

// Assemble independent roots on several carriers before releasing their shared
// execution queue. Each runner uses the original controller identity and file
// view. Dynamic assignment also balances shell recipes against small streams.
fn prepare_jobs(
    r: &Registry,
    controller: &Scene<'_>,
    recipes: Vec<Arc<Recipe>>,
    first: usize,
    count: usize,
) -> (Vec<Job>, Vec<(u32, usize, u64)>) {
    let linux = &controller.svc;
    if count <= 16 {
        // Keep submission order for small batches. At 128 jobs the cost of
        // mounting and binding is large enough to distribute across carriers.
        let begin = linux.clock.now_ns();
        let jobs = (0..count)
            .map(|i| {
                let recipe = recipes[(i + first) % recipes.len()].clone();
                prepare(controller, recipe, None)
            })
            .collect();
        return (jobs, vec![(0, count, linux.clock.now_ns() - begin)]);
    }
    // Fork only immutable package windows. Each job adds its own private files.
    let tools = linux.env.create().unwrap();
    controller.call("linux.mount_tools", vec![Value::Object(tools.clone())]);
    let lanes = 4;
    let recipes = Arc::new(recipes);
    let next = Arc::new(AtomicUsize::new(0));
    let linux = controller.svc.clone();
    let events = r.require::<Arc<dyn Events>>().clone();
    let serial = r.require::<Arc<dyn SerialDevice>>().clone();
    let context = controller.context.clone();
    let environment = controller.environment.clone();
    let submit = move |cpu: u32| {
        let s = Scene {
            name: "bench-terminal",
            _claims: None,
            svc: linux.clone(),
            events: events.as_ref(),
            serial: serial.as_ref(),
            context: context.clone(),
            environment: environment.clone(),
        };
        let begin = linux.clock.now_ns();
        let mut jobs = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                break;
            }
            let recipe = recipes[(i + first) % recipes.len()].clone();
            jobs.push((i, prepare(&s, recipe, Some(&tools))));
        }
        ((cpu, jobs.len(), linux.clock.now_ns() - begin), jobs)
    };
    let collected = Arc::new(ThreadLock::new(Vec::new()));
    let pending = Arc::new(AtomicU32::new(lanes - 1));
    let carriers = r.require::<Arc<dyn Carriers>>();
    for cpu in 1..lanes {
        let submit = submit.clone();
        let collected = collected.clone();
        let pending = pending.clone();
        carriers
            .dispatch(
                cpu,
                Box::new(move || {
                    let result = submit(cpu);
                    collected.with(|rows| rows.push(result));
                    pending.fetch_sub(1, Ordering::Release);
                }),
            )
            .unwrap();
    }
    let local = submit(0);
    while pending.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    let mut rows = collected.with(core::mem::take);
    rows.push(local);
    rows.sort_unstable_by_key(|(stats, _)| stats.0);
    let (stats, jobs): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    let mut jobs: Vec<_> = jobs.into_iter().flatten().collect();
    jobs.sort_unstable_by_key(|(i, _)| *i);
    (jobs.into_iter().map(|(_, job)| job).collect(), stats)
}

// Round trips locate the guest clock in the host sampler's timeline.
fn profile_sync(s: &Scene<'_>) {
    s.line("cpu-sync");
    loop {
        match s.serial.try_read().unwrap() {
            Some(b's') => s.line(&format!("cpu-clock {}", s.svc.clock.now_ns())),
            Some(b'g') => return,
            _ => core::hint::spin_loop(),
        }
    }
}

impl Job {
    fn read(&self, linux: &Services, path: &str, length: usize) -> String {
        let iface_environment::FileEntry::File(binding) =
            linux.env.lookup_file(&self.env, path).unwrap()
        else {
            panic!("missing result file {path}")
        };
        let mut bytes = vec![0; length];
        linux
            .env
            .read_region(&self.env, binding.slot, 0, &mut bytes)
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    fn collect(&self, scene: &Scene) -> String {
        let linux = &scene.svc;
        let r = &self.recipe;
        if !r.scanner.is_empty() {
            let counts = linux.env.find(&self.env, "counts").unwrap();
            let mut data = [0; 24];
            linux
                .env
                .read_region(&self.env, counts, 0, &mut data)
                .unwrap();
            let mut csv = String::from("severity,count\n");
            for (name, bytes) in ["ERROR", "WARNING", "INFO"]
                .iter()
                .zip(data.chunks_exact(8))
            {
                csv.push_str(&format!(
                    "{name},{}\n",
                    u64::from_le_bytes(bytes.try_into().unwrap())
                ));
            }
            let slot = linux.env.find(&self.env, "file0").unwrap();
            linux
                .env
                .write_region(&self.env, slot, 0, csv.as_bytes())
                .unwrap();
            return self.read(linux, &r.paths[0], csv.len());
        }
        let (status, output) = scene.result(&self.root);
        let text =
            String::from_utf8(linux.objects.read(&output, None).unwrap().data.bytes).unwrap();
        assert_eq!(status, 0, "{}: {text}", r.name);
        let mut lines = text.lines().skip_while(|line| *line != r.marker);
        assert_eq!(lines.next(), Some(r.marker.as_str()), "{}: {text}", r.name);
        if r.paths.len() == 1 {
            let capacity = r.files[&r.paths[0]].len();
            let length = if r.report_length {
                let count = lines.next().unwrap().parse().unwrap();
                assert!(count <= capacity && lines.next().is_none());
                count
            } else {
                capacity
            };
            return self.read(linux, &r.paths[0], length);
        }
        let mut files = Vec::with_capacity(r.paths.len());
        for path in &r.paths {
            let (size, mode) = lines.next().unwrap().split_once(' ').unwrap();
            let name = path.strip_prefix("/app/").unwrap();
            files.push((
                name,
                BundleFile {
                    text: self.read(linux, path, size.parse().unwrap()),
                    mode,
                },
            ));
        }
        let mode = lines.next().unwrap();
        assert!(lines.next().is_none());
        serde_json::to_string(&Bundle {
            files,
            output_dir_mode: mode,
        })
        .unwrap()
    }
}

pub(crate) fn run(r: &Registry) {
    let s = Scene::new(r, "bench-terminal", None);
    let boot = r.require::<Arc<dyn BootFiles>>();
    let batch: Batch = serde_json::from_slice(boot.get("case").expect("terminal case")).unwrap();
    assert!([1, 16, 128].contains(&batch.count) && batch.first < batch.recipes.len());
    let linux = &s.svc;
    linux.measure.enable(false);
    let memory = r.require::<Arc<dyn MemoryAccounting>>();
    let base = memory.snapshot().used_bytes;
    if batch.cpu_profile {
        profile_sync(&s);
    }
    let begin = linux.clock.now_ns();
    let recipes: Vec<_> = batch.recipes.into_iter().map(Arc::new).collect();
    let (mut jobs, prep_by_cpu) = prepare_jobs(r, &s, recipes, batch.first, batch.count);
    let failure = batch.fault.then(|| isolation::Failure::start(&s, &jobs));
    let roots: Vec<_> = jobs.iter().map(|j| j.root.clone()).chain(failure.iter().map(|f| f.root.clone())).collect();
    let ready = linux.clock.now_ns();
    s.line(&format!("{} ready", jobs.len()));
    let mut peak = memory.snapshot().used_bytes;
    // Preparing tools can publish many unrelated object measurements. Start with
    // empty rings. Initial ready transitions already have scheduler timestamps.
    const CPUS: u32 = 8;
    for cpu in 0..CPUS {
        while !linux.measure.drain(cpu, 256).records.is_empty() {}
    }
    agent_base::timing::set_claim_attribution(true);
    linux.measure.enable(true);
    let mut samples: Vec<timing::Lane> = (0..CPUS).map(|_| Default::default()).collect();
    let workers_started = linux.clock.now_ns();
    for job in &jobs {
        linux.activities.delegate_to_executor(&job.root);
    }
    if let Some(failure) = &failure {
        linux.activities.delegate_to_executor(&failure.root);
    }
    let mut completed = 0;
    const CHECK_NS: u64 = 1_000_000;
    #[cfg(target_os = "none")]
    let checkpoint = agent_base::carriers::Event::new();
    let mut checked = 0;
    let mut reconciled = 0;
    let mut volume_barrier = batch.tool_volume_barrier;
    while completed < batch.count || failure.as_ref().is_some_and(|f| !f.ended(linux)) {
        let now = linux.clock.now_ns();
        if now.saturating_sub(checked) >= CHECK_NS {
            let reconcile = now.saturating_sub(reconciled) >= 10_000_000;
            s.service_missing(&roots, reconcile);
            timing::drain(&mut samples, linux.measure.as_ref());
            if reconcile {
                if volume_barrier && volume::sample(&s, &jobs[0], memory.as_ref()) {
                    volume_barrier = false;
                }
                reconciled = now;
            }
            peak = peak.max(memory.snapshot().used_bytes);
            for job in jobs.iter_mut().filter(|j| j.artifact.is_none()) {
                if let State::Ended(end) = &linux.activities.get_shared(&job.root).unwrap().state {
                    assert!(
                        matches!(end, EndState::Completed(_)),
                        "{}: {end:?}",
                        job.recipe.name
                    );
                    job.artifact = Some(job.collect(&s));
                    job.completed = linux.clock.now_ns();
                    completed += 1;
                    // Reading the results of a wave of completed jobs can
                    // span several recorder buffers before the next dispatch.
                    timing::drain(&mut samples, linux.measure.as_ref());
                }
            }
            checked = now;
            #[cfg(target_os = "none")]
            agent_base::carriers::yield_to_ready();
        } else {
            // Wait until the next sample. A ready carrier can run on a wake,
            // and the boot CPU can halt when the run queue is empty.
            #[cfg(target_os = "none")]
            checkpoint.wait_until_ns(checkpoint.generation(), checked.saturating_add(CHECK_NS));
        }
    }
    let elapsed = linux.clock.now_ns() - begin;
    (r.require::<agent_assembly::RunUntilIdle>().0)();
    linux.measure.enable(false);
    agent_base::timing::set_claim_attribution(false);
    timing::drain(&mut samples, linux.measure.as_ref());
    timing::resolve_runs(&mut samples);
    if batch.cpu_profile {
        profile_sync(&s);
        s.line(&format!("cpu-window {} {}", begin, begin + elapsed));
        for (cpu, lane) in samples.iter().enumerate() {
            lane.report_activity(&s, cpu as u32);
        }
    }
    let mut measure = timing::Timing::merge(samples);
    if let Some(f) = &failure {
        f.verify(&s, &jobs);
    }
    for (i, j) in jobs.into_iter().enumerate() {
        let phases = measure.breakdown(&j, begin);
        s.line(&json!({"timing":phases,"index":i,"task":j.recipe.name,"artifact":j.artifact,"env_ns":j.bound-j.submitted,
            "launch_ns":j.launched-j.bound,"latency_ns":j.completed-begin}).to_string());
    }
    s.line(
        &json!({"count":batch.count,"isolated_failure":batch.fault,"cpus":8,"elapsed_ns":elapsed,"prepared_ns":ready-begin,
        "workers_started_ns":workers_started-begin,"prep_by_cpu":prep_by_cpu,
        "base_bytes":base,"peak_bytes":peak,"dispatches":measure.dispatches,"syscalls_ns":measure.syscalls})
        .to_string(),
    );
    s.done();
}
