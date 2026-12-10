use crate::{EnvironmentComponent, EnvironmentServices, EnvironmentState};
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    format,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use iface_context::Contexts;
use iface_environment::{Builtins, Environments, Parameter, RegionPins, Signature, ValueType};
use iface_event::{Cause, Event};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::{ObjectId, Objects};
use iface_platform::{Clock, Entropy};

type Environment = EnvironmentComponent<ThreadLock<EnvironmentState>>;

struct OperationalCalls {
    environment: Weak<Environment>,
    objects: Arc<dyn Objects>,
    contexts: Arc<dyn Contexts>,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
}
fn failure(e: impl core::fmt::Debug) -> CallError {
    CallError::Failed(format!("{e:?}"))
}
impl KernelInterface for OperationalCalls {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        use Value::*;
        let env = || {
            self.environment
                .upgrade()
                .ok_or(CallError::UnknownInterface)
        };
        let values = match (call.name.as_str(), call.arguments.as_slice()) {
            ("environment.create", []) => {
                vec![Object(env()?.create_for(&caller.agent).map_err(failure)?)]
            }
            ("environment.retain", [Object(environment), Object(region)]) => {
                env()?.retain_region(environment, region).map_err(failure)?;
                Vec::new()
            }
            ("clock.now", []) => vec![U64(self.clock.now_ns())],
            ("object.read", [Object(id)]) => vec![Bytes(
                self.objects.read(id, None).map_err(failure)?.data.bytes,
            )],
            ("context.fork", [Object(id)]) => {
                vec![Object(self.contexts.fork(id).map_err(failure)?)]
            }
            ("event.publish", [Text(kind), Text(body)]) => {
                let id = ObjectId::generate("event", self.entropy.as_ref()).map_err(failure)?;
                return env()?.publish_event(
                    caller,
                    Event {
                        id,
                        kind: kind.clone(),
                        source: caller.agent.clone(),
                        related: vec![caller.activity.clone()],
                        time_ns: self.clock.now_ns(),
                        cause: Some(Cause::Activity(caller.activity.clone())),
                        attributes: Vec::new(),
                        content: Text(body.clone()),
                    },
                );
            }
            _ => return Err(CallError::InvalidArguments),
        };
        Ok(CallOutcome::Returned(values))
    }
}

fn signature(args: &[ValueType], returns: &[ValueType]) -> Signature {
    Signature {
        parameters: args
            .iter()
            .enumerate()
            .map(|(i, kind)| Parameter {
                name: format!("arg{i}"),
                kind: *kind,
            })
            .collect(),
        returns: returns.to_vec(),
    }
}

// clock.now is the numeric operational call registered with the word ABI.
impl iface_environment::WordBuiltin for OperationalCalls {
    fn native_word(&self) -> Option<iface_environment::NativeWord> {
        self.clock.tsc_parameters().map(iface_environment::NativeWord::MonotonicClock)
    }

    fn invoke_words(
        &self,
        _: &ObjectId,
        _: &ObjectId,
        args: &[u64],
        results: &mut [u64],
    ) -> Result<(), CallError> {
        let ([], [time]) = (args, results) else {
            return Err(CallError::InvalidArguments);
        };
        *time = self.clock.now_ns();
        Ok(())
    }
}

pub fn install(r: &mut Registry) {
    let services = EnvironmentServices {
        objects: Arc::clone(r.require()),
        store: Arc::clone(r.require()),
        events: Arc::clone(r.require()),
        activities: Arc::clone(r.require()),
        kernel: Arc::clone(r.require()),
        clock: Arc::clone(r.require()),
        entropy: Arc::clone(r.require()),
    };
    let mut env =
        EnvironmentComponent::register(services, ThreadLock::new).expect("install environments");
    if let Some(utc) = r.get::<Arc<dyn iface_platform::UtcClock>>() {
        env = env.with_file_clock(&**utc);
    }
    if let Some(metrics) = r.get::<Arc<dyn iface_measure::Measurements>>() {
        env = env.with_measurements(
            metrics.clone(),
            r.get::<fn() -> u32>().copied().unwrap_or(|| 0),
        );
    }
    let env = Arc::new(env);
    if let Some(bind) = r.get::<iface_event::BindPublicationWait>() {
        let wait: Arc<dyn iface_event::ActivityPublicationWait> = env.clone();
        bind(Arc::downgrade(&wait));
    }
    env.watch_deletions().expect("track backing deletions");
    type Attach = Arc<dyn Fn(Arc<dyn Environments>) + Send + Sync>;
    if let Some(attach) = r.get::<Attach>() {
        attach(env.clone());
    }
    let catalog = env.builtins();
    env.register_tools().expect("register environment tools");
    use ValueType::*;
    let kernel = r.require::<Arc<dyn KernelInterface>>().clone();
    for (name, args, ret) in [
        (
            "agent.create",
            &[Object, U64, Object, Object][..],
            &[Object][..],
        ),
        ("agent.delete", &[Object], &[]),
        (iface_kernel::AGENT_FORK, &[Object], &[Object]),
        ("agent.send", &[Object, Text], &[Object]),
        ("console.write", &[Text], &[]),
    ] {
        catalog
            .register_call(name, signature(args, ret), kernel.clone())
            .expect("register kernel name");
    }
    let calls = Arc::new(OperationalCalls {
        environment: Arc::downgrade(&env),
        objects: Arc::clone(r.require()),
        contexts: Arc::clone(r.require()),
        clock: Arc::clone(r.require()),
        entropy: Arc::clone(r.require()),
    });
    catalog
        .register_word_call(
            "clock.now",
            signature(&[], &[U64]),

            calls.clone(),
        )
        .expect("register clock.now");
    for (name, args, ret) in [
        ("environment.create", &[][..], &[Object][..]),
        ("environment.retain", &[Object, Object], &[]),
        ("object.read", &[Object], &[Bytes]),
        ("context.fork", &[Object], &[Object]),
        ("event.publish", &[Text, Text], &[Object]),
    ] {
        catalog
            .register_call(name, signature(args, ret), calls.clone())
            .expect("register environment name");
    }
    r.provide::<Arc<dyn Environments>>(env.clone());
    r.provide::<Arc<dyn RegionPins>>(env);
    r.provide::<Arc<dyn Builtins>>(catalog);
}
