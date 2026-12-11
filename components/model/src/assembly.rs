//! Boot assembly for the HTTP provider, scheduler and its carrier pump.
use crate::{
    config::Endpoint,
    provider::OpenAiProvider,
    scheduler::{Policy, Scheduler, Services, State},
    usage::UsageOwners,
};
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{string::ToString, sync::Arc};
use iface_context::Contexts;
use iface_event::{CandidateSink, Events};
use iface_http::HttpClient;
use iface_measure::Measurements;
use iface_model::*;
use iface_platform::{BootConfig, Clock, Entropy, Locked, MechanismSwitches, MemoryAccounting, UtcClock};

/// Provider defaults and optional observation supplied by the embedding kernel.
#[derive(Default)]
pub struct ModelOptions {
    pub fallback_endpoint: Option<Endpoint>,
    pub timing: Option<fn(&'static str, u64, u64)>,
    pub profile_calls: bool,
    pub publication: Option<Arc<dyn Fn(&iface_event::Event) + Send + Sync>>,
}

pub fn install(r: &mut Registry, options: ModelOptions) -> ConfiguredModel {
    let client = r
        .get::<Arc<dyn HttpClient>>()
        .cloned()
        .ok_or(MODEL_CONFIGURATION)?;
    let config = r.get::<Arc<dyn BootConfig>>().map(Arc::as_ref);
    let (endpoint, policy) = crate::config::settings(config, options.fallback_endpoint, || {
        queue_capacity(
            r.get::<Arc<dyn MemoryAccounting>>()
                .and_then(|m| m.capacity_bytes()),
        )
    })
    .map_err(|error| error.to_string())?
    .ok_or(MODEL_CONFIGURATION)?;
    let provider: Arc<dyn Provider> = Arc::new(OpenAiProvider {
        encoded: Default::default(),
        client,
        contexts: Arc::clone(r.require()),
        target: endpoint.target.clone(),
        utc: r.get::<Arc<dyn UtcClock>>().cloned(),
        headers: endpoint.headers(),
    });
    r.provide(policy);
    if r.get::<UsageOwners>().is_none()
        && let Some(owners) = r.get::<Arc<dyn iface_object::AgentResourceOwners>>().cloned()
    {
        r.provide(UsageOwners::new(owners));
    }
    let scheduler = Scheduler::observed(
        services(
            r,
            provider.clone(),
            r.get::<Arc<dyn Measurements>>().cloned(),
            r.get::<fn() -> u32>().copied().unwrap_or(|| 0),
        ),
        policy,
        ThreadLock::new(State::default()),
        Some(options.timing.unwrap_or(agent_base::timing::mark)),
    )
    .with_usage_owners(r.get())
    .profile_calls(options.profile_calls);
    let host = r.require::<Arc<dyn iface_harness::HarnessHost>>().clone();
    let scheduler = scheduler.on_early_result(Arc::new(move |owner, request| {
        host.deliver_reply(owner, iface_harness::Reply::Model { request: request.clone() }).is_ok()
    }));
    let scheduler = if let Some(observer) = options.publication {
        scheduler.on_publication(observer)
    } else {
        scheduler
    };
    let enabled = r
        .get::<Arc<dyn MechanismSwitches>>()
        .is_none_or(|switches| {
            switches
                .register(iface_platform::parameters::MODEL_IO, true)
                .expect("model I/O mechanism")
        });
    #[cfg(target_os = "none")]
    let scheduler = scheduler
        .on_admission(crate::pump::admitted)
        .on_timer_change(crate::pump::timer_changed);
    let scheduler = Arc::new(if enabled {
        scheduler
    } else {
        scheduler.without_connection_pool()
    });
    r.provide(TransportSecurity {
        https: endpoint.target.starts_with("https://"),
        authenticated: endpoint.authenticated(),
    });
    r.provide(provider);
    r.provide::<Arc<dyn ModelIo>>(scheduler.clone());
    r.provide::<Arc<dyn ModelControl>>(scheduler.clone());
    #[cfg(target_os = "none")]
    crate::pump::install(r);
    Ok((endpoint.model, scheduler))
}

fn services(
    r: &Registry,
    provider: Arc<dyn Provider>,
    measurements: Option<Arc<dyn Measurements>>,
    current_cpu: fn() -> u32,
) -> Services {
    Services {
        activities: Arc::clone(r.require()),
        contexts: Arc::clone(r.require::<Arc<dyn Contexts>>()),
        events: Arc::clone(r.require::<Arc<dyn Events>>()),
        clock: Arc::clone(r.require::<Arc<dyn Clock>>()),
        entropy: Arc::clone(r.require::<Arc<dyn Entropy>>()),
        candidates: Arc::clone(r.require::<CandidateSink>()),
        provider,
        measurements,
        current_cpu,
    }
}

/// An independent queue using the installed provider and policy. The caller
/// owns every poll and supplies its completion timing and synchronization.
pub fn manual_driver<L: Locked<State> + Send + Sync + 'static>(
    r: &Registry,
    lock: fn(State) -> L,
    current_cpu: fn() -> u32,
    timing: fn(&'static str, u64, u64),
    profile_calls: bool,
) -> impl ModelIo + ModelControl + use<L> {
    Scheduler::observed(
        services(r, Arc::clone(r.require()), None, current_cpu),
        *r.require::<Policy>(),
        lock(State::default()),
        Some(timing),
    )
    .with_usage_owners(r.get())
    .profile_calls(profile_calls)
}

fn queue_capacity(managed: Option<u64>) -> usize {
    let maximum = Policy::default().capacity;
    // One admission per 4 KiB of managed memory. Queued records are allocated on demand.
    managed.map_or(maximum, |bytes| {
        (bytes / 4096).clamp(32, maximum as u64) as usize
    })
}

#[test]
fn queue_capacity_uses_reported_memory_with_bounded_defaults() {
    assert_eq!(queue_capacity(Some(0)), 32);
    assert_eq!(queue_capacity(Some(16 << 20)), 4096);
    assert_eq!(queue_capacity(Some(512 << 20)), 16384);
    assert_eq!(queue_capacity(Some(u64::MAX)), 16384);
    assert_eq!(queue_capacity(None), Policy::default().capacity);
}
