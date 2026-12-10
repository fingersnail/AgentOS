use super::{
    __data_start, __rodata_start, __text_start, NX, PAGE, PHYS_LIMIT, PRESENT, WRITE,
    boot_stack_guard,
};
use crate::sync::ThreadLock;
use core::{
    arch::asm,
    sync::atomic::{AtomicUsize, Ordering},
};
use iface_platform::Locked;

const LARGE: usize = 512 * PAGE;
const PS: u64 = 1 << 7;
const GLOBAL: u64 = 1 << 8;
const TABLE_ADDR: u64 = 0x000f_ffff_ffff_f000;
pub(crate) const HIGH: usize = 0xffff_8000_0000_0000;
pub(crate) const LAPIC_VA: usize = 0xfee0_0000;

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
struct Table([u64; 512]);
const EMPTY: Table = Table([0; 512]);
static mut ROOT: Table = EMPTY;
static mut PDPT: [Table; 2] = [EMPTY; 2];
static mut DIRS: [[Table; PHYS_LIMIT >> 30]; 2] = [[EMPTY; PHYS_LIMIT >> 30]; 2];
static mut CARRIER_DIR: Table = EMPTY;
static mut MSI_DIR: Table = EMPTY;
const DEVICE_TABLES: usize = 32;
static mut DEVICE_LEAVES: [Table; DEVICE_TABLES] = [EMPTY; DEVICE_TABLES];
// The first 64 pages belong to the legacy MSI-X slot map.
static DEVICE_NEXT: AtomicUsize = AtomicUsize::new(64);
const MSI_BASE: usize = PHYS_LIMIT + (1 << 30);
static mut CARRIER_TABLES: [Table; super::carrier_stack::TABLE_COUNT] =
    [EMPTY; super::carrier_stack::TABLE_COUNT];
static mut MMIO: [[Table; 2]; 2] = [[EMPTY; 2]; 2];
static END: AtomicUsize = AtomicUsize::new(0);
static LEAVES: AtomicUsize = AtomicUsize::new(0);
static TABLES: AtomicUsize = AtomicUsize::new(0);
static EDIT: ThreadLock<()> = ThreadLock::new(());

mod code_window;
pub(crate) use code_window::prepare as prepare_cpu_root;

pub(crate) fn root_address() -> usize {
    code_window::current_root()
}

pub(crate) fn supervisor_branch() -> u64 {
    unsafe { (&raw const PDPT).cast::<Table>().add(1).addr() as u64 | PRESENT | WRITE }
}

unsafe fn directory(branch: usize) -> *mut u64 {
    unsafe {
        (&raw mut DIRS)
            .cast::<Table>()
            .add(branch * (PHYS_LIMIT >> 30))
            .cast()
    }
}

unsafe fn leaves(branch: usize, chunk: usize) -> *mut u64 {
    let base = LEAVES.load(Ordering::Relaxed);
    let index = branch * TABLES.load(Ordering::Relaxed) + chunk;
    (base + index * PAGE) as *mut u64
}

// Only the upper supervisor alias is identical across all address spaces.
// Keep the low identity translations local to the kernel PCID.
fn global(branch: usize) -> u64 {
    if branch == 1 { GLOBAL } else { 0 }
}

// Ordinary allocations can still use these frames when memory is tight.
pub(super) fn code_window() -> core::ops::Range<usize> {
    let end = END.load(Ordering::Relaxed);
    let start = end.saturating_sub((end / 64).clamp(LARGE, 32 << 20)) & !(LARGE - 1);
    start..end
}
fn can_be_large(start: usize, end: usize) -> bool {
    let stop = start + LARGE;
    start != 0
        && stop <= end
        && start < code_window().start
        && !(start..stop).contains(&(&raw const boot_stack_guard).addr())
        && (stop <= (&raw const __text_start).addr() || start >= (&raw const __data_start).addr())
}

