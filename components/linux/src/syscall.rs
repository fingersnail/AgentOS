mod file_times;
mod pipe_write;
mod socket_message;
use vfs::FinalLink;
pub(super) use pipe_write::PipeWrite;
use super::*;
use iface_domain::{PAGE_SIZE, Protection, USER_TOP};
use iface_environment::{EnvironmentError, TargetKind};

pub(super) const GUEST_ID: u32 = 1000;
pub(super) const IO_CHUNK: usize = 64 * 1024;
// Linux limits one read/write family call to MAX_RW_COUNT.
pub(super) const MAX_RW: u64 = 0x7fff_f000;
pub(super) const FIRST_MAP: u64 = 0x2000_0000_0000;

macro_rules! syscall_names {
    ($($nr:pat => $name:literal),* $(,)?) => {
        pub(super) fn name(n: u64) -> Cow<'static, str> {
            match n { $($nr => Cow::Borrowed($name),)* _ => Cow::Owned(format!("unknown_{n}")) }
        }
        #[cfg(feature = "observations")]
        pub(super) fn duration_name(n: u64) -> &'static str {
            match n {
                $($nr => concat!("linux.profile.syscall.", $name),)*
                _ => iface_measure::names::register(&format!("linux.profile.syscall.unknown_{n}")),
            }
        }
    };
}
syscall_names! {
    0 => "read",
    1 => "write",
    2 => "open",
    3 => "close",
    4 => "stat",
    5 => "fstat",
    6 => "lstat",
    7 => "poll",
    15 => "rt_sigreturn",
    22 => "pipe",
    23 => "select",
    35 => "nanosleep",
    62 => "kill",
    80 => "chdir",
    130 => "rt_sigsuspend",
    230 => "clock_nanosleep",
    234 => "tgkill",
    270 => "pselect6",
    271 => "ppoll",
    292 => "dup3",
    293 => "pipe2",
    8 => "lseek",
    9 => "mmap",
    10 => "mprotect",
    11 => "munmap",
    12 => "brk",
    13 => "rt_sigaction",
    14 => "rt_sigprocmask",
    16 => "ioctl",
    17 => "pread64",
    18 => "pwrite64",
    26 => "msync",
    27 => "mincore",
    99 => "sysinfo",
    131 => "sigaltstack",
    132 => "utime",
    137 => "statfs",
    235 => "utimes",
    280 => "utimensat",
    332 => "statx",
    203 => "sched_setaffinity",
    204 => "sched_getaffinity",
    309 => "getcpu",
    221 => "fadvise64",
    74 => "fsync",
    75 => "fdatasync",
    76 => "truncate",
    77 => "ftruncate",
    19 => "readv",
    20 => "writev",
    21 => "access",
    24 => "sched_yield",
    28 => "madvise",
    32 => "dup",
    33 => "dup2",
    39 => "getpid",
    96 => "gettimeofday",
    40 => "sendfile",
    56 => "clone",
    57 => "fork",
    58 => "vfork",
    61 => "wait4",
    105 => "setuid",
    106 => "setgid",
    117 => "setresuid",
    119 => "setresgid",
    157 => "prctl",
    44 => "sendto",
    45 => "recvfrom",
    46 => "sendmsg",
    47 => "recvmsg",
    53 => "socketpair",
    82 => "rename",
    83 => "mkdir",
    84 => "rmdir",
    86 => "link",
    87 => "unlink",
    265 => "linkat",
    263 => "unlinkat",
    264 => "renameat",
    90 => "chmod",
    95 => "umask",
    91 => "fchmod",
    258 => "mkdirat",
    268 => "fchmodat",
    59 => "execve",
    60 => "exit",
    63 => "uname",
    72 => "fcntl",
    73 => "flock",
    79 => "getcwd",
    88 => "symlink",
    89 => "readlink",
    97 => "getrlimit",
    98 => "getrusage",
    102 => "getuid",
    104 => "getgid",
    107 => "geteuid",
    108 => "getegid",
    109 => "setpgid",
    110 => "getppid",
    115 => "getgroups",
    158 => "arch_prctl",
    186 => "gettid",
    194 => "listxattr",
    195 => "llistxattr",
    196 => "flistxattr",
    201 => "time",
    202 => "futex",
    435 => "clone3",
    436 => "close_range",
    217 => "getdents64",
    218 => "set_tid_address",
    228 => "clock_gettime",
    229 => "clock_getres",
    231 => "exit_group",
    257 => "openat",
    262 => "newfstatat",
    266 => "symlinkat",
    267 => "readlinkat",
    269 => "faccessat",
    273 => "set_robust_list",
    302 => "prlimit64",
    318 => "getrandom",
    334 => "rseq",
    CALL => "environment_call",
}

fn protection(flags: u64) -> Sys<Protection> {
    match flags {
        1 => Ok(Protection::Read),
        2 | 3 => Ok(Protection::ReadWrite),
        4 | 5 => Ok(Protection::ReadExecute),
        _ => Err(22),
    }
}
fn range(start: u64, len: u64) -> Sys<core::ops::Range<u64>> {
    if start % elf::PAGE != 0 || len == 0 {
        return Err(22);
    }
    let end = start
        .checked_add(elf::page_end(len).ok_or(22)?)
        .filter(|&v| v <= USER_TOP)
        .ok_or(22)?;
    Ok(start..end)
}
#[derive(Clone, Copy)]
enum NameEdit {
    Unlink,
    RemoveDir,
    Rename,
}

