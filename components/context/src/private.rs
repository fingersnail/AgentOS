//! Private fork records keep canonical descriptors and a physical copy of each
//! distinct sealed body in the same object revision. The owner tag also keeps
//! separate children distinct when their serialized revisions are paged out.
use super::format::{Body, Manifest};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use iface_context::OpenSegment;
use iface_object::{ContentHash, ObjectData, ObjectError, ObjectStore};

const TAG: &[u8; 1] = b"F";

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], ObjectError> {
    let (field, rest) = bytes.split_at_checked(N).ok_or(ObjectError::InvalidData)?;
    *bytes = rest;
    field.try_into().map_err(|_| ObjectError::InvalidData)
}

fn field<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], ObjectError> {
    let len =
        usize::try_from(u64::from_le_bytes(take(bytes)?)).map_err(|_| ObjectError::InvalidData)?;
    let (value, rest) = bytes
        .split_at_checked(len)
        .ok_or(ObjectError::InvalidData)?;
    *bytes = rest;
    Ok(value)
}

pub(crate) fn split(bytes: &[u8]) -> Result<(&[u8], Option<&[u8]>), ObjectError> {
    let Some(mut record) = bytes.strip_prefix(TAG) else {
        return Ok((bytes, None));
    };
    take::<16>(&mut record)?;
    let public = field(&mut record)?;
    Ok((public, Some(record)))
}

pub(crate) fn wrap(owner: u128, mut data: ObjectData, bodies: &[u8]) -> ObjectData {
    let mut bytes = Vec::with_capacity(TAG.len() + 24 + data.bytes.len() + bodies.len());
    bytes.extend_from_slice(TAG);
    bytes.extend_from_slice(&owner.to_le_bytes());
    bytes.extend_from_slice(&(data.bytes.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&data.bytes);
    bytes.extend_from_slice(bodies);
    data.bytes = bytes;
    data
}

fn entries(mut bytes: &[u8]) -> Result<BTreeMap<ContentHash, &[u8]>, ObjectError> {
    let mut entries = BTreeMap::new();
    while !bytes.is_empty() {
        let hash = ContentHash(take(&mut bytes)?);
        if entries.insert(hash, field(&mut bytes)?).is_some() {
            return Err(ObjectError::InvalidData);
        }
    }
    Ok(entries)
}

/// Copy a parent's private bytes when available. Canonical store reads are
/// needed for shared parents and seals first introduced by this revision.
pub(crate) fn copy(
    store: &dyn ObjectStore,
    data: &ObjectData,
    previous: &[u8],
) -> Result<(Vec<u8>, u64), ObjectError> {
    let old = entries(previous)?;
    let state = Manifest::from_record(data, store)?;
    let mut seen = BTreeSet::new();
    let mut bodies = Vec::new();
    let mut written = 0;
    for segment in state.sealed {
        let hash = ContentHash(segment.hash);
        if !seen.insert(hash) {
            continue;
        }
        let fetched;
        let bytes = if let Some(bytes) = old.get(&hash) {
            *bytes
        } else {
            fetched = store.get_block(hash)?;
            &fetched
        };
        bodies.extend_from_slice(&hash.0);
        bodies.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        bodies.extend_from_slice(bytes);
        written += bytes.len() as u64;
    }
    Ok((bodies, written))
}

pub(crate) type Bodies = BTreeMap<ContentHash, Arc<OpenSegment>>;

pub(crate) fn materialize(bytes: &[u8]) -> Result<Bodies, ObjectError> {
    entries(bytes)?
        .into_iter()
        .map(|(hash, bytes)| Ok((hash, Arc::new(Body::from_bytes(bytes)?.into()))))
        .collect()
}
