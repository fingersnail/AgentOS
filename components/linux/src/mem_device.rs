//! Linux memory character devices (major 1) exported as environment interfaces.
use super::{CallSpec, Entropy, Sys, ValueType};
use alloc::sync::Arc;
use iface_environment::{Implementor, Interface};

#[derive(Clone, Copy)]
pub(crate) enum MemDevice {
    Null,
    Random,
    Urandom,
}

/// Chosen when a binding is opened and shared by dup and fork.
#[derive(Clone)]
pub(super) enum OpenIo {
    Discard,
    Entropy(Arc<dyn Entropy>),
}

impl OpenIo {
    pub(super) fn discard(write: bool, mode: u64, len: u64) -> Sys<i64> {
        match (write, mode) {
            (true, 0) | (false, 1) => Err(9),
            (true, _) => Ok(len.min(super::syscall::MAX_RW) as i64),
            (false, _) => Ok(0),
        }
    }
}

impl MemDevice {
    pub(super) fn open(self, entropy: &Arc<dyn Entropy>) -> OpenIo {
        match self {
            Self::Null => OpenIo::Discard,
            Self::Random | Self::Urandom => OpenIo::Entropy(Arc::clone(entropy)),
        }
    }

    pub(super) fn at(path: &str) -> Option<Self> {
        match path {
            "/dev/null" => Some(Self::Null),
            "/dev/random" => Some(Self::Random),
            "/dev/urandom" => Some(Self::Urandom),
            _ => None,
        }
    }

    pub(super) fn from_call(name: &str) -> Option<Self> {
        match name {
            "linux.null" => Some(Self::Null),
            "linux.random" => Some(Self::Random),
            "linux.urandom" => Some(Self::Urandom),
            _ => None,
        }
    }

    pub(super) fn bound(interface: &Interface) -> Option<Self> {
        let Implementor::Kernel { name } = &interface.implementor else {
            return None;
        };
        Self::from_call(name)
    }

    pub(super) fn minor(self) -> u8 {
        match self {
            Self::Null => 3,
            Self::Random => 8,
            Self::Urandom => 9,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Null => "linux.null",
            Self::Random => "linux.random",
            Self::Urandom => "linux.urandom",
        }
    }

    pub(super) fn spec(self) -> CallSpec {
        CallSpec {
            name: self.name(),
            parameters: &[("length", ValueType::U64, "Maximum number of bytes to read")],
            returns: &[ValueType::Bytes],
            description: match self {
                Self::Null => "Read empty device, always return zero bytes.",
                _ => "Read random bytes from the platform entropy service, up to 64 KiB at a time.",
            },
        }
    }
}
