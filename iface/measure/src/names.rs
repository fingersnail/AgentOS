//! Registered object and measurement type names outlive every CPU ring.
//! New names are installed during registration. Readers only traverse published links.
use alloc::boxed::Box;
use spin::Once;

struct Name {
    text: Box<str>,
    next: Once<Box<Name>>,
}

static BUCKETS: [Once<Box<Name>>; 256] = [const { Once::new() }; 256];

fn builtin(text: &str) -> Option<&'static str> {
    Some(match text {
        "activity" => "activity",
        "agent" => "agent",
        "event" => "event",
        "environment" => "environment",
        "subscription" => "subscription",
        "semantic-batch" => "semantic-batch",
        _ => return None,
    })
}

fn bucket(text: &str) -> &'static Once<Box<Name>> {
    let hash = text
        .bytes()
        .fold(0u8, |hash, byte| hash.wrapping_mul(31).wrapping_add(byte));
    &BUCKETS[usize::from(hash)]
}

/// Intern the complete string once even when two registries install it concurrently.
pub fn register(text: &str) -> &'static str {
    if let Some(kind) = builtin(text) {
        return kind;
    }
    let mut slot = bucket(text);
    loop {
        let name = slot.call_once(|| {
            Box::new(Name {
                text: text.into(),
                next: Once::new(),
            })
        });
        if name.text.as_ref() == text {
            return &name.text;
        }
        slot = &name.next;
    }
}

/// Read-only lookup for an already installed name. No allocation or synchronization
/// with another producer is required to follow a published link.
pub fn registered(text: &str) -> Option<&'static str> {
    if let Some(kind) = builtin(text) {
        return Some(kind);
    }
    let mut slot = bucket(text);
    loop {
        let name = slot.get()?;
        if name.text.as_ref() == text {
            return Some(&name.text);
        }
        slot = &name.next;
    }
}
