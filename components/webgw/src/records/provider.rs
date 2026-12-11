use alloc::{sync::Arc, vec::Vec};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion, TypeProvider,
    Version, VersionHandle,
};

use super::{DisplayRecord, OutputRecord, WebType, format::*, package};

pub(super) struct Provider {
    pub kind: WebType,
    pub timelines: Arc<super::Timelines>,
    pub store: Arc<dyn ObjectStore>,
}

enum Append {
    Edit,
    ProjectOnce,
    RecoverHandoff,
}

impl Row {
    /// A handoff names live objects by identity. Its immutable history is the
    /// conversation row itself. Originals and projections also name revisions.
    pub(super) fn pin_references(
        &self,
        store: &dyn ObjectStore,
    ) -> Result<Vec<VersionHandle>, ObjectError> {
        let mut pins = Vec::new();
        let mut pin = |kind: WebType, revision: &ObjectVersion| {
            kind.check(&revision.id)?;
            let handle = store.retain_version(revision)?;
            pins.push(handle.clone());
            Ok::<_, ObjectError>(handle)
        };
        match self {
            Row::Original { message, .. } => {
                // Attachments are immutable and the original references them by ID.
                // Their current bytes stay available until explicit deletion.
                pin(WebType::Message, message)?;
            }
            Row::Output(p) => {
                let record = pin(WebType::Output, &p.content)?.read()?;
                for link in decode::<OutputRecord>(OUTPUT, &record.data.bytes)?.displays {
                    pin(WebType::Display, &link.revision)?;
                }
            }
            Row::Select(Some(display)) => {
                pin(WebType::Display, display)?;
            }
            Row::Empty | Row::Handoff(_) | Row::Select(None) => {}
        }
        Ok(pins)
    }
}

impl Provider {
    fn object(
        &self,
        kind: WebType,
        id: &ObjectId,
        version: Option<Version>,
    ) -> Result<ObjectRecord, ObjectError> {
        kind.check(id)?;
        match version {
            Some(version) => self
                .store
                .retain_version(&ObjectVersion {
                    id: id.clone(),
                    version,
                })?
                .read(),
            None => self.store.read(id, None),
        }
    }

    fn content(&self, bytes: Vec<u8>) -> Result<ObjectData, ObjectError> {
        match self.kind {
            WebType::Conversation => {
                let root: Row = decode(CHAT, &bytes)?;
                if !matches!(root, Row::Empty) {
                    return Err(ObjectError::InvalidData);
                }
                root.record()
            }
            WebType::Message => {
                let original = Original::read(&bytes)?;
                self.object(WebType::Conversation, &original.conversation, None)?;
                if !iface_display::valid_workspace_paths(original.files.iter().map(|f| (f.path.as_str(), f.kind(), f.mode)))
                {
                    return Err(ObjectError::InvalidData);
                }
                for revision in original.files.iter().filter_map(|f| f.object.as_ref()) {
                    WebType::Attachment.check(&revision.id)?;
                    self.store.retain_version(revision)?;
                }
                Ok(data(
                    bytes,
                    core::iter::once(&original.conversation)
                        .chain(original.files.iter().filter_map(|f| f.object.as_ref().map(|r| &r.id))),
                ))
            }
            WebType::Input => {
                let input: iface_display::HandoffInput =
                    serde_json::from_slice(&bytes).map_err(|_| ObjectError::InvalidData)?;
                Ok(data(
                    bytes,
                    [&input.message, &input.recipient]
                        .into_iter()
                        .chain(input.environment.as_ref())
                        .chain(&input.subscriptions),
                ))
            }
            WebType::Attachment => Ok(data(bytes, [])),
            WebType::Output => {
                let output: OutputRecord = decode(OUTPUT, &bytes)?;
                for link in &output.displays {
                    self.object(
                        WebType::Display,
                        &link.revision.id,
                        Some(link.revision.version),
                    )?;
                }
                Ok(data(bytes, output.displays.iter().map(|d| &d.revision.id)))
            }
            WebType::Display => {
                let display: DisplayRecord = decode(DISPLAY, &bytes)?;
                package::check_complete(&*self.store, iface_object::ContentHash(display.package))?;
                Ok(data(bytes, [&display.owner, &display.environment]))
            }
        }
    }

