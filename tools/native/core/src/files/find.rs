//! Parse once, including branches which short-circuit at run time. Predicates
//! have implicit AND precedence. Explicit output actions run at their position.
use super::{Context, Node, matches};
use crate::{MAX_BYTES, Output, Result};
use alloc::{string::String, vec::Vec};

type Expression<'a> = Vec<Vec<(bool, Test<'a>)>>;

enum Test<'a> {
    True,
    Directory(bool),
    Name(&'a str, bool),
    Perm(char, u16),
    Size(char, usize, usize),
    Print(u8),
    Group(Expression<'a>),
}

struct Parser<'a> {
    args: &'a [String],
    min: usize,
    max: usize,
    print: bool,
}

impl<'a> Parser<'a> {
    fn take(&mut self) -> Result<&'a str> {
        let (head, tail) = self.args.split_first().ok_or("find: missing operand")?;
        self.args = tail;
        Ok(head)
    }

    fn expr(&mut self, depth: usize) -> Result<Expression<'a>> {
        if depth > 12 {
            return Err("find: nesting limit".into());
        }
        let mut alternatives = Vec::new();
        let mut terms = Vec::new();
        let mut expect = true;
        let mut invert = false;
        loop {
            let token = if self.args.is_empty() {
                if depth > 0 {
                    return Err("find: missing ')'".into());
                }
                break;
            } else {
                self.take()?
            };
            let test = match token {
                ")" if depth > 0 => break,
                "-not" | "!" => {
                    invert = !invert;
                    expect = true;
                    continue;
                }
                "-a" | "-and" | "-o" | "-or" => {
                    if expect {
                        return Err("find: missing left operand".into());
                    }
                    if matches!(token, "-o" | "-or") {
                        alternatives.push(core::mem::take(&mut terms));
                    }
                    expect = true;
                    continue;
                }
                "(" => Test::Group(self.expr(depth + 1)?),
                "-maxdepth" | "-mindepth" => {
                    let n = self.take()?.parse().map_err(|_| "find: invalid depth")?;
                    if token == "-maxdepth" {
                        self.max = n;
                    } else {
                        self.min = n;
                    }
                    Test::True
                }
                "-type" => Test::Directory(match self.take()? {
                    "f" => false,
                    "d" => true,
                    _ => return Err("find: unsupported type".into()),
                }),
                "-name" | "-path" => Test::Name(self.take()?, token == "-path"),
                "-perm" => {
                    let arg = self.take()?;
                    let (op, mode) = prefix(arg, '/');
                    let bits = u16::from_str_radix(mode, 8)
                        .ok()
                        .filter(|v| *v <= 0o7777)
                        .ok_or("find: invalid mode")?;
                    Test::Perm(op, bits)
                }
                "-size" => {
                    let (op, value) = prefix(self.take()?, '+');
                    let (count, unit) = match value.as_bytes().last() {
                        Some(b'c') => (&value[..value.len() - 1], 1),
                        Some(b'w') => (&value[..value.len() - 1], 2),
                        Some(b'b') => (&value[..value.len() - 1], 512),
                        Some(b'k') => (&value[..value.len() - 1], 1024),
                        Some(b'M') => (&value[..value.len() - 1], 1 << 20),
                        Some(b'G') => (&value[..value.len() - 1], 1 << 30),
                        _ => (value, 512),
                    };
                    if !count.bytes().all(|c| c.is_ascii_digit()) {
                        return Err("find: invalid size".into());
                    }
                    Test::Size(op, count.parse().map_err(|_| "find: invalid size")?, unit)
                }
                "-print" | "-print0" => {
                    self.print = true;
                    Test::Print(if token == "-print0" { 0 } else { b'\n' })
                }
                _ => return Err(format!("find: unsupported predicate {token}")),
            };
            terms.push((invert, test));
            expect = false;
            invert = false;
        }
        if expect {
            return Err("find: missing predicate".into());
        }
        alternatives.push(terms);
        Ok(alternatives)
    }
}

fn prefix(s: &str, other: char) -> (char, &str) {
    if let Some(tail) = s.strip_prefix('-') {
        ('-', tail)
    } else if let Some(tail) = s.strip_prefix(other) {
        (other, tail)
    } else {
        ('=', s)
    }
}

fn print(node: &Node, sep: u8, out: &mut Vec<u8>) -> Result<()> {
    if out.len() + node.display.len() + 1 > MAX_BYTES {
        return Err("output limit".into());
    }
    out.extend_from_slice(node.display.as_bytes());
    out.push(sep);
    Ok(())
}

fn evaluate(expr: &Expression<'_>, n: &Node, out: &mut Vec<u8>) -> Result<bool> {
    'or: for terms in expr {
        for (negate, test) in terms {
            let yes = match *test {
                Test::True => true,
                Test::Directory(dir) => n.info.dir == dir,
                Test::Name(pattern, path) => {
                    let base = n.display.trim_end_matches('/');
                    let name = if path {
                        &n.display
                    } else if base.is_empty() {
                        "/"
                    } else {
                        base.rsplit('/').next().unwrap()
                    };
                    matches(pattern, name)
                }
                Test::Perm(op, mask) => match op {
                    '-' => n.info.mode & mask == mask,
                    '/' => mask == 0 || n.info.mode & mask != 0,
                    _ => n.info.mode & 0o7777 == mask,
                },
                Test::Size(op, count, unit) => {
                    let size = if n.info.dir { 4096 } else { n.info.len };
                    let size = size.div_ceil(unit);
                    match op {
                        '+' => size > count,
                        '-' => size < count,
                        _ => size == count,
                    }
                }
                Test::Print(sep) => {
                    print(n, sep, out)?;
                    true
                }
                Test::Group(ref expr) => evaluate(expr, n, out)?,
            };
            if yes == *negate {
                continue 'or;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn run(ctx: &mut Context<'_>, args: &[String]) -> Result<Output> {
    let args = match args {
        [opt, rest @ ..] if opt == "--" => rest,
        _ => args,
    };
    let n = args
        .iter()
        .take_while(|s| !s.starts_with('-') && !matches!(s.as_str(), "!" | "(" | ")"))
        .count();
    let mut parser = Parser {
        args: &args[n..],
        min: 0,
        max: usize::MAX,
        print: false,
    };
    let expr = if parser.args.is_empty() {
        vec![vec![(false, Test::True)]]
    } else {
        parser.expr(0)?
    };
    let mut out = Vec::new();
    for root in args[..n]
        .iter()
        .map(String::as_str)
        .chain((n == 0).then_some("."))
    {
        for node in ctx.walk(root, parser.max, true)? {
            if ctx.fs.cancelled() {
                return Ok(Output::error(130, "cancelled"));
            }
            if node.depth >= parser.min && evaluate(&expr, &node, &mut out)? && !parser.print {
                print(&node, b'\n', &mut out)?;
            }
        }
    }
    Ok(Output::bytes(out))
}
