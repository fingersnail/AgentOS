use alloc::string::String;
use alloc::{sync::Arc, vec::Vec};
use iface_display::{
    ConversationEntry, ConversationOutputs, ConversationRecords, Conversations, DisplayLink,
    Handoff, MessageFile, Projection, TextOutput, VersionedProjection,
};
use iface_object::{ObjectError, ObjectId, ObjectVersion};

use super::{OutputRecord, WebRecords, WebType, format::*, timelines::RowCursor};
use iface_display::gateway::Update;

impl WebRecords {
    pub(crate) fn original_rows(&self, chat: &ObjectId) -> Option<Arc<super::OriginalRows>> {
        self.timelines.inspect(chat, |c| c.originals.clone()).ok()
    }

    pub(crate) fn wire_position(
        &self,
        chat: &ObjectId,
        update: &Update,
    ) -> Option<super::WirePosition> {
        self.timelines
            .inspect(chat, |c| c.position(update))
            .ok()
            .flatten()
    }

    pub(super) fn rows(&self, chat: &ObjectId) -> Result<Vec<Row>, ObjectError> {
        WebType::Conversation.check(chat)?;
        self.timelines.refresh(self.store.as_ref(), chat)?;
        self.timelines.rows(chat)
    }

    fn original(&self, message: &ObjectId) -> Result<Original, ObjectError> {
        WebType::Message.check(message)?;
        Original::read(&self.objects.read(message, None)?.data.bytes)
    }

    fn message_conversation(&self, message: &ObjectId) -> Result<ObjectId, ObjectError> {
        if let Some(chat) = self.timelines.conversation(message) {
            // A timeline can retain an older revision after the live object
            // has been deleted. Preserve the live lookup on the fast path.
            self.store.latest_version(message)?;
            return Ok(chat);
        }
        // The original can be read before its timeline row is published.
        Ok(self.original(message)?.conversation)
    }

    pub(super) fn edit(
        &self,
        chat: &ObjectId,
        row: Row,
        expected: Option<&ObjectId>,
    ) -> Result<(), ObjectError> {
        WebType::Conversation.check(chat)?;
        let edit = Edit {
            row,
            expected: expected.cloned(),
        };
        self.objects.update(chat, data(encode(EDIT, &edit)?, []))?;
        Ok(())
    }

    fn open_snapshot(&self, chat: &ObjectId) -> Result<Snapshot, ObjectError> {
        WebType::Conversation.check(chat)?;
        self.timelines.refresh(self.store.as_ref(), chat)?;
        let (rows, selected) = self.timelines.prefix(chat)?;
        let current = self
            .resolve_selection(selected.as_ref())?
            .map(|display| DisplayLink {
                revision: display.revision,
                title: "Show".into(),
            });
        Ok(Snapshot {
            rows,
            current,
            stage: SnapshotStage::Rows,
        })
    }

    /// Reconstruct the chat revision captured at the start of this call.
    pub fn snapshot(&self, chat: &ObjectId) -> Result<Vec<Update>, ObjectError> {
        let mut snapshot = self.open_snapshot(chat)?;
        core::iter::from_fn(|| snapshot.next(self).transpose()).collect()
    }

    pub(crate) fn replay(
        self: &Arc<Self>,
        chat: &ObjectId,
    ) -> Result<impl Iterator<Item = Result<Update, ObjectError>> + Send + 'static, ObjectError>
    {
        let mut snapshot = self.open_snapshot(chat)?;
        let records = self.clone();
        Ok(core::iter::from_fn(move || {
            snapshot.next(&records).transpose()
        }))
    }
}

enum SnapshotStage {
    Rows,
    Ready,
    Done,
}

struct Snapshot {
    rows: RowCursor,
    current: Option<DisplayLink>,
    stage: SnapshotStage,
}

