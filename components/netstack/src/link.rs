//! IPv4/TCP over the same safe Ethernet driver contract in QEMU and on the
//! host. A network activity owns the interface and socket set. Device IRQs
//! and application I/O wake the activity; poll returns its next timer deadline.
mod ack;
mod table;
pub(crate) use table::{Handle, TcpSockets};
#[cfg(feature = "diagnostics")]
pub(crate) mod loss;
use alloc::{collections::VecDeque, sync::Arc, vec, vec::Vec};
use iface_net::{NetworkDevice, NetworkError};
use iface_platform::{Clock, Entropy, PlatformError};
use smoltcp::{
    iface::{Config, Interface, PollResult, SocketSet},
    phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken},
    time::Instant,
    wire::{EthernetAddress, IpCidr, Ipv4Address, Ipv4Cidr},
};

const ETHERNET_HEADER: usize = 14;
const RX_BUDGET: usize = 32;
const FIFO_DRAIN: usize = 128;
const TX_RETRY_NS: u64 = 1_000_000;

// TCP sequence offsets join receive/ACK samples to TLS without saving payloads.
fn trace_segment(frame: &[u8], outgoing: bool) {
    use smoltcp::wire::{EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet, TcpPacket};
    let ns = agent_base::timing::now();
    if ns == 0 {
        return;
    }
    let Ok(eth) = EthernetFrame::new_checked(frame) else {
        return;
    };
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return;
    }
    let Ok(ip) = Ipv4Packet::new_checked(eth.payload()) else {
        return;
    };
    if ip.next_header() != IpProtocol::Tcp {
        return;
    }
    let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
        return;
    };
    let (name, port, seq, count) = if outgoing && tcp.ack() {
        (
            "tcp.ack",
            tcp.src_port(),
            tcp.ack_number(),
            tcp.payload().len(),
        )
    } else if !outgoing && tcp.syn() {
        ("tcp.synack", tcp.dst_port(), tcp.seq_number(), 0)
    } else if !outgoing && !tcp.payload().is_empty() {
        (
            "tcp.segment",
            tcp.dst_port(),
            tcp.seq_number(),
            tcp.payload().len(),
        )
    } else {
        return;
    };
    let key = (u64::from(port) << 32) | u64::from(seq.0 as u32);
    agent_base::timing::at(ns, name, key, count as u64);
}

#[derive(Debug, Eq, PartialEq)]
pub enum InitError {
    InvalidConfiguration,
    Entropy(PlatformError),
}

#[derive(Clone, Copy)]
pub(super) enum SocketPass {
    Ingress,
    Egress,
}

struct Transmitter {
    device: Arc<dyn NetworkDevice>,
    frame: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    limit: usize,
    queue_capacity: Option<usize>,
    remaining: usize,
    error: Option<NetworkError>,
    acks: ack::AckDelay,
}

impl Transmitter {
    fn ready(&self) -> bool {
        self.pending.len() < self.limit && self.error.is_none()
    }

    fn flush(&mut self, live: usize) {
        // With more sockets than TX slots, a single egress pass can refill the
        // entire device while its peer is already answering. Keep admitting
        // the full pass in order, but return to RX between hardware batches.
        let saturated = self.queue_capacity.is_some_and(|depth| live > depth);
        self.remaining = if saturated { RX_BUDGET } else { usize::MAX };
        for _ in 0..FIFO_DRAIN.min(self.remaining) {
            let Some(frame) = self.pending.front() else {
                break;
            };
            match self.device.transmit_deferred(frame) {
                Ok(()) => {
                    self.acks.sent(frame);
                    trace_segment(frame, true);
                    let mut sent = self.pending.pop_front().unwrap();
                    if sent.capacity() > self.frame.capacity() {
                        sent.clear();
                        self.frame = sent;
                    }
                    self.remaining -= 1;
                }
                Err(NetworkError::Busy) => break,
                Err(error) => {
                    self.error = Some(error);
                    break;
                }
            }
        }
    }

    fn submit(&mut self) {
        if self.remaining == 0 || !self.pending.is_empty() {
            self.pending.push_back(core::mem::take(&mut self.frame));
            return;
        }
        match self.device.transmit_deferred(&self.frame) {
            Ok(()) => {
                self.acks.sent(&self.frame);
                trace_segment(&self.frame, true);
                self.frame.clear();
                self.remaining -= 1;
            }
            Err(NetworkError::Busy) => self.pending.push_back(core::mem::take(&mut self.frame)),
            Err(error) => {
                self.error = Some(error);
                self.frame.clear();
            }
        }
    }
}

