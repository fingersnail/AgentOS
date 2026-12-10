use crate::client::{IdleSockets, TcpClient};
use crate::server::{ServerLimits, ServerState, TcpServer};
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::sync::Arc;
use iface_http::{HttpClient, HttpServer};
use iface_platform::Clock;
use iface_tcp::{Endpoint, Tcp};

pub fn install(registry: &mut Registry) {
    if let Some(tcp) = registry.get::<Arc<dyn Tcp>>().cloned() {
        let mut client = TcpClient::new(tcp.clone(), ThreadLock::new(IdleSockets::default()))
            .with_resolver(
                Endpoint {
                    address: [10, 0, 2, 3],
                    port: 53,
                },
                Arc::clone(registry.require()),
                Arc::clone(registry.require()),
            );
        if let Some(tls) = registry.get::<Arc<dyn iface_tls::Tls>>() {
            client = client.with_tls(tls.clone());
        }
        registry.provide::<Arc<dyn HttpClient>>(Arc::new(client));
        registry.provide::<Arc<dyn HttpServer>>(Arc::new(TcpServer::with_limits(
            tcp,
            Endpoint {
                address: [0; 4],
                port: 8080,
            },
            ServerLimits::from_boot(
                registry
                    .get::<Arc<dyn iface_platform::BootConfig>>()
                    .map(Arc::as_ref),
            ),
            Some(registry.require::<Arc<dyn Clock>>().clone()),
            ThreadLock::new(ServerState::default()),
        )));
    }
}
