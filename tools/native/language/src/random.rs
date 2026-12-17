//! Deterministic, interpreter-local MT19937 for integer-seeded Python
//! simulations. Never use a predictable constant when entropy is unavailable.
use super::*;
use V::*;
pub struct Generator {
    words: Vec<u32>,
    next: usize,
}

impl Generator {
    fn seeded(seed: i64) -> Self {
        let bits = seed.unsigned_abs();
        let keys = [bits as u32, (bits >> 32) as u32];
        let count = if keys[1] == 0 { 1 } else { 2 };
        let mut words = vec![0u32; 624];
        words[0] = 19650218;
        for i in 1..624 {
            let x = words[i - 1];
            words[i] = 1812433253u32
                .wrapping_mul(x ^ (x >> 30))
                .wrapping_add(i as u32)
        }
        let mut i = 1usize;
        for k in 0..1247 {
            let prev = words[i - 1];
            let factor = if k < 624 { 1664525u32 } else { 1566083941 };
            let mixed = words[i] ^ factor.wrapping_mul(prev ^ (prev >> 30));
            words[i] = if k < 624 {
                mixed
                    .wrapping_add(keys[k % count])
                    .wrapping_add((k % count) as u32)
            } else {
                mixed.wrapping_sub(i as u32)
            };
            i += 1;
            if i == 624 {
                words[0] = words[623];
                i = 1;
            }
        }
        words[0] = 1 << 31;
        Self { words, next: 624 }
    }
    fn word(&mut self) -> u32 {
        if self.next == 624 {
            for i in 0..624 {
                let joined =
                    (self.words[i] & 0x80000000) | (self.words[(i + 1) % 624] & 0x7fffffff);
                self.words[i] = self.words[(i + 397) % 624]
                    ^ (joined >> 1)
                    ^ if joined & 1 == 1 { 0x9908b0df } else { 0 };
            }
            self.next = 0;
        }
        let mut x = self.words[self.next];
        self.next += 1;
        x ^= x >> 11;
        x ^= (x << 7) & 0x9d2c5680;
        x ^= (x << 15) & 0xefc60000;
        x ^ (x >> 18)
    }
    fn bits(&mut self, n: u32) -> u64 {
        if n == 0 {
            0
        } else if n <= 32 {
            (self.word() >> (32 - n)) as u64
        } else {
            let low = self.word();
            (low as u64) | (((self.word() >> (64 - n)) as u64) << 32)
        }
    }
    fn below(&mut self, size: u64) -> R<u64> {
        if size == 0 {
            return Err("ValueError: empty range".into());
        }
        let bits = 64 - size.leading_zeros();
        // Rejection sampling is part of the sequence visible after a seed.
        for _ in 0..1024 {
            let v = self.bits(bits);
            if v < size {
                return Ok(v);
            }
        }
        Err("RuntimeError: random sampling limit".into())
    }
}
impl Vm<'_> {
    pub fn random(&mut self, n: &str, a: &[V]) -> R<V> {
        if let ("random.seed", [seed]) = (n, a) {
            self.rng = Some(Generator::seeded(seed.int()?));
            return Ok(Nil);
        }
        let rng = self
            .rng
            .as_mut()
            .ok_or("NotImplementedError: random requires an integer seed")?;
        Ok(match (n, a) {
            ("random.random", []) => {
                F(((rng.bits(27) << 26) | rng.bits(26)) as f64 / 9007199254740992.)
            }
            ("random.getrandbits", [I(k)]) if (0..=63).contains(k) => I(rng.bits(*k as u32) as i64),
            ("random.randint" | "random.randrange", [I(l), I(r)]) => {
                let width = i128::from(*r) - i128::from(*l) + i128::from(n == "random.randint");
                let size = u64::try_from(width).map_err(|_| "ValueError: invalid range")?;
                I((i128::from(*l) + rng.below(size)? as i128) as i64)
            }
            ("random.randrange", [I(r)]) if *r >= 0 => I(rng.below(*r as u64)? as i64),
            ("random.choice", [v]) => {
                if let Obj(i) = v
                    && let Object::Seq('[' | '(', vals) = &self.arena[*i]
                {
                    if vals.is_empty() {
                        return Err("IndexError: empty sequence".into());
                    }
                    return Ok(vals[rng.below(vals.len() as u64)? as usize].clone());
                }
                if !matches!(v, S(_) | Bytes(_)) {
                    return Err("TypeError: expected sequence".into());
                }
                let vals = self.items(v)?;
                if vals.is_empty() {
                    return Err("IndexError: empty sequence".into());
                }
                let rng = self.rng.as_mut().ok_or("RuntimeError: missing seed")?;
                vals[rng.below(vals.len() as u64)? as usize].clone()
            }
            _ => return Err(format!("NotImplementedError: {n} arguments").into()),
        })
    }
}
