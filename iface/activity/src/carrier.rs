//! Servicing admitted wakes and observing contention on their carriers.
use alloc::string::String;
use iface_object::ObjectId;

/// An embedding can service ingress and ready work on a carrier it already owns.
/// The counts distinguish admissions from executions, which can occur on different CPUs.
pub trait CarrierService: Send + Sync {
    /// The optional observer receives the activity ID and the guest times in
    /// nanoseconds when inbox admission was requested and acquired.
    fn service_carrier(
        &self,
        cpu: u32,
        admitted: Option<&mut dyn FnMut(ObjectId, u64, u64)>,
    ) -> Result<(usize, usize), String>;
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Phase {
    Off,
    Publish,
    Drain,
}

/// Sampling phases change only after the carriers in the preceding window have joined.
/// Providers enumerate the lock layers they actually measure.
pub trait ContentionMetrics: Send + Sync {
    fn select(&self, phase: Phase);
    /// Elapsed execution, wait nested in execution, and total lock wait, in nanoseconds.
    fn cpu_times(&self, cpu: usize) -> (u64, u64, u64);
    fn layers(&self) -> &[&str];
    /// Calls, overlapping acquisitions, handoffs, wait nanoseconds, held nanoseconds.
    /// Read a Publish or Drain phase and a layer from the current provider.
    fn totals(&self, phase: Phase, layer: usize) -> [u64; 5];
}
