//! Process arguments cross a Send boundary. Only owned values, code and
//! immutable file contents cross it, never an arena handle or a parent VM.
//! Use the native instruction codec for functions, including their defaults.
//! A task's private reply carries a typed result followed by its output.
use super::*;
use crate::vm::{Object::*, V::*};
use wagent_native_protocol::{ChildError, ChildTask};

const NO_GROUP: &str = "NotImplementedError: independent child activities unavailable";
const UNSUPPORTED: &str = "TypeError: cannot transfer this value between processes";

impl Writer {
    fn blob(&mut self, b: &[u8]) -> R<()> {
        self.count(b.len())?;
        self.put(b)
    }
    fn value(&mut self, vm: &Vm<'_>, v: &V) -> R<()> {
        if self.transfer(vm, v, 0)? {
            Ok(())
        } else {
            Err(UNSUPPORTED.into())
        }
    }
    // An unrelated handle from an older executor may occur anywhere in a
    // global container. Preserve the binding, but never send the handle.
    fn transfer(&mut self, vm: &Vm<'_>, v: &V, depth: usize) -> R<bool> {
        if depth > 16 {
            return Err("RecursionError: nested process argument".into());
        }
        match v {
            Nil => self.put(&[0]),
            B(b) => {
                self.put(&[1])?;
                b.emit(self)
            }
            I(n) => {
                self.put(&[2])?;
                n.emit(self)
            }
            F(n) => {
                self.put(&[3])?;
                n.emit(self)
            }
            S(s) | Path(s) => {
                self.put(&[if matches!(v, S(_)) { 4 } else { 5 }])?;
                self.blob(s.as_bytes())
            }
            Bytes(b) => {
                self.put(&[6])?;
                self.blob(b)
            }
            Builtin(n) => {
                self.put(&[7])?;
                n.emit(self)
            }
            Module(n) if vm.native_module(n) && !vm.modules.contains_key(n) => {
                self.put(&[8])?;
                n.emit(self)
            }
            Obj(i) => match &vm.arena[*i] {
                Seq(kind @ ('(' | '['), items) => {
                    self.put(&[9])?;
                    kind.emit(self)?;
                    self.count(items.len())?;
                    for x in items {
                        if !self.transfer(vm, x, depth + 1)? {
                            return Ok(false);
                        }
                    }
                    Ok(())
                }
                Map(items) => {
                    self.put(&[10])?;
                    self.count(items.len())?;
                    for (k, x) in items {
                        if !self.transfer(vm, k, depth + 1)? {
                            return Ok(false);
                        }
                        if !self.transfer(vm, x, depth + 1)? {
                            return Ok(false);
                        }
                    }
                    Ok(())
                }
                _ => return Ok(false),
            },
            _ => return Ok(false),
        }?;
        Ok(true)
    }

