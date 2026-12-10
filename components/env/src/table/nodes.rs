//! Identities and timestamps of directories and symbolic links. Ordinary
//! files use their stable u32 binding slot plus three; these identities live
//! above that range. A saved table shares the records until the next edit.
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use iface_environment::{EnvironmentError, FileTimes};

pub(crate) const NODE_BASE: u64 = 1 << 62;
const ROOT: u64 = 1;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct NamedNodes {
    pub(crate) last: u64,
    rows: Option<Arc<BTreeMap<String, Metadata>>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Metadata {
    pub(crate) inode: u64,
    pub(crate) times: Option<FileTimes>,
}

impl NamedNodes {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&String, &Metadata)> {
        self.rows.iter().flat_map(|rows| rows.iter())
    }

    pub(crate) fn inode(&self, path: &str) -> Option<u64> {
        if path == "/" { Some(ROOT) } else { Some(self.rows.as_ref()?.get(path)?.inode) }
    }

    fn rows_mut(&mut self) -> &mut BTreeMap<String, Metadata> {
        Arc::make_mut(self.rows.get_or_insert_with(Default::default))
    }

    pub(crate) fn insert_saved(&mut self, path: String, inode: u64) {
        self.rows_mut().insert(path, Metadata { inode, times: None });
    }

    pub(crate) fn introduce(&mut self, path: &str, include_leaf: bool) -> Result<(), EnvironmentError> {
        let missing: Vec<_> = iface_environment::path_ancestors(path)
            .chain(include_leaf.then_some(path))
            .filter(|p| self.inode(p).is_none()).collect();
        if self.last.checked_add(missing.len() as u64).is_none_or(|end| end >= NODE_BASE) {
            return Err(EnvironmentError::Exhausted);
        }
        for p in missing {
            if self.inode(p).is_some() { continue; }
            self.last += 1;
            self.insert_saved(p.into(), NODE_BASE + self.last);
        }
        Ok(())
    }

    pub(crate) fn remove(&mut self, path: &str) {
        if self.rows.as_ref().is_some_and(|rows| rows.contains_key(path)) {
            self.rows_mut().remove(path);
        }
    }

    pub(crate) fn move_subtree(&mut self, from: &str, to: &str) {
        let Some(rows) = &self.rows else { return };
        let names = super::file_paths::subtree(rows, from);
        if names.is_empty() { return; }
        let rows = self.rows_mut();
        for name in names {
            let value = rows.remove(&name).expect("indexed namespace entry");
            rows.insert(alloc::format!("{to}{}", &name[from.len()..]), value);
        }
    }

    pub(crate) fn times(&self, path: &str) -> FileTimes {
        self.rows.as_ref().and_then(|rows| rows.get(path)).and_then(|row| row.times).unwrap_or_default()
    }

    pub(crate) fn times_mut(&mut self, path: &str) -> Option<&mut FileTimes> {
        let rows = self.rows_mut();
        let record = if path == "/" {
            rows.entry("/".into()).or_insert(Metadata { inode: ROOT, times: None })
        } else {
            rows.get_mut(path)?
        };
        Some(record.times.get_or_insert_with(Default::default))
    }
}
