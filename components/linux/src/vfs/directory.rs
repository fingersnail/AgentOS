use super::*;
use iface_environment::{FilePathError, FileTimeTarget, FileTimes};

// Environment directory identities start at 1 << 62. Device slot numbers fit in u32.
const DEV_PTS_INODE: u64 = 1 << 61;

fn directory_inode(svc: &Linux, env: &ObjectId, path: &str) -> Sys<Option<u64>> {
    let inode = svc.env.directory_inode(env, path).map_err(path::path_errno)?;
    Ok(inode.or_else(|| (path == "/dev/pts").then_some(DEV_PTS_INODE)))
}

#[derive(Clone)]
pub(super) struct Directory {
    pub(super) name: String,
    pub(super) inode: u64,
    pub(super) mode: u16,
    times: FileTimes,
}

impl Directory {
    pub(super) fn open(svc: &Linux, env: &ObjectId, path: &str) -> Sys<Self> {
        let inode = directory_inode(svc, env, path)?.unwrap_or(1);
        let times = match svc.env.file_times(env, FileTimeTarget::Path(path)) {
            Ok(times) => times,
            Err(FilePathError::Missing) if inode == DEV_PTS_INODE => FileTimes::default(),
            Err(error) => return Err(path::path_errno(error)),
        };
        Ok(Self {
            name: path.into(),
            inode,
            mode: svc.mode(env, path, None)?,
            times,
        })
    }

    pub(super) fn record(&self) -> [u8; 144] {
        // A link count of one tells find to visit all subdirectories. The
        // environment has no exact link count for implicitly formed directories.
        let mut stat = stat_record(0o40000 | u32::from(self.mode), 4096, self.inode, 1);
        file_times::write_times(&mut stat, self.times);
        stat
    }

    pub(super) fn current_name(&self, svc: &Linux, env: &ObjectId) -> Sys<Option<String>> {
        let inode = |p: &str| directory_inode(svc, env, p);
        if inode(&self.name)? == Some(self.inode)
            || (self.inode == 1 && matches!(svc.search(env, &self.name)?, FileEntry::Directory))
        {
            return Ok(Some(self.name.clone()));
        }
        // The common case ends above. Only an open descriptor whose name was
        // removed or replaced needs to search the current namespace by identity.
        let mut names: BTreeSet<_> = svc.env.directories(env).map_err(|_| 5)?.into_iter().collect();
        for entry in svc.env.observe_file_view(env).map_err(|_| 5)? {
            if let Some(p) = entry.path {
                names.extend(iface_environment::path_ancestors(&p).map(String::from));
            }
        }
        for p in names {
            if inode(&p)? == Some(self.inode) { return Ok(Some(p)); }
        }
        Ok(None)
    }

    pub(super) fn stat(&self, svc: &Linux, env: &ObjectId) -> Sys<[u8; 144]> {
        if let Some(path) = self.current_name(svc, env)? {
            match Self::open(svc, env, &path) {
                Ok(current) if current.inode == self.inode => return Ok(current.record()),
                Ok(_) | Err(2) => (),
                Err(err) => return Err(err),
            }
        }
        Ok(self.record())
    }
}

pub(super) enum VirtualChild {
    Directory,
    Symlink(u64),
    Slave(u32),
}

pub(super) enum Child {
    Directory,
    Identified(u8, u64),
    Region(Slot, Region),
}

enum Listed<'a> {
    Published(Option<&'a Binding>),
    Virtual(VirtualChild),
}

impl Listed<'_> {
    fn capture(self) -> Result<Child, iface_environment::EnvironmentError> {
        Ok(match self {
            Self::Published(None) | Self::Virtual(VirtualChild::Directory) => Child::Directory,
            Self::Virtual(VirtualChild::Slave(id)) => Child::Identified(2, u64::from(id) + 3),
            Self::Virtual(VirtualChild::Symlink(inode)) => Child::Identified(10, inode),
            Self::Published(Some(binding)) => {
                let inode = u64::from(binding.slot) + 3;
                match &binding.target {
                    Target::Region(region) if !readonly::is(&region.object.kind) =>
                        Child::Region(binding.slot, region.try_clone()?),
                    Target::Interface(iface) if pty::is_master_device(iface) || MemDevice::bound(iface).is_some() =>
                        Child::Identified(2, inode),
                    _ => Child::Identified(8, inode),
                }
            }
        })
    }
}

