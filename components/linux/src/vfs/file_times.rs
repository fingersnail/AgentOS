use super::*;
use iface_environment::{FileTimeEdit, FileTimeTarget, FileTimes};

impl Node {
    fn time_target(&self) -> Option<FileTimeTarget<'_>> {
        match self {
            Node::Directory(dir) => Some(FileTimeTarget::Path(&dir.name)),
            Node::Region(_, file) => Some(match &file.local {
                Some(local) => FileTimeTarget::Open(local.id),
                None => FileTimeTarget::Window(&file.region),
            }),
            _ => None,
        }
    }
}

impl Files {
    pub(crate) fn set_path_times(
        &self,
        svc: &Linux,
        env: &JobEnvironment,
        path: &str,
        edit: FileTimeEdit,
    ) -> Sys<()> {
        match svc.env.lookup_file(env, path).map_err(|_| 5)? {
            FileEntry::File(b) if matches!(&b.target, Target::Region(r) if readonly::is(&r.object.kind)) =>
            {
                return Err(30);
            }
            FileEntry::Absent if !env.links(svc)?
                .is_some_and(|links| links.contains_key(path)) => return Err(2),
            _ => (),
        }
        svc.env
            .set_file_times(env, FileTimeTarget::Path(path), edit)
            .map_err(path::path_errno)
    }

    pub(crate) fn set_fd_times(
        &self,
        svc: &Linux,
        env: &ObjectId,
        fd: i32,
        edit: FileTimeEdit,
    ) -> Sys<()> {
        let node = self.fds.get(&fd).ok_or(9)?.with(|f| f.node.clone());
        if matches!(&node, Node::Region(_, f) if readonly::is(&f.region.object.kind)) {
            return Err(30);
        }
        if let Node::Directory(dir) = &node {
            let name = dir.current_name(svc, env)?.ok_or(2)?;
            return svc.env.set_file_times(env, FileTimeTarget::Path(&name), edit).map_err(path::path_errno);
        }
        let target = node.time_target().ok_or(22)?;
        svc.env
            .set_file_times(env, target, edit)
            .map_err(path::path_errno)
    }
}

pub(super) fn encode(
    stat: &mut [u8; 144],
    node: &Node,
    image: &elf::Image,
    svc: &Linux,
    env: &ObjectId,
) -> Sys<()> {
    let Some(target) = node.time_target() else {
        return Ok(());
    };
    let mut times: FileTimes = svc.env.file_times(env, target).map_err(path::path_errno)?;
    if let Node::Region(_, f) = node
        && let Some(at) = image.regions.with(|r| r.pending_file_time(f))
        && at >= times.changed
    {
        times.modified = at;
        times.changed = at;
    }
    write_times(stat, times);
    Ok(())
}

pub(super) fn write_times(stat: &mut [u8; 144], times: FileTimes) {
    for (index, time) in [
        (72, times.accessed),
        (88, times.modified),
        (104, times.changed),
    ] {
        stat[index..index + 8].copy_from_slice(&time.seconds.to_le_bytes());
        stat[index + 8..index + 12].copy_from_slice(&time.nanoseconds.to_le_bytes());
    }
}
