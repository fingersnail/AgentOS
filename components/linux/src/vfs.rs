mod file_times;
mod directory;
use directory::{Directory, VirtualChild};
mod symlinks;
pub(crate) use symlinks::{FinalLink, JobEnvironment};
mod scoped_file;
mod locks;
pub(super) mod unix;
pub(super) use locks::LockWait;
mod shared_file;
pub(super) use scoped_file::{LocalFile, PendingFile};
use super::*;
use alloc::collections::BTreeSet;
use iface_environment::{Binding, FileEntry, LocalCreate, Region, Slot, Target};

// Aliases of the same backing slice share one logical EOF and serialize append,
// truncate and reads. An open descriptor retains the slice selected by open.
type BackingKey = (ObjectId, u64, u64);
#[derive(Default)]
struct FixedBackings {
    files: BTreeMap<BackingKey, Arc<RegionFile>>,
    insertions_until_sweep: usize,
}

impl FixedBackings {
    fn file(&mut self, region: &Region) -> &Arc<RegionFile> {
        if self.insertions_until_sweep == 0 {
            // With no open handle and the original EOF, a later lookup can
            // reconstruct all state. A short or empty file must retain its EOF.
            self.files.retain(|_, file| {
                Arc::strong_count(file) > 1 || file.committed.load(Ordering::Acquire) != file.region.length
            });
            self.insertions_until_sweep = self.files.len().max(64);
        }
        let key = (region.object.clone(), region.offset, region.length);
        self.files.entry(key).or_insert_with(|| {
            self.insertions_until_sweep -= 1;
            Arc::new(RegionFile::new(region.clone()))
        })
    }
}

pub(super) struct FileView {
    fixed: Arc<ThreadLock<FixedBackings>>,
    open: Arc<scoped_file::OpenFiles>,
}
pub(super) struct RegionFile {
    pub region: Region,
    pub committed: AtomicU64,
    pub(super) local: Option<LocalFile>,
    transfer: ServiceState<()>,
}
impl FileView {
    pub fn truncate(&self, svc: &Linux, env: &ObjectId, image: &elf::Image, path: &str, size: u64) -> Sys<()> {
        let b = match svc.search(env, path)? {
            FileEntry::Directory => return Err(21), FileEntry::Absent => return Err(2), FileEntry::File(b) => b,
        };
        let Target::Region(r) = &b.target else { return Err(2) };
        if readonly::is(&r.object.kind) { return Err(30); }
        if svc.mode(env, path, Some(r))? & 0o200 == 0 { return Err(13); }
        let file = self.bound(svc, env, path, b.slot, r)?;
        let _interest = file.interest(image)?;
        file.truncate(image, size)
    }
    pub(super) fn new() -> Self {
        Self { fixed: Arc::new(ThreadLock::new(FixedBackings::default())), open: Arc::new(ThreadLock::new(BTreeMap::new())) }
    }
    fn file(&self, region: &Region) -> Arc<RegionFile> {
        self.fixed.with(|fixed| fixed.file(region).clone())
    }
    pub(super) fn initialize_empty(&self, region: &Region) {
        self.fixed.with(|fixed| fixed.file(region).committed.store(0, Ordering::Relaxed));
    }
    fn create_local(&self, svc: &Linux, env: &ObjectId, path: &str, mode: u64) -> Sys<LocalCreate> {
        let capacity = iface_object::PAGE_SIZE;
        let object = svc
            .objects
            .create(
                REGION,
                ObjectData {
                    bytes: user_memory::zeroed_bytes(capacity).map_err(|_| 12)?,
                    references: Vec::new(),
                },
            )
            .map_err(mapping::capacity_errno)?
            .id;
        let region = Region {
            object: object.clone(),
            offset: 0,
            length: capacity as u64,
        };
        let key = (object.clone(), 0, region.length);
        self.initialize_empty(&region);
        let outcome = svc
            .env
            .create_local_file(env, path, (mode & 0o777) as u16, region)
            .map_err(path::path_errno);
        if !matches!(&outcome, Ok(LocalCreate::Created(_))) {
            self.fixed.with(|fixed| fixed.files.remove(&key));
            svc.objects.delete(&object).map_err(mapping::read_errno)?;
        }
        outcome
    }

    fn committed_len(&self, region: &Region) -> u64 {
        let key = (region.object.clone(), region.offset, region.length);
        self.fixed.with(|fixed| {
            fixed.files
                .get(&key)
                .map_or(region.length, |file| file.committed.load(Ordering::Acquire))
        })
    }
}
impl iface_harness::FileMetadata for Linux {
    fn committed_len(&self, region: &Region) -> u64 {
        self.file_view.committed_len(region)
    }
}
impl RegionFile {
    pub(super) fn shared(&self) -> Option<(&LocalFile, &shared_file::SharedFile)> {
        let local = self.local.as_ref()?;
        Some((local, local.state.shared.get()?))
    }

    pub(super) fn interest(self: &Arc<Self>, image: &elf::Image) -> Sys<Option<WriterInterest>> {
        if self.local.is_none() || self.shared().is_some() { return Ok(None) }
        let marker = Arc::new(());
        self.engage(image, &marker)?;
        Ok(self.shared().is_none().then(|| WriterInterest {
            regions: Arc::downgrade(&image.regions), _handle: marker,
        }))
    }

    pub(super) fn with_transfer<R>(&self, run: impl FnOnce() -> R) -> R {
        self.transfer.with(|_| run())
    }

    pub(super) fn new(region: Region) -> Self {
        Self {
            committed: AtomicU64::new(region.length),
            local: None,
            region,
            transfer: ServiceState::new(()),
        }
    }

