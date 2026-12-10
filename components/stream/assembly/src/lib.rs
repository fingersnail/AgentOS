#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
mod retirement;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    format,
    sync::{Arc, Weak},
};
use iface_environment::{Builtins, Signature, ValueType};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface};
use iface_stream::ProgramStreams;
use stream::{Publish, StreamRuntime, StreamServices};

/// The boot image selects an optional observer after platform services are available.
pub struct ExecutionObserver(pub fn(&Registry) -> Option<fn(stream::ExecutionSample<'_>)>);

type Service = stream::InstalledStreamRuntime;
struct Calls(Weak<Service>);
// The Harness carrier accepts this service at assembly. All activity kinds use
// the same dispatch table, including executors installed after this component.
struct CarrierExecutor(Arc<dyn iface_activity::Activities>);
impl iface_harness::ActivityExecutor for CarrierExecutor {
    fn execute(&self, activity: &iface_activity::Activity) -> Result<(), alloc::string::String> {
        self.0.execute(activity)
    }
}
struct Conversation(Arc<dyn iface_display::ConversationOutputs>);
impl KernelInterface for Conversation {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        if call.name != "display.create_conversation" || !call.arguments.is_empty() {
            return Err(CallError::InvalidArguments);
        }
        let id = self
            .0
            .create_conversation()
            .map_err(|e| CallError::Failed(format!("{e:?}")))?;
        Ok(CallOutcome::Returned(alloc::vec![
            iface_kernel::Value::Object(id)
        ]))
    }
}
impl KernelInterface for Calls {
    fn invoke(&self, ctx: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        self.0
            .upgrade()
            .ok_or(CallError::UnknownInterface)?
            .invoke(ctx, call)
    }
}

pub fn install(r: &mut Registry) {
    let mechanisms = r.require::<Arc<dyn iface_platform::MechanismSwitches>>();
    let native = mechanisms
        .register(iface_platform::parameters::NATIVE_STREAM, true)
        .expect("native execution switch");
    let builtins = r.require::<Arc<dyn Builtins>>().clone();
    if let Some(display) = r.get::<Arc<dyn iface_display::ConversationOutputs>>() {
        builtins
            .register_call(
                "display.create_conversation",
                Signature {
                    parameters: alloc::vec![],
                    returns: alloc::vec![ValueType::Object],
                },
                Arc::new(Conversation(display.clone())),
            )
            .expect("register display call");
    }
    let execution_probe = r.get::<ExecutionObserver>().and_then(|select| (select.0)(r));
    let stream = Arc::new(
        StreamRuntime::install(
            StreamServices {
                programs: Arc::clone(r.require()),
                objects: Arc::clone(r.require()),
                store: Arc::clone(r.require()),
                environments: Arc::clone(r.require()),
                pins: Arc::clone(r.require()),
                kernel: builtins.clone(),
                activities: Arc::clone(r.require()),
                events: Arc::clone(r.require()),
                clock: Arc::clone(r.require()),
                entropy: Arc::clone(r.require()),
                measurements: Arc::clone(r.require()),
                retire_publication: retirement::install(),
            },
            *r.require::<Publish>(),
            ThreadLock::new,
        )
        .expect("install program streams")
        .with_resource_owners(Arc::clone(r.require()))
        .with_stored_programs()
        .with_current_cpu(*r.require())
        .with_native_execution(native)
        .with_direct_backend(r.get::<stream::direct::Backend>().copied())
        .with_execution_probe(execution_probe)
        .with_agent_call_observer(r.get::<Arc<dyn iface_activity::AgentCallObserver>>().cloned()),
    );
    let calls = Arc::new(Calls(Arc::downgrade(&stream)));
    let backend = Arc::new(stream::StreamCallBackend(Arc::downgrade(&stream)));
    let activities = r.require::<Arc<dyn iface_activity::Activities>>().clone();
    activities
        .register_category(iface_activity::ExecutorClass::STREAM, backend.clone())
        .expect("register stream executor");
    if r.get::<Arc<dyn iface_harness::ActivityExecutor>>()
        .is_none()
    {
        r.provide::<Arc<dyn iface_harness::ActivityExecutor>>(Arc::new(CarrierExecutor(
            activities,
        )));
    }
    r.require::<Arc<dyn iface_environment::Environments>>()
        .install_stream_calls(backend)
        .expect("install environment stream calls");
    for spec in stream::STREAM_CALLS {
        spec.register(builtins.as_ref(), calls.clone())
            .expect("register stream tool");
    }
    r.provide::<Arc<dyn ProgramStreams>>(stream.clone());
    r.provide(stream);
}
