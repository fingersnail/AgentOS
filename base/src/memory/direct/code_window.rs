//! Private low leaf entries let the hardware record which CPUs have actually
//! translated each code-window page. Other RAM, MMIO and the supervisor branch
//! retain their normal mappings. All roots belong to the same kernel PCID.
use super::*;
use core::sync::atomic::{AtomicU64, Ordering::*};

const GIB: usize = 1 << 30;
const AD: u64 = (1 << 5) | (1 << 6);

#[unsafe(export_name = "base_kernel_roots")]
static ROOTS: [AtomicUsize; crate::smp::MAX_CPUS] =
    [const { AtomicUsize::new(0) }; crate::smp::MAX_CPUS];

pub(super) fn install_boot() {
    ROOTS[0].store((&raw const ROOT).addr(), Release);
}

pub(super) fn current_root() -> usize {
    ROOTS[crate::smp::current() as usize].load(Acquire)
}

fn page(root: usize, index: usize) -> *mut u64 {
    (root + index * PAGE) as *mut u64
}

unsafe fn copy_table(dst: *mut u64, src: *const u64) {
    for i in 0..512 {
        unsafe {
            dst.add(i)
                .write((&*src.add(i).cast::<AtomicU64>()).load(Relaxed) & !AD);
        }
    }
}

/// CPU-private storage is allocated only for CPUs actually started, before
/// their INIT/SIPI. Private directory entries track access even for ordinary huge pages.
pub(crate) fn prepare(cpu: usize) -> usize {
    let window = code_window();
    let dirs = directory_count();
    let chunks = window.end.div_ceil(LARGE) - window.start / LARGE;
    let tables = super::super::Pages::allocate(2 + dirs + chunks).expect("AP direct-map tables");
    let root = tables.address();
    EDIT.with(|_| unsafe {
        let flags = PRESENT | WRITE;
        copy_table(page(root, 0), (&raw const ROOT).cast());
        copy_table(page(root, 1), (&raw const PDPT).cast());
        page(root, 0).write(page(root, 1).addr() as u64 | flags);
        for d in 0..dirs {
            let pd = page(root, 2 + d);
            copy_table(pd, directory(0).add(d * 512));
            if (&*(&raw const PDPT).cast::<AtomicU64>().add(d)).load(Acquire) & PRESENT != 0 {
                page(root, 1).add(d).write(pd.addr() as u64 | flags);
            }
        }
        for i in 0..chunks {
            let chunk = window.start / LARGE + i;
            let pt = page(root, 2 + dirs + i);
            copy_table(pt, leaves(0, chunk));
            page(root, 2 + chunk / 512)
                .add(chunk % 512)
                .write(pt.addr() as u64 | flags);
        }
        ROOTS[cpu].store(root, Release);
    });
    core::mem::forget(tables);
    root
}

fn secondaries(mut f: impl FnMut(usize, usize)) {
    for (cpu, slot) in ROOTS.iter().enumerate().skip(1) {
        let root = slot.load(Acquire);
        if root != 0 {
            f(cpu, root);
        }
    }
}

fn directory_count() -> usize {
    END.load(Relaxed).div_ceil(GIB).max(LAPIC_VA / GIB + 1)
}

// If the PDE changes size or target, invalidate every CPU whose old directory
// entry was walked. A shared 4 KiB leaf further limits that set to zero when
// hardware never accessed it. The high branch can also be walked in user CR3.
pub(super) unsafe fn edit_directory(
    branch: usize,
    chunk: usize,
    new: Option<u64>,
    leaf_used: bool,
) -> u32 {
    let mut mask = 0;
    let mut visit = |ptr: *mut u64, cpus| unsafe {
        let entry = &*ptr.cast::<AtomicU64>();
        let old = match new {
            Some(value) => entry.swap(value, AcqRel),
            None => entry.load(Acquire),
        };
        if old & AD != 0 && (new.is_some() || leaf_used) {
            mask |= cpus;
        }
    };
    unsafe {
        visit(
            directory(branch).add(chunk),
            if branch == 1 { u32::MAX } else { 1 },
        );
        if branch == 0 {
            secondaries(|cpu, root| visit(page(root, 2 + chunk / 512).add(chunk % 512), 1 << cpu));
        }
    }
    mask
}

pub(super) unsafe fn replace(entry: *mut u64, physical: usize, flags: u64) -> bool {
    let pte = unsafe { &*entry.cast::<AtomicU64>() };
    let value = if flags & PRESENT == 0 {
        0
    } else {
        physical as u64 | flags
    };
    if pte.load(Acquire) & !AD == value {
        return false;
    }
    // A/D are set atomically by the page walker. Clearing A while replacing
    // a translation always invalidates its previous holders before reuse.
    pte.swap(value, AcqRel) & AD != 0
}

pub(super) unsafe fn replace_page(address: usize, flags: u64) -> u32 {
    let win = code_window();
    let chunk = address / LARGE;
    let index = address / PAGE % 512;
    let dirs = directory_count();
    let mut cpus = 0;
    unsafe {
        // The upper alias is global across domain roots. If hardware ever
        // translated it, every CPU sharing that upper entry is a candidate.
        if replace(leaves(1, chunk).add(index), address, flags | GLOBAL) {
            cpus = u32::MAX;
        }
        if replace(leaves(0, chunk).add(index), address, flags) {
            cpus |= 1;
        }
        secondaries(|cpu, root| {
            let pt = page(root, 2 + dirs + chunk - win.start / LARGE);
            if replace(pt.add(index), address, flags) {
                cpus |= 1 << cpu;
            }
        });
    }
    cpus
}
