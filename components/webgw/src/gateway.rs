//! Drain ready browser connections. All clients share the conversation history.
//! Results belong to the submitting connection, live projections go to everyone.
mod delivery;
mod readiness;
use crate::{
    http::{HttpAction, route},
    protocol::{BrowserAction, receive},
    records::WebRecords,
    uploads::Uploads,
};
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};
use delivery::{Delivery, Frame};
use iface_display::Displays;
use iface_display::gateway::{BrowserReply, CommandError, GatewayCommand, GatewaySession, PendingReply, ProjectionDelivery, Update};
#[cfg(feature = "observations")]
use iface_display::gateway::DeliveryUsage;
use iface_http::{Error, HttpServer, ReadyWake, Responder, WebSocket};
use iface_kernel::Value;
use iface_object::{ObjectId, ObjectVersion};
use iface_platform::Locked;
use readiness::ReadyPeers;

/// Called after the socket accepts a live or replayed projection.
type ProjectionWritten = dyn Fn(u64, &ObjectVersion, bool) + Send + Sync;

const REPLAY_ROWS_PER_POLL: usize = 8;
const INBOUND_MESSAGES_PER_POLL: usize = 8;

enum PeerPoll {
    Closed,
    Wait,
    MoreInput,
}

type Replay = Box<dyn Iterator<Item = Result<Arc<Frame>, Error>> + Send>;

pub struct Gateway {
    upload_budget: Arc<core::sync::atomic::AtomicUsize>,
    server: Arc<dyn HttpServer>,
    records: Arc<WebRecords>,
    chat: ObjectId,
    peers: BTreeMap<u64, Peer>,
    next_peer: u64,
    ready: Arc<ThreadLock<ReadyPeers>>,
    rearm: BTreeSet<u64>,
    polling: BTreeSet<u64>,
    notifications: bool,
    next_connection: u64,
    original_rows: Option<Arc<crate::records::OriginalRows>>,
    peer_errors: u64,
    trace: Option<Box<ProjectionWritten>>,
}
enum Peer {
    Responding(HttpAction, Box<dyn Responder>),
    Connected(Browser),
}

struct Browser {
    uploads: Uploads,
    connection: u64,
    socket: Box<dyn WebSocket>,
    delivery: Delivery,
    replay: Option<Replay>,
    pending: VecDeque<(u32, PendingReply)>,
}

impl Browser {
    fn connected(
        uploads: Uploads,
        connection: u64,
        socket: Box<dyn WebSocket>,
        replay: Option<Replay>,
    ) -> Self {
        Self {
            uploads,
            connection,
            socket,
            delivery: Delivery::default(),
            replay,
            pending: VecDeque::new(),
        }
    }

    fn collect_ready(&mut self) -> Result<(), Error> {
        for _ in 0..self.pending.len() {
            let (request, pending) = self.pending.pop_front().unwrap();
            if let Some(result) = pending.take() {
                self.result(request, result)?;
            } else {
                self.pending.push_back((request, pending));
            }
        }
        Ok(())
    }

    fn broadcast(
        &mut self,
        frame: Arc<Frame>,
        trace: Option<&ProjectionWritten>,
    ) -> Result<(), Error> {
        if self.replay.is_some() {
            // Only the polling turn advances replay. A live publication to
            // another browser never has to serialize this peer's history.
            return self.delivery.defer(frame);
        }
        let idle = self.delivery.idle();
        self.delivery.queue(frame)?;
        if idle {
            match self.flush(trace) {
                Err(Error::Busy) => Ok(()),
                other => other,
            }
        } else {
            Ok(())
        }
    }

    fn flush(&mut self, trace: Option<&ProjectionWritten>) -> Result<(), Error> {
        let mut remaining = REPLAY_ROWS_PER_POLL;
        loop {
            self.delivery
                .write(self.connection, self.socket.as_mut(), trace)?;
            let Some(replay) = &mut self.replay else {
                return Ok(());
            };
            if remaining == 0 {
                return Ok(());
            }
            remaining -= 1;
            if let Some(frame) = replay.next() {
                self.delivery.queue(frame?)?;
            } else {
                self.replay = None;
                self.delivery.finish_replay()?;
            }
        }
    }