impl Process {
    pub(super) fn fetch(&self, addr: u64, out: &mut [u8]) -> Sys<()> {
        let _span = self.image.profile.span("linux.profile.phase.user.read");
        if out.is_empty() {
            return Ok(());
        }
        self.image
            .memory
            .with(|m| {
                m.prepare(
                    &*self.image.space,
                    addr,
                    out.len(),
                    iface_domain::Access::Read,
                )
            })
            .map_err(|_| 14)?;
        self.image
            .regions
            .with(|r| r.prepare(&*self.image.space, addr, out.len(), false))?;
        let _copy = self.image.gate.user();
        self.image.space.read_user(addr, out).map_err(|_| 14)
    }
    pub(super) fn store(&self, addr: u64, bytes: &[u8]) -> Sys<()> {
        let _span = self.image.profile.span("linux.profile.phase.user.write");
        if bytes.is_empty() {
            return Ok(());
        }
        self.image
            .memory
            .with(|m| {
                m.prepare(
                    &*self.image.space,
                    addr,
                    bytes.len(),
                    iface_domain::Access::Write,
                )
            })
            .map_err(|_| 14)?;
        self.image
            .regions
            .with(|r| r.prepare(&*self.image.space, addr, bytes.len(), true))?;
        let _copy = self.image.gate.user();
        self.image.space.write_user(addr, bytes).map_err(|_| 14)
    }
    fn store_file_read(&self, addr: u64, bytes: &[u8]) -> Sys<usize> {
        let first_page = PAGE_SIZE - addr as usize % PAGE_SIZE;
        match self.store(addr, bytes) {
            Ok(()) => return Ok(bytes.len()),
            Err(14) if bytes.len() > first_page => {}
            Err(error) => return Err(error),
        }
        // The bulk copy checks its whole range. A fault in a later page still
        // permits a short read through the last accessible byte.
        let mut copied = 0;
        while copied < bytes.len() {
            let address = addr.checked_add(copied as u64).ok_or(14)?;
            let n = (PAGE_SIZE - address as usize % PAGE_SIZE).min(bytes.len() - copied);
            if let Err(error) = self.store(address, &bytes[copied..copied + n]) {
                return if copied == 0 { Err(error) } else { Ok(copied) };
            }
            copied += n;
        }
        Ok(copied)
    }
    pub(super) fn word(&self, addr: u64) -> Sys<u64> {
        let mut b = [0; 8];
        self.fetch(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn string(&self, addr: u64) -> Sys<String> {
        String::from_utf8(self.string_bytes(addr)?).map_err(|_| 22)
    }

    fn string_bytes(&self, addr: u64) -> Sys<Vec<u8>> {
        self.terminated_bytes(addr, 4096, 36)
    }

    fn terminated_bytes(&self, mut addr: u64, limit: usize, too_long: i32) -> Sys<Vec<u8>> {
        let mut text = Vec::new();
        let mut buf = [0; 128];
        while text.len() < limit {
            let n = (PAGE_SIZE - addr as usize % PAGE_SIZE)
                .min(buf.len())
                .min(limit - text.len());
            self.fetch(addr, &mut buf[..n])?;
            let end = buf[..n].iter().position(|&b| b == 0);
            let count = end.unwrap_or(n);
            user_memory::try_reserve(&mut text, count).map_err(|_| 12)?;
            text.extend_from_slice(&buf[..count]);
            if end.is_some() {
                return Ok(text);
            }
            addr = addr.checked_add(n as u64).ok_or(14)?;
        }
        Err(too_long)
    }

    fn exec_strings(&self, mut slot: u64, remaining: &mut usize) -> Sys<Vec<Vec<u8>>> {
        let mut strings = Vec::new();
        if slot == 0 {
            return Ok(strings);
        }
        loop {
            let address = self.word(slot)?;
            if address == 0 {
                return Ok(strings);
            }
            // The x86-64 pointer and trailing NUL both consume argument space.
            *remaining = remaining.checked_sub(8).ok_or(7)?;
            let value = self.terminated_bytes(address, (*remaining).min(32 * PAGE_SIZE), 7)?;
            *remaining -= value.len() + 1;
            user_memory::try_reserve(&mut strings, 1).map_err(|_| 12)?;
            strings.push(value);
            slot = slot.checked_add(8).ok_or(14)?;
        }
    }

    pub(super) fn output_values(&self, values: &[Value], addr: u64, cap: u64) -> Sys<i64> {
        let data = serde_json::to_vec(values).map_err(|_| 22)?;
        if data.len() as u64 > cap {
            return Err(34);
        }
        self.store(addr, &data)?;
        Ok(data.len() as i64)
    }
    fn io(&mut self, write: bool, fd: i32, addr: u64, len: u64, at: Option<u64>) -> Sys<i64> {
        let descriptor = self.files.with(|files| files.for_io(fd, write, &self.image))?;
        if write && at.is_none() && len > pipe::PIPE_BUF as u64 && descriptor.with(|f| f.is_pipe()) {
            return self.write_pipe(PipeWrite::new(descriptor, vec![(addr, len)], len));
        }
        descriptor.with(|file| file.transfer(write, len, |file| self.io_on(file, write, addr, len, at)))
    }

    fn io_on(
        &mut self,
        file: &mut vfs::Fd,
        write: bool,
        addr: u64,
        len: u64,
        at: Option<u64>,
    ) -> Sys<i64> {
        let len = len.min(MAX_RW) as usize;
        let chunk = len.min(IO_CHUNK);
        if self.io_buffer.len() < chunk {
            let additional = chunk - self.io_buffer.len();
            user_memory::try_reserve_exact(&mut self.io_buffer, additional).map_err(|_| 12)?;
            self.io_buffer.resize(chunk, 0);
        }
        let mut buffer = core::mem::take(&mut self.io_buffer);
        let regular = file.is_regular();
        let mut total = 0;
        let result = loop {
            let count = (len - total).min(chunk);
            let transfer = (|| {
                let address = addr.checked_add(total as u64).ok_or(14)?;
                let offset = at
                    .map(|pos| pos.checked_add(total as u64).ok_or(22))
                    .transpose()?;
                let bytes = &mut buffer[..count];
                if write {
                    self.fetch(address, bytes)?;
                    file.write(&self.image, bytes, offset, &self.stdout, &self.wake)
                } else {
                    if !regular {
                        // A pipe read consumes its input before the copy to userspace.
                        self.image.regions.with(|r| {
                            r.prepare(&*self.image.space, address, count, true)
                        })?;
                    }
                    file.read_into(&self.image, bytes, offset, &self.wake, |data| {
                        if regular {
                            self.store_file_read(address, data)
                        } else {
                            self.store(address, data).map(|()| data.len())
                        }
                    })
                }
            })();
            match transfer {
                Err(e) if total == 0 => break Err(e),
                Err(_) => break Ok(total as i64),
                Ok(n) => {
                    total += n;
                    if total == len || n < count || !regular {
                        break Ok(total as i64);
                    }
                }
            }
        };
        self.io_buffer = buffer;
        result
    }

    fn vectors(&self, addr: u64, count: u64) -> Sys<(Vec<(u64, u64)>, u64)> {
        if count > 1024 { return Err(22); }
        let mut vectors = Vec::new();
        user_memory::try_reserve_exact(&mut vectors, count as usize).map_err(|_| 12)?;
        let mut size = 0u64;
        for index in 0..count {
            let base = addr.checked_add(index * 16).ok_or(14)?;
            let ptr = self.word(base)?;
            let len = self.word(base.checked_add(8).ok_or(14)?)?;
            size = size
                .checked_add(len)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or(22)?;
            vectors.push((ptr, len));
        }
        Ok((vectors, size))
    }
    fn iov(&mut self, write: bool, fd: i32, addr: u64, count: u64) -> Sys<i64> {
        if count > 1024 {
            return Err(22);
        }
        let descriptor = self.files.with(|files| files.for_io(fd, write, &self.image))?;
        let (vectors, size) = self.vectors(addr, count)?;
        if write && size > pipe::PIPE_BUF as u64 && descriptor.with(|f| f.is_pipe()) {
            return self.write_pipe(PipeWrite::new(descriptor, vectors, size));
        }
        descriptor.with(|file| {
            file.transfer(write, size, |file| {
                if write && file.is_pipe() && size <= pipe::PIPE_BUF as u64 {
                    let mut bytes = user_memory::zeroed_bytes(size as usize).map_err(|_| 12)?;
                    let mut offset = 0;
                    for (ptr, len) in vectors {
                        let end = offset + len as usize;
                        self.fetch(ptr, &mut bytes[offset..end])?;
                        offset = end;
                    }
                    return file
                        .write(&self.image, &bytes, None, &self.stdout, &self.wake)
                        .map(|n| n as i64);
                }
                let mut total = 0;
                for (ptr, len) in vectors {
                    let len = len.min(MAX_RW - total as u64);
                    match self.io_on(file, write, ptr, len, None) {
                        Ok(n) => {
                            total += n;
                            if n as u64 != len || total as u64 == MAX_RW {
                                break;
                            }
                        }
                        Err(_) if total > 0 => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(total)
            })
        })
    }
    fn reserve(
        &self,
        regions: &mapping::Regions,
        addr: u64,
        len: u64,
        prot: Option<Protection>,
        shared: bool,
    ) -> Sys<()> {
        let range = range(addr, len)?;
        if regions.overlaps(range.clone()) {
            return Err(12);
        }
        self.image
            .memory
            .with(|m| m.reserve(range, prot, shared))
            .map_err(|err| {
                if err == iface_domain::Error::Permission {
                    13
                } else {
                    12
                }
            })
    }

    fn mmap(
        &self,
        hint: u64,
        size: u64,
        permissions: u64,
        flags: u64,
        fd: i32,
        offset: u64,
    ) -> Sys<i64> {
        if size == 0 || !matches!(flags & 3, 1 | 2) {
            return Err(22);
        }
        let len = elf::page_end(size).filter(|&v| v <= USER_TOP).ok_or(12)?;
        let anonymous = flags & 0x20 != 0;
        let fixed = flags & 0x10 != 0;
        let prot = if anonymous && permissions == 0 {
            None
        } else {
            Some(protection(permissions)?)
        };
        if fixed {
            range(hint, size)?;
            if hint == 0 {
                return Err(22);
            }
        }
        // Resolve the descriptor before checking out the map. File reads and
        // seek also take the description before consulting this map.
        let _map_interest;
        let backing = if anonymous {
            if fd != -1 || offset != 0 {
                return Err(22);
            }
            None
        } else {
            if offset % elf::PAGE != 0 {
                return Err(22);
            }
            let prot = prot.ok_or(22)?;
            let mode = match (flags & 3, prot) {
                (1, Protection::ReadWrite) => mapping::Mode::SharedWrite,
                (1, Protection::Read) => mapping::Mode::Read,
                (2, _) => mapping::Mode::Private(prot),
                _ => return Err(22),
            };
            let (file, access) = self.files.with(|files| files.mapping_file(fd))?;
            if access == 1 || mode == mapping::Mode::SharedWrite && access != 2 {
                return Err(13);
            }
            if !matches!(mode, mapping::Mode::Private(_)) {
                _map_interest = file.interest(&self.image)?;
            }
            let (mut region, length) = self.image.regions.with(|r| {
                (r.file_backing(&file).into_owned(), r.file_size(&file))
            });
            let available = length.min(region.length).saturating_sub(offset);
            region.offset = region.offset.checked_add(offset).ok_or(22)?;
            region.length = size.min(available);
            let handle = file.local.is_some().then_some((file, offset));
            Some((region, mode, handle))
        };
        self.image.regions.with(|regions| {
            self.image.gate.edit(9, || {
                let free = |addr: u64| {
                    addr.checked_add(len)
                        .filter(|&end| end <= USER_TOP)
                        .is_some_and(|end| {
                            !regions.overlaps(addr..end)
                                && self
                                    .image
                                    .memory
                                    .with(|m| m.overlap_end(addr..end).is_none())
                        })
                };
                let mut addr = if fixed || hint != 0 && hint % elf::PAGE == 0 && free(hint) {
                    hint
                } else {
                    self.next_map.load(Ordering::Relaxed)
                };
                while !fixed && !free(addr) {
                    addr = addr.checked_add(len).filter(|&v| v < USER_TOP).ok_or(12)?;
                }
                if fixed {
                    self.unmap(regions, addr, size)?;
                }
                if let Some((region, mode, handle)) = backing {
                    regions.insert_extent(addr, addr, region, mode, addr + len, handle)?;
                } else {
                    self.reserve(regions, addr, size, prot, flags & 3 == 1)?;
                }
                self.next_map.fetch_max(addr + len, Ordering::Relaxed);
                Ok(addr as i64)
            })
        })
    }

    fn unmap(&self, regions: &mut mapping::Regions, addr: u64, len: u64) -> Sys<()> {
        let range = range(addr, len)?;
        if regions.overlaps(range.clone()) {
            regions.unmap(&*self.image.space, range.clone())?;
        }
        self.image
            .memory
            .with(|m| m.unmap(&*self.image.space, range))
    }

    fn protect(&self, regions: &mut mapping::Regions, addr: u64, len: u64, flags: u64) -> Sys<()> {
        let prot = if flags == 0 {
            None
        } else {
            Some(protection(flags)?)
        };
        if len == 0 {
            return Ok(());
        }
        let range = range(addr, len)?;
        let mut files = Vec::new();
        let mut va = range.start;
        while va < range.end {
            if let Some(end) = self.image.memory.with(|m| m.end_at(va)) {
                va = end;
            } else {
                let end = regions.private_end(va).ok_or(12)?.min(range.end);
                files.push(va..end);
                va = end;
            }
        }
        for range in files {
            regions.protect_private(&*self.image.space, range, prot)?;
        }
        memory::Memory::protect(
            &self.image.memory,
            &*self.image.space,
            &self.image.gate,
            range,
            prot,
        )
    }

    fn residency(&self, address: u64) -> Option<bool> {
        self.image
            .memory
            .with(|m| m.resident(address))
            .or_else(|| self.image.regions.with(|r| r.resident(address)))
    }

    fn advise(&self, regions: &mut mapping::Regions, addr: u64, len: u64, advice: u64) -> Sys<i64> {
        if addr % elf::PAGE != 0 || advice > 4 {
            return Err(22);
        }
        if len == 0 {
            return Ok(0);
        }
        let range = range(addr, len)?;
        let mut at = range.start;
        let mut hole = false;
        while at < range.end {
            if let Some(end) = self.image.memory.with(|m| m.end_at(at)) {
                let end = end.min(range.end);
                if advice == 4 {
                    self.image
                        .memory
                        .with(|m| m.discard(&*self.image.space, at..end))?;
                }
                at = end;
            } else if let Some(end) = regions.end_at(at) {
                let end = end.min(range.end);
                if advice == 4 {
                    regions.discard(&*self.image.space, at..end)?;
                }
                at = end;
            } else {
                // Linux still advises mapped portions following a hole.
                hole = true;
                let anon = self.image.memory.with(|m| m.next_start(at));
                at = anon
                    .into_iter()
                    .chain(regions.next_start(at))
                    .min()
                    .unwrap_or(range.end);
            }
        }
        if hole { Err(12) } else { Ok(0) }
    }

    fn brk(&self, regions: &mut mapping::Regions, new: u64) -> Sys<i64> {
        let heap = self.heap.load(Ordering::Relaxed);
        if new < self.image.heap || new > USER_TOP {
            return Ok(heap as i64);
        }
        let old = elf::page_end(heap).unwrap();
        let end = elf::page_end(new).unwrap();
        let result = if end > old {
            user_memory::admit().map_err(|_| 12).and_then(|()|
                self.reserve(regions, old, end - old, Some(Protection::ReadWrite), false))
        } else if old > end {
            self.unmap(regions, end, old - end)
        } else {
            Ok(())
        };
        result?;
        self.heap.store(new, Ordering::Relaxed);
        Ok(new as i64)
    }
    fn arch(&mut self, op: u64, addr: u64) -> Sys<i64> {
        let mut r = self.image.thread.registers();
        match op {
            0x1001 | 0x1002 if addr < USER_TOP => {
                if op == 0x1002 {
                    r.fs_base = addr;
                } else {
                    r.gs_base = addr;
                }
                self.image.thread.set_registers(r).map_err(|_| 22)?;
            }
            0x1003 => self.store(addr, &r.fs_base.to_le_bytes())?,
            0x1004 => self.store(addr, &r.gs_base.to_le_bytes())?,
            _ => return Err(22),
        }
        Ok(0)
    }
    fn limits(&self, resource: u64, buffer: u64) -> Sys<i64> {
        if resource > 15 {
            return Err(22);
        }
        let (soft, hard) = match resource {
            3 => (elf::STACK_LEN as u64, u64::MAX),
            7 => (1024, 1024),
            _ => (u64::MAX, u64::MAX),
        };
        if buffer != 0 {
            self.store(buffer, &[soft.to_le_bytes(), hard.to_le_bytes()].concat())?;
        }
        Ok(0)
    }
    fn exec(&mut self, svc: &Linux, id: &ObjectId, path: u64, argv: u64, envp: u64) -> Sys<i64> {
        let _span = svc.profile.span("linux.profile.phase.process.exec");
        let filename = self.string(path)?;
        let path = self.files.with(|files| {
            files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), AT_FDCWD, &filename, FinalLink::Follow)
        })?;
        // The guest advertises a fixed 8 MiB soft stack limit through getrlimit.
        // Linux reserves a quarter for exec strings (floor 32 pages, cap 6 MiB),
        // including the original filename and the argv/envp pointer slots.
        let limit = (elf::STACK_LEN / 4).clamp(32 * PAGE_SIZE, 6 << 20);
        let budget = limit.checked_sub(filename.len() + 1).ok_or(7)?;
        let mut remaining = budget;
        let mut argv = self.exec_strings(argv, &mut remaining)?;
        if argv.is_empty() {
            remaining = remaining.checked_sub(9).ok_or(7)?;
            argv.push(Vec::new());
        }
        let envp = self.exec_strings(envp, &mut remaining)?;
        let program = if path == "/proc/self/exe" {
            self.program.clone()
        } else {
            let original_size: usize = argv.iter().map(|s| s.len() + 1).sum();
            let program = svc.path_program(&self.env, &path, &mut argv)?;
            // A script loader replaces argv[0] and pushes its interpreter, optional
            // argument and script name into the already bounded string area.
            if argv.iter().map(|s| s.len() + 1).sum::<usize>() > remaining + original_size {
                return Err(7);
            }
            program
        };
        if !svc.peers(&self.threads, self.pid).is_empty() {
            return Err(16);
        }
        let start = svc.clock.now_ns();
        let image = svc
            .load_image(&self.env, &program, &argv, &envp)
            .map_err(|error| match error {
                ObjectError::OutOfMemory | ObjectError::Exhausted => 12,
                _ => 8,
            })?;
        svc.sync(id, self).map_err(mapping::read_errno)?;
        image.regions.with(|r| r.owner = Some(id.clone()));
        // The old execution has stopped. Publish its total with the fresh
        // handle in one registry update, so group readers see either image.
        let usage =
            usage::ThreadUsage::new(image.thread.fault_counters(), self.usage.minor_faults());
        svc.tasks
            .with(|tasks| tasks.replace_usage(self.pid, usage.clone()))?;
        self.threads.executed.store(true, Ordering::Release);
        self.usage = usage;
        self.heap = Arc::new(AtomicU64::new(image.heap));
        let previous = core::mem::replace(&mut self.image, image);
        // A parked vfork parent normally owns this same address space. Releasing
        // the child's handle here leaves that parent's pages in place.
        let shared = self.vfork_child.is_some() && Arc::strong_count(&previous.memory) > 1;
        if !shared && let Some(carriers) = &svc.carriers {
            // The queued closure owns all pins. A rejected dispatch drops its
            // closure immediately, so a saturated carrier pool also reclaims them.
            let _ = carriers.dispatch_any((svc.cpu)(), Box::new(move || drop(previous)));
        } else {
            drop(previous);
        }
        self.private_futexes = threads::Futexes::new();
        self.next_map = Arc::new(AtomicU64::new(FIRST_MAP));
        if let Some(latch) = self.vfork_child.take() {
            latch.release();
        }
        self.signals
            .with(|s| s.retain(|_, a| a[..8] == 1u64.to_le_bytes()));
        self.clear_tid = 0;
        self.signal_frames.clear();
        self.alt_stack = signals::AltStack::DISABLED;
        if Arc::strong_count(&self.files) > 1 {
            self.files = Arc::new(ServiceState::new(self.files.with(|files| files.fork())));
        }
        self.files.with(|files| files.on_exec());
        self.program = program;
        svc.record(
            "linux.elf_load_ns",
            Some(id),
            Some(&self.program.id),
            svc.clock.now_ns().saturating_sub(start),
        );
        Ok(0)
    }
    pub(super) fn syscall(
        &mut self,
        svc: &Linux,
        id: &ObjectId,
        n: u64,
        args: [u64; 6],
    ) -> Sys<Action> {
        if self.lock_wait.is_some() { return self.resume_file_lock(); }
        if let Some(pending) = self.pipe_write.take() {
            return self.write_pipe(pending).map(Action::Value);
        }
        if core::mem::take(&mut self.denied) {
            return Err(2);
        }
        // Check operations that create new resources up front. Existing I/O
        // buffers only seek admission when growing; exit, close, munmap and
        // brk shrink can still release resources under pressure.
        if matches!(n, 2 | 9 | 22 | 53 | 56..=59 | 257 | 293 | CALL) {
            user_memory::admit().map_err(|_| 12)?;
        }
        match n {
            0..=3 | 17..=20 | 32 | 33 | 74..=77 | 257 | 292 | 436 => self.file_call(svc, n, args),
            _ => self.other_call(svc, id, n, args),
        }
    }

    fn edit_path(&self, svc: &Linux, dir: i32, address: u64, operation: NameEdit) -> Sys<(String, bool)> {
        let raw = self.string(address)?;
        let tail = raw.trim_end_matches('/').rsplit('/').next();
        if matches!(tail, Some("." | "..")) {
            return Err(match operation {
                NameEdit::Rename => 16,
                NameEdit::RemoveDir if tail == Some(".") => 22,
                NameEdit::RemoveDir => 39,
                NameEdit::Unlink => 21,
            });
        }
        let path = self
            .files
            .with(|files| files.path(svc, &self.env, &self.cwd.with(|p| p.clone()), dir,
                if raw.chars().all(|c| c == '/') { &raw } else { raw.trim_end_matches('/') }, FinalLink::Keep))?;
        if raw.ends_with('/') && self.env.links(svc)?
            .is_some_and(|links| links.contains_key(&path))
        {
            return Err(20);
        }
        Ok((path, raw.ends_with('/')))
    }

    fn file_call(&mut self, svc: &Linux, n: u64, [a, b, c, d, _, _]: [u64; 6]) -> Sys<Action> {
        let val = match n {
            292 => {
                if a == b || c & !0x80000 != 0 {
                    return Err(22);
                }
                self.files
                    .with(|files| files.replace_fd(a as i32, b as i32, c != 0, self, svc))?
            }
            0 | 1 => self.io(n == 1, a as i32, b, c, None)?,
            17 | 18 if (d as i64) >= 0 => self.io(n == 18, a as i32, b, c, Some(d))?,
            17 | 18 => return Err(22),
            19 | 20 => self.iov(n == 20, a as i32, b, c)?,
            2 | 257 => {
                let (dir, ptr, flags) = if n == 2 {
                    (AT_FDCWD, a, b)
                } else {
                    (a as i32, b, c)
                };
                let path = self.files.with(|files| {
                    let last = if flags & 0o300 == 0o300 { FinalLink::CreateExclusive }
                        else if flags & 0o400000 != 0 { FinalLink::Reject } else { FinalLink::Follow };
                    files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), dir, &self.string(ptr)?, last)
                })?;
                match self.files.with(|files| {
                    files.open(
                        svc,
                        &self.env,
                        &path,
                        flags,
                        (if n == 2 { c } else { d }) & !u64::from(self.creation_mask.with(|m| *m)),
                        &self.image,
                    )
                })? {
                    vfs::Lookup::Found(fd) => i64::from(fd),
                    vfs::Lookup::Missing(slot, name) => {
                        return Ok(Action::Open { slot, path, name });
                    }
                }
            }
            3 => {
                self.files.with(|files| {
                    files.sync_fd(a as i32, self, svc, true)?;
                    files.close(a as i32)
                })?;
                0
            }
            436 => {
                let (first, last, flags) = (a as u32, b as u32, c as u32);
                if first > last || flags & !6 != 0 {
                    return Err(22);
                }
                if flags & 2 != 0 && Arc::strong_count(&self.files) > 1 {
                    self.files = Arc::new(ServiceState::new(self.files.with(|f| f.fork())));
                }
                self.files
                    .with(|files| files.close_range(first, last, flags & 4 != 0, self, svc))?;
                0
            }
            74 | 75 => {
                self.files
                    .with(|files| files.sync_fd(a as i32, self, svc, false))?;
                0
            }
            76 => {
                let path = self
                    .files
                    .with(|f| f.path(svc, &self.env, &self.cwd.with(|s| s.clone()), AT_FDCWD, &self.string(a)?, FinalLink::Follow))?;
                svc.file_view.truncate(svc, &self.env, &self.image, &path, b)?;
                0
            }
            77 => {
                self.files.with(|f| f.ftruncate(&self.image, a as i32, b))?;
                0
            }
            32 => self.files.with(|files| files.fcntl(a as i32, 0, 0))?,
            33 => self
                .files
                .with(|files| files.replace_fd(a as i32, b as i32, false, self, svc))?,
            _ => return Err(38),
        };
        Ok(Action::Value(val))
    }

