use agent_base::sync::ThreadLock;
use alloc::collections::VecDeque;
use core::fmt;
use iface_platform::Locked;
use rustls::{
    NamedGroup,
    client::{ClientSessionStore, Tls12ClientSessionValue, Tls13ClientSessionValue},
    pki_types::ServerName,
};

/// Owned by one client configuration, including that configuration's trust roots.
pub(super) struct Tickets(ThreadLock<VecDeque<(ServerName<'static>, Tls13ClientSessionValue)>>);
impl Tickets {
    pub(super) fn new() -> Self {
        Self(ThreadLock::new(VecDeque::new()))
    }
}
impl fmt::Debug for Tickets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TLS ticket cache")
    }
}
impl ClientSessionStore for Tickets {
    // This configuration offers one key exchange group and only TLS 1.3.
    fn set_kx_hint(&self, _: ServerName<'static>, _: NamedGroup) {}
    fn kx_hint(&self, _: &ServerName<'_>) -> Option<NamedGroup> {
        None
    }
    fn set_tls12_session(&self, _: ServerName<'static>, _: Tls12ClientSessionValue) {}
    fn tls12_session(&self, _: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        None
    }
    fn remove_tls12_session(&self, _: &ServerName<'static>) {}
    fn insert_tls13_ticket(&self, name: ServerName<'static>, ticket: Tls13ClientSessionValue) {
        self.0.with(|q| {
            if q.iter().filter(|(s, _)| *s == name).count() >= 8 {
                let index = q.iter().position(|(s, _)| *s == name).unwrap();
                q.remove(index);
            }
            if q.len() == 32 {
                q.pop_front();
            }
            q.push_back((name, ticket));
        });
    }
    fn take_tls13_ticket(&self, name: &ServerName<'static>) -> Option<Tls13ClientSessionValue> {
        self.0.with(|q| {
            let index = q.iter().rposition(|(s, _)| s == name)?;
            q.remove(index).map(|(_, ticket)| ticket)
        })
    }
}
