use alloc::boxed::Box;
use iface_platform::Locked;

trait Access<T>: Send + Sync {
    fn visit(&self, f: &mut dyn FnMut(&mut T));
    fn try_visit(&self, f: &mut dyn FnMut(&mut T));
}
impl<T, L: Locked<T> + Send + Sync> Access<T> for L {
    fn visit(&self, f: &mut dyn FnMut(&mut T)) {
        self.with(f);
    }
    fn try_visit(&self, f: &mut dyn FnMut(&mut T)) {
        let _ = self.try_with(f);
    }
}
/// A type-erased injected lock that preserves the platform’s blocking and try-lock semantics.
pub struct Cell<T>(Box<dyn Access<T>>);
impl<T> Cell<T> {
    pub fn new(lock: impl Locked<T> + Send + Sync + 'static) -> Self {
        Self(Box::new(lock))
    }
    pub fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut f = Some(f);
        let mut result = None;
        self.0
            .try_visit(&mut |q| result = Some(f.take().unwrap()(q)));
        result
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut f = Some(f);
        let mut result = None;
        self.0.visit(&mut |q| result = Some(f.take().unwrap()(q)));
        result.unwrap()
    }
}
