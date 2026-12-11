//! Observe accepted scheduling decisions and actual sealed reads during replay.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use iface_measure::Measurements;
use iface_model::ModelCounters;
use serde_json::{Value, json};

static READS: AtomicU64 = AtomicU64::new(0);
static SHARED: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static REUSED: AtomicU64 = AtomicU64::new(0);

// The trace is the only scenario using this per-boot model observer.
pub(crate) fn model_mark(kind: &'static str, a: u64, b: u64) {
    match kind {
        "model.sealed_reads" => {
            READS.fetch_add(a, Relaxed);
            SHARED.fetch_add(b, Relaxed);
        }
        "model.sealed_materialization" => {
            COPIED.fetch_add(a, Relaxed);
            REUSED.fetch_add(b, Relaxed);
        }
        _ => {}
    }
    agent_base::timing::mark(kind, a, b);
}

#[derive(Default)]
pub(super) struct PolicyCounts {
    dispatches: u64,
    peak_edges: Option<u64>,
    batches: u64,
    hints: u64,
    dependency_hints: u64,
    lost: u64,
}
impl PolicyCounts {
    pub fn drain(&mut self, measure: &dyn Measurements) {
        #[cfg(target_os = "none")]
        let cpus = agent_base::smp::count();
        #[cfg(not(target_os = "none"))]
        let cpus = 1;
        for cpu in 0..cpus {
            let lost = measure.drain_values(cpu, usize::MAX, &mut |kind, value| match kind {
                "activity.state.running" => self.dispatches += 1,
                "schedule.wait_edges" => {
                    self.peak_edges = Some(self.peak_edges.unwrap_or(0).max(value));
                }
                "schedule.hints" => {
                    self.batches += 1;
                    self.hints += value;
                }
                "schedule.dependency_hints" => self.dependency_hints += value,
                _ => {}
            });
            self.lost += lost;
        }
    }

    pub fn report(
        &self,
        before: ModelCounters,
        after: ModelCounters,
        subscription_rank_changes: Option<u64>,
    ) -> Value {
        // A lost record may contain the largest graph or another dispatch.
        let mut counts = json!({"scheduler_decisions": (self.lost == 0).then_some(self.dispatches),
            "peak_wait_edges": self.peak_edges.filter(|_| self.lost == 0),
            "policy_batches": self.batches, "placement_hints": self.hints,
            "dependency_hints": self.dependency_hints, "lost_measurements": self.lost,
            "sealed_reads": READS.load(Relaxed), "shared_reads": SHARED.load(Relaxed),
            "reused_reads": REUSED.load(Relaxed), "copied_bytes": COPIED.load(Relaxed),
            "model_io_requests": after.model_io_requests - before.model_io_requests,
            "direct_requests": after.direct_requests - before.direct_requests,
            "request_connections": after.request_connections - before.request_connections,
            "cached_input_tokens": after.prefix_cache_hits - before.prefix_cache_hits});
        if let Some(changes) = subscription_rank_changes {
            counts["subscription_rank_changes"] = changes.into();
        }
        counts
    }
}
