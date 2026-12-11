#![no_std]
#![cfg(target_os = "none")]
//! Trusted layer-zero adapter for the fixed hardware diagnostic images. Each
//! image and the proof of its entry ABI live in this crate.
use agent_base::native::{Executable, ExecuteError, RegisterFrame, View, WritableCode};
use core::arch::global_asm;

global_asm!(include_str!("native_samples.S"), options(att_syntax));
unsafe extern "C" {
    static sample_exit: u8;
    static sample_div: u8;
    static sample_ud: u8;
    static sample_pf: u8;
    static sample_checkpoint: u8;
    static sample_end: u8;
}

/// Each entry selects an entire audited position-independent image and its ABI.
#[derive(Clone, Copy)]
pub enum Fixture {
    Sum,
    Divide,
    Invalid,
    WriteProtected,
    Checkpoint,
}

pub struct Loaded {
    kind: Fixture,
    code: Executable,
}

impl Fixture {
    pub fn load(self) -> Loaded {
        let (start, end) = match self {
            Self::Sum => (&raw const sample_exit, &raw const sample_div),
            Self::Divide => (&raw const sample_div, &raw const sample_ud),
            Self::Invalid => (&raw const sample_ud, &raw const sample_pf),
            Self::WriteProtected => (&raw const sample_pf, &raw const sample_checkpoint),
            Self::Checkpoint => (&raw const sample_checkpoint, &raw const sample_end),
        };
        // Adjacent labels in the same immutable assembly section.
        let bytes = unsafe { core::slice::from_raw_parts(start, end.addr() - start.addr()) };
        let mut code = WritableCode::allocate(bytes.len()).unwrap();
        code.bytes_mut().copy_from_slice(bytes);
        Loaded {
            kind: self,
            code: code.seal(),
        }
    }
}

impl Loaded {
    pub fn enter(
        &self,
        frame: &mut RegisterFrame,
        data: &mut [u8; 8],
    ) -> Result<u64, ExecuteError> {
        // Entry zero is the sole valid entry in each image. Only Sum references
        // a caller buffer, through exactly one pinned eight-byte view.
        unsafe {
            match self.kind {
                Fixture::Sum => self.code.enter_verified(
                    0,
                    frame,
                    &mut [data],
                    &[View::Region {
                        buffer: 0,
                        offset: 0,
                        length: 8,
                    }],
                ),
                _ => self.code.enter_verified(0, frame, &mut [], &[]),
            }
        }
    }
}
