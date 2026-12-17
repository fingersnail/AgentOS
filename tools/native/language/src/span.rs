//! Python ranges keep their endpoints. Iterating or slicing never allocates
//! an integer vector. Explicit list conversion still pays for every element.
use super::*;
use V::*;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Span {
    pub start: i64,
    pub stop: i64,
    pub step: i64,
    pub len: usize,
}
fn narrow(x: i128) -> R<i64> {
    x.try_into()
        .map_err(|_| "OverflowError: range integer".into())
}

impl Span {
    pub fn from_args(args: &[V]) -> R<Self> {
        match args {
            [b] => Self::new(0, b.int()?, 1),
            [a, b] => Self::new(a.int()?, b.int()?, 1),
            [a, b, c] => Self::new(a.int()?, b.int()?, c.int()?),
            _ => Err("TypeError: range requires one to three integers".into()),
        }
    }
    fn new(start: i64, stop: i64, step: i64) -> R<Self> {
        if step == 0 {
            return Err("ValueError: range() arg 3 must not be zero".into());
        }
        let distance = (stop as i128 - start as i128) * step.signum() as i128;
        let len = if distance <= 0 {
            0
        } else {
            1 + (distance - 1) / (step as i128).abs()
        };
        // Retain the existing language limit, including for lazy iteration.
        if len > ITEMS as i128 {
            return Err("MemoryError: native allocation limit".into());
        }
        Ok(Self {
            start,
            stop,
            step,
            len: len as usize,
        })
    }
    fn value(&self, i: i64) -> i128 {
        self.start as i128 + self.step as i128 * i as i128
    }
    pub fn at(&self, i: usize) -> Option<V> {
        (i < self.len).then(|| I(self.value(i as i64) as i64))
    }
    pub fn slice(&self, a: Option<i64>, b: Option<i64>, step: i64) -> R<Self> {
        if step == 0 {
            return Err("ValueError: slice step cannot be zero".into());
        }
        let n = self.len as i64;
        let (lo, hi) = if step > 0 { (0, n) } else { (-1, n - 1) };
        let clip = |v: i64| (if v < 0 { v + n } else { v }).clamp(lo, hi);
        let i = a.map(clip).unwrap_or(if step > 0 { lo } else { hi });
        let j = b.map(clip).unwrap_or(if step > 0 { hi } else { lo });
        Self::new(
            narrow(self.value(i))?,
            narrow(self.value(j))?,
            narrow(self.step as i128 * step as i128)?,
        )
    }
    pub fn index(&self, v: &V) -> Option<usize> {
        let value = match v {
            I(i) => *i,
            B(b) => i64::from(*b),
            F(n) if n.is_finite()
                && n % 1.0 == 0.0
                && *n >= i64::MIN as f64
                && *n < -(i64::MIN as f64) =>
            {
                *n as i64
            }
            _ => return None,
        };
        let delta = value as i128 - self.start as i128;
        if delta % self.step as i128 != 0 {
            return None;
        }
        let index = delta / self.step as i128;
        (index >= 0 && index < self.len as i128).then_some(index as usize)
    }
}
impl PartialEq for Span {
    fn eq(&self, o: &Self) -> bool {
        self.len == o.len
            && (self.len == 0 || (self.start == o.start && (self.len == 1 || self.step == o.step)))
    }
}
