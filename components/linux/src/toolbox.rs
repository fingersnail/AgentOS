pub(super) mod volume;
use super::*;
use iface_environment::{Binding, Region, TargetKind, path_ancestors};
use iface_platform::BootFiles;

fn valid_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|tail| {
        tail.split('/')
            .all(|c| !matches!(c, "" | "." | "..") && !c.contains('\0'))
    })
}

type Windows = BTreeMap<String, [u64; 2]>;

const PYTHON: &str = "/usr/bin/python";

fn needs_python_link(boot: Option<&Windows>, volume: Option<&BTreeMap<String, Region>>) -> bool {
    let provides = |path: &str| {
        boot.is_some_and(|files| files.contains_key(path))
            || volume.is_some_and(|files| files.contains_key(path))
    };
    provides("/usr/bin/python3") && !provides(PYTHON)
}

// A named child makes its parent a directory, even when an older row also
// names that parent. Duplicate file names resolve to the first observed row.
fn mount_paths(view: &[Binding]) -> BTreeMap<&str, Option<&Binding>> {
    let mut paths = BTreeMap::new();
    for binding in view {
        if let Some(path) = binding.path.as_deref() {
            paths.entry(path).or_insert(Some(binding));
            for parent in path_ancestors(path) {
                paths.insert(parent, None);
            }
        }
    }
    paths
}

struct Package {
    backing: ObjectId,
    // Only the version committed from this boot image can borrow its bytes.
    boot_version: Option<u64>,
    windows: Windows,
}

pub(super) struct Toolbox {
    boot: Option<Arc<BootPack>>,
    pub(super) volume: Option<volume::Volume>,
    package: ServiceState<Option<Arc<Package>>>,
}

pub(super) struct BootPack {
    files: Arc<dyn BootFiles>,
    pub len: usize,
    digest: [u8; 32],
    pages: ThreadLock<BTreeMap<usize, Arc<iface_domain::ReadOnlyPage>>>,
}

impl iface_object::ImmutableRegionBytes for BootPack {
    fn as_bytes(&self) -> &[u8] {
        // BootFiles keeps the bytes at this name unchanged for its lifetime.
        self.bytes().expect("opened immutable linux-tools.pack")
    }
}

impl BootPack {
    pub(super) fn bytes(&self) -> Option<&[u8]> {
        self.files.get("linux-tools.pack")
    }

    // A mapping pins this immutable version. Share only the pages actually faulted
    // in, including a zero-padded last page. Private writes still take the COW path.
    pub fn page(&self, index: usize) -> Result<Arc<iface_domain::ReadOnlyPage>, ObjectError> {
        use iface_domain::PAGE_SIZE;
        let start = index.checked_mul(PAGE_SIZE).ok_or(ObjectError::InvalidData)?;
        let tail = self.bytes().and_then(|bytes| bytes.get(start..)).ok_or(ObjectError::InvalidData)?;
        if tail.is_empty() {
            return Err(ObjectError::InvalidData);
        }
        if let Some(page) = self.pages.with(|pages| pages.get(&index).cloned()) {
            return Ok(page);
        }
        let page = iface_object::RegionPages::sealed_from_bytes(&tail[..tail.len().min(PAGE_SIZE)])?;
        Ok(
            self.pages
                .with(|pages| pages.entry(index).or_insert(page).clone()),
        )
    }
}

impl Toolbox {
    pub(super) fn discard_unused_pages(&self) {
        if let Some(boot) = &self.boot {
            boot.pages.with(|pages| pages.retain(|_, page| Arc::strong_count(page) > 1));
        }
        if let Some(volume) = &self.volume {
            volume.discard_unused_pages();
        }
    }

    pub fn new(boot: Option<Arc<dyn BootFiles>>, volume: Option<volume::Volume>) -> Self {
        Self {
            volume,
            boot: boot.and_then(|files| {
                // The bytes are immutable for this boot. Prepare their identity before
                // accepting work so that the first mount can reuse it.
                let bytes = files.get("linux-tools.pack")?;
                let len = bytes.len();
                let digest = agent_base::sha256::Sha256::digest(bytes).into();
                Some(Arc::new(BootPack {
                    files,
                    len,
                    digest,
                    pages: ThreadLock::new(BTreeMap::new()),
                }))
            }),
            package: ServiceState::new(None),
        }
    }

