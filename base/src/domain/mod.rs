use alloc::{boxed::Box, sync::Arc};
use iface_domain::{Error, PAGE_SIZE, PageSource, RegionPage, RegionPageData};

#[cfg(target_os = "none")]
mod controls;
#[cfg(all(feature = "diagnostics", target_os = "none"))]
pub mod mapping_stats;
#[cfg(all(feature = "diagnostics", target_os = "none"))]
pub mod edit_witness;

/// Linux compatibility scenarios can also be built without base diagnostics.
#[cfg(target_os = "none")]
pub fn start_tlb_window() {
    #[cfg(feature = "diagnostics")]
    mapping_stats::start();
}

#[cfg(target_os = "none")]
pub fn finish_tlb_window() -> Option<(u64, u64)> {
    #[cfg(feature = "diagnostics")]
    {
        let counts = mapping_stats::finish();
        Some((counts.invpcid_instructions, counts.full_invalidations))
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        None
    }
}

/// Results from one synchronous invalidation, measured on the issuing CPU.
#[derive(Default)]
pub(crate) struct InvalidationCounts {
    pub remote_ipis: u32,
    pub local_tagged_pages: u32,
}

impl InvalidationCounts {
    fn record_repair(self, faults: &iface_domain::ExecutionFaultCounters) {
        faults.record_repair(u64::from(self.local_tagged_pages));
    }
}

mod pages;
mod scalar;
#[cfg(target_os = "none")]
pub(crate) use controls::{invalidate_tagged, retains_tag};
#[cfg(all(target_os = "none", feature = "diagnostics"))]
pub use service::record;

#[cfg(all(target_os = "none", feature = "diagnostics"))]
pub fn mode_settings() -> (bool, bool, usize) {
    let mode = controls::Mode::selected();
    (mode.pcid(), mode.shared_idt(), mode.fpu())
}
#[cfg(target_os = "none")]
mod service;
#[cfg(target_os = "none")]
pub use service::install;
#[cfg(target_os = "none")]
mod cpu;
#[cfg(target_os = "none")]
pub(crate) use cpu::{in_user, init_cpu};

fn zeroed_page() -> Arc<RegionPage> {
    let data = Box::<RegionPageData>::new_zeroed();
    // All bit patterns are valid for the page's AtomicU8 elements.
    Arc::new(RegionPage::from_data(unsafe { data.assume_init() }))
}

fn page_with_prefix(
    bytes: &[u8],
    allocate: impl FnOnce() -> Result<Box<core::mem::MaybeUninit<RegionPageData>>, Error>,
) -> Result<Arc<RegionPage>, Error> {
    if bytes.len() > PAGE_SIZE {
        return Err(Error::InvalidRange);
    }
    let mut data = allocate()?;
    let dst = data.as_mut_ptr().cast::<u8>();
    // The allocation is private. Copy the initialized prefix and clear only
    // the suffix, including the entire page for an empty prefix.
    let data = unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        dst.add(bytes.len()).write_bytes(0, PAGE_SIZE - bytes.len());
        data.assume_init()
    };
    Arc::try_new(RegionPage::from_data(data)).map_err(|_| Error::Exhausted)
}

fn duplicate_page(source: PageSource<'_>) -> Result<Arc<RegionPage>, Error> {
    let src = match source {
        PageSource::Working(page) => page.as_ptr(),
        PageSource::Frozen(page) => page.as_ptr(),
    };
    #[cfg(target_os = "none")]
    let mut data = crate::memory::domain_page()?;
    #[cfg(not(target_os = "none"))]
    let mut data = Box::<RegionPageData>::try_new_uninit().map_err(|_| Error::Exhausted)?;
    // The borrowed backing pins the whole page. MOVSB also preserves the
    // byte-granular atomic reads required for a concurrently writable source.
    let data = unsafe {
        copy_bytes(src, data.as_mut_ptr().cast(), PAGE_SIZE);
        data.assume_init()
    };
    Arc::try_new(RegionPage::from_data(data)).map_err(|_| Error::Exhausted)
}

// The mapping pin keeps the source and destination valid throughout the transfer.
// x86 MOVSB implements relaxed, byte-granular loads and stores even when other
// vCPUs access the page. Do not form Rust byte slices over live guest memory.
unsafe fn copy_bytes(src: *const u8, dst: *mut u8, len: usize) {
    unsafe {
        core::arch::asm!("rep movsb", inout("rsi") src => _, inout("rdi") dst => _,
            inout("rcx") len => _, options(nostack, preserves_flags));
    }
}

fn read_region(page: &RegionPage, offset: usize, dst: &mut [u8]) -> Result<(), Error> {
    let bytes = page.range(offset, dst.len())?;
    unsafe {
        copy_bytes(bytes.as_ptr().cast(), dst.as_mut_ptr(), dst.len());
    }
    Ok(())
}

fn write_region(page: &RegionPage, offset: usize, src: &[u8]) -> Result<(), Error> {
    let bytes = page.range(offset, src.len())?;
    unsafe {
        copy_bytes(src.as_ptr(), bytes.as_ptr().cast_mut().cast(), src.len());
    }
    Ok(())
}

fn copy_region(src: &RegionPage, dst: &RegionPage) {
    if !core::ptr::eq(src, dst) {
        unsafe {
            copy_bytes(src.as_ptr(), dst.as_ptr().cast_mut(), PAGE_SIZE);
        }
    }
}

#[cfg(test)]
mod initialization_tests {
    use super::*;
    use core::sync::atomic::Ordering::Relaxed;

    #[test]
    fn prefix_initializes_all_bytes_of_reused_storage() {
        let input = [0x53; PAGE_SIZE];
        for n in [0, 1, PAGE_SIZE - 1, PAGE_SIZE] {
            let page = page_with_prefix(&input[..n], || {
                let mut data = Box::<RegionPageData>::new_uninit();
                // Fill the entire allocation with a visible prior value.
                unsafe { data.as_mut_ptr().cast::<u8>().write_bytes(0xab, PAGE_SIZE) };
                Ok(data)
            }).unwrap();
            assert!(page.0[..n].iter().all(|b| b.load(Relaxed) == 0x53));
            assert!(page.0[n..].iter().all(|b| b.load(Relaxed) == 0));
        }
        assert!(matches!(page_with_prefix(&[0; PAGE_SIZE + 1], || unreachable!()), Err(Error::InvalidRange)));
        assert!(matches!(page_with_prefix(b"partial", || Err(Error::Exhausted)), Err(Error::Exhausted)));
    }

    #[test]
    fn working_and_frozen_copies_are_independent() {
        let source = zeroed_page();
        for (i, byte) in source.0.iter().enumerate() {
            byte.store((i % 251) as u8, Relaxed);
        }
        let working = duplicate_page(PageSource::Working(&source)).unwrap();
        let frozen = iface_domain::ReadOnlyPage::seal(source).ok().unwrap();
        let copy = duplicate_page(PageSource::Frozen(&frozen)).unwrap();
        for (i, byte) in copy.0.iter().enumerate() {
            assert_eq!(byte.load(Relaxed), (i % 251) as u8);
            assert_eq!(working.0[i].load(Relaxed), frozen.byte(i));
            byte.store(0xff, Relaxed);
            working.0[i].store(0xfe, Relaxed);
            assert_eq!(frozen.byte(i), (i % 251) as u8);
        }
    }
}
