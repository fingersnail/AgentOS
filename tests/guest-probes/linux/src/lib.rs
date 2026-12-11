#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use agent_assembly::Registry;
use alloc::{collections::BTreeMap, format, string::{String, ToString}, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, EndState, ResumeState, Start, State, WaitCondition};
use iface_environment::{Builtins, Environments, Implementor, Interface, Region, Signature, Target, TargetKind, ValueType};
use iface_event::{Delivery, Events, Filter, ObjectScope, Subscription};
use iface_kernel::{Call, CallContext, CallOutcome, Value};
use iface_measure::Measurements;
use iface_object::{ObjectData, ObjectId, ObjectVersion, Objects};
use iface_platform::{BootConfig, BootFiles, Entropy};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;
use serde_json::{Value as Json, json};

#[path = "../../../manual_claims.rs"]
mod claims;
#[cfg(target_os = "none")]
mod compat;
#[cfg(target_os = "none")]
mod load;
mod vm_counts;
mod profile;

pub struct MissingBindingObserver(pub fn(&Registry, &str, &mut usize) -> bool);

pub fn configure(r: &mut Registry) {
    r.provide(vm_counts::execution_observer());
}
mod closed_paths;
mod null_device;
mod processes;
mod mapped;
#[cfg(target_os = "none")]
mod memory_admission;
mod terminal;
mod pty_namespace;

const REGION: &str = "environment-region";
const CALL: u64 = 0x41534f53;
const CLOSED_PATHS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/closed-paths"));
const BUSYBOX: &[u8] = include_bytes!("/usr/bin/busybox");

pub fn install(r: &mut Registry) {
    r.scenario("bench-terminal", terminal::run);
    r.scenario("linux-hello", hello);
    #[cfg(target_os = "none")]
    r.scenario("linux-compat", compat::run);
    r.scenario("linux-mapped", mapped::mapped);
    r.scenario("linux-vfs-sync", mapped::file_sync);
    #[cfg(target_os = "none")]
    r.scenario("linux-memory-admission", memory_admission::run);
    r.scenario("linux-libc", processes::libc);
    r.scenario("linux-busybox", processes::busybox);
    r.scenario("linux-null-bindings", null_device::run);
    r.scenario("linux-pty-namespace", pty_namespace::run);
    r.scenario("linux-closed-paths", closed_paths::run);
}

#[derive(Clone)]
struct Services {
    clock: Arc<dyn iface_platform::Clock>,
    objects: Arc<dyn Objects>,
    activities: Arc<dyn Activities>,
    env: Arc<dyn Environments>,
    programs: Arc<dyn Programs>,
    measure: Arc<dyn Measurements>,
    entropy: Arc<dyn Entropy>,
    cpu: fn() -> u32,
}

struct Controller;
impl iface_harness::Harness for Controller {
    fn step(&self, _: iface_harness::Input) -> Result<iface_harness::Step, String> {
        Ok(iface_harness::Step {
            calls: vec![],
            continuation: iface_harness::Continuation::Finished,
        })
    }
}
struct Run {
    bytes: Vec<u8>,
    missing: Vec<String>,
    record: Json,
}

#[derive(Default)]
struct RunTrace {
    missing: Vec<String>,
    counts: BTreeMap<String, u64>,
    wait: Json,
    bound: Json,
    retry: Json,
}

const HELLO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hello"));
const PIE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hello-pie"));

struct Scene<'a> {
    name: &'static str,
    _claims: Option<claims::ManualClaims<'a>>,
    svc: Services,
    serial: &'a dyn SerialDevice,
    events: &'a dyn Events,
    context: CallContext,
    environment: ObjectId,
}
impl<'a> Scene<'a> {
    fn stepped(r: &'a Registry, name: &'static str) -> Self {
        let claims = claims::ManualClaims::new(r.require::<Arc<dyn Activities>>().as_ref());
        Self::new(r, name, Some(claims))
    }

