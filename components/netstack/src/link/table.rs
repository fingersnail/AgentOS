//! Dispatch a frame to one TCP control block while sharing the interface's
//! routes, neighbor cache and clock. Each singleton set retains smoltcp's
//! per-socket neighbor discovery state across protocol passes.
use super::{SocketPass, ack::Flow};
use crate::buffers::Channel;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    vec::Vec,
};
use iface_platform::Locked;
use iface_tcp::ReadyWake;
use smoltcp::{
    iface::{Interface, SocketHandle, SocketSet},
    socket::tcp::{self, State},
    time::Instant,
    wire::{IpAddress, IpListenEndpoint, Ipv4Address},
};

pub(crate) type Handle = usize;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    None,
    Listener(u16),
    Connected(Flow),
}

impl Route {
    fn of(socket: &tcp::Socket<'_>) -> Self {
        if socket.state() == State::Listen {
            return Self::Listener(socket.listen_endpoint().port);
        }
        if socket.state() != State::Closed
            && let (Some(local), Some(peer)) = (socket.local_endpoint(), socket.remote_endpoint())
        {
            let (IpAddress::Ipv4(local_ip), IpAddress::Ipv4(peer_ip)) = (local.addr, peer.addr);
            return Self::Connected(Flow {
                local: (local_ip, local.port),
                peer: (peer_ip, peer.port),
            });
        }
        Self::None
    }
}

struct Entry {
    set: SocketSet<'static>,
    inner: SocketHandle,
    channel: Option<Arc<ThreadLock<Channel>>>,
    route: Route,
    listener: Option<u16>,
    state: State,
    deadline: Option<Instant>,
    neighbor: Option<Ipv4Address>,
    queued: bool,
    leased: bool,
}

impl Entry {
    fn socket(&self) -> &tcp::Socket<'static> {
        self.set.get(self.inner)
    }
}

#[derive(Default)]
pub(crate) struct TcpSockets {
    slots: Vec<Option<Entry>>,
    free: Vec<Handle>,
    flows: BTreeMap<Flow, Handle>,
    last_flow: Option<(Flow, Handle)>,
    listening: BTreeSet<(u16, Handle)>,
    timers: BTreeSet<(Instant, Handle)>,
    ready: VecDeque<Handle>,
    resolving: BTreeSet<(Ipv4Address, Handle)>,
    leased: Vec<Handle>,
    pub(crate) transitions: BTreeSet<Handle>,
    pub(crate) established: usize,
}

impl TcpSockets {
    pub(crate) fn add(&mut self, socket: tcp::Socket<'static>) -> Handle {
        let state = socket.state();
        let route = Route::of(&socket);
        let mut set = SocketSet::new(Vec::new());
        let inner = set.add(socket);
        let id = self.free.pop().unwrap_or(self.slots.len());
        let entry = Some(Entry {
            set,
            inner,
            channel: None,
            route,
            listener: match route {
                Route::Listener(port) => Some(port),
                _ => None,
            },
            state,
            deadline: None,
            neighbor: None,
            queued: false,
            leased: false,
        });
        if id == self.slots.len() {
            self.slots.push(entry);
        } else {
            self.slots[id] = entry;
        }
        self.insert_route(id, route);
        self.established += usize::from(state == State::Established);
        if state != State::Listen {
            self.schedule(id);
        }
        id
    }

    fn insert_route(&mut self, id: Handle, route: Route) {
        match route {
            Route::Connected(flow) => {
                self.flows.insert(flow, id);
            }
            Route::Listener(port) => {
                self.listening.insert((port, id));
            }
            Route::None => {}
        }
    }

    fn remove_route(&mut self, id: Handle, route: Route) {
        match route {
            Route::Connected(flow) => {
                self.flows.remove(&flow);
                if self.last_flow.is_some_and(|(_, cached)| cached == id) {
                    self.last_flow = None;
                }
            }
            Route::Listener(port) => {
                self.listening.remove(&(port, id));
            }
            Route::None => {}
        }
    }

    pub(super) fn target(&mut self, flow: Flow) -> Option<Handle> {
        if let Some((key, id)) = self.last_flow
            && flow == key
        {
            return Some(id);
        }
        if let Some(&id) = self.flows.get(&flow) {
            self.last_flow = Some((flow, id));
            return Some(id);
        }
        let port = flow.local.1;
        self.listening
            .range((port, 0)..=(port, Handle::MAX))
            .next()
            .map(|&(_, id)| id)
    }

