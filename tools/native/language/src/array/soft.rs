//! Dense binary64 operations on targets with software floating point.
//! Normal values can use the full product of two machine words. Special
//! operands and gradual underflow keep the platform's floating semantics.
const HIDDEN: u64 = 1 << 52;
const SIGN: u64 = 1 << 63;

#[inline]
fn exponent(bits: u64) -> u32 {
    ((bits >> 52) as u32) & 2047
}

#[inline]
fn normal(e: u32) -> bool {
    e.wrapping_sub(1) < 2046
}

#[inline]
fn significand(bits: u64) -> u64 {
    bits & (HIDDEN - 1) | HIDDEN
}

#[inline]
fn pack(sign: u64, e: u32, rounded: u64) -> f64 {
    // The hidden bit and any rounding carry are part of the addition.
    f64::from_bits((sign & SIGN) | ((u64::from(e - 1) << 52) + rounded))
}

#[inline]
pub(super) fn product(x: f64, y: f64) -> f64 {
    let (a, b) = (x.to_bits(), y.to_bits());
    let (i, j) = (exponent(a), exponent(b));
    if !normal(i) || !normal(j) {
        return x * y;
    }
    let p = u128::from(significand(a)) * u128::from(significand(b));
    let high = (p >> 105) as u32;
    let e = (i + j + high).wrapping_sub(1023);
    if !normal(e) {
        return x * y;
    }
    let shift = 52 + high;
    // Round to nearest, with an exact halfway value going to even.
    let whole = p >> shift;
    let rounded = (p + ((1u128 << (shift - 1)) - 1) + (whole & 1)) >> shift;
    pack(a ^ b, e, rounded as u64)
}

// For a broadcast divisor, one integer division supplies a lower bound
// for every quotient. Correct the final bit using the exact remainder.
pub(super) fn divide_by(y: f64) -> impl Fn(f64) -> f64 {
    let b = y.to_bits();
    let j = exponent(b);
    let d = significand(b);
    let reciprocal = ((1u128 << 115) / u128::from(d)) as u64;
    move |x| {
        let a = x.to_bits();
        let i = exponent(a);
        let m = significand(a);
        let shift = u32::from(m < d);
        let e = (i + 1023).wrapping_sub(j + shift);
        if !normal(i) || !normal(j) || !normal(e) {
            return x / y;
        }
        let num = m << shift;
        // num < 2^54, hence the error in num * reciprocal / 2^63
        // is less than 1/512. The residual lies in [0, 2*d), so
        // subtraction modulo 2^64 recovers it without a wide divide.
        let q = ((u128::from(num) * u128::from(reciprocal)) >> 63) as u64;
        let twice = 2 * (num << 52).wrapping_sub(q.wrapping_mul(d));
        pack(
            a ^ b,
            e,
            q + u64::from(twice > d || twice == d && q & 1 != 0),
        )
    }
}

// Align two normal significands, retaining two rounding bits and a
// sticky bit. Exact cancellation and subnormals keep platform semantics.
#[inline]
pub(super) fn sum(x: f64, y: f64) -> f64 {
    let (mut a, mut b) = (x.to_bits(), y.to_bits());
    if a << 1 < b << 1 {
        core::mem::swap(&mut a, &mut b)
    }
    let e = exponent(a);
    let j = exponent(b);
    if !normal(e) || !normal(j) {
        return x + y;
    }
    let gap = e - j;
    if gap >= 55 {
        return f64::from_bits(a);
    }
    let hi = significand(a) << 3;
    let lo = significand(b) << 3;
    let aligned = (lo >> gap) | u64::from((lo >> gap) << gap != lo);
    let (n, e) = if (a ^ b) & SIGN == 0 {
        let v = hi + aligned;
        let carry = (v >> 56) as u32;
        ((v >> carry) | (v & u64::from(carry)), e + carry)
    } else {
        let v = hi - aligned;
        if v == 0 {
            return 0.;
        }
        let shift = v.leading_zeros() - 8;
        if e <= shift {
            return x + y;
        }
        (v << shift, e - shift)
    };
    if e >= 2047 {
        return f64::from_bits((a & SIGN) | f64::INFINITY.to_bits());
    }
    pack(a, e, (n + 3 + ((n >> 3) & 1)) >> 3)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dense_binary64_normalization_rounding_and_special_values() {
        fn same(a: f64, b: f64) {
            assert!(
                a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan(),
                "{a:?} vs {b:?}"
            );
        }
        fn check(x: f64, y: f64) {
            same(sum(x, y), x + y);
            same(product(x, y), x * y);
            same(divide_by(y)(x), x / y);
        }
        let edges = [
            0.,
            -0.,
            1.,
            -1.,
            1.5,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::from_bits(1),
            f64::from_bits(HIDDEN - 1),
            1. + f64::EPSILON,
            1. + 3. * f64::EPSILON,
            2. - f64::EPSILON,
        ];
        for x in edges {
            for y in edges {
                check(x, y)
            }
        }
        let mut state = 41u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            f64::from_bits(state)
        };
        for _ in 0..100_000 {
            let a = next();
            let b = next();
            check(a, b);
            // Force close exponents, cancellation, sticky bits and ties.
            let gap = b.to_bits() % 56;
            let x = f64::from_bits((1023 << 52) | (a.to_bits() & (HIDDEN - 1)));
            let y = f64::from_bits(((1023 - gap) << 52) | (b.to_bits() & (SIGN | HIDDEN - 1)));
            check(x, y);
            check(y, x);
        }
    }
}
