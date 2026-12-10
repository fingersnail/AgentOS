use iface_platform::MechanismSwitches;

#[derive(Clone, Copy)]
pub(super) struct Mechanisms {
    pub indexed: bool,
    pub coalesce: bool,
    pub swap: bool,
    pub wait: bool,
    pub share: bool,
}

impl Mechanisms {
    pub(super) fn register(switches: Option<&dyn MechanismSwitches>) -> Self {
        let enabled =
            |name| switches.is_none_or(|s| s.register(name, true).expect("register mechanism"));
        Self {
            indexed: enabled(iface_platform::parameters::SUBSCRIPTION_INDEX),
            coalesce: enabled(iface_platform::parameters::EVENT_COALESCE),
            swap: enabled(iface_platform::parameters::SWAP),
            wait: enabled(iface_platform::parameters::WAIT_SCHED),
            share: enabled(iface_platform::parameters::CONTEXT_SHARING),
        }
    }
}
