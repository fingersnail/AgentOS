"""Recompute the safety margins for soft::small_power against the pinned libm.

The table bounds the difference between the 64-bit integer approximation
and libm's *input to its final rounding*, not the error of pow after rounding.
The estimates below assume separate binary64 operations, nearest/even. Only
the soft-float target uses the shortcut. Review the derivation if pow changes.
Run with python3 -B tests/power_bounds.py after resolving Cargo.lock offline.
"""
from fractions import Fraction as F
from hashlib import sha256
from math import comb, factorial
from pathlib import Path
import os
import re

ROOT = Path(__file__).resolve().parents[1]
CARGO = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
U = F(1, 2**53)


def coefficients():
    lock = (ROOT.parents[2] / "Cargo.lock").read_text()
    assert 'name = "libm"\nversion = "0.2.16"' in lock
    source = next(CARGO.glob("registry/src/*/libm-0.2.16/src/math/pow.rs")).read_bytes()
    assert sha256(source).hexdigest() == "c5566d0f48682d107e8803b0ed204ff3521503348f18a4f26cbe3f47fef15192"
    return {k: F(float(v)) for k, v in re.findall(
        r"const (\w+): f64 = ([e0-9+.-]+)\s*;", source.decode())}


def polynomial_bound(p, extent):
    """Enclose a polynomial on [0, extent] by Bernstein coefficients on 8 pieces."""
    degree = len(p) - 1
    a = [v * (extent / 8)**i for i, v in enumerate(p)]
    worst = 0
    for start in range(8):
        # Change variable to start + t, 0 <= t <= 1.
        c = [sum(a[j] * comb(j, i) * start**(j-i) for j in range(i, degree+1))
             for i in range(degree+1)]
        for j in range(degree+1):
            worst = max(worst, abs(sum(c[i] * comb(j, i) / comb(degree, i)
                                       for i in range(j+1))))
    return worst / U


def check_polynomials():
    c = coefficients()
    # For |s| <= .102, compare 3*atanh(s) with s*(3+s^2+s^4*L(s^2)).
    p = [F(0)] * 28
    for i in range(2, 14):
        p[2*i+1] = c.get(f"L{i-1}", 0) - F(3, 2*i+1)
    x = F(".102")
    assert polynomial_bound(p, x) + x**29 / U < F(".000005")
    # (2 - z + z^2*P(z^2))*(exp(z)-1)/z - 2. The tail of
    # (exp(z)-1)/z after degree 29 is bounded by 2*|z|^30/31!.
    a = [F(1, factorial(i+1)) for i in range(30)]
    p = [F(0)] * 40
    p[0] = -2
    for i, v in enumerate(a):
        p[i] += 2*v
        p[i+1] -= v
        for j in range(1, 6):
            p[i+2*j] += c[f"P{j}"]*v
    for x in (F(".347"), F("-.347")):
        assert polynomial_bound(p, x) + 6*x**30 / factorial(31) / U < F(".03")

    # The tails for log(2) and log(3/2) are below 2^-140.
    def log(x):
        s = (x-1)/(x+1)
        return 2 * sum(s**i / i for i in range(1, 101, 2))
    ln2 = log(F(2))
    assert abs(c["CP_H"] + c["CP_L"] - 2/(3*ln2)) < U / 10**7
    assert abs(c["LG2_H"] + c["LG2_L"] - ln2) < U / 10**7
    dp = F(0.584962487220764160156) + F(1.35003920212974897128e-08)
    assert abs(dp - log(F(3, 2))/ln2) < U / 10**7


