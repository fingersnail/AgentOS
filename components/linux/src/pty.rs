//! Unix98 terminal pairs. Per-environment names live only as long as the
//! allocating master description. Forked descriptors share their endpoint.
use super::*;
use iface_environment::{Implementor, Interface};

mod discipline;
#[cfg(test)]
mod tests;
use discipline::Discipline;
pub(super) use discipline::{TERMIOS_SIZE, Termios};

pub(super) const CALL_NAME: &str = "linux.ptmx";
pub(super) fn slave_device(id: u32) -> u64 {
    (136 << 8) | u64::from(id & 255) | (u64::from(id & !255) << 12)
}
pub(super) const SPEC: CallSpec = CallSpec {
    name: CALL_NAME,
    parameters: &[],
    returns: &[ValueType::U64],
    description: "Query the Unix98 pseudo terminal master device number.",
};

pub(super) fn is_master_device(interface: &Interface) -> bool {
    matches!(&interface.implementor, Implementor::Kernel { name } if name == CALL_NAME)
}

pub(super) struct Devices {
    service: Weak<Linux>,
    environments: ServiceState<BTreeMap<ObjectId, BTreeMap<u32, Weak<Pair>>>>,
}

impl Devices {
    pub fn new(service: Weak<Linux>) -> Arc<Self> {
        Arc::new(Self {
            service,
            environments: ServiceState::new(BTreeMap::new()),
        })
    }

    pub fn allocate(self: &Arc<Self>, environment: &ObjectId, slot: Slot) -> Sys<Arc<End>> {
        self.environments.with(|all| {
            let active = all.entry(environment.clone()).or_default();
            let id = (0..1 << 20).find(|id| !active.contains_key(id)).ok_or(28)?;
            let pair = Arc::new(Pair {
                id,
                environment: environment.clone(),
                namespace: Arc::downgrade(self),
                state: ServiceState::new(State {
                    discipline: Discipline::default(),
                    size: [0; 8],
                    master_open: true,
                    locked: true,
                    slaves: 0,
                    opened_slave: false,
                    control: None,
                    watchers: Vec::new(),
                }),
            });
            active.insert(id, Arc::downgrade(&pair));
            Ok(Arc::new(End {
                pair,
                master: Some(slot),
            }))
        })
    }

    pub fn get(&self, env: &ObjectId, id: u32) -> Sys<Arc<Pair>> {
        self.environments
            .with(|all| all.get(env)?.get(&id)?.upgrade())
            .ok_or(2)
    }

    pub fn list(&self, env: &ObjectId) -> Vec<u32> {
        self.environments.with(|all| {
            all.get(env)
                .map(|active| active.keys().copied().collect())
                .unwrap_or_default()
        })
    }
}

pub(super) struct Pair {
    pub id: u32,
    environment: ObjectId,
    namespace: Weak<Devices>,
    state: ServiceState<State>,
}

struct State {
    discipline: Discipline,
    size: [u8; 8],
    master_open: bool,
    locked: bool,
    slaves: usize,
    opened_slave: bool,
    control: Option<(i32, i32)>, // session ID and foreground process group
    watchers: Vec<Weak<pipe::Wake>>,
}

#[derive(Clone)]
pub(super) struct Job {
    pub session: i32,
    pub group: i32,
    terminal: Weak<Pair>,
}

impl Job {
    pub fn new(leader: i32) -> Self {
        Self {
            session: leader,
            group: leader,
            terminal: Weak::new(),
        }
    }
}

impl State {
    fn watch(&mut self, wake: &Arc<pipe::Wake>) {
        wake.pipe_watch.store(true, Ordering::Relaxed);
        let weak = Arc::downgrade(wake);
        if !self.watchers.iter().any(|old| old.ptr_eq(&weak)) {
            self.watchers.retain(|old| old.strong_count() != 0);
            self.watchers.push(weak);
        }
    }
}

impl Pair {
    fn change<T>(&self, op: impl FnOnce(&mut State) -> T) -> T {
        let (result, waiters) = self
            .state
            .with(|s| (op(s), core::mem::take(&mut s.watchers)));
        for wait in waiters.into_iter().filter_map(|w| w.upgrade()) {
            wait.notify();
        }
        result
    }

    pub fn slave(self: &Arc<Self>) -> Sys<Arc<End>> {
        self.change(|s| {
            if !s.master_open {
                return Err(2);
            }
            if s.locked {
                return Err(5);
            }
            s.slaves += 1;
            s.opened_slave = true;
            Ok(Arc::new(End {
                pair: self.clone(),
                master: None,
            }))
        })
    }
}

pub(super) struct End {
    pub pair: Arc<Pair>,
    pub master: Option<Slot>,
}

