//! SHA-256 is part of the volume format. Assembly selects the compression
//! implementation once for the boot, before mounting any persistent store.
use crate::ContentHash;
use alloc::boxed::Box;
use sha2::{Digest, digest::consts::U32};
use spin::Once;

trait Stream: Send {
    fn update(&mut self, bytes: &[u8]);
    fn finish(self: Box<Self>) -> ContentHash;
}

struct State<H>(H);

impl<H: Digest<OutputSize = U32> + Send> Stream for State<H> {
    fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    fn finish(self: Box<Self>) -> ContentHash {
        ContentHash(self.0.finalize().into())
    }
}

struct Provider {
    digest: fn(&[u8]) -> ContentHash,
    stream: fn() -> Box<dyn Stream>,
}

impl Provider {
    const fn new<H: Digest<OutputSize = U32> + Send + 'static>() -> Self {
        Self {
            digest: |bytes| ContentHash(H::digest(bytes).into()),
            stream: || Box::new(State(H::new())),
        }
    }
}

static PLATFORM: Once<Provider> = Once::new();
static PORTABLE: Provider = Provider::new::<sha2::Sha256>();

pub fn install_sha256<H: Digest<OutputSize = U32> + Send + 'static>() {
    PLATFORM.call_once(Provider::new::<H>);
}

impl ContentHash {
    pub fn of(bytes: &[u8]) -> Self {
        (PLATFORM.get().unwrap_or(&PORTABLE).digest)(bytes)
    }
}

pub struct ContentHasher(Box<dyn Stream>);

impl Default for ContentHasher {
    fn default() -> Self {
        Self((PLATFORM.get().unwrap_or(&PORTABLE).stream)())
    }
}

impl ContentHasher {
    pub fn update(&mut self, bytes: impl AsRef<[u8]>) {
        self.0.update(bytes.as_ref());
    }
    pub fn finish(self) -> ContentHash {
        self.0.finish()
    }
}
