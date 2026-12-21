use super::*;
use alloc::boxed::Box;
mod arithmetic;
mod expand;
mod redirects;
use redirects::{Redirect, Redirects};
pub(crate) mod input;
use expand::Expansion;
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Position {
    pub line: u32,
    #[cfg(feature = "observation")]
    raw_line: u32,
    #[cfg(feature = "observation")]
    byte: usize,
}

#[cfg(feature = "observation")]
impl Position {
    pub fn fields(self) -> serde_json::Value {
        serde_json::json!({"line":self.line,"raw_line":self.raw_line,"byte":self.byte})
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Plain,
    BashGroup,
}
impl Entry {
    // The virtual opener consumes one logical line, no source bytes.
    // Lexing, diagnostics and the observer share this origin.
    fn first(self) -> u32 {
        1 + u32::from(matches!(self, Self::BashGroup))
    }
    #[cfg(feature = "observation")]
    fn source(self, src: &str, entry: &'static str) -> serde_json::Value {
        serde_json::json!({
            "entry":entry,"group":match self { Self::Plain => "plain", Self::BashGroup => "virtual" },
            "first_line":self.first(), "offset":0, "bytes":src.len(),
            "sha256":Observation::digest(src.as_bytes())
        })
    }
}
#[derive(PartialEq, Debug, Clone)]
enum Token {
    Word(String, Position),
    Op(&'static str),
    Here(String, bool),
}
use Token::*;

/// A saved shell turn owns the parsed input, command budget and output.
/// Suspending never replays side effects or borrows a worker's stack.
pub struct Script {
    #[cfg(feature = "observation")]
    parsed: Option<serde_json::Value>,
    session: Session,
    tokens: Vec<Token>,
    cursor: Cursor,
    fuel: usize,
    combined: bool,
    async_list: bool,
}
pub enum Step<S = Script> {
    Done(Session, Output),
    Sleep { script: S, nanoseconds: u64 },
}
struct Cursor {
    out: Output,
    published: usize,
    flow: &'static str,
    branches: Vec<Branch>,
    active: bool,
    index: usize,
    waiting: Option<Box<PendingWait>>,
}

// A wait can run substitutions and open files before it actually blocks.
// Preserve the expanded command and its already-opened destinations.
struct PendingWait {
    pid: Option<u32>,
    io: Redirects,
    expansion: Expansion,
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
fn compound_end(tokens: &[Token], open: &str, close: &str) -> Result<(usize, usize, &'static str)> {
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
                        // Include all suffix redirections before deciding whether to
                        // evaluate anything. Skipped stages must never open them.
                        let mut end = i + 1;
                        while let Some(Op(op)) = tokens.get(end) {
                            end += match *op {
                                "2>&1" | "1>&2" | ">&2" => 1,
                                "<" | ">" | ">>" | "2>" | "2>>" | "<<<"
                                    if matches!(tokens.get(end + 1), Some(Word(..))) =>
                                {
                                    2
                                }
                                "<<" | "<<-" if matches!(tokens.get(end + 1), Some(Here(..))) => 2,
                                _ => break,
                            };
                        }
                        let op = match tokens.get(end) {
                            None => ";",
                            Some(Op(op @ ("&&" | "||" | ";" | "|" | "&"))) => *op,
                            _ => return Err(format!("unsupported operator after {close}")),
                        };
                        if !matches!(op, ";" | "&") && end + 1 >= tokens.len() {
                            return Err("unfinished conditional list".into());
                        }
                        return Ok((i, end, op));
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
// '&' terminates the entire AND/OR list. Locate it before expanding the
// first word or opening redirects, including those on nested compounds.
// Return the delimiter index and whether the child runs a shell list.
fn background(tokens: &[Token]) -> Result<Option<(usize, bool)>> {
    let mut i = 0;
    let mut list = false;
    loop {
        while matches!(tokens.get(i), Some(Word(w, _)) if w == "!") {
            list = true;
            i += 1;
        }
        match tokens.get(i) {
            Some(Word(w, _)) if matches!(w.as_str(), "if" | "for" | "while" | "until") => {
                let close = if w == "if" { "fi" } else { "done" };
                i += compound_end(&tokens[i..], w, close)?.1;
                list = true;
            }
            Some(Word(w, _)) if matches!(w.as_str(), "then" | "elif" | "else" | "fi") => {
                return Ok(None);
            }
            _ => {
                let start = i;
                while i < tokens.len() && !matches!(tokens[i], Op(";" | "&&" | "||" | "|" | "&")) {
                    i += 1;
                }
                if i == start {
                    return Err("missing command".into());
                }
            }
        }
        match tokens.get(i) {
            Some(Op("&")) => return Ok(Some((i, list))),
            Some(Op("&&" | "||" | "|")) => {
                list = true;
                i += 1;
            }
            _ => return Ok(None),
        }
    }
}

#[cfg(test)]
#[test]
fn background_list_stops_at_its_own_separator() {
    for (line, prefix, list) in [
        ("cd a && echo b & pwd", "cd a && echo b", true),
        (
            "! false || true | cat & wait",
            "! false || true | cat",
            true,
        ),
        ("echo 'x&y' 2>&1 & wait", "echo 'x&y' 2>&1", false),
        (
            "if true; then echo x; fi >f &",
            "if true; then echo x; fi >f",
            true,
        ),
    ] {
        let tokens = lex(line, 1).unwrap();
        assert_eq!(
            background(&tokens).unwrap(),
            Some((lex(prefix, 1).unwrap().len(), list))
        );
    }
    for line in ["echo '&'; echo ok &", "if true; then echo x & fi; echo y"] {
        assert_eq!(background(&lex(line, 1).unwrap()).unwrap(), None);
    }
    assert!(background(&lex("false && &", 1).unwrap()).is_err());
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
            waiting: None,
        }
    }
}
impl Script {
    pub fn new(session: Session, source: &str) -> Result<Self> {
        Self::parse(session, source, Entry::Plain)
    }
    /// The worker supplies a whole stdin group to the native Bash frontend.
    /// Its opening brace occupies line one. Keep the caller's bytes intact
    /// and allow input commands to consume the terminal independently.
    pub fn bash_group(mut session: Session, source: &str) -> Result<Self> {
        session.set_bash_name();
        Self::parse(session, source, Entry::BashGroup)
    }
    fn parse(mut session: Session, source: &str, entry: Entry) -> Result<Self> {
        if source.len() > MAX_BYTES || source.contains('\0') {
            return Err("invalid shell input".into());
        }
        session.exiting = false;
        Ok(Self {
            session,
            tokens: lex(source, entry.first())?,
            #[cfg(feature = "observation")]
            parsed: Some(entry.source(
                source,
                match entry {
                    Entry::Plain => "Script::new",
                    Entry::BashGroup => "Script::bash_group",
                },
            )),
            cursor: Cursor::default(),
            fuel: 4096,
            combined: false,
            async_list: false,
        })
    }
    /// A non-job-controlled asynchronous shell list inherits ignored
    /// SIGINT. Direct child handles retain their existing signal API.
    pub fn is_async_list(&self) -> bool {
        self.async_list
    }
    /// None denotes an ordinary sleep. A child wait names one PID or all
    /// outstanding children, as for the argument of Workspace::reap.
    pub fn waiting_for_child(&self) -> Option<Option<u32>> {
        self.cursor.waiting.as_ref().map(|w| w.pid)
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
        match self.poll(fs) {
            core::ops::ControlFlow::Break(out) => Step::Done(self.session, out),
            core::ops::ControlFlow::Continue(nanoseconds) => Step::Sleep {
                script: self,
                nanoseconds,
            },
        }
    }

