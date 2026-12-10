use crate::{
    buffers::{Channel, RX_RING, TX_RING},
    capacity::Capacity,
    link::{Handle, Ipv4Network, TcpSockets},
};
#[cfg(target_os = "none")]
use agent_base::sync::InstallSlot;
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_net::NetworkDevice;
use iface_platform::{Clock, Entropy, Locked};
use iface_tcp::{Connection, Endpoint, Interest, Listener, ReadyWake, Tcp, TcpError};
use smoltcp::{
    socket::tcp::{self, State},
    time::Duration,
    wire::{IpAddress, IpListenEndpoint, Ipv4Address, Ipv4Cidr},
};

#[cfg(test)]
mod tests;

const ADDRESS: [u8; 4] = [10, 0, 2, 15];
const NEVER: u64 = u64::MAX;
// Each batch holds one entry per socket. The poller drains a detached batch
// while producers can post the same socket for the next pass.
#[derive(Default)]
struct ChangedSockets {
    posted: Vec<bool>,
    ids: Vec<Handle>,
}
impl ChangedSockets {
    fn post(&mut self, id: Handle) {
        if id >= self.posted.len() {
            self.posted.resize(id + 1, false);
        }
        if !core::mem::replace(&mut self.posted[id], true) {
            self.ids.push(id);
        }
    }

    fn drain(&mut self, sockets: &mut TcpSockets) {
        for id in self.ids.drain(..) {
            self.posted[id] = false;
            sockets.schedule(id);
        }
    }
}

struct StateSet {
    link: Ipv4Network,
    sockets: TcpSockets,
    changes: ChangedSockets,
    capacity: Capacity,
    listeners: BTreeMap<u16, Backlog>,
    underfull: BTreeSet<u16>,
    closing: BTreeMap<Handle, (u64, u16)>,
    close_timers: BTreeSet<(u64, Handle)>,
    failed: bool,
}

struct Backlog {
    endpoint: IpListenEndpoint,
    limit: usize,
    handles: BTreeSet<Handle>,
    available: BTreeSet<Handle>,
    waiters: Vec<ReadyWake>,
}

impl StateSet {
    fn fill(&mut self, port: u16) {
        let b = self.listeners.get_mut(&port).unwrap();
        while b.handles.len() < b.limit && self.capacity.check(1).is_ok() {
            let mut conn = socket();
            conn.listen(b.endpoint).expect("validated endpoint");
            self.capacity.add(port, 1);
            b.handles.insert(self.sockets.add(conn));
        }
        if b.handles.len() < b.limit {
            self.underfull.insert(port);
        } else {
            self.underfull.remove(&port);
        }
    }

    fn refill(&mut self) {
        while self.capacity.check(1).is_ok() {
            let Some(&port) = self.underfull.first() else {
                break;
            };
            self.fill(port);
        }
    }

    fn retire(&mut self, id: Handle, port: u16) {
        self.sockets.remove(id);
        self.capacity.remove(port);
        if let Some((at, _)) = self.closing.remove(&id) {
            self.close_timers.remove(&(at, id));
        }
    }

    fn transitions(&mut self, wakes: &mut Vec<ReadyWake>) {
        while let Some(id) = self.sockets.transitions.pop_first() {
            let state = self.sockets.state(id);
            if let Some(port) = self.sockets.pending_port(id) {
                let b = self.listeners.get_mut(&port).unwrap();
                if matches!(state, State::Established | State::CloseWait) {
                    b.available.insert(id);
                    wakes.append(&mut b.waiters);
                } else {
                    b.available.remove(&id);
                    if state == State::Closed {
                        self.sockets.listen_again(id, b.endpoint);
                    }
                }
            } else if state == State::Closed
                && let Some(&(_, port)) = self.closing.get(&id)
            {
                self.retire(id, port);
            }
        }
    }
}
pub(crate) struct Service {
    // Only the network driver and connection management enter the smoltcp interface.
    protocol: ThreadLock<StateSet>,
    changed_sockets: ThreadLock<ChangedSockets>,
    clock: Arc<dyn Clock>,
    device: Arc<dyn NetworkDevice>,
    generation: AtomicU64,
    deadline: AtomicU64,
    queued: AtomicBool,
    enabled: AtomicBool,
    dirty: AtomicBool,
    connections: AtomicUsize,
}
pub(crate) struct TcpService(pub Arc<Service>);

