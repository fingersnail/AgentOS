//! Rational arithmetic uses reduced signed 64-bit components with wider
//! intermediates. A value outside this domain is an explicit overflow.
use super::*;
use V::*;
const OVER: &str = "OverflowError: fraction outside supported range";
pub(super) fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b)
    }
    a
}
fn reduced(mut n: i128, mut d: i128) -> R<V> {
    if d == 0 {
        return Err("ZeroDivisionError: Fraction denominator is zero".into());
    }
    let g = gcd(n.unsigned_abs(), d.unsigned_abs()) as i128;
    n /= g;
    d /= g;
    if d < 0 {
        n = -n;
        d = -d
    }
    Ok(Fraction(
        n.try_into().map_err(|_| OVER)?,
        d.try_into().map_err(|_| OVER)?,
    ))
}
pub(super) fn construct(args: &[V]) -> R<V> {
    match args {
        [] => Ok(Fraction(0, 1)),
        [f @ Fraction(..)] => Ok(f.clone()),
        [I(n)] => Ok(Fraction(*n, 1)),
        [I(n), I(d)] => reduced(*n as i128, *d as i128),
        [S(s)] => {
            let (a, b) = s.trim().split_once('/').unwrap_or((s.trim(), "1"));
            let parse = |s: &str| {
                s.trim()
                    .parse::<i64>()
                    .map(i128::from)
                    .map_err(|_| "ValueError: Fraction literal")
            };
            reduced(parse(a)?, parse(b)?)
        }
        _ => Err("TypeError: unsupported Fraction arguments".into()),
    }
}
fn parts(x: &V) -> R<(i128, i128)> {
    Ok(match x {
        Fraction(n, d) => (*n as i128, *d as i128),
        I(n) => (*n as i128, 1),
        B(v) => (*v as i128, 1),
        _ => return Err("TypeError: rational operand".into()),
    })
}
pub(super) fn compare(a: &V, b: &V) -> R<core::cmp::Ordering> {
    let (x, y) = parts(a)?;
    let (z, t) = parts(b)?;
    Ok((x * t).cmp(&(z * y)))
}
pub(super) fn binary(op: &str, a: &V, b: &V) -> R<V> {
    let (x, y) = parts(a)?;
    let (z, t) = parts(b)?;
    match op {
        "+" => reduced(x * t + z * y, y * t),
        "-" => reduced(x * t - z * y, y * t),
        "*" => reduced(x * z, y * t),
        "/" => reduced(x * t, y * z),
        _ => Err("NotImplementedError: rational operation".into()),
    }
}

/// Preserve the rounding error of each product for small integral powers.
/// Dropping that error before division can change the order of close sums.
/// Other exponents, overflow and gradual underflow use libm's general path.
pub(super) fn power(x: f64, y: f64) -> f64 {
    if x == 0. || !x.is_finite() || y == 0. || y.abs() > 64. || y != libm::trunc(y) {
        return libm::pow(x, y);
    }
    fn multiply((a, b): (f64, f64), (c, d): (f64, f64)) -> (f64, f64) {
        let hi = a * c;
        let err = libm::fma(a, c, -hi) + (a * d + b * c);
        let rounded = hi + err;
        (rounded, (hi - rounded) + err)
    }
    let mut exp = y.abs() as u32;
    let mut product = (1., 0.);
    let mut base = (x, 0.);
    while exp > 0 {
        if exp & 1 != 0 {
            product = multiply(product, base);
        }
        exp >>= 1;
        if exp > 0 {
            base = multiply(base, base);
        }
    }
    let (hi, lo) = product;
    if !hi.is_normal() {
        return libm::pow(x, y);
    }
    if y > 0. {
        return hi;
    }
    let q = 1. / hi;
    if !q.is_normal() {
        return libm::pow(x, y);
    }
    q + (libm::fma(-hi, q, 1.) - q * lo) / hi
}
