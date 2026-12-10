use super::{EventBus, EventState};
use iface_event::{Delivery, Event, Filter, ObjectScope, Subscription};
use iface_kernel::Value;
use iface_object::ObjectId;
use iface_platform::Locked;
use std::{sync::Mutex, vec};

pub struct HostLock<T = EventState>(Mutex<T>);
impl<T> Locked<T> for HostLock<T> {
    fn try_with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        Some(f(&mut *self.0.try_lock().ok()?))
    }
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

pub fn bus(limit: usize) -> EventBus<HostLock> {
    configured_bus(limit, true, true)
}
pub fn configured_bus(limit: usize, index: bool, merge: bool) -> EventBus<HostLock> {
    EventBus::new(HostLock(Mutex::new(
        EventState::new(limit).with_delivery(index, merge),
    )))
    .with_delivery_partitions(|p| HostLock(Mutex::new(p)))
}
pub fn automatic_bus(limit: usize) -> EventBus<HostLock> {
    EventBus::new(HostLock(Mutex::new(
        EventState::new(limit).with_automatic_semantics(),
    )))
    .with_delivery_partitions(|p| HostLock(Mutex::new(p)))
}
pub fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}

pub fn event(n: u128, kind: &str, source: &ObjectId) -> Event {
    Event {
        id: id("event", n),
        kind: kind.into(),
        source: source.clone(),
        related: vec![],
        time_ns: 100,
        cause: None,
        attributes: vec![],
        content: Value::Unit,
    }
}

pub fn sub(n: u128, owner: &ObjectId, mode: Delivery) -> Subscription {
    Subscription {
        id: id("subscription", n),
        owner: owner.clone(),
        filter: Filter {
            kind: Some("change".into()),
            scope: ObjectScope::Any,
            attributes: vec![],
            semantic: None,
        },
        delivery: mode,
        coalesce: false,
    }
}
