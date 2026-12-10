//! A matcher may keep a candidate longer than its subscription or deadline.
//! Its receipt lives exactly as long as the ticket or one of its claimants.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Terminal {
    Decided = 1,
    Expired,
    Revoked,
}

#[derive(Clone, Debug)]
pub struct Receipt(Arc<AtomicU8>);

pub struct Issuer(Arc<AtomicU8>);

impl Issuer {
    pub fn issue() -> (Self, Receipt) {
        let state = Arc::new(AtomicU8::new(0));
        (Self(state.clone()), Receipt(state))
    }

    pub fn issued(&self, receipt: &Receipt) -> bool {
        Arc::ptr_eq(&self.0, &receipt.0)
    }

    pub fn finish(self, end: Terminal) {
        self.0.store(end as u8, Ordering::Release);
    }
}

impl Receipt {
    pub fn terminal(&self) -> Option<Terminal> {
        match self.0.load(Ordering::Acquire) {
            1 => Some(Terminal::Decided),
            2 => Some(Terminal::Expired),
            3 => Some(Terminal::Revoked),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct Counts {
    pub unchecked_deliveries: u64,
    pub late_expired: u64,
    pub revoked: u64,
    pub recreated: u64,
    pub duplicate: u64,
}
