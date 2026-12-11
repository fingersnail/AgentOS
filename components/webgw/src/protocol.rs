use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use iface_display::gateway::{CommandError, GatewayCommand};
use iface_display::{EntryKind, Interaction, UploadedFile, valid_file_path};
use iface_http::SocketMessage;
use iface_kernel::{Call, Value};
use iface_object::{ObjectId, ObjectVersion};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::uploads::{Chunk, UploadRef};
pub use crate::uploads::Uploads;
use crate::wire::{self, Argument, Revision};

pub const MAX_COMMAND_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    path: String,
    bytes: Option<Vec<u8>>,
    #[serde(default)]
    kind: EntryKind,
    mode: Option<u16>,
}

impl Upload {
    fn into_entry(self) -> Result<UploadedFile, &'static str> {
        let bytes = match (self.kind, self.bytes) {
            (EntryKind::File, Some(bytes)) => bytes,
            (EntryKind::Directory, bytes) if bytes.as_ref().is_none_or(Vec::is_empty) => Vec::new(),
            _ => return Err("Attachment content does not match the type"),
        };
        Ok(UploadedFile {
            path: self.path,
            kind: self.kind,
            mode: self.mode,
            bytes,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    request: u32,
    #[serde(borrow)]
    command: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Command<'a> {
    Message {
        text: String,
        #[serde(default)]
        attachments: Vec<Upload>,
        upload: Option<UploadRef>,
    },
    AttachmentChunk(#[serde(borrow)] Chunk<'a>),
    DiscardUpload {
        upload: u32,
    },
    Export {
        #[serde(with = "wire::id")]
        message: ObjectId,
        path: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        metadata: bool,
    },
    Files {
        #[serde(with = "wire::id")]
        message: ObjectId,
        #[serde(default)]
        metadata: bool,
    },
    Open {
        #[serde(with = "Revision")]
        display: ObjectVersion,
    },
    Close,
    Interact {
        #[serde(with = "Revision")]
        display: ObjectVersion,
        operation: String,
        content: serde_json::Value,
    },
    Call {
        #[serde(with = "Revision")]
        display: ObjectVersion,
        name: String,
        arguments: Vec<Argument>,
    },
}

impl Command<'_> {
    fn accept(self, uploads: &mut Uploads) -> Result<BrowserAction, &'static str> {
        let command = match self {
            Self::AttachmentChunk(chunk) => {
                uploads.chunk(chunk)?;
                return Ok(BrowserAction::Acknowledge);
            }
            Self::DiscardUpload { upload } => {
                uploads.discard(upload);
                return Ok(BrowserAction::Acknowledge);
            }
            Self::Message { text, attachments, upload } if !text.trim().is_empty() => {
                let files = if let Some(upload) = upload {
                    if !attachments.is_empty() {
                        return Err("Submit upload attachment cannot be combined with inline file simultaneously");
                    }
                    uploads.finish(upload)?
                } else {
                    if !iface_display::valid_workspace_paths(
                        attachments.iter().map(|f| (f.path.as_str(), f.kind, f.mode)),
                    ) {
                        return Err("Attachment path is invalid, duplicated, or conflicts with file directory");
                    }
                    attachments.into_iter().map(Upload::into_entry).collect::<Result<_, _>>()?
                };
                GatewayCommand::Message { text, files }
            }
            Self::Export { message, path, offset, metadata }
                if message.kind == "message" && valid_file_path(&path) =>
            {
                GatewayCommand::Export { message, path, offset, metadata }
            }
            Self::Files { message, metadata } if message.kind == "message" => {
                GatewayCommand::Files { message, metadata }
            }
            Self::Open { display } => GatewayCommand::Select(Some(display)),
            Self::Close => GatewayCommand::Select(None),
            Self::Interact { display, operation, content } if !operation.trim().is_empty() => {
                GatewayCommand::Interact(Interaction {
                    display,
                    operation,
                    content: Value::Text(content.to_string()),
                })
            }
            Self::Call { display, name, arguments } if !name.trim().is_empty() => {
                let call = Call { name, arguments: arguments.into_iter().map(|arg| arg.0).collect() };
                GatewayCommand::Call { display, call }
            }
            _ => return Err("Messages, operation names, and interface names must have content"),
        };
        Ok(BrowserAction::Execute(command))
    }
}

#[derive(Debug)]
pub enum BrowserAction {
    Execute(GatewayCommand),
    Acknowledge,
}

/// Decode one WebSocket message using this connection's staged uploads.
pub fn receive(
    message: SocketMessage,
    is_current: impl FnOnce(&ObjectVersion) -> Result<bool, CommandError>,
    uploads: &mut Uploads,
) -> Result<Option<(u32, BrowserAction)>, CommandError> {
    let text = match message {
        SocketMessage::Text(text) => text,
        SocketMessage::Close { .. } => return Ok(None),
        SocketMessage::Binary(_) => return Err(CommandError::new(None, "Only accept JSON text messages")),
    };
    if text.len() > MAX_COMMAND_BYTES {
        return Err(CommandError::new(None, "Message exceeds 64 KiB"));
    }
    let envelope: Envelope =
        serde_json::from_str(&text).map_err(|_| CommandError::new(None, "Request envelope is invalid"))?;
    let req = Some(envelope.request);
    let command: Command = serde_json::from_str(envelope.command.get())
        .map_err(|_| CommandError::new(req, "Invalid command or parameter"))?;
    if let Command::Call { display, .. } | Command::Interact { display, .. } = &command {
        if !is_current(display)? {
            return Err(CommandError::new(req, "Version display has been switched"));
        }
    }
    let command = command.accept(uploads).map_err(|reason| CommandError::new(req, reason))?;
    Ok(Some((envelope.request, command)))
}
