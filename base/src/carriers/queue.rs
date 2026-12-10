use iface_platform::CpuId;

/// Number of ordinary carrier slots per CPU, excluding its interrupt worker.
pub const CAPACITY: usize = 32;

/// A slot belongs to at most one queue. Slot zero represents the BSP boot thread.
pub(super) struct Fifo {
    slots: [u8; CAPACITY + 2],
    head: usize,
    pub(super) len: usize,
}

impl Fifo {
    pub(super) const fn new() -> Self {
        Self {
            slots: [0; CAPACITY + 2],
            head: 0,
            len: 0,
        }
    }
    pub(super) fn push(&mut self, slot: usize) {
        assert!(self.len < self.slots.len());
        self.slots[(self.head + self.len) % self.slots.len()] = slot as u8;
        self.len += 1;
    }
    pub(super) fn pop(&mut self) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let slot = self.slots[self.head];
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        Some(slot as usize)
    }
    /// Move the first eligible slot to the head without disturbing the survivors.
    pub(super) fn take_first(&mut self, eligible: impl FnMut(usize) -> bool) -> Option<usize> {
        let offset = self.iter().position(eligible)?;
        let capacity = self.slots.len();
        for i in (1..=offset).rev() {
            self.slots
                .swap((self.head + i) % capacity, (self.head + i - 1) % capacity);
        }
        self.pop()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len).map(|offset| self.slots[(self.head + offset) % self.slots.len()] as usize)
    }

    pub(super) fn next_ready(
        &mut self,
        current: Option<Submission>,
        kind: impl Fn(usize) -> Option<Submission>,
    ) -> usize {
        // An IRQ worker can enqueue the device service that handles its wake.
        // Give that service its turn before returning to ordinary FIFO order.
        if current != Some(Submission::DeviceService) {
            let preferred = self.take_first(|slot| match kind(slot) {
                Some(Submission::DeviceService) => true,
                Some(Submission::InterruptWorker) => current != Some(Submission::InterruptWorker),
                _ => false,
            });
            if let Some(slot) = preferred {
                return slot;
            }
        }
        self.pop().unwrap_or(0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Submission {
    Pinned,
    Movable,
    DeviceService,
    InterruptWorker,
}

impl Submission {
    /// The preferred queue can fill after CPU selection. Try every other online
    /// CPU for an unstarted movable job, keeping bound jobs on their own CPU.
    pub(super) fn place<T>(
        self,
        first: CpuId,
        online: CpuId,
        mut enqueue: impl FnMut(CpuId) -> Option<T>,
    ) -> Option<(CpuId, T)> {
        if let Some(result) = enqueue(first) {
            return Some((first, result));
        }
        if matches!(self, Self::Movable | Self::DeviceService) {
            for offset in 1..online {
                let cpu = (first + offset) % online;
                if let Some(result) = enqueue(cpu) {
                    return Some((cpu, result));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_preferred_queue_defers_only_work_without_an_eligible_slot() {
        for mode in [Submission::Movable, Submission::DeviceService] {
            let mut visits = alloc::vec::Vec::new();
            let mut job = Some(71);
            let result = mode.place(2, 3, |cpu| {
                visits.push(cpu);
                if cpu == 0 { job.take() } else { None }
            });
            assert_eq!(result, Some((0, 71)));
            assert_eq!(visits, [2, 0]);
            assert_eq!(job, None);

            visits.clear();
            let full = mode.place(2, 3, |cpu| {
                visits.push(cpu);
                None::<()>
            });
            assert_eq!(full, None);
            assert_eq!(visits, [2, 0, 1]);
        }
        for mode in [Submission::Pinned, Submission::InterruptWorker] {
            let mut visits = alloc::vec::Vec::new();
            let pinned = mode.place(2, 3, |cpu| {
                visits.push(cpu);
                (cpu == 0).then_some(())
            });
            assert_eq!(pinned, None);
            assert_eq!(visits, [2]);
        }
    }

    #[test]
    fn selection_preserves_fifo_across_wraparound() {
        let mut q = Fifo::new();
        for i in 0..CAPACITY {
            q.push(i);
            assert_eq!(q.pop(), Some(i));
        }
        for i in 0..CAPACITY {
            q.push(i);
        }
        assert_eq!(q.take_first(|_| false), None);
        for slot in [0, 3, CAPACITY - 1] {
            assert_eq!(q.take_first(|s| s == slot), Some(slot));
        }
        assert!(q.iter().eq((1..CAPACITY - 1).filter(|&s| s != 3)));
    }

    #[test]
    fn interrupt_worker_hands_off_to_the_new_device_service() {
        use Submission::*;
        let kind = |slot: usize| {
            [
                None,
                Some(Pinned),
                Some(InterruptWorker),
                Some(DeviceService),
            ][slot]
        };
        let mut ready = Fifo::new();
        ready.push(2);
        ready.push(1);
        assert_eq!(ready.next_ready(kind(1), kind), 2);
        ready.push(3); // the interrupt worker dispatches a device service
        ready.push(2); // still runnable when preempted
        assert_eq!(ready.next_ready(kind(2), kind), 3);
        assert_eq!(ready.next_ready(kind(3), kind), 1);
    }

    #[test]
    fn interrupt_worker_cannot_prioritize_itself_over_ordinary_work() {
        let kind = |slot: usize| {
            [
                None,
                Some(Submission::Movable),
                Some(Submission::InterruptWorker),
            ][slot]
        };
        let mut ready = Fifo::new();
        ready.push(1);
        ready.push(2);
        assert_eq!(ready.next_ready(kind(2), kind), 1);
    }
}
