use super::*;
use core::sync::atomic::{AtomicBool, AtomicI32};

const LIVE: i32 = i32::MIN;
const VM: u64 = 0x100;
const FS: u64 = 0x200;
const FILES: u64 = 0x400;
const SIGHAND: u64 = 0x800;
const VFORK: u64 = 0x4000;
const THREAD: u64 = 0x10000;
const SYSVSEM: u64 = 0x40000;
const SETTLS: u64 = 0x80000;
const PARENT_SETTID: u64 = 0x100000;
const CHILD_CLEARTID: u64 = 0x200000;
const CHILD_SETTID: u64 = 0x1000000;

pub(super) struct Group {
    pub id: i32,
    pub job: ThreadLock<pty::Job>,
    pub executed: AtomicBool,
    pub children: ThreadLock<BTreeMap<i32, (ObjectId, Arc<usage::GroupUsage>)>>,
    pub usage: Arc<usage::GroupUsage>,
    pub pending: AtomicU64,
    status: AtomicI32,
}
impl Group {
    pub fn new(id: i32) -> Arc<Self> {
        Self::with_job(id, pty::Job::new(id))
    }
    fn with_job(id: i32, job: pty::Job) -> Arc<Self> {
        Arc::new(Self {
            id,
            job: ThreadLock::new(job),
            executed: AtomicBool::new(false),
            children: ThreadLock::new(BTreeMap::new()),
            usage: Arc::default(),
            pending: AtomicU64::new(0),
            status: AtomicI32::new(LIVE),
        })
    }
    pub fn ending(&self) -> Option<i32> {
        let code = self.status.load(Ordering::Acquire);
        (code != LIVE).then_some(code)
    }
    pub fn running_guard(&self) -> ScalarGuard<'_> {
        ScalarGuard::I32(&self.status, LIVE)
    }
}

pub(super) fn online_mask() -> u64 {
    #[cfg(target_os = "none")]
    let count = agent_base::smp::count();
    #[cfg(not(target_os = "none"))]
    let count = 1u32;
    u64::MAX >> (64 - count.clamp(1, 64))
}

pub(super) struct Affinity {
    mask: AtomicU64,
    // Serialize placement and mask publication for setters targeting the same TID.
    update: ServiceState<()>,
}

impl Affinity {
    pub fn new(mask: u64) -> Arc<Self> {
        Arc::new(Self {
            mask: AtomicU64::new(mask),
            update: ServiceState::new(()),
        })
    }
    pub fn mask(&self) -> u64 {
        self.mask.load(Ordering::Acquire)
    }
}

impl Linux {
    pub(super) fn affinity_cpu(&self, mask: u64) -> Option<u32> {
        (mask != self.online_mask).then(|| {
            let current = (self.cpu)();
            if mask & (1 << current) != 0 {
                current
            } else {
                mask.trailing_zeros()
            }
        })
    }
    pub fn place(&self, id: &ObjectId, mask: u64) -> Sys<()> {
        self.activities
            .hint(iface_activity::ScheduleHint {
                activity: id.clone(),
                priority: 0,
                cpu: self.affinity_cpu(mask),
            })
            .map_err(|_| 3)
    }
}

impl Process {
    pub(super) fn affinity_call(
        &self,
        svc: &Linux,
        id: &ObjectId,
        set: bool,
        tid: i32,
        len: u64,
        ptr: u64,
    ) -> Sys<i64> {
        let (activity, affinity) = if tid == 0 || tid == self.pid {
            (id.clone(), self.affinity.clone())
        } else {
            svc.tasks
                .with(|tasks| {
                    tasks
                        .get(&tid)
                        .filter(|t| t.agent == self.agent && t.environment == self.env.id)
                        .map(|t| (t.id.clone(), t.affinity.clone()))
                })
                .ok_or(3)?
        };
        if !set {
            if len < 8 || len % 8 != 0 {
                return Err(22);
            }
            self.store(ptr, &affinity.mask().to_le_bytes())?;
            return Ok(8);
        }
        let mut bytes = [0; 8];
        self.fetch(ptr, &mut bytes[..len.min(8) as usize])?;
        let mask = u64::from_le_bytes(bytes) & svc.online_mask;
        if mask == 0 {
            return Err(22);
        }
        affinity.update.with(|_| -> Sys<()> {
            if affinity.mask() != mask {
                svc.place(&activity, mask)?;
                affinity.mask.store(mask, Ordering::Release);
            }
            Ok(())
        })?;
        Ok(0)
    }

