#![no_std]
#![forbid(unsafe_code)]

//! Conversation handoff, projection, display packages and browser interaction.

extern crate alloc;

pub mod gateway;

use alloc::{collections::BTreeMap, string::String, vec::Vec};
use iface_kernel::{Call, CallError, CallOutcome, Value};
use iface_object::{ContentHash, ObjectError, ObjectId, ObjectVersion};

pub const HANDOFF_INPUT: &str = "web-input";

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HandoffInput {
    pub message: ObjectId,
    pub recipient: ObjectId,
    pub instruction: String,
    #[serde(default)]
    pub environment: Option<ObjectId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscriptions: Vec<ObjectId>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Handoff {
    pub message: ObjectId,
    pub recipient: ObjectId,
    pub input: ObjectId,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ProjectionKind {
    Progress,
    Reply,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Projection {
    pub handoff: Handoff,
    pub kind: ProjectionKind,
    pub content: ObjectId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Display {
    pub revision: ObjectVersion,
    pub owner: ObjectId,
    pub environment: ObjectId,
    pub package: ContentHash,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Interaction {
    pub display: ObjectVersion,
    pub operation: String,
    pub content: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayAsset {
    pub media_type: String,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayLink {
    pub revision: ObjectVersion,
    pub title: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextOutput {
    pub text: String,
    pub displays: Vec<DisplayLink>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    #[default]
    File,
    Directory,
}

/// An uploaded path is relative to the delegated working environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadedFile {
    pub path: String,
    pub bytes: Vec<u8>,
    pub kind: EntryKind,
    pub mode: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MessageFile {
    pub path: String,
    /// A directory has no backing file revision.
    pub object: Option<ObjectVersion>,
    pub mode: Option<u16>,
}

impl MessageFile {
    pub fn kind(&self) -> EntryKind {
        if self.object.is_some() {
            EntryKind::File
        } else {
            EntryKind::Directory
        }
    }
}

pub fn valid_file_path(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

/// Every path must be reachable as a regular file in the same directory tree.
pub fn valid_file_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    valid_workspace_paths(paths.into_iter().map(|path| (path, EntryKind::File, None)))
}

pub fn valid_workspace_paths<'a>(
    entries: impl IntoIterator<Item = (&'a str, EntryKind, Option<u16>)>,
) -> bool {
    let mut names = BTreeMap::new();
    for (path, kind, mode) in entries {
        if !valid_file_path(path)
            || mode.is_some_and(|bits| bits > 0o777)
            || names.insert(path, kind).is_some()
        {
            return false;
        }
    }
    names.keys().all(|path| {
        path.match_indices('/')
            .all(|(i, _)| names.get(&path[..i]) != Some(&EntryKind::File))
    })
}

pub trait ConversationOutputs: Send + Sync {
    fn create_conversation(&self) -> Result<ObjectId, ObjectError>;
    fn write_output(
        &self,
        previous: Option<&ObjectVersion>,
        output: TextOutput,
    ) -> Result<ObjectVersion, ObjectError>;
    fn read_output(&self, revision: &ObjectVersion) -> Result<TextOutput, ObjectError>;
}

pub trait DisplayPackages: Send + Sync {
    fn pack(&self, assets: Vec<(String, DisplayAsset)>) -> Result<ContentHash, ObjectError>;
}

pub trait DisplayCalls: Send + Sync {
    fn invoke(
        &self,
        display: &ObjectVersion,
        activity: &ObjectId,
        call: Call,
    ) -> Result<CallOutcome, CallError>;
}

pub trait DisplayAssets: Send + Sync {
    fn asset(&self, revision: &ObjectVersion, path: &str) -> Result<DisplayAsset, ObjectError>;
}

pub trait Conversations: Send + Sync {
    fn message(&self, conversation: &ObjectId, text: &str) -> Result<ObjectId, ObjectError>;
    fn handoff(&self, link: Handoff) -> Result<(), ObjectError>;
    fn history(&self, conversation: &ObjectId) -> Result<Vec<Projection>, ObjectError>;
}

pub trait Displays: Send + Sync {
    fn publish(
        &self,
        owner: &ObjectId,
        environment: &ObjectId,
        package: ContentHash,
        existing: Option<&ObjectId>,
    ) -> Result<Display, ObjectError>;
    fn select(&self, conversation: &ObjectId, display: ObjectVersion) -> Result<(), ObjectError>;
    fn current(&self, conversation: &ObjectId) -> Result<Option<Display>, ObjectError>;
    fn interact(&self, interaction: Interaction) -> Result<(), ObjectError>;
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VersionedProjection {
    pub handoff: Handoff,
    pub kind: ProjectionKind,
    pub content: ObjectVersion,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConversationEntry {
    Original {
        message: ObjectVersion,
        text: String,
    },
    Handoff(Handoff),
    Output(VersionedProjection),
    Display(ObjectVersion),
}

mod assignments;
pub use assignments::RecipientAssignments;

/// Ordered, persistent conversation operations for recovery and projection.
pub trait ConversationRecords: Conversations {
    fn message_with_files(
        &self,
        chat: &ObjectId,
        text: &str,
        files: Vec<UploadedFile>,
    ) -> Result<ObjectId, ObjectError> {
        if files.is_empty() {
            self.message(chat, text)
        } else {
            Err(ObjectError::Unsupported)
        }
    }
    fn message_files(
        &self,
        _chat: &ObjectId,
        _message: &ObjectId,
    ) -> Result<Vec<MessageFile>, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Counts and the three most recent handoffs and open inputs for each recipient.
    fn recipient_assignments(
        &self,
        chat: &ObjectId,
        recipients: &[ObjectId],
    ) -> Result<BTreeMap<ObjectId, RecipientAssignments>, ObjectError> {
        RecipientAssignments::from_entries(&self.entries(chat)?, recipients)
    }
    fn current_handoff(&self, message: &ObjectId) -> Result<Option<Handoff>, ObjectError>;
    fn handoff_for_input(&self, input: &ObjectId) -> Result<Option<Handoff>, ObjectError>;
    fn replace_handoff(
        &self,
        expected_input: Option<&ObjectId>,
        next: Handoff,
    ) -> Result<(), ObjectError>;
    /// Replace a failed assignment only while its input still owns the message
    /// and has no published reply. A superseded or answered input returns false.
    fn recover_handoff(&self, _input: &ObjectId, _next: Handoff) -> Result<bool, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn project_version(&self, projection: VersionedProjection) -> Result<(), ObjectError>;
    /// Atomically append a projection and return whether this caller inserted it.
    /// Only the caller that receives `true` should publish a live update.
    fn project_version_once(&self, _projection: VersionedProjection) -> Result<bool, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    /// Highest revision of this output already published in the conversation.
    fn projected_version(
        &self,
        conversation: &ObjectId,
        output: &ObjectId,
    ) -> Result<Option<u64>, ObjectError> {
        Ok(self
            .entries(conversation)?
            .into_iter()
            .filter_map(|row| match row {
                ConversationEntry::Output(p) if &p.content.id == output => Some(p.content.version),
                _ => None,
            })
            .max())
    }
    fn original_text(
        &self,
        conversation: &ObjectId,
        message: &ObjectId,
    ) -> Result<String, ObjectError> {
        self.entries(conversation)?
            .into_iter()
            .find_map(|row| match row {
                ConversationEntry::Original { message: r, text } if &r.id == message => Some(text),
                _ => None,
            })
            .ok_or(ObjectError::NotFound)
    }
    fn entries(&self, conversation: &ObjectId) -> Result<Vec<ConversationEntry>, ObjectError>;
}

pub trait DisplayVersions: Displays {
    fn read_version(&self, revision: &ObjectVersion) -> Result<Display, ObjectError>;
    fn clear_selection(&self, conversation: &ObjectId) -> Result<(), ObjectError>;
}
