use super::*;
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const CAPACITY: usize = 65536;
pub(super) const PIPE_BUF: usize = 4096;
pub(super) const BLOCKED: i32 = 512; // Internal retry, never exposed as errno.
pub(super) const IN: i16 = 1;
pub(super) const OUT: i16 = 4;
pub(super) const ERR: i16 = 8;
pub(super) const HUP: i16 = 16;

/// All descriptors polled by one activity signal the same private wait. A
/// generation change between the readiness check and registration is replayed.
pub(super) struct Wake {
    profile: profile::Handle,
    pub pipe_watch: AtomicBool,
    pub key: WaitCondition,
    pub generation: AtomicU64,
    // The task registry and the carrier both retain this token while the
    // process is checked out. Use a scalar guard word for the getpid fast path.
    pub ended: AtomicU64,
    pub armed: AtomicBool,
    pub pending: AtomicU64,
    pub blocked: AtomicU64,
    pub defer: AtomicBool,
    pub retiring: AtomicBool,
    pub activities: Arc<dyn Activities>,
}
impl Wake {
    pub fn new(
        pid: i32,
        activities: Arc<dyn Activities>,
        profile: profile::Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            profile,
            pipe_watch: AtomicBool::new(false),
            key: WaitCondition::Event {
                subscription: ObjectId {
                    kind: "linux-wait".into(),
                    random: pid as u128,
                },
            },
            generation: AtomicU64::new(0),
            ended: AtomicU64::new(0),
            armed: AtomicBool::new(false),
            pending: AtomicU64::new(0),
            blocked: AtomicU64::new(0),
            defer: AtomicBool::new(false),
            retiring: AtomicBool::new(false),
            activities,
        })
    }
    pub fn disarm(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            let _ = self.activities.set_wait_deadline(&self.key, None);
        }
    }
    pub fn arm(&self, deadline: Option<u64>) -> Result<bool, ObjectError> {
        if let Some(end) = deadline {
            self.activities.set_wait_deadline(&self.key, Some(end))
                .map_err(|_| ObjectError::Conflict)?;
        }
        self.armed.store(true, Ordering::SeqCst);
        // Pair with task_ended: if it missed the registration, we must
        // withdraw it here. No later dispatch will disarm a cancelled task.
        if self.ended.load(Ordering::SeqCst) != 0 {
            self.disarm();
            return Ok(false);
        }
        Ok(true)
    }
    pub fn notify(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if self.armed.load(Ordering::SeqCst) {
            self.activities.signal(&self.key);
        }
    }
    pub fn signal(&self, signal: u32) {
        self.pending
            .fetch_or(1u64 << (signal - 1), Ordering::SeqCst);
        self.notify();
    }
}

pub(super) struct Vfork {
    pub released: AtomicBool,
    parent: Arc<Wake>,
}
impl Vfork {
    pub fn new(parent: &Arc<Wake>) -> Arc<Self> {
        Arc::new(Self {
            released: AtomicBool::new(false),
            parent: parent.clone(),
        })
    }
    pub fn release(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            self.parent.notify();
        }
    }
}

struct Buffer {
    bytes: VecDeque<u8>,
    readers: bool,
    writers: bool,
    read_waiters: Vec<Weak<Wake>>,
    write_waiters: Vec<Weak<Wake>>,
}
impl Buffer {
    fn watch(&mut self, writer: bool, wake: &Arc<Wake>) {
        let _span = wake.profile.span("linux.profile.phase.pipe.watch");
        wake.pipe_watch.store(true, Ordering::Relaxed);
        let weak = Arc::downgrade(wake);
        let waiters = if writer { &mut self.write_waiters } else { &mut self.read_waiters };
        if !waiters.iter().any(|old| old.ptr_eq(&weak)) {
            waiters.retain(|w| w.strong_count() > 0);
            waiters.push(weak);
        }
    }
}
fn notify(watchers: Vec<Weak<Wake>>) {
    for receiver in watchers.into_iter().filter_map(|w| w.upgrade()) {
        let _span = receiver.profile.span("linux.profile.phase.pipe.wake");
        receiver.notify();
    }
}

