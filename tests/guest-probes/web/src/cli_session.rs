//! Run a model-driven command-line session and verify its published files.
use crate::err;
use web_agent_assembly::{Dispatch, MountedAgent, program::{RunMode, bind_input, execute_program, input_region}};
#[cfg(any(test, feature = "scenarios"))]
use web_agent_assembly::program::{self, controller};
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
#[cfg(any(test, feature = "scenarios"))]
use iface_activity::{Activities, EndState};
use iface_context::{Contexts, Segment, SegmentKind};
#[cfg(any(test, feature = "scenarios"))]
use iface_environment::Builtins;
use iface_environment::{Environments, Target};
use iface_harness::HarnessHost;
use iface_kernel::{CallContext, Value};
#[cfg(feature = "scenarios")]
mod measurements;
use iface_model::{ModelControl, TransportSecurity};
use iface_object::{ObjectId, Objects};
use iface_platform::{BootFiles, Clock, Locked};
use iface_serial::SerialDevice;
use model_harness::{Config, ModelHarness, Notice, Observer, Services, cli::SPECS};
use serde::Deserialize;
use serde_json::{Value as Json, json};

#[derive(Deserialize)]
struct Case {
    task: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(default)]
    real: bool,
}
struct Monitor {
    clock: Arc<dyn Clock>,
    events: ThreadLock<Vec<Json>>,
    done: ThreadLock<Option<Result<(), String>>>,
}
impl Observer for Monitor {
    fn observe(&self, _: &CallContext, _: &ObjectId, notice: Notice<'_>) -> Result<(), String> {
        let ns = self.clock.now_ns();
        let row = match notice {
            Notice::Request { id, round, .. } => {
                json!({"kind":"request","round":round,"request":id.to_string()})
            }
            Notice::Call { id, name, .. } => json!({"kind":"call","id":id,"tool":name}),
            Notice::Result {
                id,
                name,
                success,
                text,
                ..
            } => {
                let v: Json = serde_json::from_str(text).unwrap_or(Json::Null);
                let preview = matches!(name, "shell_run" | "shell_output")
                    .then(|| v["text"].as_str())
                    .flatten()
                    .map(|s| s.chars().take(256).collect::<String>());
                json!({"kind":"result","id":id,"tool":name,"success":success,"state":v["state"],"activity":v["activity"],"missing":v["missing"],"code":v["exit_code"],"path":v["path"],"command_preview":preview})
            }
            Notice::Finished(_) => {
                self.done.with(|d| *d = Some(Ok(())));
                json!({"kind":"finished"})
            }
            Notice::Failed(reason) => {
                self.done.with(|d| *d = Some(Err(reason.into())));
                json!({"kind":"failed"})
            }
        };
        self.events.with(|events| {
            let mut row = row;
            row["ns"] = json!(ns);
            events.push(row);
        });
        Ok(())
    }
}
fn log(r: &Registry, v: Json) -> Result<(), String> {
    r.require::<Arc<dyn SerialDevice>>()
        .write(format!("cli {v}\n").as_bytes())
        .map_err(err)
}
// Read via a fresh Linux process on both boots. The shell may have truncated a
// region to less than its allocated capacity. Publish only its measured file extent.
fn output_file(
    r: &Registry,
    m: &MountedAgent,
    path: &str,
) -> Result<Vec<u8>, String> {
    let e = r.require::<Arc<dyn Environments>>();
    let entry = e
        .file_view(&m.environment)
        .map_err(err)?
        .into_iter()
        .find(|b| b.path.as_deref() == Some(path))
        .ok_or_else(|| format!("absent output {path}"))?;
    let Target::Region(mut region) = entry.target else {
        return Err(format!("unbound output {path}"));
    };
    let (code, bytes) = check_command(r, m, &["busybox", "cat", path])?;
    if code != 0 {
        return Err(format!("read failed: {path}"));
    }
    if region.length != bytes.len() as u64 {
        region.length = bytes.len() as u64;
        e.bind(&m.environment, entry.slot, Target::Region(region))
            .map_err(err)?;
    }
    Ok(bytes)
}