    /// Manager serializes provider updates, including those to other chats.
    /// Check input ownership and commit the row within that admission.
    fn append(
        &self,
        chat: &ObjectId,
        edit: Edit,
        operation: Append,
    ) -> Result<Version, ObjectError> {
        self.timelines.refresh(self.store.as_ref(), chat)?;
        let head = self.timelines.inspect(chat, |c| c.head)?;
        match &edit.row {
            Row::Empty => return Err(ObjectError::InvalidData),
            Row::Original { message, text } => {
                let original = Original::read(
                    &self
                        .object(WebType::Message, &message.id, Some(message.version))?
                        .data
                        .bytes,
                )?;
                if &original.conversation != chat || &original.text != text {
                    return Err(ObjectError::InvalidData);
                }
                if self
                    .timelines
                    .inspect(chat, |c| c.originals.includes(message))?
                {
                    return Ok(head);
                }
            }
            Row::Handoff(link) => {
                let (exists, current, replied) = self.timelines.inspect(chat, |c| {
                    let current = c.active.get(&link.message);
                    (
                        c.originals.row(&link.message).is_some(),
                        current.cloned(),
                        current.is_some_and(|h| c.replied.contains(&h.input)),
                    )
                })?;
                if !exists {
                    return Err(ObjectError::NotFound);
                }
                if current.as_ref() == Some(link) {
                    return Ok(head);
                }
                let matches_input =
                    current.as_ref().map(|h| &h.input) == edit.expected.as_ref();
                if matches!(operation, Append::RecoverHandoff) && (!matches_input || replied) {
                    return Err(ObjectError::AlreadyExists);
                }
                if !matches_input || self.timelines.input(&link.input).is_some() {
                    return Err(ObjectError::Conflict);
                }
            }
            Row::Output(p) => {
                let (old, active) = self.timelines.inspect(chat, |c| {
                    (
                        c.output(p),
                        c.active.get(&p.handoff.message) == Some(&p.handoff),
                    )
                })?;
                if let Some(old) = old {
                    if &old != p {
                        return Err(ObjectError::Conflict);
                    }
                    return if matches!(operation, Append::ProjectOnce) {
                        Err(ObjectError::AlreadyExists)
                    } else {
                        Ok(head)
                    };
                }
                if !active {
                    return Err(ObjectError::Conflict);
                }
            }
            Row::Select(display) => {
                if self.timelines.inspect(chat, |c| {
                    c.selected.as_ref() == display.as_ref()
                })? {
                    if let Some(revision) = display {
                        self.store.latest_version(&revision.id)?;
                    }
                    return Ok(head);
                }
            }
        }
        let pins = edit.row.pin_references(&*self.store)?;
        let version = self.store.write(chat, edit.row.record()?)?;
        self.publish(chat, version, edit.row, pins)?;
        Ok(version)
    }

    fn publish(
        &self,
        id: &ObjectId,
        version: Version,
        row: Row,
        mut pins: Vec<VersionHandle>,
    ) -> Result<(), ObjectError> {
        pins.push(self.store.retain_version(&ObjectVersion {
            id: id.clone(),
            version,
        })?);
        self.timelines.apply(id, version, row, pins);
        Ok(())
    }
}

impl TypeProvider for Provider {
    fn read_only_pages(
        &self,
        revision: &ObjectVersion,
    ) -> Result<iface_object::RegionPages, ObjectError> {
        if self.kind != WebType::Attachment {
            return Err(ObjectError::Unsupported);
        }
        self.kind.check(&revision.id)?;
        self.store.read_pages(revision).map(|record| record.pages)
    }

    fn kind(&self) -> &str {
        self.kind.name()
    }

    fn create(&self, id: &ObjectId, input: ObjectData) -> Result<Version, ObjectError> {
        self.kind.check(id)?;
        self.store.ensure_absent(id)?;
        let data = self.content(input.bytes)?;
        let version = if self.kind == WebType::Attachment {
            self.store.write_region(id, data)?
        } else {
            self.store.write(id, data)?
        };
        if self.kind == WebType::Conversation {
            self.publish(id, version, Row::Empty, Vec::new())?;
        }
        Ok(version)
    }

