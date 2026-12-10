use crate::{Host, RuntimeError};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use iface_event::Subscription;
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectVersion, Reference, ReferenceKind,
    TypeProvider, Version,
};
use iface_platform::Locked;

pub const AGENT_KIND: &str = "agent";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentSpec {
    pub program: ObjectVersion,
    pub context: ObjectId,
    pub environment: ObjectId,
    pub private: Vec<ObjectId>,
}

struct StoredSpec<'a> {
    version: Version,
    program: &'a ObjectId,
    context: &'a ObjectId,
    environment: &'a ObjectId,
    private: &'a [Reference],
}

impl AgentSpec {
    // Format 0 stores a one-byte tag and an eight-byte little-endian program version. The first three
    // ordinary references identify the program, context and environment. Strong references participate in cascading deletion.
    pub(super) fn encode(self) -> ObjectData {
        let mut bytes = vec![0];
        bytes.extend(self.program.version.to_le_bytes());
        let references = [self.program.id, self.context, self.environment]
            .into_iter()
            .map(|target| Reference {
                target,
                kind: ReferenceKind::Ordinary,
            })
            .chain(self.private.into_iter().map(|target| Reference {
                target,
                kind: ReferenceKind::Strong,
            }))
            .collect();
        ObjectData { bytes, references }
    }
    // A fork owns its new context and environment. Version zero creations
    // keep their original independent lifetimes.
    pub(super) fn encode_fork(self) -> ObjectData {
        let mut data = self.encode();
        data.bytes[0] = 1;
        data.references[1].kind = ReferenceKind::Strong;
        data.references[2].kind = ReferenceKind::Strong;
        data
    }

    pub(super) fn context(data: &ObjectData) -> Result<&ObjectId, ObjectError> {
        Ok(StoredSpec::read(data)?.context)
    }

    pub(super) fn matches_wake(
        data: &ObjectData,
        start: &iface_activity::Start,
        context: &ObjectId,
    ) -> bool {
        StoredSpec::read(data).is_ok_and(|spec| {
            spec.program == &start.program.id
                && spec.version == start.program.version
                && spec.environment == &start.environment
                && spec.context == context
        })
    }

    pub(super) fn decode(data: &ObjectData) -> Result<Self, ObjectError> {
        let spec = StoredSpec::read(data)?;
        Ok(Self {
            program: ObjectVersion {
                id: spec.program.clone(),
                version: spec.version,
            },
            context: spec.context.clone(),
            environment: spec.environment.clone(),
            private: spec.private.iter().map(|r| r.target.clone()).collect(),
        })
    }
}

impl<'a> StoredSpec<'a> {
    fn read(data: &'a ObjectData) -> Result<Self, ObjectError> {
        let [format @ (0 | 1), version @ ..] = data.bytes.as_slice() else {
            return Err(ObjectError::InvalidData);
        };
        let version = u64::from_le_bytes(version.try_into().map_err(|_| ObjectError::InvalidData)?);
        let [program, context, environment, private @ ..] = data.references.as_slice() else {
            return Err(ObjectError::InvalidData);
        };
        if version == 0
            || program.kind != ReferenceKind::Ordinary
            || [context, environment].iter().any(|r| {
                r.kind
                    != if *format == 0 {
                        ReferenceKind::Ordinary
                    } else {
                        ReferenceKind::Strong
                    }
            })
            || private.iter().any(|r| r.kind != ReferenceKind::Strong)
        {
            return Err(ObjectError::InvalidData);
        }
        Ok(Self {
            version,
            program: &program.target,
            context: &context.target,
            environment: &environment.target,
            private,
        })
    }
}

/// Object API operations and cascading deletion use the same type-provider entry point for subscriptions.
pub(super) struct AgentType {
    pub graph: Option<Arc<dyn iface_event::AgentSubscriptions>>,
    pub storage: Box<dyn TypeProvider>,
    pub host: Arc<Host>,
    pub cleanup_pager: bool,
}

