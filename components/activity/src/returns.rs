//! Give a caller with a published reply its next turn before closing the receiver.
//! Each pending receiver has already left its executor. Its runtime frame still
//! owns the receiving Agent's turn until the usual terminal callback releases it.
use super::*;

impl<L: Locked<ActivityState>> Dispatcher<L> {
    pub(super) fn handoff_reply(&self, receiver: &ObjectId, caller: &ObjectId) {
        let queued = self.row(caller).with(|s| {
            if !matches!(s.activity_state(caller), Ok(iface_activity::State::Ready)) {
                return false;
            }
            let alloc::collections::btree_map::Entry::Vacant(slot) =
                s.reply_receivers.entry(caller.random)
            else {
                return false;
            };
            slot.insert(receiver.clone());
            self.reply_shards
                .fetch_or(u32::from(rows::bit(caller)), Ordering::Release);
            true
        });
        if !queued {
            // A remote caller may already be running or have consumed the reply.
            self.close_receiver(receiver);
        }
    }

    pub(super) fn complete_reply_for(&self, caller: &ObjectId) {
        let bit = u32::from(rows::bit(caller));
        if caller.kind != rows::KIND || self.reply_shards.load(Ordering::Acquire) & bit == 0 {
            return;
        }
        let receiver = self.row(caller).with(|s| {
            if matches!(s.activity_state(caller), Ok(iface_activity::State::Ready)) {
                return None;
            }
            let receiver = s.reply_receivers.remove(&caller.random)?;
            if s.reply_receivers.is_empty() {
                let clear = if self.shards.is_empty() {
                    u32::MAX
                } else {
                    bit
                };
                self.reply_shards.fetch_and(!clear, Ordering::Release);
            }
            Some(receiver)
        });
        if let Some(receiver) = receiver {
            self.close_receiver(&receiver);
        }
    }

    fn close_receiver(&self, receiver: &ObjectId) {
        // An external cancellation or reclamation may win after the executor
        // exits. Its committed terminal outcome takes precedence.
        let _ = self.finish_activity(receiver, EndState::Completed(None));
    }

    pub(super) fn reap_reply_receivers(&self) {
        let mask = self.reply_shards.load(Ordering::Acquire);
        if mask == 0 {
            return;
        }
        // The timer's maintenance carrier runs independently of manual claims.
        // Detach only handoffs recorded before this sweep, then run terminal
        // callbacks outside the row lock so they can admit the next root.
        let reap = |row: &L, bits: u32| {
            let receivers = row.with(|s| {
                self.reply_shards.fetch_and(!bits, Ordering::Release);
                core::mem::take(&mut s.reply_receivers)
            });
            for receiver in receivers.into_values() {
                self.close_receiver(&receiver);
            }
        };
        if self.shards.is_empty() {
            reap(&self.state, u32::MAX);
        } else {
            for (i, row) in self.shards.iter().enumerate() {
                let bit = 1 << i;
                if mask & bit != 0 {
                    reap(row, bit);
                }
            }
        }
    }

    pub(super) fn finish_activity(
        &self,
        id: &ObjectId,
        result: EndState,
    ) -> Result<(), ActivityError> {
        let cancel = result == EndState::Cancelled;
        let mut result = Some(result);
        if !cancel
            && let Some((_, wait)) = &self.pools
            && let Some(sweep) = self.local(id.random, |s, stamp| {
                if !s.independent_finish(id) || wait.contains(&WaitCondition::Activity(id.clone()))
                {
                    return None;
                }
                Some(s.end_independent(id, result.take().unwrap(), stamp))
            })
        {
            if sweep {
                self.update_and_sweep_activity(id, |_| 0, |_, _| ());
            }
            return Ok(());
        }
        if cancel {
            self.update_and_sweep_released(
                |_| rows::ALL,
                |s, stamp| s.finish(id, result.unwrap(), stamp),
            )
        } else {
            self.update_and_sweep_activity(
                id,
                // The activity sweep already includes the release tree in this transaction.
                |s| s.finish_rows(id),
                |s, stamp| s.finish(id, result.unwrap(), stamp),
            )
        }
    }
}
