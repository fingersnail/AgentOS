//! Per-thread x86-64 stack_t state for signal handlers.
use super::{Process, Sys, u64_field};

const ONSTACK: u32 = 1;
const DISABLE: u32 = 2;
const AUTODISARM: u32 = 1 << 31;
const MIN_SIZE: u64 = 2048;
const SA_ONSTACK: u64 = 0x0800_0000;

#[derive(Clone, Copy)]
pub(crate) struct AltStack {
    base: u64,
    size: u64,
    flags: u32,
}

impl AltStack {
    pub(crate) const DISABLED: Self = Self {
        base: 0,
        size: 0,
        flags: DISABLE,
    };

    fn contains(self, sp: u64) -> bool {
        sp > self.base && sp - self.base <= self.size
    }

    pub(super) fn active(self, sp: u64) -> bool {
        self.flags & AUTODISARM == 0 && self.contains(sp)
    }

    pub(super) fn decode(bytes: &[u8; 24]) -> Sys<Self> {
        let flags = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        match flags & !AUTODISARM {
            DISABLE => Ok(Self {
                flags,
                ..Self::DISABLED
            }),
            0 | ONSTACK => {
                let size = u64_field(bytes, 16);
                if size < MIN_SIZE {
                    return Err(12);
                }
                Ok(Self {
                    base: u64_field(bytes, 0),
                    size,
                    flags,
                })
            }
            _ => Err(22),
        }
    }

    pub(super) fn encode(self, sp: Option<u64>) -> [u8; 24] {
        let flags = match sp {
            None => self.flags,
            Some(_) if self.size == 0 => DISABLE | (self.flags & AUTODISARM),
            Some(sp) => u32::from(self.active(sp)) | (self.flags & AUTODISARM),
        };
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(&self.base.to_le_bytes());
        bytes[8..12].copy_from_slice(&flags.to_le_bytes());
        bytes[16..].copy_from_slice(&self.size.to_le_bytes());
        bytes
    }

    pub(super) fn frame(self, sp: u64, flags: u64, size: u64) -> Sys<u64> {
        let active = self.active(sp);
        let switching = flags & SA_ONSTACK != 0 && self.size != 0 && !active;
        let top = if switching {
            self.base.checked_add(self.size)
        } else {
            sp.checked_sub(128) // honor the interrupted code's red zone
        };
        let address = (top.and_then(|v| v.checked_sub(size)).ok_or(14)? & !15)
            .checked_sub(8)
            .ok_or(14)?;
        if (active || switching) && address < self.base {
            return Err(14);
        }
        Ok(address)
    }

    pub(super) fn on_delivery(&mut self) {
        if self.flags & AUTODISARM != 0 {
            *self = Self::DISABLED;
        }
    }
}

impl Process {
    pub(crate) fn sigaltstack(&mut self, new: u64, previous: u64) -> Sys<i64> {
        let sp = self.image.thread.registers().rsp;
        let old = self.alt_stack;
        if new != 0 {
            let mut bytes = [0; 24];
            self.fetch(new, &mut bytes)?;
            if old.active(sp) {
                return Err(1);
            }
            self.alt_stack = AltStack::decode(&bytes)?;
        }
        if previous != 0 {
            self.store(previous, &old.encode(Some(sp)))?;
        }
        Ok(0)
    }
}
