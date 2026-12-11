//! The echo scenario has its own ready queue. The boot thread supplies wait_for_carriers.
//! Bare metal uses agent_base::carriers::run_until_idle. Synchronous host carriers may use an empty closure.

use agent_runtime::{AgentSpec, Runtime, RuntimeError, console::CONSOLE_WRITE};
use iface_kernel::AGENT_SEND as SEND;
use agent_base::sync::ThreadLock;
use alloc::{boxed::Box, format, string::String, sync::Arc, vec, vec::Vec};
use iface_activity::{Activities, State};
use iface_event::MESSAGE_KIND;
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::{Call, Value};
use iface_object::ObjectId;
use iface_platform::{Carriers, CpuId, Locked};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;

enum Echo {
    Reply(ObjectId),
    Print(String),
}
impl Harness for Echo {
    fn step(&self, input: Input) -> Result<Step, String> {
        let [event] = &input.events[..] else {
            return Err("expected one wake event".into());
        };
        if event.kind != MESSAGE_KIND || !event.related.contains(&input.caller.agent) {
            return Err("wrong echo recipient".into());
        }
        let call = match self {
            Echo::Reply(b) => Call {
                name: SEND.into(),
                arguments: vec![Value::Object(b.clone()), event.content.clone()],
            },
            Echo::Print(expected) => {
                let Value::Text(text) = &event.content else {
                    return Err("expected text".into());
                };
                if text != expected {
                    return Err("echo payload mismatch".into());
                }
                Call {
                    name: CONSOLE_WRITE.into(),
                    arguments: vec![Value::Text(format!("{text}\n"))],
                }
            }
        };
        Ok(Step {
            calls: vec![call],
            continuation: Continuation::Finished,
        })
    }
}

pub struct Scenario<'a> {
    pub activities: Arc<dyn Activities>,
    pub programs: &'a dyn Programs,
    pub context: ObjectId,
    pub environment: ObjectId,
    pub carriers: &'a dyn Carriers,
    pub cpu: CpuId,
    pub serial: &'a dyn SerialDevice,
    pub payload: &'a str,
}

pub fn run(
    runtime: &Arc<Runtime>,
    scene: Scenario<'_>,
    mut wait_for_carriers: impl FnMut(),
) -> Result<(), RuntimeError> {
    let create = |name: &str, call: &str, harness: Echo| {
        let program = scene.programs.register(Program {
            entry: Entry::Builtin(name.into()),
            interfaces: vec![call.into()],
            origin: None,
            previous: None,
        })?;
        runtime.register_harness(&program, Arc::new(harness))?;
        runtime.create(AgentSpec {
            program,
            context: scene.context.clone(),
            environment: scene.environment.clone(),
            private: Vec::new(),
        })
    };
    let b = create(
        "echo.print",
        CONSOLE_WRITE,
        Echo::Print(scene.payload.into()),
    )?;
    let a = create("echo.reply", SEND, Echo::Reply(b.clone()))?;
    if runtime.active_count(&a) != 0
        || runtime.active_count(&b) != 0
        || runtime.wake_one()?.is_some()
    {
        return Err(RuntimeError::Failed("agents did not start asleep".into()));
    }
    runtime.send(
        &scene.environment,
        &a,
        None,
        Value::Text(scene.payload.into()),
    )?;
    for owner in [&a, &b] {
        let id = runtime.wake_one()?.ok_or(RuntimeError::UnknownActivation)?;
        if scene.activities.get(&id)?.start.agent != *owner {
            return Err(RuntimeError::Failed("wrong echo activation".into()));
        }
        // The scheduler may have finished this activation before admission returned.
        // Standalone hosts that supply their own carriers still drive the ready queue.
        wait_for_carriers();
        if scene.activities.get(&id)?.state == State::Ready {
            let result = Arc::new(ThreadLock::new(None));
            let slot = result.clone();
            let host = runtime.clone();
            let expected = id.clone();
            let cpu = scene.cpu;
            let activities = scene.activities.clone();
            scene.carriers.dispatch(
                cpu,
                Box::new(move || {
                    let outcome = match activities.next(cpu) {
                        Some(activity) if activity.id == expected => host.run_step(&activity.id),
                        None => Ok(()),
                        Some(_) => Err(RuntimeError::Failed(
                            "unexpected activity on echo carrier".into(),
                        )),
                    };
                    slot.with(|s| *s = Some(outcome));
                }),
            )?;
            wait_for_carriers();
            result.with(Option::take).ok_or(RuntimeError::Busy)??;
        }
        if runtime.active_count(owner) != 0 {
            return Err(RuntimeError::Failed("echo activity did not finish".into()));
        }
    }
    if runtime.wake_one()?.is_some() {
        return Err(RuntimeError::Failed("duplicate echo wake".into()));
    }
    scene
        .serial
        .write(b"smoke: ok\n")
        .map_err(|e| RuntimeError::Failed(format!("serial: {e:?}")))
}