    fn reply(&mut self, update: Update) -> Result<(), Error> {
        self.delivery.queue(Frame::new(&update, false, None)?)
    }
    fn result(&mut self, request: u32, result: Result<Vec<Value>, String>) -> Result<(), Error> {
        self.reply(match result {
            Ok(values) => Update::Result { request, values },
            Err(reason) => Update::Error(CommandError {
                request: Some(request),
                reason,
            }),
        })
    }
}
impl Gateway {
    pub fn new(server: Arc<dyn HttpServer>, records: Arc<WebRecords>, chat: ObjectId) -> Self {
        Self {
            upload_budget: Default::default(),
            server,
            records,
            chat,
            next_peer: 1,
            peers: BTreeMap::new(),
            ready: Arc::new(ThreadLock::new(ReadyPeers::default())),
            rearm: BTreeSet::new(),
            polling: BTreeSet::new(),
            notifications: false,
            next_connection: 1,
            original_rows: None,
            peer_errors: 0,
            trace: None,
        }
    }
    fn record_peer_error(count: &mut u64) {
        *count = count.saturating_add(1);
        agent_base::timing::mark("gateway.peer_error", *count, 0);
    }

    fn read_waiters(&self) -> impl Iterator<Item = (u64, Option<usize>)> + '_ {
        self.peers.values().filter_map(|peer| match peer {
            Peer::Connected(peer) => Some((peer.connection, peer.socket.read_waiters())),
            _ => None,
        })
    }
}

impl GatewaySession for Gateway {
    fn broadcast(&mut self, update: &Update) -> Result<(), Error> {
        let frame = Frame::new(
            update,
            self.trace.is_some(),
            self.records.wire_position(&self.chat, update).or_else(|| {
                // Existing peers may still receive a projection after deletion
                // stops new replays. Keep their shared original row numbers.
                let Update::Projection { message, .. } = update else {
                    return None;
                };
                Some(crate::records::WirePosition::new(
                    self.original_rows.as_ref()?.row(message)?,
                    None,
                ))
            }),
        )?;
        if let Update::Projection {
            message, output, kind: iface_display::ProjectionKind::Reply, ..
        } = update {
            agent_base::timing::mark(
                "gateway.reply_broadcast",
                message.random as u64,
                output.id.random as u64,
            );
        }
        self.peers.retain(|&id, entry| {
            let Peer::Connected(peer) = entry else {
                return true;
            };
            if peer
                .broadcast(frame.clone(), self.trace.as_deref())
                .is_err()
            {
                Self::record_peer_error(&mut self.peer_errors);
                self.polling.remove(&id);
                self.rearm.remove(&id);
                return false;
            }
            if !peer.delivery.idle() {
                // A broadcast can change the interest of a read-armed socket to write.
                self.rearm.insert(id);
            }
            true
        });
        Ok(())
    }
    fn next_idle_deadline_ns(&self) -> Option<u64> {
        self.server.next_idle_deadline_ns()
    }

    /// Call after draining work. A transport without listener readiness can
    /// still notify on established connections and needs a timed accept.
    fn notify_ready(&mut self, notify: Arc<dyn Fn() + Send + Sync>) -> bool {
        let wake = || -> ReadyWake {
            let notify = notify.clone();
            Box::new(move || notify())
        };
        let listener_armed = self.server.notify_ready(wake());
        self.notifications = true;
        if self.ready.with(|q| q.install(notify.clone())) {
            notify();
        }
        for id in core::mem::take(&mut self.rearm) {
            let Some(peer) = self.peers.get_mut(&id) else {
                continue;
            };
            if matches!(peer, Peer::Connected(browser) if browser.replay.is_some() && browser.delivery.idle())
            {
                // A partially enqueued replay already has local work.
                self.ready.with(|q| q.socket(id));
                notify();
                continue;
            }
            let wake = ReadyPeers::callback(&self.ready, id, false);
            let covered = match peer {
                Peer::Connected(browser) => browser.socket.notify_ready(wake),
                Peer::Responding(_, responder) => responder.notify_ready(wake),
            };
            if covered {
                self.polling.remove(&id);
            } else {
                self.polling.insert(id);
            }
        }
        listener_armed && self.polling.is_empty()
    }

