#![no_std]

use aes_gcm::{Aes128Gcm, Aes256Gcm, KeyInit, aead::AeadInPlace};
use core::slice;

enum Context {
    Aes128(Aes128Gcm),
    Aes256(Aes256Gcm),
}

#[unsafe(no_mangle)]
pub extern "C" fn kernel_gcm_size() -> usize {
    size_of::<Context>()
}
#[unsafe(no_mangle)]
pub extern "C" fn kernel_gcm_alignment() -> usize {
    align_of::<Context>()
}

// The wrapper owns aligned, uninitialized storage of exactly the reported layout.
// Inputs across the soft-float/SSE2 boundary are integers and pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kernel_gcm_init(storage: *mut u8, key: *const u8, len: usize) -> bool {
    let key = unsafe { slice::from_raw_parts(key, len) };
    let ctx = match len {
        16 => Context::Aes128(Aes128Gcm::new_from_slice(key).unwrap()),
        32 => Context::Aes256(Aes256Gcm::new_from_slice(key).unwrap()),
        _ => return false,
    };
    unsafe { storage.cast::<Context>().write(ctx) };
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kernel_gcm_drop(storage: *mut u8) {
    unsafe { core::ptr::drop_in_place(storage.cast::<Context>()) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kernel_gcm_record(
    storage: *const u8,
    seal: bool,
    nonce: *const [u8; 12],
    aad: *const [u8; 5],
    data: *mut u8,
    len: usize,
    tag: *mut [u8; 16],
) -> bool {
    fn apply<
        C: AeadInPlace<NonceSize = aes_gcm::aead::consts::U12, TagSize = aes_gcm::aead::consts::U16>,
    >(
        cipher: &C,
        seal: bool,
        nonce: &[u8; 12],
        aad: &[u8],
        data: &mut [u8],
        tag: &mut [u8; 16],
    ) -> bool {
        if seal {
            let Ok(mac) = cipher.encrypt_in_place_detached(nonce.into(), aad, data) else {
                return false;
            };
            tag.copy_from_slice(&mac);
            true
        } else {
            cipher
                .decrypt_in_place_detached(nonce.into(), aad, data, (&*tag).into())
                .is_ok()
        }
    }
    let (ctx, nonce, aad, data, tag) = unsafe {
        (
            &*storage.cast::<Context>(),
            &*nonce,
            &*aad,
            slice::from_raw_parts_mut(data, len),
            &mut *tag,
        )
    };
    match ctx {
        Context::Aes128(cipher) => apply(cipher, seal, nonce, aad, data, tag),
        Context::Aes256(cipher) => apply(cipher, seal, nonce, aad, data, tag),
    }
}

// The base wrapper checks SHA-NI, SSE2, SSSE3 and SSE4.1 before calling. The
// separate Cargo workspace allows RustCrypto to dispatch to its XMM routine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kernel_sha256_compress(words: *mut [u32; 8], data: *const u8, n: usize) {
    let blocks = unsafe { slice::from_raw_parts(data.cast(), n) };
    sha2::compress256(unsafe { &mut *words }, blocks);
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    // Match the kernel's panic=abort contract at this freestanding ABI boundary.
    unsafe extern "C" {
        fn kernel_crypto_abort() -> !;
    }
    unsafe { kernel_crypto_abort() }
}

#[cfg(test)]
#[test]
fn tls_aad_known_answers_and_tag_rejection() {
    // Independently generated with OpenSSL EVP for TLS 1.3 application_data.
    let keys: [u8; 32] = core::array::from_fn(|i| i as u8);
    let nonce: [u8; 12] = core::array::from_fn(|i| i as u8);
    let aad = [0x17, 0x03, 0x03, 0, 24];
    for (size, expected) in [
        (
            16,
            [
                0xf2, 0x0b, 0xc2, 0xa0, 0x12, 0x36, 0x98, 0x27, 0xc7, 0xf3, 0x4a, 0x68, 0x60, 0x5e,
                0x27, 0xc4, 0xde, 0x98, 0x66, 0x1f, 0x67, 0x96, 0x8a, 0x56,
            ],
        ),
        (
            32,
            [
                0x26, 0x65, 0xb3, 0x75, 0xb1, 0xc8, 0xad, 0x68, 0xa4, 0x22, 0x63, 0xaa, 0xdc, 0x1a,
                0x93, 0x35, 0x0e, 0xb7, 0x79, 0xa7, 0x17, 0x95, 0x7e, 0x2f,
            ],
        ),
    ] {
        let mut ctx = core::mem::MaybeUninit::<Context>::uninit();
        let storage = ctx.as_mut_ptr().cast();
        unsafe {
            assert!(kernel_gcm_init(storage, keys.as_ptr(), size));
        }
        let crypt = |seal, data: &mut [u8], tag: &mut [u8; 16]| unsafe {
            kernel_gcm_record(
                storage,
                seal,
                &nonce,
                &aad,
                data.as_mut_ptr(),
                data.len(),
                tag,
            )
        };
        let mut body = *b"agent-os";
        let mut tag = [0; 16];
        assert!(crypt(true, &mut body, &mut tag));
        assert_eq!(body[..], expected[..8]);
        assert_eq!(tag[..], expected[8..]);
        let ciphertext = body;
        tag[0] ^= 1;
        assert!(!crypt(false, &mut body, &mut tag));
        assert_eq!(body, ciphertext);
        tag[0] ^= 1;
        assert!(crypt(false, &mut body, &mut tag));
        assert_eq!(&body, b"agent-os");
        unsafe {
            kernel_gcm_drop(storage);
        }
    }
}