    /// Keep the continuation on the heap through execution and suspension.
    /// In particular a worker need not reserve a second Script for the result.
    pub fn advance_boxed(mut self: Box<Self>, fs: &mut dyn Workspace) -> Step<Box<Script>> {
        match self.poll(fs) {
            core::ops::ControlFlow::Break(out) => Step::Done(self.session, out),
            core::ops::ControlFlow::Continue(nanoseconds) => Step::Sleep {
                script: self,
                nanoseconds,
            },
        }
    }

    fn poll(&mut self, fs: &mut dyn Workspace) -> core::ops::ControlFlow<Output, u64> {
        #[cfg(feature = "observation")]
        if let Some(source) = self.parsed.take()
            && let Some(log) = fs.observation()
        {
            log.record("parse", source);
        }
        // A final sleep can be interrupted even when no tokens remain.
        // Child waits finish after reap; their redirected output is still live.
        if self.cursor.index != 0 || self.cursor.waiting.is_some() {
            if fs.cancelled() || fs.interrupted() {
                if let Some(log) = fs.dispatch_log() {
                    log.wake(130);
                }
                self.cursor.out.status = 130;
                return core::ops::ControlFlow::Break(core::mem::take(&mut self.cursor.out));
            }
            if self.cursor.waiting.is_none()
                && let Some(log) = fs.dispatch_log()
            {
                log.wake(0);
            }
        }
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
        if let Some(nanoseconds) = ctx.delay.and_then(Delay::nanos) {
            return core::ops::ControlFlow::Continue(nanoseconds);
        }
        let out = out.unwrap_or_else(|e| Output::error(1, e));
        self.session.status = out.status;
        core::ops::ControlFlow::Break(out)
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
fn lex(src: &str, first: u32) -> Result<Vec<Token>> {
    let mut physical = 1;
    let mut rest = src;
    let mut quote = None;
    let mut word = String::new();
    let mut tokens = vec![];
    let mut line = 0;
    let mut start = Position::default();
    while !rest.is_empty() {
        if tokens.len() > 4096 {
            return Err("too many tokens".into());
        }
        let ch = rest.chars().next().unwrap();
        if word.is_empty() {
            start = Position {
                line: physical + (first - 1),
                #[cfg(feature = "observation")]
                raw_line: physical,
                #[cfg(feature = "observation")]
                byte: src.len() - rest.len(),
            };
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
        if quote != Some('\'') && (rest.starts_with("$(") || ch == '`') {
            let i = if ch == '`' {
                backtick_end(&rest[1..])? + 2
            } else {
                close(&rest[2..])? + 3
            };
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
fn backtick_end(s: &str) -> Result<usize> {
    let mut escaped = false;
    for (i, b) in s.bytes().enumerate() {
        if escaped {
            escaped = false
        } else if b == b'\\' {
            escaped = true
        } else if b == b'`' {
            return Ok(i);
        }
    }
    Err("unclosed backtick substitution".into())
}

fn close(s: &str) -> Result<usize> {
    // A nested substitution has its own quotes. Bound this scan independently
    // of the execution budget, including branches that will never run.
    let mut quotes = [None; 8];
    let mut depth = 0;
    let mut count = [1usize; 8];
    let mut i = 0;
    while i < s.len() {
        let c = s.as_bytes()[i];
        let q = quotes[depth];
        if c == b'\\' && q != Some(b'\'') {
            i += 2;
            continue;
        }
        if q == Some(c) {
            quotes[depth] = None;
        } else if q != Some(b'\'') && c == b'`' {
            i += backtick_end(&s[i + 1..])? + 1;
        } else if q != Some(b'\'') && c == b'$' && s.as_bytes().get(i + 1) == Some(&b'(') {
            depth += 1;
            if depth == quotes.len() {
                return Err("substitution depth".into());
            }
            count[depth] = 1;
            quotes[depth] = None;
            i += 1;
        } else if q.is_none() {
            match c {
                b'\'' | b'"' => quotes[depth] = Some(c),
                b'(' => count[depth] += 1,
                b')' => {
                    count[depth] -= 1;
                    if count[depth] == 0 {
                        if depth == 0 {
                            return Ok(i);
                        }
                        depth -= 1;
                    }
                }
                _ => {}
            }
        }
        i += 1;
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
        stream: Option<&mut usize>,
        mut waiting: Option<&mut Option<Box<PendingWait>>>,
    ) -> Result<Output> {
        if let Some(saved) = waiting.as_deref_mut().and_then(Option::take) {
            // The owner checked the selected children before waking us.
            // wait consumes no stdin and does not read the environment.
            let output = self.reap_child(saved.pid).bounded();
            if let Some(log) = self.fs.dispatch_log() {
                log.wake(output.status);
            }
            return saved.io.finish(self, output, saved.expansion, piped);
        }
        let resumable = stream.is_some();
        let mut args = vec![];
        let mut expansion = Expansion::default();
        let mut assignments = vec![];
        let mut position = Position::default();
        let mut io = Redirects::default();
        let mut redirects = Vec::new();
        let mut it = t.iter();
        let mut bytes = 0usize;
        while let Some(a) = it.next() {
            match a {
                Word(w, line) => {
                    if args.is_empty()
                        && let Some((name, value)) = w.split_once('=')
                        && ident(name)
                    {
                        if assignments.len() >= MAX_ARGS {
                            return Err("assignment limit".into());
                        }
                        assignments.push((name, value));
                        continue;
                    }
                    let values = if args.first().is_some_and(|cmd: &String| cmd == "export")
                        && w.contains('=')
                    {
                        vec![self.scalar(w, false, &mut expansion, stdin)?]
                    } else {
                        self.words(w, &mut expansion, stdin)?
                    };
                    bytes += values.iter().map(String::len).sum::<usize>();
                    if bytes > MAX_BYTES || assignments.len() + args.len() + values.len() > MAX_ARGS
                    {
                        return Err("argument limit".into());
                    }
                    if position.line == 0 && args.is_empty() && !values.is_empty() {
                        position = *line;
                    }
                    args.extend(values)
                }
                _ => redirects.push(Redirect::parse(a, &mut it)?),
            }
        }
        for redirect in redirects {
            io.open(self, redirect, &mut expansion, stdin)?;
        }
        // Only plain foreground cat can publish each terminal line as
        // it arrives. Redirects, substitutions and pipes own their output.
        if io.input.is_none()
            && io.stdout()
            && stdin.terminal
            && let Some(published) = stream
            && let Some(tty) = self.fs.terminal()
            && let [cmd, rest @ ..] = args.as_slice()
            && cmd == "cat"
            && (rest.is_empty() || matches!(rest,[dash] if dash=="-"))
        {
            while let Some(line) = tty.read_line()? {
                *published += line.len();
                if *published > MAX_BYTES {
                    return Err("output limit".into());
                }
                tty.publish(Output::bytes(line))?;
            }
            io.input = Some(Vec::new());
        }
        // Expand argv before temporary command assignments. Process right
        // hand sides in order so later assignments see earlier bindings.
        let mut saved = vec![];
        let applied = (|| {
            for (name, raw) in assignments {
                let value = self.scalar(raw, false, &mut expansion, stdin)?;
                bytes += name.len() + 1 + value.len();
                if bytes > MAX_BYTES {
                    return Err(String::from("assignment limit"));
                }
                if args.is_empty() {
                    self.session.assign(name, value)?;
                } else {
                    saved.push((name, self.session.env.insert(name.into(), value)));
                }
            }
            if saved.is_empty() {
                Ok(())
            } else {
                self.session.check_variables()
            }
        })();
        if let Err(e) = applied {
            self.session.restore_env(saved);
            return Err(e);
        }
        if args.is_empty() {
            return Ok(Output {
                status: expansion.status.unwrap_or(0),
                stderr: expansion.diagnostics,
                ..Output::default()
            });
        }
        if resumable {
            self.delay = Some(Delay::Armed {
                allow_wait: waiting.is_some(),
            });
        }
        // A nested shell only merges channels when both descriptors refer
        // to the same destination. In particular, a pipe takes stdout alone.
        let combined = self.combined;
        self.combined = io.combined(combined, piped);
        let saved_position = core::mem::replace(&mut self.session.position, position);
        let mut redirected = io.input.take().map(|bytes| Input::new(Cow::Owned(bytes)));
        let output = self.run(
            &args,
            redirected.as_mut().unwrap_or(stdin),
            io.destination(),
        );
        self.session.position = saved_position;
        self.combined = combined;
        self.session.restore_env(saved);
        if let Some(Delay::Child(pid, _)) = self.delay
            && let Some(slot) = waiting
        {
            *slot = Some(Box::new(PendingWait { pid, io, expansion }));
            return Ok(Output::default());
        }
        io.finish(self, output, expansion, piped)
    }
    pub(super) fn script(&mut self, src: &str, stdin: &mut Input<'_>) -> Result<Output> {
        let tokens = lex(src, Entry::Plain.first())?;
        #[cfg(feature = "observation")]
        let observer = self.fs.observation();
        #[cfg(feature = "observation")]
        if let Some(log) = &observer {
            log.record("parse", Entry::Plain.source(src, "Context::script"));
        }
        let result = self.block(&tokens, stdin);
        #[cfg(feature = "observation")]
        if let Some(log) = observer {
            log.record("leave-source", serde_json::Value::Null);
        }
        result
    }
    // Loop bodies reuse the parsed tokens and share the same fuel and output
    // limits as their parent. An empty body must consume fuel too.
    fn for_loop(&mut self, t: &[Token], stdin: &mut Input<'_>, tested: bool) -> Result<Output> {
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
            let values = self.words(w, &mut expansion, stdin)?;
            bytes += values.iter().map(String::len).sum::<usize>();
            if bytes > MAX_BYTES || words.len() + values.len() > MAX_ARGS {
                return Err("loop argument limit".into());
            }
            words.extend(values);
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
            self.session.assign(key, value)?;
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
    // Execute a redirected compound command as one stage. A nested block
    // uses the worker's timer, shares its budget and cannot suspend the
    // outer cursor halfway through opening the redirects.
    fn compound(
        &mut self,
        t: &[Token],
        close: usize,
        stdin: &mut Input<'_>,
        piped: bool,
        tested: bool,
    ) -> Result<Output> {
        let mut io = Redirects::default();
        let mut expansion = Expansion::default();
        let mut it = t[close + 1..].iter();
        while let Some(token) = it.next() {
            if let Err(e) = Redirect::parse(token, &mut it)
                .and_then(|r| io.open(self, r, &mut expansion, stdin))
            {
                return Ok(Output::error(1, e));
            }
        }
        let mut redirected = io.input.take().map(|v| Input::new(Cow::Owned(v)));
        let input = redirected.as_mut().unwrap_or(stdin);
        let parent = self.combined;
        self.combined = io.combined(parent, piped);
        let Word(kind, _) = &t[0] else { unreachable!() };
        let output = match kind.as_str() {
            "if" => {
                if self.depth >= 8 {
                    return Err("conditional depth limit".into());
                }
                self.depth += 1;
                let nested = self.resume_block(&t[..=close], input, None, tested);
                self.depth -= 1;
                nested
            }
            "for" => self.for_loop(&t[..close], input, tested),
            _ => self.condition_loop(&t[1..close], input, tested, kind == "until"),
        };
        self.combined = parent;
        io.finish(self, output?, expansion, piped)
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
            mut waiting,
        } = resume
            .as_deref_mut()
            .map(core::mem::take)
            .unwrap_or_default();
        let mut pipe = None;
        let mut pipe_error = 0;
        let mut negate = false;
        let last_amp = tokens.iter().rposition(|t| *t == Op("&"));
        while i < tokens.len() {
            if self.fs.cancelled() || self.fs.interrupted() {
                out.status = 130;
                return Ok(out);
            }
            self.session.check_variables()?;
            if tokens[i] == Op(";") {
                i += 1;
                continue;
            }
            if flow == ";"
                && !negate
                && last_amp.is_some_and(|last| last >= i)
                && let Some((len, list)) = background(&tokens[i..])?
            {
                if self.depth != 1 || resume.is_none() {
                    return Err("nested background command unsupported".into());
                }
                if active {
                    self.left = self.left.checked_sub(1).ok_or("command limit")?;
                    let name = match &tokens[i] {
                        Word(w, _) if !list => w.as_str(),
                        _ => "bash",
                    };
                    let child = Script {
                        #[cfg(feature = "observation")]
                        parsed: None,
                        session: self.session.clone(),
                        tokens: tokens[i..i + len].to_vec(),
                        cursor: Cursor::default(),
                        fuel: self.left,
                        combined: self.combined,
                        async_list: list,
                    };
                    let pid = self.fs.spawn(name, child)?;
                    self.session.last_pid = Some(pid);
                    if let Some(log) = self.fs.dispatch_log() {
                        log.spawned(pid);
                    }
                    self.session.status = 0;
                    out.status = 0;
                }
                i += len + 1;
                continue;
            }
            let tested = masked
                || branches
                    .iter()
                    .any(|b| b.tested || b.phase == Phase::Condition);
            let start = i;
            let mut compound = None;
            if let Word(w, _) = &tokens[i] {
                match w.as_str() {
                    "for" | "while" | "until" | "if" => {
                        let close = if w == "if" { "fi" } else { "done" };
                        let (last, end, next) = compound_end(&tokens[i..], w, close)?;
                        if w != "if" || flow == "|" || next == "|" || end != last + 1 {
                            compound = Some(last);
                            i += end;
                        } else {
                            // An ordinary if can still suspend and resume in place.
                            if branches.len() >= 32 {
                                return Err("conditional nesting limit".into());
                            }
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
            while compound.is_none()
                && i < tokens.len()
                && !matches!(tokens[i], Op(";" | "&&" | "||" | "|" | "&"))
            {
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
                return Err("unexpected background separator".into());
            }
            // A skipped stage has no pipe. Some(empty) is a real pipe with
            // zero bytes. Parse every stage even on a short circuit, so inner
            // semicolons cannot re-enable commands in a skipped loop.
            if active && accepts(flow, self.session.status) && (flow != "|" || pipe.is_some()) {
                let mut incoming = pipe.take().map(|bytes| Input::new(Cow::Owned(bytes)));
                let isolated = (next == "|" || flow == "|").then(|| self.session.clone());
                let input = incoming.as_mut().unwrap_or(stdin);
                // A command can wait for input during expansion, before a
                // builtin has even been selected. Publish only completed
                // top-level output, never a pipe or a substitution's capture.
                if resume.is_some()
                    && input.terminal
                    && (!out.stdout.is_empty() || !out.stderr.is_empty())
                    && let Some(tty) = self.fs.terminal()
                {
                    let previous = core::mem::take(&mut out);
                    published += previous.stdout.len() + previous.stderr.len();
                    out.status = previous.status;
                    tty.publish(previous)?;
                }
                let result = if let Some(close) = compound {
                    self.compound(
                        &tokens[start..i],
                        close,
                        input,
                        next == "|",
                        tested || next != ";" || negate,
                    )
                } else {
                    Ok(self
                        .simple(
                            &tokens[start..i],
                            input,
                            next == "|",
                            (resume.is_some() && isolated.is_none()).then_some(&mut published),
                            (resume.is_some() && isolated.is_none() && !negate)
                                .then_some(&mut waiting),
                        )
                        .unwrap_or_else(|e| Output::error(1, e)))
                };
                if let Some(old) = isolated {
                    *self.session = old
                }
                let mut r = result?;
                if waiting.is_some()
                    && let Some(owner) = resume.as_deref_mut()
                {
                    *owner = Cursor {
                        out,
                        published,
                        flow,
                        branches,
                        active,
                        index: start,
                        waiting,
                    };
                    return Ok(Output::default());
                }
                let delay = self
                    .delay
                    .take()
                    .and_then(Delay::nanos)
                    .filter(|_| r.status == 0);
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
                        waiting: None,
                    };
                    self.delay = Some(Delay::Sleep(ns));
                    return Ok(Output::default());
                }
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
