use alloc::{boxed::Box, sync::Arc};
use iface_http::ExchangeObserver;
use iface_tcp::{Connection, Endpoint, TcpError};
use iface_tls::{Session, TlsError};

pub(super) fn transport(e: TlsError) -> TcpError {
    match e {
        TlsError::Busy => TcpError::Busy,
        TlsError::Transport(e) => e,
        TlsError::PeerClosed => TcpError::Closed,
        _ => TcpError::Io,
    }
}
pub(super) struct Secure {
    pub started: Option<u64>,
    pub peer: Endpoint,
    pub session: Box<dyn Session>,
    pub observer: Option<Arc<dyn ExchangeObserver>>,
}
impl Connection for Secure {
    fn notify_ready(&mut self, _: iface_tcp::Interest, wake: iface_tcp::ReadyWake) -> bool {
        self.session
            .notify_ready(self.session.busy_interest(), wake)
    }
    fn peer(&self) -> Endpoint {
        self.peer
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        // The final accepted plaintext can still have ciphertext queued. Flush
        // before waiting for a response on the same authenticated session.
        self.session.flush().map_err(transport)?;
        self.session.read(dst).map_err(transport)
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        if let Some(o) = &self.observer {
            let start = *self.started.get_or_insert_with(|| o.now_ns());
            self.session.handshake().map_err(transport)?;
            o.timing("http.handshake_ns", o.now_ns().saturating_sub(start), 0);
            o.tls_established();
            self.observer = None;
        }
        self.session.write(src).map_err(transport)
    }
    fn close(&mut self) -> Result<(), TcpError> {
        self.session.close().map_err(transport)
    }
}
