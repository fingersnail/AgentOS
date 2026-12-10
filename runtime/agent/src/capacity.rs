use super::*;
use iface_event::capacity::{WaitTarget, WaitTargets};

impl WaitTargets for Runtime {
    #[cold]
    #[inline(never)]
    fn busy_root(&self, recipient: &ObjectId) -> Option<ObjectId> {
        // Use the existing root count and frame IDs only on the refused publication.
        // A not-yet-bound root has not run and cannot itself be waiting.
        self.host.owner(recipient).with(|s| {
            if !s.wake_root_busy(recipient) {
                return None;
            }
            s.frames
                .iter()
                .find_map(|(id, f)| (f.wake_root && &f.owner == recipient).then(|| id.clone()))
        })
    }

    #[cold]
    #[inline(never)]
    fn waiting_on(&self, id: &ObjectId) -> WaitTarget {
        let Ok(activity) = self.services.activities.get_shared(id) else {
            return WaitTarget::External;
        };
        match &activity.state {
            iface_activity::State::Waiting(
                WaitCondition::Activity(child)
                | WaitCondition::BorrowReleased { holder: child, .. },
            ) => WaitTarget::Activity(child.clone()),
            iface_activity::State::Waiting(WaitCondition::InterfaceReply(request)) => {
                // The immutable activity snapshot outlives its row lock. Resolve
                // the exact outstanding call before consulting the callee's root.
                let target = iface_environment::stream_reply_child(request).or_else(|| {
                    let calls = self.publication_wait.with(|s| s.as_ref()?.upgrade())?;
                    self.busy_root(&calls.call_recipient(id, request)?)
                });
                WaitTarget::Reply {
                    request: request.clone(),
                    target,
                }
            }
            iface_activity::State::Created
            | iface_activity::State::Ready
            | iface_activity::State::Running { .. } => WaitTarget::Runnable,
            _ => WaitTarget::External,
        }
    }
}
