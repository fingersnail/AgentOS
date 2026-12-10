//! An immutable graph of verified entries and binding snapshots. Only route
//! data is prepared here. Instructions stay in their original RX allocation.
use super::*;
use smallvec::SmallVec;
use crate::direct::{Block, Graph, Registers, Route, RouteKind, Trace};
use iface_environment::{BoundaryRevision, Implementor, PinRequest};

fn phase(start: u64, label: &'static str) -> u64 {
    let end = agent_base::timing::now();
    agent_base::timing::at(end, label, end.saturating_sub(start), 0);
    end
}

/// A graph with observation filters or region views has a setup cost even
/// when its entry is visited only once. Use ordinary verified entries on
/// the first pass. A loop, a later invocation, or a full transfer batch has
/// enough work to justify looking ahead. This state never authorizes a route.
#[derive(Clone, Default)]
pub(super) enum Admission {
    #[default]
    New,
    FirstPass { entry: ContentHash, remaining: usize },
    Ready,
}

impl Admission {
    fn defer(&mut self, hash: ContentHash) -> bool {
        if let Self::FirstPass { entry, remaining } = self {
            if hash != *entry && *remaining > 0 {
                *remaining -= 1;
                return true;
            }
            *self = Self::Ready;
        }
        false
    }
}

struct Context {
    flow: ObjectId,
    env: ObjectId,
    flow_epoch: BoundaryRevision,
    fixed_entry: Option<ContentHash>,
    route_guard: Option<links::Dependencies>,
    env_epoch: BoundaryRevision,
}

struct Node {
    context: usize,
    code: Arc<Code>,
    frame: Arc<BindingFrame>,
}

pub(super) struct Plan {
    members: Members,
    contexts: SmallVec<[Context; 2]>,
    has_targets: bool,
    weight: usize,
    graph: Box<dyn Graph>,
    // Homogeneous graphs use their entry frame directly.
    pages: Option<GraphPages>,
}

/// Region indices in each verified fragment are local to its binding frame.
/// The native entry takes just one ordered lease set for the whole group.
struct GraphPages {
    requests: SmallVec<[PinRequest; 2]>,
}

impl GraphPages {
    fn new(frames: &[Node]) -> Option<Self> {
        let first = frames[0].frame.objects();
        if frames.iter().all(|n| n.frame.objects() == first) {
            return None;
        }
        let mut requests: SmallVec<[PinRequest; 2]> = frames.iter().flat_map(|n| n.frame.objects().iter().cloned()).collect();
        requests.sort_unstable_by(|a, b| a.object.cmp(&b.object));
        requests.dedup_by(|later, first| {
            if later.object == first.object {
                first.write |= later.write;
                true
            } else {
                false
            }
        });
        Some(Self { requests })
    }

    fn index(&self, request: &PinRequest) -> usize {
        self.requests.binary_search_by(|p| p.object.cmp(&request.object))
            .expect("each local request belongs to the group")
    }
}

impl Plan {
    pub(super) fn weight(&self) -> usize {
        self.weight
    }

    pub(super) fn entry(
        &self,
        flow: &ObjectId,
        env: &ObjectId,
        hash: ContentHash,
        frame: &Arc<BindingFrame>,
    ) -> Option<usize> {
        let context = self.contexts.iter().position(|c| &c.flow == flow && &c.env == env)?;
        let index = self.members.index.find(&self.members.nodes, context, hash)?;
        Arc::ptr_eq(frame, &self.members.nodes[index].frame).then_some(index)
    }

    pub(super) fn environments(&self) -> impl Iterator<Item = &ObjectId> {
        self.contexts.iter().map(|c| &c.env)
    }

    pub(super) fn contexts(&self) -> impl Iterator<Item = (u128, u128)> + '_ {
        self.contexts.iter().map(|c| (c.flow.random, c.env.random))
    }

    pub(super) fn current(&self) -> bool {
        self.contexts.iter().all(|c| c.env_epoch.current()
            && match &c.route_guard {
                Some(dependencies) => dependencies.reusable(),
                None => c.flow_epoch.current(),
            })
    }
}

// The builder is bounded to 64 nodes. Open addressing keeps look-ahead
// and interior continuation lookup allocation-free at this bound.
struct NodeIndex([u8; 128]);