impl Snapshot {
    fn next(&mut self, records: &WebRecords) -> Result<Option<Update>, ObjectError> {
        match self.stage {
            SnapshotStage::Done => return Ok(None),
            SnapshotStage::Ready => {
                self.stage = SnapshotStage::Done;
                return Ok(Some(Update::Ready));
            }
            SnapshotStage::Rows => {}
        }
        for row in self.rows.by_ref() {
            match row.as_ref() {
                Row::Original { message, text } => {
                    return Ok(Some(Update::Original {
                        message: message.id.clone(),
                        text: text.clone(),
                    }));
                }
                Row::Output(p) => {
                    let out = match records.read_output(&p.content) {
                        Ok(out) => out,
                        Err(ObjectError::NotFound) => TextOutput {
                            text: "This version's output has been deleted.".into(),
                            displays: Vec::new(),
                        },
                        Err(error) => return Err(error),
                    };
                    if let Some(link) = &mut self.current
                        && let Some(named) =
                            out.displays.iter().find(|d| d.revision == link.revision)
                    {
                        link.title.clone_from(&named.title);
                    }
                    return Ok(Some(Update::Projection {
                        message: p.handoff.message.clone(),
                        output: p.content.clone(),
                        kind: p.kind.clone(),
                        text: out.text,
                        displays: out.displays,
                    }));
                }
                _ => {}
            }
        }
        self.stage = SnapshotStage::Ready;
        Ok(Some(Update::Current {
            display: self.current.take(),
        }))
    }
}

impl WebRecords {
    fn accept_original(
        &self,
        chat: &ObjectId,
        text: &str,
        files: Vec<MessageFile>,
    ) -> Result<ObjectId, ObjectError> {
        WebType::Conversation.check(chat)?;
        let original = Original {
            conversation: chat.clone(),
            text: text.into(),
            files,
        };
        let message = self.objects.create(
            WebType::Message.name(),
            data(
                original.bytes()?,
                core::iter::once(chat).chain(original.files.iter().filter_map(|f| f.object.as_ref().map(|r| &r.id))),
            ),
        )?;
        if let Err(error) = self.edit(
            chat,
            Row::Original {
                message: message.clone(),
                text: original.text,
            },
            None,
        ) {
            // The row may already be visible when notification fails.
            match self.rows(chat) {
                Ok(rows)
                    if rows.iter().any(
                        |r| matches!(r,Row::Original{message: accepted,..} if accepted==&message),
                    ) =>
                {
                    return Ok(message.id);
                }
                Ok(_) | Err(ObjectError::NotFound) => self.objects.delete(&message.id)?,
                Err(_) => {} // Keep the message while its membership is unknown.
            }
            return Err(error);
        }
        Ok(message.id)
    }
}

impl Conversations for WebRecords {
    fn message(&self, chat: &ObjectId, text: &str) -> Result<ObjectId, ObjectError> {
        self.message_with_files(chat, text, Vec::new())
    }

    fn handoff(&self, link: Handoff) -> Result<(), ObjectError> {
        self.replace_handoff(None, link)
    }

    fn history(&self, chat: &ObjectId) -> Result<Vec<Projection>, ObjectError> {
        Ok(self
            .rows(chat)?
            .into_iter()
            .filter_map(|row| match row {
                Row::Output(p) => Some(Projection {
                    handoff: p.handoff,
                    kind: p.kind,
                    content: p.content.id,
                }),
                _ => None,
            })
            .collect())
    }
}

impl ConversationRecords for WebRecords {
    fn message_with_files(
        &self,
        chat: &ObjectId,
        text: &str,
        files: Vec<iface_display::UploadedFile>,
    ) -> Result<ObjectId, ObjectError> {
        if !iface_display::valid_workspace_paths(
            files.iter().map(|f| (f.path.as_str(), f.kind, f.mode)),
        ) || files
            .iter()
            .any(|f| f.kind == iface_display::EntryKind::Directory && !f.bytes.is_empty())
        {
            return Err(ObjectError::InvalidData);
        }
        let mut pending = Some(files);
        let mut result = Err(ObjectError::Storage);
        self.objects.try_batch_changes(&mut || {
            let mut uploaded = Vec::new();
            result = (|| {
                for file in pending.take().ok_or(ObjectError::Conflict)? {
                    let object = match file.kind {
                        iface_display::EntryKind::File => Some(self.objects
                            .create(WebType::Attachment.name(), data(file.bytes, []))?),
                        iface_display::EntryKind::Directory => None,
                    };
                    uploaded.push(MessageFile {
                        path: file.path,
                        object,
                        mode: file.mode,
                    });
                }
                self.accept_original(chat, text, uploaded)
            })();
        })?;
        result
    }

