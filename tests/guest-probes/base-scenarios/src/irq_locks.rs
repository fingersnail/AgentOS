use crate::samples::collect;
use agent_assembly::Registry;
use agent_base::{
    apic::{self, Ipi},
    machine, smp,
    sync::{ThreadLock, irq_lock_sites},
};
use alloc::{string::String, sync::Arc};
use iface_platform::{BootConfig, Locked};

pub fn run(r: &Registry) {
    let sites = irq_lock_sites();
    let cpu = smp::current();
    let interrupt = Ipi::echo().unwrap();
    let lock = ThreadLock::new(());
    let second = apic::timer_rates_hz().0;
    collect(r, || {
        let deliveries = lock.with(|_| {
            let before = interrupt.receipts();
            interrupt.send(cpu).unwrap();
            let start = apic::tsc();
            while interrupt.receipts() == before {
                assert!(apic::tsc() - start < second, "local IPI did not arrive inside the thread lock");
                core::hint::spin_loop();
            }
            interrupt.receipts() - before
        });
        let missing = sites.iter().filter(|s| !s.has_handler()).count() as u64;
        [u64::from(deliveries != 1), missing]
    });

    let config = r.require::<Arc<dyn BootConfig>>();
    let nonce = config.get("M8_NONCE").unwrap();
    let name = r.require::<String>();
    let registered = sites.len();
    let linked = sites.iter().filter(|s| s.has_handler()).count();
    machine::print(format_args!(
        "m8 witness {nonce} {name} {{\"registered\":{registered},\"linked\":{linked}}}\n"
    ));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-irq-locks", run);
}
