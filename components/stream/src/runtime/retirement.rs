use crate::execution::Cursor;
use super::{
    Activity, Arc, ContentHash, ExternalStreamCall, Locked, NativeFrame, ObjectId, Run,
    StreamAttachment, StreamError, StreamRuntime, StreamState,
};

/// The public stream location and registers survive termination. An activity
/// that never entered a stream has no published stream location.
pub(super) struct FinalFrame {
    pub(super) flow: ObjectId,
    pub(super) environment: ObjectId,
    pub(super) fragment: ContentHash,
    pub(super) frame: NativeFrame,
}

impl FinalFrame {
    fn from_run(run: &Run) -> Self {
        Self {
            flow: run.flow.clone(),
            environment: run.environment.clone(),
            fragment: run.cursor.fragment,
            frame: run.cursor.frame,
        }
    }

    fn update(&mut self, run: &Run) {
        if self.flow != run.flow {
            self.flow = run.flow.clone();
        }
        if self.environment != run.environment {
            self.environment = run.environment.clone();
        }
        self.fragment = run.cursor.fragment;
        self.frame = run.cursor.frame;
    }
}

#[derive(Default)]
pub(super) struct ActiveRun {
    pub(super) current: Option<Run>,
    // While the owner executes outside the lock, cancellation observes the last
    // complete boundary. Reuse its storage across checkouts of the same run.
    published: Option<FinalFrame>,
    attachment: Option<Arc<StreamAttachment>>,
}

impl ActiveRun {
    pub(super) fn new(run: Run, attachment: Option<Arc<StreamAttachment>>) -> Self {
        Self {
            current: Some(run),
            published: None,
            attachment,
        }
    }

    pub(super) fn take(&mut self) -> Option<Run> {
        let run = self.current.take()?;
        match &mut self.published {
            Some(frame) => frame.update(&run),
            None => self.published = Some(FinalFrame::from_run(&run)),
        }
        Some(run)
    }
}

impl StreamState {
    pub(super) fn clear_code_wait(&self, activity: &ObjectId, flow: &ObjectId) {
        if let Some(flow) = self.flows.get(flow) {
            flow.with(|f| f.waiting.remove(activity));
        }
    }
}

impl<L: Locked<StreamState>> StreamRuntime<L> {
    #[cfg(test)]
    pub(crate) fn active_run_count(&self) -> usize {
        self.state.with(|s| s.runs.len())
    }

    pub(super) fn attachment(&self, id: &ObjectId) -> Option<Arc<StreamAttachment>> {
        StreamAttachment::lookup(self.services.activities.as_ref(), id)
    }

    pub(super) fn external_call(&self, id: &ObjectId) -> Option<Arc<ExternalStreamCall>> {
        self.attachment(id)?.external.clone()
    }

    pub(super) fn with_active_slot<T>(
        &self,
        id: &ObjectId,
        ended: StreamError,
        f: impl FnOnce(&mut ActiveRun) -> Result<T, StreamError>,
    ) -> Result<T, StreamError> {
        self.state
            .with(|s| s.runs.get_mut(id).map(f))
            .unwrap_or_else(|| {
                if self
                    .attachment(id)
                    .is_some_and(|a| a.final_frame.get().is_some())
                {
                    Err(ended)
                } else {
                    Err(StreamError::UnknownObject)
                }
            })
    }

    pub(super) fn inspect_run<T>(
        &self,
        id: &ObjectId,
        live: impl FnOnce(&Run, &StreamState) -> Result<T, StreamError>,
        ended: impl Fn(&FinalFrame) -> T,
        without_frame: impl FnOnce() -> Result<T, StreamError>,
    ) -> Result<T, StreamError> {
        let active = self.state.with(|s| {
            s.runs.get(id).map(|slot| {
                slot.current
                    .as_ref()
                    .ok_or(StreamError::Running)
                    .and_then(|r| live(r, s))
            })
        });
        active.unwrap_or_else(|| {
            self.attachment(id)
                .and_then(|a| a.final_frame.get().map(ended))
                .map_or_else(without_frame, Ok)
        })
    }

    pub(super) fn close_run(&self, id: &ObjectId) -> bool {
        let (attached, current) = self.state.with(|s| {
            let Some(mut slot) = s.runs.remove(id) else {
                return (false, None);
            };
            let current = slot.take();
            if let Some(frame) = slot.published {
                s.clear_code_wait(id, &frame.flow);
                if let Some(attachment) = slot.attachment {
                    attachment.final_frame.call_once(|| frame);
                }
            }
            (true, current)
        });
        if let Some(run) = current {
            self.retire_cursor(id, run.cursor);
        }
        attached
    }

    // Publication and lease release can synchronously re-enter the stream.
    // Neither runs under the active-run registry lock.
    pub(super) fn retire_cursor(&self, id: &ObjectId, mut cursor: Cursor) {
        if let Some(pin) = cursor.contended.take() {
            self.services.objects.cancel_page_wait(&pin.target.id, id);
        }
        if let Some(dirty) = cursor.retired_publication()
            && dirty.publish().is_err()
        {
            (self.services.retire_publication)(dirty);
        }
    }

    pub(super) fn terminated_run(&self, activity: &Activity) {
        if self.close_run(&activity.id) {
            return;
        }
        // A trial cancelled before its first dispatch still owns its copied seed.
        self.state.with(|s| {
            let Some((_, flow, _)) = s.program_entries.get(&activity.start.program.id) else {
                return;
            };
            if let Some(flow) = s.flows.get(flow) {
                flow.with(|f| {
                    if f.seed.is_some()
                        && f.branch.as_ref().and_then(|b| b.activity.as_ref()) == Some(&activity.id)
                    {
                        f.seed = None;
                    }
                });
            }
        });
    }
}
