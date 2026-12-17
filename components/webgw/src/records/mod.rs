//! Persistent conversation and display mechanisms behind iface-display.

mod conversation;
mod display;
mod format;
pub(crate) mod package;
mod provider;
mod timelines;
pub use timelines::Timelines;
pub(crate) use timelines::{OriginalRows, WirePosition};
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{mounted_records, pending_replies};

use agent_assembly::Registry;
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use iface_display::{
    ConversationOutputs, ConversationRecords, Conversations, DisplayAssets, DisplayCalls,
    DisplayLink, DisplayPackages, DisplayVersions, Displays, TextOutput,
};
use iface_environment::Environments;
use iface_event::{CandidateSink, Events};
use iface_object::{ObjectError, ObjectId, ObjectStore, ObjectVersion, Objects};
use iface_platform::{Clock, Entropy};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WebType {
    Conversation,
    Message,
    Output,
    Display,
    Attachment,
    Input,
}

impl WebType {
    pub const ALL: [Self; 6] = [
        Self::Conversation,
        Self::Message,
        Self::Output,
        Self::Display,
        Self::Attachment,
        Self::Input,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Message => "message",
            Self::Output => "output",
            Self::Display => "display",
            Self::Attachment => "message-attachment",
            Self::Input => iface_display::HANDOFF_INPUT,
        }
    }
    fn check(self, id: &ObjectId) -> Result<(), ObjectError> {
        if id.kind == self.name() {
            Ok(())
        } else {
            Err(ObjectError::UnknownType)
        }
    }
}

pub struct WebRecords {
    pub timelines: Arc<Timelines>,
    pub objects: Arc<dyn Objects>,
    pub store: Arc<dyn ObjectStore>,
    pub events: Arc<dyn Events>,
    pub environments: Arc<dyn Environments>,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
    pub semantic_candidates: CandidateSink,
}

/// Publish all record views over the same backing store and timelines.
pub fn install(r: &mut Registry) {
    let records = Arc::new(WebRecords {
        timelines: Default::default(),
        objects: r.require::<Arc<dyn Objects>>().clone(),
        store: r.require::<Arc<dyn ObjectStore>>().clone(),
        events: r.require::<Arc<dyn Events>>().clone(),
        environments: r.require::<Arc<dyn Environments>>().clone(),
        clock: r.require::<Arc<dyn Clock>>().clone(),
        entropy: r.require::<Arc<dyn Entropy>>().clone(),
        semantic_candidates: r.require::<CandidateSink>().clone(),
    });
    for kind in WebType::ALL {
        records.register(kind).expect("web object type");
    }
    r.provide::<Arc<dyn Conversations>>(records.clone());
    r.provide::<Arc<dyn ConversationRecords>>(records.clone());
    r.provide::<Arc<dyn ConversationOutputs>>(records.clone());
    r.provide::<Arc<dyn Displays>>(records.clone());
    r.provide::<Arc<dyn DisplayVersions>>(records.clone());
    r.provide::<Arc<dyn DisplayAssets>>(records.clone());
    r.provide::<Arc<dyn DisplayPackages>>(records.clone());
    r.provide::<Arc<dyn DisplayCalls>>(records.clone());
    r.provide(records);
}

impl WebRecords {
    /// Register each WebType once during assembly. If one fails, its identity
    /// is explicit and previously registered providers remain usable.
    pub fn register(&self, kind: WebType) -> Result<(), ObjectError> {
        self.objects.register(Box::new(provider::Provider {
            timelines: self.timelines.clone(),
            kind,
            store: self.store.clone(),
        }))
    }
}

#[derive(Serialize, Deserialize)]
struct DisplayRecord {
    owner: ObjectId,
    environment: ObjectId,
    package: [u8; 32],
}

#[derive(Serialize, Deserialize)]
struct StoredLink {
    revision: ObjectVersion,
    title: String,
}

#[derive(Serialize, Deserialize)]
struct OutputRecord {
    text: String,
    displays: Vec<StoredLink>,
}

impl From<TextOutput> for OutputRecord {
    fn from(output: TextOutput) -> Self {
        Self {
            text: output.text,
            displays: output
                .displays
                .into_iter()
                .map(|d| StoredLink {
                    revision: d.revision,
                    title: d.title,
                })
                .collect(),
        }
    }
}
impl From<OutputRecord> for TextOutput {
    fn from(record: OutputRecord) -> Self {
        Self {
            text: record.text,
            displays: record
                .displays
                .into_iter()
                .map(|d| DisplayLink {
                    revision: d.revision,
                    title: d.title,
                })
                .collect(),
        }
    }
}
