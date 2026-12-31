use self::Op::*;
use super::*;
use Op::{Next, Return, Slice};
use Stmt as T;
use syntax::{Clause, Operand};

#[derive(Default, Clone)]
struct ScopeMap {
    scope: usize,
    vars: BTreeMap<String, Reg>,
    global: BTreeSet<String>,
    class: Option<usize>,
}
#[derive(Default)]
struct Loop {
    start: Option<u32>,
    exits: Vec<usize>,
    resumes: Vec<usize>,
}
enum YieldTo {
    Append(Reg),
    Body(ScopeMap, Ex, Block, Loop),
}

struct Compiler<'a, 'v> {
    vm: &'a Vm<'v>,
    m: &'a mut Machine,
    globals: BTreeMap<(usize, String), u16>,
    functions: Vec<(usize, Option<usize>)>,
    methods: BTreeSet<u16>,
    ids: BTreeMap<usize, u16>,
    root: BTreeMap<String, Reg>,
    scope: ScopeMap,
    code: Code,
    loops: Vec<Loop>,
    sink: Option<YieldTo>,
    in_init: bool,
    read_start: usize,
    rows: Option<(usize, Reg, u32)>,
    joins: Vec<(usize, Reg, u32)>,
    remaining: usize,
    depth: u8,
}
// A comparison-only return cannot recurse, mutate a binding or retain
// its arguments. Link those operands into the caller's register file.
fn predicate(e: &Ex) -> bool {
    match &**e {
        E::Atom(_) => true,
        E::Binary(_, a, b) => predicate(a) && predicate(b),
        _ => false,
    }
}
fn closes_normally(body: &[Stmt]) -> bool {
    body.iter().all(|s| match s {
        T::Eval(_) | T::Set(..) | T::Pass => true,
        T::For(_, _, b, alt) | T::If(_, b, alt) | T::While(_, b, alt) => {
            closes_normally(b) && closes_normally(alt)
        }
        T::With(_, b, _) => closes_normally(b),
        _ => false,
    })
}
fn math(s: &str) -> Option<Math> {
    use Math::*;
    Some(match s {
        "+" => Add,
        "-" => Sub,
        "*" => Mul,
        "//" => Floor,
        "%" => Rem,
        "==" => Eq,
        "!=" => Ne,
        "<" => Lt,
        "<=" => Le,
        ">" => Gt,
        ">=" => Ge,
        "in" => Has,
        "not in" => Missing,
        "is" => Is,
        "is not" => IsNot,
        _ => return None,
    })
}
fn kind(k: char) -> u8 {
    match k {
        '(' => TUPLE,
        's' => SET,
        '{' => MAP,
        _ => LIST,
    }
}
impl Machine {
    pub(super) fn lower(&mut self, vm: &Vm<'_>, body: &[Stmt]) -> Option<R<()>> {
        self.heap.limit = vm.budget;
        self.heap.threshold = 1024 * 1024;
        self.heap.strings.ascii().ok()?;
        let mut c = Compiler {
            vm,
            m: self,
            globals: Default::default(),
            functions: vec![],
            methods: Default::default(),
            ids: Default::default(),
            root: BTreeMap::new(),
            scope: ScopeMap {
                scope: vm.at,
                ..Default::default()
            },
            code: Code::default(),
            loops: vec![],
            sink: None,
            in_init: false,
            read_start: 0,
            rows: None,
            joins: Vec::new(),
            remaining: 16384,
            depth: 0,
        };
        c.m.program.constructor = c.symbol("__init__")?;
        c.m.program.less = c.symbol("__lt__")?;
        c.methods
            .extend([c.m.program.constructor, c.m.program.less]);
        c.suite(body)?;
        c.finish()?;
        if vm.at == 0 {
            c.root = core::mem::take(&mut c.scope.vars);
        }
        let mut i = 0;
        loop {
            // Link only methods used by this region. Other class members
            // stay with the ordinary interpreter.
            for ci in 0..c.m.program.classes.len() {
                let Class(_, sc) = vm.arena[c.m.program.classes[ci].source] else {
                    return None;
                };
                for sym in c.methods.clone() {
                    let name = &c.m.program.symbols[sym as usize];
                    if let Some(Obj(k)) = vm.scopes[sc].vars.get(name) {
                        let id = c.function(*k, Some(ci))?;
                        c.m.program.classes[ci].methods.insert(sym, id);
                    }
                }
            }
            let Some(&(f, class)) = c.functions.get(i) else {
                break;
            };
            let Function(fun) = &vm.arena[f] else {
                return None;
            };
            c.scope = ScopeMap {
                scope: fun.parent,
                class,
                ..Default::default()
            };
            for (n, v) in &fun.args {
                if n.starts_with('*') {
                    return None;
                }
                let r = c.alloc(1)?;
                c.scope.vars.insert(n.clone(), r);
                let d = match v {
                    Some(Nil) => Some(NIL),
                    Some(I(x)) => Some(W::integer(*x).ok()?),
                    Some(B(x)) => Some(W::boolean(*x)),
                    None => None,
                    _ => return None,
                };
                c.code.defaults.push(d);
            }
            c.suite(&fun.body)?;
            c.finish()?;
            i += 1;
        }
        for &sym in &c.methods {
            let name = c.m.program.symbols[sym as usize].as_str();
            if !matches!(
                name,
                "__init__"
                    | "__lt__"
                    | "append"
                    | "pop"
                    | "popleft"
                    | "reverse"
                    | "index"
                    | "add"
                    | "join"
                    | "split"
                    | "read"
                    | "write"
                    | "encode"
                    | "hexdigest"
                    | "keys"
            ) && !c
                .m
                .program
                .classes
                .iter()
                .any(|c| c.methods.contains_key(&sym))
            {
                return None;
            }
        }
        if c.m.heap.room() < c.m.heap.mem.len() {
            return Some(Err(FULL.into()));
        }
        Some(Ok(()))
    }
}
impl Compiler<'_, '_> {
    fn symbol(&mut self, s: &str) -> Option<u16> {
        let names = &mut self.m.program.symbols;
        if let Some(i) = names.iter().position(|x| x == s) {
            return Some(i as u16);
        }
        if names.len() >= 512 {
            return None;
        }
        names.push(s.into());
        Some(names.len() as u16 - 1)
    }
    fn function(&mut self, k: usize, class: Option<usize>) -> Option<u16> {
        if let Some(&id) = self.ids.get(&k) {
            return Some(id);
        }
        let Function(f) = &self.vm.arena[k] else {
            return None;
        };
        if f.decl.generator || f.async_ || self.functions.len() >= 128 {
            return None;
        }
        self.functions.push((k, class));
        let id = self.functions.len() as u16;
        self.ids.insert(k, id);
        Some(id)
    }
    fn finish(&mut self) -> Option<()> {
        self.emit(Return(u16::MAX))?;
        self.code.template.resize(self.code.size, UNSET);
        self.read_start = 0;
        self.code
            .plan_rows(&self.m.program, self.rows.take(), &self.joins);
        self.joins.clear();
        self.code.reducer = self.code.projection.is_none() && self.code.can_reduce(&self.m.program);
        self.m.program.code.push(core::mem::take(&mut self.code));
        Some(())
    }
    fn alloc(&mut self, n: usize) -> Option<Reg> {
        let r = self.code.size;
        self.code.size += n;
        (self.code.size <= 2048).then_some(r as Reg)
    }
    fn pc(&self) -> u32 {
        self.code.ops.len() as u32
    }
    fn emit(&mut self, op: Op) -> Option<usize> {
        self.remaining = self.remaining.checked_sub(1)?;
        self.code.ops.push(op);
        Some(self.code.ops.len() - 1)
    }
    fn patch(&mut self, i: usize) {
        let p = self.pc();
        self.read_start = p as usize;
        match &mut self.code.ops[i] {
            Jump(d)
            | BranchNil(_, _, d)
            | BranchHas(_, _, _, d, _)
            | Branch(_, _, d)
            | Next(_, _, _, _, _, d) => *d = p,
            _ => unreachable!(),
        }
    }
    fn find(&self, s: &str) -> Option<(usize, V)> {
        let mut ix = Some(self.scope.scope);
        while let Some(i) = ix {
            let sc = &self.vm.scopes[i];
            let k = sc.bindings.get(s).copied().unwrap_or(i);
            if let Some(v) = self.vm.scopes[k].vars.get(s) {
                return Some((k, v.clone()));
            }
            ix = sc.parent
        }
        crate::builtins::builtin(s).then(|| (0, Builtin(s.into())))
    }
    fn binding(&mut self, s: &str) -> Option<u16> {
        let (scope, v) = self.find(s)?;
        let key = (scope, s.to_string());
        if let Some(&r) = self.globals.get(&key) {
            return Some(r);
        }
        let val = self.m.import(self.vm, &v, 0)?;
        let id = u16::try_from(self.m.heap.globals.len()).ok()?;
        self.m.heap.globals.push(val);
        self.globals.insert(key, id);
        Some(id)
    }
    fn name(&mut self, s: &str) -> Option<Reg> {
        if let Some(&r) = self.scope.vars.get(s) {
            return Some(r);
        }
        // A nested call can read a binding the outer module loop just
        // changed. Read that register, not the value from link time.
        if let Some(&outer) = self.root.get(s)
            && self.find(s).is_none_or(|(scope, _)| scope == 0)
        {
            let r = self.alloc(1)?;
            self.emit(Root(r, outer))?;
            return Some(r);
        }
        let g = self.binding(s)?;
        if self.m.heap.globals[g as usize].kind() < LIST
            && !self.m.save.contains_key(&(g as usize))
            && self.scope.scope != self.vm.at
        {
            return self.literal(self.m.heap.globals[g as usize]);
        }
        let r = self.alloc(1)?;
        if self.m.program.code.is_empty() && self.scope.scope == self.vm.at {
            self.scope.vars.insert(s.into(), r);
            self.code.init.push((r, g));
        } else {
            self.emit(Global(r, g))?;
        }
        Some(r)
    }
    fn literal(&mut self, v: W) -> Option<Reg> {
        let a = self.alloc(1)?;
        self.code.template.resize(self.code.size, UNSET);
        self.code.template[a as usize] = v;
        Some(a)
    }
    fn operand(&mut self, x: &Operand) -> Option<Reg> {
        match x {
            Operand::Name(s) => self.name(s),
            Operand::Integer(n) => self.literal(W::integer(*n).ok()?),
            Operand::Expr(v) => self.expr(v),
            _ => None,
        }
    }
    fn predicate_body(&self, fun: &Func, params: &[(String, Ex)]) -> Option<Ex> {
        if let [T::Return(value)] = fun.body.as_ref()
            && !fun.async_
            && !fun.decl.generator
            && fun.args.len() == params.len()
            && params.iter().all(|(k, _)| k.is_empty())
            && self.vm.at != 0
            && predicate(value)
        {
            Some(value.clone())
        } else {
            None
        }
    }
    fn enter_predicate(&mut self, fun: &Func, params: &[(String, Ex)]) -> Option<ScopeMap> {
        let mut scope = ScopeMap {
            scope: fun.parent,
            ..Default::default()
        };
        for ((name, _), (_, arg)) in fun.args.iter().zip(params) {
            scope.vars.insert(name.clone(), self.expr(arg)?);
        }
        Some(core::mem::replace(&mut self.scope, scope))
    }
    // A straight-line initializer can bind the already evaluated argument
    // and write the fresh record in place. Do not substitute expressions,
    // reorder stores, or inline escapes of self or explicit returns.
    fn field_initializer(&self, id: usize) -> Option<Func> {
        let Class(_, s) = self.vm.arena[id] else {
            return None;
        };
        let Obj(i) = self.vm.scopes[s].vars.get("__init__")? else {
            return None;
        };
        let Function(f) = &self.vm.arena[*i] else {
            return None;
        };
        let [(this, None), (arg, None)] = f.args.as_slice() else {
            return None;
        };
        if f.async_ || f.decl.generator || self.in_init || f.body.len() > 12 {
            return None;
        }
        for st in f.body.iter() {
            let T::Set(target, op, rhs) = st else {
                return None;
            };
            let [dst] = target.as_slice() else {
                return None;
            };
            if op != "=" || !matches!(&**dst,E::Dot(x,_) if matches!(&**x,E::Atom(a) if a==this)) {
                return None;
            }
            match &**rhs {
                E::Atom(x) if x == arg => (),
                E::Call(fun, args)
                    if matches!(&**fun,E::Dot(x,n) if n!="join" && matches!(&**x,E::Atom(a) if a==arg))
                        && matches!(args.as_slice(),[(k,v)] if k.is_empty() && matches!(&**v,E::Atom(n) if n.parse::<i32>().is_ok())) =>
                {
                    ()
                }
                _ => return None,
            }
        }
        Some(f.clone())
    }
    fn inputs(&mut self, a: &[(String, Ex)]) -> Option<Reg> {
        if let [(key, arg)] = a
            && key.is_empty()
        {
            self.expr(arg)
        } else {
            self.arguments(a, 0)
        }
    }
    fn arguments(&mut self, a: &[(String, Ex)], offset: usize) -> Option<Reg> {
        let base = self.alloc(a.len() + offset)?;
        for (i, (key, arg)) in a.iter().enumerate() {
            if !key.is_empty() {
                return None;
            }
            let v = self.expr(arg)?;
            self.emit(Copy(base + (i + offset) as u16, v))?;
        }
        Some(base)
    }
    fn direct(&self, f: &Ex) -> Option<V> {
        match &**f {
            E::Atom(n) if !self.scope.vars.contains_key(n) => Some(self.find(n)?.1),
            E::Dot(m, n)
                if let E::Atom(s) = &**m
                    && !self.scope.vars.contains_key(s)
                    && let Some((_, Module(q))) = self.find(s)
                    && !self.vm.modules.contains_key(&q) =>
            {
                Some(Builtin(format!("{q}.{n}")))
            }
            _ => None,
        }
    }
    fn expr(&mut self, x: &Ex) -> Option<Reg> {
        self.depth += 1;
        if self.depth > 48 {
            return None;
        }
        let r = self.expression(x);
        self.depth -= 1;
        r
    }
    fn expression(&mut self, x: &Ex) -> Option<Reg> {
        use Native as N;
        match &**x {
            E::Atom(s) => {
                return match s.as_str() {
                    "None" => self.literal(NIL),
                    "False" => self.literal(FALSE),
                    "True" => self.literal(TRUE),
                    _ => {
                        if let Ok(n) = s.parse() {
                            self.literal(W::integer(n).ok()?)
                        } else {
                            self.name(s)
                        }
                    }
                };
            }
            E::Text(s) => {
                let v = self.m.heap.strings.intern(s).ok()?;
                return self.literal(v);
            }
            _ => {}
        }
        let d = self.alloc(1)?;
        let op = match &**x {
            E::Fmt(parts) => {
                let mut prev = None;
                for (v, fmt) in parts {
                    let a = self.expr(v)?;
                    let f = self.symbol(fmt)?;
                    let r = self.alloc(1)?;
                    self.emit(Format(r, a, f))?;
                    if let Some(b) = prev {
                        self.emit(Binary(d, Math::Add, b, r))?;
                        prev = Some(d)
                    } else {
                        prev = Some(r)
                    }
                }
                return prev;
            }
            E::Unary(op, v) => match op.as_str() {
                "not" => Not(d, self.expr(v)?),
                "-" => {
                    let src = self.expr(v)?;
                    if let Some(&w) = self.code.template.get(src as usize)
                        && w.is_int()
                        && let Ok(n) = W::integer(-i64::from(w.int().ok()?))
                    {
                        return self.literal(n);
                    }
                    Neg(d, src)
                }
                _ => return None,
            },
            E::Arithmetic(op, a, b) => Binary(d, math(op)?, self.operand(a)?, self.operand(b)?),
            E::Binary(op, a, b) if op == "and" || op == "or" => {
                let l = self.expr(a)?;
                self.emit(Copy(d, l))?;
                let k = self.emit(Branch(d, op == "or", 0))?;
                let r = self.expr(b)?;
                self.emit(Copy(d, r))?;
                self.patch(k);
                return Some(d);
            }
            E::Binary(op, a, b) => {
                let kind = math(op)?;
                if matches!(
                    kind,
                    Math::Lt | Math::Le | Math::Eq | Math::Ne | Math::Gt | Math::Ge
                ) && let E::Binary(p, l, m) = &**a
                    && matches!(p.as_str(), "<" | "<=" | "==" | "!=" | ">" | ">=")
                {
                    let i = self.expr(l)?;
                    let j = self.expr(m)?;
                    if p == "<="
                        && op == "<"
                        && matches!(&**b,E::Atom(s) if s.parse::<i32>().is_ok()||matches!(self.find(s),Some((_,I(_)))))
                    {
                        let end = self.expr(b)?;
                        self.emit(Inside(d, i, j, end))?;
                        return Some(d);
                    }
                    self.emit(Binary(d, math(p)?, i, j))?;
                    let k = self.emit(Branch(d, false, 0))?;
                    let z = self.expr(b)?;
                    self.emit(Binary(d, kind, j, z))?;
                    self.patch(k);
                    return Some(d);
                }
                Binary(d, kind, self.expr(a)?, self.expr(b)?)
            }
            E::Choice(c, t, f) => {
                let r = self.expr(c)?;
                let k = self.emit(Branch(r, false, 0))?;
                let a = self.expr(t)?;
                self.emit(Copy(d, a))?;
                let j = self.emit(Jump(0))?;
                self.patch(k);
                let b = self.expr(f)?;
                self.emit(Copy(d, b))?;
                self.patch(j);
                return Some(d);
            }
            E::Index(obj, k) if matches!(&**k, E::Slice(None, None, None)) => {
                Slice(d, self.expr(obj)?)
            }
            E::Index(obj, k) => Get(d, self.expr(obj)?, self.expr(k)?),
            E::Dot(obj, n) => Field(d, self.expr(obj)?, self.symbol(n)?),
            E::Collect('(', items) if items.len() == 2 => {
                Pair(d, self.expr(&items[0])?, self.expr(&items[1])?)
            }
            E::Collect(k, items) => {
                let base = self.alloc(items.len())?;
                for (i, x) in items.iter().enumerate() {
                    let dst = base + i as Reg;
                    let first = self.code.size;
                    let r = self.expr(x)?;
                    // Initializers own these consecutive slots. Preload only
                    // immutable constants. A nested display still allocates a
                    // fresh object on every execution, directly into its slot.
                    if (r as usize) >= first
                        && let Some(&v) = self.code.template.get(r as usize)
                        && v != UNSET
                    {
                        self.code.template[dst as usize] = v;
                    } else if matches!(&**x, E::Collect(..))
                        && let Some(Build(out, ..) | Pair(out, ..)) = self.code.ops.last_mut()
                        && *out == r
                        && (r as usize) >= first
                    {
                        *out = dst;
                    } else {
                        self.emit(Copy(dst, r))?;
                    }
                }
                Build(
                    d,
                    if *k == 's' && sets::folded(items) {
                        FOLDED
                    } else {
                        kind(*k)
                    },
                    base,
                    items.len() as u16,
                )
            }
            E::Comp(k, item, clauses) if *k != '{' => {
                let start = self.emit(Build(d, kind(*k), 0, 0))?;
                let saved = self.scope.clone();
                self.comp(d, item, clauses)?;
                // Record only an unfiltered copy of each element via the
                // actual list builtin. Escape analysis runs after lowering.
                if kind(*k) == LIST
                    && let [clause] = clauses.as_slice()
                    && clause.filters.is_empty()
                    && let (E::Atom(name), E::Atom(input)) = (&*clause.target, &*clause.iterable)
                    && let E::Call(f, args) = &**item
                    && let [(key, x)] = args.as_slice()
                    && key.is_empty()
                    && matches!(&**x,E::Atom(id) if id==name)
                    && let Some(&r) = saved.vars.get(input)
                {
                    if (r as usize) < self.code.defaults.len()
                        && matches!(self.direct(f),Some(Builtin(ref s)) if s=="list")
                    {
                        self.rows = Some((start, r, self.pc()));
                    } else if matches!(&**f,E::Dot(sep,n) if n=="join" && matches!(&**sep,E::Text(t) if t.is_empty()))
                    {
                        // The use graph must still establish a private copy
                        // and a direct return before replay is possible.
                        self.joins.push((start, r, self.pc()));
                    }
                }
                self.scope = saved;
                return Some(d);
            }
            E::Call(f, params) => {
                let (call, r, n) = match self.direct(f) {
                    Some(Obj(i)) if matches!(self.vm.arena[i], Class(..)) => {
                        let class = self.m.class(i)?;
                        if let [(k, arg)] = params.as_slice()
                            && k.is_empty()
                            && let Some(init) = self.field_initializer(i)
                        {
                            let src = self.expr(arg)?;
                            self.emit(New(d, class, src))?;
                            let mut scope = ScopeMap {
                                scope: init.parent,
                                class: Some(class as usize),
                                ..Default::default()
                            };
                            scope.vars.insert(init.args[0].0.clone(), d);
                            scope.vars.insert(init.args[1].0.clone(), src);
                            let caller = core::mem::replace(&mut self.scope, scope);
                            self.in_init = true;
                            self.suite(&init.body)?;
                            self.in_init = false;
                            self.scope = caller;
                            return Some(d);
                        }
                        (
                            Call::Construct(class),
                            self.arguments(params, 1)?,
                            params.len() + 1,
                        )
                    }
                    Some(Obj(i)) => {
                        let Function(fun) = &self.vm.arena[i] else {
                            return None;
                        };
                        if let Some(value) = self.predicate_body(fun, params) {
                            let caller = self.enter_predicate(fun, params)?;
                            let r = self.expr(&value)?;
                            self.scope = caller;
                            return Some(r);
                        }
                        let id = self.function(i, None)?;
                        // All operands are already bound to registers. No
                        // intervening expression could change an earlier value.
                        if (2..=4).contains(&params.len()) && params.len()==fun.args.len()
                        && params.iter().all(|(k,x)| k.is_empty() && (matches!(&**x,E::Atom(name) if self.scope.vars.contains_key(name)) || matches!(&**x,E::Text(_)))) {
                            let mut regs=[0;4];
                            for (slot,(_,x)) in regs.iter_mut().zip(params) {
                               *slot=self.expr(x)?;
                            }
                            self.emit(Direct(d,id,regs,params.len() as u8,false))?;
                            return Some(d);
                        }
                        (Call::Function(id), self.inputs(params)?, params.len())
                    }
                    Some(Builtin(n)) => {
                        let lib = match n.as_str() {
                            "len" => N::Len,
                            "list" => N::List,
                            "tuple" => N::Tuple,
                            "set" => N::Set,
                            "collections.deque" => N::Queue,
                            "range" if params.len() == 1 => N::Range,
                            "abs" => N::Abs,
                            "sorted" => N::Sorted,
                            "heapq.heappop" => N::PopHeap,
                            "heapq.heappush" => N::PushHeap,
                            "print" => N::Print,
                            "open" => N::Open,
                            "sys.exit" => N::Exit,
                            "hashlib.sha256" => N::Sha256,
                            _ => return None,
                        };
                        let src = self.inputs(params)?;
                        // Immutable ranges have no allocation or mutable cursor.
                        // Fold only statically valid bounds. Invalid bounds must
                        // still raise at the actual call and in source order.
                        if matches!(lib, N::Range)
                            && params.len() == 1
                            && let Some(v) = self.code.template.get(src as usize)
                            && v.is_int()
                            && let Ok(bound) = v.int()
                            && bound <= 0xffffff
                        {
                            return self.literal(W::tagged(RANGE, bound.max(0) as usize));
                        }
                        (Call::Library(lib), src, params.len())
                    }
                    None if let E::Dot(obj, n) = &**f => {
                        let recv = self.expr(obj)?;
                        let sym = self.symbol(n)?;
                        self.methods.insert(sym);
                        if let [(key, arg)] = params.as_slice()
                            && key.is_empty()
                            && n != "join"
                        {
                            let a = self.expr(arg)?;
                            self.emit(Method1(d, sym, recv, a, self.in_init))?;
                            return Some(d);
                        }
                        if params.is_empty() {
                            self.emit(Invoke(d, Call::Method(sym), recv, 1))?;
                            return Some(d);
                        }
                        let base = if n == "join"
                            && let [(k, gen_expr)] = params.as_slice()
                            && k.is_empty()
                            && let E::Generator(body) = &**gen_expr
                            && self.sink.is_none()
                        {
                            // join consumes its entire argument immediately.
                            let base = self.alloc(2)?;
                            self.emit(Build(base + 1, LIST, 0, 0))?;
                            let saved = self.scope.clone();
                            self.sink = Some(YieldTo::Append(base + 1));
                            self.suite(body)?;
                            self.sink = None;
                            self.scope = saved;
                            base
                        } else {
                            self.arguments(params, 1)?
                        };
                        self.emit(Copy(base, recv))?;
                        (Call::Method(sym), base, params.len() + 1)
                    }
                    _ => return None,
                };
                Invoke(d, call, r, n as u16)
            }
            _ => return None,
        };
        // Only reuse an already successful read in the same straight-line
        // run. Compact reads have no user hooks. Any call, store, register
        // assignment, branch or join ends the proof, even through an alias.
        if matches!(op, Get(..) | Field(..)) {
            let constant = |i: Reg| {
                self.code
                    .template
                    .get(i as usize)
                    .copied()
                    .filter(|v| *v != UNSET)
            };
            for prev in self.code.ops[self.read_start..].iter().rev().take(12) {
                match (op, *prev) {
                    (Field(_, a, s), Field(r, b, t)) if a == b && s == t => return Some(r),
                    (Get(_, a, i), Get(r, b, j))
                        if a == b
                            && (i == j || constant(i).is_some_and(|x| Some(x) == constant(j))) =>
                    {
                        return Some(r);
                    }
                    (_, Get(..) | Field(..)) => {}
                    _ => break,
                }
            }
        }
        self.emit(op)?;
        Some(d)
    }
    fn bind(&mut self, target: &Ex, value: Reg, shadow: bool) -> Option<()> {
        let op = match &**target {
            E::Atom(n) if self.scope.global.contains(n) => {
                let g = self.binding(n)?;
                self.m.save.insert(g as usize, (self.find(n)?.0, n.clone()));
                Save(g, value)
            }
            E::Atom(n) => {
                let dst = self.local(n, shadow)?;
                Copy(dst, value)
            }
            E::Collect('(' | '[', fields) => {
                if !fields.is_empty()
                    && fields
                        .iter()
                        .all(|t| matches!(&**t,E::Atom(n) if !self.scope.global.contains(n)))
                {
                    let mut locals = Vec::new();
                    for t in fields {
                        let E::Atom(n) = &**t else { return None };
                        locals.push(self.local(n, shadow)?);
                    }
                    if locals.windows(2).all(|w| w[1] == w[0] + 1) {
                        self.emit(Unpack(locals[0], value, locals.len() as u16))?;
                    } else {
                        let base = self.alloc(locals.len())?;
                        self.emit(Unpack(base, value, locals.len() as u16))?;
                        for (i, r) in locals.into_iter().enumerate() {
                            self.emit(Copy(r, base + i as u16))?;
                        }
                    }
                    return Some(());
                }
                let base = self.alloc(fields.len())?;
                self.emit(Unpack(base, value, fields.len() as u16))?;
                for (i, t) in fields.iter().enumerate() {
                    self.bind(t, base + i as u16, shadow)?
                }
                return Some(());
            }
            E::Dot(v, n) => {
                let sym = self.symbol(n)?;
                let fields = &mut self.m.program.classes[self.scope.class?].fields;
                if !fields.contains(&sym) {
                    fields.push(sym)
                }
                PutField(self.expr(v)?, sym, value)
            }
            E::Index(obj, k) => Put(self.expr(obj)?, self.expr(k)?, value),
            _ => return None,
        };
        self.emit(op)?;
        Some(())
    }
    fn local(&mut self, n: &str, shadow: bool) -> Option<Reg> {
        if !shadow && let Some(&r) = self.scope.vars.get(n) {
            return Some(r);
        }
        if !shadow
            && self.m.program.code.is_empty()
            && self.scope.scope == self.vm.at
            && self.vm.scopes[self.vm.at].vars.contains_key(n)
        {
            return self.name(n);
        }
        let r = self.alloc(1)?;
        self.scope.vars.insert(n.into(), r);
        Some(r)
    }
    fn begin(&mut self, target: &Ex, seq: &Ex, shadow: bool) -> Option<usize> {
        let enumerated = matches!(&**seq,E::Call(f,a) if a.len()==1 && a[0].0.is_empty() && matches!(self.direct(f),Some(Builtin(ref s)) if s=="enumerate"));
        let s = if enumerated && let E::Call(_, a) = &**seq {
            self.expr(&a[0].1)?
        } else {
            self.expr(seq)?
        };
        // The source expression is evaluated once. Binding the loop
        // variable or rebinding the source cannot replace this iterator.
        let iter = self.alloc(1)?;
        self.emit(Iterate(iter, s))?;
        let ix = self.alloc(1)?;
        self.emit(Literal(ix, W::integer(0).ok()?))?;
        self.loops.push(Loop {
            start: Some(self.pc()),
            ..Default::default()
        });
        // Write a simple induction variable directly, keeping the cursor
        // private even when Python reassigns the loop variable.
        let (index, target) = if enumerated {
            let E::Collect('(', fields) = &**target else {
                return None;
            };
            let [index, value] = fields.as_slice() else {
                return None;
            };
            let E::Atom(n) = &**index else { return None };
            if self.scope.global.contains(n) {
                return None;
            }
            (self.local(n, shadow)?, value)
        } else {
            (u16::MAX, target)
        };
        if let E::Atom(n) = &**target
            && !self.scope.global.contains(n)
        {
            let item = self.local(n, shadow)?;
            return self.emit(Next(iter, ix, index, item, false, 0));
        }
        let item = self.alloc(1)?;
        let jump = self.emit(Next(iter, ix, index, item, false, 0))?;
        self.bind(target, item, shadow)?;
        Some(jump)
    }
    fn end(&mut self, exits: &[usize], other: &[Stmt]) -> Option<()> {
        let l = self.loops.pop()?;
        // Rotation removes the unconditional back jump. Both entry and latch
        // execute the same charged iteration step and observe the live source.
        let start = l.start?;
        if exits == [start as usize]
            && let Some(&Next(a, i, index, d, false, _)) = self.code.ops.get(start as usize)
        {
            self.emit(Next(a, i, index, d, true, start + 1))?;
        } else {
            self.emit(Jump(start))?;
        }
        for &exit in exits {
            self.patch(exit);
        }
        self.suite(other)?;
        for k in l.exits {
            self.patch(k)
        }
        Some(())
    }
    fn comp(&mut self, d: Reg, item: &Ex, clauses: &[Clause]) -> Option<()> {
        if let Some((c, rest)) = clauses.split_first() {
            let j = self.begin(&c.target, &c.iterable, true)?;
            for f in &c.filters {
                let r = self.expr(f)?;
                self.emit(Branch(r, false, self.loops.last()?.start?))?;
            }
            self.comp(d, item, rest)?;
            self.end(&[j], &[])
        } else {
            let r = self.expr(item)?;
            self.emit(Append(d, r))?;
            Some(())
        }
    }
    // A freshly computed single-use register can be produced directly
    // in its target. Never redirect a literal, a local, or a branch join.
    fn assign_local(&mut self, name: &str, expr: &Ex) -> Option<()> {
        let first = self.code.size;
        let value = self.expr(expr)?;
        let dst = self.local(name, false)?;
        if value as usize >= first
            && let Some(op) = self.code.ops.last_mut()
        {
            let call_result = matches!(op, Invoke(..) | Method1(..) | Direct(..));
            let result = match op {
                Binary(r, ..)
                | Get(r, ..)
                | Field(r, ..)
                | Direct(r, ..)
                | Invoke(r, ..)
                | Method1(r, ..)
                | Neg(r, ..)
                | Not(r, ..)
                | Pair(r, ..)
                | Inside(r, ..)
                | Slice(r, ..) => Some(r),
                _ => None,
            };
            if let Some(r) = result
                && *r == value
                && ((call_result && matches!(&**expr, E::Call(..)))
                    || !matches!(
                        &**expr,
                        E::Binary(..) | E::Choice(..) | E::Fmt(..) | E::Call(..)
                    ))
            {
                *r = dst;
                return Some(());
            }
        }
        self.emit(Copy(dst, value))?;
        Some(())
    }
    // In a truth-only context there is no Python operand to materialize.
    // Route short circuits to the final target or directly past the RHS.
    fn condition(&mut self, e: &Ex, when: bool, edges: &mut Vec<usize>) -> Option<()> {
        self.depth += 1;
        if self.depth > 48 {
            return None;
        }
        if let E::Call(f, params) = &**e
            && let Some(Obj(i)) = self.direct(f)
            && let Function(fun) = &self.vm.arena[i]
            && let Some(value) = self.predicate_body(fun, params)
        {
            let caller = self.enter_predicate(fun, params)?;
            self.condition(&value, when, edges)?;
            self.scope = caller;
            self.depth -= 1;
            return Some(());
        }
        match &**e {
            E::Binary(op, x, y) if matches!(op.as_str(), "in" | "not in") => {
                let k = self.expr(x)?;
                let o = self.expr(y)?;
                edges.push(self.emit(BranchHas(k, o, when == (op == "in"), 0, None))?);
            }
            E::Binary(op, x, y)
                if matches!(op.as_str(), "is" | "is not")
                    && matches!(&**y,E::Atom(n) if n=="None") =>
            {
                let r = self.expr(x)?;
                edges.push(self.emit(BranchNil(r, when == (op == "is"), 0))?);
            }
            E::Unary(op, a) if op == "not" => self.condition(a, !when, edges)?,
            E::Binary(op, a, b) if op == "and" || op == "or" => {
                let short = op == "or";
                if short == when {
                    self.condition(a, when, edges)?;
                    self.condition(b, when, edges)?;
                } else {
                    let mut skip = Vec::new();
                    self.condition(a, short, &mut skip)?;
                    self.condition(b, when, edges)?;
                    for i in skip {
                        self.patch(i);
                    }
                }
            }
            _ => {
                let r = self.expr(e)?;
                if let Some(&v) = self.code.template.get(r as usize)
                    && v != UNSET
                {
                    if self.m.heap.truth(v) == when {
                        edges.push(self.emit(Jump(0))?);
                    }
                } else {
                    edges.push(self.emit(Branch(r, when, 0))?);
                }
            }
        }
        self.depth -= 1;
        Some(())
    }
    fn suite(&mut self, body: &[Stmt]) -> Option<()> {
        self.depth += 1;
        if self.depth > 48 {
            return None;
        }
        for st in body {
            self.read_start = self.code.ops.len();
            match st {
                T::Pass => {}
                T::Eval(e) => {
                    self.expr(e)?;
                }
                T::Scope(s, n) if s == "global" && self.m.program.code.is_empty() => {
                    self.scope.global.insert(n.clone());
                }
                T::Set(vars, op, e) => {
                    if op == "="
                        && let [lhs] = vars.as_slice()
                        && let E::Atom(n) = &**lhs
                        && !self.scope.global.contains(n)
                    {
                        self.assign_local(n, e)?;
                        continue;
                    }
                    if op == "="
                        && let [lhs] = vars.as_slice()
                        && let E::Collect('(' | '[', fields) = &**lhs
                        && let E::Collect('(' | '[', values) = &**e
                        && fields.len() == values.len()
                        && fields.iter().all(|t| matches!(&**t, E::Atom(_)))
                    {
                        // The temporary sequence never escapes. Snapshot any
                        // source binding before a later target can overwrite it.
                        let mut regs = Vec::new();
                        for v in values {
                            let before = self.code.size;
                            let src = self.expr(v)?;
                            regs.push(if (src as usize) < before {
                                let tmp = self.alloc(1)?;
                                self.emit(Copy(tmp, src))?;
                                tmp
                            } else {
                                src
                            });
                        }
                        for (t, r) in fields.iter().zip(regs) {
                            self.bind(t, r, false)?;
                        }
                        continue;
                    }
                    let mut r = self.expr(e)?;
                    for t in vars {
                        if op != "=" {
                            let a = self.expr(t)?;
                            let b = self.alloc(1)?;
                            self.emit(Binary(b, math(op.strip_suffix('=')?)?, a, r))?;
                            r = b;
                        }
                        self.bind(t, r, false)?;
                    }
                }
                T::If(c, b, other) => {
                    let mut exits = Vec::new();
                    self.condition(c, false, &mut exits)?;
                    self.suite(b)?;
                    let skip = if other.is_empty() {
                        None
                    } else {
                        Some(self.emit(Jump(0))?)
                    };
                    for i in exits {
                        self.patch(i);
                    }
                    if let Some(j) = skip {
                        self.suite(other)?;
                        self.patch(j);
                    }
                }
                T::While(e, b, other) => {
                    self.loops.push(Loop {
                        start: Some(self.pc()),
                        ..Default::default()
                    });
                    let mut exits = Vec::new();
                    self.condition(e, false, &mut exits)?;
                    self.suite(b)?;
                    self.end(&exits, other)?
                }
                T::For(t, s, b, other) => {
                    if let E::Call(f, args) = &**s
                        && let Some(Obj(i)) = self.direct(f)
                        && let Function(fun) = &self.vm.arena[i]
                        && fun.decl.generator
                    {
                        // A generator consumed directly by for can suspend at
                        // yield without a second stack or an eager result list.
                        if self.sink.is_some() || !other.is_empty() || args.len() != fun.args.len()
                        {
                            return None;
                        }
                        let base = self.arguments(args, 0)?;
                        let caller = core::mem::replace(
                            &mut self.scope,
                            ScopeMap {
                                scope: fun.parent,
                                ..Default::default()
                            },
                        );
                        for (i, (n, _)) in fun.args.iter().enumerate() {
                            self.scope.vars.insert(n.clone(), base + i as u16);
                        }
                        self.sink =
                            Some(YieldTo::Body(caller, t.clone(), b.clone(), Loop::default()));
                        self.suite(&fun.body)?;
                        let YieldTo::Body(caller, _, _, l) = self.sink.take()? else {
                            return None;
                        };
                        for j in l.exits {
                            self.patch(j)
                        }
                        self.scope = caller;
                    } else {
                        let j = self.begin(t, s, false)?;
                        self.suite(b)?;
                        self.end(&[j], other)?
                    }
                }
                T::Yield(e) => {
                    let x = self.expr(e)?;
                    self.sink = Some(match self.sink.take()? {
                        YieldTo::Append(d) => {
                            self.emit(Append(d, x))?;
                            YieldTo::Append(d)
                        }
                        YieldTo::Body(scope, t, b, l) => {
                            let prev = core::mem::replace(&mut self.scope, scope);
                            self.bind(&t, x, false)?;
                            self.loops.push(l);
                            self.suite(&b)?;
                            let mut l = self.loops.pop()?;
                            // Continue in the consumer resumes the producer.
                            for j in l.resumes.drain(..) {
                                self.patch(j)
                            }
                            YieldTo::Body(core::mem::replace(&mut self.scope, prev), t, b, l)
                        }
                    })
                }
                T::Break => {
                    let j = self.emit(Jump(0))?;
                    self.loops.last_mut()?.exits.push(j);
                }
                T::Continue => {
                    let s = self.loops.last()?.start;
                    let j = self.emit(Jump(s.unwrap_or(0)))?;
                    if s.is_none() {
                        self.loops.last_mut()?.resumes.push(j);
                    }
                }
                T::Return(e) if self.sink.is_none() => {
                    let r = self.expr(e)?;
                    self.emit(Return(r))?;
                }
                T::With(items, body, false)
                    if items.len() == 1
                        && self.vm.at == 0
                        && self.m.program.code.is_empty()
                        && closes_normally(body) =>
                {
                    let (e, v) = &items[0];
                    if !matches!(&**e,E::Call(f,_)if matches!(self.direct(f),Some(Builtin(ref n)) if n=="open"))
                    {
                        return None;
                    }
                    let r = self.expr(e)?;
                    if let Some(t) = v {
                        self.bind(t, r, false)?
                    }
                    self.suite(body)?;
                    self.emit(Close(r))?;
                }
                _ => return None,
            }
        }
        self.depth -= 1;
        Some(())
    }
}