pub(super) unsafe fn install(end: usize, leaf_base: usize) {
    let tables = end.div_ceil(LARGE);
    let text = (&raw const __text_start).addr();
    let rodata = (&raw const __rodata_start).addr();
    let data = (&raw const __data_start).addr();
    let guard = (&raw const boot_stack_guard).addr();
    END.store(end, Ordering::Relaxed);
    LEAVES.store(leaf_base, Ordering::Relaxed);
    TABLES.store(tables, Ordering::Relaxed);
    unsafe {
        for branch in 0..2 {
            let pdpt = (&raw mut PDPT).cast::<Table>().add(branch).cast::<u64>();
            let pd = directory(branch);
            (&raw mut ROOT)
                .cast::<u64>()
                .add(branch * 256)
                .write(pdpt.addr() as u64 | PRESENT | WRITE);
            for i in 0..tables.div_ceil(512) {
                pdpt.add(i)
                    .write(pd.add(i * 512).addr() as u64 | PRESENT | WRITE);
            }
            for chunk in 0..tables {
                let start = chunk * LARGE;
                let homogeneous = can_be_large(start, end);
                let pt = leaves(branch, chunk);
                // Split tables are reserved at boot; a guard or W^X update
                // can always demote a large leaf without allocating under EDIT.
                for i in 0..512 {
                    let addr = start + i * PAGE;
                    let flags = if addr == 0 || addr == guard || addr >= end {
                        pt.add(i).write(0);
                        continue;
                    } else if (text..rodata).contains(&addr) {
                        PRESENT
                    } else if (rodata..data).contains(&addr) {
                        PRESENT | NX
                    } else {
                        PRESENT | WRITE | NX
                    };
                    pt.add(i).write(addr as u64 | flags | global(branch));
                }
                let pde = if homogeneous {
                    start as u64 | PRESENT | WRITE | NX | PS | global(branch)
                } else {
                    pt.addr() as u64 | PRESENT | WRITE
                };
                pd.add(chunk).write(pde);
            }
        }
        (&raw mut ROOT)
            .cast::<u64>()
            .add(1)
            .write(super::scatter::root_entry());
        // Permanently install the parent entries before starting other CPUs.
        // This range exists only in the kernel root and starts beyond device RAM.
        let dir = &raw mut CARRIER_DIR;
        (&raw mut PDPT)
            .cast::<u64>()
            .add(PHYS_LIMIT >> 30)
            .write(dir.addr() as u64 | PRESENT | WRITE);
        for i in 0..super::carrier_stack::TABLE_COUNT {
            let pt = (&raw mut CARRIER_TABLES).cast::<Table>().add(i);
            dir.cast::<u64>()
                .add(i)
                .write(pt.addr() as u64 | PRESENT | WRITE);
        }
        let msix = &raw mut MSI_DIR;
        for i in 0..DEVICE_TABLES {
            let leaf = (&raw mut DEVICE_LEAVES).cast::<Table>().add(i);
            msix.cast::<u64>()
                .add(i)
                .write(leaf.addr() as u64 | PRESENT | WRITE);
        }
        (&raw mut PDPT)
            .cast::<u64>()
            .add(MSI_BASE >> 30)
            .write(msix.addr() as u64 | PRESENT | WRITE);
        code_window::install_boot();
        asm!("mov cr3, {}", in(reg) root_address(), options(nostack));
    }
}

fn carrier_pte(index: usize) -> &'static core::sync::atomic::AtomicU64 {
    assert!(index < super::carrier_stack::TABLE_COUNT * 512);
    // These statically allocated tables are initialized before carriers start.
    // Each slot allocator owns disjoint, aligned entries, accessed atomically.
    unsafe {
        &*(&raw mut CARRIER_TABLES)
            .cast::<core::sync::atomic::AtomicU64>()
            .add(index)
    }
}

/// Resolve a live kernel RAM address, preserving the offset within its frame.
/// The caller keeps the backing allocated while using the result.
pub(crate) fn physical_address(address: usize) -> Option<usize> {
    let end = END.load(Ordering::Relaxed);
    let carrier_end = PHYS_LIMIT + super::carrier_stack::TABLE_COUNT * 512 * PAGE;
    let physical = if address < end {
        address
    } else if (HIGH..HIGH + end).contains(&address) {
        address - HIGH
    } else if (PHYS_LIMIT..carrier_end).contains(&address) {
        let offset = address - PHYS_LIMIT;
        let pte = carrier_pte(offset / PAGE).load(Ordering::Acquire);
        if pte & PRESENT == 0 {
            return None;
        }
        (pte & TABLE_ADDR) as usize + offset % PAGE
    } else {
        super::scatter::backing_address(address)?
    };
    (physical < end).then_some(physical)
}

pub(crate) fn supervisor_alias(address: usize) -> Option<usize> {
    physical_address(address).map(|physical| HIGH + physical)
}

pub(super) fn map_carrier(first: usize, phys: usize, count: usize) {
    for i in 0..count {
        carrier_pte(first + i).store(
            (phys + i * PAGE) as u64 | PRESENT | WRITE | NX,
            Ordering::Release,
        );
    }
}

pub(super) fn unmap_carrier(first: usize, count: usize) -> usize {
    let physical = carrier_pte(first).load(Ordering::Acquire) & TABLE_ADDR;
    for i in 0..count {
        carrier_pte(first + i).store(0, Ordering::Release);
    }
    crate::smp::invalidate_direct(PHYS_LIMIT + first * PAGE, count * PAGE);
    physical as usize
}

