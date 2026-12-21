//! Saved environments contain the published slots in number order. Object
//! fields consume ordinary references from ObjectData in that same order.
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::slice;
use iface_environment::{
    Binding, CallDoc, Implementor, Interface, Parameter, Region, Signature, Slot, Target,
    TargetKind, ValueType,
};
use iface_object::{ContentHash, ObjectData, ObjectError, ObjectId, Reference, ReferenceKind};
use iface_platform::user_memory;

use crate::{BindingSnapshot, table::{Entry, WaitingPaths}};

const HEADER: &[u8] = b"ENV\x02";
const TYPES: [ValueType; 7] = [
    ValueType::Unit,
    ValueType::Bool,
    ValueType::U64,
    ValueType::I64,
    ValueType::Text,
    ValueType::Bytes,
    ValueType::Object,
];

struct Encoder(ObjectData);

impl Encoder {
    fn entry(&mut self, entry: &Entry, waiting: Option<(&str, Option<u16>)>) -> Result<(), ObjectError> {
        let binding = &entry.binding;
        self.byte(entry.present.into())?;
        self.text(&binding.name)?;
        if let Some((path, mode)) = waiting {
            self.byte(if mode.is_some() { 3 } else { 2 })?;
            self.text(path)?;
            if let Some(mode) = mode {
                self.bytes(&mode.to_le_bytes())?;
            }
        } else {
            self.byte(binding.path.is_some().into())?;
            if let Some(path) = &binding.path {
                self.text(path)?;
            }
        }
        self.target(&binding.target)?;
        self.byte(entry.doc.is_some().into())?;
        if let Some(doc) = &entry.doc {
            self.text(&doc.description)?;
            for parameter in &doc.parameters {
                self.text(parameter)?;
            }
        }
        Ok(())
    }

    fn times(&mut self, times: &iface_environment::FileTimes) -> Result<(), ObjectError> {
        for t in [times.accessed, times.modified, times.changed] {
            self.bytes(&t.seconds.to_le_bytes())?;
            self.bytes(&t.nanoseconds.to_le_bytes())?;
        }
        Ok(())
    }

    fn bytes(&mut self, data: &[u8]) -> Result<(), ObjectError> {
        user_memory::try_reserve(&mut self.0.bytes, data.len()).map_err(|_| ObjectError::OutOfMemory)?;
        self.0.bytes.extend_from_slice(data);
        Ok(())
    }

    fn byte(&mut self, byte: u8) -> Result<(), ObjectError> {
        self.bytes(&[byte])
    }

    fn length(&mut self, n: usize) -> Result<(), ObjectError> {
        let n = u32::try_from(n).map_err(|_| ObjectError::Exhausted)?;
        self.bytes(&n.to_le_bytes())?;
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), ObjectError> {
        self.length(text.len())?;
        self.bytes(text.as_bytes())?;
        Ok(())
    }

    fn object(&mut self, id: &ObjectId) -> Result<(), ObjectError> {
        user_memory::try_reserve(&mut self.0.references, 1).map_err(|_| ObjectError::OutOfMemory)?;
        self.0.references.push(Reference {
            target: id.try_clone()?,
            kind: ReferenceKind::Ordinary,
        });
        Ok(())
    }

    fn value_type(&mut self, kind: ValueType) -> Result<(), ObjectError> {
        let tag = TYPES
            .iter()
            .position(|t| *t == kind)
            .ok_or(ObjectError::InvalidData)?;
        self.byte(tag as u8)?;
        Ok(())
    }

    fn interface(&mut self, interface: &Interface) -> Result<(), ObjectError> {
        self.length(interface.signature.parameters.len())?;
        for param in &interface.signature.parameters {
            self.text(&param.name)?;
            self.value_type(param.kind)?;
        }
        self.length(interface.signature.returns.len())?;
        for kind in &interface.signature.returns {
            self.value_type(*kind)?;
        }
        match &interface.implementor {
            Implementor::Kernel { name } => {
                self.byte(0)?;
                self.text(name)?;
            }
            Implementor::Stream {
                flow,
                entry,
                environment,
            } => {
                self.byte(1)?;
                self.object(flow)?;
                self.bytes(&entry.0)?;
                self.object(environment)?;
            }
            Implementor::Agent(id) => {
                self.byte(2)?;
                self.object(id)?;
            }
            Implementor::Device(id) => {
                self.byte(3)?;
                self.object(id)?;
            }
        }
        Ok(())
    }

