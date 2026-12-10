use super::*;
use iface_environment::BoundaryRevision;

// Capture the non-overlapping pieces of a cold native link separately from
// the guest's first-execution timer. No timestamps are taken in normal builds.
fn elapsed(since: u64, label: &'static str) -> u64 {
    let end = agent_base::timing::now();
    agent_base::timing::at(end, label, end.saturating_sub(since), 0);
    end
}

mod revisions;
pub(super) use revisions::Dependencies;
use revisions::{DELETED, PENDING, SourceIndex};

#[derive(Default)]
pub(super) struct FlowLinks {
    pub(super) explored: bool,
    pub(super) generation: Arc<AtomicU64>,
    watched: SourceIndex,
    cached: Option<(ContentHash, Option<(Arc<Plan>, Dependencies)>)>,
}

impl FlowLinks {
    pub(super) fn watch(&mut self, sources: impl Iterator<Item = ContentHash>) -> Dependencies {
        self.watched.watch(&self.generation, sources)
    }

    pub(super) fn edited(&mut self, delta: &EdgeDelta) {
        if !delta.is_empty() {
            self.change(true, delta.changed_sources());
        }
    }

    pub(super) fn observation_changed(&mut self, source: ContentHash) {
        self.change(false, core::iter::once(source));
    }

    fn change(&mut self, staged: bool, sources: impl Iterator<Item = ContentHash>) {
        let previous = self.generation.load(Ordering::Relaxed);
        let pending = staged || previous & PENDING != 0;
        // Keep older machine operands permanently closed when the version
        // space is exhausted. New plans register against a fresh word and index.
        let version = if previous >= DELETED - 3 {
            self.invalidate();
            self.generation = Arc::default();
            self.watched = SourceIndex::default();
            2
        } else {
            (previous & !PENDING) + 2
        };
        self.watched.change(&self.generation, version | u64::from(pending), sources);
        if self.cached.as_ref().is_some_and(|(_, plan)| plan.is_none()) {
            self.cached = None;
        }
    }

    pub(super) fn boundary_published(&self) {
        let word = self.generation.load(Ordering::Relaxed);
        if word != DELETED {
            self.generation.store(word & !PENDING, Ordering::Release);
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.generation.store(DELETED, Ordering::Release);
        self.cached = None;
    }
}

struct Plan {
    executor: Arc<Executor>,
    blocks: Vec<Arc<Code>>,
    starts: Vec<usize>,
    indices: BTreeMap<ContentHash, u32>,
}

impl<L: Locked<StreamState> + Send + Sync> StreamRuntime<L> {
    pub(super) fn fragment_frame(
        &self,
        code: &Code,
        env: &ObjectId,
    ) -> Result<Arc<BindingFrame>, StreamError> {
        self.fragment_frame_at(code, env, None).map(|(frame, _)| frame)
    }

    pub(super) fn fragment_frame_at(
        &self,
        code: &Code,
        env: &ObjectId,
        admitted: Option<&BoundaryRevision>,
    ) -> Result<(Arc<BindingFrame>, Option<BoundaryRevision>), StreamError> {
        if let Some(frame) = &code.empty_bindings {
            return Ok((frame.clone(), admitted.cloned()));
        }
        let hash = code.proof.hash();
        let envs = self.services.environments.as_ref();
        let revision = admitted.filter(|stamp| stamp.current()).cloned()
            .or_else(|| envs.boundary_revision(env));
        if let Some(frame) = revision.as_ref().and_then(|now| {
            self.state.with(|s| {
                let hit = s.admissions.frame(env, hash, now);
                s.admissions.record_frames(hit.is_some());
                hit
            })
        }) {
            return Ok((frame, revision));
        }
        let frame = Arc::new(BindingFrame::load(&code.proof, envs, env)?);
        let revision = revision.filter(BoundaryRevision::current);
        if let Some(stamp) = &revision {
            self.state.with(|s| {
                s.admissions.remember_frame(env, hash, stamp.clone(), frame.clone());
            });
        }
        Ok((frame, revision))
    }

