//! SQLite statement classification, transaction policy and result storage.
//! No interpreter objects or workspace paths are retained by this adapter.
use super::storage::Main;
use crate::{Arc, BTreeSet, Box, ITEMS, MAX, R, String, Vec, limited};
use alloc::borrow::Cow;
use core::{cell::Cell, mem::size_of};
pub(super) use graphitesql::Value as Scalar;
use graphitesql::{
    Connection, Error, Params,
    btree::{create_table_root, insert_table},
    format::encode_record,
    pager::WritePager,
    sql::ast::Statement,
};

// This is the compatibility version returned by SELECT sqlite_version()
// in the linked engine, not the identity of a CPython or SQLite C build.
pub(crate) const SQLITE_VERSION: &str = graphitesql::TARGET_SQLITE_VERSION;
pub(super) struct Store {
    conn: Box<Connection>,
    main: Main,
    writable: bool,
}
pub(super) enum Sql<'s> {
    DbApi(&'s str),
    Frame(&'s str),
}
pub(super) enum Outcome {
    Query(Batch, Vec<String>),
    Changed,
    Pending,
}
fn problem(e: Error) -> String {
    match e {
        Error::Constraint(..) | Error::ConstraintCode(..) => {
            "IntegrityError: SQLite constraint".into()
        }
        _ => "OperationalError: SQLite operation failed".into(),
    }
}

impl Store {
    #[inline(never)]
    pub(super) fn open(main: Main, writable: bool, cancelled: &dyn Fn() -> bool) -> R<Self> {
        let interrupted = Cell::new(false);
        let check = || {
            let done = interrupted.get() || cancelled();
            interrupted.set(done);
            done
        };
        let opened = main.open(writable, &check);
        if check() {
            return Err("KeyboardInterrupt".into());
        }
        let conn = Box::new(opened.map_err(problem)?);
        for (limit, value) in [
            (0, MAX as i32),
            (1, 65536),
            (2, 512),
            (3, 128),
            (7, 0),
            (9, 1024),
            (10, 32),
        ] {
            conn.limit(limit, value);
        }
        Ok(Self {
            conn,
            main,
            writable,
        })
    }
    pub(super) fn revision(&self) -> R<Arc<Vec<u8>>> {
        self.main
            .revision(&self.conn)
            .map_err(|e| problem(e).into())
    }
    pub(super) fn finish(&mut self, commit: bool) -> R<bool> {
        if self.conn.is_autocommit() {
            return Ok(false);
        }
        self.conn
            .execute(if commit { "COMMIT" } else { "ROLLBACK" })
            .map_err(problem)?;
        Ok(commit)
    }
    pub(super) fn execute(
        &mut self,
        input: Sql<'_>,
        values: Vec<Scalar>,
        cancelled: &dyn Fn() -> bool,
        available: usize,
    ) -> R<Outcome> {
        let params = Params {
            positional: values,
            ..Default::default()
        };
        let (Sql::Frame(statement) | Sql::DbApi(statement)) = input;
        let autocommit = self.conn.is_autocommit();
        let prepared = self
            .conn
            .prepare_single(statement)
            .map_err(problem)?
            .ok_or("ProgrammingError: expected one statement")?;
        let stmt = prepared.statement();
        let dml = matches!(
            stmt,
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        );
        let interrupted = Cell::new(false);
        let stop = || {
            let done = interrupted.get() || cancelled();
            interrupted.set(done);
            done
        };
        let error = |e| {
            if interrupted.get() {
                "KeyboardInterrupt".into()
            } else {
                problem(e)
            }
        };
        if stop() {
            return Err("KeyboardInterrupt".into());
        }
        if matches!(input, Sql::Frame(_)) && !matches!(stmt, Statement::Select(_)) {
            return Err("NotImplementedError: only SELECT and its CTEs are supported".into());
        }
        if matches!(stmt, Statement::Select(_) | Statement::Explain { .. })
            || matches!(stmt, Statement::Pragma(p) if p.name.eq_ignore_ascii_case("index_list"))
        {
            let query = prepared.query(&params, &stop).map_err(error)?;
            limited(query.columns.len(), ITEMS)?;
            return Batch::new(query.rows, available, cancelled)
                .map(|batch| Outcome::Query(batch, query.columns));
        }
        if !dml
            && !matches!(
                stmt,
                Statement::CreateTable(_)
                    | Statement::CreateIndex(_)
                    | Statement::Drop(_)
                    | Statement::Alter(_)
            )
        {
            return Err("NotImplementedError: SQLite statement".into());
        }
        if !self.writable {
            return Err("OperationalError: read-only database".into());
        }
        if dml && autocommit {
            // Only the first DML changes the connection state between
            // inspection and execution. Single borrows the old state and
            // cannot cross the implicit BEGIN required by Python.
            drop(prepared);
            self.conn.execute("BEGIN").map_err(problem)?;
            self.conn
                .execute_params_interruptible(statement, &params, &stop)
                .map_err(error)?;
        } else {
            prepared.execute(&params, &stop).map_err(error)?;
        }
        Ok(if self.conn.is_autocommit() {
            Outcome::Changed
        } else {
            Outcome::Pending
        })
    }
}

pub(super) fn payload(row: &[Scalar]) -> usize {
    row.iter()
        .map(|v| match v {
            Scalar::Text(t) => t.byte_len(),
            Scalar::Blob(b) => b.len(),
            _ => 0,
        })
        .sum()
}
fn row_bytes(row: &Vec<Scalar>) -> usize {
    row.capacity() * size_of::<Scalar>() + payload(row)
}

/// The engine returns owned rows. Move them into a cursor once and only
/// allocate Python tuples on fetch. The outer buffer lives until EOF.
#[derive(Default)]
pub(super) struct Batch {
    rows: alloc::vec::IntoIter<Vec<Scalar>>,
    pub(super) bytes: usize,
}
impl Batch {
    fn new(rows: Vec<Vec<Scalar>>, available: usize, stop: &dyn Fn() -> bool) -> R<Self> {
        limited(rows.len(), ITEMS)?;
        let mut bytes = rows.capacity() * size_of::<Vec<Scalar>>();
        for (i, row) in rows.iter().enumerate() {
            if i % 128 == 0 && stop() {
                return Err("KeyboardInterrupt".into());
            }
            bytes = bytes.saturating_add(row_bytes(row));
            limited(bytes, available)?;
        }
        Ok(Self {
            rows: rows.into_iter(),
            bytes,
        })
    }
    pub(super) fn take(&mut self) -> Option<Vec<Scalar>> {
        let row = self.rows.next()?;
        if self.rows.len() == 0 {
            *self = Self::default();
        } else {
            self.bytes -= row_bytes(&row);
        }
        Some(row)
    }
    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }
}

