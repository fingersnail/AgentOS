#![no_std]
#![forbid(unsafe_code)]
//! Capabilities injected when mounting a system Agent.
extern crate alloc;

pub mod direct;

use alloc::{boxed::Box, format, string::String, sync::Arc, vec};
use core::{any::Any, marker::PhantomData};
use iface_activity::Activity;
use iface_harness::{Continuation, Harness, Step};
use iface_kernel::CallContext;
use iface_model::ModelIo;
use iface_object::{ObjectId, ObjectVersion};
use iface_platform::Locked;

pub trait TextModel: Send + Sync {
    fn submit(
        self: Arc<Self>,
        caller: &CallContext,
        instructions: &str,
        input: String,
        timeout_ns: u64,
    ) -> Result<Box<dyn TextJob>, String>;
    /// Takes ownership of the scratch context even when submission fails.
    fn submit_in(
        self: Arc<Self>,
        scratch: ObjectId,
        caller: &CallContext,
        instructions: &str,
        input: String,
        timeout_ns: u64,
    ) -> Result<Box<dyn TextJob>, String>;
}
pub trait TextJob: Send {
    fn wait(&self) -> Step;
    fn poll(&mut self) -> Result<Option<String>, String>;
}

/// Capabilities supplied by the boot installer before any system Agent runs.
#[derive(Clone)]
pub struct SystemServices {
    pub host: Arc<dyn SystemHost>,
    pub models: Arc<dyn TextModels>,
    pub trace: Arc<dyn TraceSink>,
    pub states: Arc<dyn StateFactory>,
    pub cpus: u32,
}
pub trait SystemHost: Send + Sync {
    fn mount(&self, name: &str, harness: Arc<dyn Harness>) -> Result<ObjectId, String>;
    /// The program accepts an ordered list of same-recipient wakes on its first step.
    fn mount_batched(&self, name: &str, harness: Arc<dyn Harness>) -> Result<ObjectId, String> {
        self.mount(name, harness)
    }
    fn describe(&self, owner: &ObjectId) -> Result<(ObjectVersion, ObjectId), String>;
    fn execute(&self, activity: &Activity) -> Result<(), String>;
    fn tick(&self);
}
pub trait TextModels: Send + Sync {
    fn bind(&self, provider: Arc<dyn ModelIo>, fallback_name: &str) -> Arc<dyn TextModel>;
}
pub trait TraceSink: Send + Sync {
    fn now_ns(&self) -> u64;
    fn record(&self, kind: &str, caller: &CallContext, object: &ObjectId, value: u64);
}

pub trait StateFactory: Send + Sync {
    fn make(&self, value: Box<dyn Any + Send>) -> Box<dyn StateCell>;
}
pub trait StateCell: Send + Sync {
    /// Invoke the visitor exactly once with exclusive access to the supplied value.
    fn access(&self, visit: &mut dyn FnMut(&mut (dyn Any + Send)));
}
pub struct SharedState<T> {
    cell: Box<dyn StateCell>,
    value: PhantomData<fn() -> T>,
}
impl SystemServices {
    pub fn state<T: Send + 'static>(&self, value: T) -> SharedState<T> {
        SharedState {
            cell: self.states.make(Box::new(value)),
            value: PhantomData,
        }
    }
    pub fn model(
        &self,
        provider: Option<&Arc<dyn ModelIo>>,
        fallback: &str,
    ) -> Option<Arc<dyn TextModel>> {
        Some(self.models.bind(provider?.clone(), fallback))
    }
}
impl<T: Send + 'static> Locked<T> for SharedState<T> {
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut apply = Some(f);
        let mut result = None;
        self.cell.access(&mut |value| {
            let state = value.downcast_mut::<T>().expect("state cell changed type");
            result = Some(apply.take().expect("state cell visited twice")(state));
        });
        result.expect("state cell did not run visitor")
    }
}

pub fn error(e: impl core::fmt::Debug) -> String {
    format!("{e:?}")
}

pub fn step(continuation: Continuation) -> Step {
    Step {
        calls: vec![],
        continuation,
    }
}