    fn exception(&mut self, vm: &Vm, e: &Exception) -> R<()> {
        match e {
            Exception::Called(p, msg) => {
                self.put(&[5])?;
                i64::from(p.status).emit(self)?;
                msg.to_string().emit(self)?;
                self.value(vm, &p.args)?;
                self.value(vm, &p.stdout)?;
                self.value(vm, &p.stderr)
            }
            Exception::Error(s) => {
                self.put(&[0])?;
                s.emit(self)
            }
            Exception::SystemExit(Exit::None) => self.put(&[1]),
            Exception::SystemExit(Exit::Integer(i)) => {
                self.put(&[2])?;
                i.emit(self)
            }
            Exception::SystemExit(Exit::Boolean(b)) => {
                self.put(&[3])?;
                b.emit(self)
            }
            Exception::SystemExit(Exit::Message(s)) => {
                self.put(&[4])?;
                s.emit(self)
            }
        }
    }
}
impl<'a> Reader<'a> {
    fn packet(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            depth: 0,
            left: MAX * 2,
        }
    }
    fn exception(&mut self, vm: &mut Vm) -> R<Exception> {
        Ok(match u8::read(self)? {
            5 => {
                let status = i32::try_from(i64::read(self)?).map_err(|_| UNSUPPORTED)?;
                let msg = String::read(self)?;
                Exception::Called(
                    Rc::new(subprocess::Process {
                        status,
                        args: self.value(vm, 0)?,
                        stdout: self.value(vm, 0)?,
                        stderr: self.value(vm, 0)?,
                    }),
                    msg.into(),
                )
            }
            0 => Exception::Error(String::read(self)?),
            1 => Exception::SystemExit(Exit::None),
            2 => Exception::SystemExit(Exit::Integer(i64::read(self)?)),
            3 => Exception::SystemExit(Exit::Boolean(bool::read(self)?)),
            4 => Exception::SystemExit(Exit::Message(String::read(self)?)),
            _ => return Err(BAD.into()),
        })
    }
    fn blob(&mut self) -> R<&'a [u8]> {
        let n = self.count()?;
        self.charge(n)?;
        self.take(n)
    }
    fn value(&mut self, vm: &mut Vm<'_>, depth: usize) -> R<V> {
        if depth > 16 {
            return Err(BAD.into());
        }
        let tag = u8::read(self)?;
        Ok(match tag {
            11 => Isolated,
            0 => Nil,
            1 => B(bool::read(self)?),
            2 => I(i64::read(self)?),
            3 => F(f64::read(self)?),
            4 | 5 => {
                let s = core::str::from_utf8(self.blob()?).map_err(|_| BAD)?;
                if tag == 4 {
                    S(s.into())
                } else {
                    Path(s.into())
                }
            }
            6 => Bytes(self.blob()?.into()),
            7 => Builtin(String::read(self)?),
            8 => Module(String::read(self)?),
            9 => {
                let kind = char::read(self)?;
                let n = self.count()?;
                limited(n, ITEMS)?;
                let items = (0..n)
                    .map(|_| self.value(vm, depth + 1))
                    .collect::<R<_>>()?;
                vm.alloc(Seq(kind, items))?
            }
            10 => {
                let n = self.count()?;
                limited(n, ITEMS)?;
                let pairs = (0..n)
                    .map(|_| Ok((self.value(vm, depth + 1)?, self.value(vm, depth + 1)?)))
                    .collect::<R<_>>()?;
                vm.map(pairs)?
            }
            _ => return Err(BAD.into()),
        })
    }
}

pub(crate) struct Image {
    scope: usize,
    bindings: Vec<u8>,
}
impl Image {
    fn capture(vm: &Vm<'_>, scope: usize) -> R<Self> {
        let mut w = Writer::default();
        w.value(vm, &vm.argv)?;
        w.value(vm, &vm.search)?;
        for (name, v) in &vm.scopes[scope].vars {
            if (vm.cancelled)() {
                return Err("KeyboardInterrupt".into());
            }
            name.emit(&mut w)?;
            if let Obj(id) = v
                && let Function(f) = &vm.arena[*id]
                && f.parent == scope
            {
                true.emit(&mut w)?;
                f.decl.emit(&mut w)?;
                f.body.emit(&mut w)?;
                f.async_.emit(&mut w)?;
                w.count(f.args.len())?;
                for (k, default) in &f.args {
                    k.emit(&mut w)?;
                    default.is_some().emit(&mut w)?;
                    if let Some(x) = default {
                        w.value(vm, x)?
                    }
                }
            } else {
                false.emit(&mut w)?;
                let start = w.bytes.len();
                if !w.transfer(vm, v, 0)? {
                    w.bytes.truncate(start);
                    w.put(&[11])?;
                }
            }
        }
        Ok(Self {
            scope,
            bindings: w.bytes,
        })
    }
    fn restore(&self, vm: &mut Vm<'_>) -> R<()> {
        vm.charge(self.bindings.len())?;
        let mut r = Reader::packet(&self.bindings);
        vm.argv = r.value(vm, 0)?;
        vm.search = r.value(vm, 0)?;
        while !r.bytes.is_empty() {
            let name = String::read(&mut r)?;
            let val = if bool::read(&mut r)? {
                let decl = Code::read(&mut r)?;
                let body = Code::read(&mut r)?;
                let async_ = bool::read(&mut r)?;
                let mut args = Vec::new();
                for _ in 0..r.count()? {
                    let k = String::read(&mut r)?;
                    let default = if bool::read(&mut r)? {
                        Some(r.value(vm, 0)?)
                    } else {
                        None
                    };
                    args.push((k, default));
                }
                vm.alloc(Function(Func {
                    decl,
                    body,
                    parent: 0,
                    async_,
                    args,
                }))?
            } else {
                r.value(vm, 0)?
            };
            vm.define(&name, val);
        }
        Ok(())
    }
}

