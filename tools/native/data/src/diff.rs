//! Line comparison over bytes. Keep partial final lines distinct.
use super::*;
use core::ops::Range;

type Change = (Range<usize>, Range<usize>);

fn changes(cancel: Cancel, a: &[&[u8]], b: &[&[u8]]) -> Result<Vec<Change>> {
    let start = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let end = a[start..]
        .iter()
        .rev()
        .zip(b[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&a[start..a.len() - end], &b[start..b.len() - end]);
    if a.is_empty() || b.is_empty() {
        return Ok(vec![(start..start + a.len(), start..start + b.len())]);
    }
    // Store only the edit direction for each cell and two scores per column.
    // Bound the work on unrelated files even with thousands of tiny lines.
    let cells = a
        .len()
        .checked_mul(b.len())
        .filter(|n| *n <= 8 * LIMIT)
        .ok_or("comparison limit")?;
    let mut step = vec![0u8; cells];
    let mut score = vec![0u32; b.len() + 1];
    let mut budget = Budget::new(cancel);
    for (i, x) in a.iter().enumerate().rev() {
        let mut diag = 0;
        for (j, y) in b.iter().enumerate().rev() {
            budget.tick()?;
            let old = score[j];
            if x == y {
                score[j] = diag + 1;
            } else if old >= score[j + 1] {
                step[i * b.len() + j] = 1
            } else {
                step[i * b.len() + j] = 2;
                score[j] = score[j + 1];
            }
            diag = old;
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut chunks = vec![];
    while i < a.len() || j < b.len() {
        let (u, v) = (i, j);
        while i < a.len() || j < b.len() {
            if i == a.len() {
                j = b.len();
                break;
            }
            if j == b.len() {
                i = a.len();
                break;
            }
            match step[i * b.len() + j] {
                1 => i += 1,
                2 => j += 1,
                _ => break,
            }
        }
        if u != i || v != j {
            chunks.push((start + u..start + i, start + v..start + j))
        }
        i += 1;
        j += 1;
    }
    Ok(chunks)
}

fn line(c: &mut Context, prefix: &[u8], s: &[u8]) -> Result<()> {
    c.emit(prefix)?;
    c.emit(s)?;
    if !s.ends_with(b"\n") {
        c.emit(b"\n\\ No newline at end of file\n")?
    }
    Ok(())
}
fn span(r: &Range<usize>, unified: bool) -> String {
    match (r.len(), unified) {
        (1, _) => (r.start + 1).to_string(),
        (0, false) => r.start.to_string(),
        (0, true) => format!("{},0", r.start),
        (n, true) => format!("{},{}", r.start + 1, n),
        (_, false) => format!("{},{}", r.start + 1, r.end),
    }
}
fn unified(
    c: &mut Context,
    x: &[&[u8]],
    y: &[&[u8]],
    mut edits: &[Change],
    context: usize,
) -> Result<()> {
    while !edits.is_empty() {
        let mut stop = 1;
        while stop < edits.len() && edits[stop].0.start - edits[stop - 1].0.end <= 2 * context {
            stop += 1
        }
        let (first, last) = (&edits[0], &edits[stop - 1]);
        let a = first.0.start.saturating_sub(context)..(last.0.end + context).min(x.len());
        let b = first.1.start.saturating_sub(context)..(last.1.end + context).min(y.len());
        c.emit(format!("@@ -{} +{} @@\n", span(&a, true), span(&b, true)).as_bytes())?;
        let mut pos = a.start;
        for (old, new) in &edits[..stop] {
            for s in &x[pos..old.start] {
                line(c, b" ", s)?
            }
            for s in &x[old.clone()] {
                line(c, b"-", s)?
            }
            for s in &y[new.clone()] {
                line(c, b"+", s)?
            }
            pos = old.end
        }
        for s in &x[pos..a.end] {
            line(c, b" ", s)?
        }
        edits = &edits[stop..];
    }
    Ok(())
}

pub(super) struct Args<'a> {
    paths: Vec<&'a str>,
    labels: Vec<&'a str>,
    context: Option<usize>,
    brief: bool,
    text: bool,
}
impl<'a> Args<'a> {
    pub(super) fn parse(a: &[&'a str]) -> Result<Self> {
        let mut paths = vec![];
        let mut labels = vec![];
        let mut context = None;
        let (mut brief, mut text) = (false, false);
        let mut args = a.iter().copied();
        while let Some(arg) = args.next() {
            match arg {
                "--" => {
                    paths.extend(args);
                    break;
                }
                "-u" | "--unified" => context = Some(3),
                "-q" | "--brief" => brief = true,
                "-a" | "--text" => text = true,
                "-L" | "--label" => labels.push(args.next().ok_or("missing label")?),
                s if s.starts_with("-U") || s.starts_with("--unified=") => {
                    let n = match s
                        .strip_prefix("-U")
                        .or_else(|| s.strip_prefix("--unified="))
                    {
                        Some("") => args.next().ok_or("missing context")?,
                        Some(n) => n,
                        _ => return Err("invalid context".into()),
                    };
                    context = Some(
                        n.parse::<usize>()
                            .ok()
                            .filter(|n| *n <= LIMIT)
                            .ok_or("invalid context")?,
                    )
                }
                s if s.starts_with('-') && s != "-" => return Err(format!("unknown option {s}")),
                _ => paths.push(arg),
            }
        }
        if paths.len() != 2 || labels.len() > 2 {
            return Err("expected two files".into());
        }

        Ok(Self {
            paths,
            labels,
            context,
            brief,
            text,
        })
    }
    pub(super) fn inputs(&self) -> Inputs<'a> {
        Inputs::data(&self.paths)
    }
}
impl Args<'_> {
    pub(super) fn run(self, c: &mut Context) -> Result<()> {
        let Self {
            paths,
            labels,
            context,
            brief,
            text,
        } = self;
        if paths == ["-", "-"] {
            return Ok(());
        }
        let x = c.input(paths[0])?;
        let y = c.input(paths[1])?;
        if x == y {
            return Ok(());
        }
        c.status = 1;
        let left = labels.first().copied().unwrap_or(paths[0]);
        let right = labels.get(1).copied().unwrap_or(paths[1]);
        if brief || (!text && (x.contains(&0) || y.contains(&0))) {
            let prefix = if brief { "Files" } else { "Binary files" };
            return c.emit(format!("{prefix} {left} and {right} differ\n").as_bytes());
        }
        let split = |b: &[u8]| b.iter().filter(|v| **v == b'\n').count();
        if split(&x) + split(&y) > 131072 {
            return Err("line count limit".into());
        }
        let x: Vec<_> = x.split_inclusive(|v| *v == 10).collect();
        let y: Vec<_> = y.split_inclusive(|v| *v == 10).collect();
        let edits = changes(c.cancel, &x, &y)?;
        if let Some(n) = context {
            // v1 carries modes and bytes only. Never invent a modification time.
            c.emit(format!("--- {left}\n+++ {right}\n").as_bytes())?;
            return unified(c, &x, &y, &edits, n);
        }
        for (a, b) in edits {
            let op = if a.is_empty() {
                'a'
            } else if b.is_empty() {
                'd'
            } else {
                'c'
            };
            c.emit(format!("{}{op}{}\n", span(&a, false), span(&b, false)).as_bytes())?;
            for s in &x[a] {
                line(c, b"< ", s)?
            }
            if op == 'c' {
                c.emit(b"---\n")?
            }
            for s in &y[b] {
                line(c, b"> ", s)?
            }
        }
        Ok(())
    }
}