impl NodeIndex {
    fn slot(context: usize, hash: ContentHash) -> usize {
        (usize::from(hash.0[0]) ^ context) & 127
    }

    fn find(&self, nodes: &[Node], context: usize, hash: ContentHash) -> Option<usize> {
        let mut slot = Self::slot(context, hash);
        loop {
            let index = usize::from(self.0[slot].checked_sub(1)?);
            let node = &nodes[index];
            if node.context == context && node.code.proof.hash() == hash {
                return Some(index);
            }
            slot = (slot + 1) & 127;
        }
    }

    fn insert(&mut self, context: usize, hash: ContentHash, index: usize) {
        let mut slot = Self::slot(context, hash);
        while self.0[slot] != 0 {
            slot = (slot + 1) & 127;
        }
        self.0[slot] = (index + 1) as u8;
    }
}

struct Members {
    nodes: SmallVec<[Node; 4]>,
    index: NodeIndex,
}

struct Builder<'a, L> {
    service: &'a StreamRuntime<L>,
    contexts: SmallVec<[Context; 2]>,
    flows: SmallVec<[SharedFlow; 2]>,
    nodes: SmallVec<[Node; 4]>,
    index: NodeIndex,
    complete_dependencies: bool,
    routes: SmallVec<[Route; 4]>,
}

