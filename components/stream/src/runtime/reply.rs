use super::FinalFrame;
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use iface_activity::{Activities, WaitCondition};
use iface_environment::{ValueType, stream_reply_id};
use iface_kernel::{CallError, Value};
use iface_object::ObjectId;
use spin::Once;

/// The scheduler owns the published frame for exactly the life of its record.
#[derive(Default)]
pub(super) struct StreamAttachment {
    pub(super) final_frame: Once<FinalFrame>,
    pub(super) external: Option<Arc<ExternalStreamCall>>,
}

impl StreamAttachment {
    pub(super) fn empty() -> iface_activity::ActivityAttachment {
        Arc::new(Self::default())
    }

    pub(super) fn lookup(activities: &dyn Activities, id: &ObjectId) -> Option<Arc<Self>> {
        activities.attachment(id)?.downcast::<Self>().ok()
    }
}

/// An external child and its reply share the same random identifier.
pub(super) struct ExternalStreamCall {
    caller: ObjectId,
    returns: Vec<ValueType>,
    reply: Once<Result<Vec<Value>, CallError>>,
    claimed: AtomicBool,
}

impl ExternalStreamCall {
    pub(super) fn new(caller: ObjectId, returns: Vec<ValueType>) -> Self {
        Self {
            caller,
            returns,
            reply: Once::new(),
            claimed: AtomicBool::new(false),
        }
    }

    /// Only the first terminal publisher signals the wait condition.
    fn publish(&self, result: Result<&[u64], CallError>) -> bool {
        let mut published = false;
        self.reply.call_once(|| {
            published = true;
            let words = result?;
            if self.returns.len() > words.len() {
                return Err(CallError::InvalidArguments);
            }
            self.returns
                .iter()
                .zip(words)
                .map(|(kind, word)| match kind {
                    ValueType::U64 => Ok(Value::U64(*word)),
                    ValueType::I64 => Ok(Value::I64(*word as i64)),
                    _ => Err(CallError::InvalidArguments),
                })
                .collect()
        });
        published
    }

    pub(super) fn complete(
        &self,
        activities: &dyn Activities,
        child: &ObjectId,
        result: Result<&[u64], CallError>,
    ) {
        if self.publish(result) {
            activities.signal(&WaitCondition::InterfaceReply(stream_reply_id(child)));
        }
    }

    pub(super) fn ready(&self, caller: &ObjectId) -> bool {
        caller == &self.caller
            && self.reply.get().is_some()
            && !self.claimed.load(Ordering::Acquire)
    }

    pub(super) fn take(&self, caller: &ObjectId) -> Option<Result<Vec<Value>, CallError>> {
        if caller != &self.caller {
            return None;
        }
        let reply = self.reply.get()?;
        (!self.claimed.swap(true, Ordering::AcqRel)).then(|| reply.clone())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::vec;

    #[test]
    fn concurrent_claims_deliver_one_reply_to_the_original_caller() {
        let caller = ObjectId {
            kind: "activity".into(),
            random: 1,
        };
        let child = ObjectId {
            kind: "activity".into(),
            random: 2,
        };
        let call = ExternalStreamCall::new(caller.clone(), vec![ValueType::I64]);
        assert!(call.take(&caller).is_none());
        assert!(call.publish(Ok(&[(-3i64) as u64])));
        assert!(!call.publish(Err(CallError::UnknownInterface)));
        assert!(call.ready(&caller));
        assert!(!call.ready(&child));
        assert!(call.take(&child).is_none());
        std::thread::scope(|scope| {
            let other = scope.spawn(|| call.take(&caller));
            let results = [call.take(&caller), other.join().unwrap()];
            assert_eq!(
                results.into_iter().flatten().collect::<Vec<_>>(),
                [Ok(vec![Value::I64(-3)])]
            );
        });
        assert!(!call.ready(&caller));
        assert_eq!(
            iface_environment::stream_reply_child(&stream_reply_id(&child)),
            Some(child)
        );
        assert!(iface_environment::stream_reply_child(&caller).is_none());
    }
}