pub(super) fn select_children(
    virtuals: BTreeMap<String, VirtualChild>, mut skip: usize, mut remaining: usize,
    visit: impl FnOnce(
        &mut dyn FnMut(&str, Option<&Binding>) -> Result<(), iface_environment::EnvironmentError>,
    ) -> Result<(), iface_environment::EnvironmentError>,
) -> Sys<Vec<(String, Child)>> {
    use iface_environment::EnvironmentError;
    let mut rows = Vec::new();
    let mut full = false;
    let mut keep = |name: &str, child: Listed<'_>| -> Result<(), EnvironmentError> {
        if full { return Ok(()); }
        if skip != 0 {
            skip -= 1;
            return Ok(());
        }
        let len = (20 + name.len()).next_multiple_of(8);
        if len > remaining {
            full = true;
            return Ok(());
        }
        let mut owned = String::new();
        let row = (|| {
            rows.try_reserve(1).map_err(|_| EnvironmentError::OutOfMemory)?;
            owned.try_reserve_exact(name.len()).map_err(|_| EnvironmentError::OutOfMemory)?;
            owned.push_str(name);
            Ok((owned, child.capture()?))
        })();
        match row {
            Ok(row) => { rows.push(row); remaining -= len; }
            Err(EnvironmentError::OutOfMemory) if !rows.is_empty() => full = true,
            Err(e) => return Err(e),
        }
        Ok(())
    };
    let mut extras = virtuals.into_iter().peekable();
    let visited = visit(&mut |name, binding| {
        while let Some((other, extra)) = extras.next_if(|(v, _)| v.as_str() < name) {
            keep(&other, Listed::Virtual(extra))?;
        }
        let extra = extras.next_if(|(v, _)| v == name);
        if let Some((_, extra)) = extra
            && (name == "." || name == ".." || matches!(extra, VirtualChild::Symlink(_)))
        {
            return keep(name, Listed::Virtual(extra));
        }
        keep(name, Listed::Published(binding))
    });
    if let Err(error) = visited {
        let allocation_failed = matches!(error, EnvironmentError::OutOfMemory | EnvironmentError::Exhausted);
        if allocation_failed && !rows.is_empty() { return Ok(rows); }
        return Err(if allocation_failed { 12 } else { 5 });
    }
    for (name, extra) in extras {
        keep(&name, Listed::Virtual(extra)).map_err(|_| 12)?;
    }
    if rows.is_empty() && full { return Err(22); }
    Ok(rows)
}

impl Child {
    pub(super) fn identity(&self, svc: &Linux, env: &ObjectId, path: &str) -> Sys<(u8, u64)> {
        match self {
            Self::Directory => Ok((4, directory_inode(svc, env, path)?.unwrap_or(1))),
            Self::Identified(kind, inode) => Ok((*kind, *inode)),
            Self::Region(slot, region) => {
                let file = svc.file_view.bound(svc, env, path, *slot, region)?;
                Ok((8, file.links(u64::from(*slot) + 3)?.inode))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readdir_reports_a_complete_prefix_when_the_source_runs_out_of_memory() {
        let listing = |emit| select_children(BTreeMap::new(), 0, 1024, |visit| {
            if emit { visit("alpha", None)?; }
            Err(iface_environment::EnvironmentError::OutOfMemory)
        });
        let rows = listing(true).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "alpha");
        assert!(matches!(listing(false), Err(12)));
    }

    #[test]
    fn readdir_merges_in_cookie_order_and_selects_only_whole_records() {
        let file = Binding {
            slot: 42, name: "body".into(), path: None,
            target: Target::Open(iface_environment::TargetKind::Region),
        };
        let page = |offset, limit| select_children(BTreeMap::from([
            (".".into(), VirtualChild::Directory), ("..".into(), VirtualChild::Directory),
            ("1".into(), VirtualChild::Slave(1)), ("2".into(), VirtualChild::Slave(2)),
            ("link".into(), VirtualChild::Symlink(17)), ("zz".into(), VirtualChild::Directory),
        ]), offset, limit, |push| {
            for name in [".", "1", "a", "link", "z"] { push(name, Some(&file))?; }
            Ok(())
        });
        let first = page(0, 96).unwrap();
        let labels = |rows: Vec<(String, Child)>| rows.into_iter().map(|(name, kind)| {
            let marker = match kind { Child::Directory => (4, 1), Child::Identified(k, i) => (k, i), _ => panic!() };
            (name, marker)
        }).collect::<Vec<_>>();
        assert_eq!(labels(first), [(".", (4, 1)), ("..", (4, 1)), ("1", (8, 45)), ("2", (2, 5))].map(|(n, k)| (n.into(), k)));
        assert_eq!(labels(page(4, 200).unwrap()),
            [("a", (8, 45)), ("link", (10, 17)), ("z", (8, 45)), ("zz", (4, 1))].map(|(n, k)| (n.into(), k)));
        assert!(matches!(page(0, 23), Err(22)));
        assert!(page(8, 0).unwrap().is_empty());
    }
}