impl Service {
    pub fn new(
        device: Arc<dyn NetworkDevice>,
        clock: Arc<dyn Clock>,
        entropy: &dyn Entropy,
        limit: usize,
    ) -> Arc<Self> {
        let link = Ipv4Network::new(
            device.clone(),
            clock.clone(),
            entropy,
            Ipv4Cidr::new(ADDRESS.into(), 24),
            Some(Ipv4Address::new(10, 0, 2, 2)),
        )
        .expect("SLIRP interface");
        Arc::new(Self {
            protocol: ThreadLock::new(StateSet {
                link,
                sockets: TcpSockets::default(),
                changes: ChangedSockets::default(),
                capacity: Capacity::new(limit),
                listeners: BTreeMap::new(),
                underfull: BTreeSet::new(),
                closing: BTreeMap::new(),
                close_timers: BTreeSet::new(),
                failed: false,
            }),
            changed_sockets: ThreadLock::new(ChangedSockets::default()),
            clock,
            device,
            generation: AtomicU64::new(0),
            deadline: AtomicU64::new(NEVER),
            queued: AtomicBool::new(false),
            enabled: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
        })
    }
    fn poll(&self, origin: &'static str) {
        let mut wakes = Vec::new();
        self.protocol.with(|s| {
            self.dirty.store(false, Ordering::Release);
            let generation = self.device.generation();
            agent_base::timing::mark(origin, generation, 0);
            self.generation.store(generation, Ordering::Release);
            self.changed_sockets.with(|posted| {
                if !posted.ids.is_empty() {
                    core::mem::swap(posted, &mut s.changes);
                }
            });
            s.changes.drain(&mut s.sockets);
            let deadline = s.link.poll(&mut s.sockets, s.capacity.live);
            s.sockets.return_leases(&mut wakes);
            s.transitions(&mut wakes);
            s.failed |= deadline.is_err();
            if s.failed {
                for (_, ch) in s.sockets.channels() {
                    ch.with(|c| c.fail(&mut wakes));
                }
                for b in s.listeners.values_mut() {
                    wakes.append(&mut b.waiters);
                }
            }
            let now = self.clock.now_ns();
            while let Some(&(at, id)) = s.close_timers.first() {
                if at > now {
                    break;
                }
                s.retire(id, s.closing[&id].1);
            }
            s.refill();
            self.connections
                .store(s.sockets.established, Ordering::Release);
            let next = s
                .close_timers
                .first()
                .map(|&(at, _)| at)
                .unwrap_or(NEVER)
                .min(deadline.ok().flatten().unwrap_or(NEVER));
            self.deadline.store(next, Ordering::Release);
        });
        for wake in wakes {
            wake();
        }
    }

    fn due(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
            || self.device.generation() != self.generation.load(Ordering::Acquire)
            || self.clock.now_ns() >= self.deadline.load(Ordering::Acquire)
    }

    fn changed_socket(&self, id: Handle) {
        self.changed_sockets.with(|q| q.post(id));
        self.changed();
    }

    fn changed(&self) {
        self.enabled.store(true, Ordering::Release);
        let prior = self.dirty.swap(true, Ordering::AcqRel);
        #[cfg(target_os = "none")]
        if !prior && let Some(poll) = reserve_poll() {
            // Socket producers only publish readiness. The worker starts the
            // protocol service after a coalesced kick, just as an IRQ does.
            poll.schedule_on_idle();
        }
        #[cfg(not(target_os = "none"))]
        let _ = prior;
    }
}
#[cfg(target_os = "none")]
static PUMP: InstallSlot<(Arc<Service>, agent_base::apic::DeferredPoll)> = InstallSlot::new();
#[cfg(target_os = "none")]
pub fn activate(stack: Arc<Service>) {
    let retry =
        agent_base::apic::DeferredPoll::register(start_deferred).expect("TCP deferred poll");
    assert!(PUMP.install((stack, retry)), "TCP pump already installed");
    agent_base::apic::observe_interrupts(wake).expect("TCP interrupt wake");
}
#[cfg(target_os = "none")]
fn wake() {
    if let Some(retry) = reserve_poll()
        && submit_poll().is_err()
    {
        retry.schedule();
    }
}

#[cfg(target_os = "none")]
fn reserve_poll() -> Option<&'static agent_base::apic::DeferredPoll> {
    let (stack, retry) = PUMP.get_ref()?;
    if !stack.enabled.load(Ordering::Acquire)
        || !stack.due()
        || stack.queued.swap(true, Ordering::AcqRel)
    {
        return None;
    }
    let generation = stack.device.generation();
    agent_base::timing::mark(
        "net.enqueue",
        generation,
        u64::from(generation == stack.generation.load(Ordering::Acquire)),
    );
    Some(retry)
}

