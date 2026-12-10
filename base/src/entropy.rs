use core::arch::x86_64::_rdrand64_step;
use iface_platform::{Entropy, PlatformError};

#[cfg(target_os = "none")]
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "none")]
static HAS_RDRAND: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_os = "none"))]
cpufeatures::new!(rdrand, "rdrand");
#[cfg(not(target_os = "none"))]
use rdrand::get as has_rdrand;

#[cfg(target_os = "none")]
pub(crate) fn init() {
    // The boot CPU runs this before starting APs or installing the entropy service.
    let available = core::arch::x86_64::__cpuid(1).ecx & (1 << 30) != 0;
    HAS_RDRAND.store(available, Ordering::Relaxed);
}

#[cfg(target_os = "none")]
fn has_rdrand() -> bool {
    HAS_RDRAND.load(Ordering::Relaxed)
}

pub struct HardwareEntropy;

impl HardwareEntropy {
    /// Read the physical source directly, including for the hardware smoke test.
    pub fn fill_hardware(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        if !has_rdrand() {
            return Err(PlatformError::Unavailable);
        }
        for chunk in bytes.chunks_mut(8) {
            let mut word = 0;
            let ready = (0..10).any(|_| {
                // The cached feature check above covers the instruction.
                let ok = unsafe { _rdrand64_step(&mut word) } == 1;
                if !ok {
                    core::hint::spin_loop();
                }
                ok
            });
            if !ready {
                bytes.fill(0);
                return Err(PlatformError::Unavailable);
            }
            chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

impl Entropy for HardwareEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        #[cfg(target_os = "none")]
        {
            local::fill(bytes)
        }
        #[cfg(not(target_os = "none"))]
        self.fill_hardware(bytes)
    }
}

#[cfg(any(target_os = "none", test))]
mod local {
    use super::*;
    use chacha20::ChaCha20;
    use chacha20::cipher::{KeyIvInit, StreamCipher};
    use zeroize::Zeroizing;

    const RESEED_BYTES: usize = 64 * 1024;

    struct Generator {
        stream: Option<ChaCha20>,
        remaining: usize,
    }

    impl Generator {
        const fn new() -> Self {
            Self {
                stream: None,
                remaining: 0,
            }
        }

        fn fill(
            &mut self,
            cpu: u32,
            mut output: &mut [u8],
            mut seed: impl FnMut(&mut [u8]) -> Result<(), PlatformError>,
        ) -> Result<(), PlatformError> {
            while !output.is_empty() {
                if self.remaining == 0 {
                    self.stream = None;
                    let mut key = Zeroizing::new([0u8; 32]);
                    seed(&mut key[..])?;
                    let mut nonce = [0u8; 12];
                    nonce[..4].copy_from_slice(&cpu.to_le_bytes());
                    self.stream = Some(ChaCha20::new((&*key).into(), (&nonce).into()));
                    self.remaining = RESEED_BYTES;
                }
                let (part, rest) = output.split_at_mut(output.len().min(self.remaining));
                part.fill(0);
                self.stream.as_mut().unwrap().apply_keystream(part);
                self.remaining -= part.len();
                output = rest;
            }
            Ok(())
        }
    }

    #[cfg(target_os = "none")]
    pub(super) fn fill(bytes: &mut [u8]) -> Result<(), PlatformError> {
        use crate::{smp, sync::IrqGuard};
        use core::cell::UnsafeCell;

        #[repr(align(64))]
        struct Local(UnsafeCell<Generator>);
        // Only the owning CPU accesses its slot, with interrupts disabled. NMI
        // handling services the TLB inbox and never calls the entropy service.
        unsafe impl Sync for Local {}
        static CPUS: [Local; smp::MAX_CPUS] =
            [const { Local(UnsafeCell::new(Generator::new())) }; smp::MAX_CPUS];

        if !has_rdrand() {
            return Err(PlatformError::Unavailable);
        }
        // Bound the IRQ-disabled section even for large getrandom requests.
        for chunk in bytes.chunks_mut(256) {
            let result = {
                let _guard = IrqGuard::new();
                let cpu = smp::current();
                let rng = unsafe { &mut *CPUS[cpu as usize].0.get() };
                rng.fill(cpu, chunk, |key| HardwareEntropy.fill_hardware(key))
            };
            if let Err(error) = result {
                bytes.fill(0);
                return Err(error);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stream_continues_across_requests_and_separates_cpus() {
            let seed = |s: &mut [u8]| {
                s.fill(9);
                Ok(())
            };
            let mut split = Generator::new();
            let mut a = [0x55; 131];
            split.fill(3, &mut a[..17], seed).unwrap();
            split
                .fill(3, &mut a[17..], |_| panic!("unexpected reseed"))
                .unwrap();
            let mut b = [0; 131];
            Generator::new().fill(3, &mut b, seed).unwrap();
            assert_eq!(a, b);
            Generator::new().fill(4, &mut b, seed).unwrap();
            assert_ne!(a, b);
        }

        #[test]
        fn reseed_failure_prevents_reuse_of_expired_stream() {
            let mut rng = Generator::new();
            let mut bytes = [0; 256];
            for _ in 0..RESEED_BYTES / bytes.len() {
                rng.fill(0, &mut bytes, |k| {
                    k.fill(1);
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(
                rng.fill(0, &mut bytes, |_| Err(PlatformError::Unavailable)),
                Err(PlatformError::Unavailable)
            );
            assert!(rng.stream.is_none());
            rng.fill(0, &mut bytes, |k| {
                k.fill(2);
                Ok(())
            })
            .unwrap();
            let mut fresh = [0; 256];
            Generator::new()
                .fill(0, &mut fresh, |k| {
                    k.fill(2);
                    Ok(())
                })
                .unwrap();
            assert_eq!(bytes, fresh);
        }
    }
}