struct Work {
    image: Option<Arc<Image>>,
    function: String,
    arguments: Vec<u8>,
    cwd: String,
    env: BTreeMap<String, String>,
    files: BTreeMap<String, (u16, Arc<Vec<u8>>)>,
    dirs: BTreeMap<String, u16>,
}
impl Work {
    fn run(self, ctx: Context<'_>) -> NativeResponse {
        let fs = Fs {
            cwd: self.cwd,
            env: self.env,
            files: self.files,
            dirs: self.dirs,
            ..Default::default()
        };
        let mut vm = Vm::in_context(fs, &ctx);
        let result = (|| {
            vm.tick()?;
            let callable = if let Some(image) = self.image {
                image.restore(&mut vm)?;
                vm.lookup(&self.function).ok_or(UNSUPPORTED)?
            } else {
                Builtin(self.function)
            };
            let mut r = Reader::packet(&self.arguments);
            let mut args = Vec::new();
            for _ in 0..r.count()? {
                args.push(r.value(&mut vm, 0)?)
            }
            let mut kw = Kw::new();
            while !r.bytes.is_empty() {
                kw.insert(String::read(&mut r)?, r.value(&mut vm, 0)?);
            }
            let v = vm.call(callable, args, kw)?;
            if !vm.fs.dirty.is_empty() || !vm.fs.removed.is_empty() || !vm.fs.new_dirs.is_empty() {
                return Err("NotImplementedError: process workspace mutation".into());
            }
            let mut w = Writer::default();
            w.value(&vm, &v)?;
            Ok(w)
        })();
        let (status, mut w) = match result {
            Ok(w) => (0, w),
            Err(error) => {
                let mut packet = Writer::default();
                if packet.exception(&vm, &error).is_err() {
                    return NativeResponse {
                        v: 1,
                        status: 2,
                        ..Default::default()
                    };
                }
                (1, packet)
            }
        };
        if w.put(&vm.fs.out).is_err() {
            return NativeResponse {
                v: 1,
                status: 2,
                ..Default::default()
            };
        }
        vm.fs.out = w.bytes;
        vm.fs.finish(Ok(status), false)
    }
}

pub(crate) fn scheduling(err: ChildError) -> Exception {
    match err {
        ChildError::Cancelled => "KeyboardInterrupt",
        ChildError::Unavailable => NO_GROUP,
        ChildError::Failed => "RuntimeError: child activity failed",
        ChildError::Limit => "RuntimeError: child activity limit",
    }
    .into()
}

