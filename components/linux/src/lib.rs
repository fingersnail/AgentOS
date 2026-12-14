#![no_std]
#![feature(allocator_ext)]
#![forbid(unsafe_code)]
extern crate alloc;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    borrow::Cow,
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use gate::ServiceState;
use iface_activity::{
    Activities, Activity, ActivityReservation, EndState, EntryExecutor, ExecutorClass,
    ExecutorStep, ResumeState, Start, State, WaitCondition,
};
use iface_domain::{Domains, Exit, ScalarGuard};
use iface_environment::{
    Access, BindingAccess, Builtins, CallSpec, Environments, Slot, Target, ToolExecution, ValueType,
};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_measure::{Measurements, Record};
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion,
    Objects, TypeProvider, VersionHandle,
};
use iface_platform::{Clock, Entropy, Locked, UtcClock, user_memory};
use iface_program::{Entry, LinuxActivities, Program, Programs};
use sha2::{Digest, Sha256};

mod elf;
mod mem_device;
use mem_device::MemDevice;
mod file_command;
mod file_locks;
mod gate;
mod images;
mod mapping;
mod memory;
mod output;
mod path;
mod pipe;
mod pty;
mod polling;
#[cfg(feature = "observations")]
mod profile;

#[cfg(not(feature = "observations"))]
mod profile {
    #[derive(Clone, Copy)]
    pub(super) struct Handle;

    impl Handle {
        pub fn span(self, _: &'static str) {}
        pub fn timed<T>(self, _: &'static str, run: impl FnOnce() -> T) -> T {
            run()
        }
        pub fn enabled(self) -> bool {
            false
        }
        pub fn dispatch(self, _: i32) {}
    }
}
mod readonly;
mod signals;
mod syscall;
mod threads;
mod toolbox;
mod usage;
mod vdso;
mod vfs;
const REGION: &str = "environment-region";
const CALL: u64 = 0x41534f53;
const AT_FDCWD: i32 = -100;
const SYS_GETPID: u64 = 39;

fn report_enomem(id: &ObjectId, operation: &str, detail: u64) {
    #[cfg(target_os = "none")]
    agent_base::machine::print(format_args!("linux ENOMEM activity={id} operation={operation} detail={detail}\n"));
    #[cfg(not(target_os = "none"))]
    let _ = (id, operation, detail);
}
type Sys<T> = Result<T, i32>;
type SavedCall = (u64, [u64; 6]);
#[derive(serde::Deserialize)]
struct Arguments {
    argv: Vec<String>,
    #[serde(default)]
    envp: Vec<String>,
}
enum Action {
    Value(i64),
    Park,
    Restored,
    WaitChildren(Vec<ObjectId>),
    Exit(i32),
    Open {
        slot: Slot,
        path: String,
        name: String,
    },
    Invoke {
        slot: Slot,
        args: Vec<Value>,
        out: u64,
        cap: u64,
    },
}
struct Process {
    image: elf::Image,
    program: ObjectVersion,
    env: Arc<vfs::JobEnvironment>,
    agent: ObjectId,
    files: Arc<ServiceState<vfs::Files>>,
    io_buffer: Vec<u8>,
    reported_enomem: bool,
    pipe_write: Option<syscall::PipeWrite>,
    lock_wait: Option<vfs::LockWait>,
    affinity: Arc<threads::Affinity>,
    private_futexes: Arc<threads::Futexes>,
    cwd: Arc<ThreadLock<String>>,
    creation_mask: Arc<ThreadLock<u16>>,
    stdout: output::Output,
    pid: i32,
    parent_pid: i32,
    threads: Arc<threads::Group>,
    clear_tid: u64,
    futex: Option<threads::Ticket>,
    retiring: Option<i32>,
    heap: Arc<AtomicU64>,
    next_map: Arc<AtomicU64>,
    vfork_parent: Option<(i32, Arc<pipe::Vfork>)>,
    vfork_child: Option<Arc<pipe::Vfork>>,
    faults: u64,
    usage: Arc<usage::ThreadUsage>,
    retry: Option<SavedCall>,
    waiting: Option<String>,
    denied: bool,
    reply: Option<ObjectId>,
    signals: signals::Handlers,
    mask: u64,
    wake: Arc<pipe::Wake>,
    deadline: Option<u64>,
    original_mask: Option<u64>,
    signal_frames: Vec<signals::Frame>,
    alt_stack: signals::AltStack,
}
impl Process {
    fn report_enomem(&mut self, id: &ObjectId, operation: &str, detail: u64) {
        if !core::mem::replace(&mut self.reported_enomem, true) {
            report_enomem(id, operation, detail);
        }
    }

    fn pc(&self, rip: u64) -> u64 {
        // SYSCALL returns the next RIP. A saved call resumes at the instruction
        // in the dispatcher, while the hardware context remains ready to return.
        if self.retry.is_some() {
            rip.saturating_sub(2)
        } else {
            rip
        }
    }
    fn resume(&self) -> ResumeState {
        let r = self.image.thread.registers();
        ResumeState::Linux {
            pc: self.pc(r.rip),
            registers: vec![r.rax, r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9, r.rsp],
        }
    }
    fn returned(&mut self, value: i64) -> Result<(), ObjectError> {
        let mut r = self.image.thread.registers();
        r.rax = value as u64;
        self.image
            .thread
            .set_registers(r)
            .map_err(|_| ObjectError::InvalidData)?;
        self.retry = None;
        self.waiting = None;
        self.deadline = None;
        if let Some(mask) = self.original_mask.take() {
            self.mask = mask;
        }
        Ok(())
    }
}
struct Linux {
    carriers: Option<Arc<dyn iface_platform::Carriers>>,
    #[cfg(feature = "observations")]
    execution_observer: Option<iface_measure::linux::ExecutionObserver>,
    images: images::Images,
    domains: Arc<dyn Domains>,
    mapper: Arc<mapping::Mapper>,
    profile: profile::Handle,
    env: Arc<dyn Environments>,
    objects: Arc<dyn Objects>,
    store: Arc<dyn ObjectStore>,
    programs: Arc<dyn Programs>,
    activities: Arc<dyn Activities>,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    measure: Arc<dyn Measurements>,
    cpu: fn() -> u32,
    online_mask: u64,
    utc: Option<Arc<dyn UtcClock>>,
    wall_epoch: ThreadLock<Option<(u64, u64)>>,
    vdso: ThreadLock<Option<vdso::Vdso>>,
    next_pid: core::sync::atomic::AtomicI32,
    processes: ThreadLock<BTreeMap<ObjectId, Box<Process>>>,
    tasks: ThreadLock<signals::Tasks>,
    futexes: Arc<threads::Futexes>,
    file_view: vfs::FileView,
    terminals: Arc<pty::Devices>,
    locks: Arc<file_locks::Locks>,
    local_quota: Option<u64>,
    toolbox: Arc<toolbox::Toolbox>,
}
/// Owns the unpublished Linux state until the activity service accepts the ID.
struct PreparedChild<'a> {
    linux: &'a Linux,
    reservation: Option<ActivityReservation>,
}