impl<L: Locked<StreamState> + Send + Sync> Builder<'_, L> {
    fn push_context(
        &mut self,
        flow: &ObjectId,
        env: &ObjectId,
        live: SharedFlow,
        admitted: Option<BoundaryRevision>,
    ) -> Option<usize> {
        let Some((epoch, fixed_entry, nodes, edges)) = live.with(|f| {
            let (members, exits) = f.edges.route_sizes();
            (!f.edges.edits_pending()).then(|| (
                BoundaryRevision::capture(&f.links.generation),
                (members == 1 && exits == 0).then(|| f.edges.entry()), members, exits,
            ))
        }) else {
            self.complete_dependencies = false;
            return None;
        };
        let env_epoch = admitted
            .filter(BoundaryRevision::current)
            .or_else(|| self.service.services.environments.boundary_revision(env));
        let Some(env_epoch) = env_epoch else {
            self.complete_dependencies = false;
            return None;
        };
        let index = self.contexts.len();
        if index == 0 {
            self.nodes.reserve(nodes.clamp(2, 64));
            self.routes.reserve(edges.clamp(1, 64));
        }
        self.contexts.push(Context {
            flow: flow.clone(),
            env: env.clone(),
            flow_epoch: epoch,
            fixed_entry,
            route_guard: None,
            env_epoch,
        });
        self.flows.push(live);
        Some(index)
    }

    fn node(
        &mut self,
        state: &mut StreamState,
        context: usize,
        hash: ContentHash,
    ) -> Option<usize> {
        if let Some(index) = self.index.find(&self.nodes, context, hash)
        {
            return Some(index);
        }
        if self.nodes.len() >= 64 {
            return None;
        }
        let code = state.codes.get(&hash)?.clone();
        code.direct.as_ref()?;
        let frame = admitted_frame(state, &code, &self.contexts[context])?;
        if frame.shared_atomics {
            return None;
        }
        let index = self.nodes.len();
        self.index.insert(context, hash, index);
        self.nodes.push(Node {
            context,
            code,
            frame,
        });
        Some(index)
    }

    // Traverse the reachable exits of one binding context under one snapshot.
    // State precedes flow in the lock order used when attaching an activity.
    // No provider callbacks or RX publication run under either lock.
    fn local_edges(&mut self, first: usize, budget: &mut usize) -> usize {
        let context = self.nodes[first].context;
        // A call-only group has no local edge to resolve under either lock.
        let local = self.nodes[first..].iter().take_while(|node| node.context == context);
        if local.clone().all(|node| node.code.proof.exits().is_empty()) {
            return first + local.count();
        }
        let flow = self.flows[context].clone();
        self.service.state.with(|state| {
            flow.with(|f| {
                let mut source = first;
                while source < self.nodes.len() && self.nodes[source].context == context {
                    let code = self.nodes[source].code.clone();
                    for &pc in &code.routes {
                        if *budget == 0 {
                            return source + 1;
                        }
                        let crate::Op::Exit(number) = code.proof.instructions()[pc as usize].op
                        else {
                            continue;
                        };
                        *budget -= 1;
                        let edge = Exit {
                            fragment: code.proof.hash(),
                            number,
                        };
                        if !f.points.values().any(|point| point.edge == edge)
                            && let Ok(Target::Fragment(hash)) = f.edges.target(edge)
                            && let Some(target) = self.node(state, context, hash)
                        {
                            self.routes.push(Route {
                                source,
                                pc,
                                target,
                                kind: RouteKind::Edge,
                            });
                        }
                    }
                    source += 1;
                }
                source
            })
        })
    }

    fn call_target(&mut self, source: usize, name: usize) -> Option<usize> {
        let n = &self.nodes[source];
        let interface = n.frame.interface(name)?;
        let crate::Expected::Interface(types) = &n.code.proof.names()[name].expected else {
            return None;
        };
        if !types.matches(&interface.signature) {
            return None;
        }
        let Implementor::Stream {
            flow,
            entry,
            environment,
        } = &interface.implementor
        else {
            return None;
        };
        let hash = *entry;
        let context = if let Some(index) = self
            .contexts
            .iter()
            .position(|c| c.flow == *flow && c.env == *environment)
        {
            index
        } else {
            let (flow, env) = (flow.clone(), environment.clone());
            let Ok(live) = self.service.flow(&flow) else {
                self.complete_dependencies = false;
                return None;
            };
            self.push_context(&flow, &env, live, None)?
        };
        if let Some(index) = self.index.find(&self.nodes, context, hash)
        {
            return Some(index);
        }
        if self.contexts[context].fixed_entry.map_or_else(
            || !self.flows[context].with(|f| f.edges.contains(hash)),
            |entry| entry != hash,
        ) {
            return None;
        }
        self.service.state.with(|s| self.node(s, context, hash))
    }

    fn finish(&mut self, backend: crate::direct::Backend) -> Option<Plan> {
        let mut first = 0;
        let mut budget = 1024;
        while first < self.nodes.len() && budget > 0 {
            let end = self.local_edges(first, &mut budget);
            for source in first..end {
                let code = self.nodes[source].code.clone();
                if code.proof.names().is_empty() {
                    continue;
                }
                // One binding snapshot fixes the target for a name at every call
                // site in this node. The registers still belong to each instruction.
                let mut last_target = None;
                for &pc in &code.routes {
                    if budget == 0 {
                        break;
                    }
                    let crate::Op::Call {
                        name,
                        arguments,
                        results,
                    } = &code.proof.instructions()[pc as usize].op
                    else {
                        continue;
                    };
                    budget -= 1;
                    if arguments.len() > 8 || results.len() > 8 {
                        continue;
                    }
                    if let ([], [result], Some(operation)) = (
                        arguments.as_slice(), results.as_slice(), self.nodes[source].frame.native_word(*name),
                    ) {
                        self.routes.push(Route {
                            source,
                            pc,
                            target: source,
                            kind: RouteKind::Word { operation, result: result.0 },
                        });
                        continue;
                    }
                    let target = match last_target {
                        Some((previous, index)) if previous == *name => index,
                        _ => {
                            let Some(index) = self.call_target(source, *name) else {
                                continue;
                            };
                            last_target = Some((*name, index));
                            index
                        }
                    };
                    let regs = |rs: &[crate::Gpr]| core::array::from_fn(|i| rs.get(i).map(|r| r.0));
                    self.routes.push(Route {
                        source,
                        pc,
                        target,
                        kind: RouteKind::Call(Registers {
                            arguments: regs(arguments),
                            results: regs(results),
                        }),
                    });
                }
            }
            first = end;
        }
        if self.routes.is_empty() {
            return None;
        }
        // Only pins from the node's own binding snapshot may back its views.
        // A trial that maps an object to a different private copy deoptimizes.
        let root_env = &self.contexts[self.nodes[0].context].env;
        for n in &self.nodes {
            let env = &self.contexts[n.context].env;
            if env != root_env && !n.frame.objects().is_empty()
                && !self.service.services.pins.same_page_targets(root_env, env, n.frame.objects())
            {
                return None;
            }
        }
        let members = Members {
            nodes: core::mem::take(&mut self.nodes),
            index: core::mem::replace(&mut self.index, NodeIndex([0; 128])),
        };
        for (index, context) in self.contexts.iter_mut().enumerate() {
            if context.fixed_entry.is_none() {
                let sources = members.nodes.iter().filter(|n| n.context == index).map(|n| n.code.proof.hash());
                context.route_guard = Some(self.flows[index].with(|flow| {
                    context.flow_epoch.current().then(|| flow.links.watch(sources))
                })?);
            }
        }
        let pages = GraphPages::new(&members.nodes);
        let blocks: Vec<_> = members.nodes.iter().map(|n| {
            let c = &self.contexts[n.context];
            let mut views = n.frame.views().to_vec();
            if let Some(pages) = &pages {
                for view in &mut views {
                    if let iface_stream::View::Region { buffer, .. } = view {
                        *buffer = pages.index(&n.frame.objects()[*buffer]);
                    }
                }
            }
            Block {
                code: n.code.direct.as_ref().unwrap().clone(),
                views,
                flow: c.flow_epoch.clone(),
                approved: c.route_guard.as_ref().map(|d| d.approved.clone()),
                environment: c.env_epoch.clone(),
            }
        }).collect();
        let graph = (backend.prepare)(blocks, &self.routes)?;
        let plan = Plan {
            weight: 1 + members.nodes.iter().filter(|n| n.code.empty_bindings.is_none()).count(),
            has_targets: members.nodes.iter().any(|n| n.frame.target_ids().next().is_some()),
            members,
            contexts: core::mem::take(&mut self.contexts),
            graph,
            pages,
        };
        plan.current().then_some(plan)
    }
}