# Error accounting for libm 0.2.16. All absolute rounding errors below
# are in units of U = 2^-53, before applying the final power of two.
#
# 1. The normalized log argument a and b = 1 or 1.5 satisfy
# |s| = |(a-b)/(a+b)| < .102. a-b is exact by Sterbenz. The reciprocal
# has relative error < 2.01 U, so |ss-s| < .31 U. The 21-bit high parts
# s_h, t_h differ from s, a+b by < 6e-8 and 2e-6 respectively. Both
# u - s_h*t_h and t_l are exact (products of short significands and
# subtraction of nearby values). In the residual for s_l each operand
# of the final subtraction has magnitude < 5e-7. Thus
# |s_h+s_l-s| < .000002 U, including reciprocal and product error.
#
# 2. The rounded ss^2 has error < .075 U. In t^2*L(t), t <= .010405,
# the derivative is below .013, the Horner error for L is below 1 U
# (each stage contracts by .010405), and the two remaining products
# contribute < .00014 U. Including the s_l correction and its addition
# gives error < .0015 U for s_h^2+r against s^2+s^4*L(s^2).
# s_h^2 and (t_h-3)-s_h^2 are exact (the former has <=42 bits and
# t_h-3 is zero or comparable). The split residual t_l is < 2e-6.
# s_h*t_h is exact. The small cross terms v, and p_l=v-(p_h-u),
# each contribute < .00001 U. Thus p_h+p_l differs from 3*atanh(s)
# by < (.102*.0015 + .000002*3.02 + .00002 + .000005) U.
# CP_H*p_h is exact. Errors in z_l, including the low constants, are
# below .00001 U since |p_l| < 5e-7. The subtraction recovering t2
# from the high part uses exact dyadic differences through DP_H, then
# two roundings of magnitude < 2e-5 (|log2(x)| <= 16). In all, the
# split log2 error is < .0005 U.
#
# 3. The exponent is an exact integer <= 8. Its product with the
# 21-bit high part is exact, |p_l| < .00016, and subtracting the
# range reduction integer is exact. In the conversion to natural log
# the truncated t and LG2_H have an exact product, and both residuals
# in v have magnitude below 1e-6. The high sum rounding is recovered
# by w=v-(z-u). Therefore |z+w-log(f)| < .015 U, |w| < .251 U, where
# f is the exact scaled power. The final bins stay away from +/-0.5
# in the log2 reduction. Integer significand truncation contributes
# < 7*2^-63 relative error, or < .008 ulp of the normalized result.


def check_bin(i, l):
    positive = i < 6
    # f is in [1, 1.375] or [1.5625/2, 1] up to the truncation error.
    # Check |z| <= l by a lower bound on exp(l), including slack.
    edge = F(17+i, 16) if positive else F(32, 16+i)
    assert sum(l**j/factorial(j) for j in range(10)) > edge + F(1, 10**8)
    assert l < F(".34")

    def rnd(x):
        # Half an ulp at magnitude x, allowing slack for previous rounding.
        x += F(".000001")
        r = F(1)
        while r > x:
            r /= 2
        return r

    # t1 = z - z^2 P(z^2). |P| < .168, |P'| < .003, Horner
    # rounding < .14 U by summing half ulps with ratio <= .121.
    t = l + F(".168")*l*l
    dt = rnd(t) + rnd(F(".168")*l*l) + F(".17")*rnd(l*l) + F(".14")*l*l
    d = F("1.999") - (l if positive else 0)
    q = l*t/d
    # exp(z+w) - exp(z) - (1+z)*w, and log and polynomial errors.
    err = F("1.42") * F(".015") + F(".251") * F(".711") * l*l + F(".04")*l/d
    # z*t1/(t1-2) sensitivity, numerator and denominator rounding,
    # division, subtraction of (w + z*w), and rounding r-z.
    err += F("2.01")*l*dt/d**2 + rnd(l*t)/d + q*(1 if positive else 2)/d
    err += 2*rnd(q) + rnd(F(i+1, 16) if positive else F(16-i, 32))
    return 2048 * (F(".008") + err / (2 if positive else 1))


if __name__ == "__main__":
    check_polynomials()
    code = (ROOT / "src/array/soft.rs").read_text()
    guards = list(map(int, re.findall(r"\d+", code.split("const GUARD:")[1].split("= [")[1].split("]")[0])))
    assert len(guards) == 16
    for i, upper in enumerate([61, 118, 172, 224, 272, 319, 0, 0, 0, 247, 208, 170, 134, 99, 65, 32]):
        assert guards[i] >= (check_bin(i, F(upper, 1000)) if upper else 1024)
    # The bin next to one also has to exclude the closer lower midpoint.
    assert check_bin(0, F(".061")) < 512
    print("binary64 power bounds verified for all 16 bins")