impl PreparedChild<'_> {
    fn publish(mut self, cpu: Option<u32>) -> Result<ObjectId, ObjectError> {
        let reservation = self.reservation.take().expect("pending child");
        let id = reservation.id().clone();
        self.linux
            .activities
            .publish_reserved(
                reservation,
                vec![Arc::new(iface_harness::CommandStatus::new())],
                cpu,
            )
            .map_err(|_| {
                self.linux.discard_child(&id);
                ObjectError::Conflict
            })
    }
}

impl Drop for PreparedChild<'_> {
    fn drop(&mut self) {
        if let Some(reservation) = &self.reservation {
            self.linux.discard_child(reservation.id());
        }
    }
}

fn failed(e: impl core::fmt::Debug) -> CallError {
    CallError::Failed(format!("{e:?}"))
}
impl Linux {
    fn record(
        &self,
        kind: &'static str,
        activity: Option<&ObjectId>,
        object: Option<&ObjectId>,
        value: u64,
    ) {
        if !self.measure.enabled() {
            return;
        }
        let _span = self.profile.span("linux.profile.phase.measure.record");
        self.measure.record(Record {
            kind: kind.into(),
            time_ns: self.clock.now_ns(),
            cpu: (self.cpu)(),
            object: object.cloned(),
            activity: activity.cloned(),
            cause: None,
            value,
        });
    }
    fn load_image<S: AsRef<[u8]>>(
        &self,
        env: &ObjectId,
        program: &ObjectVersion,
        argv: &[S],
        envp: &[S],
    ) -> Result<elf::Image, ObjectError> {
        let _span = self.profile.span("linux.profile.phase.elf.load");
        let bindings = self
            .env
            .image_region_mappings(env)
            .map_err(|e| match e {
                iface_environment::EnvironmentError::OutOfMemory => ObjectError::OutOfMemory,
                iface_environment::EnvironmentError::Exhausted => ObjectError::Exhausted,
                _ => ObjectError::InvalidData,
            })?;
        let image = elf::load(
            self.domains.as_ref(),
            self.entropy.as_ref(),
            self.prepared(program)?.as_ref(),
            argv,
            envp,
            self.mapper.clone(),
            bindings,
            self.clock.tsc_parameters().map(|clock| {
                self.vdso.with(|vdso| {
                    vdso.get_or_insert_with(|| vdso::Vdso::new(clock, self.realtime_epoch().ok()))
                        .clone()
                })
            }),
            |path, bias| self.interpreter(env, path, bias),
        )
        .map_err(elf::object_error)?;
        image.regions.with(|r| r.file_env = Some(env.clone()));
        Ok(image)
    }
    fn start(
        &self,
        ctx: &CallContext,
        env: &ObjectId,
        program: ObjectVersion,
        args: &Arguments,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        self.start_attached(ctx, vfs::JobEnvironment::attach(self, env), program, args, input, false)
    }

