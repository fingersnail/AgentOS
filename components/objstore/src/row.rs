//! Small checked encoders used by volatile swap-image records.
use alloc::vec::Vec;
use iface_object::{ObjectError, ObjectId, Reference, ReferenceKind};

pub(super) fn push_id(out: &mut Vec<u8>, id: &ObjectId) -> Result<(), ObjectError> {
    let len = u32::try_from(id.kind.len()).map_err(|_| ObjectError::InvalidData)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(id.kind.as_bytes());
    out.extend_from_slice(&id.random.to_le_bytes());
    Ok(())
}

pub(super) fn push_refs(out: &mut Vec<u8>, refs: [&[Reference]; 2]) -> Result<(), ObjectError> {
    let len = refs[0].len().checked_add(refs[1].len()).ok_or(ObjectError::InvalidData)?;
    let count = u32::try_from(len).map_err(|_| ObjectError::InvalidData)?;
    out.extend_from_slice(&count.to_le_bytes());
    for reference in refs.into_iter().flatten() {
        out.push(match reference.kind {
            ReferenceKind::Ordinary => 0,
            ReferenceKind::Strong => 1,
        });
        push_id(out, &reference.target)?;
    }
    Ok(())
}

pub(super) fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], ObjectError> {
    let (field, rest) = input.split_at_checked(len).ok_or(ObjectError::Storage)?;
    *input = rest;
    Ok(field)
}

pub(super) fn field<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], ObjectError> {
    Ok(take(input, N)?.try_into().unwrap())
}

pub(super) fn read_id(input: &mut &[u8]) -> Result<ObjectId, ObjectError> {
    let len = u32::from_le_bytes(field(input)?) as usize;
    let kind = core::str::from_utf8(take(input, len)?).map_err(|_| ObjectError::Storage)?;
    Ok(ObjectId {
        kind: kind.into(),
        random: u128::from_le_bytes(field(input)?),
    })
}

pub(super) fn read_refs(input: &mut &[u8]) -> Result<Vec<Reference>, ObjectError> {
    let count = u32::from_le_bytes(field(input)?);
    // Every reference has a one-byte tag, a four-byte length and a 128-bit ID.
    if count as usize > input.len() / 21 {
        return Err(ObjectError::Storage);
    }
    let mut refs = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let kind = match field::<1>(input)? {
            [0] => ReferenceKind::Ordinary,
            [1] => ReferenceKind::Strong,
            _ => return Err(ObjectError::Storage),
        };
        refs.push(Reference {
            target: read_id(input)?,
            kind,
        });
    }
    Ok(refs)
}
