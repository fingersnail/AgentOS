//! DB-API owns Python object lifetimes. The storage adapter only publishes
//! committed revisions and never borrows a Python tuple or a cursor handle.
use super::*;
use crate::builtins::arg;
use Object::{Cursor, Database, Seq};
use V::*;
mod backend;
pub(crate) mod frames;
mod storage;
pub(crate) use backend::SQLITE_VERSION;
use backend::{Batch, Outcome, Scalar, Store};
use storage::Main;

pub struct Db {
    store: Store,
    pub(super) path: Option<String>,
    revision: Option<alloc::sync::Weak<Vec<u8>>>,
}
pub struct Rows {
    db: usize,
    batch: Batch,
    // The description belongs to the statement, not to any particular
    // row. Both empty SELECTs and exhausted/closed cursors retain it.
    columns: Vec<String>,
    description: Option<usize>,
    closed: bool,
}
fn column_bytes(columns: &Vec<String>) -> usize {
    columns.capacity() * core::mem::size_of::<String>()
        + columns.iter().map(String::capacity).sum::<usize>()
}
const CLOSED: &str = "ProgrammingError: closed SQLite handle";
fn sql_value(v: &V) -> R<Scalar> {
    Ok(match v {
        Nil => Scalar::Null,
        B(b) => Scalar::Integer(*b as i64),
        I(x) => Scalar::Integer(*x),
        F(x) => Scalar::Real(*x),
        S(s) => Scalar::Text(s.as_ref().into()),
        Bytes(s) => Scalar::Blob(s.to_vec()),
        _ => return Err("ProgrammingError: unsupported parameter".into()),
    })
}
fn python_value(v: Scalar) -> V {
    match v {
        Scalar::Null => Nil,
        Scalar::Integer(x) => I(x),
        Scalar::Real(x) => F(x),
        Scalar::Text(s) => V::text(s.as_str()),
        Scalar::Blob(b) => Bytes(b.into()),
    }
}

