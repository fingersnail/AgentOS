#[path = "../../../../components/stream/test_support/host.rs"]
mod host;
mod memory_store;

use agent_env::{EnvironmentComponent, EnvironmentServices};
use agent_os_activity::{ActivityServices, ActivityState, Dispatcher};
use agent_os_event::{EventBus, EventState};
use context::ContextService;
use host::{Host, HostLock};
use memory_store::MemoryStore;
use iface_activity::Activities;
use iface_context::Contexts;
use iface_environment::Environments;
use iface_event::Events;
use iface_object::{ChangeSink, ObjectChange, ObjectData, ObjectId, ObjectStore, Objects};
use objects::{Manager, MemoryType, Registry};
use std::sync::{Arc, Mutex};

pub const DATA_KIND: &str = "acceptance-data";

#[derive(Default)]
pub struct Changes(Mutex<Vec<ObjectChange>>);

impl ChangeSink for Changes {
    fn changed(&self, change: ObjectChange) {
        self.0.lock().unwrap().push(change);
    }
}

impl Changes {
    pub fn snapshot(&self) -> Vec<ObjectChange> {
        self.0.lock().unwrap().clone()
    }
}

pub fn objects() -> (Arc<dyn Objects>, Arc<Changes>) {
    let (objects, changes) = manager();
    (objects, changes)
}

fn manager() -> (Arc<Manager<HostLock<Registry>>>, Arc<Changes>) {
    let changes = Arc::new(Changes::default());
    let objects = Manager::new(Arc::new(Host::default()), changes.clone(), HostLock::new);
    objects
        .register(Box::new(MemoryType::new(DATA_KIND, HostLock::new)))
        .unwrap();
    (Arc::new(objects), changes)
}

fn store() -> Arc<dyn ObjectStore> {
    Arc::new(MemoryStore::default())
}

pub fn contexts() -> impl Contexts {
    ContextService::install(objects().0, store()).unwrap()
}

pub fn events(capacity: usize) -> Arc<dyn Events> {
    Arc::new(EventBus::new(HostLock::new(EventState::new(capacity))))
}

fn services(host: Arc<Host>, events: Arc<dyn Events>) -> ActivityServices {
    ActivityServices {
        clock: host.clone(),
        entropy: host.clone(),
        current_cpu: || 0,
        events,
        measurements: host,
        semantic_candidates: Arc::new(|candidates| assert!(candidates.is_empty())),
    }
}

fn dispatcher(host: Arc<Host>, events: Arc<dyn Events>) -> Arc<dyn Activities> {
    Arc::new(Dispatcher::new(
        HostLock::new(ActivityState::default()),
        services(host, events),
    ))
}

pub fn concurrent_activities() -> (Arc<dyn Activities>, Arc<dyn Objects>) {
    let (objects, _) = manager();
    let service: Arc<dyn Activities> = Arc::new(
        Dispatcher::partitioned(
            HostLock::new(ActivityState::default()),
            HostLock::new(ActivityState::default()),
            HostLock::new,
            services(Arc::new(Host::default()), events(128)),
        )
        .with_borrow_source(objects.clone()),
    );
    let weak = Arc::downgrade(&service);
    objects.on_borrow_release(Arc::new(move |object, holder| {
        if let Some(service) = weak.upgrade() {
            service.signal(&iface_activity::WaitCondition::BorrowReleased {
                object: object.clone(),
                holder: holder.clone(),
            });
        }
    }));
    (service, objects)
}

pub fn activities() -> Arc<dyn Activities> {
    dispatcher(Arc::new(Host::default()), events(8))
}

pub struct EnvironmentFixture {
    pub objects: Arc<dyn Objects>,
    pub service: Box<dyn Environments>,
    pub activities: Arc<dyn Activities>,
    pub regions: [ObjectId; 2],
}

pub fn environments() -> EnvironmentFixture {
    environments_with_kernel(Arc::new(Host::default()))
}

pub fn environments_with_kernel(
    kernel: Arc<dyn iface_kernel::KernelInterface>,
) -> EnvironmentFixture {
    let host = Arc::new(Host::default());
    let events = events(8);
    let activities = dispatcher(host.clone(), events.clone());
    let (objects, _) = objects();
    let regions = std::array::from_fn(|_| {
        objects
            .create(
                DATA_KIND,
                ObjectData {
                    bytes: vec![0; 4],
                    references: vec![],
                },
            )
            .unwrap()
            .id
    });
    let services = EnvironmentServices {
        objects: objects.clone(),
        store: store(),
        activities: activities.clone(),
        events,
        kernel,
        clock: host.clone(),
        entropy: host,
    };
    let service = Box::new(EnvironmentComponent::register(services, HostLock::new).unwrap());
    EnvironmentFixture {
        objects,
        service,
        activities,
        regions,
    }
}
