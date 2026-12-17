//! Dense one- and two-dimensional float64 arrays. Shape mismatch is an
//! error. Never widen a request into an unbounded tensor allocation.
use super::*;
use crate::builtins::arg;
use V::*;
const CELLS: usize = MAX / 8 - 128;
pub(crate) struct Array {
    cols: Option<usize>,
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
    pub fn array(&self, x: &V) -> Option<&Array> {
        if let Obj(i) = x
            && let Object::Array(a) = &self.arena[*i]
        {
            Some(a)
        } else {
            None
        }
    }
    fn dense(&mut self, cols: Option<usize>, v: Vec<f64>) -> R<V> {
        limited(v.len(), CELLS)?;
        self.charge(v.len() * 8)?;
        self.alloc(Object::Array(Array { cols, data: v }))
    }
    fn arr(&self, x: &V) -> R<&Array> {
        self.array(x).ok_or("TypeError: expected ndarray".into())
    }
    pub fn array_bin(&mut self, op: &str, x: &V, y: &V) -> R<V> {
        let a = self.array(x);
        let b = self.array(y);
        if let (Some(a), Some(b)) = (a, b)
            && (a.cols != b.cols || a.data.len() != b.data.len())
        {
            return Err("ValueError: shape mismatch".into());
        }
        let arr = a.or(b).ok_or("TypeError")?;
        let l = if a.is_none() { x.num()? } else { 0. };
        let r = if b.is_none() { y.num()? } else { 0. };
        // An iterator over Result values hides its length from collect.
        // Allocate once for the exact shape, including on bump allocators.
        let mut data = Vec::with_capacity(arr.data.len());
        for j in 0..arr.data.len() {
            let p = a.map_or(l, |a| a.data[j]);
            let q = b.map_or(r, |b| b.data[j]);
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
                ("ord", "numpy.linalg.norm") => {}
                _ => return Err(format!("NotImplementedError: {n} keyword {k}")),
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
            "numpy.linalg.solve" => {
                self.dense(None, solve(self.arr(x)?, self.arr(arg(&args, 1)?)?)?)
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
            "numpy.save" => {
                let mut p = self.fs.path(x.filename()?)?;
                if !p.ends_with(".npy") {
                    p += ".npy"
                }
                let buf = self.arr(arg(&args, 1)?)?.npy()?;
                self.fs.write(&p, &buf, 0, true)?;
                Ok(Nil)
            }
            _ => Err(format!("NotImplementedError: {n}")),
        }
    }
}
