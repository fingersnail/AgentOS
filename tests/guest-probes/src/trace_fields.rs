//! Projection from subsystem tracepoints to the recorded workload fields.
use iface_measure::tracepoint::{agent, block, cli, env, event, mm, net, sched, stream};

pub(super) fn d52(name: &str) -> Option<&'static str> {
    Some(match name {
        mm::STACK_ZEROED_BYTES => "stack_zeroed_bytes",
        sched::CARRIER_SWITCHES => "carrier_switches",
        sched::DISPATCH_BROADCASTS => "dispatch_broadcasts",
        stream::COPIED_REGION_BYTES => "copied_region_bytes",
        stream::DIRECT_BOUNDARY_NS => "boundary_ns",
        stream::DIRECT_PREPARE_NS => "direct_prepare_ns",
        stream::DIRECT_REPLAY_NS => "direct_replay_ns",
        stream::DIRECT_RUN_NS => "direct_run_ns",
        stream::DIRTY_PAGES => "dirty_pages",
        stream::LINK_BOUNDARY_NS => "boundary_ns",
        stream::LINK_PATCH_NS => "link_patch_ns",
        stream::LINK_PUBLISH_NS => "link_publish_ns",
        stream::LINK_REPLAY_NS => "link_replay_ns",
        stream::LINK_WALK_NS => "link_walk_ns",
        stream::STORE_EXITS => "store_exits",
        _ => return None,
    })
}

pub(super) fn d53(name: &str) -> Option<&'static str> {
    Some(match name {
        agent::EVICTED_TO_LANE => "evicted_to_lane",
        agent::LANES_IN_FLIGHT => "lanes_in_flight",
        agent::PROJECTION_COPY_BYTES => "projection_copy_bytes",
        block::COMPLETION_WAKES => "completion_wakes",
        cli::DISPATCH_CPU => "cli_dispatch_cpu",
        env::DIRTY_PUBLICATIONS => "dirty_publications",
        env::DIRTY_PUBLISH_SETUP_NS => "dirty_publish_setup_ns",
        env::DIRTY_PUBLISH_WAIT_NS => "dirty_publish_wait_ns",
        env::LOCKS => "environment_locks",
        event::UNOBSERVED_ALLOCATIONS => "unobserved_allocations",
        event::UNOBSERVED_PUBLICATIONS => "unobserved_publications",
        event::UNRELATED_EVENT_UPDATES => "unrelated_event_updates",
        mm::CODE_PUBLISH_NMIS => "code_publish_nmis",
        net::ACKS => "acks",
        net::DATA_SEGMENTS => "data_segments",
        net::DELAYED_ACKS => "delayed_acks",
        net::DROPPED => "net_dropped",
        net::READ_WAITERS => "read_waiters",
        net::RETRANSMISSIONS => "retransmissions",
        sched::BUSY_DISPATCHES => "busy_dispatches",
        sched::DEFERRED_MAX_NS => "deferred_max_ns",
        sched::DEFERRED_SWITCHES => "deferred_switches",
        sched::DEFERRED_TOTAL_NS => "deferred_total_ns",
        sched::IPI_OBSERVERS => "ipi_observers",
        sched::IRQ_ALLOCATIONS => "irq_allocations",
        sched::WAITED_FOR_TICK => "waited_for_tick",
        sched::WAKE_IPIS => "wake_ipis",
        stream::BINDING_FRAMES => "binding_frames",
        stream::BINDING_FRAME_ENTRIES => "binding_frame_entries",
        stream::BINDING_FRAME_HITS => "binding_frame_hits",
        stream::BUILTIN_ALLOCATIONS => "builtin_allocations",
        stream::CODE_BATCH_FRAGMENTS => "code_batch_fragments",
        stream::CONSTANT_READ_NS => "constant_read_ns",
        stream::CONSTANT_WRITE_NS => "constant_write_ns",
        stream::DIRECT_BOUNDARY_NS => "boundary_ns",
        stream::DIRECT_PLANS => "direct_plans",
        stream::DIRTY_EDGE_DISPATCH_NS => "dirty_edge_dispatch_ns",
        stream::DISPATCH_BOUNDARY_NS => "boundary_ns",
        stream::INDEXED_READ_NS => "indexed_read_ns",
        stream::INDEXED_WRITE_NS => "indexed_write_ns",
        stream::INSTRUCTIONS_PER_MEMORY_OP => "instructions_per_memory_op",
        stream::MEMORY_OP_NS => "memory_op_ns",
        stream::MEMORY_PROBE_OVERHEAD_NS => "memory_probe_overhead_ns",
        stream::NATIVE_TRANSFERS => "native_transfers",
        stream::PLAN_ENTRIES => "plan_entries",
        stream::PLAN_HITS => "plan_hits",
        stream::REGION_INTERFACE_NS => "region_interface_ns",
        stream::RETURNS_PER_BOUNDARY => "returns_per_boundary",
        _ => return None,
    })
}


#[cfg(all(target_os = "none", feature = "paging-trace"))]
pub(super) fn stack_sample(s: agent_base::memory::CarrierStackSample) {
    agent_base::machine::print(format_args!(
        concat!(
            r#"q1 trace {{"kind":"memory","phase":"{}","ns":{},"slots":{},"peak_slots":{},"cached":{},"stack_pool_bytes":{},"largest_free_bytes":{},"heap_peak_bytes":{}}}"#,
            "\n"
        ),
        s.phase, s.time_ns, s.slots, s.peak_slots, s.cached, s.stack_pool_bytes,
        s.largest_free_bytes, s.heap_peak_bytes,
    ));
}
