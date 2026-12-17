//! Bounded thin SVD by one-sided Jacobi rotations. Orthogonalizing the
//! shorter side of the matrix handles wide and tall systems without forming
//! the normal equations or squaring the condition number.
use super::*;

pub(super) struct Fit {
    pub x: Vec<f64>,
    pub residuals: Vec<f64>,
    pub rank: usize,
    pub singular: Vec<f64>,
}

pub(super) fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn rotate(cols: &mut [Vec<f64>], i: usize, j: usize, c: f64, s: f64) {
    let (left, right) = cols.split_at_mut(j);
    for (u, v) in left[i].iter_mut().zip(&mut right[0]) {
        (*u, *v) = (c * *u - s * *v, s * *u + c * *v);
    }
}

pub(super) fn fit(
    a: &[f64],
    n: usize,
    b: &[f64],
    rcond: Option<f64>,
    mut tick: impl FnMut() -> R<()>,
) -> R<Fit> {
    let m = b.len();
    if n == 0 || m == 0 || m * n != a.len() {
        return Err("LinAlgError: incompatible dimensions".into());
    }
    let (short, long) = (m.min(n), m.max(n));
    limited(short, 64)?;
    limited(long, 4096)?;
    limited(m * n * short, 1 << 20)?;
    if a.iter().chain(b).any(|x| !x.is_finite()) || rcond.is_some_and(|x| !x.is_finite()) {
        return Err("LinAlgError: non-finite input".into());
    }
    let scale = a.iter().map(|x| x.abs()).fold(0., f64::max);
    let scale = if scale == 0. { 1. } else { scale };
    let mut cols = Vec::with_capacity(short);
    let mut right = Vec::with_capacity(short);
    for j in 0..short {
        let col = (0..long)
            .map(|i| a[if m >= n { i * n + j } else { j * n + i }] / scale)
            .collect::<Vec<_>>();
        cols.push(col);
        let mut basis = vec![0.; short];
        basis[j] = 1.;
        right.push(basis);
    }
    let mut converged = false;
    for _ in 0..48 {
        let mut changed = false;
        for j in 1..short {
            for i in 0..j {
                tick()?;
                let (x, y) = (&cols[i], &cols[j]);
                let (xx, yy, xy) = (dot(x, x), dot(y, y), dot(x, y));
                if xy.abs() <= f64::EPSILON * 8. * libm::sqrt(xx) * libm::sqrt(yy) {
                    continue;
                }
                let tau = (yy - xx) / (2. * xy);
                let t = tau.signum() / (tau.abs() + libm::hypot(1., tau));
                let c = 1. / libm::sqrt(1. + t * t);
                if t == 0. {
                    continue;
                }
                rotate(&mut cols, i, j, c, t * c);
                rotate(&mut right, i, j, c, t * c);
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return Err("LinAlgError: SVD did not converge".into());
    }
    let mut order: Vec<_> = cols
        .iter()
        .enumerate()
        .map(|(i, col)| (libm::sqrt(dot(col, col)), i))
        .collect();
    order.sort_by(|a, b| b.0.total_cmp(&a.0));
    let cut = order[0].0
        * match rcond {
            None => f64::EPSILON * long as f64,
            Some(v) if v < 0. || v >= 1. => f64::EPSILON,
            Some(v) => v,
        };
    let mut x = vec![0.; n];
    let mut rank = 0;
    for &(s, i) in &order {
        tick()?;
        if s <= cut {
            continue;
        }
        let (u, v) = if m >= n {
            (&cols[i], &right[i])
        } else {
            (&right[i], &cols[i])
        };
        // One of u,v still includes the normalized singular value.
        let w = (dot(u, b) / s) / scale / s;
        for (dst, p) in x.iter_mut().zip(v) {
            *dst += w * p
        }
        rank += 1;
    }
    let residuals = if m > n && rank == n {
        vec![
            a.chunks_exact(n)
                .zip(b)
                .map(|(r, y)| {
                    let d = dot(r, &x) - y;
                    d * d
                })
                .sum(),
        ]
    } else {
        vec![]
    };
    Ok(Fit {
        x,
        residuals,
        rank,
        singular: order.into_iter().map(|(s, _)| s * scale).collect(),
    })
}
