#![no_std]
#![forbid(unsafe_code)]

//! Boot composition for the object and Agent services.
extern crate alloc;

mod executors;
mod mechanisms;
mod media;
mod periodic;
#[cfg(test)]
mod tests;
#[cfg(target_os = "none")]
mod timers;
#[cfg(feature = "instrumentation")]
pub mod instrumentation;

use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use agent_os_activity::{ActivityServices, ActivityState, Dispatcher};
use agent_os_event::{EventBus, EventState};
use agent_runtime::contention::{Layer, Profiled};
use agent_runtime::{Runtime, Services, console::Console};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::Arc,
    vec::Vec,
};
use context::ContextService;
use iface_activity::{Activities, ResumeState, Start};
use iface_block::BlockDevice;
use iface_context::Contexts;
use iface_event::{Candidate, Event, Events};
use iface_kernel::{KernelInterface, Value};
use iface_measure::{Batch, Measurements, Record};
use iface_object::{
    AgentPaging, ChangeKind, ChangeSink, ObjectChange, ObjectError, ObjectId, ObjectStore, Objects,
    SwapStore,
};
use iface_platform::{Clock, CpuId, Entropy, Locked, MemoryAccounting};
use iface_program::{Entry, Programs};
use iface_serial::SerialDevice;
use objects::{Manager, ProgramRegistry, StoredType};
use objstore::paging::Pager;

type ObjectManager = Manager<Profiled<objects::Registry>>;
type EnvironmentBinding = Arc<dyn Fn(Arc<dyn iface_environment::Environments>) + Send + Sync>;
struct BoundEnvironment(ThreadLock<Option<Arc<dyn iface_environment::Environments>>>);
// Idle grace and image budget for normal boot entries.
const IDLE_NS: u64 = 60_000_000_000;
const IMAGE_BUDGET_BYTES: usize = 1024 * 1024;

/// Required inputs for normal boot. The native timer pump also needs the
/// platform's carriers and interrupts, and native storage needs its pages.
struct PlatformServices {
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    serial: Arc<dyn SerialDevice>,
    #[cfg(target_os = "none")]
    carriers: Arc<dyn iface_platform::Carriers>,
    #[cfg(target_os = "none")]
    interrupts: Arc<dyn iface_platform::Interrupts>,
    #[cfg(target_os = "none")]
    pages: Arc<dyn iface_object::RegionPageAllocator>,
}

impl PlatformServices {
    fn from_registry(registry: &Registry) -> Self {
        Self {
            clock: Arc::clone(registry.require()),
            entropy: Arc::clone(registry.require()),
            serial: Arc::clone(registry.require()),
            #[cfg(target_os = "none")]
            carriers: Arc::clone(registry.require()),
            #[cfg(target_os = "none")]
            interrupts: Arc::clone(registry.require()),
            #[cfg(target_os = "none")]
            pages: Arc::clone(registry.require()),
        }
    }
}

// The installed event bus sends a SEMANTIC_BATCH wake to the matcher. Without
// a matcher it delivers unchecked events. Only manually routed buses return
// candidates to a publisher for a second-level decision.
fn automatically_routed(candidates: Vec<Candidate>) {
    debug_assert!(candidates.is_empty(), "installed bus returned manual candidates");
}

mod object_events;
use object_events::ObjectEvents;

struct Quiet;
impl Measurements for Quiet {
    fn enabled(&self) -> bool {
        false
    }
    fn enable(&self, _: bool) {}
    fn record(&self, _: Record) {}
    fn drain(&self, _: CpuId, _: usize) -> Batch {
        Batch {
            records: Vec::new(),
            lost: 0,
        }
    }
}

