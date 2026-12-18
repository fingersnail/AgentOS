//! Descriptors are opened in source order, once per command or compound
//! stage. Explicit input wins over a pipe without consuming the parent.
use super::*;
use core::slice::Iter;

// Keep words unevaluated. The shell expands command arguments before it
// opens descriptors, even if a redirect precedes the first argument.
pub(super) enum Redirect<'a> {
    String(&'a str),
    Document(&'a str, bool),
    CopyError,
    CopyOutput,
    File(&'static str, &'a str),
}

impl<'a> Redirect<'a> {
    pub fn parse(token: &Token, it: &mut Iter<'a, Token>) -> Result<Self> {
        Ok(match token {
            Op("2>&1") => Self::CopyError,
            Op("1>&2" | ">&2") => Self::CopyOutput,
            Op("<<" | "<<-") => match it.next() {
                Some(Here(body, expand)) => Self::Document(body, *expand),
                _ => return Err("missing here-document".into()),
            },
            Op("<<<") => match it.next() {
                Some(Word(w, _)) => Self::String(w),
                _ => return Err("missing here-string".into()),
            },
            Op(op @ (">" | ">>" | "2>" | "2>>" | "<")) => match it.next() {
                Some(Word(w, _)) => Self::File(op, w),
                _ => return Err("missing redirect operand".into()),
            },
            Op(op) => return Err(format!("unsupported operator {op}")),
            Here(..) => return Err("unexpected here-document".into()),
            Word(..) => return Err("expected redirect".into()),
        })
    }
}

#[derive(Clone, PartialEq)]
enum Sink {
    Stdout,
    Stderr,
    File(String, bool),
}

pub(super) struct Redirects {
    pub input: Option<Vec<u8>>,
    dst: Sink,
    err: Sink,
}
impl Default for Redirects {
    fn default() -> Self {
        Self {
            input: None,
            dst: Sink::Stdout,
            err: Sink::Stderr,
        }
    }
}
impl Redirects {
    /// Only a private stdout overwrite can be published as one revision.
    /// Shared and append descriptors still need ordered channel merging.
    pub fn destination(&self) -> Option<&str> {
        match &self.dst {
            Sink::File(p, false) if p != "/dev/null" && self.dst != self.err => Some(p),
            _ => None,
        }
    }
    pub fn stdout(&self) -> bool {
        matches!(self.dst, Sink::Stdout)
    }
    pub fn combined(&self, parent: bool, piped: bool) -> bool {
        self.dst == self.err
            || (parent && !piped && self.stdout() && matches!(self.err, Sink::Stderr))
    }
    pub fn open(
        &mut self,
        ctx: &mut Context<'_>,
        redirect: Redirect<'_>,
        expansion: &mut Expansion,
        stdin: &mut Input<'_>,
    ) -> Result<()> {
        let Self { input, dst, err } = self;
        match redirect {
            Redirect::String(w) => {
                let mut data = ctx.scalar(w, false, expansion, stdin)?.into_bytes();
                data.push(b'\n');
                *input = Some(data);
            }
            Redirect::Document(body, expand) => {
                *input = Some(if expand {
                    ctx.scalar(body, true, expansion, stdin)?.into_bytes()
                } else {
                    body.as_bytes().to_vec()
                });
            }
            Redirect::CopyError => *err = dst.clone(),
            Redirect::CopyOutput => *dst = err.clone(),
            Redirect::File(op, w) => {
                let mut redirects = ctx.words(w, expansion, stdin)?;
                if redirects.len() != 1 {
                    return Err("ambiguous redirect".into());
                }
                let s = redirects.pop().unwrap();
                let p = if s == "/dev/null" { s } else { ctx.path(&s)? };
                if op == "<" {
                    *input = Some(if p == "/dev/null" {
                        vec![]
                    } else {
                        ctx.read(&p)?
                    })
                } else {
                    let append = op.ends_with(">>");
                    // Open before executing the command. A failed append
                    // must not run its producer, even for an empty stream.
                    if p != "/dev/null" {
                        ctx.write(&p, &[], append)?
                    }
                    if op.starts_with('2') {
                        *err = Sink::File(p, append)
                    } else {
                        *dst = Sink::File(p, append)
                    }
                }
            }
        }
        Ok(())
    }
    pub fn finish(
        self,
        ctx: &mut Context<'_>,
        mut output: Output,
        expansion: Expansion,
        piped: bool,
    ) -> Result<Output> {
        let Self { dst, err, .. } = self;
        let mut written = None;
        let stdout = core::mem::take(&mut output.stdout);
        let stderr = core::mem::take(&mut output.stderr);
        if ctx.combined && !piped {
            output.stdout = expansion.diagnostics;
        } else {
            output.stderr = expansion.diagnostics;
        }
        for (target, mut data) in [(dst, stdout), (err, stderr)] {
            match target {
                Sink::Stdout => collect(&mut output.stdout, &mut data),
                Sink::Stderr => collect(&mut output.stderr, &mut data),
                Sink::File(p, append) if p != "/dev/null" && !data.is_empty() => {
                    ctx.write(&p, data, append || written.as_ref() == Some(&p))?;
                    written = Some(p);
                }
                _ => {}
            }
        }
        Ok(output)
    }
}