    pub fn clone_task(
        &mut self,
        svc: &Linux,
        id: &ObjectId,
        nr: u64,
        args: [u64; 6],
    ) -> Sys<Action> {
        if let Some((pid, latch)) = &self.vfork_parent {
            if !latch.released.load(Ordering::Acquire) {
                return Ok(Action::Park);
            }
            let result = Action::Value(i64::from(*pid));
            self.vfork_parent = None;
            return Ok(result);
        }
        let [raw, stack, ptid, ctid, tls, _] = args;
        let flags = if nr == 56 { raw } else { 17 };
        let thread = flags & THREAD != 0;
        // glibc posix_spawn uses clone with a private child stack and suspends
        // the caller until exec or exit, sharing the VM just like vfork.
        let clone_vfork = nr == 56 && flags & (VM | VFORK) == (VM | VFORK);
        let vfork = nr == 58 || clone_vfork;
        let _span = svc.profile.span(if thread {
            "linux.profile.phase.process.clone_thread"
        } else if vfork {
            "linux.profile.phase.process.vfork"
        } else {
            "linux.profile.phase.process.fork"
        });
        if thread {
            let required = VM | THREAD | SIGHAND;
            let supported = required
                | FS
                | FILES
                | SYSVSEM
                | SETTLS
                | PARENT_SETTID
                | CHILD_SETTID
                | CHILD_CLEARTID;
            if flags & required != required || flags & !supported != 0 || stack == 0 {
                return Err(22);
            }
        } else {
            let expected = if clone_vfork { VM | VFORK | 17 } else { 17 };
            if flags & !(CHILD_SETTID | CHILD_CLEARTID | PARENT_SETTID) != expected
                || nr == 56 && !clone_vfork && stack != 0
            {
                return Err(22);
            }
        }
        let pid = svc.pid()?;
        let shares_vm = thread || vfork;
        let image = if shares_vm {
            let mut regs = self.image.thread.registers();
            regs.rax = 0;
            if nr == 56 && stack != 0 {
                regs.rsp = stack;
            }
            if flags & SETTLS != 0 {
                regs.fs_base = tls;
            }
            self.image.share(regs)
        } else {
            self.image.copy_process(&*svc.domains)
        }
        .map_err(|_| 12)?;
        if !shares_vm {
            let mapped = image.regions.with(|r| r.shared_local_mappings());
            for file in mapped { file.interest(&image)?; }
        }
        let leader = if self.pid == self.threads.id {
            id.clone()
        } else {
            svc.tasks
                .with(|tasks| tasks.get(&self.threads.id).map(|t| t.id.clone()))
                .ok_or(3)?
        };
        let latch = vfork.then(|| pipe::Vfork::new(&self.wake));
        let child = Process {
            usage: usage::ThreadUsage::new(image.thread.fault_counters(), 0),
            image,
            program: self.program.clone(),
            env: self.env.clone(),
            agent: self.agent.clone(),
            files: if flags & FILES != 0 {
                self.files.clone()
            } else {
                Arc::new(ServiceState::new(self.files.with(|files| files.fork())))
            },
            io_buffer: Vec::new(),
            reported_enomem: false,
            pipe_write: None,
            lock_wait: None,
            affinity: Affinity::new(self.affinity.mask()),
            private_futexes: if shares_vm {
                self.private_futexes.clone()
            } else {
                Futexes::new()
            },
            cwd: inherit(&self.cwd, flags & FS != 0),
            creation_mask: inherit(&self.creation_mask, flags & FS != 0),
            signals: inherit(&self.signals, flags & SIGHAND != 0),
            stdout: self.stdout.child(pid),
            pid,
            parent_pid: if thread {
                self.parent_pid
            } else {
                self.threads.id
            },
            threads: if thread {
                self.threads.clone()
            } else {
                Group::with_job(pid, self.threads.job.with(|job| job.clone()))
            },
            mask: self.mask,
            original_mask: None,
            signal_frames: vec![],
            alt_stack: if thread { signals::AltStack::DISABLED } else { self.alt_stack },
            wake: pipe::Wake::new(pid, svc.activities.clone(), svc.profile.clone()),
            clear_tid: if flags & CHILD_CLEARTID != 0 { ctid } else { 0 },
            futex: None,
            retiring: None,
            heap: if shares_vm {
                self.heap.clone()
            } else {
                Arc::new(AtomicU64::new(self.heap.load(Ordering::Relaxed)))
            },
            next_map: if shares_vm {
                self.next_map.clone()
            } else {
                Arc::new(AtomicU64::new(self.next_map.load(Ordering::Relaxed)))
            },
            vfork_child: latch.clone(),
            vfork_parent: None,
            faults: 0,
            retry: None,
            waiting: None,
            denied: false,
            reply: None,
            deadline: None,
        };
        // Install both TIDs before dispatch and restore them if spawn fails.
        let old_parent = (flags & PARENT_SETTID != 0)
            .then(|| self.futex_word(ptid))
            .transpose()?;
        let old_child = (flags & CHILD_SETTID != 0)
            .then(|| child.futex_word(ctid))
            .transpose()?;
        if old_parent.is_some() {
            self.store(ptid, &pid.to_le_bytes())?;
        }
        if old_child.is_some()
            && let Err(e) = child.store(ctid, &pid.to_le_bytes())
        {
            if let Some(old) = old_parent {
                let _ = self.store(ptid, &old.to_le_bytes());
            }
            return Err(e);
        }
        let handoff = if !shares_vm && self.image.regions.with(|r| r.has_lease()) {
            let inherited = child.files.with(|files| files.region_objects(&self.image));
            self.image
                .regions
                .with(|parent| parent.publish_inherited_files(&self.image, &child.image, inherited))
        } else {
            Ok(())
        };
        let child_usage = (!thread).then(|| child.threads.usage.clone());
        let child_id = match handoff.and_then(|()| svc.spawn(&leader, child, None).map_err(|_| 11))
        {
            Ok(child) => child,
            Err(errno) => {
                if let Some(old) = old_parent {
                    let _ = self.store(ptid, &old.to_le_bytes());
                }
                if shares_vm && let Some(old) = old_child {
                    let _ = self.store(ctid, &old.to_le_bytes());
                }
                return Err(errno);
            }
        };
        // A thread belongs to its leader. An unreaped process has the same
        // fallback lifetime; a successful wait4 releases it earlier.
        svc.activities
            .release(&child_id, iface_activity::ReleaseWhen::WithParent)
            .map_err(|_| 11)?;
        if let Some(usage) = child_usage {
            self.threads
                .children
                .with(|m| m.insert(pid, (child_id.clone(), usage)));
        }
        svc.activities.delegate_to_executor(&child_id);
        #[cfg(all(feature = "observations", target_os = "none"))]
        if !shares_vm {
            self.observe_execution(svc, id, iface_measure::linux::ExecutionBoundary::Fork);
        }
        if let Some(latch) = latch {
            self.vfork_parent = Some((pid, latch));
            return Ok(Action::Park);
        }
        Ok(Action::Value(i64::from(pid)))
    }
}

