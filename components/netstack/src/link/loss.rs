//! Deterministic packet loss for the diagnostic link.
use super::ack::{ACK, FIN, Flow, RST, SYN, Segment};
use agent_base::sync::ThreadLock;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use iface_net::{NetworkDevice, NetworkError};
use iface_platform::Locked;

#[derive(Default)]
struct Direction {
    ack: Option<u32>,
    pending: Vec<(u32, u32)>,
    fin: Option<u32>,
}

// Comparisons only span the live TCP window (less than half the sequence space).
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

impl Direction {
    fn acknowledge(&mut self, ack: u32) {
        if self.ack.is_some_and(|old| !before(old, ack)) {
            return;
        }
        self.ack = Some(ack);
        self.pending.retain_mut(|(start, end)| {
            if before(*start, ack) {
                *start = ack;
            }
            before(ack, *end)
        });
    }

    fn new_data(&mut self, mut start: u32, mut end: u32) -> bool {
        let mut fresh = true;
        if let Some(ack) = self.ack {
            if !before(ack, end) {
                return false;
            }
            if before(start, ack) {
                start = ack;
                fresh = false;
            }
        }
        // Merge adjacent runs, but exempt any retransmitted bytes even if the
        // sender split or extended the segment. A new out-of-order gap counts.
        self.pending.retain(|&(lo, hi)| {
            if before(hi, start) || before(end, lo) {
                return true;
            }
            fresh &= hi == start || lo == end;
            if before(lo, start) {
                start = lo;
            }
            if before(end, hi) {
                end = hi;
            }
            false
        });
        self.pending.push((start, end));
        fresh
    }

    fn closed(&self) -> bool {
        self.fin
            .zip(self.ack)
            .is_some_and(|(fin, ack)| !before(ack, fin))
    }
}

struct Pattern {
    period: usize,
    remaining: [usize; 2],
    streams: BTreeMap<Flow, [Direction; 2]>,
}

impl Pattern {
    fn drop_frame(&mut self, frame: &[u8], outgoing: bool) -> bool {
        let Some(seg) = Segment::parse(frame, outgoing) else {
            return false;
        };
        let direction = usize::from(outgoing);
        if seg.flags & RST != 0 {
            self.streams.remove(&seg.flow);
            return false;
        }
        if seg.flags & (SYN | ACK) == SYN {
            self.streams.remove(&seg.flow);
        }
        // ACK-only traffic need not allocate state before we see data or FIN.
        let stream = if seg.len != 0 || seg.flags & FIN != 0 {
            self.streams.entry(seg.flow).or_default()
        } else if let Some(stream) = self.streams.get_mut(&seg.flow) {
            stream
        } else {
            return false;
        };
        if seg.flags & ACK != 0 {
            stream[1 - direction].acknowledge(seg.ack);
        }
        let start = seg.seq.wrapping_add(u32::from(seg.flags & SYN != 0));
        let end = start.wrapping_add(seg.len);
        if seg.flags & FIN != 0 {
            stream[direction].fin = Some(end.wrapping_add(1));
        }
        let fresh = seg.len != 0 && stream[direction].new_data(start, end);
        if stream.iter().all(Direction::closed) {
            self.streams.remove(&seg.flow);
        }
        if !fresh {
            return false;
        }
        self.remaining[direction] -= 1;
        if self.remaining[direction] != 0 {
            return false;
        }
        self.remaining[direction] = self.period;
        agent_base::timing::mark(agent_base::timing::tracepoint::net::DROPPED, 1, direction as u64);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::ack::tests::frame;

    #[test]
    fn drop_period_counts_new_segments_across_gaps_wrap_and_acknowledgements() {
        let mut pattern = Pattern {
            period: 2,
            remaining: [2; 2],
            streams: BTreeMap::new(),
        };
        for out in [false, true] {
            let mut data = |seq, size| pattern.drop_frame(&frame(out, seq, 0, 0, size, 8192), out);
            assert!(!data(u32::MAX - 7, 4));
            assert!(data(0, 4));
            assert!(!data(1, 2));
            assert!(!data(u32::MAX - 3, 4));
            assert!(data(4, 4));
            assert!(!pattern.drop_frame(&frame(!out, 0, 8, ACK, 0, 8192), !out));
            assert!(!pattern.drop_frame(&frame(out, 0, 0, 0, 4, 8192), out));
        }
    }
}

struct LossyDevice {
    device: Arc<dyn NetworkDevice>,
    pattern: ThreadLock<Pattern>,
}

pub(crate) fn configured(
    device: Arc<dyn NetworkDevice>,
    option: Option<&str>,
) -> Arc<dyn NetworkDevice> {
    let Some(option) = option else { return device };
    let period = option
        .parse::<usize>()
        .ok()
        .filter(|&n| n >= 2)
        .expect("netstack.drop_every must be an integer of at least two");
    Arc::new(LossyDevice {
        device,
        pattern: ThreadLock::new(Pattern {
            period,
            remaining: [period; 2],
            streams: BTreeMap::new(),
        }),
    })
}

impl NetworkDevice for LossyDevice {
    fn generation(&self) -> u64 {
        self.device.generation()
    }
    fn mac_address(&self) -> [u8; 6] {
        self.device.mac_address()
    }
    fn mtu(&self) -> usize {
        self.device.mtu()
    }
    fn tx_queue_capacity(&self) -> Option<usize> {
        self.device.tx_queue_capacity()
    }
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkError> {
        if self.pattern.with(|p| p.drop_frame(frame, true)) {
            return Ok(());
        }
        self.device.transmit(frame)
    }
    fn receive(&self, dst: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        loop {
            let Some(n) = self.device.receive(dst)? else {
                return Ok(None);
            };
            let frame = dst.get(..n).ok_or(NetworkError::Oversize)?;
            if !self.pattern.with(|p| p.drop_frame(frame, false)) {
                return Ok(Some(n));
            }
        }
    }
}
