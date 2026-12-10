//! Only overlapping object mutations share a turn. Provider calls, graph
//! traversal run with the registry available.
use super::{Manager, Registry};
use alloc::{collections::BTreeSet, sync::Arc, vec, vec::Vec};
use iface_object::{
    ChangeKind, ObjectChange, ObjectData, ObjectError, ObjectId, ObjectVersion, ReferenceKind,
    TypeProvider, Version,
};
use iface_platform::Locked;
use operation_order::OperationQueue;

impl Registry {
    // Keep one queue across consecutive updates. A displaced queue stays
    // addressable until every operation that obtained it has returned.
    fn operation_queue(&mut self, id: &ObjectId) -> Arc<OperationQueue> {
        if let Some((recent, queue)) = &self.recent_operation
            && recent == id
        {
            return queue.clone();
        }
        if let Some(queue) = self.operations.get(id) {
            return queue.clone();
        }
        let queue = Arc::new(OperationQueue::default());
        if let Some((old_id, old_queue)) =
            self.recent_operation.replace((id.clone(), queue.clone()))
            && Arc::strong_count(&old_queue) > 1
        {
            self.operations.insert(old_id, old_queue);
        }
        queue
    }

    fn finish_operation(&mut self, id: &ObjectId, queue: Arc<OperationQueue>) {
        if Arc::strong_count(&queue) == 2 {
            self.operations.remove(id);
        }
    }
}

impl<L: Locked<Registry> + Send + Sync> Manager<L> {
    pub(super) fn provider(&self, kind: &str) -> Result<Arc<dyn TypeProvider>, ObjectError> {
        self.registry.with(|r| r.provider_handle(kind).cloned())
    }

    pub(super) fn note_change(
        &self,
        provider: &dyn TypeProvider,
        kind: ChangeKind,
        revision: ObjectVersion,
        record: &mut dyn FnMut(ObjectChange),
    ) {
        if !provider.reports_changes() {
            record(ObjectChange { kind, revision });
        }
    }