#[cfg(test)]
mod futex_tests {
    extern crate std;
    use super::*;
    use core::sync::atomic::AtomicU32;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn wake_can_finish_while_wait_prepares_a_busy_region() {
        let regions = ServiceState::new(());
        let gate = gate::Gate::new();
        let table = Futexes::new();
        let word = AtomicU32::new(7);
        let key = Key::Address(0x4000);
        let (preparing, entered) = mpsc::channel();
        let (woke, woken) = mpsc::channel();
        thread::scope(|scope| {
            regions.with(|_| {
                scope.spawn(|| {
                    let result = table.compare_and_enqueue(
                        &gate,
                        7,
                        || {
                            preparing.send(()).unwrap();
                            regions.with(|_| Ok(()))
                        },
                        || Some(word.load(Ordering::Acquire)),
                        |_| panic!("stale futex comparison"),
                    );
                    assert_eq!(result, Err(11));
                });
                entered.recv_timeout(Duration::from_secs(3)).unwrap();
                scope.spawn(|| {
                    word.store(8, Ordering::Release);
                    woke.send(table.wake(&key, 1, u32::MAX)).unwrap();
                });
                assert_eq!(woken.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
            });
        });
    }

    #[test]
    fn invalidated_futex_read_releases_admission_before_preparing_again() {
        let gate = gate::Gate::new();
        let table = Futexes::new();
        let mut attempts = 0;
        let mut reads = 0;
        let mut enqueued = 0;
        table
            .compare_and_enqueue(
                &gate,
                7,
                || {
                    let _paused = gate.pause();
                    attempts += 1;
                    Ok(())
                },
                || {
                    reads += 1;
                    (reads == 2).then_some(7)
                },
                |_| enqueued += 1,
            )
            .unwrap();
        assert_eq!((attempts, reads, enqueued), (2, 2, 1));
    }
}

fn inherit<T: Clone>(value: &Arc<ThreadLock<T>>, shared: bool) -> Arc<ThreadLock<T>> {
    if shared {
        value.clone()
    } else {
        Arc::new(ThreadLock::new(value.with(|v| v.clone())))
    }
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Key {
    Address(u64),
    Region(ObjectId, u64),
    File(ObjectId, iface_environment::LocalFileId, u64),
}
struct Waiter {
    bits: u32,
    woken: AtomicBool,
    wake: Arc<pipe::Wake>,
}
pub(super) struct Futexes(ThreadLock<BTreeMap<Key, Vec<Arc<Waiter>>>>);
pub(super) struct Ticket {
    table: Arc<Futexes>,
    key: Key,
    waiter: Arc<Waiter>,
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.table.0.with(|queues| {
            if let Some(q) = queues.get_mut(&self.key) {
                q.retain(|w| !Arc::ptr_eq(w, &self.waiter));
                if q.is_empty() {
                    queues.remove(&self.key);
                }
            }
        });
    }
}
impl Futexes {
    /// Page preparation may need a Regions checkout. Only the resident read
    /// and insertion share the wake lock. A mapping change can invalidate
    /// preparation, in which case both this lock and user admission are released.
    fn compare_and_enqueue(
        &self,
        gate: &gate::Gate,
        expected: u32,
        mut prepare: impl FnMut() -> Sys<()>,
        mut resident_word: impl FnMut() -> Option<u32>,
        mut enqueue: impl FnMut(&mut BTreeMap<Key, Vec<Arc<Waiter>>>),
    ) -> Sys<()> {
        loop {
            prepare()?;
            let _copy = gate.user();
            let result = self.0.with(|queues| {
                resident_word().map(|word| {
                    if word != expected {
                        return Err(11);
                    }
                    enqueue(queues);
                    Ok(())
                })
            });
            if let Some(result) = result {
                return result;
            }
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.with(|queues| queues.is_empty())
    }
    pub fn new() -> Arc<Self> {
        Arc::new(Self(ThreadLock::new(BTreeMap::new())))
    }

    fn wake(&self, key: &Key, count: usize, bits: u32) -> i64 {
        let mut selected = Vec::new();
        self.0.with(|queues| {
            if let Some(q) = queues.get_mut(key) {
                q.retain(|waiter| {
                    if selected.len() < count && bits & waiter.bits != 0 {
                        waiter.woken.store(true, Ordering::Release);
                        selected.push(waiter.wake.clone());
                        false
                    } else {
                        true
                    }
                });
                if q.is_empty() {
                    queues.remove(key);
                }
            }
        });
        for wake in &selected {
            wake.notify();
        }
        selected.len() as i64
    }
}
impl Process {
    fn futex_word(&self, address: u64) -> Sys<u32> {
        let mut bytes = [0; 4];
        self.fetch(address, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn futex_queue(&self, svc: &Linux, addr: u64, private: bool) -> Sys<(Arc<Futexes>, Key)> {
        if addr & 3 != 0 {
            return Err(22);
        }
        if !private {
            if let Some(key) = self.image.regions.with(|r| r.shared_word(addr))? {
                return Ok((svc.futexes.clone(), key));
            }
            if let Some(table) = self.image.memory.with(|m| m.shared_futexes(addr)) {
                return Ok((table, Key::Address(addr)));
            }
        }
        Ok((self.private_futexes.clone(), Key::Address(addr)))
    }
    pub fn futex_call(&mut self, svc: &Linux, args: [u64; 6]) -> Sys<Action> {
        let [address, flags, value, time, _, bits] = args;
        let op = flags & !(128 | 256);
        if !matches!(op, 0 | 1 | 9 | 10) || flags & 256 != 0 && op != 9 {
            return Err(38);
        }
        let mask = if op >= 9 { bits as u32 } else { u32::MAX };
        if mask == 0 {
            return Err(22);
        }
        let private = flags & 128 != 0;
        if matches!(op, 1 | 10) {
            if (value as i32) < 0 {
                return Err(22);
            }
            let (table, key) = self.futex_queue(svc, address, private)?;
            return Ok(Action::Value(table.wake(&key, value as u32 as usize, mask)));
        }
        if self.futex.is_none() {
            let (table, key) = self.futex_queue(svc, address, private)?;
            if time != 0 {
                let ns = self.duration(time, 1)?;
                let now = svc.clock.now_ns();
                self.deadline = Some(if op == 0 {
                    now.saturating_add(ns)
                } else if flags & 256 != 0 {
                    now.saturating_add(ns.saturating_sub(svc.clock_ns(0)?))
                } else {
                    ns
                });
            }
            let waiter = Arc::new(Waiter {
                bits: mask,
                woken: AtomicBool::new(false),
                wake: self.wake.clone(),
            });
            table.compare_and_enqueue(
                &self.image.gate,
                value as u32,
                || self.futex_word(address).map(|_| ()),
                || {
                    let mut bytes = [0; 4];
                    self.image.space.read_user(address, &mut bytes).ok()?;
                    Some(u32::from_le_bytes(bytes))
                },
                |queues| queues.entry(key.clone()).or_default().push(waiter.clone()),
            )?;
            self.futex = Some(Ticket { table, key, waiter });
        }
        let ticket = self.futex.as_ref().unwrap();
        if ticket.waiter.woken.load(Ordering::Acquire) {
            self.futex.take();
            return Ok(Action::Value(0));
        }
        if self.deadline.is_some_and(|end| svc.clock.now_ns() >= end) {
            // Remove under the wake lock to decide the wake/timeout race exactly once.
            let ticket = self.futex.take().unwrap();
            let waiter = ticket.waiter.clone();
            drop(ticket);
            return if waiter.woken.load(Ordering::Acquire) {
                Ok(Action::Value(0))
            } else {
                Err(110)
            };
        }
        Ok(Action::Park)
    }
}

impl Linux {
    pub fn peers(&self, group: &Group, tid: i32) -> Vec<ObjectId> {
        self.tasks.with(|tasks| {
            tasks
                .group(group.id)
                .filter(|(pid, _)| *pid != tid)
                .map(|(_, t)| t.id.clone())
                .collect()
        })
    }
    pub fn end_group(&self, group: &Group, code: i32) {
        if group
            .status
            .compare_exchange(LIVE, code, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            for id in self.peers(group, 0) {
                self.interrupt_pending(&id);
            }
        }
    }
    pub fn retire(&self, id: &ObjectId, mut p: Box<Process>, code: i32) -> Result<(), ObjectError> {
        p.futex.take();
        let addr = core::mem::take(&mut p.clear_tid);
        if addr != 0
            && p.store(addr, &0u32.to_le_bytes()).is_ok()
            && let Ok((table, key)) = p.futex_queue(self, addr, false)
        {
            table.wake(&key, 1, u32::MAX);
        }
        if p.threads.id == p.pid {
            let peers = self.peers(&p.threads, p.pid);
            if !peers.is_empty() {
                p.retiring = Some(code);
                let resume = p.resume();
                self.put(id, p);
                self.activities
                    .wait_any(id, resume, &peers)
                    .map_err(|_| ObjectError::Conflict)?;
                return Ok(());
            }
        }
        self.complete(id, p, code)
    }
}