    fn load(&self, linux: &Linux) -> Result<Arc<Package>, CallError> {
        if let Some(p) = self.package.with(|p| p.clone()) {
            return Ok(p);
        }
        let missing = || {
            CallError::Failed(
                "The startup file is missing linux-tools.json or linux-tools.pack; install the runtime tool package.".into(),
            )
        };
        let boot = self.boot.as_ref().ok_or_else(missing)?;
        let manifest = boot.files.get("linux-tools.json").ok_or_else(missing)?;
        let bytes = boot.bytes().ok_or_else(missing)?;
        let windows: Windows = serde_json::from_slice(manifest).map_err(failed)?;
        for (path, &[offset, len]) in &windows {
            if !valid_path(path)
                || offset
                    .checked_add(len)
                    .is_none_or(|end| end > bytes.len() as u64)
                || path
                    .match_indices('/')
                    .skip(1)
                    .any(|(i, _)| windows.contains_key(&path[..i]))
            {
                return Err(CallError::Failed(format!(
                    "Invalid tool file path or byte range: {path}"
                )));
            }
        }
        // Regions already present in a restored environment must keep their identity.
        let backing = ObjectId {
            kind: readonly::KIND.into(),
            random: u128::from_le_bytes(boot.digest[..16].try_into().unwrap()),
        };
        self.package.with(|saved| {
            if let Some(p) = saved {
                return Ok(p.clone());
            }
            let boot_version = match linux.store.latest_version(&backing) {
                Ok(_) => None,
                Err(ObjectError::NotFound) => Some(
                    readonly::Provider(linux.store.clone())
                        .create_immutable(&backing, boot.clone())
                        .map_err(failed)?,
                ),
                Err(e) => return Err(failed(e)),
            };
            let package = Arc::new(Package {
                backing,
                boot_version,
                windows,
            });
            *saved = Some(package.clone());
            Ok(package)
        })
    }

    pub(super) fn pinned_boot(&self, source: &ObjectVersion) -> Option<&Arc<BootPack>> {
        let matches = self.package.with(|saved| {
            saved
                .as_ref()
                .is_some_and(|p| p.backing == source.id && p.boot_version == Some(source.version))
        });
        self.boot.as_ref().filter(|_| matches)
    }

    pub(super) fn boot_bytes(&self, source: &ObjectVersion) -> Option<&[u8]> {
        self.pinned_boot(source)?.bytes()
    }

