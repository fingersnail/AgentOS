#![no_std]
#![forbid(unsafe_code)]

//! Named regions and interfaces, environment edits, missing bindings and execution domains.

extern crate alloc;
pub mod region_insert;

pub mod timing;

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use iface_activity::ResumeState;
use iface_kernel::{CallContext, CallError, CallOutcome, Value};
use iface_object::{BytePin, ContentHash, ObjectId, ObjectVersion};

pub type Slot = u32;

/// Files supplied by a mounted, immutable Linux tool volume.
pub const TOOL_VOLUME_FILE_KIND: &str = "linux-tool-volume-file";

/// Published mappings for an executable image. A trial's untouched volume
/// entries use their immutable source until the image acquires a writable mapping.
pub struct RegionMappings {
    pub entries: Vec<(Slot, Region)>,
    /// Epoch for write-capable mappings of the immutable tool medium in a trial.
    pub trial_volume_epoch: Option<u64>,
}

/// Immutable contiguous bindings from a mounted file catalog, in slot order.
pub trait MountedRegionRows: Send + Sync {
    fn len(&self) -> usize;
    fn row(&self, index: usize) -> (Slot, &Region);
}

/// An exec observes both the shared mount and its environment's published edits
/// at one boundary. A local binding shadows the mount at the same slot.
pub struct ImageRegionMappings {
    pub mounted: Option<Arc<dyn MountedRegionRows>>,
    pub local: Vec<(Slot, Region)>,
    pub removed: Vec<Slot>,
    pub trial_volume_epoch: Option<u64>,
}

impl ImageRegionMappings {
    pub fn entries(&self) -> impl Iterator<Item = (Slot, &Region, Option<usize>)> {
        let mut local = self.local.iter().peekable();
        let mut removed = self.removed.iter().peekable();
        let mut index = 0;
        core::iter::from_fn(move || loop {
            let mounted = self.mounted.as_ref()
                .filter(|rows| index < rows.len()).map(|rows| rows.row(index));
            if let Some((slot, region)) = local.peek().copied()
                && mounted.is_none_or(|(base, _)| *slot <= base)
            {
                if mounted.is_some_and(|(base, _)| *slot == base) { index += 1; }
                local.next();
                return Some((*slot, region, None));
            }
            let (slot, region) = mounted?;
            let at = index;
            index += 1;
            if removed.next_if(|&&hidden| hidden == slot).is_none() {
                return Some((slot, region, Some(at)));
            }
        })
    }
}

/// Ancestors traversed when resolving a path, in search order.
pub fn path_ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(end, _)| if end == 0 { "/" } else { &path[..end] })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Region {
    pub object: ObjectId,
    pub offset: u64,
    pub length: u64,
}

impl Region {
    /// Start a private, writable region backed by this immutable revision until its first write.
    pub fn from_revision(
        objects: &dyn iface_object::Objects,
        source: &ObjectVersion,
        length: u64,
    ) -> Result<Self, iface_object::ObjectError> {
        let descriptor = iface_object::ObjectData {
            bytes: source.version.to_le_bytes().to_vec(),
            references: alloc::vec![iface_object::Reference {
                target: source.id.try_clone()?,
                kind: iface_object::ReferenceKind::Ordinary,
            }],
        };
        let object = objects.create("environment-region", descriptor)?.id;
        Ok(Self { object, offset: 0, length })
    }

    pub fn try_clone(&self) -> Result<Self, EnvironmentError> {
        Ok(Self {
            object: self.object.try_clone().map_err(|_| EnvironmentError::OutOfMemory)?,
            offset: self.offset,
            length: self.length,
        })
    }
}

/// Destination of a region in the environment's file view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegionPath {
    Existing(Slot),
    Declare { name: String, path: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    Unit,
    Bool,
    U64,
    I64,
    Text,
    Bytes,
    Object,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Parameter {
    pub name: String,
    pub kind: ValueType,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signature {
    pub parameters: Vec<Parameter>,
    pub returns: Vec<ValueType>,
}

impl Parameter {
    pub fn new(name: impl Into<String>, kind: ValueType) -> Self {
        Self {
            name: name.into(),
            kind,
        }
    }
}

impl Signature {
    pub fn new(parameters: Vec<Parameter>, returns: Vec<ValueType>) -> Self {
        Self {
            parameters,
            returns,
        }
    }
}

/// Documentation follows the parameter order of the associated signature.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallDoc {
    pub description: String,
    pub parameters: Vec<String>,
}

/// Where a Harness with a tool dispatcher invokes a bound kernel operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolExecution {
    Caller,
    Carrier,
}

/// Static registration data shared by a tool provider and its installer.
pub struct CallSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: &'static [(&'static str, ValueType, &'static str)],
    pub returns: &'static [ValueType],
}

impl CallSpec {
    pub fn register(
        &self,
        catalog: &dyn Builtins,
        handler: Arc<dyn iface_kernel::KernelInterface>,
    ) -> Result<(), EnvironmentError> {
        self.register_with_execution(catalog, handler, ToolExecution::Caller)
    }

