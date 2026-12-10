//! An explicitly installed, synchronous numeric entry in the receiver's environment.
use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use iface_environment::{Environments, Interface, Slot, Target, ValueType};
use iface_event::{
    Event,
    direct::{DirectFallback, PreparedCall, SynchronousEntry},
};
use iface_kernel::{CallContext, Value};
use iface_object::ObjectId;

pub struct WordEntry {
    environments: Weak<dyn Environments>,
    slot: Slot,
    interface: Interface,
}

impl WordEntry {
    pub fn new(environments: Arc<dyn Environments>, slot: Slot, interface: Interface) -> Self {
        Self {
            environments: Arc::downgrade(&environments),
            slot,
            interface,
        }
    }
}

impl SynchronousEntry for WordEntry {
    fn prepare(
        &self,
        callee: &CallContext,
        environment: &ObjectId,
        event: &Arc<Event>,
    ) -> Result<PreparedCall, DirectFallback> {
        use DirectFallback::*;
        let environments = self.environments.upgrade().ok_or(Missing)?;
        if environments.measuring_kernel_calls() {
            return Err(Observed);
        }
        let binding = environments
            .resolve(environment, self.slot)
            .map_err(|_| Missing)?;
        let Target::Interface(target) = binding.target else {
            return Err(Missing);
        };
        if target != self.interface {
            return Err(Missing);
        }
        let builtin = environments
            .prepare_builtin(&target)
            .and_then(|b| b.words)
            .ok_or(WouldWait)?;
        let signature = target.signature;
        let arguments = event.attributes.get(3..).ok_or(Missing)?;
        if arguments.len() != signature.parameters.len() {
            return Err(Missing);
        }
        let mut words = Vec::with_capacity(arguments.len());
        for (a, p) in arguments.iter().zip(&signature.parameters) {
            words.push(match (&a.value, p.kind) {
                (Value::U64(n), ValueType::U64) => *n,
                (Value::I64(n), ValueType::I64) => *n as u64,
                (Value::Bool(b), ValueType::Bool) => u64::from(*b),
                _ => return Err(WouldWait),
            });
        }
        if signature
            .returns
            .iter()
            .any(|t| !matches!(t, ValueType::U64 | ValueType::I64 | ValueType::Bool))
        {
            return Err(WouldWait);
        }
        let context = callee.clone();
        let mut results = vec![0; signature.returns.len()];
        Ok(Box::new(move || {
            builtin.invoke_words(&context.agent, &context.activity, &words, &mut results)?;
            Ok(results
                .into_iter()
                .zip(signature.returns)
                .map(|(n, t)| match t {
                    ValueType::I64 => Value::I64(n as i64),
                    ValueType::Bool => Value::Bool(n != 0),
                    _ => Value::U64(n),
                })
                .collect())
        }))
    }
}