    fn target(&mut self, target: &Target) -> Result<(), ObjectError> {
        match target {
            Target::Open(TargetKind::Region) => self.byte(0)?,
            Target::Open(TargetKind::Interface) => self.byte(1)?,
            Target::Region(r) => {
                self.byte(2)?;
                self.object(&r.object)?;
                self.bytes(&r.offset.to_le_bytes())?;
                self.bytes(&r.length.to_le_bytes())?;
            }
            Target::Interface(i) => {
                self.byte(3)?;
                self.interface(i)?;
            }
        }
        Ok(())
    }
}

struct Decoder<'a> {
    bytes: &'a [u8],
    refs: slice::Iter<'a, Reference>,
}

impl<'a> Decoder<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], ObjectError> {
        let (field, rest) = self
            .bytes
            .split_at_checked(length)
            .ok_or(ObjectError::InvalidData)?;
        self.bytes = rest;
        Ok(field)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ObjectError> {
        self.take(N)?
            .try_into()
            .map_err(|_| ObjectError::InvalidData)
    }
    fn byte(&mut self) -> Result<u8, ObjectError> {
        Ok(self.array::<1>()?[0])
    }
    fn time(&mut self) -> Result<iface_environment::FileTime, ObjectError> {
        let t = iface_environment::FileTime {
            seconds: i64::from_le_bytes(self.array()?),
            nanoseconds: u32::from_le_bytes(self.array()?),
        };
        t.is_valid().then_some(t).ok_or(ObjectError::InvalidData)
    }

    fn times(&mut self) -> Result<iface_environment::FileTimes, ObjectError> {
        Ok(iface_environment::FileTimes {
            accessed: self.time()?,
            modified: self.time()?,
            changed: self.time()?,
        })
    }

    fn flag(&mut self) -> Result<bool, ObjectError> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ObjectError::InvalidData),
        }
    }
    fn length(&mut self) -> Result<usize, ObjectError> {
        Ok(u32::from_le_bytes(self.array()?) as usize)
    }
    fn text(&mut self) -> Result<String, ObjectError> {
        let n = self.length()?;
        let text = core::str::from_utf8(self.take(n)?).map_err(|_| ObjectError::InvalidData)?;
        user_memory::try_string(text).map_err(|_| ObjectError::OutOfMemory)
    }

    fn list<T>(&mut self, count: usize, mut field: impl FnMut(&mut Self) -> Result<T, ObjectError>) -> Result<Vec<T>, ObjectError> {
        let mut items = Vec::new();
        for _ in 0..count {
            let value = field(self)?;
            user_memory::try_reserve(&mut items, 1).map_err(|_| ObjectError::OutOfMemory)?;
            items.push(value);
        }
        Ok(items)
    }
    fn object(&mut self) -> Result<ObjectId, ObjectError> {
        let r = self.refs.next().ok_or(ObjectError::InvalidData)?;
        if r.kind != ReferenceKind::Ordinary {
            return Err(ObjectError::InvalidData);
        }
        r.target.try_clone()
    }
    fn value_type(&mut self) -> Result<ValueType, ObjectError> {
        TYPES
            .get(self.byte()? as usize)
            .copied()
            .ok_or(ObjectError::InvalidData)
    }
    fn interface(&mut self) -> Result<Interface, ObjectError> {
        let count = self.length()?;
        let parameters = self.list(count, |r| Ok(Parameter { name: r.text()?, kind: r.value_type()? }))?;
        let count = self.length()?;
        let returns = self.list(count, Self::value_type)?;
        let implementor = match self.byte()? {
            0 => Implementor::Kernel { name: self.text()? },
            1 => Implementor::Stream {
                flow: self.object()?,
                entry: ContentHash(self.array()?),
                environment: self.object()?,
            },
            2 => Implementor::Agent(self.object()?),
            3 => Implementor::Device(self.object()?),
            _ => return Err(ObjectError::InvalidData),
        };
        Ok(Interface {
            signature: Signature {
                parameters,
                returns,
            },
            implementor,
        })
    }
    fn target(&mut self) -> Result<Target, ObjectError> {
        match self.byte()? {
            0 => Ok(Target::Open(TargetKind::Region)),
            1 => Ok(Target::Open(TargetKind::Interface)),
            2 => {
                let object = self.object()?;
                let offset = u64::from_le_bytes(self.array()?);
                let length = u64::from_le_bytes(self.array()?);
                offset.checked_add(length).ok_or(ObjectError::InvalidData)?;
                Ok(Target::Region(Region {
                    object,
                    offset,
                    length,
                }))
            }
            3 => Ok(Target::Interface(self.interface()?)),
            _ => Err(ObjectError::InvalidData),
        }
    }
}

