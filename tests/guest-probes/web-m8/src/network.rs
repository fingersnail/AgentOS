use crate::samples;
use agent_assembly::Registry;
use agent_base::carriers::Event;
use alloc::{boxed::Box, format, sync::Arc, vec::Vec};
use iface_platform::{BootConfig, Clock};
use iface_serial::SerialDevice;
use iface_tcp::{Connection, Endpoint, Interest, Tcp, TcpError};

fn wait(conn: &mut dyn Connection, interest: Interest, ready: &Arc<Event>) {
    let previous = ready.generation();
    let event = ready.clone();
    assert!(conn.notify_ready(
        interest,
        Box::new(move || {
            event.signal();
        })
    ));
    while ready.generation() == previous {
        ready.wait(previous);
    }
}

fn echo(conn: &mut dyn Connection, ready: &Arc<Event>, value: u8) {
    loop {
        match conn.write(&[value]) {
            Ok(1) => break,
            Err(TcpError::Busy) => wait(conn, Interest::Write, ready),
            other => panic!("echo send: {other:?}"),
        }
    }
    let mut reply = [0];
    loop {
        match conn.read(&mut reply) {
            Ok(1) if reply[0] == value => return,
            Err(TcpError::Busy) => wait(conn, Interest::Read, ready),
            other => panic!("echo receive: {other:?}, {reply:?}"),
        }
    }
}

pub(super) fn idle_connections(r: &Registry) {
    let cfg = r.require::<Arc<dyn BootConfig>>();
    let remote = Endpoint {
        address: cfg
            .get("M8_PEER_HOST")
            .unwrap()
            .parse::<core::net::Ipv4Addr>()
            .unwrap()
            .octets(),
        port: cfg.get("M8_PEER_PORT").unwrap().parse().unwrap(),
    };
    let tcp = r.require::<Arc<dyn Tcp>>();
    let clock = r.require::<Arc<dyn Clock>>();
    let cpu = *r.require::<fn() -> u32>();
    let count = samples::count(r);
    let mut frame = samples::Frame::new(r, 2, count);
    let mut active = tcp.connect(remote).unwrap();
    let ready = Arc::new(Event::new());
    wait(&mut *active, Interest::Write, &ready);
    let mut idle = Vec::with_capacity(1024);
    for field in [1, 0] {
        if field == 0 {
            for _ in 0..1024 {
                let mut conn = tcp.connect(remote).unwrap();
                wait(&mut *conn, Interest::Write, &ready);
                idle.push(conn);
            }
            // A TCP handshake may complete before the echo server accepts the
            // last connection. Synchronize outside the measured wire exchanges.
            if cfg.get("M8_ECHO_ACCEPT").as_deref() == Some("serial") {
                let nonce = cfg.get("M8_NONCE").unwrap();
                let serial = r.require::<Arc<dyn SerialDevice>>();
                serial
                    .write(format!("m8 peer-ready {nonce} m8-idle-connections\n").as_bytes())
                    .unwrap();
                let done = format!("m8 peer-done {nonce}");
                let mut line = Vec::new();
                loop {
                    match serial.try_read().unwrap() {
                        Some(b'\n' | b'\r') if line == done.as_bytes() => break,
                        Some(b'\n' | b'\r') => line.clear(),
                        Some(byte) if line.len() <= done.len() => line.push(byte),
                        Some(_) => {}
                        None => {
                            agent_base::carriers::yield_to_ready();
                        }
                    }
                }
            }
        }
        for i in 0..count {
            let start = clock.now_ns();
            echo(&mut *active, &ready, i as u8);
            frame.push(field, cpu(), clock.now_ns() - start);
        }
    }
    frame.finish();
}
