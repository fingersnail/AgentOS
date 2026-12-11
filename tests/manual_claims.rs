use iface_activity::Activities;

pub(crate) fn manual_claims(activities: &dyn Activities, manual: bool) -> bool {
    activities.set_manual_claims(manual)
}

/// Keep every ready step under the fixture's control until it leaves this scope.
#[must_use]
pub(crate) struct ManualClaims<'a> {
    activities: &'a dyn Activities,
    previous: bool,
}

impl<'a> ManualClaims<'a> {
    pub(crate) fn new(activities: &'a dyn Activities) -> Self {
        let previous = manual_claims(activities, true);
        Self { activities, previous }
    }
}

impl Drop for ManualClaims<'_> {
    fn drop(&mut self) {
        manual_claims(self.activities, self.previous);
    }
}
