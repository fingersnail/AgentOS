//! Keep the input that created each child, flow or environment. A later wake
//! can report against that input even after another assignment has arrived.
use crate::err;
use alloc::{format, string::String};
use iface_activity::Activities;
use iface_event::{Cause, Event};
use iface_kernel::Value;
use iface_object::{ObjectError, ObjectId, ObjectStore};

fn key(source: &ObjectId) -> ObjectId {
    ObjectId {
        kind: format!("web-work-{}", source.kind).into(),
        random: source.random,
    }
}

pub(super) fn bind(
    store: &dyn ObjectStore,
    source: &ObjectId,
    input: &ObjectId,
) -> Result<(), String> {
    let id = key(source);
    match store.read(&id, None) {
        Ok(record)
            if &serde_json::from_slice::<ObjectId>(&record.data.bytes).map_err(err)? == input =>
        {
            Ok(())
        }
        Ok(_) | Err(ObjectError::NotFound) => crate::persist::save(store, &id, input, &[input]),
        Err(e) => Err(err(e)),
    }
}

pub(super) fn unbind(store: &dyn ObjectStore, source: &ObjectId) -> Result<(), String> {
    match store.delete(&key(source)) {
        Ok(()) | Err(ObjectError::NotFound) => Ok(()),
        Err(error) => Err(err(error)),
    }
}

pub fn created(
    store: &dyn ObjectStore,
    activities: &dyn Activities,
    input: Option<&ObjectId>,
    name: &str,
    values: &[Value],
) -> Result<(), String> {
    if matches!(
        name,
        "env.create" | "stream.create" | "stream.start" | "linux.run"
    ) && let [Value::Object(resource)] = values
    {
        if let Some(input) = input {
            bind(store, resource, input)?;
        }
        if matches!(name, "stream.start" | "linux.run") {
            activities.delegate_to_executor(resource);
        }
    }
    Ok(())
}

pub(super) fn lookup(
    store: &dyn ObjectStore,
    source: &ObjectId,
) -> Result<Option<ObjectId>, String> {
    match store.read(&key(source), None) {
        Ok(r) => serde_json::from_slice(&r.data.bytes).map(Some).map_err(err),
        Err(ObjectError::NotFound) => Ok(None),
        Err(e) => Err(err(e)),
    }
}

pub fn for_event(
    store: &dyn ObjectStore,
    event: &Event,
) -> Result<Option<ObjectId>, String> {
    if let Some(Cause::Activity(child)) = &event.cause
        && let Some(input) = lookup(store, child)?
    {
        return Ok(Some(input));
    }
    lookup(store, &event.source)
}