/// Resolve the live binding service after all boot installers have run.
/// Standalone hosts mount the same environment provider on the Agent store.
pub fn bind_environments(
    r: &Registry,
) -> Result<Arc<dyn iface_environment::Environments>, ObjectError> {
    use agent_env::{EnvironmentComponent, EnvironmentServices};
    use iface_environment::Environments;
    let runtime = r.require::<Arc<Runtime>>();
    let bind = r.require::<EnvironmentBinding>();
    executors::bind_catalog(r);
    let env: Arc<dyn Environments> = match r
        .get::<Arc<dyn Environments>>()
        .cloned()
        .or_else(|| runtime.environments())
    {
        Some(service) => service,
        None => {
            let service = Arc::new(EnvironmentComponent::register(
                EnvironmentServices {
                    objects: Arc::clone(r.require()),
                    store: Arc::clone(r.require()),
                    events: Arc::clone(r.require()),
                    activities: Arc::clone(r.require()),
                    kernel: Arc::clone(r.require()),
                    clock: Arc::clone(r.require()),
                    entropy: Arc::clone(r.require()),
                },
                ThreadLock::new,
            )?);
            let wait: Arc<dyn iface_event::ActivityPublicationWait> = service.clone();
            runtime.attach_publication_wait(Arc::downgrade(&wait));
            service
        }
    };
    bind(env.clone());
    Ok(env)
}

fn mount_objects(
    environment: alloc::sync::Weak<BoundEnvironment>,
    store: &Arc<dyn ObjectStore>,
    platform: &PlatformServices,
    cpu: fn() -> CpuId,
    carrier_key: fn() -> u64,
    #[cfg(feature = "instrumentation")] event_lock: Option<instrumentation::EventLockObserver>,
    #[cfg(feature = "instrumentation")]
    change_groups: Option<Arc<dyn iface_object::ChangeGroupObserver>>,
    measure: &Arc<dyn Measurements>,
    mechanisms: mechanisms::Mechanisms,
    object_gc: bool,
    turns: Option<Arc<dyn iface_object::TurnProbe>>,
) -> (Arc<ObjectManager>, Arc<dyn iface_event::WakeEvents>) {
    let state = Profiled::new(
        Layer::Events,
        EventState::new(32)
            .with_delivery(mechanisms.indexed, mechanisms.coalesce)
            .with_subscription_history(object_gc)
            .with_automatic_semantics()
            .with_measurements(platform.clock.clone(), cpu, measure.clone()),
    );
    #[cfg(feature = "instrumentation")]
    let state = instrumentation::ObservedLock::new(state, event_lock);
    let bus = Arc::new(
        EventBus::new(state)
        .with_completion_wait(Arc::new(media::StorageWait::default()))
        .with_semantic_deadlines(platform.clock.clone(), iface_event::SEMANTIC_MATCH_BUDGET_NS)
        .with_delivery_partitions(|p| Profiled::new(Layer::Inbox, p))
        .with_turn_probe(turns),
    );
    let changes: Arc<dyn ChangeSink> = Arc::new(ObjectEvents::new(
        environment,
        carrier_key,
        store.clone(),
        bus.clone(),
        platform.clock.clone(),
        platform.entropy.clone(),
        #[cfg(feature = "instrumentation")]
        cpu,
        #[cfg(feature = "instrumentation")]
        change_groups,
    ));
    bus.attach_changes(&changes);
    let objects = Arc::new(
        Manager::new(platform.entropy.clone(), changes, |s| {
            Profiled::new(Layer::Objects, s)
        })
        .with_probe(store.clone())
        .with_completion_wait(Arc::new(media::StorageWait::default())),
    );
    objects
        .register(bus.provider().expect("subscription type provider"))
        .expect("install subscription type");
    (objects, bus)
}

fn cpu_count() -> u32 {
    #[cfg(target_os = "none")]
    return agent_base::smp::count();
    #[cfg(not(target_os = "none"))]
    return 1;
}