/// The tables are new, unindexed and have no affinity, constraints or
/// triggers. Populate their record b-trees directly in a private pager.
/// Executing CREATE for each frame would re-enter the SQL parser from
/// schema codegen on the Python worker stack. Never use this for DB-API
/// writes, where transactions, constraints and publication are observable.
pub(super) struct FrameImage {
    file: Main,
    pager: WritePager,
    tables: i64,
}

impl FrameImage {
    pub(super) fn new() -> R<Self> {
        const PAGE: usize = 4096;
        let file = Main::image(Arc::default());
        let pager =
            WritePager::create(Box::new(file.clone()), None, PAGE as u32).map_err(problem)?;
        pager.set_max_page_count((MAX / PAGE) as u32);
        Ok(Self {
            file,
            pager,
            tables: 0,
        })
    }

    pub(super) fn table(
        &mut self,
        name: &str,
        cols: &[String],
        rows: impl Iterator<Item = impl Iterator<Item = R<Scalar>>>,
        cancelled: &dyn Fn() -> bool,
    ) -> R<()> {
        // Registration has already validated and case-folded the table
        // name. Reject schema aliases and ambiguous columns just as CREATE
        // would. Only quoted identifiers enter the catalog definition.
        if name.starts_with("sqlite_") {
            return Err("OperationalError: reserved table name".into());
        }
        if cols.is_empty() || cols.len() > 512 {
            return Err("ValueError: unsupported column count".into());
        }
        let mut names = BTreeSet::new();
        let mut ddl = format!("CREATE TABLE \"{}\" (", name.replace('"', "\"\""));
        for (i, col) in cols.iter().enumerate() {
            identifier(col)?;
            if !names.insert(col.to_ascii_lowercase()) {
                return Err("OperationalError: duplicate column".into());
            }
            if i > 0 {
                ddl.push(',');
            }
            ddl.push('"');
            ddl.push_str(&col.replace('"', "\"\""));
            ddl.push('"');
        }
        ddl.push(')');
        limited(ddl.len(), 65536)?;
        let root = create_table_root(&mut self.pager).map_err(problem)?;
        self.tables += 1;
        let schema = encode_record(&[
            Scalar::Text("table".into()),
            Scalar::Text(name.into()),
            Scalar::Text(name.into()),
            Scalar::Integer(root.into()),
            Scalar::Text(ddl.into()),
        ]);
        insert_table(&mut self.pager, 1, self.tables, &schema).map_err(problem)?;
        let mut values = Vec::with_capacity(cols.len());
        for (i, row) in rows.enumerate() {
            if cancelled() {
                return Err("KeyboardInterrupt".into());
            }
            values.clear();
            for value in row {
                values.push(value?);
            }
            if values.len() != cols.len() {
                return Err("ValueError: inconsistent row width".into());
            }
            let record = encode_record(&values);
            insert_table(&mut self.pager, root, (i + 1) as i64, &record).map_err(problem)?;
        }
        Ok(())
    }