#[cfg(target_os = "none")]
fn submit_poll() -> Result<(), iface_platform::PlatformError> {
    iface_platform::Carriers::dispatch_service(
        &agent_base::apic::LocalCpu,
        agent_base::smp::current(),
        Box::new(poll_queued),
    )
}

#[cfg(target_os = "none")]
fn start_deferred() {
    if submit_poll().is_err() {
        // The worker already owns this queued poll. It can advance TCP even
        // when all public carriers are waiting for completion.
        poll_queued();
    }
}

#[cfg(target_os = "none")]
fn poll_queued() {
    let (stack, _) = PUMP.get_ref().unwrap();
    // A payload larger than one MSS needs several output passes. Keep
    // a short burst, returning socket leases and delivering read
    // notifications between passes.
    let until = stack.clock.now_ns().saturating_add(1_000_000);
    for _ in 0..16 {
        if !stack.due() {
            break;
        }
        stack.poll("net.poll");
        if stack.clock.now_ns() >= until {
            break;
        }
    }
    // Acquire a notifier's exchange on an occupied reservation before checking
    // readiness. A notifier arriving after this exchange can reserve the poll.
    stack.queued.swap(false, Ordering::AcqRel);
    wake();
}

fn socket() -> tcp::Socket<'static> {
    let mut s = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; RX_RING]),
        tcp::SocketBuffer::new(vec![0; TX_RING]),
    );
    s.set_nagle_enabled(false);
    // The Ethernet pump delays only a TCP-generated ACK for in-order data.
    // PSH, gaps, advertised-window updates and outgoing data bypass its timer.
    s.set_ack_delay(None);
    s.set_timeout(Some(Duration::from_secs(30)));
    // An idle but reachable peer acknowledges probes without producing any
    // application data. Two more probe intervals fit before the peer timeout.
    s.set_keep_alive(Some(Duration::from_secs(10)));
    s
}
impl iface_tcp::TcpStatus for Service {
    fn established(&self) -> usize {
        self.connections.load(Ordering::Acquire)
    }
}

impl Tcp for TcpService {
    fn connect(&self, remote: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
        let address = Ipv4Address::from(remote.address);
        if remote.port == 0
            || address.is_unspecified()
            || address.is_multicast()
            || address.is_broadcast()
        {
            return Err(TcpError::InvalidEndpoint);
        }
        let (handle, port, channel) = self.0.protocol.with(|s| {
            if s.failed {
                return Err(TcpError::Io);
            }
            let port = s.capacity.ephemeral()?;
            let mut conn = socket();
            conn.connect(s.link.interface().context(), (address, remote.port), port)
                .map_err(|_| TcpError::InvalidEndpoint)?;
            let handle = s.sockets.add(conn);
            let channel = s.sockets.attach(handle);
            s.capacity.add(port, 1);
            Ok((handle, port, channel))
        })?;
        self.0.changed();
        Ok(Box::new(Stream::new(
            self.0.clone(),
            handle,
            port,
            remote,
            channel,
        )))
    }
    fn listen(&self, local: Endpoint, backlog: usize) -> Result<Box<dyn Listener>, TcpError> {
        if local.port == 0 || (local.address != [0; 4] && local.address != ADDRESS) || backlog == 0
        {
            return Err(TcpError::InvalidEndpoint);
        }
        let endpoint = IpListenEndpoint {
            addr: (local.address != [0; 4]).then(|| IpAddress::Ipv4(local.address.into())),
            port: local.port,
        };
        self.0.protocol.with(|s| {
            if s.failed {
                return Err(TcpError::Io);
            }
            if s.capacity.occupied(local.port) {
                return Err(TcpError::AddressInUse);
            }
            s.capacity.check(backlog)?;
            let pending = Backlog {
                endpoint,
                limit: backlog,
                handles: BTreeSet::new(),
                available: BTreeSet::new(),
                waiters: Vec::new(),
            };
            s.capacity.hold_port(local.port);
            s.listeners.insert(local.port, pending);
            s.fill(local.port);
            Ok(())
        })?;
        self.0.changed();
        Ok(Box::new(Server {
            stack: self.0.clone(),
            port: local.port,
        }))
    }
}

struct Server {
    stack: Arc<Service>,
    port: u16,
}

