//! The QEMU PC RTC is set to host UTC. Sample it once on the boot CPU.
use iface_platform::PlatformError;
use time::{Date, Month, Time};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Sample {
    mode: u8,
    fields: [u8; 7], // seconds, minutes, hours, day, month, year, century
}

impl Sample {
    fn seconds(self) -> Option<u64> {
        let [s, m, h, d, month, y, century] = self.fields;
        let number = |v: u8| {
            if self.mode & 4 != 0 {
                Some(v)
            } else {
                (v >> 4 <= 9 && v & 15 <= 9).then(|| (v >> 4) * 10 + (v & 15))
            }
        };
        let hour = if self.mode & 2 != 0 {
            number(h)?
        } else {
            let n = number(h & 0x7f)?;
            if !(1..=12).contains(&n) {
                return None;
            }
            n % 12 + if h & 0x80 != 0 { 12 } else { 0 }
        };
        let year = 100 * i32::from(number(century)?) + i32::from(number(y)?);
        if !(2020..=2099).contains(&year) {
            return None;
        }
        let date =
            Date::from_calendar_date(year, Month::try_from(number(month)?).ok()?, number(d)?)
                .ok()?;
        let time = Time::from_hms(hour, number(m)?, number(s)?).ok()?;
        date.with_time(time)
            .assume_utc()
            .unix_timestamp()
            .try_into()
            .ok()
    }
}

fn advance(start: Option<(u64, u64)>, now: u64) -> Result<u64, PlatformError> {
    let (seconds, tick) = start.ok_or(PlatformError::Unavailable)?;
    now.checked_sub(tick)
        .and_then(|elapsed| seconds.checked_add(elapsed / 1_000_000_000))
        .ok_or(PlatformError::Unavailable)
}

#[cfg(target_os = "none")]
mod pc {
    use super::*;
    use crate::{
        apic::LocalCpu,
        machine::{in8, out8},
    };
    use iface_platform::{Clock, UtcClock};

    fn register(index: u8) -> u8 {
        // Only the boot CPU accesses CMOS, before component installation.
        unsafe {
            out8(0x70, index);
            in8(0x71)
        }
    }
    fn sample() -> Option<Sample> {
        if register(0x0a) & 0x80 != 0 || register(0x0d) & 0x80 == 0 {
            return None;
        }
        let mode = register(0x0b);
        if mode & 0x80 != 0 {
            return None;
        }
        let fields = [0, 2, 4, 7, 8, 9, 0x32].map(register);
        (register(0x0a) & 0x80 == 0).then_some(Sample { mode, fields })
    }

    pub struct RtcUtc(Option<(u64, u64)>);
    impl RtcUtc {
        pub fn capture() -> Self {
            let start = LocalCpu.now_ns();
            let mut last = None;
            while LocalCpu.now_ns().saturating_sub(start) < 50_000_000 {
                let next = sample();
                if next.is_some() && next == last {
                    return Self(
                        next.and_then(Sample::seconds)
                            .map(|s| (s, LocalCpu.now_ns())),
                    );
                }
                last = next;
            }
            Self(None)
        }
    }
    impl UtcClock for RtcUtc {
        fn unix_seconds(&self) -> Result<u64, PlatformError> {
            advance(self.0, LocalCpu.now_ns())
        }
    }
}
#[cfg(target_os = "none")]
pub use pc::RtcUtc;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calendar_modes_and_invalid_inputs() {
        let mut s = Sample {
            mode: 2,
            fields: [0, 0, 0, 0x29, 2, 0x24, 0x20],
        };
        assert_eq!(s.seconds(), Some(1_709_164_800));
        s.mode = 0;
        s.fields[2] = 0x12;
        assert_eq!(s.seconds(), Some(1_709_164_800));
        s.fields[2] = 0x92;
        assert_eq!(s.seconds(), Some(1_709_208_000));
        s.fields[5] = 0x23;
        assert_eq!(s.seconds(), None);
        s.mode = 6;
        s.fields = [59, 0, 12, 29, 2, 24, 20];
        assert_eq!(s.seconds(), Some(1_709_208_059));
        s.fields[6] = 0;
        assert_eq!(s.seconds(), None);
        s.mode = 2;
        s.fields[6] = 0x20;
        s.fields[0] = 0x3b;
        assert_eq!(s.seconds(), None);
    }
    #[test]
    fn utc_uses_elapsed_whole_seconds() {
        assert_eq!(advance(Some((100, 20)), 2_250_000_020), Ok(102));
        assert_eq!(advance(None, 0), Err(PlatformError::Unavailable));
        assert_eq!(
            advance(Some((100, 20)), 19),
            Err(PlatformError::Unavailable)
        );
    }
}