    fn update(&self, id: &ObjectId, input: ObjectData) -> Result<Version, ObjectError> {
        self.kind.check(id)?;
        if self.kind == WebType::Conversation {
            if input.bytes.starts_with(PROJECT_ONCE) {
                let row = decode(PROJECT_ONCE, &input.bytes)?;
                if !matches!(row, Row::Output(_)) {
                    return Err(ObjectError::InvalidData);
                }
                return self.append(
                    id,
                    Edit {
                        row,
                        expected: None,
                    },
                    Append::ProjectOnce,
                );
            }
            if input.bytes.starts_with(RECOVER_HANDOFF) {
                let edit: Edit = decode(RECOVER_HANDOFF, &input.bytes)?;
                if edit.expected.is_none() || !matches!(edit.row, Row::Handoff(_)) {
                    return Err(ObjectError::InvalidData);
                }
                return self.append(id, edit, Append::RecoverHandoff);
            }
            return self.append(id, decode(EDIT, &input.bytes)?, Append::Edit);
        }
        let old = self.store.read(id, None)?;
        if matches!(
            self.kind,
            WebType::Message | WebType::Attachment | WebType::Input
        ) {
            return Err(ObjectError::Conflict);
        }
        if self.kind == WebType::Display {
            let before: DisplayRecord = decode(DISPLAY, &old.data.bytes)?;
            let after: DisplayRecord = decode(DISPLAY, &input.bytes)?;
            if before.owner != after.owner {
                return Err(ObjectError::Conflict);
            }
        }
        self.store.write(id, self.content(input.bytes)?)
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.object(self.kind, id, version)
    }
    fn retain_version(&self, revision: &ObjectVersion) -> Result<VersionHandle, ObjectError> {
        self.kind.check(&revision.id)?;
        if let Some(pin) = self.timelines.retained(revision) {
            // An explicit deletion hides the object even from conversation replay.
            self.store.latest_version(&revision.id)?;
            return Ok(pin);
        }
        self.store.retain_version(revision)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.kind.check(id)?;
        self.store.delete(id)?;
        if self.kind == WebType::Conversation {
            self.timelines.remove(id);
        }
        Ok(())
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.store.list(self.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iface_display::ConversationOutputs;

    #[test]
    fn workspace_page_writers_can_copy_an_uploaded_revision() {
        use alloc::collections::{BTreeMap, BTreeSet};
        use core::sync::atomic::Ordering;
        use iface_object::{AtomicPageAdmission, RegionPages};

        let records = crate::records::tests::mounted_records();
        let source = records.objects.create(WebType::Attachment.name(), ObjectData {
            bytes: b"original".to_vec(), references: Vec::new(),
        }).unwrap();
        for atomic in [false, true] {
            let file = iface_environment::Region::from_revision(records.objects.as_ref(), &source, 8).unwrap();
            let pin = records.environments.mapping_pin(&file.object).unwrap();
            if atomic {
                let AtomicPageAdmission::Granted(step) = records.objects.clone()
                    .begin_atomic_pages(core::slice::from_ref(&pin), None).unwrap()
                else { panic!("fresh workspace is already in use") };
                step.with_operands(&mut |words| {
                    let previous = words[0].writable().unwrap()[0].swap(u64::from_le_bytes(*b"modified"), Ordering::SeqCst);
                    assert_eq!(previous.to_le_bytes(), *b"original");
                });
                step.publish(&[BTreeSet::from([0])]).unwrap();
            } else {
                let mut lease = records.objects.clone().borrow_pages(&pin).unwrap();
                assert_eq!(lease.view().to_bytes(), b"original");
                let page = RegionPages::page_from_bytes(b"modified").unwrap();
                lease.commit(&BTreeMap::from([(0, page)])).unwrap();
            }
            let mut bytes = [0; 8];
            records.environments.read_resolved_region(&file, 0, &mut bytes).unwrap();
            assert_eq!(&bytes, b"modified");
            assert_eq!(records.objects.region_pages(&source).unwrap().to_bytes(), b"original");
        }
    }

    #[test]
    fn attachments_share_read_only_pages_across_distinct_live_revisions() {
        let records = crate::records::tests::mounted_records();
        let body = alloc::vec![0x42; 64 * 1024 + 3];
        let create = || records.objects.create(WebType::Attachment.name(), ObjectData {
            bytes: body.clone(),
            references: Vec::new(),
        }).unwrap();
        let first = create();
        let second = create();
        assert_ne!(first.id, second.id);
        let left = records.objects.region_pages(&first).unwrap();
        let right = records.objects.region_pages(&second).unwrap();
        assert!(Arc::ptr_eq(left.page(0).unwrap(), right.page(0).unwrap()));
        let workspace = iface_environment::Region::from_revision(
            records.objects.as_ref(), &first, body.len() as u64,
        ).unwrap();
        records.environments.write_resolved_region(&workspace, 0, b"!").unwrap();
        let mut changed = [0];
        records.environments.read_resolved_region(&workspace, 0, &mut changed).unwrap();
        assert_eq!(&changed, b"!");
        assert_eq!(right.to_bytes(), body);
        let pin = iface_object::BytePin { target: first.clone(), source: first.clone(), write: true };
        assert!(matches!(records.objects.clone().borrow_pages(&pin), Err(ObjectError::Unsupported)));
        let absent = ObjectVersion { id: first.id.clone(), version: first.version + 1 };
        assert!(matches!(records.objects.region_pages(&absent), Err(ObjectError::NotFound)));
        records.objects.delete(&first.id).unwrap();
        assert!(matches!(records.objects.region_pages(&first), Err(ObjectError::NotFound)));
        assert_eq!(left.to_bytes(), body);
        assert_eq!(records.objects.region_pages(&second).unwrap().to_bytes(), body);
        let chat = records.create_conversation().unwrap();
        let revision = ObjectVersion { version: records.objects.current_version(&chat).unwrap(), id: chat };
        assert!(matches!(records.objects.region_pages(&revision), Err(ObjectError::Unsupported)));
    }
    #[test]
    fn attachment_retains_the_uploaded_buffer() {
        let records = crate::records::tests::mounted_records();
        let provider = Provider {
            kind: WebType::Attachment,
            store: records.store.clone(),
            timelines: records.timelines.clone(),
        };
        let original = alloc::vec![0xa5; 1024 * 1024];
        let address = original.as_ptr();
        let data = provider.content(original).unwrap();
        assert_eq!(data.bytes.as_ptr(), address);
        assert_eq!(data.bytes.len(), 1024 * 1024);
        assert!(data.references.is_empty());
    }
}
