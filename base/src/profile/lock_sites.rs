//! A CPU owns its table while recording. Only the export path inspects
//! source paths. Keeping the Location itself also preserves line and column.
use core::panic::Location;

pub(crate) const GROUPS: [&str; 10] = [
    "allocator",
    "carrier",
    "irq",
    "block",
    "measure",
    "runtime",
    "activity",
    "objects",
    "other",
    "overflow",
];
pub(crate) const OVERFLOW: usize = GROUPS.len() - 1;

pub(crate) fn group(file: &str) -> usize {
    if file.contains("base/src/memory") || file.contains("base/src/heap") {
        0
    } else if file.contains("base/src/carriers") {
        1
    } else if file.contains("base/src/apic") || file.contains("base/src/smp") {
        2
    } else if file.contains("drivers/src") || file.contains("service_queue") {
        3
    } else if file.contains("measure/src") {
        4
    } else if file.contains("runtime/") {
        5
    } else if file.contains("activity/src") {
        6
    } else if file.contains("objects") || file.contains("store/src") {
        7
    } else {
        8
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Totals {
    pub calls: u64,
    pub wait: u64,
    pub hold: u64,
}

impl Totals {
    const ZERO: Self = Self {
        calls: 0,
        wait: 0,
        hold: 0,
    };

    pub(crate) fn add(&mut self, other: Self) {
        self.calls += other.calls;
        self.wait += other.wait;
        self.hold += other.hold;
    }
}

type Site = &'static Location<'static>;

#[derive(Clone, Copy)]
struct Entry {
    site: Option<Site>,
    totals: Totals,
}

impl Entry {
    const EMPTY: Self = Self {
        site: None,
        totals: Totals::ZERO,
    };
}

pub(crate) struct LockSites<const N: usize> {
    entries: [Entry; N],
    overflow: Totals,
}

impl<const N: usize> LockSites<N> {
    pub(crate) const fn new() -> Self {
        assert!(N.is_power_of_two());
        Self {
            entries: [Entry::EMPTY; N],
            overflow: Totals::ZERO,
        }
    }

    pub(crate) fn record(&mut self, site: Site, wait: u64, hold: u64) {
        let sample = Totals {
            calls: 1,
            wait,
            hold,
        };
        let first = core::ptr::from_ref(site).addr() / align_of::<Location>();
        for offset in 0..N {
            let entry = &mut self.entries[first.wrapping_add(offset) & (N - 1)];
            match entry.site {
                Some(previous) if !core::ptr::eq(previous, site) => continue,
                None => entry.site = Some(site),
                _ => {}
            }
            entry.totals.add(sample);
            return;
        }
        self.overflow.add(sample);
    }

    pub(crate) fn drain(&mut self, mut visit: impl FnMut(Option<Site>, Totals)) {
        for entry in &mut self.entries {
            if let Some(site) = entry.site.take() {
                visit(Some(site), core::mem::take(&mut entry.totals));
            }
        }
        if self.overflow.calls != 0 {
            visit(None, core::mem::take(&mut self.overflow));
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
#[path = "lock_sites/tests/mod.rs"]
pub(crate) mod tests;
