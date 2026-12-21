//! A bounded convex expression graph. Compile a single vector variable to
//! diagonal polynomials plus an optional squared dot product. Unsupported
//! compositions and nonconvex objectives fail before publishing a solution.
use super::*;
use Object::Symbol;
use V::{F, Obj};
const BAD: &str = "NotImplementedError: unsupported convex expression";
const FAILED: &str = "SolverError: no certified solution";
const SIZE: usize = 4096;
pub enum Node {
    Variable(usize, Option<V>),
    Scale(f64, usize),
    Multiply(Vec<f64>, usize),
    Sum(usize),
    Power(usize, i64),
    Add(usize, usize),
    Bound(usize, &'static str, f64),
    Minimize(usize),
    Problem {
        cost: usize,
        limits: Vec<usize>,
        value: Option<f64>,
    },
}
use Node::*;
impl Node {
    pub fn name(&self) -> &'static str {
        match self {
            Variable(..) => "Variable",
            Problem { .. } => "Problem",
            Minimize(_) => "Minimize",
            Bound(..) => "Constraint",
            _ => "Expression",
        }
    }
}
fn real(x: &V) -> R<f64> {
    let n = x.num()?;
    if !n.is_finite() {
        return Err("ValueError: nonfinite coefficient".into());
    }
    Ok(n)
}
impl Vm<'_> {
    fn symbol(&mut self, n: Node) -> R<V> {
        self.alloc(Symbol(Box::new(n)))
    }
    fn node(&self, i: usize) -> R<&Node> {
        match self.arena.get(i) {
            Some(Symbol(n)) => Ok(n),
            _ => Err(BAD.into()),
        }
    }
    pub fn symbolic(&self, v: &V) -> bool {
        matches!(v,Obj(i) if matches!(self.arena[*i],Symbol(_)))
    }
    fn expression(&self, x: &V) -> R<usize> {
        let i = x.id()?;
        match self.node(i)? {
            Problem { .. } | Bound(..) | Minimize(_) => Err(BAD.into()),
            _ => Ok(i),
        }
    }
    pub fn convex_bin(&mut self, op: &str, x: &V, y: &V) -> R<V> {
        let (lhs, rhs, op) = if self.symbolic(x) {
            (x, y, op)
        } else {
            (
                y,
                x,
                match op {
                    ">=" => "<=",
                    "<=" => ">=",
                    "*" | "==" => op,
                    _ => return Err(BAD.into()),
                },
            )
        };
        let i = self.expression(lhs)?;
        let node = match op {
            "+" => Add(i, self.expression(rhs)?),
            "*" => {
                if let Some(a) = self.array(rhs) {
                    if a.data.len() > SIZE
                        || a.data.iter().any(|v| !v.is_finite())
                        || a.cols.is_some()
                    {
                        return Err("ValueError: invalid coefficient vector".into());
                    }
                    let data = a.data.to_vec();
                    self.charge(data.len() * 8)?;
                    Multiply(data, i)
                } else {
                    Scale(real(rhs)?, i)
                }
            }
            "**" => match rhs.int()? {
                p @ (2 | 4) => Power(i, p),
                _ => return Err(BAD.into()),
            },
            ">=" => Bound(i, ">=", real(rhs)?),
            "<=" => Bound(i, "<=", real(rhs)?),
            "==" => Bound(i, "==", real(rhs)?),
            _ => return Err(BAD.into()),
        };
        self.symbol(node)
    }
    pub fn convex_call(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        if !kw.is_empty() {
            return Err(BAD.into());
        }
        let node = match (n, a.as_slice()) {
            ("cvxpy.Variable", [v]) => {
                let n = usize::try_from(v.int()?).map_err(|_| "ValueError: shape")?;
                if n == 0 || n > SIZE {
                    return Err("ValueError: variable dimension".into());
                }
                Variable(n, None)
            }
            ("cvxpy.multiply", [x, y]) => return self.convex_bin("*", x, y),
            ("cvxpy.power", [x, y]) => return self.convex_bin("**", x, y),
            ("cvxpy.square", [x]) => Power(self.expression(x)?, 2),
            ("cvxpy.sum_squares", [x]) => {
                let j = self.expression(x)?;
                let sq = self.symbol(Power(j, 2))?;
                Sum(sq.id()?)
            }
            ("cvxpy.sum", [x]) => Sum(self.expression(x)?),
            ("cvxpy.Minimize", [x]) => Minimize(self.expression(x)?),
            ("cvxpy.Problem", [x, b]) => {
                let Minimize(cost) = *self.node(x.id()?)? else {
                    return Err(BAD.into());
                };
                let mut limits = vec![];
                for v in self.items(b)? {
                    let k = v.id()?;
                    if !matches!(self.node(k)?, Bound(..)) {
                        return Err(BAD.into());
                    }
                    limits.push(k)
                }
                limited(limits.len(), 128)?;
                Problem {
                    cost,
                    limits,
                    value: None,
                }
            }
            _ => return Err(BAD.into()),
        };
        self.symbol(node)
    }
    pub fn optimize(&mut self, id: usize) -> R<V> {
        let Problem { cost, limits, .. } = self.node(id)? else {
            return Err(BAD.into());
        };
        let mut model = None;
        let mut left = 1024;
        self.collect_cost(*cost, 1., &mut model, 0, &mut left)?;
        let mut model = model.ok_or(BAD)?;
        for &j in limits {
            let &Bound(i, op, v) = self.node(j)? else {
                return Err(BAD.into());
            };
            match (op, self.node(i)?) {
                (">=", Variable(..)) if i == model.id => model.lo = model.lo.max(v),
                ("<=", Variable(..)) if i == model.id => model.hi = model.hi.min(v),
                ("==", Sum(var)) if *var == model.id && model.total.is_none() => {
                    model.total = Some(v)
                }
                _ => return Err(BAD.into()),
            }
        }
        self.charge(model.terms.len() * 64)?;
        let (solution, value) = model.solve(|| self.tick())?;
        let x = self.dense(None, solution)?;
        if let Symbol(node) = &mut self.arena[model.id]
            && let Variable(_, ref mut v) = **node
        {
            *v = Some(x)
        }
        if let Symbol(node) = &mut self.arena[id]
            && let Problem {
                value: ref mut p, ..
            } = **node
        {
            *p = Some(value)
        }
        Ok(F(value))
    }
    fn collect_cost(
        &self,
        k: usize,
        weight: f64,
        result: &mut Option<Polynomial>,
        depth: usize,
        left: &mut usize,
    ) -> R<()> {
        if depth > 48 || *left == 0 || !weight.is_finite() {
            return Err(BAD.into());
        }
        *left -= 1;
        let (mut expr, rank) = match self.node(k)? {
            Add(a, b) => {
                self.collect_cost(*a, weight, result, depth + 1, left)?;
                return self.collect_cost(*b, weight, result, depth + 1, left);
            }
            Scale(s, i) => return self.collect_cost(*i, s * weight, result, depth + 1, left),
            Sum(i) => (*i, false),
            Power(i, 2) if weight >= 0. => {
                let Sum(t) = *self.node(*i)? else {
                    return Err(BAD.into());
                };
                (t, true)
            }
            _ => return Err(BAD.into()),
        };
        let mut exponent = 1;
        if !rank && let Power(i, p) = *self.node(expr)? {
            expr = i;
            exponent = p
        }
        let coeff = if let Multiply(v, i) = self.node(expr)? {
            expr = *i;
            Some(v)
        } else {
            None
        };
        let Variable(n, _) = *self.node(expr)? else {
            return Err(BAD.into());
        };
        if coeff.is_some_and(|v| v.len() != n) {
            return Err("ValueError: shape mismatch".into());
        }
        let model = result.get_or_insert_with(|| Polynomial {
            id: expr,
            terms: vec![Term::default(); n],
            lo: f64::NEG_INFINITY,
            hi: f64::INFINITY,
            total: None,
            rank: false,
        });
        if model.id != expr || (rank && model.rank) {
            return Err(BAD.into());
        }
        model.rank |= rank;
        for (i, t) in model.terms.iter_mut().enumerate() {
            let c = coeff.map_or(1., |v| v[i]);
            if rank {
                t.q = libm::sqrt(weight) * c
            } else {
                match exponent {
                    1 => t.linear += weight * c,
                    2 => t.square += weight * c * c,
                    4 => t.fourth += weight * c * c * c * c,
                    _ => return Err(BAD.into()),
                }
            }
        }
        Ok(())
    }
}
#[derive(Clone, Default)]
struct Term {
    linear: f64,
    square: f64,
    fourth: f64,
    q: f64,
}
struct Polynomial {
    id: usize,
    terms: Vec<Term>,
    lo: f64,
    hi: f64,
    total: Option<f64>,
    rank: bool,
}
impl Term {
    fn derivative(&self, x: f64) -> f64 {
        self.linear + x * (2. * self.square + 4. * self.fourth * x * x)
    }
    fn value(&self, x: f64) -> f64 {
        x * (self.linear + x * (self.square + self.fourth * x * x))
    }
}
// Dual Newton iteration. For multipliers l and m minimize each polynomial
// plus (l + m*q_i)*x_i over its interval. A root of the two dual residuals
// is a global KKT certificate for this strictly convex objective.
impl Polynomial {
    fn solve(&self, mut tick: impl FnMut() -> R<()>) -> R<(Vec<f64>, f64)> {
        let (lo, hi) = (self.lo, self.hi);
        let n = self.terms.len() as f64;
        let target = self.total.unwrap_or(0.);
        if hi <= lo || self.total.is_some() && !(lo * n..=hi * n).contains(&target) {
            return Err("SolverError: infeasible constraints".into());
        }
        for t in &self.terms {
            if !(t.square > 0. && t.fourth >= 0.)
                || ![t.q, t.square, t.linear, t.fourth]
                    .iter()
                    .all(|x| x.is_finite())
            {
                return Err(BAD.into());
            }
        }
        let mut x = vec![0.; self.terms.len()];
        let mut l = if self.total.is_some() {
            -self
                .terms
                .iter()
                .map(|t| t.derivative(target / n))
                .sum::<f64>()
                / n
        } else {
            0.
        };
        let mut m = 0.;
        let mut last = f64::NEG_INFINITY;
        let mut step = (0., 0.);
        for _ in 0..128 {
            let (mut a, mut b, mut c) = (0., 0., 0.5);
            let (mut r, mut s, mut value) = (-target, -0.5 * m, 0.);
            for (i, (t, xi)) in self.terms.iter().zip(&mut x).enumerate() {
                if i % 128 == 0 {
                    tick()?
                }
                let z = l + m * t.q;
                let mut v = -(t.linear + z) / (2. * t.square);
                if t.fourth > 0. {
                    // The smaller of the two positive monomial roots bounds the
                    // magnitude of the cubic root. Newton approaches it from above.
                    let u = libm::cbrt((t.linear + z).abs() / (4. * t.fourth));
                    v = v.clamp(-u, u);
                    for _ in 0..16 {
                        let dv = (t.derivative(v) + z) / (2. * t.square + 12. * t.fourth * v * v);
                        v -= dv;
                        if dv.abs() < 1e-14 * (1. + v.abs()) {
                            break;
                        }
                    }
                }
                if !v.is_finite() {
                    return Err(FAILED.into());
                }
                if v > lo && v < hi {
                    let d = 1. / (2. * t.square + 12. * t.fourth * v * v);
                    a += d;
                    b += d * t.q;
                    c += d * t.q * t.q;
                }
                *xi = v.clamp(lo, hi);
                r += *xi;
                s += t.q * *xi;
                value += t.value(*xi);
            }
            if self.total.is_none() {
                r = 0.;
                a = 1.;
                b = 0.
            }
            let dual = value + l * r + m * (s + 0.25 * m);
            if !dual.is_finite() {
                return Err(FAILED.into());
            }
            if r.abs() < 1e-10 * (1. + target.abs()) && s.abs() < 1e-10 * (1. + m.abs()) {
                // Check the free-coordinate derivatives and both active-bound
                // signs as well. A small dual residual alone cannot certify an
                // ill-conditioned inner polynomial solve.
                for (t, &v) in self.terms.iter().zip(&x) {
                    let slope = t.derivative(v);
                    let gradient = slope + l + m * t.q;
                    let tolerance = 1e-9 * (1. + slope.abs() + l.abs() + (m * t.q).abs());
                    if !gradient.is_finite()
                        || (v > lo && gradient > tolerance)
                        || (v < hi && gradient < -tolerance)
                    {
                        return Err(FAILED.into());
                    }
                }
                let result = value + (s + 0.5 * m) * (s + 0.5 * m);
                if result.is_finite() {
                    return Ok((x, result));
                }
                return Err(FAILED.into());
            }
            if dual < last - 1e-12 * (1. + last.abs()) {
                step.0 *= 0.5;
                step.1 *= 0.5;
                l -= step.0;
                m -= step.1;
                continue;
            }
            last = dual;
            let det = a * c - b * b;
            if det <= 0. {
                return Err(FAILED.into());
            }
            step = ((c * r - b * s) / det, (a * s - b * r) / det);
            l += step.0;
            m += step.1;
        }
        Err(FAILED.into())
    }
}
