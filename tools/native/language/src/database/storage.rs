//! One main file per connection. Journal files are connection-private. A
//! workspace revision remains shared until the pager actually modifies it.
//! A supplied snapshot has no mutable representation or journal namespace.
use super::*;
use core::cell::RefCell;
use graphitesql::{
    self as sql,
    vfs::{File, OpenFlags, Vfs, memory::MemoryVfs},
};

#[derive(Clone)]
pub(super) enum Main {
    Snapshot(Rc<dyn Pages>),
    Image(Rc<RefCell<Arc<Vec<u8>>>>),
}
fn io() -> sql::Error {
    sql::Error::Io("invalid SQLite file access".into())
}
impl File for Main {
    fn size(&self) -> sql::Result<u64> {
        Ok(match self {
            Self::Snapshot(p) => p.size(),
            Self::Image(data) => data.borrow().len() as u64,
        })
    }
    fn read_exact_at(&self, dst: &mut [u8], pos: u64) -> sql::Result<()> {
        let size = self.size()?;
        let end = pos
            .checked_add(dst.len() as u64)
            .filter(|&n| n <= size)
            .ok_or_else(io)?;
        match self {
            Self::Snapshot(p) => p.read_exact_at(pos, dst).map_err(|_| io()),
            Self::Image(data) => {
                dst.copy_from_slice(&data.borrow()[pos as usize..end as usize]);
                Ok(())
            }
        }
    }
    fn write_all_at(&mut self, src: &[u8], pos: u64) -> sql::Result<()> {
        let Self::Image(data) = self else {
            return Err(io());
        };
        let end = pos
            .checked_add(src.len() as u64)
            .filter(|&n| n <= MAX as u64)
            .ok_or_else(io)? as usize;
        let mut data = data.borrow_mut();
        let bytes = Arc::make_mut(&mut data);
        if end > bytes.len() {
            bytes.resize(end, 0);
        }
        bytes[pos as usize..end].copy_from_slice(src);
        Ok(())
    }
    fn truncate(&mut self, n: u64) -> sql::Result<()> {
        let Self::Image(data) = self else {
            return Err(io());
        };
        if n > MAX as u64 {
            return Err(io());
        }
        Arc::make_mut(&mut data.borrow_mut()).resize(n as usize, 0);
        Ok(())
    }
    fn sync(&mut self) -> sql::Result<()> {
        Ok(())
    }
}
struct Files<'a>(&'a Main, MemoryVfs);
impl Vfs for Files<'_> {
    fn open(&self, path: &str, flags: OpenFlags) -> sql::Result<Box<dyn File>> {
        if matches!(self.0, Main::Snapshot(_)) && (path != "main" || flags.write || flags.create) {
            return Err(io());
        }
        match path {
            "main" => Ok(Box::new(self.0.clone())),
            "main-wal" | "main-journal" => self.1.open(path, flags),
            _ => Err(io()),
        }
    }
    fn delete(&self, path: &str) -> sql::Result<()> {
        if path == "main" || matches!(self.0, Main::Snapshot(_)) {
            return Err(io());
        }
        self.1.delete(path)
    }
    fn exists(&self, path: &str) -> sql::Result<bool> {
        if path == "main" {
            Ok(true)
        } else {
            self.1.exists(path)
        }
    }
}
impl Main {
    pub(super) fn image(data: Arc<Vec<u8>>) -> Self {
        Self::Image(Rc::new(RefCell::new(data)))
    }
    pub(super) fn open(
        &self,
        writable: bool,
        stop: &dyn Fn() -> bool,
    ) -> sql::Result<sql::Connection> {
        let vfs = Files(self, MemoryVfs::new());
        match self {
            Self::Image(data) if data.borrow().is_empty() => {
                sql::Connection::create_vfs(&vfs, "main", 4096)
            }
            Self::Snapshot(_) if writable => Err(io()),
            _ if !writable => sql::Connection::open_readonly_vfs_interruptible(&vfs, "main", stop),
            _ => sql::Connection::open_vfs(&vfs, "main"),
        }
    }
    pub(super) fn revision(&self, conn: &sql::Connection) -> sql::Result<Arc<Vec<u8>>> {
        let Self::Image(data) = self else {
            return Err(io());
        };
        let bytes = data.borrow();
        // WAL frames may not have reached main. Export a standalone image
        // through the pager in that case only.
        if bytes.get(18) == Some(&2) || bytes.get(19) == Some(&2) {
            conn.serialize().map(Arc::new)
        } else {
            Ok(bytes.clone())
        }
    }
}
