use super::*;
mod classes;
mod console;
mod recycle;
use syntax::{Block, E, Ex, Stmt};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum V {
    Numeric(Rc<array::Buffer>),
    Stamp(crate::data::Date),
    Delta(i64),
    Range(span::Span),
    Nil,
    B(bool),
    I(i64),
    Fraction(i64, i64),
    Decimal(decimal::Number),
    F(f64),
    S(Rc<str>),
    Path(Rc<str>),
    Bytes(Rc<[u8]>),
    Obj(usize),
    Bound(usize, usize),
    Module(String),
    Builtin(String),
    Method(Box<V>, String),
    Exc(String),
    Slice(Option<i64>, Option<i64>, i64),
}
use V::*;
impl V {
    pub fn text(x: impl AsRef<str>) -> Self {
        S(x.as_ref().into())
    }
    pub fn string(&self) -> R<&str> {
        match self {
            S(s) => Ok(s),
            _ => Err("TypeError: expected str".into()),
        }
    }
    pub fn int(&self) -> R<i64> {
        match self {
            I(n) => Ok(*n),
            B(b) => Ok(*b as i64),
            _ => Err("TypeError: expected int".into()),
        }
    }
    pub fn num(&self) -> R<f64> {
        match self {
            Fraction(n, d) => Ok(*n as f64 / *d as f64),
            Decimal(n) => n
                .decimal_string()
                .parse()
                .map_err(|_| "ValueError: decimal conversion".into()),
            F(f) => Ok(*f),
            _ => self.int().map(|n| n as f64),
        }
    }
    pub fn id(&self) -> R<usize> {
        match self {
            Obj(j) => Ok(*j),
            _ => Err("TypeError: expected object".into()),
        }
    }
}
#[derive(Clone)]
pub(crate) struct Func {
    pub decl: Rc<syntax::Declaration>,
    pub parent: usize,
    pub args: Vec<(String, Option<V>)>,
    pub body: Block,
    pub async_: bool,
}
pub(crate) enum Object {
    Vacant,
    CsvWriter(V, char),
    Until(Option<Box<(V, V)>>),
    RangeIter(span::Span, core::cell::Cell<usize>),
    Iter(Vec<V>, core::cell::Cell<usize>),
    Enumerate(Option<tasks::Values>, Option<i64>),
    Hash(Box<sha2::Sha256>),
    Pattern(Rc<fancy_regex::Regex>),
    Groups(Vec<V>),
    Database(Option<Box<database::Db>>),
    Cursor(database::Rows),
    FrameQuery(Option<Box<database::frames::Connection>>),
    Async(tasks::Awaitable),
    Grid(crate::grid::Tensor),
    Picture(crate::picture::Picture),
    Data(crate::data::Data),

    Seq(char, Vec<V>),
    Map(Vec<(V, V)>),
    Function(Func),
    Class(String, usize),
    Instance(usize, Kw),
    Graph(Box<rdf::Store>),
    TermValue(Box<rdf::Term>),
    Signature(String),
    Symbol(Box<convex::Node>),
    Generator(Option<Box<tasks::Task>>, bool),
    Deque(alloc::collections::VecDeque<V>),
    File {
        path: String,
        pos: core::cell::Cell<usize>,
        mode: String,
        closed: bool,
    },
}
use Object::*;
#[derive(Default)]
pub(crate) struct Scope {
    pub vars: BTreeMap<String, V>,
    parent: Option<usize>,
    bindings: BTreeMap<String, usize>,
    captured: bool,
    class: bool,
    frame_charge: usize,
}
pub(crate) struct Vm<'a> {
    pub fs: Fs,
    pub rng: Option<random::Generator>,
    pub timer: Option<&'a dyn Timer>,
    pub pid: Option<core::num::NonZeroU32>,
    pub tasks: tasks::Scheduler,
    pub arena: Vec<Object>,
    recycler: recycle::Recycler,
    pub scopes: Vec<Scope>,
    pub at: usize,
    pub modules: BTreeMap<String, usize>,
    pub factories: BTreeMap<usize, V>,
    pub patterns: BTreeMap<String, Rc<fancy_regex::Regex>>,
    pub argv: Vec<String>,
    script_dir: Option<String>,
    no_site: bool,
    ignore_env: bool,
    pub search: Option<usize>,
    pub exc: String,
    pub left: usize,
    pub depth: usize,
    pub budget: usize,
    pub reclaimed: Rc<core::cell::Cell<usize>>,
    pub interrupted: bool,
    console_echo: bool,
    pub cancelled: &'a dyn Fn() -> bool,
}
pub type Kw = BTreeMap<String, V>;
pub enum Flow {
    Next,
    Return(V),
    Break,
    Continue,
}
use Flow::*;