    pub(super) fn backing(&self) -> alloc::borrow::Cow<'_, Region> {
        self.local.as_ref().map_or(alloc::borrow::Cow::Borrowed(&self.region),
            |l| alloc::borrow::Cow::Owned(l.backing()))
    }

    fn size(&self, image: &elf::Image) -> u64 {
        image.regions.with(|r| r.file_size(self))
    }

    fn truncate(self: &Arc<Self>, image: &elf::Image, size: u64) -> Sys<()> {
        self.transfer.with(|_| {
            image
                .regions
                .with(|r| self.truncate_in(r, Some(&*image.space), size))
        })
    }

    pub(super) fn truncate_in(
        self: &Arc<Self>,
        r: &mut mapping::Regions,
        space: Option<&dyn iface_domain::AddressSpace>,
        size: u64,
    ) -> Sys<()> {
        if readonly::is(&self.region.object.kind) {
            return Err(30);
        }
        if let Some((local, shared)) = self.shared() {
            return shared.truncate(local, size);
        }
        let old = r.file_size(self);
        if old != size {
            let from = size.min(old);
            let len = usize::try_from(size.abs_diff(old)).map_err(|_| 28)?;
            r.change_file(self, size, |r, backing| r.edit_file(space, backing, from, len, None))?;
        }
        Ok(())
    }

    fn write(
        self: &Arc<Self>,
        image: &elf::Image,
        offset: &mut u64,
        append: bool,
        bytes: &[u8],
    ) -> Sys<usize> {
        image
            .regions
            .with(|r| self.write_in(r, Some(&*image.space), offset, append, bytes))
    }
    pub(super) fn write_in(
        self: &Arc<Self>,
        r: &mut mapping::Regions,
        space: Option<&dyn iface_domain::AddressSpace>,
        offset: &mut u64,
        append: bool,
        bytes: &[u8],
    ) -> Sys<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if let Some((local, shared)) = self.shared() {
            return shared.write(local, offset, append, bytes);
        }
        let size = r.file_size(self);
        let start = if append { size } else { *offset };
        let n = if self.local.is_some() {
            bytes.len()
        } else {
            self.region.length.saturating_sub(start).min(bytes.len() as u64) as usize
        };
        if n == 0 { return Err(28); }
        let end = start.checked_add(n as u64).ok_or(27)?;
        r.change_file(self, size.max(end), |r, backing| {
            if start > size {
                r.edit_file(space, backing, size, usize::try_from(start - size).map_err(|_| 28)?, None)?;
            }
            r.edit_file(space, backing, start, n, Some(&bytes[..n]))
        })?;
        *offset = end;
        Ok(n)
    }
}

#[derive(Clone)]
enum Node {
    Ptmx(Slot),
    Slave(Arc<pty::Pair>),
    Terminal(Arc<pty::End>),
    Device(Slot, MemDevice, mem_device::OpenIo),
    Input,
    Output,
    Pipe(Arc<pipe::End>),
    Socket(Arc<unix::End>),
    Directory(Directory),
    Region(Slot, Arc<RegionFile>),
}
pub(super) struct Fd {
    open_locks: Option<locks::OpenLocks>,
    immutable: Option<mapping::FileSnapshot>,
    node: Node,
    offset: u64,
    mode: u64,
    append: bool,
    nonblock: bool,
}
#[derive(Clone)]
pub(super) struct WriterInterest {
    regions: Weak<ServiceState<Box<mapping::Regions>>>,
    _handle: Arc<()>,
}

// Descendants inherit their job's path policy and file-lock namespace even when
// they receive separate descriptor tables. POSIX lock ownership stays per table.
struct FileContext {
    environment: ObjectId,
    locks: Arc<file_locks::Locks>,
    closed_paths: bool,
}

pub struct Files {
    // Inherited writable fds register in their new address space on first use.
    local_writers: BTreeMap<i32, Option<WriterInterest>>,
    context: Arc<FileContext>,
    owner: u64,
    used_posix: bool,
    transit: Option<Arc<unix::Transit>>,
    fds: BTreeMap<i32, Arc<ServiceState<Fd>>>,
    cloexec: BTreeSet<i32>,
}
#[derive(Clone, Copy)]
enum OpenRequest<'a> {
    FileTool,
    Process(&'a FileContext),
}

pub enum Lookup<T = i32> {
    Found(T),
    Missing(Slot, String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_flags_follow_the_open_description_and_cloexec_follows_the_descriptor() {
        let mut f = Files::new();
        assert_eq!(f.pipe(4), Err(22));
        let [rd, wr] = f.pipe(0x80800).unwrap();
        let copy = f.fcntl(wr, 0, 0).unwrap() as i32;
        assert_eq!(f.fcntl(rd, 3, 0), Ok(0x800));
        assert_eq!(f.fcntl(copy, 3, 0), Ok(0x801));
        f.fcntl(copy, 4, 0).unwrap();
        assert_eq!(f.fcntl(wr, 3, 0), Ok(1));
        f.on_exec();
        assert_eq!(f.fcntl(wr, 1, 0), Err(9));
        assert_eq!(f.fcntl(copy, 1, 0), Ok(0));
    }

    #[test]
    fn fork_shares_open_file_offsets_and_exec_closes_only_marked_descriptors() {
        let mut parent = Files::new();
        let inherited = parent.fcntl(1, 0, 3).unwrap() as i32;
        let marked = parent.fcntl(1, 1030, 3).unwrap() as i32;
        let mut child = parent.fork();
        child.fds[&inherited].with(|file| file.offset = 17);
        child.on_exec();
        assert_eq!(child.fcntl(marked, 1, 0), Err(9));
        assert_eq!(parent.fcntl(marked, 1, 0), Ok(1));
        assert_eq!(parent.fds[&1].with(|file| file.offset), 17);
        assert_eq!(child.fcntl(inherited, 1, 0), Ok(0));
    }
}

impl Fd {
    /// Hold the slice across chunks and iovecs of a single regular-file request.
    /// Separate opens through aliases must agree on the append offset.
    pub fn transfer(
        &mut self,
        write: bool,
        len: u64,
        buffered: impl FnOnce(&mut Self) -> Sys<i64>,
    ) -> Sys<i64> {
        let Node::Region(_, file) = &self.node else {
            return self.transfer_stream(write, len, buffered);
        };
        if readonly::is(&file.region.object.kind) {
            return buffered(self);
        }
        let file = file.clone();
        file.transfer.with(|_| buffered(self))
    }

