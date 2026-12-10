use super::{EventBus, EventState};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use iface_event::{Delivery, EventError, Filter, ObjectScope, Subscription};
use iface_kernel::Value;
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectRecord, ObjectStore, ObjectVersion, Reference,
    ReferenceKind, TypeProvider, Version,
};
use iface_platform::Locked;

const KIND: &str = "subscription";
const FORMAT: &[u8] = b"AOSSUB01";

/// Data accepted by Objects::create("subscription", ..). The object manager
/// supplies the identity. Owner and filter operands have ordinary lifetimes.
pub fn encode(sub: &Subscription) -> Result<ObjectData, ObjectError> {
    let mut references = vec![Reference {
        target: sub.owner.clone(),
        kind: ReferenceKind::Ordinary,
    }];
    let scope = match &sub.filter.scope {
        ObjectScope::Any => None,
        ObjectScope::Source(id) | ObjectScope::Related(id) => Some(id),
    };
    for id in scope
        .into_iter()
        .chain(sub.filter.attributes.iter().filter_map(|a| match &a.value {
            Value::Object(id) => Some(id),
            _ => None,
        }))
    {
        references.push(Reference {
            target: id.clone(),
            kind: ReferenceKind::Ordinary,
        });
    }
    let bytes = postcard::to_extend(&(&sub.filter, sub.delivery, sub.coalesce), FORMAT.to_vec())
        .map_err(|_| ObjectError::InvalidData)?;
    Ok(ObjectData { bytes, references })
}

fn decode(id: &ObjectId, data: &ObjectData) -> Result<Subscription, ObjectError> {
    if id.kind != KIND {
        return Err(ObjectError::UnknownType);
    }
    let owner = data
        .references
        .first()
        .ok_or(ObjectError::InvalidData)?
        .target
        .clone();
    let bytes = data
        .bytes
        .strip_prefix(FORMAT)
        .ok_or(ObjectError::InvalidData)?;
    let ((filter, delivery, coalesce), rest): ((Filter, Delivery, bool), _) =
        postcard::take_from_bytes(bytes).map_err(|_| ObjectError::InvalidData)?;
    let sub = Subscription {
        id: id.clone(),
        owner,
        filter,
        delivery,
        coalesce,
    };
    if !rest.is_empty() || encode(&sub)?.references != data.references {
        return Err(ObjectError::InvalidData);
    }
    Ok(sub)
}

// The current revision is the route itself. Only a superseded revision needs
// a separate representation. Default message routes contain just their owner.
#[derive(Clone)]
pub(super) enum Previous {
    MessagesTo(Arc<ObjectId>),
    Data(Arc<ObjectData>),
}

impl Previous {
    fn capture(member: &super::Member) -> Result<Self, ObjectError> {
        if member.delivery == Delivery::Wake
            && !member.coalesce
            && member.filter.kind.as_deref() == Some(iface_event::MESSAGE_KIND)
            && member.filter.attributes.is_empty()
            && member.filter.semantic.is_none()
            && matches!(&member.filter.scope, ObjectScope::Related(owner) if owner == member.owner.as_ref())
        {
            Ok(Self::MessagesTo(member.owner.clone()))
        } else {
            Ok(Self::Data(Arc::new(encode(&member.subscription())?)))
        }
    }

    fn data(self, id: &ObjectId) -> Result<ObjectData, ObjectError> {
        match self {
            Self::MessagesTo(owner) => {
                encode(&Subscription::messages_to(id.clone(), (*owner).clone()))
            }
            Self::Data(data) => Ok(Arc::unwrap_or_clone(data)),
        }
    }
}

pub(super) enum History {
    Recent {
        current: Version,
        previous: Previous,
    },
    All(Vec<Previous>),
}

impl History {
    fn current(&self) -> Version {
        match self {
            Self::Recent { current, .. } => *current,
            Self::All(prior) => prior.len() as Version + 1,
        }
    }

    fn get(&self, version: Version) -> Option<&Previous> {
        match self {
            Self::Recent { current, previous } => (version == current - 1).then_some(previous),
            Self::All(prior) => prior.get(usize::try_from(version.checked_sub(1)?).ok()?),
        }
    }
}

impl EventState {
    /// The object-type interface exposes the live routing index. The index and any
    /// revisions requested by callers share the lifetime of the boot.
    pub fn volatile_with_delivery(
        limit: usize,
        _store: Arc<dyn ObjectStore>,
        indexed: bool,
        coalescing: bool,
    ) -> Self {
        Self::new(limit)
            .with_delivery(indexed, coalescing)
            .with_subscription_history(false)
    }

