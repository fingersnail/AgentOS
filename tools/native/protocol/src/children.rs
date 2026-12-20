//! A task contains owned native input. The guest scheduler calls it once
//! with a fresh, child-local context (PID, stop token and deadline). No
//! parent VM references or JSON requests cross the activity boundary.
use super::{Context, NativeResponse};
use alloc::boxed::Box;
use core::num::NonZeroU32;

pub type ChildTask = Box<dyn FnOnce(Context<'_>) -> NativeResponse + Send + 'static>;

/// Scheduling errors are distinct from the program's own exit status.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ChildError {
    Unavailable,
    Limit,
    Cancelled,
    Failed,
}

/// Bound to one guest process group. The provider enforces quotas,
/// parent cancellation, the group deadline and child-local identities.
/// It must never run the closure inline as a fallback. Failed submission
/// leaves no outstanding activity. Live IDs stay reserved through reap.
pub trait ChildActivities {
    fn submit(&self, task: ChildTask) -> Result<NonZeroU32, ChildError>;
    /// Idempotent request to stop. Preserve a result already returned.
    fn cancel(&self, pid: NonZeroU32);
    /// Wait for publication and release the slot, including on error.
    /// Implementations must not hold a group lock while waiting.
    fn reap(&self, pid: NonZeroU32) -> Result<NativeResponse, ChildError>;
}

/// One non-cloneable claim on a child. Abandoning a pool on an exception
/// must still stop and collect every outstanding worker.
#[must_use]
pub struct Child<'a> {
    owner: Option<&'a dyn ChildActivities>,
    pid: NonZeroU32,
}

impl<'a> Context<'a> {
    /// Older contexts without a guest scheduler have no child capability.
    pub fn submit_child(&self, task: ChildTask) -> Result<Child<'a>, ChildError> {
        if (self.cancelled)() {
            return Err(ChildError::Cancelled);
        }
        let owner = self
            .timer
            .and_then(|clock| clock.child_activities())
            .ok_or(ChildError::Unavailable)?;
        let pid = owner.submit(task)?;
        Ok(Child {
            owner: Some(owner),
            pid,
        })
    }
}

impl Child<'_> {
    pub fn pid(&self) -> NonZeroU32 {
        self.pid
    }
    pub fn cancel(&self) {
        self.owner.unwrap().cancel(self.pid);
    }
    pub fn reap(mut self) -> Result<NativeResponse, ChildError> {
        self.owner.take().unwrap().reap(self.pid)
    }
}

impl Drop for Child<'_> {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            owner.cancel(self.pid);
            let _ = owner.reap(self.pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Timer;
    use core::cell::{Cell, RefCell};

    // A deferred test scheduler. Only the test drives it to completion.
    #[derive(Default)]
    struct Group {
        task: RefCell<Option<ChildTask>>,
        stopped: Cell<bool>,
        reaped: Cell<usize>,
    }
    struct Clock;
    impl Timer for Clock {
        fn now_ns(&self) -> u64 {
            0
        }
        fn wait_until_ns(&self, _: u64) {}
    }
    impl Timer for Group {
        fn now_ns(&self) -> u64 {
            0
        }
        fn wait_until_ns(&self, _: u64) {}
        fn child_activities(&self) -> Option<&dyn ChildActivities> {
            Some(self)
        }
    }
    impl ChildActivities for Group {
        fn submit(&self, task: ChildTask) -> Result<NonZeroU32, ChildError> {
            if self.task.borrow().is_some() {
                return Err(ChildError::Limit);
            }
            self.stopped.set(false);
            self.task.replace(Some(task));
            Ok(NonZeroU32::new(2).unwrap())
        }
        fn cancel(&self, pid: NonZeroU32) {
            assert_eq!(pid.get(), 2);
            self.stopped.set(true);
        }
        fn reap(&self, pid: NonZeroU32) -> Result<NativeResponse, ChildError> {
            self.reaped.set(self.reaped.get() + 1);
            let task = self.task.take().unwrap();
            if self.stopped.get() {
                return Err(ChildError::Cancelled);
            }
            Ok(task(Context {
                pid: Some(pid),
                ..Default::default()
            }))
        }
    }

    fn never() -> ChildTask {
        Box::new(|_| panic!("unexpected invocation"))
    }

    #[test]
    fn legacy_and_cancelled_contexts_cannot_start_children() {
        let clock = Clock;
        assert!(clock.file_output().is_none());
        assert_eq!(clock.deadline_ns(), None);
        assert_eq!(clock.execution_deadline_ns(), None);
        clock.yield_now();
        let mut ctx = Context {
            cancelled: &|| false,
            timer: Some(&Clock),
            pid: None,
            snapshot: None,
        };
        assert!(matches!(
            ctx.submit_child(never()),
            Err(ChildError::Unavailable)
        ));
        ctx.timer = None;
        assert!(matches!(
            ctx.submit_child(never()),
            Err(ChildError::Unavailable)
        ));
        let group = Group::default();
        ctx.timer = Some(&group);
        ctx.cancelled = &|| true;
        assert!(matches!(
            ctx.submit_child(never()),
            Err(ChildError::Cancelled)
        ));
        assert!(group.task.borrow().is_none());
    }

    #[test]
    fn child_result_cancellation_and_unwind_release_once() {
        let group = Group::default();
        let ctx = Context {
            timer: Some(&group),
            pid: NonZeroU32::new(1),
            ..Default::default()
        };
        let handle = ctx
            .submit_child(Box::new(|child| {
                assert_eq!(child.pid.unwrap().get(), 2);
                NativeResponse {
                    status: 17,
                    stdout: alloc::vec![0, 255],
                    ..Default::default()
                }
            }))
            .unwrap();
        assert_eq!(handle.pid().get(), 2);
        assert!(matches!(ctx.submit_child(never()), Err(ChildError::Limit)));
        let output = handle.reap().unwrap();
        assert_eq!(
            (output.status, output.stdout.as_slice()),
            (17, &[0, 255][..])
        );
        assert!(!group.stopped.get());
        let handle = ctx.submit_child(never()).unwrap();
        handle.cancel();
        handle.cancel();
        assert_eq!(handle.reap(), Err(ChildError::Cancelled));
        drop(ctx.submit_child(never()).unwrap());
        assert!(group.task.borrow().is_none());
        assert_eq!(group.reaped.get(), 3);
    }
}