impl Vm<'_> {
    pub fn connect(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        if n != "sqlite3.connect" || !kw.is_empty() || a.len() != 1 {
            return Err("NotImplementedError: SQLite connection options".into());
        }
        self.tick()?;
        limited(MAX, self.budget)?;
        let name = a[0].string()?;
        let (path, main, writable, revision) = if name == ":memory:" {
            (None, Main::image(Arc::default()), true, None)
        } else {
            let path = self.fs.path(name)?;
            if let Some(s) = &self.fs.snapshot
                && s.path == path
            {
                if s.mode & 0o400 == 0 {
                    return Err("PermissionError: unreadable snapshot".into());
                }
                (Some(path), Main::Snapshot(s.pages.clone()), false, None)
            } else {
                if self
                    .arena
                    .iter()
                    .any(|o| matches!(o,Database(Some(x)) if x.path.as_ref()==Some(&path)))
                {
                    return Err("OperationalError: SQLite revision already open".into());
                }
                self.fs.restore(&path)?;
                self.fs.closed.remove(&path);
                if !self.fs.files.contains_key(&path) {
                    self.fs.write(&path, &[], 0, true)?
                }
                let mode = self.fs.access(&path, true, false, false)?;
                let data = &self.fs.files[&path].1;
                (
                    Some(path),
                    Main::image(data.clone()),
                    mode & 0o200 != 0,
                    Some(Arc::downgrade(data)),
                )
            }
        };
        let store = Store::open(main, writable, &|| !self.interrupted && (self.cancelled)())
            .map_err(|e| {
                if e.kind() == "KeyboardInterrupt" {
                    self.interrupt()
                } else {
                    e
                }
            })?;
        self.charge(MAX)?;
        let result = self.alloc(Database(Some(Box::new(Db {
            store,
            path,
            revision,
        }))));
        if result.is_err() {
            self.budget += MAX;
        }
        result
    }
    fn close_db(&mut self, id: usize) {
        if let Database(slot) = &mut self.arena[id]
            && slot.take().is_some()
        {
            self.budget += MAX;
            for obj in &mut self.arena {
                if let Cursor(c) = obj
                    && c.db == id
                {
                    self.budget += core::mem::take(&mut c.batch).bytes;
                }
            }
        }
    }
    fn publish(&mut self, id: usize) -> R<()> {
        // An engine commit is still private. Check the current workspace
        // revision and aggregate size before replacing it atomically. If
        // publication fails, discard the private commit and dependent rows.
        let result = (|| {
            let Database(Some(db)) = &mut self.arena[id] else {
                return Err(CLOSED.into());
            };
            let Some(path) = db.path.as_ref() else {
                return Ok(());
            };
            self.fs.access(path, false, true, false)?;
            let current = &self.fs.files[path].1;
            if !db
                .revision
                .as_ref()
                .is_some_and(|old| old.ptr_eq(&Arc::downgrade(current)))
            {
                return Err("OperationalError: SQLite revision changed".into());
            }
            let data = db.store.revision()?;
            limited(data.len(), self.fs.space_for(path).min(MAX))?;
            if self.fs.output.is_some() {
                limited(data.len(), self.fs.resident_space(path))?;
            }
            db.revision = Some(Arc::downgrade(&data));
            self.fs.files.get_mut(path).unwrap().1 = data;
            self.fs.dirty.insert(path.clone());
            Ok(())
        })();
        if result.is_err() {
            self.close_db(id);
        }
        result
    }
    /// A connection context settles the transaction but leaves the
    /// connection open. A failed commit also attempts a rollback.
    pub(super) fn exit_transaction(&mut self, id: usize, success: bool) -> R<()> {
        if success {
            if let Err(e) = self.sql_method(id, "commit", vec![], Kw::new()) {
                if let Database(Some(db)) = &mut self.arena[id] {
                    db.store.finish(false)?;
                }
                return Err(e);
            }
        } else {
            let Database(Some(db)) = &mut self.arena[id] else {
                return Err(CLOSED.into());
            };
            db.store.finish(false)?;
        }
        Ok(())
    }
    fn fetch_row(&mut self, id: usize) -> R<V> {
        self.tick()?;
        let Cursor(c) = &mut self.arena[id] else {
            unreachable!()
        };
        let old = c.batch.bytes;
        let Some(row) = c.batch.take() else {
            return Ok(Nil);
        };
        self.budget += old - c.batch.bytes;
        self.charge(backend::payload(&row))?;
        self.alloc(Seq('(', row.into_iter().map(python_value).collect()))
    }
    pub(super) fn cursor_description(&mut self, id: usize) -> R<V> {
        let Cursor(c) = &self.arena[id] else {
            return Err(CLOSED.into());
        };
        if let Some(i) = c.description {
            return Ok(Obj(i));
        }
        if c.columns.is_empty() {
            return Ok(Nil);
        }
        // Allocate the DB-API seven-tuples only if requested. Keep one
        // immutable object across reads, including across EOF and close.
        let mut desc = Vec::with_capacity(c.columns.len());
        for i in 0..c.columns.len() {
            self.tick()?;
            let Cursor(c) = &self.arena[id] else {
                unreachable!()
            };
            let label = V::text(&c.columns[i]);
            self.charge(c.columns[i].len())?;
            desc.push(self.alloc(Seq('(', vec![label, Nil, Nil, Nil, Nil, Nil, Nil]))?);
        }
        let value = self.alloc(Seq('(', desc))?;
        let Cursor(c) = &mut self.arena[id] else {
            unreachable!()
        };
        self.budget += column_bytes(&c.columns);
        c.columns = Vec::new();
        c.description = Some(value.id()?);
        Ok(value)
    }
    fn cursor(&mut self, db: usize, batch: Batch, columns: Vec<String>) -> R<V> {
        let bytes = batch.bytes + column_bytes(&columns);
        self.charge(bytes)?;
        let result = self.alloc(Cursor(Rows {
            db,
            batch,
            columns,
            description: None,
            closed: false,
        }));
        if result.is_err() {
            self.budget += bytes;
        }
        result
    }
    pub fn sql_method(&mut self, id: usize, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        if !kw.is_empty() {
            return Err("TypeError: SQLite keywords".into());
        }
        let db_id = match &self.arena[id] {
            Database(_) => id,
            Cursor(c) if !c.closed => c.db,
            _ => return Err(CLOSED.into()),
        };
        if n == "close" && a.is_empty() {
            if let Cursor(c) = &mut self.arena[id] {
                self.budget += core::mem::take(&mut c.batch).bytes;
                c.closed = true;
            } else {
                self.close_db(id);
            }
            return Ok(Nil);
        }
        if !matches!(self.arena[db_id], Database(Some(_))) {
            return Err(CLOSED.into());
        }
        if let Cursor(c) = &mut self.arena[id] {
            if n == "fetchone" && a.is_empty() {
                return self.fetch_row(id);
            }
            let remaining = c.batch.len();
            let count = match (n, a.as_slice()) {
                ("fetchall", []) => Some(remaining),
                ("fetchmany", []) => Some(remaining.min(1)),
                ("fetchmany", [size]) => {
                    let count = size.int()?;
                    Some(if count <= 0 {
                        remaining
                    } else {
                        remaining.min(count as usize)
                    })
                }
                _ => None,
            };
            if let Some(count) = count {
                let mut rows = Vec::with_capacity(count);
                for _ in 0..count {
                    rows.push(self.fetch_row(id)?);
                }
                return self.list(rows);
            }
        } else if a.is_empty() {
            if n == "cursor" {
                return self.cursor(id, Batch::default(), Vec::new());
            }
            if matches!(n, "commit" | "rollback") {
                self.tick()?;
                let Database(Some(db)) = &mut self.arena[id] else {
                    unreachable!()
                };
                if db.store.finish(n == "commit")? {
                    self.publish(id)?;
                }
                return Ok(Nil);
            }
        }
        if n != "execute" || a.len() > 2 {
            return Err(format!("NotImplementedError: SQLite {n}").into());
        }
        let sql = arg(&a, 0)?.string()?;
        limited(sql.len(), 65536)?;
        if let Cursor(c) = &mut self.arena[id] {
            self.budget += core::mem::take(&mut c.batch).bytes;
        }
        let params = if let Some(args) = a.get(1) {
            let args = self.items(args)?;
            limited(args.len(), 1024)?;
            args.iter().map(sql_value).collect::<R<_>>()?
        } else {
            Vec::new()
        };
        self.tick()?;
        let Database(Some(db)) = &mut self.arena[db_id] else {
            unreachable!()
        };
        let stop = || !self.interrupted && (self.cancelled)();
        let statement = backend::Sql::DbApi(sql);
        let (batch, columns) = match db.store.execute(statement, params, &stop, self.budget) {
            Ok(Outcome::Query(rows, columns)) => (rows, columns),
            Ok(Outcome::Changed) => {
                self.publish(db_id)?;
                (Batch::default(), Vec::new())
            }
            Ok(Outcome::Pending) => (Batch::default(), Vec::new()),
            Err(e) => {
                if e.kind() == "KeyboardInterrupt" {
                    return Err(self.interrupt());
                }
                return Err(e);
            }
        };
        if id == db_id {
            self.cursor(db_id, batch, columns)
        } else {
            let Cursor(c) = &mut self.arena[id] else {
                unreachable!()
            };
            self.budget += column_bytes(&c.columns);
            c.columns = Vec::new();
            c.description = None;
            self.charge(batch.bytes + column_bytes(&columns))?;
            let Cursor(c) = &mut self.arena[id] else {
                unreachable!()
            };
            c.columns = columns;
            c.batch = batch;
            Ok(Obj(id))
        }
    }
}