    // Keep device dispatch behind the existing regular-file decision. The
    // regular path takes only the region lock it already needs for this open.
    #[inline(never)]
    fn transfer_stream(
        &mut self,
        write: bool,
        len: u64,
        buffered: impl FnOnce(&mut Self) -> Sys<i64>,
    ) -> Sys<i64> {
        match &self.node {
            Node::Device(_, _, mem_device::OpenIo::Discard) => {
                mem_device::OpenIo::discard(write, self.mode, len)
            }
            _ => buffered(self),
        }
    }

    pub fn is_regular(&self) -> bool {
        matches!(self.node, Node::Region(..))
    }

    pub fn is_pipe(&self) -> bool {
        matches!(self.node, Node::Pipe(_))
    }

    pub fn read_into(
        &mut self,
        image: &elf::Image,
        out: &mut [u8],
        at: Option<u64>,
        wake: &Arc<pipe::Wake>,
        copy: impl FnOnce(&[u8]) -> Sys<usize>,
    ) -> Sys<usize> {
        if self.mode == 1 {
            return Err(9);
        }
        let file = match &self.node {
            Node::Input => return Ok(0),
            Node::Terminal(end) => {
                if at.is_some() { return Err(29); }
                let n = end.read(out, self.nonblock, wake)?;
                return copy(&out[..n]);
            }
            Node::Device(_, _, mem_device::OpenIo::Discard) => return Ok(0),
            Node::Device(_, _, mem_device::OpenIo::Entropy(entropy)) => {
                entropy.fill(out).map_err(|_| 5)?;
                return copy(out);
            }
            Node::Socket(end) => {
                if at.is_some() { return Err(29); }
                let (n, _) = end.receive(out, self.nonblock, wake)?;
                return copy(&out[..n]);
            }
            Node::Pipe(end) => {
                if at.is_some() {
                    return Err(29);
                }
                let count = end.read(out, self.nonblock, wake)?;
                return copy(&out[..count]);
            }
            Node::Directory(_) => return Err(21),
            Node::Region(_, file) => file,
            _ => return Err(9),
        };
        let offset = at.unwrap_or(self.offset);
        let available = if let Some((local, shared)) = file.shared() {
            shared.read(local, offset, out)?
        } else {
            image.regions.with(|r| {
                let n = r.file_size(file).saturating_sub(offset).min(out.len() as u64) as usize;
                if n != 0 {
                    if readonly::is(&file.region.object.kind) {
                        r.read_immutable(&mut self.immutable, &file.region, offset, &mut out[..n])?;
                    } else {
                        let backing = r.file_backing(file);
                        r.read_file(Some(&*image.space), &backing, offset, &mut out[..n])?;
                    }
                }
                Ok::<_, i32>(n)
            })?
        };
        // The destination may have been protected or unmapped during the file read.
        // Advance the shared descriptor only for bytes accepted by the current mapping.
        let copied = copy(&out[..available])?;
        if at.is_none() {
            self.offset += copied as u64;
        }
        Ok(copied)
    }
    pub fn write(
        &mut self,
        image: &elf::Image,
        bytes: &[u8],
        mut at: Option<u64>,
        stdout: &output::Output,
        wake: &Arc<pipe::Wake>,
    ) -> Result<usize, i32> {
        if self.mode == 0 {
            return Err(9);
        }
        let file = match &self.node {
            Node::Terminal(end) => {
                if at.is_some() { return Err(29); }
                return end.write(bytes, self.nonblock, wake);
            }
            Node::Socket(end) => {
                if at.is_some() { return Err(29); }
                return end.send(bytes, Vec::new(), self.nonblock, wake);
            }
            Node::Pipe(end) => {
                return if at.is_some() {
                    Err(29)
                } else {
                    end.write(bytes, self.nonblock, wake)
                };
            }
            Node::Device(..) => return Ok(bytes.len()),
            Node::Output => {
                return stdout.append(bytes);
            }
            Node::Region(_, file) => file,
            _ => return Err(9),
        };
        // Linux applies O_APPEND to positional writes while preserving the descriptor offset.
        file.write(image, at.as_mut().unwrap_or(&mut self.offset), self.append, bytes)
    }
}

impl Files {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::for_process(ObjectId { kind: "environment".into(), random: 1 }, file_locks::Locks::new(), false)
    }

