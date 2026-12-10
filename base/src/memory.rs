use crate::{
    frames::{Frames, PAGE},
    sync::ThreadLock,
};
use core::{
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};
use iface_platform::{Locked, MemoryAccounting, MemoryUsage};

// Leave room above the PC PCI hole for up to 32 GiB of guest RAM.
const PHYS_LIMIT: usize = 64 << 30;
const PRESENT: u64 = 1;
const WRITE: u64 = 2;
const NX: u64 = 1 << 63;
static FRAMES: ThreadLock<Frames<{ PHYS_LIMIT / PAGE / 64 }>> = ThreadLock::new(Frames::empty());

static MANAGED_BYTES: AtomicUsize = AtomicUsize::new(0);

// Published under FRAMES. Admission needs an O(1) observation and never
// takes all heap/cache locks to account free memory on a syscall.
pub(crate) static FREE_PAGES: AtomicUsize = AtomicUsize::new(0);

pub fn kernel_reserve_pages() -> usize {
    // Allow kernel I/O and retirement in flight on each CPU to finish even
    // when one session needs a large new file or snapshot buffer.
    let recovery = (32 << 20) / PAGE + (crate::smp::count() as usize + 1) * allocator::GROWTH_PAGES;
    recovery.min(managed_bytes() / PAGE / 16)
}

pub(crate) fn user_memory_available() -> bool {
    let reserve = kernel_reserve_pages();
    if FREE_PAGES.load(Ordering::Relaxed) > reserve {
        return true;
    }
    // A peer may have freed its buffers into the heap since the last
    // refusal. Return completely idle extents before rejecting a new request.
    allocator::reclaim();
    FREE_PAGES.load(Ordering::Relaxed) > reserve
}

pub(crate) fn managed_bytes() -> usize {
    MANAGED_BYTES.load(Ordering::Relaxed)
}

/// Physical frame counts for evaluating memory pressure. Single-page caches
/// contribute to free capacity but cannot enlarge a contiguous bitmap extent.
pub struct FrameAvailability {
    pub capacity_pages: usize,
    pub free_pages: usize,
    pub largest_run: usize,
    pub page_bytes: usize,
}

pub fn frame_availability() -> FrameAvailability {
    FRAMES.with(|frames| FrameAvailability {
        capacity_pages: managed_bytes() / PAGE,
        free_pages: frames.free_pages() + frame_cache::count(),
        largest_run: frames.largest_free_pages(),
        page_bytes: PAGE,
    })
}

pub(crate) struct KernelMemory;

impl MemoryAccounting for KernelMemory {
    fn capacity_bytes(&self) -> Option<u64> {
        Some(managed_bytes() as u64)
    }
    fn snapshot(&self) -> MemoryUsage {
        let usage = Self::usage();
        #[cfg(feature = "workload-trace")]
        CarrierStack::sample(usage.heap_allocated_bytes);
        usage
    }
}

impl KernelMemory {
    fn usage() -> MemoryUsage {
        allocator::snapshot(|allocated, reserved| {
            FRAMES.with(|frames| {
                let kernel_image_bytes = (image_end() - (&raw const __kernel_start).addr()) as u64;
                let heap_allocated_bytes = allocated as u64;
                let frame_bytes = (managed_bytes()
                    - (frames.free_pages() + frame_cache::count()) * PAGE
                    - reserved) as u64;
                MemoryUsage {
                    kernel_image_bytes,
                    heap_allocated_bytes,
                    heap_reserved_bytes: reserved as u64,
                    frame_bytes,
                    used_bytes: kernel_image_bytes + heap_allocated_bytes + frame_bytes,
                }
            })
        })
    }
}

mod allocator;
pub(crate) use allocator::HEAP_OPERATIONS;
pub(crate) use allocator::domain_page;
pub(crate) use allocator::reserve_user_buffer;
mod frame_cache;
mod hot_slots;
mod scatter;

#[cfg(feature = "diagnostics")]
pub fn scatter_backed_region(page: &iface_domain::RegionPage) -> bool {
    scatter::backing_address(page.as_ptr().addr()).is_some()
}

mod carrier_stack;
pub(crate) use carrier_stack::CarrierStack;
#[cfg(feature = "workload-trace")]
pub use carrier_stack::measurement::{CarrierStackSample, observe_carrier_stacks};
mod direct;
use direct::set_pages;
pub(crate) use direct::{
    HIGH, LAPIC_VA, map_lapic, map_mmio, map_msix, physical_address, prepare_cpu_root,
    root_address, supervisor_alias, supervisor_branch,
};