    fn start_attached(
        &self,
        ctx: &CallContext,
        environment: vfs::JobEnvironment,
        program: ObjectVersion,
        args: &Arguments,
        input: Option<&ObjectId>,
        closed_paths: bool,
    ) -> Result<ObjectId, ObjectError> {
        let env = &environment.id;
        user_memory::admit().map_err(|_| {
            report_enomem(&ctx.activity, "process-start", 0);
            ObjectError::OutOfMemory
        })?;
        agent_base::timing::mark("linux.process.start", ctx.activity.random as u64, 0);
        let _span = self.profile.span("linux.profile.phase.process.start");
        let since = self.clock.now_ns();
        self.ensure_tmp(env)?;
        let image = self.load_image(env, &program, &args.argv, &args.envp).inspect_err(|error| {
            if *error == ObjectError::OutOfMemory {
                report_enomem(&ctx.activity, "elf-load", 0);
            }
        })?;
        let pid = self.pid().map_err(|_| ObjectError::Exhausted)?;
        let files = Arc::new(ServiceState::new(vfs::Files::for_process(env.clone(), self.locks.clone(), closed_paths)));
        let proc = Process {
            heap: Arc::new(AtomicU64::new(image.heap)),
            next_map: Arc::new(AtomicU64::new(syscall::FIRST_MAP)),
            vfork_parent: None,
            vfork_child: None,
            usage: usage::ThreadUsage::new(image.thread.fault_counters(), 0),
            image,
            program: program.clone(),
            env: Arc::new(environment),
            agent: ctx.agent.clone(),
            files,
            io_buffer: Vec::new(),
            reported_enomem: false,
            pipe_write: None,
            lock_wait: None,
            affinity: threads::Affinity::new(self.online_mask),
            private_futexes: threads::Futexes::new(),
            cwd: Arc::new(ThreadLock::new("/".into())),
            creation_mask: Arc::new(ThreadLock::new(0o022)),
            stdout: output::Output::new(
                self.objects.create(
                    REGION,
                    ObjectData {
                        bytes: vec![],
                        references: vec![],
                    },
                )?,
                pid,
                self.clock.clone(),
            ),
            pid,
            wake: pipe::Wake::new(pid, self.activities.clone(), self.profile.clone()),
            deadline: None,
            original_mask: None,
            signal_frames: vec![],
            alt_stack: signals::AltStack::DISABLED,
            parent_pid: 1,
            threads: threads::Group::new(pid),
            clear_tid: 0,
            futex: None,
            retiring: None,
            faults: 0,
            retry: None,
            waiting: None,
            denied: false,
            reply: None,
            signals: Arc::new(ThreadLock::new(BTreeMap::new())),
            mask: 0,
        };
        let output = proc.stdout.id.clone();
        let id = self.spawn(&ctx.activity, proc, input).inspect_err(|_| {
            let _ = self.objects.delete(&output);
        })?;
        self.record(
            "linux.elf_load_ns",
            Some(&id),
            Some(&program.id),
            self.clock.now_ns().saturating_sub(since),
        );
        Ok(id)
    }
    fn pid(&self) -> Sys<i32> {
        use core::sync::atomic::Ordering;
        self.next_pid
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| 11)
    }
    fn spawn(
        &self,
        parent: &ObjectId,
        proc: Process,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        let start = Start {
            agent: proc.agent.clone(),
            program: proc.program.clone(),
            environment: proc.env.id.clone(),
            input: input.cloned(),
            cause: None,
            parent: Some(parent.clone()),
            resume: proc.resume(),
        };
        let cpu = self.affinity_cpu(proc.affinity.mask());
        let leader = proc.pid == proc.threads.id;
        let reservation = self.activities.reserve_creation(start)
            .map_err(|_| ObjectError::Conflict)?;
        let id = self.prepare_child(reservation, Box::new(proc)).publish(cpu)?;
        if leader {
            agent_base::timing::mark(
                "linux.spawn.process",
                id.random as u64,
                parent.random as u64,
            );
        }
        Ok(id)
    }

    fn register_child(&self, id: &ObjectId, proc: Box<Process>) {
        proc.image.regions.with(|r| {
            r.owner.get_or_insert_with(|| id.clone());
        });
        self.tasks
            .with(|tasks| tasks.insert(proc.pid, signals::TargetTask::new(id, &proc)));
        self.insert_process(id, proc);
    }

    fn prepare_child(
        &self,
        reservation: ActivityReservation,
        proc: Box<Process>,
    ) -> PreparedChild<'_> {
        self.register_child(reservation.id(), proc);
        PreparedChild {
            linux: self,
            reservation: Some(reservation),
        }
    }

    fn discard_child(&self, id: &ObjectId) {
        // A failed publication never started a process. Unregister its task
        // without accumulating execution usage or sending a child-exit signal.
        drop(self.tasks.with(|tasks| tasks.remove_activity(id)));
        if let Some(proc) = self.processes.with(|all| all.remove(id)) {
            proc.image.regions.with(|r| {
                if r.owner.as_ref() == Some(id) {
                    r.owner = None;
                }
            });
        }
    }
    fn sync(&self, id: &ObjectId, p: &Process) -> Result<(), ObjectError> {
        let _span = self.profile.span("linux.profile.phase.process.sync");
        if !matches!(
            self.activities.get_shared(id).as_deref().map(|a| &a.state),
            Ok(State::Running { .. })
        ) {
            return Err(ObjectError::Conflict);
        }
        p.stdout.sync_with(&*self.objects, || {
            p.image.regions.with(|r| r.sync(&*p.image.space, None))
        })
    }
    fn sync_published(&self, id: &ObjectId) -> Result<(), iface_environment::EnvironmentError> {
        let p = self
            .take(id)
            .map_err(|_| iface_environment::EnvironmentError::Unknown)?;
        let result = self.sync(id, &p);
        self.put(id, p);
        result.map_err(|error| match error {
            ObjectError::OutOfMemory => iface_environment::EnvironmentError::OutOfMemory,
            _ => iface_environment::EnvironmentError::Exhausted,
        })
    }
    fn finish_oom(&self, id: &ObjectId, mut p: Box<Process>, address: u64) -> Result<(), ObjectError> {
        p.report_enomem(id, "page-fault", address);
        self.finish(id, p, -9)
    }

    fn finish(&self, id: &ObjectId, p: Box<Process>, code: i32) -> Result<(), ObjectError> {
        self.end_group(&p.threads, code);
        self.retire(id, p, code)
    }
    fn complete(&self, id: &ObjectId, p: Box<Process>, code: i32) -> Result<(), ObjectError> {
        if self.measure.enabled() {
            self.record(
                "linux.private_rx_pages",
                Some(id),
                Some(&p.program.id),
                p.image.regions.with(|r| r.rx_pages()),
            );
            self.record("linux.page_faults", Some(id), Some(&p.program.id), p.faults);
        }
        let output = p.stdout.id.clone();
        let diagnostic = if code == -7 {
            p.image
                .regions
                .with(|r| r.fatal.take())
                .map(|info| serde_json::to_vec(&info))
                .transpose()
                .map_err(|_| ObjectError::InvalidData)?
        } else {
            None
        };
        // Release page leases before completion wakes dependent activities.
        drop(p);
        self.finish_command(id, output, code, diagnostic)?;

        Ok(())
    }
    fn command_status(
        &self,
        id: &ObjectId,
    ) -> Result<Arc<iface_harness::CommandStatus>, ObjectError> {
        self.activities
            .attachment(id)
            .and_then(|a| a.downcast::<iface_harness::CommandStatus>().ok())
            .ok_or(ObjectError::InvalidData)
    }
    fn finish_command(
        &self,
        id: &ObjectId,
        output: ObjectId,
        code: i32,
        diagnostic: Option<Vec<u8>>,
    ) -> Result<(), ObjectError> {
        self.command_status(id)?
            .call_once(|| iface_harness::CommandExit { code, diagnostic });
        self.activities
            .finish(id, EndState::Completed(Some(output)))
            .map_err(|_| ObjectError::Conflict)
    }
    fn result(&self, id: &ObjectId) -> Result<(i32, ObjectId), CallError> {
        self.raw_result(id)
            .map(|(code, output)| (if code < 0 { 128 - code } else { code }, output))
    }
    fn raw_result(&self, id: &ObjectId) -> Result<(i32, ObjectId), CallError> {
        let State::Ended(EndState::Completed(Some(r))) =
            &self.activities.get_shared(id).map_err(failed)?.state
        else {
            return Err(CallError::Failed("activity has not completed".into()));
        };
        if r.kind != REGION {
            return Err(CallError::InvalidArguments);
        }
        let slot = self.command_status(id).map_err(failed)?;
        Ok((slot.get().ok_or(CallError::InvalidArguments)?.code, r.clone()))
    }
    fn take(&self, id: &ObjectId) -> Result<Box<Process>, ObjectError> {
        self.processes
            .with(|s| s.remove(id))
            .ok_or(ObjectError::NotFound)
    }
    fn insert_process(&self, id: &ObjectId, p: Box<Process>) {
        p.wake.blocked.store(p.mask, Ordering::SeqCst);
        p.wake
            .defer
            .store(p.vfork_parent.is_some(), Ordering::SeqCst);
        p.wake
            .retiring
            .store(p.retiring.is_some(), Ordering::SeqCst);
        self.processes.with(|s| s.insert(id.clone(), p));
    }
    fn process_live(&self, id: &ObjectId) -> bool {
        matches!(
            self.activities.get_shared(id).as_deref().map(|a| &a.state),
            Ok(State::Created | State::Ready | State::Running { .. } | State::Waiting(_))
        )
    }
    fn put(&self, id: &ObjectId, p: Box<Process>) {
        self.insert_process(id, p);
        // Cancellation can run its finalizer while the carrier owns the process.
        if !self.process_live(id) {
            drop(self.processes.with(|s| s.remove(id)));
        }
    }
    fn deny(&self, id: &ObjectId, agent: &ObjectId) -> Result<(), CallError> {
        // shell_output identifies the top-level job even when a foreground
        // subprocess is the activity suspended in openat.
        let mut next = id.clone();
        let mut visited = BTreeSet::new();
        while visited.insert(next.clone()) {
            if self.deny_matching(&next, agent, None) {
                return Ok(());
            }
            let Ok(activity) = self.activities.get_shared(&next) else {
                break;
            };
            if &activity.start.agent != agent {
                break;
            }
            let State::Waiting(WaitCondition::Activity(child)) = &activity.state else {
                break;
            };
            next = child.clone();
        }
        Err(CallError::InvalidArguments)
    }

    fn deny_matching(
        &self,
        id: &ObjectId,
        agent: &ObjectId,
        expected: Option<(&ObjectId, &str)>,
    ) -> bool {
        let condition = self.processes.with(|all| {
            let p = all.get_mut(id)?;
            let name = p.waiting.as_ref()?;
            if &p.agent != agent || expected.is_some_and(|slot| slot != (&p.env, name.as_str())) {
                return None;
            }
            p.denied = true;
            Some(WaitCondition::Binding {
                environment: p.env.id.clone(),
                name: name.clone(),
            })
        });
        if let Some(condition) = condition {
            self.activities.interrupt_wait(id, &condition);
            return true;
        }
        false
    }
}

