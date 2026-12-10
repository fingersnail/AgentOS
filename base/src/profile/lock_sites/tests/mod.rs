extern crate std;

use super::*;
use crate::sync::{IrqLockSite, IrqSpinLock};
use iface_platform::Locked;
use std::cell::Cell;

#[path = "activity/src.rs"]
mod activity;
#[path = "store/src.rs"]
mod store;

std::thread_local! {
    static LAST: Cell<Option<Site>> = const { Cell::new(None) };
}

pub(crate) fn observe(site: Site) {
    LAST.set(Some(site));
}

#[track_caller]
fn acquire(lock: &impl Locked<()>) {
    lock.with(|_| ());
}

#[test]
fn shared_lock_preserves_external_callers_through_wrappers() {
    static IRQ: IrqLockSite = IrqLockSite { address: || 0 };
    let shared = IrqSpinLock::shared((), &IRQ);
    let mut table = LockSites::<4>::new();
    for (acquire, expected) in [
        (activity::call as fn(&IrqSpinLock<()>) -> u32, "activity"),
        (store::call, "objects"),
    ] {
        let line = acquire(&shared);
        let site = LAST.take().unwrap();
        assert_eq!(site.line(), line);
        assert_eq!(GROUPS[group(site.file())], expected);
        table.record(site, 3, 7);
    }
    let mut rows = [Totals::ZERO; GROUPS.len()];
    table.drain(|site, totals| rows[group(site.unwrap().file())].add(totals));
    for i in [6, 7] {
        assert_eq!(
            rows[i],
            Totals {
                calls: 1,
                wait: 3,
                hold: 7
            }
        );
    }
}

#[test]
fn full_table_retains_known_sites_and_accounts_for_every_overflow() {
    let a = Location::caller();
    let b = Location::caller();
    let c = Location::caller();
    let mut table = LockSites::<2>::new();
    for (site, wait, hold) in [(a, 4, 7), (b, 0, 9), (c, 1, 6), (a, 3, 5), (c, 3, 2)] {
        table.record(site, wait, hold);
    }
    let mut totals = Totals::ZERO;
    let mut overflow = Totals::ZERO;
    table.drain(|site, row| {
        totals.add(row);
        if site.is_none() {
            overflow = row;
        }
    });
    assert_eq!(
        totals,
        Totals {
            calls: 5,
            wait: 11,
            hold: 29
        }
    );
    assert_eq!(
        overflow,
        Totals {
            calls: 2,
            wait: 4,
            hold: 8
        }
    );
    table.record(c, 1, 2);
    table.drain(|site, row| {
        assert!(core::ptr::eq(site.unwrap(), c));
        assert_eq!(row.calls, 1);
    });
}
