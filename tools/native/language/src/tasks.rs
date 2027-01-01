//! Cooperative execution. Await points suspend a continuation owned by the
//! interpreter. Blocking time comes only from the embedding activity's clock.
use super::*;
use Flow::*;
use Object::Async;
use V::*;
use syntax::{Block, E, Ex, Stmt};

const NO_TIMER: &str = "NotImplementedError: monotonic timer required";
const CANCEL: &str = "CancelledError";

pub(crate) enum Awaitable {
    // An open, stopped loop owns its queued tasks. A running loop lends
    // its queue to Scheduler. Task IDs stay stable across loop switches.
    Loop(Option<alloc::collections::VecDeque<usize>>),
    Coro(Option<(usize, Block)>),
    Task(usize),
    Gather {
        ids: Vec<usize>,
        remaining: usize,
        return_exceptions: bool,
        cancel_requested: bool,
    },
    Gathered(R<V>),
    Sleep(u64),
    Event(bool, u64),
    Wait(usize),
    Semaphore(usize),
}

#[derive(Default)]
pub(crate) struct Scheduler {
    main: Option<usize>,
    loop_handle: Option<usize>,
    handler: Option<V>,
    owners: Vec<usize>,
    jobs: Vec<Option<Task>>,
    order: alloc::collections::VecDeque<usize>,
    results: Vec<Option<R<V>>>,
    gathers: Vec<Vec<usize>>,
    cancel: Vec<bool>,
}
impl Scheduler {
    fn cancel_pending(&mut self, id: usize) -> bool {
        if self.results[id].is_some() {
            return false;
        }
        self.cancel[id] = true;
        true
    }
}

pub(crate) struct Task {
    yielded: Option<V>,
    scope: usize,
    exc: Option<Exception>,
    stack: Vec<Op>,
    flow: R<Flow>,
    wait: Option<(Wait, Dest)>,
}
enum Wait {
    Yield,
    Until(u64),
    Event(usize, u64),
    Acquire(usize),
    Future(usize),
}
enum Dest {
    Ignore,
    Set(Vec<Ex>),
    Return,
}
enum Op {
    Block(Block, usize),
    Loop(Block, usize, Option<Values>),
    Restore(usize, Dest),
    Release(usize),
    Close(V, Option<V>),
    Try(Block, usize),
    RestoreExc(Option<Exception>),
    Finally(Block),
    Resume(R<Flow>),
}