    pub fn with_subscription_history(mut self, collect: bool) -> Self {
        self.collect_subscriptions = Some(collect);
        self
    }

    pub(super) fn version(&self, id: &super::SubscriptionId) -> Version {
        self.previous.get(id).map_or(1, History::current)
    }
}

struct SubscriptionType<L> {
    bus: Arc<EventBus<L>>,
}
impl<L: Locked<EventState> + Send + Sync + 'static> EventBus<L> {
    pub fn provider(self: &Arc<Self>) -> Result<Box<dyn TypeProvider>, ObjectError> {
        if !self.state.with(|s| s.collect_subscriptions.is_some()) {
            return Err(ObjectError::Unsupported);
        }
        Ok(Box::new(SubscriptionType { bus: self.clone() }))
    }
}
fn object_error(e: EventError) -> ObjectError {
    match e {
        EventError::Duplicate => ObjectError::AlreadyExists,
        EventError::UnknownSubscription => ObjectError::NotFound,
        _ => ObjectError::Storage,
    }
}
impl<L: Locked<EventState> + Send + Sync> TypeProvider for SubscriptionType<L> {
    fn independent_mutations(&self) -> bool {
        true
    }
    fn reports_changes(&self) -> bool {
        self.bus.state.with(|s| s.changes.is_some())
    }
    fn kind(&self) -> &str {
        KIND
    }
    fn create(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        let sub = decode(id, &data)?;
        self.bus.add_subscription(sub).map_err(object_error)
    }
    fn current_version(&self, id: &ObjectId) -> Result<Version, ObjectError> {
        let key = super::SubscriptionId::from(id);
        self.bus.state.with(|s| {
            s.subscriptions
                .get(&key)
                .map(|_| s.version(&key))
                .ok_or(ObjectError::NotFound)
        })
    }

    fn read(&self, id: &ObjectId, requested: Option<Version>) -> Result<ObjectRecord, ObjectError> {
        let key = super::SubscriptionId::from(id);
        let (version, data) = self.bus.state.with(|s| {
            let route = s.subscriptions.get(&key).ok_or(ObjectError::NotFound)?;
            let current = s.version(&key);
            let v = requested.unwrap_or(current);
            if v == current {
                return Ok((v, Ok(route.clone())));
            }
            let old = s
                .previous
                .get(&key)
                .and_then(|history| history.get(v))
                .cloned()
                .ok_or(ObjectError::NotFound)?;
            Ok((v, Err(old)))
        })?;
        let data = match data {
            Ok(route) => encode(&route.subscription())?,
            Err(old) => old.data(id)?,
        };
        Ok(ObjectRecord {
            revision: ObjectVersion {
                id: id.clone(),
                version,
            },
            data,
        })
    }

    fn update(&self, id: &ObjectId, data: ObjectData) -> Result<Version, ObjectError> {
        let sub = decode(id, &data)?;
        let key = super::SubscriptionId::from(id);
        let turn = self.bus.subscription_turn();
        let old = self
            .bus
            .state
            .with(|s| s.subscriptions.get(&key).cloned())
            .ok_or(ObjectError::NotFound)?;
        let previous = Previous::capture(&old)?;
        self.bus.install_subscription(turn, |s| {
            let version = s
                .version(&key)
                .checked_add(1)
                .ok_or(ObjectError::Exhausted)?;
            s.forget_subscription(id).map_err(object_error)?;
            if s.collect_subscriptions == Some(true) {
                s.previous.insert(
                    key,
                    History::Recent {
                        current: version,
                        previous,
                    },
                );
            } else {
                let History::All(history) = s
                    .previous
                    .entry(key)
                    .or_insert_with(|| History::All(Vec::new()))
                else {
                    unreachable!("subscription retention is fixed at boot");
                };
                history.push(previous);
            }
            s.committed(iface_object::ChangeKind::Updated, id, version, &sub.owner);
            s.index_subscription(sub);
            Ok(version)
        })
    }
    fn delete(&self, id: &ObjectId) -> Result<(), ObjectError> {
        self.bus.delete_subscription(id).map_err(object_error)
    }
    fn list(&self) -> Result<Vec<ObjectVersion>, ObjectError> {
        Ok(self.bus.state.with(|s| {
            s.subscriptions
                .iter()
                .map(|route| ObjectVersion {
                    id: route.id.object_id(),
                    version: s.version(&route.id),
                })
                .collect()
        }))
    }
}
