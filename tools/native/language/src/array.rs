//! Dense one- and two-dimensional arrays. Numeric kernels preserve the input
//! dtype until the operation requires a floating point projection.
use super::*;
use crate::builtins::arg;
use V::*;
#[cfg(any(test, all(target_arch = "x86_64", not(target_feature = "sse2"))))]
mod soft;
mod view;
use view::Floats;
pub(crate) use view::{Kind, Values, View};
pub(super) const CELLS: usize = MAX / 8 - 128;
pub(crate) struct Array<'a> {
    pub(crate) cols: Option<usize>,
    pub(crate) data: Floats<'a>,
}
impl V {
    pub(crate) fn python_number(self) -> V {
        match self {
            Npi(i) => I(i),
            Npf(f) => F(f),
            x => x,
        }
    }
}
fn length(n: i64) -> R<usize> {
    let n = usize::try_from(n).map_err(|_| "ValueError: negative dimension")?;
    limited(n, CELLS)?;
    Ok(n)
}
impl Array<'_> {
    pub fn len(&self) -> usize {
        self.cols.map_or(self.data.len(), |n| self.data.len() / n)
    }
}
impl View {
    fn npy(&self) -> R<Vec<u8>> {
        let shape = match self.cols {
            Some(n) => format!("({}, {n})", self.len()),
            None => format!("({},)", self.len()),
        };
        let (desc, width) = match self.kind() {
            Kind::Float => ("<f8", 8),
            Kind::Int => ("<i8", 8),
            Kind::Bool => ("|b1", 1),
            Kind::Byte => ("|u1", 1),
        };
        let h = format!("{{'descr': '{desc}', 'fortran_order': False, 'shape': {shape}, }}");
        let start = (11 + h.len()).next_multiple_of(64);
        limited(start + self.size() * width, MAX)?;
        let mut out = Vec::with_capacity(start + self.size() * width);
        out.extend_from_slice(b"\x93NUMPY\x01\x00");
        out.extend_from_slice(&((start - 10) as u16).to_le_bytes());
        out.extend_from_slice(h.as_bytes());
        out.resize(start - 1, 32);
        out.push(10);
        self.chunk_bytes(|b| out.extend_from_slice(b));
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
    let mut mat = a.data.to_vec();
    let mut rhs = b.data.to_vec();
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
// Infer at most one unknown dimension before constructing a view. No
// division by zero or implicit partial last row is allowed.
fn reshape_dims(size: usize, dims: &[V]) -> R<(usize, Option<usize>)> {
    let bad = "ValueError: cannot reshape array";
    if dims.is_empty() {
        return Err("TypeError: shape is required".into());
    }
    if dims.len() > 2 {
        return Err("NotImplementedError: at most two dimensions".into());
    }
    let mut result = [1usize; 2];
    let mut infer = None;
    for (i, d) in dims.iter().enumerate() {
        let n = d.int()?;
        if n == -1 {
            if infer.replace(i).is_some() {
                return Err("ValueError: multiple unknown dimensions".into());
            }
        } else {
            result[i] = usize::try_from(n).map_err(|_| bad)?;
        }
    }
    if let Some(i) = infer {
        result[i] = size.checked_div(result[1 - i]).ok_or(bad)?;
    }
    if result[0].checked_mul(result[1]) != Some(size) {
        return Err(bad.into());
    }
    if result[1] == 0 {
        return Err("NotImplementedError: zero-width matrix".into());
    }
    Ok((result[0], (dims.len() == 2).then_some(result[1])))
}

impl Vm<'_> {
    pub fn array<'v>(&self, x: &'v V) -> Option<Array<'v>> {
        if let Numeric(a) = x {
            Some(a.floats())
        } else {
            None
        }
    }
    pub(crate) fn dense(&mut self, cols: Option<usize>, v: Vec<f64>) -> R<V> {
        self.dense_values(cols, Values::Float(v))
    }
    fn arr<'v>(&self, x: &'v V) -> R<Array<'v>> {
        self.array(x).ok_or("TypeError: expected ndarray".into())
    }
    pub fn array_shape(&mut self, dims: Vec<usize>) -> R<V> {
        self.alloc(Object::Seq(
            '(',
            dims.into_iter().map(|n| I(n as i64)).collect(),
        ))
    }
    pub fn reshape(&mut self, x: &V, args: &[V], kw: &Kw) -> R<V> {
        for (k, v) in kw {
            if k != "order" || v.string()? != "C" {
                return Err("NotImplementedError: reshape supports C order".into());
            }
        }
        let values;
        let dims = if let [v @ Obj(_)] = args {
            values = self.items(v)?;
            &values[..]
        } else {
            args
        };
        let size = match x {
            Numeric(a) => a.size(),
            _ => match self.tensor(x) {
                Some(grid::Tensor::Pixels(p)) => p.data.len(),
                Some(grid::Tensor::ByteRows(data, _)) => data.len(),
                _ => return Err("NotImplementedError: reshape storage".into()),
            },
        };
        let (rows, cols) = reshape_dims(size, dims)?;
        match x {
            Numeric(a) => Ok(a.reshape(rows, cols)),
            _ => {
                let width = cols.ok_or("NotImplementedError: flat image view")?;
                let data = match self.tensor(x) {
                    Some(grid::Tensor::Pixels(p)) => p.data.clone(),
                    Some(grid::Tensor::ByteRows(data, _)) => data.clone(),
                    _ => unreachable!(),
                };
                self.alloc(Object::Grid(grid::Tensor::ByteRows(data, width)))
            }
        }
    }
    fn to_list(&mut self, a: &View) -> R<V> {
        limited(a.size(), ITEMS)?;
        let mut output = Vec::with_capacity(a.len());
        for i in 0..a.len() {
            if let Some(w) = a.cols {
                output
                    .push(self.list((0..w).map(|j| a.value(i * w + j).python_number()).collect())?)
            } else {
                output.push(a.value(i).python_number())
            }
        }
        self.list(output)
    }
    pub fn array_bin(&mut self, op: &str, x: &V, y: &V) -> R<V> {
        let a = self.array(x);
        let b = self.array(y);
        // Resolve broadcasting and the operator once per array. The
        // iterators have exact lengths and never mutate a shared view.
        enum Inputs<'a> {
            Pair(&'a [f64], &'a [f64]),
            Left(f64, &'a [f64]),
            Right(&'a [f64], f64),
        }
        impl Inputs<'_> {
            fn map(self, f: impl Fn(f64, f64) -> f64) -> Vec<f64> {
                match self {
                    Self::Pair(a, b) => a.iter().zip(b).map(|(&x, &y)| f(x, y)).collect(),
                    Self::Left(x, b) => b.iter().map(|&y| f(x, y)).collect(),
                    Self::Right(a, y) => a.iter().map(|&x| f(x, y)).collect(),
                }
            }
        }
        let (arr, input) = match (&a, &b) {
            (Some(a), Some(b)) => {
                if a.cols != b.cols || a.data.len() != b.data.len() {
                    return Err("ValueError: shape mismatch".into());
                }
                (a, Inputs::Pair(&a.data, &b.data))
            }
            (None, Some(b)) => (b, Inputs::Left(x.num()?, &b.data)),
            (Some(a), None) => (a, Inputs::Right(&a.data, y.num()?)),
            (None, None) => return Err("TypeError".into()),
        };
        #[cfg(all(target_arch = "x86_64", not(target_feature = "sse2")))]
        use soft::{product, sum as plus};
        #[cfg(not(all(target_arch = "x86_64", not(target_feature = "sse2"))))]
        let product = |x: f64, y: f64| x * y;
        #[cfg(not(all(target_arch = "x86_64", not(target_feature = "sse2"))))]
        let plus = |x: f64, y: f64| x + y;
        let data = match op {
            "+" => input.map(plus),
            "-" => input.map(|x, y| plus(x, -y)),
            "*" => input.map(product),
            #[cfg(all(target_arch = "x86_64", not(target_feature = "sse2")))]
            "/" => match input {
                Inputs::Right(a, y) => a.iter().copied().map(soft::divide_by(y)).collect(),
                other => other.map(|x, y| x / y),
            },
            #[cfg(not(all(target_arch = "x86_64", not(target_feature = "sse2"))))]
            "/" => input.map(|x, y| x / y),
            // libm uses one multiply for exponent two. Reassociating
            // higher powers can change the last bit of a gradient.
            "**" if matches!(input, Inputs::Right(_, 2.)) => input.map(|x, _| product(x, x)),
            #[cfg(all(target_arch = "x86_64", not(target_feature = "sse2")))]
            "**" => match input {
                Inputs::Right(a, y) if (3.0..=8.0).contains(&y) && y == y as u32 as f64 => {
                    let n = y as u32;
                    a.iter().map(|&x| soft::small_power(x, n)).collect()
                }
                other => other.map(libm::pow),
            },
            #[cfg(not(all(target_arch = "x86_64", not(target_feature = "sse2"))))]
            "**" => input.map(libm::pow),
            "min" => input.map(f64::min),
            "max" => input.map(f64::max),
            _ if arr.data.is_empty() => Vec::new(),
            _ => return Err("NotImplementedError: array operator".into()),
        };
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
        let fit = least_squares::fit(&a.data, n, &b.data, cutoff, || self.tick())?;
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
        let operation = matches!(n, "numpy.sum" | "numpy.min" | "numpy.max" | "numpy.mean");
        if n == "numpy.reshape" || operation {
            let converted;
            let target = if matches!(x, Numeric(_)) || self.tensor(x).is_some() {
                x
            } else {
                converted = self.list_array(x, None)?;
                &converted
            };
            if n == "numpy.reshape" {
                if args.len() != 2 {
                    return Err("TypeError: reshape requires an array and shape".into());
                }
                return self.reshape(target, &args[1..], &kw);
            }
            if args.len() > 2 || (args.len() == 2 && kw.contains_key("axis")) {
                return Err("TypeError: reduction arguments".into());
            }
            if kw.keys().any(|k| k != "axis") {
                return Err("NotImplementedError: reduction keyword".into());
            }
            let axis = args
                .get(1)
                .or_else(|| kw.get("axis"))
                .filter(|v| **v != Nil)
                .map(V::int)
                .transpose()?;
            if let Numeric(v) = target {
                return v.reduce(self, n, axis);
            }
            if n == "numpy.sum" {
                return self.grid_sum(target, axis);
            }
            return Err("NotImplementedError: grid reduction".into());
        }
        if n == "numpy.unique"
            && args.len() == 1
            && kw.len() == 2
            && kw.get("axis") == Some(&I(0))
            && kw.get("return_counts") == Some(&B(true))
        {
            return match x {
                Numeric(a) => a.unique_rows(self),
                _ => self.unique_bytes(x),
            };
        }
        if self.tensor(x).is_some() {
            return self.grid_call(n, &args, &kw);
        }
        if matches!(n, "numpy.array" | "numpy.asarray") {
            if args.len() != 1 || kw.keys().any(|k| k != "dtype") {
                return Err("NotImplementedError: array arguments".into());
            }
            let dtype = kw
                .get("dtype")
                .filter(|v| **v != Nil)
                .map(Kind::parse)
                .transpose()?;
            if n == "numpy.asarray"
                && let Numeric(a) = x
                && dtype.is_none_or(|k| k == a.kind())
            {
                return Ok(x.clone());
            }
            return self.list_array(x, dtype);
        }
        for (k, v) in &kw {
            match (k.as_str(), n) {
                ("dtype", "numpy.empty" | "numpy.zeros" | "numpy.ones") => {}
                ("allow_pickle", "numpy.load" | "numpy.save") if *v == B(false) => {}
                ("ord", "numpy.linalg.norm") | ("rcond", "numpy.linalg.lstsq") => {}
                _ => return Err(format!("NotImplementedError: {n} keyword {k}").into()),
            }
        }
        match n {
            "numpy.empty" | "numpy.zeros" | "numpy.ones" if args.len() == 1 => {
                let kind = kw
                    .get("dtype")
                    .map(Kind::parse)
                    .transpose()?
                    .unwrap_or(Kind::Float);
                self.dense_values(
                    None,
                    Values::filled(kind, length(x.int()?)?, i64::from(n == "numpy.ones"))?,
                )
            }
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
            "numpy.float64" => Ok(Npf(x.num()?)),
            "numpy.int64" => Ok(Npi(x.int()?)),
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
                self.dense(a.cols, a.data.to_vec())
            }
            "numpy.tolist" if args.len() == 1 => {
                let Numeric(a) = x else {
                    return Err("TypeError: expected ndarray".into());
                };
                self.to_list(a)
            }
            "numpy.linalg.solve" if args.len() == 2 => {
                self.dense(None, solve(&self.arr(x)?, &self.arr(arg(&args, 1)?)?)?)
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
                let Numeric(v) = arg(&args, 1)? else {
                    return Err("TypeError: expected ndarray".into());
                };
                let buf = v.npy()?;
                self.fs.write(&p, &buf, 0, true)?;
                Ok(Nil)
            }
            _ => Err(format!("NotImplementedError: {n}").into()),
        }
    }
}
