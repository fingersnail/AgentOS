use super::*;

const SECOND: u64 = 1_000_000_000;
impl Linux {
    pub(super) fn realtime_epoch(&self) -> Sys<(u64, u64)> {
        self.wall_epoch.with(|epoch| {
            if let Some(anchor) = *epoch {
                return Ok(anchor);
            }
            let now = self.clock.now_ns();
            let seconds = self
                .utc
                .as_ref()
                .and_then(|utc| utc.unix_seconds().ok())
                .ok_or(22)?;
            Ok(*epoch.insert((seconds.saturating_mul(SECOND), now)))
        })
    }
    pub fn clock_ns(&self, clock: u64) -> Sys<u64> {
        match clock {
            0 => {
                let (wall, start) = self.realtime_epoch()?;
                Ok(wall.saturating_add(self.clock.now_ns().saturating_sub(start)))
            }
            1 | 4 | 6 | 7 => Ok(self.clock.now_ns()),
            _ => Err(22),
        }
    }
}
impl Process {
    pub fn duration(&self, addr: u64, unit: u64) -> Sys<u64> {
        let secs = self.word(addr)?;
        let fraction = self.word(addr.checked_add(8).ok_or(14)?)?;
        if secs > i64::MAX as u64 || fraction >= SECOND / unit {
            return Err(22);
        }
        Ok(secs.saturating_mul(SECOND).saturating_add(fraction * unit))
    }
    pub(super) fn write_duration(&self, addr: u64, ns: u64, unit: u64) -> Sys<()> {
        let mut data = [0; 16];
        data[..8].copy_from_slice(&(ns / SECOND).to_le_bytes());
        data[8..].copy_from_slice(&((ns % SECOND) / unit).to_le_bytes());
        self.store(addr, &data)
    }
    pub fn sleep_remaining(&self, svc: &Linux, n: u64, args: [u64; 6]) -> Sys<()> {
        let (ptr, unit) = match n {
            35 => (args[1], 1),
            230 if args[1] == 0 => (args[3], 1),
            23 => (args[4], 1000),
            270 => (args[4], 1),
            271 => (args[2], 1),
            _ => return Ok(()),
        };
        if let Some(end) = self.deadline
            && ptr != 0
        {
            self.write_duration(ptr, end.saturating_sub(svc.clock.now_ns()), unit)?;
        }
        Ok(())
    }
    fn timeout(&mut self, svc: &Linux, duration: Option<u64>) -> bool {
        let now = svc.clock.now_ns();
        if self.deadline.is_none() {
            self.deadline = duration.map(|ns| now.saturating_add(ns));
        }
        self.deadline.is_some_and(|end| now >= end)
    }
    fn poll_events(&self, addr: u64, count: u64) -> Sys<(Vec<u8>, i64)> {
        if count > 1024 {
            return Err(22);
        }
        let mut fds = vec![0; count as usize * 8];
        self.fetch(addr, &mut fds)?;
        let mut ready = 0;
        for p in fds.chunks_exact_mut(8) {
            let fd = i32::from_le_bytes(p[..4].try_into().unwrap());
            let events = i16::from_le_bytes(p[4..6].try_into().unwrap());
            let mut translated = events;
            if events & 64 != 0 {
                translated |= pipe::IN;
            }
            if events & 256 != 0 {
                translated |= pipe::OUT;
            }
            let result = if fd < 0 {
                0
            } else {
                self.files
                    .with(|files| files.poll(fd, translated, &self.wake))
            };
            let mut revents = result & (events | pipe::ERR | pipe::HUP | 32);
            if result & pipe::IN != 0 {
                revents |= events & 64;
            }
            if result & pipe::OUT != 0 {
                revents |= events & 256;
            }
            if revents != 0 {
                ready += 1;
            }
            p[6..8].copy_from_slice(&revents.to_le_bytes());
        }
        Ok((fds, ready))
    }
    fn select_events(&self, count: u64, ptrs: [u64; 3]) -> Sys<([Vec<u8>; 3], i64)> {
        if count > 1024 {
            return Err(22);
        }
        let bytes = count.div_ceil(64) as usize * 8;
        let mut sets = ptrs.map(|p| vec![0; if p == 0 { 0 } else { bytes }]);
        for (&p, set) in ptrs.iter().zip(&mut sets) {
            if p != 0 {
                self.fetch(p, set)?;
            }
        }
        let mut ready = 0;
        for fd in 0..count as usize {
            let bit = 1u8 << (fd % 8);
            let wanted = sets
                .each_ref()
                .map(|s| s.get(fd / 8).is_some_and(|b| b & bit != 0));
            if !wanted.contains(&true) {
                continue;
            }
            let flags =
                (if wanted[0] { pipe::IN } else { 0 }) | (if wanted[1] { pipe::OUT } else { 0 });
            let got = self
                .files
                .with(|files| files.poll(fd as i32, flags, &self.wake));
            if got & 32 != 0 {
                return Err(9);
            }
            let active = [
                got & (pipe::IN | pipe::HUP | pipe::ERR) != 0,
                got & (pipe::OUT | pipe::ERR) != 0,
                false,
            ];
            for i in 0..3 {
                if wanted[i] {
                    if active[i] {
                        ready += 1;
                    } else {
                        sets[i][fd / 8] &= !bit;
                    }
                }
            }
        }
        Ok((sets, ready))
    }
    pub fn poll_call(&mut self, svc: &Linux, n: u64, [a, b, c, d, e, f]: [u64; 6]) -> Sys<Action> {
        match n {
            35 | 230 => {
                let (clock, flags, ptr) = if n == 35 { (1, 0, a) } else { (a, b, c) };
                if !matches!(clock, 0 | 1 | 7) || flags > 1 {
                    return Err(22);
                }
                let time = self.duration(ptr, 1)?;
                if flags == 1 && self.deadline.is_none() {
                    let now = svc.clock.now_ns();
                    self.deadline = Some(if clock == 0 {
                        let utc = svc.clock_ns(0)?;
                        now.saturating_add(time.saturating_sub(utc))
                    } else {
                        time
                    });
                }
                Ok(if self.timeout(svc, Some(time)) {
                    Action::Value(0)
                } else {
                    Action::Park
                })
            }
            7 | 271 => {
                if n == 271 && d != 0 {
                    if e != 8 {
                        return Err(22);
                    }
                    self.temporary_mask(d)?;
                }
                let time = if n == 7 {
                    let ms = c as i32;
                    (ms >= 0).then(|| ms as u64 * 1_000_000)
                } else if c != 0 {
                    Some(self.duration(c, 1)?)
                } else {
                    None
                };
                let (fds, ready) = self.poll_events(a, b)?;
                if !self.timeout(svc, time) && ready == 0 {
                    return Ok(Action::Park);
                }
                self.store(a, &fds)?;
                self.sleep_remaining(svc, n, [a, b, c, d, e, f])?;
                Ok(Action::Value(ready))
            }
            _ => {
                if n == 270 && f != 0 {
                    let mask = self.word(f)?;
                    if mask != 0 && self.word(f.checked_add(8).ok_or(14)?)? != 8 {
                        return Err(22);
                    }
                    self.temporary_mask(mask)?;
                }
                let unit = if n == 23 { 1000 } else { 1 };
                let time = if e == 0 {
                    None
                } else {
                    Some(self.duration(e, unit)?)
                };
                let ptrs = [b, c, d];
                let (sets, ready) = self.select_events(a, ptrs)?;
                if !self.timeout(svc, time) && ready == 0 {
                    return Ok(Action::Park);
                }
                for (p, set) in ptrs.into_iter().zip(sets) {
                    if p != 0 {
                        self.store(p, &set)?;
                    }
                }
                self.sleep_remaining(svc, n, [a, b, c, d, e, f])?;
                Ok(Action::Value(ready))
            }
        }
    }
}