/// Execute the independent check in the guest, with the worker's file view.
pub(super) fn check_command(
    r: &Registry,
    agent: &MountedAgent,
    argv: &[&str],
) -> Result<(i64, Vec<u8>), String> {
    execute_program(
        r, agent, "/bin/busybox", argv,
        &["PATH=/bin", "LC_ALL=C"], RunMode::Session { timeout_ns: 10_000_000_000 },
    )
}

fn report(r: &Registry, m: &MountedAgent, case: &Case) -> Result<(), String> {
    let contexts = r.require::<Arc<dyn Contexts>>();
    let mut sealed = Vec::new();
    let mut tool_segments = 0;
    let snapshot = contexts.snapshot_pinned(&m.context).map_err(err)?;
    for s in &snapshot.segments {
        if let Segment::Sealed { hash, kind } = s.segment {
            let body = contexts.read_sealed(hash).map_err(err)?;
            if body.body.kind != kind {
                return Err("context kind mismatch".into());
            }
            tool_segments += usize::from(kind == SegmentKind::Tool);
            sealed.push(hash.to_string());
        }
    }
    drop(snapshot);
    #[cfg(feature = "scenarios")]
    if tool_segments == 0 {
        return Err("context has no tool results".into());
    }
    let mut files = BTreeMap::new();
    for path in &case.outputs {
        files.insert(path, output_file(r, m, path)?);
    }
    log(
        r,
        json!({"kind":"volume","context":m.context.to_string(),"sealed":sealed,"tool_segments":tool_segments,"files":files}),
    )
}
pub(super) fn run(r: &Registry) {
    if let Err(reason) = session(r) {
        if !r.get::<TransportSecurity>().is_some_and(|transport| transport.authenticated) {
            let _ = log(r, json!({"kind":"error","reason":reason}));
        }
        panic!("harness-cli session failed");
    }
}