impl LinuxActivities for Linux {
    fn run_slice(&self, id: &ObjectId) -> Result<(), ObjectError> {
        let activity = self
            .activities
            .get_shared(id)
            .map_err(|_| ObjectError::NotFound)?;
        if !matches!(activity.resume, ResumeState::Linux { .. })
            || !matches!(activity.state, State::Running { .. })
        {
            return Err(ObjectError::Conflict);
        }
        self.activities
            .execute(&activity)
            .map_err(|_| ObjectError::Conflict)
    }
}

impl Linux {
    fn run_dispatched(
        &self,
        id: &ObjectId,
        mut tail: Option<&mut ExecutorStep>,
    ) -> Result<(), ObjectError> {
        let p = self.take(id)?;
        // This step already owns the process. Give queued carriers a turn
        // before entering user mode so they can claim other work or retire.
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_to_ready();
        self.profile.dispatch(p.pid);
        let _span = self.profile.span("linux.profile.phase.linux.dispatch");
        if let Err(e) = self.advance(id, p, tail.as_deref_mut()) {
            self.processes.with(|all| all.remove(id));
            self.activities
                .finish(id, EndState::Failed(format!("{e:?}")))
                .map_err(|_| ObjectError::Conflict)?;
        } else if !matches!(tail, Some(ExecutorStep::Yield(_))) {
            self.interrupt_pending(id);
        }
        Ok(())
    }
}