    /// Queue completions published after the receive pass before broadcasting updates.
    fn collect_ready(&mut self) -> Result<(), Error> {
        for id in self.ready.with(ReadyPeers::take_replies) {
            if let Some(Peer::Connected(peer)) = self.peers.get_mut(&id) {
                if peer.collect_ready().is_err() {
                    self.peers.remove(&id);
                    self.polling.remove(&id);
                    self.rearm.remove(&id);
                    Self::record_peer_error(&mut self.peer_errors);
                } else {
                    self.ready.with(|q| q.socket(id));
                }
            }
        }
        Ok(())
    }

    fn poll_commands(
        &mut self,
        execute: &mut dyn FnMut(GatewayCommand) -> Result<BrowserReply, String>,
    ) -> Result<(), Error> {
        loop {
            let incoming = match self.server.accept() {
                Ok(Some(incoming)) => incoming,
                Ok(None) | Err(Error::Busy) => break,
                Err(error) => return Err(error),
            };
            agent_base::timing::mark("gateway.network", 0, 0);
            let id = self.next_peer;
            self.next_peer += 1;
            self.peers.insert(
                id,
                Peer::Responding(
                    route(&incoming.request, self.records.as_ref()),
                    incoming.responder,
                ),
            );
            self.ready.with(|q| q.socket(id));
        }
        let mut ready = self.ready.with(ReadyPeers::take);
        if self.notifications {
            ready.extend(self.polling.iter().copied());
        } else {
            ready.extend(self.peers.keys().copied());
        }
        for id in ready {
            if !self.peers.contains_key(&id) {
                continue;
            }
            match self.drain_peer(id, execute) {
                Ok(PeerPoll::MoreInput) => {
                    // Continue locally even if all remaining frames are already decoded.
                    self.rearm.remove(&id);
                    self.ready.with(|queue| queue.socket(id));
                }
                Ok(PeerPoll::Wait) => {
                    self.rearm.insert(id);
                }
                result => {
                    self.peers.remove(&id);
                    self.polling.remove(&id);
                    self.rearm.remove(&id);
                    if result.is_err() {
                        Self::record_peer_error(&mut self.peer_errors);
                    } else {
                        agent_base::timing::mark("gateway.network", 0, 0);
                    }
                }
            }
        }
        Ok(())
    }

}

impl Gateway {
    fn drain_peer(
        &mut self,
        id: u64,
        execute: &mut dyn FnMut(GatewayCommand) -> Result<BrowserReply, String>,
    ) -> Result<PeerPoll, Error> {
        let entry = self.peers.get_mut(&id).expect("ready peer was present");
        if let Peer::Responding(action, responder) = entry {
            let socket = match action.send(responder.as_mut()) {
                Ok(Some(socket)) => socket,
                Ok(None) => return Ok(PeerPoll::Closed),
                Err(Error::Busy) => return Ok(PeerPoll::Wait),
                Err(error) => return Err(error),
            };
            let records = self.records.clone();
            let chat = self.chat.clone();
            let replay = records.replay(&chat).map_err(|_| Error::Protocol)?;
            if self.original_rows.is_none() {
                self.original_rows = records.original_rows(&chat);
            }
            let frames = replay.map(move |update| {
                let update = update.map_err(|_| Error::Protocol)?;
                Frame::new(&update, false, records.wire_position(&chat, &update))
            });
            *entry = Peer::Connected(Browser::connected(
                Uploads::new(self.upload_budget.clone()),
                self.next_connection,
                socket,
                Some(Box::new(frames)),
            ));
            self.next_connection += 1;
        }
        let Peer::Connected(peer) = entry else {
            unreachable!()
        };
        peer.collect_ready()?;
        // Return to the per-connection scheduler and the application between batches:
        // both command publication and outgoing projections can be waiting on this turn.
        for _ in 0..INBOUND_MESSAGES_PER_POLL {
            match peer.flush(self.trace.as_deref()) {
                Ok(()) if peer.replay.is_some() => return Ok(PeerPoll::Wait),
                Ok(()) => {}
                Err(Error::Busy) => return Ok(PeerPoll::Wait),
                Err(error) => return Err(error),
            }
            match peer.socket.receive() {
                Ok(Some(msg)) => {
                    agent_base::timing::mark("gateway.network", 0, 0);
                    match receive(
                        msg,
                        |pinned| {
                            self.records
                                .current(&self.chat)
                                .map(|d| d.as_ref().map(|v| &v.revision) == Some(pinned))
                                .map_err(|e| {
                                    CommandError::new(None, &format!("Read display failed ({e:?})"))
                                })
                        },
                        &mut peer.uploads,
                    ) {
                        Ok(None) => return Ok(PeerPoll::Closed),
                        Err(error) => peer.reply(Update::Error(error))?,
                        Ok(Some((request, BrowserAction::Acknowledge))) => {
                            peer.result(request, Ok(Vec::new()))?
                        }
                        Ok(Some((request, BrowserAction::Execute(command)))) => {
                            match execute(command) {
                                Ok(BrowserReply::Ready(values)) => {
                                    peer.collect_ready()?;
                                    peer.result(request, Ok(values))?
                                }
                                Ok(BrowserReply::Pending(check)) => {
                                    check.notify_ready(ReadyPeers::callback(&self.ready, id, true));
                                    peer.pending.push_back((request, check))
                                }
                                Err(reason) => {
                                    peer.collect_ready()?;
                                    peer.result(request, Err(reason))?;
                                }
                            }
                        }
                    }
                }
                Ok(None) | Err(Error::Busy) => return Ok(PeerPoll::Wait),
                Err(error) => return Err(error),
            }
        }
        Ok(PeerPoll::MoreInput)
    }
}

