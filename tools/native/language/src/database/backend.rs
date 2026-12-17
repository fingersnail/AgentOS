//! SQLite statement classification, transaction policy and result storage.
//! No interpreter objects or workspace paths are retained by this adapter.
use super::storage::Main;
use crate::{Box, ITEMS, MAX, R, Rc, String, Vec, limited};
use core::{cell::Cell, mem::size_of};
pub(super) use graphitesql::Value as Scalar;
use graphitesql::{
    Connection, Error, Params,
    sql::{self, ast::Statement},
};

// This is the compatibility version returned by SELECT sqlite_version()
// in the linked engine, not the identity of a CPython or SQLite C build.
pub(crate) const SQLITE_VERSION: &str = graphitesql::TARGET_SQLITE_VERSION;
pub(super) struct Store {
    conn: Box<Connection>,
    main: Main,
    writable: bool,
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
        let opened = main.open(&check);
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
    pub(super) fn revision(&self) -> R<Rc<Vec<u8>>> {
        self.main.revision(&self.conn).map_err(problem)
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
        statement: &str,
        values: Vec<Scalar>,
        cancelled: &dyn Fn() -> bool,
        available: usize,
    ) -> R<Outcome> {
        let params = Params {
            positional: values,
            ..Default::default()
        };
        let mut parsed = sql::parse(statement).map_err(problem)?;
        if parsed.len() != 1 {
            return Err("ProgrammingError: expected one statement".into());
        }
        let stmt = parsed.pop().unwrap();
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
        let query = matches!(stmt, Statement::Select(_) | Statement::Explain { .. })
            || matches!(&stmt,Statement::Pragma(p) if p.name.eq_ignore_ascii_case("index_list"));
        match stmt {
            _ if query => {
                drop(stmt);
                let query = self
                    .conn
                    .query_params_interruptible(statement, &params, &stop)
                    .map_err(error)?;
                limited(query.columns.len(), ITEMS)?;
                Batch::new(query.rows, available, cancelled)
                    .map(|batch| Outcome::Query(batch, query.columns))
            }
            Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::Drop(_)
            | Statement::Alter(_) => {
                if !self.writable {
                    return Err("OperationalError: read-only database".into());
                }
                if matches!(
                    stmt,
                    Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
                ) && self.conn.is_autocommit()
                {
                    self.conn.execute("BEGIN").map_err(problem)?;
                }
                drop(stmt);
                self.conn
                    .execute_params_interruptible(statement, &params, &stop)
                    .map_err(error)?;
                Ok(if self.conn.is_autocommit() {
                    Outcome::Changed
                } else {
                    Outcome::Pending
                })
            }
            _ => Err("NotImplementedError: SQLite statement".into()),
        }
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
