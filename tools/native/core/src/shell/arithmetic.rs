//! Read-only shell arithmetic. Variable values have to be numbers. In
//! particular they never cause a second evaluation of shell source.
use super::*;

pub(super) fn evaluate(source: &str, session: &Session) -> Result<i64> {
    if source.len() > 4096 {
        return Err("arithmetic length limit".into());
    }
    let mut p = Parser {
        rest: source.trim(),
        session,
        budget: 512,
    };
    if p.rest.is_empty() {
        return Ok(0);
    }
    let value = p.expression(0, 0, true)?;
    if !p.rest.is_empty() {
        return Err("unsupported arithmetic expression".into());
    }
    Ok(value)
}

fn number(s: &str) -> Result<i64> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    let negative = s.starts_with('-');
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (digits, base) = if let Some(v) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (v, 16)
    } else if s.starts_with('0') {
        (s, 8)
    } else {
        (s, 10)
    };
    if digits.is_empty() || !digits.as_bytes()[0].is_ascii_hexdigit() {
        return Err("arithmetic: expected an integer".into());
    }
    let n = u64::from_str_radix(digits, base).map_err(|_| "arithmetic: invalid integer")? as i64;
    Ok(if negative { n.wrapping_neg() } else { n })
}

struct Parser<'a> {
    rest: &'a str,
    session: &'a Session,
    budget: usize,
}

impl Parser<'_> {
    fn expression(&mut self, min: u8, depth: usize, active: bool) -> Result<i64> {
        if depth >= 20 || self.budget == 0 {
            return Err("arithmetic limit".into());
        }
        self.budget -= 1;
        self.rest = self.rest.trim_start();
        let mut left = match self.rest.as_bytes().first().copied() {
            Some(b'(') => {
                self.rest = &self.rest[1..];
                let n = self.expression(0, depth + 1, active)?;
                self.rest = self.rest.strip_prefix(')').ok_or("arithmetic: missing )")?;
                n
            }
            Some(sign @ (b'-' | b'+' | b'~' | b'!')) => {
                self.reject_assignment()?;
                self.rest = &self.rest[1..];
                let n = self.expression(11, depth + 1, active)?;
                match sign {
                    b'-' => n.wrapping_neg(),
                    b'!' => (n == 0) as i64,
                    b'~' => !n,
                    _ => n,
                }
            }
            Some(_) => self.operand(active)?,
            None => return Err("arithmetic: missing operand".into()),
        };
        loop {
            self.rest = self.rest.trim_start();
            self.reject_assignment()?;
            // Longest match first. All these operators associate to the left.
            let Some((op, rank)) = [
                ("||", 1),
                ("&&", 2),
                ("==", 6),
                ("!=", 6),
                ("<=", 7),
                (">=", 7),
                ("<<", 8),
                (">>", 8),
                ("|", 3),
                ("^", 4),
                ("&", 5),
                ("<", 7),
                (">", 7),
                ("+", 9),
                ("-", 9),
                ("*", 10),
                ("/", 10),
                ("%", 10),
            ]
            .into_iter()
            .find(|(op, _)| self.rest.starts_with(op)) else {
                break;
            };
            if rank < min {
                break;
            }
            self.rest = &self.rest[op.len()..];
            let enabled = active && !(op == "||" && left != 0 || op == "&&" && left == 0);
            let right = self.expression(rank + 1, depth + 1, enabled)?;
            if !active {
                continue;
            }
            left = match op {
                "+" => left.wrapping_add(right),
                "-" => left.wrapping_sub(right),
                "*" => left.wrapping_mul(right),
                "/" | "%" if right == 0 => return Err("arithmetic: division by zero".into()),
                "/" => left.wrapping_div(right),
                "%" => left.wrapping_rem(right),
                "<<" => left.wrapping_shl(right as u32),
                ">>" => left.wrapping_shr(right as u32),
                "&" => left & right,
                "|" => left | right,
                "^" => left ^ right,
                "==" => (left == right) as i64,
                "!=" => (left != right) as i64,
                "<" => (left < right) as i64,
                ">" => (left > right) as i64,
                "<=" => (left <= right) as i64,
                ">=" => (left >= right) as i64,
                "&&" => (left != 0 && right != 0) as i64,
                "||" => (left != 0 || right != 0) as i64,
                _ => return Err("arithmetic operator".into()),
            };
        }
        Ok(left)
    }
    fn reject_assignment(&self) -> Result<()> {
        if self.rest.starts_with("++") || self.rest.starts_with("--") {
            return Err("arithmetic: increment and decrement unsupported".into());
        }
        Ok(())
    }
    fn operand(&mut self, active: bool) -> Result<i64> {
        let parameter = self.rest.starts_with('$');
        let word = self.rest.strip_prefix('$').unwrap_or(self.rest);
        let name = if parameter && word.starts_with('{') {
            let (name, tail) = word[1..].split_once('}').ok_or("arithmetic: missing }")?;
            self.rest = tail;
            name
        } else {
            let len = if parameter && word.starts_with(['?', '#']) {
                1
            } else {
                word.bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count()
            };
            self.rest = &word[len..];
            &word[..len]
        };
        if name.is_empty() {
            return Err("arithmetic: missing operand".into());
        }
        let value = if name.as_bytes()[0].is_ascii_digit() {
            if !parameter {
                return number(name);
            }
            let index = name
                .parse::<usize>()
                .map_err(|_| "arithmetic: invalid argument")?;
            self.session.positional.get(index)
        } else if parameter && name == "#" {
            return Ok(self.session.positional.len().saturating_sub(1) as i64);
        } else if parameter && name == "?" {
            return Ok(i64::from(self.session.status));
        } else if ident(name) {
            self.session.value(name)
        } else {
            return Err("arithmetic: invalid parameter".into());
        };
        if !active {
            return Ok(0);
        }
        match value {
            Some(v) if v.len() <= 4096 => number(v),
            Some(_) => Err("arithmetic value limit".into()),
            None if self.session.nounset => Err(format!("{name}: unbound variable")),
            None => Ok(0),
        }
    }
}
