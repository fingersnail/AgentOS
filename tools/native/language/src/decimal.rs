//! Small fixed-precision decimal domain. Coefficients carry at most 28
//! decimal digits. Keep the scale until presentation, including trailing
//! zeros. Reject out-of-range operands rather than using a binary float.
use super::*;
use V::*;
use core::cmp::Ordering;

const LIMIT: i128 = 10_i128.pow(28);
const OVER: &str = "OverflowError: native decimal precision";
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Number(pub i128, pub i32);
fn checked(x: i128, scale: i32) -> R<Number> {
    if !(-28..=56).contains(&scale) || x.unsigned_abs() >= LIMIT as u128 {
        return Err(OVER.into());
    }
    Ok(Number(x, scale))
}
fn shift(x: i128, n: i32) -> R<i128> {
    if x == 0 {
        return Ok(0);
    }
    x.checked_mul(10_i128.checked_pow(n as u32).ok_or(OVER)?)
        .ok_or_else(|| OVER.into())
}
fn round(x: i128, r: i128, d: i128, up: bool) -> i128 {
    let half = r * 2;
    x + i128::from(half > d || half == d && (up || x % 2 == 1))
}
impl Number {
    pub fn parse(x: &V) -> R<Self> {
        match x {
            Decimal(n) => Ok(*n),
            I(n) => Ok(Number(*n as i128, 0)),
            S(s) => {
                let s = s.trim();
                let (s, ex) = if let Some((s, e)) = s.split_once(['e', 'E']) {
                    (
                        s,
                        e.parse::<i32>()
                            .map_err(|_| "InvalidOperation: decimal exponent")?,
                    )
                } else {
                    (s, 0)
                };
                let (a, b) = s.split_once('.').unwrap_or((s, ""));
                if !b.bytes().all(|c| c.is_ascii_digit()) {
                    return Err("InvalidOperation: decimal digits".into());
                }
                let n = format!("{a}{b}")
                    .parse::<i128>()
                    .map_err(|_| "InvalidOperation: decimal".to_string())?;
                checked(n, (b.len() as i32).checked_sub(ex).ok_or(OVER)?)
            }
            _ => Err("TypeError: unsupported Decimal operand".into()),
        }
    }
    pub fn decimal_string(self) -> String {
        let Number(x, s) = self;
        let mut v = x.unsigned_abs().to_string();
        let e = v.len() as i32 - 1 - s;
        if s < 0 || e < -6 {
            if v.len() > 1 {
                v.insert(1, '.')
            }
            v += &format!("E{e:+}");
        } else if s > 0 {
            if v.len() <= s as usize {
                v = format!("{}{}", "0".repeat(1 + s as usize - v.len()), v)
            }
            v.insert(v.len() - s as usize, '.');
        }
        if x < 0 {
            v.insert(0, '-')
        }
        v
    }
    pub fn quantize(self, target: Self, up: bool) -> R<V> {
        let Number(x, s) = self;
        let n = target.1 - s;
        let value = if n >= 0 {
            shift(x, n)?
        } else if n < -28 {
            0
        } else {
            let d = 10_i128.pow((-n) as u32);
            round(x.abs() / d, x.abs() % d, d, up) * x.signum()
        };
        Ok(Decimal(checked(value, target.1)?))
    }
    // Long division leaves the exact remainder available for ties-to-even.
    fn divide(self, other: Self) -> R<Self> {
        let (a, b) = (self.0.abs(), other.0.abs());
        if b == 0 {
            return Err("DivisionByZero: decimal division".into());
        }
        let mut scale = self.1 - other.1;
        let (mut q, mut r) = (a / b, a % b);
        while r != 0 && q < LIMIT / 10 {
            r *= 10;
            q = q * 10 + r / b;
            r %= b;
            scale += 1;
        }
        q = round(q, r, b, false);
        if q == LIMIT {
            q /= 10;
            scale -= 1;
        }
        checked(q * self.0.signum() * other.0.signum(), scale)
    }
    pub fn compare(self, other: Self) -> Ordering {
        let (a, b) = (self.0, other.0);
        if a.signum() != b.signum() || a == 0 {
            return a.cmp(&b);
        }
        let (m, n) = (a.abs().ilog10() as i32, b.abs().ilog10() as i32);
        let scale = m.max(n);
        let ord = (m - self.1).cmp(&(n - other.1)).then_with(|| {
            (a.abs() * 10_i128.pow((scale - m) as u32))
                .cmp(&(b.abs() * 10_i128.pow((scale - n) as u32)))
        });
        if a < 0 { ord.reverse() } else { ord }
    }
    pub fn binary(self, op: &str, y: Self) -> R<V> {
        let s = self.1.max(y.1);
        Ok(match op {
            "/" => Decimal(self.divide(y)?),
            "*" => Decimal(checked(self.0.checked_mul(y.0).ok_or(OVER)?, self.1 + y.1)?),
            "+" | "-" => {
                let a = shift(self.0, s - self.1)?;
                let b = shift(y.0, s - y.1)?;
                Decimal(checked(
                    a.checked_add(if op == "+" { b } else { -b }).ok_or(OVER)?,
                    s,
                )?)
            }
            "==" | "!=" => B(self.compare(y).is_eq() ^ (op == "!=")),
            "<" | ">" | "<=" | ">=" => {
                let ord = self.compare(y);
                B(match op {
                    "<" => ord.is_lt(),
                    ">" => ord.is_gt(),
                    "<=" => !ord.is_gt(),
                    _ => !ord.is_lt(),
                })
            }
            _ => return Err(format!("NotImplementedError: Decimal {op}").into()),
        })
    }
}
pub(super) fn operand(x: &V) -> R<Number> {
    match x {
        I(_) | Decimal(_) => Number::parse(x),
        _ => Err("TypeError: decimal operand".into()),
    }
}
