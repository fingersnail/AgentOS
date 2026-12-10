use alloc::collections::BTreeMap;
use iface_tcp::TcpError;

pub(super) fn socket_limit(setting: Option<&str>, memory: Option<u64>) -> Result<usize, TcpError> {
    if let Some(value) = setting {
        return value
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=65535).contains(n))
            .ok_or(TcpError::InvalidEndpoint);
    }
    Ok((memory.unwrap_or(0) / (256 * 1024)).clamp(128, 16384) as usize)
}

const FIRST: u16 = 49152;
pub(super) struct Capacity {
    pub live: usize,
    limit: usize,
    next: u16,
    ports: BTreeMap<u16, usize>,
}
impl Capacity {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            live: 0,
            limit,
            next: FIRST,
            ports: BTreeMap::new(),
        }
    }
    pub(super) fn check(&self, count: usize) -> Result<(), TcpError> {
        if count <= self.limit - self.live {
            Ok(())
        } else {
            Err(TcpError::Exhausted)
        }
    }
    pub(super) fn occupied(&self, port: u16) -> bool {
        self.ports.contains_key(&port)
    }
    pub(super) fn ephemeral(&mut self) -> Result<u16, TcpError> {
        self.check(1)?;
        for _ in FIRST..=u16::MAX {
            let port = self.next;
            self.next = self.next.checked_add(1).unwrap_or(FIRST);
            if !self.occupied(port) {
                return Ok(port);
            }
        }
        Err(TcpError::Exhausted)
    }
    pub(super) fn add(&mut self, port: u16, count: usize) {
        *self.ports.entry(port).or_default() += count;
        self.live += count;
    }
    pub(super) fn remove(&mut self, port: u16) {
        self.live -= 1;
        self.release_port(port);
    }
    pub(super) fn hold_port(&mut self, port: u16) {
        *self.ports.entry(port).or_default() += 1;
    }
    pub(super) fn release_port(&mut self, port: u16) {
        let refs = self.ports.get_mut(&port).expect("registered TCP port");
        *refs -= 1;
        if *refs == 0 {
            self.ports.remove(&port);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_follows_memory_and_explicit_settings() {
        assert_eq!(socket_limit(None, None), Ok(128));
        assert_eq!(socket_limit(None, Some(1 << 30)), Ok(4096));
        assert_eq!(socket_limit(None, Some(32 << 30)), Ok(16384));
        assert_eq!(socket_limit(Some("8192"), Some(256 << 20)), Ok(8192));
        for value in ["0", "-1", "65536", "off"] {
            assert!(socket_limit(Some(value), None).is_err());
        }
    }
    #[test]
    fn closing_and_listener_sockets_retain_the_port_until_the_last_release() {
        let mut c = Capacity::new(3);
        c.add(FIRST, 2);
        let port = c.ephemeral().unwrap();
        assert_eq!(port, FIRST + 1);
        c.add(port, 1);
        assert_eq!(c.ephemeral(), Err(TcpError::Exhausted));
        c.remove(FIRST);
        assert!(c.occupied(FIRST));
        c.remove(FIRST);
        assert!(!c.occupied(FIRST));
        c.next = u16::MAX;
        assert_eq!(c.ephemeral(), Ok(u16::MAX));
        assert_eq!(c.ephemeral(), Ok(FIRST));
    }
}
