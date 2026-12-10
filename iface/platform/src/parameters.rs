//! Boot parameter names shared by service installers and the boot image.

pub const SUBSCRIPTION_INDEX: &str = "agentos.subscription_index";
pub const EVENT_COALESCE: &str = "agentos.event_coalesce";
pub const CONTEXT_SHARING: &str = "agentos.context_sharing";
pub const SWAP: &str = "agentos.swap";
pub const WAIT_SCHED: &str = "agentos.wait_sched";
pub const MODEL_IO: &str = "agentos.model_io";
pub const NATIVE_STREAM: &str = "agentos.native_stream";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Profile {
    Cpu,
    Locks,
    Heap,
}

impl Profile {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cpu" => Some(Self::Cpu),
            "locks" => Some(Self::Locks),
            "heap" => Some(Self::Heap),
            _ => None,
        }
    }
}
