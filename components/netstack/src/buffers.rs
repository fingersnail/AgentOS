use crate::link::SocketPass;
use alloc::vec::Vec;
use core::mem;
use iface_tcp::{Interest, ReadyWake, TcpError};
use smoltcp::socket::tcp::{self, State};

#[cfg(all(feature = "diagnostics", target_os = "none"))]
static TRACE_WAITERS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(all(feature = "diagnostics", target_os = "none"))]
pub(super) fn enable_waiter_trace() {
    TRACE_WAITERS.store(true, core::sync::atomic::Ordering::Release);
}

pub const RX_RING: usize = 64 * 1024;
pub const TX_RING: usize = 64 * 1024;

/// smoltcp owns each socket exclusively during a protocol pass. Swapping the
/// socket moves its ring descriptors while the bytes stay in their allocation.
pub struct Channel {
    pub socket: tcp::Socket<'static>,
    leased: bool,
    established: bool,
    closing: bool,
    failure: Option<TcpError>,
    waiters: Vec<(Interest, ReadyWake)>,
    #[cfg(all(feature = "diagnostics", target_os = "none"))]
    pub(super) registrations: Option<(u64, usize)>,
}

fn interested(interest: Interest, (read, write): (bool, bool)) -> bool {
    match interest {
        Interest::Read => read,
        Interest::Write => write,
        Interest::ReadOrWrite => read || write,
    }
}

impl Channel {
    pub fn attach(engine: &mut tcp::Socket<'static>) -> Self {
        let placeholder = tcp::Socket::new(
            tcp::SocketBuffer::new(Vec::new()),
            tcp::SocketBuffer::new(Vec::new()),
        );
        Self {
            established: matches!(engine.state(), State::Established | State::CloseWait),
            socket: mem::replace(engine, placeholder),
            leased: false,
            closing: false,
            failure: None,
            waiters: Vec::new(),
            #[cfg(all(feature = "diagnostics", target_os = "none"))]
            registrations: TRACE_WAITERS
                .load(core::sync::atomic::Ordering::Acquire)
                .then_some((0, 0)),
        }
    }

    pub fn lend(&mut self, engine: &mut tcp::Socket<'static>) {
        self.leased = true;
        mem::swap(&mut self.socket, engine);
    }

    pub(super) fn note_closed(&mut self, pass: SocketPass) {
        if !self.closing {
            self.failure.get_or_insert(match pass {
                SocketPass::Egress => TcpError::TimedOut,
                SocketPass::Ingress if self.established => TcpError::Reset,
                SocketPass::Ingress => TcpError::Refused,
            });
        }
    }

    pub fn receive_socket(
        &mut self,
        engine: &mut tcp::Socket<'static>,
        wakes: &mut Vec<ReadyWake>,
    ) {
        mem::swap(&mut self.socket, engine);
        self.leased = false;
        match self.socket.state() {
            State::Established | State::CloseWait => self.established = true,
            State::Closed => self.note_closed(SocketPass::Egress),
            _ => {}
        }
        if self.closing {
            self.socket.close();
        }
        self.take_wakes(wakes);
    }

    pub fn fail(&mut self, wakes: &mut Vec<ReadyWake>) {
        self.failure = Some(TcpError::Io);
        self.take_wakes(wakes);
    }

    fn readiness(&self) -> (bool, bool) {
        if self.closing || self.failure.is_some() {
            return (true, true);
        }
        if self.leased || !self.established {
            return (false, false);
        }
        (
            self.socket.can_recv() || !self.socket.may_recv(),
            self.socket.can_send() || !self.socket.may_send(),
        )
    }

    fn take_wakes(&mut self, out: &mut Vec<ReadyWake>) {
        let ready = self.readiness();
        out.extend(
            self.waiters
                .extract_if(.., |(interest, _)| interested(*interest, ready))
                .map(|(_, wake)| wake),
        );
    }

    pub fn register(
        &mut self,
        interest: Interest,
        wake: ReadyWake,
        connection: u64,
    ) -> (Option<ReadyWake>, [Option<ReadyWake>; 2]) {
        // A joint registration owns both directions and fires only once. When
        // replacing just one direction, preserve its claim on the other one.
        use Interest::{Read, ReadOrWrite, Write};
        let mut superseded = [None, None];
        let removed = self
            .waiters
            .extract_if(.., |(old, _)| match (*old, interest) {
                (ReadOrWrite, Read) => {
                    *old = Write;
                    false
                }
                (ReadOrWrite, Write) => {
                    *old = Read;
                    false
                }
                (_, ReadOrWrite) => true,
                _ => *old == interest,
            });
        for (slot, (_, wake)) in superseded.iter_mut().zip(removed) {
            *slot = Some(wake);
        }
        let immediate = if interested(interest, self.readiness()) {
            Some(wake)
        } else {
            self.waiters.push((interest, wake));
            None
        };
        #[cfg(all(feature = "diagnostics", target_os = "none"))]
        if let Some((count, peak)) = &mut self.registrations {
            *count += 1;
            *peak = (*peak).max(self.waiters.len());
        }
        agent_base::timing::mark(agent_base::timing::tracepoint::net::READ_WAITERS, self.waiters.len() as u64, connection);
        (immediate, superseded)
    }

    fn available(&self) -> Result<(), TcpError> {
        if let Some(e) = self.failure {
            return Err(e);
        }
        if self.leased || (!self.established && !self.closing) {
            return Err(TcpError::Busy);
        }
        Ok(())
    }

    pub fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        self.available()?;
        match self.socket.recv_slice(dst) {
            Ok(0) => Err(TcpError::Busy),
            Ok(n) => Ok(n),
            Err(tcp::RecvError::Finished) => Ok(0),
            Err(_) => Err(TcpError::Closed),
        }
    }

    pub fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        if self.closing {
            return Err(TcpError::Closed);
        }
        self.available()?;
        match self.socket.send_slice(src) {
            Ok(0) => Err(TcpError::Busy),
            Ok(n) => Ok(n),
            Err(_) => Err(TcpError::Closed),
        }
    }

    pub fn close(&mut self) -> Vec<ReadyWake> {
        self.closing = true;
        if !self.leased {
            self.socket.close();
        }
        let mut wakes = Vec::new();
        self.take_wakes(&mut wakes);
        wakes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, sync::Arc, vec};
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn successive_registrations_replace_only_the_overlapping_direction() {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 16]),
            tcp::SocketBuffer::new(vec![0; 16]),
        );
        let mut ch = Channel::attach(&mut socket);
        let writes = Arc::new(AtomicUsize::new(0));
        let write_sink = writes.clone();
        ch.register(
            Interest::ReadOrWrite,
            Box::new(move || {
                write_sink.fetch_add(1, Ordering::Relaxed);
            }),
            0,
        );
        let last = Arc::new(AtomicUsize::new(0));
        for n in 1..=10_000 {
            let counter = last.clone();
            let (now, retired) = ch.register(
                Interest::Read,
                Box::new(move || {
                    assert_eq!(counter.swap(n, Ordering::Relaxed), 0);
                }),
                0,
            );
            assert!(now.is_none());
            drop(retired);
            assert_eq!(Arc::strong_count(&last), 2);
            assert_eq!(ch.waiters.len(), 2);
        }
        for wake in ch.close() {
            wake();
        }
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        assert_eq!(last.load(Ordering::Relaxed), 10_000);
        assert!(ch.close().is_empty());
    }
}
