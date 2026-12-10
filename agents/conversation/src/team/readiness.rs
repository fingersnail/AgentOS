//! The boot carrier samples the generation before draining work. A publication
//! between a failed read and registration makes the subsequent wait return.
use agent_base::{apic, carriers::Event};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iface_platform::{Clock, Interrupt, PlatformError};

static EVENT: Event = Event::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(u64::MAX);
static TIMER_DUE: AtomicBool = AtomicBool::new(false);
const CHECK_NS: u64 = 10_000_000;

static FALLBACK: AtomicBool = AtomicBool::new(false);

pub(super) struct Waiting {
    serial_armed: Arc<AtomicBool>,
    serial_pending: Arc<AtomicBool>,
}
impl Waiting {
    pub fn start() -> Result<Self, PlatformError> {
        apic::observe_timer(timer)?;
        NEXT.store(
            apic::LocalCpu.now_ns().saturating_add(CHECK_NS),
            Ordering::Relaxed,
        );
        ACTIVE.store(true, Ordering::Release);
        TIMER_DUE.store(false, Ordering::Release);
        Ok(Self {
            serial_armed: Arc::new(AtomicBool::new(false)),
            serial_pending: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn generation(&self) -> u64 {
        EVENT.generation()
    }
    pub fn timer_due(&self) -> bool {
        TIMER_DUE.swap(false, Ordering::AcqRel)
    }
    pub fn serial_due(&self, timed: bool) -> bool {
        self.serial_pending.swap(false, Ordering::AcqRel)
            || (timed && !self.serial_armed.load(Ordering::Acquire))
    }
    pub fn arm_serial(&self, serial: &dyn iface_serial::SerialDevice) -> bool {
        if self.serial_armed.swap(true, Ordering::AcqRel) {
            return true;
        }
        let armed = self.serial_armed.clone();
        let pending = self.serial_pending.clone();
        if serial.notify_readable(Box::new(move || {
            pending.store(true, Ordering::Release);
            armed.store(false, Ordering::Release);
            notify();
        })) {
            return true;
        }
        self.serial_armed.store(false, Ordering::Release);
        false
    }
    pub fn wait(&self, generation: u64, devices_armed: bool, deadline: Option<u64>) {
        FALLBACK.store(!devices_armed, Ordering::Release);
        while EVENT.generation() == generation {
            if let Some(at) = deadline {
                let remaining = at.saturating_sub(apic::LocalCpu.now_ns());
                if remaining == 0 {
                    break;
                }
                let ms = remaining.div_ceil(1_000_000).min(u64::from(u32::MAX));
                EVENT.wait_for_ms(generation, ms as u32);
            } else {
                EVENT.wait(generation);
            }
        }
    }
}
impl Drop for Waiting {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
        FALLBACK.store(false, Ordering::Release);
    }
}

pub(crate) fn notify() {
    if ACTIVE.load(Ordering::Acquire) {
        EVENT.signal();
    }
}

fn timer(irq: Interrupt) {
    if irq.cpu == 0 && FALLBACK.load(Ordering::Acquire) {
        let now = apic::LocalCpu.now_ns();
        if now >= NEXT.load(Ordering::Relaxed) {
            NEXT.store(now.saturating_add(CHECK_NS), Ordering::Relaxed);
            TIMER_DUE.store(true, Ordering::Release);
            notify();
        }
    }
}
