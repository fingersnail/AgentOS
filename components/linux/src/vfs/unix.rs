//! AF_UNIX stream ends use the pipe wait machinery. A rights record belongs to
//! the first byte of one sendmsg and limits a receive to the end of that send.
use super::*;
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicBool, Ordering};

pub(crate) type Description = Arc<ServiceState<Fd>>;
type MessageId = (usize, u128);

pub(crate) struct Right {
    file: Description,
    socket: Option<usize>,
    writer: bool,
}

impl Right {
    pub fn new(file: Description) -> Self {
        let (socket, writer) = file.with(|f| {
            let socket = match &f.node {
                Node::Socket(end) => Some(end.input.id()),
                _ => None,
            };
            (socket, matches!(f.node, Node::Region(..)) && f.mode != 0)
        });
        Self {
            file,
            socket,
            writer,
        }
    }
}

// Tables linked by fork share the rights in transit. Endpoints hold only a
// weak reference, so shutting down the last table always releases the queue.
pub(super) struct Transit {
    records: ThreadLock<BTreeMap<MessageId, Vec<Right>>>,
    socket_rights: AtomicBool,
}

impl Transit {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            records: ThreadLock::new(BTreeMap::new()),
            socket_rights: AtomicBool::new(false),
        })
    }

    fn send(&self, key: MessageId, rights: Vec<Right>) {
        self.records.with(|records| {
            if rights.iter().any(|r| r.socket.is_some()) {
                self.socket_rights.store(true, Ordering::Release);
            }
            records.insert(key, rights);
        });
    }

    fn take(&self, key: MessageId) -> Vec<Right> {
        self.records.with(|r| r.remove(&key)).unwrap_or_default()
    }

    fn discard(&self, owner: usize) {
        let released = self.records.with(|records| {
            let keys: Vec<_> = records
                .range((owner, 0)..=(owner, u128::MAX))
                .map(|(key, _)| *key)
                .collect();
            keys.into_iter()
                .filter_map(|k| records.remove(&k))
                .collect::<Vec<_>>()
        });
        drop(released);
    }

    // A queued socket may itself receive rights. Collect queues reachable
    // solely from other in-flight sockets when their external owners close.
    pub(super) fn collect(&self) {
        if !self.socket_rights.load(Ordering::Acquire) {
            return;
        }
        let released = self.records.with(|records| {
            let mut counts = BTreeMap::new();
            for right in records.values().flatten() {
                if let Some(id) = right.socket {
                    let entry = counts.entry(id).or_insert((0, &right.file));
                    entry.0 += 1;
                }
            }
            if counts.is_empty() {
                self.socket_rights.store(false, Ordering::Release);
                return Vec::new();
            }
            let mut roots = BTreeSet::new();
            for &(owner, _) in records.keys() {
                if counts
                    .get(&owner)
                    .is_none_or(|(inflight, file)| Arc::strong_count(file) > *inflight)
                {
                    roots.insert(owner);
                }
            }
            let mut pending: Vec<_> = roots.iter().copied().collect();
            while let Some(id) = pending.pop() {
                for right in records
                    .range((id, 0)..=(id, u128::MAX))
                    .flat_map(|(_, rights)| rights)
                {
                    if let Some(target) = right.socket
                        && roots.insert(target)
                    {
                        pending.push(target);
                    }
                }
            }
            let garbage: Vec<_> = records
                .keys()
                .filter(|(owner, _)| !roots.contains(owner))
                .copied()
                .collect();
            garbage
                .into_iter()
                .filter_map(|k| records.remove(&k))
                .collect::<Vec<_>>()
        });
        // Releasing another endpoint can in turn release its own messages.
        drop(released);
    }
}