impl Linux {
    fn advance(
        &self,
        id: &ObjectId,
        mut p: Box<Process>,
        tail: Option<&mut ExecutorStep>,
    ) -> Result<(), ObjectError> {
        use core::sync::atomic::Ordering;
        p.wake.disarm();
        let mut fault_pages = memory::FaultPages::default();
        // Direct dispatch gives the caller a chance to drain active measurements
        // between syscall bursts. Tail dispatch uses the carrier scheduler.
        #[cfg(feature = "observations")]
        let trace_slice = tail.is_none() && self.measure.enabled();
        #[cfg(feature = "observations")]
        let mut traced_traps = 0;
        loop {
            if p.wake.ended.load(Ordering::Acquire) != 0 {
                return Ok(());
            }
            #[cfg(feature = "observations")]
            if trace_slice {
                if traced_traps == 128 {
                    break;
                }
                traced_traps += 1;
            }
            if p.affinity.mask() & (1 << (self.cpu)()) == 0 {
                break;
            }
            if p.stdout.due(&*self.clock)
                && matches!(
                    self.activities.get_shared(id).as_deref().map(|a| &a.state),
                    Ok(State::Running { .. })
                )
            {
                p.stdout.sync(&*self.objects)?;
            }
            if let Some(code) = p.threads.ending().or(p.retiring) {
                if code >= 0 {
                    self.sync(id, &p)?;
                }
                return self.retire(id, p, code);
            }
            p.wake.blocked.store(p.mask, Ordering::SeqCst);
            let generation = p.wake.generation.load(Ordering::SeqCst);
            if p.vfork_parent.is_none()
                && (p.wake.pending.load(Ordering::SeqCst)
                    | p.threads.pending.load(Ordering::SeqCst))
                    & !p.mask
                    != 0
            {
                if let Some(signal) = p.deliver_signal(self).unwrap_or(Some(11)) {
                    return self.finish(id, p, -signal);
                }
            }
            let trap = if p.retry.is_none() {
                let entered = images::retry_page_allocation(
                    || {
                        let _users = p.image.gate.user();
                        // Check again if reclamation allowed a concurrent exit_group.
                        if p.wake.ended.load(Ordering::Acquire) != 0 || p.threads.ending().is_some() {
                            return Ok(None);
                        }
                        self.profile.timed("linux.profile.phase.domain.run", || {
                            if p.denied
                                || !p.signal_frames.is_empty()
                                || self.measure.enabled()
                                || self.profile.enabled()
                            {
                                return p.image.thread.run();
                            }
                            p.image.thread.run_with_scalar_returns(
                                &[(SYS_GETPID, p.threads.id as u64)],
                                &[
                                    ScalarGuard::U64(&p.wake.pending, 0),
                                    ScalarGuard::U64(&p.threads.pending, 0),
                                    p.threads.running_guard(),
                                    ScalarGuard::U64(&p.wake.ended, 0),
                                ],
                            )
                        }).map(Some)
                    },
                    |error| *error == iface_domain::Error::Exhausted,
                    || self.reclaim_file_pages(),
                );
                let Some(exit) = entered.transpose() else { continue };
                Some(exit)
            } else {
                None
            };
            // A cancelled carrier may have returned with a syscall or fault.
            // Drop the image before servicing it, including for lease-free jobs.
            if p.wake.ended.load(Ordering::Acquire) != 0 {
                return Ok(());
            }
            if matches!(trap, Some(Ok(Exit::Preempted))) {
                break;
            }
            // A peer can request group exit while this context is returning
            // from userspace. Recheck before the trapped call has side effects.
            if p.threads.ending().is_some() {
                continue;
            }
            let (number, args) = match p.retry {
                Some(saved) => saved,
                None => match trap.expect("user exit") {
                    Err(iface_domain::Error::Exhausted) => return self.finish_oom(id, p, 0),
                    Err(_) => return self.finish(id, p, 125),
                    Ok(exit) => match exit {
                        Exit::Syscall { number, args } => (number, args),
                        Exit::Preempted => break,
                        Exit::Finished { status } => {
                            self.sync(id, &p)?;
                            return self.finish(id, p, status as i32);
                        }
                        Exit::PageFault {
                            address,
                            access,
                            present,
                        } => {
                            p.faults += 1;
                            #[cfg(all(feature = "observations", target_os = "none"))]
                            gate::counts::fault(false);
                            let write = access == iface_domain::Access::Write;
                            if !present {
                                let fault = images::retry_page_allocation(
                                    || fault_pages.handle(
                                        &p.image.memory, &*p.image.space, address, access, &*self.mapper.pages,
                                    ),
                                    |error| *error == iface_domain::Error::Exhausted,
                                    || self.reclaim_file_pages(),
                                );
                                match fault {
                                    Ok(memory::Resolution::FirstWrite) => {
                                        p.usage.resident_fault();
                                        #[cfg(all(feature = "observations", target_os = "none"))]
                                        gate::counts::first_write();
                                        continue;
                                    }
                                    Ok(memory::Resolution::Mapped) => {
                                        p.usage.resident_fault();
                                        continue;
                                    }
                                    Ok(memory::Resolution::Outside) => {}
                                    Err(iface_domain::Error::Exhausted) => return self.finish_oom(id, p, address),
                                    Err(_) => return self.finish(id, p, -11),
                                }
                            }
                            if present
                                && !(write && p.image.regions.with(|r| r.writable_alias(address)))
                                || access == iface_domain::Access::Execute
                                    && p.image.regions.with(|r| r.private_mode(address))
                                        != Some(iface_domain::Protection::ReadExecute)
                            {
                                return self.finish(id, p, -11);
                            }
                            let registers = p.image.thread.registers();
                            if p.image
                                .regions
                                .with(|r| r.incompatible_instruction(registers, address, write))
                            {
                                return self.finish(id, p, -7);
                            }
                            let fault = images::retry_page_allocation(
                                || p.image.regions.with(|r| r.fault(&*p.image.space, address, write)),
                                |error| matches!(error, mapping::Fault::Exhausted),
                                || self.reclaim_file_pages(),
                            );
                            match fault {
                                Ok(mapping::FaultSource::Resident) => {
                                    p.usage.resident_fault();
                                    continue;
                                }
                                Ok(mapping::FaultSource::Backing) => continue,
                                Err(mapping::Fault::Invalid) => return self.finish(id, p, -11),
                                Err(mapping::Fault::Exhausted) => return self.finish_oom(id, p, address),
                                Err(mapping::Fault::BeyondEof) => return self.finish(id, p, -7),
                                Err(mapping::Fault::Retry) => break,
                                Err(mapping::Fault::Conflict { object, owner }) => {
                                    if self.mapper.owner(&object).as_ref() != Some(&owner) {
                                        continue;
                                    }
                                    // A rejected cycle never reaches a wait synchronization point.
                                    let Some(_registration) = self.mapper.dependency(
                                        self.activities.as_ref(),
                                        id,
                                        &owner,
                                    ) else {
                                        return self.finish(id, p, -7);
                                    };
                                    self.sync(id, &p)?;
                                    let resume = p.resume();
                                    self.put(id, p);
                                    match self.activities.wait(
                                        id,
                                        resume,
                                        WaitCondition::BorrowReleased {
                                            object,
                                            holder: owner,
                                        },
                                    ) {
                                        Ok(()) => return Ok(()),
                                        Err(iface_activity::ActivityError::DependencyCycle) => {
                                            return self.finish(id, self.take(id)?, -7);
                                        }
                                        Err(_) => return Err(ObjectError::Conflict),
                                    }
                                }
                            }
                        }
                        Exit::Exception { vector, .. } => {
                            if let Some(signal) = p.deliver_exception(self, vector).unwrap_or(Some(11)) {
                                return self.finish(id, p, -signal);
                            }
                            continue;
                        }
                        Exit::UnsupportedInt80 => {
                            p.returned(-38)?;
                            continue;
                        }
                    },
                },
            };
            if p.image.gate.has_leases.load(Ordering::Acquire)
                && !matches!(
                    self.activities.get_shared(id).as_deref().map(|a| &a.state),
                    Ok(State::Running { .. })
                )
            {
                return Ok(());
            }
            let measured = self.measure.enabled().then(|| self.clock.now_ns());
            #[cfg(feature = "observations")]
            let service = self.profile.syscall(number);
            p.wake.pipe_watch.store(false, Ordering::Relaxed);
            // The group ID is immutable for the lifetime of this process.
            let action = if number == SYS_GETPID && !p.denied {
                Action::Value(i64::from(p.threads.id))
            } else {
                p.syscall(self, id, number, args).unwrap_or_else(|errno| {
                    if errno == 12 {
                        p.report_enomem(id, "syscall", number);
                    }
                    if errno == pipe::BLOCKED {
                        Action::Park
                    } else {
                        let suppress_pipe = match number {
                            44 => args[3] & 0x4000 != 0,
                            46 => args[2] & 0x4000 != 0,
                            _ => false,
                        };
                        if errno == 32 && !suppress_pipe {
                            p.wake.signal(13);
                        }
                        Action::Value(-i64::from(errno))
                    }
                })
            };
            #[cfg(feature = "observations")]
            drop(service);
            let label = measured.map(|start| {
                let label = syscall::name(number);
                if p.retry.is_none() {
                    self.record(
                        iface_measure::names::register(&format!("linux.syscall.{label}.count")),
                        Some(id),
                        Some(&p.program.id),
                        1,
                    );
                }
                self.record(
                    iface_measure::names::register(&format!("linux.syscall.{label}.ns")),
                    Some(id),
                    Some(&p.program.id),
                    self.clock.now_ns().saturating_sub(start),
                );
                label
            });
            match action {
                Action::Restored => {}
                Action::Park => {
                    self.sync(id, &p)?;
                    #[cfg(feature = "observations")]
                    if p.wake.pipe_watch.load(Ordering::Relaxed) {
                        self.profile.pipe_wait(p.pid);
                    }
                    p.retry = Some((number, args));
                    let resume = p.resume();
                    let wake = p.wake.clone();
                    if !wake.arm(p.deadline)? {
                        return Ok(());
                    }
                    let interrupted = p.vfork_parent.is_none()
                        && wake.pending.load(Ordering::SeqCst) & !p.mask != 0;
                    self.put(id, p);
                    self.activities
                        .wait(id, resume, wake.key.clone())
                        .map_err(|_| ObjectError::Conflict)?;
                    if interrupted || wake.generation.load(Ordering::SeqCst) != generation {
                        self.activities.signal(&wake.key);
                    }
                    return Ok(());
                }
                Action::Value(n) => {
                    if let Some(label) = label.as_deref() {
                        if n == -38 {
                            self.record(
                                iface_measure::names::register(&format!("linux.enosys.{label}.count")),
                                Some(id),
                                Some(&p.program.id),
                                1,
                            );
                        }
                        if n < 0 {
                            self.record(
                                iface_measure::names::register(&format!("linux.errno.{label}.{}.count", -n)),
                                Some(id),
                                Some(&p.program.id),
                                1,
                            );
                            if number == 9 {
                                self.record(
                                    iface_measure::names::register(&format!("linux.mmap_flags.{:x}.{:x}", args[2], args[3])),
                                    Some(id),
                                    None,
                                    args[1],
                                );
                            }
                        }
                        if p.waiting.is_some() && n >= 0 {
                            self.record(
                                "linux.open_retry.pc",
                                Some(id),
                                Some(&p.env),
                                p.pc(p.image.thread.registers().rip),
                            );
                            self.record("linux.open_retry.fd", Some(id), Some(&p.env), n as u64);
                        }
                    }
                    p.returned(n)?;
                    if matches!(number, 24 | 59) && n == 0 {
                        break;
                    }
                }
                Action::WaitChildren(children) => {
                    self.sync(id, &p)?;
                    p.retry = Some((number, args));
                    let resume = p.resume();
                    self.put(id, p);
                    self.activities
                        .wait_any(id, resume, &children)
                        .map_err(|_| ObjectError::Conflict)?;
                    return Ok(());
                }
                Action::Exit(code) => {
                    self.sync(id, &p)?;
                    return self.retire(id, p, code);
                }
                Action::Open { slot, path, name } => {
                    if p.denied {
                        p.denied = false;
                        p.returned(-2)?;
                        continue;
                    }
                    p.retry = Some((number, args));
                    p.waiting = Some(name.clone());
                    let env = p.env.id.clone();
                    let resume = p.resume();
                    self.put(id, p);
                    match self.env.access_before_wait(
                        &env,
                        slot,
                        id,
                        resume,
                        Access::OpenPath(path),
                        None,
                        &mut || self.sync_published(id),
                    ) {
                        Ok(BindingAccess::Bound(_)) => {
                            p = self.take(id)?;
                            p.waiting = None;
                        }
                        Ok(BindingAccess::Waiting(_)) => {
                            if self.processes.with(|s| s.get(id).is_some_and(|p| p.denied)) {
                                self.activities.interrupt_wait(
                                    id,
                                    &WaitCondition::Binding {
                                        environment: env,
                                        name,
                                    },
                                );
                            }
                            return Ok(());
                        }
                        Err(_) => {
                            p = self.take(id)?;
                            p.returned(-5)?;
                        }
                    }
                }
                Action::Invoke {
                    slot,
                    args: values,
                    out,
                    cap,
                } => {
                    p.retry = Some((number, args));
                    let env = p.env.id.clone();
                    let ctx = CallContext {
                        agent: p.agent.clone(),
                        activity: id.clone(),
                    };
                    let resume = p.resume();
                    let result = if let Some(request) = p.reply.clone() {
                        self.env
                            .take_reply_result(id, &request)
                            .map(|r| r.map(CallOutcome::Returned))
                            .unwrap_or(Ok(CallOutcome::Pending(request)))
                    } else {
                        self.put(id, p);
                        let result = self.env.invoke_before_wait(
                            &ctx,
                            &env,
                            slot,
                            values,
                            resume.clone(),
                            &mut || self.sync_published(id),
                        );
                        if matches!(&result,Ok(CallOutcome::Pending(req)) if req==id) {
                            return Ok(());
                        }
                        p = self.take(id)?;
                        result
                    };
                    match result {
                        Ok(CallOutcome::Returned(values)) => {
                            p.reply = None;
                            let n = p
                                .output_values(&values, out, cap)
                                .unwrap_or_else(|e| -i64::from(e));
                            p.returned(n)?;
                        }
                        Ok(CallOutcome::Pending(req)) => {
                            self.sync(id, &p)?;
                            p.reply = Some(req.clone());
                            self.put(id, p);
                            let wait = WaitCondition::InterfaceReply(req.clone());
                            self.activities
                                .wait(id, resume, wait.clone())
                                .map_err(|_| ObjectError::Conflict)?;
                            if self.env.reply_ready(id, &req) {
                                self.activities.signal(&wait);
                            }
                            return Ok(());
                        }
                        Err(_) => {
                            p.reply = None;
                            p.returned(-22)?;
                        }
                    }
                }
            }
        }
        let resume = p.resume();
        self.put(id, p);
        agent_base::record_executor_yield(id.random);
        if let Some(outcome) = tail {
            *outcome = ExecutorStep::Yield(resume);
            return Ok(());
        }
        self.activities
            .yield_ready(id, resume)
            .map_err(|_| ObjectError::Conflict)
    }
}