    pub(super) fn for_process(environment: ObjectId, locks: Arc<file_locks::Locks>, closed_paths: bool) -> Self {
        let mut files = Self {
            owner: locks.new_owner(),
            context: Arc::new(FileContext { environment, locks, closed_paths }),
            used_posix: false,
            transit: None,
            local_writers: BTreeMap::new(),
            fds: BTreeMap::new(),
            cloexec: BTreeSet::new(),
        };
        for node in [Node::Input, Node::Output, Node::Output] {
            let mode = if matches!(node, Node::Input) { 0 } else { 1 };
            files
                .insert(Fd {
                    open_locks: None,
                    immutable: None,
                    node,
                    offset: 0,
                    mode,
                    append: false,
                    nonblock: false,
                })
                .unwrap();
        }
        files
    }
    fn insert(&mut self, fd: Fd) -> Result<i32, i32> {
        let n = (0..1024).find(|n| !self.fds.contains_key(n)).ok_or(24)?;
        self.fds.insert(n, Arc::new(ServiceState::new(fd)));
        Ok(n)
    }
    pub fn pipe(&mut self, flags: u64) -> Sys<[i32; 2]> {
        let [r, w] = pipe::End::pair();
        self.pair(flags, [(Node::Pipe(r), 0), (Node::Pipe(w), 1)])
    }
    pub fn socket_pair(&mut self, family: u64, kind: u64, protocol: u64) -> Sys<[i32; 2]> {
        if family != 1 {
            return Err(97);
        }
        if kind & 15 != 1 || protocol != 0 {
            return Err(93);
        }
        let [a, b] = unix::End::pair(self.transit.get_or_insert_with(unix::Transit::new));
        self.pair(kind & !15, [(Node::Socket(a), 2), (Node::Socket(b), 2)])
    }
    pub fn is_socket(&self, fd: i32) -> Sys<()> {
        self.fds.get(&fd).ok_or(9)?.with(|f| {
            if matches!(f.node, Node::Socket(_)) {
                Ok(())
            } else {
                Err(88)
            }
        })
    }
    fn pair(&mut self, flags: u64, nodes: [(Node, u64); 2]) -> Sys<[i32; 2]> {
        if flags & !(0x800 | 0x80000) != 0 {
            return Err(22);
        }
        let mut free = (0..1024).filter(|fd| !self.fds.contains_key(fd));
        let fds = [free.next().ok_or(24)?, free.next().ok_or(24)?];
        for (i, (node, mode)) in nodes.into_iter().enumerate() {
            self.fds.insert(
                fds[i],
                Arc::new(ServiceState::new(Fd {
                    open_locks: None,
                    immutable: None,
                    node,
                    offset: 0,
                    mode,
                    append: false,
                    nonblock: flags & 0x800 != 0,
                })),
            );
            if flags & 0x80000 != 0 {
                self.cloexec.insert(fds[i]);
            }
        }
        Ok(fds)
    }
    pub fn poll(&self, fd: i32, events: i16, wake: &Arc<pipe::Wake>) -> i16 {
        self.fds.get(&fd).map_or(32, |f| {
            f.with(|f| match &f.node {
                Node::Terminal(end) => end.poll(events, wake),
                Node::Pipe(p) => p.poll(events, wake),
                Node::Socket(end) => end.poll(events, wake),
                _ => events & (pipe::IN | pipe::OUT),
            })
        })
    }
    fn device_node(svc: &Linux, slot: Slot, interface: &iface_environment::Interface) -> Sys<Node> {
        if pty::is_master_device(interface) { return Ok(Node::Ptmx(slot)); }
        let device = MemDevice::bound(interface).ok_or(19)?;
        Ok(Node::Device(slot, device, device.open(&svc.entropy)))
    }
    fn slave_node(svc: &Linux, env: &ObjectId, path: &str, flags: u64) -> Sys<Node> {
        let name = path.strip_prefix("/dev/pts/").ok_or(2)?;
        let number = name.parse::<u32>().map_err(|_| 2)?;
        if number.to_string() != name { return Err(2); }
        let pair = svc.terminals.get(env, number)?;
        if flags & 0x10000 != 0 { return Err(20); }
        if flags & 0o300 == 0o300 { return Err(17); }
        Ok(Node::Slave(pair))
    }
    pub fn terminal(&self, fd: i32) -> Sys<Arc<pty::End>> {
        self.description(fd)?.with(|f| match &f.node {
            Node::Terminal(end) => Ok(end.clone()),
            _ => Err(25),
        })
    }
    pub fn open_peer(&mut self, end: &pty::End, flags: u64) -> Sys<i64> {
        if end.master.is_none() { return Err(25); }
        if flags & !(3 | 0x100 | 0x800 | 0x80000) != 0 || flags & 3 == 3 { return Err(22); }
        let fd = self.insert(Fd {
            open_locks: None,
            immutable: None,
            node: Node::Terminal(end.pair.slave()?),
            offset: 0,
            mode: flags & 3,
            append: false,
            nonblock: flags & 0x800 != 0,
        })?;
        if flags & 0x80000 != 0 { self.cloexec.insert(fd); }
        Ok(i64::from(fd))
    }
    pub fn path(&self, svc: &Linux, env: &JobEnvironment, cwd: &str, dir: i32, path: &str, last: FinalLink) -> Result<String, i32> {
        if path.is_empty() {
            return Err(2);
        }
        let base = if path.starts_with('/') {
            String::new()
        } else if dir == AT_FDCWD {
            String::from(cwd)
        } else {
            self.fds.get(&dir).ok_or(9)?.with(|f| match &f.node {
                Node::Directory(dir) => dir.current_name(svc, env)?.ok_or(2),
                _ => Err(20),
            })?
        };
        svc.resolve_name(env, &base, path, last)
    }
    fn lookup(
        svc: &Linux,
        env: &ObjectId,
        path: &str,
        flags: u64,
        create_mode: u64,
        request: OpenRequest<'_>,
    ) -> Sys<Lookup<Node>> {
        loop {
            let entry = svc.search(env, path)?;
            if flags & 0o300 == 0o300
                && entry != FileEntry::Absent
                && svc
                    .env
                    .local_directory(env, path)
                    .map_err(path::path_errno)?
                    .is_some()
            {
                return Err(17);
            }
            let mode = flags & 3;
            let node = if entry == FileEntry::Directory {
                if mode != 0 {
                    return Err(21);
                }
                if svc.mode(env, path, None)? & 0o400 == 0 {
                    return Err(13);
                }
                Node::Directory(Directory::open(svc, env, path)?)
            } else if let FileEntry::File(b) = entry {
                match &b.target {
                    Target::Open(_) => return Ok(Lookup::Missing(b.slot, b.name.clone())),
                    Target::Region(region) => {
                        if readonly::is(&region.object.kind) && (mode != 0 || flags & 0x200 != 0) {
                            return Err(30);
                        }
                        if flags & 0x10000 != 0 {
                            return Err(20);
                        }
                        let needed = match mode {
                            0 => 4,
                            1 => 2,
                            2 => 6,
                            _ => return Err(22),
                        };
                        if svc.mode(env, path, Some(region))? >> 6 & needed != needed {
                            return Err(13);
                        }
                        Node::Region(b.slot, svc.file_view.bound(svc, env, path, b.slot, region)?)
                    }
                    Target::Interface(interface) => {
                        if flags & 0x10000 != 0 { return Err(20); }
                        if flags & 0o300 == 0o300 { return Err(17); }
                        let needed = match mode { 0 => 4, 1 => 2, 2 => 6, _ => return Err(22) };
                        if svc.mode(env, path, None)? >> 6 & needed != needed { return Err(13); }
                        Self::device_node(svc, b.slot, interface)?
                    }
                }
            } else {
                if path.starts_with("/dev/pts/") {
                    return Ok(Lookup::Found(Self::slave_node(svc, env, path, flags)?));
                }
                if matches!(request, OpenRequest::Process(_)) && path == "/dev/ptmx" {
                    svc.env.bind_file_device(env, path, pty::CALL_NAME).map_err(path::path_errno)?;
                    continue;
                }
                if matches!(request, OpenRequest::Process(_)) && let Some(device) = MemDevice::at(path) {
                    svc.env.bind_file_device(env, path, device.name()).map_err(path::path_errno)?;
                    continue;
                }
                if flags & 0x10000 != 0 {
                    return Err(2);
                }
                let permissions = (flags & 0o100 != 0).then_some((create_mode & 0o777) as u16);
                let entry = if matches!(request, OpenRequest::Process(context) if context.closed_paths) {
                    if svc.env.local_directory(env, path).map_err(path::path_errno)?.is_none() {
                        if permissions.is_some() {
                            svc.parent_writable(env, path)?;
                        }
                        return Err(2);
                    }
                    FileEntry::Absent
                } else {
                    svc.env.probe_external_open(env, path, permissions).map_err(path::path_errno)?
                };
                if entry == FileEntry::Absent {
                    if flags & 0o100 == 0 {
                        return Err(2);
                    }
                    match svc.file_view.create_local(svc, env, path, create_mode)? {
                        LocalCreate::Created(Binding {
                            slot,
                            target: Target::Region(region),
                            ..
                        }) => {
                            return Ok(Lookup::Found(Node::Region(
                                slot,
                                svc.file_view.bound(svc, env, path, slot, &region)?,
                            )));
                        }
                        LocalCreate::Created(_) => return Err(5),
                        LocalCreate::Occupied => continue,
                        LocalCreate::Outside => continue,
                    }
                }
                let FileEntry::File(binding) = entry else { continue };
                if !matches!(binding.target, Target::Open(_)) {
                    continue;
                }
                return Ok(Lookup::Missing(binding.slot, binding.name));
            };
            return Ok(Lookup::Found(node));
        }
    }
    pub(super) fn lookup_region(
        svc: &Linux,
        env: &ObjectId,
        path: &str,
        create_mode: Option<u16>,
    ) -> Sys<Lookup<Arc<RegionFile>>> {
        let flags = if create_mode.is_some() { 1 | 0o100 | 0o1000 } else { 0 };
        let mode = u64::from(create_mode.unwrap_or(0));
        match Self::lookup(svc, env, path, flags, mode, OpenRequest::FileTool)? {
            Lookup::Found(Node::Region(_, file)) => Ok(Lookup::Found(file)),
            Lookup::Found(Node::Directory(_)) => Err(21),
            Lookup::Found(_) => Err(19),
            Lookup::Missing(slot, name) => Ok(Lookup::Missing(slot, name)),
        }
    }
    pub fn open(
        &mut self,
        svc: &Linux,
        env: &ObjectId,
        path: &str,
        flags: u64,
        create_mode: u64,
        image: &elf::Image,
    ) -> Result<Lookup, i32> {
        let mode = flags & 3;
        let node = match Self::lookup(svc, env, path, flags, create_mode, OpenRequest::Process(&self.context))? {
            Lookup::Missing(slot, name) => return Ok(Lookup::Missing(slot, name)),
            Lookup::Found(node) => node,
        };
        let node = match node {
            Node::Ptmx(slot) => Node::Terminal(svc.terminals.allocate(env, slot)?),
            Node::Slave(pair) => Node::Terminal(pair.slave()?),
            node => node,
        };
        let writer = match &node {
            Node::Region(_, file) if mode != 0 => Some(file.clone()),
            _ => None,
        };
        let fd = self.insert(Fd {
            open_locks: None,
            immutable: None,
            node,
            offset: 0,
            mode,
            append: flags & 0x400 != 0,
            nonblock: flags & 0x800 != 0,
        })?;
        if let Some(file) = writer {
            let registered = file.interest(image).and_then(|interest| {
                if flags & 0x200 != 0 { file.truncate(image, 0)?; }
                Ok(interest)
            });
            match registered {
                Ok(Some(interest)) => { self.local_writers.insert(fd, Some(interest)); }
                Ok(None) => {}
                Err(errno) => { self.fds.remove(&fd); return Err(errno); }
            }
        }
        if flags & 0x80000 != 0 {
            self.cloexec.insert(fd);
        }
        Ok(Lookup::Found(fd))
    }
    pub fn fd_path(&self, env: &ObjectId, svc: &Linux, fd: i32) -> Sys<String> {
        self.fds.get(&fd).ok_or(9)?.with(|f| match &f.node {
            Node::Terminal(end) => match end.master {
                Some(slot) => svc.env.resolve(env, slot).map_err(|_| 2)?.path.ok_or(2),
                None => Ok(format!("/dev/pts/{}", end.pair.id)),
            },
            Node::Directory(dir) => dir.current_name(svc, env)?.ok_or(2),
            Node::Region(slot, file) => {
                let b = svc.env.resolve(env, *slot).map_err(|_| 2)?;
                if b.target != Target::Region(file.backing().into_owned()) {
                    return Err(116);
                }
                b.path.ok_or(2)
            }
            _ => Err(22),
        })
    }
    pub(super) fn region_objects(&self, image: &elf::Image) -> BTreeSet<ObjectId> {
        self.fds
            .values()
            .filter_map(|fd| {
                fd.with(|f| match &f.node {
                    Node::Region(_, file) => Some(image.regions.with(|r| r.file_backing(file).object.clone())),
                    _ => None,
                })
            })
            .collect()
    }
    pub fn mapping_file(&self, fd: i32) -> Sys<(Arc<RegionFile>, u64)> {
        self.fds.get(&fd).ok_or(9)?.with(|f| match &f.node {
            Node::Region(_, file) => Ok((file.clone(), f.mode)),
            _ => Err(19),
        })
    }
    pub fn description(&self, fd: i32) -> Sys<Arc<ServiceState<Fd>>> {
        self.fds.get(&fd).cloned().ok_or(9)
    }
    pub fn for_io(&mut self, fd: i32, write: bool, image: &elf::Image) -> Sys<Arc<ServiceState<Fd>>> {
        let description = self.description(fd)?;
        if write && let Some(interest) = self.local_writers.get(&fd)
            && !interest.as_ref().is_some_and(|i| i.regions.as_ptr() == Arc::as_ptr(&image.regions)) {
            let (file, _) = self.mapping_file(fd)?;
            if let Some(next) = file.interest(image)? {
                self.local_writers.insert(fd, Some(next));
            } else {
                self.local_writers.remove(&fd);
            }
        }
        Ok(description)
    }

