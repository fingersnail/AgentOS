//! SQLite file images, on-demand read-only paging, and the sqlite3 command.
use super::*;
use alloc::{boxed::Box, rc::Rc};
use graphitesql::func::ops::to_text;
use graphitesql::{
    self as db,
    sql::ast::Statement as Stmt,
    vfs::{File as VFile, OpenFlags, Vfs},
};
pub use graphitesql::{Connection, Params, QueryResult, Value};

pub use protocol::Pages;
struct Snapshot(Rc<dyn Pages>);
fn denied() -> db::Error {
    db::Error::Io("read-only snapshot".into())
}
impl VFile for Snapshot {
    fn size(&self) -> db::Result<u64> {
        Ok(self.0.size())
    }
    fn read_exact_at(&self, dest: &mut [u8], offset: u64) -> db::Result<()> {
        if offset
            .checked_add(dest.len() as u64)
            .is_none_or(|end| end > self.0.size())
        {
            return Err(db::Error::Io("short read".into()));
        }
        self.0.read_exact_at(offset, dest).map_err(db::Error::Io)
    }
    fn write_all_at(&mut self, _: &[u8], _: u64) -> db::Result<()> {
        Err(denied())
    }
    fn truncate(&mut self, _: u64) -> db::Result<()> {
        Err(denied())
    }
    fn sync(&mut self) -> db::Result<()> {
        Ok(())
    }
}
impl Vfs for Snapshot {
    fn open(&self, p: &str, f: OpenFlags) -> db::Result<Box<dyn VFile>> {
        if p != "main" || f.write || f.create {
            return Err(denied());
        }
        Ok(Box::new(Snapshot(self.0.clone())))
    }
    fn delete(&self, _: &str) -> db::Result<()> {
        Err(denied())
    }
    fn exists(&self, p: &str) -> db::Result<bool> {
        Ok(p == "main")
    }
}
/// For large, checkpointed SQLite databases. No journal or adjacent pathname
/// is inferred. This API reads only the byte ranges requested by the pager.
pub fn open_snapshot(p: Rc<dyn Pages>) -> Result<Connection> {
    open_snapshot_with_cancel(p, &|| false)
}
pub fn open_snapshot_with_cancel(p: Rc<dyn Pages>, cancelled: Cancel) -> Result<Connection> {
    let db = Connection::open_readonly_vfs_interruptible(&Snapshot(p), "main", cancelled)
        .map_err(|e| e.to_string())?;
    limits(&db);
    Ok(db)
}
fn limits(db: &Connection) {
    db.limit(0, LIMIT as i32);
    db.limit(1, 65536);
    db.limit(2, 512);
    db.limit(3, 128);
    db.limit(7, 0);
    db.limit(9, 1024);
    db.limit(10, 32);
}
fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
#[derive(Default)]
struct Shell {
    header: bool,
    sep: String,
    mode: String,
    null: String,
    readonly: bool,
    dirty: bool,
    statements: usize,
}
impl Shell {
    fn mode(&mut self, mode: &str) -> Result<()> {
        self.sep = match mode {
            "list" | "json" | "line" | "column" => "|",
            "tabs" => "\t",
            "csv" => ",",
            _ => return Err("unsupported sqlite output mode".into()),
        }
        .into();
        self.mode = mode.into();
        Ok(())
    }
    fn display(&self, c: &mut Context, result: QueryResult) -> Result<()> {
        if result.rows.is_empty() {
            return Ok(());
        }
        let mut budget = Budget::new(c.cancel);
        let mut widths = vec![0; result.columns.len()];
        if self.mode == "column" {
            for (i, w) in widths.iter_mut().enumerate() {
                if self.header {
                    *w = result.columns[i].len()
                }
                for row in &result.rows {
                    budget.tick()?;
                    if let Some(v) = row.get(i) {
                        *w = (*w).max(to_text(v).len())
                    }
                }
            }
        }
        let render = |c: &mut Context, row: &[Value], labels: bool| -> Result<()> {
            for (i, v) in row.iter().enumerate() {
                let key = result.columns.get(i).ok_or("invalid column metadata")?;
                if self.mode == "json" {
                    c.emit(if i > 0 { b"," } else { b"{" })?;
                    c.emit(&serde_json::to_vec(key).map_err(|_| "invalid column")?)?;
                    c.emit(b":")?;
                    match v {
                        Value::Null => c.emit(b"null")?,
                        Value::Integer(_) | Value::Real(_) => c.emit(to_text(v).as_bytes())?,
                        _ => {
                            c.emit(&serde_json::to_vec(&to_text(v)).map_err(|_| "invalid string")?)?
                        }
                    }
                    continue;
                }
                if self.mode == "line" {
                    let width = result.columns.iter().map(String::len).max().unwrap_or(0);
                    c.emit(format!("{key:>width$} = ").as_bytes())?
                } else if i > 0 {
                    c.emit(if self.mode == "column" {
                        b"  "
                    } else {
                        self.sep.as_bytes()
                    })?
                }
                let text;
                let data = match v {
                    Value::Blob(b) => b.as_slice(),
                    Value::Text(b) => b.as_bytes(),
                    Value::Null => self.null.as_bytes(),
                    _ => {
                        text = to_text(v);
                        text.as_bytes()
                    }
                };
                if self.mode == "csv"
                    && (data.iter().any(|b| b" ,\"\n\r\t".contains(b))
                        || data.is_empty() && !matches!(v, Value::Null))
                {
                    c.emit(b"\"")?;
                    for &b in data {
                        if b == 34 {
                            c.emit(b"\"")?
                        }
                        c.emit(&[b])?
                    }
                    c.emit(b"\"")?
                } else {
                    c.emit(data)?
                }
                if self.mode == "column" && i + 1 < row.len() {
                    c.emit(&vec![32; widths[i].saturating_sub(data.len())])?
                }
                if self.mode == "line" {
                    c.emit(b"\n")?
                }
            }
            match self.mode.as_str() {
                "json" => c.emit(b"}"),
                "csv" => c.emit(b"\r\n"),
                "line" => Ok(()),
                _ => {
                    c.emit(b"\n")?;
                    if labels && self.mode == "column" {
                        for (i, &w) in widths.iter().enumerate() {
                            if i > 0 {
                                c.emit(b"  ")?
                            }
                            c.emit(&vec![b'-'; w])?
                        }
                        c.emit(b"\n")?
                    }
                    Ok(())
                }
            }
        };
        if self.header && !matches!(self.mode.as_str(), "json" | "line") {
            let names: Vec<_> = result
                .columns
                .iter()
                .map(|x| Value::Text(x.clone().into()))
                .collect();
            render(c, &names, true)?
        }
        for (i, row) in result.rows.iter().enumerate() {
            budget.tick()?;
            if self.mode == "json" {
                c.emit(if i > 0 { b",\n" } else { b"[" })?
            }
            if i > 0 && self.mode == "line" {
                c.emit(b"\n")?
            }
            render(c, row, false)?
        }
        if self.mode == "json" {
            c.emit(b"]\n")?
        }
        Ok(())
    }
    fn statement(&mut self, c: &mut Context, db: &mut Connection, s: &str) -> Result<()> {
        let s = s.trim();
        if s.is_empty() {
            return Ok(());
        }
        check_cancel(c.cancel)?;
        self.statements += 1;
        if self.statements > 2048 || s.len() > 65536 {
            return Err("statement limit".into());
        }
        let Some(single) = db.prepare_single(s).map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let stmt = single.statement();
        let params = Params::default();
        let result = match stmt {
            Stmt::Select(_) | Stmt::Explain { .. } => single.query(&params, c.cancel),
            Stmt::Begin(_)
            | Stmt::Commit
            | Stmt::Rollback
            | Stmt::Savepoint(_)
            | Stmt::Release(_)
            | Stmt::RollbackTo(_) => {
                single
                    .execute(&params, c.cancel)
                    .map_err(|e| e.to_string())?;
                return Ok(());
            }
            Stmt::Pragma(p) => {
                if self.readonly
                    && p.value.is_some()
                    && !matches!(
                        p.name.to_ascii_lowercase().as_str(),
                        "table_info"
                            | "table_xinfo"
                            | "index_info"
                            | "index_xinfo"
                            | "index_list"
                            | "foreign_key_list"
                            | "foreign_key_check"
                            | "integrity_check"
                            | "quick_check"
                            | "table_list"
                    )
                {
                    return Err("attempt to change a readonly database".into());
                }
                if self.readonly {
                    // A Pages snapshot has no write pager. Use the read VM
                    // even for parameterized metadata such as index_list(t).
                    single.query(&params, c.cancel)
                } else {
                    self.dirty = true;
                    single.pragma(&params, c.cancel)
                }
            }
            Stmt::Vacuum { into: Some(_), .. }
            | Stmt::Attach { .. }
            | Stmt::Detach(_)
            | Stmt::DetachExpr(_) => {
                return Err("attached files unavailable".into());
            }
            _ => {
                if self.readonly {
                    return Err("attempt to write a readonly database".into());
                }
                self.dirty = true;
                if matches!(stmt, Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)) {
                    single.returning(&params, c.cancel)
                } else {
                    single
                        .execute(&params, c.cancel)
                        .map_err(|e| e.to_string())?;
                    return Ok(());
                }
            }
        }
        .map_err(|e| e.to_string())?;
        self.display(c, result)
    }
    fn dot(
        &mut self,
        c: &mut Context,
        db: &mut Connection,
        cmd: &str,
        arg: &str,
        depth: usize,
    ) -> Result<()> {
        match cmd {
            ".mode" => self.mode(arg)?,
            ".header" | ".headers" => {
                self.header = match arg {
                    "on" | "1" => true,
                    "off" | "0" => false,
                    _ => return Err("expected on/off".into()),
                }
            }
            ".separator" => self.sep = arg.trim_matches('"').replace("\\t", "\t"),
            ".nullvalue" => self.null = arg.into(),
            ".read" => {
                let src = c.bytes(arg)?;
                self.batch(
                    c,
                    db,
                    core::str::from_utf8(&src).map_err(|_| "invalid SQL file")?,
                    depth + 1,
                )?
            }
            ".tables" | ".indexes" | ".schema" => {
                let cond = if arg.is_empty() {
                    String::new()
                } else {
                    let pattern = sql_string(arg);
                    if cmd == ".schema" {
                        // The shell accepts both LIKE and lowercase glob
                        // patterns in .schema, also against qualified names.
                        format!(
                            " AND (tbl_name LIKE {pattern} OR lower(tbl_name) GLOB {pattern} OR ('main.' || tbl_name) LIKE {pattern} OR ('main.' || lower(tbl_name)) GLOB {pattern})"
                        )
                    } else {
                        format!(" AND tbl_name LIKE {pattern}")
                    }
                };
                let query = match cmd {
                    ".schema" => format!(
                        "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'{cond} ORDER BY rowid"
                    ),
                    ".tables" => format!(
                        "SELECT name FROM sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%'{cond} ORDER BY name"
                    ),
                    _ => format!(
                        "SELECT name FROM sqlite_master WHERE type='index'{cond} ORDER BY name"
                    ),
                };
                let result = db
                    .query_params_interruptible(&query, &Params::default(), c.cancel)
                    .map_err(|e| e.to_string())?;
                let names: Vec<_> = result
                    .rows
                    .iter()
                    .filter_map(|r| r.first().map(to_text))
                    .collect();
                if cmd == ".schema" {
                    for name in names {
                        c.emit(name.as_bytes())?;
                        c.emit(b";\n")?
                    }
                } else if !names.is_empty() {
                    let width = names.iter().map(String::len).max().unwrap_or(1) + 2;
                    let rows = names.len().div_ceil((80 / width).max(1));
                    for i in 0..rows {
                        for (n, v) in names.iter().skip(i).step_by(rows).enumerate() {
                            if n != 0 {
                                c.emit(b"  ")?
                            }
                            c.emit(v.as_bytes())?;
                            // The CLI pads the last column as well.
                            let mut pad = width - 2 - v.len();
                            while pad > 0 {
                                let n = pad.min(64);
                                c.emit(&[b' '; 64][..n])?;
                                pad -= n;
                            }
                        }
                        c.emit(b"\n")?
                    }
                }
            }
            _ => return Err(format!("unknown command: {cmd}")),
        }
        Ok(())
    }
    fn batch(
        &mut self,
        c: &mut Context,
        db: &mut Connection,
        source: &str,
        depth: usize,
    ) -> Result<()> {
        if depth > 8 {
            return Err("SQL include depth".into());
        }
        segments(source, c.cancel, |part| match part {
            Segment::Dot(cmd, arg) => self.dot(c, db, cmd, arg, depth),
            Segment::Sql(text) => self.statement(c, db, text),
        })
    }
}