impl Listener for Server {
    fn accept(&mut self) -> Result<Option<Box<dyn Connection>>, TcpError> {
        let mut wakes = Vec::new();
        let result = self.stack.protocol.with(|s| {
            if s.failed {
                return Err(TcpError::Io);
            }
            let pending = s.listeners.get_mut(&self.port).unwrap();
            let Some(accepted) = pending.available.pop_first() else {
                return Ok(None);
            };
            pending.handles.remove(&accepted);
            let remote = s.sockets.socket(accepted).remote_endpoint().unwrap();
            let IpAddress::Ipv4(ip) = remote.addr;
            let peer = Endpoint {
                address: ip.octets(),
                port: remote.port,
            };
            wakes.append(&mut pending.waiters);
            s.fill(self.port);
            let channel = s.sockets.attach(accepted);
            Ok(Some(Box::new(Stream::new(
                self.stack.clone(),
                accepted,
                self.port,
                peer,
                channel,
            )) as Box<dyn Connection>))
        });
        for wake in wakes {
            wake();
        }
        result
    }

    fn notify_ready(&mut self, wake: ReadyWake) -> bool {
        let immediate = self.stack.protocol.with(|s| {
            let pending = s.listeners.get_mut(&self.port).unwrap();
            if s.failed {
                return Some(wake);
            }
            if !pending.available.is_empty() {
                return Some(wake);
            }
            pending.waiters.push(wake);
            None
        });
        if let Some(wake) = immediate {
            wake();
        }
        true
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let wakes = self.stack.protocol.with(|s| {
            let pending = s.listeners.remove(&self.port).unwrap();
            s.underfull.remove(&self.port);
            for h in pending.handles {
                s.sockets.remove(h);
                s.capacity.remove(self.port);
            }
            s.capacity.release_port(self.port);
            s.refill();
            pending.waiters
        });
        for wake in wakes {
            wake();
        }
    }
}
struct Stream {
    stack: Arc<Service>,
    handle: Handle,
    port: u16,
    remote: Endpoint,
    closing: bool,
    channel: Arc<ThreadLock<Channel>>,
}
impl Stream {
    fn new(
        stack: Arc<Service>,
        handle: Handle,
        port: u16,
        remote: Endpoint,
        channel: Arc<ThreadLock<Channel>>,
    ) -> Self {
        Self {
            stack,
            handle,
            port,
            remote,
            closing: false,
            channel,
        }
    }

    fn io(
        &self,
        op: impl FnOnce(&mut Channel) -> Result<usize, TcpError>,
    ) -> Result<usize, TcpError> {
        let result = self.channel.with(op);
        if matches!(result, Ok(n) if n != 0) {
            self.stack.changed_socket(self.handle);
        }
        result
    }
}
impl Connection for Stream {
    fn peer(&self) -> Endpoint {
        self.remote
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        if dst.is_empty() {
            return Ok(0);
        }
        self.io(|c| c.read(dst))
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        if src.is_empty() {
            return Ok(0);
        }
        self.io(|c| c.write(src))
    }
    fn notify_ready(&mut self, interest: Interest, wake: ReadyWake) -> bool {
        let connection = (u64::from(u32::from_be_bytes(self.remote.address)) << 32)
            | (u64::from(self.port) << 16)
            | u64::from(self.remote.port);
        let (immediate, superseded) = self
            .channel
            .with(|c| c.register(interest, wake, connection));
        drop(superseded);
        if let Some(wake) = immediate {
            wake();
        }
        true
    }
    fn close(&mut self) -> Result<(), TcpError> {
        self.closing = true;
        for wake in self.channel.with(Channel::close) {
            wake();
        }
        self.stack.changed_socket(self.handle);
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        #[cfg(all(feature = "diagnostics", target_os = "none"))]
        if let Some((count, peak)) = self.channel.with(|c| c.registrations.take()) {
            agent_base::machine::print(format_args!(
                "tcp waiters local={} peer={:?}:{} registrations={count} peak={peak}\n",
                self.port, self.remote.address, self.remote.port
            ));
        }
        let wakes = self.channel.with(Channel::close);
        self.stack.protocol.with(|s| {
            if self.closing && s.sockets.state(self.handle) != State::Closed {
                let at = self.stack.clock.now_ns().saturating_add(30_000_000_000);
                s.closing.insert(self.handle, (at, self.port));
                s.close_timers.insert((at, self.handle));
                s.sockets.schedule(self.handle);
            } else {
                s.retire(self.handle, self.port);
                s.refill();
            }
        });
        for wake in wakes {
            wake();
        }
        self.stack.changed();
    }
}
