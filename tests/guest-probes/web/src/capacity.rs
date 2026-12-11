//! Saturate ordinary slots with work submitted directly to the platform.
use iface_platform::{Carriers, CpuId, PlatformError};
type Step = alloc::boxed::Box<dyn FnOnce() + Send>;
use agent_assembly::Registry;
use agent_base::carriers::Event;
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use iface_platform::Clock;
use iface_serial::SerialDevice;

struct CountRefusals {
    platform: Arc<dyn Carriers>,
    count: AtomicUsize,
    changed: Event,
}
impl Carriers for CountRefusals {
    fn dispatch(&self, cpu: CpuId, step: Step) -> Result<(), PlatformError> {
        self.platform.dispatch(cpu, step)
    }
    fn dispatch_any(&self, cpu: CpuId, step: Step) -> Result<(), PlatformError> {
        let result = self.platform.dispatch_any(cpu, step);
        if result == Err(PlatformError::Busy) {
            self.count.fetch_add(1, SeqCst);
            self.changed.signal();
        }
        result
    }
    fn dispatch_service(&self, cpu: CpuId, step: Step) -> Result<(), PlatformError> {
        self.platform.dispatch_service(cpu, step)
    }
}

fn wait(clock: &dyn Clock, event: &Event, ready: impl Fn() -> bool) {
    let deadline = clock.now_ns().saturating_add(5_000_000_000);
    loop {
        let generation = event.generation();
        if ready() {
            return;
        }
        assert!(clock.now_ns() < deadline, "carrier capacity test timed out");
        event.wait_for_ms(generation, 100);
    }
}

pub(crate) fn run(r: &Registry) {
    let platform = r.require::<Arc<dyn Carriers>>();
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let counted = Arc::new(CountRefusals {
        platform: platform.clone(),
        count: AtomicUsize::new(0),
        changed: Event::new(),
    });
    let tools = web_agent_assembly::start_tool_carriers(counted.clone()).unwrap();
    let release = Arc::new(Event::new());
    let generation = release.generation();
    let mut occupied = 0;
    for cpu in 0..agent_base::smp::count() {
        loop {
            let hold = release.clone();
            match platform.dispatch(
                cpu,
                Box::new(move || {
                    hold.wait(generation);
                }),
            ) {
                Ok(()) => occupied += 1,
                Err(PlatformError::Busy) => break,
                Err(error) => panic!("external carrier: {error:?}"),
            }
        }
    }
    assert!(occupied > 0);
    let done = Arc::new(Event::new());
    let completed = done.clone();
    tools
        .dispatch_any(
            0,
            Box::new(move || {
                completed.signal();
            }),
        )
        .unwrap();

    // The submitter and the relief carrier both saw Busy. No tool carrier is
    // running a job that could signal the relief carrier from its own closure.
    wait(clock, &counted.changed, || counted.count.load(SeqCst) >= 2);
    let busy = counted.count.load(SeqCst);
    counted
        .changed
        .wait_for_ms(counted.changed.generation(), 12);
    let held = counted.count.load(SeqCst);
    release.signal();
    wait(clock, &done, || done.generation() != 0);
    assert_eq!(done.generation(), 1);
    r.require::<Arc<dyn SerialDevice>>()
        .write(
            alloc::format!("tool-carrier-capacity: held={occupied} before={busy} after={held}\n")
                .as_bytes(),
        )
        .unwrap();
    assert_eq!(
        busy, held,
        "a full pool retried before any external carrier was released"
    );
    r.require::<Arc<dyn SerialDevice>>()
        .write(b"tool-carrier-capacity: ok\n")
        .unwrap();
}