pub fn install(registry: &mut Registry) {
    let platform = PlatformServices::from_registry(registry);
    iface_object::install_sha256::<agent_base::sha256::Sha256>();
    #[cfg(feature = "instrumentation")]
    if let Some(setup) = registry.get::<instrumentation::Configure>() {
        (setup.0)(registry);
    }
    let config = registry.get::<Arc<dyn iface_platform::BootConfig>>();
    let object_gc = match config.and_then(|c| c.get("OBJECT_GC")) {
        Some("0") => false,
        None | Some("1") => true,
        Some(_) => panic!("invalid OBJECT_GC boot setting"),
    };
    let manual_reclaim = config.and_then(|c| c.get("RECLAIM_POLICY")) == Some("manual");
    let configured_model = config
        .and_then(|c| c.get("MODEL_NAME"))
        .map(alloc::string::String::from);
    let cpu = registry.get::<fn() -> CpuId>().copied().unwrap_or(|| 0);
    #[cfg(target_os = "none")]
    let default_carrier_key: fn() -> u64 = agent_base::carriers::current_key;
    #[cfg(not(target_os = "none"))]
    let default_carrier_key: fn() -> u64 = || 0;
    let carrier_key = registry
        .get::<fn() -> u64>()
        .copied()
        .unwrap_or(default_carrier_key);
    #[cfg(feature = "instrumentation")]
    let (turns, commits, event_lock, change_groups) = (
        registry.get::<Arc<dyn iface_object::TurnProbe>>().cloned(),
        registry.get::<Arc<dyn iface_object::CommitProbe>>().cloned(),
        registry.get::<instrumentation::EventLockObserver>().cloned(),
        registry.get::<Arc<dyn iface_object::ChangeGroupObserver>>().cloned(),
    );
    #[cfg(not(feature = "instrumentation"))]
    let (turns, commits) = (None, None);
    let measurements = registry.get::<Arc<dyn Measurements>>().cloned();
    let memory = registry.get::<Arc<dyn MemoryAccounting>>().cloned();
    let builtins = registry
        .get::<Arc<dyn iface_environment::Builtins>>()
        .map(Arc::downgrade);
    #[cfg(target_os = "none")]
    let submission = registry.get::<agent_runtime::WakeSubmission>().cloned();
    #[cfg(target_os = "none")]
    let delivery_carriers = Some(platform.carriers.clone());
    #[cfg(not(target_os = "none"))]
    let delivery_carriers = registry.get::<Arc<dyn iface_platform::Carriers>>().cloned();
    #[cfg(target_os = "none")]
    {
        let pages = platform.pages.clone();
        #[cfg(feature = "instrumentation")]
        let pages = registry.get::<instrumentation::ObservedPages>()
            .map_or(pages, |observed| observed.0.clone());
        iface_object::install_region_page_allocator(pages);
    }
    let mechanisms = mechanisms::Mechanisms::register(
        registry.get::<Arc<dyn iface_platform::MechanismSwitches>>().map(Arc::as_ref),
    );
    let device = registry.get::<Arc<dyn BlockDevice>>();
    #[cfg(feature = "instrumentation")]
    let device = registry.get::<instrumentation::ObservedDevice>().map(|observed| &observed.0).or(device);
    let swap = device
        .map(media::swap)
        .transpose()
        .expect("create swap area");
    let store = media::open(
        swap.as_ref().filter(|_| mechanisms.swap),
        commits,
        object_gc,
    );
    let store: Arc<dyn ObjectStore> = store;
    let measure = measurements.clone().unwrap_or_else(|| Arc::new(Quiet));
    let semantic_candidates = Arc::new(automatically_routed);
    let bound = Arc::new(BoundEnvironment(ThreadLock::new(None)));
    let (objects, bus) = mount_objects(
        Arc::downgrade(&bound),
        &store,
        &platform,
        cpu,
        carrier_key,
        #[cfg(feature = "instrumentation")]
        event_lock,
        #[cfg(feature = "instrumentation")]
        change_groups,
        &measure,
        mechanisms,
        object_gc,
        turns.clone(),
    );
    let events: Arc<dyn Events> = bus.clone();
    objects
        .register_store_type("organizer-policy", store.clone())
        .expect("organizer policy storage");
    objects
        .register_store_type("program-result", store.clone())
        .expect("program result storage");
    let dispatcher = Dispatcher::partitioned(
        Profiled::new(
            Layer::Activities,
            ActivityState::default().with_wait_scheduling(mechanisms.wait),
        ),
        Profiled::new(Layer::ActivityNotices, ActivityState::default()),
        |state| Profiled::new(Layer::ActivityRows, state),
        ActivityServices {
            clock: platform.clock.clone(),
            entropy: platform.entropy.clone(),
            current_cpu: cpu,
            events: events.clone(),
            measurements: measure.clone(),
            semantic_candidates: semantic_candidates.clone(),
        },
    )
    .with_turn_probe(turns)
    .with_cpu_queues(
        cpu_count() as usize,
        |q| Profiled::new(Layer::Ready, q),
        |w| Profiled::new(Layer::WaitIndex, w),
    );
    #[cfg(target_os = "none")]
    let dispatcher = dispatcher
        .with_alarm_guard(ThreadLock::new(()))
        .with_deadline_cpus(
            platform.interrupts.clone(),
            0..=cpu_count() - 1,
        );
    let dispatcher = Arc::new(dispatcher.with_borrow_source(objects.clone()));
    let activities: Arc<dyn Activities> = dispatcher.clone();
    events.set_agent_subscriptions(activities.agent_subscriptions());
    let wakes = Arc::downgrade(&activities);
    objects.on_borrow_release(Arc::new(move |object, holder| {
        if let Some(service) = wakes.upgrade() {
            service.signal(&iface_activity::WaitCondition::BorrowReleased {
                object: object.clone(),
                holder: holder.clone(),
            });
        }
    }));
    let dispatch = activities.clone();
    let programs: Arc<dyn Programs> = Arc::new(
        ProgramRegistry::install(
            objects.clone(),
            Arc::new(move |caller, revision, program, env, input| {
                dispatch.launch_program(caller, revision, &program.entry, env, input)
            }),
            ThreadLock::new,
        )
        .expect("install programs"),
    );
    let contexts: Arc<dyn Contexts> = Arc::new(
        ContextService::install(objects.clone(), store.clone())
            .expect("install contexts")
            .with_shared_reads(mechanisms.share),
    );
    let pager = Pager::new_sharded(
        store.clone(),
        platform.clock.clone(),
        measure.clone(),
        // Concurrent admission, execution and reclaim can each touch different
        // images on behalf of one CPU.
        4 * cpu_count() as usize,
        |s| Profiled::new(Layer::Images, s),
    );
    let swap_service = swap.as_ref().map(|s| s.clone() as Arc<dyn SwapStore>);
    let pager = Arc::new(match swap {
        Some(swap) => pager.with_swap_store(swap),
        None => pager,
    });
    let periodic = Arc::new(periodic::Periodic::new(
        platform.clock.clone(),
        platform.entropy.clone(),
        events.clone(),
    ));
    registry.provide::<Arc<dyn iface_event::PeriodicEvents>>(periodic.clone());
    let runtime = Runtime::install_with(
        Services {
            objects: objects.clone(),
            events: bus,
            activities: activities.clone(),
            clock: platform.clock.clone(),
            entropy: platform.entropy.clone(),
            interfaces: Arc::new(Console(platform.serial.clone())),
            semantic_candidates,
        },
        Box::new(StoredType::new("agent", store.clone())),
        Some(agent_runtime::Lifecycle {
            contexts: contexts.clone(),
            pager: pager.clone(),
            measurements: measure,
            memory,
            current_cpu: cpu,
            idle_ns: if manual_reclaim { u64::MAX } else { IDLE_NS },
            // Manual reclaim lets the caller select the eviction population.
            image_budget_bytes: if manual_reclaim {
                usize::MAX
            } else {
                IMAGE_BUDGET_BYTES
            },
        }),
    )
    .expect("install agent runtime");
    let objects: Arc<dyn Objects> = objects;
    let catalog = executors::install(&runtime, &activities, &programs, &objects, builtins);
    let page_in_runtime = Arc::downgrade(&runtime);
    store.set_page_in_handler(Arc::new(move |owner| {
        let runtime = page_in_runtime
            .upgrade()
            .ok_or(iface_object::ObjectError::NotFound)?;
        match runtime.image(owner) {
            Ok(image) => {
                drop(image);
                Ok(())
            }
            Err(agent_runtime::RuntimeError::Object(error)) => Err(error),
            Err(_) => Err(iface_object::ObjectError::Storage),
        }
    }));
    let swap_enabled = mechanisms.swap && swap_service.is_some();
    runtime.enable_swap(swap_enabled);
    if swap_enabled && let Some(carriers) = delivery_carriers {
        #[cfg(target_os = "none")]
        let yield_carrier = agent_base::carriers::yield_now;
        #[cfg(not(target_os = "none"))]
        let yield_carrier = core::hint::spin_loop;
        runtime.enable_delivery_reads(carriers, cpu_count(), yield_carrier);
    }
    #[cfg(target_os = "none")]
    {
        let receiver = timers::install(
            &platform,
            submission,
            dispatcher,
            runtime.clone(),
            periodic.clone(),
            store.clone(),
        );
        registry.provide(receiver);
    }
    let publishing_host = runtime.clone();
    let bind_publication: iface_event::BindPublicationWait =
        Arc::new(move |wait| publishing_host.attach_publication_wait(wait));
    registry.provide(bind_publication);
    let host = runtime.clone();
    let environment = bound.clone();
    let attach: EnvironmentBinding = Arc::new(move |env| {
        environment.0.with(|slot| {
            host.attach_environments(&env);
            *slot = Some(env);
        })
    });
    registry.provide(attach);
    registry
        .provide::<Arc<dyn iface_object::CompletionWait>>(Arc::new(media::StorageWait::default()));
    registry.provide::<Arc<dyn ObjectStore>>(store);
    registry.provide(objects.clone());
    registry.provide(events.clone());
    registry.provide(activities.clone());
    registry.provide(programs.clone());
    registry.provide(contexts.clone());
    registry.provide::<Arc<dyn AgentPaging>>(pager);
    if let Some(swap) = swap_service {
        registry.provide::<Arc<dyn SwapStore>>(swap);
    }
    registry.provide::<Arc<dyn KernelInterface>>(runtime.clone());
    registry.provide::<Arc<dyn iface_harness::HarnessHost>>(runtime.clone());
    registry.provide::<Arc<dyn iface_activity::CarrierService>>(runtime.clone());
    #[cfg(feature = "instrumentation")]
    registry.provide::<Arc<dyn iface_activity::carrier::ContentionMetrics>>(
        Arc::new(agent_runtime::contention::LockMetrics),
    );
    registry.provide::<Arc<dyn iface_object::AgentWorkingSet>>(runtime.clone());
    registry.provide::<Arc<dyn iface_object::AgentResourceOwners>>(runtime.clone());
    let direct: Arc<dyn iface_event::direct::DirectAgentCalls> = runtime.clone();
    events.set_direct_calls(Arc::downgrade(&direct));
    registry.provide(runtime.clone());
    registry.provide(catalog);
    system::install(
        registry,
        system::BoundSystem {
            runtime,
            environment: bound,
            programs,
            objects,
            contexts,
            activities,
            clock: platform.clock,
            #[cfg(not(target_os = "none"))]
            periodic,
            configured_model,
        },
        measurements,
        cpu,
    );
    registry.before_run(executors::bind_catalog);
}
pub mod system;
