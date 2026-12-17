use crate::contention::{Layer, Profiled};
use alloc::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
};
use core::sync::atomic::{AtomicU16, Ordering};
use iface_event::{Event, Events, PartitionedWakes, WAKE_PARTITIONS, wake_partition};
use iface_object::ObjectId;
use iface_platform::{Clock, Locked};

pub(super) struct Receipt {
    permit: Option<iface_event::WakePermit>,
    batch_permit: Option<Arc<iface_event::WakePermit>>,
    pub lane: usize,
    pub owner: Arc<ObjectId>,
    pub event: Arc<Event>,
    pub locked: u64,
}

impl Receipt {
    /// Keep this owner's dequeue reservation through the first Harness step.
    /// If activity creation fails, the receipt still owns the same reservation.
    pub fn batch_permit(&mut self) -> Option<Arc<iface_event::WakePermit>> {
        if let Some(permit) = self.permit.take() {
            self.batch_permit = Some(Arc::new(permit));
        }
        self.batch_permit.clone()
    }
}

/// Partitions which had a head but did not grant a permit. A competing
/// consumer may have taken it, or the owner's gate may still be held.
pub(super) struct Miss(pub u16);

pub(super) struct Admissions {
    lanes: [Profiled<VecDeque<Receipt>>; WAKE_PARTITIONS],
    /// A permit is held across retries only after admission of its owner failed.
    held: AtomicU16,
    receiver: agent_base::sync::ThreadLock<Option<iface_event::WakeReceiverNotice>>,
}

impl Admissions {
    pub fn new() -> Self {
        Self {
            lanes: core::array::from_fn(|_| Profiled::new(Layer::Admission, VecDeque::new())),
            held: AtomicU16::new(0),
            receiver: agent_base::sync::ThreadLock::new(None),
        }
    }

    pub fn set_receiver(&self, receiver: iface_event::WakeReceiverNotice) {
        self.receiver.with(|slot| *slot = Some(receiver.clone()));
        // These receipts have already left the event provider. Its registration
        // notification covers only the deliveries which are still in its queues.
        let mask = self.held.load(Ordering::Acquire);
        if mask != 0 {
            receiver(mask);
        }
    }

    pub fn claim(
        &self,
        index: &dyn PartitionedWakes,
        blocked: &BTreeSet<ObjectId>,
        cpu: usize,
        clock: Option<&dyn Clock>,
    ) -> Result<Receipt, Miss> {
        let mut examined = 0u16;
        while let Some(i) = self.next_lane(index, cpu, examined) {
            if self.held.load(Ordering::Acquire) & (1 << i) != 0
                && let Some(mut r) = self.lanes[i].with(|q| {
                    let pos = q.iter().position(|r| !blocked.contains(r.owner.as_ref()))?;
                    let r = q.remove(pos);
                    if q.is_empty() {
                        self.held.fetch_and(!(1 << i), Ordering::Release);
                    }
                    r
                })
            {
                r.locked = clock.map_or(0, Clock::now_ns);
                return Ok(r);
            }
            if let Some((owner, event, permit)) = index.reserve_shared_wake(i, blocked) {
                return Ok(Receipt {
                    lane: i,
                    owner,
                    event,
                    permit: Some(permit),
                    batch_permit: None,
                    locked: clock.map_or(0, Clock::now_ns),
                });
            }
            examined |= 1 << i;
        }
        Err(Miss(examined))
    }

    fn next_lane(
        &self,
        index: &dyn PartitionedWakes,
        cpu: usize,
        examined: u16,
    ) -> Option<usize> {
        // Spread equal-sequence recipients of the same publication over the
        // partitions. The minimum below still gives older events precedence.
        let start = cpu.wrapping_mul(WAKE_PARTITIONS / 2 + 1) % WAKE_PARTITIONS;
        let retry = self.held.load(Ordering::Acquire) & !examined;
        if retry != 0 {
            return (0..WAKE_PARTITIONS)
                .map(|offset| (start + offset) % WAKE_PARTITIONS)
                .find(|i| retry & (1 << i) != 0);
        }
        index.oldest_partition(start, examined)
    }

    pub fn held_mask(&self) -> u16 {
        self.held.load(Ordering::Acquire)
    }

    pub fn has_held(&self) -> bool {
        self.held_mask() != 0
    }

    pub fn pending(&self, index: &dyn PartitionedWakes, Miss(mut examined): Miss) -> bool {
        // The last claim already ruled out every other partition. New
        // publications set PENDING or submit after disarm. Only revisit
        // heads that raced reservation, plus receipts outside the index.
        while examined != 0 {
            let i = examined.trailing_zeros() as usize;
            if index.has_reservable_wake(i) {
                return true;
            }
            examined &= examined - 1;
        }
        self.has_held()
    }

    pub fn resume(&self, receipt: Receipt, live: impl FnOnce() -> bool) {
        let mask = 1 << receipt.lane;
        if self.requeue(receipt, live)
            && let Some(receiver) = self.receiver.with(|slot| slot.clone())
        {
            receiver(mask);
        }
    }

    /// A parked root and a failed activation retain the same receipt and permit.
    /// The caller decides when to signal: resume now or retry on a carrier.
    pub fn requeue(&self, receipt: Receipt, live: impl FnOnce() -> bool) -> bool {
        let i = receipt.lane;
        self.lanes[i].with(|q| {
            if !live() {
                return false;
            }
            q.push_front(receipt);
            if q.len() == 1 {
                self.held.fetch_or(1 << i, Ordering::Release);
            }
            true
        })
    }

    pub fn following(
        &self,
        events: &dyn Events,
        owner: &ObjectId,
        _permit: Option<Arc<iface_event::WakePermit>>,
        parked: Option<Receipt>,
    ) -> alloc::vec::Vec<Event> {
        let mut following = alloc::vec::Vec::new();
        if let Some(receipt) = &parked {
            following.push((*receipt.event).clone());
        }
        following.extend(events.drain(owner, iface_event::Delivery::Wake, usize::MAX));
        following
    }

    pub fn forget(&self, owner: &ObjectId) {
        let i = wake_partition(owner);
        self.lanes[i].with(|q| {
            let was_empty = q.is_empty();
            q.retain(|r| r.owner.as_ref() != owner);
            if !was_empty && q.is_empty() {
                self.held.fetch_and(!(1 << i), Ordering::Release);
            }
        });
    }
}
