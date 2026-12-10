//! Bind native implementations at scene startup. Executing Agents retain only
//! the Harness host and the executor for activities acquired on a carrier.
use crate::err;
use agent_assembly::Registry;
use alloc::{boxed::Box, sync::Arc};
use iface_harness::{HarnessHost, Reply};
use iface_kernel::{CallError, CallOutcome};
use iface_object::ObjectId;
use iface_platform::{Carriers, Entropy};

pub(super) fn install(r: &mut Registry, carriers: Arc<dyn Carriers>) {
    r.provide::<Arc<dyn model_harness::ToolDispatch>>(Arc::new(Calls {
        current_cpu: r.get::<fn() -> u32>().copied().unwrap_or(|| 0),
        carriers,
        entropy: Arc::clone(r.require()),
        host: Arc::clone(r.require()),
    }));
}

struct Calls {
    current_cpu: fn() -> u32,
    carriers: Arc<dyn Carriers>,
    entropy: Arc<dyn Entropy>,
    host: Arc<dyn HarnessHost>,
}
impl model_harness::ToolDispatch for Calls {
    fn submit(
        &self,
        activity: &ObjectId,
        operation: model_harness::ToolOperation,
    ) -> Result<CallOutcome, CallError> {
        let request = ObjectId::generate("harness-call", self.entropy.as_ref())
            .map_err(|e| CallError::Failed(err(e)))?;
        let reply = request.clone();
        let activity = activity.clone();
        let host = self.host.clone();
        let current_cpu = self.current_cpu;
        self.carriers
            .dispatch_any(
                (self.current_cpu)(),
                Box::new(move || {
                    if agent_base::timing::active() {
                        agent_base::timing::mark(
                            "tool.carrier",
                            reply.random as u64,
                            u64::from(current_cpu()),
                        );
                    }
                    let _ = host.deliver_reply(
                        &activity,
                        Reply::Interface {
                            request: reply,
                            result: operation(),
                        },
                    );
                }),
            )
            .map_err(|e| CallError::Failed(err(e)))?;
        Ok(CallOutcome::Pending(request))
    }
}
