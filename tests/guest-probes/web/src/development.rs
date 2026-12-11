use agent_model::config::Endpoint;
use iface_platform::BootConfig;

struct Loopback;

impl BootConfig for Loopback {
    fn get(&self, name: &str) -> Option<&str> {
        match name {
            "MODEL_BASE_URL" => Some("http://10.0.2.2:18081/v1"),
            "MODEL_NAME" => Some("mock"),
            _ => None,
        }
    }
}

pub(super) fn endpoint() -> Option<Endpoint> {
    Endpoint::parse(&Loopback).expect("loopback provider settings")
}

#[cfg(any(test, feature = "acceptance", feature = "scenarios"))]
pub(super) fn prepare_environment(r: &mut agent_assembly::Registry) {
    use agent_base::sync::ThreadLock;
    use agent_env::{EnvironmentComponent, EnvironmentServices};
    use alloc::sync::Arc;
    use iface_environment::Environments;

    let standalone = r.get::<Arc<dyn BootConfig>>().is_some_and(|cfg| cfg.get("STANDALONE_ENVIRONMENT") == Some("1"));
    if !standalone || r.get::<Arc<dyn Environments>>().is_some() {
        return;
    }
    let env = EnvironmentComponent::register(
        EnvironmentServices {
            objects: Arc::clone(r.require()),
            store: Arc::clone(r.require()),
            events: Arc::clone(r.require()),
            activities: Arc::clone(r.require()),
            kernel: Arc::clone(r.require()),
            clock: Arc::clone(r.require()),
            entropy: Arc::clone(r.require()),
        },
        ThreadLock::new,
    )
    .expect("install scene environment");
    r.provide::<Arc<dyn Environments>>(Arc::new(env));
}
