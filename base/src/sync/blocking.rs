//! Admission for waits that can park the current carrier.
use core::panic::Location;

/// The condition still needs another carrier while a thread lock pins this one.
/// Release the lock and recheck the condition before waiting again.
#[derive(Clone, Copy, Debug)]
pub struct WaitWhileLocked {
    pub location: &'static Location<'static>,
    pub held_locks: u32,
}

/// Only pinned callers consume the readiness probe here. An idle predicate
/// can consume an event, so the regular park path must get the untouched probe.
#[inline]
#[track_caller]
pub(super) fn pinned_wait(
    depth: u32,
    ready: impl FnOnce() -> bool,
) -> Result<bool, WaitWhileLocked> {
    if depth == 0 {
        return Ok(false);
    }
    if ready() {
        return Ok(true);
    }
    Err(violation(depth))
}

#[cold]
#[track_caller]
fn violation(held_locks: u32) -> WaitWhileLocked {
    let error = WaitWhileLocked {
        location: Location::caller(),
        held_locks,
    };
    if counts::record(error) {
        #[cfg(target_os = "none")]
        crate::machine::schedule_wait_notice();
    }
    error
}

pub(super) mod counts {
    use super::WaitWhileLocked;
    use core::{
        fmt,
        panic::Location,
        ptr,
        sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering::*},
    };

    struct Site {
        location: AtomicPtr<Location<'static>>,
        count: AtomicU64,
        pending_depth: AtomicU32,
    }

    // Published locations are static. Capturing a violation must be safe
    // even inside the allocator or with local interrupts already masked.
    impl Site {
        const fn new() -> Self {
            Self {
                location: AtomicPtr::new(ptr::null_mut()),
                count: AtomicU64::new(0),
                pending_depth: AtomicU32::new(0),
            }
        }
    }

    static SITES: [Site; 256] = [const { Site::new() }; 256];
    static OVERFLOW: Site = Site::new();
    static PENDING: AtomicBool = AtomicBool::new(false);

    pub(super) fn record(error: WaitWhileLocked) -> bool {
        let pointer = ptr::from_ref(error.location).cast_mut();
        let site = SITES
            .iter()
            .find(|site| {
                let mut found = site.location.load(Acquire);
                if found.is_null() {
                    found = match site
                        .location
                        .compare_exchange(found, pointer, AcqRel, Acquire)
                    {
                        Ok(_) => pointer,
                        Err(existing) => existing,
                    };
                }
                // Different codegen units can publish equal locations at different addresses.
                found == pointer || unsafe { &*found } == error.location
            })
            .unwrap_or(&OVERFLOW);
        if site.count.fetch_add(1, Relaxed) != 0 {
            return false;
        }
        if ptr::eq(site, &OVERFLOW) {
            // Retain the first untracked caller for the deferred warning.
            site.location.store(pointer, Relaxed);
        }
        site.pending_depth.store(error.held_locks, Release);
        !PENDING.swap(true, AcqRel)
    }

    pub(crate) fn take_notices(mut emit: impl FnMut(WaitWhileLocked)) {
        if !PENDING.load(Acquire) || !PENDING.swap(false, AcqRel) {
            return;
        }
        for site in SITES.iter().chain([&OVERFLOW]) {
            let held_locks = site.pending_depth.swap(0, AcqRel);
            if held_locks != 0 {
                emit(WaitWhileLocked {
                    location: unsafe { &*site.location.load(Acquire) },
                    held_locks,
                });
            }
        }
    }

    pub(crate) fn write(out: &mut impl fmt::Write) -> fmt::Result {
        for site in &SITES {
            let pointer = site.location.load(Acquire);
            if !pointer.is_null() {
                let count = site.count.load(Relaxed);
                if count != 0 {
                    let location = unsafe { &*pointer };
                    writeln!(out, "no-switch-wait: {location} count={count}")?;
                }
            }
        }
        let overflow = OVERFLOW.count.load(Relaxed);
        if overflow != 0 {
            writeln!(out, "no-switch-wait: untracked count={overflow}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_pinned_wait_consumes_the_probe() {
        assert!(!pinned_wait(0, || panic!("probe consumed")).unwrap());
        assert!(pinned_wait(2, || true).unwrap());
    }

    #[test]
    fn denied_waits_keep_the_caller_and_coalesce_the_deferred_notice() {
        let line = line!() + 1;
        let errors = [1, 2].map(|depth| pinned_wait(depth, || false).unwrap_err());
        assert_eq!(errors[1].held_locks, 2);
        assert_eq!(errors[1].location.line(), line);
        let mut notices = alloc::vec::Vec::new();
        counts::take_notices(|error| notices.push(error));
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].held_locks, 1);
        assert_eq!(notices[0].location, errors[0].location);
        counts::take_notices(|_| panic!("duplicate notice"));
        let mut summary = alloc::string::String::new();
        counts::write(&mut summary).unwrap();
        assert!(summary.contains(&alloc::format!("{} count=2", errors[0].location)));
    }
}
