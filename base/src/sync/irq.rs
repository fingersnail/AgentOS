//! Every interrupt-masking lock identifies the interrupt path that shares it.
//! A release image carries the records for exactly the sites linked into it.
use super::RawLock;
use iface_platform::Locked;

pub struct IrqSpinLock<T>(RawLock<T, true>);
impl<T> IrqSpinLock<T> {
    pub(crate) const fn shared(value: T, _site: &'static IrqLockSite) -> Self {
        Self(RawLock::empty_lock(value))
    }
}
impl<T> Locked<T> for IrqSpinLock<T> {
    #[track_caller]
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.0.with(f)
    }

    #[track_caller]
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        self.0.try_with(f)
    }
}

#[repr(C)]
pub struct IrqLockSite {
    pub(crate) address: fn() -> usize,
}

macro_rules! irq_lock {
    ($value:expr, $handler:path) => {{
        #[used]
        #[unsafe(link_section = "base_irq_locks")]
        static SITE: $crate::sync::IrqLockSite = $crate::sync::IrqLockSite {
            address: || $handler as *const () as usize,
        };
        $crate::sync::IrqSpinLock::shared($value, &SITE)
    }};
}
pub(crate) use irq_lock;

#[cfg(target_os = "none")]
pub fn irq_lock_sites() -> &'static [IrqLockSite] {
    unsafe extern "C" {
        static __irq_locks_start: u8;
        static __irq_locks_end: u8;
    }
    let start = &raw const __irq_locks_start;
    let len = (&raw const __irq_locks_end).addr() - start.addr();
    assert_eq!(len % size_of::<IrqLockSite>(), 0);
    // The linker keeps and aligns a contiguous array of these immutable records.
    unsafe { core::slice::from_raw_parts(start.cast(), len / size_of::<IrqLockSite>()) }
}

#[cfg(target_os = "none")]
impl IrqLockSite {
    pub fn has_handler(&self) -> bool {
        unsafe extern "C" {
            static __text_start: u8;
            static __rodata_start: u8;
        }
        let text = (&raw const __text_start).addr()..(&raw const __rodata_start).addr();
        text.contains(&(self.address)())
    }
}