struct Ethernet {
    tx: Transmitter,
    rx: Vec<u8>,
    rx_len: Option<usize>,
    tx_requested: bool,
}

fn arp_sender(frame: &[u8]) -> Option<Ipv4Address> {
    use smoltcp::wire::{ArpPacket, ArpRepr, EthernetFrame, EthernetProtocol};
    let link = EthernetFrame::new_checked(frame).ok()?;
    if link.ethertype() != EthernetProtocol::Arp {
        return None;
    }
    let packet = ArpPacket::new_checked(link.payload()).ok()?;
    match ArpRepr::parse(&packet).ok()? {
        ArpRepr::EthernetIpv4 {
            source_protocol_addr,
            ..
        } => Some(source_protocol_addr),
        _ => None,
    }
}

impl Ethernet {
    // Read once from the NIC. smoltcp validates this same buffered frame after
    // the four-tuple lookup and retains responsibility for ARP and TCP resets.
    fn prepare(&mut self) -> Option<(Option<ack::Flow>, Option<Ipv4Address>)> {
        if !self.tx.ready() {
            return None;
        }
        match self.tx.device.receive_deferred(&mut self.rx) {
            Ok(Some(n)) if n <= self.rx.len() => {
                let frame = &self.rx[..n];
                let flow = self.tx.acks.input(frame);
                trace_segment(frame, false);
                self.rx_len = Some(n);
                let arp = if flow.is_none() {
                    arp_sender(frame)
                } else {
                    None
                };
                Some((flow, arp))
            }
            Ok(Some(_)) => {
                self.tx.error = Some(NetworkError::Oversize);
                None
            }
            Ok(None) | Err(NetworkError::Busy) => None,
            Err(error) => {
                self.tx.error = Some(error);
                None
            }
        }
    }
}

struct Receive<'a>(&'a [u8]);
impl RxToken for Receive<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

struct Transmit<'buf> {
    tx: &'buf mut Transmitter,
    egress: bool,
}
impl TxToken for Transmit<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        self.tx.frame.resize(len, 0);
        let result = f(&mut self.tx.frame);
        if !self.tx.acks.defer(&mut self.tx.frame, self.egress) {
            self.tx.submit();
        }
        result
    }
}

impl Device for Ethernet {
    type RxToken<'a>
        = Receive<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Transmit<'a>
    where
        Self: 'a;

    fn receive(&mut self, _: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let n = self.rx_len.take()?;
        Some((
            Receive(&self.rx[..n]),
            Transmit {
                tx: &mut self.tx,
                egress: false,
            },
        ))
    }

    fn transmit(&mut self, _: Instant) -> Option<Self::TxToken<'_>> {
        self.tx_requested = self.tx.ready();
        self.tx.ready().then_some(Transmit {
            tx: &mut self.tx,
            egress: true,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        // iface-net reports the IP MTU; smoltcp includes Ethernet's header.
        caps.max_transmission_unit = self.rx.len();
        caps
    }
}

pub struct Ipv4Network {
    interface: Interface,
    gateway: Option<Ipv4Address>,
    link: Ethernet,
    clock: Arc<dyn Clock>,
}

impl Ipv4Network {
    pub fn new(
        device: Arc<dyn NetworkDevice>,
        clock: Arc<dyn Clock>,
        entropy: &dyn Entropy,
        address: Ipv4Cidr,
        gateway: Option<Ipv4Address>,
    ) -> Result<Self, InitError> {
        let mac = EthernetAddress(device.mac_address());
        let address = IpCidr::Ipv4(address);
        let mtu = device.mtu();
        if !mac.is_unicast() || !address.address().is_unicast() || !(68..=65535).contains(&mtu) {
            return Err(InitError::InvalidConfiguration);
        }
        let mut seed = [0; 8];
        entropy.fill(&mut seed).map_err(InitError::Entropy)?;
        let mut config = Config::new(mac.into());
        config.random_seed = u64::from_ne_bytes(seed);
        let max_frame = mtu + ETHERNET_HEADER;
        let mut link = Ethernet {
            tx: Transmitter {
                queue_capacity: device.tx_queue_capacity(),
                device,
                frame: Vec::with_capacity(max_frame),
                pending: VecDeque::new(),
                limit: 1,
                remaining: 0,
                error: None,
                acks: ack::AckDelay::default(),
            },
            rx: vec![0; max_frame],
            rx_len: None,
            tx_requested: false,
        };
        let mut interface = Interface::new(config, &mut link, instant(clock.now_ns()));
        // The fresh interface has at least one address slot.
        interface.update_ip_addrs(|addrs| {
            addrs.push(address).expect("initial IPv4 address slot");
        });
        if let Some(gateway) = gateway {
            interface
                .routes_mut()
                .add_default_ipv4_route(gateway)
                .map_err(|_| InitError::InvalidConfiguration)?;
        }
        Ok(Self {
            interface,
            gateway,
            link,
            clock,
        })
    }