impl BindingSnapshot {
    pub fn encode(&self) -> Result<ObjectData, ObjectError> {
        // A private shared-file descriptor may still be bound by slot after
        // its last name was removed. Its trial identity is its own object.
        // The live path index already identifies snapshots that need pending-open metadata.
        let has_reservations = !self.waiting.is_empty();
        let has_nodes = self.nodes.last != 0;
        let has_links = self.symlinks.is_some();
        let named_times = || self.nodes.iter().filter_map(|(name, node)| node.times.map(|t| (name, t)));
        let has_shared = has_reservations || has_nodes || !self.shared_files.is_empty() || self.trial_copies.iter().any(|copies| {
            copies.iter().any(|(source, private)| source == private && private.kind == crate::TRIAL_REGION_KIND)
        });
        let has_times = has_shared || !self.file_times.is_empty() || named_times().next().is_some();
        let mut writer = Encoder(ObjectData {
            bytes: if has_links && has_reservations {
                b"ENV\x0e".to_vec()
            } else if has_links {
                b"ENV\x09".to_vec()
            } else if has_nodes && has_reservations {
                b"ENV\x0d".to_vec()
            } else if has_nodes {
                b"ENV\x0c".to_vec()
            } else if has_reservations {
                b"ENV\x0a".to_vec()
            } else if has_shared {
                b"ENV\x07".to_vec()
            } else if has_times {
                b"ENV\x06".to_vec()
            } else if !self.file_eofs.is_empty() {
                b"ENV\x05".to_vec()
            } else if !self.local_dirs.is_empty() {
                b"ENV\x04".to_vec()
            } else if self.modes.is_empty() {
                HEADER.to_vec()
            } else {
                b"ENV\x03".to_vec()
            },
            references: Vec::new(),
        });
        if has_nodes {
            let directories = || self.nodes.iter().filter(|(path, _)|
                path.as_str() != "/" && !self.symlinks.as_ref().is_some_and(|links| links.contains_key(*path)));
            writer.length(directories().count())?;
            for (path, node) in directories() {
                writer.text(path)?;
                writer.bytes(&node.inode.to_le_bytes())?;
            }
            writer.bytes(&self.nodes.last.to_le_bytes())?;
        }
        if has_links {
            writer.length(self.symlinks.as_ref().map_or(0, |links| links.len()))?;
            if let Some(links) = &self.symlinks {
                for (path, link) in links.iter() {
                    writer.text(path)?;
                    writer.bytes(&link.inode.to_le_bytes())?;
                    writer.length(link.target.len())?;
                    writer.bytes(&link.target)?;
                }
            }
        }
        if has_shared {
            writer.length(self.shared_files.len())?;
            for file in &self.shared_files {
                writer.object(&file.source.id)?;
                writer.bytes(&file.source.version.to_le_bytes())?;
                writer.bytes(&file.offset.to_le_bytes())?;
                writer.length(file.slots.len())?;
                for slot in &file.slots {
                    writer.bytes(&slot.to_le_bytes())?;
                }
            }
        }
        if has_times {
            writer.length(self.file_times.len())?;
            for (slot, times) in &self.file_times {
                writer.bytes(&slot.to_le_bytes())?;
                writer.times(times)?;
            }
            writer.length(named_times().count())?;
            for (path, times) in named_times() {
                writer.text(path)?;
                writer.times(&times)?;
            }
        }
        let has_eofs = has_times || !self.file_eofs.is_empty();
        if has_eofs {
            writer.length(self.file_eofs.len())?;
            for (&slot, &eof) in &self.file_eofs {
                writer.bytes(&slot.to_le_bytes())?;
                writer.bytes(&eof.to_le_bytes())?;
            }
        }
        let local = has_eofs || !self.local_dirs.is_empty();
        if local {
            writer.length(self.local_dirs.len())?;
            for (path, policy) in &self.local_dirs {
                writer.text(path)?;
                writer.byte(policy.quota_bytes.is_some().into())?;
                if let Some(quota) = policy.quota_bytes {
                    writer.bytes(&quota.to_le_bytes())?;
                }
            }
        }
        if local || !self.modes.is_empty() {
            writer.length(self.modes.len())?;
            for (path, mode) in &self.modes {
                writer.text(path)?;
                writer.bytes(&mode.to_le_bytes())?;
            }
        }
        writer.byte(self.trial_copies.is_some().into())?;
        if let Some(copies) = &self.trial_copies {
            writer.length(copies.len())?;
            for (source, private) in copies {
                writer.object(source)?;
                writer.object(private)?;
            }
        }
        // Slots already have a stable order on the wire. Emit ordinary runs
        // unchanged, with a special path tag only at a waiting slot.
        let mut start = 0;
        for (slot, path, mode) in self.waiting.iter() {
            let index = slot as usize;
            for entry in &self.entries[start..index] {
                writer.entry(entry, None)?;
            }
            writer.entry(&self.entries[index], Some((path, mode)))?;
            start = index + 1;
        }
        for entry in &self.entries[start..] {
            writer.entry(entry, None)?;
        }
        Ok(writer.0)
    }

