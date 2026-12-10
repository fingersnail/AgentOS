//! The first version of a conversation is empty. Each subsequent object
//! version stores one entry, so old output and selection references stay pinned.

use alloc::{string::String, vec::Vec};
use iface_display::{ConversationEntry, Handoff, MessageFile, VersionedProjection};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectVersion, Reference, ReferenceKind,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) const CHAT: &[u8; 8] = b"AOSCHAT1";
pub(super) const EDIT: &[u8; 8] = b"AOSCEDT1";
pub(super) const PROJECT_ONCE: &[u8; 8] = b"AOSCPRJ1";
pub(super) const RECOVER_HANDOFF: &[u8; 8] = b"AOSCRCV1";
const WORKSPACE_MESSAGE: &[u8; 8] = b"AOSUMSG3";
pub(super) const OUTPUT: &[u8; 8] = b"AOSCOUT1";
pub(super) const DISPLAY: &[u8; 8] = b"AOSDSP01";
pub(super) const PACKAGE: &[u8; 8] = b"AOSPKG01";

pub(super) fn encode<T: Serialize>(tag: &[u8; 8], value: &T) -> Result<Vec<u8>, ObjectError> {
    postcard::to_extend(value, tag.to_vec()).map_err(|_| ObjectError::InvalidData)
}

pub(super) fn decode<T: DeserializeOwned>(tag: &[u8; 8], bytes: &[u8]) -> Result<T, ObjectError> {
    let body = bytes
        .strip_prefix(tag.as_slice())
        .ok_or(ObjectError::InvalidData)?;
    let (value, rest) = postcard::take_from_bytes(body).map_err(|_| ObjectError::InvalidData)?;
    if rest.is_empty() {
        Ok(value)
    } else {
        Err(ObjectError::InvalidData)
    }
}

pub(super) fn data<'a>(bytes: Vec<u8>, refs: impl IntoIterator<Item = &'a ObjectId>) -> ObjectData {
    let references = refs
        .into_iter()
        .map(|id| Reference {
            target: id.clone(),
            kind: ReferenceKind::Ordinary,
        })
        .collect();
    ObjectData { bytes, references }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Original {
    pub conversation: ObjectId,
    pub text: String,
    pub files: Vec<MessageFile>,
}

impl Original {
    pub(super) fn bytes(&self) -> Result<Vec<u8>, ObjectError> {
        encode(WORKSPACE_MESSAGE, self)
    }

    pub(super) fn read(bytes: &[u8]) -> Result<Self, ObjectError> {
        decode(WORKSPACE_MESSAGE, bytes)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Row {
    Empty,
    Original {
        message: ObjectVersion,
        text: String,
    },
    Handoff(Handoff),
    Output(VersionedProjection),
    Select(Option<ObjectVersion>),
}

impl Row {
    pub(super) fn record(&self) -> Result<ObjectData, ObjectError> {
        let refs = match self {
            Self::Empty | Self::Select(None) => Vec::new(),
            Self::Original { message, .. } => alloc::vec![&message.id],
            Self::Handoff(link) => alloc::vec![&link.message, &link.recipient, &link.input],
            Self::Output(p) => alloc::vec![
                &p.handoff.message,
                &p.handoff.recipient,
                &p.handoff.input,
                &p.content.id
            ],
            Self::Select(Some(rev)) => alloc::vec![&rev.id],
        };
        let bytes = encode(CHAT, self)?;
        if matches!(self, Self::Output(_)) {
            // Both projection entry points append one encoded history row.
            agent_base::timing::mark(agent_base::timing::tracepoint::agent::PROJECTION_COPY_BYTES, bytes.len() as u64, 0);
        }
        Ok(data(bytes, refs))
    }

    pub(super) fn entry(self) -> Option<ConversationEntry> {
        match self {
            Self::Empty | Self::Select(None) => None,
            Self::Original { message, text } => Some(ConversationEntry::Original { message, text }),
            Self::Handoff(link) => Some(ConversationEntry::Handoff(link)),
            Self::Output(projection) => Some(ConversationEntry::Output(projection)),
            Self::Select(Some(rev)) => Some(ConversationEntry::Display(rev)),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Edit {
    pub row: Row,
    pub expected: Option<ObjectId>,
}
