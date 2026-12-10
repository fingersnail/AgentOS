use super::*;
use vfs::unix::Right;

const CMSG_HEADER: usize = 16;
const MAX_RIGHTS: usize = 253;
const CMSG_CLOEXEC: u64 = 0x40000000;
const DONTWAIT: u64 = 0x40;
const NOSIGNAL: u64 = 0x4000;
const CTRUNC: u64 = 8;

fn field(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

struct Message {
    iov: u64,
    count: u64,
    control: u64,
    space: usize,
    named: bool,
}

impl Process {
    fn message_header(&self, addr: u64) -> Sys<Message> {
        let mut header = [0; 56];
        self.fetch(addr, &mut header)?;
        Ok(Message {
            iov: field(&header, 16),
            count: field(&header, 24),
            control: field(&header, 32),
            space: field(&header, 40) as usize,
            named: field(&header, 0) != 0 && header[8..12] != [0; 4],
        })
    }

    fn ancillary(&self, message: &Message) -> Sys<Vec<Right>> {
        if message.space == 0 {
            return Ok(Vec::new());
        }
        if message.space > IO_CHUNK {
            return Err(105);
        }
        let mut buffer = vec![0; message.space];
        self.fetch(message.control, &mut buffer)?;
        let mut data = buffer.as_slice();
        let mut numbers = Vec::new();
        while data.len() >= CMSG_HEADER {
            let size = field(data, 0) as usize;
            if !(CMSG_HEADER..=data.len()).contains(&size) {
                return Err(22);
            }
            if data[8..12] == 1i32.to_le_bytes() {
                if data[12..16] != 1i32.to_le_bytes() {
                    return Err(22);
                }
                let fds = data[16..size].chunks_exact(4);
                if fds.len() + numbers.len() > MAX_RIGHTS {
                    return Err(22);
                }
                numbers.extend(fds.map(|n| i32::from_le_bytes(n.try_into().unwrap())));
            }
            data = data.get(size.next_multiple_of(8)..).unwrap_or_default();
        }
        self.files.with(|files| {
            numbers
                .into_iter()
                .map(|n| Ok(Right::new(files.description(n)?)))
                .collect()
        })
    }

    pub(super) fn socket_message(&self, send: bool, fd: i32, addr: u64, flags: u64) -> Sys<i64> {
        let description = self.files.with(|files| files.description(fd))?;
        let (socket, nonblock) = description.with(|f| f.socket())?;
        let allowed = DONTWAIT | if send { NOSIGNAL } else { CMSG_CLOEXEC };
        if flags & !allowed != 0 {
            return Err(95);
        }
        let msg = self.message_header(addr)?;
        if send && msg.named {
            return Err(106);
        }
        if msg.count > 1024 {
            return Err(90);
        }
        let (vectors, total) = self.vectors(msg.iov, msg.count)?;
        let nonblock = nonblock || flags & DONTWAIT != 0;
        let mut buffer = vec![0; total.min(IO_CHUNK as u64) as usize];
        if send {
            let rights = self.ancillary(&msg)?;
            let mut left = buffer.as_mut_slice();
            for (ptr, size) in vectors {
                if left.is_empty() {
                    break;
                }
                let n = left.len().min(size as usize);
                self.fetch(ptr, &mut left[..n])?;
                left = &mut left[n..];
            }
            return socket
                .send(&buffer, rights, nonblock, &self.wake)
                .map(|n| n as i64);
        }
        let (n, rights) = socket.receive(&mut buffer, nonblock, &self.wake)?;
        let mut data = &buffer[..n];
        for (ptr, size) in vectors {
            if data.is_empty() {
                break;
            }
            let copy = data.len().min(size as usize);
            self.store(ptr, &data[..copy])?;
            data = &data[copy..];
        }
        let count = rights.len();
        let capacity = msg.space.saturating_sub(CMSG_HEADER) / 4;
        let cloexec = flags & CMSG_CLOEXEC != 0;
        self.files.with(|files| {
            files.receive_rights(rights, capacity, cloexec, |fds| {
                let bytes = if fds.is_empty() {
                    0
                } else {
                    let size = CMSG_HEADER + fds.len() * 4;
                    let used = size.next_multiple_of(8).min(msg.space);
                    let mut cmsg = vec![0; used];
                    cmsg[..8].copy_from_slice(&(size as u64).to_le_bytes());
                    cmsg[8..12].copy_from_slice(&1i32.to_le_bytes());
                    cmsg[12..16].copy_from_slice(&1i32.to_le_bytes());
                    for (dest, fd) in cmsg[CMSG_HEADER..size].chunks_exact_mut(4).zip(fds) {
                        dest.copy_from_slice(&fd.to_le_bytes());
                    }
                    self.store(msg.control, &cmsg)?;
                    used
                };
                let out_flags = (flags & CMSG_CLOEXEC) | if fds.len() < count { CTRUNC } else { 0 };
                self.store(addr.checked_add(8).ok_or(14)?, &0u32.to_le_bytes())?;
                self.store(
                    addr.checked_add(40).ok_or(14)?,
                    &(bytes as u64).to_le_bytes(),
                )?;
                self.store(
                    addr.checked_add(48).ok_or(14)?,
                    &(out_flags as u32).to_le_bytes(),
                )
            })
        })?;
        Ok(n as i64)
    }
}