    pub(super) fn finish(mut self, cancelled: &dyn Fn() -> bool) -> R<Main> {
        if cancelled() {
            return Err("KeyboardInterrupt".into());
        }
        self.pager.header_mut().schema_cookie = self.tables as u32;
        self.pager.commit().map_err(problem)?;
        Ok(self.file)
    }
}

pub(super) fn identifier(name: &str) -> R<()> {
    if name.is_empty() || name.len() > 255 || name.contains('\0') {
        return Err("ValueError: invalid SQL identifier".into());
    }
    Ok(())
}

/// Translate typed date literals into the same canonical ISO representation
/// used for frame values. Do not interpret comments, quoted names or strings
/// as SQL keywords. The connection prepares and checks the resulting SELECT once.
pub(super) fn frame_statement(sql: &str, arity: usize) -> R<Cow<'_, str>> {
    use graphitesql::sql::token::{Param, Token, tokenize};
    limited(sql.len(), 65536)?;
    let tokens = tokenize(sql).map_err(problem)?;
    let mut params = 0;
    for t in &tokens {
        if let Token::Param(p) = &t.token {
            if !matches!(p, Param::Anonymous) {
                return Err("ProgrammingError: anonymous parameters only".into());
            }
            params += 1;
        }
    }
    if params != arity {
        return Err("ProgrammingError: incorrect parameter count".into());
    }
    let mut start = 0;
    let mut query = String::new();
    for pair in tokens.windows(2) {
        if let Token::Word(k) = &pair[0].token
            && k.eq_ignore_ascii_case("date")
            && let Token::Str(v) = &pair[1].token
        {
            let date = crate::data::Date::iso(v, true)?;
            if date.isoformat(false)? != *v {
                return Err("ValueError: invalid date literal".into());
            }
            query.push_str(&sql[start..pair[0].start]);
            start = pair[1].start;
        }
    }
    if start == 0 {
        return Ok(Cow::Borrowed(sql));
    }
    query.push_str(&sql[start..]);
    Ok(Cow::Owned(query))
}
