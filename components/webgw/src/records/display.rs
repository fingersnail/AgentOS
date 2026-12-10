use alloc::{format, string::String, vec, vec::Vec};
use iface_display::{
    Display, DisplayAsset, DisplayAssets, DisplayCalls, DisplayPackages, DisplayVersions, Displays,
    Interaction,
};
use iface_event::{Attribute, Event, EventError, MESSAGE_KIND};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, Value};
use iface_object::{ContentHash, ObjectError, ObjectId, ObjectVersion};

use super::{DisplayRecord, WebRecords, WebType, format::*, package};

impl WebRecords {
    pub(super) fn resolve_selection(
        &self,
        selected: Option<&ObjectVersion>,
    ) -> Result<Option<Display>, ObjectError> {
        match selected.map(|r| self.read_version(r)).transpose() {
            Err(ObjectError::NotFound) => Ok(None),
            result => result,
        }
    }
}

impl Displays for WebRecords {
    fn publish(
        &self,
        owner: &ObjectId,
        environment: &ObjectId,
        package: ContentHash,
        existing: Option<&ObjectId>,
    ) -> Result<Display, ObjectError> {
        let record = DisplayRecord {
            owner: owner.clone(),
            environment: environment.clone(),
            package: package.0,
        };
        let object = data(encode(DISPLAY, &record)?, [owner, environment]);
        let revision = match existing {
            Some(id) => {
                WebType::Display.check(id)?;
                ObjectVersion {
                    id: id.clone(),
                    version: self.objects.update(id, object)?,
                }
            }
            None => self.objects.create(WebType::Display.name(), object)?,
        };
        Ok(Display {
            revision,
            owner: record.owner,
            environment: record.environment,
            package,
        })
    }
    fn select(&self, chat: &ObjectId, revision: ObjectVersion) -> Result<(), ObjectError> {
        self.edit(chat, Row::Select(Some(revision)), None)
    }
    fn current(&self, chat: &ObjectId) -> Result<Option<Display>, ObjectError> {
        WebType::Conversation.check(chat)?;
        self.timelines.refresh(self.store.as_ref(), chat)?;
        let selected = self.timelines.inspect(chat, |c| c.selected.clone())?;
        self.resolve_selection(selected.as_ref())
    }
    fn interact(&self, input: Interaction) -> Result<(), ObjectError> {
        if input.operation.trim().is_empty() {
            return Err(ObjectError::InvalidData);
        }
        let display = self.read_version(&input.display)?;
        let event = Event {
            id: ObjectId::generate("event", self.entropy.as_ref())
                .map_err(|_| ObjectError::Exhausted)?,
            kind: MESSAGE_KIND.into(),
            source: display.revision.id,
            related: vec![display.owner],
            time_ns: self.clock.now_ns(),
            cause: None,
            attributes: vec![
                Attribute {
                    name: "topic".into(),
                    value: Value::Text("display.interaction".into()),
                },
                Attribute {
                    name: "operation".into(),
                    value: Value::Text(input.operation),
                },
                Attribute {
                    name: "version".into(),
                    value: Value::U64(display.revision.version),
                },
            ],
            content: input.content,
        };
        let candidates = self.events.publish(event).map_err(|e| match e {
            EventError::Duplicate => ObjectError::Conflict,
            EventError::Exhausted => ObjectError::Exhausted,
            _ => ObjectError::InvalidData,
        })?;
        if !candidates.is_empty() {
            (self.semantic_candidates)(candidates);
        }
        Ok(())
    }
}

impl DisplayVersions for WebRecords {
    fn read_version(&self, revision: &ObjectVersion) -> Result<Display, ObjectError> {
        WebType::Display.check(&revision.id)?;
        let obj = self.objects.retain_version(revision)?.read()?;
        let record: DisplayRecord = decode(DISPLAY, &obj.data.bytes)?;
        Ok(Display {
            revision: obj.revision,
            owner: record.owner,
            environment: record.environment,
            package: ContentHash(record.package),
        })
    }
    fn clear_selection(&self, chat: &ObjectId) -> Result<(), ObjectError> {
        self.edit(chat, Row::Select(None), None)
    }
}

impl DisplayAssets for WebRecords {
    fn asset(&self, revision: &ObjectVersion, path: &str) -> Result<DisplayAsset, ObjectError> {
        if revision.id.kind != WebType::Display.name() {
            return Err(ObjectError::NotFound);
        }
        let pin = self.objects.retain_version(revision)?;
        let display: DisplayRecord = decode(DISPLAY, &pin.read()?.data.bytes)?;
        package::read(&*self.store, ContentHash(display.package), path)
    }
}

impl DisplayPackages for WebRecords {
    fn pack(&self, assets: Vec<(String, DisplayAsset)>) -> Result<ContentHash, ObjectError> {
        package::pack(&*self.store, assets)
    }
}

impl DisplayCalls for WebRecords {
    fn invoke(
        &self,
        revision: &ObjectVersion,
        activity: &ObjectId,
        call: Call,
    ) -> Result<CallOutcome, CallError> {
        let display = self
            .read_version(revision)
            .map_err(|e| CallError::Failed(format!("display: {e:?}")))?;
        let slot = self
            .environments
            .find(&display.environment, &call.name)
            .map_err(|_| CallError::UnknownInterface)?;
        let caller = CallContext {
            agent: display.owner,
            activity: activity.clone(),
        };
        self.environments
            .invoke(&caller, &display.environment, slot, call.arguments)
    }
}
