use super::*;
use crate::file_locks::{FileKey, Kind, Locks, Owner, Record, Span};

pub(super) struct OpenLocks {
    table: Arc<Locks>,
    file: FileKey,
    id: usize,
}

impl Drop for OpenLocks {
    fn drop(&mut self) {
        self.table
            .release(&self.file, &[Owner::Ofd(self.id), Owner::Flock(self.id)]);
    }
}

impl Fd {
    fn lock_key(&self, env: &ObjectId, description: usize) -> FileKey {
        // All aliases of a local file in the same environment share this
        // RegionFile. The open description pins it while a lock can exist.
        match &self.node {
            Node::Region(_, file) => FileKey::Region(Arc::as_ptr(file) as usize),
            Node::Directory(dir) => FileKey::Directory(env.clone(), dir.inode),
            Node::Pipe(end) => FileKey::Pipe(end.inode()),
            _ => FileKey::Description(description),
        }
    }
}

impl Files {
    pub(crate) fn fork(&self) -> Self {
        Self {
            local_writers: self.local_writers.keys().map(|fd| (*fd, None)).collect(),
            fds: self.fds.clone(),
            cloexec: self.cloexec.clone(),
            context: self.context.clone(),
            owner: self.context.locks.new_owner(),
            used_posix: false,
            transit: self.transit.clone(),
        }
    }