    fn message_files(
        &self,
        chat: &ObjectId,
        message: &ObjectId,
    ) -> Result<Vec<iface_display::MessageFile>, ObjectError> {
        let original = self.original(message)?;
        if &original.conversation != chat {
            return Err(ObjectError::NotFound);
        }
        Ok(original.files)
    }
    fn projected_version(
        &self,
        chat: &ObjectId,
        output: &ObjectId,
    ) -> Result<Option<u64>, ObjectError> {
        self.timelines.refresh(self.store.as_ref(), chat)?;
        self.timelines
            .inspect(chat, |c| c.latest_output.get(output).copied())
    }

    fn original_text(&self, chat: &ObjectId, message: &ObjectId) -> Result<String, ObjectError> {
        self.timelines.refresh(self.store.as_ref(), chat)?;
        if !self
            .timelines
            .inspect(chat, |c| c.originals.row(message).is_some())?
        {
            return Err(ObjectError::NotFound);
        }
        Ok(self.original(message)?.text)
    }

    fn entries(&self, chat: &ObjectId) -> Result<Vec<ConversationEntry>, ObjectError> {
        Ok(self
            .rows(chat)?
            .into_iter()
            .filter_map(Row::entry)
            .collect())
    }

    fn recipient_assignments(
        &self,
        chat: &ObjectId,
        recipients: &[ObjectId],
    ) -> Result<
        alloc::collections::BTreeMap<ObjectId, iface_display::RecipientAssignments>,
        ObjectError,
    > {
        self.timelines.refresh(self.store.as_ref(), chat)?;
        self.timelines.recipient_assignments(chat, recipients)
    }

    fn current_handoff(&self, message: &ObjectId) -> Result<Option<Handoff>, ObjectError> {
        let chat = self.message_conversation(message)?;
        self.timelines.refresh(self.store.as_ref(), &chat)?;
        self.timelines
            .inspect(&chat, |c| c.active.get(message).cloned())
    }

    fn handoff_for_input(&self, input: &ObjectId) -> Result<Option<Handoff>, ObjectError> {
        Ok(self.timelines.input(input))
    }

    fn replace_handoff(
        &self,
        expected: Option<&ObjectId>,
        next: Handoff,
    ) -> Result<(), ObjectError> {
        let chat = self.message_conversation(&next.message)?;
        self.edit(&chat, Row::Handoff(next), expected)
    }

    fn recover_handoff(&self, input: &ObjectId, next: Handoff) -> Result<bool, ObjectError> {
        let chat = self.message_conversation(&next.message)?;
        let edit = Edit {
            row: Row::Handoff(next),
            expected: Some(input.clone()),
        };
        match self
            .objects
            .update(&chat, data(encode(RECOVER_HANDOFF, &edit)?, []))
        {
            Ok(_) => Ok(true),
            Err(ObjectError::AlreadyExists) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn project_version(&self, projection: VersionedProjection) -> Result<(), ObjectError> {
        let chat = self.message_conversation(&projection.handoff.message)?;
        self.edit(&chat, Row::Output(projection), None)
    }

    fn project_version_once(&self, projection: VersionedProjection) -> Result<bool, ObjectError> {
        let chat = self.message_conversation(&projection.handoff.message)?;
        let edit = data(encode(PROJECT_ONCE, &Row::Output(projection))?, []);
        match self.objects.update(&chat, edit) {
            Ok(_) => Ok(true),
            Err(ObjectError::AlreadyExists) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl ConversationOutputs for WebRecords {
    fn create_conversation(&self) -> Result<ObjectId, ObjectError> {
        Ok(self
            .objects
            .create(WebType::Conversation.name(), Row::Empty.record()?)?
            .id)
    }
    fn write_output(
        &self,
        previous: Option<&ObjectVersion>,
        output: TextOutput,
    ) -> Result<ObjectVersion, ObjectError> {
        let bytes = encode(OUTPUT, &OutputRecord::from(output))?;
        if let Some(old) = previous {
            WebType::Output.check(&old.id)?;
            let version = self
                .objects
                .update_if_version(&old.id, old.version, data(bytes, []))?;
            Ok(ObjectVersion {
                id: old.id.clone(),
                version,
            })
        } else {
            self.objects.create(WebType::Output.name(), data(bytes, []))
        }
    }
    fn read_output(&self, revision: &ObjectVersion) -> Result<TextOutput, ObjectError> {
        WebType::Output.check(&revision.id)?;
        let record = self.objects.retain_version(revision)?.read()?;
        Ok(decode::<OutputRecord>(OUTPUT, &record.data.bytes)?.into())
    }
}
