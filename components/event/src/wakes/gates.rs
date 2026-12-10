use super::{
    Arc, BTreeMap, ObjectId, ReleaseWakePermit, WakeOwner, WakePermit, WakeReceiverNotice, Weak,
};
use agent_base::sync::ThreadLock;
use core::sync::atomic::{AtomicU8, Ordering};
use iface_platform::Locked;

const HELD: u8 = 1;
const PENDING: u8 = 2;
const SLEEPING: u8 = 4;

type Held = ThreadLock<BTreeMap<u128, Arc<WakeGate>>>;

#[derive(Default)]
pub(super) struct WakeGate {
    state: AtomicU8,
    number: u128,
    sleeping: Weak<Held>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleeping_gate_dies_with_last_permit_and_keeps_only_the_maximum() {
        let mut sleeping = SleepingOwners::default();
        let owner = ObjectId {
            kind: "agent".into(),
            random: 12,
        };
        let gate = sleeping.new_gate(&owner);
        let weak = Arc::downgrade(&gate);
        let permit = gate.reserve_with_receiver(None, 1).unwrap();
        sleeping.park(
            owner.random,
            WakeOwner {
                gate: Some(gate),
                high_water: 9,
            },
        );
        drop(permit);
        assert!(weak.upgrade().is_none());
        let restored = sleeping.restore(&owner);
        assert!(restored.gate.is_none());
        assert_eq!(restored.high_water, 9);
        assert_eq!(sleeping.backlogs().count(), 0);
    }

    #[test]
    fn waking_during_an_active_permit_preserves_exclusion_and_notification() {
        use core::sync::atomic::AtomicU16;
        let mut sleeping = SleepingOwners::default();
        let owner = ObjectId {
            kind: "agent".into(),
            random: 34,
        };
        let wakes = Arc::new(AtomicU16::new(0));
        let notified = wakes.clone();
        let receiver: WakeReceiverNotice = Arc::new(move |mask| {
            notified.fetch_or(mask, Ordering::Release);
        });
        let gate = sleeping.new_gate(&owner);
        let held = gate.reserve_with_receiver(Some(&receiver), 4).unwrap();
        sleeping.park(
            owner.random,
            WakeOwner {
                gate: Some(gate),
                high_water: 2,
            },
        );
        let other = ObjectId {
            kind: "custom".into(),
            random: owner.random,
        };
        assert_eq!(sleeping.restore(&other).high_water, 0);
        let restored = sleeping.restore(&owner);
        let gate = restored.gate.as_ref().unwrap();
        assert!(gate.reserve_with_receiver(None, 4).is_none());
        gate.mark_pending();
        drop(held);
        assert_eq!(wakes.load(Ordering::Acquire), 4);
        assert!(gate.reserve_with_receiver(None, 4).is_some());
        let weak = Arc::downgrade(gate);
        sleeping.park(owner.random, restored);
        assert!(weak.upgrade().is_none());
        sleeping.retire(owner.random);
        assert_eq!(sleeping.backlogs().count(), 0);
    }
}

impl WakeGate {
    pub(super) fn is_available(&self) -> bool {
        self.state.load(Ordering::Acquire) == 0
    }

    pub(super) fn reserve_with_receiver(
        self: &Arc<Self>,
        receiver: Option<&WakeReceiverNotice>,
        mask: u16,
    ) -> Option<WakePermit> {
        self.state
            .compare_exchange(0, HELD, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(WakePermit::new(self.clone(), receiver.cloned(), mask))
    }

    pub(super) fn mark_pending(&self) {
        if self.state.load(Ordering::Relaxed) & (HELD | PENDING) == HELD {
            let _ = self
                .state
                .fetch_update(Ordering::Release, Ordering::Relaxed, |state| {
                    (state & (HELD | PENDING) == HELD).then_some(state | PENDING)
                });
        }
    }
}

impl ReleaseWakePermit for WakeGate {
    fn release(&self, receiver: Option<&WakeReceiverNotice>, mask: u16) {
        let state = self.state.swap(0, Ordering::AcqRel);
        if state & SLEEPING != 0
            && let Some(held) = self.sleeping.upgrade()
        {
            held.with(|table| {
                if self.is_available()
                    && table
                        .get(&self.number)
                        .is_some_and(|gate| core::ptr::eq(gate.as_ref(), self))
                {
                    table.remove(&self.number);
                }
            });
        }
        if state & PENDING != 0
            && let Some(receiver) = receiver
        {
            receiver(mask);
        }
    }
}

#[derive(Default)]
pub(super) struct SleepingOwners {
    // Only the diagnostic maximum survives sleep. A live permit is the sole
    // exception and removes its gate on return, even without another delivery.
    watermarks: BTreeMap<u128, (usize, bool)>,
    held: Option<Arc<Held>>,
}

impl SleepingOwners {
    pub(super) fn new_gate(&mut self, owner: &ObjectId) -> Arc<WakeGate> {
        let mut gate = WakeGate::default();
        if owner.kind == "agent" {
            let held = self
                .held
                .get_or_insert_with(|| Arc::new(ThreadLock::new(BTreeMap::new())));
            gate.number = owner.random;
            gate.sleeping = Arc::downgrade(held);
        }
        Arc::new(gate)
    }

    pub(super) fn park(&mut self, number: u128, state: WakeOwner) {
        let reserved = state.gate.is_some_and(|gate| {
            if gate.is_available() {
                return false;
            }
            self.held.as_ref().is_some_and(|held| {
                held.with(|table| {
                    // Release checks this same table after clearing the reservation.
                    let live = gate
                        .state
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                            (value & HELD != 0).then_some(value | SLEEPING)
                        })
                        .is_ok();
                    if live {
                        table.insert(number, gate);
                    }
                    live
                })
            })
        });
        self.watermarks.insert(number, (state.high_water, reserved));
    }

    pub(super) fn restore(&mut self, owner: &ObjectId) -> WakeOwner {
        if owner.kind == "agent"
            && let Some((high_water, reserved)) = self.watermarks.remove(&owner.random)
        {
            let gate = if reserved {
                self.held
                    .as_ref()
                    .and_then(|held| held.with(|table| table.remove(&owner.random)))
            } else {
                None
            };
            return WakeOwner { high_water, gate };
        }
        WakeOwner::default()
    }

    pub(super) fn retire(&mut self, number: u128) {
        if let Some((_, true)) = self.watermarks.remove(&number)
            && let Some(held) = &self.held
        {
            held.with(|table| table.remove(&number));
        }
    }

    pub(super) fn backlogs(&self) -> impl Iterator<Item = iface_event::WakeBacklog> + '_ {
        self.watermarks
            .iter()
            .map(|(&number, &(max_pending, _))| iface_event::WakeBacklog {
                owner: ObjectId {
                    kind: "agent".into(),
                    random: number,
                },
                pending: 0,
                max_pending,
            })
    }
}
