//! Optional measurements of in-memory mutations and image paging. Each phase
//! reports its own work units, such as bytes, pages or operations.

pub trait CommitProbe: Send + Sync {
    fn now_ns(&self) -> u64;
    fn record(&self, phase: &'static str, begin: u64, units: u64);
    /// A measured quantity at a completed stage, independent of span duration.
    fn count(&self, phase: &'static str, units: usize) {
        if self.commit_timing() {
            self.record(phase, self.now_ns(), units as u64);
        }
    }
    fn commit_timing(&self) -> bool {
        true
    }
    fn turns(&self) -> Option<&dyn TurnProbe> {
        None
    }
}

/// Optional causal measurements across asynchronous service calls. Subject
/// and related IDs stay valid when an activity moves to another carrier.
pub trait TurnProbe: Send + Sync {
    fn now_ns(&self) -> u64;
    fn span(
        &self,
        phase: &'static str,
        subject: &crate::ObjectId,
        related: Option<&crate::ObjectId>,
        begin: u64,
        end: u64,
        value: u64,
    );
    fn allocation(&self, class: &'static str, physical: u64, logical: u64);
    fn volume_sample(&self, allocated: u64);
}

pub struct TurnSpan<'a> {
    probe: &'a dyn TurnProbe,
    phase: &'static str,
    subject: &'a crate::ObjectId,
    related: Option<&'a crate::ObjectId>,
    begin: u64,
}

impl<'a> TurnSpan<'a> {
    pub fn start(
        probe: Option<&'a dyn TurnProbe>,
        phase: &'static str,
        subject: &'a crate::ObjectId,
        related: Option<&'a crate::ObjectId>,
    ) -> Option<Self> {
        let probe = probe?;
        Some(Self {
            probe,
            phase,
            subject,
            related,
            begin: probe.now_ns(),
        })
    }
}

impl Drop for TurnSpan<'_> {
    fn drop(&mut self) {
        self.probe.span(
            self.phase,
            self.subject,
            self.related,
            self.begin,
            self.probe.now_ns(),
            0,
        );
    }
}

pub struct CommitSpan<'a> {
    probe: Option<&'a dyn CommitProbe>,
    phase: &'static str,
    begin: u64,
    units: u64,
}

impl<'a> CommitSpan<'a> {
    pub fn new(probe: Option<&'a dyn CommitProbe>, phase: &'static str, units: usize) -> Self {
        let probe = probe.filter(|p| p.commit_timing());
        Self {
            probe,
            phase,
            begin: probe.map_or(0, |p| p.now_ns()),
            units: units as u64,
        }
    }
}

impl Drop for CommitSpan<'_> {
    fn drop(&mut self) {
        if let Some(probe) = self.probe {
            probe.record(self.phase, self.begin, self.units);
        }
    }
}