const RUN: CallSpec = CallSpec {
    name: "linux.run",
    parameters: &[
        ("environment", ValueType::Object, "The environment used by the program"),
        (
            "program",
            ValueType::Text,
            "Linux ELF program object ID or file view absolute path",
        ),
        ("argv", ValueType::Text, "Array of JSON strings containing argv[0]"),
        ("envp", ValueType::Text, "JSON array of NAME=value strings"),
        ("closed_paths", ValueType::Bool, "When true, returns ENOENT for undeclared paths. When false, waits for binding. Child processes inherit this setting."),
    ],
    returns: &[ValueType::Object],
    description: "Run ELF or #! script with absolute interpreter path in specified environment, return this Agent's activity ID. Starting by path will check execute permission, report missing file, interpreter or format error.",
};

const MOUNT_TOOLS: CallSpec = CallSpec {
    name: "linux.mount_tools",
    parameters: &[("environment", ValueType::Object, "Environment ID to load the runtime file")],
    returns: &[ValueType::U64],
    description: "Bind the read-only files of the startup toolkit to the environment, prepare the writable working directory /app and temporary directory, and return the number of mounted files. Can be called repeatedly. Use shell_run, file_read/write, or Python before using the toolkit in the current environment. Report the reason if the startup package is missing or the path is occupied by other files.",
};