impl iface_display::gateway::GatewayObservation for Gateway {
    fn visit_read_waiters(&self, visit: &mut dyn FnMut(u64, Option<usize>)) {
        for (peer, waiters) in self.read_waiters() {
            visit(peer, waiters);
        }
    }

    #[cfg(feature = "observations")]
    fn first_delivery_usage(&self) -> Option<DeliveryUsage> {
        self.delivery_usage().next()
    }
}

impl ProjectionDelivery for Gateway {
    fn observe_projections(
        &mut self,
        written: impl Fn(u64, &ObjectVersion, bool) + Send + Sync + 'static,
    ) {
        self.trace = Some(Box::new(written));
    }

    fn peer_errors(&self) -> u64 {
        self.peer_errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use iface_display::ProjectionKind;
    use iface_http::SocketMessage;
    use std::sync::Mutex;

    mod ready;

    type Attempts = Arc<Mutex<Vec<SocketMessage>>>;

    struct RecordingSocket {
        attempts: Attempts,
        busy_attempt: Option<usize>,
    }
    impl WebSocket for RecordingSocket {
        fn send(&mut self, msg: &SocketMessage) -> Result<(), Error> {
            let mut attempts = self.attempts.lock().unwrap();
            attempts.push(msg.clone());
            if Some(attempts.len()) == self.busy_attempt {
                Err(Error::Busy)
            } else {
                Ok(())
            }
        }
        fn receive(&mut self) -> Result<Option<SocketMessage>, Error> {
            Ok(None)
        }
    }

    fn connected(id: u64, snapshot: Vec<Update>, busy_once: bool) -> (Browser, Attempts) {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let socket = RecordingSocket {
            attempts: attempts.clone(),
            busy_attempt: busy_once.then_some(1),
        };
        (
            Browser::connected(
                Default::default(),
                id,
                Box::new(socket),
                (!snapshot.is_empty())
                    .then(|| Box::new(snapshot.into_iter().map(|u| test_frame(&u))) as Replay),
            ),
            attempts,
        )
    }

    fn id(kind: &str, random: u128) -> ObjectId {
        ObjectId {
            kind: kind.into(),
            random,
        }
    }
    fn original(message: u128) -> Update {
        Update::Original {
            message: id("message", message),
            text: format!("message {message}"),
        }
    }
    fn projection(message: u128, output: u128, version: u64, kind: ProjectionKind) -> Update {
        Update::Projection {
            message: id("message", message),
            output: ObjectVersion {
                id: id("output", output),
                version,
            },
            kind,
            text: format!("output {output} version {version}"),
            displays: Vec::new(),
        }
    }
    fn test_frame(update: &Update) -> Result<Arc<Frame>, Error> {
        let position = match update {
            Update::Original { message, .. } => {
                let n = (message.random as u64) << 32;
                Some(crate::records::WirePosition::new(n, Some(n)))
            }
            Update::Projection {
                message, output, ..
            } => {
                let n = (message.random as u64) << 32;
                Some(crate::records::WirePosition::new(
                    n,
                    Some(n + (output.id.random as u64 + 1) * 512 + output.version),
                ))
            }
            _ => None,
        };
        Frame::new(update, false, position)
    }

    fn broadcast(peer: &mut Browser, update: &Update) {
        peer.broadcast(test_frame(update).unwrap(), None).unwrap();
    }
    fn assert_frames(attempts: &Attempts, expected: &[&Update]) {
        assert_eq!(
            *attempts.lock().unwrap(),
            expected
                .iter()
                .map(|update| update.socket_message().unwrap())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn backpressure_preserves_the_partially_written_frame_and_broadcast_order() {
        let (mut peer, attempts) = connected(1, Vec::new(), true);
        let first = original(1);
        let second = projection(1, 1, 1, ProjectionKind::Reply);
        broadcast(&mut peer, &first);
        broadcast(&mut peer, &second);
        assert_frames(&attempts, &[&first]);
        peer.flush(None).unwrap();
        assert_eq!(peer.delivery.queued_bytes(), 0);
        assert_frames(&attempts, &[&first, &first, &second]);
    }

    #[test]
    fn early_projections_wait_for_their_original_without_holding_other_messages() {
        let (mut peer, sent) = connected(1, Vec::new(), false);
        let first = original(1);
        let progress = projection(1, 10, 1, ProjectionKind::Progress);
        let other_output = projection(1, 11, 1, ProjectionKind::Reply);
        let reply = projection(1, 10, 2, ProjectionKind::Reply);
        let second = original(2);
        let second_reply = projection(2, 12, 1, ProjectionKind::Reply);
        for update in [
            &progress,
            &other_output,
            &progress,
            &reply,
            &second,
            &second_reply,
        ] {
            broadcast(&mut peer, update);
        }
        assert_frames(&sent, &[&second, &second_reply]);
        for update in [&first, &first, &reply, &progress, &other_output] {
            broadcast(&mut peer, update);
        }
        assert_frames(
            &sent,
            &[&second, &second_reply, &first, &other_output, &reply],
        );
    }

    #[test]
    fn unanswered_originals_release_delivery_state_after_write() {
        let (mut peer, sent) = connected(1, Vec::new(), false);
        for n in 1..=128 {
            let stamp = crate::records::WirePosition::new(n, Some(n));
            peer.broadcast(
                Frame::new(&original(n.into()), false, Some(stamp)).unwrap(),
                None,
            )
            .unwrap();
        }
        assert_eq!(peer.delivery.tracking(), (0, 1));
        let stamp = crate::records::WirePosition::new(1, Some(129));
        let progress = projection(1, 10, 1, ProjectionKind::Progress);
        peer.broadcast(Frame::new(&progress, false, Some(stamp)).unwrap(), None)
            .unwrap();
        assert_eq!(sent.lock().unwrap().len(), 129);
        assert_eq!(peer.delivery.tracking(), (0, 1));
    }

    #[test]
    fn completed_batches_release_message_versions_and_allow_independent_replies() {
        let (mut peer, sent) = connected(1, Vec::new(), true);
        let mut row = 0;
        let deliver = |peer: &mut Browser, update: Update, original, at| {
            let stamp = crate::records::WirePosition::new(original, Some(at));
            peer.broadcast(Frame::new(&update, false, Some(stamp)).unwrap(), None)
                .unwrap();
        };
        for batch in 0..3 {
            for n in 1..=128 {
                let id = 128 * batch + n;
                let first = row + 1;
                deliver(&mut peer, original(id), first, first);
                deliver(
                    &mut peer,
                    projection(id, id, 1, ProjectionKind::Reply),
                    first,
                    first + 1,
                );
                if first == 1 {
                    assert_eq!(peer.delivery.tracking().0, 1);
                }
                peer.flush(None).unwrap();
                row += 2;
            }
            assert_eq!(peer.delivery.tracking(), (0, 1));
        }
        let before = sent.lock().unwrap().len();
        deliver(&mut peer, original(1), 1, 1);
        deliver(&mut peer, projection(1, 1, 1, ProjectionKind::Reply), 1, 2);
        deliver(
            &mut peer,
            projection(1, 1000, 1, ProjectionKind::Reply),
            1,
            row + 1,
        );
        assert_eq!(sent.lock().unwrap().len(), before + 1);
        assert_eq!(peer.delivery.tracking(), (0, 1));
    }

    #[test]
    fn reconnect_replays_once_while_an_existing_peer_waits_for_the_live_original() {
        let message = original(1);
        let progress = projection(1, 10, 0, ProjectionKind::Progress);
        let reply = projection(1, 10, 1, ProjectionKind::Reply);
        let current = Update::Current { display: None };
        let (mut existing, first) = connected(1, Vec::new(), false);
        let (mut reconnected, second) = connected(
            2,
            vec![
                message.clone(),
                progress.clone(),
                current.clone(),
                Update::Ready,
            ],
            false,
        );
        for update in [&progress, &reply] {
            broadcast(&mut existing, update);
            broadcast(&mut reconnected, update);
        }
        reconnected.flush(None).unwrap();
        assert_frames(&first, &[]);
        assert_frames(
            &second,
            &[&message, &progress, &current, &Update::Ready, &reply],
        );
        for update in [&message, &progress, &reply] {
            broadcast(&mut existing, update);
            broadcast(&mut reconnected, update);
        }
        assert_frames(&first, &[&message, &reply]);
        assert_frames(
            &second,
            &[&message, &progress, &current, &Update::Ready, &reply],
        );
    }

    struct Upgrade(Option<Box<dyn WebSocket>>);
    impl Responder for Upgrade {
        fn respond(&mut self, _: &iface_http::ResponseHead, _: &[u8]) -> Result<(), Error> {
            panic!("expected a WebSocket upgrade")
        }
        fn upgrade(&mut self, _: Option<&str>) -> Result<Box<dyn WebSocket>, Error> {
            self.0.take().ok_or(Error::Closed)
        }
    }

    #[derive(Default)]
    struct Server(Mutex<VecDeque<Box<dyn Responder>>>);
    impl HttpServer for Server {
        fn accept(&self) -> Result<Option<iface_http::Incoming>, Error> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .map(|responder| iface_http::Incoming {
                    request: iface_http::Request {
                        method: "GET".into(),
                        target: crate::http::SOCKET_PATH.into(),
                        headers: vec![
                            ("host".into(), b"localhost".to_vec()),
                            ("upgrade".into(), b"websocket".to_vec()),
                        ],
                        body: Vec::new(),
                    },
                    responder,
                }))
        }
    }

    impl Server {
        fn connect(&self, busy_attempt: Option<usize>) -> Attempts {
            let attempts = Attempts::default();
            self.0
                .lock()
                .unwrap()
                .push_back(Box::new(Upgrade(Some(Box::new(RecordingSocket {
                    attempts: attempts.clone(),
                    busy_attempt,
                })))));
            attempts
        }
    }

    #[test]
    fn failed_connection_snapshot_keeps_the_original_browser_subscribed() {
        use iface_display::{ConversationOutputs, Conversations};
        let records = crate::records::mounted_records();
        let chat = records.create_conversation().unwrap();
        let msg = records.message(&chat, "hello").unwrap();
        let server = Arc::new(Server::default());
        let healthy = server.connect(None);
        let mut gateway = Gateway::new(server.clone(), records.clone(), chat.clone());
        gateway.poll_commands(&mut |_| unreachable!()).unwrap();
        assert_eq!(gateway.read_waiters().count(), 1);
        // A second upgrade now observes a missing chat at snapshot acquisition.
        records.objects.delete(&chat).unwrap();
        let failed = server.connect(None);
        gateway.poll_commands(&mut |_| unreachable!()).unwrap();
        assert_eq!(gateway.peer_errors(), 1);
        assert_eq!(gateway.read_waiters().count(), 1);
        assert!(failed.lock().unwrap().is_empty());

        let projection = projection(msg.random, 10, 1, ProjectionKind::Reply);
        gateway.broadcast(&projection).unwrap();
        assert_frames(
            &healthy,
            &[
                &Update::Original {
                    message: msg,
                    text: "hello".into(),
                },
                &Update::Current { display: None },
                &Update::Ready,
                &projection,
            ],
        );
    }

    #[test]
    fn a_started_projection_is_retried_verbatim_and_only_unsent_revisions_coalesce() {
        let sent = Attempts::default();
        let socket = RecordingSocket {
            attempts: sent.clone(),
            busy_attempt: Some(2),
        };
        let mut peer = Browser::connected(Default::default(), 1, Box::new(socket), None);
        let msg = original(1);
        let progress = projection(1, 9, 1, ProjectionKind::Progress);
        let other = projection(1, 10, 1, ProjectionKind::Reply);
        let reply = projection(1, 9, 200, ProjectionKind::Reply);
        broadcast(&mut peer, &msg);
        broadcast(&mut peer, &progress);
        for version in 2..200 {
            broadcast(
                &mut peer,
                &projection(1, 9, version, ProjectionKind::Progress),
            );
            assert!(peer.delivery.queued_bytes() < 1024);
        }
        broadcast(&mut peer, &other);
        broadcast(&mut peer, &reply);
        peer.flush(None).unwrap();
        assert_frames(&sent, &[&msg, &progress, &progress, &other, &reply]);
        assert_eq!(peer.delivery.queued_bytes(), 0);
    }

    #[test]
    fn overflowing_a_slow_socket_keeps_the_other_peer_and_reconnect_streams_the_snapshot() {
        use iface_display::ConversationOutputs;
        let records = crate::records::mounted_records();
        let chat = records.create_conversation().unwrap();
        let server = Arc::new(Server::default());
        let slow = server.connect(Some(1));
        let healthy = server.connect(None);
        let mut gateway = Gateway::new(server.clone(), records, chat);
        gateway.poll_commands(&mut |_| unreachable!()).unwrap();
        let history = || {
            (0..20).map(|n| {
                Ok(Update::Original {
                    message: id("message", n),
                    text: "x".repeat(64 * 1024),
                })
            })
        };
        for update in history() {
            gateway.broadcast(&update.unwrap()).unwrap();
            for entry in gateway.peers.values() {
                let Peer::Connected(peer) = entry else {
                    panic!("expected upgraded peer")
                };
                assert!(peer.delivery.queued_bytes() <= delivery::MAX_QUEUED_BYTES);
            }
        }
        assert_eq!(gateway.peer_errors(), 1);
        assert_eq!(gateway.read_waiters().count(), 1);
        assert_eq!(slow.lock().unwrap().len(), 1);
        assert_eq!(healthy.lock().unwrap().len(), 22);

        let sent = Attempts::default();
        let replay = history().chain([Ok(Update::Current { display: None }), Ok(Update::Ready)]);
        let socket = RecordingSocket {
            attempts: sent.clone(),
            busy_attempt: Some(1),
        };
        let mut reconnected = Browser::connected(
            Default::default(),
            3,
            Box::new(socket),
            Some(Box::new(replay.map(|u| test_frame(&u?)))),
        );
        assert_eq!(reconnected.flush(None), Err(Error::Busy));
        assert!(reconnected.delivery.queued_bytes() <= 66 * 1024);
        reconnected.flush(None).unwrap();
        assert!(reconnected.replay.is_some());
        while reconnected.replay.is_some() {
            reconnected.flush(None).unwrap();
        }
        let attempts = sent.lock().unwrap();
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(attempts[1..21], healthy.lock().unwrap()[2..]);
        assert_eq!(
            attempts.last(),
            Some(&Update::Ready.socket_message().unwrap())
        );
        assert_eq!(reconnected.delivery.queued_bytes(), 0);
    }

    #[test]
    fn replies_and_projections_waiting_for_originals_share_one_byte_budget() {
        let (mut peer, _) = connected(1, Vec::new(), false);
        let mut early = projection(7, 9, 1, ProjectionKind::Reply);
        let Update::Projection { text, .. } = &mut early else {
            unreachable!()
        };
        *text = "p".repeat(120 * 1024);
        broadcast(&mut peer, &early);
        let mut count = 0;
        loop {
            let before = peer.delivery.queued_bytes();
            let reply = Update::Result {
                request: count,
                values: vec![Value::Text("r".repeat(120 * 1024))],
            };
            match peer.reply(reply) {
                Ok(()) => count += 1,
                Err(Error::Closed) => {
                    assert_eq!(peer.delivery.queued_bytes(), before);
                    assert!(before <= delivery::MAX_QUEUED_BYTES);
                    break;
                }
                Err(error) => panic!("unexpected result {error:?}"),
            }
        }
        assert_eq!(count, 7);
    }
}
