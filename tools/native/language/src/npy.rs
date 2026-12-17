//! Read the NPY header as a restricted Python literal. Never evaluate its
//! expressions or unpickle object data.
use super::*;
use syntax::{E, Stmt};

const INVALID: &str = "ValueError: invalid NPY data";
pub(super) fn load(data: &[u8]) -> R<(Option<usize>, Vec<f64>)> {
    let rest = data.strip_prefix(b"\x93NUMPY").ok_or(INVALID)?;
    let (bytes, rest) = match rest {
        [1, 0, a, b, rest @ ..] => (u16::from_le_bytes([*a, *b]) as usize, rest),
        [2 | 3, 0, a, b, c, d, rest @ ..] => (u32::from_le_bytes([*a, *b, *c, *d]) as usize, rest),
        _ => return Err(INVALID.into()),
    };
    limited(bytes, 10000)?;
    let (header, raw) = rest.split_at_checked(bytes).ok_or(INVALID)?;
    let header = core::str::from_utf8(header).map_err(|_| INVALID)?;
    let block = syntax::parse(header.trim()).map_err(|_| INVALID)?;
    let [Stmt::Eval(e)] = &*block else {
        return Err(INVALID.into());
    };
    let E::Collect('{', pairs) = &**e else {
        return Err(INVALID.into());
    };
    let (mut big, mut fortran, mut shape) = (None, None, None);
    for pair in pairs.chunks_exact(2) {
        let E::Text(name) = &*pair[0] else {
            return Err(INVALID.into());
        };
        match (name.as_str(), &*pair[1]) {
            ("descr", E::Text(tag)) if big.is_none() => {
                big = Some(match tag.as_str() {
                    "<f8" | "=f8" => false,
                    ">f8" => true,
                    _ => return Err("ValueError: only float64 NPY data supported".into()),
                })
            }
            ("fortran_order", E::Atom(order)) if fortran.is_none() => {
                fortran = Some(match order.as_str() {
                    "False" => false,
                    "True" => true,
                    _ => return Err(INVALID.into()),
                })
            }
            ("shape", E::Collect('(', dims))
                if shape.is_none() && (1..=2).contains(&dims.len()) =>
            {
                let mut sizes = Vec::new();
                for dim in dims {
                    let E::Atom(d) = &**dim else {
                        return Err(INVALID.into());
                    };
                    let n = d.parse::<usize>().map_err(|_| INVALID)?;
                    limited(n, super::array::CELLS)?;
                    sizes.push(n);
                }
                shape = Some(sizes);
            }
            _ => return Err(INVALID.into()),
        }
    }
    let big = big.ok_or(INVALID)?;
    let fortran = fortran.ok_or(INVALID)?;
    let shape = shape.ok_or(INVALID)?;
    let cols = shape.get(1).copied();
    if cols == Some(0) {
        return Err("NotImplementedError: empty matrix width".into());
    }
    let total = shape[0] * cols.unwrap_or(1);
    limited(total, super::array::CELLS)?;
    if raw.len() != total * 8 {
        return Err(INVALID.into());
    }
    let mut out = vec![0.; total];
    for (i, chunk) in raw.chunks_exact(8).enumerate() {
        let dst = if fortran && let Some(width) = cols {
            (i % shape[0]) * width + i / shape[0]
        } else {
            i
        };
        let field = chunk.try_into().map_err(|_| INVALID)?;
        out[dst] = if big {
            f64::from_be_bytes(field)
        } else {
            f64::from_le_bytes(field)
        };
    }
    Ok((cols, out))
}