    pub fn close(&mut self, fd: i32) -> Sys<()> {
        self.local_writers.remove(&fd);
        self.cloexec.remove(&fd);
        let desc = self.fds.remove(&fd).ok_or(9)?;
        self.release_posix(&desc);
        drop(desc);
        if let Some(transit) = &self.transit { transit.collect(); }
        Ok(())
    }
    pub fn close_range(
        &mut self,
        first: u32,
        last: u32,
        mark: bool,
        p: &Process,
        svc: &Linux,
    ) -> Sys<()> {
        let descriptors: Vec<_> = self
            .fds
            .keys()
            .copied()
            .filter(|&fd| (first..=last).contains(&(fd as u32)))
            .collect();
        for fd in descriptors {
            if mark {
                self.cloexec.insert(fd);
            } else {
                self.sync_fd(fd, p, svc, true)?;
                self.close(fd)?;
            }
        }
        Ok(())
    }
    // fsync and fdatasync publish the current file-region version for other readers.
    pub fn sync_fd(&self, fd: i32, p: &Process, svc: &Linux, last_only: bool) -> Sys<()> {
        let node = self.fds.get(&fd).ok_or(9)?.with(|f| f.node.clone());
        if last_only
            && self.fds.iter().any(|(&other, f)| {
                other != fd
                    && f.with(|f| match (&node, &f.node) {
                        (Node::Output, Node::Output) => true,
                        (Node::Region(_, a), Node::Region(_, b)) => {
                            Arc::ptr_eq(a, b)
                        }
                        _ => false,
                    })
            })
        {
            return Ok(());
        }
        match node {
            Node::Region(_, ref file) if file.shared().is_some() => {
                let (local, shared) = file.shared().unwrap();
                shared.sync(local)
            }
            Node::Region(_, file) => p
                .image
                .regions
                .with(|r| {
                    let object = r.file_backing(&file).object.clone();
                    r.sync(
                        &*p.image.space,
                        Some(&[object].into_iter().collect()),
                    )
                })
                .map_err(mapping::read_errno),
            Node::Output => p.stdout.sync(&*svc.objects).map_err(mapping::read_errno),
            _ if last_only => Ok(()),
            _ => Err(22),
        }
    }
    pub fn replace_fd(
        &mut self,
        from: i32,
        to: i32,
        flags: bool,
        p: &Process,
        svc: &Linux,
    ) -> Sys<i64> {
        if self.fds.contains_key(&from) && from != to && self.fds.contains_key(&to) {
            self.sync_fd(to, p, svc, true)?;
        }
        self.dup(from, to, flags)
    }
    pub fn ftruncate(&mut self, image: &elf::Image, fd: i32, size: u64) -> Sys<()> {
        self.for_io(fd, true, image)?.with(|f| match &f.node {
            Node::Region(_, file) if f.mode != 0 => file.truncate(image, size),
            _ => Err(22),
        })
    }
    pub fn on_exec(&mut self) {
        for fd in core::mem::take(&mut self.cloexec) {
            let _ = self.close(fd);
        }
    }
    pub fn dup(&mut self, fd: i32, target: i32, cloexec: bool) -> Sys<i64> {
        let file = self.fds.get(&fd).ok_or(9)?.clone();
        if !(0..1024).contains(&target) {
            return Err(9);
        }
        if fd != target {
            if let Some(interest) = self.local_writers.get(&fd).cloned() {
                self.local_writers.insert(target, interest);
            } else {
                self.local_writers.remove(&target);
            }
            if let Some(old) = self.fds.insert(target, file) {
                self.release_posix(&old);
                drop(old);
                if let Some(transit) = &self.transit { transit.collect(); }
            }
            if cloexec {
                self.cloexec.insert(target);
            } else {
                self.cloexec.remove(&target);
            }
        }
        Ok(i64::from(target))
    }
    pub fn fcntl(&mut self, fd: i32, cmd: u64, arg: u64) -> Sys<i64> {
        let f = self.fds.get(&fd).ok_or(9)?;
        match cmd {
            0 | 1030 => {
                if arg >= 1024 {
                    return Err(22);
                }
                let target = (arg as i32..1024)
                    .find(|n| !self.fds.contains_key(n))
                    .ok_or(24)?;
                self.dup(fd, target, cmd == 1030)
            }
            1 => Ok(i64::from(self.cloexec.contains(&fd))),
            2 => {
                if arg & 1 != 0 {
                    self.cloexec.insert(fd);
                } else {
                    self.cloexec.remove(&fd);
                }
                Ok(0)
            }
            3 => Ok(f.with(|f| {
                (f.mode | (f.append as u64) * 0x400 | (f.nonblock as u64) * 0x800) as i64
            })),
            4 => {
                f.with(|f| {
                    f.append = arg & 0x400 != 0;
                    f.nonblock = arg & 0x800 != 0;
                });
                Ok(0)
            }
            _ => Err(22),
        }
    }
    pub fn seek(&mut self, image: &elf::Image, fd: i32, n: i64, whence: u64) -> Result<u64, i32> {
        self.fds.get(&fd).ok_or(9)?.with(|f| {
            let base = match (&f.node, whence) {
                (Node::Device(..), 0..=2) => return Ok(0),
                (Node::Input | Node::Output | Node::Pipe(_) | Node::Socket(_), _) => {
                    return Err(29);
                }
                (_, 0) => 0,
                (_, 1) => f.offset,
                (Node::Region(_, file), 2) => file.size(image),
                _ => return Err(22),
            };
            f.offset = base
                .checked_add_signed(n)
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or(22)?;
            Ok(f.offset)
        })
    }
    fn info(
        node: &Node,
        image: &elf::Image,
        svc: &Linux,
        env: &ObjectId,
        path: Option<&str>,
    ) -> Result<(u32, u64, u64), i32> {
        Ok(match node {
            Node::Ptmx(slot) => (0o20666, 0, u64::from(*slot) + 3),
            Node::Slave(pair) => (0o20620, 0, u64::from(pair.id) + 3),
            Node::Terminal(end) => match end.master {
                Some(slot) => (0o20666, 0, u64::from(slot) + 3),
                None => (0o20620, 0, u64::from(end.pair.id) + 3),
            },
            Node::Directory(dir) => (0o40000 | u32::from(dir.mode), 4096, dir.inode),
            Node::Input | Node::Output => (0o20666, 0, 2),
            Node::Device(slot, _, _) => {
                let name = svc.env.resolve(env, *slot).ok().and_then(|b| b.path);
                let mode = match path.or(name.as_deref()) {
                    Some(path) => svc.env.file_mode(env, path).map_err(path::environment_io_errno)?.unwrap_or(0o666),
                    None => 0o666,
                };
                (0o20000 | u32::from(mode), 0, u64::from(*slot) + 3)
            }
            Node::Pipe(_) => (0o10600, 0, 2),
            Node::Socket(_) => (0o140600, 0, 2),
            Node::Region(slot, file) => (
                {
                    let resolved;
                    let path = match path {
                        Some(p) => p,
                        None => {
                            resolved = svc.env.resolve(env, *slot).ok().and_then(|b| b.path);
                            resolved.as_deref().unwrap_or("")
                        }
                    };
                    0o100000 | u32::from(svc.mode(env, path, Some(&file.region))?)
                },
                file.size(image),
                u64::from(*slot) + 3,
            ),
        })
    }
    pub fn stat(
        &self,
        image: &elf::Image,
        svc: &Linux,
        env: &JobEnvironment,
        fd: i32,
        path: Option<&str>,
    ) -> Result<Lookup<[u8; 144]>, i32> {
        let node = if let Some(path) = path {
            let observation = svc.observe_path(env, path)?;
            let entry = observation.entry;
            if entry == FileEntry::Absent && path.starts_with("/dev/pts/") {
                Self::slave_node(svc, env, path, 0)?
            } else if entry == FileEntry::Directory {
                return Ok(Lookup::Found(Directory::open(svc, env, path)?.record()));
            } else {
                let FileEntry::File(binding) = entry else {
                    if let Some(links) = env.links(svc)?
                        && let Some(link) = links.get(path)
                    {
                        let mut stat = stat_record(0o120777, link.target.len() as u64, link.inode, 1);
                        let times = svc.env.file_times(env, iface_environment::FileTimeTarget::Path(path))
                            .map_err(path::path_errno)?;
                        file_times::write_times(&mut stat, times);
                        return Ok(Lookup::Found(stat));
                    }
                    return Err(2);
                };
                match &binding.target {
                    Target::Region(region) if observation.private_on_write => {
                        // No local open state or writes exist for this immutable source.
                        // Report the permissions that its first writable open would see.
                        let mode = svc.env.file_mode(env, path).map_err(path::environment_io_errno)?.unwrap_or(0o777);
                        let times = svc.env.file_times(env, iface_environment::FileTimeTarget::Window(region))
                            .map_err(path::path_errno)?;
                        let mut stat = stat_record(0o100000 | u32::from(mode), region.length, u64::from(binding.slot) + 3, 1);
                        file_times::write_times(&mut stat, times);
                        return Ok(Lookup::Found(stat));
                    }
                    Target::Region(region) => {
                        Node::Region(binding.slot, svc.file_view.bound(svc, env, path, binding.slot, region)?)
                    }
                    Target::Open(_) => {
                        return Ok(Lookup::Missing(binding.slot, binding.name.clone()));
                    }
                    Target::Interface(interface) => Self::device_node(svc, binding.slot, interface)?,
                }
            }
        } else {
            self.fds.get(&fd).ok_or(9)?.with(|f| f.node.clone())
        };
        if let Node::Directory(dir) = &node { return Ok(Lookup::Found(dir.stat(svc, env)?)); }
        let (mode, size, ino) = Self::info(&node, image, svc, env, path)?;
        let links = match &node {
            Node::Region(_, file) => file.links(ino)?,
            _ => iface_environment::LocalFileLinks { inode: ino, count: 1 },
        };
        let mut stat = stat_record(mode, size, links.inode, links.count);
        let rdev = match &node {
            Node::Device(_, device, _) => Some((1 << 8) | u64::from(device.minor())),
            Node::Ptmx(_) => Some((5 << 8) | 2),
            Node::Terminal(end) if end.master.is_some() => Some((5 << 8) | 2),
            Node::Terminal(end) => Some(pty::slave_device(end.pair.id)),
            Node::Slave(pair) => Some(pty::slave_device(pair.id)),
            _ => None,
        };
        if let Some(rdev) = rdev {
            stat[40..48].copy_from_slice(&rdev.to_le_bytes());
        }
        file_times::encode(&mut stat, &node, image, svc, env)?;
        Ok(Lookup::Found(stat))
    }
    pub fn entries(
        &mut self,
        svc: &Linux,
        env: &JobEnvironment,
        fd: i32,
        limit: usize,
    ) -> Result<Vec<u8>, i32> {
        self.fds.get(&fd).ok_or(9)?.with(|f| {
            let Node::Directory(dir) = &f.node else {
                return Err(20);
            };
            let dir = dir.current_name(svc, env)?.ok_or(2)?;
            let prefix = if dir == "/" { "/".into() } else { format!("{dir}/") };
            let mut extras = BTreeMap::from([(String::from("."), VirtualChild::Directory), (String::from(".."), VirtualChild::Directory)]);
            if dir == "/dev/pts" {
                for id in svc.terminals.list(env) {
                    extras.entry(id.to_string()).or_insert(VirtualChild::Slave(id));
                }
            } else if dir == "/dev" {
                extras.entry("pts".into()).or_insert(VirtualChild::Directory);
            }
            if let Some(links) = env.links(svc)? {
                for (path, link) in links.range(prefix.clone()..).take_while(|(p, _)| p.starts_with(&prefix)) {
                    let name = &path[prefix.len()..];
                    if let Some((first, _)) = name.split_once('/') {
                        if !extras.contains_key(first) {
                            extras.insert(first.into(), VirtualChild::Directory);
                        }
                    } else {
                        extras.insert(name.into(), VirtualChild::Symlink(link.inode));
                    }
                }
            }
            let rows = directory::select_children(extras, f.offset as usize, limit, |visit| {
                svc.env.visit_directory_children(env, &prefix, visit)
            })?;
            let mut bytes = Vec::new();
            for (name, child) in rows {
                let len = (20 + name.len()).next_multiple_of(8);
                if user_memory::try_reserve(&mut bytes, len).is_err() {
                    if bytes.is_empty() {
                        return Err(12);
                    }
                    break;
                }
                let path = match name.as_str() {
                    "." => dir.clone(),
                    ".." => dir.rsplit_once('/').map(|(parent, _)| parent)
                        .filter(|parent| !parent.is_empty()).unwrap_or("/").into(),
                    _ => format!("{prefix}{name}"),
                };
                let (kind, inode) = match child.identity(svc, env, &path) {
                    Ok(identity) => identity,
                    Err(_) if !bytes.is_empty() => break,
                    Err(error) => return Err(error),
                };
                let i = bytes.len();
                bytes.resize(i + len, 0);
                f.offset += 1;
                bytes[i..i + 8].copy_from_slice(&inode.to_le_bytes());
                bytes[i + 8..i + 16].copy_from_slice(&f.offset.to_le_bytes());
                bytes[i + 16..i + 18].copy_from_slice(&(len as u16).to_le_bytes());
                bytes[i + 18] = kind;
                bytes[i + 19..i + 19 + name.len()].copy_from_slice(name.as_bytes());
            }
            Ok(bytes)
        })
    }
}

