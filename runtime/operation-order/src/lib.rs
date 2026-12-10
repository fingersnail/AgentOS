//! A FIFO for operations on one resource. The caller reserves the resource
//! before entering a provider and releases it before delivering callbacks.
#![no_std]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};
use iface_object::CompletionWait;

#[derive(Default)]
pub struct OperationQueue {
    issued: AtomicU64,
    serving: AtomicU64,
}

pub struct OperationTurn<'a> {
    queue: &'a OperationQueue,
    wait: Option<&'a dyn CompletionWait>,
}

impl OperationQueue {
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn enter<'a>(&'a self, wait: Option<&'a dyn CompletionWait>) -> OperationTurn<'a> {
        #[cfg(debug_assertions)]
        if let Some(wait) = wait {
            wait.assert_can_wait();
        }
        self.wait_for_turn(self.reserve(), wait)
    }

    /// Reserve under the provider's lock without waiting. Each reservation must
    /// enter this queue exactly once, including earlier successes of a partial batch.
    pub fn reserve(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg_attr(debug_assertions, track_caller)]
    pub fn enter_reserved<'a>(&'a self, ticket: u64, wait: Option<&'a dyn CompletionWait>) -> OperationTurn<'a> {
        #[cfg(debug_assertions)]
        if let Some(wait) = wait {
            wait.assert_can_wait();
        }
        self.wait_for_turn(ticket, wait)
    }

    fn wait_for_turn<'a>(&'a self, ticket: u64, wait: Option<&'a dyn CompletionWait>) -> OperationTurn<'a> {
        loop {
            let current = self.serving.load(Ordering::Acquire);
            if current == ticket {
                return OperationTurn { queue: self, wait };
            }
            if let Some(wait) = wait {
                wait.wait_turn(&self.serving, current, ticket);
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

impl Drop for OperationTurn<'_> {
    fn drop(&mut self) {
        self.queue.serving.fetch_add(1, Ordering::Release);
        if let Some(wait) = self.wait {
            wait.notify_generation(&self.queue.serving);
        }
    }
}
