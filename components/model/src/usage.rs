use agent_base::sync::ThreadLock;
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use iface_model::Usage;
use iface_object::{AgentResourceOwners, ObjectId};
use iface_platform::Locked;

pub(crate) struct Accounts {
    totals: ThreadLock<BTreeMap<ObjectId, Usage>>,
    owners: Option<Arc<dyn AgentResourceOwners>>,
}

impl Default for Accounts {
    fn default() -> Self {
        Self {
            totals: ThreadLock::new(BTreeMap::new()),
            owners: None,
        }
    }
}

impl Accounts {
    pub fn record(&self, agent: &ObjectId, usage: Usage) {
        if usage == Usage::default() {
            return;
        }
        let inserted = self.totals.with(|rows| {
            if let Some(total) = rows.get_mut(agent) {
                total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
                total.cached_input_tokens = total
                    .cached_input_tokens
                    .saturating_add(usage.cached_input_tokens);
                total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
                false
            } else {
                rows.insert(agent.clone(), usage);
                true
            }
        });
        // Check new rows after installation. A retirement before installation is
        // caught here, and one after the check removes the row through its callback.
        if inserted && !self.live(agent) {
            self.retire(agent);
        }
    }

    pub fn get(&self, agent: &ObjectId) -> Usage {
        // A late first bill may be between insertion and its liveness check.
        let total = self.totals.with(|rows| rows.get(agent).copied());
        total.filter(|_| self.live(agent)).unwrap_or_default()
    }

    fn live(&self, agent: &ObjectId) -> bool {
        self.owners
            .as_ref()
            .is_none_or(|owners| owners.is_live(agent))
    }

    fn retire(&self, agent: &ObjectId) {
        self.totals.with(|rows| rows.remove(agent));
    }
}

/// Each driver has its own totals. Install one runtime callback even when
/// short-lived manual drivers are created repeatedly.
pub(crate) struct UsageOwners {
    owners: Arc<dyn AgentResourceOwners>,
    tables: Arc<ThreadLock<Vec<Weak<Accounts>>>>,
}

impl UsageOwners {
    pub fn new(owners: Arc<dyn AgentResourceOwners>) -> Self {
        let tables = Arc::new(ThreadLock::new(Vec::<Weak<Accounts>>::new()));
        let retired = tables.clone();
        owners.on_retirement(Arc::new(move |agent| {
            retired.with(|tables| {
                tables.retain(|table| match table.upgrade() {
                    Some(table) => {
                        table.retire(agent);
                        true
                    }
                    None => false,
                })
            });
        }));
        Self { owners, tables }
    }

    pub fn accounts(&self) -> Arc<Accounts> {
        let accounts = Arc::new(Accounts {
            owners: Some(self.owners.clone()),
            ..Accounts::default()
        });
        self.tables.with(|tables| {
            tables.retain(|table| table.strong_count() != 0);
            tables.push(Arc::downgrade(&accounts));
        });
        accounts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, collections::BTreeSet};

    type Release = Arc<dyn Fn(&ObjectId) + Send + Sync>;

    struct Owners {
        live: ThreadLock<BTreeSet<ObjectId>>,
        release: ThreadLock<Option<Release>>,
        during_check: ThreadLock<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Owners {
        fn delete(&self, id: &ObjectId) {
            assert!(self.live.with(|live| live.remove(id)));
            let release = self.release.with(|callback| callback.clone()).unwrap();
            release(id);
        }
    }

    impl AgentResourceOwners for Owners {
        fn on_retirement(&self, release: Release) {
            self.release
                .with(|slot| assert!(slot.replace(release).is_none()));
        }
        fn is_live(&self, agent: &ObjectId) -> bool {
            let live = self.live.with(|ids| ids.contains(agent));
            if let Some(hook) = self.during_check.with(Option::take) {
                hook();
            }
            live
        }
    }

    #[test]
    fn retirement_detaches_driver_totals_including_racing_and_late_settlements() {
        let [keep, retiring, late, racing] = [1, 2, 3, 4].map(|random| ObjectId {
            kind: "agent".into(),
            random,
        });
        let owners = Arc::new(Owners {
            live: ThreadLock::new(BTreeSet::from([
                keep.clone(),
                retiring.clone(),
                late.clone(),
                racing.clone(),
            ])),
            release: ThreadLock::new(None),
            during_check: ThreadLock::new(None),
        });
        let service = UsageOwners::new(owners.clone());
        let first = service.accounts();
        let second = service.accounts();
        let used = Usage {
            input_tokens: 5,
            cached_input_tokens: 2,
            output_tokens: 3,
        };
        first.record(&keep, used);
        first.record(&keep, used);
        second.record(&keep, used);
        for table in [&first, &second] {
            table.record(&retiring, used);
            assert_eq!(table.get(&retiring), used);
        }

        // An overlapping first settlement sees an old liveness answer after the callback returned.
        let deleting = owners.clone();
        let id = racing.clone();
        owners
            .during_check
            .with(|hook| *hook = Some(Box::new(move || deleting.delete(&id))));
        first.record(&racing, used);
        owners.delete(&retiring);
        owners.delete(&late);
        let querying = first.clone();
        let id = late.clone();
        owners.during_check.with(|hook| {
            *hook = Some(Box::new(move || {
                assert_eq!(querying.get(&id), Usage::default());
            }))
        });
        first.record(&late, used);
        for table in [&first, &second] {
            table.record(&retiring, used);
            table.record(&late, used); // first provider bill arrives after deletion
            assert_eq!(table.get(&retiring), Usage::default());
            assert_eq!(table.get(&late), Usage::default());
            assert_eq!(table.get(&racing), Usage::default());
            assert_eq!(table.totals.with(|rows| rows.len()), 1);
        }
        assert_eq!(
            first.get(&keep),
            Usage {
                input_tokens: 10,
                cached_input_tokens: 4,
                output_tokens: 6
            }
        );
        assert_eq!(second.get(&keep), used);
        drop(second);
        owners.delete(&keep);
        assert!(first.totals.with(|rows| rows.is_empty()));
        assert_eq!(service.tables.with(|tables| tables.len()), 1);
    }
}
