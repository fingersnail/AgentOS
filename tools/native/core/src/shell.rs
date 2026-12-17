use super::*;
mod expand;
pub(crate) mod input;
use expand::Expansion;
#[derive(PartialEq, Debug, Clone)]
enum Token {
    Word(String, u32),
    Op(&'static str),
    Here(String, bool),
}
use Token::*;

/// A saved shell turn owns the parsed input, command budget and output.
/// Suspending never replays side effects or borrows a worker's stack.
pub struct Script {
    session: Session,
    tokens: Vec<Token>,
    cursor: Cursor,
    fuel: usize,
    combined: bool,
}
pub enum Step {
    Done(Session, Output),
    Sleep { script: Script, nanoseconds: u64 },
}
struct Cursor {
    out: Output,
    published: usize,
    flow: &'static str,
    branches: Vec<Branch>,
    active: bool,
    index: usize,
}

#[derive(PartialEq)]
enum Phase {
    Condition,
    Then,
    Else,
}

// A conditional is one operand of the surrounding AND/OR list. Preserve
// its decision and the selected arm across timers and nested conditions.
struct Branch {
    parent: bool,
    enabled: bool,
    selected: bool,
    phase: Phase,
    tested: bool,
    invert: bool,
}

// A command normally produces a single buffer. Keep its allocation until
// concatenation is actually needed, including across descriptor routing.
fn collect(dst: &mut Vec<u8>, src: &mut Vec<u8>) {
    if dst.is_empty() {
        *dst = core::mem::take(src);
    } else {
        dst.append(src);
    }
}

fn accepts(flow: &str, status: i32) -> bool {
    match flow {
        "&&" => status == 0,
        "||" => status != 0,
        _ => true,
    }
}

// Only a command-position keyword closes a compound command. Find the
// operator before entering the body: "set -e" is suppressed for the whole
// body when its result is tested by && or ||.
fn compound_end(tokens: &[Token], open: &str, close: &str) -> Result<(usize, &'static str)> {
    let mut depth = 0usize;
    let mut start = true;
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Word(w, _) if start => {
                if w == open || close == "done" && matches!(w.as_str(), "for" | "while" | "until") {
                    depth += 1;
                } else if w == close {
                    depth = depth.checked_sub(1).ok_or("unexpected keyword")?;
                    if depth == 0 {
                        let op = match tokens.get(i + 1) {
                            None => ";",
                            Some(Op(op @ ("&&" | "||" | ";"))) => *op,
                            _ => return Err(format!("unsupported operator after {close}")),
                        };
                        if op != ";" && i + 2 >= tokens.len() {
                            return Err("unfinished conditional list".into());
                        }
                        return Ok((i, op));
                    }
                }
                start = matches!(
                    w.as_str(),
                    "if" | "then" | "elif" | "else" | "do" | "!" | "while" | "until"
                );
            }
            _ => start = matches!(t, Op(";" | "&&" | "||" | "&" | "|")),
        }
    }
    Err(format!("missing {close}"))
}
impl Default for Cursor {
    fn default() -> Self {
        Self {
            out: Output::default(),
            published: 0,
            flow: ";",
            branches: vec![],
            active: true,
            index: 0,
        }
    }
}
impl Script {
    pub fn new(session: Session, source: &str) -> Result<Self> {
        Self::parse(session, source, 1)
    }
    /// The worker supplies a whole stdin group to the native Bash frontend.
    /// Its opening brace occupies line one. Keep the caller's bytes intact
    /// and allow input commands to consume the terminal independently.
    pub fn bash_group(mut session: Session, source: &str) -> Result<Self> {
        session.positional[0] = "/bin/bash".into();
        Self::parse(session, source, 2)
    }
    fn parse(mut session: Session, source: &str, first: u32) -> Result<Self> {
        if source.len() > MAX_BYTES || source.contains('\0') {
            return Err("invalid shell input".into());
        }
        session.exiting = false;
        Ok(Self {
            session,
            tokens: lex(source, first)?,
            cursor: Cursor::default(),
            fuel: 4096,
            combined: false,
        })
    }
    /// The guest delivers a single byte stream. Join at shell command
    /// boundaries so earlier diagnostics precede later commands' output.
    pub fn with_combined_output(mut self) -> Self {
        self.combined = true;
        self
    }
    /// Hand the activity owner only the bytes since the previous suspension.
    /// Removing bytes never replenishes the script's output budget.
    pub fn take_output(&mut self) -> Output {
        let out = core::mem::take(&mut self.cursor.out);
        self.cursor.published += out.stdout.len() + out.stderr.len();
        self.cursor.out.status = out.status;
        out
    }
    pub fn advance(mut self, fs: &mut dyn Workspace) -> Step {
        let mut ctx = Context {
            fs,
            session: &mut self.session,
            left: self.fuel,
            depth: 1,
            combined: self.combined,
            delay: None,
        };
        let mut input = Input::default();
        input.terminal = ctx.fs.terminal().is_some();
        let out = ctx.resume_block(&self.tokens, &mut input, Some(&mut self.cursor), false);
        self.fuel = ctx.left;
        if let Some(nanoseconds) = ctx.delay.filter(|n| *n > 0) {
            return Step::Sleep {
                script: self,
                nanoseconds,
            };
        }
        let out = out.unwrap_or_else(|e| Output::error(1, e));
        self.session.status = out.status;
        Step::Done(self.session, out)
    }
}