    pub(super) fn release_posix(&self, desc: &Arc<ServiceState<Fd>>) {
        if self.used_posix {
            let key = desc.with(|f| f.lock_key(&self.context.environment, Arc::as_ptr(desc) as usize));
            self.context.locks.release(&key, &[Owner::Process(self.owner)]);
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        if self.used_posix {
            for desc in self.fds.values() {
                self.release_posix(desc);
            }
        }
        if let Some(transit) = &self.transit {
            self.fds.clear();
            transit.collect();
        }
    }
}

pub(crate) struct LockWait {
    table: Arc<Locks>,
    file: FileKey,
    fd: i32,
    description: Arc<ServiceState<Fd>>,
    request: Record,
    tid: i32,
}

impl Drop for LockWait {
    fn drop(&mut self) {
        self.table.cancel(self.tid);
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Style {
    Process,
    Ofd,
    Flock,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Operation {
    Query,
    Try,
    Wait,
}

struct Args {
    style: Style,
    op: Operation,
    kind: Option<Kind>,
    whence: i16,
    start: i64,
    length: i64,
}

enum ResultLock {
    Granted,
    Query(Option<Record>),
    Waiting(LockWait),
}

impl Files {
    fn request(&mut self, p: &Process, fd: i32, args: Args) -> Sys<ResultLock> {
        let desc = self.description(fd)?;
        let id = Arc::as_ptr(&desc) as usize;
        let owner = match args.style {
            Style::Process => Owner::Process(self.owner),
            Style::Ofd => Owner::Ofd(id),
            Style::Flock => Owner::Flock(id),
        };
        let (key, span) = desc.with(|f| -> Sys<_> {
            let key = f.lock_key(&self.context.environment, id);
            let base = match args.whence {
                0 => 0,
                1 => f.offset,
                2 => match &f.node {
                    Node::Region(_, file) => file.size(&p.image),
                    _ => 0,
                },
                _ => return Err(22),
            };
            let span = Span::from_flock(base, args.start, args.length)?;
            if args.op != Operation::Query && args.style != Style::Flock {
                match args.kind {
                    Some(Kind::Read) if f.mode == 1 => return Err(9),
                    Some(Kind::Write) if f.mode == 0 => return Err(9),
                    _ => {}
                }
            }
            if args.op != Operation::Query
                && args.kind.is_some()
                && args.style != Style::Process
                && f.open_locks.is_none()
            {
                f.open_locks = Some(OpenLocks {
                    table: self.context.locks.clone(),
                    file: key.clone(),
                    id,
                });
            }
            Ok((key, span))
        })?;
        let req = Record {
            owner,
            pid: if args.style == Style::Process {
                p.threads.id
            } else {
                -1
            },
            kind: args.kind.unwrap_or(Kind::Write),
            span,
        };
        if args.op == Operation::Query {
            return Ok(ResultLock::Query(self.context.locks.conflict(&key, req)));
        }
        if args.style == Style::Process && args.kind.is_some() {
            self.used_posix = true;
        }
        let sleeper = (args.op == Operation::Wait).then(|| Arc::downgrade(&p.wake));
        if self.context
            .locks
            .set(&key, req, args.kind.is_none(), p.pid, sleeper)?
        {
            Ok(ResultLock::Granted)
        } else {
            Ok(ResultLock::Waiting(LockWait {
                table: self.context.locks.clone(),
                file: key,
                fd,
                description: desc,
                request: req,
                tid: p.pid,
            }))
        }
    }
}

impl Process {
    pub(crate) fn resume_file_lock(&mut self) -> Sys<Action> {
        let wait = self.lock_wait.take().unwrap();
        let granted = self.files.with(|files| {
            if matches!(wait.request.owner, Owner::Process(_))
                && !files
                    .fds
                    .get(&wait.fd)
                    .is_some_and(|desc| Arc::ptr_eq(desc, &wait.description))
            {
                return Err(9);
            }
            wait.table.set(
                &wait.file,
                wait.request,
                false,
                self.pid,
                Some(Arc::downgrade(&self.wake)),
            )
        })?;
        if granted {
            Ok(Action::Value(0))
        } else {
            self.lock_wait = Some(wait);
            Ok(Action::Park)
        }
    }

    pub(crate) fn fcntl_lock(&mut self, fd: i32, cmd: u64, ptr: u64) -> Sys<Action> {
        self.files.with(|fs| fs.description(fd))?;
        let mut bytes = [0u8; 32];
        self.fetch(ptr, &mut bytes)?;
        let kind = match i16::from_le_bytes(bytes[0..2].try_into().unwrap()) {
            0 => Some(Kind::Read),
            1 => Some(Kind::Write),
            2 if !matches!(cmd, 5 | 36) => None,
            _ => return Err(22),
        };
        let style = if cmd >= 36 {
            if i32::from_le_bytes(bytes[24..28].try_into().unwrap()) != 0 {
                return Err(22);
            }
            Style::Ofd
        } else {
            Style::Process
        };
        let op = match cmd {
            5 | 36 => Operation::Query,
            7 | 38 => Operation::Wait,
            _ => Operation::Try,
        };
        let args = Args {
            style,
            op,
            kind,
            whence: i16::from_le_bytes(bytes[2..4].try_into().unwrap()),
            start: i64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            length: i64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        };
        match self.files.with(|files| files.request(self, fd, args))? {
            ResultLock::Granted => Ok(Action::Value(0)),
            ResultLock::Waiting(w) => {
                self.lock_wait = Some(w);
                Ok(Action::Park)
            }
            ResultLock::Query(conflict) => {
                if let Some(r) = conflict {
                    let kind: i16 = if r.kind == Kind::Write { 1 } else { 0 };
                    bytes[..2].copy_from_slice(&kind.to_le_bytes());
                    bytes[2..4].copy_from_slice(&0i16.to_le_bytes());
                    bytes[8..16].copy_from_slice(&r.span.start.to_le_bytes());
                    bytes[16..24].copy_from_slice(&r.span.len_field().to_le_bytes());
                    bytes[24..28].copy_from_slice(&r.pid.to_le_bytes());
                } else {
                    bytes[..2].copy_from_slice(&2i16.to_le_bytes());
                }
                self.store(ptr, &bytes)?;
                Ok(Action::Value(0))
            }
        }
    }

    pub(crate) fn flock(&mut self, fd: i32, flags: u64) -> Sys<Action> {
        let kind = match flags & !4 {
            1 => Some(Kind::Read),
            2 => Some(Kind::Write),
            8 => None,
            _ => return Err(22),
        };
        let args = Args {
            style: Style::Flock,
            op: if flags & 4 == 0 {
                Operation::Wait
            } else {
                Operation::Try
            },
            kind,
            whence: 0,
            start: 0,
            length: 0,
        };
        match self.files.with(|files| files.request(self, fd, args))? {
            ResultLock::Granted => Ok(Action::Value(0)),
            ResultLock::Waiting(w) => {
                self.lock_wait = Some(w);
                Ok(Action::Park)
            }
            ResultLock::Query(_) => unreachable!(),
        }
    }
}
