use super::*;
use core::cmp::Ordering;
impl Store {
    pub(super) fn truth(&self, x: W) -> bool {
        match x {
            NIL | FALSE | UNSET => false,
            _ if x.is_int() => x.0 != 1 << 30,
            _ if x.kind() == RANGE => x.at() != 0,
            _ if x.kind() == TEXT => !self.strings.get(x).is_empty(),
            _ if x.kind() >= LIST => self.len(x) != 0,
            _ => true,
        }
    }
    #[inline]
    fn read_at(&mut self, s: W, index: usize) -> R<Option<W>> {
        match s.kind() {
            LIST | TUPLE | DEQUE => Ok(self.items(s).get(index).copied()),
            SET_ITER => self.set_next(s),
            MAP => Ok(self.items(s).get(index * s.stride()).copied()),
            RANGE => Ok((index < s.at()).then(|| W((1 << 30) + index as u32))),
            TEXT => {
                let t = self.strings.get(s);
                if t.is_ascii() {
                    Ok(t.as_bytes()
                        .get(index)
                        .map(|b| W::tagged(TEXT, *b as usize)))
                } else {
                    Err("NotImplementedError: non-ASCII iteration".into())
                }
            }
            _ => Err("TypeError: not iterable".into()),
        }
    }
    fn get(&mut self, x: W, k: W) -> R<W> {
        self.subscript(x, k, "IndexError: string index out of range")
    }
    fn subscript(&mut self, x: W, k: W, text_bounds: &'static str) -> R<W> {
        if x.kind() == MAP {
            let j = self.locate(x, k)?.0.ok_or("KeyError")?;
            return Ok(self.items(x)[j * 2 + 1]);
        }
        let i = i32::try_from(self.int(k)?).map_err(|_| "IndexError: index out of range")?;
        match x.kind() {
            LIST | TUPLE => {
                let v = self.items(x);
                let i = if i < 0 { i + v.len() as i32 } else { i };
                v.get(i as usize)
                    .copied()
                    .ok_or_else(|| "IndexError: list index out of range".into())
            }
            TEXT => {
                let s = self.strings.get(x);
                if s.is_ascii() {
                    let i = if i < 0 { i + s.len() as i32 } else { i };
                    Ok(W::tagged(
                        TEXT,
                        *s.as_bytes().get(i as usize).ok_or(text_bounds)? as usize,
                    ))
                } else {
                    let i = if i < 0 {
                        i + s.chars().count() as i32
                    } else {
                        i
                    };
                    let ch = s.chars().nth(i as usize).ok_or(text_bounds)?;
                    self.strings.intern(ch.encode_utf8(&mut [0; 4]))
                }
            }
            _ => Err("TypeError: not subscriptable".into()),
        }
    }
    fn detach(&mut self, vm: &mut Vm<'_>, rows: W, index: W, x: W) -> R<W> {
        if x.kind() != TEXT {
            return Ok(x);
        }
        vm.tick()?; // the delayed list conversion itself is still paid
        let owned = self.sequence(LIST, x)?;
        self.put(rows, index, owned)?;
        Ok(owned)
    }
    fn put(&mut self, x: W, k: W, v: W) -> R<()> {
        if x.kind() == MAP {
            return self.insert(x, k, v);
        }
        if x.kind() != LIST {
            return Err("TypeError: item assignment".into());
        }
        let i = i32::try_from(self.int(k)?).map_err(|_| "IndexError: index out of range")?;
        let values = self.items_mut(x);
        let i = if i < 0 { i + values.len() as i32 } else { i };
        *values
            .get_mut(i as usize)
            .ok_or("IndexError: list assignment index out of range")? = v;
        Ok(())
    }
    fn contains(&self, x: W, k: W) -> R<bool> {
        match x.kind() {
            MAP | SET => Ok(self.locate(x, k)?.0.is_some()),
            LIST | TUPLE | DEQUE => {
                for &v in self.items(x) {
                    if self.eq(v, k, 0)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            TEXT if k.kind() == TEXT => Ok(self.strings.get(x).contains(self.strings.get(k))),
            _ => Err("TypeError: not a container".into()),
        }
    }
    fn cmp(&self, a: W, b: W) -> R<Ordering> {
        if a.kind() == TEXT && b.kind() == TEXT {
            Ok(self.strings.get(a).cmp(self.strings.get(b)))
        } else {
            Ok(self.int(a)?.cmp(&self.int(b)?))
        }
    }
    fn binary(&mut self, op: Math, a: W, b: W) -> R<W> {
        use Math::*;
        Ok(match op {
            Eq => W::boolean(self.eq(a, b, 0)?),
            Ne => W::boolean(!self.eq(a, b, 0)?),
            Is => W::boolean(a == b),
            IsNot => W::boolean(a != b),
            Has | Missing => W::boolean(self.contains(b, a)? ^ matches!(op, Missing)),
            Lt => W::boolean(self.cmp(a, b)?.is_lt()),
            Gt => W::boolean(self.cmp(a, b)?.is_gt()),
            Le => W::boolean(self.cmp(a, b)?.is_le()),
            Ge => W::boolean(self.cmp(a, b)?.is_ge()),
            Add if a.kind() == TEXT && b.kind() == TEXT => {
                let mut s = String::from(self.strings.get(a));
                s.push_str(self.strings.get(b));
                self.strings.intern(&s)?
            }
            Add | Sub | Mul => {
                let x = self.int(a)?;
                let y = self.int(b)?;
                let n = match op {
                    Add => x.checked_add(y),
                    Sub => x.checked_sub(y),
                    _ => x.checked_mul(y),
                };
                self.number(n.ok_or("OverflowError: integer")?)?
            }
            Floor | Rem => {
                let x = self.int(a)? as i128;
                let y = self.int(b)? as i128;
                if y == 0 {
                    return Err("ZeroDivisionError: integer division or modulo by zero".into());
                }
                let q = x / y - i128::from(x % y != 0 && (x < 0) != (y < 0));
                let value = if matches!(op, Floor) { q } else { x - q * y };
                self.number(i64::try_from(value).map_err(|_| "OverflowError: integer")?)?
            }
        })
    }
    pub(super) fn sequence(&mut self, tag: u8, s: W) -> R<W> {
        match s.kind() {
            LIST | TUPLE | DEQUE => self.copy(tag, s, 0, self.len(s)),
            TEXT if self.strings.get(s).is_ascii() => {
                let n = self.strings.get(s).len();
                let out = self.make(tag, n)?;
                for (i, &b) in self.strings.get(s).as_bytes().iter().enumerate() {
                    self.mem[out.at() + 3 + i] = W::tagged(TEXT, b as usize)
                }
                Ok(out)
            }
            TEXT => {
                let t = String::from(self.strings.get(s));
                let out = self.make(tag, 0)?;
                for c in t.chars() {
                    let x = self.strings.intern(c.encode_utf8(&mut [0; 4]))?;
                    self.push(out, x)?
                }
                Ok(out)
            }
            _ => {
                let out = self.make(tag, 0)?;
                let s = if s.kind() == SET {
                    self.set_iterator(s)?
                } else {
                    s
                };
                while let Some(v) = self.read_at(s, self.len(out))? {
                    self.push(out, v)?
                }
                Ok(out)
            }
        }
    }
}
impl Machine {
    pub(super) fn execute(&mut self, vm: &mut Vm<'_>, terminal: bool) -> R<Flow> {
        self.program.plan_borrows();
        self.regs.extend_from_slice(&self.program.code[0].template);
        for &(r, g) in &self.program.code[0].init {
            self.regs[r as usize] = self.heap.globals[g as usize];
        }
        let result = self.dispatch(vm, 0, 0, 0, 0, None);
        // Only the complete suffix of a non-interactive command has no
        // caller. I/O is already in the VM. Rebuilding dead module globals
        // here can fail after successful output or hide the original error.
        if terminal {
            return match result? {
                UNSET => Ok(Flow::Next),
                _ => Err("SyntaxError: flow outside block".into()),
            };
        }
        self.leave(vm, result)
    }
    fn field(&self, obj: W, name: u16) -> R<usize> {
        if obj.kind() != RECORD {
            return Err("AttributeError: expected instance".into());
        }
        let class = &self.program.classes[self.heap.items(obj)[0].0 as usize];
        class
            .fields
            .iter()
            .position(|s| *s == name)
            .map(|j| 1 + j)
            .ok_or_else(|| "AttributeError: missing field".into())
    }
    #[inline(never)]
    fn dispatch(
        &mut self,
        vm: &mut Vm<'_>,
        id: usize,
        base: usize,
        pos: usize,
        depth: usize,
        direct: Option<(&[W], bool)>,
    ) -> R<W> {
        use Op::*;
        use Op::{Next, Return};
        let code = &self.program.code[id];
        let (args, borrow) =
            direct.unwrap_or_else(|| (&self.regs[pos..pos + code.defaults.len()], false));
        let mut probe = None;
        if code.projection.is_some()
            && let Some(value) = self.heap.projected(id, code, args, borrow, &mut probe)
        {
            return value;
        }
        let mut key = if code.reducer {
            self.heap.reduction_key(id, args)
        } else {
            None
        };
        if let Some(k) = &key
            && let Some(v) = self.heap.reductions.lookup(k)
        {
            // The caller already paid for Invoke. A hit avoids entering the body.
            return Ok(v);
        }
        // A call with all parameters supplied probes directly in the
        // caller. Only materialize the nested frame on a miss.
        if depth != 0 {
            if let Some((args, _)) = direct {
                self.regs.extend_from_slice(args);
            } else if pos != base {
                self.regs.extend_from_within(pos..pos + code.defaults.len());
            }
            self.regs
                .extend_from_slice(&code.template[code.defaults.len()..]);
        }
        // No collection occurs in a nested frame. Writes to older storage
        // are visible to the caller, even when two parameters alias.
        let fresh = self.heap.mem.len();
        let mut pc = 0usize;
        macro_rules! value {
            ($r:expr) => {{
                let value = reg!($r);
                if value == UNSET {
                    return Err("UnboundLocalError: local referenced before assignment".into());
                }
                value
            }};
        }
        macro_rules! reg {
            ($r:expr) => {
                self.regs[base + $r as usize]
            };
        }
        loop {
            vm.tick()?;
            if vm.left & 1023 == 0 {
                self.heap.limit = vm.budget;
                if self.heap.mem.len() > self.heap.room() {
                    return Err(FULL.into());
                }
                if depth == 0 && self.heap.mem.len() > self.heap.threshold {
                    self.heap.projections.release_borrows();
                    self.heap.collect(&mut self.regs, vm)?;
                }
            }
            let op = self.program.code[id].ops[pc];
            pc += 1;
            match op {
                Literal(d, x) => reg!(d) = x,
                Root(d, r) => {
                    let v = self.regs[r as usize];
                    if v == UNSET {
                        return Err("NameError: unbound global".into());
                    }
                    reg!(d) = v;
                }
                Global(d, j) => reg!(d) = self.heap.globals[j as usize],
                Save(j, a) => self.heap.globals[j as usize] = value!(a),
                Copy(d, a) => reg!(d) = value!(a),
                Inside(d, a, b, c) => {
                    let x = value!(a);
                    let y = value!(b);
                    let z = value!(c);
                    reg!(d) = W::boolean(if x.is_int() && y.is_int() && z.is_int() {
                        x.0 <= y.0 && y.0 < z.0
                    } else {
                        self.heap.cmp(x, y)?.is_le() && self.heap.cmp(y, z)?.is_lt()
                    })
                }
                Binary(d, kind, a, b) => reg!(d) = self.heap.binary(kind, value!(a), value!(b))?,
                Neg(d, a) => {
                    reg!(d) = self.heap.number(
                        self.heap
                            .int(value!(a))?
                            .checked_neg()
                            .ok_or("OverflowError: integer")?,
                    )?
                }
                Not(d, a) => reg!(d) = W::boolean(!self.heap.truth(value!(a))),
                Build(d, tag, i, n) => {
                    let pos = base + i as usize;
                    let values = &self.regs[pos..pos + n as usize];
                    reg!(d) = if matches!(tag, MAP | SET | FOLDED) {
                        let x = self.heap.make(if tag == FOLDED { SET } else { tag }, 0)?;
                        for row in values.chunks_exact(x.stride()) {
                            self.heap
                                .insert(x, row[0], row.get(1).copied().unwrap_or(NIL))?
                        }
                        if tag == FOLDED {
                            self.heap.fold_set(x)?;
                        }
                        x
                    } else {
                        self.heap.from_slice(tag, values)?
                    }
                }
                Pair(d, a, b) => reg!(d) = self.heap.from_slice(TUPLE, &[value!(a), value!(b)])?,
                Append(d, a) => {
                    let obj = value!(d);
                    if obj.at() < fresh {
                        probe = None;
                        key = None;
                    }
                    if obj.kind() == SET {
                        self.heap.insert(obj, value!(a), NIL)?
                    } else {
                        self.heap.push(obj, value!(a))?
                    }
                }
                Unpack(d, s, n) => {
                    let v = value!(s);
                    if !matches!(v.kind(), LIST | TUPLE) {
                        return Err("TypeError: cannot unpack".into());
                    }
                    let arr = self.heap.items(v);
                    if arr.len() != n as usize {
                        return Err("ValueError: unpack length".into());
                    }
                    let p = base + d as usize;
                    self.regs[p..p + arr.len()].copy_from_slice(arr)
                }
                Field(d, x, s) => {
                    let j = self.field(value!(x), s)?;
                    let v = self.heap.items(value!(x)).get(j).copied().unwrap_or(UNSET);
                    if v == UNSET {
                        return Err("AttributeError: missing field".into());
                    }
                    reg!(d) = v
                }
                PutField(x, s, a) => {
                    let j = self.field(value!(x), s)?;
                    *self
                        .heap
                        .items_mut(value!(x))
                        .get_mut(j)
                        .ok_or("AttributeError: missing field")? = value!(a)
                }
                CopyRows(d, src, end) => {
                    if probe.is_some() {
                        let source = value!(src);
                        reg!(d) = self.heap.copy(LIST, source, 0, self.heap.len(source))?;
                        pc = end as usize;
                    } else {
                        reg!(d) = self.heap.make(LIST, 0)?;
                    }
                }
                Detach(d, a, b) => {
                    let rows = value!(a);
                    let index = value!(b);
                    let x = self.heap.get(rows, index)?;
                    reg!(d) = self.heap.detach(vm, rows, index, x)?;
                }
                CellRead(d, a, b, i, deferred) => {
                    // An undetached row is still a Python list.
                    let v = self.heap.subscript(
                        value!(a),
                        value!(b),
                        "IndexError: list index out of range",
                    )?;
                    if let Some(p) = &mut probe
                        && !p.observe(&self.heap, reg!(i), reg!(b), deferred.then_some(d))
                    {
                        probe = None
                    }
                    reg!(d) = v
                }
                CompareCell(d, op, a, b) => {
                    let v = self.heap.binary(op, value!(a), value!(b))?;
                    if let Some(p) = &mut probe
                        && !p.compare(reg!(a), reg!(b))
                    {
                        probe = None
                    }
                    reg!(d) = v
                }
                Get(d, a, b) => reg!(d) = self.heap.get(value!(a), value!(b))?,
                CellPut(x, k, v, i) => {
                    self.heap.put(value!(x), value!(k), value!(v))?;
                    if let Some(p) = &mut probe
                        && (!p.stored(v) || !p.write(reg!(i), reg!(k), reg!(v)))
                    {
                        probe = None;
                    }
                }
                Put(x, k, v) => {
                    if let Some(p) = &mut probe
                        && !p.stored(v)
                    {
                        probe = None;
                    }
                    let obj = value!(x);
                    if obj.at() < fresh {
                        probe = None;
                        key = None;
                    }
                    self.heap.put(obj, value!(k), value!(v))?
                }
                Slice(d, a) => {
                    let x = value!(a);
                    reg!(d) = match x.kind() {
                        LIST => self.heap.copy(LIST, x, 0, self.heap.len(x))?,
                        TUPLE | TEXT => x,
                        _ => return Err("TypeError: slice".into()),
                    }
                }
                BranchHas(a, b, cond, to, discard) => {
                    let key = value!(a);
                    let collection = value!(b);
                    let found = if let Some(drop_on) = discard
                        && key.kind() == LIST
                    {
                        // List and tuple have the same element layout. This
                        // tag is only visible to the read-only lookup. No
                        // callback, collection or write can occur inside it.
                        let hit = self.heap.contains(collection, W::tagged(TUPLE, key.at()))?;
                        reg!(a) = if hit == drop_on {
                            UNSET
                        } else {
                            self.heap.sequence(TUPLE, key)?
                        };
                        hit
                    } else {
                        self.heap.contains(collection, key)?
                    };
                    if found == cond {
                        pc = to as usize
                    }
                }
                BranchNil(a, cond, to) => {
                    if (value!(a) == NIL) == cond {
                        pc = to as usize
                    }
                }
                New(d, c, arg) => {
                    let _ = value!(arg);
                    if depth >= 24 {
                        return Err("RecursionError: call depth".into());
                    }
                    reg!(d) = self.record(c)?;
                }
                Method1(d, s, obj, arg, init) => {
                    if probe.is_some()
                        && (!matches!(reg!(obj).kind(), LIST | SET) || reg!(obj).at() < fresh)
                    {
                        probe = None
                    }
                    let pair = [value!(obj), value!(arg)];
                    reg!(d) = self.invoke(
                        vm,
                        Call::Method(s),
                        0,
                        2,
                        depth + usize::from(init),
                        Some(pair),
                    )?;
                }
                Branch(a, cond, to) => {
                    if self.heap.truth(value!(a)) == cond {
                        pc = to as usize
                    }
                }
                Jump(to) => pc = to as usize,
                Iterate(d, s) => {
                    if let Some(p) = &mut probe
                        && let Some(plan) = &self.program.code[id].projection
                        && plan.iterates(s)
                    {
                        if plan.joins(d) {
                            p.joined = true
                        } else {
                            probe = None
                        }
                    }
                    let source = value!(s);
                    reg!(d) = if source.kind() == SET {
                        self.heap.set_iterator(source)?
                    } else if source.kind() == TEXT && !self.heap.strings.get(source).is_ascii() {
                        self.heap.sequence(TUPLE, source)?
                    } else {
                        source
                    }
                }
                Next(a, i, index, d, repeat, to) => {
                    let j = value!(i).int()? as usize;
                    if let Some(v) = self.heap.read_at(value!(a), j)? {
                        if index != u16::MAX {
                            reg!(index) = value!(i)
                        }
                        reg!(d) = if v.kind() == TEXT
                            && self.program.code[id]
                                .projection
                                .as_ref()
                                .is_some_and(|p| p.rows_iter(a))
                        {
                            self.heap.detach(vm, reg!(a), reg!(i), v)?
                        } else {
                            v
                        };
                        reg!(i).0 += 1;
                        if repeat {
                            pc = to as usize;
                        }
                    } else if !repeat {
                        pc = to as usize
                    }
                }
                Direct(d, func, src, n, borrow) => {
                    let mut args = [UNSET; 4];
                    for j in 0..n as usize {
                        args[j] = value!(src[j]);
                    }
                    if depth >= 24 {
                        return Err("RecursionError: call depth".into());
                    }
                    let saved = self.regs.len();
                    let value = self.dispatch(
                        vm,
                        func as usize,
                        saved,
                        saved,
                        depth + 1,
                        Some((&args[..n as usize], borrow)),
                    )?;
                    self.regs.truncate(saved);
                    reg!(d) = value;
                }
                Invoke(d, call, i, n) => {
                    if n == 1 && !matches!(call, Call::Construct(_)) {
                        // A unary call may consume its source register directly.
                        let _ = value!(i);
                    }
                    if probe.is_some()
                        && matches!(call, Call::Method(_))
                        && !(reg!(i).kind() == TEXT
                            || reg!(i).kind() == LIST && reg!(i).at() >= fresh)
                    {
                        probe = None
                    }
                    if matches!(call, Call::Method(_)) && reg!(i).kind() != TEXT {
                        key = None;
                    }
                    reg!(d) = self.invoke(vm, call, base + i as usize, n as usize, depth, None)?
                }
                Return(r) => {
                    let v = if r == u16::MAX { UNSET } else { value!(r) };
                    if let Some(p) = probe {
                        self.heap.remember_projected(p, v, fresh)
                    }
                    if let Some(k) = key {
                        self.heap.remember(k, v);
                    }
                    return Ok(v);
                }
                Close(f) => {
                    let v = value!(f);
                    if v.kind() != EXTERNAL {
                        return Err("TypeError: expected file".into());
                    }
                    vm.close(self.heap.external[v.at()].clone())?;
                }
                Format(d, a, f) => {
                    let fmt = &self.program.symbols[f as usize];
                    let value = value!(a);
                    reg!(d) = if fmt.is_empty() && value.kind() == TEXT {
                        value
                    } else if value.is_int() && fmt.ends_with('d') {
                        self.heap.strings.decimal(vm, value, f, fmt)?
                    } else {
                        key = None;
                        let v = self.export(vm, value)?;
                        let s = if fmt.is_empty() || fmt == "!r" {
                            vm.str_value(&v, fmt == "!r")?
                        } else {
                            vm.format(&v, fmt)?
                        };
                        self.heap.strings.intern(&s)?
                    }
                }
            }
        }
    }
    #[inline(never)]
    fn call(&mut self, vm: &mut Vm<'_>, id: u16, pos: usize, n: usize, depth: usize) -> R<W> {
        if depth >= 24 {
            return Err("RecursionError: call depth".into());
        }
        let f = &self.program.code[id as usize];
        if n > f.defaults.len() {
            return Err("TypeError: unexpected argument".into());
        }
        let base = self.regs.len();
        let args = if n == f.defaults.len() {
            pos
        } else {
            self.regs.extend_from_within(pos..pos + n);
            for d in &f.defaults[n..] {
                self.regs.push(d.ok_or("TypeError: missing argument")?)
            }
            base
        };
        let v = self.dispatch(vm, id as usize, base, args, depth + 1, None)?;
        self.regs.truncate(base);
        Ok(if v == UNSET { NIL } else { v })
    }
    fn record(&mut self, c: u16) -> R<W> {
        let obj = self
            .heap
            .make(RECORD, 1 + self.program.classes[c as usize].fields.len())?;
        let fields = self.heap.items_mut(obj);
        fields.fill(UNSET);
        fields[0] = W(c as u32);
        Ok(obj)
    }
    #[inline(never)]
    fn invoke(
        &mut self,
        vm: &mut Vm<'_>,
        kind: Call,
        i: usize,
        n: usize,
        depth: usize,
        pair: Option<[W; 2]>,
    ) -> R<W> {
        let a = match &pair {
            Some(p) => &p[..],
            None => &self.regs[i..i + n],
        };
        let out = match kind {
            Call::Function(id) => return self.call(vm, id, i, n, depth),
            Call::Construct(c) => {
                let obj = self.record(c)?;
                let class = &self.program.classes[c as usize];
                if let Some(&f) = class.methods.get(&self.program.constructor) {
                    self.regs[i] = obj;
                    if self.call(vm, f, i, n, depth)? != NIL {
                        return Err("TypeError: __init__ must return None".into());
                    }
                } else if n != 1 {
                    return Err("TypeError: class takes no arguments".into());
                }
                obj
            }
            Call::Method(sym) => {
                let x = a[0];
                let name = &self.program.symbols[sym as usize];
                match (x.kind(), name.as_str(), &a[1..]) {
                    (RECORD, _, _) => {
                        let c = self.heap.items(x)[0].0 as usize;
                        let method = self.program.classes[c]
                            .methods
                            .get(&sym)
                            .ok_or("AttributeError: method")?;
                        if let Some(args) = pair {
                            let base = self.regs.len();
                            self.regs.extend_from_slice(&args);
                            let result = self.call(vm, *method, base, 2, depth);
                            self.regs.truncate(base);
                            return result;
                        }
                        return self.call(vm, *method, i, n, depth);
                    }
                    (LIST | DEQUE, "append", [v]) => {
                        self.heap.push(x, *v)?;
                        NIL
                    }
                    (LIST | DEQUE, "pop", []) => self.heap.pop(x, false)?,
                    (DEQUE, "popleft", []) => self.heap.pop(x, true)?,
                    (LIST, "reverse", []) => {
                        self.heap.items_mut(x).reverse();
                        NIL
                    }
                    (LIST | TUPLE, "index", [k]) => {
                        let mut found = None;
                        for (j, y) in self.heap.items(x).iter().enumerate() {
                            if self.heap.eq(*k, *y, 0)? {
                                found = Some(j);
                                break;
                            }
                        }
                        W::integer(found.ok_or("ValueError: not in list")? as i64)?
                    }
                    (SET, "add", [v]) => {
                        self.heap.insert(x, *v, NIL)?;
                        NIL
                    }
                    (MAP, "keys", []) => self.heap.sequence(LIST, x)?,
                    (TEXT, "join", [seq]) if matches!(seq.kind(), LIST | TUPLE) => {
                        let mut s = String::new();
                        for (j, &v) in self.heap.items(*seq).iter().enumerate() {
                            if j & 1023 == 0 {
                                vm.checkpoint()?
                            }
                            if v.kind() != TEXT {
                                return Err("TypeError: expected str".into());
                            }
                            if j != 0 {
                                s.push_str(self.heap.strings.get(x))
                            }
                            s.push_str(self.heap.strings.get(v));
                            limited(s.len(), MAX)?;
                        }
                        self.heap.strings.intern(&s)?
                    }
                    (TEXT, "split", []) => {
                        let s = String::from(self.heap.strings.get(x));
                        let v = self.heap.make(LIST, 0)?;
                        for part in s.split_whitespace() {
                            let k = self.heap.strings.intern(part)?;
                            self.heap.push(v, k)?
                        }
                        v
                    }
                    (EXTERNAL, _, args) => {
                        let args = args
                            .iter()
                            .map(|&v| self.export(vm, v))
                            .collect::<R<Vec<_>>>()?;
                        let val =
                            vm.method(self.heap.external[x.at()].clone(), name, args, Kw::new())?;
                        self.wrap(val)?
                    }
                    _ => return Err(format!("AttributeError: {name}").into()),
                }
            }
            Call::Library(lib) => {
                use Native::*;
                match (lib, a) {
                    (Len, [v]) => {
                        let n = match v.kind() {
                            LIST | TUPLE | SET | MAP | DEQUE => self.heap.len(*v),
                            TEXT => self.heap.strings.get(*v).chars().count(),
                            RANGE => v.at(),
                            _ => return Err("TypeError: no len".into()),
                        };
                        W::integer(n as i64)?
                    }
                    (Abs, [v]) => self.heap.number(
                        self.heap
                            .int(*v)?
                            .checked_abs()
                            .ok_or("OverflowError: integer")?,
                    )?,
                    (Range, [v]) => {
                        let n = self.heap.int(*v)?.max(0) as usize;
                        limited(n, 0xffffff)?;
                        W::tagged(RANGE, n)
                    }
                    (List, []) => self.heap.make(LIST, 0)?,
                    (Set, []) => self.heap.make(SET, 0)?,
                    (Set, [src]) => self.heap.set_from(*src, vm)?,
                    (Queue, []) => self.heap.make(DEQUE, 0)?,
                    (List, [s]) => self.heap.sequence(LIST, *s)?,
                    (TupleKey, [s]) if s.kind() == LIST => *s,
                    (Tuple | TupleKey, [s]) => self.heap.sequence(TUPLE, *s)?,
                    (Queue, [s]) => self.heap.sequence(DEQUE, *s)?,
                    (Sorted, [s]) => {
                        let out = self.heap.sequence(LIST, *s)?;
                        let all = self.heap.items(out);
                        let start = out.at() + 3;
                        let end = start + all.len();
                        if all.iter().all(|v| v.kind() == TEXT) {
                            let strings = &self.heap.strings;
                            self.heap.mem[start..end]
                                .sort_unstable_by(|a, b| strings.get(*a).cmp(strings.get(*b)))
                        } else if all.iter().all(|v| v.is_int()) {
                            self.heap.items_mut(out).sort_unstable_by_key(|x| x.0)
                        } else {
                            return Err("TypeError: not orderable".into());
                        }
                        out
                    }
                    (PopHeap, [h]) if h.kind() == LIST => self.pop_heap(vm, *h, depth)?,
                    (PushHeap, [h, v]) if h.kind() == LIST => {
                        let h = *h;
                        let j = self.heap.len(h);
                        self.heap.push(h, *v)?;
                        self.rise(vm, h, j, depth)?;
                        NIL
                    }
                    (Print | Open | Exit | Sha256, _) => {
                        let name = match lib {
                            Print => "print",
                            Open => "open",
                            Exit => "sys.exit",
                            _ => "hashlib.sha256",
                        };
                        let args = a
                            .iter()
                            .map(|&v| self.export(vm, v))
                            .collect::<R<Vec<_>>>()?;
                        self.wrap(vm.builtin(name, args, Kw::new())?)?
                    }
                    _ => return Err("TypeError: builtin arguments".into()),
                }
            }
        };
        Ok(out)
    }
    fn less(&mut self, vm: &mut Vm<'_>, h: W, i: usize, j: usize, depth: usize) -> R<bool> {
        let row = self.heap.items(h);
        let len = row.len();
        let (a, b) = (row[i], row[j]);
        if a.kind() != RECORD {
            return Ok(self.heap.cmp(a, b)?.is_lt());
        }
        let class = &self.program.classes[self.heap.items(a)[0].0 as usize];
        let f = *class
            .methods
            .get(&self.program.less)
            .ok_or("TypeError: not orderable")?;
        let p = self.regs.len();
        self.regs.extend([a, b]);
        let ret = self.call(vm, f, p, 2, depth)?;
        self.regs.truncate(p);
        if self.heap.len(h) != len {
            return Err("RuntimeError: heap changed during comparison".into());
        }
        Ok(self.heap.truth(ret))
    }
    fn rise(&mut self, vm: &mut Vm<'_>, h: W, mut i: usize, depth: usize) -> R<()> {
        while i > 0 {
            let p = (i - 1) / 2;
            if !self.less(vm, h, i, p, depth)? {
                break;
            }
            self.heap.items_mut(h).swap(i, p);
            i = p;
        }
        Ok(())
    }
    fn pop_heap(&mut self, vm: &mut Vm<'_>, h: W, depth: usize) -> R<W> {
        let mut last = self.heap.pop(h, false)?;
        let n = self.heap.len(h);
        if n > 0 {
            core::mem::swap(&mut last, &mut self.heap.items_mut(h)[0]);
            let mut i = 0;
            while i * 2 + 1 < n {
                let mut child = i * 2 + 1;
                if child + 1 < n && !self.less(vm, h, child, child + 1, depth)? {
                    child += 1
                }
                self.heap.items_mut(h).swap(i, child);
                i = child
            }
            self.rise(vm, h, i, depth)?
        }
        Ok(last)
    }
}
