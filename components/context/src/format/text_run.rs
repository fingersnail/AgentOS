//! Consecutive small outputs from one request share a bounded text buffer.
//! Every append commits its own version. Older versions own their buffer,
//! and a full buffer becomes one immutable link in the ordinary fragment chain.
use super::{
    Body, CONTEXT_WITH_TEXT, OpenHead, Outputs, StoredPart, TEXT_BLOCK, pack,
};
use alloc::vec::Vec;
use iface_object::{ObjectData, ObjectError, ObjectId, ReferenceKind};

// Each part has a one-byte length, including an empty part. The limit bounds
// both the amount recopied per append and the number of rollback offsets.
pub(super) const TEXT_LIMIT: usize = 256;

// Postcard's Request::AppendOutput and StoredPart::Text discriminants.
// The borrowed codec is checked against the original serializer in the tests.
const APPEND_OUTPUT_TAG: u8 = 7;
const TEXT_PART_TAG: u8 = 0;

pub(crate) struct TextAppend<'a> {
    pub owner: (&'a str, u128),
    pub text: &'a str,
}

impl TextAppend<'_> {
    pub fn encode(&self) -> Result<ObjectData, ObjectError> {
        let out = Vec::with_capacity(self.owner.0.len() + self.text.len() + 48);
        let fields = (APPEND_OUTPUT_TAG, self.owner, TEXT_PART_TAG, self.text);
        let bytes = postcard::to_extend(&fields, out).map_err(|_| ObjectError::InvalidData)?;
        Ok(ObjectData {
            bytes,
            references: Vec::new(),
        })
    }

    pub fn read(data: &ObjectData) -> Option<TextAppend<'_>> {
        let body = data.bytes.strip_prefix(&[APPEND_OUTPUT_TAG])?;
        let (owner, rest) = postcard::take_from_bytes::<(&str, u128)>(body).ok()?;
        let (text, rest) =
            postcard::take_from_bytes::<&str>(rest.strip_prefix(&[TEXT_PART_TAG])?).ok()?;
        (rest.is_empty() && data.references.is_empty() && text.len() < TEXT_LIMIT)
            .then_some(TextAppend { owner, text })
    }
}

pub(super) struct TextRun {
    pub(super) owner: Option<ObjectId>,
    parts: Vec<u8>,
}

impl TextRun {
    pub fn new(owner: ObjectId) -> Self {
        Self {
            owner: Some(owner),
            parts: Vec::new(),
        }
    }

    pub fn fits(&self, owner: &ObjectId, text: &str) -> bool {
        self.owner.as_ref() == Some(owner) && self.parts.len() + 1 + text.len() <= TEXT_LIMIT
    }

    pub fn push(&mut self, text: &str) {
        debug_assert!(text.len() < TEXT_LIMIT && self.parts.len() + 1 + text.len() <= TEXT_LIMIT);
        self.parts.reserve(1 + text.len());
        self.parts.push(text.len() as u8);
        self.parts.extend_from_slice(text.as_bytes());
    }

    pub(super) fn encode_link(&self, previous: Option<[u8; 32]>) -> Result<Vec<u8>, ObjectError> {
        let mut bytes = pack(TEXT_BLOCK, &(previous, &self.owner))?;
        bytes.extend_from_slice(&self.parts);
        Ok(bytes)
    }

    pub(super) fn decode_link(body: &[u8]) -> Result<(Option<[u8; 32]>, Self), ObjectError> {
        let ((previous, owner), parts) =
            postcard::take_from_bytes(body).map_err(|_| ObjectError::InvalidData)?;
        if parts.is_empty() || parts.len() > TEXT_LIMIT {
            return Err(ObjectError::InvalidData);
        }
        Ok((
            previous,
            Self {
                owner,
                parts: parts.to_vec(),
            },
        ))
    }

    pub fn replay(
        &self,
        segment: usize,
        open: &mut Body,
        outputs: &mut Outputs,
    ) -> Result<(), ObjectError> {
        let mut offsets = self.owner.as_ref().and_then(|id| outputs.get_mut(id));
        let mut parts = self.parts.as_slice();
        while let Some((&length, rest)) = parts.split_first() {
            let (part, remaining) = rest
                .split_at_checked(usize::from(length))
                .ok_or(ObjectError::InvalidData)?;
            let text = core::str::from_utf8(part).map_err(|_| ObjectError::InvalidData)?;
            if let Some(offsets) = offsets.as_deref_mut() {
                offsets.push((segment, open.parts.len()));
            }
            open.parts.push(StoredPart::Text(text.into()));
            parts = remaining;
        }
        Ok(())
    }
}