pub(super) fn catches(vm: &Vm<'_>, names: &[String], error: &Exception) -> bool {
    let kind = error.kind();
    names.is_empty()
        || names.iter().any(|name| {
            // Resolve imports in the handler's lexical scope, including aliases.
            let resolved = match name.split_once('.') {
                Some((base, tail)) => match vm.lookup(base) {
                    Some(Module(m)) => Some(format!("{m}.{tail}")),
                    _ => None,
                },
                None => match vm.lookup(name) {
                    Some(Builtin(n)) => Some(n),
                    _ => None,
                },
            };
            let qualified = resolved.as_deref().unwrap_or(name);
            let x = match qualified {
                "asyncio.CancelledError" => "CancelledError",
                "numpy.linalg.LinAlgError" => "LinAlgError",
                "subprocess.CalledProcessError" => "CalledProcessError",
                "subprocess.SubprocessError" if kind == "CalledProcessError" => kind,
                "re.error" => "error",
                "jsonschema.SchemaError" => "SchemaError",
                "jsonschema.ValidationError" => "ValidationError",
                n if n.starts_with("sqlite3.") => &n["sqlite3.".len()..],
                other => other,
            };
            x == kind
                || x == "BaseException"
                || x == "Exception"
                    && !matches!(
                        kind,
                        "SystemExit" | "KeyboardInterrupt" | "CancelledError" | "GeneratorExit"
                    )
                || x == "ImportError" && kind == "ModuleNotFoundError"
                || x == "OSError"
                    && matches!(
                        kind,
                        "FileNotFoundError" | "PermissionError" | "FileExistsError"
                    )
        })
}
fn value(flow: R<Flow>) -> R<V> {
    match flow? {
        Return(v) => Ok(v),
        Next => Ok(Nil),
        _ => Err("SyntaxError: loop control outside loop".into()),
    }
}
impl Vm<'_> {
    fn coroutine(&mut self, i: usize) -> R<(usize, Block)> {
        match &mut self.arena[i] {
            Async(Awaitable::Coro(c)) => c
                .take()
                .ok_or_else(|| "RuntimeError: cannot reuse already awaited coroutine".into()),
            _ => Err("TypeError: a coroutine was expected".into()),
        }
    }
    fn spawn(&mut self, i: usize) -> R<usize> {
        self.charge(512)?;
        let id = self.tasks.jobs.len();
        limited(id + 1, 4096)?;
        let owner = self
            .tasks
            .loop_handle
            .ok_or("RuntimeError: no running event loop")?;
        let (scope, b) = self.coroutine(i)?;
        self.tasks.owners.push(owner);
        self.tasks.order.push_back(id);
        self.tasks.jobs.push(Some(Task {
            yielded: None,
            scope,
            exc: None,
            stack: vec![Op::Block(b, 0)],
            flow: Ok(Next),
            wait: None,
        }));
        self.tasks.results.push(None);
        self.tasks.gathers.push(Vec::new());
        self.tasks.cancel.push(false);
        Ok(id)
    }
    fn self_pid(&self) -> R<i64> {
        self.pid
            .map(|pid| i64::from(pid.get()))
            .ok_or_else(|| "NotImplementedError: process identity unavailable".into())
    }
    fn raise_signal(&mut self, signal: i64) -> R<V> {
        if signal != 2 {
            return Err("NotImplementedError: only SIGINT is supported".into());
        }
        // The running loop first cancels its main task, so async cleanup
        // runs before KeyboardInterrupt reaches asyncio.run's caller. This
        // catchable signal is distinct from the owner's hard cancellation.
        if let (Some(main), Some(handler)) = (self.tasks.main, self.tasks.handler.clone()) {
            let task = self.alloc(Async(Awaitable::Task(main)))?;
            self.call(handler, vec![I(signal), Nil, task], Kw::new())?;
            return Ok(Nil);
        }
        Err("KeyboardInterrupt".into())
    }
    pub fn async_call(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        use Awaitable as A;
        if !kw.is_empty() && (n != "asyncio.gather" || kw.keys().any(|k| k != "return_exceptions"))
        {
            return Err(format!("TypeError: unsupported keyword for {n}").into());
        }
        let arg = || a.first().ok_or("TypeError: missing argument");
        let future = match n {
            "os.getpid" if a.is_empty() => return Ok(I(self.self_pid()?)),
            "os.kill" if a.len() == 2 => {
                if a[0].int()? != self.self_pid()? {
                    return Err("PermissionError: cannot signal another process".into());
                }
                let signal = a[1].int()?;
                return if signal == 0 {
                    Ok(Nil)
                } else {
                    self.raise_signal(signal)
                };
            }
            "signal.raise_signal" if a.len() == 1 => return self.raise_signal(a[0].int()?),
            "asyncio.get_running_loop" if a.is_empty() => {
                return self
                    .tasks
                    .loop_handle
                    .map(Obj)
                    .ok_or_else(|| "RuntimeError: no running event loop".into());
            }
            "asyncio._new_loop" if a.is_empty() => A::Loop(Some(Default::default())),
            "asyncio.Event" if a.is_empty() => A::Event(false, 0),
            "asyncio.Semaphore" if a.len() <= 1 => A::Semaphore(
                usize::try_from(a.first().map(V::int).transpose()?.unwrap_or(1))
                    .map_err(|_| "ValueError: negative initial value")?,
            ),
            "asyncio.sleep" if a.len() == 1 => {
                let delay = arg()?.num()?;
                if !delay.is_finite() {
                    return Err("ValueError: invalid sleep duration".into());
                }
                A::Sleep(libm::ceil(delay.max(0.) * 1e9) as u64)
            }
            "asyncio.create_task" if a.len() == 1 && self.tasks.loop_handle.is_some() => {
                A::Task(self.spawn(arg()?.id()?)?)
            }
            "asyncio.gather" if self.tasks.loop_handle.is_some() => {
                let mut ids = Vec::new();
                let mut known = BTreeMap::new();
                for f in a {
                    let i = f.id()?;
                    let id = match self.arena[i] {
                        Async(A::Task(id)) => {
                            self.task_on_loop(id)?;
                            id
                        }
                        _ => {
                            if let Some(id) = known.get(&i) {
                                *id
                            } else {
                                let id = self.spawn(i)?;
                                known.insert(i, id);
                                id
                            }
                        }
                    };
                    ids.push(id)
                }
                let catch = kw.get("return_exceptions").is_some_and(|v| self.truth(v));
                return self.gather(ids, catch);
            }
            "time.time" if a.is_empty() => {
                return Ok(F(self.wall_seconds()? as f64));
            }
            "time.monotonic" if a.is_empty() => {
                return Ok(F(self.timer.ok_or(NO_TIMER)?.now_ns() as f64 / 1e9));
            }
            _ => return Err(format!("NotImplementedError: {n} or its arguments").into()),
        };
        self.alloc(Async(future))
    }
    pub fn async_method(&mut self, i: usize, n: &str, a: Vec<V>) -> R<V> {
        use Awaitable as A;
        if let Async(A::Loop(ref queue)) = self.arena[i] {
            let current = self.tasks.loop_handle == Some(i);
            let closed = !current && queue.is_none();
            return match n {
                "_run" if a.len() == 2 => self.event_loop(i, Some((a[0].id()?, a[1].clone()))),
                "close" if a.is_empty() => {
                    if closed {
                        Ok(Nil)
                    } else {
                        self.event_loop(i, None)
                    }
                }
                "is_closed" if a.is_empty() => Ok(B(closed)),
                "is_running" if a.is_empty() => Ok(B(current)),
                "time" if a.is_empty() => self.async_call("time.monotonic", a, Kw::new()),
                "create_task" if current => self.async_call("asyncio.create_task", a, Kw::new()),
                "create_task" if closed => Err("RuntimeError: event loop is closed".into()),
                "create_task" => Err("NotImplementedError: scheduling on a stopped loop".into()),
                _ => Err(format!("NotImplementedError: loop.{n} or its arguments").into()),
            };
        }
        if !a.is_empty() {
            return Err("TypeError: unexpected arguments".into());
        }
        match (&mut self.arena[i], n) {
            (Async(A::Event(x, epoch)), "set" | "clear") => {
                *x = n == "set";
                if *x {
                    *epoch += 1
                }
                Ok(Nil)
            }
            (Async(A::Event(x, _)), "is_set") => Ok(B(*x)),
            (Async(A::Event(..)), "wait") => self.alloc(Async(A::Wait(i))),
            (Async(A::Task(id)), "cancel") => Ok(B(self.tasks.cancel_pending(*id))),
            (Async(A::Task(id)), "done") => Ok(B(self.tasks.results[*id].is_some())),
            (Async(A::Task(id)), "cancelled") => Ok(B(
                matches!(&self.tasks.results[*id],Some(Err(e)) if e.kind()==CANCEL),
            )),
            (Async(A::Task(id)), "result") => self.tasks.results[*id]
                .clone()
                .ok_or("InvalidStateError: result is not set")?,
            _ => Err(format!("AttributeError: {n}").into()),
        }
    }
    fn task_on_loop(&self, id: usize) -> R<()> {
        if self.tasks.results[id].is_none() && self.tasks.loop_handle != Some(self.tasks.owners[id])
        {
            return Err("RuntimeError: pending task belongs to another loop".into());
        }
        Ok(())
    }
    fn ready(&mut self, w: &Wait) -> R<Option<V>> {
        use Awaitable as A;
        Ok(match w {
            Wait::Yield => Some(Nil),
            Wait::Until(t) => (self.timer.ok_or(NO_TIMER)?.now_ns() >= *t).then_some(Nil),
            Wait::Event(i, epoch) => {
                matches!(self.arena[*i],Async(A::Event(set,x)) if set || x!=*epoch)
                    .then_some(B(true))
            }
            Wait::Acquire(i) => {
                let Async(A::Semaphore(count)) = &mut self.arena[*i] else {
                    unreachable!()
                };
                if *count == 0 {
                    None
                } else {
                    *count -= 1;
                    Some(Nil)
                }
            }
            Wait::Future(i) => match &self.arena[*i] {
                Async(A::Task(id)) => self.tasks.results[*id].clone().transpose()?,
                Async(A::Gathered(result)) => Some(result.clone()?),
                Async(A::Gather { .. }) => None,
                _ => unreachable!(),
            },
        })
    }
    fn gather(&mut self, ids: Vec<usize>, return_exceptions: bool) -> R<V> {
        use Awaitable as A;
        let remaining = ids.len();
        if remaining == 0 {
            let empty = self.list(Vec::new())?;
            return self.alloc(Async(A::Gathered(Ok(empty))));
        }
        // Account for both the ordered results and child subscriptions.
        self.charge(remaining * 2 * core::mem::size_of::<usize>())?;
        let group = self.alloc(Async(A::Gather {
            ids,
            remaining,
            return_exceptions,
            cancel_requested: false,
        }))?;
        let i = group.id()?;
        for n in 0..remaining {
            let Async(A::Gather { ids, .. }) = &self.arena[i] else {
                break; // Already failed on a completed task.
            };
            let id = ids[n];
            if self.tasks.results[id].is_some() {
                self.gather_done(i, id);
            } else {
                self.tasks.gathers[id].push(i);
            }
        }
        Ok(group)
    }

    // A child notifies in completion order. The same task may occupy several
    // result positions. All observers see the first terminal outcome.
    fn gather_done(&mut self, group: usize, id: usize) {
        use Awaitable as A;
        let Async(A::Gather {
            ids,
            remaining,
            return_exceptions,
            cancel_requested,
        }) = &mut self.arena[group]
        else {
            return;
        };
        *remaining -= 1;
        let results = &self.tasks.results;
        let result = if !*return_exceptions && let Some(Err(error)) = &results[id] {
            // A queued child can finish while its siblings await cleanup.
            Err(error.clone())
        } else if *remaining != 0 {
            return;
        } else if *cancel_requested {
            // Even if the children suppressed cancellation, it was requested
            // on the group, so it cannot return a list of successes.
            Err(CANCEL.into())
        } else {
            let values = ids
                .iter()
                .map(|id| results[*id].clone().unwrap().unwrap_or_else(Exc))
                .collect();
            self.list(values)
        };
        self.arena[group] = Async(A::Gathered(result));
    }

    fn store_await(&mut self, d: Dest, v: V) -> R<Flow> {
        match d {
            Dest::Return => return Ok(Return(v)),
            Dest::Set(vars) => {
                for a in vars {
                    self.assign(&a, v.clone())?
                }
            }
            Dest::Ignore => {}
        }
        Ok(Next)
    }
    fn suspend(&mut self, t: &mut Task, e: &Ex, d: Dest) -> R<Flow> {
        use Awaitable as A;
        let i = self.eval(e)?.id()?;
        let w = match &self.arena[i] {
            Async(A::Coro(_)) => {
                let (scope, b) = self.coroutine(i)?;
                t.stack.push(Op::Restore(self.at, d));
                t.stack.push(Op::Block(b, 0));
                self.at = scope;
                return Ok(Next);
            }
            Async(A::Sleep(0)) => Wait::Yield,
            Async(A::Sleep(ns)) => {
                Wait::Until(self.timer.ok_or(NO_TIMER)?.now_ns().saturating_add(*ns))
            }
            Async(A::Wait(j)) => {
                let Async(A::Event(_, epoch)) = self.arena[*j] else {
                    unreachable!()
                };
                Wait::Event(*j, epoch)
            }
            Async(A::Task(id)) => {
                self.task_on_loop(*id)?;
                Wait::Future(i)
            }
            Async(A::Gathered(_)) => Wait::Future(i),
            Async(A::Gather { ids, .. }) => {
                for id in ids {
                    self.task_on_loop(*id)?;
                }
                Wait::Future(i)
            }
            _ => return Err("TypeError: object cannot be awaited".into()),
        };
        if !matches!(w, Wait::Yield)
            && let Some(v) = self.ready(&w)?
        {
            return self.store_await(d, v);
        }
        t.wait = Some((w, d));
        Ok(Next)
    }
    fn step(&mut self, t: &mut Task, op: Op) -> R<()> {
        use Stmt as S;
        match op {
            Op::Restore(scope, d) => {
                self.at = scope;
                let v = value(core::mem::replace(&mut t.flow, Ok(Next)))?;
                t.flow = self.store_await(d, v)
            }
            Op::Release(i) => {
                if let Async(Awaitable::Semaphore(n)) = &mut self.arena[i] {
                    *n += 1
                }
            }
            Op::Close(v, exit) => {
                t.flow = self.exit_context(v, exit, core::mem::replace(&mut t.flow, Ok(Next)))
            }
            Op::RestoreExc(e) => self.exc = e,
            Op::Try(b, i) => {
                let S::Try(_, handlers, other, _) = &b[i] else {
                    unreachable!()
                };
                match &t.flow {
                    Err(e) => {
                        if let Some((_, name, block)) = handlers
                            .iter()
                            .find(|(types, _, _)| catches(self, types, e))
                        {
                            if !name.is_empty() {
                                self.define(name, Exc(e.clone()))
                            }
                            t.stack.push(Op::RestoreExc(self.exc.replace(e.clone())));
                            t.stack.push(Op::Block(block.clone(), 0));
                            t.flow = Ok(Next);
                        }
                    }
                    Ok(Next) => t.stack.push(Op::Block(other.clone(), 0)),
                    _ => {}
                }
            }
            Op::Finally(block) => {
                t.stack
                    .push(Op::Resume(core::mem::replace(&mut t.flow, Ok(Next))));
                t.stack.push(Op::Block(block, 0))
            }
            Op::Resume(f) => {
                if matches!(t.flow, Ok(Next)) {
                    t.flow = f
                }
            }
            Op::Loop(b, i, mut iter) => {
                match t.flow {
                    Ok(Break) => {
                        t.flow = Ok(Next);
                        return Ok(());
                    }
                    Ok(Continue | Next) => t.flow = Ok(Next),
                    _ => return Ok(()),
                }
                self.tick()?;
                let (more, body, other) = match &b[i] {
                    S::For(target, _, block, other) => (
                        iter.as_mut().unwrap().advance_into(self, target)?,
                        block,
                        other,
                    ),
                    S::While(c, block, other) => {
                        let v = self.eval(c)?;
                        (self.truth(&v), block, other)
                    }
                    _ => unreachable!(),
                };
                if more {
                    t.stack.push(Op::Loop(b.clone(), i, iter));
                    t.stack.push(Op::Block(body.clone(), 0))
                } else {
                    t.stack.push(Op::Block(other.clone(), 0))
                }
            }
            Op::Block(b, i) => {
                if i >= b.len() || !matches!(t.flow, Ok(Next)) {
                    return Ok(());
                }
                self.tick()?;
                t.stack.push(Op::Block(b.clone(), i + 1));
                match &b[i] {
                    S::Yield(expr) => t.yielded = Some(self.eval(expr)?),
                    S::If(c, y, n) => {
                        let v = self.eval(c)?;
                        t.stack
                            .push(Op::Block(if self.truth(&v) { y } else { n }.clone(), 0))
                    }
                    S::Try(body, _, _, fin) => {
                        if !fin.is_empty() {
                            t.stack.push(Op::Finally(fin.clone()))
                        }
                        t.stack.push(Op::Try(b.clone(), i));
                        t.stack.push(Op::Block(body.clone(), 0))
                    }
                    S::With(items, body, true) => {
                        if items.len() != 1 || items[0].1.is_some() {
                            return Err("NotImplementedError: async context manager".into());
                        }
                        let id = self.eval(&items[0].0)?.id()?;
                        if !matches!(self.arena[id], Async(Awaitable::Semaphore(_))) {
                            return Err("TypeError: expected asynchronous semaphore".into());
                        }
                        let w = Wait::Acquire(id);
                        t.stack.push(Op::Block(body.clone(), 0));
                        if self.ready(&w)?.is_some() {
                            let pos = t.stack.len() - 1;
                            t.stack.insert(pos, Op::Release(id))
                        } else {
                            t.wait = Some((w, Dest::Ignore))
                        }
                    }
                    S::With(items, body, false) => {
                        for (e, name) in items {
                            let v = self.eval(e)?;
                            let (entered, exit) = self.enter(&v)?;
                            t.stack.push(Op::Close(v, exit));
                            if let Some(dst) = name {
                                self.assign(dst, entered)?
                            }
                        }
                        t.stack.push(Op::Block(body.clone(), 0))
                    }
                    S::For(_, seq, _, _) => {
                        let v = self.eval(seq)?;
                        let it = self.iter_values(&v)?;
                        t.stack.push(Op::Loop(b.clone(), i, Some(it)))
                    }
                    S::While(..) => t.stack.push(Op::Loop(b.clone(), i, None)),
                    S::Eval(e) | S::Return(e) | S::Set(_, _, e) if matches!(e.as_ref(),E::Unary(op,_) if op=="await") =>
                    {
                        let E::Unary(_, expr) = e.as_ref() else {
                            unreachable!()
                        };
                        let dst = match &b[i] {
                            S::Return(_) => Dest::Return,
                            S::Set(names, op, _) if op == "=" => Dest::Set(names.clone()),
                            S::Eval(_) => Dest::Ignore,
                            _ => {
                                return Err(
                                    "NotImplementedError: augmented await assignment".into()
                                );
                            }
                        };
                        t.flow = self.suspend(t, expr, dst)
                    }
                    _ => t.flow = self.block(&b[i..=i]),
                }
            }
        }
        Ok(())
    }
    fn poll(&mut self, t: &mut Task, cancel: bool) -> R<bool> {
        if cancel {
            if let Some((Wait::Future(i), _)) = &t.wait {
                // Keep waiting on the same future. All waiters must observe
                // the same result, including cleanup errors and suppression.
                let forwarded = match &mut self.arena[*i] {
                    Async(Awaitable::Task(id)) => self.tasks.cancel_pending(*id),
                    Async(Awaitable::Gathered(_)) => false,
                    Async(Awaitable::Gather {
                        ids,
                        cancel_requested,
                        ..
                    }) => {
                        let mut any = false;
                        for &id in ids.iter() {
                            any |= self.tasks.cancel_pending(id);
                        }
                        *cancel_requested |= any;
                        any
                    }
                    _ => unreachable!(),
                };
                if forwarded {
                    return Ok(true);
                }
            }
            t.wait = None;
            t.flow = Err(CANCEL.into());
        } else if let Some((w, d)) = t.wait.take() {
            match self.ready(&w) {
                Ok(None) => {
                    t.wait = Some((w, d));
                    return Ok(false);
                }
                Err(e) => t.flow = Err(e),
                Ok(Some(v)) => {
                    if let Wait::Acquire(id) = w {
                        let pos = t.stack.len() - 1;
                        t.stack.insert(pos, Op::Release(id))
                    }
                    t.flow = self.store_await(d, v)
                }
            }
        }
        while let Some(op) = t.stack.pop() {
            if t.stack.len() > 1024 {
                return Err("RecursionError: coroutine stack".into());
            }
            if let Err(e) = self.step(t, op) {
                t.flow = Err(e)
            }
            if t.wait.is_some() || t.yielded.is_some() {
                break;
            }
            if self.left == 0 {
                return Err("TimeoutError: instruction limit".into());
            }
        }
        Ok(true)
    }
    fn event_loop(&mut self, handle: usize, call: Option<(usize, V)>) -> R<V> {
        if self.tasks.loop_handle.is_some() {
            return Err("RuntimeError: event loop is running".into());
        }
        let Async(Awaitable::Loop(queue)) = &mut self.arena[handle] else {
            unreachable!()
        };
        self.tasks.order = queue.take().ok_or("RuntimeError: event loop is closed")?;
        self.tasks.loop_handle = Some(handle);
        let closing = call.is_none();
        let result = (|| {
            if let Some((coro, handler)) = call {
                self.tasks.main = Some(self.spawn(coro)?);
                self.tasks.handler = Some(handler);
            } else {
                // Detached children continue on a subsequent run. Only
                // close cancels and drains all remaining tasks on this loop.
                for &id in &self.tasks.order {
                    self.tasks.cancel[id] = true;
                }
            }
            self.drive(self.tasks.main)
        })();
        self.tasks.main = None;
        self.tasks.handler = None;
        self.tasks.loop_handle = None;
        if closing {
            // A scheduling error can leave unfinished continuations.
            for (id, &owner) in self.tasks.owners.iter().enumerate() {
                if owner == handle && self.tasks.results[id].is_none() {
                    self.tasks.jobs[id] = None;
                    self.tasks.results[id] = Some(Err(CANCEL.into()));
                }
            }
            self.tasks.order.clear();
        } else {
            let Async(Awaitable::Loop(queue)) = &mut self.arena[handle] else {
                unreachable!()
            };
            *queue = Some(core::mem::take(&mut self.tasks.order));
        }
        result
    }
    fn drive(&mut self, main: Option<usize>) -> R<V> {
        let mut stopping = false;
        let mut completed = alloc::collections::VecDeque::new();
        loop {
            let callbacks = completed.len();
            let mut active = false;
            let mut progress = false;
            let mut wake = None::<u64>;
            if !self.interrupted && (self.cancelled)() {
                self.interrupted = true;
                self.left = self.left.min(65536);
                if let Some(id) = main {
                    self.tasks.cancel[id] = true;
                }
            }
            // Snapshot the number of runnable tasks. Creation before a
            // sleep(0) queues the new child ahead of the yielding parent.
            for _ in 0..self.tasks.order.len() {
                let id = self.tasks.order.pop_front().unwrap();
                self.left = self
                    .left
                    .checked_sub(1)
                    .ok_or("TimeoutError: scheduling limit")?;
                let Some(mut t) = self.tasks.jobs[id].take() else {
                    continue;
                };
                core::mem::swap(&mut self.at, &mut t.scope);
                core::mem::swap(&mut self.exc, &mut t.exc);
                let cancel = core::mem::take(&mut self.tasks.cancel[id]);
                let outcome = self.poll(&mut t, cancel);
                core::mem::swap(&mut self.at, &mut t.scope);
                core::mem::swap(&mut self.exc, &mut t.exc);
                progress |= outcome?;
                if let Some((w, _)) = &t.wait {
                    if let Wait::Until(at) = w {
                        wake = Some(wake.map_or(*at, |n| n.min(*at)))
                    }
                    active = true;
                    self.tasks.order.push_back(id);
                    self.tasks.jobs[id] = Some(t)
                } else {
                    // The task may have signalled itself and then returned
                    // without hitting another await point.
                    let pending = core::mem::take(&mut self.tasks.cancel[id]);
                    let result = value(t.flow);
                    self.tasks.results[id] = Some(if pending && result.is_ok() {
                        Err(CANCEL.into())
                    } else {
                        result
                    });
                    if !self.tasks.gathers[id].is_empty() {
                        completed.push_back(id);
                    }
                }
            }
            // Child callbacks run behind work already queued (including a
            // sibling's sleep(0)). They wake waiters for the following turn.
            let exiting = stopping || (!active && self.tasks.order.is_empty());
            let count = if exiting { completed.len() } else { callbacks };
            for id in completed.drain(..count) {
                for group in core::mem::take(&mut self.tasks.gathers[id]) {
                    self.gather_done(group, id);
                }
                progress = true;
            }
            // run_until_complete schedules its stop callback after the
            // current ready batch. Let already queued work run once more.
            let done = main
                .and_then(|id| self.tasks.results[id].as_ref())
                .is_some();
            if exiting {
                let result = match main {
                    Some(id) => self.tasks.results[id]
                        .clone()
                        .ok_or("RuntimeError: lost main task")?,
                    None => Ok(Nil),
                };
                if self.interrupted {
                    // Cancellation fixes the exit status, but a failed
                    // finally clause must remain observable to its caller.
                    if let Err(e) = result
                        && !matches!(e.kind(), CANCEL | "KeyboardInterrupt")
                    {
                        let kind = e.kind();
                        let label = if kind.len() < 64
                            && kind.ends_with("Error")
                            && kind.bytes().all(|c| c.is_ascii_alphabetic())
                        {
                            kind
                        } else {
                            "exception"
                        };
                        let _ = push(
                            &mut self.fs.err,
                            format!("during cancellation: {label}\n").as_bytes(),
                        );
                    }
                    return Err("KeyboardInterrupt".into());
                }
                return result;
            }
            if done {
                stopping = true;
                continue;
            }
            if !progress {
                let deadline = wake.ok_or("RuntimeError: coroutine deadlock")?;
                let timer = self.timer.ok_or(NO_TIMER)?;
                timer.wait_until_ns(deadline.min(timer.now_ns().saturating_add(10_000_000)));
                self.left = self
                    .left
                    .checked_sub(1)
                    .ok_or("TimeoutError: instruction limit")?;
            }
        }
    }
}