impl Vm<'_> {
    pub fn pool(&mut self, args: Vec<V>, mut kw: Kw) -> R<V> {
        let width = kw.remove("max_workers");
        if args.len() > 1 || !kw.is_empty() || (width.is_some() && !args.is_empty()) {
            return Err("TypeError: ProcessPoolExecutor arguments".into());
        }
        let width = match args.first().or(width.as_ref()) {
            Some(Nil) | None => 16,
            Some(x) => x.int()?,
        };
        if width < 1 {
            return Err("ValueError: max_workers must be greater than 0".into());
        }
        if self.timer.and_then(Timer::child_activities).is_none() {
            return Err(NO_GROUP.into());
        }
        self.alloc(Executor {
            limit: width as usize,
            closed: false,
            image: None,
        })
    }
    fn child_work(&mut self, pool: usize, mut a: Vec<V>, kw: Kw) -> R<ChildTask> {
        if self.fs.snapshot.is_some() || !self.fs.staged.is_empty() {
            return Err("NotImplementedError: non-transferable page source".into());
        }
        if a.is_empty() {
            return Err("TypeError: submit needs a callable".into());
        }
        let (function, image) = match a.remove(0) {
            Builtin(name) => (name, None),
            Obj(i) if let Function(f) = &self.arena[i] => {
                let scope = f.parent;
                let name = f.decl.name.clone();
                if f.async_
                    || f.decl.generator
                    || self.scopes[scope].vars.get(&name) != Some(&Obj(i))
                    || (scope != 0 && !self.modules.values().any(|&m| m == scope))
                {
                    return Err("TypeError: submit requires a module function".into());
                }
                let Executor { image, .. } = &self.arena[pool] else {
                    unreachable!()
                };
                let frozen = match image {
                    Some(image) if image.scope == scope => image.clone(),
                    Some(_) => return Err("NotImplementedError: mixed module pool".into()),
                    None => {
                        let seed = Arc::new(Image::capture(self, scope)?);
                        self.charge(seed.bindings.len())?;
                        let Executor { image, .. } = &mut self.arena[pool] else {
                            unreachable!()
                        };
                        *image = Some(seed.clone());
                        seed
                    }
                };
                (name, Some(frozen))
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        let mut w = Writer::default();
        w.count(a.len())?;
        for v in &a {
            w.value(self, v)?
        }
        for (name, v) in kw {
            name.emit(&mut w)?;
            w.value(self, &v)?
        }
        self.charge(w.bytes.len())?;
        let work = Work {
            image,
            function,
            arguments: w.bytes,
            cwd: self.fs.cwd.clone(),
            env: self.fs.env.clone(),
            dirs: self.fs.dirs.clone(),
            files: self.fs.files.clone(),
        };
        Ok(Box::new(move |ctx| work.run(ctx)))
    }
    fn receive(&mut self, r: NativeResponse) -> R<V> {
        if r.v != 1 || !r.writes.is_empty() || !r.removes.is_empty() || !r.mkdirs.is_empty() {
            return Err("NotImplementedError: child process workspace delta".into());
        }
        let mut packet = Reader::packet(&r.stdout);
        let result = match r.status {
            0 => packet.value(self, 0),
            1 => Err(packet.exception(self)?),
            2 => return Err("MemoryError: child reply limit".into()),
            _ => return Err("RuntimeError: invalid child status".into()),
        };
        self.charge(r.stdout.len() - packet.bytes.len())?;
        push(&mut self.fs.out, packet.bytes)?;
        push(&mut self.fs.err, &r.stderr)?;
        result
    }
    fn reap_future(&mut self, id: usize) {
        if let Some((_, child)) = self.workers.remove(&id) {
            let result = child
                .reap()
                .map_err(scheduling)
                .and_then(|r| self.receive(r));
            self.arena[id] = Future(Some(result));
        }
    }
    fn next_worker(&self, pool: usize) -> Option<usize> {
        self.workers
            .iter()
            .find_map(|(&id, (owner, _))| (*owner == pool).then_some(id))
    }
    pub fn shutdown_pool(&mut self, id: usize) {
        if let Executor { closed, image, .. } = &mut self.arena[id] {
            *closed = true;
            if let Some(old) = image.take() {
                self.budget += old.bindings.len()
            }
        }
        if self.interrupted || (self.cancelled)() {
            for (owner, child) in self.workers.values() {
                if *owner == id {
                    child.cancel()
                }
            }
        }
        while let Some(key) = self.next_worker(id) {
            self.reap_future(key)
        }
    }
    pub fn finish_workers(&mut self) {
        while let Some((owner, _)) = self.workers.values().next() {
            self.shutdown_pool(*owner)
        }
    }
    pub fn pool_method(&mut self, id: usize, n: &str, args: Vec<V>, kw: Kw) -> R<V> {
        match (&self.arena[id], n) {
            (Executor { .. }, "shutdown") if args.is_empty() && kw.is_empty() => {
                self.shutdown_pool(id);
                Ok(Nil)
            }
            (Executor { closed: true, .. }, "submit") => {
                Err("RuntimeError: cannot schedule after shutdown".into())
            }
            (Executor { limit, .. }, "submit") => {
                if self
                    .workers
                    .values()
                    .filter(|(owner, _)| *owner == id)
                    .count()
                    >= *limit
                {
                    self.reap_future(self.next_worker(id).unwrap());
                }
                let task = self.child_work(id, args, kw)?;
                let ctx = Context {
                    timer: self.timer,
                    cancelled: self.cancelled,
                    pid: self.pid,
                    snapshot: None,
                };
                let future = self.alloc(Future(None))?;
                let child = ctx.submit_child(task).map_err(scheduling)?;
                if Some(child.pid()) == self.pid {
                    return Err("RuntimeError: duplicate child identity".into());
                }
                self.workers.insert(future.id()?, (id, child));
                Ok(future)
            }
            (Future(_), "result") if args.is_empty() && kw.is_empty() => {
                self.reap_future(id);
                let Future(Some(result)) = &self.arena[id] else {
                    return Err("RuntimeError: missing process result".into());
                };
                result.clone()
            }
            _ => Err(format!("NotImplementedError: process method {n}").into()),
        }
    }
}
