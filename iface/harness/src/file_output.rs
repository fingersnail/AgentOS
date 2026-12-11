use alloc::{format, string::String};
use iface_environment::{Environments, FileEntry, Region, Target, TargetKind};
use iface_object::ObjectId;

// A result crossing out of its private run view becomes a file in the worker's
// environment. A fresh Linux root in that environment starts with umask 0022.
const ROOT_UMASK: u16 = 0o022;

/// Bind a computed result into a worker file view, retaining its effective permissions.
#[inline(never)]
pub fn publish_computed_file(
    env: &dyn Environments,
    destination: &ObjectId,
    path: &str,
    output: Region,
) -> Result<(), String> {
    let create_mode = 0o666 & !ROOT_UMASK;
    let FileEntry::File(binding) = env
        .probe_open_path(destination, path, path, Some(create_mode))
        .map_err(|error| format!("{error:?}"))?
    else {
        return Err(format!("Unable to bind the calculation result as file {path}"));
    };
    let mode = match &binding.target {
        Target::Open(TargetKind::Region) => {
            // A reservation publishes its creation mode on bind. Only an
            // explicitly visible open slot needs its default mode set here.
            let visible = env.lookup_file(destination, path).map_err(|error| format!("{error:?}"))?;
            matches!(visible, FileEntry::File(ref file) if file.slot == binding.slot)
                .then_some(create_mode)
        }
        Target::Region(old) => match old.object.kind.as_str() {
            "linux-readonly-file" | "linux-tool-volume-file" => Some(0o555),
            // A writable region with no explicit mode already reads as 0777.
            _ => None,
        },
        _ => return Err(format!("Output path is not in the file area {path}")),
    };
    if let Some(mode) = mode
        && env.file_mode(destination, path).map_err(|error| format!("{error:?}"))?.is_none()
    {
        env.chmod(destination, path, mode).map_err(|error| format!("{error:?}"))?;
    }
    env.bind(destination, binding.slot, Target::Region(output))
        .map_err(|error| format!("{error:?}"))
}
