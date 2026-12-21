//! Bounded, contiguous arrays. Only the storage owns the payload charge.
//! A row or reshape shares it, while array construction copies its input.
use super::*;
use crate::builtins::idx;
use core::cell::{Cell, Ref, RefCell};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Int,
    Float,
    Bool,
    Byte,
}
impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Int => "int64",
            Self::Float => "float64",
            Self::Bool => "bool",
            Self::Byte => "uint8",
        }
    }
    pub fn parse(v: &V) -> R<Self> {
        if let Dtype(t) = v {
            return Ok(*t);
        }
        let n = match v {
            Builtin(n) => n.as_str(),
            S(n) => n.as_ref(),
            _ => return Err("TypeError: invalid dtype".into()),
        };
        match n {
            "int" | "int64" | "numpy.int64" | "i8" | "<i8" => Ok(Self::Int),
            "float" | "float64" | "numpy.float64" | "f8" | "<f8" => Ok(Self::Float),
            "bool" | "bool_" | "numpy.bool_" => Ok(Self::Bool),
            "uint8" | "numpy.uint8" | "u1" => Ok(Self::Byte),
            _ => Err("NotImplementedError: dtype".into()),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Values {
    Float(Vec<f64>),
    Int(Vec<i64>),
    Bool(Vec<bool>),
}
impl Values {
    fn kind(&self) -> Kind {
        match self {
            Self::Int(_) => Kind::Int,
            Self::Bool(_) => Kind::Bool,
            Self::Float(_) => Kind::Float,
        }
    }
    fn len_cost(&self) -> (usize, usize) {
        match self {
            Self::Int(v) => (v.len(), v.capacity() * 8),
            Self::Float(v) => (v.len(), v.capacity() * 8),
            Self::Bool(v) => (v.len(), v.capacity()),
        }
    }
    pub(super) fn filled(kind: Kind, len: usize, value: i64) -> R<Self> {
        Ok(match kind {
            Kind::Int => Self::Int(vec![value; len]),
            Kind::Bool => Self::Bool(vec![value != 0; len]),
            Kind::Float => Self::Float(vec![value as f64; len]),
            Kind::Byte => return Err("NotImplementedError: dense uint8".into()),
        })
    }
    fn value(&self, i: usize) -> V {
        match self {
            Self::Int(v) => Npi(v[i]),
            Self::Float(v) => Npf(v[i]),
            Self::Bool(v) => B(v[i]),
        }
    }
    fn fill(&mut self, range: core::ops::Range<usize>, x: &V) -> R<()> {
        match self {
            Self::Int(v) => v[range].fill(x.int()?),
            Self::Float(v) => v[range].fill(x.num()?),
            Self::Bool(v) => v[range].fill(x.num()? != 0.),
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Buffer {
    values: RefCell<Values>,
    cost: usize,
    released: Rc<Cell<usize>>,
}
impl Drop for Buffer {
    fn drop(&mut self) {
        self.released.set(self.released.get() + self.cost)
    }
}

#[derive(Debug)]
pub(crate) struct View {
    storage: Rc<Buffer>,
    offset: usize,
    rows: usize,
    pub cols: Option<usize>,
}
impl PartialEq for View {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self, other)
    }
}

// Floating-point kernels borrow existing f64 storage. Conversion is confined
// to kernels requiring it, never to indexing, reshaping or integer reductions.
pub(crate) enum Floats<'a> {
    Borrowed(Ref<'a, [f64]>),
    Converted(Vec<f64>),
}
impl core::ops::Deref for Floats<'_> {
    type Target = [f64];
    fn deref(&self) -> &[f64] {
        match self {
            Self::Borrowed(v) => v,
            Self::Converted(v) => v,
        }
    }
}

impl View {
    pub fn len(&self) -> usize {
        self.rows
    }
    pub fn size(&self) -> usize {
        self.rows * self.cols.unwrap_or(1)
    }
    fn range(&self) -> core::ops::Range<usize> {
        self.offset..self.offset + self.size()
    }
    pub fn kind(&self) -> Kind {
        self.storage.values.borrow().kind()
    }
    pub fn shape(&self) -> Vec<usize> {
        let mut out = vec![self.rows];
        out.extend(self.cols);
        out
    }
    pub fn value(&self, i: usize) -> V {
        self.storage.values.borrow().value(self.offset + i)
    }
    pub(super) fn floats(&self) -> Array<'_> {
        let b = self.storage.values.borrow();
        let data = match &*b {
            Values::Float(_) => Floats::Borrowed(Ref::map(b, |v| match v {
                Values::Float(v) => &v[self.range()],
                _ => unreachable!(),
            })),
            Values::Int(v) => {
                Floats::Converted(v[self.range()].iter().map(|&x| x as f64).collect())
            }
            Values::Bool(v) => Floats::Converted(
                v[self.range()]
                    .iter()
                    .map(|&x| u8::from(x) as f64)
                    .collect(),
            ),
        };
        Array {
            cols: self.cols,
            data,
        }
    }
    pub fn chunk_bytes(&self, mut visit: impl FnMut(&[u8])) {
        match &*self.storage.values.borrow() {
            Values::Int(v) => {
                for n in &v[self.range()] {
                    visit(&n.to_le_bytes())
                }
            }
            Values::Float(v) => {
                for n in &v[self.range()] {
                    visit(&n.to_le_bytes())
                }
            }
            Values::Bool(v) => {
                for &n in &v[self.range()] {
                    visit(&[u8::from(n)])
                }
            }
        }
    }
    fn row(&self, i: usize) -> V {
        if let Some(width) = self.cols {
            Numeric(Rc::new(View {
                storage: self.storage.clone(),
                offset: self.offset + i * width,
                rows: width,
                cols: None,
            }))
        } else {
            self.value(i)
        }
    }
    pub fn values(&self) -> R<Vec<V>> {
        limited(self.rows, ITEMS)?;
        Ok((0..self.rows).map(|i| self.row(i)).collect())
    }
    fn index(&self, vm: &Vm, k: &V) -> R<(usize, Option<usize>)> {
        if let Obj(id) = k
            && let Object::Seq('(', keys) = &vm.arena[*id]
        {
            let [r, c] = keys.as_slice() else {
                return Err("IndexError: array indices".into());
            };
            let cols = self.cols.ok_or("IndexError: too many indices")?;
            return Ok((idx(r.int()?, self.rows)?, Some(idx(c.int()?, cols)?)));
        }
        Ok((idx(k.int()?, self.rows)?, None))
    }
    pub fn at(&self, vm: &Vm, k: V) -> R<V> {
        let (i, j) = self.index(vm, &k)?;
        match j {
            Some(j) => Ok(self.value(i * self.cols.unwrap() + j)),
            None => Ok(self.row(i)),
        }
    }
    pub fn set(&self, vm: &Vm, k: V, x: V) -> R<()> {
        let w = self.cols.unwrap_or(1);
        let range = if let Slice(a, b, None | Some(1)) = k {
            let n = self.rows as i64;
            let clamp = |i: i64| (if i < 0 { i + n } else { i }).clamp(0, n) as usize;
            let l = clamp(a.unwrap_or(0));
            let r = clamp(b.unwrap_or(n)).max(l);
            self.offset + l * w..self.offset + r * w
        } else {
            let (i, j) = self.index(vm, &k)?;
            let start = self.offset + i * w + j.unwrap_or(0);
            start..start + if j.is_some() { 1 } else { w }
        };
        self.storage.values.borrow_mut().fill(range, &x)
    }
    pub(super) fn reshape(&self, rows: usize, cols: Option<usize>) -> V {
        debug_assert_eq!(rows * cols.unwrap_or(1), self.size());
        Numeric(Rc::new(Self {
            storage: self.storage.clone(),
            offset: self.offset,
            rows,
            cols,
        }))
    }

    fn sum_range(&self, start: usize, count: usize, stride: usize) -> V {
        let at = self.offset + start;
        let positions = (0..count).map(|i| at + i * stride);
        match &*self.storage.values.borrow() {
            Values::Bool(v) => Npi(positions.filter(|&i| v[i]).count() as i64),
            Values::Int(v) => Npi(positions.fold(0i64, |s, i| s.wrapping_add(v[i]))),
            Values::Float(v) if stride == 1 => Npf(sum(&v[at..at + count])),
            Values::Float(v) => Npf(positions.fold(0., |s, i| s + v[i])),
        }
    }
    pub(super) fn reduce(&self, vm: &mut Vm, op: &str, axis: Option<i64>) -> R<V> {
        if let Some(a) = axis {
            let dim = if self.cols.is_some() { 2 } else { 1 };
            if a < -dim || a >= dim {
                return Err("AxisError: axis out of bounds".into());
            }
            if let Some(w) = self.cols {
                if op != "numpy.sum" {
                    return Err("NotImplementedError: reduction axis".into());
                }
                let (size, count, step, stride) = if a == 0 || a == -2 {
                    (w, self.rows, 1, w)
                } else {
                    (self.rows, w, w, 1)
                };
                let mut out = Values::filled(
                    if self.kind() == Kind::Float {
                        Kind::Float
                    } else {
                        Kind::Int
                    },
                    size,
                    0,
                )?;
                for i in 0..size {
                    if i % 256 == 0 {
                        vm.tick()?
                    }
                    out.fill(i..i + 1, &self.sum_range(i * step, count, stride))?
                }
                return vm.dense_values(None, out);
            }
        }
        if op == "numpy.sum" {
            return Ok(self.sum_range(0, self.size(), 1));
        }
        if self.size() == 0 {
            return Err("ValueError: empty array".into());
        }
        if op == "numpy.mean" {
            return Ok(Npf(sum(&self.floats().data) / self.size() as f64));
        }
        let mut best = self.value(0);
        for i in 1..self.size() {
            let v = self.value(i);
            if matches!(v,Npf(f) if f.is_nan()) {
                return Ok(v);
            }
            if matches!(best,Npf(f) if f.is_nan()) {
                break;
            }
            let order = crate::builtins::cmp(&v, &best)?;
            if if op == "numpy.min" {
                order.is_lt()
            } else {
                order.is_gt()
            } {
                best = v
            }
        }
        Ok(best)
    }

    pub(super) fn unique_rows(&self, vm: &mut Vm) -> R<V> {
        let width = self
            .cols
            .ok_or("ValueError: unique rows requires a matrix")?;
        let data = self.storage.values.borrow();
        limited(self.rows, ITEMS)?;
        vm.charge(self.rows * 2 * core::mem::size_of::<usize>())?;
        let mut indices: Vec<usize> = (0..self.rows).collect();
        let compare = |&a: &usize, &b: &usize| {
            let row = |r| self.offset + r * width..self.offset + (r + 1) * width;
            match &*data {
                Values::Int(x) => x[row(a)].cmp(&x[row(b)]),
                Values::Bool(x) => x[row(a)].cmp(&x[row(b)]),
                Values::Float(x) => x[row(a)].partial_cmp(&x[row(b)]).unwrap(),
            }
        };
        if let Values::Float(v) = &*data
            && v[self.range()].iter().any(|x| x.is_nan())
        {
            return Err("NotImplementedError: unique rows with NaN".into());
        }
        indices.sort_unstable_by(compare);
        let mut counts = vec![];
        let mut rows = vec![];
        for (i, group) in indices.chunk_by(|a, b| compare(a, b).is_eq()).enumerate() {
            if i % 256 == 0 {
                vm.tick()?
            }
            counts.push(I(group.len() as i64));
            rows.push(self.offset + group[0] * width)
        }
        let mut out = Values::filled(data.kind(), rows.len() * width, 0)?;
        for (r, start) in rows.into_iter().enumerate() {
            let from = start..start + width;
            let to = r * width..(r + 1) * width;
            match (&*data, &mut out) {
                (Values::Int(x), Values::Int(y)) => y[to].copy_from_slice(&x[from]),
                (Values::Float(x), Values::Float(y)) => y[to].copy_from_slice(&x[from]),
                (Values::Bool(x), Values::Bool(y)) => y[to].copy_from_slice(&x[from]),
                _ => unreachable!(),
            }
        }
        let matrix = vm.dense_values(Some(width), out)?;
        let counts = vm.vector(counts)?;
        vm.alloc(Object::Seq('(', vec![matrix, counts]))
    }
}

impl Vm<'_> {
    pub(crate) fn dense_values(&mut self, cols: Option<usize>, data: Values) -> R<V> {
        let (len, cost) = data.len_cost();
        limited(len, CELLS)?;
        if cols == Some(0) || len % cols.unwrap_or(1) != 0 {
            return Err("ValueError: matrix shape".into());
        }
        let cost = cost + 128 + 2 * core::mem::size_of::<V>();
        self.charge(cost)?;
        let storage = Rc::new(Buffer {
            values: RefCell::new(data),
            cost,
            released: self.reclaimed.clone(),
        });
        Ok(Numeric(Rc::new(View {
            storage,
            offset: 0,
            rows: len / cols.unwrap_or(1),
            cols,
        })))
    }
    pub(super) fn list_array(&mut self, x: &V, dtype: Option<Kind>) -> R<V> {
        // Walk input iterators once. Promote the bounded numeric buffer on
        // demand instead of flattening a matrix to a second Vec<V>.
        let rows = self.items(x)?;
        let nested = matches!(rows.first(), Some(Obj(_) | Numeric(_)));
        let mut cols = None;
        let mut data = Values::filled(
            dtype.unwrap_or(if rows.is_empty() {
                Kind::Float
            } else {
                Kind::Bool
            }),
            0,
            0,
        )?;
        let mut emit = |vm: &mut Self, row: &[V]| -> R<()> {
            let count = data.len_cost().0;
            limited(count + row.len(), CELLS)?;
            for (j, v) in row.iter().enumerate() {
                if (count + j) % 1024 == 0 {
                    vm.tick()?
                }
                if dtype.is_none() {
                    match (&data, v) {
                        (Values::Bool(b), I(_) | Npi(_)) => {
                            data = Values::Int(b.iter().copied().map(i64::from).collect())
                        }
                        (_, I(_) | Npi(_) | B(_)) => (),
                        (Values::Bool(b), _) => {
                            data = Values::Float(b.iter().map(|&v| u8::from(v) as f64).collect())
                        }
                        (Values::Int(b), _) => {
                            data = Values::Float(b.iter().map(|&v| v as f64).collect())
                        }
                        _ => (),
                    }
                }
                match &mut data {
                    Values::Int(b) => b.push(v.int()?),
                    Values::Bool(b) => b.push(v.num()? != 0.),
                    Values::Float(b) => b.push(v.num()?),
                }
            }
            Ok(())
        };
        let ragged = "ValueError: ragged matrix";
        if nested {
            for r in rows {
                if !matches!(r, Obj(_) | Numeric(_)) {
                    return Err(ragged.into());
                }
                let values = self.items(&r)?;
                if values.is_empty() || cols.is_some_and(|n| n != values.len()) {
                    return Err(ragged.into());
                }
                cols = Some(values.len());
                emit(self, &values)?;
            }
        } else {
            if rows.iter().any(|r| matches!(r, Obj(_) | Numeric(_))) {
                return Err(ragged.into());
            }
            emit(self, &rows)?;
        }
        self.dense_values(cols, data)
    }
}