// Iteration over a suspended generator must not consume past a break or a
// short-circuit. A list iterator looks up the next value by index on each
// step, even when the body has mutated the list in the meantime.
pub(super) enum Values {
    Span(span::Span, usize),
    RangeIter(usize),
    Snapshot(alloc::vec::IntoIter<V>),
    Observed(u32, Box<Values>),
    Sequence(usize, usize),
    Set(usize, usize, usize),
    Until(usize),
    Suspended(usize),
    Enumerate(usize),
    Iter(usize),
}
impl Values {
    // Direct unpacking cannot retain the pair itself. Bind the two values
    // without allocating one arena tuple for each step of the loop.
    pub(super) fn advance_into(&mut self, vm: &mut Vm<'_>, target: &Ex) -> R<bool> {
        if let Self::Enumerate(id) = self
            && let E::Collect('(' | '[', targets) = target.as_ref()
            && targets.len() == 2
        {
            let Some((n, x)) = vm.next_enumerated(*id)? else {
                return Ok(false);
            };
            vm.assign(&targets[0], I(n))?;
            vm.assign(&targets[1], x)?;
        } else {
            let Some(x) = self.advance(vm)? else {
                return Ok(false);
            };
            vm.assign(target, x)?;
        }
        Ok(true)
    }

    pub(super) fn advance(&mut self, vm: &mut Vm<'_>) -> R<Option<V>> {
        match self {
            Self::Observed(id, inner) => {
                let r = inner.advance(vm);
                vm.iter_step(*id, &r);
                r
            }
            Self::Snapshot(it) => Ok(it.next()),
            Self::Span(span, pos) => {
                let next = span.at(*pos);
                *pos += usize::from(next.is_some());
                Ok(next)
            }
            Self::RangeIter(id) => {
                let Object::RangeIter(span, pos) = &vm.arena[*id] else {
                    unreachable!()
                };
                let next = span.at(pos.get());
                pos.set(pos.get() + usize::from(next.is_some()));
                Ok(next)
            }
            Self::Set(id, len, pos) => {
                let Object::Set(s) = &vm.arena[*id] else {
                    unreachable!()
                };
                s.next(*len, pos)
            }
            Self::Sequence(id, index) => {
                let Object::Seq(_, xs) = &vm.arena[*id] else {
                    unreachable!()
                };
                let value = xs.get(*index).cloned();
                *index += usize::from(value.is_some());
                Ok(value)
            }
            Self::Iter(id) => {
                if let Object::SetIter(source, len, pos) = &vm.arena[*id] {
                    let Object::Set(s) = &vm.arena[*source] else {
                        unreachable!()
                    };
                    return s.advance(*len, pos);
                }
                let Object::Iter(xs, at) = &vm.arena[*id] else {
                    unreachable!()
                };
                let x = xs.get(at.get()).cloned();
                if x.is_some() {
                    at.set(at.get() + 1)
                }
                Ok(x)
            }
            Self::Until(id) => vm.until_next(*id),
            Self::Suspended(id) => vm.resume_generator(*id, false),
            Self::Enumerate(id) => vm
                .next_enumerated(*id)?
                .map(|(n, x)| vm.alloc(Object::Seq('(', vec![I(n), x])))
                .transpose(),
        }
    }
}
impl Vm<'_> {
    fn next_enumerated(&mut self, id: usize) -> R<Option<(i64, V)>> {
        if self.depth >= 44 {
            return Err("RecursionError: iterator nesting".into());
        }
        let Object::Enumerate(slot, _) = &mut self.arena[id] else {
            unreachable!()
        };
        let mut source = slot
            .take()
            .ok_or("ValueError: iterator already executing")?;
        self.depth += 1;
        let item = source.advance(self);
        self.depth -= 1;
        let Object::Enumerate(slot, index) = &mut self.arena[id] else {
            unreachable!()
        };
        *slot = Some(source);
        let Some(x) = item? else { return Ok(None) };
        let n = index.ok_or("OverflowError: enumerate index")?;
        *index = n.checked_add(1);
        Ok(Some((n, x)))
    }

    pub(super) fn until_next(&mut self, id: usize) -> R<Option<V>> {
        let Object::Until(Some(pair)) = &self.arena[id] else {
            return Ok(None);
        };
        let (f, sentinel) = pair.as_ref().clone();
        self.tick()?;
        match self.call(f, vec![], Kw::new()) {
            Ok(v) if !self.equal(&sentinel, &v, 0)? => return Ok(Some(v)),
            Err(e) if e.kind() != "StopIteration" => return Err(e),
            _ => {}
        }
        self.arena[id] = Object::Until(None);
        Ok(None)
    }
    pub(super) fn iter_values(&mut self, v: &V) -> R<Values> {
        let iter = self.iterator(v)?;
        if self.audit.is_some()
            && matches!(
                iter,
                Values::Snapshot(_) | Values::Set(..) | Values::Sequence(..) | Values::Iter(_)
            )
        {
            let id = self.iter_start(v);
            if id != 0 {
                return Ok(Values::Observed(id, Box::new(iter)));
            }
        }
        Ok(iter)
    }
    fn iterator(&mut self, v: &V) -> R<Values> {
        if let Range(span) = v {
            return Ok(Values::Span(*span, 0));
        }
        if let Obj(id) = v
            && matches!(self.arena[*id], Object::RangeIter(..))
        {
            return Ok(Values::RangeIter(*id));
        }
        if let Obj(id) = v
            && matches!(self.arena[*id], Object::Until(_))
        {
            return Ok(Values::Until(*id));
        }
        if let Obj(id) = v
            && matches!(self.arena[*id], Object::Enumerate(..))
        {
            return Ok(Values::Enumerate(*id));
        }
        if let Obj(id) = v
            && matches!(self.arena[*id], Object::Generator(..))
        {
            return Ok(Values::Suspended(*id));
        }
        if let Obj(id) = v
            && matches!(self.arena[*id], Object::Iter(..) | Object::SetIter(..))
        {
            return Ok(Values::Iter(*id));
        }
        if let Obj(id) = v
            && matches!(self.arena[*id], Object::Seq('[' | '(', _))
        {
            return Ok(Values::Sequence(*id, 0));
        }
        if let Obj(id) = v
            && let Object::Set(s) = &self.arena[*id]
        {
            self.unpack_set(v);
            return Ok(Values::Set(*id, s.len(), 0));
        }
        let items = self.items(v)?;
        self.charge(items.len() * core::mem::size_of::<V>())?;
        Ok(Values::Snapshot(items.into_iter()))
    }
    pub(super) fn consume(&mut self, v: &V) -> R<Vec<V>> {
        if let Obj(id) = v
            && matches!(
                self.arena[*id],
                Object::Generator(..) | Object::Until(..) | Object::Enumerate(..)
            )
        {
            let mut iter = self.iter_values(v)?;
            let mut out = vec![];
            while let Some(x) = iter.advance(self)? {
                limited(out.len() + 1, ITEMS)?;
                out.push(x);
            }
            return Ok(out);
        }
        self.items(v)
    }
    pub(super) fn generator(&mut self, scope: usize, body: Block, first: Option<Values>) -> R<V> {
        self.charge(512)?;
        let frame = Task {
            scope,
            exc: None,
            stack: vec![match first {
                Some(it) => Op::Loop(body, 0, Some(it)),
                None => Op::Block(body, 0),
            }],
            flow: Ok(Next),
            wait: None,
            yielded: None,
        };
        self.alloc(Object::Generator(Some(Box::new(frame)), false))
    }
    pub(super) fn resume_generator(&mut self, id: usize, close: bool) -> R<Option<V>> {
        let Object::Generator(slot, closed) = &mut self.arena[id] else {
            return Err("TypeError: expected generator".into());
        };
        if *closed {
            return Ok(None);
        }
        if self.depth >= 40 {
            return Err("RecursionError: generator nesting".into());
        }
        let mut task = slot
            .take()
            .ok_or("ValueError: generator already executing")?;
        let caller = core::mem::replace(&mut self.at, task.scope);
        core::mem::swap(&mut self.exc, &mut task.exc);
        if close {
            task.flow = Err("GeneratorExit".into());
        }
        self.depth += 1;
        let result = self.poll(&mut task, false);
        self.depth -= 1;
        core::mem::swap(&mut self.exc, &mut task.exc);
        if result.is_ok()
            && !close
            && let Some(val) = task.yielded.take()
        {
            self.at = caller;
            self.arena[id] = Object::Generator(Some(task), false);
            return Ok(Some(val));
        }
        self.leave_local(caller);
        self.arena[id] = Object::Generator(None, true);
        result?;
        if task.wait.is_some() {
            return Err("SyntaxError: await in generator".into());
        }
        if task.yielded.is_some() {
            return Err("RuntimeError: generator ignored GeneratorExit".into());
        }
        match task.flow {
            Err(e) if close && e.kind() == "GeneratorExit" => Ok(None),
            Err(e) if e.kind() == "StopIteration" => {
                Err("RuntimeError: generator raised StopIteration".into())
            }
            Err(e) => Err(e),
            Ok(Next | Return(_)) => Ok(None),
            _ => Err("SyntaxError: unexpected loop control".into()),
        }
    }
}