    pub fn mount(&self, linux: &Linux, env: &ObjectId) -> Result<u64, CallError> {
        let package = (self.boot.is_some() || self.volume.is_none())
            .then(|| self.load(linux))
            .transpose()?;
        let catalog = self
            .volume
            .as_ref()
            .map(volume::Volume::catalog)
            .transpose()
            .map_err(failed)?;
        let boot = package.iter().flat_map(|p| {
            p.windows.iter().map(move |(path, &[offset, length])| (path, &p.backing, offset, length))
        });
        let extra = catalog
            .iter()
            .flat_map(|c| &c.paths)
            .filter(|(path, _)| {
                !package
                    .as_ref()
                    .is_some_and(|p| p.windows.contains_key(*path))
            })
            .map(|(path, region)| (path, &region.object, region.offset, region.length));
        if let (Some(p), Some(c)) = (&package, &catalog) {
            let conflict = p.windows.keys().chain(c.paths.keys()).any(|path| {
                path.match_indices('/').skip(1).any(|(i, _)| {
                    p.windows.contains_key(&path[..i]) || c.paths.contains_key(&path[..i])
                })
            });
            if conflict {
                return Err(CallError::Failed(
                    "The same path in the tool directory is both a file and a directory".into(),
                ));
            }
        }
        let view = linux.env.observe_file_view(env).map_err(failed)?;
        let paths = mount_paths(&view);
        let mut directories = linux.env.directories(env).map_err(failed)?;
        directories.sort_unstable();
        let mut pending = Vec::new();
        let mut count = 0;
        for (path, object, offset, length) in boot.chain(extra) {
            count += 1;
            let target = move || Target::Region(Region { object: object.clone(), offset, length });
            if directories.binary_search(path).is_ok() {
                return Err(CallError::Failed(format!(
                    "Tool file path is occupied by directory: {path}"
                )));
            }
            let slot = match paths.get(path.as_str()) {
                Some(Some(binding)) if matches!(binding.target, Target::Region(_)) => {
                    // Also recognizes this backing's existing private copy in a trial.
                    linux
                        .env
                        .fill_if_open(env, binding.slot, target())
                        .map_err(|e| {
                            CallError::Failed(format!("Tool file path is occupied: {path} ({e:?})"))
                        })?;
                    continue;
                }
                Some(Some(binding)) if binding.target == Target::Open(TargetKind::Region) => {
                    Some(binding.slot)
                }
                None if !path_ancestors(path).any(|parent| matches!(paths.get(parent), Some(Some(_)))) =>
                {
                    None
                }
                _ => return Err(CallError::Failed(format!("Tool file path is occupied: {path}"))),
            };
            pending.push((path, slot, target));
        }
        for (path, slot, target) in pending {
            let slot = match slot {
                Some(s) => s,
                None => linux
                    .env
                    .declare(
                        env,
                        &format!("linux.path{path}"),
                        TargetKind::Region,
                        Some(path),
                    )
                    .map_err(failed)?,
            };
            linux.env.fill_if_open(env, slot, target()).map_err(failed)?;
        }
        // Older toolsets supply only the versioned interpreter. A relative link
        // follows the interpreter in this environment, including after a fork.
        if needs_python_link(
            package.as_ref().map(|p| &p.windows),
            catalog.as_ref().map(|c| &c.paths),
        ) {
            // An installed file, directory or user-provided link owns its name.
            linux.env.create_symlink(env, PYTHON, b"python3").map_err(failed)?;
        }
        if catalog.is_some() {
            linux.env.finish_tool_volume_mount(env).map_err(failed)?;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_command_respects_explicit_tools_from_either_source() {
        let mut boot = Windows::new();
        let mut volume = BTreeMap::new();
        let region = Region {
            object: ObjectId { kind: readonly::KIND.into(), random: 42 },
            offset: 0,
            length: 16,
        };
        assert!(!needs_python_link(Some(&boot), Some(&volume)));
        volume.insert("/usr/bin/python3".into(), region.clone());
        assert!(needs_python_link(None, Some(&volume)));
        boot.insert(PYTHON.into(), [0, 16]);
        assert!(!needs_python_link(Some(&boot), Some(&volume)));
        boot.clear();
        boot.insert("/usr/bin/python3".into(), [0, 16]);
        assert!(needs_python_link(Some(&boot), None));
        volume.insert(PYTHON.into(), region);
        assert!(!needs_python_link(Some(&boot), Some(&volume)));
    }

    #[test]
    fn mount_index_preserves_directory_precedence_and_first_file_slot() {
        let binding = |slot, path: &str| Binding {
            slot, path: Some(path.into()), name: path.into(), target: Target::Open(TargetKind::Region),
        };
        let view = [binding(1, "/pkg"), binding(2, "/pkg/bin"), binding(3, "/pkg/bin")];
        let paths = mount_paths(&view);
        assert_eq!(paths.get("/pkg"), Some(&None));
        assert_eq!(paths.get("/pkg/bin"), Some(&Some(&view[1])));
        assert!(!paths.contains_key("/pkg/binary"));
    }

    struct Files;
    impl BootFiles for Files {
        fn names(&self) -> Vec<&str> {
            vec!["linux-tools.pack"]
        }
        fn get(&self, name: &str) -> Option<&[u8]> {
            (name == "linux-tools.pack").then_some(b"boot image")
        }
    }

    #[test]
    fn only_the_exact_locally_committed_version_can_borrow_boot_bytes() {
        let tools = Toolbox::new(Some(Arc::new(Files)), None);
        let expected: [u8; 32] = Sha256::digest(b"boot image").into();
        assert_eq!(tools.boot.as_ref().unwrap().digest, expected);
        let id = ObjectId {
            kind: readonly::KIND.into(),
            random: u128::from_le_bytes(expected[..16].try_into().unwrap()),
        };
        let mut key = ObjectVersion {
            id: id.clone(),
            version: 3,
        };
        let install = |boot_version| {
            tools.package.with(|p| {
                *p = Some(Arc::new(Package {
                    backing: id.clone(),
                    boot_version,
                    windows: Windows::new(),
                }));
            })
        };
        assert!(tools.boot_bytes(&key).is_none());
        install(None);
        assert!(tools.boot_bytes(&key).is_none());
        install(Some(3));
        assert_eq!(tools.boot_bytes(&key), Some(&b"boot image"[..]));
        key.version = 4;
        assert!(tools.boot_bytes(&key).is_none());
        key.version = 3;
        key.id.random += 1;
        assert!(tools.boot_bytes(&key).is_none());
    }

    #[test]
    fn boot_mappings_share_only_requested_pages_and_pad_the_last_page() {
        use iface_domain::PAGE_SIZE;
        struct TwoPages;
        impl BootFiles for TwoPages {
            fn names(&self) -> Vec<&str> {
                vec!["linux-tools.pack"]
            }
            fn get(&self, name: &str) -> Option<&[u8]> {
                (name == "linux-tools.pack").then_some(&[42; PAGE_SIZE + 2])
            }
        }
        let tools = Toolbox::new(Some(Arc::new(TwoPages)), None);
        let pack = tools.boot.as_ref().unwrap();
        let last = pack.page(1).unwrap();
        assert_eq!(last.byte(1), 42);
        assert_eq!(last.byte(2), 0);
        assert!(Arc::ptr_eq(&last, &pack.page(1).unwrap()));
        assert_eq!(pack.pages.with(|pages| pages.len()), 1);
        assert!(matches!(pack.page(2), Err(ObjectError::InvalidData)));
        assert!(matches!(pack.page(usize::MAX), Err(ObjectError::InvalidData)));
        assert_eq!(pack.page(0).unwrap().byte(PAGE_SIZE - 1), 42);
        let first = Arc::downgrade(&pack.page(0).unwrap());
        tools.discard_unused_pages();
        assert!(first.upgrade().is_none());
        assert!(Arc::ptr_eq(&last, &pack.page(1).unwrap()));
        assert_eq!(pack.page(0).unwrap().byte(PAGE_SIZE - 1), 42);
    }
}
