//! Incremental SHA-256 with the kernel's integer-only ABI at the SIMD boundary.
pub use sha2::Digest;
use sha2::digest::{
    HashMarker, Output, OutputSizeUser,
    block_buffer::Eager,
    consts::{U32, U64},
    core_api::{
        Block, BlockSizeUser, Buffer, BufferKindUser, CoreWrapper, FixedOutputCore, UpdateCore,
    },
};

pub type Sha256 = CoreWrapper<Sha256Core>;

#[derive(Clone)]
pub struct Sha256Core {
    words: [u32; 8],
    blocks: u64,
}

impl Default for Sha256Core {
    fn default() -> Self {
        Self {
            // SHA-256 initial hash value (FIPS 180-4, section 5.3.3).
            words: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            blocks: 0,
        }
    }
}

impl HashMarker for Sha256Core {}
impl BlockSizeUser for Sha256Core {
    type BlockSize = U64;
}
impl BufferKindUser for Sha256Core {
    type BufferKind = Eager;
}
impl OutputSizeUser for Sha256Core {
    type OutputSize = U32;
}

/// True when the running guest can use the native compression routine.
pub fn accelerated() -> bool {
    #[cfg(target_os = "none")]
    {
        use core::arch::x86_64::{__cpuid, __cpuid_count};
        use core::sync::atomic::{AtomicU8, Ordering};
        static MODE: AtomicU8 = AtomicU8::new(0);
        let cached = MODE.load(Ordering::Relaxed);
        if cached != 0 {
            return cached == 2;
        }
        let features = __cpuid(1);
        const REQUIRED: u32 = (1 << 9) | (1 << 19); // SSSE3 and SSE4.1
        let yes = features.edx & (1 << 26) != 0
            && features.ecx & REQUIRED == REQUIRED
            && __cpuid(0).eax >= 7
            && __cpuid_count(7, 0).ebx & (1 << 29) != 0;
        MODE.store(1 + u8::from(yes), Ordering::Relaxed);
        yes
    }
    #[cfg(not(target_os = "none"))]
    {
        false
    }
}

fn compress(words: &mut [u32; 8], blocks: &[Block<Sha256Core>]) {
    #[cfg(target_os = "none")]
    if accelerated() {
        unsafe extern "C" {
            fn kernel_sha256_compress(words: *mut [u32; 8], data: *const u8, blocks: usize);
        }
        // GenericArray<u8, U64> stores 64 contiguous bytes, with byte alignment.
        // The immutable block slice cannot overlap the mutable state.
        unsafe { kernel_sha256_compress(words, blocks.as_ptr().cast(), blocks.len()) };
        return;
    }
    sha2::compress256(words, blocks);
}

impl UpdateCore for Sha256Core {
    fn update_blocks(&mut self, blocks: &[Block<Self>]) {
        self.blocks = self.blocks.wrapping_add(blocks.len() as u64);
        compress(&mut self.words, blocks);
    }
}

impl FixedOutputCore for Sha256Core {
    fn finalize_fixed_core(&mut self, buffer: &mut Buffer<Self>, out: &mut Output<Self>) {
        let bits = self
            .blocks
            .wrapping_mul(512)
            .wrapping_add(buffer.get_pos() as u64 * 8);
        buffer.len64_padding_be(bits, |b| {
            compress(&mut self.words, core::slice::from_ref(b))
        });
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.words) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
    }
}
