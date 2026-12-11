use agent_assembly::Registry;
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
use iface_http::{
    Error, HttpClient, HttpServer, Incoming, Request, ResponseHead, ResponsePart, SocketMessage,
    WebSocket,
};
use iface_platform::Clock;
use iface_serial::SerialDevice;

pub(super) fn install(registry: &mut Registry) {
    registry.scenario("net-model-http", model_http);
    registry.scenario("net-http-ws", http_ws);
}

fn http_ws(registry: &Registry) {
    let server = registry.require::<Arc<dyn HttpServer>>();
    let serial = registry.require::<Arc<dyn SerialDevice>>();
    let mut replies = VecDeque::<Incoming>::new();
    let mut peers = VecDeque::<(Box<dyn WebSocket>, Option<SocketMessage>)>::new();
    let head = ResponseHead {
        status: 200,
        headers: vec![("Content-Type".into(), b"text/plain".to_vec())],
    };
    if let Some(incoming) = server.accept().expect("listen on TCP 8080") {
        replies.push_back(incoming);
    }
    serial.write(b"net-http-ws: ready\n").unwrap();
    let mut command = Vec::new();
    loop {
        if let Some(incoming) = server.accept().expect("accept HTTP") {
            replies.push_back(incoming);
        }
        if let Some(mut r) = replies.pop_front() {
            let reply = if r.request.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("Upgrade") && v.eq_ignore_ascii_case(b"websocket")
            }) {
                r.responder
                    .upgrade(None)
                    .map(|ws| peers.push_back((ws, None)))
            } else {
                r.responder.respond(&head, b"agent-os HTTP echo\n")
            };
            if reply == Err(Error::Busy) {
                replies.push_back(r);
            }
        }
        if let Some((mut ws, mut pending)) = peers.pop_front() {
            let step = (|| {
                if pending.is_none() {
                    pending = ws.receive()?;
                }
                if let Some(message) = &pending {
                    if matches!(message, SocketMessage::Close { .. }) {
                        return Err(Error::Closed);
                    }
                    ws.send(message)?;
                    pending = None;
                }
                Ok(())
            })();
            if matches!(step, Ok(()) | Err(Error::Busy)) {
                peers.push_back((ws, pending));
            }
        }
        if let Some(b) = serial.try_read().expect("serial input") {
            if matches!(b, b'\r' | b'\n') {
                if command == b"quit" {
                    break;
                }
                command.clear();
            } else if command.len() < 16 {
                command.push(b);
            }
        }
        agent_base::carriers::yield_now();
    }
    serial.write(b"net-http-ws: ok\n").unwrap();
}

fn model_http(registry: &Registry) {
    let client = registry.require::<Arc<dyn HttpClient>>();
    let serial = registry.require::<Arc<dyn SerialDevice>>();
    let clock = registry.require::<Arc<dyn Clock>>();
    let mut stream = client.start(Request {
        method: "POST".into(),
        target: "http://10.0.2.2:18081/v1/chat/completions".into(),
        headers: vec![("Content-Type".into(), b"application/json".to_vec())],
        body: br#"{"model":"mock","messages":[{"role":"user","content":"hello"}],"stream":true,"stream_options":{"include_usage":true}}"#.to_vec(),
    }, Default::default()).expect("start HTTP model request");
    let deadline = clock.now_ns().saturating_add(10_000_000_000);
    loop {
        assert!(clock.now_ns() < deadline, "model HTTP response timed out");
        match stream.poll().expect("HTTP response stream") {
            Some(ResponsePart::Head(head)) => assert_eq!(head.status, 200),
            Some(ResponsePart::Body(bytes)) => serial.write(&bytes).unwrap(),
            Some(ResponsePart::End) => break,
            None => core::hint::spin_loop(),
        }
    }
    serial.write(b"\nnet-model-http: ok\n").unwrap();
}