impl End {
    pub fn termios(&self) -> Termios {
        self.pair.state.with(|s| s.discipline.termios.clone())
    }
    pub fn configure(&self, settings: Termios, flush: bool) {
        self.pair
            .change(|s| s.discipline.configure(settings, flush));
    }
    pub fn winsize(&self) -> [u8; 8] {
        self.pair.state.with(|s| s.size)
    }
    pub fn resize(&self, size: [u8; 8]) {
        self.pair.change(|s| s.size = size);
    }
    pub fn locked(&self) -> bool {
        self.pair.state.with(|s| s.locked)
    }
    pub fn set_locked(&self, locked: bool) {
        self.pair.change(|s| s.locked = locked);
    }
    pub fn available(&self) -> usize {
        self.pair.state.with(|s| {
            if self.master.is_some() {
                s.discipline.output_len()
            } else {
                s.discipline.input_len()
            }
        })
    }
    pub fn flush(&self, queue: u64) -> Sys<()> {
        if queue > 2 {
            return Err(22);
        }
        self.pair.change(|s| {
            if queue != 1 {
                s.discipline.clear_input();
            }
            if queue != 0 {
                s.discipline.clear_output();
            }
        });
        Ok(())
    }

    fn hung_up(&self, s: &State) -> bool {
        if self.master.is_some() {
            s.opened_slave && s.slaves == 0
        } else {
            !s.master_open
        }
    }

    fn transfer(
        &self,
        nonblock: bool,
        wake: &Arc<pipe::Wake>,
        op: impl FnOnce(&mut State) -> Sys<Option<usize>>,
    ) -> Sys<usize> {
        let result = self.pair.state.with(|s| match op(s)? {
            Some(n) => Ok((n, core::mem::take(&mut s.watchers))),
            None if nonblock => Err(11),
            None => {
                s.watch(wake);
                Err(pipe::BLOCKED)
            }
        });
        let (n, watchers) = result?;
        for waiter in watchers.into_iter().filter_map(|w| w.upgrade()) {
            waiter.notify();
        }
        Ok(n)
    }

    pub fn read(&self, out: &mut [u8], nonblock: bool, wake: &Arc<pipe::Wake>) -> Sys<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        self.transfer(nonblock, wake, |s| {
            if self.master.is_some() {
                if s.discipline.output_len() != 0 {
                    return Ok(Some(s.discipline.read_master(out)));
                }
                if self.hung_up(s) {
                    return Err(5);
                }
            } else {
                if self.hung_up(s) {
                    return Ok(Some(0));
                }
                if s.discipline.input_ready(out.len()) {
                    return Ok(Some(s.discipline.read_slave(out)));
                }
            }
            Ok(None)
        })
    }

    pub fn write(&self, bytes: &[u8], nonblock: bool, wake: &Arc<pipe::Wake>) -> Sys<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.transfer(nonblock, wake, |s| {
            let n = if self.master.is_some() {
                s.discipline.write_master(bytes)
            } else {
                if !s.master_open {
                    return Err(5);
                }
                s.discipline.write_slave(bytes)
            };
            Ok((n != 0).then_some(n))
        })
    }

    pub fn poll(&self, requested: i16, wake: &Arc<pipe::Wake>) -> i16 {
        self.pair.state.with(|s| {
            let (read, write) = if self.master.is_some() {
                (
                    s.discipline.output_len() > 0,
                    s.discipline.input_space() && s.discipline.output_space() >= 4,
                )
            } else {
                (
                    s.discipline.input_ready(usize::MAX),
                    s.discipline.output_space() >= 2,
                )
            };
            let mut events =
                (if read { pipe::IN } else { 0 } | if write { pipe::OUT } else { 0 }) & requested;
            if self.hung_up(s) {
                events |= pipe::HUP;
                if self.master.is_none() {
                    events |= pipe::ERR | (requested & (pipe::IN | pipe::OUT));
                }
            }
            if events == 0 {
                s.watch(wake);
            }
            events
        })
    }
}

impl Drop for End {
    fn drop(&mut self) {
        if self.master.is_some() {
            let control = self.pair.change(|s| {
                s.master_open = false;
                s.discipline.clear_input();
                s.control.take()
            });
            if let Some(namespace) = self.pair.namespace.upgrade() {
                namespace.environments.with(|all| {
                    if let Some(active) = all.get_mut(&self.pair.environment) {
                        active.remove(&self.pair.id);
                        if active.is_empty() {
                            all.remove(&self.pair.environment);
                        }
                    }
                });
                if let (Some((session, group)), Some(service)) =
                    (control, namespace.service.upgrade())
                {
                    service.terminal_signal(&self.pair.environment, session, group, 1, true);
                }
            }
        } else {
            self.pair.change(|s| s.slaves -= 1);
        }
    }
}

impl Process {
    pub(super) fn setpgid(&self, svc: &Linux, pid: i32, group: i32) -> Sys<i64> {
        if group < 0 {
            return Err(22);
        }
        let pid = if pid == 0 { self.threads.id } else { pid };
        let group = if group == 0 { pid } else { group };
        svc.tasks.with(|tasks| {
            let task = tasks
                .get(&pid)
                .filter(|t| t.environment == self.env.id && t.threads.id == pid)
                .ok_or(3)?;
            if pid != self.threads.id {
                if task.parent != self.threads.id {
                    return Err(3);
                }
                if task.threads.executed.load(Ordering::Acquire) {
                    return Err(13);
                }
            }
            let session = self.threads.job.with(|j| j.session);
            if pid == session || task.threads.job.with(|j| j.session != session) {
                return Err(1);
            }
            if group != pid
                && !tasks.values().any(|t| {
                    t.environment == self.env.id
                        && t.threads
                            .job
                            .with(|j| j.group == group && j.session == session)
                })
            {
                return Err(1);
            }
            task.threads.job.with(|j| j.group = group);
            Ok(0)
        })
    }