// Looking ahead must never declare a name, open an object or publish a version.
fn admitted_frame(
    state: &mut StreamState,
    code: &Code,
    context: &Context,
) -> Option<Arc<BindingFrame>> {
    if let Some(empty) = &code.empty_bindings {
        return Some(empty.clone());
    }
    state
        .admissions
        .frame(&context.env, code.proof.hash(), &context.env_epoch)
}

impl<L: Locked<StreamState> + Send + Sync> StreamRuntime<L> {
    fn direct_plan(
        &self,
        run: &mut Run,
        code: &Arc<Code>,
        frame: &Arc<BindingFrame>,
        admitted: Option<&BoundaryRevision>,
        loaded: bool,
    ) -> Option<(Arc<Plan>, usize)> {
        let hash = code.proof.hash();
        if run.graph_admission.defer(hash) {
            return None;
        }
        let (flow, inventory) = match self.state.with(|s| {
            let attempt = s.admissions.plan(&run.flow, &run.environment, hash, frame);
            if agent_base::timing::active() {
                agent_base::timing::mark(agent_base::timing::tracepoint::stream::PLAN_HITS, u64::from(matches!(attempt, cache::Lookup::Hit(..))), 0);
                agent_base::timing::mark(agent_base::timing::tracepoint::stream::PLAN_ENTRIES, s.admissions.plan_count() as u64, 0);
            }
            match attempt {
                cache::Lookup::Hit(plan, index) => Err(Some((plan, index))),
                cache::Lookup::Unavailable => Err(None),
                cache::Lookup::Miss => Ok((s.flows.get(&run.flow).cloned(), s.admissions.inventory)),
            }
        }) {
            Err(ready) => return ready,
            Ok((flow, stamp)) => (flow?, stamp),
        };
        if matches!(run.graph_admission, Admission::New) {
            let defer = flow.with(|f| {
                let expensive = !f.points.is_empty() || !frame.objects().is_empty();
                expensive && !core::mem::replace(&mut f.links.explored, true)
            });
            run.graph_admission = if defer {
                Admission::FirstPass { entry: hash, remaining: crate::direct::TRANSFERS - 1 }
            } else {
                Admission::Ready
            };
            if defer {
                return None;
            }
        }
        let mut builder = Builder {
            service: self,
            contexts: SmallVec::new(),
            flows: SmallVec::new(),
            nodes: SmallVec::new(),
            index: NodeIndex([0; 128]),
            complete_dependencies: true,
            routes: SmallVec::new(),
        };
        let root = builder.push_context(&run.flow, &run.environment, flow, admitted.cloned())?;
        // A newly loaded frame is already certified at this very revision.
        // A retained frame can span a rebind and must match the cache entry.
        let certified = loaded && admitted.is_some_and(|r| r.same_snapshot(&builder.contexts[root].env_epoch));
        if !certified && code.empty_bindings.is_none()
            && !Arc::ptr_eq(
                frame,
                &self
                    .state
                    .with(|s| admitted_frame(s, code, &builder.contexts[root]))?,
            )
        {
            return None;
        }
        builder.index.insert(root, hash, 0);
        builder.nodes.push(Node {
            context: root,
            code: code.clone(),
            frame: frame.clone(),
        });
        let Some(plan) = builder.finish(self.direct_backend?) else {
            // A first entry may warm the callee or load previously absent code.
            // Such an admission changes inventory and makes the miss retryable.
            if !builder.complete_dependencies { return None; }
            let revisions = builder.contexts.iter().map(|c| (c.env.clone(), c.flow_epoch.clone(), c.env_epoch.clone())).collect();
            self.state.with(|s| s.admissions.remember_unavailable(
                &run.flow, &run.environment, hash, frame.clone(), inventory, revisions,
            ));
            return None;
        };
        let plan = Arc::new(plan);
        self.state.with(|s| {
            s.admissions
                .remember_plan(&run.flow, &run.environment, hash, plan.clone())
        });
        Some((plan, 0))
    }

