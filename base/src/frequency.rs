//! Use the enumerated crystal ratio first, then the nominal core MHz.
//! A missing frequency asks the caller to measure against HPET or PIT.
pub(super) fn from_cpuid(ratio: Option<(u32, u32, u32)>, mhz: Option<u16>) -> Option<u64> {
    let hz = ratio.and_then(|(den, num, xtal)| {
        (u64::from(num) * u64::from(xtal)).checked_div(u64::from(den))
    });
    hz.filter(|&v| v != 0)
        .or_else(|| mhz.filter(|&v| v != 0).map(|v| u64::from(v) * 1_000_000))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_crystal_falls_back_to_nominal_or_measurement() {
        assert_eq!(
            from_cpuid(Some((1, 100, 24_000_000)), Some(800)),
            Some(2_400_000_000)
        );
        assert_eq!(
            from_cpuid(Some((0, 100, 24_000_000)), Some(800)),
            Some(800_000_000)
        );
        assert_eq!(from_cpuid(Some((1, 100, 0)), None), None);
        assert_eq!(from_cpuid(None, Some(0)), None);
    }
}
