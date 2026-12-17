//! Python DB-API subset over a private, bounded SQLite file image. Only a
//! successful commit or autocommitted schema statement emits a new revision.
use super::*;
use crate::builtins::arg;
use Object::{Cursor, Database, Seq};
use V::*;
use graphitesql::{Connection, Params, Value, sql::ast::Statement as Sql};

pub struct Db {
    conn: Box<Connection>,
    path: Option<String>,
    writable: bool,
}
pub struct Rows {
    pub db: usize,
    rows: alloc::vec::IntoIter<V>,
    closed: bool,
}
const CLOSED: &str = "ProgrammingError: closed SQLite handle";
fn problem(e: graphitesql::Error) -> String {
    match e {
        graphitesql::Error::Constraint(..) | graphitesql::Error::ConstraintCode(..) => {
            "IntegrityError: SQLite constraint".into()
        }
        _ => "OperationalError: SQLite operation failed".into(),
    }
}
fn sql_value(v: &V) -> R<Value> {
    Ok(match v {
        Nil => Value::Null,
        B(b) => Value::Integer(*b as i64),
        I(x) => Value::Integer(*x),
        F(x) => Value::Real(*x),
        S(s) => Value::Text(s.as_ref().into()),
        Bytes(s) => Value::Blob(s.to_vec()),
        _ => return Err("ProgrammingError: unsupported parameter".into()),
    })
}
fn python_value(v: Value) -> V {
    match v {
        Value::Null => Nil,
        Value::Integer(x) => I(x),
        Value::Real(x) => F(x),
        Value::Text(s) => V::text(s.as_str()),
        Value::Blob(b) => Bytes(b.into()),
    }
}
// Keep the connection and constructor temporaries out of the interpreter
// frame before entering the recursive parser on a worker stack.
#[inline(never)]
fn open_db(bytes: &[u8]) -> R<Box<Connection>> {
    let conn = if bytes.is_empty() {
        Connection::open_memory()
    } else {
        Connection::deserialize(bytes)
    };
    conn.map(Box::new).map_err(problem)
}
impl Vm<'_> {
    pub fn connect(&mut self, n: &str, a: Vec<V>, kw: Kw) -> R<V> {
        if n != "sqlite3.connect" || !kw.is_empty() || a.len() != 1 {
            return Err("NotImplementedError: SQLite connection options".into());
        }
        let name = a[0].string()?;
        let mut writable = true;
        self.charge(MAX)?;
        let (path, conn) = if name == ":memory:" {
            (None, open_db(&[])?)
        } else {
            let path = self.fs.path(name)?;
            if self
                .arena
                .iter()
                .any(|o| matches!(o,Database(Some(x)) if x.path.as_ref()==Some(&path)))
            {
                return Err("OperationalError: SQLite revision already open".into());
            }
            if !self.fs.files.contains_key(&path) {
                self.fs.write(&path, &[], 0, true)?
            }
            let b = self.fs.read(&path)?;
            writable = self.fs.files[&path].0 & 0o200 != 0;
            (Some(path), open_db(b)?)
        };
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
        self.alloc(Database(Some(Box::new(Db {
            conn,
            path,
            writable,
        }))))
    }
    fn flush_db(&mut self, id: usize) -> R<()> {
        let Database(Some(db)) = &self.arena[id] else {
            return Err(CLOSED.into());
        };
        if let Some(p) = &db.path {
            let bytes = db.conn.serialize().map_err(problem)?;
            limited(bytes.len(), MAX)?;
            self.fs.write(p, &bytes, 0, true)?;
        }
        Ok(())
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
            match &mut self.arena[id] {
                Database(db) => *db = None,
                Cursor(c) => {
                    c.closed = true;
                    c.rows = vec![].into_iter()
                }
                _ => unreachable!(),
            }
            return Ok(Nil);
        }
        if !matches!(self.arena[db_id], Database(Some(_))) {
            return Err(CLOSED.into());
        }
        if let Cursor(c) = &mut self.arena[id] {
            if n == "fetchone" && a.is_empty() {
                return Ok(c.rows.next().unwrap_or(Nil));
            }
            if n == "fetchall" && a.is_empty() {
                let rows = c.rows.by_ref().collect();
                return self.list(rows);
            }
        } else if a.is_empty() {
            if n == "cursor" {
                return self.alloc(Cursor(Rows {
                    db: id,
                    rows: vec![].into_iter(),
                    closed: false,
                }));
            }
            if matches!(n, "commit" | "rollback") {
                let Database(Some(db)) = &mut self.arena[id] else {
                    unreachable!()
                };
                if !db.conn.is_autocommit() {
                    db.conn.execute(n).map_err(problem)?;
                    if n == "commit" {
                        self.flush_db(id)?
                    }
                }
                return Ok(Nil);
            }
        }
        if n != "execute" || a.len() > 2 {
            return Err(format!("NotImplementedError: SQLite {n}"));
        }
        let sql = arg(&a, 0)?.string()?;
        limited(sql.len(), 65536)?;
        let mut params = Params::default();
        if let Some(args) = a.get(1) {
            params.positional = self.items(args)?.iter().map(sql_value).collect::<R<_>>()?;
            limited(params.positional.len(), 1024)?
        }
        self.tick()?;
        let mut stmts = graphitesql::sql::parse(sql).map_err(problem)?;
        if stmts.len() != 1 {
            return Err("ProgrammingError: expected one statement".into());
        }
        let stmt = stmts.pop().unwrap();
        let Database(Some(db)) = &mut self.arena[db_id] else {
            unreachable!()
        };
        let mut rows = vec![];
        match stmt {
            Sql::Select(_) | Sql::Explain { .. } => {
                let result = db.conn.query_params(sql, &params).map_err(problem)?;
                limited(result.rows.len(), ITEMS)?;
                for r in result.rows {
                    self.tick()?;
                    let values = r.into_iter().map(python_value).collect();
                    rows.push(self.alloc(Seq('(', values))?)
                }
            }
            Sql::Insert(_)
            | Sql::Update(_)
            | Sql::Delete(_)
            | Sql::CreateTable(_)
            | Sql::CreateIndex(_)
            | Sql::Drop(_)
            | Sql::Alter(_) => {
                if !db.writable {
                    return Err("OperationalError: read-only database".into());
                }
                if matches!(stmt, Sql::Insert(_) | Sql::Update(_) | Sql::Delete(_))
                    && db.conn.is_autocommit()
                {
                    db.conn.execute("BEGIN").map_err(problem)?;
                }
                db.conn.execute_params(sql, &params).map_err(problem)?;
                if db.conn.is_autocommit() {
                    self.flush_db(db_id)?
                }
            }
            _ => return Err("NotImplementedError: SQLite statement".into()),
        }
        if let Cursor(c) = &mut self.arena[id] {
            c.rows = rows.into_iter();
            Ok(Obj(id))
        } else {
            self.alloc(Cursor(Rows {
                db: id,
                closed: false,
                rows: rows.into_iter(),
            }))
        }
    }
}