/// The offline judge gets only the exported files, public inputs and fixed
/// argument arrays. It mounts a separate disk and has no model configuration.
#[cfg(any(test, feature = "scenarios"))]
pub(super) fn worker_file_check(r: &Registry) {
    #[derive(Deserialize)]
    struct Check {
        paths: Vec<String>,
        argv: Vec<Vec<String>>,
    }
    let run = || -> Result<(), String> {
        let boot = r.require::<Arc<dyn BootFiles>>();
        let spec: Check =
            serde_json::from_slice(boot.get("checks").ok_or("missing checks")?).map_err(err)?;
        let m = program::mount(r, "worker-file-check")?;
        let env = r.require::<Arc<dyn Environments>>().as_ref();
        let objects = r.require::<Arc<dyn Objects>>().as_ref();
        let a = r.require::<Arc<dyn Activities>>();
        let controller = controller(a.as_ref(), &m)?;
        let ctx = CallContext {
            agent: m.owner.clone(),
            activity: controller.clone(),
        };
        let mounted = web_agent_assembly::mount_tools(
            r.require::<Arc<dyn Builtins>>().as_ref(),
            &ctx,
            env,
            &m.environment,
        );
        let end = match &mounted {
            Ok(_) => EndState::Completed(None),
            Err(reason) => EndState::Failed(reason.clone()),
        };
        a.finish(&controller, end).map_err(err)?;
        mounted?;
        for (i, path) in spec.paths.iter().enumerate() {
            let file = boot.get(&format!("f{i}")).ok_or("missing exported file")?;
            bind_input(env, &m.environment, path, input_region(objects, file)?)?;
        }
        env.boundary(&m.environment).map_err(err)?;
        for (i, argv) in spec.argv.iter().enumerate() {
            let args: Vec<_> = argv.iter().map(String::as_str).collect();
            let (exit, stdout) = check_command(r, &m, &args)?;
            let row = json!({"index":i,"exit":exit,"stdout":stdout});
            r.require::<Arc<dyn SerialDevice>>()
                .write(format!("worker check {row}\n").as_bytes())
                .map_err(err)?;
        }
        r.require::<Arc<dyn SerialDevice>>()
            .write(b"worker-file-check: ok\n")
            .map_err(err)
    };
    run().expect("offline file checks");
}
fn session(r: &Registry) -> Result<(), String> {
    let boot = r.require::<Arc<dyn BootFiles>>();
    let case: Case =
        serde_json::from_slice(boot.get("case").ok_or("missing case")?).map_err(err)?;
    let clock = r.require::<Arc<dyn Clock>>();
    let monitor = Arc::new(Monitor {
        clock: clock.clone(),
        events: ThreadLock::new(Vec::new()),
        done: ThreadLock::new(None),
    });
    let env = r.require::<Arc<dyn Environments>>();
    let (model, io) = web_agent_assembly::configured_model(r)?;
    let mut config = Config::new(model);
    config.max_rounds = Some(42);
    config
        .parameters
        .push(("max_tokens".into(), Value::U64(2048)));
    let harness = ModelHarness::new(
        Services {
            activities: Arc::clone(r.require()),
            contexts: Arc::clone(r.require()),
            model: io,
            environments: env.clone(),
        },
        config,
        monitor.clone(),
    )
    .with_objects(Arc::clone(r.require()))
    .with_dispatch(Arc::clone(r.require()));
    let m = MountedAgent::attach(r, "generic.cli", Arc::new(harness), |_| {
        "You work in a local BusyBox environment. Complete the user task using the shell and file tools. /bin/busybox supplies applets. When a result reports missing, use file_bind with the reported path and sufficient capacity, then shell_output with the original activity and wait=true. Inspect exit codes and verify the final file before finishing. Keep responses short.".into()
    })?;
    for b in env.interface_bindings(&m.environment).map_err(err)? {
        if !SPECS.iter().any(|s| s.name == b.binding.name) {
            env.remove(&m.environment, b.binding.slot).map_err(err)?;
        }
    }
    let objects = r.require::<Arc<dyn Objects>>().as_ref();
    let bin = input_region(objects, boot.get("busybox").ok_or("missing BusyBox")?)?;
    for path in ["/bin/busybox", "/bin/sh"] {
        bind_input(env.as_ref(), &m.environment, path, bin.clone())?;
    }
    for (path, v) in &case.files {
        bind_input(
            env.as_ref(),
            &m.environment,
            path,
            input_region(objects, v.as_bytes())?,
        )?;
    }
    env.boundary(&m.environment).map_err(err)?;
    #[cfg(feature = "scenarios")]
    let mut capture = measurements::Capture::start(r, !case.real);
    let start = clock.now_ns();
    r.require::<Arc<dyn HarnessHost>>().send(
        &m.context,
        &m.owner,
        None,
        Value::Bytes(serde_json::to_vec(&json!({"summary":case.task})).map_err(err)?),
    )?;
    let outcome = loop {
        #[cfg(feature = "scenarios")]
        capture.poll();
        if let Some(done) = monitor.done.with(Option::take) {
            break done;
        }
        let deadline_ns = if case.real {
            900_000_000_000
        } else {
            80_000_000_000
        };
        if clock.now_ns().saturating_sub(start) > deadline_ns {
            break Err("model session timed out".into());
        }
        r.require::<Dispatch>().finish()?;
    };
    let elapsed = clock.now_ns() - start;
    #[cfg(feature = "scenarios")]
    capture.report(r, env.as_ref(), &m.environment)?;
    let usage = r.require::<Arc<dyn ModelControl>>().usage(&m.owner);
    for row in monitor.events.with(core::mem::take) {
        log(r, row)?;
    }
    log(
        r,
        json!({"kind":"usage","elapsed_ns":elapsed,"input_tokens":usage.input_tokens,"cached_input_tokens":usage.cached_input_tokens,"output_tokens":usage.output_tokens}),
    )?;
    outcome?;
    report(r, &m, &case)?;
    env.boundary(&m.environment).map_err(err)?;
    env.save(&m.environment).map_err(err)?;
    log(r, json!({"kind":"complete"}))
}