pub(super) struct End {
    buffer: Arc<ThreadLock<Buffer>>,
    writer: bool,
}
impl End {
    pub fn inode(&self) -> usize { Arc::as_ptr(&self.buffer) as usize }

    pub(super) fn close_reader(&self) {
        let waiters = self.buffer.with(|b| {
            b.readers = false;
            core::mem::take(&mut b.write_waiters)
        });
        notify(waiters);
    }

    pub fn pair() -> [Arc<Self>; 2] {
        let buffer = Arc::new(ThreadLock::new(Buffer {
            bytes: VecDeque::new(),
            readers: true,
            writers: true,
            read_waiters: vec![],
            write_waiters: vec![],
        }));
        [false, true].map(|writer| {
            Arc::new(Self {
                buffer: buffer.clone(),
                writer,
            })
        })
    }
    pub fn poll(&self, events: i16, wake: &Arc<Wake>) -> i16 {
        self.buffer.with(|b| {
            let mut result = 0;
            if self.writer {
                if b.bytes.len() < CAPACITY {
                    result |= OUT & events;
                }
                if !b.readers {
                    result |= ERR;
                }
            } else {
                if !b.bytes.is_empty() {
                    result |= IN & events;
                }
                if !b.writers {
                    result |= HUP;
                }
            }
            if result == 0 {
                b.watch(self.writer, wake);
            }
            result
        })
    }
    pub fn read(&self, out: &mut [u8], nonblock: bool, wake: &Arc<Wake>) -> Sys<usize> {
        if self.writer {
            return Err(9);
        }
        if out.is_empty() {
            return Ok(0);
        }
        let (n, watchers) = self.buffer.with(|b| {
            let n = out.len().min(b.bytes.len());
            if n == 0 && b.writers {
                if nonblock {
                    return Err(11);
                }
                b.watch(false, wake);
                return Err(BLOCKED);
            }
            let (head, tail) = b.bytes.as_slices();
            let first = n.min(head.len());
            out[..first].copy_from_slice(&head[..first]);
            out[first..n].copy_from_slice(&tail[..n - first]);
            b.bytes.drain(..n);
            Ok((n, core::mem::take(&mut b.write_waiters)))
        })?;
        notify(watchers);
        Ok(n)
    }
    pub fn write(&self, bytes: &[u8], nonblock: bool, wake: &Arc<Wake>) -> Sys<usize> {
        self.write_bytes(bytes, nonblock, wake, bytes.len() <= PIPE_BUF)
    }
    pub fn write_stream(&self, bytes: &[u8], nonblock: bool, wake: &Arc<Wake>) -> Sys<usize> {
        self.write_bytes(bytes, nonblock, wake, false)
    }
    fn write_bytes(&self, bytes: &[u8], nonblock: bool, wake: &Arc<Wake>, atomic: bool) -> Sys<usize> {
        if !self.writer {
            return Err(9);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let (n, watchers) = self.buffer.with(|b| {
            if !b.readers {
                return Err(32);
            }
            let n = bytes.len().min(CAPACITY - b.bytes.len());
            if n == 0 || atomic && n < bytes.len() {
                if nonblock {
                    return Err(11);
                }
                b.watch(true, wake);
                return Err(BLOCKED);
            }
            b.bytes.try_reserve(n).map_err(|_| 12)?;
            b.bytes.extend(&bytes[..n]);
            Ok((n, core::mem::take(&mut b.read_waiters)))
        })?;
        notify(watchers);
        Ok(n)
    }
}
impl Drop for End {
    fn drop(&mut self) {
        let watchers = self.buffer.with(|b| {
            if self.writer {
                b.writers = false;
                core::mem::take(&mut b.read_waiters)
            } else {
                b.readers = false;
                core::mem::take(&mut b.write_waiters)
            }
        });
        notify(watchers);
    }
}
