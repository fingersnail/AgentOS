mod altstack;
pub(super) use altstack::AltStack;
use super::*;
use core::sync::atomic::Ordering;
use iface_domain::{Execution, Registers};

pub(super) type Handlers = Arc<ThreadLock<BTreeMap<u64, [u8; 32]>>>;
pub(super) const UNMASKABLE: u64 = (1 << 8) | (1 << 18);
const MASK_OFFSET: usize = 8 + 296;
const INFO_OFFSET: usize = 8 + 304;

#[derive(Default)]
pub(super) struct Tasks {
    by_tid: BTreeMap<i32, TargetTask>,
    by_activity: BTreeMap<ObjectId, i32>,
    members: BTreeMap<i32, BTreeSet<i32>>,
}

impl core::ops::Deref for Tasks {
    type Target = BTreeMap<i32, TargetTask>;
    fn deref(&self) -> &Self::Target {
        &self.by_tid
    }
}

impl Tasks {
    pub fn insert(&mut self, tid: i32, task: TargetTask) {
        self.by_activity.insert(task.id.clone(), tid);
        self.members.entry(task.threads.id).or_default().insert(tid);
        self.by_tid.insert(tid, task);
    }
    pub fn by_activity(&self, id: &ObjectId) -> Option<&TargetTask> {
        self.by_tid.get(self.by_activity.get(id)?)
    }
    pub(super) fn remove_activity(&mut self, id: &ObjectId) -> Option<(i32, TargetTask)> {
        let tid = self.by_activity.remove(id)?;
        let task = self.by_tid.remove(&tid)?;
        let members = self
            .members
            .get_mut(&task.threads.id)
            .expect("registered thread group");
        members.remove(&tid);
        if members.is_empty() {
            self.members.remove(&task.threads.id);
        }
        Some((tid, task))
    }
    pub fn group(&self, tgid: i32) -> impl Iterator<Item = (i32, &TargetTask)> {
        self.members
            .get(&tgid)
            .into_iter()
            .flatten()
            .map(|tid| (*tid, &self.by_tid[tid]))
    }
    pub fn minor_faults(&self, tgid: i32, usage: &usage::GroupUsage) -> u64 {
        usage.minor_faults(self.group(tgid).map(|(_, task)| task.usage.as_ref()))
    }
    pub fn replace_usage(&mut self, tid: i32, usage: Arc<usage::ThreadUsage>) -> Sys<()> {
        self.by_tid.get_mut(&tid).ok_or(3)?.usage = usage;
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct TargetTask {
    pub output: ObjectId,
    pub threads: Arc<threads::Group>,
    usage: Arc<usage::ThreadUsage>,
    handlers: Handlers,
    pub id: ObjectId,
    pub agent: ObjectId,
    pub environment: ObjectId,
    pub affinity: Arc<threads::Affinity>,
    pub parent: i32,
    pub wake: Arc<pipe::Wake>,
    vfork: Option<Arc<pipe::Vfork>>,
}
impl TargetTask {
    pub fn new(id: &ObjectId, p: &Process) -> Self {
        Self {
            output: p.stdout.id.clone(),
            id: id.clone(),
            threads: p.threads.clone(),
            usage: p.usage.clone(),
            handlers: p.signals.clone(),
            agent: p.agent.clone(),
            environment: p.env.id.clone(),
            affinity: p.affinity.clone(),
            parent: p.parent_pid,
            wake: p.wake.clone(),
            vfork: p.vfork_child.clone(),
        }
    }
}
impl TargetTask {
    fn actionable(&self) -> bool {
        let pending =
            self.wake.pending.load(Ordering::SeqCst) | self.threads.pending.load(Ordering::SeqCst);
        let mut bits = pending & !self.wake.blocked.load(Ordering::SeqCst);
        self.handlers.with(|actions| {
            while bits != 0 {
                let sig = bits.trailing_zeros() + 1;
                let handler = actions.get(&u64::from(sig)).map_or(0, |a| u64_field(a, 0));
                if handler != 1 && (handler != 0 || !matches!(sig, 17 | 18 | 23 | 28)) {
                    return true;
                }
                bits &= bits - 1;
            }
            false
        })
    }
}
impl Linux {
    pub(super) fn terminal_signal(&self, env: &ObjectId, session: i32, foreground: i32, signal: u32, leader: bool) {
        let groups = self.tasks.with(|tasks| {
            tasks.members.keys().filter_map(|pid| tasks.get(pid))
                .filter(|task| task.environment == *env && task.threads.job.with(|job| {
                    job.session == session && ((leader && task.threads.id == session) || job.group == foreground)
                }))
                .map(|task| task.threads.clone())
                .collect::<Vec<_>>()
        });
        for group in groups { self.signal_group(&group, signal); }
    }
    // Recheck after wait registration as well as on signal enqueue. The wake check compares
    // the observed condition, so another waiter on the same child keeps its edge.
    pub fn interrupt_pending(&self, id: &ObjectId) {
        let Ok(activity) = self.activities.get_shared(id) else {
            return;
        };
        let State::Waiting(condition) = &activity.state else {
            return;
        };
        let target = self.tasks.with(|tasks| tasks.by_activity(id).cloned());
        if let Some(t) = target {
            if t.wake.retiring.load(Ordering::SeqCst) {
                return;
            }
            let forced = t.threads.ending().is_some();
            if !forced && (t.wake.defer.load(Ordering::SeqCst) || !t.actionable()) {
                return;
            }
            if forced
                || condition == &t.wake.key
                || matches!(
                    condition,
                    WaitCondition::Activity(_) | WaitCondition::BorrowReleased { .. }
                )
            {
                self.activities.interrupt_wait(id, condition);
            }
        }
    }
    fn signal_group(&self, group: &threads::Group, sig: u32) {
        group.pending.fetch_or(1u64 << (sig - 1), Ordering::SeqCst);
        let candidates = self.tasks.with(|tasks| {
            tasks
                .group(group.id)
                .map(|(_, t)| t.clone())
                .collect::<Vec<_>>()
        });
        if let Some(t) = candidates
            .iter()
            .find(|t| t.actionable() && !t.wake.defer.load(Ordering::Acquire))
        {
            self.interrupt_pending(&t.id);
        }
    }
    pub fn task_ended(&self, id: &ObjectId) {
        let removed = self.tasks.with(|tasks| {
            let (pid, task) = tasks.remove_activity(id)?;
            task.threads.usage.retire(&task.usage);
            let parent = (pid == task.threads.id)
                .then(|| tasks.get(&task.parent).map(|t| t.threads.clone()))
                .flatten();
            Some((task, parent))
        });
        if let Some((task, parent)) = removed {
            if let Some(latch) = task.vfork {
                latch.release();
            }
            if task.wake.armed.load(Ordering::SeqCst) {
                let _ = self.activities.set_wait_deadline(&task.wake.key, None);
            }
            if let Some(parent) = parent {
                self.signal_group(&parent, 17);
            }
        }
    }
    pub fn send_signal(
        &self,
        caller: &Process,
        number: u64,
        pid: i32,
        tid_or_sig: i32,
        sig: i32,
    ) -> Sys<()> {
        let thread = number == 234;
        let signal = if thread { sig } else { tid_or_sig };
        if !(0..=64).contains(&signal) || thread && (pid <= 0 || tid_or_sig <= 0) {
            return Err(22);
        }
        let targets = self.tasks.with(|tasks| {
            let same_domain =
                |t: &TargetTask| t.agent == caller.agent && t.environment == caller.env.id;
            if thread || pid > 0 {
                let tid = if thread { tid_or_sig } else { pid };
                return tasks
                    .get(&tid)
                    .filter(|t| same_domain(t) && t.threads.id == pid)
                    .cloned()
                    .into_iter()
                    .collect::<Vec<_>>();
            }
            tasks
                .members
                .keys()
                .filter_map(|tgid| tasks.get(tgid))
                .filter(|t| {
                    same_domain(t)
                        && match pid {
                            0 => t.threads.job.with(|j| j.group) == caller.threads.job.with(|j| j.group),
                            -1 => t.threads.id != caller.threads.id,
                            _ => Some(t.threads.job.with(|j| j.group)) == pid.checked_neg(),
                        }
                })
                .cloned()
                .collect()
        });
        if targets.is_empty() {
            return Err(3);
        }
        for t in targets {
            if signal == 0 {
                continue;
            }
            if thread {
                t.wake
                    .pending
                    .fetch_or(1u64 << (signal - 1), Ordering::SeqCst);
                self.interrupt_pending(&t.id);
            } else {
                self.signal_group(&t.threads, signal as u32);
            }
        }
        Ok(())
    }
}

pub(super) struct Frame {
    address: u64,
    previous: Box<dyn Execution>,
}
// x86 user exceptions use the same per-thread signal dispositions as kill(2).
// si_code is supplied when the vector alone identifies the POSIX cause.
pub(super) fn exception_signal(vector: u8) -> (u32, i32) {
    match vector {
        0 => (8, 1),                 // SIGFPE, FPE_INTDIV
        1 | 3 => (5, 0),             // SIGTRAP
        6 => (4, 2),                 // SIGILL, ILL_ILLOPN
        9 | 16 | 19 => (8, 0),       // floating point
        11 | 12 => (7, 0),           // segment or stack segment
        17 => (7, 1),                // SIGBUS, BUS_ADRALN
        _ => (11, 0),                // protection and unclassified user faults
    }
}

fn u64_field(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
impl Process {
    pub fn temporary_mask(&mut self, ptr: u64) -> Sys<()> {
        if ptr != 0 && self.original_mask.is_none() {
            let mask = self.word(ptr)? & !UNMASKABLE;
            self.original_mask = Some(core::mem::replace(&mut self.mask, mask));
        }
        Ok(())
    }
    pub fn deliver_signal(&mut self, svc: &Linux) -> Sys<Option<i32>> {
        if self.vfork_parent.is_some() {
            return Ok(None);
        }
        let mut selected = None;
        for pending in [&self.wake.pending, &self.threads.pending] {
            if let Ok(bits) = pending.try_update(Ordering::SeqCst, Ordering::SeqCst, |bits| {
                let allowed = bits & !self.mask;
                (allowed != 0).then(|| bits & !(1u64 << allowed.trailing_zeros()))
            }) {
                selected = Some((bits & !self.mask).trailing_zeros() + 1);
                break;
            }
        }
        let Some(sig) = selected else {
            return Ok(None);
        };
        self.handle_signal(svc, sig, None)
    }

    pub(super) fn deliver_exception(&mut self, svc: &Linux, vector: u8) -> Sys<Option<i32>> {
        let (signal, code) = exception_signal(vector);
        self.handle_signal(svc, signal, Some(code))
    }

    fn handle_signal(&mut self, svc: &Linux, sig: u32, fault_code: Option<i32>) -> Sys<Option<i32>> {
        let bit = 1u64 << (sig - 1);
        let action = self
            .signals
            .with(|map| map.get(&u64::from(sig)).copied().unwrap_or([0; 32]));
        let handler = u64_field(&action, 0);
        if fault_code.is_some() && (handler == 1 || self.mask & bit != 0) {
            return Ok(Some(sig as i32));
        }
        if handler == 1 || handler == 0 && matches!(sig, 17 | 18 | 23 | 28) {
            return Ok(None);
        }
        if handler == 0 {
            return Ok(Some(sig as i32));
        }
        let flags = u64_field(&action, 8);
        let restorer = u64_field(&action, 16);
        // Each nested handler pins a full execution context until sigreturn.
        const MAX_SIGNAL_FRAMES: usize = 64;
        if flags & 0x0400_0000 == 0
            || restorer == 0
            || self.signal_frames.len() >= MAX_SIGNAL_FRAMES
        {
            return Ok(Some(11));
        }
        let mut r = self.image.thread.registers();
        if let Some((n, args)) = self.retry.take() {
            self.futex.take();
            self.lock_wait.take();
            let transferred = self.pipe_write.take().map_or(0, |pending| pending.written);
            if transferred != 0 {
                r.rax = transferred;
            } else if flags & 0x1000_0000 != 0
                && (matches!(n, 0 | 1 | 19 | 20 | 61 | 73) || n == 72 && matches!(args[1], 7 | 38) || n == 202 && args[3] == 0)
            {
                r.rax = n;
                r.rip = r.rip.checked_sub(2).ok_or(14)?;
            } else {
                self.sleep_remaining(svc, n, args)?;
                r.rax = (-4i64) as u64;
            }
        }
        self.waiting = None;
        self.deadline = None;
        let saved_mask = self.original_mask.take().unwrap_or(self.mask);
        let addr = self.alt_stack.frame(r.rsp, flags, 512)?;
        let mut frame = vec![0; 512];
        frame[..8].copy_from_slice(&restorer.to_le_bytes());
        frame[24..48].copy_from_slice(&self.alt_stack.encode(None));
        let regs = [
            r.r8,
            r.r9,
            r.r10,
            r.r11,
            r.r12,
            r.r13,
            r.r14,
            r.r15,
            r.rdi,
            r.rsi,
            r.rbp,
            r.rbx,
            r.rdx,
            r.rax,
            r.rcx,
            r.rsp,
            r.rip,
            r.rflags,
            0x002b_0000_0000_0033,
        ];
        for (dst, value) in frame[48..].chunks_exact_mut(8).zip(regs) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        frame[MASK_OFFSET..MASK_OFFSET + 8].copy_from_slice(&saved_mask.to_le_bytes());
        frame[INFO_OFFSET..INFO_OFFSET + 4].copy_from_slice(&sig.to_le_bytes());
        if let Some(code) = fault_code {
            frame[INFO_OFFSET + 8..INFO_OFFSET + 12].copy_from_slice(&code.to_le_bytes());
            if matches!((sig, code), (8, 1) | (4, 2)) {
                frame[INFO_OFFSET + 16..INFO_OFFSET + 24].copy_from_slice(&r.rip.to_le_bytes());
            }
        }
        self.store(addr, &frame)?;
        r.rip = handler;
        r.rsp = addr;
        r.rdi = u64::from(sig);
        r.rsi = addr + INFO_OFFSET as u64;
        r.rdx = addr + 8;
        r.rax = 0;
        r.rflags &= !0x400;
        // A separate execution context preserves the interrupted FPU state,
        // including across nested handlers.
        let thread = self.image.space.clone().execution(r).map_err(|_| 14)?;
        self.alt_stack.on_delivery();
        self.signal_frames.push(Frame {
            address: addr,
            previous: core::mem::replace(&mut self.image.thread, thread),
        });
        self.mask |= u64_field(&action, 24);
        if flags & 0x4000_0000 == 0 {
            self.mask |= bit;
        }
        self.mask &= !UNMASKABLE;
        if flags & 0x8000_0000 != 0 {
            self.signals.with(|map| map.remove(&u64::from(sig)));
        }
        Ok(None)
    }
    pub fn sigreturn(&mut self) -> Sys<()> {
        let addr = self.image.thread.registers().rsp.checked_sub(8).ok_or(14)?;
        if !self.signal_frames.last().is_some_and(|f| f.address == addr) {
            return Err(14);
        }
        let mut saved_stack = [0; 24];
        self.fetch(addr + 24, &mut saved_stack)?;
        let mut bytes = [0u8; 18 * 8];
        self.fetch(addr + 48, &mut bytes)?;
        let reg = |i: usize| u64_field(&bytes, i * 8);
        let mask = self.word(addr + MASK_OFFSET as u64)? & !UNMASKABLE;
        let frame = self.signal_frames.last_mut().unwrap();
        let r = Registers {
            r8: reg(0),
            r9: reg(1),
            r10: reg(2),
            r11: reg(3),
            r12: reg(4),
            r13: reg(5),
            r14: reg(6),
            r15: reg(7),
            rdi: reg(8),
            rsi: reg(9),
            rbp: reg(10),
            rbx: reg(11),
            rdx: reg(12),
            rax: reg(13),
            rcx: reg(14),
            rsp: reg(15),
            rip: reg(16),
            rflags: reg(17),
            ..frame.previous.registers()
        };
        let sp = r.rsp;
        frame.previous.set_registers(r).map_err(|_| 14)?;
        if !self.alt_stack.active(sp) && let Ok(stack) = AltStack::decode(&saved_stack) {
            self.alt_stack = stack;
        }
        self.image.thread = self.signal_frames.pop().unwrap().previous;
        self.mask = mask;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::exception_signal;

    #[test]
    fn user_exception_vectors_select_linux_signals() {
        assert_eq!(exception_signal(0), (8, 1));
        assert_eq!(exception_signal(6), (4, 2));
        assert_eq!(exception_signal(3).0, 5);
        assert_eq!(exception_signal(13).0, 11);
        assert_eq!(exception_signal(17).0, 7);
    }
}