    fn link_plan(&self, flow: &SharedFlow, start: ContentHash) -> Option<(Arc<Plan>, BoundaryRevision)> {
        let (generation, edges, observed) = match flow.with(|f| {
            if f.edges.edits_pending() {
                return Err(None);
            }
            if let Some((root, cached)) = &f.links.cached {
                if let Some((plan, dependencies)) = cached {
                    if plan.indices.contains_key(&start) && dependencies.reusable() {
                        return Err(Some((plan.clone(), BoundaryRevision::capture(&f.links.generation))));
                    }
                } else if *root == start {
                    return Err(None);
                }
            }
            Ok((
                BoundaryRevision::capture(&f.links.generation),
                f.edges.clone(),
                f.points.values().map(|point| point.edge).collect(),
            ))
        }) {
            Ok(snapshot) => snapshot,
            Err(cached) => return cached,
        };
        let plan = self.build_links(start, edges, observed).map(Arc::new);
        flow.with(|f| {
            if !generation.current() {
                return None;
            }
            let cached = plan.as_ref().map(|p| (p.clone(), f.links.watch(p.indices.keys().copied())));
            f.links.cached = Some((start, cached));
            plan.map(|p| (p, generation))
        })
    }

    fn build_links(
        &self,
        start: ContentHash,
        edges: EdgeTable,
        observed: alloc::collections::BTreeSet<Exit>,
    ) -> Option<Plan> {
        // Bound optional translation storage and compile only reachable warm code.
        // All other exits retain their ordinary publication/observation slow path.
        let start_ns = agent_base::timing::now();
        let (blocks, indices, routes) = self.state.with(|s| {
            let first = s.codes.get(&start)?.clone();
            let mut size = first.link_image()?.bytes().len();
            let mut blocks = vec![first];
            let mut indices = BTreeMap::from([(start, 0u32)]);
            let mut routes = BTreeMap::new();
            let mut i = 0;
            while i < blocks.len() {
                let source = blocks[i].clone();
                for &(number, _, _) in &source.link_image()?.link_exits {
                    let edge = Exit {
                        fragment: source.proof.hash(),
                        number,
                    };
                    if observed.contains(&edge) {
                        continue;
                    }
                    let Ok(Target::Fragment(hash)) = edges.target(edge) else {
                        continue;
                    };
                    let index = if let Some(&index) = indices.get(&hash) {
                        index
                    } else {
                        let Some(next) = s.codes.get(&hash) else {
                            continue;
                        };
                        let Some(image) = next.link_image() else {
                            continue;
                        };
                        if blocks.len() >= 64
                            || size.saturating_add(image.bytes().len()) > 512 * 1024
                        {
                            continue;
                        }
                        size += image.bytes().len();
                        let index = blocks.len() as u32;
                        indices.insert(hash, index);
                        blocks.push(next.clone());
                        index
                    };
                    routes.insert((i, number), index as usize);
                }
                i += 1;
            }
            (!routes.is_empty()).then_some((blocks, indices, routes))
        })?;
        let walked = elapsed(start_ns, agent_base::timing::tracepoint::stream::LINK_WALK_NS);
        let images: Vec<_> = blocks
            .iter()
            .map(|c| c.link_image().unwrap())
            .collect();
        let image = crate::x86::link_images(&images, &routes)?;
        let starts = image.entries.iter().map(|&(_, offset)| offset).collect();
        let patched = elapsed(walked, agent_base::timing::tracepoint::stream::LINK_PATCH_NS);
        let executor = (self.publish)(Arc::new(image), &blocks[0].proof).ok()?;
        elapsed(patched, agent_base::timing::tracepoint::stream::LINK_PUBLISH_NS);
        executor.supports_links().then_some(Plan {
            executor,
            blocks,
            starts,
            indices,
        })
    }