pub(crate) struct Stack(Pages);

impl Stack {
    // Unoptimized notification and cleanup frames can exhaust 64 KiB before
    // returning to the dispatcher. Match the boot stack allowance in debug.
    pub(crate) const USABLE_BYTES: usize = if cfg!(debug_assertions) {
        128 * 1024
    } else {
        64 * 1024
    };

    pub(crate) fn allocate() -> Option<Self> {
        let pages = Pages::allocate(1 + Self::USABLE_BYTES / PAGE)?;
        set_pages(pages.start, 1, 0);
        Some(Self(pages))
    }
    pub(crate) fn top(&self) -> usize {
        self.0.start + self.0.count * PAGE
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        set_pages(self.0.start, 1, PRESENT | WRITE | NX);
    }
}

unsafe extern "C" {
    static __kernel_start: u8;
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
    static __kernel_end: u8;
    static boot_stack_guard: u8;
}

fn image_end() -> usize {
    (&raw const __kernel_end).addr()
}

/// Unique run of physical frames in the identity map.
pub struct Pages {
    start: usize,
    count: usize,
}

impl Pages {
    pub(crate) fn address(&self) -> usize {
        self.start
    }

    pub(crate) fn for_code(count: usize) -> Option<Self> {
        if !user_memory_available() {
            return None;
        }
        let window = direct::code_window();
        let reserve = kernel_reserve_pages();
        if let Some(start) = FRAMES.with(|frames| {
            (count <= frames.free_pages().saturating_sub(reserve))
                .then(|| frames.take_in(window.start, window.end, count))
                .flatten()
        }) {
            unsafe {
                ptr::write_bytes(start as *mut u8, 0, count * PAGE);
            }
            return Some(Self { start, count });
        }
        // Preserve large or pressure-bound allocations. The direct map promotes
        // a temporary split again once its final executable page is returned.
        Self::initialized(count, &[], reserve)
    }

    pub(crate) fn set_executable(&self, executable: bool) {
        let flags = if executable {
            PRESENT
        } else {
            PRESENT | WRITE | NX
        };
        set_pages(self.start, self.count, flags);
    }

    pub fn allocate(count: usize) -> Option<Self> {
        Self::initialized(count, &[], 0)
    }

    pub(crate) fn user_page(prefix: &[u8]) -> Option<Self> {
        if !user_memory_available() {
            return None;
        }
        Self::initialized(1, prefix, kernel_reserve_pages())
    }

    fn initialized(count: usize, prefix: &[u8], reserve: usize) -> Option<Self> {
        let len = count.checked_mul(PAGE)?;
        if len == 0 || prefix.len() > len {
            return None;
        }
        let take = || {
            if count == 1 {
                frame_cache::take(reserve)
            } else {
                FRAMES
                    .with(|pool| pool.take_heap_extent(count, count, reserve))
                    .map(|(at, _)| (at, false))
            }
        };
        let (start, clean) = take().or_else(|| {
            allocator::reclaim();
            take()
        })?;
        // No reference or user mapping exists until every byte is initialized.
        let dest = start as *mut u8;
        unsafe {
            if !prefix.is_empty() {
                ptr::copy_nonoverlapping(prefix.as_ptr(), dest, prefix.len());
            }
            if !clean && prefix.len() < len {
                ptr::write_bytes(dest.add(prefix.len()), 0, len - prefix.len());
            }
        }
        Some(Self { start, count })
    }

    pub(crate) fn recycle_table(self) {
        // Only detached page tables enter here, after the TLB barrier. Check
        // the final words as well as the child count before certifying the page.
        assert_eq!(self.count, 1);
        let words = unsafe { core::slice::from_raw_parts(self.start as *const u64, PAGE / 8) };
        if words.iter().all(|word| *word == 0) {
            let start = self.start;
            core::mem::forget(self);
            frame_cache::put(start, true);
        }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.start as *mut u8, self.count * PAGE) }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        // The owner keeps the frames live and excludes external writers for
        // this borrow (boot files are immutable, domain copies exclude runners).
        unsafe { core::slice::from_raw_parts(self.start as *const u8, self.count * PAGE) }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        if self.count == 1 {
            frame_cache::put(self.start, false);
        } else {
            FRAMES.with(|f| f.mark(self.start as u64, (self.count * PAGE) as u64, true));
        }
    }
}

