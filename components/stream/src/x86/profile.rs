use super::*;

impl Emitter {
    fn probe_clock(&mut self) {
        // Fence both sides of the first stamp so the load cannot pass it.
        // RAX and RDX are translator scratch. RSI still holds the view table.
        self.bytes.extend_from_slice(&[
            0x0f, 0xae, 0xe8, 0x0f, 0x31, // lfence; rdtsc
            0x48, 0xc1, 0xe2, 32, 0x48, 0x09, 0xc2, // shl rdx,32; or rdx,rax
        ]);
        self.view_field(0, (self.constants.accesses.len() * 32) as i32);
    }

    pub(super) fn sample_start(&mut self) {
        if cfg!(feature = "memory-profile") && self.profile {
            self.probe_clock();
            self.bytes
                .extend_from_slice(&[0x48, 0x89, 0x10, 0x0f, 0xae, 0xe8]);
        }
    }

    pub(super) fn sample_end(&mut self, row: usize, instructions: u8) {
        if cfg!(feature = "memory-profile") && self.profile {
            let base = (core::mem::offset_of!(iface_stream::pages::MemoryProfile, rows)
                + row * core::mem::size_of::<[u64; 3]>()) as u8;
            self.probe_clock();
            self.bytes.extend_from_slice(&[
                0x48,
                0x2b,
                0x10, // sub rdx,[rax+start]
                0x48,
                0x01,
                0x50,
                base, // add ticks,rdx
                0x48,
                0x83,
                0x40,
                base + 8,
                instructions,
                0x48,
                0xff,
                0x40,
                base + 16, // inc completed
            ]);
        }
    }
}

/// A distinct entry ABI keeps a diagnostic body out of ordinary publishers
/// and dispatch tables. All branches remain relative to this body.
#[cfg(feature = "memory-profile")]
pub struct MemoryProbeImage(NativeImage);

#[cfg(feature = "memory-profile")]
impl MemoryProbeImage {
    pub fn new(proof: &VerifiedFragment) -> Result<Self, TranslationError> {
        assemble(proof, ImageMode::Profile)
            .map(Self)
            .map_err(|(_, e)| e)
    }

    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    pub fn entry_offset(&self, pc: u32) -> Option<usize> {
        self.0.entry_offset(pc)
    }

    /// Runtime source maps address the ordinary image even on a hardware fault.
    pub fn ordinary_offset(&self, offset: usize, ordinary: &NativeImage) -> Option<usize> {
        let pc = self.0.source.as_ref()?.pc(offset)?;
        ordinary.source.as_ref()?.starts.get(pc as usize).copied()
    }
}