    pub(super) fn enter_direct(
        &self,
        id: &ObjectId,
        cpu: u32,
        run: &mut Run,
        code: &Arc<Code>,
        frame: &Arc<BindingFrame>,
        admitted: Option<&BoundaryRevision>,
        loaded: bool,
        observer: &mut TransferObserver,
    ) -> Result<Option<(Arc<Code>, Arc<BindingFrame>, NativeStop)>, StreamError> {
        // A native group may enter CALL_DEPTH nested calls before handing back
        // its trace. Near the limit, dispatch individually at the exact call PC.
        // A graph cannot cross an external call unless this binding provides
        // the register-only native word. The ordinary native entry dispatches
        // such a call at the same PC, with the same frozen binding frame.
        let returns_to_dispatcher = match code.proof.instructions().get(run.cursor.pc as usize).map(|i| &i.op) {
            Some(crate::Op::Return) => true,
            Some(crate::Op::Call { name, arguments, results }) => {
                let stream = matches!(
                    frame.interface(*name).map(|interface| &interface.implementor),
                    Some(Implementor::Stream { .. })
                );
                !stream && !(arguments.is_empty() && results.len() == 1 && frame.native_word(*name).is_some())
            }
            _ => false,
        };
        if returns_to_dispatcher || run.cursor.call_depth() + crate::direct::CALL_DEPTH > crate::MAX_CALL_DEPTH
        {
            return Ok(None);
        }
        let audit = observer.audit;
        let (capture, measure, clock) = {
            let _sampling = audit.map(sampling::SamplingAudit::enter);
            let capture = agent_base::timing::active();
            let measure = observer.collecting(self.services.measurements.enabled());
            let clock = observer.calibration(self.services.clock.as_ref(), capture || measure);
            (capture, measure, clock)
        };
        let before = agent_base::timing::now();
        let Some((plan, node)) = self.direct_plan(run, code, frame, admitted, loaded) else {
            return Ok(None);
        };
        // A direct invocation can suspend in any node. Retain its possible
        // frames before entering machine code; only saved continuations keep
        // pins after the bounded invocation returns.
        let mut target_pins: SmallVec<[crate::execution::TargetPins; 2]> = SmallVec::new();
        if plan.has_targets {
            for (index, n) in plan.members.nodes.iter().enumerate() {
                let mut pins = None;
                if index == node {
                    pins = run.cursor.target_pins.clone();
                } else if n.frame.retain_targets(self.services.store.as_ref(), &mut pins).is_err() {
                    return Ok(None);
                }
                target_pins.push(pins);
            }
        }
        let prepared = phase(before, agent_base::timing::tracepoint::stream::DIRECT_PREPARE_NS);
        let mut trace = Trace::default();
        // A call may deopt before its return. Preserve its start time across the cut.
        let mut snapshot = None;
        let mut invoke = |regions: &[crate::direct::RegionPages]| {
            let before = audit.map(sampling::SamplingAudit::allocations);
            let result = plan.graph.enter(
                node,
                run.cursor.pc,
                &mut run.cursor.frame,
                regions,
                &mut trace,
                clock.is_some(),
            );
            if let (Some(before), Some(audit), Some(profile)) = (before, audit, observer.profile.as_mut()) {
                let used = audit.allocations() - before;
                let _sampling = audit.enter();
                profile.native_entry(plan.members.nodes[node].code.proof.hash(), plan.members.nodes.len(), regions, used);
            }
            result
        };
        let objects = plan.pages.as_ref().map_or_else(|| frame.objects(), |p| p.requests.as_slice());
        let pin_env = &plan.contexts[plan.members.nodes[0].context].env;
        let result = if objects.is_empty() {
            invoke(&[])
        } else {
            let mut result = None;
            let writable = objects.iter().any(|request| request.write);
            let admission = self
                .services
                .pins
                .with_region_pages(
                    pin_env,
                    objects,
                    Some(id),
                    &mut |regions, revisions| {
                        let stop = invoke(regions);
                        if writable
                            && matches!(stop, Ok(NativeStop::PrivatePage(_) | NativeStop::Yield(_)))
                        {
                            snapshot = Some(revisions.to_vec());
                        }
                        result = Some(stop);
                        Vec::new() // Group views only reference the published pages.
                    },
                );
            // A prospective successor can refer to a region which is no longer
            // available. Retry the actual instruction in its own binding frame.
            let admission = match admission {
                Err(error) if result.is_none() && (plan.pages.is_some() || error == iface_environment::EnvironmentError::Unknown) => return Ok(None),
                other => other.map_err(fault)?,
            };
            match admission {
                iface_environment::PageAdmission::Completed => {
                    result.ok_or(StreamError::Conflict)?
                }
                // The ordinary entry also handles continuations that reach a
                // call or exit without needing the contended region.
                iface_environment::PageAdmission::Unsupported
                | iface_environment::PageAdmission::Contended(_) => return Ok(None),
            }
        };
        let replay = phase(prepared, agent_base::timing::tracepoint::stream::DIRECT_RUN_NS);
        let time = |tsc| clock.filter(|_| tsc != 0).map(|c| c.nanoseconds(tsc));
        let mut depth = run.calls.len();
        let steps = trace
            .steps
            .get(..trace.count)
            .ok_or(StreamError::InvalidEdge)?;
        let resumed_pc = match steps.last().map(|s| NativeStop::decode(s.stop)) {
            None => run.cursor.pc,
            Some(Some(NativeStop::Return(pc) | NativeStop::WordReturned(pc))) => pc,
            Some(Some(NativeStop::ExitAt(_) | NativeStop::Interface(_))) => 0,
            _ => return Err(StreamError::InvalidEdge),
        };
        if capture || measure || observer.active() {
            // Audit the entire replay, including name lookup, diagnostics and the observer.
            let _sampling = audit.map(sampling::SamplingAudit::enter);
            for s in steps {
                let src = &plan.members.nodes[s.source as usize];
                let dst = &plan.members.nodes[s.target as usize];
                let from = &plan.contexts[src.context];
                let to = &plan.contexts[dst.context];
                let begin = time(s.begin);
                let end = time(s.end);
                let ns = begin.zip(end).and_then(|(b, e)| e.checked_sub(b));
                match NativeStop::decode(s.stop) {
                    Some(NativeStop::ExitAt(pc)) => {
                        if capture && let (Some(end), Some(ns)) = (end, ns) {
                            agent_base::timing::at(end, agent_base::timing::tracepoint::stream::RETURNS_PER_BOUNDARY, 0, 0);
                            agent_base::timing::at(end, agent_base::timing::tracepoint::stream::DIRECT_BOUNDARY_NS, ns, 0);
                        }
                        if measure {
                            let crate::Op::Exit(edge) = src.code.proof.instructions()[pc as usize].op else {
                                return Err(StreamError::InvalidEdge);
                            };
                            observer.metric(self, end, "stream.boundary", cpu, &from.flow, id, 1);
                            observer.metric(self, end, "stream.edge_selected", cpu, &from.flow, id, edge.into());
                            observer.metric(self, end, "stream.fragment_enter", cpu, &to.flow, id, 1);
                        }
                        observer.transfer(TransferSample { interface: None, native: true, ns }, !objects.is_empty());
                    }
                    Some(NativeStop::WordReturned(pc)) => {
                        if measure || observer.active() {
                            let call_pc = pc.checked_sub(1).ok_or(StreamError::InvalidEdge)?;
                            let name = src.code.proof.interface_call(call_pc).map_err(fault)?.name;
                            if measure {
                                let kernel_name = src.frame.builtin_name(name).ok_or(StreamError::InvalidEdge)?;
                                observer.kernel_call(self, end, ns, cpu, &run.caller, kernel_name);
                            }
                            let interface = &src.code.proof.names()[name].name;
                            observer.transfer(TransferSample { interface: Some(interface), native: true, ns }, !objects.is_empty());
                        }
                    }
                    Some(NativeStop::Interface(_)) => {
                        depth += 1;
                        if measure {
                            observer.metric(self, begin, "environment.stream_call_start", cpu, &to.env, id, depth as u64);
                            observer.metric(self, end, "stream.fragment_enter", cpu, &to.flow, id, 1);
                        }
                    }
                    Some(NativeStop::Return(_)) => {
                        depth -= 1;
                        if capture && !objects.is_empty() && let (Some(end), Some(ns)) = (end, ns) {
                            agent_base::timing::at(end, agent_base::timing::tracepoint::stream::REGION_INTERFACE_NS, ns, 0);
                        }
                        if measure {
                            observer.metric(self, end.filter(|_| ns.is_some()), "environment.stream_call_ns",
                                cpu, &from.env, id, ns.unwrap_or_default());
                        }
                    }
                    _ => return Err(StreamError::InvalidEdge),
                }
            }
        }
        self.native_steps.fetch_add(trace.count as u64, Ordering::Relaxed);
        let last = &plan.members.nodes[trace.current];
        let live_frame = run.cursor.frame;
        for saved in trace
            .calls
            .get(..trace.depth)
            .ok_or(StreamError::Conflict)?
        {
            let n = &plan.members.nodes[saved.caller as usize];
            let ctx = &plan.contexts[n.context];
            let crate::Op::Call { name, .. } = &n.code.proof.instructions()[saved.pc as usize].op
            else {
                return Err(StreamError::Conflict);
            };
            let crate::Expected::Interface(types) = &n.code.proof.names()[*name].expected else {
                return Err(StreamError::Conflict);
            };
            let mut caller =
                core::mem::replace(&mut run.cursor, Cursor::new(last.code.proof.hash()));
            run.cursor.caller_depth = caller.call_depth() + 1;
            caller.target_pins = target_pins.get(saved.caller as usize).cloned().flatten();
            caller.fragment = n.code.proof.hash();
            caller.pc = saved.pc;
            caller.frame = saved.frame;
            run.calls.push(CallSite {
                flow: ctx.flow.clone(),
                environment: ctx.env.clone(),
                cursor: caller,
                bindings: n.frame.clone(),
                returns: types.returns.clone(),
                since: time(saved.begin),
            });
        }
        run.cursor.target_pins = target_pins.get(trace.current).cloned().flatten();
        run.cursor.fragment = last.code.proof.hash();
        run.cursor.pc = resumed_pc;
        run.cursor.frame = live_frame;
        let ctx = &plan.contexts[last.context];
        if run.flow != ctx.flow {
            run.flow = ctx.flow.clone();
        }
        if run.environment != ctx.env {
            run.environment = ctx.env.clone();
        }
        run.bindings = Some(last.frame.clone());
        let stop = result.map_err(|error| {
            execution_error(error, last.code.source.as_deref(), &mut run.cursor.pc)
        })?;
        if let Some(mut revisions) = snapshot
            && last.frame.objects().iter().any(|p| p.write)
        {
            if let Some(pages) = &plan.pages {
                revisions = last.frame.objects().iter().map(|p| revisions[pages.index(p)].clone()).collect();
            }
            run.cursor
                .save_clean_pages(resumed_pc, trace.restart, revisions);
            if let NativeStop::PrivatePage(pc) = stop {
                run.cursor.pc = pc;
            }
        }
        if capture {
            agent_base::timing::mark(
                agent_base::timing::tracepoint::stream::NATIVE_TRANSFERS,
                trace.count as u64,
                u64::from(!objects.is_empty()),
            );
        }
        phase(replay, agent_base::timing::tracepoint::stream::DIRECT_REPLAY_NS);
        Ok(Some((last.code.clone(), last.frame.clone(), stop)))
    }
}
