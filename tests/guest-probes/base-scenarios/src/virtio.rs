use crate::samples::{self, Clock};
use agent_assembly::Registry;
use agent_base::{
    carriers::Event,
    machine,
    virtio::{Kind, completion_counts},
};
use alloc::{boxed::Box, sync::Arc, vec};
use iface_block::ScratchDisk;
use iface_platform::BootConfig;
use iface_tcp::{Connection, Endpoint, Interest, Tcp, TcpError};

fn wait(socket: &mut dyn Connection, interest: Interest, event: &Arc<Event>) {
    let seen = event.generation();
    let ready = event.clone();
    assert!(socket.notify_ready(
        interest,
        Box::new(move || {
            ready.signal();
        })
    ));
    while event.generation() == seen {
        assert!(event.wait(seen));
    }
}

fn upload(socket: &mut dyn Connection, payload: &[u8], event: &Arc<Event>) {
    let mut pending = payload;
    while !pending.is_empty() {
        match socket.write(pending) {
            Ok(0) => panic!("upload socket closed on write"),
            Ok(n) => pending = &pending[n..],
            Err(TcpError::Busy) => wait(socket, Interest::Write, event),
            Err(error) => panic!("upload write {error:?}"),
        }
    }
    let mut ack = [0];
    loop {
        match socket.read(&mut ack) {
            Ok(1) if ack == [1] => return,
            Err(TcpError::Busy) => wait(socket, Interest::Read, event),
            other => panic!("unexpected upload ack {ack:?} ({other:?})"),
        }
    }
}

pub fn run(r: &Registry) {
    let config = r.require::<Arc<dyn BootConfig>>();
    let peer = Endpoint {
        address: config
            .get("M8_PEER_HOST")
            .unwrap()
            .parse::<core::net::Ipv4Addr>()
            .unwrap()
            .octets(),
        port: config.get("M8_PEER_PORT").unwrap().parse().unwrap(),
    };
    let mut socket = r
        .require::<Arc<dyn Tcp>>()
        .connect(peer)
        .expect("M8 upload connection");
    let disk = &r.require::<ScratchDisk>().0;
    let mut sector = vec![0; disk.block_size()];
    let mut payload = vec![0; 512 * 1024];
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte = (i ^ (i >> 8)) as u8;
    }
    let event = Arc::new(Event::new());
    let clock = Clock::calibrate();
    let net_start = completion_counts(Kind::Ethernet).0;
    let block_start = completion_counts(Kind::Block).0;
    samples::record(r, |rows| {
        for row in rows {
            let (_, net_before) = completion_counts(Kind::Ethernet);
            let (_, block_before) = completion_counts(Kind::Block);
            let elapsed = clock.measure(|| upload(&mut *socket, &payload, &event));
            // Exercise a real block completion outside the network interval.
            disk.read_blocks(0, &mut sector).expect("M8 scratch read");
            *row = [
                elapsed,
                completion_counts(Kind::Ethernet).1 - net_before,
                completion_counts(Kind::Block).1 - block_before,
            ];
        }
        let net_irqs = completion_counts(Kind::Ethernet).0 - net_start;
        let block_irqs = completion_counts(Kind::Block).0 - block_start;
        assert!(
            net_irqs > 0 && block_irqs > 0,
            "missing device interrupt delivery {net_irqs}/{block_irqs}"
        );
        machine::print(format_args!(
            "m8 completion interrupts net={net_irqs} block={block_irqs}\n"
        ));
    });
    socket.close().expect("M8 upload close");
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-virtio", run);
}