#[derive(Default)]
struct Position {
    read: u128,
    written: u128,
    barriers: VecDeque<(u128, u128)>,
}
struct Half {
    pipe: Arc<pipe::End>,
    cursor: Arc<ThreadLock<Position>>,
}
impl Half {
    fn id(&self) -> usize {
        Arc::as_ptr(&self.cursor) as usize
    }
    fn pair() -> [Self; 2] {
        let cursor = Arc::new(ThreadLock::new(Position::default()));
        pipe::End::pair().map(|pipe| Self {
            pipe,
            cursor: cursor.clone(),
        })
    }
}

pub(crate) struct End {
    input: Half,
    output: Half,
    transit: Weak<Transit>,
}
impl End {
    pub(super) fn pair(transit: &Arc<Transit>) -> [Arc<Self>; 2] {
        let [ar, aw] = Half::pair();
        let [br, bw] = Half::pair();
        [(ar, bw), (br, aw)].map(|(input, output)| {
            Arc::new(Self {
                input,
                output,
                transit: Arc::downgrade(transit),
            })
        })
    }

    pub fn poll(&self, events: i16, wake: &Arc<pipe::Wake>) -> i16 {
        self.input.pipe.poll(events & pipe::IN, wake)
            | self.output.pipe.poll(events & pipe::OUT, wake)
    }

    pub fn send(
        &self,
        bytes: &[u8],
        mut rights: Vec<Right>,
        nonblock: bool,
        wake: &Arc<pipe::Wake>,
    ) -> Sys<usize> {
        self.output.cursor.with(|pos| {
            let n = self.output.pipe.write_stream(bytes, nonblock, wake)?;
            if n > 0 {
                let start = pos.written;
                pos.written += n as u128;
                if !rights.is_empty() {
                    let transit = self.transit.upgrade().ok_or(32)?;
                    transit.send((self.output.id(), start), core::mem::take(&mut rights));
                    pos.barriers.push_back((start, pos.written));
                }
            }
            Ok(n)
        })
    }

    pub fn receive(
        &self,
        out: &mut [u8],
        nonblock: bool,
        wake: &Arc<pipe::Wake>,
    ) -> Sys<(usize, Vec<Right>)> {
        self.input.cursor.with(|pos| {
            let limit = pos.barriers.front().map_or(out.len(), |&(_, end)| {
                (end - pos.read).min(out.len() as u128) as usize
            });
            let n = self.input.pipe.read(&mut out[..limit], nonblock, wake)?;
            pos.read += n as u128;
            let rights = if let Some(&(start, _)) = pos.barriers.front()
                && start < pos.read
            {
                pos.barriers.pop_front();
                self.transit
                    .upgrade()
                    .map(|t| t.take((self.input.id(), start)))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            Ok((n, rights))
        })
    }
}
impl Drop for End {
    fn drop(&mut self) {
        // Serialize the last close with sends before releasing unread rights.
        // Mark the reader closed now, before dropping the half outside its gate.
        self.input.cursor.with(|pos| {
            self.input.pipe.close_reader();
            pos.barriers.clear();
        });
        if let Some(transit) = self.transit.upgrade() {
            transit.discard(self.input.id());
        }
    }
}

impl Fd {
    pub fn socket(&self) -> Sys<(Arc<End>, bool)> {
        match &self.node {
            Node::Socket(end) => Ok((end.clone(), self.nonblock)),
            _ => Err(88),
        }
    }
}

impl Files {
    // Reserve numbers in the same table checkout as the copyout. On a failed
    // copy the table is untouched; excess descriptors fall out of scope.
    pub fn receive_rights(
        &mut self,
        rights: Vec<Right>,
        room: usize,
        cloexec: bool,
        publish: impl FnOnce(&[i32]) -> Sys<()>,
    ) -> Sys<()> {
        let numbers: Vec<_> = (0..1024)
            .filter(|fd| !self.fds.contains_key(fd))
            .take(room.min(rights.len()))
            .collect();
        publish(&numbers)?;
        for (fd, right) in numbers.into_iter().zip(rights) {
            if right.writer {
                self.local_writers.insert(fd, None);
            }
            self.fds.insert(fd, right.file);
            if cloexec {
                self.cloexec.insert(fd);
            }
        }
        Ok(())
    }
}