fn boot_range(addr: usize, length: usize) -> *const u8 {
    // The QEMU Multiboot loader supplies physical addresses in the bootstrap map.
    assert!(
        addr != 0 && addr.checked_add(length).is_some_and(|end| end <= 1 << 30),
        "Multiboot pointer outside bootstrap map"
    );
    addr as *const u8
}

unsafe fn read32(addr: usize) -> u32 {
    unsafe { boot_range(addr, 4).cast::<u32>().read_unaligned() }
}
unsafe fn read64(addr: usize) -> u64 {
    unsafe { boot_range(addr, 8).cast::<u64>().read_unaligned() }
}

unsafe fn multiboot(
    pool: &mut Frames<{ PHYS_LIMIT / PAGE / 64 }>,
    mbi: usize,
    cmd: &mut [u8],
) -> usize {
    let flags = unsafe { read32(mbi) };
    let mut cmd_len = 0;
    if flags & 4 != 0 {
        let addr = unsafe { read32(mbi + 16) } as usize;
        loop {
            let byte = unsafe { boot_range(addr + cmd_len, 1).read() };
            if byte == 0 {
                break;
            }
            assert!(cmd_len < cmd.len(), "Multiboot command line too long");
            cmd[cmd_len] = byte;
            cmd_len += 1;
        }
    }

    unsafe {
        if flags & (1 << 6) != 0 {
            let len = read32(mbi + 44) as usize;
            let start = read32(mbi + 48) as usize;
            boot_range(start, len);
            // A reserved entry wins even if the firmware map overlaps.
            for available in [true, false] {
                let mut at = start;
                while at < start + len {
                    assert!(start + len - at >= 4);
                    let size = read32(at) as usize;
                    assert!(
                        size >= 20 && size <= start + len - at - 4,
                        "invalid Multiboot map"
                    );
                    if (read32(at + 20) == 1) == available {
                        pool.mark(read64(at + 4), read64(at + 12), available);
                    }
                    at += size + 4;
                }
            }
        } else {
            assert!(flags & 1 != 0, "loader supplied no memory sizes");
            pool.mark(1 << 20, u64::from(read32(mbi + 8)) * 1024, true);
        }
        if flags & 8 != 0 {
            let count = read32(mbi + 20) as usize;
            let addr = read32(mbi + 24) as usize;
            for i in 0..count {
                let record = addr + 16 * i;
                let start = read32(record);
                let end = read32(record + 4);
                pool.mark(
                    start as u64,
                    u64::from(end.checked_sub(start).unwrap()),
                    false,
                );
            }
        }
    }
    cmd_len
}

pub(crate) unsafe fn init(source: crate::boot::Source, cmd: &mut [u8]) -> usize {
    let mut cmd_len = 0;
    let (end, leaf_base) = FRAMES.with(|pool| {
        let mut required_end = 0;
        match source {
            crate::boot::Source::Multiboot(mbi) => {
                cmd_len = unsafe { multiboot(pool, mbi, cmd) };
            }
            crate::boot::Source::Efi(handoff) => {
                let map = unsafe { handoff.memory_map.bytes() };
                for available in [true, false] {
                    crate::firmware::walk(map, handoff.descriptor_size, |region| {
                        if region.available == available {
                            pool.mark(region.start, region.bytes, available);
                        }
                        // The loader retained its buffers and ACPI reclaim/NVS
                        // pages above the highest free extent are still readable.
                        if matches!(region.kind, 1 | 2 | 9 | 10) {
                            required_end = required_end
                                .max((region.start + region.bytes).min(PHYS_LIMIT as u64) as usize);
                        }
                    })
                    .expect("invalid EFI memory descriptors");
                }
            }
        }
        pool.mark(0, 2 << 20, false);
        let start = (&raw const __kernel_start).addr();
        pool.mark(start as u64, (image_end() - start) as u64, false);
        MANAGED_BYTES.store(pool.free_pages() * PAGE, Ordering::Relaxed);
        let end = pool.physical_end().max(required_end);
        let tables = end.div_ceil(512 * PAGE);
        let at = pool
            .take(tables * 2)
            .expect("no frames for direct-map page tables");
        assert!(
            at + tables * 2 * PAGE <= 1 << 30,
            "page tables outside bootstrap map"
        );
        (end, at)
    });
    unsafe {
        direct::install(end, leaf_base);
    }
    cmd_len
}
