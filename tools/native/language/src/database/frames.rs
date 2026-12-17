//! In-memory, read-only frame queries for the DuckDB Python API subset.
//! The query engine is GraphiteSQL. No DuckDB files, extensions, scans
//! of external tables or persistent handles are available. Registration
//! retains a Python frame reference. Execution snapshots its current rows
//! into a fresh private transaction, then keeps only the consumable result.
use super::*;
use crate::data::Frame;
use Object::FrameQuery;

#[derive(Default)]
pub(crate) struct Connection {
    tables: BTreeMap<String, usize>,
    result: Option<(Batch, Vec<String>)>,
}
fn cell(v: &V) -> R<Scalar> {
    match v {
        Stamp(t) => {
            let mut s = t.isoformat(true)?;
            if s.ends_with("+00:00") {
                return Err("NotImplementedError: timezone column".into());
            }
            if s.ends_with(" 00:00:00") {
                s.truncate(10);
            }
            Ok(Scalar::Text(s.into()))
        }
        F(n) if n.is_nan() => Ok(Scalar::Null),
        _ => sql_value(v),
    }
}
impl Vm<'_> {
    pub(crate) fn frame_connect(&mut self, args: Vec<V>, kw: Kw) -> R<V> {
        if !kw.is_empty() || !(args.is_empty() || matches!(&args[..],[S(s)] if &**s==":memory:")) {
            return Err(
                "NotImplementedError: only a private in-memory frame connection is supported"
                    .into(),
            );
        }
        self.alloc(FrameQuery(Some(Box::default())))
    }
    fn frame_select(
        &self,
        tables: &BTreeMap<String, usize>,
        sql: &str,
        params: Vec<Scalar>,
    ) -> R<(Batch, Vec<String>)> {
        let mut cells = 0usize;
        let mut bytes = 0usize;
        for id in tables.values() {
            let f = self.frame(&Obj(*id))?;
            cells = cells.saturating_add(f.rows.len().saturating_mul(f.cols.len()));
            limited(cells, ITEMS)?;
            for row in &f.rows {
                if !self.interrupted && (self.cancelled)() {
                    return Err("KeyboardInterrupt".into());
                }
                for v in row {
                    bytes = bytes.saturating_add(match v {
                        S(s) => s.len(),
                        Bytes(b) => b.len(),
                        Stamp(_) => 19,
                        _ => 8,
                    });
                }
            }
        }
        limited(bytes, MAX)?;
        let available = self
            .budget
            .checked_sub(MAX + bytes + cells * 64)
            .ok_or("MemoryError: SQL table budget")?;
        let stop = || !self.interrupted && (self.cancelled)();
        let query = backend::frame_statement(sql, params.len())?;
        let mut image = backend::FrameImage::new()?;
        for (name, id) in tables {
            let f = self.frame(&Obj(*id))?;
            let rows = f.rows.iter().map(|row| row.iter().map(cell));
            image.table(name, &f.cols, rows, &stop)?;
        }
        let mut store = Store::open(image.finish(&stop)?, false, &stop)?;
        let Outcome::Query(rows, cols) =
            store.execute(backend::Sql::Frame(&query), params, &stop, available)?
        else {
            return Err("ProgrammingError: expected query".into());
        };
        limited(rows.len().saturating_mul(cols.len()), ITEMS)?;
        Ok((rows, cols))
    }
    pub(crate) fn frame_method(&mut self, id: usize, n: &str, args: Vec<V>, kw: Kw) -> R<V> {
        self.tick()?;
        if !kw.is_empty() {
            return Err("TypeError: unexpected connection keyword".into());
        }
        let FrameQuery(slot) = &mut self.arena[id] else {
            unreachable!()
        };
        if n == "close" && args.is_empty() {
            if let Some(mut con) = slot.take()
                && let Some((rows, cols)) = con.result.take()
            {
                self.budget += rows.bytes + column_bytes(&cols);
            }
            return Ok(Nil);
        }
        let con = slot.as_mut().ok_or("ProgrammingError: connection closed")?;
        match (n, &args[..]) {
            ("register", [name, obj]) => {
                let key = name.string()?;
                backend::identifier(key)?;
                self.frame(obj)?;
                self.charge(64 + key.len())?;
                let FrameQuery(Some(con)) = &mut self.arena[id] else {
                    unreachable!()
                };
                con.tables.insert(key.to_ascii_lowercase(), obj.id()?);
                Ok(Obj(id))
            }
            ("unregister", [name]) => {
                con.tables.remove(&name.string()?.to_ascii_lowercase());
                Ok(Obj(id))
            }
            ("execute", [sql] | [sql, _]) => {
                if let Some((rows, cols)) = con.result.take() {
                    self.budget += rows.bytes + column_bytes(&cols);
                }
                let params = if let Some(v) = args.get(1) {
                    self.items(v)?
                        .iter()
                        .map(sql_value)
                        .collect::<R<Vec<_>>>()?
                } else {
                    vec![]
                };
                let FrameQuery(Some(con)) = &self.arena[id] else {
                    unreachable!()
                };
                let (rows, cols) = self
                    .frame_select(&con.tables, sql.string()?, params)
                    .map_err(|e| {
                        if e.kind() == "KeyboardInterrupt" {
                            self.interrupt()
                        } else {
                            e
                        }
                    })?;
                self.charge(rows.bytes + column_bytes(&cols))?;
                let FrameQuery(Some(con)) = &mut self.arena[id] else {
                    unreachable!()
                };
                con.result = Some((rows, cols));
                Ok(Obj(id))
            }
            ("df" | "fetchdf", []) => {
                let Some((mut batch, cols)) = con.result.take() else {
                    return Ok(Nil);
                };
                self.budget += batch.bytes + column_bytes(&cols);
                let mut rows = Vec::with_capacity(batch.len());
                while let Some(row) = batch.take() {
                    self.tick()?;
                    self.charge(backend::payload(&row))?;
                    rows.push(row.into_iter().map(python_value).collect());
                }
                self.table(Frame { rows, cols })
            }
            _ => Err("NotImplementedError: unsupported frame connection method".into()),
        }
    }
}
