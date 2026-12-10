#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use agent_assembly::Registry;
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use iface_activity::{Activities, ActivityError};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_object::ObjectId;
use iface_platform::{BootConfig, Locked, MechanismSwitches};
use iface_system_agent::{SharedState, SystemServices, step};

/// Kernel clients submit owner-wide priorities. Subscription fanout, depth and
/// FIFO ties are resolved by the kernel each time a contested CPU claims work.
pub struct Scheduling {
    activities: Arc<dyn Activities>,
    owners: SharedState<BTreeMap<ObjectId, i32>>,
    enabled: core::sync::atomic::AtomicBool,
}
impl Scheduling {
    pub fn enable(&self) -> Result<(), ActivityError> {
        self.enabled
            .store(true, core::sync::atomic::Ordering::Release);
        Ok(())
    }
    pub fn prioritize(&self, owner: &ObjectId, priority: i32) -> Result<(), ActivityError> {
        self.owners.with(|owners| {
            if self.enabled.load(core::sync::atomic::Ordering::Acquire) {
                self.activities.hint_owner(owner, Some(priority))?;
                owners.insert(owner.clone(), priority);
            }
            Ok(())
        })
    }
    pub fn disable(&self) -> Result<(), ActivityError> {
        self.owners.with(|owners| {
            self.enabled
                .store(false, core::sync::atomic::Ordering::Release);
            while let Some((owner, _)) = owners.first_key_value() {
                self.activities.hint_owner(owner, None)?;
                owners.pop_first();
            }
            Ok(())
        })
    }
    pub fn priorities(&self) -> Vec<(ObjectId, i32)> {
        self.owners
            .with(|owners| owners.iter().map(|(id, p)| (id.clone(), *p)).collect())
    }
}
impl Harness for Scheduling {
    fn step(&self, _: Input) -> Result<Step, String> {
        Ok(step(Continuation::Finished))
    }
}

pub fn install(r: &mut Registry) {
    let services = r.require::<SystemServices>();
    let scheduling = Arc::new(Scheduling {
        activities: Arc::clone(r.require()),
        owners: services.state(BTreeMap::new()),
        enabled: core::sync::atomic::AtomicBool::new(false),
    });
    services
        .host
        .mount_batched("system.scheduler", scheduling.clone())
        .expect("mount schedule policy");
    let setting = r
        .get::<Arc<dyn BootConfig>>()
        .and_then(|cfg| cfg.get("SCHEDULER_POLICY"));
    let enabled = r
        .get::<Arc<dyn MechanismSwitches>>()
        .is_none_or(|switches| {
            switches
                .enabled(iface_platform::parameters::WAIT_SCHED)
                .expect("subscription scheduling")
        });
    if enabled && setting == Some("dependency") {
        scheduling.enable().expect("enable boot scheduling policy");
    }
    r.provide(scheduling);
}
