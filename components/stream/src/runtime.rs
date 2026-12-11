mod cache;
mod direct;
mod links;
mod reply;
mod retirement;
pub(crate) mod sampling;
use sampling::TransferObserver;
mod summary;
mod submit;
pub use submit::{Submission, SubmissionEvent};
pub(crate) mod submissions;
use crate::edges::EdgeDelta;
use agent_base::sync::ThreadLock;
use iface_environment::timing::{Phase, scope as phase_scope};
use reply::{ExternalStreamCall, StreamAttachment};
use retirement::{ActiveRun, FinalFrame};

use crate::{
    BindingFrame, Cursor, EdgeTable, NativeFrame, NativeImage, NativeStop, StopAction,
    VerifiedFragment,
    execution::{EntryEvent, execution_error, fault},
    flow::{FLOW_KIND, FlowType},
    verify_in_environment,
    x86::translate_tracked,
};
use alloc::{boxed::Box, collections::{BTreeMap, VecDeque}, format, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use iface_activity::{
    Activities, Activity, EndState, EntryExecutor, ReleaseWhen, Start, State as ActivityState,
    WaitCondition,
};
use iface_environment::{
    Access, BindingAccess, BoundaryRevision, EnvironmentError, Environments, ForkMode, Interface,
    RegionPins, Slot, Target as BindingTarget, ValueType,
};
use iface_event::{Attribute, Cause, Event, Events};
use iface_kernel::{CallContext, CallOutcome, KernelInterface, Value};
use iface_measure::Measurements;
use iface_object::{
    ContentHash, ObjectData, ObjectError, ObjectId, ObjectStore, ObjectVersion, Objects, VersionHandle,
};
use iface_platform::{Clock, Entropy, Locked};
use iface_program::{Entry, Program, Programs};
use iface_stream::{
    Boundary, BoundaryFrame, Capture, Edit, ExecuteError, Exit, Fragment,
    Observation, ProgramStreams, StreamError, Target, Trial,
};

use crate::direct::Executor;
pub type Publish = fn(Arc<NativeImage>, &VerifiedFragment) -> Result<Arc<Executor>, ExecuteError>;

pub struct StreamServices {
    pub programs: Arc<dyn Programs>,
    pub objects: Arc<dyn Objects>,
    pub store: Arc<dyn ObjectStore>,
    pub environments: Arc<dyn Environments>,
    pub pins: Arc<dyn RegionPins>,
    pub kernel: Arc<dyn KernelInterface>,
    pub activities: Arc<dyn Activities>,
    pub events: Arc<dyn Events>,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
    pub measurements: Arc<dyn Measurements>,
    pub retire_publication: Arc<dyn Fn(crate::RetiredPublication) + Send + Sync>,
}

struct Code {
    proof: Arc<VerifiedFragment>,
    direct: Option<crate::direct::PublishedCode>,
    routes: Vec<u32>,
    image_bytes: usize,
    image: Option<Arc<NativeImage>>,
    empty_bindings: Option<Arc<BindingFrame>>,
    executor: Arc<Executor>,
    mixed: Option<crate::interpret::Interpreter>,
    source: Option<Arc<crate::native::SourceMap>>,
}

impl Code {
    fn link_image(&self) -> Option<&NativeImage> {
        self.image.as_deref().filter(|_| self.empty_bindings.is_some() && self.direct.is_none())
    }

    fn new(
        proof: Arc<VerifiedFragment>,
        executor: Arc<Executor>,
        image: Option<Arc<NativeImage>>,
        direct: Option<crate::direct::PublishedCode>,
    ) -> Result<Arc<Self>, StreamError> {
        let empty_bindings = proof
            .names()
            .is_empty()
            .then(|| BindingFrame::new(&proof, Vec::new()).map(Arc::new))
            .transpose()?;
        let source = image.as_ref().and_then(|i| i.source.clone());
        let routes = if direct.is_some() {
            proof
                .instructions()
                .iter()
                .enumerate()
                .filter_map(|(pc, i)| {
                    matches!(i.op, crate::Op::Call { .. } | crate::Op::Exit(_)).then_some(pc as u32)
                })
                .collect()
        } else {
            Vec::new()
        };
        let memory = proof.memory();
        let mixed = (image.is_none() && memory.iter().any(|s| s.atomic) && memory.iter().any(|s| !s.atomic))
            .then(|| crate::interpret::Interpreter::new(proof.clone()));
        let image_bytes = image.as_ref().map_or(0, |i| i.bytes().len()) + executor.mixed_image_bytes();
        Ok(Arc::new(Self {
            proof,
            direct,
            routes,
            empty_bindings,
            image_bytes,
            image,
            executor,
            mixed,
            source,
        }))
    }
}

// The verified target shape travels with the edit through staging and trial merge.
#[derive(Clone)]
struct CheckedEdit {
    edit: Edit,
    target_exits: Option<u32>,
}

struct Branch {
    parent: ObjectId,
    environment: ObjectId,
    activity: Option<ObjectId>,
    edits: Vec<CheckedEdit>,
}

type SharedFlow = Arc<ThreadLock<Flow>>;

struct Flow {
    head: u64,
    history: crate::flow::History,
    spare_tail: Option<Arc<EdgeDelta>>,
    program: VersionHandle,
    edges: EdgeTable,
    points: BTreeMap<ObjectId, Observation>,
    links: links::FlowLinks,
    waiting: BTreeMap<ObjectId, Exit>,
    branch: Option<Branch>,
    seed: Option<Run>,
}

impl Flow {
    fn publish_boundary(&mut self) {
        if self.edges.edits_pending() {
            self.edges.apply_boundary();
            self.links.boundary_published();
        }
    }
}

struct BindingWait {
    slot: Slot,
    access: Access,
    since: u64,
    summary: String,
    first: Option<Arc<dyn iface_environment::FragmentBindingWait>>,
}

#[derive(Clone)]
enum Position {
    Native,
    Edge {
        edge: Exit,
        selected: Target,
        since: Option<u64>,
    },
    Binding(Arc<BindingWait>),
    Reply {
        request: ObjectId,
        since: u64,
    },
    Fault {
        message: String,
        retry: bool,
    },
    Ended,
}

#[derive(Clone)]
struct CallSite {
    flow: ObjectId,
    environment: ObjectId,
    cursor: Cursor,
    bindings: Arc<BindingFrame>,
    returns: Vec<ValueType>,
    since: Option<u64>,
}

#[derive(Clone)]
struct Run {
    graph_admission: direct::Admission,
    retry_slot: Option<Slot>,
    caller: CallContext,
    flow: ObjectId,
    environment: ObjectId,
    cursor: Cursor,
    bindings: Option<Arc<BindingFrame>>,
    calls: Vec<CallSite>,
    position: Position,
}

impl Run {
    fn event_objects(&self) -> (ObjectId, ObjectId, ObjectId) {
        (self.flow.clone(), self.environment.clone(), self.caller.agent.clone())
    }

    fn caller(activity: &Activity) -> CallContext {
        CallContext {
            agent: activity.start.agent.clone(),
            activity: activity.id.clone(),
        }
    }

    fn started(
        activity: &Activity,
        flow: ObjectId,
        entry: ContentHash,
    ) -> Result<Self, StreamError> {
        let iface_activity::ResumeState::Stream {
            fragment,
            instruction,
            frame,
        } = &activity.resume
        else {
            return Err(StreamError::Conflict);
        };
        if *fragment != entry || *instruction != 0 {
            return Err(StreamError::Conflict);
        }
        let mut cursor = Cursor::new(entry);
        cursor.frame = NativeFrame::from_boundary(frame).ok_or(StreamError::Conflict)?;
        Ok(Self {
            graph_admission: direct::Admission::default(),
            retry_slot: None,
            caller: Self::caller(activity),
            flow,
            environment: activity.start.environment.clone(),
            cursor,
            bindings: None,
            calls: Vec::new(),
            position: Position::Native,
        })
    }

    fn edge(&self, activity: &ObjectId) -> Result<Boundary, StreamError> {
        let Position::Edge { edge, .. } = self.position else {
            return Err(StreamError::Running);
        };
        Ok(Boundary {
            activity: activity.clone(),
            flow: self.flow.clone(),
            edge,
            frame: self.cursor.frame.boundary(),
        })
    }

    fn can_edit_data(&self) -> bool {
        matches!(
            self.position,
            Position::Edge { .. } | Position::Fault { .. }
        )
    }
}

mod tickets;

enum GraphChange {
    Edit(CheckedEdit),
    Merge(Trial),
    Admit(ContentHash, u32),
}

#[derive(Default)]
pub struct StreamState {
    graph_changes: tickets::GraphTickets,
    codes: BTreeMap<ContentHash, Arc<Code>>,
    code_order: VecDeque<ContentHash>,
    image_bytes: usize,
    admissions: cache::Admissions,
    flows: BTreeMap<ObjectId, SharedFlow>,
    program_entries: BTreeMap<ObjectId, (u64, ObjectId, ContentHash)>,
    runs: BTreeMap<ObjectId, ActiveRun>,
}

pub(crate) struct PreparedChange {
    flow: SharedFlow,
    pub(crate) delta: EdgeDelta,
    edits: smallvec::SmallVec<[CheckedEdit; 1]>,
    merged: Option<SharedFlow>,
}

impl PreparedChange {
    pub(crate) fn publish(
        self,
        store: &dyn ObjectStore,
        clock: &dyn Clock,
        id: &ObjectId,
    ) -> Result<u64, ObjectError> {
        let write = phase_scope(Phase::ProviderWrite, || clock.now_ns());
        let (history, head, checkpoint, spare) = self.flow.with(|flow| {
            let checkpoint = flow.history.checkpoint().then(|| {
                let mut projected = flow.edges.clone();
                projected.stage(self.delta.clone());
                projected.encode()
            });
            (flow.history.clone(), flow.head, checkpoint, flow.spare_tail.take())
        });
        let (history, version) = history.write(store, id, head, &self.delta, checkpoint, spare)?;
        drop(write);
        let published_edits = self.edits.len();
        // A boundary may have advanced during the write. Apply the delta to
        // the current projection so the two updates are observed in order.
        self.flow.with(|flow| {
            flow.links.edited(&self.delta);
            flow.edges.stage(self.delta);
            flow.head = version;
            flow.spare_tail = core::mem::replace(&mut flow.history, history).into_spare();
            if let Some(branch) = &mut flow.branch {
                branch.edits.extend(self.edits);
            }
        });
        if let Some(merged) = self.merged {
            // Parent commits are ordered. Independent edits to the trial can
            // append to this prefix while the parent version is being written.
            merged.with(|f| {
                f.branch.as_mut().unwrap().edits.drain(..published_edits);
            });
        }
        Ok(version)
    }
}

impl StreamState {
    // The object manager orders provider operations. Only validation and the
    // graph index need the stream locks. The provider owns the delta until publication.
    pub(crate) fn prepare_graph(
        &mut self,
        id: &ObjectId,
        ticket: u64,
    ) -> Result<PreparedChange, ObjectError> {
        let change = self.graph_changes.take(id, ticket).ok_or(ObjectError::Unsupported)?;
        self.plan_change(id, change)
    }

    fn plan_change(&self, id: &ObjectId, change: GraphChange) -> Result<PreparedChange, ObjectError> {
        let flow = self.flows.get(id).cloned().ok_or(ObjectError::NotFound)?;
        let (edits, admit, merged) = match change {
            GraphChange::Admit(hash, count) => (smallvec::SmallVec::<[CheckedEdit; 1]>::new(), Some((hash, count)), None),
            GraphChange::Edit(edit) => (smallvec::smallvec![edit], None, None),
            GraphChange::Merge(trial) => {
                let source = self.flows.get(&trial.flow).ok_or(ObjectError::NotFound)?;
                let edits = source.with(|f| {
                    let b = f.branch.as_ref().ok_or(ObjectError::NotFound)?;
                    if &b.parent != id
                        || b.environment != trial.environment
                        || b.activity.as_ref() != Some(&trial.activity)
                    {
                        return Err(ObjectError::Conflict);
                    }
                    Ok(b.edits.iter().cloned().collect())
                })?;
                (edits, None, Some(source.clone()))
            }
        };
        let mut delta = EdgeDelta::default();
        flow.with(|f| {
            if let Some((hash, count)) = admit {
                delta.admit(&f.edges, hash, count);
            }
            for checked in &edits {
                f.edges.plan(&mut delta, &checked.edit, |_| checked.target_exits).map_err(|e| match e {
                    StreamError::Conflict => ObjectError::Conflict,
                    StreamError::UnknownObject => ObjectError::NotFound,
                    _ => ObjectError::InvalidData,
                })?;
            }
            Ok(())
        })?;
        Ok(PreparedChange {
            flow,
            delta,
            edits,
            merged,
        })
    }

    pub(crate) fn published(&self, id: &ObjectId) -> Option<u64> {
        self.flows.get(id).map(|f| f.with(|f| f.head))
    }

    pub(crate) fn forget_flow(&mut self, id: &ObjectId) {
        if let Some(flow) = self.flows.remove(id) {
            flow.with(|f| {
                f.links.invalidate();
                self.program_entries.remove(&f.program.revision().id)
            });
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Progress {
    Continue,
    Boundary(Exit),
    Waiting,
    Yielded,
    Ended,
}

enum Effect {
    Continue,
    Boundary(Exit),
    Code(Exit, String),
    Binding(Arc<BindingWait>),
    Reply(ObjectId),
    Fault(String, String),
    Pages(iface_object::BytePin),
    Yield,
    End,
}

/// Guest-clock boundaries from frame lookup through the last native instruction
/// under the region pins. A resumed slice retains its activity identity.
pub struct ExecutionSample<'a> {
    pub activity: &'a ObjectId,
    pub environment: &'a ObjectId,
    pub entered: u64,
    pub looked_up: u64,
    pub bound: u64,
    pub pinned: u64,
    pub ended: u64,
    pub released: u64,
    pub entries: u64,
    pub views: usize,
    pub copied_bytes: usize,
    pub published_pages: usize,
}

/// Whether an actual transfer crossed the Rust dispatcher. Missing clock data
/// leaves the count intact without introducing a synthetic duration.
#[derive(Clone, Copy)]
pub struct TransferSample<'a> {
    /// The verified interface name for a word call, or None for an edge.
    pub interface: Option<&'a str>,
    pub native: bool,
    pub ns: Option<u64>,
}


pub struct StreamRuntime<L> {
    submissions: Arc<ThreadLock<submissions::Submissions>>,
    stored_programs: bool,
    resource_owners: Option<Arc<dyn iface_object::AgentResourceOwners>>,
    execution_probe: Option<fn(ExecutionSample<'_>)>,
    agent_calls: Option<Arc<dyn iface_activity::AgentCallObserver>>,
    native_enabled: bool,
    native_steps: AtomicU64,
    interpreted_steps: AtomicU64,
    translation_ns: AtomicU64,
    current_cpu: fn() -> u32,
    services: StreamServices,
    state: Arc<L>,
    publish: Publish,
    direct_backend: Option<crate::direct::Backend>,
}

impl<L: Locked<StreamState> + Send + Sync> StreamRuntime<L> {
    pub fn install(
        services: StreamServices,
        publish: Publish,
        lock: impl FnOnce(StreamState) -> L,
    ) -> Result<Self, StreamError>
    where
        L: 'static,
    {
        let state = Arc::new(lock(StreamState::default()));
        let submissions = Arc::new(ThreadLock::new(submissions::Submissions::default()));
        services
            .objects
            .register(Box::new(FlowType {
                clock: services.clock.clone(),
                store: services.store.clone(),
                live: state.clone(),
                submissions: submissions.clone(),
            }))
            .map_err(fault)?;
        let admissions = Arc::downgrade(&state);
        services.environments.observe_binding_changes(Arc::new(move |env| {
            if let Some(state) = admissions.upgrade() {
                state.with(|s| s.admissions.invalidate_environment(env));
            }
        }));
        Ok(Self {
            current_cpu: || 0,
            submissions,
            stored_programs: false,
            resource_owners: None,
            native_enabled: true,
            execution_probe: None,
            agent_calls: None,
            native_steps: AtomicU64::new(0),
            interpreted_steps: AtomicU64::new(0),
            translation_ns: AtomicU64::new(0),
            services,
            state,
            publish,
            direct_backend: None,
        })
    }

    pub fn with_resource_owners(mut self, owners: Arc<dyn iface_object::AgentResourceOwners>) -> Self
    where
        L: 'static,
    {
        let state = Arc::downgrade(&self.submissions);
        owners.on_retirement(Arc::new(move |owner| {
            if let Some(state) = state.upgrade() {
                drop(state.with(|s| s.retire(&submissions::Owner::Agent(owner.random))));
            }
        }));
        let roots = Arc::downgrade(&self.submissions);
        let store = Arc::downgrade(&self.services.store);
        owners.register_resource_counter(Arc::new(move |owner| {
            match (roots.upgrade(), store.upgrade()) {
                (Some(roots), Some(store)) => roots.with(|s| s.usage(owner, store.as_ref())),
                _ => Default::default(),
            }
        }));
        self.resource_owners = Some(owners);
        self
    }

    pub fn with_current_cpu(mut self, cpu: fn() -> u32) -> Self {
        self.current_cpu = cpu;
        self
    }

    pub fn with_direct_backend(mut self, backend: Option<crate::direct::Backend>) -> Self {
        self.direct_backend = backend;
        self
    }

    pub fn with_agent_call_observer(
        mut self,
        observer: Option<Arc<dyn iface_activity::AgentCallObserver>>,
    ) -> Self {
        self.agent_calls = observer;
        self
    }

    pub fn with_execution_probe(mut self, probe: Option<fn(ExecutionSample<'_>)>) -> Self {
        self.execution_probe = probe;
        self
    }

    /// The program registry and stream service use the same version store.
    /// Other program providers continue to validate through the object registry.
    pub fn with_stored_programs(mut self) -> Self {
        self.stored_programs = true;
        self
    }

    /// Select once during assembly, before any fragment enters the cache.
    pub fn with_native_execution(mut self, enabled: bool) -> Self {
        assert!(
            self.state.with(|state| state.codes.is_empty()),
            "select execution mode before submitting fragments"
        );
        self.native_enabled = enabled;
        self
    }

    /// Execution intervals (including resumes) by executor, and native translation time.
    pub fn execution_counts(&self) -> (u64, u64, u64) {
        (
            self.native_steps.load(Ordering::Relaxed),
            self.interpreted_steps.load(Ordering::Relaxed),
            self.translation_ns.load(Ordering::Relaxed),
        )
    }

    fn translate_image(&self, proof: &VerifiedFragment) -> Result<Arc<NativeImage>, StreamError> {
        let translate = if self.direct_backend.is_some() && proof.instructions().len() <= 4096 {
            crate::x86::translate_direct
        } else {
            translate_tracked
        };
        translate(proof)
            .map(Arc::new)
            .map_err(StreamError::InvalidFragment)
    }

    fn publish_error(proof: &VerifiedFragment, error: ExecuteError) -> StreamError {
        let entry = crate::Diagnostic::new(
            proof.instructions()[0].line,
            format!("Failed to publish fragment machine code ({error:?})"),
        );
        StreamError::Fault(entry.report(&proof.text, "Check executable page resources and retry, optionally splitting the fragment into shorter parts."))
    }

    fn build_code(&self, proof: VerifiedFragment) -> Result<(Arc<Code>, u64), StreamError> {
        let proof = Arc::new(proof);
        if !self.native_enabled {
            let interpreter = Arc::new(crate::interpret::Interpreter::new(proof.clone()));
            return Ok((Code::new(proof, interpreter, None, None)?, 0));
        }
        let start = self.now();
        let image = self.translate_image(&proof)?;
        let (executor, handle) = if let Some(backend) = self
            .direct_backend
            .filter(|_| image.direct_body(0).is_some())
        {
            let (executor, handle) = (backend.publish)(image.clone(), &proof)
                .map_err(|e| Self::publish_error(&proof, e))?;
            (executor, Some(handle))
        } else {
            (
                (self.publish)(image.clone(), &proof)
                    .map_err(|e| Self::publish_error(&proof, e))?,
                None,
            )
        };
        let code = Code::new(proof, executor, Some(image), handle)?;
        let ns = self.now().saturating_sub(start);
        self.translation_ns.fetch_add(ns, Ordering::Relaxed);
        Ok((code, ns))
    }

    /// Resident translations are disposable. Source blocks and checked graph edits
    /// retain their identities, and running executors own independent strong references.
    pub fn reclaim_code_cache(&self) {
        let retired = self.state.with(|s| {
            s.image_bytes = 0;
            s.code_order.clear();
            core::mem::take(&mut s.codes)
        });
        // Dropping the last RX slice may synchronize page permissions across CPUs.
        drop(retired);
    }

    fn remember_code(&self, code: Arc<Code>) -> Arc<Code> {
        const MAX_FRAGMENTS: usize = 1024;
        const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
        let hash = code.proof.hash();
        let mut retired = Vec::new();
        let resident = self.state.with(|s| {
            if let Some(existing) = s.codes.get(&hash) {
                return existing.clone();
            }
            s.image_bytes += code.image_bytes;
            s.admissions.inventory = s.admissions.inventory.wrapping_add(1);
            s.codes.insert(hash, code.clone());
            s.code_order.push_back(hash);
            while s.codes.len() > MAX_FRAGMENTS || s.image_bytes > MAX_IMAGE_BYTES {
                let oldest = s.code_order.pop_front().expect("cached translation");
                let item = s.codes.remove(&oldest).expect("cached translation");
                s.image_bytes -= item.image_bytes;
                retired.push(item);
            }
            code.clone()
        });
        drop(retired);
        resident
    }

    fn code(&self, hash: ContentHash) -> Result<Arc<Code>, StreamError> {
        if let Some(code) = self.state.with(|s| s.codes.get(&hash).cloned()) {
            return Ok(code);
        }
        let source = self
            .services
            .store
            .get_block(hash)
            .map_err(|_| StreamError::UnknownObject)?;
        let text = core::str::from_utf8(&source).map_err(fault)?;
        let proof = crate::verify(text, &[]).map_err(fault)?;
        if proof.hash() != hash {
            return Err(StreamError::Conflict);
        }
        let (code, _) = self.build_code(proof)?;
        Ok(self.remember_code(code))
    }

    fn flow(&self, id: &ObjectId) -> Result<SharedFlow, StreamError> {
        self.state
            .with(|s| s.flows.get(id).cloned())
            .ok_or(StreamError::UnknownObject)
    }

    #[cfg(test)]
    pub(crate) fn suspended_binding(&self, id: &ObjectId) -> alloc::sync::Weak<BindingFrame> {
        self.state.with(|s| {
            let caller = s.runs[id].current.as_ref().unwrap().calls.last().unwrap();
            Arc::downgrade(&caller.bindings)
        })
    }

    #[cfg(test)]
    pub(crate) fn merge_with_intervening_edit(
        &self,
        trial: &Trial,
        parent: &ObjectId,
        edit: impl FnOnce(),
    ) -> Result<u64, ObjectError> {
        let merge = self.state.with(|s| s.plan_change(parent, GraphChange::Merge(trial.clone())))?;
        edit();
        merge.publish(self.services.store.as_ref(), self.services.clock.as_ref(), parent)
    }

    fn change_graph(&self, id: &ObjectId, change: GraphChange) -> Result<(), StreamError> {
        let _graph = phase_scope(Phase::Graph, || self.now());
        // Hand the provider an operation exactly once without holding the stream
        // lock across the object manager or its reentrant change listeners.
        let ticket = self.state.with(|s| s.graph_changes.reserve(id, change))?;
        self.submit_graph_change(id, ticket)
    }

    fn submit_graph_change(&self, id: &ObjectId, ticket: u64) -> Result<(), StreamError> {
        let update = phase_scope(Phase::UpdateObject, || self.now());
        let result = self.services.objects.update(
            id,
            ObjectData {
                bytes: ticket.to_le_bytes().to_vec(),
                references: Vec::new(),
            },
        );
        drop(update);
        let wake = self.state.with(|s| {
            s.graph_changes.cancel(ticket);
            result.map_err(|e| match e {
                ObjectError::Conflict => StreamError::Conflict,
                ObjectError::NotFound => StreamError::UnknownObject,
                ObjectError::InvalidData => StreamError::InvalidEdge,
                _ => fault(e),
            })?;
            Ok(s.flows
                .get_mut(id)
                .map(|flow| flow.with(|f| apply_at_wait(f, self.services.clock.as_ref())))
                .unwrap_or_default())
        })?;
        self.ready_edges(id, wake);
        Ok(())
    }
    pub fn revision(&self, flow: &ObjectId) -> Result<ObjectVersion, StreamError> {
        Ok(self.flow(flow)?.with(|f| f.program.revision().clone()))
    }
    fn now(&self) -> u64 {
        self.services.clock.now_ns()
    }
    fn measure(
        &self,
        kind: &'static str,
        cpu: u32,
        object: Option<&ObjectId>,
        activity: Option<&ObjectId>,
        value: u64,
    ) {
        if !self.services.measurements.enabled() {
            return;
        }
        self.measure_at(self.now(), kind, cpu, object, activity, value);
    }
    fn measure_at(
        &self,
        time_ns: u64,
        kind: &'static str,
        cpu: u32,
        object: Option<&ObjectId>,
        activity: Option<&ObjectId>,
        value: u64,
    ) {
        if !self.services.measurements.enabled() {
            return;
        }
        let _measurement = phase_scope(Phase::Measurement, || self.now());
        sampling::record_diagnostic(
            self.services.measurements.as_ref(), time_ns, cpu, kind, object, activity, value,
        );
    }
    fn id(&self, kind: &str) -> Result<ObjectId, StreamError> {
        ObjectId::generate(kind, self.services.entropy.as_ref()).map_err(fault)
    }
    fn event(
        &self,
        kind: &str,
        (source, environment, agent): (ObjectId, ObjectId, ObjectId),
        id: &ObjectId,
        attributes: Vec<Attribute>,
        content: Value,
    ) -> Result<Event, StreamError> {
        Ok(Event {
            id: self.id("event")?,
            kind: kind.into(),
            source,
            related: vec![id.clone(), environment, agent],
            time_ns: self.now(),
            cause: Some(Cause::Activity(id.clone())),
            attributes,
            content,
        })
    }
    fn emit(&self, event: Event) -> Result<(), StreamError> {
        self.services
            .events
            .publish(event)
            .map(|_| ())
            .map_err(fault)
    }

    fn register_flow(
        &self,
        edges: EdgeTable,
        branch: Option<Branch>,
        seed: Option<Run>,
    ) -> Result<ObjectId, StreamError> {
        let entry = edges.entry();
        let bytes = edges.encode();
        let history = crate::flow::History::new(self.services.store.as_ref(), &bytes);
        let created = self
            .services
            .objects
            .create(
                FLOW_KIND,
                ObjectData {
                    bytes,
                    references: Vec::new(),
                },
            )
            .map_err(|error| match error { ObjectError::NotFound => StreamError::UnknownObject, other => fault(other) })?;
        let head = created.version;
        let flow = created.id;
        let result = self.services.programs.register(Program {
            entry: Entry::Stream {
                flow: flow.clone(),
                fragment: entry,
            },
            interfaces: Vec::new(),
            origin: None,
            previous: None,
        });
        let revision = match result {
            Ok(revision) => revision,
            Err(error) => {
                self.services.objects.delete(&flow).map_err(fault)?;
                return Err(fault(error));
            }
        };
        let program = match self.services.objects.retain_version(&revision) {
            Ok(program) => program,
            Err(error) => {
                let program_cleanup = self.services.objects.delete(&revision.id);
                self.services.objects.delete(&flow).map_err(fault)?;
                program_cleanup.map_err(fault)?;
                return Err(fault(error));
            }
        };
        self.state.with(|s| {
            s.program_entries.insert(
                revision.id.clone(),
                (revision.version, flow.clone(), edges.entry()),
            );
            s.flows.insert(
                flow.clone(),
                Arc::new(ThreadLock::new(Flow {
                    head,
                    history,
                spare_tail: None,
                    program,
                    edges,
                    branch,
                    seed,
                    waiting: BTreeMap::new(),
                    points: BTreeMap::new(),
                    links: links::FlowLinks::default(),
                })),
            );
        });
        Ok(flow)
    }

    pub fn start(
        &self,
        flow: &ObjectId,
        environment: &ObjectId,
        agent: &ObjectId,
        parent: Option<ObjectId>,
    ) -> Result<ObjectId, StreamError> {
        self.start_with(flow, environment, agent, parent, None, None)
    }

    // Keep the child's terminal state and frame readable until its caller ends.
    pub(crate) fn launch_child(
        &self,
        flow: &ObjectId,
        environment: &ObjectId,
        caller: &CallContext,
        input: Option<&ObjectId>,
        entry: Option<(&ObjectVersion, ContentHash)>,
    ) -> Result<ObjectId, StreamError> {
        let id = self.start_with(
            flow,
            environment,
            &caller.agent,
            Some(caller.activity.clone()),
            input,
            entry,
        )?;
        let activities = &self.services.activities;
        if let Err(error) = activities.release(&id, ReleaseWhen::WithParent) {
            let _ = activities.cancel(&id);
            let _ = activities.release(&id, ReleaseWhen::WithParent);
            return Err(fault(error));
        }
        Ok(id)
    }

    fn start_with(
        &self,
        flow: &ObjectId,
        environment: &ObjectId,
        agent: &ObjectId,
        parent: Option<ObjectId>,
        input: Option<&ObjectId>,
        entry: Option<(&ObjectVersion, ContentHash)>,
    ) -> Result<ObjectId, StreamError> {
        let (program, cursor) = self.flow(flow)?.with(|f| {
            let program = match entry {
                Some((revision, fragment)) if fragment == f.edges.entry() => revision,
                Some(_) => return Err(StreamError::Conflict),
                None => f.program.revision(),
            };
            Ok((
                program.clone(),
                f.seed
                    .as_ref()
                    .map_or_else(|| Cursor::new(f.edges.entry()), |r| r.cursor.clone()),
            ))
        })?;
        self.services
            .activities
            .create_with_attachment(
                Start {
                    agent: agent.clone(),
                    program,
                    environment: environment.clone(),
                    input: input.cloned(),
                    cause: None,
                    parent,
                    resume: cursor.resume(),
                },
                StreamAttachment::empty(),
            )
            .map_err(fault)
    }

    fn take(&self, id: &ObjectId) -> Result<Run, StreamError> {
        self.take_for(id, StreamError::Running)
    }

    fn take_for(&self, id: &ObjectId, ended: StreamError) -> Result<Run, StreamError> {
        self.with_active_slot(id, ended, |slot| slot.take().ok_or(StreamError::Running))
    }
    fn put(&self, id: &ObjectId, run: Run) {
        let retired = self.state.with(|s| {
            if let Some(slot) = s.runs.get_mut(id) {
                slot.current = Some(run);
                return None;
            }
            // Termination can race a public boundary operation or a direct drive.
            // Its last published frame is final. Only release work done since checkout.
            s.clear_code_wait(id, &run.flow);
            Some(run)
        });
        if let Some(run) = retired {
            self.retire_cursor(id, run.cursor);
        }
    }
    fn with_run<T>(
        &self,
        id: &ObjectId,
        f: impl FnOnce(&mut Run) -> Result<T, StreamError>,
    ) -> Result<T, StreamError> {
        self.with_active_slot(id, StreamError::Running, |slot| {
            f(slot.current.as_mut().ok_or(StreamError::Running)?)
        })
    }

    fn after_deleted_admission(
        &self, activity: &ObjectId, cpu: u32, run: &mut Run,
        code: &Code, bindings: &Arc<BindingFrame>,
    ) -> Result<Option<Arc<BindingFrame>>, StreamError> {
        // Check existence only after the provider reports a missing operand.
        // Unknown providers or failures to read a live object cannot certify deletion.
        let deleted: Vec<_> = bindings.objects().iter().map(|r|
            matches!(self.services.objects.read(&r.object, None), Err(ObjectError::NotFound))
        ).collect();
        if !deleted.iter().any(|&d| d) { return Ok(None); }
        let publishing = run.cursor.publishing_atomics();
        let discarded = run.cursor.discard_deleted(&deleted)?;
        let mut changed = false;
        for (request, count) in bindings.objects().iter().zip(discarded) {
            if count == 0 { continue; }
            changed = true;
            let event = self.event("stream.deleted_write_discarded", run.event_objects(), activity,
                vec![attr("target", Value::Object(request.object.clone()))], Value::U64(count as u64))?;
            self.emit(event)?;
            self.measure("stream.deleted_write_discarded", cpu, Some(&request.object), Some(activity), count as u64);
        }
        if publishing {
            // Successful shared writes on other operands still need publication.
            return Ok(changed.then(|| bindings.clone()));
        }
        Ok(Some(Arc::new(bindings.after_deletion(&code.proof, &deleted)?)))
    }

    fn pinned_entry(&self, revision: &ObjectVersion) -> Result<Entry, StreamError> {
        // Registration already checked this immutable program's entry.
        // Keep deletion and other pinned revisions observable through the provider.
        let known = self.state.with(|s| {
            let (version, flow, fragment) = s.program_entries.get(&revision.id)?;
            (*version == revision.version && s.flows.contains_key(flow)).then(|| Entry::Stream {
                flow: flow.clone(),
                fragment: *fragment,
            })
        });
        if let Some(entry) = known {
            let current = if self.stored_programs {
                self.services.store.latest_version(&revision.id) == Ok(revision.version)
            } else {
                self.services
                    .objects
                    .list(&revision.id.kind)
                    .is_ok_and(|ids| ids.contains(revision))
            };
            if current {
                return Ok(entry);
            }
        }
        Ok(self.services.programs.read(revision).map_err(fault)?.entry)
    }

    fn attach(&self, activity: &Activity) -> Result<Run, StreamError> {
        let _attach = phase_scope(Phase::Attach, || self.now());
        // An existing run publishes its current frame and checks out under
        // one lock, including when another carrier already owns the cursor.
        let current = self.state.with(|s| {
            s.runs.get_mut(&activity.id).map(ActiveRun::take)
        });
        if let Some(current) = current {
            return current.ok_or(StreamError::Running);
        }
        let read = phase_scope(Phase::ProgramRead, || self.now());
        let entry = self.pinned_entry(&activity.start.program)?;
        drop(read);
        let Entry::Stream { flow, fragment } = entry else {
            return Err(StreamError::UnknownObject);
        };
        let attachment = self.attachment(&activity.id);
        self.state.with(|s| {
            if s.runs.contains_key(&activity.id) {
                return Ok(());
            }
            if attachment
                .as_ref()
                .is_some_and(|a| a.final_frame.get().is_some())
            {
                return Err(StreamError::Running);
            }
            let run = s
                .flows
                .get(&flow)
                .ok_or(StreamError::UnknownObject)?
                .with(|f| {
                    // Several program revisions can name the same flow and verified entry.
                    if f.edges.entry() != fragment {
                        return Err(StreamError::Conflict);
                    }
                    let run = if let Some(seed) = f.seed.take() {
                        Run {
                            flow,
                            environment: activity.start.environment.clone(),
                            caller: Run::caller(activity),
                            ..seed
                        }
                    } else {
                        let entry = match &activity.resume {
                            iface_activity::ResumeState::Stream {
                                fragment: entry, ..
                            } if attachment.as_ref().is_some_and(|a| a.external.is_some())
                                && f.edges.contains(*entry) =>
                            {
                                *entry
                            }
                            _ => fragment,
                        };
                        Run::started(activity, flow, entry)?
                    };
                    Ok(run)
                })?;
            s.runs
                .insert(activity.id.clone(), ActiveRun::new(run, attachment));
            Ok(())
        })?;
        // The executor can have been cancelled while its program was being read.
        // The terminal callback and this cold-path check cover both orders of insertion.
        match self.services.activities.get_shared(&activity.id) {
            Ok(latest) if !matches!(latest.state, ActivityState::Ended(_)) => self.take(&activity.id),
            _ => {
                self.close_run(&activity.id);
                Err(StreamError::Running)
            }
        }
    }

    /// Bytes in the published body belonging to a verified source instruction.
    pub fn native_instruction(&self, hash: ContentHash, pc: usize) -> Result<Option<Vec<u8>>, StreamError> {
        let code = self.code(hash)?;
        let (Some(image), Some(map)) = (&code.image, &code.source) else { return Ok(None) };
        let Some(&start) = map.starts.get(pc) else { return Ok(None) };
        let end = map.starts.get(pc + 1).copied().unwrap_or(map.end);
        Ok(image.bytes().get(start..end).map(|bytes| bytes.to_vec()))
    }

    pub fn step(&self, id: &ObjectId) -> Result<Progress, StreamError> {
        self.step_mode(id, false, &mut TransferObserver::default(), &mut None)
    }

    /// Observe the first shared-word entry and the end of the atomic work,
    /// before snapshot publication. A resumed step emits each endpoint once.
    pub fn step_observing_atomics(
        &self, id: &ObjectId, observe: &mut dyn FnMut(bool),
    ) -> Result<Progress, StreamError> {
        self.step_mode(id, false, &mut TransferObserver::default(), &mut Some(observe))
    }

    fn step_mode(
        &self,
        id: &ObjectId,
        drive: bool,
        observer: &mut TransferObserver,
        atomic_observer: &mut Option<&mut dyn FnMut(bool)>,
    ) -> Result<Progress, StreamError> {
        let read = phase_scope(Phase::ActivityRead, || self.now());
        let activity = self.services.activities.get_shared(id).map_err(fault)?;
        drop(read);
        let ActivityState::Running { cpu } = activity.state else {
            return Err(StreamError::Running);
        };
        let mut run = self.attach(&activity)?;
        let mut next_environment = None;
        let effect = loop {
            let reserved = run.cursor.contended.take();
            let executed = {
                let _locks = observer.audit.map(sampling::SamplingAudit::driver);
                self.execute(id, cpu, &mut run, drive, &mut next_environment, observer, atomic_observer)
            };
            let effect = match executed {
                Ok(effect) => effect,
                Err(StreamError::Running) if matches!(run.position, Position::Native) => run
                    .cursor
                    .contended
                    .clone()
                    .map_or(Effect::Yield, Effect::Pages),
                Err(e) => self.stop_fault(id, &mut run, format!("{e:?}"), false),
            };
            if let Some(pin) = reserved {
                // If an earlier pin now conflicts or the binding changed, abandon
                // the old position. Successful acquisition already consumed it.
                self.services.objects.cancel_page_wait(&pin.target.id, id);
            }
            if !drive || !matches!(effect, Effect::Continue) {
                break effect;
            }
            // A synchronous call and its return only exchange the active binding
            // frame. Keep the cursor on this carrier while it still owns the run.
            match self.services.activities.get_shared(id) {
                Ok(activity) if activity.state == (ActivityState::Running { cpu }) => {}
                status => {
                    self.put(id, run);
                    return Err(status.err().map(fault).unwrap_or(StreamError::Running));
                }
            }
        };
        let completed = match effect {
            Effect::Continue => Some(Progress::Continue),
            Effect::Boundary(edge) => Some(Progress::Boundary(edge)),
            _ => None,
        };
        if let Some(progress) = completed {
            self.put(id, run);
            return Ok(progress);
        }
        let resume = run.cursor.resume();
        // Publish the continuation before issuing a wait, wake, event or yield.
        // A synchronous event handler can already repair this saved state.
        if matches!(effect, Effect::Yield) {
            let flow = run.flow.clone();
            self.put(id, run);
            return self.yield_checkpoint(id, cpu, resume, &flow, observer);
        }
        // Parking for a reply uses the request identity. Only event-producing
        // effects need owned copies of the flow, environment and Agent names.
        if let Effect::Reply(request) = effect {
            self.put(id, run);
            return self.wait_for_reply(id, resume, request);
        }
        let meta = run.event_objects();
        self.put(id, run);
        self.apply_effect(id, cpu, resume, meta, effect, observer)
    }

    pub fn drive(&self, id: &ObjectId) -> Result<Progress, StreamError> {
        self.drive_observing_transfers(id, None)
    }

    pub fn drive_observing_transfers(
        &self,
        id: &ObjectId,
        observer: Option<&mut dyn FnMut(TransferSample<'_>)>,
    ) -> Result<Progress, StreamError> {
        self.drive_transfers(id, TransferObserver { callback: observer, ..Default::default() })
    }

    /// Run the same driver with a CPU-owned, bounded scalar collector.
    pub fn drive_profiled(
        &self, id: &ObjectId, profile: &mut sampling::TransferProfile, audit: &sampling::SamplingAudit,
    ) -> Result<Progress, StreamError> {
        loop {
            let progress = self.step_profiled(id, profile, audit)?;
            if !matches!(progress, Progress::Continue | Progress::Boundary(_)) {
                return Ok(progress);
            }
        }
    }

    /// Execute one driver slice using the same native admission and sample ring as a full drive.
    pub fn step_profiled(
        &self, id: &ObjectId, profile: &mut sampling::TransferProfile, audit: &sampling::SamplingAudit,
    ) -> Result<Progress, StreamError> {
        assert_eq!((self.current_cpu)(), profile.cpu);
        assert_eq!(audit.cpu(), profile.cpu);
        let mut observer = TransferObserver { profile: Some(profile), audit: Some(audit), callback: None };
        self.step_mode(id, true, &mut observer, &mut None)
    }

    fn drive_transfers(&self, id: &ObjectId, mut observer: TransferObserver) -> Result<Progress, StreamError> {
        loop {
            let progress = self.step_mode(id, true, &mut observer, &mut None)?;
            if !matches!(progress, Progress::Continue | Progress::Boundary(_)) {
                return Ok(progress);
            }
        }
    }

    fn stop_fault(&self, id: &ObjectId, run: &mut Run, message: String, retry: bool) -> Effect {
        run.position = Position::Fault {
            message: message.clone(),
            retry,
        };
        Effect::Fault(message, self.describe_run(id, run))
    }

    fn execute(
        &self,
        id: &ObjectId,
        cpu: u32,
        run: &mut Run,
        drive: bool,
        next_environment: &mut Option<BoundaryRevision>,
        observer: &mut TransferObserver,
        atomic_observer: &mut Option<&mut dyn FnMut(bool)>,
    ) -> Result<Effect, StreamError> {
        let mut admitted_environment = next_environment.take();
        let mut resumed_code = None;
        match &run.position {
            Position::Edge { edge, since, .. } => {
                let (edge, since) = (*edge, *since);
                let examined = self.now();
                // A controller (including a trial) may edit the outgoing edge
                // while the activity is stopped at this very boundary.
                let target = self.flow(&run.flow)?.with(|f| {
                    f.publish_boundary();
                    let target = f.edges.target(edge)?;
                    if target == Target::Open {
                        f.waiting.insert(id.clone(), edge);
                    } else {
                        f.waiting.remove(id);
                    }
                    Ok(target)
                })?;
                if target == Target::Open {
                    if since.is_none() {
                        self.measure_at(
                            examined,
                            "stream.code_missing",
                            cpu,
                            Some(&run.flow),
                            Some(id),
                            edge.number.into(),
                        );
                    }
                    run.position = Position::Edge {
                        edge,
                        selected: target,
                        since: Some(since.unwrap_or(examined)),
                    };
                    return Ok(Effect::Code(
                        edge,
                        self.describe_run(id, run),
                    ));
                }
                if let Some(start) = since {
                    self.measure(
                        "stream.code_wait_ns",
                        cpu,
                        Some(&run.flow),
                        Some(id),
                        self.now().saturating_sub(start),
                    );
                }
                match target {
                    Target::Fragment(hash) => {
                        // An explicit boundary can precede the first batched drive.
                        // Returning to the fragment proves reuse even when single
                        // stepping did not consult the native graph on the first lap.
                        if !matches!(run.graph_admission, direct::Admission::Ready)
                            && hash == edge.fragment
                        {
                            run.graph_admission = direct::Admission::Ready;
                        }
                        observer.instant(self, "stream.edge_selected", cpu, &run.flow, id, edge.number.into());
                        run.cursor.enter_fragment(hash);
                        run.bindings = None;
                        run.position = Position::Native;
                    }
                    Target::End => return self.return_or_finish(id, cpu, run),
                    Target::Open => unreachable!(),
                }
            }
            Position::Binding(wait) => return Ok(Effect::Binding(wait.clone())),
            Position::Reply { request, since } => {
                let since = *since;
                if let Some(reply) = self.services.environments.take_reply_result(id, request) {
                    let values = reply.map_err(fault)?;
                    let code = self.code(run.cursor.fragment)?;
                    run.cursor.reply(&code.proof, &values)?;
                    resumed_code = Some(code);
                    if let Some(observer) = &self.agent_calls {
                        observer.written_back(id, self.now());
                    }
                    run.position = Position::Native;
                    self.measure(
                        "environment.reply_wait_ns",
                        cpu,
                        Some(&run.environment),
                        Some(id),
                        self.now().saturating_sub(since),
                    );
                } else {
                    return Ok(Effect::Reply(request.clone()));
                }
            }
            Position::Fault { .. } => return Err(StreamError::Running),
            Position::Ended => return Ok(Effect::End),
            Position::Native => {}
        }
        let probe = self.execution_probe;
        let stamp = || probe.map(|_| self.now()).unwrap_or_default();
        let entered = stamp();
        let mut code = match resumed_code {
            Some(code) => code,
            None => self.code(run.cursor.fragment)?,
        };
        let looked_up = stamp();
        let loaded = run.bindings.is_none();
        if loaded {
            let load = phase_scope(Phase::BindFrame, || self.now());
            let (frame, revision) = self.fragment_frame_at(&code, &run.environment, admitted_environment.as_ref())?;
            admitted_environment = revision;
            frame.retain_targets(self.services.store.as_ref(), &mut run.cursor.target_pins)?;
            run.bindings = Some(frame);
            drop(load);
            observer.instant(self, "stream.fragment_enter", cpu, &run.flow, id, 1);
        }
        let mut bindings = run.bindings.as_ref().unwrap().clone();
        let bound = stamp();
        let retry = run.retry_slot.map(|slot| (self.now(), slot));
        let enter = phase_scope(Phase::Enter, || self.now());
        let mut pinned = 0;
        let mut ended = 0;
        let mut entries = 0;
        let capture = agent_base::timing::active();
        let linked = if drive
            && retry.is_none()
            && !run.cursor.has_checkpoint()
            && !bindings.shared_atomics
            && code.direct.is_some()
            && !code.routes.is_empty()
        {
            self.enter_direct(id, cpu, run, &code, &bindings, admitted_environment.as_ref(), loaded, observer)?
        } else if drive && run.cursor.pc == 0 && retry.is_none() && code.link_image().is_some() {
            self.enter_links(id, cpu, run, &code, observer)?.map(|(last, stop)| {
                let frame = last.empty_bindings.as_ref().unwrap().clone();
                (last, frame, stop)
            })
        } else {
            None
        };
        let direct_stop = linked.and_then(|(last, frame, stop)| {
            code = last;
            bindings = frame;
            run.bindings = Some(bindings.clone());
            entries = 1;
            run.cursor.copied_bytes = 0;
            run.cursor.published_pages = 0;
            pinned = bound;
            ended = stamp();
            (!matches!(stop, NativeStop::PrivatePage(_))).then_some(stop)
        });
        if direct_stop == Some(NativeStop::TransferBatch) {
            return Ok(Effect::Continue);
        }
        let stop = if let Some(stop) = direct_stop {
            self.native_steps.fetch_add(1, Ordering::Relaxed);
            stop
        } else {
            loop {
                let result = bindings.enter_for(
                    code.executor.as_ref(),
                    code.source.as_deref(),
                    code.mixed.as_ref(),
                    &run.environment,
                    self.services.pins.as_ref(),
                    Some(id),
                    &mut run.cursor,
                    probe.is_some() || capture,
                    atomic_observer,
                    |event| match event {
                        EntryEvent::Enter => {
                            if probe.is_some() { pinned = self.now(); }
                        }
                        EntryEvent::Primary(count) | EntryEvent::Mixed(count) => {
                            entries = count;
                            if probe.is_some() { ended = self.now(); }
                            if count != 0 {
                                let native = matches!(event, EntryEvent::Primary(_)) && code.image.is_some();
                                let steps = if native { &self.native_steps } else { &self.interpreted_steps };
                                steps.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    },
                );
                if result != Err(StreamError::UnknownObject) { break result?; }
                let Some(next) = self.after_deleted_admission(id, cpu, run, &code, &bindings)? else {
                    return Err(StreamError::UnknownObject);
                };
                bindings = next;
                run.bindings = Some(bindings.clone());
            }
        };
        drop(enter);
        if capture {
            agent_base::timing::mark(agent_base::timing::tracepoint::stream::STORE_EXITS, entries.saturating_sub(1), 0);
            agent_base::timing::mark(agent_base::timing::tracepoint::stream::COPIED_REGION_BYTES, run.cursor.copied_bytes as u64, 0);
            agent_base::timing::mark(agent_base::timing::tracepoint::stream::DIRTY_PAGES, run.cursor.published_pages as u64, 0);
        }
        if let Some(observe) = probe {
            observe(ExecutionSample {
                activity: id,
                environment: &run.environment,
                entered,
                looked_up,
                bound,
                pinned,
                ended,
                released: self.now(),
                entries,
                views: bindings.views().len(),
                copied_bytes: run.cursor.copied_bytes,
                published_pages: run.cursor.published_pages,
            });
        }
        if let Some((at, slot)) = retry {
            self.measure_at(
                at,
                "environment.binding_retry",
                cpu,
                Some(&run.environment),
                Some(id),
                slot.into(),
            );
            run.retry_slot = None;
        }
        if let NativeStop::Return(pc) = stop
            && run.cursor.stack.is_empty()
        {
            if !matches!(
                code.proof.instructions().get(pc as usize).map(|i| &i.op),
                Some(crate::Op::Return)
            ) {
                return Err(StreamError::InvalidEdge);
            }
            return self.return_or_finish(id, cpu, run);
        }
        if let NativeStop::Interface(pc) = stop {
            use crate::execution::BuiltinStop;
            let measure = observer.collecting(self.services.measurements.enabled());
            let start = observer.start(self.services.clock.as_ref(), measure);
            let result = bindings.call_builtin(&code.proof, pc, &mut run.cursor, &run.caller, || self.now());
            if (measure || observer.active()) && !matches!(result, Ok(BuiltinStop::Other)) {
                let _sampling = observer.audit.map(sampling::SamplingAudit::enter);
                if let Ok(call) = code.proof.interface_call(pc)
                    && let Some(kernel_name) = bindings.builtin_name(call.name)
                {
                    let end = start.map(|_| self.now());
                    let ns = start.zip(end).and_then(|(s, e)| e.checked_sub(s));
                    // Diagnostics cover returned, pending and failed provider calls, using
                    // the bound kernel name. Transfer observers identify the source interface.
                    if measure { observer.kernel_call(self, end, ns, cpu, &run.caller, kernel_name); }
                    if matches!(result, Ok(BuiltinStop::Complete)) {
                        let interface = &code.proof.names()[call.name].name;
                        observer.transfer(TransferSample { interface: Some(interface), native: false, ns }, false);
                    }
                }
            }
            match result? {
                BuiltinStop::Complete => return Ok(Effect::Continue),
                BuiltinStop::Pending(request, since) => {
                    run.position = Position::Reply {
                        request: request.clone(),
                        since,
                    };
                    return Ok(Effect::Reply(request));
                }
                BuiltinStop::Other => {}
            }
            let call = code.proof.interface_call(pc).map_err(fault)?;
            if let Some(interface) = bindings.interface(call.name) {
                run.cursor.pc = pc;
                let (since, invocation) = self.invoke_bound(
                    id, &run.caller, interface, &mut call.argument_values(&run.cursor.frame),
                )?;
                return self.after_call(
                    id,
                    run,
                    &code.proof,
                    since,
                    invocation,
                    matches!(
                        interface.implementor,
                        iface_environment::Implementor::Agent(_)
                    ),
                );
            }
        }
        match run.cursor.stopped(&code.proof, &bindings, stop)? {
            StopAction::Edge(edge) => self.arrive(
                id,
                cpu,
                run,
                edge,
                drive && code.direct.is_some(),
                next_environment,
                observer,
            ),
            StopAction::Checkpoint => Ok(Effect::Yield),
            StopAction::Fault(reason) => Ok(self.stop_fault(id, run, reason, true)),
            StopAction::Access { slot, detail } => self.access(id, run, slot, detail, self.now()),
        }
    }

    fn arrive(
        &self,
        id: &ObjectId,
        cpu: u32,
        run: &mut Run,
        edge: Exit,
        drive_direct: bool,
        next_environment: &mut Option<BoundaryRevision>,
        observer: &mut TransferObserver,
    ) -> Result<Effect, StreamError> {
        let start = observer.start(self.services.clock.as_ref(), false);
        let _boundary = phase_scope(Phase::Boundary, || self.now());
        let before = agent_base::timing::now();
        let (target, points, revision) = self.flow(&run.flow)?.with(|flow| {
            flow.publish_boundary();
            let target = flow.edges.target(edge)?;
            let points: Vec<_> = flow
                .points
                .values()
                .filter(|p| p.edge == edge)
                .cloned()
                .collect();
            let revision =
                (drive_direct && points.is_empty() && matches!(target, Target::Fragment(_)))
                    .then(|| BoundaryRevision::capture(&flow.links.generation));
            Ok((target, points, revision))
        })?;
        observer.instant(self, "stream.boundary", cpu, &run.flow, id, 1);
        // This is the real boundary: queued flow edits are already visible.
        // A pending rebind or an observation still requires the published cursor.
        if let (Target::Fragment(hash), Some(flow)) = (target, revision)
            && let Some(env) = self
                .services
                .environments
                .boundary_revision(&run.environment)
            && flow.current()
            && env.current()
        {
            observer.instant(self, "stream.edge_selected", cpu, &run.flow, id, edge.number.into());
            run.cursor.enter_fragment(hash);
            run.bindings = None;
            run.position = Position::Native;
            *next_environment = Some(env);
            self.observe_dispatch(None, start, observer);
            Self::record_slow_boundary(before, run.cursor.published_pages);
            return Ok(Effect::Continue);
        }
        run.position = Position::Edge {
            edge,
            selected: target,
            since: None,
        };
        for point in points {
            self.capture(id, run, &point)?;
        }
        self.services
            .environments
            .boundary(&run.environment)
            .map_err(fault)?;
        self.observe_dispatch(None, start, observer);
        Self::record_slow_boundary(before, run.cursor.published_pages);
        Ok(Effect::Boundary(edge))
    }

    fn observe_dispatch(&self, interface: Option<&str>, start: Option<u64>, observer: &mut TransferObserver) {
        if observer.active() {
            let _sampling = observer.audit.map(sampling::SamplingAudit::enter);
            let ns = start.and_then(|s| self.now().checked_sub(s));
            observer.transfer(TransferSample { interface, native: false, ns }, false);
        }
    }

    fn record_slow_boundary(start: u64, dirty_pages: usize) {
        if agent_base::timing::active() {
            let end = agent_base::timing::now();
            agent_base::timing::at(end, agent_base::timing::tracepoint::stream::RETURNS_PER_BOUNDARY, 1, dirty_pages as u64);
            if dirty_pages != 0 {
                agent_base::timing::at(
                    end,
                    agent_base::timing::tracepoint::stream::DIRTY_EDGE_DISPATCH_NS,
                    end.saturating_sub(start),
                    dirty_pages as u64,
                );
            }
            agent_base::timing::at(
                end,
                agent_base::timing::tracepoint::stream::DISPATCH_BOUNDARY_NS,
                end.saturating_sub(start),
                dirty_pages as u64,
            );
        }
    }

    fn capture(&self, id: &ObjectId, run: &Run, point: &Observation) -> Result<(), StreamError> {
        let mut fields = edge_fields(point.edge);
        fields.push(attr("point", Value::Object(point.id.clone())));
        for (i, capture) in point.fields.iter().enumerate() {
            let value = match capture {
                Capture::Register(n) => Value::U64(
                    *run.cursor
                        .frame
                        .words
                        .get(usize::from(*n))
                        .ok_or(StreamError::Conflict)?,
                ),
                Capture::Vector(n) => Value::Bytes(
                    run.cursor
                        .frame
                        .vectors
                        .get(usize::from(*n))
                        .ok_or(StreamError::Conflict)?
                        .to_vec(),
                ),
                Capture::Region {
                    name,
                    offset,
                    length,
                } => {
                    let env = self.services.environments.as_ref();
                    let slot = env.find(&run.environment, name).map_err(fault)?;
                    let mut bytes = read_buffer(*length)?;
                    env.read_region(&run.environment, slot, *offset, &mut bytes)
                        .map_err(fault)?;
                    Value::Bytes(bytes)
                }
            };
            fields.push(attr(&format!("field.{i}"), value));
        }
        self.emit(self.event("stream.observation", run.event_objects(), id, fields, Value::Unit)?)
    }

    fn access(
        &self,
        id: &ObjectId,
        run: &mut Run,
        slot: Slot,
        access: Access,
        since: u64,
    ) -> Result<Effect, StreamError> {
        let frame = run.bindings.as_ref().ok_or(StreamError::Conflict)?.clone();
        let binding = frame.binding(slot)?;
        if matches!(binding.target, BindingTarget::Open(_)) {
            let code = self.code(run.cursor.fragment)?;
            let summary = summary::binding(id, run, &code.proof, &binding.name, &access);
            let first = self.services.environments.clone()
                .fragment_binding_wait(&run.environment, slot).map_err(fault)?;
            let wait = Arc::new(BindingWait { slot, access, since, summary, first });
            run.position = Position::Binding(wait.clone());
            return Ok(Effect::Binding(wait));
        }
        run.position = Position::Native;
        match (&binding.target, access) {
            (BindingTarget::Region(_), Access::Memory { .. }) => Ok(Effect::Continue),
            (BindingTarget::Interface(interface), Access::Call(args)) => {
                let code = self.code(run.cursor.fragment)?;
                let (since, invocation) =
                    self.invoke_bound(id, &run.caller, interface, &mut args.into_iter())?;
                self.after_call(
                    id,
                    run,
                    &code.proof,
                    since,
                    invocation,
                    matches!(
                        interface.implementor,
                        iface_environment::Implementor::Agent(_)
                    ),
                )
            }
            _ => Err(StreamError::Conflict),
        }
    }

    fn invoke_bound(
        &self,
        id: &ObjectId,
        caller: &CallContext,
        interface: &Interface,
        args: &mut dyn ExactSizeIterator<Item = Value>,
    ) -> Result<(u64, iface_environment::Invocation), StreamError> {
        let _setup = phase_scope(Phase::CallSetup, || self.now());
        let since = self.now();
        if let Some(observer) = &self.agent_calls
            && matches!(&interface.implementor, iface_environment::Implementor::Agent(_))
        {
            observer.dispatched(id, since);
        }
        let invocation = self.services.environments.prepare_bound_call(caller, interface, args).map_err(fault)?;
        Ok((since, invocation))
    }

    fn after_call(
        &self,
        id: &ObjectId,
        run: &mut Run,
        proof: &VerifiedFragment,
        since: u64,
        invocation: iface_environment::Invocation,
        agent_call: bool,
    ) -> Result<Effect, StreamError> {
        match invocation {
            iface_environment::Invocation::Outcome(CallOutcome::Returned(values)) => {
                run.cursor.reply(proof, &values)?;
                if agent_call && let Some(observer) = &self.agent_calls {
                    observer.written_back(id, self.now());
                }
                Ok(Effect::Continue)
            }
            iface_environment::Invocation::Outcome(CallOutcome::Pending(request)) => {
                run.position = Position::Reply {
                    request: request.clone(),
                    since,
                };
                Ok(Effect::Reply(request))
            }
            iface_environment::Invocation::Stream(call) => {
                let depth = run.cursor.call_depth();
                if depth >= crate::MAX_CALL_DEPTH {
                    return Ok(self.stop_fault(id, run, crate::STACK_OVERFLOW.into(), true));
                }
                let mut next = self.call_cursor(&call)?;
                next.caller_depth = depth + 1;
                self.measure_at(
                    since,
                    "environment.stream_call_start",
                    (self.current_cpu)(),
                    Some(&call.environment),
                    Some(id),
                    run.calls.len() as u64 + 1,
                );
                run.calls.push(CallSite {
                    flow: core::mem::replace(&mut run.flow, call.flow),
                    environment: core::mem::replace(&mut run.environment, call.environment),
                    cursor: core::mem::replace(&mut run.cursor, next),
                    bindings: run.bindings.take().ok_or(StreamError::Conflict)?,
                    returns: call.returns,
                    since: Some(since),
                });
                Ok(Effect::Continue)
            }
        }
    }

    fn call_cursor(
        &self,
        call: &iface_environment::StreamInvocation,
    ) -> Result<Cursor, StreamError> {
        if !self
            .flow(&call.flow)?
            .with(|f| f.edges.contains(call.entry))
        {
            return Err(StreamError::UnknownObject);
        }
        let mut cursor = Cursor::new(call.entry);
        if call.arguments.len() > cursor.frame.words.len()
            || call.returns.len() > cursor.frame.words.len()
            || call
                .returns
                .iter()
                .any(|k| !matches!(k, ValueType::I64 | ValueType::U64))
        {
            return Err(StreamError::Conflict);
        }
        for (dst, arg) in cursor.frame.words.iter_mut().zip(&call.arguments) {
            *dst = match arg {
                Value::U64(n) => *n,
                Value::I64(n) => *n as u64,
                _ => return Err(StreamError::Conflict),
            };
        }
        Ok(cursor)
    }

    fn return_or_finish(
        &self,
        id: &ObjectId,
        cpu: u32,
        run: &mut Run,
    ) -> Result<Effect, StreamError> {
        let _ret = phase_scope(Phase::Return, || self.now());
        let Some(call) = run.calls.last() else {
            run.position = Position::Ended;
            return Ok(Effect::End);
        };
        if call.returns.len() > run.cursor.frame.words.len() {
            return Err(StreamError::Conflict);
        }
        let values = call
            .returns
            .iter()
            .zip(run.cursor.frame.words)
            .map(|(kind, w)| match kind {
                ValueType::U64 => Ok(Value::U64(w)),
                ValueType::I64 => Ok(Value::I64(w as i64)),
                _ => Err(StreamError::Conflict),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let proof = self.code(call.cursor.fragment)?.proof.clone();
        run.calls
            .last_mut()
            .unwrap()
            .cursor
            .reply(&proof, &values)?;
        let call = run.calls.pop().unwrap();
        if let Some(since) = call.since {
            let end = self.now();
            if agent_base::timing::active() && !call.bindings.objects().is_empty() {
                agent_base::timing::mark(agent_base::timing::tracepoint::stream::REGION_INTERFACE_NS, end.saturating_sub(since), 0);
            }
            self.measure_at(end, "environment.stream_call_ns", cpu, Some(&run.environment), Some(id), end.saturating_sub(since));
        }
        run.flow = call.flow;
        run.environment = call.environment;
        run.bindings = Some(call.bindings);
        run.cursor = call.cursor;
        run.position = Position::Native;
        Ok(Effect::Continue)
    }

    fn yield_checkpoint(
        &self, id: &ObjectId, cpu: u32, resume: iface_activity::ResumeState,
        flow: &ObjectId, observer: &mut TransferObserver,
    ) -> Result<Progress, StreamError> {
        self.services.activities.yield_ready(id, resume).map_err(fault)?;
        observer.instant(self, "stream.checkpoint", cpu, flow, id, 1);
        Ok(Progress::Yielded)
    }

    fn wait_for_reply(
        &self,
        id: &ObjectId,
        resume: iface_activity::ResumeState,
        request: ObjectId,
    ) -> Result<Progress, StreamError> {
        let activities = self.services.activities.as_ref();
        activities.wait(id, resume, WaitCondition::InterfaceReply(request.clone())).map_err(fault)?;
        if self.services.environments.reply_ready(id, &request)
            || self.with_run(id, |r| {
                Ok(matches!(&r.position, Position::Reply { request: q, .. } if q == &request))
            }) == Ok(false)
        {
            activities.signal(&WaitCondition::InterfaceReply(request));
        }
        Ok(Progress::Waiting)
    }

    fn apply_effect(
        &self,
        id: &ObjectId,
        cpu: u32,
        resume: iface_activity::ResumeState,
        meta: (ObjectId, ObjectId, ObjectId),
        effect: Effect,
        observer: &mut TransferObserver,
    ) -> Result<Progress, StreamError> {
        let (flow, env, agent) = meta;
        let activities = self.services.activities.as_ref();
        match effect {
            Effect::Continue => Ok(Progress::Continue),
            Effect::Boundary(edge) => Ok(Progress::Boundary(edge)),
            Effect::Binding(wait) => {
                // The continuation already owns this wait if another carrier resumes
                // the activity while the missing-binding event is being delivered.
                let slot = wait.slot;
                let since = wait.since;
                let access = match &wait.first {
                    Some(first) => first.access(id, resume.clone(), wait.access.clone(), &wait.summary),
                    None => self.services.environments.access_with_summary(
                        &env, slot, id, resume.clone(), wait.access.clone(), Some(&wait.summary),
                    ),
                };
                if matches!(access, Ok(BindingAccess::Waiting(_))) {
                    return Ok(Progress::Waiting);
                }
                let mut run = self.take(id)?;
                let filled = access.map_err(fault).and_then(|access| {
                    let BindingAccess::Bound(binding) = access else {
                        unreachable!()
                    };
                    run.bindings
                        .as_ref()
                        .ok_or(StreamError::Conflict)?
                        .fill(&self.code(run.cursor.fragment)?.proof, binding)
                });
                let filled = filled.and_then(|frame| {
                    frame.retain_targets(self.services.store.as_ref(), &mut run.cursor.target_pins)?;
                    Ok(frame)
                });
                let effect = match filled {
                    Ok(bindings) => {
                        run.bindings = Some(Arc::new(
                            bindings.prepare_builtins(self.services.environments.as_ref()),
                        ));
                        run.retry_slot = Some(slot);
                        run.position = Position::Native;
                        self.measure(
                            "environment.binding_wait_ns",
                            cpu,
                            Some(&env),
                            Some(id),
                            self.now().saturating_sub(since),
                        );
                        Effect::Continue
                    }
                    Err(e) => self.stop_fault(id, &mut run, format!("{e:?}"), true),
                };
                self.put(id, run);
                self.apply_effect(id, cpu, resume, (flow, env, agent), effect, observer)
            }
            Effect::Pages(pin) => {
                // Release can call wake inside wait_for_pages. Publish our
                // continuation and its one-shot condition before registering.
                let condition = WaitCondition::Event {
                    subscription: self.id("stream-page-wait")?,
                };
                activities
                    .wait(id, resume, condition.clone())
                    .map_err(fault)?;
                let waiter = id.clone();
                let service = self.services.activities.clone();
                let expected = condition.clone();
                let wake = Arc::new(move || {
                    service.interrupt_wait(&waiter, &expected);
                });
                if let Err(error) = self.services.objects.wait_for_pages(&pin, id, wake) {
                    activities.interrupt_wait(id, &condition);
                    return Err(fault(error));
                }
                if !activities
                    .get_shared(id)
                    .is_ok_and(|a| !matches!(a.state, ActivityState::Ended(_)))
                {
                    self.services.objects.cancel_page_wait(&pin.target.id, id);
                }
                self.measure(
                    if pin.write {
                        "stream.write_lease_wait"
                    } else {
                        "stream.read_lease_wait"
                    },
                    cpu,
                    Some(&pin.target.id),
                    Some(id),
                    1,
                );
                Ok(Progress::Waiting)
            }
            Effect::Yield => self.yield_checkpoint(id, cpu, resume, &flow, observer),
            Effect::Code(edge, summary) => {
                let condition = WaitCondition::Code {
                    flow: flow.clone(),
                    edge,
                };
                let iface_activity::ResumeState::Stream { frame, .. } = &resume else {
                    return Err(StreamError::Conflict);
                };
                let mut fields = edge_fields(edge);
                fields.push(attr("summary", Value::Text(summary)));
                for (i, word) in frame.registers.iter().enumerate() {
                    fields.push(attr(&format!("r{}", 8 + i), Value::U64(*word)));
                }
                activities
                    .wait(id, resume, condition.clone())
                    .map_err(fault)?;
                if self.target(&flow, edge)? != Target::Open {
                    activities.signal(&condition);
                } else {
                    self.emit(self.event("stream.code_missing", (flow, env, agent), id, fields, Value::Unit)?)?;
                }
                Ok(Progress::Waiting)
            }
            Effect::Reply(request) => self.wait_for_reply(id, resume, request),
            Effect::Fault(reason, summary) => {
                let condition = WaitCondition::StreamFault {
                    activity: id.clone(),
                };
                activities
                    .wait(id, resume, condition.clone())
                    .map_err(fault)?;
                if self.with_run(id, |r| Ok(matches!(r.position, Position::Fault { .. })))? {
                    self.emit(self.event(
                        "stream.fault",
                        (flow, env, agent),
                        id,
                        vec![attr("summary", Value::Text(summary))],
                        Value::Text(reason),
                    )?)?;
                } else {
                    activities.signal(&condition);
                }
                Ok(Progress::Waiting)
            }
            Effect::End => {
                let external = self.external_call(id);
                if let Err(error) = activities.finish(id, EndState::Completed(None)) {
                    if activities
                        .get_shared(id)
                        .is_ok_and(|a| matches!(a.state, ActivityState::Ended(_)))
                    {
                        self.close_run(id);
                    }
                    return Err(fault(error));
                }
                // A caller woken for its reply can immediately release the child.
                let emitted =
                    self.event("stream.end", (flow, env, agent), id, Vec::new(), Value::Unit).and_then(|e| self.emit(e));
                self.close_run(id);
                if let Some(call) = external {
                    let iface_activity::ResumeState::Stream { frame, .. } = &resume else {
                        return Err(StreamError::Conflict);
                    };
                    call.complete(activities, id, Ok(&frame.registers));
                }
                emitted?;
                Ok(Progress::Ended)
            }
        }
    }

    pub fn describe(&self, id: &ObjectId) -> Result<String, StreamError> {
        // Creation publishes the activity before the first carrier attaches a run.
        let activity = self.services.activities.get_shared(id).map_err(|error| {
            if error == iface_activity::ActivityError::Unknown {
                StreamError::UnknownObject
            } else {
                fault(error)
            }
        })?;
        match self.inspect_run(
            id,
            |run, _| Ok(Ok(run.clone())),
            |frame| Err(summary::ended(id, frame)),
            || Ok(Err(summary::without_frame(&activity))),
        )? {
            Ok(run) => Ok(self.describe_run(id, &run)),
            Err(description) => Ok(description),
        }
    }

    fn describe_run(&self, id: &ObjectId, run: &Run) -> String {
        summary::describe(id, run, |hash| self.code(hash).ok())
    }

    pub fn read_frame(&self, id: &ObjectId) -> Result<BoundaryFrame, StreamError> {
        self.inspect_run(
            id,
            |r, _| {
                if r.can_edit_data() || matches!(r.position, Position::Ended) {
                    Ok(r.cursor.frame.boundary())
                } else {
                    Err(StreamError::Running)
                }
            },
            |f| f.frame.boundary(),
            || Err(StreamError::UnknownObject),
        )
    }
    pub fn read_region(
        &self,
        id: &ObjectId,
        name: &str,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), StreamError> {
        self.with_region(id, name, |env, e, slot| {
            env.read_region(e, slot, offset, dst)
        })
    }
    pub fn write_region(
        &self,
        id: &ObjectId,
        name: &str,
        offset: u64,
        src: &[u8],
    ) -> Result<(), StreamError> {
        self.with_region(id, name, |env, e, slot| {
            env.write_region(e, slot, offset, src)
        })
    }
    fn with_region<T>(
        &self,
        id: &ObjectId,
        name: &str,
        f: impl FnOnce(
            &dyn Environments,
            &ObjectId,
            Slot,
        ) -> Result<T, iface_environment::EnvironmentError>,
    ) -> Result<T, StreamError> {
        let run = self.take(id)?;
        let result = if run.can_edit_data() {
            let env = self.services.environments.as_ref();
            env.find(&run.environment, name)
                .and_then(|slot| f(env, &run.environment, slot))
                .map_err(fault)
        } else {
            Err(StreamError::Running)
        };
        self.put(id, run);
        result
    }

    pub fn repair(
        &self,
        id: &ObjectId,
        replacement: Option<ContentHash>,
    ) -> Result<(), StreamError> {
        let mut r = self.take_for(id, StreamError::Conflict)?;
        let result = (|| {
            let Position::Fault { ref message, retry } = r.position else {
                return Err(StreamError::Conflict);
            };
            if let Some(hash) = replacement {
                let code = self.code(hash)?;
                self.change_graph(&r.flow, GraphChange::Admit(hash, code.proof.exits().len() as u32))?;
                r.cursor.enter_fragment(hash);
                r.bindings = None;
            } else if !retry {
                return Err(StreamError::Fault(message.clone()));
            }
            r.position = Position::Native;
            Ok(())
        })();
        self.put(id, r);
        result?;
        self.services
            .activities
            .signal(&WaitCondition::StreamFault {
                activity: id.clone(),
            });
        Ok(())
    }

    pub fn reply(
        &self,
        id: &ObjectId,
        request: &ObjectId,
        sender: &ObjectId,
        values: &[Value],
    ) -> Result<(), StreamError> {
        match self
            .services
            .environments
            .reply(id, request, sender, values)
        {
            Ok(()) => return Ok(()),
            Err(iface_kernel::CallError::UnknownInterface) => {}
            Err(error) => return Err(fault(error)),
        }
        let mut run = self.take_for(id, StreamError::Conflict)?;
        let result = (|| {
            let Position::Reply {
                request: ref wanted,
                since,
            } = run.position
            else {
                return Err(StreamError::Conflict);
            };
            if wanted != request {
                return Err(StreamError::Conflict);
            }
            run.cursor
                .reply(&self.code(run.cursor.fragment)?.proof, values)?;
            self.measure(
                "environment.reply_wait_ns",
                0,
                Some(&run.environment),
                Some(id),
                self.now().saturating_sub(since),
            );
            run.position = Position::Native;
            Ok(())
        })();
        self.put(id, run);
        result?;
        self.services
            .activities
            .signal(&WaitCondition::InterfaceReply(request.clone()));
        Ok(())
    }
    pub fn end(&self, id: &ObjectId) -> Result<(), StreamError> {
        self.services.activities.cancel(id).map_err(fault)?;
        self.close_run(id);
        Ok(())
    }

    fn ready_edges(&self, flow: &ObjectId, edges: Vec<(ObjectId, Exit, u64)>) {
        for (activity, edge, at) in edges {
            self.measure_at(
                at,
                "stream.code_filled",
                (self.current_cpu)(),
                Some(flow),
                Some(&activity),
                edge.number.into(),
            );
            self.services.activities.signal(&WaitCondition::Code {
                flow: flow.clone(),
                edge,
            });
        }
    }
}

pub struct StreamCallBackend<L>(pub alloc::sync::Weak<StreamRuntime<L>>);
impl<L: Locked<StreamState> + Send + Sync> EntryExecutor for StreamCallBackend<L> {
    fn launch(
        &self,
        caller: &CallContext,
        revision: &ObjectVersion,
        entry: &Entry,
        environment: &ObjectId,
        input: Option<&ObjectId>,
    ) -> Result<ObjectId, ObjectError> {
        let Entry::Stream { flow, fragment } = entry else {
            return Err(ObjectError::InvalidData);
        };
        self.0
            .upgrade()
            .ok_or(ObjectError::NotFound)?
            .launch_child(
                flow,
                environment,
                caller,
                input,
                Some((revision, *fragment)),
            )
            .map_err(|e| match e {
                StreamError::UnknownObject => ObjectError::NotFound,
                StreamError::Conflict | StreamError::Running => ObjectError::Conflict,
                _ => ObjectError::InvalidData,
            })
    }
    fn execute(&self, activity: &Activity) -> Result<(), String> {
        let runtime = self.0.upgrade().ok_or("stream runtime closed")?;
        if let Err(e) = runtime.drive(&activity.id) {
            runtime
                .services
                .activities
                .finish(&activity.id, EndState::Failed(format!("{e:?}")))
                .map_err(|e| format!("{e:?}"))?;
        }
        Ok(())
    }

    fn terminated(&self, activity: &Activity, result: &EndState) {
        let Some(runtime) = self.0.upgrade() else {
            return;
        };
        // When driven directly, finish can call us before emitting activity.state.
        // The returning stream publishes stream.end and then releases this run.
        if matches!(result, EndState::Completed(_))
            && runtime.state.with(|s| {
                s.runs
                    .get(&activity.id)
                    .and_then(|slot| slot.current.as_ref())
                    .is_some_and(|r| matches!(r.position, Position::Ended))
            })
        {
            return;
        }
        runtime.terminated_run(activity);
        let reason = match result {
            EndState::Failed(message) => message.clone(),
            EndState::Cancelled => "child activity cancelled".into(),
            EndState::Completed(_) => return,
        };
        if let Some(call) = runtime.external_call(&activity.id) {
            call.complete(
                runtime.services.activities.as_ref(),
                &activity.id,
                Err(iface_kernel::CallError::Failed(reason)),
            );
        }
    }
}

impl<L: Locked<StreamState> + Send + Sync> iface_environment::StreamCalls for StreamCallBackend<L> {
    fn start_call(
        &self,
        caller: &CallContext,
        call: iface_environment::StreamInvocation,
    ) -> Result<ObjectId, iface_kernel::CallError> {
        let runtime = self
            .0
            .upgrade()
            .ok_or(iface_kernel::CallError::UnknownInterface)?;
        let fail = |e| iface_kernel::CallError::Failed(format!("{e:?}"));
        let cursor = runtime.call_cursor(&call).map_err(fail)?;
        let program = runtime.revision(&call.flow).map_err(fail)?;
        let activities = runtime.services.activities.as_ref();
        let attachment = Arc::new(StreamAttachment {
            external: Some(Arc::new(ExternalStreamCall::new(
                caller.activity.clone(),
                call.returns,
            ))),
            ..Default::default()
        });
        let child = activities
            .create_with_attachment(
                Start {
                    agent: caller.agent.clone(),
                    program,
                    environment: call.environment,
                    input: None,
                    cause: None,
                    parent: Some(caller.activity.clone()),
                    resume: cursor.resume(),
                },
                attachment,
            )
            .map_err(|e| iface_kernel::CallError::Failed(format!("{e:?}")))?;
        if let Err(e) = activities.release(&child, ReleaseWhen::WithParent) {
            let _ = activities.cancel(&child);
            let _ = activities.release(&child, ReleaseWhen::Now);
            return Err(iface_kernel::CallError::Failed(format!("{e:?}")));
        }
        Ok(iface_environment::stream_reply_id(&child))
    }

    fn reply_ready(&self, caller: &ObjectId, child: &ObjectId) -> bool {
        self.0
            .upgrade()
            .and_then(|rt| rt.external_call(child))
            .is_some_and(|call| call.ready(caller))
    }

    fn take_reply(
        &self,
        caller: &ObjectId,
        child: &ObjectId,
    ) -> Option<Result<Vec<Value>, iface_kernel::CallError>> {
        self.0.upgrade()?.external_call(child)?.take(caller)
    }
}

fn attr(name: &str, value: Value) -> Attribute {
    Attribute {
        name: name.into(),
        value,
    }
}
fn edge_fields(edge: Exit) -> Vec<Attribute> {
    vec![
        attr("fragment", Value::Bytes(edge.fragment.0.to_vec())),
        attr("exit", Value::U64(edge.number.into())),
    ]
}
pub(crate) fn read_buffer(length: u64) -> Result<Vec<u8>, StreamError> {
    let length = usize::try_from(length).map_err(fault)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(fault)?;
    bytes.resize(length, 0);
    Ok(bytes)
}

fn apply_at_wait(flow: &mut Flow, clock: &dyn Clock) -> Vec<(ObjectId, Exit, u64)> {
    if flow.waiting.is_empty() {
        return Vec::new();
    }
    let now = clock.now_ns();
    flow.publish_boundary();
    let mut wake = Vec::new();
    flow.waiting.retain(|activity, edge| {
        if flow.edges.target(*edge) == Ok(Target::Open) {
            true
        } else {
            wake.push((activity.clone(), *edge, now));
            false
        }
    });
    wake
}

impl<L: Locked<StreamState> + Send + Sync> StreamRuntime<L> {
    fn verify_submission(
        &self,
        text: &str,
        env: &ObjectId,
    ) -> Result<VerifiedFragment, StreamError> {
        let start = self.now();
        let proof = verify_in_environment(text, env, self.services.environments.as_ref())
            .map_err(|e| StreamError::InvalidFragment(e.submission(text)))?;
        self.measure(
            "stream.verify_ns",
            (self.current_cpu)(),
            Some(env),
            None,
            self.now().saturating_sub(start),
        );
        if !proof.names().is_empty() {
            let slots = proof
                .names()
                .iter()
                .map(|name| match name.state {
                    crate::BindingState::Open(Some(slot))
                    | crate::BindingState::Interface(slot)
                    | crate::BindingState::Region { slot, .. } => Ok(slot),
                    crate::BindingState::Open(None) => Err(StreamError::Conflict),
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.services
                .environments
                .remember_fragment_slots(env, proof.hash(), slots)
                .map_err(fault)?;
            // The verifier has already declared the names. Cache a checked
            // snapshot here so the first boundary may admit its successor
            // without declaring bindings or opening objects speculatively.
            let envs = self.services.environments.as_ref();
            if let Some(revision) = envs.boundary_revision(env)
                && let Ok(Some(bindings)) = envs.fragment_bindings(env, proof.hash())
                && let Ok(frame) = BindingFrame::new(&proof, bindings)
                && revision.current()
            {
                let prepared = Arc::new(frame.prepare_builtins(envs));
                self.state.with(|s| {
                    s.admissions
                        .remember_frame(env, proof.hash(), revision, prepared)
                });
            }
        }
        Ok(proof)
    }

    fn hold_submission(&self, owner: &submissions::Owner, fragment: &Fragment) -> Result<(), StreamError> {
        let (hash, pin) = self.services.store.put_reclaimable_block_pinned(fragment.text.as_bytes()).map_err(fault)?;
        if hash != fragment.hash {
            return Err(StreamError::Conflict);
        }
        let logical = match self.services.store.clone().activate_block_root(hash) {
            Ok(logical) => logical,
            Err(ObjectError::Unsupported) => pin,
            Err(error) => return Err(fault(error)),
        };
        drop(self.submissions.with(|s| s.remember(owner, hash, fragment.text.len(), logical)));
        Ok(())
    }
}

impl<L: Locked<StreamState> + Send + Sync> ProgramStreams for StreamRuntime<L> {
    fn open_submission_batch(&self) -> Result<iface_stream::SubmissionBatch, StreamError> {
        submissions::Submissions::open(&self.submissions)
    }
    fn submit_scoped(&self, batch: &iface_stream::SubmissionBatch, text: &str, env: &ObjectId) -> Result<Fragment, StreamError> {
        self.scoped_submission(batch, env)?.submit(text)
    }
    fn activity_attachment(&self) -> iface_activity::ActivityAttachment {
        StreamAttachment::empty()
    }

    fn submit_for_agent(&self, owner: &ObjectId, text: &str, env: &ObjectId) -> Result<Fragment, StreamError> {
        if owner.kind != "agent" {
            return Err(StreamError::UnknownObject);
        }
        let owners = self.resource_owners.as_ref().ok_or(StreamError::UnknownObject)?;
        let held = submissions::Owner::Agent(owner.random);
        let fragment = Submission::new(self, &held, env).submit(text)?;
        if !owners.is_live(owner) {
            drop(self.submissions.with(|s| s.retire(&held)));
            return Err(StreamError::UnknownObject);
        }
        Ok(fragment)
    }

    fn submit_batch(&self, batch: &iface_stream::SubmissionBatch, sources: &[&str], env: &ObjectId) -> Result<Vec<Fragment>, StreamError> {
        self.scoped_submission(batch, env)?.submit_batch(sources)
    }
    fn create(&self, entry: ContentHash, environment: &ObjectId) -> Result<ObjectId, StreamError> {
        let code = self.code(entry)?;
        self.fragment_frame(&code, environment)?;
        let flow = self.register_flow(
            EdgeTable::new(entry, code.proof.exits().len() as u32),
            None,
            None,
        )?;
        Ok(flow)
    }
    fn target(&self, flow: &ObjectId, edge: Exit) -> Result<Target, StreamError> {
        self.flow(flow)?.with(|f| f.edges.target(edge))
    }
    fn edit(&self, id: &ObjectId, edit: Edit) -> Result<(), StreamError> {
        let target = match edit {
            Edit::Append { fragment, .. }
            | Edit::Insert { fragment, .. }
            | Edit::Replace { fragment, .. }
            | Edit::Redirect { target: fragment, .. } => Some(fragment),
            Edit::Disconnect { .. } => None,
        };
        let _graph = phase_scope(Phase::Graph, || self.now());
        let ticket = self.state.with(|state| {
            if !state.flows.contains_key(id) {
                return Err(StreamError::UnknownObject);
            }
            let target_exits = match target {
                Some(hash) => match state.codes.get(&hash) {
                    Some(code) => Some(code.proof.exits().len() as u32),
                    None => return Ok(None),
                },
                None => None,
            };
            let change = CheckedEdit { edit: edit.clone(), target_exits };
            state.graph_changes.reserve(id, GraphChange::Edit(change)).map(Some)
        })?;
        let ticket = match ticket {
            Some(ticket) => ticket,
            None => {
                // A historical body can outlive its resident translation. Load
                // it outside the lock, preserving the normal admission check.
                let code = self.code(target.expect("uncached edit target"))?;
                let target_exits = Some(code.proof.exits().len() as u32);
                self.state.with(|state| state.graph_changes.reserve(id, GraphChange::Edit(CheckedEdit { edit, target_exits })))?
            }
        };
        self.submit_graph_change(id, ticket)
    }
    fn advance_boundary(&self, boundary: Boundary) -> Result<Target, StreamError> {
        let frame = NativeFrame::from_boundary(&boundary.frame).ok_or(StreamError::Conflict)?;
        self.with_run(&boundary.activity, |run| {
            let Position::Edge { edge, selected, .. } = run.position else {
                return Err(StreamError::Running);
            };
            if run.flow != boundary.flow || edge != boundary.edge {
                return Err(StreamError::Conflict);
            }
            run.cursor.frame = frame;
            Ok(selected)
        })
    }
    fn boundary(&self, id: &ObjectId) -> Result<Boundary, StreamError> {
        self.with_run(id, |r| r.edge(id))
    }
    fn write_frame(&self, id: &ObjectId, frame: BoundaryFrame) -> Result<(), StreamError> {
        let frame = NativeFrame::from_boundary(&frame).ok_or(StreamError::Conflict)?;
        self.with_run(id, |r| {
            if !r.can_edit_data() {
                return Err(StreamError::Running);
            }
            r.cursor.frame = frame;
            Ok(())
        })
    }
    fn observe(&self, id: &ObjectId, point: Observation) -> Result<(), StreamError> {
        self.flow(id)?.with(|flow| {
            flow.edges.target(point.edge)?;
            for field in &point.fields {
                match field {
                    Capture::Register(n) | Capture::Vector(n) if *n >= 8 => {
                        return Err(StreamError::Conflict);
                    }
                    Capture::Region {
                        name,
                        offset,
                        length,
                    } if name.is_empty() || offset.checked_add(*length).is_none() => {
                        return Err(StreamError::Conflict);
                    }
                    _ => {}
                }
            }
            if flow.points.contains_key(&point.id) {
                return Err(StreamError::Conflict);
            }
            flow.links.observation_changed(point.edge.fragment);
            flow.points.insert(point.id.clone(), point);
            Ok(())
        })
    }
    fn unobserve(&self, id: &ObjectId, point: &ObjectId) -> Result<(), StreamError> {
        self.flow(id)?
            .with(|f| {
                let removed = f.points.remove(point);
                if let Some(point) = &removed {
                    f.links.observation_changed(point.edge.fragment);
                }
                removed
            })
            .map(|_| ())
            .ok_or(StreamError::UnknownObject)
    }
    fn fork_trial(&self, id: &ObjectId) -> Result<Trial, StreamError> {
        let parent = self.take(id)?;
        let result = (|| {
            let Position::Edge { edge, .. } = parent.position else {
                return Err(StreamError::Running);
            };
            if !parent.calls.is_empty() {
                return Err(StreamError::Conflict);
            }
            let mut edges = self.flow(&parent.flow)?.with(|f| f.edges.clone());
            edges.apply_boundary();
            let selected = edges.target(edge)?;
            let environment = self
                .services
                .environments
                .fork(&parent.environment, ForkMode::TrialCopyOnWrite)
                .map_err(fault)?;
            let branch = Branch {
                parent: parent.flow.clone(),
                environment: environment.clone(),
                activity: None,
                edits: Vec::new(),
            };
            let seed = Run {
                graph_admission: direct::Admission::default(),
                environment: environment.clone(),
                position: Position::Edge {
                    edge,
                    selected,
                    since: None,
                },
                bindings: None,
                ..parent.clone()
            };
            let flow = match self.register_flow(edges, Some(branch), Some(seed)) {
                Ok(flow) => flow,
                Err(e) => {
                    self.services
                        .environments
                        .destroy(&environment)
                        .map_err(fault)?;
                    return Err(e);
                }
            };
            let activity =
                match self.start(&flow, &environment, &parent.caller.agent, Some(id.clone())) {
                    Ok(id) => id,
                    Err(e) => {
                        let revision = self.revision(&flow)?;
                        self.services.objects.delete(&revision.id).map_err(fault)?;
                        self.services.objects.delete(&flow).map_err(fault)?;
                        self.services
                            .environments
                            .destroy(&environment)
                            .map_err(fault)?;
                        self.state.with(|s| s.forget_flow(&flow));
                        return Err(e);
                    }
                };
            self.flow(&flow)?.with(|f| {
                f.branch.as_mut().unwrap().activity = Some(activity.clone());
            });
            if let Ok(child) = self.services.activities.get_shared(&activity)
                && matches!(child.state, ActivityState::Ended(_))
            {
                self.terminated_run(&child);
            }
            Ok(Trial {
                flow,
                environment,
                activity,
            })
        })();
        self.put(id, parent);
        result
    }
    fn commit_edits(&self, trial: &Trial, main: &ObjectId) -> Result<(), StreamError> {
        self.change_graph(main, GraphChange::Merge(trial.clone()))
    }
    fn discard_trial(&self, trial: Trial) -> Result<(), StreamError> {
        let (flow, mut run) = self.state.with(|s| {
            let f = s.flows.get(&trial.flow).ok_or(StreamError::UnknownObject)?;
            if !f.with(|f| {
                f.branch.as_ref().is_some_and(|b| {
                    b.environment == trial.environment
                        && b.activity.as_ref() == Some(&trial.activity)
                })
            }) || s
                .runs
                .get(&trial.activity)
                .is_some_and(|slot| slot.current.is_none())
            {
                return Err(StreamError::Conflict);
            }
            // Reserve both the graph and its activity before calling external
            // services. An edit, commit or dispatcher step cannot use a partial trial.
            let flow = s.flows.remove(&trial.flow).unwrap();
            let run = s.runs.entry(trial.activity.clone()).or_default().take();
            Ok((flow, run))
        })?;
        let result = (|| {
            if let Some(run) = run.as_mut() {
                run.cursor.finish_atomic()?;
            }
            let activities = self.services.activities.as_ref();
            if !matches!(
                activities.get(&trial.activity).map_err(fault)?.state,
                ActivityState::Ended(_)
            ) {
                activities.cancel(&trial.activity).map_err(fault)?;
            }
            match self.services.environments.destroy(&trial.environment) {
                Ok(()) | Err(EnvironmentError::Unknown) => {}
                Err(e) => return Err(fault(e)),
            }
            let program = flow.with(|f| f.program.revision().id.clone());
            for id in [&program, &trial.flow] {
                match self.services.objects.delete(id) {
                    Ok(()) | Err(ObjectError::NotFound) => {}
                    Err(e) => return Err(fault(e)),
                }
            }
            Ok(())
        })();
        let retired = self.state.with(|s| {
            if result.is_err() {
                s.flows.insert(trial.flow, flow);
                if let Some(slot) = s.runs.get_mut(&trial.activity) {
                    if run.is_some() {
                        slot.current = run;
                        return None;
                    }
                    s.runs.remove(&trial.activity);
                }
            } else {
                s.runs.remove(&trial.activity);
                flow.with(|f| s.program_entries.remove(&f.program.revision().id));
            }
            if let Some(r) = &run {
                s.clear_code_wait(&trial.activity, &r.flow);
            }
            run
        });
        if let Some(run) = retired {
            self.retire_cursor(&trial.activity, run.cursor);
        }
        if result.is_ok() {
            let _ = self
                .services
                .activities
                .release(&trial.activity, ReleaseWhen::Now);
        }
        result
    }
}
