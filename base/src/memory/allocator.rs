use super::{FRAMES, PAGE, hot_slots::HotSlots};
use crate::{
    heap::{
        FreeList,
        cache::{self, CLASSES, Depot, Magazine},
        reclaim::ReclaimPass,
    },
    heap_profile::{self, Path},
    profile::{Service, enter},
    smp,
    sync::ThreadLock,
};
use core::{
    alloc::{GlobalAlloc, Layout},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};
use iface_platform::Locked;

#[repr(align(64))]
struct Local(ThreadLock<Magazine>, HotSlots);
static LOCAL: [Local; smp::MAX_CPUS] =
    [const { Local(ThreadLock::new(Magazine::new()), HotSlots::new()) }; smp::MAX_CPUS];
static DEPOT: ThreadLock<Depot> = ThreadLock::new(Depot::new());
static RECLAIM: ReclaimPass = ReclaimPass::new();

fn central<T>(f: impl FnOnce(&mut Depot) -> T) -> T {
    #[cfg(feature = "workload-trace")]
    let stamp = crate::heap_traffic::stamp();
    DEPOT.with_contention(|depot, _waited| {
        #[cfg(feature = "workload-trace")]
        crate::heap_traffic::acquired(stamp, _waited);
        #[cfg(feature = "diagnostics")]
        crate::diagnostics::acquired_heap_depot(_waited);
        f(depot)
    })
}

pub(super) const GROWTH_PAGES: usize = 256;

static USER_BUFFER: [crate::sync::CacheLine<AtomicBool>; smp::MAX_CPUS] =
    [const { crate::sync::CacheLine(AtomicBool::new(false)) }; smp::MAX_CPUS];

pub(crate) fn reserve_user_buffer(reserve: &mut dyn FnMut() -> bool) -> bool {
    if !super::user_memory_available() {
        return false;
    }
    // This callback is exactly one fallible Vec/String reservation. Keep its
    // allocation tag on this CPU until realloc (including copying) returns.
    // Interrupt handlers never allocate, and no other carrier inherits it.
    let _pin = crate::sync::NoSwitch::new();
    let flag = &USER_BUFFER[smp::current() as usize].0;
    let previous = flag.swap(true, Ordering::Relaxed);
    let ok = reserve();
    flag.store(previous, Ordering::Relaxed);
    ok
}

fn acquire<const USER_PAGE: bool>(raw: &mut FreeList, layout: Layout) -> *mut u8 {
    let addr = unsafe { raw.allocate(layout) };
    if !addr.is_null() {
        return addr;
    }
    // Page-aligned growth only needs extra room for alignments larger than PAGE.
    let Some(bytes) = layout
        .size()
        .max(1)
        .checked_add(layout.align().saturating_sub(PAGE))
    else {
        return ptr::null_mut();
    };
    let pages = bytes.div_ceil(PAGE);
    let _grow = enter(Service::Grow);
    let reserve = if USER_PAGE {
        super::kernel_reserve_pages()
    } else {
        0
    };
    let take = || FRAMES.with(|pool| pool.take_heap_extent(pages, GROWTH_PAGES, reserve));
    let Some((start, count)) = take().or_else(|| {
        super::frame_cache::drain();
        take().or_else(|| {
            FRAMES.with(|frames| super::scatter::grow(frames, pages, reserve).map(|at| (at, pages)))
        })
    }) else {
        return ptr::null_mut();
    };
    unsafe { raw.allocate_growth(start as *mut u8, count * PAGE, layout) }
}

// Snapshots take magazines in CPU order. All other operations hold at most
// one magazine, followed by the depot and physical frame pool.
pub(super) fn snapshot<T>(f: impl FnOnce(usize, usize) -> T) -> T {
    fn visit<T>(cpu: usize, live: isize, f: impl FnOnce(usize, usize) -> T) -> T {
        if cpu == smp::count() as usize {
            return central(|d| f(d.large_live().wrapping_add_signed(live), d.raw.reserved));
        }
        let local = &LOCAL[cpu];
        local.0.with(|m| {
            local.1.frozen(|cached| {
                visit(
                    cpu + 1,
                    live.wrapping_add(m.live).wrapping_sub(cached as isize),
                    f,
                )
            })
        })
    }
    visit(0, 0, f)
}

pub(super) fn reclaim() {
    RECLAIM.run(reclaim_caches);
}

fn reclaim_caches() {
    super::frame_cache::drain();
    super::carrier_stack::reclaim();
    // Called outside allocator locks. Only completely free, page-aligned
    // extents may be donated to the physical pool.
    for local in &LOCAL[..smp::count() as usize] {
        local.0.with(|m| {
            central(|d| {
                for c in 0..CLASSES {
                    local.1.drain(m, c);
                    d.spill(m, c, 0);
                }
            })
        });
    }
    central(|d| {
        d.drain();
        FRAMES.with(|frames| {
            d.raw
                .trim_pages(PAGE, |at, len| super::scatter::donate(frames, at, len))
        });
    });
}