const SPECS: &[CallSpec] = &[
    CallSpec {
        name: "linux.output",
        parameters: &[("activity", ValueType::Object, "activity returned by linux.run")],
        returns: &[ValueType::Object],
        description: "Read the Linux activity object that has been published for this Agent's output area.",
    },
    CallSpec {
        name: "linux.import",
        parameters: &[("elf", ValueType::Bytes, "Complete x86-64 static ELF bytes")],
        returns: &[ValueType::Object],
        description: "Validate and save ELF by content hash, return a runnable program object.",
    },
    CallSpec {
        name: "linux.result",
        parameters: &[("activity", ValueType::Object, "activity returned by linux.run")],
        returns: &[ValueType::I64, ValueType::Object],
        description: "Read the exit code of a completed activity and the area object containing standard output and error, report an error if the activity has not yet ended.",
    },
    CallSpec {
        name: "linux.deny_path",
        parameters: &[("activity", ValueType::Object, "This Agent activity is waiting for the file")],
        returns: &[],
        description: "Return ENOENT for the missing path this time. You can pass the job activity returned by shell_output, including jobs waiting for this Agent's foreground child process. Return InvalidArguments when there is no file waiting to be opened.",
    },
];
impl KernelInterface for Linux {
    fn invoke(&self, ctx: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        use Value::*;
        let values = match (call.name.as_str(), call.arguments.as_slice()) {
            (pty::CALL_NAME, []) => vec![U64((5 << 8) | 2)],
            ("linux.null", [U64(_)]) => vec![Bytes(Vec::new())],
            (name, [U64(length)]) if MemDevice::from_call(name).is_some() => {
                let mut bytes = vec![0; (*length).min(syscall::IO_CHUNK as u64) as usize];
                self.entropy.fill(&mut bytes).map_err(failed)?;
                vec![Bytes(bytes)]
            }
            ("linux.mount_tools", [Object(env)]) => {
                let count = self.toolbox.mount(self, env)?;
                // The Worker derives its private environment after this call.
                // An empty workspace needs the same local policy as one with input files.
                self.tool_local_dirs(env, "/app").map_err(failed)?;
                vec![U64(count)]
            }
            ("linux.run", [Object(env), Text(target), Text(argv), Text(envp), Bool(closed_paths)]) => {
                let mut argv = serde_json::from_str(argv).map_err(failed)?;
                let environment = vfs::JobEnvironment::attach(self, env);
                let program = if target.starts_with('/') {
                    self.path_program(&environment, target, &mut argv).map_err(|errno|
                        CallError::Failed(format!("Unable to start {target} (errno {errno}). Check file binding, execution permissions, and interpreter path. The startup toolkit can be loaded into the current environment using linux.mount_tools.")))?
                } else {
                    let id = ObjectId::parse(target).ok_or(CallError::InvalidArguments)?;
                    self.objects.read(&id, None).map_err(failed)?.revision
                };
                let args = Arguments {
                    argv,
                    envp: serde_json::from_str(envp).map_err(failed)?,
                };
                vec![Object(
                    self.start_attached(ctx, environment, program, &args, None, *closed_paths).map_err(failed)?,
                )]
            }
            ("linux.import", [Bytes(bytes)]) => vec![Object(self.import(bytes)?.id)],
            ("linux.output", [Object(id)]) => {
                let activity = self.activities.get_shared(id).map_err(failed)?;
                if activity.start.agent != ctx.agent {
                    return Err(CallError::InvalidArguments);
                }
                let output = self
                    .tasks
                    .with(|t| t.by_activity(id).map(|p| p.output.clone()));
                vec![Object(match output {
                    Some(id) => id,
                    None => self.result(id)?.1,
                })]
            }
            ("linux.result", [Object(id)]) => {
                let (code, output) = self.result(id)?;
                vec![I64(i64::from(code)), Object(output)]
            }
            ("linux.deny_path", [Object(id)]) => {
                self.deny(id, &ctx.agent)?;
                vec![]
            }
            _ => return Err(CallError::InvalidArguments),
        };
        Ok(CallOutcome::Returned(values))
    }
}
struct LinuxEntry(Weak<Linux>);

