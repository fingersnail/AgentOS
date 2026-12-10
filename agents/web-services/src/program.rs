//! Launch user-supplied native streams and Linux executables from the boot volume.
mod join;
mod stream;
use crate::{err, mount::MountedAgent};
use agent_assembly::Registry;
use alloc::string::ToString;
use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, EndState, ResumeState, Start};
use iface_environment::{Builtins, Environments, FileEntry, Region, Target, TargetKind};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::{Call, CallContext, CallOutcome, Value};
use iface_object::{ObjectData, ObjectId, Objects};
use iface_platform::BootFiles;
use iface_serial::SerialDevice;
pub(super) use join::install;
use serde::Deserialize;
use serde_json::json;

struct Owner;

impl Harness for Owner {
    fn step(&self, _: Input) -> Result<Step, String> {
        Ok(Step {
            calls: Vec::new(),
            continuation: Continuation::Finished,
        })
    }
}

pub fn mount(r: &Registry, name: &str) -> Result<MountedAgent, String> {
    MountedAgent::attach(r, name, Arc::new(Owner), |_| String::new())
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    Linux,
    Stream,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Launch {
    kind: Kind,
    regions: BTreeMap<String, String>,
    argv: Vec<String>,
    env: Vec<String>,
    files: BTreeMap<String, String>,
}

pub fn bind_input(
    e: &dyn Environments,
    env: &ObjectId,
    path: &str,
    region: Region,
) -> Result<(), String> {
    let slot = match e.lookup_file(env, path).map_err(err)? {
        FileEntry::File(binding) => binding.slot,
        FileEntry::Directory => return Err(format!("input path is a directory: {path}")),
        FileEntry::Absent => e
            .declare(env, path, TargetKind::Region, Some(path))
            .map_err(err)?,
    };
    e.bind(env, slot, Target::Region(region)).map_err(err)
}
pub fn input_region(objects: &dyn Objects, bytes: impl Into<Vec<u8>>) -> Result<Region, String> {
    let bytes = bytes.into();
    let length = bytes.len() as u64;
    let id = objects
        .create(
            "environment-region",
            ObjectData {
                bytes,
                references: vec![],
            },
        )
        .map_err(err)?
        .id;
    Ok(Region {
        object: id,
        length,
        offset: 0,
    })
}

fn invoke(
    builtins: &dyn Builtins,
    caller: &CallContext,
    name: &str,
    arguments: Vec<Value>,
) -> Result<Vec<Value>, String> {
    match builtins
        .invoke(
            caller,
            Call {
                name: name.into(),
                arguments,
            },
        )
        .map_err(err)?
    {
        CallOutcome::Returned(v) => Ok(v),
        _ => Err(format!("deferred {name}")),
    }
}

#[derive(Clone, Copy)]
pub enum RunMode {
    Standalone,
    Session { timeout_ns: u64 },
}

/// Launch on behalf of an existing caller, retaining its ownership and cancellation subtree.
pub fn execute(
    r: &Registry,
    c: &CallContext,
    environment: &ObjectId,
    executable: &str,
    argv: &[&str],
    envp: &[&str],
    mode: RunMode,
) -> Result<(i64, Vec<u8>), String> {
    linux(
        r,
        &c.agent,
        Some(&c.activity),
        environment,
        executable,
        argv,
        envp,
        mode,
    )
}

/// Boot and file-check callers have no enclosing activity to keep running during the join.
pub fn execute_program(
    r: &Registry,
    agent: &MountedAgent,
    executable: &str,
    argv: &[&str],
    envp: &[&str],
    mode: RunMode,
) -> Result<(i64, Vec<u8>), String> {
    linux(
        r,
        &agent.owner,
        None,
        &agent.environment,
        executable,
        argv,
        envp,
        mode,
    )
}

fn linux(
    r: &Registry,
    owner: &ObjectId,
    parent: Option<&ObjectId>,
    environment: &ObjectId,
    executable: &str,
    argv: &[&str],
    envp: &[&str],
    mode: RunMode,
) -> Result<(i64, Vec<u8>), String> {
    let call = Call {
        name: "linux.run".into(),
        arguments: vec![
            Value::Object(environment.clone()),
            Value::Text(executable.into()),
            Value::Text(json!(argv).to_string()),
            Value::Text(json!(envp).to_string()),
            Value::Bool(matches!(mode, RunMode::Standalone)),
        ],
    };
    join::run(r, owner, parent, environment, call, mode, linux_result)
}

fn linux_result(
    builtins: &dyn Builtins,
    objects: &dyn Objects,
    c: &CallContext,
    id: &ObjectId,
    _: &EndState,
) -> Result<(i64, Vec<u8>), String> {
    let result = invoke(builtins, c, "linux.result", vec![Value::Object(id.clone())])?;
    let [Value::I64(code), Value::Object(output)] = result.as_slice() else {
        return Err("invalid linux.result response".into());
    };
    let bytes = objects.read(output, None).map_err(err)?.data.bytes;
    Ok((*code, bytes))
}

pub fn controller(a: &dyn Activities, m: &MountedAgent) -> Result<ObjectId, String> {
    let (controller, claim) = a
        .create_on_carrier(
            Start {
                agent: m.owner.clone(),
                program: m.program.clone(),
                environment: m.environment.clone(),
                input: None,
                cause: None,
                parent: None,
                resume: ResumeState::System {
                    step: 0,
                    saved: vec![],
                },
            },
            0,
        )
        .map_err(err)?;
    if claim.is_none() {
        a.cancel(&controller).map_err(err)?;
        return Err("program controller could not acquire its carrier".into());
    }
    Ok(controller)
}

fn launch(r: &Registry) -> Result<(i64, Vec<u8>), String> {
    let files = r.require::<Arc<dyn BootFiles>>();
    let launch: Launch = files
        .get("launch.json")
        .map(serde_json::from_slice)
        .transpose()
        .map_err(err)?
        .unwrap_or_default();
    if launch
        .argv
        .iter()
        .chain(&launch.env)
        .any(|s| s.contains('\0'))
    {
        return Err("arguments and environment entries must be NUL-free".into());
    }
    let image = files.get("program").ok_or("missing boot file: program")?;
    let m = mount(r, "run-program")?;
    let env = r.require::<Arc<dyn Environments>>().as_ref();
    let objects = r.require::<Arc<dyn Objects>>().as_ref();
    for (path, name) in &launch.files {
        if !path.starts_with('/')
            || path.contains('\0')
            || path == "/program"
            || path.starts_with("/program/")
            || path[1..]
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(format!("invalid input path: {path}"));
        }
        let data = files
            .get(name)
            .ok_or_else(|| format!("missing boot file: {name}"))?;
        bind_input(env, &m.environment, path, input_region(objects, data)?)?;
    }
    match launch.kind {
        Kind::Linux => {
            if !launch.regions.is_empty() {
                return Err("named regions require a stream program".into());
            }
            bind_input(
                env,
                &m.environment,
                "/program",
                input_region(objects, image)?,
            )?;
        }
        Kind::Stream => {
            if !launch.argv.is_empty() || !launch.env.is_empty() {
                return Err("argv and env require a Linux program".into());
            }
            for (name, file) in launch.regions {
                let data = files
                    .get(&file)
                    .ok_or_else(|| format!("missing boot file: {file}"))?;
                let slot = env
                    .declare(&m.environment, &name, TargetKind::Region, None)
                    .map_err(err)?;
                env.bind(
                    &m.environment,
                    slot,
                    Target::Region(input_region(objects, data)?),
                )
                .map_err(err)?;
            }
        }
    }
    env.boundary(&m.environment).map_err(err)?;
    match launch.kind {
        Kind::Linux => {
            let mut argv: Vec<_> = launch.argv.iter().map(String::as_str).collect();
            if argv.is_empty() {
                argv.push("/program");
            }
            let envp: Vec<_> = launch.env.iter().map(String::as_str).collect();
            execute_program(r, &m, "/program", &argv, &envp, RunMode::Standalone)
        }
        Kind::Stream => stream::run(r, &m, image),
    }
}

pub fn run(r: &Registry) {
    let serial = r.require::<Arc<dyn SerialDevice>>();
    match launch(r) {
        Ok((status, output)) => {
            serial.write(&output).expect("program output");
            serial
                .write(format!("\nrun-program: exit={status}\n").as_bytes())
                .expect("program status");
            #[cfg(target_os = "none")]
            agent_base::machine::exit(status == 0);
        }
        Err(reason) => {
            serial
                .write(format!("run-program: launch error: {reason}\n").as_bytes())
                .expect("launch error");
            #[cfg(target_os = "none")]
            agent_base::machine::exit(false);
        }
    }
}
