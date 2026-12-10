use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec,
};
use core::ops::Range;
use iface_environment::{EnvironmentError, Region, Target};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectVersion, Objects, Reference, ReferenceKind,
};

use crate::BindingSnapshot;

/// A new trial object initially references an immutable revision. Once
/// written it contains its own bytes and has no source reference.
pub const TRIAL_REGION_KIND: &str = "environment-region";

pub(crate) fn object_error(error: ObjectError) -> EnvironmentError {
    match error {
        ObjectError::OutOfMemory => EnvironmentError::OutOfMemory,
        ObjectError::NotFound | ObjectError::UnknownType => EnvironmentError::Unknown,
        ObjectError::InvalidData | ObjectError::AlreadyExists | ObjectError::Conflict => {
            EnvironmentError::TypeMismatch
        }
        // The environment protocol has one failure for unavailable backing
        // operations, including providers that do not support a new operation.
        _ => EnvironmentError::Exhausted,
    }
}

#[cfg(test)]
impl crate::BindingTable {
    /// Pin one revision per backing object, including when several bindings
    /// describe different slices of that object. Forking reads metadata only.
    pub fn fork_trial(&self, objects: &dyn Objects) -> Result<Self, EnvironmentError> {
        Ok(Self::from_snapshot(self.save().into_trial(objects)?))
    }
}

fn pin(
    objects: &dyn Objects,
    source: &ObjectId,
    version: u64,
) -> Result<ObjectId, EnvironmentError> {
    let descriptor = ObjectData {
        bytes: version.to_le_bytes().to_vec(),
        references: vec![Reference {
            target: source.clone(),
            kind: ReferenceKind::Ordinary,
        }],
    };
    Ok(objects
        .create(TRIAL_REGION_KIND, descriptor)
        .map_err(object_error)?
        .id)
}

pub(crate) fn pin_latest(
    objects: &dyn Objects,
    source: &ObjectId,
) -> Result<ObjectId, EnvironmentError> {
    let version = objects.current_version(source).map_err(object_error)?;
    pin(objects, source, version)
}

pub(crate) fn discard_copies<'a>(
    objects: &dyn Objects,
    copies: impl IntoIterator<Item = &'a ObjectId>,
) -> Result<(), EnvironmentError> {
    let mut error = None;
    for copy in copies {
        if let Err(failure) = objects.delete(copy) {
            error = Some(object_error(failure));
        }
    }
    error.map_or(Ok(()), Err)
}

impl BindingSnapshot {
    /// Only a trial owns copies of ordinary regions. Shared files have one
    /// fresh descriptor per logical file in both kinds of fork and on restore.
    pub(crate) fn create_copy(
        mut self,
        objects: &dyn Objects,
        mode: Option<iface_environment::ForkMode>,
    ) -> Result<ObjectId, EnvironmentError> {
        use iface_environment::ForkMode;
        let mut created = BTreeSet::new();
        match mode {
            Some(ForkMode::Shared) => self.trial_copies = None,
            Some(ForkMode::TrialCopyOnWrite) => {
                self = self.into_trial(objects)?;
                created.extend(self.trial_copies.iter().flat_map(|m| m.values()).cloned());
            }
            None => {}
        }
        let result = (|| {
            for file in &self.shared_files {
                let private = pin(objects, &file.source.id, file.source.version)?;
                created.insert(private.clone());
                for &slot in &file.slots {
                    let Target::Region(r) = &mut self.entries[slot as usize].binding.target else {
                        return Err(EnvironmentError::TypeMismatch);
                    };
                    r.object = private.clone();
                    r.offset = file.offset;
                }
                if let Some(copies) = &mut self.trial_copies {
                    copies.insert(private.clone(), private);
                }
            }
            let mut data = self.encode().map_err(object_error)?;
            data.references.extend(created.iter().map(|id| Reference {
                kind: ReferenceKind::Strong, target: id.clone(),
            }));
            Ok(objects.create(crate::ENVIRONMENT_KIND, data).map_err(object_error)?.id)
        })();
        if result.is_err() {
            discard_copies(objects, &created)?;
        }
        result
    }

    pub(crate) fn into_trial(mut self, objects: &dyn Objects) -> Result<Self, EnvironmentError> {
        let mut versions = BTreeMap::new();
        let mut kinds = BTreeSet::new();
        let shared: BTreeSet<_> = self.shared_files.iter()
            .flat_map(|file| file.slots.iter().copied()).collect();
        for entry in &self.entries {
            if shared.contains(&entry.binding.slot) { continue; }
            if let Target::Region(region) = &entry.binding.target {
                // The mounted medium keeps both its identity and its bytes for
                // its lifetime. A writable capture will pin this file on demand.
                if region.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND { continue; }
                if kinds.insert(&region.object.kind) {
                    for revision in objects.list(&region.object.kind).map_err(object_error)? {
                        versions.insert(revision.id, revision.version);
                    }
                }
                if !versions.contains_key(&region.object) {
                    return Err(EnvironmentError::Unknown);
                }
            }
        }
        let mut copies = BTreeMap::<ObjectId, ObjectId>::new();
        for entry in &mut self.entries {
            if shared.contains(&entry.binding.slot) { continue; }
            let Target::Region(region) = &mut entry.binding.target else {
                continue;
            };
            if region.object.kind == iface_environment::TOOL_VOLUME_FILE_KIND { continue; }
            if let Some(copy) = copies.get(&region.object) {
                region.object = copy.clone();
                continue;
            }
            match pin(objects, &region.object, versions[&region.object]) {
                Ok(copy) => {
                    copies.insert(region.object.clone(), copy.clone());
                    region.object = copy;
                }
                Err(error) => {
                    discard_copies(objects, copies.values())?;
                    return Err(error);
                }
            }
        }
        // A nested trial also recognizes the original names of its parent's
        // backing objects when the resolver binds another alias later.
        for (original, inherited) in self.trial_copies.take().unwrap_or_default() {
            if let Some(private) = copies.get(&inherited).cloned() {
                copies.insert(original, private);
            }
        }
        self.trial_copies = Some(copies);
        Ok(self)
    }
}