    fn new(r: &'a Registry, name: &'static str, claims: Option<claims::ManualClaims<'a>>) -> Self {
        let svc = Services {
            clock: Arc::clone(r.require()),
            objects: Arc::clone(r.require()),
            activities: Arc::clone(r.require()),
            env: Arc::clone(r.require()),
            programs: Arc::clone(r.require()),
            measure: Arc::clone(r.require()),
            entropy: Arc::clone(r.require()),
            cpu: *r.require(),
        };
        svc.measure.enable(true);
        let boot = ObjectId::generate("boot", svc.entropy.as_ref()).unwrap();
        let boot_context = CallContext {
            activity: boot.clone(),
            agent: boot,
        };
        let env = svc.env.create().unwrap();
        let controller = svc
            .programs
            .register(Program {
                entry: Entry::Builtin("linux.scenario".into()),
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .unwrap();
        r.require::<Arc<dyn iface_harness::HarnessHost>>()
            .register(&controller, Arc::new(Controller))
            .unwrap();
        let context = r
            .require::<Arc<dyn iface_context::Contexts>>()
            .create(iface_context::SegmentKind::System)
            .unwrap();
        let result = r
            .require::<Arc<dyn Builtins>>()
            .invoke(
                &boot_context,
                Call {
                    name: "agent.create".into(),
                    arguments: vec![
                        Value::Object(controller.id.clone()),
                        Value::U64(controller.version),
                        Value::Object(context),
                        Value::Object(env.clone()),
                    ],
                },
            )
            .unwrap();
        let CallOutcome::Returned(values) = result else {
            panic!("create Agent")
        };
        let [Value::Object(agent)] = values.as_slice() else {
            panic!("Agent identity")
        };
        let agent = agent.clone();
        let activity = svc
            .activities
            .create(Start {
                agent: agent.clone(),
                program: controller,
                environment: env.clone(),
                input: None,
                cause: None,
                parent: None,
                resume: ResumeState::System {
                    step: 0,
                    saved: vec![],
                },
            })
            .unwrap();
        assert_eq!(svc.activities.next((svc.cpu)()).unwrap().id, activity);
        let context = CallContext {
            activity,
            agent: agent.clone(),
        };
        let events = r.require::<Arc<dyn Events>>().as_ref();
        let scene = Self {
            name,
            _claims: claims,
            svc,
            serial: r.require::<Arc<dyn SerialDevice>>().as_ref(),
            events,
            context,
            environment: env,
        };
        scene.watch_missing(&scene.environment);
        scene
    }
    fn watch_missing(&self, env: &ObjectId) {
        self.events
            .subscribe(Subscription {
                id: ObjectId::generate("subscription", self.svc.entropy.as_ref()).unwrap(),
                owner: self.context.agent.clone(),
                filter: Filter {
                    kind: Some("environment.missing".into()),
                    scope: ObjectScope::Source(env.clone()),
                    attributes: vec![],
                    semantic: None,
                },
                delivery: Delivery::Inbox,
                coalesce: false,
            })
            .unwrap();
    }
    fn line(&self, msg: &str) {
        self.serial
            .write(format!("{}: {msg}\n", self.name).as_bytes())
            .unwrap();
    }
    fn call(&self, name: &str, arguments: Vec<Value>) -> Vec<Value> {
        self.call_as(&self.context, name, arguments)
    }

    fn call_as(&self, caller: &CallContext, name: &str, arguments: Vec<Value>) -> Vec<Value> {
        let slot = self.svc.env.find(&self.environment, name).unwrap();
        let binding = self
            .svc
            .env
            .describe_binding(&self.environment, slot)
            .unwrap();
        assert_eq!(binding.doc.unwrap().parameters.len(), arguments.len());
        let CallOutcome::Returned(values) = self
            .svc
            .env
            .invoke(caller, &self.environment, slot, arguments)
            .unwrap()
        else {
            panic!("unexpected pending {name}")
        };
        values
    }
    fn bind(&self, name: &str, path: &str, object: ObjectId, length: usize) {
        self.bind_region(
            name,
            path,
            Region {
                object,
                offset: 0,
                length: length as u64,
            },
        );
    }
    fn bind_region(&self, name: &str, path: &str, region: Region) {
        let slot = self
            .svc
            .env
            .declare(&self.environment, name, TargetKind::Region, Some(path))
            .unwrap();
        self.svc
            .env
            .bind(&self.environment, slot, Target::Region(region))
            .unwrap();
    }
    fn file(&self, name: &str, path: &str, bytes: &[u8]) -> ObjectId {
        let object = self
            .svc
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
        self.bind(name, path, object.clone(), bytes.len());
        object
    }
    fn readonly_file(&self, path: &str, bytes: &[u8]) {
        let object = self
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
        self.bind(path, path, object, bytes.len());
    }
    fn run(&self, program: String, argv: &[&str]) -> Run {
        self.drive(self.launch(program, argv))
    }
    fn launch(&self, program: String, argv: &[&str]) -> ObjectId {
        self.launch_with(program, argv, false)
    }
    fn import(&self, image: &[u8]) -> ObjectVersion {
        let values = self.call("linux.import", vec![Value::Bytes(image.to_vec())]);
        let [Value::Object(program)] = values.as_slice() else { panic!("linux.import result") };
        self.svc.objects.read(program, None).unwrap().revision
    }

    fn start(&self, env: &ObjectId, program: &ObjectVersion, argv: &[&str]) -> ObjectId {
        self.start_program(env, &program.id.to_string(), argv, &[], false)
    }

    fn start_program<S: AsRef<str> + serde::Serialize>(
        &self,
        env: &ObjectId,
        program: &str,
        argv: &[S],
        envp: &[S],
        closed_paths: bool,
    ) -> ObjectId {
        let values = self.call("linux.run", vec![
            Value::Object(env.clone()), Value::Text(program.into()),
            Value::Text(serde_json::to_string(argv).unwrap()),
            Value::Text(serde_json::to_string(envp).unwrap()),
            Value::Bool(closed_paths),
        ]);
        let [Value::Object(activity)] = values.as_slice() else { panic!("linux.run result") };
        activity.clone()
    }

    fn service_missing(&self, roots: &[ObjectId], reconcile: bool) {
        let mut pending = alloc::collections::BTreeSet::new();
        for event in self.events.drain(&self.context.agent, Delivery::Inbox, 128) {
            if event.kind == "environment.missing" {
                pending.extend(event.related.iter().cloned());
            }
        }
        if reconcile {
            // A coalesced notification may refer to a child awaited by another job.
            pending.extend(roots.iter().cloned());
            for (waiter, child) in self.svc.activities.graph().dependencies {
                pending.insert(waiter);
                pending.insert(child);
            }
        }
        for id in pending {
            let Ok(a) = self.svc.activities.get_shared(&id) else { continue };
            if a.start.agent == self.context.agent && matches!(a.state, State::Waiting(WaitCondition::Binding { .. })) {
                let slot = self.svc.env.find(&self.environment, "linux.deny_path").unwrap();
                // A second carrier can already have resumed this exact job.
                match self.svc.env.invoke(&self.context, &self.environment, slot, vec![Value::Object(id)]) {
                    Ok(CallOutcome::Returned(_)) | Err(iface_kernel::CallError::InvalidArguments) => (),
                    other => panic!("denying pending path: {other:?}"),
                }
            }
        }
    }

    fn result(&self, id: &ObjectId) -> (i64, ObjectId) {
        let values = self.call("linux.result", vec![Value::Object(id.clone())]);
        let [Value::I64(code), Value::Object(output)] = values.as_slice() else { panic!("linux.result shape") };
        (*code, output.clone())
    }

    fn launch_with(&self, program: String, argv: &[&str], closed_paths: bool) -> ObjectId {
        self.start_program(&self.environment, &program, argv, &["PATH=/bin", "LC_ALL=C"], closed_paths)
    }
    fn finish_run(&self, id: &ObjectId, agent: &ObjectId, hash: &str, trace: RunTrace) -> Run {
        let (code, output) = self.result(id);
        let bytes = self.svc.objects.read(&output, None).unwrap().data.bytes;
        let record = json!({
            "program_sha256": hash, "activity": id.to_string(), "agent": agent.to_string(),
            "output": output.to_string(), "exit_code": code, "stdout": String::from_utf8_lossy(&bytes),
            "ring": 3, "counts": trace.counts, "wait": trace.wait, "bound": trace.bound,
            "retry": trace.retry
        });
        if code != 0 {
            self.line(&record.to_string());
        }
        assert_eq!(code, 0);
        Run {
            bytes,
            missing: trace.missing,
            record,
        }
    }
    // A fixture yields after its observable operation, before the next syscall.
    // Inspect the dispatcher's per-activity records without reading a running process.
    fn until_syscall(&self, id: &ObjectId, record: &str, limit: usize) {
        for _ in 0..limit {
            let batch = self.svc.measure.drain((self.svc.cpu)(), 2048);
            if batch.records.iter().any(|r| r.activity.as_ref() == Some(id) && r.kind == record) {
                return;
            }
            assert!(!matches!(self.svc.activities.get(id).unwrap().state, State::Ended(_)), "process exited before {record}");
            let claim = self.svc.activities.next((self.svc.cpu)()).expect("runnable process");
            self.svc.activities.execute(&claim).unwrap();
        }
        panic!("process did not reach {record}");
    }

    fn fill_file(
        &self,
        id: &ObjectId,
        name: &str,
        path: &str,
        resume: &ResumeState,
        trace: &mut RunTrace,
    ) {
        assert!(
            !trace.missing.iter().any(|p| p == path),
            "repeated unresolved open {path}"
        );
        trace.missing.push(path.into());
        match path {
            "/late" | "/declared-on-demand" => {
                self.file(name, path, b"Y");
            }
            "/data/ready.txt" => {
                let ResumeState::Linux { pc, .. } = resume else {
                    panic!("Linux wait registers")
                };
                trace.wait = json!({"path":path,"activity":id.to_string(),"pc":format!("{pc:x}")});
                let file = self.file(name, path, b"ready\n");
                let data = self.svc.objects.read(&file, None).unwrap().data.bytes;
                trace.bound = json!({"path":path,"bytes":String::from_utf8(data).unwrap()});
                trace.retry = json!({"activity":id.to_string(),"path":path});
            }
            _ => {
                self.call("linux.deny_path", vec![Value::Object(id.clone())]);
            }
        }
    }
    fn drive(&self, id: ObjectId) -> Run {
        let mut trace = RunTrace::default();
        let start = self.svc.activities.get(&id).unwrap().start;
        let Entry::Elf { image, .. } = self.svc.programs.read(&start.program).unwrap().entry else {
            panic!("Linux entry")
        };
        let hash = image
            .0
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        for _ in 0..8192 {
            let activity = self.svc.activities.get(&id).unwrap();
            assert_eq!(activity.start.agent, self.context.agent);
            match activity.state {
                State::Ready
                | State::Waiting(WaitCondition::Activity(_) | WaitCondition::Event { .. }) => {
                    let running = self
                        .svc
                        .activities
                        .next((self.svc.cpu)())
                        .expect("runnable Linux process");
                    assert_eq!(running.start.agent, self.context.agent);
                    self.svc.activities.execute(&running).unwrap();
                }
                State::Waiting(WaitCondition::Binding {
                    ref environment,
                    ref name,
                }) => {
                    assert_eq!(environment, &self.environment);
                    let events = self.events.drain(&self.context.agent, Delivery::Inbox, 32);
                    let ev = events
                        .iter()
                        .find(|e| e.kind == "environment.missing" && e.related.contains(&id))
                        .expect("published environment.missing");
                    if name == "clock" {
                        let ResumeState::Linux { registers, .. } = &activity.resume else {
                            panic!("missing syscall continuation");
                        };
                        assert_eq!(registers.first(), Some(&CALL));
                        let slot = self.svc.env.find(environment, name).unwrap();
                        self.svc
                            .env
                            .bind(
                                environment,
                                slot,
                                Target::Interface(Interface {
                                    signature: Signature::new(vec![], vec![ValueType::U64]),
                                    implementor: Implementor::Kernel { name: "clock.now".into() },
                                }),
                            )
                            .unwrap();
                        trace.missing.push(name.clone());
                        continue;
                    }
                    let Some(Value::Text(path)) = ev
                        .attributes
                        .iter()
                        .find(|a| a.name == "path")
                        .map(|a| &a.value)
                    else {
                        panic!("missing path metadata")
                    };
                    self.line(&format!(
                        "event={} path={path} activity={}",
                        ev.kind,
                        id.to_string()
                    ));
                    self.fill_file(&id, name, path, &activity.resume, &mut trace);
                }
                State::Ended(_) => return self.finish_run(&id, &start.agent, &hash, trace),
                state => panic!("unexpected Linux state {state:?}"),
            }
            loop {
                let records = self.svc.measure.drain((self.svc.cpu)(), 128).records;
                for m in &records {
                    if m.activity.as_ref() == Some(&id) && !trace.retry.is_null() {
                        match m.kind {
                            "linux.open_retry.pc" => {
                                trace.retry["pc"] = json!(format!("{:x}", m.value))
                            }
                            "linux.open_retry.fd" => trace.retry["fd"] = json!(m.value),
                            _ => {}
                        }
                    }
                    if m.kind.starts_with("linux.") && !m.kind.ends_with(".ns") {
                        *trace.counts.entry(m.kind.into()).or_default() += m.value;
                    }
                }
                if records.len() < 128 {
                    break;
                }
            }
        }
        panic!("Linux activity did not finish")
    }
    fn from_boot(&self, r: &Registry) -> bool {
        let files = r.require::<Arc<dyn BootFiles>>();
        let Some(image) = files.get("program") else {
            return false;
        };
        let mut output = None;
        if let Some(data) = files.get("input") {
            self.file("input", "/data/input.csv", data);
        }
        if let Some(data) = files.get("script") {
            self.file("script", "/data/applets.sh", data);
        }
        if self.name == "linux-libc" {
            output = Some(self.file("means", "/data/means.csv", &[0; 256]));
        }
        let args = r
            .require::<Arc<dyn BootConfig>>()
            .get("PROGRAM_ARGV")
            .unwrap_or(self.name)
            .split_ascii_whitespace()
            .collect::<Vec<_>>();
        let version = self.import(image);
        let mut run = self.run(version.id.to_string(), &args);
        if let Some(id) = output {
            let data = self.svc.objects.read(&id, None).unwrap().data.bytes;
            let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
            run.record["files"] =
                json!({"/data/means.csv":core::str::from_utf8(&data[..end]).unwrap()});
        }
        self.line(&run.record.to_string());
        true
    }
    fn done(self) {
        self.svc
            .activities
            .finish(&self.context.activity, EndState::Completed(None))
            .unwrap();
        self.line("ok");
    }
}

fn hello(r: &Registry) {
    let s = Scene::stepped(r, "linux-hello");
    if s.from_boot(r) {
        s.done();
        return;
    }
    s.file("hello", "/bin/hello", HELLO);
    assert_eq!(
        s.run("/bin/hello".into(), &["hello"]).bytes,
        b"hello, linux\n"
    );
    let pie = s.import(PIE);
    assert_eq!(
        s.run(pie.id.to_string(), &["hello-pie"]).bytes,
        b"hello, linux\n"
    );
    let revision = s.import(BUSYBOX);
    let input = s
        .svc
        .objects
        .create(
            REGION,
            ObjectData {
                bytes: br#"{"argv":["sh","-c","echo \"$FROM_INPUT\""],"envp":["FROM_INPUT=program.run"]}"#
                    .to_vec(),
                references: vec![],
            },
        )
        .unwrap();
    let id = s
        .svc
        .programs
        .run(&s.context, &revision, &s.environment, Some(&input.id))
        .unwrap();
    let activity = s.svc.activities.get(&id).unwrap();
    assert_eq!(activity.start.program, revision);
    assert_eq!(activity.start.input.as_ref(), Some(&input.id));
    assert_eq!(activity.start.parent.as_ref(), Some(&s.context.activity));
    assert_eq!(s.drive(id).bytes, b"program.run\n");
    s.line("program.run argv/envp=ok");
    s.done();
}
