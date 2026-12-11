#![no_std]
#![cfg(target_os = "none")]
#![forbid(unsafe_code)]
extern crate alloc;

use agent_assembly::Registry;
use alloc::{boxed::Box, string::String, sync::Arc};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_object::ObjectId;
use iface_platform::Carriers;

#[path = "../../manual_claims.rs"]
mod claims;

fn manual_fixture(r: &Registry) -> claims::ManualClaims<'_> {
    claims::ManualClaims::new(r.require::<Arc<dyn iface_activity::Activities>>().as_ref())
}

#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod measurement;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod network;
#[cfg(all(target_os = "none", feature = "diagnostics"))]
mod storage_io;

#[cfg(all(target_os = "none", feature = "diagnostics"))]
pub fn configure(r: &mut Registry) {
    base_scenarios::configure(r);
    r.provide(iface_measure::BlockQueueObserver(storage_io::observe));
}

mod context_snapshot;
mod matcher;
mod organizer;
mod scheduler;
mod memory;
mod d52_flow;
mod trace_fields;
mod d52_scheduler;
mod d53;
mod d55;
mod d55_children;
mod d53_storage;
mod d53_events;
mod d53_io;
mod incremental;
mod model_wire;
mod http;
mod notifications;
mod ready;
mod congestion;
mod sessions;
mod ordering;
mod storage;
mod tool_cleanup;

pub fn run_scenario(r: &Registry, scenario: &str) {
    if scenario == "bench-q1-trace"
        && r.require::<Arc<dyn iface_platform::BootConfig>>().get("D55_TRACE_PAGING") == Some("1")
    {
        d55::memory(r);
    } else {
        r.run(scenario);
    }
}

#[cfg(feature = "retention")]
#[path = "../../d57/probes.rs"]
mod retention;

pub fn install(r: &mut Registry) {
    #[cfg(all(target_os = "none", feature = "paging-trace"))]
    if r.require::<Arc<dyn iface_platform::BootConfig>>().get("BASE_STACK_TRACE") == Some("1") {
        assert!(agent_base::memory::observe_carrier_stacks(trace_fields::stack_sample));
    }
    agent_web_probes::install(r);
    #[cfg(feature = "linux-scenarios")]
    linux_guest_probes::install(r);
    probe_trace_stream::install(r);
    #[cfg(all(target_os = "none", feature = "diagnostics"))]
    {
        measurement::install(r);
        network::install(r);
        storage_io::install(r);
    }
    #[cfg(feature = "retention")]
    retention::install(r);
    r.scenario("sched-policy", scheduler::run);
    r.scenario("semantic-subscribe", matcher::run);
    r.scenario("context-organize", organizer::run);
    r.scenario("context-organize-timer", organizer::timer);
    r.scenario("context-snapshot-burst", context_snapshot::context_snapshot_burst);
    r.scenario("test-subscription-load", congestion::run);
    r.scenario("d55-child-release", d55_children::run);
    r.scenario("test-d55-publish", d55::publish);
    r.scenario("test-d55-resident", d55::resident);
    r.scenario("test-d55-swap", d55::swap);
    r.scenario("test-d53", d53::run);
    r.scenario("test-d53-cli", d53::cli_gateway);
    r.scenario("test-d52-flow", d52_flow::run);
    r.scenario("test-d52-scheduler", d52_scheduler::run);
    r.scenario("test-context-append", incremental::context);
    r.scenario("test-gateway-replay", incremental::gateway);
    r.scenario("test-model-history", model_wire::history);
    r.scenario("test-model-large", model_wire::large);
    r.scenario("test-model-streams", model_wire::streams);
    http::install(r);
    r.scenario("test-commit-timers", storage::timers);
    r.scenario("test-ready-fifo", ready::run);
    r.scenario("test-tool-cleanup", tool_cleanup::run);
    r.scenario("test-session-versions", sessions::run);
    r.scenario("test-delete-boundary", ordering::deleted);
    r.scenario("test-graph-order", ordering::graph);
    r.scenario("test-commit-notify", notifications::run);
    r.scenario("test-context-growth", notifications::context_growth);
    r.scenario("test-heap-balance", memory::heap);
    r.scenario("test-memory-bytes", memory::bytes);
}

struct Member;
impl Harness for Member {
    fn step(&self, _: Input) -> Result<Step, String> {
        Ok(agent_services::system::step(Continuation::Finished))
    }
}

fn member(r: &Registry, name: &str) -> ObjectId {
    agent_services::system::mount(r, name, Arc::new(Member)).unwrap()
}

const LANES: usize = 8;
fn host_gate(r: &Registry) {
    let serial = r.require::<Arc<dyn iface_serial::SerialDevice>>();
    loop {
        match serial.try_read().unwrap() {
            Some(b'g') => return,
            None => agent_base::carriers::yield_now(),
            Some(b'\r' | b'\n') => (),
            Some(byte) => panic!("unexpected host gate {byte}"),
        }
    }
}

fn parallel(r: &Registry, work: impl Fn(usize) + Send + Sync + 'static) {
    assert_eq!(agent_base::smp::count() as usize, LANES);
    let arrivals = AtomicUsize::new(0);
    let run = Arc::new(move |cpu| {
        rendezvous(&arrivals, LANES);
        work(cpu);
    });
    let carriers = r.require::<Arc<dyn Carriers>>();
    for cpu in 1..LANES {
        let run = run.clone();
        carriers
            .dispatch(cpu as u32, Box::new(move || run(cpu)))
            .unwrap();
    }
    run(0);
    agent_base::carriers::run_until_idle();
}

// A monotonically increasing arrival count is shared by all phases of one team.
fn rendezvous(arrivals: &AtomicUsize, target: usize) {
    arrivals.fetch_add(1, Ordering::AcqRel);
    while arrivals.load(Ordering::Acquire) < target {
        core::hint::spin_loop();
    }
}