    pub(crate) fn remove(&mut self, id: Handle) {
        let entry = self.slots[id].take().unwrap();
        debug_assert!(!entry.leased);
        self.remove_route(id, entry.route);
        self.established -= usize::from(entry.state == State::Established);
        if let Some(at) = entry.deadline {
            self.timers.remove(&(at, id));
        }
        if entry.queued {
            self.ready.retain(|&pending| pending != id);
        }
        if let Some(ip) = entry.neighbor {
            self.resolving.remove(&(ip, id));
        }
        self.transitions.remove(&id);
        self.free.push(id);
    }

    pub(crate) fn listen_again(&mut self, id: Handle, endpoint: IpListenEndpoint) {
        let e = self.slots[id].as_mut().unwrap();
        debug_assert_eq!(e.state, State::Closed);
        e.set
            .get_mut::<tcp::Socket>(e.inner)
            .listen(endpoint)
            .expect("validated endpoint");
        e.state = State::Listen;
        e.route = Route::Listener(endpoint.port);
        self.listening.insert((endpoint.port, id));
        if let Some(at) = e.deadline.take() {
            self.timers.remove(&(at, id));
        }
        self.wait_neighbor(id, None);
    }

    pub(crate) fn socket(&self, id: Handle) -> &tcp::Socket<'static> {
        self.slots[id].as_ref().unwrap().socket()
    }

    pub(crate) fn state(&self, id: Handle) -> State {
        self.slots[id].as_ref().unwrap().state
    }

    pub(crate) fn pending_port(&self, id: Handle) -> Option<u16> {
        self.slots[id].as_ref().unwrap().listener
    }

    pub(crate) fn attach(&mut self, id: Handle) -> Arc<ThreadLock<Channel>> {
        let e = self.slots[id].as_mut().unwrap();
        let ch = Arc::new(ThreadLock::new(Channel::attach(e.set.get_mut(e.inner))));
        e.channel = Some(ch.clone());
        e.listener = None;
        ch
    }

    pub(crate) fn channels(&self) -> impl Iterator<Item = (Handle, &Arc<ThreadLock<Channel>>)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(id, e)| Some((id, e.as_ref()?.channel.as_ref()?)))
    }

    pub(crate) fn schedule(&mut self, id: Handle) {
        if let Some(Some(entry)) = self.slots.get_mut(id)
            && !entry.queued
        {
            entry.queued = true;
            self.ready.push_back(id);
        }
    }

    pub(super) fn ready_count(&self) -> usize {
        self.ready.len()
    }

    pub(super) fn pop_ready(&mut self) -> Option<Handle> {
        let id = self.ready.pop_front()?;
        self.slots[id].as_mut().unwrap().queued = false;
        Some(id)
    }

    pub(super) fn promote_due(&mut self, now: Instant) {
        while let Some(&(at, id)) = self.timers.first() {
            if at > now {
                break;
            }
            self.timers.pop_first();
            self.slots[id].as_mut().unwrap().deadline = None;
            self.schedule(id);
        }
    }

    pub(super) fn next_deadline(&self) -> Option<u64> {
        if !self.ready.is_empty() {
            return Some(0);
        }
        self.timers
            .first()
            .map(|(t, _)| (t.total_micros().max(0) as u64).saturating_mul(1000))
    }

    fn set_deadline(&mut self, id: Handle, now: Instant, at: Option<Instant>) {
        let future = at.filter(|t| *t > now);
        let e = self.slots[id].as_mut().unwrap();
        if e.deadline != future {
            if let Some(old) = e.deadline {
                self.timers.remove(&(old, id));
            }
            if let Some(new) = future {
                self.timers.insert((new, id));
            }
            e.deadline = future;
        }
        if at.is_some_and(|t| t <= now) {
            self.schedule(id);
        }
    }

    pub(super) fn lend(&mut self, id: Handle) -> &mut SocketSet<'static> {
        let e = self.slots[id].as_mut().unwrap();
        if !e.leased
            && let Some(ch) = &e.channel
        {
            ch.with(|c| c.lend(e.set.get_mut(e.inner)));
            e.leased = true;
            self.leased.push(id);
        }
        &mut e.set
    }

    pub(super) fn update(
        &mut self,
        id: Handle,
        iface: &mut Interface,
        now: Instant,
        pass: SocketPass,
    ) {
        let e = self.slots[id].as_mut().unwrap();
        let state = e.socket().state();
        if e.state != state {
            self.established -= usize::from(e.state == State::Established);
            self.established += usize::from(state == State::Established);
            e.state = state;
            self.transitions.insert(id);
        }
        if state == State::Closed
            && let Some(ch) = &e.channel
        {
            ch.with(|c| c.note_closed(pass));
        }
        let old = e.route;
        let route = Route::of(e.socket());
        e.route = route;
        let at = iface.poll_at(now, &e.set);
        if old != route {
            self.remove_route(id, old);
            self.insert_route(id, route);
        }
        if at.is_none() {
            self.wait_neighbor(id, None);
        }
        self.set_deadline(id, now, at);
    }

    pub(super) fn wait_neighbor(&mut self, id: Handle, next: Option<Ipv4Address>) {
        let e = self.slots[id].as_mut().unwrap();
        if e.neighbor == next {
            return;
        }
        if let Some(ip) = e.neighbor {
            self.resolving.remove(&(ip, id));
        }
        if let Some(ip) = next {
            self.resolving.insert((ip, id));
        }
        e.neighbor = next;
    }

    pub(super) fn neighbor_input(&mut self, source: Ipv4Address) {
        for &(_, id) in self.resolving.range((source, 0)..=(source, Handle::MAX)) {
            let e = self.slots[id].as_mut().unwrap();
            if !e.queued {
                e.queued = true;
                self.ready.push_back(id);
            }
        }
    }

    pub(crate) fn return_leases(&mut self, wakes: &mut Vec<ReadyWake>) {
        for id in self.leased.drain(..) {
            let e = self.slots[id].as_mut().unwrap();
            e.channel
                .as_ref()
                .unwrap()
                .with(|c| c.receive_socket(e.set.get_mut(e.inner), wakes));
            e.leased = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn listener(port: u16) -> tcp::Socket<'static> {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 4]),
            tcp::SocketBuffer::new(vec![0; 4]),
        );
        socket.listen(port).unwrap();
        socket
    }

    #[test]
    fn arp_wakes_only_sockets_waiting_for_that_next_hop() {
        let mut sockets = TcpSockets::default();
        let a = sockets.add(listener(10));
        let b = sockets.add(listener(20));
        let next_a = Ipv4Address::new(10, 0, 2, 1);
        let next_b = Ipv4Address::new(10, 0, 2, 2);
        sockets.wait_neighbor(a, Some(next_a));
        sockets.wait_neighbor(b, Some(next_b));
        sockets.neighbor_input(next_b);
        assert_eq!(sockets.pop_ready(), Some(b));
        assert_eq!(sockets.pop_ready(), None);
        sockets.wait_neighbor(b, None);
        sockets.neighbor_input(next_b);
        assert_eq!(sockets.pop_ready(), None);
        sockets.remove(a);
        sockets.neighbor_input(next_a);
        assert_eq!(sockets.pop_ready(), None);
    }

    #[test]
    fn deadlines_move_cancel_and_expire_only_once_among_idle_sockets() {
        let mut sockets = TcpSockets::default();
        let now = Instant::from_micros(10);
        let first = Instant::from_micros(20);
        let last = Instant::from_micros(50);
        let ids: Vec<_> = (1..=1025).map(|port| sockets.add(listener(port))).collect();
        for &id in &ids {
            sockets.set_deadline(id, now, Some(last));
        }
        let (a, b, c) = (ids[0], ids[103], ids[1024]);
        for id in [a, b, c] {
            sockets.set_deadline(id, now, Some(first));
        }
        sockets.set_deadline(a, now, Some(last)); // peer activity rearms keepalive
        sockets.set_deadline(b, now, None); // parked until another packet
        sockets.set_deadline(c, now, Some(first));
        assert_eq!(sockets.next_deadline(), Some(20_000));
        assert_eq!(sockets.timers.len(), ids.len() - 1);
        sockets.promote_due(now);
        assert_eq!(sockets.ready_count(), 0);
        sockets.promote_due(first);
        sockets.schedule(c); // IRQ and application work coalesce
        assert_eq!(sockets.next_deadline(), Some(0));
        assert_eq!(sockets.pop_ready(), Some(c));
        assert_eq!(sockets.pop_ready(), None);
        assert_eq!(sockets.next_deadline(), Some(50_000));
        sockets.set_deadline(c, first, Some(last));
        sockets.remove(c);
        assert_eq!(sockets.add(listener(2048)), c);
        sockets.promote_due(last);
        assert_eq!(sockets.ready_count(), ids.len() - 2);
        while let Some(id) = sockets.pop_ready() {
            assert_ne!(id, c);
        }
        assert_eq!(sockets.next_deadline(), None);
    }
}
