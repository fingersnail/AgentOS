//! One-shot socket and command completions identify their own connection.
//! Run the outer scheduler callback outside the queue lock.
use super::{Arc, ReadyWake, ThreadLock};
use alloc::{boxed::Box, collections::BTreeSet};
use iface_platform::Locked;

#[derive(Default)]
pub(super) struct ReadyPeers {
    sockets: BTreeSet<u64>,
    replies: BTreeSet<u64>,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ReadyPeers {
    pub(super) fn install(&mut self, notify: Arc<dyn Fn() + Send + Sync>) -> bool {
        self.notify = Some(notify);
        !self.sockets.is_empty() || !self.replies.is_empty()
    }

    pub(super) fn callback(queue: &Arc<ThreadLock<Self>>, id: u64, reply: bool) -> ReadyWake {
        let queue = queue.clone();
        Box::new(move || {
            let wake = queue.with(|q| {
                let set = if reply {
                    &mut q.replies
                } else {
                    &mut q.sockets
                };
                if set.insert(id) {
                    q.notify.clone()
                } else {
                    None
                }
            });
            if let Some(wake) = wake {
                wake();
            }
        })
    }

    pub(super) fn socket(&mut self, id: u64) {
        self.sockets.insert(id);
    }

    pub(super) fn take(&mut self) -> BTreeSet<u64> {
        let mut set = core::mem::take(&mut self.sockets);
        set.append(&mut self.replies);
        set
    }

    pub(super) fn take_replies(&mut self) -> BTreeSet<u64> {
        core::mem::take(&mut self.replies)
    }
}
