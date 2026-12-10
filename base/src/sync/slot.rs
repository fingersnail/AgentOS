use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicU8, Ordering},
};

/// Boot registrations are immutable after publication; interrupt readers never wait.
pub struct InstallSlot<T> {
    state: AtomicU8,
    value: UnsafeCell<MaybeUninit<T>>,
}

unsafe impl<T: Send + Sync> Sync for InstallSlot<T> {}

impl<T> InstallSlot<T> {
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(0),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    pub fn install(&self, value: T) -> bool {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        // This writer reserved the only transition out of the empty state.
        unsafe { (*self.value.get()).write(value) };
        self.state.store(2, Ordering::Release);
        true
    }

    pub fn get_ref(&self) -> Option<&T> {
        (self.state.load(Ordering::Acquire) == 2)
            .then(|| unsafe { (*self.value.get()).assume_init_ref() })
    }

    pub(crate) fn get(&self) -> Option<T>
    where
        T: Copy,
    {
        self.get_ref().copied()
    }
}

impl<T> Drop for InstallSlot<T> {
    fn drop(&mut self) {
        if *self.state.get_mut() == 2 {
            unsafe { self.value.get_mut().assume_init_drop() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readers_see_only_the_first_publication() {
        let slot = InstallSlot::new();
        assert_eq!(slot.get(), None);
        assert!(slot.install(42));
        assert!(!slot.install(0));
        assert_eq!(slot.get(), Some(42));
    }
}