fn try_allocate<const USER_PAGE: bool>(cpu: usize, layout: Layout, class: Option<usize>) -> (*mut u8, Path) {
    let Some(c) = class else {
        return (central(|d| acquire::<USER_PAGE>(&mut d.raw, layout)), Path::Large);
    };
    let local = &LOCAL[cpu];
    if let Some(p) = local.1.take(c, layout) {
        return (p, Path::Hit);
    }
    local.0.with(|m| {
        if let Some(p) = local
            .1
            .take_resized(m, c, layout)
            .or_else(|| m.get(c, layout))
        {
            return (p, Path::Hit);
        }
        central(|d| d.refill(m, c, acquire::<USER_PAGE>));
        (m.get(c, layout).unwrap_or(ptr::null_mut()), Path::Refill)
    })
}

#[inline]
fn check_context() {
    #[cfg(any(debug_assertions, feature = "diagnostics"))]
    if cfg!(debug_assertions) || crate::timing::active() {
        let cpu = smp::current();
        if crate::apic::in_irq(cpu) {
            #[cfg(feature = "diagnostics")]
            crate::cpu_measure::irq_allocation(cpu);
            debug_assert!(false, "allocation in interrupt handler on CPU {cpu}");
        }
    }
}

const _: () = assert!(smp::MAX_CPUS <= iface_measure::MAX_ALLOCATION_CPUS);
pub(crate) static HEAP_OPERATIONS: [iface_measure::AllocationCounter; smp::MAX_CPUS] =
    [const { iface_measure::AllocationCounter::new() }; smp::MAX_CPUS];

struct KernelHeap;
#[global_allocator]
static HEAP: KernelHeap = KernelHeap;

fn allocate<const USER_PAGE: bool>(layout: Layout) -> *mut u8 {
    check_context();
    let cpu = smp::current() as usize;
    HEAP_OPERATIONS[cpu].record_allocation();
    let span = enter(Service::Alloc);
    let start = heap_profile::start();
    let class = cache::class(layout);
    let (mut addr, mut path) = try_allocate::<USER_PAGE>(cpu, layout, class);
    if addr.is_null() {
        reclaim();
        (addr, path) = try_allocate::<USER_PAGE>(cpu, layout, class);
    }
    drop(span);
    #[cfg(feature = "workload-trace")]
    crate::heap_traffic::allocation(layout, path);
    if start != 0 {
        heap_profile::record(start, false, class, path);
    }
    addr
}

pub(crate) fn domain_page() -> Result<alloc::boxed::Box<core::mem::MaybeUninit<iface_domain::RegionPageData>>, iface_domain::Error> {
    if !super::user_memory_available() {
        return Err(iface_domain::Error::Exhausted);
    }
    let ptr = allocate::<true>(Layout::new::<iface_domain::RegionPageData>());
    let ptr = core::ptr::NonNull::new(ptr).ok_or(iface_domain::Error::Exhausted)?;
    // The same global heap releases this exact layout when the Box is dropped.
    Ok(unsafe { alloc::boxed::Box::from_raw(ptr.as_ptr().cast()) })
}

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(size, old.align()) else {
            return ptr::null_mut();
        };
        let before = cache::class(old);
        let after = cache::class(new);
        if before.is_some() && before == after {
            check_context();
            // The slot remains aligned and has capacity for the new layout.
            // Account the requested size even when a different CPU resizes it.
            LOCAL[smp::current() as usize]
                .0
                .with(|m| m.resize(old, new));
            return ptr;
        }
        if before.is_none() && after.is_none() {
            check_context();
            if central(|d| unsafe { d.raw.resize_in_place(ptr, old, new) }) {
                return ptr;
            }
        }
        let replacement = unsafe { self.alloc(new) };
        if !replacement.is_null() {
            unsafe {
                ptr::copy_nonoverlapping(ptr, replacement, old.size().min(size));
                self.dealloc(ptr, old);
            }
        }
        replacement
    }
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if USER_BUFFER[smp::current() as usize].0.load(Ordering::Relaxed) {
            allocate::<true>(layout)
        } else {
            allocate::<false>(layout)
        }
    }
    unsafe fn dealloc(&self, addr: *mut u8, layout: Layout) {
        let cpu = smp::current() as usize;
        HEAP_OPERATIONS[cpu].record_free();
        let span = enter(Service::Free);
        let start = heap_profile::start();
        let class = cache::class(layout);
        let path = if let Some(c) = class {
            // Free on the caller's CPU, without acquiring the allocating CPU's lock.
            let local = &LOCAL[cpu];
            if local.1.put(c, layout, addr) {
                Path::Hit
            } else {
                local.0.with(|m| {
                    if unsafe { m.put(c, addr, layout) } {
                        central(|d| d.spill(m, c, cache::high(c) / 2));
                        Path::Spill
                    } else {
                        Path::Hit
                    }
                })
            }
        } else {
            central(|d| unsafe { d.raw.release(addr, layout) });
            Path::Large
        };
        drop(span);
        if start != 0 {
            heap_profile::record(start, true, class, path);
        }
    }
}