impl<'a> Vm<'a> {
    pub fn new(fs: Fs, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            fs,
            rng: None,
            cancelled,
            interrupted: false,
            console_echo: false,
            timer: None,
            pid: None,
            tasks: tasks::Scheduler::default(),
            arena: vec![],
            recycler: Default::default(),
            scopes: vec![Scope::default()],
            at: 0,
            modules: BTreeMap::new(),
            factories: BTreeMap::new(),
            patterns: BTreeMap::new(),
            search: None,
            argv: vec![],
            script_dir: None,
            no_site: false,
            ignore_env: false,
            exc: String::new(),
            left: 5_000_000,
            depth: 0,
            budget: 32 * MAX,
            reclaimed: Default::default(),
        }
    }
    pub(super) fn interrupt(&mut self) -> String {
        self.interrupted = true;
        self.left = self.left.min(65536);
        "KeyboardInterrupt".into()
    }
    pub fn tick(&mut self) -> R<()> {
        if !self.interrupted && (self.cancelled)() {
            return Err(self.interrupt());
        }
        self.left = self
            .left
            .checked_sub(1)
            .ok_or("TimeoutError: instruction limit")?;
        Ok(())
    }
    pub fn charge(&mut self, n: usize) -> R<()> {
        self.budget += self.reclaimed.replace(0);
        self.budget = self
            .budget
            .checked_sub(n)
            .ok_or("MemoryError: allocation budget")?;
        Ok(())
    }
    pub fn alloc(&mut self, o: Object) -> R<V> {
        // Arrow tables and schemas are retained by the arena. Charge the
        // owned frame and labels even when the input was compressed, or a
        // caller keeps reading the same file. Schema views share the layout.
        match &o {
            Data(data::Data::Arrow(frame, fields)) => {
                frame.check()?;
                self.charge((frame.rows.len() + 1) * (frame.cols.len() + 1) * 64)?;
                self.charge(fields.iter().map(|(name, ..)| name.len() * 2).sum())?;
            }
            Data(data::Data::Schema(fields)) => {
                self.charge(fields.iter().map(|(name, ..)| name.len() + 64).sum())?;
            }
            Data(data::Data::ParquetFile(_, layout)) => {
                self.charge(layout.fields.iter().map(|(name, ..)| name.len() + 64).sum())?;
            }
            _ => {}
        }
        let size = match &o {
            Seq(_, v) | Iter(v, _) => v.len(),
            Map(v) => v.len() * 2,
            _ => 2,
        };
        limited(size, ITEMS * 2)?;
        let charge = 128 + size * core::mem::size_of::<V>();
        self.charge(charge)?;
        if let Function(f) = &o {
            self.scopes[f.parent].captured = true;
        }
        Ok(Obj(self.recycler.insert(&mut self.arena, o, charge)))
    }
    pub fn list(&mut self, v: Vec<V>) -> R<V> {
        self.alloc(Seq('[', v))
    }
    pub fn define(&mut self, name: &str, v: V) {
        let s = self.scopes[self.at]
            .bindings
            .get(name)
            .copied()
            .unwrap_or(self.at);
        let vars = &mut self.scopes[s].vars;
        if let Some(old) = vars.get_mut(name) {
            *old = v;
        } else {
            vars.insert(name.into(), v);
        }
    }
    // A suspended coroutine, imported module or closure may keep a scope.
    // Only recycle an uncaptured synchronous frame at the top of the stack.
    pub(super) fn leave_local(&mut self, caller: usize) {
        if self.at + 1 == self.scopes.len() && !self.scopes[self.at].captured {
            // Release only the charge for the dropped bindings. The values
            // they reference may still be in the arena or held by the caller.
            let frame = self.scopes.pop().unwrap();
            self.budget += frame.frame_charge;
        }
        self.at = caller;
    }
    pub fn lookup(&self, n: &str) -> Option<V> {
        let mut s = Some(self.at);
        while let Some(i) = s {
            let sc = &self.scopes[i];
            let t = sc.bindings.get(n).copied().unwrap_or(i);
            if let Some(v) = self.scopes[t].vars.get(n) {
                return Some(v.clone());
            }
            s = sc.parent;
        }
        None
    }
    pub fn main(&mut self, argv: &[String]) -> R<i32> {
        self.tick()?;
        let cmd = argv[0].rsplit('/').next().unwrap();
        let opts = match command(argv).ok_or("expected python")? {
            Command::Pip(args) => return self.pip(args),
            Command::Python(options) => options,
        };
        let i = opts.index;
        let interactive = opts.interactive;
        let quiet = opts.quiet;
        self.no_site = opts.no_site;
        self.ignore_env = opts.ignore_env;
        if !opts.literal
            && let Some(opt) = argv.get(i)
        {
            match opt.as_str() {
                "--version" | "-V" => {
                    push(&mut self.fs.out, b"Python 3 (AgentOS native subset)\n")?;
                    return Ok(0);
                }
                "-c" | "-m" | "-" => {}
                x if x.starts_with('-') => {
                    push(
                        &mut self.fs.err,
                        format!("Unknown option: {x}\n").as_bytes(),
                    )?;
                    return Ok(2);
                }
                _ => {}
            }
        }
        if interactive && matches!(argv.get(i).map(String::as_str), None | Some("-")) {
            self.argv.extend(argv[i..].iter().cloned());
            if self.argv.is_empty() {
                self.argv.push(String::new());
            }
            self.define("__name__", V::text("__main__"));
            return self.console(!quiet);
        }
        let mut args = argv.iter().skip(i);
        let mut cache = None;
        let src = match args.next().map(String::as_str) {
            Some("-c") if !opts.literal => {
                self.argv.push("-c".into());
                args.next().ok_or("Argument expected for -c")?.clone()
            }
            Some("-m") if !opts.literal => {
                let m = args.next().ok_or("Argument expected for -m")?;
                if m == "py_compile" {
                    return self.py_compile(&argv[i + 2..]);
                }
                if let Some((base, _)) = m.rsplit_once('.') {
                    self.import(base)?;
                }
                let mut path = self.module_path(m)?;
                let package = if path.ends_with("/__init__.py") {
                    self.import(m)?;
                    path = self.module_path(&format!("{m}.__main__"))?;
                    m.as_str()
                } else {
                    m.rsplit_once('.').map_or("", |(p, _)| p)
                };
                self.define("__package__", V::text(package));
                self.argv.push(path.clone());
                self.define("__file__", V::text(&path));
                source(self.fs.read(&path)?)?
            }
            Some("-") | None => {
                self.argv.push(argv.get(i).cloned().unwrap_or_default());
                self.define("__file__", V::text("<stdin>"));
                source(&core::mem::take(&mut self.fs.input))?
            }
            Some(p) => {
                let path = self.fs.path(p)?;
                self.script_dir = Some(parent(&path).into());
                self.argv.push(p.into());
                self.define("__file__", V::text(&path));
                match self.fs.read(&path) {
                    Ok(b) if path.ends_with(".pyc") => {
                        cache = Some(bytecode::load(b)?);
                        String::new()
                    }
                    Ok(b) => source(b)?,
                    Err(e) => {
                        push(
                            &mut self.fs.err,
                            format!("{cmd}: can't open file '{path}': {e}\n").as_bytes(),
                        )?;
                        return Ok(2);
                    }
                }
            }
        };
        self.argv.extend(args.cloned());
        self.define("__name__", V::text("__main__"));
        let result = if let Some(block) = cache {
            Ok(block)
        } else if matches!(self.lookup("__file__"), Some(S(path)) if path.as_ref() != "<stdin>") {
            self.charge(src.len())?;
            syntax::parse_file(&src)
        } else {
            syntax::parse(&src)
        }
        .and_then(|block| self.run(&block));
        if interactive {
            match result {
                Ok(Next) => {}
                Ok(_) => self.console_error("SyntaxError: flow outside block".into())?,
                Err(e) => self.console_error(e)?,
            }
            return self.console(false);
        }
        match result {
            Ok(Next) => Ok(0),
            Ok(_) => Err("SyntaxError: flow outside block".into()),
            Err(e) => Err(e),
        }
    }
    pub fn import_path(&self) -> Vec<&str> {
        let mut paths = vec![self.script_dir.as_deref().unwrap_or(&self.fs.cwd)];
        if !self.ignore_env
            && let Some(path) = self.fs.env.get("PYTHONPATH")
        {
            paths.extend(path.split(':').map(|p| {
                if p.is_empty() {
                    self.fs.cwd.as_str()
                } else {
                    p
                }
            }));
        }
        if !self.no_site {
            paths.push(wheel::SITE);
        }
        paths
    }
    fn module_path(&self, m: &str) -> R<String> {
        if m.contains('/') || m.split('.').any(str::is_empty) {
            return Err("ModuleNotFoundError: invalid module name".into());
        }
        limited(m.split('.').count(), 32)?;
        let rel = m.replace('.', "/");
        let paths = if let Some(i) = self.search
            && let Seq(_, xs) = &self.arena[i]
        {
            xs.iter().filter_map(|v| v.string().ok()).collect()
        } else {
            self.import_path()
        };
        for root in paths {
            for end in ["/__init__.py", ".py"] {
                let p = self.fs.path(&format!("{root}/{rel}{end}"))?;
                if self.fs.files.contains_key(&p) {
                    return Ok(p);
                }
            }
        }
        Err(format!("ModuleNotFoundError: No module named '{m}'"))
    }
    fn absolute_module(&self, name: &str) -> R<String> {
        let suffix = name.trim_start_matches('.');
        let level = name.len() - suffix.len();
        if level == 0 {
            return Ok(name.into());
        }
        let Some(S(package)) = self.lookup("__package__") else {
            return Err("ImportError: relative import without a package".into());
        };
        let mut base = package.as_ref();
        for _ in 1..level {
            base = base
                .rsplit_once('.')
                .ok_or("ImportError: beyond top-level package")?
                .0;
        }
        if base.is_empty() {
            return Err("ImportError: relative import without a package".into());
        }
        Ok(if suffix.is_empty() {
            base.into()
        } else {
            format!("{base}.{suffix}")
        })
    }
    pub fn import(&mut self, m: &str) -> R<V> {
        if self.modules.contains_key(m) {
            return Ok(Module(m.into()));
        }
        if m == "asyncio" {
            return self.import_asyncio();
        }
        if self.native_module(m) {
            return Ok(Module(m.into()));
        }
        let path = self.module_path(m)?;
        let outer = m.rsplit_once('.');
        if let Some((base, _)) = outer {
            self.import(base)?;
            // Importing the parent can already have loaded this child.
            if self.modules.contains_key(m) {
                return Ok(Module(m.into()));
            }
        }
        let src = source(self.fs.read(&path)?)?;
        self.charge(src.len())?;
        let block = syntax::parse_file(&src)?;
        self.run_module(m, &path, outer, &block)
    }
    fn import_asyncio(&mut self) -> R<V> {
        let src = include_str!("runner.py");
        self.charge(src.len() * 8)?;
        let block = syntax::parse_file(src)?;
        self.run_module("asyncio", "<native>/asyncio.py", None, &block)
    }
    fn run_module(
        &mut self,
        m: &str,
        path: &str,
        outer: Option<(&str, &str)>,
        block: &Block,
    ) -> R<V> {
        let old = self.at;
        self.at = self.scopes.len();
        self.scopes.push(Scope::default());
        self.modules.insert(m.into(), self.at);
        if m == "asyncio" {
            for key in
                "CancelledError Event Semaphore create_task gather get_running_loop sleep _new_loop"
                    .split_whitespace()
            {
                self.define(key, Builtin(format!("asyncio.{key}")));
            }
        }
        self.define("__name__", V::text(m));
        let package = if path.ends_with("/__init__.py") {
            m
        } else {
            outer.map_or("", |(p, _)| p)
        };
        self.define("__package__", V::text(package));
        self.define("__file__", V::text(path));
        let res = self.run(block);
        self.at = old;
        if res.is_err() {
            self.modules.remove(m);
        }
        res?;
        if let Some((base, attr)) = outer
            && let Some(&id) = self.modules.get(base)
        {
            self.scopes[id].vars.insert(attr.into(), Module(m.into()));
        }
        Ok(Module(m.into()))
    }
    fn run(&mut self, body: &Block) -> R<Flow> {
        if self.depth >= 44 {
            return Err("RecursionError: maximum nesting".into());
        }
        self.depth += 1;
        let result = self.block(body);
        self.depth -= 1;
        result
    }
    pub fn block(&mut self, body: &[Stmt]) -> R<Flow> {
        use Stmt as T;
        for st in body.iter() {
            self.tick()?;
            let f = match st {
                T::Eval(e) => {
                    let value = self.eval(e)?;
                    if self.console_echo && self.at == 0 {
                        self.display_result(value)?;
                    }
                    Next
                }
                T::Set(vars, op, e) => {
                    let mut v = self.eval(e)?;
                    for a in vars {
                        if op != "=" {
                            let prev = self.eval(a)?;
                            v = self.bin(&op[..op.len() - 1], prev, v)?
                        }
                        self.assign(a, v.clone())?
                    }
                    Next
                }
                T::For(a, s, b, other) => {
                    let seq = self.eval(s)?;
                    let mut values = self.iter_values(&seq)?;
                    let mut normal = true;
                    let boundary = self.recycler.boundary();
                    while values.advance_into(self, a)? {
                        self.tick()?;
                        self.recycle(boundary)?;
                        match self.run(b)? {
                            Break => {
                                normal = false;
                                break;
                            }
                            Return(v) => return Ok(Return(v)),
                            _ => {}
                        }
                    }
                    if normal { self.run(other)? } else { Next }
                }
                T::While(c, b, other) => {
                    let boundary = self.recycler.boundary();
                    loop {
                        self.tick()?;
                        self.recycle(boundary)?;
                        let t = self.eval(c)?;
                        if !self.truth(&t) {
                            break self.run(other)?;
                        }
                        match self.run(b)? {
                            Break => break Next,
                            Return(v) => return Ok(Return(v)),
                            _ => {}
                        }
                    }
                }
                T::If(c, b, no) => {
                    let v = self.eval(c)?;
                    self.run(if self.truth(&v) { b } else { no })?
                }
                T::Yield(_) => return Err("SyntaxError: unexpected yield".into()),
                T::Return(x) => return Ok(Return(self.eval(x)?)),
                T::Break => return Ok(Break),
                T::Continue => return Ok(Continue),
                T::Class(name, body) => {
                    self.class_body(name, body)?;
                    Next
                }
                T::Fn(decl, args, b, async_) => {
                    let mut params = vec![];
                    for (k, e) in args {
                        params.push((k.clone(), e.as_ref().map(|x| self.eval(x)).transpose()?))
                    }
                    let v = self.alloc(Function(Func {
                        decl: decl.clone(),
                        args: params,
                        parent: self.lexical_parent(),
                        body: b.clone(),
                        async_: *async_,
                    }))?;
                    self.define(&decl.name, v);
                    Next
                }
                T::Import(from, m, alias) => {
                    let (name, v) = if from.is_empty() {
                        let v = self.import(m)?;
                        if alias.is_empty() {
                            let base = m.split('.').next().unwrap();
                            (base, if base == m { v } else { self.import(base)? })
                        } else {
                            (alias.as_str(), v)
                        }
                    } else {
                        let from = self.absolute_module(from)?;
                        let module = self.import(&from)?;
                        if let Some(&id) = self.modules.get(&from)
                            && !self.scopes[id].vars.contains_key(m)
                        {
                            let child = format!("{from}.{m}");
                            if self.module_path(&child).is_ok() {
                                self.import(&child)?;
                            }
                        }
                        (
                            if alias.is_empty() { m } else { alias }.as_str(),
                            self.getattr(module, m).map_err(|e| {
                                if e.starts_with("AttributeError:") {
                                    format!("ImportError: cannot import name '{m}' from '{from}'")
                                } else {
                                    e
                                }
                            })?,
                        )
                    };
                    self.define(name, v);
                    Next
                }
                T::Scope(k, n) => {
                    let mut j = self.at;
                    while let Some(outer) = self.scopes[j].parent {
                        j = outer;
                        if k == "nonlocal" && self.scopes[j].vars.contains_key(n) {
                            break;
                        }
                    }
                    self.scopes[self.at].bindings.insert(n.clone(), j);
                    Next
                }
                T::With(_, _, true) => {
                    return Err("SyntaxError: async with outside coroutine".into());
                }
                T::With(items, b, false) => {
                    let mut resources = vec![];
                    let mut res = (|| {
                        for (e, name) in items {
                            let manager = self.eval(e)?;
                            let (val, exit) = self.enter(&manager)?;
                            resources.push((manager, exit));
                            if let Some(a) = name {
                                self.assign(a, val)?;
                            }
                        }
                        self.run(b)
                    })();
                    for (manager, exit) in resources.into_iter().rev() {
                        res = self.exit_context(manager, exit, res);
                    }
                    res?
                }
                T::Assert(e, m) => {
                    let v = self.eval(e)?;
                    if !self.truth(&v) {
                        let msg = if let Some(m) = m {
                            let val = self.eval(m)?;
                            format!(": {}", self.show(&val, false)?)
                        } else {
                            String::new()
                        };
                        return Err(format!("AssertionError{msg}"));
                    }
                    Next
                }
                T::Raise(e) => {
                    return Err(if let Some(e) = e {
                        match self.eval(e)? {
                            Exc(s) | Builtin(s) => s,
                            _ => "TypeError: exceptions must derive from BaseException".into(),
                        }
                    } else if self.exc.is_empty() {
                        "RuntimeError: No active exception".into()
                    } else {
                        self.exc.clone()
                    });
                }
                T::Try(b, catches, other, fin) => {
                    let mut res = self.run(b);
                    if let Err(e) = res.as_ref() {
                        if self.left == 0 || self.budget == 0 {
                            return res;
                        }
                        if let Some((_, n, handler)) =
                            catches.iter().find(|(v, _, _)| tasks::catches(self, v, e))
                        {
                            if !n.is_empty() {
                                self.define(n, Exc(e.clone()))
                            }
                            let old = core::mem::replace(&mut self.exc, e.clone());
                            res = self.run(handler);
                            self.exc = old;
                        }
                    } else if matches!(res, Ok(Next)) {
                        res = self.run(other)
                    }
                    match self.run(fin)? {
                        Next => res?,
                        v => v,
                    }
                }
                T::Pass => Next,
            };
            if !matches!(f, Next) {
                return Ok(f);
            }
        }
        Ok(Next)
    }
    pub fn assign(&mut self, a: &Ex, val: V) -> R<()> {
        match a.as_ref() {
            E::Atom(n) => {
                self.define(n, val);
                Ok(())
            }
            E::Collect('(' | '[', v) => {
                let items = self.consume(&val)?;
                if v.len() != items.len() {
                    return Err("ValueError: unpacking length".into());
                }
                for (k, x) in v.iter().zip(items) {
                    self.assign(k, x)?
                }
                Ok(())
            }
            E::Dot(a, attr) => {
                let name = match self.eval(a)? {
                    Obj(id) => return self.assign_attr(id, attr, val),
                    Module(name) => name,
                    _ => return Err("AttributeError: object is read only".into()),
                };
                let id = *self
                    .modules
                    .get(&name)
                    .ok_or("AttributeError: read-only native module")?;
                if !self.scopes[id].vars.contains_key(attr) {
                    self.charge(128 + attr.len())?
                }
                self.scopes[id].vars.insert(attr.clone(), val);
                Ok(())
            }
            E::Index(a, b) => {
                let x = self.eval(a)?;
                let i = self.eval(b)?;
                self.put(x, i, val)
            }
            _ => Err("SyntaxError: unsupported assignment target".into()),
        }
    }
    pub fn eval(&mut self, e: &Ex) -> R<V> {
        self.tick()?;
        if self.depth >= 56 {
            return Err("RecursionError: expression depth".into());
        }
        self.depth += 1;
        let res = self.expr(e);
        self.depth -= 1;
        res
    }
    fn load_name(&self, n: &str) -> R<V> {
        self.lookup(n)
            .or_else(|| builtin(n).then(|| Builtin(n.into())))
            .ok_or_else(|| format!("NameError: name '{n}' is not defined"))
    }
    fn operand(&mut self, operand: &syntax::Operand) -> R<V> {
        use syntax::Operand::*;
        match operand {
            Name(n) => self.load_name(n),
            Integer(n) => Ok(I(*n)),
            Float(f) => Ok(F(*f)),
            Expr(e) => self.eval(e),
        }
    }
    fn expr(&mut self, e: &Ex) -> R<V> {
        match e.as_ref() {
            E::Atom(n) => match n.as_str() {
                "True" => Ok(B(true)),
                "False" => Ok(B(false)),
                "None" => Ok(Nil),
                _ if n.as_bytes()[0].is_ascii_digit() || n.starts_with('.') => {
                    let clean;
                    let s = if n.contains('_') {
                        clean = n.replace('_', "");
                        clean.as_str()
                    } else {
                        n.as_str()
                    };
                    for (p, radix) in [
                        ("0o", 8),
                        ("0O", 8),
                        ("0b", 2),
                        ("0B", 2),
                        ("0x", 16),
                        ("0X", 16),
                    ] {
                        if let Some(x) = s.strip_prefix(p) {
                            return i64::from_str_radix(x, radix)
                                .map(I)
                                .map_err(|_| "SyntaxError: bad integer literal".into());
                        }
                    }
                    if s.contains(['.', 'e', 'E']) {
                        s.parse()
                            .map(F)
                            .map_err(|_| "SyntaxError: invalid float".into())
                    } else {
                        s.parse()
                            .map(I)
                            .map_err(|_| "OverflowError: integer literal".into())
                    }
                }
                _ => self.load_name(n),
            },
            E::Text(s) => {
                self.charge(s.len())?;
                Ok(V::text(s))
            }
            E::Bytes(b) => {
                self.charge(b.len())?;
                Ok(Bytes(b.clone().into()))
            }
            E::Fmt(parts) => {
                let mut s = String::new();
                for (x, fmt) in parts {
                    let v = self.eval(x)?;
                    s += &if fmt.is_empty() || fmt == "!r" {
                        self.str_value(&v, fmt == "!r")?
                    } else {
                        self.format(&v, fmt)?
                    };
                    limited(s.len(), MAX)?
                }
                Ok(V::text(s))
            }
            E::Unary(op, e) => {
                let x = self.eval(e)?;
                match op.as_str() {
                    "not" => Ok(B(!self.truth(&x))),
                    "-" => self.bin("-", I(0), x),
                    "+" => Ok(x),
                    "~" => Ok(I(!x.int()?)),
                    _ => Err("NotImplementedError: await".into()),
                }
            }
            E::Choice(c, a, b) => {
                let v = self.eval(c)?;
                self.eval(if self.truth(&v) { a } else { b })
            }
            E::Arithmetic(op, a, b) => {
                let x = self.operand(a)?;
                let y = self.operand(b)?;
                self.bin(op, x, y)
            }
            E::Binary(op, a, b) => {
                if matches!(op.as_str(), "==" | "!=" | "<" | ">" | ">=" | "<=")
                    && let E::Binary(prev, left, middle) = a.as_ref()
                    && matches!(prev.as_str(), "==" | "!=" | "<" | ">" | ">=" | "<=")
                {
                    let l = self.eval(left)?;
                    let m = self.eval(middle)?;
                    let lower = self.bin(prev, l, m.clone())?;
                    if !self.truth(&lower) {
                        return Ok(lower);
                    }
                    let r = self.eval(b)?;
                    return self.bin(op, m, r);
                }
                let x = self.eval(a)?;
                if op == "and" || op == "or" {
                    if self.truth(&x) == (op == "or") {
                        return Ok(x);
                    }
                    return self.eval(b);
                }
                let y = self.eval(b)?;
                self.bin(op, x, y)
            }
            E::Dot(a, n) => {
                let v = self.eval(a)?;
                self.getattr(v, n)
            }
            E::Index(a, b) => {
                let v = self.eval(a)?;
                let k = self.eval(b)?;
                self.get(v, k)
            }
            E::Slice(a, b, c) => {
                let mut part = |e: &Option<Ex>| e.as_ref().map(|v| self.eval(v)?.int()).transpose();
                Ok(Slice(part(a)?, part(b)?, part(c)?.unwrap_or(1)))
            }
            E::Collect(k, items) => {
                let mut v = vec![];
                for x in items {
                    v.push(self.eval(x)?)
                }
                self.collect(*k, v)
            }
            E::Generator(body) => {
                let Stmt::For(_, first, _, _) = &body[0] else {
                    unreachable!()
                };
                let outer = self.eval(first)?;
                let iter = self.iter_values(&outer)?;
                self.charge(256)?;
                let scope = self.scopes.len();
                self.scopes.push(Scope {
                    parent: Some(self.at),
                    frame_charge: 256,
                    ..Scope::default()
                });
                self.generator(scope, body.clone(), Some(iter))
            }
            E::Comp(k, item, clauses) => {
                self.charge(256)?;
                // Evaluate the outermost iterable in the caller. All remaining
                // clauses run in one local scope with the earlier targets bound.
                let a = self.eval(&clauses[0].iterable)?;
                let it = self.iter_values(&a)?;
                let mut out = vec![];
                let old = self.at;
                self.at = self.scopes.len();
                self.scopes.push(Scope {
                    parent: Some(old),
                    ..Scope::default()
                });
                let result = (|| -> R<V> {
                    let mut stack = vec![it];
                    'advance: while let Some(i) = stack.len().checked_sub(1) {
                        let clause = &clauses[i];
                        if !stack[i].advance_into(self, &clause.target)? {
                            stack.pop();
                            continue;
                        }
                        for cond in &clause.filters {
                            let ok = self.eval(cond)?;
                            if !self.truth(&ok) {
                                continue 'advance;
                            }
                        }
                        if let Some(next) = clauses.get(i + 1) {
                            let values = self.eval(&next.iterable)?;
                            stack.push(self.iter_values(&values)?);
                            continue;
                        }
                        limited(out.len() + if *k == '{' { 2 } else { 1 }, ITEMS)?;
                        let value = self.eval(item)?;
                        if *k == '{' {
                            out.extend(self.items(&value)?)
                        } else {
                            out.push(value)
                        }
                    }
                    self.collect(*k, out)
                })();
                self.leave_local(old);
                result
            }
            E::Lambda(params, e) => {
                let mut args = vec![];
                for (k, e) in params {
                    args.push((k.clone(), e.as_ref().map(|e| self.eval(e)).transpose()?))
                }
                self.alloc(Function(Func {
                    decl: Rc::new(syntax::Declaration {
                        name: "<lambda>".into(),
                        ..Default::default()
                    }),
                    args,
                    parent: self.at,
                    body: vec![Stmt::Return(e.clone())].into(),
                    async_: false,
                }))
            }
            E::Call(func, args) => {
                let f = self.eval(func)?;
                let mut values = Vec::with_capacity(args.len());
                let mut kwargs = Kw::new();
                for (k, x) in args {
                    let v = self.eval(x)?;
                    match k.as_str() {
                        "" => values.push(v),
                        "*" => values.extend(self.consume(&v)?),
                        "**" => {
                            for (key, v) in self.pairs(&v)? {
                                kwargs.insert(key.string()?.into(), v);
                            }
                        }
                        _ => {
                            if kwargs.insert(k.clone(), v).is_some() {
                                return Err("TypeError: duplicate keyword".into());
                            }
                        }
                    }
                    limited(values.len(), ITEMS)?;
                }
                self.call(f, values, kwargs)
            }
        }
    }
    pub fn call(&mut self, f: V, args: Vec<V>, mut kw: Kw) -> R<V> {
        self.tick()?;
        match f {
            Builtin(n) => self.builtin(&n, args, kw),
            Bound(id, f) => {
                let mut args = args;
                args.insert(0, Obj(id));
                self.call(Obj(f), args, kw)
            }
            Obj(id) if matches!(self.arena[id], Class(..)) => self.instance(id, args, kw),
            Method(obj, n) => self.method(*obj, &n, args, kw),
            Obj(i) if matches!(self.arena[i], Function(_)) => {
                let Function(fun) = &self.arena[i] else {
                    unreachable!()
                };
                let fun = fun.clone();

                let mut scope = Scope {
                    parent: Some(fun.parent),
                    ..Scope::default()
                };
                let mut it = args.into_iter();
                for (k, d) in fun.args {
                    if let Some(n) = k.strip_prefix("**") {
                        let pairs = core::mem::take(&mut kw)
                            .into_iter()
                            .map(|(n, v)| (V::text(n), v))
                            .collect();
                        scope.vars.insert(n.into(), self.alloc(Map(pairs))?);
                        continue;
                    }
                    if let Some(n) = k.strip_prefix('*') {
                        scope
                            .vars
                            .insert(n.into(), self.alloc(Seq('(', it.by_ref().collect()))?);
                        continue;
                    }
                    let v = it
                        .next()
                        .or_else(|| kw.remove(&k))
                        .or(d)
                        .ok_or_else(|| format!("TypeError: missing argument {k}"))?;
                    scope.vars.insert(k, v);
                }
                if it.next().is_some() || !kw.is_empty() {
                    return Err("TypeError: unexpected argument".into());
                }
                scope.frame_charge = 128 + scope.vars.len() * 128;
                self.charge(scope.frame_charge)?;
                let old = self.at;
                self.at = self.scopes.len();
                self.scopes.push(scope);
                if fun.decl.generator {
                    let scope = self.at;
                    self.at = old;
                    return self.generator(scope, fun.body, None);
                }
                if fun.async_ {
                    let scope = self.at;
                    self.at = old;
                    return self.alloc(Async(tasks::Awaitable::Coro(Some((scope, fun.body)))));
                }
                let res = self.run(&fun.body);
                self.leave_local(old);
                match res? {
                    Next => Ok(Nil),
                    Return(v) => Ok(v),
                    _ => Err("SyntaxError: loop control".into()),
                }
            }
            _ => Err("TypeError: object is not callable".into()),
        }
    }
}
fn source(b: &[u8]) -> R<String> {
    core::str::from_utf8(b)
        .map(|s| s.trim_start_matches('\u{feff}').into())
        .map_err(|_| "SyntaxError: source encoding".into())
}
use crate::builtins::builtin;