// Text length, total visible bytes and writer identity are independently readable.
// The immutable directory and owner list follow the writer. Extending a current
// version's owned record therefore never needs to transcode those fields.
const COUNTS: usize = 10;
type TextHead = (
    Option<ObjectId>,
    [u8; 32],
    Option<[u8; 32]>,
    usize,
    usize,
    Vec<ObjectId>,
);

fn split_head(body: &[u8]) -> Result<(usize, &[u8], &[u8]), ObjectError> {
    let (counts, payload) = body
        .split_first_chunk::<COUNTS>()
        .ok_or(ObjectError::InvalidData)?;
    let size = usize::from(u16::from_le_bytes([counts[0], counts[1]]));
    if !(1..=TEXT_LIMIT).contains(&size) || size > payload.len() {
        return Err(ObjectError::InvalidData);
    }
    let bytes = u64::from_le_bytes(counts[2..].try_into().unwrap());
    let (header, text) = payload.split_at(payload.len() - size);
    Ok((
        usize::try_from(bytes).map_err(|_| ObjectError::Exhausted)?,
        header,
        text,
    ))
}

impl OpenHead {
    pub(super) fn encode_text(&self, run: &TextRun) -> Result<Vec<u8>, ObjectError> {
        let mut out = Vec::with_capacity(128 + run.parts.len());
        out.extend_from_slice(CONTEXT_WITH_TEXT);
        out.extend_from_slice(&(run.parts.len() as u16).to_le_bytes());
        out.extend_from_slice(&(self.bytes as u64).to_le_bytes());
        let header = (
            &run.owner,
            self.base,
            self.tip,
            self.appended,
            self.segments,
            &self.owners,
        );
        let mut out = postcard::to_extend(&header, out).map_err(|_| ObjectError::InvalidData)?;
        out.extend_from_slice(&run.parts);
        Ok(out)
    }

    pub(super) fn decode_text(body: &[u8]) -> Result<Self, ObjectError> {
        let (bytes, header, parts) = split_head(body)?;
        let ((owner, base, tip, appended, segments, owners), rest): (TextHead, _) =
            postcard::take_from_bytes(header).map_err(|_| ObjectError::InvalidData)?;
        if !rest.is_empty()
            || owner
                .as_ref()
                .is_some_and(|id| owners.binary_search(id).is_err())
        {
            return Err(ObjectError::InvalidData);
        }
        Ok(Self {
            base,
            tip,
            appended,
            segments,
            bytes,
            owners,
            references: Vec::new(),
            tail: Some(TextRun {
                owner,
                parts: parts.to_vec(),
            }),
        })
    }
}

pub(crate) fn extend_record(
    data: &ObjectData,
    append: &TextAppend<'_>,
) -> Result<Option<Vec<u8>>, ObjectError> {
    let Some(body) = data.bytes.strip_prefix(CONTEXT_WITH_TEXT) else {
        return Ok(None);
    };
    // A large inherited directory takes the usual pinned-snapshot path so the
    // store holds its publication lock only for a small copy here.
    let text = append.text;
    if data.bytes.len() > 4096 || data.references.len() > 8 {
        return Ok(None);
    }
    let (bytes, header, parts) = split_head(body)?;
    let size = parts.len() + 1 + text.len();
    if size > TEXT_LIMIT {
        return Ok(None);
    }
    // ObjectId's two postcard fields can be inspected without allocating its kind.
    let (owner, _) = postcard::take_from_bytes::<Option<(&str, u128)>>(header)
        .map_err(|_| ObjectError::InvalidData)?;
    if owner != Some(append.owner) {
        return Ok(None);
    }
    if data
        .references
        .iter()
        .any(|r| r.kind != ReferenceKind::Ordinary)
    {
        return Err(ObjectError::InvalidData);
    }
    let total = bytes
        .checked_add(text.len())
        .ok_or(ObjectError::Exhausted)?;
    let mut next = Vec::with_capacity(data.bytes.len() + 1 + text.len());
    next.extend_from_slice(&data.bytes);
    let counts = &mut next[CONTEXT_WITH_TEXT.len()..][..COUNTS];
    counts[..2].copy_from_slice(&(size as u16).to_le_bytes());
    counts[2..].copy_from_slice(&(total as u64).to_le_bytes());
    next.push(text.len() as u8);
    next.extend_from_slice(text.as_bytes());
    Ok(Some(next))
}
