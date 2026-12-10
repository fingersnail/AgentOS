//! Browser commands, conversation updates and the transport services used by a session.
use crate::{DisplayLink, Interaction, ProjectionKind, UploadedFile};
use alloc::{string::String, sync::Arc, vec::Vec};
use iface_http::{Error, ReadyWake, SocketMessage};
use iface_kernel::{Call, Value};
use iface_object::{ObjectId, ObjectVersion};
use serde::{Serialize, Serializer};

pub mod wire;
use wire::Revision;

#[derive(Debug)]
pub enum GatewayCommand {
    Select(Option<ObjectVersion>),
    Interact(Interaction),
    Call { display: ObjectVersion, call: Call },
    Message {
        text: String,
        files: Vec<UploadedFile>,
    },
    Files {
        message: ObjectId,
        metadata: bool,
    },
    Export {
        message: ObjectId,
        path: String,
        offset: u64,
        metadata: bool,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct CommandError {
    pub request: Option<u32>,
    pub reason: String,
}

impl CommandError {
    pub fn new(request: Option<u32>, reason: &str) -> Self {
        Self {
            request,
            reason: reason.into(),
        }
    }
}

#[derive(Serialize)]
struct BrowserLink<'a> {
    #[serde(with = "Revision")]
    revision: &'a ObjectVersion,
    title: &'a str,
}

impl<'a> From<&'a DisplayLink> for BrowserLink<'a> {
    fn from(link: &'a DisplayLink) -> Self {
        Self {
            revision: &link.revision,
            title: &link.title,
        }
    }
}

fn links<S: Serializer>(links: &[DisplayLink], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(links.iter().map(BrowserLink::from))
}

fn current_link<S: Serializer>(
    link: &Option<DisplayLink>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    link.as_ref().map(BrowserLink::from).serialize(serializer)
}

fn projection_kind<S: Serializer>(
    value: &ProjectionKind,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match value {
        ProjectionKind::Progress => "progress",
        ProjectionKind::Reply => "reply",
    })
}

/// Original messages, output revisions and selection changes can also be
/// replayed from conversation history. Results/errors are connection-local.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Update {
    Original {
        #[serde(with = "wire::id")]
        message: ObjectId,
        text: String,
    },
    Projection {
        #[serde(with = "wire::id")]
        message: ObjectId,
        #[serde(with = "Revision")]
        output: ObjectVersion,
        #[serde(serialize_with = "projection_kind")]
        kind: ProjectionKind,
        text: String,
        #[serde(serialize_with = "links")]
        displays: Vec<DisplayLink>,
    },
    Current {
        #[serde(serialize_with = "current_link")]
        display: Option<DisplayLink>,
    },
    Ready,
    Result {
        request: u32,
        #[serde(serialize_with = "wire::values")]
        values: Vec<Value>,
    },
    Error(CommandError),
}

impl Update {
    pub fn socket_message(&self) -> Result<SocketMessage, serde_json::Error> {
        serde_json::to_string(self).map(SocketMessage::Text)
    }
}

pub type CommandResult = Result<Vec<Value>, String>;

/// The command producer and the browser share one completion slot.
pub type PendingReply = Arc<dyn ReplyCompletion>;

pub enum BrowserReply {
    Ready(Vec<Value>),
    Pending(PendingReply),
}

pub trait ReplyCompletion: Send + Sync {
    fn complete(&self, result: CommandResult);
    fn take(&self) -> Option<CommandResult>;
    fn notify_ready(&self, wake: ReadyWake);
}

#[derive(serde::Serialize)]
pub struct DeliveryUsage {
    pub peers: usize,
    pub connection: u64,
    pub messages: usize,
    pub versions: usize,
    pub ranges: usize,
    pub queued: usize,
    pub bytes: usize,
    pub pending: usize,
    pub replays: usize,
}

/// State sampled on demand by observers of a live session.
pub trait GatewayObservation {
    fn visit_read_waiters(&self, visit: &mut dyn FnMut(u64, Option<usize>));
    fn first_delivery_usage(&self) -> Option<DeliveryUsage> {
        None
    }
}

/// Observe live and replayed projections on the writing peer.
pub trait ProjectionDelivery {
    fn observe_projections(
        &mut self,
        written: impl Fn(u64, &ObjectVersion, bool) + Send + Sync + 'static,
    );
    fn peer_errors(&self) -> u64;
}

/// Operations the conversation loop uses to drain browser work and arm its next wake.
pub trait GatewaySession: GatewayObservation {
    fn poll_commands(
        &mut self,
        execute: &mut dyn FnMut(GatewayCommand) -> Result<BrowserReply, String>,
    ) -> Result<(), Error>;
    fn collect_ready(&mut self) -> Result<(), Error>;
    fn broadcast(&mut self, update: &Update) -> Result<(), Error>;
    /// Register after draining. A false result requires a timed listener poll.
    fn notify_ready(&mut self, notify: Arc<dyn Fn() + Send + Sync>) -> bool;
    fn next_idle_deadline_ns(&self) -> Option<u64>;
}