pub(super) fn sleep_until(clock: &dyn Timer, ns: u64, stopped: impl Fn() -> bool) -> Result<bool> {
    let until = clock
        .now_ns()
        .checked_add(ns)
        .ok_or("sleep: deadline overflow")?;
    loop {
        if stopped() {
            return Ok(false);
        }
        if clock.now_ns() >= until {
            return Ok(true);
        }
        clock.wait_until_ns(until);
    }
}

pub(super) fn duration(args: &[String]) -> Result<u64> {
    if args.is_empty() {
        return Err("sleep: missing operand".into());
    }
    fn parse(s: &str) -> Option<u64> {
        let (v, unit) = match s.as_bytes().last()? {
            b's' => (&s[..s.len() - 1], 1u64),
            b'm' => (&s[..s.len() - 1], 60),
            b'h' => (&s[..s.len() - 1], 3600),
            b'd' => (&s[..s.len() - 1], 86400),
            _ => (s, 1),
        };
        let (whole, fraction) = v.split_once('.').unwrap_or((v, ""));
        if (whole.is_empty() && fraction.is_empty())
            || fraction.len() > 9
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let seconds = if whole.is_empty() {
            0
        } else {
            whole.parse::<u64>().ok()?
        };
        let nanos = if fraction.is_empty() {
            0
        } else {
            fraction.parse::<u64>().ok()? * 10u64.pow(9 - fraction.len() as u32)
        };
        seconds
            .checked_mul(1_000_000_000)?
            .checked_add(nanos)?
            .checked_mul(unit)
    }
    args.iter()
        .try_fold(0u64, |sum, v| sum.checked_add(parse(v)?))
        .ok_or_else(|| "sleep: invalid interval".into())
}
#[derive(Clone, PartialEq)]
enum Sink {
    Stdout,
    Stderr,
    File(String, bool),
}
// Bodies start after the entire command line. The delimiter undergoes quote
// removal only; any quoted character suppresses expansion in its body.
fn documents<'a>(mut rest: &'a str, tokens: &mut [Token]) -> Result<&'a str> {
    let mut i = 0;
    while i < tokens.len() {
        if !matches!(tokens[i], Op("<<" | "<<-")) {
            i += 1;
            continue;
        }
        let tabs = tokens[i] == Op("<<-");
        let Some(Word(delimiter, _)) = tokens.get(i + 1) else {
            return Err("missing here-document delimiter".into());
        };
        let mut name = String::new();
        let mut quote = None;
        let mut chars = delimiter.chars();
        while let Some(c) = chars.next() {
            if quote == Some(c) {
                quote = None
            } else if quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c)
            } else if c == '\\' && quote != Some('\'') {
                name.push(chars.next().ok_or("invalid delimiter")?)
            } else {
                name.push(c)
            }
        }
        let expand = name == *delimiter;
        let mut body = String::new();
        loop {
            if rest.is_empty() {
                return Err("unterminated here-document".into());
            }
            let (line, next) = rest.split_once('\n').unwrap_or((rest, ""));
            let line = if tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            rest = next;
            if line == name {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
        tokens[i + 1] = Here(body, expand);
        i += 2;
    }
    Ok(rest)
}
fn lex(src: &str, mut physical: u32) -> Result<Vec<Token>> {
    let mut rest = src;
    let mut quote = None;
    let mut word = String::new();
    let mut tokens = vec![];
    let mut line = 0;
    let mut start = physical;
    while !rest.is_empty() {
        if tokens.len() > 4096 {
            return Err("too many tokens".into());
        }
        let ch = rest.chars().next().unwrap();
        if word.is_empty() {
            start = physical;
        }
        physical += u32::from(ch == '\n');
        if ch == '\\' && quote != Some('\'') {
            rest = &rest[1..];
            let n = rest.chars().next().ok_or("unfinished escape")?;
            if n != '\n' {
                word.push('\\');
                word.push(n)
            } else {
                physical += 1;
            }
            rest = &rest[n.len_utf8()..];
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
            word.push(ch);
            rest = &rest[1..];
            continue;
        }
        if rest.starts_with("$(") && quote != Some('\'') {
            let i = close(&rest[2..])? + 3;
            physical += rest[..i].matches('\n').count() as u32;
            word.push_str(&rest[..i]);
            rest = &rest[i..];
            continue;
        }
        if quote.is_none() {
            if word.is_empty() && ch == '#' {
                rest = rest.find('\n').map_or("", |n| &rest[n..]);
                continue;
            }
            let op = [
                "2>&1", "1>&2", ">&2", "2>>", "2>", "&&", "||", ">>", "<<<", "<<-", "<<", ";", "|",
                "<", ">", "\n", "&", "(", ")",
            ]
            .into_iter()
            .find(|o| rest.starts_with(o) && (!o.starts_with(['2', '1']) || word.is_empty()));
            if ch.is_whitespace() || op.is_some() {
                if !word.is_empty() {
                    tokens.push(Word(core::mem::take(&mut word), start))
                }
                if let Some(op) = op {
                    tokens.push(Op(if op == "\n" { ";" } else { op }));
                    rest = &rest[op.len()..];
                    if op == "\n" {
                        let next = documents(rest, &mut tokens[line..])?;
                        physical += rest[..rest.len() - next.len()].matches('\n').count() as u32;
                        rest = next;
                        line = tokens.len();
                    }
                } else {
                    rest = &rest[ch.len_utf8()..]
                }
                continue;
            }
        }
        word.push(ch);
        rest = &rest[ch.len_utf8()..]
    }
    if quote.is_some() {
        return Err("unterminated quote".into());
    }
    if !word.is_empty() {
        tokens.push(Word(word, start))
    }
    Ok(tokens)
}
fn close(s: &str) -> Result<usize> {
    let mut q = None;
    let mut count = 1;
    let mut escape = false;
    for (i, c) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if c == '\\' && q != Some('\'') {
            escape = true;
            continue;
        }
        if q == Some(c) {
            q = None;
            continue;
        }
        if q.is_some() {
            continue;
        }
        match c {
            '\'' | '"' => q = Some(c),
            '(' => count += 1,
            ')' => {
                count -= 1;
                if count == 0 {
                    return Ok(i);
                }
            }
            _ => {}
        }
    }
    Err("unclosed substitution".into())
}
pub(crate) fn ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || i != 0 && c.is_ascii_digit())
}
impl Context<'_> {
    fn simple(
        &mut self,
        t: &[Token],
        stdin: &mut Input<'_>,
        piped: bool,
        stream: Option<(&mut Output, &mut usize)>,
    ) -> Result<Output> {
        let resumable = stream.is_some();
        let mut args = vec![];
        let mut expansion = Expansion::default();
        let mut assignments = 0;
        let mut source_line = 0;
        let mut input = None;
        let mut dst = Sink::Stdout;
        let mut err = Sink::Stderr;
        let mut it = t.iter();
        let mut bytes = 0usize;
        while let Some(a) = it.next() {
            match a {
                Word(w, line) => {
                    let values = if args.len() == assignments
                        && w.split_once('=').is_some_and(|(k, _)| ident(k))
                    {
                        assignments += 1;
                        vec![self.scalar(w, false, &mut expansion)?]
                    } else if args
                        .get(assignments)
                        .is_some_and(|cmd: &String| cmd == "export")
                        && w.contains('=')
                    {
                        vec![self.scalar(w, false, &mut expansion)?]
                    } else {
                        self.words(w, &mut expansion)?
                    };
                    bytes += values.iter().map(String::len).sum::<usize>();
                    if bytes > MAX_BYTES || args.len() + values.len() > MAX_ARGS {
                        return Err("argument limit".into());
                    }
                    if source_line == 0 && args.len() == assignments && !values.is_empty() {
                        source_line = *line;
                    }
                    args.extend(values)
                }
                Op("<<<") => {
                    let Some(Word(w, _)) = it.next() else {
                        return Err("missing here-string".into());
                    };
                    let mut data = self.scalar(w, false, &mut expansion)?.into_bytes();
                    data.push(b'\n');
                    input = Some(data);
                }
                Op("<<" | "<<-") => {
                    let Some(Here(body, expand)) = it.next() else {
                        return Err("missing here-document".into());
                    };
                    input = Some(if *expand {
                        self.scalar(body, true, &mut expansion)?.into_bytes()
                    } else {
                        body.as_bytes().to_vec()
                    });
                }
                Here(..) => return Err("unexpected here-document".into()),
                Op("2>&1") => err = dst.clone(),
                Op("1>&2" | ">&2") => dst = err.clone(),
                Op(op @ (">" | ">>" | "2>" | "2>>" | "<")) => {
                    let Some(Word(w, _)) = it.next() else {
                        return Err("missing redirect operand".into());
                    };
                    let mut redirects = self.words(w, &mut expansion)?;
                    if redirects.len() != 1 {
                        return Err("ambiguous redirect".into());
                    }
                    let s = redirects.pop().unwrap();
                    let p = if s == "/dev/null" { s } else { self.path(&s)? };
                    if *op == "<" {
                        input = Some(if p == "/dev/null" {
                            vec![]
                        } else {
                            self.read(&p)?
                        })
                    } else {
                        let append = op.ends_with(">>");
                        // Open before executing the command. A failed append
                        // must not run its producer, even for an empty stream.
                        if p != "/dev/null" {
                            self.write(&p, &[], append)?
                        }
                        if op.starts_with('2') {
                            err = Sink::File(p, append)
                        } else {
                            dst = Sink::File(p, append)
                        }
                    }
                }
                Op(op) => return Err(format!("unsupported operator {op}")),
            }
        }
        // Redirections and pipelines supply their own stdin. A foreground
        // read or plain cat on a labelled terminal waits for real input.
        if input.is_none()
            && stdin.terminal
            && let Some((out, published)) = stream
            && let Some(tty) = self.fs.terminal()
            && let [cmd, rest @ ..] = &args[assignments..]
            && (cmd == "read"
                || cmd == "cat" && (rest.is_empty() || matches!(rest,[dash] if dash=="-")))
        {
            let flush = |part: Output, total: &mut usize| -> Result<()> {
                *total += part.stdout.len() + part.stderr.len();
                if *total > MAX_BYTES {
                    return Err("output limit".into());
                }
                tty.publish(part)
            };
            flush(core::mem::take(out), published)?;
            if cmd == "cat" {
                let mut data = Vec::new();
                while let Some(line) = tty.read_line()? {
                    if matches!(dst, Sink::Stdout) {
                        flush(Output::bytes(line), published)?;
                    } else {
                        if data.len() + line.len() > MAX_BYTES {
                            return Err("input limit".into());
                        }
                        data.extend(line);
                    }
                }
                input = Some(data);
            }
        }
        let mut saved = vec![];
        for arg in args.drain(..assignments) {
            let (k, v) = arg.split_once('=').ok_or("invalid assignment")?;
            saved.push((k.to_string(), self.session.env.insert(k.into(), v.into())));
        }
        if args.is_empty() {
            return Ok(Output {
                status: expansion.status.unwrap_or(0),
                stderr: expansion.diagnostics,
                ..Output::default()
            });
        }
        if resumable {
            self.delay = Some(0);
        }
        // A nested shell only merges channels when both descriptors refer
        // to the same destination. In particular, a pipe takes stdout alone.
        let combined = self.combined;
        self.combined = dst == err
            || (combined && !piped && matches!(dst, Sink::Stdout) && matches!(err, Sink::Stderr));
        let old_line = core::mem::replace(&mut self.session.line, source_line);
        let mut redirected = input.map(|bytes| Input::new(Cow::Owned(bytes)));
        let mut output = self.run(&args, redirected.as_mut().unwrap_or(stdin));
        self.session.line = old_line;
        self.combined = combined;
        for (k, old) in saved.into_iter().rev() {
            match old {
                Some(v) => {
                    self.session.env.insert(k, v);
                }
                None => {
                    self.session.env.remove(&k);
                }
            }
        }
        let mut written = None;
        let stdout = core::mem::take(&mut output.stdout);
        let stderr = core::mem::take(&mut output.stderr);
        if combined && !piped {
            output.stdout = expansion.diagnostics;
        } else {
            output.stderr = expansion.diagnostics;
        }
        for (target, mut data) in [(dst, stdout), (err, stderr)] {
            match target {
                Sink::Stdout => collect(&mut output.stdout, &mut data),
                Sink::Stderr => collect(&mut output.stderr, &mut data),
                Sink::File(p, append) if p != "/dev/null" && !data.is_empty() => {
                    self.write(&p, data, append || written.as_ref() == Some(&p))?;
                    written = Some(p);
                }
                _ => {}
            }
        }
        Ok(output)
    }
    pub(super) fn script(&mut self, src: &str, stdin: &mut Input<'_>) -> Result<Output> {
        self.block(&lex(src, 1)?, stdin)
    }
    // Loop bodies reuse the parsed tokens and share the same fuel and output
    // limits as their parent. An empty body must consume fuel too.
    fn for_loop(
        &mut self,
        t: &[Token],
        stdin: &mut Input<'_>,
        run: bool,
        tested: bool,
    ) -> Result<Output> {
        let [Word(..), Word(key, _), Word(kw, _), ..] = t else {
            return Err("invalid for loop".into());
        };
        if !ident(key) || kw != "in" {
            return Err("expected for NAME in".into());
        }
        let mut i = 3;
        let mut words = vec![];
        let mut expansion = Expansion::default();
        let mut bytes = 0;
        while let Some(Word(w, _)) = t.get(i) {
            if run {
                let values = self.words(w, &mut expansion)?;
                bytes += values.iter().map(String::len).sum::<usize>();
                if bytes > MAX_BYTES || words.len() + values.len() > MAX_ARGS {
                    return Err("loop argument limit".into());
                }
                words.extend(values);
            }
            i += 1;
        }
        while t.get(i) == Some(&Op(";")) {
            i += 1
        }
        if !matches!(t.get(i),Some(Word(w, _)) if w=="do") {
            return Err("missing do".into());
        }
        i += 1;
        let start = i;
        let mut out = Output::default();
        if self.combined {
            out.stdout = expansion.diagnostics;
        } else {
            out.stderr = expansion.diagnostics;
        }
        for value in words {
            if self.left == 0 || self.depth >= 8 {
                return Err("loop limit".into());
            }
            self.left -= 1;
            if self.fs.cancelled() {
                return Ok(Output::error(130, "cancelled"));
            }
            self.session.env.insert(key.clone(), value);
            self.depth += 1;
            let part = self.resume_block(&t[start..], stdin, None, tested);
            self.depth -= 1;
            let mut part = part?;
            collect(&mut out.stdout, &mut part.stdout);
            collect(&mut out.stderr, &mut part.stderr);
            if out.stdout.len() + out.stderr.len() > MAX_BYTES {
                return Err("output limit".into());
            }
            out.status = part.status;
            if self.session.exiting || (!tested && self.session.errexit && out.status != 0) {
                break;
            }
        }
        Ok(out)
    }
    // Conditions mask errexit and contribute bytes but not the loop's
    // final status. The condition and the body consume one descriptor.
    fn condition_loop(
        &mut self,
        tokens: &[Token],
        stdin: &mut Input<'_>,
        run: bool,
        tested: bool,
        until: bool,
    ) -> Result<Output> {
        let mut command = true;
        let mut boundary = None;
        for (i, t) in tokens.iter().enumerate() {
            match t {
                Word(w, _) if command && w == "do" => {
                    boundary = Some(i);
                    break;
                }
                Word(w, _) if command && matches!(w.as_str(), "for" | "while" | "until") => {
                    return Err("nested loop predicate unavailable".into());
                }
                _ => command = matches!(t, Op(";" | "&&" | "||" | "|")),
            }
        }
        let i = boundary.ok_or("missing do")?;
        let (condition, body) = (&tokens[..i], &tokens[i + 1..]);
        if !condition.iter().any(|t| matches!(t, Word(..)))
            || !body.iter().any(|t| matches!(t, Word(..)))
        {
            return Err("missing loop command".into());
        }
        let mut out = Output::default();
        if !run {
            return Ok(out);
        }
        loop {
            if self.left == 0 || self.depth >= 8 {
                return Err("loop limit".into());
            }
            self.left -= 1;
            for (group, predicate) in [(condition, true), (body, false)] {
                self.depth += 1;
                let part = self.resume_block(group, stdin, None, predicate || tested);
                self.depth -= 1;
                let mut part = part?;
                collect(&mut out.stdout, &mut part.stdout);
                collect(&mut out.stderr, &mut part.stderr);
                if out.stdout.len() + out.stderr.len() > MAX_BYTES {
                    return Err("output limit".into());
                }
                if self.fs.cancelled() || self.fs.interrupted() {
                    out.status = 130;
                    return Ok(out);
                }
                if self.session.exiting {
                    out.status = part.status;
                    return Ok(out);
                }
                if predicate {
                    if (part.status == 0) == until {
                        return Ok(out);
                    }
                } else {
                    out.status = part.status;
                    if !tested && self.session.errexit && out.status != 0 {
                        return Ok(out);
                    }
                }
            }
        }
    }
    fn block(&mut self, tokens: &[Token], stdin: &mut Input<'_>) -> Result<Output> {
        self.resume_block(tokens, stdin, None, false)
    }
    fn resume_block(
        &mut self,
        tokens: &[Token],
        stdin: &mut Input<'_>,
        mut resume: Option<&mut Cursor>,
        masked: bool,
    ) -> Result<Output> {
        let Cursor {
            mut out,
            mut published,
            mut flow,
            mut branches,
            mut active,
            index: mut i,
        } = resume
            .as_deref_mut()
            .map(core::mem::take)
            .unwrap_or_default();
        let mut pipe = None;
        let mut pipe_error = 0;
        let mut negate = false;
        while i < tokens.len() {
            if self.fs.cancelled() || self.fs.interrupted() {
                out.status = 130;
                return Ok(out);
            }
            if self.session.env.len() > MAX_ARGS
                || self
                    .session
                    .env
                    .iter()
                    .map(|(k, v)| k.len() + v.len())
                    .sum::<usize>()
                    > MAX_BYTES
            {
                return Err("environment limit".into());
            }
            if tokens[i] == Op(";") {
                i += 1;
                continue;
            }
            let tested = masked
                || branches
                    .iter()
                    .any(|b| b.tested || b.phase == Phase::Condition);
            if let Word(w, _) = &tokens[i] {
                match w.as_str() {
                    "for" | "while" | "until" => {
                        let run = active && accepts(flow, self.session.status);
                        let (end, next) = compound_end(&tokens[i..], w, "done")?;
                        let invert = core::mem::take(&mut negate);
                        let tested = tested || next != ";" || invert;
                        let mut incoming = pipe.take().map(|bytes| Input::new(Cow::Owned(bytes)));
                        let isolated = incoming.is_some().then(|| self.session.clone());
                        let input = incoming.as_mut().unwrap_or(stdin);
                        let part = if w == "for" {
                            self.for_loop(&tokens[i..i + end], input, run, tested)
                        } else {
                            self.condition_loop(
                                &tokens[i + 1..i + end],
                                input,
                                run,
                                tested,
                                w == "until",
                            )
                        };
                        if let Some(old) = isolated {
                            *self.session = old;
                        }
                        let mut part = part?;
                        i += end + 2;
                        if run {
                            if self.session.pipefail && part.status == 0 {
                                part.status = pipe_error;
                            }
                            pipe_error = 0;
                            if invert {
                                part.status = i32::from(part.status == 0);
                            }
                            self.session.status = part.status;
                            out.status = part.status;
                            collect(&mut out.stdout, &mut part.stdout);
                            collect(&mut out.stderr, &mut part.stderr);
                            if self.combined {
                                collect(&mut out.stdout, &mut out.stderr);
                            }
                            if published + out.stdout.len() + out.stderr.len() > MAX_BYTES {
                                return Err("output limit".into());
                            }
                            if self.session.exiting
                                || (!tested && self.session.errexit && out.status != 0)
                            {
                                return Ok(out);
                            }
                        }
                        flow = next;
                        continue;
                    }
                    "if" => {
                        if flow == "|" {
                            return Err("pipeline into if unavailable".into());
                        }
                        if branches.len() >= 32 {
                            return Err("conditional nesting limit".into());
                        }
                        let (_, next) = compound_end(&tokens[i..], "if", "fi")?;
                        let enabled = active && accepts(flow, self.session.status);
                        branches.push(Branch {
                            parent: active,
                            enabled,
                            selected: false,
                            phase: Phase::Condition,
                            tested: next != ";" || negate,
                            invert: core::mem::take(&mut negate),
                        });
                        active = enabled;
                        flow = ";";
                        i += 1;
                        continue;
                    }
                    "then" => {
                        let b = branches.last_mut().ok_or("unexpected then")?;
                        if b.phase != Phase::Condition {
                            return Err("unexpected then".into());
                        }
                        active = b.enabled && !b.selected && self.session.status == 0;
                        b.selected |= active;
                        b.phase = Phase::Then;
                        flow = ";";
                        i += 1;
                        continue;
                    }
                    "elif" | "else" => {
                        let b = branches.last_mut().ok_or("unexpected alternative")?;
                        if b.phase != Phase::Then {
                            return Err(format!("unexpected {w}"));
                        }
                        active = b.enabled && !b.selected;
                        if w == "else" {
                            b.phase = Phase::Else;
                            b.selected |= active;
                        } else {
                            b.phase = Phase::Condition;
                        }
                        flow = ";";
                        i += 1;
                        continue;
                    }
                    "fi" => {
                        let b = branches.pop().ok_or("unexpected fi")?;
                        if b.phase == Phase::Condition {
                            return Err("missing then".into());
                        }
                        active = b.parent;
                        if b.enabled && !b.selected {
                            self.session.status = 0;
                            out.status = 0;
                        }
                        if b.enabled && b.invert {
                            self.session.status = i32::from(self.session.status == 0);
                            out.status = self.session.status;
                        }
                        flow = match tokens.get(i + 1) {
                            Some(Op(op @ ("&&" | "||" | ";"))) => op,
                            None => ";",
                            _ => return Err("unexpected token after fi".into()),
                        };
                        i += 2;
                        continue;
                    }
                    "!" if flow != "|" => {
                        negate = !negate;
                        i += 1;
                        if !matches!(tokens.get(i), Some(Word(..))) {
                            return Err("expected pipeline".into());
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            let start = i;
            while i < tokens.len() && !matches!(tokens[i], Op(";" | "&&" | "||" | "|" | "&")) {
                i += 1
            }
            if start == i {
                return Err("unexpected operator".into());
            }
            let next = match tokens.get(i) {
                Some(Op(op)) => *op,
                _ => ";",
            };
            if !matches!(next, ";" | "&") && i + 1 >= tokens.len() {
                return Err("unfinished pipeline".into());
            }
            if next == "&" {
                if flow != ";" || self.depth != 1 || resume.is_none() || negate {
                    return Err("background compound list unsupported".into());
                }
                if active {
                    let Word(name, _) = &tokens[start] else {
                        return Err("missing background command".into());
                    };
                    self.left = self.left.checked_sub(1).ok_or("command limit")?;
                    let child = Script {
                        session: self.session.clone(),
                        tokens: tokens[start..i].to_vec(),
                        cursor: Cursor::default(),
                        fuel: self.left,
                        combined: self.combined,
                    };
                    self.session.last_pid = Some(self.fs.spawn(name, child)?);
                    self.session.status = 0;
                    out.status = 0;
                }
                i += 1;
                continue;
            }
            if active && accepts(flow, self.session.status) {
                let mut incoming = pipe.take().map(|bytes| Input::new(Cow::Owned(bytes)));
                let isolated = (next == "|" || flow == "|").then(|| self.session.clone());
                let mut r = self
                    .simple(
                        &tokens[start..i],
                        incoming.as_mut().unwrap_or(stdin),
                        next == "|",
                        (resume.is_some() && isolated.is_none())
                            .then_some((&mut out, &mut published)),
                    )
                    .unwrap_or_else(|e| Output::error(1, e));
                let delay = self.delay.take().filter(|n| *n > 0 && r.status == 0);
                if let Some(old) = isolated {
                    *self.session = old;
                }
                if next == "|" && r.status != 0 {
                    pipe_error = r.status;
                }
                if next != "|" {
                    if r.status == 0 && self.session.pipefail {
                        r.status = pipe_error;
                    }
                    if negate {
                        r.status = i32::from(r.status == 0);
                    }
                    pipe_error = 0;
                    // All stages expand $? relative to the previous pipeline.
                    self.session.status = r.status;
                }
                out.status = r.status;
                collect(&mut out.stderr, &mut r.stderr);
                if next == "|" {
                    pipe = Some(r.stdout)
                } else {
                    collect(&mut out.stdout, &mut r.stdout)
                }
                if self.combined {
                    collect(&mut out.stdout, &mut out.stderr);
                }
                if published + out.stdout.len() + out.stderr.len() > MAX_BYTES {
                    return Err("output limit".into());
                }
                if self.session.exiting
                    || self.left == 0
                    || self.fs.cancelled()
                    || (self.session.errexit && r.status != 0 && next == ";" && !negate && !tested)
                {
                    return Ok(out);
                }
                if let (Some(owner), Some(ns)) = (resume.as_deref_mut(), delay) {
                    *owner = Cursor {
                        out,
                        published,
                        flow: next,
                        branches,
                        active,
                        index: i + 1,
                    };
                    self.delay = Some(ns);
                    return Ok(Output::default());
                }
            } else if next == "|" {
                negate = false;
                i += 1;
                while i < tokens.len() && !matches!(tokens[i], Op(";" | "&&" | "||")) {
                    i += 1
                }
                flow = match tokens.get(i) {
                    Some(Op(op)) => op,
                    _ => ";",
                };
                i += 1;
                continue;
            }
            if next != "|" {
                negate = false;
            }
            flow = next;
            i += 1;
        }
        if !branches.is_empty() {
            return Err("missing fi".into());
        }
        Ok(out)
    }
}
