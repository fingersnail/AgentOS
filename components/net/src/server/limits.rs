use super::{Arc, AtomicUsize, Ordering, Peer};
use iface_platform::{BootConfig, Clock};

#[derive(Clone, Copy)]
pub struct ServerLimits {
    /// Incoming connections queued by the TCP listener.
    pub listen_backlog: usize,
    /// HTTP peers being read, replied to, or retained for a subsequent request.
    pub http_connections: usize,
    /// Includes upgrades whose 101 response has yet to finish writing.
    pub websocket_connections: usize,
    /// Starts after a persistent response with no pipelined bytes.
    pub keep_alive_idle_ms: u64,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            listen_backlog: 12,
            http_connections: 12,
            websocket_connections: 1024,
            keep_alive_idle_ms: 30_000,
        }
    }
}

impl ServerLimits {
    pub fn from_boot(config: Option<&dyn BootConfig>) -> Self {
        let mut limits = Self::default();
        let Some(config) = config else { return limits };
        let count = |name, fallback| {
            config
                .get(name)
                .and_then(|v| v.parse().ok())
                .unwrap_or(fallback)
        };
        limits.listen_backlog = count("HTTP_LISTEN_BACKLOG", limits.listen_backlog).max(1);
        limits.http_connections = count("HTTP_MAX_CONNECTIONS", limits.http_connections).max(1);
        limits.websocket_connections = count("HTTP_MAX_WEBSOCKETS", limits.websocket_connections);
        if let Some(ms) = config
            .get("HTTP_KEEP_ALIVE_MS")
            .and_then(|v| v.parse().ok())
        {
            limits.keep_alive_idle_ms = ms;
        }
        limits
    }
}

pub(super) struct Admission {
    pub limits: ServerLimits,
    pub clock: Option<Arc<dyn Clock>>,
    websockets: Arc<AtomicUsize>,
}

impl Admission {
    pub fn new(limits: ServerLimits, clock: Option<Arc<dyn Clock>>) -> Self {
        Self {
            limits,
            clock,
            websockets: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn idle_deadline(&self) -> Option<u64> {
        self.clock.as_ref().map(|clock| {
            clock
                .now_ns()
                .saturating_add(self.limits.keep_alive_idle_ms.saturating_mul(1_000_000))
        })
    }

    pub fn upgrade(&self, peer: &mut Peer) -> bool {
        let limit = self.limits.websocket_connections;
        if self
            .websockets
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < limit).then(|| count + 1)
            })
            .is_err()
        {
            return false;
        }
        let http = core::mem::replace(&mut peer.count, self.websockets.clone());
        http.fetch_sub(1, Ordering::AcqRel);
        (peer.released)();
        true
    }
}
