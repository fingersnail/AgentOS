//! Host assembly shared by the preview and the record tests.
use super::{WebRecords, WebType};
use agent_env::{EnvironmentComponent, EnvironmentServices};
use agent_os_activity::{ActivityServices, Dispatcher};
use agent_os_event::{EventBus, EventState};
use iface_context::Contexts;
use iface_event::Events;
use iface_kernel::KernelInterface;
use iface_measure::{Batch, Measurements, Record};
use iface_object::{ChangeSink, ObjectChange, ObjectError, ObjectStore, Objects};
use iface_platform::{Clock, Entropy, Locked, PlatformError};
use std::{
    fs::File,
    io::Read,
    sync::{Arc, Mutex},
    time::Instant,
    vec::Vec,
};

struct HostLock<T>(Mutex<T>);
impl<T> HostLock<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
}
impl<T> Locked<T> for HostLock<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

struct Platform(Instant);
impl Clock for Platform {
    fn now_ns(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
}
impl Entropy for Platform {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(bytes))
            .map_err(|_| PlatformError::Unavailable)
    }
}
impl Measurements for Platform {
    fn enable(&self, _: bool) {}
    fn record(&self, _: Record) {}
    fn drain(&self, _: u32, _: usize) -> Batch {
        Batch {
            records: Vec::new(),
            lost: 0,
        }
    }
}
impl ChangeSink for Platform {
    fn changed(&self, _: ObjectChange) {}
}

pub struct System {
    pub records: WebRecords,
    pub contexts: Arc<dyn Contexts>,
}

impl System {
    pub fn mount(kernel: Arc<dyn KernelInterface>) -> Result<Self, ObjectError> {
        let store: Arc<dyn ObjectStore> = Arc::new(objstore::MemoryStore::new(HostLock::new));
        Self::mount_store(store, kernel)
    }

    pub fn mount_store(
        store: Arc<dyn ObjectStore>,
        kernel: Arc<dyn KernelInterface>,
    ) -> Result<Self, ObjectError> {
        let host = Arc::new(Platform(Instant::now()));
        let objects: Arc<dyn Objects> = Arc::new(objects::Manager::new(
            host.clone(),
            host.clone(),
            HostLock::new,
        ));
        let events: Arc<dyn Events> = Arc::new(EventBus::new(HostLock::new(EventState::new(32))));
        let activities = Arc::new(Dispatcher::new(
            HostLock::new(Default::default()),
            ActivityServices {
                clock: host.clone(),
                entropy: host.clone(),
                current_cpu: || 0,
                events: events.clone(),
                measurements: host.clone(),
                semantic_candidates: Arc::new(|_| {}),
            },
        ));
        let environments = Arc::new(EnvironmentComponent::register(
            EnvironmentServices {
                objects: objects.clone(),
                store: store.clone(),
                events: events.clone(),
                activities,
                kernel,
                clock: host.clone(),
                entropy: host.clone(),
            },
            HostLock::new,
        )?);
        let contexts = Arc::new(context::ContextService::install(
            objects.clone(),
            store.clone(),
        )?);
        let records = WebRecords {
            timelines: Default::default(),
            objects,
            store,
            events,
            environments,
            clock: host.clone(),
            entropy: host,
            semantic_candidates: Arc::new(|_| {}),
        };
        for kind in WebType::ALL {
            records.register(kind)?;
        }
        Ok(Self { records, contexts })
    }
}
