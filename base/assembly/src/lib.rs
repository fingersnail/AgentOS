#![no_std]
#![forbid(unsafe_code)]

//! Boot-time service bindings and named scenarios. Only installers mutate them.
extern crate alloc;

use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::any::{Any, TypeId, type_name};

#[derive(Default)]
pub struct Registry {
    services: BTreeMap<TypeId, Box<dyn Any>>,
    scenarios: BTreeMap<&'static str, fn(&Registry)>,
    checks: Vec<fn(&Registry)>,
}

impl Registry {
    pub fn provide<T: 'static>(&mut self, service: T) {
        assert!(
            self.services
                .insert(TypeId::of::<T>(), Box::new(service))
                .is_none(),
            "duplicate service {}",
            type_name::<T>()
        );
    }

    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.services.get(&TypeId::of::<T>())?.downcast_ref()
    }

    pub fn require<T: 'static>(&self) -> &T {
        self.get()
            .unwrap_or_else(|| panic!("missing service {}", type_name::<T>()))
    }

    pub fn scenario(&mut self, name: &'static str, run: fn(&Registry)) {
        assert!(
            self.scenarios.insert(name, run).is_none(),
            "duplicate scenario {name}"
        );
    }

    /// Check cross-component bindings after installers have finished.
    pub fn before_run(&mut self, check: fn(&Registry)) {
        self.checks.push(check);
    }

    pub fn run(&self, name: &str) {
        let run = self
            .scenarios
            .get(name)
            .unwrap_or_else(|| panic!("unknown scenario: {name}"));
        for check in &self.checks {
            check(self);
        }
        run(self);
    }
}

/// Run queued carrier steps until they have returned to the scheduler.
#[derive(Clone, Copy)]
pub struct RunUntilIdle(pub fn());