    pub(super) fn ordered<'a, R>(
        &self,
        ids: impl IntoIterator<Item = &'a ObjectId>,
        run: impl FnOnce() -> R,
    ) -> R {
        self.order_operations(ids, true, run)
    }

    fn ordered_one<R>(&self, id: &ObjectId, run: impl FnOnce() -> R) -> R {
        let probe = self.probe.as_ref().and_then(|s| s.commit_probe());
        let wait = iface_object::CommitSpan::new(probe, "registry_wait", 1);
        let (type_queue, queue) = self.registry.with(|r| {
            (
                r.type_operations.get(id.kind.as_str()).cloned(),
                r.operation_queue(id),
            )
        });
        let waiter = self.waiter.as_deref();
        let type_turn = type_queue.as_ref().map(|queue| queue.enter(waiter));
        let turn = queue.enter(waiter);
        drop(wait);
        let stage = iface_object::CommitSpan::new(probe, "stage", 1);
        let result = run();
        drop(stage);
        drop(turn);
        drop(type_turn);
        self.registry.with(|r| r.finish_operation(id, queue));
        result
    }

    // A backing that admits a byte pin explicitly permits arbitrary replacement
    // of that target. Replacements are ordered by object, even when
    // the provider's create/update methods maintain a type-wide invariant.
    pub(super) fn ordered_backing<'a, R>(
        &self,
        ids: impl IntoIterator<Item = &'a ObjectId>,
        run: impl FnOnce() -> R,
    ) -> R {
        self.order_operations(ids, false, run)
    }

    fn order_operations<'a, R>(
        &self,
        ids: impl IntoIterator<Item = &'a ObjectId>,
        provider_mutation: bool,
        run: impl FnOnce() -> R,
    ) -> R {
        let probe = self.probe.as_ref().and_then(|s| s.commit_probe());
        let wait = iface_object::CommitSpan::new(probe, "registry_wait", 1);
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        let (type_queues, queues) = self.registry.with(|r| {
            // Take type-wide constraints in the same order for all cascades.
            let types: Vec<_> = ids
                .chunk_by(|a, b| a.kind == b.kind)
                .filter(|_| provider_mutation)
                .filter_map(|group| r.type_operations.get(group[0].kind.as_str()).cloned())
                .collect();
            let objects: Vec<_> = ids.iter().map(|&id| r.operation_queue(id)).collect();
            (types, objects)
        });
        let turns: Vec<_> = type_queues
            .iter()
            .chain(&queues)
            .map(|q| q.enter(self.waiter.as_deref()))
            .collect();
        drop(wait);
        let stage = iface_object::CommitSpan::new(probe, "stage", 1);
        let result = run();
        drop(stage);
        drop(turns);
        self.registry.with(|r| {
            for (id, queue) in ids.into_iter().zip(queues) {
                r.finish_operation(id, queue);
            }
        });
        result
    }

    pub(super) fn create_object(
        &self,
        kind: &str,
        data: ObjectData,
        record: &mut dyn FnMut(ObjectChange),
    ) -> Result<ObjectVersion, ObjectError> {
        let provider = self.provider(kind)?;
        for _ in 0..32 {
            let id = ObjectId::generate(kind, self.entropy.as_ref())
                .map_err(|_| ObjectError::Exhausted)?;
            if !self.registry.with(|r| {
                r.issued
                    .get_mut(kind)
                    .expect("registered category")
                    .insert(id.random)
            }) {
                continue;
            }
            // Keep failed and deleted IDs reserved across all later creations.
            return self.ordered_one(&id, || {
                let version = provider.create(&id, data)?;
                let revision = ObjectVersion {
                    id: id.clone(),
                    version,
                };
                self.note_change(provider.as_ref(), ChangeKind::Created, revision.clone(), record);
                Ok(revision)
            });
        }
        Err(ObjectError::Exhausted)
    }

    pub(super) fn update_object(
        &self,
        id: &ObjectId,
        expected: Option<Version>,
        data: ObjectData,
        record: &mut dyn FnMut(ObjectChange),
    ) -> Result<Version, ObjectError> {
        self.update_with(id, expected, record, |provider| provider.update(id, data))
    }

    pub(super) fn update_with(
        &self, id: &ObjectId, expected: Option<Version>, record: &mut dyn FnMut(ObjectChange),
        write: impl FnOnce(&dyn iface_object::TypeProvider) -> Result<Version, ObjectError>,
    ) -> Result<Version, ObjectError> {
        let turn_probe = self
            .probe
            .as_ref()
            .and_then(|services| services.commit_probe())
            .and_then(|probe| probe.turns());
        self.ordered_one(id, || {
            let provider = self.registry.with(|r| {
                let provider = r.provider_handle(&id.kind)?.clone();
                if !r.borrowed.begin_mutation(id) {
                    return Err(ObjectError::Conflict);
                }
                Ok(provider)
            })?;
            let result = (|| {
                if let Some(version) = expected {
                    let current = provider.current_version(id)?;
                    if current != version {
                        if let Some(probe) = turn_probe {
                            probe.span("object_version_conflict", id, None, version, current, 0);
                        }
                        return Err(ObjectError::Conflict);
                    }
                }
                write(provider.as_ref())
            })();
            let change = result
                .as_ref()
                .ok()
                .filter(|_| !provider.reports_changes())
                .map(|&version| ObjectChange {
                    kind: ChangeKind::Updated,
                    revision: ObjectVersion {
                        id: id.clone(),
                        version,
                    },
                });
            if let Some(change) = change {
                record(change);
            }
            let next = self.registry.with(|r| r.borrowed.end_mutation(id));
            if let Some(wake) = next {
                wake();
            }
            result
        })
    }

    fn deletion_plan(&self, root: &ObjectId) -> Result<Vec<ObjectVersion>, ObjectError> {
        enum Visit {
            Enter(ObjectId),
            Leave(ObjectVersion),
        }
        let mut work = vec![Visit::Enter(root.clone())];
        let mut seen = BTreeSet::new();
        let mut plan = Vec::new();
        while let Some(visit) = work.pop() {
            match visit {
                Visit::Leave(revision) => plan.push(revision),
                Visit::Enter(id) => {
                    if !seen.insert(id.clone()) {
                        continue;
                    }
                    let record = match self.provider(&id.kind).and_then(|p| p.read(&id, None)) {
                        Ok(record) => record,
                        Err(ObjectError::UnknownType | ObjectError::NotFound) if &id != root => {
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    work.push(Visit::Leave(record.revision));
                    work.extend(
                        record
                            .data
                            .references
                            .into_iter()
                            .rev()
                            .filter(|r| r.kind == ReferenceKind::Strong)
                            .map(|r| Visit::Enter(r.target)),
                    );
                }
            }
        }
        Ok(plan)
    }

    pub(super) fn delete_objects(&self, root: &ObjectId, record: &mut dyn FnMut(ObjectChange)) -> Result<(), ObjectError> {
        loop {
            let plan = self.deletion_plan(root)?;
            // All writers use the same ID ordering. Recheck the graph after
            // taking the turns because its strong edges can change meanwhile.
            let applied = self.ordered(plan.iter().map(|r| &r.id), || {
                if self.deletion_plan(root)? != plan {
                    return Ok(false);
                }
                let ids: Vec<_> = plan.iter().map(|revision| revision.id.clone()).collect();
                if !self.registry.with(|r| r.borrowed.begin_mutations(&ids)) {
                    return Err(ObjectError::Conflict);
                }
                let result = (|| {
                    for revision in &plan {
                        let provider = self.provider(&revision.id.kind)?;
                        provider.delete(&revision.id)?;
                        self.note_change(provider.as_ref(), ChangeKind::Deleted, revision.clone(), record);
                    }
                    Ok(true)
                })();
                let next = self.registry.with(|r| r.borrowed.end_mutations(&ids));
                for wake in next {
                    wake();
                }
                result
            })?;
            if applied {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_cached_queue_preserves_outstanding_turns() {
        let mut registry = Registry::default();
        let first = ObjectId {
            kind: "context".into(),
            random: 1,
        };
        let second = ObjectId {
            kind: "context".into(),
            random: 2,
        };
        let original = registry.operation_queue(&first);
        let other = registry.operation_queue(&second);
        let waiting = registry.operation_queue(&first);
        assert!(Arc::ptr_eq(&original, &waiting));
        registry.finish_operation(&first, original);
        assert!(registry.operations.contains_key(&first));
        registry.finish_operation(&first, waiting);
        assert!(registry.operations.is_empty());
        let repeated = registry.operation_queue(&second);
        assert!(Arc::ptr_eq(&repeated, &other));
    }
}