impl AgentType {
    // Object creation is already committed. A failed opportunistic eviction
    // leaves the warm revision readable; explicit hibernation can retry it.
    fn notify_idle(&self, owner: &ObjectId) {
        if self
            .host
            .swap_enabled
            .load(core::sync::atomic::Ordering::Relaxed)
            && let Some(pager) = &self.host.idle_pager
            && self
                .host
                .owner(owner)
                .with(|s| !s.warm.contains_key(owner) && s.turns.for_owner(owner).frames == 0)
        {
            let _ = pager.park_identity(owner);
        }
    }
    fn validate(&self, data: &ObjectData) -> Result<AgentSpec, ObjectError> {
        let spec = AgentSpec::decode(data)?;
        self.host
            .program(&spec.program)
            .map_err(|_| ObjectError::InvalidData)?;
        Ok(spec)
    }
    pub fn subscribe(&self, owner: &ObjectId) -> Result<ObjectId, RuntimeError> {
        let sub = self.host.id("subscription")?;
        self.host
            .events
            .subscribe(Subscription::messages_to(sub.clone(), owner.clone()))?;
        Ok(sub)
    }
}

impl TypeProvider for AgentType {
    fn independent_mutations(&self) -> bool {
        true
    }
    fn kind(&self) -> &str {
        AGENT_KIND
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        self.validate(&data)?;
        let sub = self.subscribe(id).map_err(|_| ObjectError::Exhausted)?;
        match self.storage.create(id, data) {
            Ok(version) => {
                if let Some(g) = &self.graph {
                    g.register_owner(id.random, true);
                }
                self.host.owner(id).with(|s| s.live.insert(id));
                self.notify_idle(id);
                Ok(version)
            }
            Err(err) => {
                if self.host.events.unsubscribe(&sub).is_err() {
                    self.host.defer(|s| s.retired.push_back(id.clone()));
                }
                Err(err)
            }
        }
    }
    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        self.storage.current_version(id)
    }

    fn read(&self, id: &ObjectId, version: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        self.storage.read(id, version)
    }
    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        let spec = self.validate(&data)?;
        self.host.owner(id).with(|s| {
            s.invalidate_prepared(id);
            s.direct.remove(id);
        });
        let version = self.storage.update(id, data)?;
        self.host.owner(id).with(|s| {
            s.invalidate_prepared(id);
            s.direct.remove(id);
            if let Some(row) = s.warm.get_mut(id) {
                row.context = spec.context;
            }
        });
        self.notify_idle(id);
        Ok(version)
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.host.owner(id).with(|s| s.invalidate_prepared(id));
        self.storage.delete(id)?;
        if let Some(g) = &self.graph {
            g.register_owner(id.random, false);
        }
        if self.host.events.retire_owner(id).is_err() {
            self.host.defer(|s| s.retired.push_back(id.clone()));
        }
        let (image, cancelled, parked) = self.host.owner(id).with(|s| {
            s.live.remove(id);
            s.direct.remove(id);
            let image = s.remove_warm(id).is_some();
            s.turns.forget(id.random);
            s.starting.retain(|frame| &frame.owner != id);
            s.trim_idle_starts();
            let mut cancelled = Vec::new();
            s.frames.retain(|activity, frame| {
                if &frame.owner != id {
                    return true;
                }
                cancelled.push(activity.clone());
                false
            });
            (image, cancelled, s.parked_wakes.remove(id))
        });
        if let Some(receipt) = parked {
            self.host.deliveries.finish(receipt, false, || false);
        }
        if image || !cancelled.is_empty() || self.cleanup_pager {
            self.host.defer(|s| {
                if self.cleanup_pager {
                    s.deleted_images.insert(id.clone());
                }
                s.cancel.extend(cancelled);
            });
        }
        self.host.state.with(|s| {
            if !s.resource_releases.is_empty() {
                s.retired_resource_owners.push_back(id.clone());
                self.host.cleanup_pending.store(true, core::sync::atomic::Ordering::Release);
            }
        });
        self.host.deliveries.forget(id);
        Ok(())
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        self.storage.list()
    }
}