    pub fn decode(data: &ObjectData) -> Result<Self, ObjectError> {
        Self::decode_with_reference_count(data).map(|(snapshot, _)| snapshot)
    }

    pub(crate) fn stores_file_versions(bytes: &[u8]) -> bool {
        matches!(bytes.strip_prefix(b"ENV").and_then(|p| p.first()), Some(7 | 9 | 10 | 12..=14))
    }

    pub(crate) fn decode_with_reference_count(data: &ObjectData) -> Result<(Self, usize), ObjectError> {
        let version = data.bytes.strip_prefix(b"ENV").and_then(|bytes| bytes.first()).copied();
        let has_nodes = matches!(version, Some(9 | 12 | 13 | 14));
        let has_links = matches!(version, Some(9 | 14));
        let has_reservations = matches!(version, Some(10 | 13 | 14));
        let has_shared = Self::stores_file_versions(&data.bytes);
        let has_times = has_shared || data.bytes.starts_with(b"ENV\x06");
        let has_eofs = has_times || data.bytes.starts_with(b"ENV\x05");
        let (bytes, has_modes, local) = if has_eofs {
            (&data.bytes[4..], true, true)
        } else if let Some(bytes) = data.bytes.strip_prefix(b"ENV\x04") {
            (bytes, true, true)
        } else if let Some(bytes) = data.bytes.strip_prefix(b"ENV\x03") {
            (bytes, true, false)
        } else {
            (
                data.bytes
                    .strip_prefix(HEADER)
                    .ok_or(ObjectError::InvalidData)?,
                false,
                false,
            )
        };
        let mut reader = Decoder {
            bytes,
            refs: data.references.iter(),
        };
        if !bytes.is_empty() {
            user_memory::admit().map_err(|_| ObjectError::OutOfMemory)?;
        }
        use crate::table::nodes::{NamedNodes, NODE_BASE};
        let mut nodes = NamedNodes::default();
        let mut directories = BTreeMap::new();
        let mut identities = BTreeSet::new();
        if has_nodes {
            for _ in 0..reader.length()? {
                let path = reader.text()?;
                let inode = u64::from_le_bytes(reader.array()?);
                if inode <= NODE_BASE || !identities.insert(inode) || directories.insert(path, inode).is_some() {
                    return Err(ObjectError::InvalidData);
                }
            }
            nodes.last = u64::from_le_bytes(reader.array()?);
            if nodes.last == 0 || nodes.last >= NODE_BASE
                || identities.last().is_some_and(|i| *i > NODE_BASE + nodes.last)
            {
                return Err(ObjectError::InvalidData);
            }
        }
        let mut symlinks = BTreeMap::new();
        if has_links {
            for _ in 0..reader.length()? {
                let path = reader.text()?;
                let inode = u64::from_le_bytes(reader.array()?);
                let size = reader.length()?;
                if !(1..=4095).contains(&size) || inode <= NODE_BASE || inode > NODE_BASE + nodes.last
                    || !identities.insert(inode) || !path.starts_with('/')
                    || path[1..].split('/').any(|part| matches!(part, "" | "." | "..") || part.contains('\0'))
                {
                    return Err(ObjectError::InvalidData);
                }
                let target = reader.take(size)?;
                if target.contains(&0) || symlinks.insert(path, iface_environment::FileSymlink {
                    inode, target: user_memory::copy_bytes(target).map_err(|_| ObjectError::OutOfMemory)?,
                }).is_some() { return Err(ObjectError::InvalidData); }
            }
        }
        let mut shared_files = Vec::new();
        if has_shared {
            for _ in 0..reader.length()? {
                let id = reader.object()?;
                let version = u64::from_le_bytes(reader.array()?);
                let offset = u64::from_le_bytes(reader.array()?);
                if id.kind == crate::ENVIRONMENT_KIND || version == 0 {
                    return Err(ObjectError::InvalidData);
                }
                let count = reader.length()?;
                let slots = reader.list(count, |r| Ok(Slot::from_le_bytes(r.array()?)))?;
                user_memory::try_reserve(&mut shared_files, 1).map_err(|_| ObjectError::OutOfMemory)?;
                shared_files.push(crate::table::SharedFileVersion {
                    slots, source: iface_object::ObjectVersion { id, version }, offset,
                });
            }
        }
        let mut file_times = BTreeMap::new();
        let mut dir_times = BTreeMap::new();
        if has_times {
            for _ in 0..reader.length()? {
                let slot = Slot::from_le_bytes(reader.array()?);
                if file_times.insert(slot, reader.times()?).is_some() {
                    return Err(ObjectError::InvalidData);
                }
            }
            for _ in 0..reader.length()? {
                let path = reader.text()?;
                if dir_times.insert(path, reader.times()?).is_some() {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        let mut file_eofs = BTreeMap::new();
        if has_eofs {
            for _ in 0..reader.length()? {
                let slot = u32::from_le_bytes(reader.array()?);
                let eof = u64::from_le_bytes(reader.array()?);
                if file_eofs.insert(slot, eof).is_some() {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        let mut local_dirs = BTreeMap::new();
        if local {
            for _ in 0..reader.length()? {
                let path = reader.text()?;
                let quota_bytes = if reader.flag()? {
                    Some(u64::from_le_bytes(reader.take(8)?.try_into().unwrap()))
                } else {
                    None
                };
                if local_dirs
                    .insert(path, iface_environment::LocalDirectory { quota_bytes })
                    .is_some()
                {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        let mut modes = BTreeMap::new();
        if has_modes {
            for _ in 0..reader.length()? {
                let path = reader.text()?;
                let mode = u16::from_le_bytes(reader.take(2)?.try_into().unwrap());
                if !path.starts_with('/')
                    || !crate::table::valid_mode(
                        mode & !crate::table::DIRECTORY, mode & crate::table::DIRECTORY != 0,
                    )
                    || modes.insert(path, mode).is_some()
                {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        let mut slots = Vec::new();
        let mut trial_copies = None;
        if reader.flag()? {
            let mut copies = BTreeMap::new();
            for _ in 0..reader.length()? {
                let source = reader.object()?;
                let private = reader.object()?;
                if (!has_shared && source == private)
                    || private.kind != crate::TRIAL_REGION_KIND
                    || copies.insert(source, private).is_some()
                {
                    return Err(ObjectError::InvalidData);
                }
            }
            trial_copies = Some(copies);
        }
        let private_ids = trial_copies
            .as_ref()
            .map(|copies| copies.values().collect::<BTreeSet<_>>());
        let mut waiting = WaitingPaths::default();
        while !reader.bytes.is_empty() {
            // Validation must return an allocation failure to the request publishing this revision.
            let additional = 1;
            #[cfg(test)]
            let additional = crate::tests::NEXT_SLOT_RESERVATION.take().unwrap_or(additional);
            user_memory::try_reserve(&mut slots, additional).map_err(|_| ObjectError::OutOfMemory)?;
            let slot = Slot::try_from(slots.len()).map_err(|_| ObjectError::InvalidData)?;
            let present = reader.flag()?;
            let name = reader.text()?;
            let tag = reader.byte()?;
            let mut path = (tag != 0).then(|| reader.text()).transpose()?;
            let mode = match tag {
                0 | 1 => None,
                2 if has_reservations => None,
                3 if has_reservations => {
                    let mode = u16::from_le_bytes(reader.array()?);
                    if mode > 0o777 { return Err(ObjectError::InvalidData); }
                    Some(mode)
                }
                _ => return Err(ObjectError::InvalidData),
            };
            let target = reader.target()?;
            if tag >= 2 {
                let reserved = path.take().unwrap();
                if !present || target != Target::Open(TargetKind::Region) || !reserved.starts_with('/')
                    || waiting.slot(&reserved).is_some()
                {
                    return Err(ObjectError::InvalidData);
                }
                waiting.insert(slot, &reserved, mode);
            }
            let doc = if reader.flag()? {
                let Target::Interface(i) = &target else {
                    return Err(ObjectError::InvalidData);
                };
                Some(CallDoc {
                    description: reader.text()?,
                    parameters: reader.list(i.signature.parameters.len(), Decoder::text)?,
                })
            } else {
                None
            };
            if let (Some(private), Target::Region(r)) = (&private_ids, &target)
                && !private.contains(&r.object)
                && r.object.kind != iface_environment::TOOL_VOLUME_FILE_KIND
            {
                return Err(ObjectError::InvalidData);
            }
            if !present && (path.is_some() || !matches!(target, Target::Open(_))) {
                return Err(ObjectError::InvalidData);
            }
            slots.push(Entry {
                present,
                doc,
                binding: Binding {
                    slot,
                    name,
                    path,
                    target,
                },
            });
        }
        let mut names = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for entry in &slots {
            if !names.insert(&entry.binding.name) {
                return Err(ObjectError::InvalidData);
            }
            if let Some(path) = entry.binding.path.as_deref()
                && (!path.starts_with('/') || !paths.insert(path))
            {
                return Err(ObjectError::InvalidData);
            }
        }
        for (_, name, _) in waiting.iter() {
            if paths.contains(name) || modes.contains_key(name) || symlinks.contains_key(name)
                || iface_environment::path_ancestors(name).any(|p| symlinks.contains_key(p)) {
                return Err(ObjectError::InvalidData);
            }
        }
        if !symlinks.is_empty() {
            for p in paths.iter().copied().chain(modes.keys().map(String::as_str)) {
                if symlinks.contains_key(p) || iface_environment::path_ancestors(p).any(|a| symlinks.contains_key(a)) {
                    return Err(ObjectError::InvalidData);
                }
            }
            if symlinks.keys().any(|p| iface_environment::path_ancestors(p).any(|a| symlinks.contains_key(a))) {
                return Err(ObjectError::InvalidData);
            }
        }
        // Trial ownership links follow the references consumed by the bindings.
        let binding_references = data.references.len() - reader.refs.len();
        check_ownership_links(reader.refs.as_slice())?;
        if modes
            .iter()
            .any(|(p, m)| (m & crate::table::DIRECTORY == 0) != paths.contains(p.as_str()))
        {
            return Err(ObjectError::InvalidData);
        }
        if local_dirs.keys().any(|path| {
            path != "/"
                && !modes
                    .get(path)
                    .is_some_and(|m| m & crate::table::DIRECTORY != 0)
        }) {
            return Err(ObjectError::InvalidData);
        }
        if !file_eofs.is_empty() {
            let mut windows = BTreeMap::new();
            for (&slot, &eof) in &file_eofs {
                let e = slots.get(slot as usize).ok_or(ObjectError::InvalidData)?;
                let Target::Region(r) = &e.binding.target else { return Err(ObjectError::InvalidData) };
                if !e.present || e.binding.path.is_none() || eof > r.length ||
                    windows.insert((&r.object, r.offset, r.length), eof).is_some_and(|other| other != eof) {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        if !shared_files.is_empty() {
            let mut seen = BTreeSet::new();
            let mut windows = BTreeSet::new();
            for file in &shared_files {
                let mut window = None;
                for &slot in &file.slots {
                    let entry = slots.get(slot as usize).ok_or(ObjectError::InvalidData)?;
                    let Target::Region(r) = &entry.binding.target else { return Err(ObjectError::InvalidData) };
                    let path = entry.binding.path.as_deref().ok_or(ObjectError::InvalidData)?;
                    if !entry.present || !seen.insert(slot)
                        || !iface_environment::path_ancestors(path).any(|p| local_dirs.contains_key(p))
                        || window.replace(r).is_some_and(|other| other != r)
                        || file.offset.checked_add(r.length).is_none()
                    {
                        return Err(ObjectError::InvalidData);
                    }
                }
                let r = window.ok_or(ObjectError::InvalidData)?;
                if !windows.insert((&r.object, r.offset, r.length)) {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        if !file_times.is_empty() {
            let mut windows = BTreeMap::new();
            for (&slot, times) in &file_times {
                let e = slots.get(slot as usize).ok_or(ObjectError::InvalidData)?;
                let Target::Region(r) = &e.binding.target else {
                    return Err(ObjectError::InvalidData);
                };
                if !e.present
                    || e.binding.path.is_none()
                    || windows
                        .insert((&r.object, r.offset, r.length), times)
                        .is_some_and(|other| times != other)
                {
                    return Err(ObjectError::InvalidData);
                }
            }
        }
        let mut dirs = BTreeSet::new();
        for path in paths.iter().copied().chain(modes.keys().chain(symlinks.keys()).map(String::as_str)) {
            dirs.extend(iface_environment::path_ancestors(path).filter(|p| *p != "/"));
        }
        for (path, mode) in &modes {
            if mode & crate::table::DIRECTORY != 0 && path != "/" { dirs.insert(path); }
        }
        if directories.len() != dirs.len() || !directories.keys().all(|p| dirs.contains(p.as_str())) {
            return Err(ObjectError::InvalidData);
        }
        for (path, inode) in directories { nodes.insert_saved(path, inode); }
        for (path, link) in &symlinks { nodes.insert_saved(path.clone(), link.inode); }
        for (path, times) in dir_times {
            *nodes.times_mut(&path).ok_or(ObjectError::InvalidData)? = times;
        }
        Ok((Self {
            waiting,
            nodes,
            symlinks: (!symlinks.is_empty()).then(|| Arc::new(symlinks)),
            shared_files,
            file_times,
            file_eofs,
            local_dirs,
            modes,
            entries: slots,
            trial_copies,
        }, binding_references))
    }
}

pub(crate) fn check_ownership_links(links: &[Reference]) -> Result<(), ObjectError> {
    let mut seen = BTreeSet::new();
    for link in links {
        if link.target.kind != crate::TRIAL_REGION_KIND || !seen.insert(&link.target) {
            return Err(ObjectError::InvalidData);
        }
    }
    Ok(())
}
