//! Replay intervals share one guest clock. A wall-clock nanosecond belongs to
//! model wait first, then recorded tool work, then the remaining replay time.
use alloc::{collections::BTreeMap, vec::Vec};
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub(super) struct Intervals(BTreeMap<u64, u64>);

impl Intervals {
    pub fn insert(&mut self, mut start: u64, mut end: u64) {
        if end <= start {
            return;
        }
        if let Some((&a, &b)) = self.0.range(..=start).next_back()
            && b >= start
        {
            if b >= end {
                return;
            }
            start = a;
            self.0.remove(&a);
        }
        while let Some((&a, &b)) = self.0.range(start..=end).next() {
            self.0.remove(&a);
            end = end.max(b);
        }
        self.0.insert(start, end);
    }

    pub fn within(&self, start: u64, end: u64) -> u64 {
        self.0
            .range(..end)
            .map(|(&a, &b)| b.min(end).saturating_sub(a.max(start)))
            .sum()
    }
}

/// Outstanding timers use the guest clock. Recorded offsets constrain the next
/// launch only while its predecessor is still active. A missing timestamp or
/// the end of the turn fences all the outstanding work.
#[derive(Default)]
pub(super) struct ToolTimers(Vec<(Option<u64>, u64, u64)>);

impl ToolTimers {
    pub fn record(&mut self, at_ms: Option<u64>, start: u64, end: u64) {
        if start < end {
            self.0.push((at_ms, start, end));
        }
    }

    pub fn deadline(&mut self, now: u64, next_ms: Option<u64>) -> Option<u64> {
        self.0.retain(|&(_, _, end)| end > now);
        self.0
            .iter()
            .map(|&(at_ms, start, end)| {
                next_ms
                    .zip(at_ms)
                    .and_then(|(next, at)| next.checked_sub(at))
                    .map_or(end, |ms| {
                        end.min(start.saturating_add(ms.saturating_mul(1_000_000)))
                    })
            })
            .filter(|&deadline| deadline > now)
            .max()
    }
}

#[derive(Default)]
pub(super) struct Timing {
    pub models: Intervals,
    pub tools: Intervals,
    pub placeholders: Intervals,
}
impl Timing {
    pub fn partition(
        &self,
        start: u64,
        end: u64,
        active_models: impl Iterator<Item = (u64, u64, bool)>,
    ) -> Value {
        let mut combined = self.models.clone();
        let mut placeholders = self.placeholders.clone();
        for (begin, until, placeholder) in active_models {
            combined.insert(begin, until);
            if placeholder {
                placeholders.insert(begin, until);
            }
        }
        let model = combined.within(start, end);
        for (&a, &b) in &self.tools.0 {
            combined.insert(a, b);
        }
        let busy = combined.within(start, end);
        let tool = busy - model;
        // Time with at least one placeholder in flight, including concurrent
        // recorded requests. Both numerator and denominator are interval unions.
        let missing = placeholders.within(start, end);
        let share_ppm = (u128::from(missing) * 1_000_000)
            .checked_div(u128::from(model))
            .map(|v| v as u64);
        json!({"model_ns":model,"tool_ns":tool,"system_ns":end-start-busy,
               "model_tool_overlap_ns":self.tools.within(start,end)-tool,
               "model_placeholder_ns":missing,"model_placeholder_share_ppm":share_ppm})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_and_concurrent_intervals_partition_wall_once() {
        let mut timing = Timing::default();
        for (a, b) in [(22, 30), (5, 12), (7, 9), (12, 20)] {
            timing.models.insert(a, b);
        }
        for (a, b) in [(8, 15), (18, 25), (33, 40), (29, 31)] {
            timing.tools.insert(a, b);
        }
        timing.placeholders.insert(13, 19);
        timing.placeholders.insert(16, 20);
        assert_eq!(
            timing.partition(10, 35, [(34, 35, true)].into_iter()),
            json!({"model_ns":19,"tool_ns":4,"system_ns":2,"model_tool_overlap_ns":12,
                   "model_placeholder_ns":8,"model_placeholder_share_ppm":421052})
        );
        assert!(
            timing.partition(0, 0, core::iter::empty())["model_placeholder_share_ppm"].is_null()
        );
        assert_eq!(timing.partition(0, 0, core::iter::empty())["system_ns"], 0);
    }
}