    pub(super) fn setsid(&self, svc: &Linux) -> Sys<i64> {
        let id = self.threads.id;
        svc.tasks.with(|tasks| {
            if tasks
                .values()
                .any(|t| t.environment == self.env.id && t.threads.job.with(|j| j.group == id))
            {
                return Err(1);
            }
            self.threads.job.with(|j| *j = Job::new(id));
            Ok(i64::from(id))
        })
    }

    fn set_controlling(&self, end: &End) -> Sys<()> {
        if end.master.is_some() {
            return Err(25);
        }
        self.threads.job.with(|job| {
            if let Some(previous) = job.terminal.upgrade()
                && !Arc::ptr_eq(&previous, &end.pair)
                && previous
                    .state
                    .with(|s| s.control.is_some_and(|c| c.0 == job.session))
            {
                return Err(1);
            }
            end.pair.state.with(|s| {
                if !s.master_open {
                    return Err(5);
                }
                if self.threads.id != job.session {
                    return Err(1);
                }
                if s.control.is_some_and(|c| c.0 != job.session) {
                    return Err(1);
                }
                s.control.get_or_insert((job.session, job.group));
                job.terminal = Arc::downgrade(&end.pair);
                Ok(())
            })
        })
    }

    fn terminal_control(&self, end: &End) -> Sys<(i32, i32)> {
        let (session, foreground) = end.pair.state.with(|s| s.control).ok_or(25)?;
        if end.master.is_none()
            && !self.threads.job.with(|job| {
                job.session == session && job.terminal.ptr_eq(&Arc::downgrade(&end.pair))
            })
        {
            return Err(25);
        }
        Ok((session, foreground))
    }

    pub(super) fn terminal_ioctl(&self, svc: &Linux, fd: i32, request: u64, arg: u64) -> Sys<i64> {
        let end = self.files.with(|fds| fds.terminal(fd))?;
        match request {
            0x5401 => self.store(arg, &end.termios().encode())?, // TCGETS
            0x5402..=0x5404 => {
                let mut data = [0; TERMIOS_SIZE];
                self.fetch(arg, &mut data)?;
                end.configure(Termios::decode(&data), request == 0x5404);
            }
            0x540b => end.flush(arg)?,
            0x540e => self.set_controlling(&end)?, // TIOCSCTTY
            0x540f => self.store(arg, &self.terminal_control(&end)?.1.to_le_bytes())?,
            0x5410 => {
                let (session, _) = self.terminal_control(&end)?;
                let mut data = [0; 4];
                self.fetch(arg, &mut data)?;
                let group = i32::from_le_bytes(data);
                if group <= 0 {
                    return Err(22);
                }
                if !svc.tasks.with(|tasks| {
                    tasks.values().any(|t| {
                        t.environment == self.env.id
                            && t.threads
                                .job
                                .with(|j| j.session == session && j.group == group)
                    })
                }) {
                    return Err(1);
                }
                end.pair.state.with(|s| -> Sys<()> {
                    let control = s.control.as_mut().filter(|c| c.0 == session).ok_or(25)?;
                    control.1 = group;
                    Ok(())
                })?;
            }
            0x5413 => self.store(arg, &end.winsize())?,
            0x5414 => {
                let mut size = [0; 8];
                self.fetch(arg, &mut size)?;
                if end.winsize() != size {
                    end.resize(size);
                    if let Ok((session, group)) = self.terminal_control(&end) {
                        svc.terminal_signal(&self.env, session, group, 28, false);
                    }
                }
            }
            // TIOCNOTTY accepts only the controlling slave descriptor.
            0x5422 if end.master.is_none() => {
                let (session, group) = self.terminal_control(&end)?;
                self.threads.job.with(|j| j.terminal = Weak::new());
                if self.threads.id == session {
                    end.pair.state.with(|s| s.control = None);
                    svc.terminal_signal(&self.env, session, group, 1, false);
                }
            }
            0x5429 => self.store(arg, &self.terminal_control(&end)?.0.to_le_bytes())?,
            0x541b => self.store(arg, &(end.available() as i32).to_le_bytes())?, // FIONREAD
            0x8004_5430 if end.master.is_some() => self.store(arg, &end.pair.id.to_le_bytes())?,
            0x4004_5431 if end.master.is_some() => {
                let mut data = [0; 4];
                self.fetch(arg, &mut data)?;
                end.set_locked(i32::from_le_bytes(data) != 0);
            }
            0x8004_5439 if end.master.is_some() => {
                self.store(arg, &i32::from(end.locked()).to_le_bytes())?
            }
            0x5441 => return self.files.with(|fds| fds.open_peer(&end, arg)),
            _ => return Err(25),
        }
        Ok(0)
    }
}
