//! Recursive passes own their stack anchor. An address captured by one parse
//! must never be used to measure recursion on another carrier.

use crate::error::{Error, Result};

#[cfg(target_os = "none")]
const BUDGET: usize = if cfg!(debug_assertions) {
    48 << 10
} else {
    34 << 10
};
#[cfg(all(not(target_os = "none"), not(target_family = "wasm")))]
const BUDGET: usize = if cfg!(debug_assertions) {
    1 << 20
} else {
    3 << 19
};
#[cfg(target_family = "wasm")]
const BUDGET: usize = 384 << 10;

#[inline(always)]
fn sp() -> usize {
    let probe = 0u8;
    core::hint::black_box(&probe) as *const u8 as usize
}

#[derive(Debug, Clone)]
pub(crate) struct Budget {
    entry: usize,
}

impl Default for Budget {
    #[inline(always)]
    fn default() -> Self {
        Self { entry: sp() }
    }
}

impl Budget {
    #[inline]
    pub(crate) fn check(&self) -> Result<()> {
        self.check_at(sp())
    }

    #[inline]
    fn check_at(&self, current: usize) -> Result<()> {
        // The constructor can have a larger frame than the first caller.
        if self.entry.saturating_sub(current) > BUDGET {
            return Err(Error::Parse(
                "Expression tree is too large (native stack limit reached)".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_stack_origins_still_reject_excess_recursion() {
        let a = Budget { entry: 12 << 20 };
        let b = Budget { entry: 10 << 20 };
        assert!(a.check_at(a.entry - 32).is_ok());
        assert!(b.check_at(b.entry - 32).is_ok());
        assert!(a.check_at(a.entry - BUDGET).is_ok());
        assert!(a.check_at(a.entry - BUDGET - 1).is_err());
        assert!(b.check_at(b.entry - BUDGET - 1).is_err());
    }
}
