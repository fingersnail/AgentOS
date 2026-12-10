//! Hardware-assisted TLS record protection using the kernel's saved XMM register set.
use core::{
    arch::x86_64::__cpuid,
    sync::atomic::{AtomicU8, Ordering},
};

pub fn aes_gcm_available() -> bool {
    static FLAGS: AtomicU8 = AtomicU8::new(0);
    match FLAGS.load(Ordering::Relaxed) {
        0 => {
            let caps = __cpuid(1).ecx;
            const REQUIRED: u32 = (1 << 25) | (1 << 1);
            let available = caps & REQUIRED == REQUIRED;
            FLAGS.store(1 + u8::from(available), Ordering::Relaxed);
            available
        }
        state => state == 2,
    }
}

use alloc::alloc::{Layout, alloc, dealloc};
use core::ptr::NonNull;

unsafe extern "C" {
    fn kernel_gcm_size() -> usize;
    fn kernel_gcm_alignment() -> usize;
    fn kernel_gcm_init(ctx: *mut u8, key: *const u8, len: usize) -> bool;
    fn kernel_gcm_record(
        ctx: *const u8,
        seal: bool,
        nonce: *const [u8; 12],
        aad: *const [u8; 5],
        data: *mut u8,
        len: usize,
        tag: *mut [u8; 16],
    ) -> bool;
    fn kernel_gcm_drop(ctx: *mut u8);
}

/// Owns one expanded AES key and GHASH state for a TLS traffic secret.
pub struct AesGcm {
    ctx: NonNull<u8>,
    layout: Layout,
}
// The primitive only borrows its initialized schedule immutably after construction.
unsafe impl Send for AesGcm {}
unsafe impl Sync for AesGcm {}
impl AesGcm {
    pub fn new(key: &[u8]) -> Option<Self> {
        if !matches!(key.len(), 16 | 32) || !aes_gcm_available() {
            return None;
        }
        unsafe {
            let layout = Layout::from_size_align(kernel_gcm_size(), kernel_gcm_alignment()).ok()?;
            let ctx = NonNull::new(alloc(layout))?;
            if !kernel_gcm_init(ctx.as_ptr(), key.as_ptr(), key.len()) {
                dealloc(ctx.as_ptr(), layout);
                return None;
            }
            Some(Self { ctx, layout })
        }
    }
    pub fn record(
        &self,
        seal: bool,
        nonce: &[u8; 12],
        aad: &[u8; 5],
        data: &mut [u8],
        tag: &mut [u8; 16],
    ) -> bool {
        unsafe {
            kernel_gcm_record(
                self.ctx.as_ptr(),
                seal,
                nonce,
                aad,
                data.as_mut_ptr(),
                data.len(),
                tag,
            )
        }
    }
}
impl Drop for AesGcm {
    fn drop(&mut self) {
        unsafe {
            kernel_gcm_drop(self.ctx.as_ptr());
            for i in 0..self.layout.size() {
                self.ctx.as_ptr().add(i).write_volatile(0);
            }
            dealloc(self.ctx.as_ptr(), self.layout);
        }
    }
}
pub fn aes_gcm(
    seal: bool,
    key: &[u8],
    nonce: &[u8; 12],
    aad: &[u8; 5],
    data: &mut [u8],
    tag: &mut [u8; 16],
) -> bool {
    AesGcm::new(key).is_some_and(|cipher| cipher.record(seal, nonce, aad, data, tag))
}
#[unsafe(no_mangle)]
extern "C" fn kernel_crypto_abort() -> ! {
    panic!("AES-GCM primitive aborted")
}
