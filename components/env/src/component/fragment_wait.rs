//! The table serializes arming an open slot with publishing its first fill.
use super::*;

pub(crate) struct FirstFill {
    slot: Slot,
    table: Weak<LiveTable>,
    binding: Once<Binding>,
}

impl FirstFill {
    pub(super) fn arm(
        live: &Arc<LiveTable>, table: &mut BindingTable, slot: Slot,
    ) -> Result<Arc<Self>, EnvironmentError> {
        // Removed names keep a slot and can be filled again.
        table.name_of(slot)?;
        if let Some(wait) = table.fragment_waits.get(&slot).and_then(Weak::upgrade) {
            return Ok(wait);
        }
        let wait = Arc::new(Self { slot, table: Arc::downgrade(live), binding: Once::new() });
        if let Ok(binding) = table.resolve(slot)
            && !matches!(binding.target, Target::Open(_))
        {
            wait.fill(binding);
        } else {
            table.fragment_waits.insert(slot, Arc::downgrade(&wait));
        }
        Ok(wait)
    }

    pub(crate) fn fill(&self, binding: &Binding) {
        self.binding.call_once(|| binding.clone());
    }
}

impl Drop for FirstFill {
    fn drop(&mut self) {
        // Fill detaches the weak entry under the table lock before waking anyone.
        // Only cancellation of the last unfilled wait needs to unlink it here.
        if self.binding.get().is_none() && let Some(live) = self.table.upgrade() {
            live.table.with(|table| {
                if table.fragment_waits.get(&self.slot)
                    .is_some_and(|weak| core::ptr::eq(weak.as_ptr(), self))
                {
                    table.fragment_waits.remove(&self.slot);
                }
            });
        }
    }
}

pub(super) struct FragmentWait<L> {
    pub(super) provider: Arc<EnvironmentComponent<L>>,
    pub(super) environment: ObjectId,
    pub(super) slot: Slot,
    pub(super) first: Arc<FirstFill>,
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> iface_environment::FragmentBindingWait
    for FragmentWait<L>
{
    fn access(
        &self, activity: &ObjectId, resume: ResumeState, access: Access, summary: &str,
    ) -> Result<BindingAccess, EnvironmentError> {
        self.provider.access_slot(
            &self.environment, self.slot, activity, resume, access, Some(summary),
            &mut || Ok(()), Some(&self.first.binding),
        )
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    pub(super) fn access_slot(
        &self, env: &ObjectId, slot: Slot, activity: &ObjectId, resume: ResumeState,
        access: Access, summary: Option<&str>, before: &mut dyn FnMut() -> Result<(), EnvironmentError>,
        first: Option<&Once<Binding>>,
    ) -> Result<BindingAccess, EnvironmentError> {
        let result = self.with_live_targets(env, Some(&[slot]), |table, _| {
            inspect(table, env, slot, activity, access, first.and_then(|fill| fill.get()))
        })?;
        let missing = match result {
            BindingAccess::Waiting(missing) => missing,
            BindingAccess::Bound(mut binding) => {
                self.capture_bindings(env, core::iter::once(&mut binding))?;
                return Ok(BindingAccess::Bound(binding));
            }
        };
        let wait = condition(env, &missing.name);
        let summary = summary.map_or_else(
            || crate::notification::summary(&missing, &resume),
            String::from,
        );
        before()?;
        let register = phase_scope(Phase::Wait, || self.services.clock.now_ns());
        self.services
            .activities
            .wait(activity, resume, wait.clone())
            .map_err(activity_error)?;
        drop(register);
        // A fill may have raced the wait registration. Recheck under the
        // mutation lock: either queue the missing event before a later fill,
        // or release the now-registered wait ourselves.
        let still_missing = self.with_table(env, |table, effects| {
            if first.is_some_and(|fill| fill.get().is_some()) || table
                .resolve(slot)
                .is_ok_and(|b| !matches!(b.target, Target::Open(_)))
            {
                return Ok(false);
            }
            let notice = Notice::Missing {
                slot,
                missing: missing.clone(),
                summary,
            };
            effects.events.push_back(self.pending_notice(notice));
            Ok(true)
        });
        if still_missing != Ok(true) {
            self.services.activities.signal(&wait);
        }
        still_missing?;
        let _ = self.flush_events();
        Ok(BindingAccess::Waiting(missing))
    }
}