fn byte_range(
    region: &Region,
    offset: u64,
    length: usize,
) -> Result<Range<usize>, EnvironmentError> {
    let length64 = u64::try_from(length).map_err(|_| EnvironmentError::OutOfBounds)?;
    let end = offset
        .checked_add(length64)
        .ok_or(EnvironmentError::OutOfBounds)?;
    if end > region.length {
        return Err(EnvironmentError::OutOfBounds);
    }
    let start = region
        .offset
        .checked_add(offset)
        .and_then(|p| usize::try_from(p).ok())
        .ok_or(EnvironmentError::OutOfBounds)?;
    Ok(start
        ..start
            .checked_add(length)
            .ok_or(EnvironmentError::OutOfBounds)?)
}

pub(crate) fn source_revision(data: &ObjectData) -> Result<ObjectVersion, EnvironmentError> {
    let [reference] = &data.references[..] else {
        return Err(EnvironmentError::TypeMismatch);
    };
    if reference.kind != ReferenceKind::Ordinary {
        return Err(EnvironmentError::TypeMismatch);
    }
    let bytes = data
        .bytes
        .as_slice()
        .try_into()
        .map_err(|_| EnvironmentError::TypeMismatch)?;
    Ok(ObjectVersion {
        id: reference.target.clone(),
        version: u64::from_le_bytes(bytes),
    })
}

// Follow versioned references iteratively; nested trials can outlive a write
// to their parent. Only a trial object's references have this interpretation.
fn region_data(
    objects: &dyn Objects,
    id: &ObjectId,
) -> Result<(u64, ObjectData), EnvironmentError> {
    let (mut record, _descriptor) = loop {
        let record = objects.read(id, None).map_err(object_error)?;
        if id.kind != TRIAL_REGION_KIND || record.data.references.is_empty() {
            break (record, None);
        }
        match objects.retain_version(&record.revision) {
            Ok(handle) => break (record, Some(handle)),
            Err(ObjectError::NotFound)
                if objects.read(id, None).map_err(object_error)?.revision != record.revision => continue,
            Err(error) => return Err(object_error(error)),
        }
    };
    let destination_version = record.revision.version;
    let mut seen = BTreeSet::new();
    while record.revision.id.kind == TRIAL_REGION_KIND && !record.data.references.is_empty() {
        let source = source_revision(&record.data)?;
        if !seen.insert((source.id.clone(), source.version)) {
            return Err(EnvironmentError::TypeMismatch);
        }
        record = objects
            .retain_version(&source)
            .and_then(|handle| handle.read())
            .map_err(object_error)?;
    }
    if id.kind == TRIAL_REGION_KIND {
        record.data.references.clear();
    }
    Ok((destination_version, record.data))
}

pub fn read_region(
    objects: &dyn Objects,
    region: &Region,
    offset: u64,
    dst: &mut [u8],
) -> Result<(), EnvironmentError> {
    let range = byte_range(region, offset, dst.len())?;
    match objects.read_active_region(&region.object, range.start, dst) {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(ObjectError::InvalidData) => return Err(EnvironmentError::OutOfBounds),
        Err(error) => return Err(object_error(error)),
    }
    let (_, data) = region_data(objects, &region.object)?;
    dst.copy_from_slice(data.bytes.get(range).ok_or(EnvironmentError::OutOfBounds)?);
    Ok(())
}

pub fn write_region(
    objects: &dyn Objects,
    region: &Region,
    offset: u64,
    src: &[u8],
) -> Result<(), EnvironmentError> {
    let range = byte_range(region, offset, src.len())?;
    loop {
        let (expected, mut data) = region_data(objects, &region.object)?;
        data.bytes
            .get_mut(range.clone())
            .ok_or(EnvironmentError::OutOfBounds)?
            .copy_from_slice(src);
        if src.is_empty() {
            return Ok(());
        }
        match objects.update_if_version(&region.object, expected, data) {
            Err(ObjectError::Conflict) => {
                // A newer writer can be retried. An exclusive page lease keeps the head
                // unchanged and may outlive this call.
                if objects.current_version(&region.object).map_err(object_error)? == expected {
                    return Err(EnvironmentError::Busy);
                }
            }
            result => return result.map(|_| ()).map_err(object_error),
        }
    }
}