pub(super) fn set_pages(start: usize, count: usize, flags: u64) {
    let end = start + count * PAGE;
    let mut flush = start..end;
    let mut interested = 0;
    let window = code_window();
    EDIT.with(|_| unsafe {
        for chunk in start / LARGE..end.div_ceil(LARGE) {
            let base = chunk * LARGE;
            if window.contains(&base) {
                for address in (start.max(base)..end.min(base + LARGE)).step_by(PAGE) {
                    interested |= code_window::replace_page(address, flags);
                }
                continue;
            }
            for branch in 0..2 {
                let pt = leaves(branch, chunk);
                let mut used = false;
                for addr in (start.max(base)..end.min(base + LARGE)).step_by(PAGE) {
                    used |= code_window::replace(
                        pt.add(addr / PAGE % 512),
                        addr,
                        flags | global(branch),
                    );
                }
                let old = (&*directory(branch)
                    .add(chunk)
                    .cast::<core::sync::atomic::AtomicU64>())
                    .load(Ordering::Acquire);
                let normal = PRESENT | WRITE | NX | global(branch);
                let new = if old & PS != 0 {
                    Some(pt.addr() as u64 | PRESENT | WRITE)
                } else if flags == PRESENT | WRITE | NX
                    && can_be_large(base, END.load(Ordering::Relaxed))
                    && (0..512).all(|i| {
                        (&*pt.add(i).cast::<core::sync::atomic::AtomicU64>())
                            .load(Ordering::Acquire)
                            & !0x60
                            == (base + i * PAGE) as u64 | normal
                    })
                {
                    Some(base as u64 | normal | PS)
                } else {
                    None
                };
                interested |= code_window::edit_directory(branch, chunk, new, used);
                if new.is_some() {
                    flush.start = flush.start.min(base);
                    flush.end = flush.end.max(base + LARGE);
                }
            }
        }
    });
    crate::smp::invalidate_direct_on(flush.start, flush.len(), interested);
}

/// Install one uncacheable MSI-X entry after PCI enumeration. Each device has
/// a permanent, disjoint pair of kernel-only virtual pages for its first entry.
pub(crate) unsafe fn map_msix(slot: usize, physical: u64) -> usize {
    assert!(slot < 32);
    let offset = physical as usize % PAGE;
    let first = slot * 2;
    for i in 0..(offset + 16).div_ceil(PAGE) {
        let flags = PRESENT | WRITE | NX | (3 << 3);
        let phys = (physical & !(PAGE as u64 - 1)) + (i * PAGE) as u64;
        unsafe {
            (&raw mut DEVICE_LEAVES)
                .cast::<core::sync::atomic::AtomicU64>()
                .add(first + i)
                .as_ref()
                .unwrap()
                .store(phys | flags, Ordering::Release);
        }
    }
    MSI_BASE + first * PAGE + offset
}

/// Permanently map an assigned PCI BAR or firmware register range. Each
/// allocation owns fresh PTEs, shared by every CPU kernel root. Callers
/// validate the hardware aperture before publishing a driver.
pub(crate) unsafe fn map_mmio(physical: u64, length: usize) -> Option<usize> {
    if physical == 0 || length == 0 || physical.checked_add(length as u64)? > 1 << 52 {
        return None;
    }
    let offset = physical as usize % PAGE;
    let n = offset.checked_add(length)?.div_ceil(PAGE);
    let first = DEVICE_NEXT
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |i| {
            i.checked_add(n).filter(|&end| end <= 512 * DEVICE_TABLES)
        })
        .ok()?;
    for i in 0..n {
        let phys = (physical & !(PAGE as u64 - 1)) + (i * PAGE) as u64;
        unsafe {
            (&raw mut DEVICE_LEAVES)
                .cast::<core::sync::atomic::AtomicU64>()
                .add(first + i)
                .as_ref()?
                .store(phys | PRESENT | WRITE | NX | (3 << 3), Ordering::Release);
        }
    }
    Some(MSI_BASE + first * PAGE + offset)
}

pub(crate) unsafe fn map_lapic(pa: u64) {
    unsafe { map_device(LAPIC_VA, pa, 0) }
}


unsafe fn map_device(va: usize, pa: u64, device: usize) {
    // The BSP installs MMIO before cloning the per-CPU directories.
    assert_eq!(crate::smp::count(), 1);
    EDIT.with(|_| unsafe {
        let chunk = va / LARGE;
        for branch in 0..2 {
            let pd = directory(branch);
            let entry = pd.add(chunk);
            let prior = entry.read_volatile();
            let pt = if prior & PS != 0 {
                leaves(branch, chunk)
            } else if prior & PRESENT != 0 {
                (prior & TABLE_ADDR) as *mut u64
            } else {
                (&raw mut MMIO)
                    .cast::<Table>()
                    .add(device * 2 + branch)
                    .cast()
            };
            // PWT + PCD select the x86 reset PAT's uncacheable entry.
            pt.add(va / PAGE % 512)
                .write_volatile(pa | PRESENT | WRITE | NX | (3 << 3) | global(branch));
            entry.write_volatile(pt.addr() as u64 | PRESENT | WRITE);
            let pdpt = (&raw mut PDPT).cast::<Table>().add(branch).cast::<u64>();
            pdpt.add(va >> 30)
                .write_volatile(pd.add((va >> 30) * 512).addr() as u64 | PRESENT | WRITE);
        }
        asm!("invlpg [{}]", "invlpg [{}]", in(reg) va, in(reg) HIGH + va, options(nostack));
    });
}
