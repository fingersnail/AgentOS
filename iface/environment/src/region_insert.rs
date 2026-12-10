//! Insert bytes at offsets in one published region revision. An ordinary
//! self-reference distinguishes an update command from arbitrary region bytes
//! and from a trial's immutable source. The resulting region has no references.
use alloc::vec;
use alloc::vec::Vec;
use iface_object::{ObjectData, ObjectError, ObjectId, Reference, ReferenceKind, Version};

const MAGIC: &[u8; 4] = b"INS1";

fn encode_bytes<'a>(
    base: Version,
    inserts: impl IntoIterator<Item = (usize, &'a [u8])>,
    mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), ObjectError>,
) -> Result<Vec<u8>, ObjectError> {
    let mut bytes = Vec::new();
    reserve(&mut bytes, MAGIC.len() + 8)?;
    bytes.extend_from_slice(MAGIC);
    bytes.extend(base.to_le_bytes());
    for (offset, part) in inserts {
        let len = part.len().checked_add(16).ok_or(ObjectError::OutOfMemory)?;
        reserve(&mut bytes, len)?;
        bytes.extend((offset as u64).to_le_bytes());
        bytes.extend((part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part);
    }
    Ok(bytes)
}

pub fn encode<'a>(
    id: &ObjectId,
    base: Version,
    inserts: impl IntoIterator<Item = (usize, &'a [u8])>,
) -> ObjectData {
    let bytes = encode_bytes(base, inserts, |buf, len| {
        buf.reserve(len);
        Ok(())
    }).expect("region insert size");
    ObjectData {
        bytes,
        references: vec![Reference { kind: ReferenceKind::Ordinary, target: id.clone() }],
    }
}

/// Encode a user write without spending the kernel's recovery reserve.
pub fn try_encode<'a>(
    id: &ObjectId,
    base: Version,
    inserts: impl IntoIterator<Item = (usize, &'a [u8])>,
) -> Result<ObjectData, ObjectError> {
    let bytes = encode_bytes(base, inserts, |buf, len|
        iface_platform::user_memory::try_reserve(buf, len).map_err(|_| ObjectError::OutOfMemory))?;
    let mut references = Vec::new();
    iface_platform::user_memory::try_reserve_exact(&mut references, 1)
        .map_err(|_| ObjectError::OutOfMemory)?;
    references.push(Reference { kind: ReferenceKind::Ordinary, target: id.try_clone()? });
    Ok(ObjectData { bytes, references })
}

pub struct Insertions<'a> {
    pub base: Version,
    pub parts: Vec<(usize, &'a [u8])>,
}

fn word(src: &mut &[u8]) -> Result<u64, ObjectError> {
    let (head, tail) = src.split_at_checked(8).ok_or(ObjectError::InvalidData)?;
    *src = tail;
    Ok(u64::from_le_bytes(head.try_into().unwrap()))
}

pub fn decode<'a>(
    id: &ObjectId,
    data: &'a ObjectData,
) -> Result<Option<Insertions<'a>>, ObjectError> {
    if !matches!(&data.references[..], [r] if r.target == *id && r.kind == ReferenceKind::Ordinary)
    {
        return Ok(None);
    }
    let mut src = data
        .bytes
        .strip_prefix(MAGIC.as_slice())
        .ok_or(ObjectError::InvalidData)?;
    let base = word(&mut src)?;
    let mut parts = Vec::new();
    let mut previous = 0;
    while !src.is_empty() {
        let offset = usize::try_from(word(&mut src)?).map_err(|_| ObjectError::InvalidData)?;
        let len = usize::try_from(word(&mut src)?).map_err(|_| ObjectError::InvalidData)?;
        if offset < previous || len == 0 {
            return Err(ObjectError::InvalidData);
        }
        let (part, tail) = src.split_at_checked(len).ok_or(ObjectError::InvalidData)?;
        iface_platform::user_memory::try_reserve(&mut parts, 1).map_err(|_| ObjectError::OutOfMemory)?;
        parts.push((offset, part));
        previous = offset;
        src = tail;
    }
    if parts.is_empty() {
        return Err(ObjectError::InvalidData);
    }
    Ok(Some(Insertions { base, parts }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_encoder_preserves_insert_wire_bytes_and_references() {
        let id = ObjectId { kind: "region".into(), random: 1 };
        let inserts: [(usize, &[u8]); 2] = [(0, b"ab"), (5, b"z")];
        let old = encode(&id, 7, inserts);
        let new = try_encode(&id, 7, inserts).unwrap();
        let wire = b"INS1\x07\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0ab\x05\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0z";
        assert_eq!(&new.bytes, wire);
        assert_eq!(new.bytes, old.bytes);
        assert_eq!(new.references, old.references);
        let decoded = decode(&id, &new).unwrap().unwrap();
        assert_eq!(decoded.base, 7);
        assert_eq!(decoded.parts, inserts);
    }
}