    pub(super) fn enter_links(
        &self,
        id: &ObjectId,
        cpu: u32,
        run: &mut Run,
        code: &Code,
        observer: &mut TransferObserver,
    ) -> Result<Option<(Arc<Code>, NativeStop)>, StreamError> {
        if !code.executor.supports_links()
            || code
                .link_image()
                .is_none_or(|image| image.link_exits.is_empty())
        {
            return Ok(None);
        }
        let flow = self.flow(&run.flow)?;
        let Some((plan, generation)) = self.link_plan(&flow, run.cursor.fragment) else {
            return Ok(None);
        };
        let Some(environment) = self
            .services
            .environments
            .boundary_revision(&run.environment)
        else {
            return Ok(None);
        };
        let Some(&entry) = plan.indices.get(&run.cursor.fragment) else {
            return Ok(None);
        };
        let mut trace = iface_stream::LinkTrace::default();
        let stop = plan.executor.enter_linked(
            entry,
            &mut run.cursor.frame,
            [&generation, &environment],
            &mut trace,
        );
        let replay = agent_base::timing::now();
        let mut index = entry as usize;
        let _sampling = observer.audit.map(sampling::SamplingAudit::enter);
        let measure = observer.collecting(self.services.measurements.enabled());
        let capture = agent_base::timing::active();
        let calibrated = observer.calibration(self.services.clock.as_ref(), capture || measure);
        for step in trace
            .steps
            .get(..trace.count)
            .ok_or(StreamError::InvalidEdge)?
        {
            index = step.destination as usize;
            let next = plan.blocks.get(index).ok_or(StreamError::InvalidEdge)?;
            run.cursor.enter_fragment(next.proof.hash());
            let end = calibrated.filter(|_| step.end_tsc != 0).map(|clock| clock.nanoseconds(step.end_tsc));
            let ns = calibrated.filter(|_| step.begin_tsc != 0).zip(end)
                .and_then(|(clock, end)| end.checked_sub(clock.nanoseconds(step.begin_tsc)));
            if capture && let Some(ns) = ns {
                agent_base::timing::mark(agent_base::timing::tracepoint::stream::LINK_BOUNDARY_NS, ns, 0);
            }
            if measure {
                observer.metric(self, end, "stream.boundary", cpu, &run.flow, id, 1);
                observer.metric(self, end, "stream.edge_selected", cpu, &run.flow, id, step.edge.into());
                observer.metric(self, end, "stream.fragment_enter", cpu, &run.flow, id, 1);
            }
            if observer.active() {
                observer.transfer(TransferSample { interface: None, native: true, ns }, false);
            }
        }
        elapsed(replay, agent_base::timing::tracepoint::stream::LINK_REPLAY_NS);
        self.native_steps.fetch_add(trace.count as u64, Ordering::Relaxed);
        let last = plan.blocks[index].clone();
        let stop = stop.map_err(|mut e| {
            if let ExecuteError::Fault(hardware) = &mut e {
                hardware.offset = hardware.offset.saturating_sub(plan.starts[index]);
            }
            execution_error(e, last.source.as_deref(), &mut run.cursor.pc)
        })?;
        Ok(Some((last, stop)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_sources_stop_and_disjoint_plans_reopen_only_on_demand() {
        let left = ContentHash([1; 32]);
        let right = ContentHash([2; 32]);
        let graph = EdgeTable::new(ContentHash([0; 32]), 1);
        let mut links = FlowLinks::default();
        let touched = links.watch(core::iter::once(left));
        let unrelated: Vec<_> = (0..64).map(|_| links.watch(core::iter::once(right))).collect();
        let mut edit = EdgeDelta::default();
        edit.admit(&graph, left, 1);
        links.edited(&edit);
        links.observation_changed(left);
        assert!(!touched.reusable());
        assert!(unrelated[0].reusable());
        assert_eq!(unrelated[0].approved.load(Ordering::Acquire), 0);
        links.boundary_published();
        assert!(unrelated.iter().all(|p| p.approved.load(Ordering::Acquire) == 0));
        assert!(unrelated[0].reusable());
        let now = links.generation.load(Ordering::Acquire);
        assert_eq!(unrelated[0].approved.load(Ordering::Acquire), now);
        assert!(unrelated[1..].iter().all(|p| p.approved.load(Ordering::Acquire) == 0));
        assert!(!touched.reusable());
        let fresh = links.watch(core::iter::once(left));
        assert!(fresh.reusable());
        links.observation_changed(right);
        assert!(!unrelated[0].reusable());
        assert!(fresh.reusable());
        assert_eq!(fresh.approved.load(Ordering::Acquire), links.generation.load(Ordering::Acquire));
        links.invalidate();
        links.boundary_published();
        assert!(!fresh.reusable());
    }

    #[test]
    fn exhausted_generation_retires_old_machine_guards() {
        let mut links = FlowLinks::default();
        links.generation.store(DELETED - 3, Ordering::Relaxed);
        let old = links.watch(core::iter::once(ContentHash([1; 32])));
        let old_word = links.generation.clone();
        links.observation_changed(ContentHash([2; 32]));
        assert_ne!(old.approved.load(Ordering::Acquire), old_word.load(Ordering::Acquire));
        assert!(!old.reusable());
        assert!(links.watch(core::iter::once(ContentHash([1; 32]))).reusable());
    }
}
