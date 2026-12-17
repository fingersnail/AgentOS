//! Pure in-memory hash functions with cooperative cancellation between
//! PBKDF2 iterations. Passwords and plaintext never leave the workspace.
use super::*;
use crate::builtins::arg;
use V::*;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
fn bytes(x: &V) -> R<&[u8]> {
    if let Bytes(b) = x {
        Ok(b)
    } else {
        Err("TypeError: bytes required".into())
    }
}
pub fn hex(input: &[u8]) -> R<String> {
    limited(input.len() * 2, MAX)?;
    let mut s = String::with_capacity(input.len() * 2);
    for b in input {
        for x in [b >> 4, b & 15] {
            s.push(b"0123456789abcdef"[x as usize] as char)
        }
    }
    Ok(s)
}
pub fn unhex(input: &str) -> R<V> {
    let mut buf = vec![];
    let mut hi = None;
    for c in input.chars() {
        if c.is_ascii_whitespace() && hi.is_none() {
            continue;
        }
        let n = c.to_digit(16).ok_or("ValueError: expected hexadecimal")? as u8;
        if let Some(h) = hi.take() {
            buf.push(h * 16 + n)
        } else {
            hi = Some(n)
        }
    }
    if hi.is_some() {
        return Err("ValueError: odd hex length".into());
    }
    Ok(Bytes(buf.into()))
}
impl Vm<'_> {
    pub fn hash_call(&mut self, n: &str, a: Vec<V>, mut kw: Kw) -> R<V> {
        match n {
            "hashlib.sha256" if a.len() <= 1 && kw.is_empty() => {
                let mut hash = Sha256::new();
                if let Some(x) = a.first() {
                    hash.update(bytes(x)?)
                }
                self.alloc(Object::Hash(Box::new(hash)))
            }
            "hashlib.pbkdf2_hmac" if a.len() >= 4 && a.len() <= 5 => {
                let method = arg(&a, 0)?.string()?;
                if method != "sha256" {
                    return Err("NotImplementedError: PBKDF2 digest".into());
                }
                let password = bytes(&a[1])?;
                let salt = bytes(&a[2])?;
                let rounds = a[3].int()?;
                let len = a
                    .get(4)
                    .cloned()
                    .or_else(|| kw.remove("dklen"))
                    .unwrap_or(I(32))
                    .int()?;
                if !kw.is_empty() {
                    return Err("TypeError: PBKDF2 arguments".into());
                }
                if rounds <= 0 || len <= 0 {
                    return Err("ValueError: invalid PBKDF2 parameters".into());
                }
                limited(len as usize, 4096)?;
                let blocks = (len as usize).div_ceil(32);
                limited((rounds as usize).saturating_mul(blocks), 1_000_000)?;
                let prf =
                    Hmac::<Sha256>::new_from_slice(password).map_err(|_| "ValueError: hash key")?;
                let mut key = Vec::new();
                for block in 1..=blocks {
                    let mut mac = prf.clone();
                    mac.update(salt);
                    mac.update(&(block as u32).to_be_bytes());
                    let mut u = mac.finalize().into_bytes();
                    let mut result = u;
                    for j in 1..rounds {
                        if j % 256 == 1 {
                            self.tick()?
                        }
                        let mut mac = prf.clone();
                        mac.update(&u);
                        u = mac.finalize().into_bytes();
                        for (b, x) in result.iter_mut().zip(u) {
                            *b ^= x
                        }
                    }
                    key.extend_from_slice(&result);
                }
                key.truncate(len as usize);
                Ok(Bytes(key.into()))
            }
            _ => Err(format!("NotImplementedError: {n} or its arguments").into()),
        }
    }
    pub fn hash_method(&mut self, i: usize, n: &str, a: &[V]) -> R<V> {
        let Object::Hash(hash) = &mut self.arena[i] else {
            unreachable!()
        };
        match n {
            "update" if a.len() == 1 => {
                hash.update(bytes(&a[0])?);
                Ok(Nil)
            }
            "digest" if a.is_empty() => {
                Ok(Bytes(hash.as_ref().clone().finalize().as_slice().into()))
            }
            "hexdigest" if a.is_empty() => Ok(V::text(hex(&hash.as_ref().clone().finalize())?)),
            _ => Err(format!("AttributeError: sha256.{n}").into()),
        }
    }
}