impl LinuxEntry {
    fn run(&self, activity: &Activity, tail: Option<&mut ExecutorStep>) -> Result<(), String> {
        if let ResumeState::Linux { pc, .. } = &activity.resume {
            agent_base::timing::mark("cli.linux_resume", activity.id.random as u64, *pc);
        }
        self.0
            .upgrade()
            .ok_or("Linux runtime closed")?
            .run_dispatched(&activity.id, tail)
            .map_err(|e| format!("{e:?}"))
    }
}

impl EntryExecutor for LinuxEntry {
    fn launch(
        &self,
        caller: &CallContext,
        program: &ObjectVersion,
        entry: &Entry,
        environment: &ObjectId,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        if !matches!(entry, Entry::Elf { .. }) {
            return Err(ObjectError::InvalidData);
        }
        let linux = self.0.upgrade().ok_or(ObjectError::NotFound)?;
        let args = if let Some(id) = input {
            let object = linux.objects.read(id, None)?;
            serde_json::from_slice(&object.data.bytes).map_err(|_| ObjectError::InvalidData)?
        } else {
            Arguments {
                argv: vec![program.id.to_string()],
                envp: vec![],
            }
        };
        linux.start(caller, environment, program.clone(), &args, input)
    }
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        self.run(activity, None)
    }
    fn execute_step(&self, activity: &Activity) -> Result<ExecutorStep, String> {
        let mut step = ExecutorStep::Committed;
        self.run(activity, Some(&mut step))?;
        Ok(step)
    }

    fn terminated(&self, activity: &Activity, _: &EndState) {
        if let Some(linux) = self.0.upgrade() {
            linux.task_ended(&activity.id);
            // Drop the address space and execution context outside the process-map lock.
            drop(linux.processes.with(|all| all.remove(&activity.id)));
        }
    }
}

pub fn install(r: &mut Registry) {
    let cpu = r.get::<fn() -> u32>().copied().unwrap_or(|| 0);
    #[cfg(not(feature = "observations"))]
    let profile = profile::Handle;
    #[cfg(feature = "observations")]
    let profile = profile::Handle(cpu);
    let volume = r
        .get::<iface_block::ToolVolume>()
        .map(|v| toolbox::volume::Volume::new(v.0.clone()));
    let toolbox = Arc::new(toolbox::Toolbox::new(
        r.get::<Arc<dyn iface_platform::BootFiles>>().cloned(),
        volume.clone(),
    ));
    let svc = Arc::new_cyclic(|service| Linux {
        carriers: r.get::<Arc<dyn iface_platform::Carriers>>().cloned(),
        images: images::Images::new(),
        domains: Arc::clone(r.require()),
        mapper: Arc::new(mapping::Mapper::new(
            Arc::clone(r.require()),
            Arc::clone(r.require()),
            Arc::clone(r.require()),
            profile.clone(),
            toolbox.clone(),
            Arc::clone(r.require()),
            Arc::clone(r.require()),
        )),
        profile,
        env: Arc::clone(r.require()),
        objects: Arc::clone(r.require()),
        store: Arc::clone(r.require()),
        programs: Arc::clone(r.require()),
        activities: Arc::clone(r.require()),
        #[cfg(feature = "observations")]
        execution_observer: r.get().copied(),
        clock: Arc::clone(r.require()),
        entropy: Arc::clone(r.require()),
        measure: Arc::clone(r.require()),
        cpu,
        online_mask: threads::online_mask(),
        next_pid: core::sync::atomic::AtomicI32::new(2),
        wall_epoch: ThreadLock::new(r.require::<Arc<dyn Environments>>().file_time_origin()),
        vdso: ThreadLock::new(None),
        utc: r.get::<Arc<dyn UtcClock>>().cloned(),
        processes: ThreadLock::new(BTreeMap::new()),
        tasks: ThreadLock::new(signals::Tasks::default()),
        futexes: threads::Futexes::new(),
        file_view: vfs::FileView::new(),
        terminals: pty::Devices::new(service.clone()),
        locks: file_locks::Locks::new(),
        local_quota: r.get::<Arc<dyn iface_platform::MemoryAccounting>>().and_then(|m| m.capacity_bytes()),
        toolbox,
    });
    let snapshots: Arc<dyn iface_environment::SharedFileSnapshots> = svc.clone();
    match svc.env.install_shared_file_snapshots(Arc::downgrade(&snapshots)) {
        Ok(()) | Err(iface_environment::EnvironmentError::TypeMismatch) => {}
        Err(error) => panic!("install Linux shared file snapshot source: {error:?}"),
    }
    if let Some(volume) = volume {
        svc.objects
            .register(Box::new(volume))
            .expect("register read-only tool volume");
    }
    svc.objects
        .register(Box::new(readonly::Provider(svc.store.clone())))
        .expect("register immutable Linux files");
    let builtins = r.require::<Arc<dyn Builtins>>();
    pty::SPEC.register(builtins.as_ref(), svc.clone()).expect("register ptmx device");
    for device in [MemDevice::Null, MemDevice::Random, MemDevice::Urandom] {
        device.spec().register(builtins.as_ref(), svc.clone()).expect("register memory character device");
    }
    for spec in [&MOUNT_TOOLS, &RUN] {
        spec.register_with_execution(builtins.as_ref(), svc.clone(), ToolExecution::Carrier)
            .expect("register Linux tools");
    }
    for spec in SPECS {
        spec.register(builtins.as_ref(), svc.clone())
            .expect("register Linux tools");
    }
    svc.activities
        .register_category(
            ExecutorClass::LINUX,
            Arc::new(LinuxEntry(Arc::downgrade(&svc))),
        )
        .expect("register Linux executor");
    r.provide::<Arc<dyn iface_harness::FileMetadata>>(svc.clone());
    r.provide::<Arc<dyn iface_harness::BoundFiles>>(svc.clone());
    r.provide::<Arc<dyn LinuxActivities>>(svc.clone());
    r.provide(svc);
    #[cfg(all(feature = "observations", target_os = "none"))]
    r.provide(gate::counts::meter());
}

#[cfg(test)]
mod lifecycle_tests;