    /// Socket creation and connect use the interface's route and TCP context.
    pub fn interface(&mut self) -> &mut Interface {
        &mut self.interface
    }

    // The interface has its connected network and the default route installed at startup.
    fn next_hop(&self, address: smoltcp::wire::IpAddress) -> Option<Ipv4Address> {
        let smoltcp::wire::IpAddress::Ipv4(peer) = address;
        if self
            .interface
            .ip_addrs()
            .iter()
            .any(|cidr| cidr.contains_addr(&address))
        {
            Some(peer)
        } else {
            self.gateway
        }
    }

    /// Process a bounded RX batch and send any ACKs due within it. Some(t) is an absolute
    /// monotonic nanosecond wakeup (t <= now means requeue); None waits for
    /// an application/driver event. A TX-ready IRQ can preempt the Busy retry.
    pub fn poll(
        &mut self,
        sockets: &mut TcpSockets,
        live: usize,
    ) -> Result<Option<u64>, NetworkError> {
        let now_ns = self.clock.now_ns();
        let now = instant(now_ns);
        self.link.tx.limit = live + RX_BUDGET;
        self.link.tx.flush(live);
        self.interface.poll_maintenance(now);
        sockets.promote_due(now);
        let mut received = 0;
        let mut empty = SocketSet::new(Vec::new());
        loop {
            self.link.tx.acks.begin(now_ns);
            if let Some(ack) = self.link.tx.acks.expired() {
                self.link.tx.frame = ack;
                self.link.tx.submit();
            }
            while received < RX_BUDGET && !self.link.tx.acks.pair_ready {
                let Some((flow, arp)) = self.link.prepare() else {
                    break;
                };
                let target = flow.and_then(|flow| sockets.target(flow));
                let set = match target {
                    Some(id) => sockets.lend(id),
                    None => &mut empty,
                };
                self.interface.poll_ingress_single(now, &mut self.link, set);
                if let Some(id) = target {
                    sockets.update(id, &mut self.interface, now, SocketPass::Ingress);
                } else if let Some(source) = arp {
                    sockets.neighbor_input(source);
                }
                received += 1;
            }
            if self.link.tx.pending.len() <= RX_BUDGET {
                // One turn per ready socket. A second MSS goes to the back of
                // the queue, leaving room for incoming frames and other flows.
                for _ in 0..sockets.ready_count() {
                    let id = sockets.pop_ready().unwrap();
                    self.link.tx_requested = false;
                    let result = self
                        .interface
                        .poll_egress(now, &mut self.link, sockets.lend(id));
                    if self.link.tx_requested {
                        let next = if result == PollResult::None {
                            sockets
                                .socket(id)
                                .remote_endpoint()
                                .and_then(|ep| self.next_hop(ep.addr))
                        } else {
                            None
                        };
                        sockets.wait_neighbor(id, next);
                    }
                    sockets.update(id, &mut self.interface, now, SocketPass::Egress);
                }
            }
            if received == RX_BUDGET || !self.link.tx.acks.pair_ready {
                break;
            }
        }
        // Make both egress and replenished RX buffers visible before any return,
        // including backpressure, errors and sleeping until the next TCP deadline.
        self.link.tx.device.flush_notifications();
        if let Some(error) = self.link.tx.error.take() {
            return Err(error);
        }
        let deadline = sockets
            .next_deadline()
            .into_iter()
            .chain(self.link.tx.acks.deadline())
            .min();
        if !self.link.tx.pending.is_empty() {
            if self.link.tx.remaining == 0 {
                return Ok(Some(now_ns));
            }
            let retry = now_ns.saturating_add(TX_RETRY_NS);
            return Ok(Some(
                deadline
                    .filter(|&at| at > now_ns)
                    .map_or(retry, |at| at.min(retry)),
            ));
        }
        if received == RX_BUDGET {
            Ok(Some(now_ns))
        } else {
            Ok(deadline)
        }
    }
}

fn instant(ns: u64) -> Instant {
    Instant::from_micros((ns / 1000) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_base::sync::ThreadLock;
    use core::sync::atomic::{AtomicBool, Ordering};
    use iface_platform::Locked;

    struct DeviceQueue {
        busy: AtomicBool,
        packets: ThreadLock<Vec<Vec<u8>>>,
    }
    impl NetworkDevice for DeviceQueue {
        fn generation(&self) -> u64 {
            0
        }
        fn mac_address(&self) -> [u8; 6] {
            [2, 0, 0, 0, 0, 1]
        }
        fn mtu(&self) -> usize {
            1500
        }
        fn receive(&self, _: &mut [u8]) -> Result<Option<usize>, NetworkError> {
            Ok(None)
        }
        fn transmit(&self, bytes: &[u8]) -> Result<(), NetworkError> {
            if self.busy.load(Ordering::Relaxed) {
                return Err(NetworkError::Busy);
            }
            self.packets.with(|v| v.push(bytes.to_vec()));
            Ok(())
        }
    }

    #[test]
    fn an_oversubscribed_device_interleaves_transmission_with_receive_polls() {
        let nic = Arc::new(DeviceQueue {
            busy: AtomicBool::new(false),
            packets: ThreadLock::new(Vec::new()),
        });
        let mut tx = Transmitter {
            device: nic.clone(),
            frame: Vec::new(),
            pending: VecDeque::new(),
            limit: 4 * RX_BUDGET,
            queue_capacity: Some(2 * RX_BUDGET),
            remaining: 0,
            error: None,
            acks: ack::AckDelay::default(),
        };
        let live = 3 * RX_BUDGET;
        tx.flush(live);
        for id in 0..live {
            tx.frame.push(id as u8);
            tx.submit();
        }
        assert_eq!(tx.pending.len(), 2 * RX_BUDGET);
        tx.flush(live);
        assert_eq!(tx.pending.len(), RX_BUDGET);
        // Once the socket count fits the device, pending frames still precede
        // new output, and new output can use the rest of the hardware ring.
        tx.flush(2 * RX_BUDGET);
        for id in live..live + RX_BUDGET + 1 {
            tx.frame.push(id as u8);
            tx.submit();
        }
        assert!(tx.pending.is_empty());
        nic.packets.with(|frames| {
            let ids: Vec<_> = frames.iter().map(|frame| frame[0] as usize).collect();
            assert_eq!(ids, (0..live + RX_BUDGET + 1).collect::<Vec<_>>());
        });
    }

    #[test]
    fn a_busy_device_retains_one_complete_egress_pass_in_fifo_order() {
        let nic = Arc::new(DeviceQueue {
            busy: AtomicBool::new(true),
            packets: ThreadLock::new(Vec::new()),
        });
        let mut tx = Transmitter {
            device: nic.clone(),
            frame: Vec::new(),
            pending: VecDeque::new(),
            limit: 192,
            queue_capacity: nic.tx_queue_capacity(),
            remaining: usize::MAX,
            error: None,
            acks: ack::AckDelay::default(),
        };
        for id in 0..192u8 {
            assert!(tx.ready());
            Transmit {
                tx: &mut tx,
                egress: true,
            }
            .consume(64, |frame| frame.fill(id));
        }
        assert!(!tx.ready());
        tx.flush(192);
        assert_eq!(tx.pending.len(), 192);
        nic.busy.store(false, Ordering::Relaxed);
        tx.flush(192);
        assert_eq!(tx.pending.len(), 64);
        tx.flush(192);
        assert!(tx.pending.is_empty());
        assert!(tx.frame.is_empty() && tx.frame.capacity() >= 64);
        nic.packets.with(|frames| {
            assert_eq!(frames.len(), 192);
            for (id, frame) in frames.iter().enumerate() {
                assert_eq!(frame, &[id as u8; 64]);
            }
        });
    }
}