    pub fn register_with_execution(
        &self,
        catalog: &dyn Builtins,
        handler: Arc<dyn iface_kernel::KernelInterface>,
        execution: ToolExecution,
    ) -> Result<(), EnvironmentError> {
        let signature = Signature::new(
            self.parameters
                .iter()
                .map(|&(name, kind, _)| Parameter::new(name, kind))
                .collect(),
            self.returns.to_vec(),
        );
        let doc = CallDoc {
            description: self.description.into(),
            parameters: self
                .parameters
                .iter()
                .map(|&(_, _, text)| text.into())
                .collect(),
        };
        catalog.register_tool_call(self.name, signature, doc, handler, execution)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Implementor {
    Kernel { name: String },
    Stream {
        flow: ObjectId,
        entry: ContentHash,
        environment: ObjectId,
    },
    Agent(ObjectId),
    Device(ObjectId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Interface {
    pub signature: Signature,
    pub implementor: Implementor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetKind {
    Region,
    Interface,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Target {
    Open(TargetKind),
    Region(Region),
    Interface(Interface),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub slot: Slot,
    pub name: String,
    pub path: Option<String>,
    pub target: Target,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingInfo {
    pub binding: Binding,
    pub doc: Option<CallDoc>,
}

/// File-view failures from a single namespace edit on canonical absolute paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilePathError {
    Missing,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    InvalidPath,
    Busy,
    PermissionDenied,
    Unsupported,
    Environment(EnvironmentError),
}

/// Creation policy inherited by descendants of a declared directory. The quota
/// bounds the sum of charged local file bytes in the environment. Only a
/// trusted workspace grant can identify separately authorized input bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LocalDirectory {
    pub quota_bytes: Option<u64>,
}

/// Identity shared by aliases and open descriptions of one environment's file.
/// It is valid while an open description, mapping, or writer retains it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct LocalFileId(pub u64);

/// Seconds from the Unix epoch and the nonnegative fractional part.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct FileTime {
    pub seconds: i64,
    pub nanoseconds: u32,
}

impl FileTime {
    pub fn from_unix_ns(ns: u64) -> Self {
        Self {
            seconds: (ns / 1_000_000_000) as i64,
            nanoseconds: (ns % 1_000_000_000) as u32,
        }
    }

    pub fn is_valid(self) -> bool {
        self.nanoseconds < 1_000_000_000
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileTimes {
    pub accessed: FileTime,
    pub modified: FileTime,
    pub changed: FileTime,
}

/// Select a named entry or the identity retained by a descriptor after unlink.
#[derive(Clone, Copy, Debug)]
pub enum FileTimeTarget<'a> {
    Path(&'a str),
    Binding(Slot),
    /// An already-opened fixed window. The descriptor retains the selected
    /// object even after another binding occupies its original slot.
    Window(&'a Region),
    Open(LocalFileId),
}

/// An omitted access or modification time retains its previous value.
#[derive(Clone, Copy, Debug)]
pub struct FileTimeEdit {
    pub accessed: Option<FileTime>,
    pub modified: Option<FileTime>,
    pub changed: FileTime,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenLocalFile {
    pub id: LocalFileId,
    pub backing: Region,
    pub eof: u64,
}

/// File-view counterpart of a successfully committed write lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalFileUpdate {
    pub file: LocalFileId,
    pub expected: Region,
    pub backing: Region,
    pub eof: u64,
}

/// A complete immutable view captured while this logical file's mapped
/// writers and descriptor edits were quiescent. Source bytes begin at
/// `source_offset`; `backing` identifies the live window and its hard links.
#[derive(Clone, Debug)]
pub struct SharedFileSnapshot {
    pub file: LocalFileId,
    pub backing: Region,
    pub eof: u64,
    pub source: iface_object::VersionHandle,
    pub source_offset: u64,
}

pub trait SharedFileSnapshots: Send + Sync {
    /// Freeze active shared files one at a time, outside the environment
    /// binding-table lock. Each returned pin holds its own immutable revision.
    fn capture(&self, environment: &ObjectId) -> Result<Vec<SharedFileSnapshot>, EnvironmentError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalCreate {
    Outside,
    Occupied,
    Created(Binding),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalLink {
    Linked,
    Occupied,
    CrossDevice,
}

/// File identity and number of names in the environment's file view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalFileLinks {
    pub inode: u64,
    pub count: u64,
}

/// A provider-owned hint for the lifetime of one environment table. Only a
/// known empty table permits skipping the authoritative link lookup.
#[derive(Clone)]
pub struct FileLinkState(Arc<core::sync::atomic::AtomicBool>);

impl FileLinkState {
    pub fn observe(invalidated: Arc<core::sync::atomic::AtomicBool>) -> Self {
        Self(invalidated)
    }

    pub fn known_empty(&self) -> bool {
        !self.0.load(core::sync::atomic::Ordering::Acquire)
    }
}

/// A link in the environment's file view. Its target is uninterpreted path bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileSymlink {
    pub inode: u64,
    pub target: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectoryChild {
    Directory,
    Binding(Binding),
}

/// Collect direct children from explicit directories and published binding paths.
pub fn directory_children<'a>(
    prefix: &str, directories: impl Iterator<Item = &'a str>, bindings: impl Iterator<Item = &'a Binding>,
) -> BTreeMap<String, DirectoryChild> {
    let mut children = BTreeMap::new();
    let paths = directories.map(|path| (path, None)).chain(bindings.filter_map(|binding| {
        Some((binding.path.as_deref()?, Some(binding)))
    }));
    for (path, binding) in paths {
        let Some(relative) = path.strip_prefix(prefix).filter(|name| !name.is_empty()) else { continue };
        let (name, binding) = match relative.split_once('/') {
            Some((first, _)) => (first, None),
            None => (relative, binding),
        };
        if let Some(binding) = binding {
            if !children.contains_key(name) {
                children.insert(String::from(name), DirectoryChild::Binding(binding.clone()));
            }
        } else if !matches!(children.get(name), Some(DirectoryChild::Directory)) {
            children.insert(String::from(name), DirectoryChild::Directory);
        }
    }
    children
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileEntry {
    Directory,
    File(Binding),
    Absent,
}

/// A path lookup for immediate reads. An untouched tool-volume file in a trial
/// can be observed before its first writable binding is acquired.
pub struct FileObservation {
    pub entry: FileEntry,
    pub private_on_write: bool,
}

impl FileEntry {
    /// A prefix containing named children denotes a directory in the file view.
    pub fn lookup<'a>(bindings: impl IntoIterator<Item = &'a Binding>, path: &str) -> Self {
        if path == "/" {
            return Self::Directory;
        }
        let mut file = None;
        for binding in bindings {
            if let Some(name) = binding.path.as_deref() {
                if name
                    .strip_prefix(path)
                    .is_some_and(|tail| tail.starts_with('/'))
                {
                    return Self::Directory;
                }
                if name == path && file.is_none() {
                    file = Some(binding);
                }
            }
        }
        file.cloned().map_or(Self::Absent, Self::File)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Access {
    Memory {
        offset: u64,
        length: u64,
        write: bool,
    },
    Call(Vec<Value>),
    OpenPath(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingMissing {
    pub environment: ObjectId,
    pub activity: ObjectId,
    pub name: String,
    pub expected: TargetKind,
    pub access: Access,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BindingAccess {
    Bound(Binding),
    Waiting(BindingMissing),
}

/// A suspended fragment's access to one slot. All retries use the first target
/// that filled this wait, including when a second edit precedes redispatch.
pub trait FragmentBindingWait: Send + Sync {
    fn access(
        &self, activity: &ObjectId, resume: ResumeState, access: Access, summary: &str,
    ) -> Result<BindingAccess, EnvironmentError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkMode {
    Shared,
    TrialCopyOnWrite,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Isolation {
    System,
    VerifiedStream,
    Hardware,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionDomain {
    pub environment: ObjectId,
    pub isolation: Isolation,
    pub carrier: ObjectId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvironmentError {
    Unknown,
    TypeMismatch,
    InvalidPath,
    OutOfBounds,
    Exhausted,
    /// Allocating the in-memory representation of this operation failed.
    OutOfMemory,
    Busy,
}

#[derive(Clone, Debug)]
pub struct StreamInvocation {
    pub flow: ObjectId,
    pub entry: ContentHash,
    pub environment: ObjectId,
    pub arguments: Vec<Value>,
    pub returns: Vec<ValueType>,
}

pub enum Invocation {
    Outcome(CallOutcome),
    Stream(StreamInvocation),
}

pub trait StreamCalls: Send + Sync {
    fn start_call(
        &self,
        caller: &CallContext,
        call: StreamInvocation,
    ) -> Result<ObjectId, CallError>;

    fn reply_ready(&self, caller: &ObjectId, child: &ObjectId) -> bool;

    fn take_reply(
        &self,
        caller: &ObjectId,
        child: &ObjectId,
    ) -> Option<Result<Vec<Value>, CallError>>;
}

/// An external stream request addresses the scheduler child that owns its reply.
pub fn stream_reply_id(child: &ObjectId) -> ObjectId {
    ObjectId {
        kind: "stream-reply".into(),
        random: child.random,
    }
}

pub fn stream_reply_child(request: &ObjectId) -> Option<ObjectId> {
    (request.kind == "stream-reply").then(|| ObjectId {
        kind: "activity".into(),
        random: request.random,
    })
}

pub use iface_stream::BoundaryRevision;

/// Called after a binding generation changes and table locks have been released.
pub type BindingInvalidation = Arc<dyn Fn(&ObjectId) + Send + Sync>;

pub trait Environments: Send + Sync {
    fn observe_binding_changes(&self, _observer: BindingInvalidation) {}

    /// Advance one bounded sweep of abandoned interface requests. Assemblies
    /// without a maintenance timer can call this from their management loop.
    fn reap_ended_callers(&self) {}

    /// Install the runtime source of live shared file views. A weak
    /// registration permits either service to be reclaimed independently.
    fn install_shared_file_snapshots(
        &self,
        _source: alloc::sync::Weak<dyn SharedFileSnapshots>,
    ) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::TypeMismatch)
    }

    /// Resolve outstanding calls when their receiving Agent is deleted.
    fn recipient_deleted(&self, _recipient: &ObjectId) {}

    /// Resolve an installed kernel handler for this immutable binding snapshot.
    fn prepare_builtin(&self, _interface: &Interface) -> Option<PreparedBuiltin> {
        None
    }
    /// Placement declared by the provider of the resolved kernel name.
    fn tool_execution(&self, _kernel_name: &str) -> ToolExecution {
        ToolExecution::Caller
    }
    /// Whether the provider is exporting rich kernel.call events for opaque calls.
    fn measuring_kernel_calls(&self) -> bool {
        false
    }
    fn boundary_revision(&self, _env: &ObjectId) -> Option<BoundaryRevision> {
        None
    }
    /// A running fragment supplies the binding from its immutable entry snapshot.
    fn prepare_call(
        &self,
        _caller: &CallContext,
        _interface: Interface,
        _args: Vec<Value>,
    ) -> Result<Invocation, CallError> {
        Err(CallError::UnknownInterface)
    }
    /// Dispatch from a bound fragment without copying its signature or materializing
    /// word arguments before handing them to the implementor.
    fn prepare_bound_call(
        &self,
        caller: &CallContext,
        interface: &Interface,
        args: &mut dyn ExactSizeIterator<Item = Value>,
    ) -> Result<Invocation, CallError> {
        self.prepare_call(caller, interface.clone(), args.collect())
    }
    fn install_stream_calls(&self, _calls: Arc<dyn StreamCalls>) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    fn reply(
        &self,
        _activity: &ObjectId,
        _request: &ObjectId,
        _agent: &ObjectId,
        _values: &[Value],
    ) -> Result<(), CallError> {
        Err(CallError::UnknownInterface)
    }
    fn reply_ready(&self, _activity: &ObjectId, _request: &ObjectId) -> bool {
        false
    }
    /// Consume a finished reply once, including an error from the callee.
    fn take_reply_result(
        &self,
        activity: &ObjectId,
        request: &ObjectId,
    ) -> Option<Result<Vec<Value>, CallError>>;
    fn access(
        &self,
        env: &ObjectId,
        slot: Slot,
        activity: &ObjectId,
        resume: ResumeState,
        access: Access,
    ) -> Result<BindingAccess, EnvironmentError>;
    /// Arm before publishing the fragment continuation. The activity owns the
    /// returned wait until it fills its frame, faults, or is cancelled.
    fn fragment_binding_wait(
        self: Arc<Self>, _env: &ObjectId, _slot: Slot,
    ) -> Result<Option<Arc<dyn FragmentBindingWait>>, EnvironmentError> {
        Ok(None)
    }
    /// The executing domain may supply the precise location and repair instructions
    /// for the missing-binding event, including nested calls into another flow.
    fn access_with_summary(
        &self,
        env: &ObjectId,
        slot: Slot,
        activity: &ObjectId,
        resume: ResumeState,
        access: Access,
        _summary: Option<&str>,
    ) -> Result<BindingAccess, EnvironmentError> {
        self.access(env, slot, activity, resume, access)
    }
    /// Run the domain's synchronization point immediately before registering a missing binding wait.
    fn access_before_wait(
        &self,
        _env: &ObjectId,
        _slot: Slot,
        _activity: &ObjectId,
        _resume: ResumeState,
        _access: Access,
        _summary: Option<&str>,
        _before: &mut dyn FnMut() -> Result<(), EnvironmentError>,
    ) -> Result<BindingAccess, EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    fn create(&self) -> Result<ObjectId, EnvironmentError>;
    /// Create an environment with a default handler for missing bindings.
    fn create_for(&self, _creator: &ObjectId) -> Result<ObjectId, EnvironmentError> {
        self.create()
    }
    fn declare(
        &self,
        env: &ObjectId,
        name: &str,
        kind: TargetKind,
        path: Option<&str>,
    ) -> Result<Slot, EnvironmentError>;
    fn find(&self, env: &ObjectId, name: &str) -> Result<Slot, EnvironmentError>;
    fn resolve(&self, env: &ObjectId, slot: Slot) -> Result<Binding, EnvironmentError>;
    /// Published entries in stable slot order, including open and pathless entries.
    /// Returned region IDs can be retained for subsequent access, including
    /// writes permitted by the backing object.
    fn list(&self, _env: &ObjectId) -> Result<Vec<BindingInfo>, EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    /// Callable interfaces and their documents in published slot order.
    fn interface_bindings(&self, env: &ObjectId) -> Result<Vec<BindingInfo>, EnvironmentError> {
        Ok(self.list(env)?.into_iter()
            .filter(|info| matches!(info.binding.target, Target::Interface(_)))
            .collect())
    }
    /// Published memory windows in slot order, including pathless and empty regions.
    /// A client that can acquire its writable target later can use `observe_region_mappings`.
    fn region_bindings(&self, env: &ObjectId) -> Result<Vec<(Slot, Region)>, EnvironmentError> {
        Ok(self
            .list(env)?
            .into_iter()
            .filter_map(|info| match info.binding.target {
                Target::Region(region) => Some((info.binding.slot, region)),
                _ => None,
            })
            .collect())
    }
    fn describe_binding(
        &self,
        env: &ObjectId,
        slot: Slot,
    ) -> Result<BindingInfo, EnvironmentError> {
        Ok(BindingInfo {
            binding: self.resolve(env, slot)?,
            doc: None,
        })
    }
    /// Slot numbers belong to one environment. A restored or derived table can
    /// populate this transient cache on first entry of an immutable fragment.
    fn remember_fragment_slots(
        &self,
        _env: &ObjectId,
        _hash: ContentHash,
        _slots: Vec<Slot>,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn fragment_bindings(
        &self,
        _env: &ObjectId,
        _hash: ContentHash,
    ) -> Result<Option<Vec<Binding>>, EnvironmentError> {
        Ok(None)
    }

    /// Load the ordered snapshot for one verified fragment. Slot caches are
    /// environment-local and removed names are declared open on their next use.
    fn load_fragment_bindings(
        &self,
        env: &ObjectId,
        hash: ContentHash,
        names: &mut dyn ExactSizeIterator<Item = (&str, TargetKind)>,
    ) -> Result<Vec<Binding>, EnvironmentError> {
        if let Some(bindings) = self.fragment_bindings(env, hash)? {
            return Ok(bindings);
        }
        let slots = names
            .map(|(name, kind)| self.declare(env, name, kind, None))
            .collect::<Result<Vec<_>, _>>()?;
        let bindings = self.resolve_many(env, &slots)?;
        self.remember_fragment_slots(env, hash, slots)?;
        Ok(bindings)
    }

    /// Return bindings in slot order from one published table. Components
    /// supporting concurrent boundary edits override the single-reader default.
    fn resolve_many(
        &self,
        env: &ObjectId,
        slots: &[Slot],
    ) -> Result<Vec<Binding>, EnvironmentError> {
        slots.iter().map(|slot| self.resolve(env, *slot)).collect()
    }
    fn bind(&self, env: &ObjectId, slot: Slot, target: Target) -> Result<(), EnvironmentError>;
    /// Fill an open slot, or accept its identical published target. A concurrent
    /// fill or different published target must never be overwritten.
    fn fill_if_open(
        &self,
        _env: &ObjectId,
        _slot: Slot,
        _target: Target,
    ) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Busy)
    }
    /// Install a newly allocated file. Initialize metadata for the effective
    /// region (possibly a private copy) before releasing the binding table.
    /// The callback must not re-enter the environment. It never runs for a
    /// losing fill or an already published binding.
    fn fill_new_file(
        &self,
        _env: &ObjectId,
        _slot: Slot,
        _region: Region,
        _initialize: &dyn Fn(&Region),
    ) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Busy)
    }
    /// Fill existing slots or declare file paths in input order. On error, the
    /// successful prefix and any declaration preceding a failed fill remain visible.
    fn bind_region_paths(
        &self,
        env: &ObjectId,
        paths: &[(RegionPath, Region)],
    ) -> Result<(), EnvironmentError> {
        for (path, region) in paths {
            let slot = match path {
                RegionPath::Existing(slot) => *slot,
                RegionPath::Declare { name, path } => {
                    self.declare(env, name, TargetKind::Region, Some(path))?
                }
            };
            self.fill_if_open(env, slot, Target::Region(region.clone()))?;
        }
        Ok(())
    }

    fn bind_documented(
        &self,
        env: &ObjectId,
        slot: Slot,
        target: Target,
        _doc: Option<CallDoc>,
    ) -> Result<(), EnvironmentError> {
        self.bind(env, slot, target)
    }
    fn remove(&self, env: &ObjectId, slot: Slot) -> Result<(), EnvironmentError>;
    fn boundary(&self, env: &ObjectId) -> Result<(), EnvironmentError>;
    fn fork(&self, env: &ObjectId, mode: ForkMode) -> Result<ObjectId, EnvironmentError>;
    fn save(&self, env: &ObjectId) -> Result<ObjectVersion, EnvironmentError>;
    /// Release the environment's pin on a saved revision. Other handles keep their own pins.
    fn release_save(&self, _revision: &ObjectVersion) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    fn destroy(&self, env: &ObjectId) -> Result<(), EnvironmentError>;
    /// Published names, including explicitly declared open slots. Reserving a
    /// slot for a missing Linux open does not publish it or its ancestor paths.
    fn file_view(&self, env: &ObjectId) -> Result<Vec<Binding>, EnvironmentError>;

    /// Inspect published paths and their current readable sources. Acquire a
    /// stable writable target before retaining a region for mutation.
    fn observe_file_view(&self, env: &ObjectId) -> Result<Vec<Binding>, EnvironmentError> {
        self.file_view(env)
    }

    /// Immediate published children below a slash-terminated directory prefix.
    /// A directory implied by a descendant takes precedence over a file of the same name.
    fn observe_directory_children(
        &self, env: &ObjectId, prefix: &str,
    ) -> Result<BTreeMap<String, DirectoryChild>, EnvironmentError> {
        let directories = self.directories(env)?;
        let bindings = self.observe_file_view(env)?;
        Ok(directory_children(prefix, directories.iter().map(String::as_str), bindings.iter()))
    }

    /// Visit immediate children in name order. A missing binding denotes a directory.
    /// The visitor may copy metadata but must not reenter the environment.
    fn visit_directory_children(
        &self, env: &ObjectId, prefix: &str,
        visit: &mut dyn FnMut(&str, Option<&Binding>) -> Result<(), EnvironmentError>,
    ) -> Result<(), EnvironmentError> {
        for (name, child) in self.observe_directory_children(env, prefix)? {
            let binding = match &child {
                DirectoryChild::Directory => None,
                DirectoryChild::Binding(binding) => Some(binding),
            };
            visit(&name, binding)?;
        }
        Ok(())
    }

    fn observe_region_mappings(&self, env: &ObjectId) -> Result<RegionMappings, EnvironmentError> {
        Ok(RegionMappings { entries: self.region_bindings(env)?, trial_volume_epoch: None })
    }

    fn image_region_mappings(&self, env: &ObjectId) -> Result<ImageRegionMappings, EnvironmentError> {
        let mappings = self.observe_region_mappings(env)?;
        Ok(ImageRegionMappings {
            mounted: None, local: mappings.entries, removed: Vec::new(),
            trial_volume_epoch: mappings.trial_volume_epoch,
        })
    }

    /// Acquire the captured backing, even if its original slot was rebound.
    /// A delayed mapping supplies its observation epoch so a deleted private
    /// object cannot be replaced underneath an existing mapping.
    fn capture_writable_region(&self, _env: &ObjectId, region: &Region, _mapped_epoch: Option<u64>) -> Result<Region, EnvironmentError> {
        Ok(region.clone())
    }

    /// Finish a tool-volume mount. Implementations may share its published
    /// binding rows across environments; the slot and path identities are stable.
    fn finish_tool_volume_mount(&self, _env: &ObjectId) -> Result<(), EnvironmentError> {
        Ok(())
    }
    /// Identity of an existing explicit or inferred directory in this view.
    /// A rename preserves it. Querying a missing path does not create an entry.
    /// Providers without directory identities return None.
    fn directory_inode(
        &self, _env: &ObjectId, _path: &str,
    ) -> Result<Option<u64>, FilePathError> {
        Ok(None)
    }

    /// Obtain an observation after loading this particular environment.
    /// Invalidate it before publishing the first link or closing the table.
    fn file_link_state(&self, _env: &ObjectId) -> Option<FileLinkState> {
        None
    }

    /// Immutable link names and identities from one published table. An empty
    /// view lets consumers use ordinary path lookup without walking prefixes.
    fn file_symlinks(
        &self,
        _env: &ObjectId,
    ) -> Result<Option<Arc<BTreeMap<String, FileSymlink>>>, EnvironmentError> {
        Ok(None)
    }
    /// Create a link at a canonical path in one namespace edit. The target is
    /// 1–4095 bytes. Return false if another entry already occupies the name.
    fn create_symlink(
        &self,
        _env: &ObjectId,
        _path: &str,
        _target: &[u8],
    ) -> Result<bool, FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Publish a path alias for a registered kernel device interface. Test the
    /// path and install the bound slot atomically. An occupied name wins.
    fn bind_file_device(
        &self,
        _env: &ObjectId,
        _path: &str,
        _kernel_call: &str,
    ) -> Result<bool, FilePathError> {
        Err(FilePathError::Unsupported)
    }

    fn lookup_file(&self, env: &ObjectId, path: &str) -> Result<FileEntry, EnvironmentError> {
        Ok(FileEntry::lookup(&self.file_view(env)?, path))
    }
    /// Inspect a pathname for a native binding operation, including an unpublished
    /// open reservation. Acquire a writable target before retaining it for mutation.
    fn observe_native_file(&self, env: &ObjectId, path: &str) -> Result<FileEntry, EnvironmentError> {
        let entry = self.lookup_file(env, path)?;
        if entry == FileEntry::Absent && path.starts_with('/')
            && let Some(info) = self.list(env)?.into_iter().find(|info|
                info.binding.path.as_deref() == Some(path)
                    && info.binding.target == Target::Open(TargetKind::Region))
        {
            return Ok(FileEntry::File(info.binding));
        }
        Ok(entry)
    }
    /// Look up a path with directory traversal checks. Missing ancestors may be
    /// supplied by a late binding. A regular file in the prefix yields ENOTDIR.
    /// A provider supporting late declarations checks the prefix and installs
    /// the named region slot together, returning the current entry on a race.
    /// Only callers supplying a missing name see an unfilled reservation.
    /// Binding it publishes the path. An explicit declaration is always visible.
    fn probe_file_path(
        &self,
        env: &ObjectId,
        path: &str,
        missing_name: Option<&str>,
    ) -> Result<FileEntry, FilePathError> {
        for dir in path_ancestors(path) {
            if matches!(self.lookup_file(env, dir).map_err(FilePathError::Environment)?, FileEntry::File(_)) {
                return Err(FilePathError::NotDirectory);
            }
            if self.file_mode(env, dir).map_err(FilePathError::Environment)?.is_some_and(|m| m & 0o100 == 0) {
                return Err(FilePathError::PermissionDenied);
            }
        }
        let entry = self.lookup_file(env, path).map_err(FilePathError::Environment)?;
        if entry == FileEntry::Absent && missing_name.is_some() {
            return Err(FilePathError::Unsupported);
        }
        Ok(entry)
    }

    fn observe_file_path(&self, env: &ObjectId, path: &str) -> Result<FileObservation, FilePathError> {
        Ok(FileObservation { entry: self.probe_file_path(env, path, None)?, private_on_write: false })
    }

    /// Reserve an ordinary open, or a create with its requested permission
    /// bits. An unpublished create's permissions take effect on its first bind.
    fn probe_open_path(
        &self, env: &ObjectId, path: &str, name: &str, create_mode: Option<u16>,
    ) -> Result<FileEntry, FilePathError> {
        let entry = self.probe_file_path(env, path, Some(name))?;
        if let FileEntry::File(b) = &entry
            && matches!(b.target, Target::Open(_))
            && let Some(mode) = create_mode
        {
            self.chmod(env, path, mode).map_err(FilePathError::Environment)?;
        }
        Ok(entry)
    }

    /// Resolve an external open after device handling. An absent local path
    /// belongs to the local creator and must never become a binding request.
    fn probe_external_open(
        &self, env: &ObjectId, path: &str, create_mode: Option<u16>,
    ) -> Result<FileEntry, FilePathError> {
        if self.local_directory(env, path)?.is_some() {
            return Ok(FileEntry::Absent);
        }
        if create_mode.is_some() {
            let (parent, _) = path.rsplit_once('/').ok_or(FilePathError::InvalidPath)?;
            let parent = if parent.is_empty() { "/" } else { parent };
            let mode = self.file_mode(env, parent).map_err(FilePathError::Environment)?;
            if mode.is_some_and(|bits| bits & 0o200 == 0) {
                return Err(FilePathError::PermissionDenied);
            }
        }
        self.probe_open_path(env, path, &alloc::format!("linux.path{path}"), create_mode)
    }

    /// Unix rwx bits and, on directories, setgid. None selects the default.
    /// The private view has one owning group. A child directory inherits
    /// setgid at creation. No executable privilege transition is supported.
    fn file_mode(&self, _env: &ObjectId, _path: &str) -> Result<Option<u16>, EnvironmentError> {
        Ok(None)
    }
    /// Wall-clock nanoseconds and the corresponding monotonic reading at the
    /// file clock's origin. Consumers can stamp writes without a table lookup.
    fn file_time_origin(&self) -> Option<(u64, u64)> {
        None
    }
    /// Older snapshots and never-stamped entries read as the Unix epoch.
    fn file_times(
        &self,
        _env: &ObjectId,
        _target: FileTimeTarget<'_>,
    ) -> Result<FileTimes, FilePathError> {
        Ok(FileTimes::default())
    }
    fn set_file_times(
        &self,
        _env: &ObjectId,
        _target: FileTimeTarget<'_>,
        _times: FileTimeEdit,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    fn parents_searchable(&self, env: &ObjectId, path: &str) -> Result<bool, EnvironmentError> {
        for parent in path_ancestors(path) {
            if self
                .file_mode(env, parent)?
                .is_some_and(|mode| mode & 0o100 == 0)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn chmod(&self, _env: &ObjectId, _path: &str, _mode: u16) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    fn mkdir(&self, _env: &ObjectId, _path: &str, _mode: u16) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    /// Finish assembling an unpublished private trial, once. The workspace
    /// owner supplies only its authorized, read-only (file slot, source
    /// revision) pairs. A local copy or mode change cannot grant input credit.
    /// The writable limit includes reservations. Capacity also covers inputs.
    /// This live authority is not reconstructed from a saved file view.
    fn grant_workspace(
        &self,
        _env: &ObjectId,
        _writable: u64,
        _capacity: u64,
        _inputs: &[(Slot, ObjectVersion)],
    ) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    /// Set a declaration on an existing directory. Removal takes effect at the
    /// next boundary. The effective policy is inherited by child environments.
    fn set_local_directory(
        &self,
        _env: &ObjectId,
        _path: &str,
        _policy: Option<LocalDirectory>,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Effective declaration on the path or its closest declared ancestor.
    fn local_directory(
        &self,
        _env: &ObjectId,
        _path: &str,
    ) -> Result<Option<LocalDirectory>, FilePathError> {
        Ok(None)
    }
    /// Install a freshly prepared, exclusively owned empty file in one table
    /// edit, including its final permissions. The caller owns it until Created.
    fn create_local_file(
        &self,
        _env: &ObjectId,
        _path: &str,
        _mode: u16,
        _prepared: Region,
    ) -> Result<LocalCreate, FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// After extending a local file's object, widen its matching bound window
    /// atomically. A rebind must never grant access to a different object.
    fn grow_local_file(
        &self,
        _env: &ObjectId,
        _slot: Slot,
        _expected: &Region,
        _capacity: u64,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Publish a dedicated backing for a local file previously bound to a
    /// slice. The provider copies only the visible window into the new object.
    /// The live binding must still match `expected`.
    fn replace_local_file_backing(
        &self,
        _env: &ObjectId,
        _slot: Slot,
        _expected: &Region,
        _dedicated: Region,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Retain the file selected by a named binding. Return None outside a
    /// local directory, and Busy if lookup raced a rebind.
    fn open_local_file(
        &self,
        _env: &ObjectId,
        _slot: Slot,
        _expected: &Region,
    ) -> Result<Option<OpenLocalFile>, FilePathError> {
        Ok(None)
    }
    /// Retain the selected file and report whether all its aliases use a live
    /// shared view. The sharing decision follows the file across renames.
    fn open_local_file_with_sharing(
        &self,
        env: &ObjectId,
        slot: Slot,
        expected: &Region,
    ) -> Result<Option<(OpenLocalFile, bool)>, FilePathError> {
        Ok(self.open_local_file(env, slot, expected)?.map(|file| (file, false)))
    }
    /// Make a live local file retain shared-view semantics until its last link and handle disappear.
    /// A bounded window can publish a dedicated backing in the same table edit.
    fn promote_local_file(
        &self, _env: &ObjectId, _file: LocalFileId,
        _rebind: Option<(&ObjectId, &LocalFileUpdate, Option<FileTime>)>,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Release one reference obtained by open_local_file.
    fn close_local_file(&self, _env: &ObjectId, _file: LocalFileId) {}
    /// Reserve a writer's prospective logical end of file, including any
    /// hole. A smaller end returns committed space only after publication.
    fn reserve_local_eof(
        &self,
        _env: &ObjectId,
        _file: LocalFileId,
        _writer: &ObjectId,
        _eof: u64,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Discard this writer's reservation when its lease is abandoned.
    fn cancel_local_eof(&self, _env: &ObjectId, _file: LocalFileId, _writer: &ObjectId) {}
    /// Charge a prospective new file against the same quota as open writers.
    /// This reserves bytes, not a visible name. The transaction owns its
    /// fresh backings until publish succeeds. Unwind must release the charge.
    fn reserve_local_output(
        &self, _env: &ObjectId, _writer: &ObjectId, _path: &str, _bytes: u64,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Release one pending name, or every reservation of this writer.
    fn cancel_local_outputs(&self, _env: &ObjectId, _writer: &ObjectId, _path: Option<&str>) {}
    /// Revalidate the entire set and install all fresh, exclusively owned
    /// regions at their exact logical lengths in one namespace edit. The stop
    /// predicate must be nonblocking and must not call back into the table.
    fn publish_local_outputs(
        &self, _env: &ObjectId, _writer: &ObjectId,
        _files: &BTreeMap<String, (u16, Region)>, _stopped: &dyn Fn() -> bool,
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Publish one environment's EOFs and backings after the object group has
    /// committed. Descriptions of replaced or unlinked files retain their
    /// identity. New bindings at the old paths take precedence.
    fn publish_local_files(
        &self,
        _env: &ObjectId,
        _writer: &ObjectId,
        _files: &[LocalFileUpdate],
    ) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Publish EOF, backing, and the timestamp of the last write together.
    /// Each file has one entry in `modified`. None preserves its timestamps.
    fn publish_local_files_at(
        &self,
        env: &ObjectId,
        writer: &ObjectId,
        files: &[LocalFileUpdate],
        modified: &[Option<FileTime>],
    ) -> Result<(), FilePathError> {
        if files.len() != modified.len() {
            return Err(FilePathError::InvalidPath);
        }
        if modified.iter().any(Option::is_some) {
            return Err(FilePathError::Unsupported);
        }
        self.publish_local_files(env, writer, files)
    }
    /// Atomically add a name for the same file within one declared local
    /// directory. Nested declarations define independent link domains.
    fn link_local_file(
        &self,
        _env: &ObjectId,
        _from: &str,
        _to: &str,
    ) -> Result<LocalLink, FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Query links through an open identity, including after its last unlink.
    fn local_file_links(
        &self,
        _env: &ObjectId,
        _file: LocalFileId,
    ) -> Result<Option<LocalFileLinks>, FilePathError> {
        Ok(None)
    }
    /// Detach a file path. Open descriptions continue to refer to the selected region.
    fn unlink_file(&self, _env: &ObjectId, _path: &str) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Remove an empty directory in the same environment.
    fn rmdir(&self, _env: &ObjectId, _path: &str) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    /// Move a file or directory, replacing a compatible destination atomically.
    fn rename_path(&self, _env: &ObjectId, _from: &str, _to: &str) -> Result<(), FilePathError> {
        Err(FilePathError::Unsupported)
    }
    fn directories(&self, _env: &ObjectId) -> Result<Vec<String>, EnvironmentError> {
        Ok(Vec::new())
    }
    /// Resolve the current destination and immutable source of a captured region, including nested trials.
    fn mapping_pin(&self, object: &ObjectId) -> Result<BytePin, EnvironmentError>;
    /// Access the exact region captured by an open file, including trial backing.
    fn read_resolved_region(
        &self,
        _region: &Region,
        _offset: u64,
        _dst: &mut [u8],
    ) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    fn write_resolved_region(
        &self,
        _region: &Region,
        _offset: u64,
        _src: &[u8],
    ) -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Unknown)
    }
    fn read_region(
        &self,
        env: &ObjectId,
        slot: Slot,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), EnvironmentError>;
    fn write_region(
        &self,
        env: &ObjectId,
        slot: Slot,
        offset: u64,
        src: &[u8],
    ) -> Result<(), EnvironmentError>;
    fn invoke(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        slot: Slot,
        args: Vec<Value>,
    ) -> Result<CallOutcome, CallError>;
    /// Dispatch a call with the continuation to publish if its binding is open.
    fn invoke_before_wait(
        &self,
        _caller: &CallContext,
        _env: &ObjectId,
        _slot: Slot,
        _args: Vec<Value>,
        _resume: ResumeState,
        _before: &mut dyn FnMut() -> Result<(), EnvironmentError>,
    ) -> Result<CallOutcome, CallError> {
        Err(CallError::UnknownInterface)
    }
    fn invoke_with_resume(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        slot: Slot,
        args: Vec<Value>,
        _resume: ResumeState,
    ) -> Result<CallOutcome, CallError> {
        self.invoke(caller, env, slot, args)
    }
}

#[derive(Clone)]
pub struct PreparedBuiltin {
    pub name: String,
    pub handler: Arc<dyn iface_kernel::KernelInterface>,
    pub words: Option<Arc<dyn WordBuiltin>>,
}

/// A leaf operation supplied by the bound provider. Native execution uses only
/// calibrated data and the already checked signature, never an address from a fragment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeWord {
    MonotonicClock(iface_platform::TscClock),
}

/// Synchronous register ABI of an installed numeric builtin. Arguments and
/// results use the signature's ordering and two's-complement word encoding.
pub trait WordBuiltin: iface_kernel::KernelInterface {
    fn native_word(&self) -> Option<NativeWord> {
        None
    }

    fn invoke_words(
        &self,
        agent: &ObjectId,
        activity: &ObjectId,
        arguments: &[u64],
        results: &mut [u64],
    ) -> Result<(), CallError>;
}

/// Installers publish their callable names and signatures here. A fragment
/// retains the handler and signature it resolved at entry.
pub trait Builtins: iface_kernel::KernelInterface {
    /// Names whose entire installed signature fits the stream's word ABI.
    fn word_interfaces(&self) -> Vec<String>;

    fn register_word_call(
        &self,
        name: &str,
        signature: Signature,
        handler: Arc<dyn WordBuiltin>,
    ) -> Result<(), EnvironmentError>;
    fn register_call(
        &self,
        name: &str,
        signature: Signature,
        handler: Arc<dyn iface_kernel::KernelInterface>,
    ) -> Result<(), EnvironmentError>;
    fn register_documented_call(
        &self,
        name: &str,
        signature: Signature,
        _doc: CallDoc,
        handler: Arc<dyn iface_kernel::KernelInterface>,
    ) -> Result<(), EnvironmentError> {
        self.register_call(name, signature, handler)
    }
    /// A catalog accepting carrier placement must expose it through
    /// `Environments::tool_execution` for bindings to the registered name.
    fn register_tool_call(
        &self,
        name: &str,
        signature: Signature,
        doc: CallDoc,
        handler: Arc<dyn iface_kernel::KernelInterface>,
        execution: ToolExecution,
    ) -> Result<(), EnvironmentError> {
        match execution {
            ToolExecution::Caller => self.register_documented_call(name, signature, doc, handler),
            ToolExecution::Carrier => Err(EnvironmentError::TypeMismatch),
        }
    }
    fn call_doc(&self, _name: &str) -> Option<CallDoc> {
        None
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinRequest {
    pub object: ObjectId,
    pub write: bool,
}

/// Object-relative page numbers written during one pinned execution.
pub type WrittenPages = alloc::collections::BTreeSet<usize>;

/// The callback can capture the exact input revisions when a fragment yields.
pub type FragmentAccess<'a> =
    dyn FnMut(&mut [&mut [u8]], &mut [WrittenPages], &dyn Fn() -> Vec<ObjectVersion>) + 'a;

pub type DirtyPages = alloc::collections::BTreeMap<usize, Arc<iface_object::RegionPage>>;
/// Return private pages to publish, or an empty vector if execution suspended.
pub type PagedAccess<'a> =
    dyn FnMut(&[iface_object::RegionPages], &[ObjectVersion]) -> Vec<DirtyPages> + 'a;

pub enum PageAdmission {
    Unsupported,
    Completed,
    Contended(BytePin),
}

/// A live view of the effective backing objects for one activity step. All
/// accesses in the callback are atomic. Historical versions expose frozen pages.
pub trait AtomicRegionStep: Send + Sync {
    fn byte_len(&self, object: usize) -> usize;
    fn with_words(
        &self,
        run: &mut dyn FnMut(&[&[core::sync::atomic::AtomicU64]]),
    ) -> Result<(), EnvironmentError>;
    fn with_operands(
        &self,
        run: &mut dyn FnMut(&[iface_object::AtomicOperand<'_>]),
    ) -> Result<(), EnvironmentError> {
        self.with_words(&mut |words| {
            let operands: Vec<_> = words
                .iter()
                .map(|w| iface_object::AtomicOperand::new(w, true))
                .collect();
            run(&operands);
        })
    }
    /// Freeze the current contents of the marked pages as one version per dirty
    /// object. An error must leave publication retryable without executing code.
    fn publish(&self, written: &[WrittenPages]) -> Result<(), EnvironmentError>;
}

pub enum AtomicAdmission {
    Unsupported,
    Contended(BytePin),
    Granted(Arc<dyn AtomicRegionStep>),
}

pub trait RegionPins: Send + Sync {
    fn begin_atomic_step(
        &self,
        _environment: &ObjectId,
        _objects: &[PinRequest],
        _holder: Option<&ObjectId>,
    ) -> Result<AtomicAdmission, EnvironmentError> {
        Ok(AtomicAdmission::Unsupported)
    }

    /// Whether the same requests in these binding snapshots refer to the same
    /// backing objects, including any private trial copies. An adapter which
    /// cannot compare two environments conservatively acquires fresh leases.
    fn same_page_targets(
        &self,
        left: &ObjectId,
        right: &ObjectId,
        requests: &[PinRequest],
    ) -> bool {
        requests.is_empty() || left == right
    }

    /// Pages and revisions are in request order. On Unsupported the caller
    /// can use contiguous buffers for an ordinary, non-atomic instruction.
    fn with_region_pages(
        &self,
        _environment: &ObjectId,
        _objects: &[PinRequest],
        _holder: Option<&ObjectId>,
        _run: &mut PagedAccess<'_>,
    ) -> Result<PageAdmission, EnvironmentError> {
        Ok(PageAdmission::Unsupported)
    }
    /// Unmarked writes are private to this callback. The snapshot describes
    /// the inputs actually pinned and is needed only across a timer yield.
    fn with_fragment_pages(
        &self,
        environment: &ObjectId,
        objects: &[PinRequest],
        run: &mut FragmentAccess<'_>,
    ) -> Result<(), EnvironmentError>;
}
