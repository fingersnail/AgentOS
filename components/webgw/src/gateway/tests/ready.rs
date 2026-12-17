use super::*;
use iface_display::ConversationOutputs;

#[derive(Default)]
struct SocketState {
    blocked: bool,
    receives: usize,
    registrations: usize,
    wake: Option<ReadyWake>,
    input: Option<SocketMessage>,
    output: Vec<SocketMessage>,
}

#[derive(Clone, Default)]
struct Socket(Arc<Mutex<SocketState>>);

impl WebSocket for Socket {
    fn receive(&mut self) -> Result<Option<SocketMessage>, Error> {
        let mut state = self.0.lock().unwrap();
        state.receives += 1;
        Ok(state.input.take())
    }

    fn send(&mut self, msg: &SocketMessage) -> Result<(), Error> {
        let mut state = self.0.lock().unwrap();
        if state.blocked {
            return Err(Error::Busy);
        }
        state.output.push(msg.clone());
        Ok(())
    }

    fn notify_ready(&mut self, wake: ReadyWake) -> bool {
        let mut state = self.0.lock().unwrap();
        state.registrations += 1;
        state.wake = Some(wake);
        true
    }
}

impl Socket {
    fn counts(&self) -> (usize, usize) {
        let state = self.0.lock().unwrap();
        (state.receives, state.registrations)
    }

    fn connect(&self, server: &Server) {
        let socket = Box::new(self.clone()) as Box<dyn WebSocket>;
        server
            .0
            .lock()
            .unwrap()
            .push_back(Box::new(Upgrade(Some(socket))));
    }
}

// Keep an HTTP upgrade blocked until its own write notification arrives.
struct DelayedUpgrade(Socket);

impl Responder for DelayedUpgrade {
    fn respond(&mut self, _: &iface_http::ResponseHead, _: &[u8]) -> Result<(), Error> {
        unreachable!()
    }

    fn upgrade(&mut self, _: Option<&str>) -> Result<Box<dyn WebSocket>, Error> {
        let mut state = self.0.0.lock().unwrap();
        state.receives += 1;
        if state.receives == 1 {
            Err(Error::Busy)
        } else {
            Ok(Box::new(Socket::default()))
        }
    }

    fn notify_ready(&mut self, wake: ReadyWake) -> bool {
        self.0.notify_ready(wake)
    }
}

#[test]
fn socket_command_reply_and_upgrade_wake_only_their_owner() {
    let records = crate::records::mounted_records();
    let chat = records.create_conversation().unwrap();
    let server = Arc::new(Server::default());
    let idle = Socket::default();
    let active = Socket::default();
    let upgrade = Socket::default();
    idle.connect(&server);
    server
        .0
        .lock()
        .unwrap()
        .push_back(Box::new(DelayedUpgrade(upgrade.clone())));
    active.connect(&server);
    let mut gateway = Gateway::new(server, records, chat);
    let wakes = Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let observed = wakes.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        observed.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    });
    gateway.poll_commands(&mut |_| unreachable!()).unwrap();
    gateway.notify_ready(wake.clone());
    gateway.poll_commands(&mut |_| unreachable!()).unwrap();
    gateway.notify_ready(wake.clone());
    assert_eq!(idle.counts(), (1, 1));
    assert_eq!(active.counts(), (1, 1));
    assert_eq!(upgrade.counts(), (1, 1));

    let read_ready = {
        let mut state = active.0.lock().unwrap();
        state.input = Some(SocketMessage::Text(
            r#"{"request":21,"command":{"type":"message","text":"hello"}}"#.into(),
        ));
        state.wake.take().unwrap()
    };
    read_ready();
    let pending = web_agent_services::pending_reply();
    gateway
        .poll_commands(&mut |_| Ok(BrowserReply::Pending(pending.clone())))
        .unwrap();
    gateway.notify_ready(wake.clone());
    assert_eq!(active.counts(), (3, 2));
    pending.complete(Ok(vec![]));
    assert_eq!(wakes.load(core::sync::atomic::Ordering::Relaxed), 2);
    gateway.collect_ready().unwrap();
    gateway.poll_commands(&mut |_| unreachable!()).unwrap();
    gateway.notify_ready(wake);
    assert_eq!(active.counts(), (4, 3));
    let reply = Update::Result {
        request: 21,
        values: vec![],
    };
    assert_eq!(
        active.0.lock().unwrap().output.last(),
        Some(&reply.socket_message().unwrap())
    );
    assert_eq!(idle.counts(), (1, 1));
    assert_eq!(upgrade.counts(), (1, 1));

    let writable = upgrade.0.lock().unwrap().wake.take().unwrap();
    writable();
    gateway.poll_commands(&mut |_| unreachable!()).unwrap();
    assert_eq!(upgrade.counts(), (2, 1));
    assert_eq!(gateway.read_waiters().count(), 3);
    assert_eq!(active.counts(), (4, 3));
}

#[test]
fn stalled_browser_at_64_does_not_block_live_delivery_or_snapshot_recovery() {
    use core::sync::atomic::{AtomicBool, Ordering};
    use iface_display::{ConversationRecords, Conversations};
    let (records, chat, pending) = crate::records::pending_replies(128);
    let server = Arc::new(Server::default());
    let mut gateway = Gateway::new(server.clone(), records.clone(), chat.clone());
    let fast = Socket::default();
    let slow = Socket::default();
    let recovering = Socket::default();
    fast.connect(&server);
    slow.connect(&server);
    let drain = |gateway: &mut Gateway| {
        let ready = Arc::new(AtomicBool::new(false));
        for _ in 0..80 {
            gateway.poll_commands(&mut |_| unreachable!()).unwrap();
            let flag = ready.clone();
            gateway.notify_ready(Arc::new(move || flag.store(true, Ordering::Release)));
            if !ready.swap(false, Ordering::AcqRel) {
                return;
            }
        }
        panic!("gateway did not become idle");
    };
    drain(&mut gateway);
    let initial = fast.0.lock().unwrap().output.len();
    assert_eq!(initial, 130);
    let mut replies = Vec::new();
    for (i, p) in pending.into_iter().enumerate() {
        if i == 64 {
            slow.0.lock().unwrap().blocked = true;
            recovering.connect(&server);
            gateway.poll_commands(&mut |_| unreachable!()).unwrap();
        }
        let update = Update::Projection {
            message: p.handoff.message.clone(),
            output: p.content.clone(),
            kind: p.kind.clone(),
            text: "reply".into(),
            displays: vec![],
        };
        assert!(records.project_version_once(p.clone()).unwrap());
        assert!(!records.project_version_once(p).unwrap());
        gateway.broadcast(&update).unwrap();
        replies.push(update.socket_message().unwrap());
    }
    drain(&mut gateway);
    assert_eq!(records.history(&chat).unwrap().len(), 128);
    assert_eq!(&fast.0.lock().unwrap().output[initial..], &replies);
    {
        let state = recovering.0.lock().unwrap();
        let recovered: Vec<_> = state
            .output
            .iter()
            .filter(|m| replies.contains(m))
            .cloned()
            .collect();
        assert_eq!(recovered, replies);
    }
    let writable = {
        let mut state = slow.0.lock().unwrap();
        assert_eq!(&state.output[initial..], &replies[..64]);
        state.blocked = false;
        state.wake.take().unwrap()
    };
    writable();
    drain(&mut gateway);
    assert_eq!(&slow.0.lock().unwrap().output[initial..], &replies);
    assert_eq!(gateway.peer_errors(), 0);
}
