#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

#[cfg(any(target_os = "none", test))]
mod buffers;
#[cfg(any(target_os = "none", test))]
mod capacity;
#[cfg(any(target_os = "none", test))]
mod link;
#[cfg(any(target_os = "none", test))]
mod sockets;

#[cfg(target_os = "none")]
pub fn install(r: &mut agent_assembly::Registry) {
    use alloc::sync::Arc;
    use iface_net::NetworkDevice;
    use iface_platform::{BootConfig, Clock, Entropy, MemoryAccounting};
    use iface_tcp::Tcp;
    let Some(device) = r.get::<Arc<dyn NetworkDevice>>() else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    if r.require::<Arc<dyn BootConfig>>().get("NET_WAITER_TRACE") == Some("1") {
        buffers::enable_waiter_trace();
    }
    let device = device.clone();
    #[cfg(feature = "diagnostics")]
    let device = link::loss::configured(
        device,
        r.require::<Arc<dyn BootConfig>>()
            .get("netstack.drop_every"),
    );
    let stack = sockets::Service::new(
        device,
        r.require::<Arc<dyn Clock>>().clone(),
        r.require::<Arc<dyn Entropy>>().as_ref(),
        capacity::socket_limit(
            r.require::<Arc<dyn BootConfig>>()
                .get("TCP_MAX_CONNECTIONS"),
            r.require::<Arc<dyn MemoryAccounting>>().capacity_bytes(),
        )
        .expect("TCP_MAX_CONNECTIONS must be between 1 and 65535"),
    );
    sockets::activate(stack.clone());
    r.provide::<Arc<dyn iface_tcp::TcpStatus>>(stack.clone());
    r.provide::<Arc<dyn Tcp>>(Arc::new(sockets::TcpService(stack)));
}
