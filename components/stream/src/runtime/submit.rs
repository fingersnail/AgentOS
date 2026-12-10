//! Submission ownership and observations for one caller and environment.
use super::*;
use crate::direct::PublicationStage;
use iface_stream::SubmissionBatch;
use submissions::{Owner, Submissions};

/// Observations from this submission alone. Translation samples end when the
/// published code is ready. A shared publication emits one sample per new body.
#[derive(Clone, Copy)]
pub enum SubmissionEvent {
    CacheHit(ContentHash),
    Translation { elapsed_ns: u64, batch_size: usize },
    Publication(PublicationStage),
}

/// A borrowed submission scope. It cannot outlive the owner of unpublished fragments.
pub struct Submission<'a, L> {
    runtime: &'a StreamRuntime<L>,
    owner: &'a Owner,
    environment: &'a ObjectId,
    observer: Option<&'a mut dyn FnMut(SubmissionEvent)>,
}

impl<L: Locked<StreamState> + Send + Sync> StreamRuntime<L> {
    pub(super) fn scoped_submission<'a>(
        &'a self,
        batch: &'a SubmissionBatch,
        env: &'a ObjectId,
    ) -> Result<Submission<'a, L>, StreamError> {
        let owner = Submissions::batch(&self.submissions, batch)?;
        Ok(Submission::new(self, owner, env))
    }

    /// Observe code-cache hits, translation times and publication stages for this batch.
    pub fn observe_submissions<'a>(
        &'a self,
        batch: &'a SubmissionBatch,
        env: &'a ObjectId,
        observer: &'a mut dyn FnMut(SubmissionEvent),
    ) -> Result<Submission<'a, L>, StreamError> {
        let mut submission = self.scoped_submission(batch, env)?;
        submission.observer = Some(observer);
        Ok(submission)
    }
}

impl<'a, L: Locked<StreamState> + Send + Sync> Submission<'a, L> {
    pub(super) fn new(runtime: &'a StreamRuntime<L>, owner: &'a Owner, environment: &'a ObjectId) -> Self {
        Self { runtime, owner, environment, observer: None }
    }

    fn record(&mut self, event: SubmissionEvent) {
        if let Some(observe) = self.observer.as_mut() {
            observe(event);
        }
    }

    pub fn submit(&mut self, text: &str) -> Result<Fragment, StreamError> {
        let rt = self.runtime;
        let proof = rt.verify_submission(text, self.environment)?;
        let fragment = proof.fragment();
        let cached = rt.state.with(|s| s.codes.contains_key(&fragment.hash));
        let built = if cached { None } else { Some(rt.build_code(proof)?) };
        rt.hold_submission(self.owner, &fragment)?;
        if let Some((code, elapsed_ns)) = built {
            if rt.native_enabled {
                rt.measure("stream.translate_ns", (rt.current_cpu)(), Some(self.environment), None, elapsed_ns);
            }
            rt.remember_code(code);
            if elapsed_ns != 0 {
                self.record(SubmissionEvent::Translation { elapsed_ns, batch_size: 1 });
            }
        } else {
            self.record(SubmissionEvent::CacheHit(fragment.hash));
        }
        Ok(fragment)
    }

    pub fn submit_batch(&mut self, sources: &[&str]) -> Result<Vec<Fragment>, StreamError> {
        let rt = self.runtime;
        let Some(backend) = rt.direct_backend.filter(|_| rt.native_enabled && sources.len() > 1) else {
            return sources.iter().map(|text| self.submit(text)).collect();
        };

        let mut fragments = Vec::with_capacity(sources.len());
        let mut pending = BTreeMap::new();
        for text in sources {
            let proof = rt.verify_submission(text, self.environment)?;
            let fragment = proof.fragment();
            rt.hold_submission(self.owner, &fragment)?;
            fragments.push(fragment);
            if rt.state.with(|s| s.codes.contains_key(&proof.hash())) {
                self.record(SubmissionEvent::CacheHit(proof.hash()));
            } else {
                pending.entry(proof.hash()).or_insert(proof);
            }
        }
        if pending.is_empty() {
            return Ok(fragments);
        }

        let proofs: Vec<_> = pending.into_values().map(Arc::new).collect();
        let mut starts = self.observer.as_ref().map(|_| Vec::with_capacity(proofs.len()));
        let mut images = Vec::with_capacity(proofs.len());
        let start = rt.now();
        self.record(SubmissionEvent::Publication(PublicationStage::Translating));
        for proof in &proofs {
            if let Some(times) = &mut starts {
                times.push(rt.now());
            }
            images.push((rt.translate_image(proof)?, proof.as_ref()));
        }
        let published = if let Some(observe) = self.observer.as_mut() {
            let mut stage = |stage| observe(SubmissionEvent::Publication(stage));
            stage(PublicationStage::Translated);
            (backend.publish_batch)(&images, Some(&mut stage))
        } else {
            (backend.publish_batch)(&images, None)
        }
        .map_err(|e| StreamRuntime::<L>::publish_error(&proofs[0], e))?;
        if published.len() != proofs.len() {
            return Err(StreamError::Conflict);
        }
        let ready = rt.now();
        self.record(SubmissionEvent::Publication(PublicationStage::Published));
        if let Some(starts) = starts {
            for timestamp in starts {
                if timestamp != 0 && let Some(elapsed_ns) = ready.checked_sub(timestamp) {
                    self.record(SubmissionEvent::Translation { elapsed_ns, batch_size: published.len() });
                }
            }
        }
        let elapsed = ready.saturating_sub(start);
        rt.translation_ns.fetch_add(elapsed, Ordering::Relaxed);
        rt.measure("stream.translate_ns", (rt.current_cpu)(), Some(self.environment), None, elapsed);
        for ((proof, (image, _)), (executor, handle)) in proofs.iter().zip(images).zip(published) {
            let direct = image.direct_body(0).is_some().then_some(handle);
            rt.remember_code(Code::new(proof.clone(), executor, Some(image), direct)?);
        }
        Ok(fragments)
    }
}
