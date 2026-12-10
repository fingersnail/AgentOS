//! Coalesce only an ACK already constructed by TCP for new, contiguous data.
//! The NIC keeps at most one deferred frame. Other flows always make progress.
use alloc::{collections::BTreeMap, vec::Vec};
use smoltcp::wire::{
    EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Address, Ipv4Packet, TcpPacket,
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Flow {
    pub(super) local: (Ipv4Address, u16),
    pub(super) peer: (Ipv4Address, u16),
}

#[derive(Clone, Copy)]
pub(super) struct Segment {
    pub(super) flow: Flow,
    pub(super) seq: u32,
    pub(super) ack: u32,
    window: u16,
    pub(super) flags: u8,
    pub(super) len: u32,
    header_len: u8,
}

pub(super) const FIN: u8 = 1;
pub(super) const SYN: u8 = 2;
pub(super) const RST: u8 = 4;
pub(super) const ACK: u8 = 16;

impl Segment {
    pub(super) fn parse(frame: &[u8], outgoing: bool) -> Option<Self> {
        let eth = EthernetFrame::new_checked(frame).ok()?;
        if eth.ethertype() != EthernetProtocol::Ipv4 {
            return None;
        }
        let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
        if ip.next_header() != IpProtocol::Tcp || ip.more_frags() || ip.frag_offset() != 0 {
            return None;
        }
        let bytes = ip.payload();
        let tcp = TcpPacket::new_checked(bytes).ok()?;
        let src = (ip.src_addr(), tcp.src_port());
        let dst = (ip.dst_addr(), tcp.dst_port());
        let (local, peer) = if outgoing { (src, dst) } else { (dst, src) };
        Some(Self {
            flow: Flow { local, peer },
            seq: tcp.seq_number().0 as u32,
            ack: tcp.ack_number().0 as u32,
            window: tcp.window_len(),
            flags: bytes[13],
            len: tcp.payload().len() as u32,
            header_len: tcp.header_len(),
        })
    }
}

struct Held {
    flow: Flow,
    ack: u32,
    frame: Vec<u8>,
    due: u64,
}

#[derive(Default)]
pub(super) struct AckDelay {
    last: Option<Segment>,
    candidate: Option<(Flow, u32)>,
    // For a measured two-segment RX batch, the next ACK may cover both.
    #[cfg(feature = "diagnostics")]
    batch: Option<(Flow, u32, usize)>,
    held: Option<Held>,
    // Only a second data segment on the same connection calls for an ACK.
    // Keep the distinct flows in this bounded ingress pass, including when
    // segments from other connections arrive between the two.
    seen: [Option<Flow>; super::RX_BUDGET],
    received: usize,
    pub(super) pair_ready: bool,
    now: u64,
    // Populated only during a diagnostic capture, when TCP output is measured.
    sent_end: BTreeMap<Flow, u32>,
}

impl AckDelay {
    pub(super) fn begin(&mut self, now: u64) {
        self.now = now;
        self.candidate = None;
        #[cfg(feature = "diagnostics")]
        {
            self.batch = None;
        }
        self.received = 0;
        self.pair_ready = false;
        if agent_base::timing::AVAILABLE
            && !self.sent_end.is_empty()
            && !agent_base::timing::active()
        {
            self.sent_end.clear();
        }
    }

    pub(super) fn input(&mut self, frame: &[u8]) -> Option<Flow> {
        let rx = Segment::parse(frame, false)?;
        self.observe(rx);
        Some(rx.flow)
    }

    fn observe(&mut self, rx: Segment) {
        if rx.len == 0 {
            if rx.flags & (SYN | FIN | RST) != 0 {
                self.candidate = None;
            }
            return;
        }
        self.pair_ready = self.held.as_ref().is_some_and(|h| h.flow == rx.flow)
            || self.seen[..self.received].contains(&Some(rx.flow));
        self.seen[self.received] = Some(rx.flow);
        self.received += 1;
        agent_base::timing::mark(agent_base::timing::tracepoint::net::DATA_SEGMENTS, 1, rx.len.into());
        #[cfg(feature = "diagnostics")]
        if agent_base::timing::active() && rx.flags & (FIN | SYN | RST) == 0 {
            let end = rx.seq.wrapping_add(rx.len);
            self.batch = match self.batch {
                Some((flow, next, count)) if flow == rx.flow && next == rx.seq => {
                    Some((flow, end, count + 1))
                }
                _ if self
                    .last
                    .is_some_and(|last| last.flow == rx.flow && last.ack == rx.seq) =>
                {
                    Some((rx.flow, end, 1))
                }
                _ => None,
            };
        }
        self.candidate = self
            .last
            .filter(|last| {
                self.received == 1
                    && self.held.is_none()
                    && rx.flags == ACK
                    && last.flow == rx.flow
                    && last.ack == rx.seq
            })
            .map(|_| (rx.flow, rx.seq.wrapping_add(rx.len)));
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.held.as_ref().map(|h| h.due)
    }

    pub(super) fn expired(&mut self) -> Option<Vec<u8>> {
        self.deadline().filter(|&due| due <= self.now)?;
        let frame = self.held.take()?.frame;
        self.last = Segment::parse(&frame, true);
        Some(frame)
    }

    // ACKs emitted by ingress itself acknowledge gaps, duplicate data or a
    // control packet. Only ordinary egress may defer a standalone ACK.
    pub(super) fn defer(&mut self, frame: &mut Vec<u8>, egress: bool) -> bool {
        let Some(tx) = Segment::parse(frame, true) else {
            return false;
        };
        #[cfg(feature = "diagnostics")]
        if let Some((flow, end, count)) = self.batch {
            if tx.flow == flow && tx.flags & ACK != 0 && tx.ack == end {
                if count > 1 {
                    agent_base::timing::mark(agent_base::timing::tracepoint::net::DELAYED_ACKS, 1, count as u64);
                }
                self.batch = None;
            }
        }
        let supersedes = self.held.as_ref().is_some_and(|held| {
            held.flow == tx.flow
                && (tx.flags & (SYN | RST) != 0
                    || (tx.flags & ACK != 0 && tx.ack.wrapping_sub(held.ack) as i32 >= 0))
        });
        if supersedes {
            self.held = None;
        }
        let eligible = !supersedes
            && egress
            && self.held.is_none()
            && self.candidate == Some((tx.flow, tx.ack))
            && tx.flags == ACK
            && tx.len == 0
            && tx.header_len == 20
            && tx.window > 0
            && self
                .last
                .is_some_and(|last| last.flow == tx.flow && tx.window <= last.window);
        if eligible {
            agent_base::timing::mark(agent_base::timing::tracepoint::net::DELAYED_ACKS, 1, 0);
            self.candidate = None;
            self.held = Some(Held {
                flow: tx.flow,
                ack: tx.ack,
                frame: core::mem::take(frame),
                due: self.now.saturating_add(4_000_000),
            });
        } else if tx.flags & ACK != 0 {
            self.last = Some(tx);
        } else if tx.flags & (SYN | RST) != 0 {
            self.last = None;
        }
        eligible
    }

    pub(super) fn sent(&mut self, frame: &[u8]) {
        if !agent_base::timing::active() {
            return;
        }
        let Some(tx) = Segment::parse(frame, true) else {
            return;
        };
        if tx.flags & ACK != 0 {
            agent_base::timing::mark(agent_base::timing::tracepoint::net::ACKS, 1, tx.len.into());
        }
        if tx.flags & SYN != 0 {
            self.sent_end.remove(&tx.flow);
            #[cfg(feature = "diagnostics")]
            agent_base::timing::mark(agent_base::timing::tracepoint::net::DROPPED, 0, 0);
        }
        if tx.len != 0 {
            let end = tx.seq.wrapping_add(tx.len);
            let previous = self.sent_end.entry(tx.flow).or_insert(tx.seq);
            let retry = (tx.seq.wrapping_sub(*previous) as i32) < 0;
            if (end.wrapping_sub(*previous) as i32) > 0 {
                *previous = end;
            }
            agent_base::timing::mark(agent_base::timing::tracepoint::net::RETRANSMISSIONS, u64::from(retry), 0);
        }
        if tx.flags & (FIN | RST) != 0 {
            self.sent_end.remove(&tx.flow);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use alloc::vec;

    // Ordinary IPv4/TCP headers as seen at the NIC. Only the ACK policy reads
    // these frames, so the test need not provide a link-layer checksum engine.
    pub(in crate::link) fn frame(
        out: bool,
        seq: u32,
        ack: u32,
        flags: u8,
        len: usize,
        window: u16,
    ) -> Vec<u8> {
        let mut b = vec![0; 54 + len];
        b[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        b[14] = 0x45;
        b[16..18].copy_from_slice(&((40 + len) as u16).to_be_bytes());
        b[22] = 64;
        b[23] = 6;
        let (src, dst) = if out { (1u16, 2u16) } else { (2, 1) };
        b[26..30].copy_from_slice(&[10, 0, 0, src as u8]);
        b[30..34].copy_from_slice(&[10, 0, 0, dst as u8]);
        b[34..36].copy_from_slice(&src.to_be_bytes());
        b[36..38].copy_from_slice(&dst.to_be_bytes());
        b[38..42].copy_from_slice(&seq.to_be_bytes());
        b[42..46].copy_from_slice(&ack.to_be_bytes());
        b[46] = 5 << 4;
        b[47] = flags;
        b[48..50].copy_from_slice(&window.to_be_bytes());
        b
    }

    fn primed() -> AckDelay {
        let mut delay = AckDelay::default();
        delay.begin(1);
        assert!(!delay.defer(&mut frame(true, 1, 100, ACK, 0, 8192), true));
        delay.input(&frame(false, 100, 1, ACK, 1460, 8192));
        delay
    }

    #[test]
    fn unrelated_flows_share_the_ingress_budget_until_a_flow_repeats() {
        let mut delay = AckDelay::default();
        let mut packet = frame(false, 1, 1, ACK, 100, 8192);
        for port in 1..super::super::RX_BUDGET as u16 {
            packet[36..38].copy_from_slice(&port.to_be_bytes());
            delay.input(&packet);
            assert!(!delay.pair_ready);
        }
        packet[36..38].copy_from_slice(&1u16.to_be_bytes());
        delay.input(&packet);
        assert!(delay.pair_ready);
        delay.begin(10);
        delay.input(&packet);
        assert!(!delay.pair_ready);
    }

    #[test]
    fn one_in_order_segment_defers_until_timer_or_cumulative_ack() {
        let ack = frame(true, 1, 1560, ACK, 0, 6732);
        let mut timer = primed();
        assert!(timer.defer(&mut ack.clone(), true));
        timer.begin(4_000_000);
        assert!(timer.expired().is_none());
        timer.begin(4_000_001);
        assert_eq!(timer.expired(), Some(ack.clone()));
        assert!(timer.expired().is_none());

        for payload in [0, 27] {
            let mut delay = primed();
            assert!(delay.defer(&mut ack.clone(), true));
            delay.begin(10);
            delay.input(&frame(false, 1560, 1, ACK, 1460, 8192));
            assert!(delay.pair_ready);
            assert!(!delay.defer(&mut frame(true, 1, 3020, ACK, payload, 5272), true));
            assert_eq!(delay.deadline(), None);
        }
    }

    #[test]
    fn push_gaps_window_updates_and_ingress_replies_bypass_delay() {
        for (seq, flags, window, egress) in [
            (100, ACK | 8, 6732, true),
            (105, ACK, 6732, true),
            (100, ACK, 16384, true),
            (100, ACK, 0, true),
            (100, ACK, 6732, false),
        ] {
            let mut delay = primed();
            delay.begin(2);
            delay.input(&frame(false, seq, 1, flags, 1460, 8192));
            assert!(!delay.defer(&mut frame(true, 1, seq + 1460, ACK, 0, window), egress));
            assert_eq!(delay.deadline(), None);
        }
    }
}
