//! The package is the sole interpreter of command arguments. Discovery
//! borrows the parsed operands. Execution consumes that very same plan.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Inline(&'a str),
    File(&'a str),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inputs<'a> {
    /// Workspace operands, including output metadata and script sources.
    /// A dash in data position is fd 0 and does not name a workspace file.
    pub files: Vec<&'a str>,
    pub reads_stdin: bool,
    /// A named SQLite image and whether -readonly was requested. In-memory
    /// databases have no path. Pages are supplied separately in Context.
    pub database: Option<(&'a str, bool)>,
}

impl<'a> Inputs<'a> {
    pub(super) fn data(paths: &[&'a str]) -> Self {
        Self {
            files: paths.to_vec(),
            reads_stdin: paths.is_empty() || paths.contains(&"-"),
            database: None,
        }
    }
    pub(super) fn program(&mut self, source: Source<'a>) {
        if let Source::File(p) = source {
            self.reads_stdin |= p == "-";
            self.files.push(p);
        }
    }
}

enum Command<'a> {
    Text(text::Args<'a>),
    Wc(text::Wc<'a>),
    Grep(search::Grep<'a>),
    Sed(search::Sed<'a>),
    Sql(sql::Args<'a>),
    Rdf(rdf::Args<'a>),
    Jq(jq::Args<'a>),
    Awk(awk::Args<'a>),
    Diff(diff::Args<'a>),
    Archive(codec::Archive<'a>),
    Base64(codec::Base64<'a>),
    Csv(codec::Csv<'a>),
}

type Parse = for<'a> fn(&'a str, &[&'a str]) -> Result<Command<'a>>;

pub(super) fn grep_name(cmd: &str) -> bool {
    matches!(cmd, "grep" | "fgrep" | "egrep" | "rg")
}

// Command names, aliases, parse function and usage exit code live together.
fn lookup(cmd: &str) -> Option<(i32, Parse)> {
    use text::Kind::*;
    Some(match cmd {
        "head" => (1, |_, a| text::Args::parse(Head, a).map(Command::Text)),
        "tail" => (1, |_, a| text::Args::parse(Tail, a).map(Command::Text)),
        "wc" => (1, |_, a| text::Wc::parse(a).map(Command::Wc)),
        "sort" => (1, |_, a| text::Args::parse(Sort, a).map(Command::Text)),
        "uniq" => (1, |_, a| text::Args::parse(Uniq, a).map(Command::Text)),
        "cut" => (1, |_, a| text::Args::parse(Cut, a).map(Command::Text)),
        "tr" => (1, |_, a| text::Args::parse(Tr, a).map(Command::Text)),
        "base64" => (1, |_, a| codec::Base64::parse(a).map(Command::Base64)),
        "gzip" | "gunzip" | "zcat" => (1, |n, a| codec::Archive::parse(n, a).map(Command::Archive)),
        "csvcut" | "csvjson" => (1, |n, a| codec::Csv::parse(n, a).map(Command::Csv)),
        "awk" => (2, |_, a| awk::Args::parse(a).map(Command::Awk)),
        "diff" => (2, |_, a| diff::Args::parse(a).map(Command::Diff)),
        "sparql" => (1, |_, a| rdf::Args::parse(a).map(Command::Rdf)),
        "sqlite3" => (1, |_, a| sql::Args::parse(a).map(Command::Sql)),
        "jq" => (1, |_, a| jq::Args::parse(a).map(Command::Jq)),
        "sed" => (1, |_, a| search::Sed::parse(a).map(Command::Sed)),
        n if grep_name(n) => (2, |n, a| search::Grep::parse(n, a).map(Command::Grep)),
        _ => return None,
    })
}

pub fn owns(name: &str) -> bool {
    lookup(basename(name)).is_some()
}

pub struct Prepared<'a> {
    argv: &'a [String],
    name: &'a str,
    status: i32,
    command: Result<Command<'a>>,
}

/// Syntax errors are owned commands too. They require no workspace reads
/// and retain the command's exit status when invoked.
pub fn prepare(argv: &[String]) -> Option<Prepared<'_>> {
    let name = basename(argv.first().map_or("", String::as_str));
    if name.is_empty() {
        let error = if argv.is_empty() {
            "invalid request"
        } else {
            "empty command"
        };
        return Some(Prepared {
            argv,
            name,
            status: 1,
            command: Err(error.into()),
        });
    }
    let (status, parse) = lookup(name)?;
    let command = if valid_args(argv.iter().map(String::as_str)) {
        let args: Vec<_> = argv[1..].iter().map(String::as_str).collect();
        parse(name, &args)
    } else {
        Err("invalid request".into())
    };
    Some(Prepared {
        argv,
        name,
        status,
        command,
    })
}

impl<'a> Prepared<'a> {
    /// Borrow the optional streaming route without opening a file, taking
    /// stdin or consuming the plan. If the workspace cannot supply it, the
    /// original plan is still available for normal staging and invocation.
    ///
    /// ```
    /// use wagent_native_data::{prepare, Stream, Result, sql::Pages};
    /// # fn example(pinned_log: &dyn Pages, stop: &dyn Fn() -> bool) -> Result<()> {
    /// let args = ["grep", "-m1", "-efoo", "log"].map(String::from);
    /// let plan = prepare(&args).unwrap();
    /// if let Some(Stream::Pages(filter)) = plan.stream() {
    ///     assert_eq!(filter.path(), "log");
    ///     let reply = filter.run(pinned_log, stop)?;
    ///     // Deliver reply including its command status. Never retry a fault.
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// ```
    /// use wagent_native_data::{prepare, Stream, codec};
    /// # fn main() -> wagent_native_data::Result<()> {
    /// let compressed = codec::gzip(b"line\n", 6)?;
    /// let args = ["gzip", "-dc", "-"].map(String::from);
    /// let plan = prepare(&args).unwrap();
    /// let mut staged = Vec::new();
    /// if let Some(Stream::Gunzip { input: "-" }) = plan.stream() {
    ///     // Here the caller has already opened a destination with quota 4096.
    ///     codec::gunzip_into(&compressed, 4096, &|| false, |part| {
    ///         staged.extend_from_slice(part);
    ///         Ok(())
    ///     })?;
    ///     assert_eq!(staged, b"line\n");
    /// }
    /// # Ok(()) }
    /// ```
    pub fn stream(&self) -> Option<Stream<'_>> {
        use stream::Filter;
        let (path, op) = match self.command.as_ref().ok()? {
            Command::Grep(g) => (g.page_path()?, Filter::Grep(g)),
            Command::Wc(w) => {
                let (path, field) = w.single()?;
                (path, Filter::Wc(field))
            }
            Command::Archive(a) => return a.redirect_input().map(|input| Stream::Gunzip { input }),
            _ => return None,
        };
        if matches!(path, "" | "-") {
            return None;
        }
        Some(Stream::Pages(PageFilter {
            plan: self,
            path,
            op,
        }))
    }

    pub fn inputs<'b>(&'b self, stdin: &'b [u8]) -> Result<Inputs<'b>> {
        use Command::*;
        Ok(match &self.command {
            Err(_) => Inputs::default(),
            Ok(Text(a)) => a.inputs(),
            Ok(Wc(a)) => Inputs::data(&a.files),
            Ok(Grep(a)) => a.inputs(),
            Ok(Sed(a)) => a.inputs(),
            Ok(Sql(a)) => return a.inputs(stdin),
            Ok(Rdf(a)) => a.inputs(),
            Ok(Jq(a)) => a.inputs(),
            Ok(Awk(a)) => a.inputs(),
            Ok(Diff(a)) => a.inputs(),
            Ok(Archive(a)) => a.inputs(),
            Ok(Base64(a)) => a.inputs(),
            Ok(Csv(a)) => a.inputs(),
        })
    }

    pub(super) fn error(&self, e: &str) -> NativeResponse {
        failure(self.status, &format!("{}: {e}", self.name))
    }

    /// Leave request.argv empty to use the original borrowed arguments.
    /// Supplying different arguments after authorization is an error.
    pub fn invoke(self, mut r: NativeRequest, ctx: protocol::Context<'_>) -> NativeResponse {
        let cancel = latched(ctx.cancelled);
        let stdin = core::mem::take(&mut r.stdin);
        let mut c = Context::new(&r, stdin, &cancel);
        let result = (|| {
            check_cancel(&cancel)?;
            if !r.argv.is_empty() && self.argv != r.argv {
                return Err("argument mismatch".into());
            }
            c.validate()?;
            use Command::*;
            let command = self.command?;
            if ctx.snapshot.is_some() && !matches!(command, Sql(_)) {
                return Err("invalid database snapshot".into());
            }
            match command {
                Text(a) => a.run(&mut c),
                Wc(a) => a.run(&mut c),
                Grep(a) => a.run(&mut c),
                Sed(a) => a.run(&mut c),
                Sql(a) => a.run(&mut c, ctx.snapshot),
                Rdf(a) => a.run(&mut c),
                Jq(a) => a.run(&mut c),
                Awk(a) => a.run(&mut c),
                Diff(a) => a.run(&mut c),
                Archive(a) => a.run(&mut c),
                Base64(a) => a.run(&mut c),
                Csv(a) => a.run(&mut c),
            }
        })();
        if cancel() {
            return failure(130, "cancelled");
        }
        if let Err(e) = result {
            c.error(self.status, &format!("{}: {e}", self.name));
        }
        c.reply()
    }
}
