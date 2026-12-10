//! Producers of ready activities, on the same clock as the terminal executor spans.
use crate::Recorder;
use iface_measure::{Batch, Measurements, Record};

pub(super) struct QueueTrace(pub(super) Recorder);

impl Measurements for QueueTrace {
    fn enabled(&self) -> bool {
        // Initial submissions precede the workload's regular measurement window.
        true
    }

    fn enable(&self, enabled: bool) {
        self.0.enable(enabled);
    }

    fn record(&self, row: Record) {
        // A transition out of Waiting uses the wait kind. Joining the ID and
        // timestamp to a RUNNING interval selects transitions that reached Ready.
        if (row.kind == "activity.state.ready" || row.kind.starts_with("activity.wait."))
            && let Some(activity) = &row.activity
        {
            agent_base::record_activity_queue(row.cpu, row.time_ns, activity.random);
        }
        self.0.record(row);
    }

    fn record_fixed(&self, row: iface_measure::FixedRecord) {
        if (row.kind == "activity.state.ready" || row.kind.starts_with("activity.wait."))
            && let Some(activity) = row.activity
        {
            agent_base::record_activity_queue(row.cpu, row.time_ns, activity.random);
        }
        self.0.record_fixed(row);
    }

    fn cpu_counters(&self, cpu: u32) -> Option<iface_measure::CpuCounters> {
        self.0.cpu_counters(cpu)
    }
    fn try_record_inline(&self, row: iface_measure::FixedRecord) -> bool {
        self.record_fixed(row);
        true
    }
    fn drain(&self, cpu: u32, limit: usize) -> Batch {
        self.0.drain(cpu, limit)
    }
    fn drain_values(&self, cpu: u32, limit: usize, visit: &mut dyn FnMut(&'static str, u64)) -> u64 {
        self.0.drain_values(cpu, limit, visit)
    }
}