impl RegionFile {
    fn links(&self, inode: u64) -> Sys<iface_environment::LocalFileLinks> {
        if let Some(local) = &self.local
            && let Some(links) = local.api.local_file_links(&local.env, local.id).map_err(path::path_errno)?
        {
            return Ok(links);
        }
        Ok(iface_environment::LocalFileLinks { inode, count: 1 })
    }
}

fn stat_record(mode: u32, size: u64, inode: u64, count: u64) -> [u8; 144] {
    let mut stat = [0; 144];
    stat[0..8].copy_from_slice(&1u64.to_le_bytes());
    stat[8..16].copy_from_slice(&inode.to_le_bytes());
    stat[16..24].copy_from_slice(&count.to_le_bytes());
    stat[24..28].copy_from_slice(&mode.to_le_bytes());
    // Guest processes own the file views they create and mount (getuid/getgid).
    stat[28..32].copy_from_slice(&super::syscall::GUEST_ID.to_le_bytes());
    stat[32..36].copy_from_slice(&super::syscall::GUEST_ID.to_le_bytes());
    stat[48..56].copy_from_slice(&size.to_le_bytes());
    stat[56..64].copy_from_slice(&4096u64.to_le_bytes());
    stat[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes());
    stat
}

pub(super) fn normalize(base: &str, path: &str) -> String {
    let mut parts = Vec::new();
    parts.extend(base.split('/').filter(|s| !s.is_empty()));
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn closed_default_backings_are_reclaimed_without_losing_open_files_or_short_eofs() {
        let view = FileView::new();
        let slice = |random| Region {
            object: ObjectId { kind: "region".into(), random }, offset: 0, length: 64,
        };
        let transient = Arc::downgrade(&view.file(&slice(0)));
        let open = view.file(&slice(1));
        view.initialize_empty(&slice(2));
        for n in 3..260 { drop(view.file(&slice(n))); }
        assert!(transient.upgrade().is_none());
        assert!(Arc::ptr_eq(&open, &view.file(&slice(1))));
        assert_eq!(view.file(&slice(2)).committed.load(Ordering::Acquire), 0);
        assert_eq!(view.file(&slice(0)).committed.load(Ordering::Acquire), 64);
    }

    #[test]
    fn committed_eof_follows_backing_slice_and_preserves_empty_files() {
        let view = FileView::new();
        let region = Region {
            object: ObjectId {
                kind: "region".into(),
                random: 4,
            },
            offset: 8,
            length: 64,
        };
        assert_eq!(view.committed_len(&region), 64);
        let opened = view.file(&region);
        opened.committed.store(7, Ordering::Release);
        assert_eq!(view.committed_len(&region.clone()), 7);
        opened.committed.store(0, Ordering::Release);
        assert_eq!(view.committed_len(&region), 0);
        assert_eq!(
            view.committed_len(&Region {
                offset: 0,
                ..region
            }),
            64
        );
    }
}
