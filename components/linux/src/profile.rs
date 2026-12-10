//! Duration and execution observations for an explicitly subscribed Linux service.
use iface_measure::linux::{DISPATCH, PIPE_WAIT, ServiceClock, ServiceIntervals, ServiceSpan};
use agent_base::timing;

#[derive(Clone, Copy)]
pub(super) struct Handle(pub fn() -> u32);
impl Handle {
    pub fn enabled(self) -> bool { ServiceIntervals::enabled() }
    pub fn span(self, name: &'static str) -> Option<ServiceSpan> {
        ServiceClock { now: timing::now, cpu: self.0, emit: timing::at }.span(name)
    }
    pub fn syscall(self, nr: u64) -> Option<ServiceSpan> {
        if !self.enabled() { return None; }
        self.span(super::syscall::duration_name(nr))
    }
    pub fn timed<T>(self, name: &'static str, run: impl FnOnce() -> T) -> T {
        let _span = self.span(name);
        run()
    }
    pub fn dispatch(self, tid: i32) {
        if self.enabled() { timing::mark(DISPATCH, tid as u64, u64::from((self.0)())); }
    }
    pub fn pipe_wait(self, tid: i32) {
        if self.enabled() { timing::mark(PIPE_WAIT, tid as u64, u64::from((self.0)())); }
    }
}