enum Segment<'a> {
    Dot(&'a str, &'a str),
    Sql(&'a str),
}

// Both sparse staging and execution must agree on dot commands. A .read
// inside a multi-line SQL literal must never cause a workspace lookup.
fn segments<'a>(
    source: &'a str,
    cancel: Cancel,
    mut visit: impl FnMut(Segment<'a>) -> Result<()>,
) -> Result<()> {
    let mut start = 0;
    let mut end = 0;
    let mut blank = true;
    let mut budget = Budget::after_poll(cancel);
    for line in source.split_inclusive('\n') {
        if blank && line.trim_start().starts_with('.') {
            budget.tick()?;
            end += line.len();
            start = end;
            let line = line.trim();
            let (cmd, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let arg = arg.trim();
            visit(Segment::Dot(
                cmd,
                if cmd == ".read" {
                    arg.trim_matches(['\'', '"'])
                } else {
                    arg
                },
            ))?;
            continue;
        }
        for segment in line.split_inclusive(';') {
            budget.tick()?;
            end += segment.len();
            if end - start > 65536 {
                return Err("SQL statement size".into());
            }
            blank = blank && segment.trim().is_empty();
            let pending = &source[start..end];
            if segment.ends_with(';') && db::util::complete::complete(pending.as_bytes()) {
                visit(Segment::Sql(pending))?;
                start = end;
                blank = true;
            }
        }
    }
    visit(Segment::Sql(&source[start..]))
}

/// List direct shell includes. The caller supplies each included script
/// separately, under the same workspace permissions and depth limit.
pub fn scripts(source: &str) -> Result<Vec<&str>> {
    let mut files = vec![];
    segments(source, &|| false, |part| {
        if let Segment::Dot(".read", path) = part {
            if files.len() >= 1024 {
                return Err("SQL input limit".into());
            }
            files.push(path);
        }
        Ok(())
    })?;
    Ok(files)
}

/// Run the sqlite3 shell over one pinned read-only workspace file. The
/// revision is supplied separately from the sparse v1 files (e.g. .read
/// scripts). Never infer a file from a host path or ignore a path mismatch.
pub fn execute_snapshot(req: &Request, path: &str, mode: u16, revision: Rc<dyn Pages>) -> Reply {
    if req.argv.first().is_none_or(|n| basename(n) != "sqlite3") {
        return wire(failure(1, "invalid database snapshot"));
    }
    legacy(
        Cow::Borrowed(req),
        protocol::Context {
            snapshot: Some(protocol::Snapshot {
                path: path.into(),
                mode,
                pages: revision,
            }),
            ..Default::default()
        },
    )
    .expect("known command")
}
// Do not leave a connection or its construction temporaries on a carrier
// for the full duration of parsing, planning and execution.
#[inline(never)]
fn connect(
    snapshot: Option<Rc<dyn Pages>>,
    original: &[u8],
    cancelled: Cancel,
) -> Result<Box<Connection>> {
    if let Some(p) = snapshot {
        return open_snapshot_with_cancel(p, cancelled).map(Box::new);
    }
    let db = if original.is_empty() {
        Connection::open_memory()
    } else {
        Connection::deserialize(original)
    }
    .map_err(|e| e.to_string())?;
    limits(&db);
    Ok(Box::new(db))
}

pub(super) struct Args<'a> {
    shell: Shell,
    commands: Vec<&'a str>,
    name: Option<&'a str>,
    reads_stdin: bool,
}
impl<'a> Args<'a> {
    pub(super) fn parse(a: &[&'a str]) -> Result<Self> {
        let mut shell = Shell::default();
        shell.mode("list")?;
        let mut commands = vec![];
        let mut positional = false;
        let mut args = a.iter().copied();
        let mut name = None;
        while let Some(s) = args.next() {
            if name.is_some() {
                positional = true;
                commands.push(s);
                continue;
            }
            match s {
                "-header" | "-headers" => shell.header = true,
                "-noheader" => shell.header = false,
                "-readonly" => shell.readonly = true,
                "-batch" | "-bail" => (),
                "-json" | "-list" | "-csv" | "-line" | "-column" | "-tabs" => {
                    shell.mode(&s[1..])?
                }
                "-separator" => shell.sep = args.next().ok_or("missing separator")?.into(),
                "-nullvalue" => shell.null = args.next().ok_or("missing value")?.into(),
                "-cmd" => commands.push(args.next().ok_or("missing command")?),
                _ if s.starts_with('-') => return Err(format!("unknown option {s}")),
                _ => name = Some(s),
            }
        }
        Ok(Self {
            shell,
            commands,
            name: name.filter(|s| !matches!(*s, "" | ":memory:")),
            reads_stdin: !positional,
        })
    }

    pub(super) fn inputs<'b>(&'b self, stdin: &'b [u8]) -> Result<Inputs<'b>> {
        let mut inputs = Inputs {
            reads_stdin: self.reads_stdin,
            database: self.name.map(|name| (name, self.shell.readonly)),
            ..Default::default()
        };
        for cmd in self.commands.iter().copied().chain(
            self.reads_stdin
                .then(|| core::str::from_utf8(stdin).ok())
                .flatten(),
        ) {
            inputs.files.extend(scripts(cmd)?);
            if inputs.files.len() > 1024 {
                return Err("SQL input limit".into());
            }
        }
        Ok(inputs)
    }

    pub(super) fn run(self, c: &mut Context, snapshot: Option<protocol::Snapshot>) -> Result<()> {
        let Self {
            mut shell,
            commands,
            name,
            reads_stdin,
        } = self;
        let mut original = &[][..];
        let path = name.map(|n| c.path(n)).transpose()?;
        let mut db = if let Some(s) = snapshot {
            if !canonical(&s.path) || !valid_file_mode(s.mode) || c.req.files.contains_key(&s.path) {
                return Err("invalid database snapshot".into());
            }
            if s.mode & 0o400 == 0 {
                return Err(format!("{}: Permission denied", s.path));
            }
            if path.as_ref() != Some(&s.path) {
                return Err("database path does not match snapshot".into());
            }
            shell.readonly = true;
            connect(Some(s.pages), &[], c.cancel)?
        } else {
            if let (Some(name), Some(p)) = (name, &path) {
                // At open there are no staged mutations. Keep the original
                // image borrowed for the final comparison, including on rollback.
                if let Some(f) = c.req.files.get(p) {
                    if f.mode & 0o400 == 0 {
                        return Err(format!("{name}: Permission denied"));
                    }
                    shell.readonly |= f.mode & 0o200 == 0;
                    original = &f.data;
                } else if shell.readonly {
                    return Err(format!("{name}: No such file or directory"));
                } else {
                    c.check(parent(p), 0o300)?
                }
            }
            connect(None, original, c.cancel)?
        };
        let stdin = core::mem::take(&mut c.stdin);
        let extra = if reads_stdin {
            Some(core::str::from_utf8(&stdin).map_err(|_| "SQL must be UTF-8")?)
        } else {
            None
        };
        let result = commands
            .into_iter()
            .chain(extra)
            .try_for_each(|s| shell.batch(c, &mut db, s, 0));
        // The database is private. On interruption drop the whole image,
        // including prior local commits, without serializing or issuing more SQL.
        check_cancel(c.cancel)?;
        if !db.is_autocommit() {
            db.execute("ROLLBACK").map_err(|e| e.to_string())?;
        }
        if shell.dirty
            && let (Some(name), Some(path)) = (name, path)
        {
            let bytes = db.serialize().map_err(|e| e.to_string())?;
            if original != bytes {
                c.write_at(name, path, bytes, 0o644, false)?
            }
        }
        result
    }
}
