//! Static event names used by subsystem timing producers and subscribers.
//! Durations use nanoseconds. The producer supplies the value and object or CPU
//! identifier without allocating or formatting a name on the sampling path.

pub mod sched {
    pub const BUSY_DISPATCHES: &str = "sched.busy_dispatches";
    pub const CARRIER_SWITCHES: &str = "sched.carrier_switches";
    pub const DEFERRED_MAX_NS: &str = "sched.deferred_max_ns";
    pub const DEFERRED_SWITCHES: &str = "sched.deferred_switches";
    pub const DEFERRED_TOTAL_NS: &str = "sched.deferred_total_ns";
    pub const DISPATCH_BROADCASTS: &str = "sched.dispatch_broadcasts";
    pub const HALT_PPM: &str = "sched.halt_ppm";
    pub const IPI_OBSERVERS: &str = "sched.ipi_observers";
    pub const IRQ_ALLOCATIONS: &str = "sched.irq_allocations";
    pub const WAITED_FOR_TICK: &str = "sched.waited_for_tick";
    pub const WAKE_IPIS: &str = "sched.wake_ipis";
}

pub mod mm {
    pub const CODE_PUBLISH_NMIS: &str = "mm.code_publish_nmis";
    pub const STACK_ZEROED_BYTES: &str = "mm.stack_zeroed_bytes";
}

pub mod stream {
    pub const BINDING_FRAME_ENTRIES: &str = "stream.binding_frame_entries";
    pub const BINDING_FRAME_HITS: &str = "stream.binding_frame_hits";
    pub const BINDING_FRAMES: &str = "stream.binding_frames";
    pub const BUILTIN_ALLOCATIONS: &str = "stream.builtin_allocations";
    pub const CODE_BATCH_FRAGMENTS: &str = "stream.code_batch_fragments";
    pub const CONSTANT_READ_NS: &str = "stream.constant_read_ns";
    pub const CONSTANT_WRITE_NS: &str = "stream.constant_write_ns";
    pub const COPIED_REGION_BYTES: &str = "stream.copied_region_bytes";
    pub const DIRECT_BOUNDARY_NS: &str = "stream.direct_boundary_ns";
    pub const DIRECT_PLANS: &str = "stream.direct_plans";
    pub const DIRECT_PREPARE_NS: &str = "stream.direct_prepare_ns";
    pub const DIRECT_REPLAY_NS: &str = "stream.direct_replay_ns";
    pub const DIRECT_RUN_NS: &str = "stream.direct_run_ns";
    pub const DIRTY_EDGE_DISPATCH_NS: &str = "stream.dirty_edge_dispatch_ns";
    pub const DIRTY_PAGES: &str = "stream.dirty_pages";
    pub const DISPATCH_BOUNDARY_NS: &str = "stream.dispatch_boundary_ns";
    pub const INDEXED_READ_NS: &str = "stream.indexed_read_ns";
    pub const INDEXED_WRITE_NS: &str = "stream.indexed_write_ns";
    pub const INSTRUCTIONS_PER_MEMORY_OP: &str = "stream.instructions_per_memory_op";
    pub const LINK_BOUNDARY_NS: &str = "stream.link_boundary_ns";
    pub const LINK_PATCH_NS: &str = "stream.link_patch_ns";
    pub const LINK_PUBLISH_NS: &str = "stream.link_publish_ns";
    pub const LINK_REPLAY_NS: &str = "stream.link_replay_ns";
    pub const LINK_WALK_NS: &str = "stream.link_walk_ns";
    pub const MEMORY_OP_NS: &str = "stream.memory_op_ns";
    pub const MEMORY_PROBE_OVERHEAD_NS: &str = "stream.memory_probe_overhead_ns";
    pub const NATIVE_TRANSFERS: &str = "stream.native_transfers";
    pub const PLAN_ENTRIES: &str = "stream.plan_entries";
    pub const PLAN_HITS: &str = "stream.plan_hits";
    pub const REGION_INTERFACE_NS: &str = "stream.region_interface_ns";
    pub const RETURNS_PER_BOUNDARY: &str = "stream.returns_per_boundary";
    pub const STORE_EXITS: &str = "stream.store_exits";
}

pub mod cli {
    pub const DISPATCH_CPU: &str = "cli.dispatch_cpu";
}

pub mod agent {
    pub const EVICTED_TO_LANE: &str = "agent.evicted_to_lane";
    pub const LANES_IN_FLIGHT: &str = "agent.lanes_in_flight";
    pub const PROJECTION_COPY_BYTES: &str = "agent.projection_copy_bytes";
}

pub mod env {
    pub const DIRTY_PUBLICATIONS: &str = "env.dirty_publications";
    pub const DIRTY_PUBLISH_SETUP_NS: &str = "env.dirty_publish_setup_ns";
    pub const DIRTY_PUBLISH_WAIT_NS: &str = "env.dirty_publish_wait_ns";
    pub const LOCKS: &str = "env.locks";
}

pub mod net {
    pub const ACKS: &str = "net.acks";
    pub const DATA_SEGMENTS: &str = "net.data_segments";
    pub const DELAYED_ACKS: &str = "net.delayed_acks";
    pub const DROPPED: &str = "net.dropped";
    pub const READ_WAITERS: &str = "net.read_waiters";
    pub const RETRANSMISSIONS: &str = "net.retransmissions";
}

pub mod event {
    pub const UNOBSERVED_ALLOCATIONS: &str = "event.unobserved_allocations";
    pub const UNOBSERVED_PUBLICATIONS: &str = "event.unobserved_publications";
    pub const UNRELATED_EVENT_UPDATES: &str = "event.unrelated_event_updates";
}

pub mod block {
    pub const COMPLETION_WAKES: &str = "block.completion_wakes";
}
