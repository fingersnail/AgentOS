//! A kernel-only virtual heap extent may be backed by independent physical
//! pages. The physical allocator lock covers reservations and table edits.
//! Page-table pages remain installed once published to hardware walkers.
use super::{NX, PAGE, PRESENT, WRITE};
use crate::frames::Frames;
use core::{
    ptr,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::*},
};

const ENTRIES: usize = 512;
const DIRECTORY_PAGES: usize = ENTRIES * ENTRIES;
const TOTAL_PAGES: usize = ENTRIES * DIRECTORY_PAGES;
const BASE: usize = TOTAL_PAGES * PAGE; // PML4[1], kernel CR3 only
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
const FLAGS: u64 = PRESENT | WRITE | NX;

#[repr(C, align(4096))]
struct Table([AtomicU64; ENTRIES]);
static ROOT: Table = Table([const { AtomicU64::new(0) }; ENTRIES]);
static HINT: AtomicUsize = AtomicUsize::new(0);

pub(super) fn root_entry() -> u64 {
    (&raw const ROOT).addr() as u64 | FLAGS
}

fn table(entry: &AtomicU64) -> Option<&'static Table> {
    let address = entry.load(Acquire) & ADDRESS;
    // Direct-map pages used as tables are retained for the life of the kernel.
    (address != 0).then(|| unsafe { &*(address as *const Table) })
}

fn ensure_table<const N: usize>(parent: &AtomicU64, pool: &mut Frames<N>) -> &'static Table {
    table(parent).unwrap_or_else(|| {
        let address = pool.take(1).expect("reserved heap page table");
        unsafe { ptr::write_bytes(address as *mut u8, 0, PAGE) };
        parent.store(address as u64 | FLAGS, Release);
        unsafe { &*(address as *const Table) }
    })
}

fn directory(page: usize) -> &'static AtomicU64 {
    &ROOT.0[page / DIRECTORY_PAGES]
}

fn leaf(page: usize) -> Option<&'static Table> {
    table(&table(directory(page))?.0[page / ENTRIES % ENTRIES])
}

pub(super) fn backing_address(address: usize) -> Option<usize> {
    let offset = address.checked_sub(BASE)?;
    let page = offset / PAGE;
    if page >= TOTAL_PAGES {
        return None;
    }
    let pte = leaf(page)?.0[page % ENTRIES].load(Acquire);
    (pte & PRESENT != 0).then_some((pte & ADDRESS) as usize + offset % PAGE)
}

fn find_extent(first: usize, end: usize, need: usize) -> Option<usize> {
    let mut at = first;
    let mut begin = first;
    while at < end {
        let next = if table(directory(at)).is_none() {
            (at / DIRECTORY_PAGES + 1) * DIRECTORY_PAGES
        } else if let Some(pt) = leaf(at) {
            if pt.0[at % ENTRIES].load(Relaxed) & PRESENT != 0 {
                begin = at + 1;
            }
            at + 1
        } else {
            (at / ENTRIES + 1) * ENTRIES
        };
        at = next.min(end);
        if at - begin >= need {
            return Some(begin);
        }
    }
    None
}

pub(super) fn grow<const N: usize>(pool: &mut Frames<N>, pages: usize, reserve: usize) -> Option<usize> {
    if pages == 0 || pages > pool.free_pages().saturating_sub(reserve).min(TOTAL_PAGES) {
        return None;
    }
    let hint = HINT.load(Relaxed);
    let start = find_extent(hint, TOTAL_PAGES, pages)
        .or_else(|| find_extent(0, (hint + pages - 1).min(TOTAL_PAGES), pages))?;
    let end = start + pages;
    // Reserve data and every missing level before publishing the first PTE.
    let directories = (start / DIRECTORY_PAGES..end.div_ceil(DIRECTORY_PAGES))
        .filter(|i| table(&ROOT.0[*i]).is_none())
        .count();
    let leaves = (start / ENTRIES..end.div_ceil(ENTRIES))
        .filter(|i| leaf(i * ENTRIES).is_none())
        .count();
    if pages + directories + leaves > pool.free_pages().saturating_sub(reserve) {
        return None;
    }
    let mut at = start;
    while at < end {
        let dir = ensure_table(directory(at), pool);
        let pt = ensure_table(&dir.0[at / ENTRIES % ENTRIES], pool);
        let stop = ((at / ENTRIES + 1) * ENTRIES).min(end);
        for page in at..stop {
            let physical = pool.take(1).expect("reserved heap data page");
            pt.0[page % ENTRIES].store(physical as u64 | FLAGS, Release);
        }
        at = stop;
    }
    HINT.store(end % TOTAL_PAGES, Relaxed);
    Some(BASE + start * PAGE)
}

pub(super) fn donate<const N: usize>(pool: &mut Frames<N>, address: usize, len: usize) {
    if address < BASE {
        pool.mark(address as u64, len as u64, true);
        return;
    }
    let first = (address - BASE) / PAGE;
    for page in first..first + len / PAGE {
        let old = leaf(page).unwrap().0[page % ENTRIES].swap(0, AcqRel);
        assert_ne!(old & PRESENT, 0);
        pool.mark(old & ADDRESS, PAGE as u64, true);
    }
    // All borrowers are gone and the frame lock keeps these frames out of
    // circulation until every CPU acknowledges removal of the old mappings.
    crate::smp::invalidate_direct(address, len);
    HINT.fetch_min(first, Relaxed);
}
