//! Dense one- and two-dimensional float64 arrays. Shape mismatch is an
//! error. Never widen a request into an unbounded tensor allocation.
use super::*;
use crate::builtins::arg;
use V::*;
pub(super) const CELLS: usize = MAX / 8 - 128;
// Arrays never hold Python references. They can be released at the last
// alias, even inside a long-running numeric loop. Return the exact original
// charge to the owning VM on its next allocation.
use core::cell::{Cell, Ref, RefCell};
#[derive(Debug)]
pub(crate) struct Buffer {
    pub array: RefCell<Array>,
    cost: usize,
    released: Rc<Cell<usize>>,
}
impl PartialEq for Buffer {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self, other)
    }
}
impl Drop for Buffer {
    fn drop(&mut self) {
        self.released.set(self.released.get() + self.cost)
    }
}
#[derive(Debug)]
pub(crate) struct Array {
    pub(crate) cols: Option<usize>,
    pub data: Vec<f64>,
}
fn length(n: i64) -> R<usize> {
    let n = usize::try_from(n).map_err(|_| "ValueError: negative dimension")?;
    limited(n, CELLS)?;
    Ok(n)
}
impl Array {
    pub fn len(&self) -> usize {
        self.cols.map_or(self.data.len(), |n| self.data.len() / n)
    }
    pub fn values(&self) -> R<Vec<V>> {
        if self.cols.is_some() {
            return Err("NotImplementedError: matrix iterator".into());
        }
        limited(self.data.len(), ITEMS)?;
        Ok(self.data.iter().copied().map(F).collect())
    }
    fn index(&self, k: V) -> R<usize> {
        if self.cols.is_some() {
            return Err("NotImplementedError: matrix indexing".into());
        }
        let n = self.data.len() as i64;
        let i = k.int()?;
        if i < -n || i >= n {
            return Err("IndexError".into());
        }
        Ok((if i < 0 { i + n } else { i }) as usize)
    }
    pub fn at(&self, k: V) -> R<V> {
        Ok(F(self.data[self.index(k)?]))
    }
    pub fn set(&mut self, k: V, value: V) -> R<()> {
        let x = value.num()?;
        if let Slice(a, b, 1) = k {
            let n = self.data.len() as i64;
            let clamp = |i: i64| (if i < 0 { i + n } else { i }).clamp(0, n) as usize;
            let l = clamp(a.unwrap_or(0));
            let r = clamp(b.unwrap_or(n));
            self.data[l..l.max(r)].fill(x);
        } else {
            let i = self.index(k)?;
            self.data[i] = x
        }
        Ok(())
    }
    fn npy(&self) -> R<Vec<u8>> {
        let shape = if let Some(n) = self.cols {
            format!("({}, {n})", self.data.len() / n)
        } else {
            format!("({},)", self.data.len())
        };
        let h = format!("{{'descr': '<f8', 'fortran_order': False, 'shape': {shape}, }}");
        let start = (11 + h.len()).next_multiple_of(64);
        limited(start + self.data.len() * 8, MAX)?;
        let mut out = Vec::with_capacity(start + 8 * self.data.len());
        out.extend_from_slice(b"\x93NUMPY\x01\x00");
        out.extend_from_slice(&((start - 10) as u16).to_le_bytes());
        out.extend_from_slice(h.as_bytes());
        out.resize(start - 1, 32);
        out.push(10);
        for n in &self.data {
            out.extend_from_slice(&n.to_le_bytes())
        }
        Ok(out)
    }
}
// Pairwise reduction keeps accumulated rounding error bounded for long vectors.
fn sum(v: &[f64]) -> f64 {
    if v.len() < 8 {
        return v.iter().sum();
    }
    if v.len() > 128 {
        let n = (v.len() / 2) & !7;
        return sum(&v[..n]) + sum(&v[n..]);
    }
    let mut b = [0.; 8];
    let mut groups = v.chunks_exact(8);
    for row in &mut groups {
        for j in 0..8 {
            b[j] += row[j]
        }
    }
    let mut s = ((b[0] + b[1]) + (b[2] + b[3])) + ((b[4] + b[5]) + (b[6] + b[7]));
    for x in groups.remainder() {
        s += x
    }
    s
}
fn solve(a: &Array, b: &Array) -> R<Vec<f64>> {
    let n = a.cols.ok_or("ValueError: expected square matrix")?;
    if n * n != a.data.len() || b.cols.is_some() || b.data.len() != n {
        return Err("ValueError: incompatible dimensions".into());
    }
    limited(n, 128)?;
    let mut mat = a.data.clone();
    let mut rhs = b.data.clone();
    for k in 0..n {
        let mut p = k;
        for i in k + 1..n {
            if mat[i * n + k].abs() > mat[p * n + k].abs() {
                p = i
            }
        }
        if mat[p * n + k] == 0. {
            return Err("LinAlgError: Singular matrix".into());
        }
        for j in k..n {
            mat.swap(k * n + j, p * n + j)
        }
        rhs.swap(p, k);
        for i in k + 1..n {
            let r = mat[i * n + k] / mat[k * n + k];
            for j in k + 1..n {
                mat[i * n + j] -= r * mat[k * n + j]
            }
            rhs[i] -= r * rhs[k]
        }
    }
    for i in (0..n).rev() {
        for j in i + 1..n {
            rhs[i] -= mat[i * n + j] * rhs[j]
        }
        rhs[i] /= mat[i * n + i]
    }
    Ok(rhs)
}
impl Vm<'_> {
    pub fn array<'v>(&self, x: &'v V) -> Option<Ref<'v, Array>> {
        if let Numeric(a) = x {
            Some(a.array.borrow())
        } else {
            None
        }
    }
    pub(crate) fn dense(&mut self, cols: Option<usize>, v: Vec<f64>) -> R<V> {
        limited(v.len(), CELLS)?;
        let cost = v.capacity() * 8 + 128 + 2 * core::mem::size_of::<V>();
        self.charge(cost)?;
        Ok(Numeric(Rc::new(Buffer {
            array: RefCell::new(Array { cols, data: v }),
            cost,
            released: self.reclaimed.clone(),
        })))
    }
    fn arr<'v>(&self, x: &'v V) -> R<Ref<'v, Array>> {
        self.array(x).ok_or("TypeError: expected ndarray".into())
    }
    pub fn array_bin(&mut self, op: &str, x: &V, y: &V) -> R<V> {
        let a = self.array(x);
        let b = self.array(y);
        if let (Some(a), Some(b)) = (&a, &b)
            && (a.cols != b.cols || a.data.len() != b.data.len())
        {
            return Err("ValueError: shape mismatch".into());
        }
        let arr = a.as_ref().or(b.as_ref()).ok_or("TypeError")?;
        let l = if a.is_none() { x.num()? } else { 0. };
        let r = if b.is_none() { y.num()? } else { 0. };
        // An iterator over Result values hides its length from collect.
        // Allocate once for the exact shape, including on bump allocators.
        let mut data = Vec::with_capacity(arr.data.len());
        for j in 0..arr.data.len() {
            let p = a.as_ref().map_or(l, |a| a.data[j]);
            let q = b.as_ref().map_or(r, |b| b.data[j]);
            data.push(match op {
                "+" => p + q,
                "-" => p - q,
                "*" => p * q,
                "/" => p / q,
                "**" => libm::pow(p, q),
                "min" => p.min(q),
                "max" => p.max(q),
                _ => return Err("NotImplementedError: array operator".into()),
            });
        }
        self.dense(arr.cols, data)
    }
    fn least_squares(&mut self, args: &[V], kw: &Kw) -> R<V> {
        if args.len() > 3 || (args.len() == 3 && !kw.is_empty()) {
            return Err("TypeError: lstsq arguments".into());
        }
        let cutoff = match kw.get("rcond").or_else(|| args.get(2)) {
            None | Some(Nil) => None,
            Some(v) => Some(v.num()?),
        };
        let a = self.arr(arg(args, 0)?)?;
        let n = a.cols.ok_or("LinAlgError: expected matrix")?;
        let b = self.arr(arg(args, 1)?)?;
        if b.cols.is_some() {
            return Err("NotImplementedError: lstsq requires a vector right side".into());
        }
        let scratch = (a.data.len() * 2 + b.data.len() + n.min(b.len()).pow(2)) * 8;
        self.charge(scratch)?;
        let a = &self.arr(&args[0])?.data.clone();
        let b = &self.arr(&args[1])?.data.clone();
        let fit = least_squares::fit(a, n, b, cutoff, || self.tick())?;
        let x = self.dense(None, fit.x)?;
        let residuals = self.dense(None, fit.residuals)?;
        let s = self.dense(None, fit.singular)?;
        self.alloc(Object::Seq('(', vec![x, residuals, I(fit.rank as i64), s]))
    }
    fn array_dot(&mut self, x: &V, y: &V) -> R<V> {
        let (a, b) = (self.arr(x)?, self.arr(y)?);
        if b.cols.is_some() {
            return Err("NotImplementedError: dot requires a vector right side".into());
        }
        let width = a.cols.unwrap_or(a.len());
        if width != b.len() {
            return Err("ValueError: shapes not aligned".into());
        }
        if a.cols.is_none() {
            return Ok(F(least_squares::dot(&a.data, &b.data)));
        }
        let data = a
            .data
            .chunks_exact(width)
            .map(|r| least_squares::dot(r, &b.data))
            .collect();
        self.dense(None, data)
    }
    pub fn numpy(&mut self, n: &str, args: Vec<V>, kw: Kw) -> R<V> {
        let x = arg(&args, 0)?;
        if let Obj(i) = x
            && let Object::Picture(pic) = &self.arena[*i]
            && matches!(n, "numpy.array" | "numpy.asarray")
            && args.len() == 1
            && kw.is_empty()
        {
            return self.alloc(Object::Grid(crate::grid::Tensor::Pixels(pic.clone())));
        }
        if self.tensor(x).is_some() {
            return self.grid_call(n, &args, &kw);
        }
        for (k, v) in &kw {
            match (k.as_str(), n) {
                ("dtype", "numpy.array" | "numpy.empty" | "numpy.zeros") if matches!(v,Builtin(s)if s=="float"||s=="numpy.float64") =>
                    {}
                ("allow_pickle", "numpy.load" | "numpy.save") if *v == B(false) => {}
                ("ord", "numpy.linalg.norm") | ("rcond", "numpy.linalg.lstsq") => {}
                _ => return Err(format!("NotImplementedError: {n} keyword {k}").into()),
            }
        }
        match n {
            "numpy.array" | "numpy.asarray" => {
                let rows = self.items(x)?;
                let mut data = Vec::with_capacity(rows.len());
                let mut cols = None;
                if matches!(rows.first(), Some(Obj(_))) {
                    for r in rows {
                        let vals = self.items(&r)?;
                        if vals.is_empty() || cols.is_some_and(|c| c != vals.len()) {
                            return Err("ValueError: ragged matrix".into());
                        }
                        cols = Some(vals.len());
                        limited(data.len() + vals.len(), CELLS)?;
                        for v in vals {
                            data.push(v.num()?)
                        }
                    }
                } else {
                    for v in rows {
                        data.push(v.num()?)
                    }
                }
                self.dense(cols, data)
            }
            "numpy.empty" | "numpy.zeros" | "numpy.ones" => self.dense(
                None,
                vec![if n == "numpy.ones" { 1. } else { 0. }; length(x.int()?)?],
            ),
            "numpy.eye" => {
                let m = length(x.int()?)?;
                if m == 0 {
                    return Err("NotImplementedError: empty matrix".into());
                }
                limited(m * m, CELLS)?;
                let mut d = vec![0.; m * m];
                for i in 0..m {
                    d[i * m + i] = 1.
                }
                self.dense(Some(m), d)
            }
            "numpy.sum" => Ok(F(sum(&self.arr(x)?.data))),
            "numpy.min" | "numpy.max" | "numpy.mean" => {
                let v = &self.arr(x)?.data;
                if v.is_empty() {
                    return Err("ValueError: empty array".into());
                }
                Ok(F(match n {
                    "numpy.mean" => sum(v) / v.len() as f64,
                    "numpy.min" => v.iter().copied().fold(f64::INFINITY, f64::min),
                    _ => v.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                }))
            }
            "numpy.minimum" | "numpy.maximum" => self.array_bin(
                if n.ends_with("minimum") { "min" } else { "max" },
                x,
                arg(&args, 1)?,
            ),
            "numpy.log" | "numpy.exp" | "numpy.sqrt" => {
                let f = match n {
                    "numpy.log" => libm::log,
                    "numpy.exp" => libm::exp,
                    _ => libm::sqrt,
                };
                if let Some(a) = self.array(x) {
                    self.dense(a.cols, a.data.iter().copied().map(f).collect())
                } else {
                    Ok(F(f(x.num()?)))
                }
            }
            "numpy.float64" => Ok(F(x.num()?)),
            "numpy.isfinite" => Ok(B(x.num()?.is_finite())),
            "numpy.linalg.lstsq" => self.least_squares(&args, &kw),
            "numpy.dot" if args.len() == 2 => self.array_dot(x, &args[1]),
            "numpy.zeros_like" | "numpy.ones_like" if args.len() == 1 => {
                let a = self.arr(x)?;
                self.dense(
                    a.cols,
                    vec![if n == "numpy.ones_like" { 1. } else { 0. }; a.data.len()],
                )
            }
            "numpy.copy" if args.len() == 1 => {
                let a = self.arr(x)?;
                self.dense(a.cols, a.data.clone())
            }
            "numpy.tolist" if args.len() == 1 => {
                let a = self.arr(x)?;
                limited(a.data.len(), ITEMS)?;
                if let Some(width) = a.cols {
                    let rows = a
                        .data
                        .chunks_exact(width)
                        .map(|r| r.iter().copied().map(F).collect::<Vec<_>>())
                        .collect::<Vec<_>>();
                    let out = rows
                        .into_iter()
                        .map(|r| self.list(r))
                        .collect::<R<Vec<_>>>()?;
                    self.list(out)
                } else {
                    self.list(a.values()?)
                }
            }
            "numpy.linalg.solve" if args.len() == 2 => {
                self.dense(None, solve(&*self.arr(x)?, &*self.arr(arg(&args, 1)?)?)?)
            }
            "numpy.linalg.norm" => {
                let arr = self.arr(x)?;
                let v = &arr.data;
                if let Some(ord) = kw.get("ord").or_else(|| args.get(1)) {
                    if ord.num()? != f64::INFINITY || arr.cols.is_some() {
                        return Err("NotImplementedError: norm order".into());
                    }
                    Ok(F(v.iter().fold(0.0_f64, |s, x| s.max(x.abs()))))
                } else {
                    Ok(F(libm::sqrt(v.iter().map(|x| x * x).sum())))
                }
            }
            "numpy.load" if args.len() == 1 => {
                let p = self.fs.path(x.filename()?)?;
                let (cols, data) = npy::load(self.fs.read(&p)?)?;
                self.dense(cols, data)
            }
            "numpy.savetxt" if args.len() == 2 => {
                let p = self.fs.path(x.filename()?)?;
                if p.ends_with(".gz") {
                    return Err("NotImplementedError: compressed text".into());
                }
                let a = self.arr(&args[1])?;
                let mut out = Vec::new();
                for row in a.data.chunks_exact(a.cols.unwrap_or(1)) {
                    for (i, &v) in row.iter().enumerate() {
                        if i != 0 {
                            push(&mut out, b" ")?
                        }
                        if v.is_nan() {
                            push(&mut out, b"nan")?
                        } else {
                            push(&mut out, self.format(&F(v), ".18e")?.as_bytes())?
                        }
                    }
                    push(&mut out, b"\n")?;
                }
                self.fs.write(&p, &out, 0, true)?;
                Ok(Nil)
            }
            "numpy.save" if args.len() == 2 => {
                let mut p = self.fs.path(x.filename()?)?;
                if !p.ends_with(".npy") {
                    p += ".npy"
                }
                let buf = self.arr(arg(&args, 1)?)?.npy()?;
                self.fs.write(&p, &buf, 0, true)?;
                Ok(Nil)
            }
            _ => Err(format!("NotImplementedError: {n}").into()),
        }
    }
}
