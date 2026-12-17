//! Interpreter for linked Fortran IR. No source-file reads at execution time.
use super::*;
#[derive(Clone)]
enum V {
    I(i32),
    F(f32),
    S(String),
    Array(Vec<V>),
    Unset,
}
use V::*;
type Slots = Map<String, V>;
impl V {
    fn int(&self) -> R<i32> {
        if let I(i) = self {
            Ok(*i)
        } else {
            Err("expected integer".into())
        }
    }
    fn float(&self) -> R<f32> {
        match self {
            I(i) => Ok(*i as f32),
            F(x) => Ok(*x),
            _ => Err("expected number".into()),
        }
    }
    fn cast(self, ty: Ty) -> R<Self> {
        match ty {
            Integer => match self {
                I(_) => Ok(self),
                _ => Ok(I(self.float()? as i32)),
            },
            Real => Ok(F(self.float()?)),
            Char(k) => {
                let S(mut s) = self else {
                    return Err("expected character".into());
                };
                check(s.is_ascii() && k <= 4096, "character limit")?;
                s.truncate(k);
                s.push_str(&" ".repeat(k - s.len()));
                Ok(S(s))
            }
        }
    }
    fn binary(self, op: char, b: Self) -> R<Self> {
        if let (I(a), I(b)) = (&self, &b) {
            return Ok(I(match op {
                '+' => a.checked_add(*b),
                '-' => a.checked_sub(*b),
                '*' => a.checked_mul(*b),
                '/' => a.checked_div(*b),
                _ => None,
            }
            .ok_or("integer overflow or division by zero")?));
        }
        let (x, y) = (self.float()?, b.float()?);
        let z = match op {
            '+' => x + y,
            '-' => x - y,
            '*' => x * y,
            '/' => x / y,
            _ => return Err("bad operator".into()),
        };
        check(z.is_finite(), "non-finite result")?;
        Ok(F(z))
    }
}
fn eval(x: &Expr, s: &Slots) -> R<V> {
    Ok(match x {
        Int(i) => I(*i),
        Float(f) => F(*f),
        Text(t) => S(t.clone()),
        Name(n) => s
            .get(n)
            .filter(|v| !matches!(v, Unset))
            .ok_or_else(|| format!("undefined variable {n}"))?
            .clone(),
        Op(op, a, b) => eval(a, s)?.binary(*op, eval(b, s)?)?,
        At(n, a) if n == "real" || n == "int" => {
            eval(a, s)?.cast(if n == "real" { Real } else { Integer })?
        }
        At(n, a) => {
            let i = index(a, s)?;
            let Some(Array(v)) = s.get(n) else {
                return Err("unallocated array".into());
            };
            v.get(i)
                .filter(|v| !matches!(v, Unset))
                .ok_or("undefined element or index out of bounds")?
                .clone()
        }
    })
}
fn index(x: &Expr, s: &Slots) -> R<usize> {
    let i = eval(x, s)?.int()?;
    check(i > 0, "subscript out of bounds")?;
    Ok(i as usize - 1)
}
fn constant(e: &mut Expr) -> R<()> {
    if let Op(_, x, y) = e {
        constant(x)?;
        constant(y)?;
        if matches!(**x, Int(_) | Float(_)) && matches!(**y, Int(_) | Float(_)) {
            *e = match eval(e, &Map::new())? {
                I(n) => Int(n),
                F(n) => Float(n),
                _ => return Err("bad constant".into()),
            };
        }
    }
    Ok(())
}
pub(super) fn fold(code: &mut [Insn]) -> R<()> {
    for i in code {
        match i {
            SetVar(_, e) => constant(e)?,
            Repeat(l) => {
                constant(&mut l.start)?;
                constant(&mut l.end)?;
                constant(&mut l.step)?;
                fold(&mut l.body)?
            }
            Write(_, _, xs) => {
                for x in xs {
                    constant(x)?
                }
            }
            _ => {}
        }
    }
    Ok(())
}
pub(super) enum Field {
    Lit(String),
    Spec(char, usize, usize),
}
pub(super) fn fields(f: &str, n: usize) -> R<Vec<Field>> {
    if f == "*" {
        return Ok((0..n).map(|_| Field::Spec('*', 0, 0)).collect());
    }
    let f = f
        .trim()
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .ok_or("bad format")?;
    let mut out = vec![];
    let mut count = 0;
    let mut it = f.chars().peekable();
    while let Some(c) = it.next() {
        if c == ',' || c.is_ascii_whitespace() {
            continue;
        }
        if c == '"' || c == '\'' {
            let mut s = String::new();
            loop {
                let b = it.next().ok_or("unclosed format literal")?;
                if b == c {
                    break;
                }
                s.push(b)
            }
            out.push(Field::Lit(s));
            continue;
        }
        let mut num = || -> R<usize> {
            let mut v = 0;
            while it.peek().is_some_and(char::is_ascii_digit) {
                v = v * 10 + it.next().unwrap() as usize - 48;
                check(v <= 4096, "width limit")?
            }
            Ok(v)
        };
        let width = num()?;
        let c = c.to_ascii_lowercase();
        let digits = if c == 'f' {
            check(it.next() == Some('.'), "precision missing")?;
            let d = it
                .by_ref()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<usize>()
                .map_err(|_| "bad precision")?;
            check(d <= 20, "precision limit")?;
            d
        } else {
            0
        };
        check("ifa".contains(c), "unsupported format")?;
        out.push(Field::Spec(c, width, digits));
        count += 1
    }
    check(count == n, "format arity")?;
    Ok(out)
}
fn format_line(fmt: &str, xs: &[Expr], s: &Slots) -> R<String> {
    let mut line = String::new();
    let mut v = xs.iter();
    for field in fields(fmt, xs.len())? {
        match field {
            Field::Lit(t) => line.push_str(&t),
            Field::Spec(c, w, d) => {
                let value = eval(v.next().ok_or("missing field")?, s)?;
                let text = match (c, value) {
                    ('i', I(x)) => x.to_string(),
                    ('f', F(x)) => format!("{x:.d$}"),
                    ('a', S(t)) => t,
                    ('*', I(x)) => format!("{x:12}"),
                    ('*', F(x)) => format!("{x:16.8}"),
                    ('*', S(x)) => format!(" {x}"),
                    _ => return Err("format type mismatch".into()),
                };
                if w > 0 && text.len() > w {
                    line.push_str(&"*".repeat(w))
                } else {
                    line.push_str(&format!("{text:>w$}"))
                }
            }
        }
    }
    line.push('\n');
    Ok(line)
}
struct Vm<'a, 'b, 'c> {
    fs: &'a mut Fs<'b>,
    symbols: Map<String, &'c Code>,
    units: Map<i32, (String, Vec<u8>)>,
    input: alloc::vec::IntoIter<String>,
    allocated: usize,
}
impl Vm<'_, '_, '_> {
    fn array(&mut self, n: i32) -> R<V> {
        let len = n.max(0) as usize;
        self.allocated += len;
        check(self.allocated <= 32768, "array allocation limit")?;
        Ok(Array(vec![Unset; len]))
    }
    fn invoke(&mut self, f: &Code, mut vars: Slots, depth: usize) -> R<Slots> {
        check(depth <= 12, "call depth")?;
        for (n, d) in &f.vars {
            if let Shape::Array(len) = &d.shape {
                let len = eval(len, &vars)?.int()?;
                if let Some(arg) = vars.get(n) {
                    check(
                        matches!(arg,Array(x) if x.len()>=len.max(0) as usize),
                        "short array argument",
                    )?
                } else {
                    let arr = self.array(len)?;
                    vars.insert(n.clone(), arr);
                }
            }
        }
        self.run(f, &f.body, &mut vars, depth)?;
        Ok(vars)
    }
    fn run(&mut self, f: &Code, code: &[Insn], vars: &mut Slots, depth: usize) -> R<()> {
        for ins in code {
            self.fs.step()?;
            match ins {
                SetVar(lhs, rhs) => {
                    let val = eval(rhs, vars)?.cast(f.typeof_(lhs)?)?;
                    match lhs {
                        Name(n) => {
                            vars.insert(n.clone(), val);
                        }
                        At(n, k) => {
                            let i = index(k, vars)?;
                            let Some(Array(a)) = vars.get_mut(n) else {
                                return Err("array not allocated".into());
                            };
                            *a.get_mut(i).ok_or("array bounds")? = val;
                        }
                        _ => return Err("invalid target".into()),
                    }
                }
                Alloc(n, len) => {
                    let a = self.array(eval(len, vars)?.int()?)?;
                    check(vars.insert(n.clone(), a).is_none(), "already allocated")?
                }
                Free(n) => check(vars.remove(n).is_some(), "not allocated")?,
                Call(n, args) => {
                    let sub = *self.symbols.get(n).ok_or("unresolved procedure")?;
                    let mut input = Map::new();
                    for (k, e) in sub.args.iter().zip(args) {
                        let d = sub.decl(k)?;
                        if d.intent != "out" || d.shape != Shape::Scalar {
                            input.insert(k.clone(), eval(e, vars)?);
                        }
                    }
                    let mut output = self.invoke(sub, input, depth + 1)?;
                    for (k, e) in sub.args.iter().zip(args) {
                        if sub.decl(k)?.intent != "in"
                            && let Name(v) = e
                        {
                            vars.insert(v.clone(), output.remove(k).ok_or("undefined output")?);
                        }
                    }
                }
                Repeat(l) => {
                    let mut i = eval(&l.start, vars)?.int()?;
                    let end = eval(&l.end, vars)?.int()?;
                    let step = eval(&l.step, vars)?.int()?;
                    check(step != 0, "zero DO step")?;
                    let count = if step > 0 && i <= end || step < 0 && i >= end {
                        (end as i64 - i as i64) / step as i64 + 1
                    } else {
                        0
                    };
                    check(count <= self.fs.fuel as i64, "loop limit")?;
                    // OpenMP static schedule with private reduction slots. This VM
                    // serializes logical lanes and joins them in lane order.
                    let lanes = if l.reduction.is_some() {
                        self.fs.env.get("OMP_NUM_THREADS").map_or(Ok(1), |s| {
                            s.parse::<i64>().map_err(|_| "bad OMP_NUM_THREADS")
                        })?
                    } else {
                        1
                    };
                    check((1..=64).contains(&lanes), "team limit")?;
                    let mut acc = if let Some(n) = &l.reduction {
                        Some(eval(&Name(n.clone()), vars)?)
                    } else {
                        None
                    };
                    for lane in 0..lanes {
                        if let Some(n) = &l.reduction {
                            vars.insert(n.clone(), I(0).cast(f.decl(n)?.ty)?);
                        }
                        for _ in 0..count / lanes + i64::from(lane < count % lanes) {
                            self.fs.step()?;
                            vars.insert(l.index.clone(), I(i));
                            self.run(f, &l.body, vars, depth)?;
                            i = i.checked_add(step).ok_or("loop overflow")?
                        }
                        if let Some(n) = &l.reduction {
                            acc = Some(
                                acc.ok_or("reduction")?
                                    .binary('+', eval(&Name(n.clone()), vars)?)?,
                            )
                        }
                    }
                    if let (Some(n), Some(v)) = (&l.reduction, acc) {
                        vars.insert(n.clone(), v);
                    }
                    vars.insert(l.index.clone(), I(i));
                }
                Read(names) => {
                    for n in names {
                        let word = self.input.next().ok_or("end of input")?;
                        let x = match f.decl(n)?.ty {
                            Integer => I(word.parse().map_err(|_| "invalid integer")?),
                            Real => F(word.parse().map_err(|_| "invalid real")?),
                            Char(k) => S(word).cast(Char(k))?,
                        };
                        vars.insert(n.clone(), x);
                    }
                }
                Open(u, path, status) => {
                    let S(p) = eval(path, vars)? else {
                        return Err("bad file name".into());
                    };
                    let path = self.fs.path(p.trim_end())?;
                    check(
                        status != "new" || !self.fs.files.contains_key(&path),
                        "file exists",
                    )?;
                    check(
                        !self.units.contains_key(u)
                            && !self.units.values().any(|(x, _)| x == &path),
                        "unit or file already open",
                    )?;
                    self.fs.write(&path, vec![], 0o644)?;
                    self.units.insert(*u, (path, vec![]));
                }
                Write(u, fmt, xs) => {
                    let text = format_line(fmt, xs, vars)?;
                    if let Some((_, buf)) = self.units.get_mut(u) {
                        check(text.len() + buf.len() <= LIMIT, "file limit")?;
                        buf.extend(text.bytes())
                    } else if *u == 6 {
                        self.fs.emit(text.as_bytes())?
                    } else {
                        return Err("unit not open".into());
                    }
                }
                Close(u) => self.close(*u)?,
            }
        }
        Ok(())
    }
    fn close(&mut self, u: i32) -> R<()> {
        let (path, data) = self.units.remove(&u).ok_or("unit not open")?;
        self.fs.write(&path, data, 0o644)
    }
}
pub(super) fn execute(fs: &mut Fs, main: &Code, symbols: Map<String, &Code>) -> R<()> {
    let input = core::str::from_utf8(&fs.stdin)
        .map_err(|_| "expected UTF-8 stdin")?
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect::<Vec<_>>()
        .into_iter();
    let mut vm = Vm {
        fs,
        symbols,
        units: Map::new(),
        input,
        allocated: 0,
    };
    vm.invoke(main, Map::new(), 0)?;
    while let Some(u) = vm.units.keys().next().copied() {
        vm.close(u)?
    }
    Ok(())
}
