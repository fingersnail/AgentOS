use super::{MountedAgent, RunMode, err, invoke, join};
use agent_assembly::Registry;
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use iface_activity::EndState;
use iface_environment::Builtins;
use iface_kernel::{Call, CallContext, Value};
use iface_object::{ObjectId, Objects};
use iface_stream::ProgramStreams;

pub(super) fn run(
    r: &Registry,
    agent: &MountedAgent,
    source: &[u8],
) -> Result<(i64, Vec<u8>), String> {
    let env = &agent.environment;
    let streams = r.require::<Arc<dyn ProgramStreams>>();
    let text = core::str::from_utf8(source).map_err(err)?;
    let fragment = streams
        .submit_for_agent(&agent.owner, text, env)
        .map_err(err)?;
    if !fragment.exits.is_empty() {
        return Err("standalone stream entries must return with ret".into());
    }
    let flow = streams.create(fragment.hash, env).map_err(err)?;
    let call = Call {
        name: "stream.start".into(),
        arguments: vec![Value::Object(flow), Value::Object(env.clone())],
    };
    join::run(
        r,
        &agent.owner,
        None,
        env,
        call,
        RunMode::Standalone,
        result,
    )
}

fn result(
    builtins: &dyn Builtins,
    _: &dyn Objects,
    caller: &CallContext,
    child: &ObjectId,
    end: &EndState,
) -> Result<(i64, Vec<u8>), String> {
    match end {
        EndState::Completed(_) => {}
        EndState::Failed(reason) => return Err(reason.clone()),
        EndState::Cancelled => return Err("stream was cancelled".into()),
    }
    let result = invoke(
        builtins,
        caller,
        "stream.frame.read",
        vec![Value::Object(child.clone())],
    )?;
    let [Value::Bytes(frame)] = result.as_slice() else {
        return Err("invalid stream.frame.read response".into());
    };
    let word = frame
        .first_chunk::<8>()
        .ok_or("missing stream return register")?;
    Ok((
        0,
        format!("run-program: r8={}", u64::from_le_bytes(*word)).into_bytes(),
    ))
}
