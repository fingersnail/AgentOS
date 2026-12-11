use agent_assembly::Registry;
use agent_base::machine;
use alloc::sync::Arc;
use iface_net::NetworkDevice;
use iface_platform::Clock;
use iface_tcp::Tcp;
use iface_tls::Tls;

mod scale;
mod tcp;
mod tls;

pub(super) fn install(r: &mut Registry) {
    if r.get::<Arc<dyn NetworkDevice>>().is_some() {
        r.scenario("arp", arp);
    }
    if r.get::<Arc<dyn Tcp>>().is_some() {
        r.scenario("tcp-client", tcp::client);
        r.scenario("tcp-server", tcp::server);
        r.scenario("tcp-idle-reply", tcp::idle_reply);
        r.scenario("bench-connections", scale::run);
    }
    if r.get::<Arc<dyn Tls>>().is_some() {
        r.scenario("tls-client", tls::run);
        r.scenario("tls-proxy", tls::proxy::run);
    }
}

fn arp(registry: &Registry) {
    let net = registry.require::<Arc<dyn NetworkDevice>>();
    let clock = registry.require::<Arc<dyn Clock>>();
    let initial = net.generation();
    let mac = net.mac_address();
    let mut request = [0; 42];
    request[..6].fill(0xff);
    request[6..12].copy_from_slice(&mac);
    request[12..22].copy_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
    request[22..28].copy_from_slice(&mac);
    request[28..32].copy_from_slice(&[10, 0, 2, 15]);
    request[38..42].copy_from_slice(&[10, 0, 2, 2]);
    net.transmit(&request).unwrap();
    let deadline = clock.now_ns() + 2_000_000_000;
    let mut frame = alloc::vec![0; net.mtu() + 14];
    loop {
        assert!(clock.now_ns() < deadline, "ARP reply or INTx missing");
        if net.generation() != initial
            && net.receive(&mut frame).unwrap().is_some_and(|n| n >= 42)
            && frame[12..22] == [8, 6, 0, 1, 8, 0, 6, 4, 0, 2]
            && frame[28..32] == [10, 0, 2, 2]
            && frame[32..38] == mac
            && frame[38..42] == [10, 0, 2, 15]
        {
            machine::print(format_args!(
                "arp: 10.0.2.2 at {:02x?}, irq={}\narp: ok\n",
                &frame[22..28],
                net.generation() - initial
            ));
            return;
        }
    }
}