    fn other_call(
        &mut self,
        svc: &Linux,
        id: &ObjectId,
        n: u64,
        [a, b, c, d, e, f]: [u64; 6],
    ) -> Sys<Action> {
        let val = match n {
            7 | 23 | 35 | 230 | 270 | 271 => return self.poll_call(svc, n, [a, b, c, d, e, f]),
            15 => {
                self.sigreturn()?;
                return Ok(Action::Restored);
            }
            46 | 47 => self.socket_message(n == 46, a as i32, b, c)?,
            44 | 45 => {
                self.files.with(|files| files.is_socket(a as i32))?;
                if e != 0 || f != 0 || d & !0x4000 != 0 {
                    return Err(95);
                }
                self.io(n == 44, a as i32, b, c, None)?
            }
            22 | 53 | 293 => {
                let (fds, dst) = if n == 53 {
                    (self.files.with(|files| files.socket_pair(a, b, c))?, d)
                } else {
                    (
                        self.files
                            .with(|files| files.pipe(if n == 22 { 0 } else { b }))?,
                        a,
                    )
                };
                let mut bytes = [0; 8];
                bytes[..4].copy_from_slice(&fds[0].to_le_bytes());
                bytes[4..].copy_from_slice(&fds[1].to_le_bytes());
                if let Err(e) = self.store(dst, &bytes) {
                    for fd in fds {
                        self.files.with(|files| files.close(fd))?;
                    }
                    return Err(e);
                }
                0
            }
            62 | 234 => {
                svc.send_signal(self, n, a as i32, b as i32, c as i32)?;
                0
            }
            130 => {
                if b != 8 {
                    return Err(22);
                }
                self.temporary_mask(a)?;
                return Ok(Action::Park);
            }
            132 | 235 | 280 => {
                self.utimes(svc, n, [a, b, c, d, e, f])?;
                0
            }
            4 | 5 | 6 | 194..=196 | 262 | 332 => {
                let (fd, path, out) = match n {
                    5 | 196 => (a as i32, None, b),
                    262 | 332 => {
                        let (flags, out) = if n == 332 { (c, e) } else { (d, c) };
                        if n == 332 && (d & 0x8000_0000 != 0 || flags & !0x7900 != 0 || flags & 0x6000 == 0x6000) {
                            return Err(22);
                        }
                        let path = if n == 332 && b == 0 && flags & 0x1000 != 0 {
                            String::new()
                        } else { self.string(b)? };
                        if path.is_empty() && flags & 0x1000 != 0 {
                            if a as i32 == AT_FDCWD {
                                (AT_FDCWD, Some(self.cwd.with(|s| s.clone())), out)
                            } else { (a as i32, None, out) }
                        } else if path.is_empty() {
                            return Err(2);
                        } else {
                            (
                                a as i32,
                                Some(self.files.with(|files| {
                                    files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), a as i32, &path, FinalLink::follow(flags & 0x100 == 0))
                                })?),
                                out,
                            )
                        }
                    }
                    _ => (
                        AT_FDCWD,
                        Some(self.files.with(|files| {
                            files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), AT_FDCWD, &self.string(a)?, FinalLink::follow(!matches!(n, 6 | 195)))
                        })?),
                        b,
                    ),
                };
                let bytes = self
                    .files
                    .with(|files| files.stat(&self.image, svc, &self.env, fd, path.as_deref()))?;
                match bytes {
                    // Named regions and directories expose no extended attributes.
                    // A successful lookup therefore has an empty name list.
                    vfs::Lookup::Found(_) if matches!(n, 194..=196) => (),
                    vfs::Lookup::Found(bytes) if n == 332 => self.store(out, &file_times::statx(&bytes))?,
                    vfs::Lookup::Found(bytes) => self.store(out, &bytes)?,
                    vfs::Lookup::Missing(slot, name) => {
                        return Ok(Action::Open {
                            slot,
                            name,
                            path: path.expect("metadata lookup by path"),
                        });
                    }
                }
                0
            }
            8 => self
                .files
                .with(|files| files.seek(&self.image, a as i32, b as i64, c))?
                as i64,
            9 => self.mmap(a, b, c, d, e as i32, f)?,
            10 => {
                self.image
                    .regions
                    .with(|r| self.image.gate.edit(10, || self.protect(r, a, b, c)))?;
                0
            }
            11 => {
                self.image
                    .regions
                    .with(|r| self.image.gate.edit(11, || self.unmap(r, a, b)))?;
                0
            }
            12 => {
                let result = self.image.regions.with(|r| self.brk(r, a));
                result.unwrap_or_else(|errno| {
                    if errno == 12 {
                        self.report_enomem(id, "syscall", n);
                    }
                    self.heap.load(Ordering::Relaxed) as i64
                })
            }
            131 => self.sigaltstack(a, b)?,
            13 => {
                if a == 0 || a > 64 || d != 8 || b != 0 && matches!(a, 9 | 19) {
                    return Err(22);
                }
                let mut new = [0; 32];
                if b != 0 {
                    self.fetch(b, &mut new)?;
                }
                if c != 0 {
                    self.store(
                        c,
                        &self.signals.with(|s| s.get(&a).copied().unwrap_or([0; 32])),
                    )?;
                }
                if b != 0 {
                    self.signals.with(|s| s.insert(a, new));
                }
                0
            }
            14 => {
                if d != 8 {
                    return Err(22);
                }
                let mask = if b != 0 { Some(self.word(b)?) } else { None };
                if c != 0 {
                    self.store(c, &self.mask.to_le_bytes())?;
                }
                if let Some(mask) = mask {
                    self.mask = (match a {
                        0 => self.mask | mask,
                        1 => self.mask & !mask,
                        2 => mask,
                        _ => return Err(22),
                    }) & !signals::UNMASKABLE;
                }
                0
            }
            16 if b == 0x5421 => {
                // FIONBIO
                let mut value = [0; 4];
                self.fetch(c, &mut value)?;
                self.files.with(|files| {
                    let flags = files.fcntl(a as i32, 3, 0)? as u64;
                    files.fcntl(
                        a as i32,
                        4,
                        (flags & !0x800)
                            | if i32::from_le_bytes(value) != 0 {
                                0x800
                            } else {
                                0
                            },
                    )
                })?
            }
            229 => {
                svc.clock_ns(a)?;
                if b != 0 {
                    self.store(b, &[0i64.to_le_bytes(), 1i64.to_le_bytes()].concat())?;
                }
                0
            }
            16 => self.terminal_ioctl(svc, a as i32, b, c)?,
            84 | 87 | 263 => {
                let (dir, address, flags) = match n {
                    84 => (AT_FDCWD, a, 0x200),
                    87 => (AT_FDCWD, a, 0),
                    _ => (a as i32, b, c),
                };
                if flags & !0x200 != 0 {
                    return Err(22);
                }
                let operation = if flags == 0x200 {
                    NameEdit::RemoveDir
                } else {
                    NameEdit::Unlink
                };
                let (path, trailing) = self.edit_path(svc, dir, address, operation)?;
                if flags == 0x200 {
                    svc.env.rmdir(&self.env, &path).map_err(path::path_errno)?;
                } else {
                    if trailing
                        && matches!(
                            svc.env.lookup_file(&self.env, &path),
                            Ok(iface_environment::FileEntry::File(_))
                        )
                    {
                        return Err(20);
                    }
                    svc.env
                        .unlink_file(&self.env, &path)
                        .map_err(path::path_errno)?;
                }
                0
            }
            82 | 264 => {
                let (src_dir, src_ptr, dst_dir, dst_ptr) = if n == 82 {
                    (AT_FDCWD, a, AT_FDCWD, b)
                } else {
                    (a as i32, b, c as i32, d)
                };
                let (from, src_slash) = self.edit_path(svc, src_dir, src_ptr, NameEdit::Rename)?;
                let (to, dst_slash) = self.edit_path(svc, dst_dir, dst_ptr, NameEdit::Rename)?;
                if (src_slash || dst_slash)
                    && matches!(
                        svc.env.lookup_file(&self.env, &from),
                        Ok(iface_environment::FileEntry::File(_))
                    )
                {
                    return Err(20);
                }
                svc.env
                    .rename_path(&self.env, &from, &to)
                    .map_err(path::path_errno)?;
                0
            }
            86 | 265 => {
                let (src_dir, src_ptr, dst_dir, dst_ptr) = if n == 86 {
                    (AT_FDCWD, a, AT_FDCWD, b)
                } else {
                    if e & !(0x400 | 0x1000) != 0 {
                        return Err(22);
                    }
                    (a as i32, b, c as i32, d)
                };
                let src = self.string(src_ptr)?;
                let dst = self.string(dst_ptr)?;
                let cwd = self.cwd.with(|p| p.clone());
                let (from, to) = self.files.with(|f| -> Sys<_> {
                    Ok((f.path(svc, &self.env, &cwd, src_dir, &src, FinalLink::follow(n == 265 && e & 0x400 != 0))?,
                        f.path(svc, &self.env, &cwd, dst_dir, &dst, FinalLink::Keep)?))
                })?;
                if src.ends_with('/') && matches!(svc.env.lookup_file(&self.env, &from), Ok(iface_environment::FileEntry::File(_))) {
                    return Err(20);
                }
                if dst.ends_with('/') && svc.env.lookup_file(&self.env, &to).map_err(|_| 5)? == iface_environment::FileEntry::Absent {
                    return Err(2);
                }
                use iface_environment::{FilePathError, LocalLink};
                match svc.env.link_local_file(&self.env, &from, &to) {
                    Ok(LocalLink::Linked) => 0,
                    Ok(LocalLink::Occupied) => return Err(17),
                    Ok(LocalLink::CrossDevice) => return Err(18),
                    Err(FilePathError::IsDirectory) => return Err(1),
                    Err(error) => return Err(path::path_errno(error)),
                }
            }
            95 => i64::from(
                self.creation_mask
                    .with(|mask| core::mem::replace(mask, (a & 0o777) as u16)),
            ),
            83 | 90 | 258 | 268 => {
                let (dir, ptr, mode) = if n < 256 {
                    (AT_FDCWD, a, b)
                } else {
                    (a as i32, b, c)
                };
                let create = matches!(n, 83 | 258);
                let last = if create { FinalLink::CreateDirectory } else { FinalLink::Follow };
                let path = self.files.with(|files| {
                    files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), dir, &self.string(ptr)?,
                        last)
                })?;
                if create {
                    svc.mkdir(
                        &self.env,
                        &path,
                        mode & !u64::from(self.creation_mask.with(|m| *m)),
                    )?;
                } else {
                    svc.chmod(&self.env, &path, mode)?;
                }
                0
            }
            91 => {
                let path = self
                    .files
                    .with(|files| files.fd_path(&self.env, svc, a as i32))?;
                svc.chmod(&self.env, &path, b)?;
                0
            }
            21 | 269 => {
                let (dir, ptr) = if n == 21 {
                    (AT_FDCWD, a)
                } else {
                    (a as i32, b)
                };
                let path = self.files.with(|files| {
                    files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), dir, &self.string(ptr)?, FinalLink::Follow)
                })?;
                let requested = if n == 21 { b } else { c };
                if requested & !7 != 0 {
                    return Err(22);
                }
                match self
                    .files
                    .with(|files| files.stat(&self.image, svc, &self.env, dir, Some(&path)))?
                {
                    vfs::Lookup::Missing(slot, name) => {
                        return Ok(Action::Open { slot, name, path });
                    }
                    vfs::Lookup::Found(stat) => {
                        let mode = u32::from_le_bytes(stat[24..28].try_into().unwrap());
                        if (u64::from(mode) >> 6) & requested != requested {
                            return Err(13);
                        }
                    }
                }
                0
            }
            26 => {
                if c & !7 != 0 || c & 5 == 5 {
                    return Err(22);
                }
                let pages = range(a, b)?;
                if pages
                    .clone()
                    .step_by(PAGE_SIZE)
                    .any(|va| self.residency(va).is_none())
                {
                    return Err(12);
                }
                self.image
                    .regions
                    .with(|r| r.sync_range(&*self.image.space, pages))?;
                0
            }
            27 => {
                let pages = range(a, b)?;
                let mut bytes = Vec::new();
                for va in pages.step_by(PAGE_SIZE) {
                    let resident = self.residency(va).ok_or(12)?;
                    user_memory::try_reserve(&mut bytes, 1).map_err(|_| 12)?;
                    bytes.push(u8::from(resident));
                }
                self.store(c, &bytes)?;
                0
            }
            24 => 0,
            28 => self.image.regions.with(|r| self.advise(r, a, b, c))?,
            203 | 204 => self.affinity_call(svc, id, n == 203, a as i32, b, c)?,
            309 => {
                if a != 0 {
                    self.store(a, &(svc.cpu)().to_le_bytes())?;
                }
                if b != 0 {
                    self.store(b, &0u32.to_le_bytes())?;
                }
                0
            }
            186 => i64::from(self.pid),
            218 => {
                self.clear_tid = a;
                i64::from(self.pid)
            }
            202 => return self.futex_call(svc, [a, b, c, d, e, f]),
            56 | 57 | 58 => return self.clone_task(svc, id, n, [a, b, c, d, e, f]),
            61 => {
                let pid = a as i32;
                if pid != -1 && pid <= 0 || c & !3 != 0 {
                    return Err(22);
                }
                let winner = svc.activities.take_wait_winner(id);
                let mut waiting = Vec::new();
                let mut done = None;
                let children = self.threads.children.with(|m| m.clone());
                for (&child_pid, (child, usage)) in &children {
                    if pid != -1 && pid != child_pid {
                        continue;
                    }
                    match &svc.activities.get_shared(child).map_err(|_| 10)?.state {
                        State::Ended(end) => {
                            if done.is_none() || winner.as_ref() == Some(child) {
                                done = Some((child_pid, child, usage, end.clone()));
                            }
                        }
                        _ => waiting.push(child.clone()),
                    }
                }
                if let Some((pid, child, usage, end)) = done {
                    let status: i32 = match end {
                        EndState::Completed(_) => match svc.raw_result(child).map_err(|_| 10)?.0 {
                            code if code < 0 => -code,
                            code => (code & 255) << 8,
                        },
                        EndState::Cancelled => 9, // SIGKILL
                        EndState::Failed(_) => 6, // SIGABRT
                    };
                    if b != 0 {
                        self.store(b, &status.to_le_bytes())?;
                    }
                    let faults = svc
                        .tasks
                        .with(|tasks| tasks.minor_faults(pid, usage))
                        .saturating_add(usage.reaped_faults.load(Ordering::Relaxed));
                    if d != 0 {
                        self.store(d, &usage::rusage(faults))?;
                    }
                    self.threads.children.with(|children| -> Sys<()> {
                        children.remove(&pid).ok_or(10)?;
                        self.threads
                            .usage
                            .reaped_faults
                            .fetch_add(faults, Ordering::Relaxed);
                        Ok(())
                    })?;
                    svc.activities
                        .release(child, iface_activity::ReleaseWhen::Now)
                        .map_err(|_| 10)?;
                    i64::from(pid)
                } else if !waiting.is_empty() {
                    if c & 1 != 0 {
                        0
                    } else {
                        return Ok(Action::WaitChildren(waiting));
                    }
                } else {
                    return Err(10);
                }
            }
            59 => self.exec(svc, id, a, b, c)?,
            60 | 231 => {
                let code = (a & 255) as i32;
                if n == 231 {
                    svc.end_group(&self.threads, code);
                }
                return Ok(Action::Exit(code));
            }
            63 => {
                let mut data = [0; 65 * 6];
                for (i, s) in [
                    "Linux",
                    "agent-os",
                    "6.1.0",
                    "Agent OS",
                    "x86_64",
                    "localdomain",
                ]
                .iter()
                .enumerate()
                {
                    data[i * 65..i * 65 + s.len()].copy_from_slice(s.as_bytes());
                }
                self.store(a, &data)?;
                0
            }
            72 if matches!(b, 5..=7 | 36..=38) => return self.fcntl_lock(a as i32, b, c),
            72 => self.files.with(|files| files.fcntl(a as i32, b, c))?,
            73 => return self.flock(a as i32, b),
            79 => {
                let mut path = self.cwd.with(|cwd| cwd.as_bytes().to_vec());
                path.push(0);
                if b < path.len() as u64 {
                    return Err(34);
                }
                self.store(a, &path)?;
                path.len() as i64
            }
            80 => {
                let path = self.files.with(|files| {
                    files.path(svc, &self.env, &self.cwd.with(|s| s.clone()), AT_FDCWD, &self.string(a)?, FinalLink::Follow)
                })?;
                let entry = svc.search(&self.env, &path)?;
                if entry == iface_environment::FileEntry::Absent {
                    return Err(2);
                }
                if svc.mode(&self.env, &path, None)? & 0o100 == 0 {
                    return Err(13);
                }
                if entry != iface_environment::FileEntry::Directory
                {
                    return Err(20);
                }
                self.cwd.with(|cwd| *cwd = path);
                0
            }
            88 | 266 => {
                let (dir, dst) = if n == 88 { (AT_FDCWD, b) } else { (b as i32, c) };
                let target = self.string_bytes(a)?;
                if target.is_empty() { return Err(2); }
                let path = self.files.with(|f| f.path(svc, &self.env, &self.cwd.with(|s| s.clone()),
                    dir, &self.string(dst)?, FinalLink::Keep))?;
                if !svc.env.create_symlink(&self.env, &path, &target).map_err(path::path_errno)? {
                    return Err(17);
                }
                0
            }
            89 | 267 => {
                let (dir, ptr, buf, size) = if n == 89 { (AT_FDCWD, a, b, c) } else { (a as i32, b, c, d) };
                if size as i32 <= 0 { return Err(22); }
                let path = self.files.with(|f| f.path(svc, &self.env, &self.cwd.with(|s| s.clone()),
                    dir, &self.string(ptr)?, FinalLink::Keep))?;
                let entry = svc.search(&self.env, &path)?;
                let links = self.env.links(svc)?;
                let link = links.as_ref().and_then(|links| links.get(&path))
                    .ok_or(if entry == iface_environment::FileEntry::Absent { 2 } else { 22 })?;
                let n = link.target.len().min(size as usize);
                self.store(buf, &link.target[..n])?;
                n as i64
            }
            97 => self.limits(a, b)?,
            98 => self.getrusage(svc, id, a as i32, b)?,
            102 | 104 | 107 | 108 => i64::from(GUEST_ID),
            115 => {
                // File views use one primary gid. The supplementary list is empty for
                // both the count query and the read, so neither needs a user buffer.
                if (a as i32) < 0 {
                    return Err(22);
                }
                0
            }
            105 | 106 => match a as u32 {
                GUEST_ID => 0,
                u32::MAX => return Err(22),
                _ => return Err(1),
            },
            // All three IDs have the same unprivileged value in this environment.
            // POSIX_SPAWN_RESETIDS resets just the effective ID before exec.
            117 | 119 => {
                if [a, b, c].iter().any(|&id| !matches!(id as u32, GUEST_ID | u32::MAX)) {
                    return Err(1);
                }
                0
            }
            110 => i64::from(self.parent_pid),
            111 => self.threads.job.with(|job| i64::from(job.group)),
            109 => self.setpgid(svc, a as i32, b as i32)?,
            112 => self.setsid(svc)?,
            121 | 124 => {
                let group = if a == 0 { self.threads.clone() } else {
                    svc.tasks.with(|t| t.get(&(a as i32)).filter(|t| t.environment == self.env.id).map(|t| t.threads.clone())).ok_or(3)?
                };
                group.job.with(|j| i64::from(if n == 121 { j.group } else { j.session }))
            }
            158 => self.arch(a, b)?,
            217 => {
                let bytes = self.files.with(|files| {
                    files.entries(svc, &self.env, a as i32, c.min(IO_CHUNK as u64) as usize)
                })?;
                self.store(b, &bytes)?;
                bytes.len() as i64
            }
            201 => {
                let seconds = svc.clock_ns(0)? / 1_000_000_000;
                if a != 0 {
                    self.store(a, &seconds.to_le_bytes())?;
                }
                seconds as i64
            }
            96 => {
                if a != 0 {
                    self.write_duration(a, svc.clock_ns(0)?, 1000)?;
                }
                if b != 0 {
                    self.store(b, &[0; 8])?;
                }
                0
            }
            228 => {
                self.write_duration(b, svc.clock_ns(a)?, 1)?;
                0
            }
            273 => {
                if b != 24 {
                    return Err(22);
                }
                0
            }
            302 => {
                if a != 0 || c != 0 {
                    return Err(1);
                }
                self.limits(b, d)?
            }
            318 => {
                if c & !3 != 0 {
                    return Err(22);
                }
                let mut data = user_memory::zeroed_bytes(b.min(IO_CHUNK as u64) as usize).map_err(|_| 12)?;
                svc.entropy.fill(&mut data).map_err(|_| 5)?;
                self.store(a, &data)?;
                data.len() as i64
            }
            CALL => {
                let name = self.string(a)?;
                if name.is_empty() || c > IO_CHUNK as u64 {
                    return Err(22);
                }
                let mut data = user_memory::zeroed_bytes(c as usize).map_err(|_| 12)?;
                self.fetch(b, &mut data)?;
                let args = serde_json::from_slice::<Vec<Value>>(&data).map_err(|_| 22)?;
                let slot = match svc.env.find(&self.env, &name) {
                    Ok(slot) => slot,
                    Err(EnvironmentError::Unknown) => svc
                        .env
                        .declare(&self.env, &name, TargetKind::Interface, None)
                        .map_err(|_| 22)?,
                    Err(_) => return Err(22),
                };
                return Ok(Action::Invoke {
                    slot,
                    args,
                    out: d,
                    cap: e,
                });
            }
            _ => return Err(38),
        };
        Ok(Action::Value(val))
    }
}
