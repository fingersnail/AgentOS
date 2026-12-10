use super::{FRAMES, PAGE};
use crate::{
    smp,
    sync::{CacheLine, ThreadLock},
};
use core::sync::atomic::{AtomicUsize, Ordering};
use iface_platform::Locked;

const BATCH: usize = 8;
type Entry = (usize, bool);
struct Cache {
    entries: [Entry; BATCH],
    len: usize,
}
static LOCAL: [CacheLine<ThreadLock<Cache>>; smp::MAX_CPUS] = [const {
    CacheLine(ThreadLock::new(Cache {
        entries: [(0, false); BATCH],
        len: 0,
    }))
}; smp::MAX_CPUS];
static CACHED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn count() -> usize {
    CACHED.load(Ordering::Relaxed)
}

pub(super) fn take(reserve: usize) -> Option<Entry> {
    let local = &LOCAL[smp::current() as usize].0;
    if let Some(entry) = local.with(|c| {
        c.len = c.len.checked_sub(1)?;
        CACHED.fetch_sub(1, Ordering::Relaxed);
        Some(c.entries[c.len])
    }) {
        return Some(entry);
    }

    // No local lock while waiting for the global pool. Temporarily private
    // entries remain charged until published in a cache.
    let mut batch = [(0, false); BATCH];
    let n = FRAMES.with(|pool| {
        let available = pool.free_pages().saturating_sub(reserve).min(BATCH);
        for (i, entry) in batch[..available].iter_mut().enumerate() {
            let next = pool
                .take_zeroed()
                .map(|at| (at, true))
                .or_else(|| pool.take(1).map(|at| (at, false)));
            let Some(next) = next else {
                return i;
            };
            *entry = next;
        }
        available
    });
    if n == 0 {
        return None;
    }
    for &(at, clean) in &batch[1..n] {
        put(at, clean);
    }
    Some(batch[0])
}

pub(super) fn put(at: usize, clean: bool) {
    let cached = LOCAL[smp::current() as usize].0.with(|c| {
        if c.len == BATCH {
            return false;
        }
        c.entries[c.len] = (at, clean);
        c.len += 1;
        CACHED.fetch_add(1, Ordering::Relaxed);
        true
    });
    if !cached {
        release(&[(at, clean)]);
    }
}

fn release(entries: &[Entry]) {
    FRAMES.with(|pool| {
        for &(at, clean) in entries {
            if clean {
                pool.release_zeroed(at);
            } else {
                pool.mark(at as u64, PAGE as u64, true);
            }
        }
    });
}

pub(super) fn drain() {
    for c in &LOCAL {
        let (entries, n) = c.0.with(|c| {
            let n = core::mem::take(&mut c.len);
            CACHED.fetch_sub(n, Ordering::Relaxed);
            (c.entries, n)
        });
        if n != 0 {
            release(&entries[..n]);
        }
    }
}
