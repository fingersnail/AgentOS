//! Integer axes, strided channel views and packed boolean arrays. Keep
//! separable broadcast sums lazy until compared. A boolean selection only
//! needs a pair of bitmaps until its reduction.
use super::*;
use crate::builtins::{arg, idx};
use crate::picture::Picture;
use Object::{Grid, Seq};
use Tensor::*;
use V::*;

#[derive(Clone)]
pub(crate) enum Tensor {
    Pixels(Picture),
    ByteRows(Rc<[u8]>, usize),
    Channel(Picture, usize),
    Axis(Rc<[i64]>, bool),
    Outer(Rc<[i64]>, Rc<[i64]>),
    Mask(usize, usize, Rc<[u64]>),
    Selected(Rc<[u64]>, Rc<[u64]>),
    Vector(Vec<V>),
    Row(Vec<u8>),
}
const BAD: &str = "NotImplementedError: array shape or operation";
enum Reduction {
    Scalar(i64),
    Axis(Vec<V>),
}
impl Tensor {
    pub(crate) fn shape(&self) -> R<Vec<usize>> {
        Ok(match self {
            Pixels(p) if p.mode == "L" => vec![p.height, p.width],
            Pixels(p) => vec![p.height, p.width, p.mode.len()],
            ByteRows(p, w) => vec![p.len() / w, *w],
            Channel(p, _) => vec![p.height, p.width],
            Axis(a, true) => vec![a.len(), 1],
            Axis(a, false) => vec![1, a.len()],
            Outer(a, b) => vec![a.len(), b.len()],
            Mask(h, w, _) => vec![*h, *w],
            Vector(v) => vec![v.len()],
            Row(v) => vec![v.len()],
            Selected(_, m) => vec![m.iter().map(|x| x.count_ones() as usize).sum()],
        })
    }
    pub fn display(&self) -> R<String> {
        let Row(bytes) = self else {
            return Err(BAD.into());
        };
        let width = bytes.iter().max().ok_or(BAD)?.to_string().len();
        Ok(format!(
            "[{}]",
            bytes
                .iter()
                .map(|b| format!("{b:width$}"))
                .collect::<Vec<_>>()
                .join(" ")
        ))
    }
    pub fn items(&self) -> R<Vec<V>> {
        match self {
            Row(bytes) => Ok(bytes.iter().map(|b| I(*b as i64)).collect()),
            Vector(a) => Ok(a.clone()),
            _ => Err(BAD.into()),
        }
    }
    fn sum(&self, axis: Option<i64>) -> R<Reduction> {
        match (self, axis) {
            (Selected(x, y), None) => Ok(Reduction::Scalar(
                x.iter()
                    .zip(y.iter())
                    .map(|(l, r)| (l & r).count_ones() as i64)
                    .sum(),
            )),
            (Mask(_, _, x), None) => Ok(Reduction::Scalar(
                x.iter().map(|l| l.count_ones() as i64).sum(),
            )),
            (Mask(h, w, x), Some(a @ (0 | 1))) => {
                let mut sums = vec![0; if a == 0 { *w } else { *h }];
                for (j, word) in x.iter().enumerate() {
                    let mut word = *word;
                    while word != 0 {
                        let i = 64 * j + word.trailing_zeros() as usize;
                        sums[if a == 0 { i % w } else { i / w }] += 1;
                        word &= word - 1
                    }
                }
                Ok(Reduction::Axis(sums.into_iter().map(I).collect()))
            }
            (Axis(v, _), None) => Ok(Reduction::Scalar(
                v.iter().copied().fold(0, i64::wrapping_add),
            )),
            (Vector(a), None) => {
                let mut v = 0i64;
                for x in a {
                    v = v.wrapping_add(x.int()?)
                }
                Ok(Reduction::Scalar(v))
            }
            _ => Err(BAD.into()),
        }
    }
}
fn integers(a: &[V]) -> R<Vec<i64>> {
    a.iter().map(V::int).collect()
}
impl Vm<'_> {
    pub fn tensor(&self, v: &V) -> Option<&Tensor> {
        if let Obj(i) = v
            && let Grid(g) = &self.arena[*i]
        {
            Some(g)
        } else {
            None
        }
    }
    pub fn vector(&mut self, v: Vec<V>) -> R<V> {
        limited(v.len(), ITEMS)?;
        self.charge(v.len() * core::mem::size_of::<V>())?;
        self.alloc(Grid(Vector(v)))
    }
    pub fn grid_sum(&mut self, x: &V, axis: Option<i64>) -> R<V> {
        let g = self.tensor(x).ok_or(BAD)?;
        let rank = g.shape()?.len() as i64;
        let axis = match axis {
            Some(a) if a < -rank || a >= rank => return Err("AxisError: axis out of bounds".into()),
            Some(a) if rank > 1 => Some(a.rem_euclid(rank)),
            _ => None,
        };
        match g.sum(axis)? {
            Reduction::Axis(v) => self.vector(v),
            Reduction::Scalar(x) => Ok(Npi(x)),
        }
    }
    pub fn grid_attr(&mut self, i: usize, n: &str) -> R<V> {
        let Grid(g) = &self.arena[i] else {
            unreachable!()
        };
        match n {
            "shape" => self.array_shape(g.shape()?),
            "dtype" => Ok(Dtype(match g {
                Pixels(_) | ByteRows(..) | Row(_) | Channel(..) => array::Kind::Byte,
                Mask(..) | Selected(..) => array::Kind::Bool,
                Vector(v) if matches!(v.first(), Some(Obj(_))) => array::Kind::Byte,
                _ => array::Kind::Int,
            })),
            "ndim" => Ok(I(g.shape()?.len() as i64)),
            "size" => Ok(I(g.shape()?.iter().product::<usize>() as i64)),
            "reshape" | "sum" | "tolist" => Ok(Method(Box::new(Obj(i)), n.into())),
            _ => Err(format!("AttributeError: ndarray.{n}").into()),
        }
    }
    pub fn ogrid(&mut self, key: V) -> R<V> {
        let tuple = matches!(key,Obj(i) if matches!(self.arena[i],Seq('(',_)));
        let keys = if tuple { self.items(&key)? } else { vec![key] };
        if keys.is_empty() || keys.len() > 2 {
            return Err(BAD.into());
        }
        let pair = keys.len() == 2;
        let mut axes = vec![];
        for k in keys {
            let Slice(start, stop, step) = k else {
                return Err("AttributeError: expected a slice".into());
            };
            let step = step.unwrap_or(1);
            if step == 0 {
                return Err("ZeroDivisionError: division by zero".into());
            }
            let start = start.unwrap_or(0);
            let stop = stop.ok_or("AttributeError: missing slice stop")?;
            // Work in i128 until both the requested size and the sign of
            // the interval have been checked. Never materialize a mesh.
            let diff = (stop as i128 - start as i128) * (step.signum() as i128);
            let count = (diff.max(0) as u128).div_ceil(step.unsigned_abs() as u128);
            if count > 4096 {
                return Err("MemoryError: grid axis".into());
            }
            let n = count as usize;
            let values = (0..n)
                .map(|i| (start as i128 + i as i128 * step as i128) as i64)
                .collect::<Vec<_>>();
            let axis = if pair {
                self.charge(n * 8)?;
                self.alloc(Grid(Axis(values.into(), axes.is_empty())))?
            } else {
                self.dense_values(None, array::Values::Int(values))?
            };
            if !tuple {
                return Ok(axis);
            }
            axes.push(axis);
        }
        self.alloc(Seq('(', axes))
    }
    pub fn grid_get(&mut self, i: usize, key: V) -> R<V> {
        let Grid(g) = &self.arena[i] else {
            unreachable!()
        };
        match g {
            Pixels(p) => {
                let keys = self.items(&key)?;
                let [
                    Slice(None, None, None | Some(1)),
                    Slice(None, None, None | Some(1)),
                    ch,
                ] = keys.as_slice()
                else {
                    return Err(BAD.into());
                };
                if p.mode == "L" {
                    return Err(BAD.into());
                }
                let c = idx(ch.int()?, p.mode.len())?;
                self.alloc(Grid(Channel(p.clone(), c)))
            }
            Mask(h, w, x) => {
                if let Some(Mask(h2, w2, y)) = self.tensor(&key)
                    && h == h2
                    && w == w2
                {
                    self.alloc(Grid(Selected(x.clone(), y.clone())))
                } else {
                    Err(BAD.into())
                }
            }
            Vector(v) => {
                let n = v.len();
                if let Slice(a, b, None | Some(1)) = key {
                    let norm = |i: i64| {
                        if i < 0 {
                            (i + n as i64).max(0) as usize
                        } else {
                            n.min(i as usize)
                        }
                    };
                    let start = norm(a.unwrap_or(0));
                    let end = norm(b.unwrap_or(n as i64)).max(start);
                    return self.vector(v[start..end].to_vec());
                }
                if let Some(Vector(indices)) = self.tensor(&key) {
                    let mut sorted = vec![];
                    for index in indices {
                        sorted.push(v[idx(index.int()?, n)?].clone())
                    }
                    return self.vector(sorted);
                }
                Ok(v[idx(key.int()?, v.len())?].clone())
            }
            Row(r) => Ok(I(r[idx(key.int()?, r.len())?] as i64)),
            _ => Err(BAD.into()),
        }
    }
    pub fn unique_bytes(&mut self, x: &V) -> R<V> {
        let g = self.tensor(x).ok_or(BAD)?;
        let ByteRows(bytes, width) = g else {
            return Err(BAD.into());
        };
        let bytes = bytes.clone();
        let width = *width;
        let mut seen = BTreeMap::new();
        for (i, row) in bytes.chunks_exact(width).enumerate() {
            if i % 1024 == 0 {
                self.tick()?
            }
            *seen.entry(row).or_insert(0i64) += 1;
            limited(seen.len(), ITEMS)?
        }
        let mut rows = vec![];
        let mut counts = vec![];
        for (k, v) in seen {
            rows.push(self.alloc(Grid(Row(k.to_vec())))?);
            counts.push(I(v))
        }
        let pair = vec![self.vector(rows)?, self.vector(counts)?];
        self.alloc(Seq('(', pair))
    }
    pub fn grid_call(&mut self, n: &str, a: &[V], kw: &Kw) -> R<V> {
        let Some(g) = self.tensor(arg(a, 0)?) else {
            return Err(BAD.into());
        };
        match n {
            "numpy.argsort" if a.len() == 1 && kw.is_empty() => {
                let Vector(v) = g else { return Err(BAD.into()) };
                let vals = integers(v)?;
                let mut order = (0..vals.len()).collect::<Vec<_>>();
                order.sort_by_key(|j| vals[*j]);
                self.vector(order.into_iter().map(|j| I(j as i64)).collect())
            }
            "numpy.tolist" if a.len() == 1 && kw.is_empty() => {
                if let Axis(v, vertical) = g {
                    let v = v.clone();
                    let rows = if *vertical {
                        v.iter()
                            .map(|&x| self.list(vec![I(x)]))
                            .collect::<R<Vec<_>>>()?
                    } else {
                        vec![self.list(v.iter().copied().map(I).collect())?]
                    };
                    return self.list(rows);
                }
                self.list(g.items()?)
            }
            _ => Err(format!("NotImplementedError: {n} on integer grid").into()),
        }
    }
    pub fn grid_bin(&mut self, op: &str, x: &V, y: &V) -> R<V> {
        let l = self.tensor(x);
        let r = self.tensor(y);
        let (h, w) = match (l, r) {
            (Some(Axis(a, vert)), None) => {
                let b = y.int()?;
                let mut values = vec![];
                for p in a.iter() {
                    values.push(match op {
                        "-" => p.wrapping_sub(b),
                        "+" => p.wrapping_add(b),
                        "*" => p.wrapping_mul(b),
                        "**" if (0..=63).contains(&b) => p.wrapping_pow(b as u32),
                        _ => return Err(BAD.into()),
                    })
                }
                let vert = *vert;
                self.charge(values.len() * 8)?;
                return self.alloc(Grid(Axis(values.into(), vert)));
            }
            (Some(Axis(a, true)), Some(Axis(b, false)))
            | (Some(Axis(b, false)), Some(Axis(a, true)))
                if op == "+" =>
            {
                limited(a.len() * b.len(), MAX)?;
                return self.alloc(Grid(Outer(a.clone(), b.clone())));
            }
            (None, Some(Vector(v))) if op == "-" && x == &I(0) => {
                let a = integers(v)?;
                return self.vector(a.into_iter().map(|i| I(i.wrapping_neg())).collect());
            }
            (Some(Mask(h, w, a)), Some(Mask(h2, w2, b)))
                if h == h2 && w == w2 && matches!(op, "&" | "|" | "^") =>
            {
                let z = a
                    .iter()
                    .zip(b.iter())
                    .map(|(x, y)| match op {
                        "&" => x & y,
                        "|" => x | y,
                        _ => x ^ y,
                    })
                    .collect::<Vec<_>>();
                let (h, w) = (*h, *w);
                self.charge(z.len() * 8)?;
                return self.alloc(Grid(Mask(h, w, z.into())));
            }
            (Some(Outer(a, b)), None) => (a.len(), b.len()),
            (Some(Channel(p, _)), None) => (p.height, p.width),
            _ => return Err(BAD.into()),
        };
        let threshold = y.int()?;
        let mut bits = vec![0u64; (h * w).div_ceil(64)];
        let test: fn(i64, i64) -> bool = match op {
            "<" => |v, t| v < t,
            ">" => |v, t| v > t,
            "<=" => |v, t| v <= t,
            ">=" => |v, t| v >= t,
            "==" => |v, t| v == t,
            "!=" => |v, t| v != t,
            _ => return Err(BAD.into()),
        };
        for row in 0..h {
            if row % 16 == 0 && (self.cancelled)() {
                return Err("KeyboardInterrupt".into());
            }
            for col in 0..w {
                let j = row * w + col;
                let v = match l {
                    Some(Outer(a, b)) => a[row].wrapping_add(b[col]),
                    Some(Channel(p, c)) => p.data[j * p.mode.len() + c] as i64,
                    _ => unreachable!(),
                };
                if test(v, threshold) {
                    bits[j / 64] |= 1 << (j % 64)
                }
            }
        }
        self.left = self
            .left
            .checked_sub((h * w).div_ceil(256))
            .ok_or("TimeoutError: grid operations")?;
        self.charge(bits.len() * 8)?;
        self.alloc(Grid(Mask(h, w, bits.into())))
    }
}
