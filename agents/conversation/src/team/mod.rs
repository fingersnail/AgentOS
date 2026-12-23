//! Conversation facade, inspection program and their model-driven collaborators.
use crate::err;
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_activity::Activities;
use iface_context::{Contexts, Part, SegmentKind};
use iface_display::*;
use iface_display::gateway::{GatewayObservation, GatewaySession, Update};
use iface_environment::{Builtins, CallSpec, Environments, ValueType};
use iface_event::{Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_harness::{Continuation, Harness, HarnessHost, Input, Step};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_model::ConfiguredModel;
use iface_object::{ObjectId, ObjectStore, ObjectVersion, Objects, VersionHandle};
use iface_platform::{Clock, Entropy, Locked};
use iface_program::{Entry, Program, Programs};
use iface_serial::SerialDevice;
use model_harness::{Config, ModelHarness, Notice, Observer, Services, ToolDispatch};
use serde_json::{Value as Json, json};
mod compute;
mod delivery;
mod work;
mod data;
mod display;
mod files;
pub(super) use files::WorkerFiles;
pub use files::mount_tools;
mod facade;
mod inspection;
mod metrics;
#[cfg(target_os = "none")]
mod readiness;
mod roles;
mod tool_audit;
mod worker_history;

pub(crate) fn notify_gateway() {
    #[cfg(target_os = "none")]
    readiness::notify();
}
use crate::persist::{read, save, wire_revision};
use data::*;

const WORKER_DUTY: &str = "Worker accepts user commission, analyzes input, runs program, and delivers results";

struct Desk {
    route_writers: [operation_order::OperationQueue; 64],
    route_wait: Arc<dyn iface_object::CompletionWait>,
    toolbox: Option<Arc<dyn Builtins>>,
    streams: Option<Arc<dyn iface_stream::ProgramStreams>>,
    file_metadata: Option<Arc<dyn iface_harness::FileMetadata>>,
    workspace_capacity: Option<u64>,
    workspace_quota: Option<u64>,
    trace_enabled: bool,
    audit_tools: bool,
    trace_rows: TraceRows,
    metrics: metrics::Metrics,
    chat: ObjectId,
    // Delivered file manifests live for the duration of this conversation.
    pending_pins: agent_base::sync::ThreadLock<BTreeMap<ObjectId, BTreeMap<String, VersionHandle>>>,
    artifact_pins: agent_base::sync::ThreadLock<BTreeMap<ObjectVersion, VersionHandle>>,
    records: Arc<dyn ConversationRecords>,
    outputs: Arc<dyn ConversationOutputs>,
    displays: Arc<dyn DisplayVersions>,
    packages: Arc<dyn DisplayPackages>,
    events: Arc<dyn Events>,
    contexts: Arc<dyn Contexts>,
    env: Arc<dyn Environments>,
    programs: Arc<dyn Programs>,
    store: Arc<dyn ObjectStore>,
    objects: Arc<dyn Objects>,
    host: Arc<dyn HarnessHost>,
    activities: Arc<dyn Activities>,
    dispatch: Arc<dyn ToolDispatch>,
    browser_calls: Arc<web_agent_services::BrowserCalls>,
    entropy: Arc<dyn Entropy>,
    clock: Arc<dyn Clock>,
    current_cpu: fn() -> u32,
    serial: Arc<dyn SerialDevice>,
    model: ConfiguredModel,
    members: ThreadLock<Vec<Member>>,
    pending_reports: inspection::PendingReports,
    outbound: data::ActivityMessages,
    updates: ThreadLock<Vec<Update>>,
    stamps: ThreadLock<BTreeSet<(ObjectId, &'static str)>>,
}
fn finished() -> Step {
    Step {
        calls: vec![],
        continuation: Continuation::Finished,
    }
}

impl Desk {
    fn subscribe(
        &self,
        agent: &ObjectId,
        kind: Option<&str>,
        scope: ObjectScope,
        delivery: Delivery,
    ) -> Result<ObjectId, String> {
        self.subscribe_filter(
            agent,
            Filter {
                kind: kind.map(String::from),
                scope,
                attributes: vec![],
                semantic: None,
            },
            delivery,
        )
    }
    fn subscribe_filter(
        &self,
        agent: &ObjectId,
        filter: Filter,
        delivery: Delivery,
    ) -> Result<ObjectId, String> {
        let id = self.new_id("subscription")?;
        self.events
            .subscribe(Subscription {
                id: id.clone(),
                owner: agent.clone(),
                coalesce: filter.kind.as_deref() == Some(iface_event::TIMER_EXPIRED),
                filter,
                delivery,
            })
            .map_err(err)?;
        Ok(id)
    }
    fn create_member(
        &self,
        role: Role,
        program: ObjectVersion,
        duty: &str,
    ) -> Result<Member, String> {
        let context = self.contexts.create(SegmentKind::System).map_err(err)?;
        let environment = self.env.create().map_err(err)?;
        self.contexts
            .append(
                &context,
                Part::Text(format!(
                    "{}\n Responsibilities: {duty}. Current environment {}.",
                    roles::instructions(role),
                    environment.to_string()
                )),
            )
            .map_err(err)?;
        let agent = self
            .host
            .create(program.clone(), context, environment.clone())?;
        let member = Member {
            agent: agent.clone(),
            role,
            program,
            environment,
            duty: duty.into(),
        };
        if role == Role::Worker {
            for event in ["stream.code_missing", "stream.fault"] {
                self.subscribe(
                    &agent,
                    Some(event),
                    ObjectScope::Related(agent.clone()),
                    Delivery::Wake,
                )?;
            }
            // This environment is allocated before its Agent ID exists.
            for delivery in core::iter::once(Delivery::Wake)
                .chain(self.trace_enabled.then_some(Delivery::Inbox))
            {
                self.subscribe(
                    &agent,
                    Some("environment.missing"),
                    ObjectScope::Source(member.environment.clone()),
                    delivery,
                )?;
            }
        }
        self.members.with(|a| a.push(member.clone()));
        Ok(member)
    }
    fn mount(self: &Arc<Self>, role: Role, duty: &str) -> Result<(), String> {
        let program: ObjectVersion = self
            .programs
            .register(Program {
                entry: Entry::Builtin(format!("web.{}", role.name())),
                interfaces: vec![],
                origin: None,
                previous: None,
            })
            .map_err(err)?;
        let harness: Arc<dyn Harness> = if role == Role::Facade {
            Arc::new(facade::Facade(self.clone()))
        } else if role == Role::Inspector {
            Arc::new(inspection::Inspector(self.clone()))
        } else {
            let harness = self.model.as_ref().map_err(Clone::clone).map(|(name, io)| {
                let mut config = Config::new(name.clone());
                // Decisions live on their ticket. Concurrent tickets share the
                // role's instructions but need independent writable transcripts.
                config.fork_per_activity = matches!(role, Role::Steward | Role::Router);
                config.offer_tools = role == Role::Worker;
                if role == Role::Worker {
                    config.history_bytes = Some(64 * 1024);
                }
                config.max_rounds = if role == Role::Worker { None } else { Some(64) };
                // A worker writes a whole display page in one tool call, and reasoning
                // models count their thinking against this limit too.
                let limit = if role == Role::Worker { 32768 } else { 4096 };
                config
                    .parameters
                    .push(("max_tokens".into(), Value::U64(limit)));
                let observer = Arc::new(roles::RoleObserver {
                    desk: self.clone(),
                    role,
                    history: worker_history::WorkerHistory::new(),
                });
                ModelHarness::new(
                    Services {
                        activities: self.activities.clone(),
                        model: io.clone(),
                        contexts: self.contexts.clone(),
                        environments: self.env.clone(),
                    },
                    config,
                    observer,
                )
                .with_objects(self.objects.clone())
                .with_dispatch(self.dispatch.clone())
            });
            Arc::new(roles::RoleHarness {
                desk: self.clone(),
                role,
                harness,
            })
        };
        self.host.register(&program, harness)?;
        self.create_member(role, program, duty)?;
        Ok(())
    }
}


/// Lifecycle callbacks for a caller observing one gateway session.
pub trait GatewaySessionObserver {
    fn ready(&mut self) -> Result<(), String> { Ok(()) }
    fn poll(&mut self, _timed: bool) {}
    fn before_wait(&mut self, _gateway: &dyn GatewayObservation) -> Result<(), String> { Ok(()) }
    /// When present, the observer owns this command and decides whether to stop.
    fn exit_command(&self, _line: &[u8]) -> Option<bool> { None }
    fn stopped(&mut self) -> Result<(), String> { Ok(()) }
    fn finish(&mut self, _registry: &Registry) -> Result<(), String> { Ok(()) }
}

pub struct ObserveGateway(pub fn(&Registry) -> Result<alloc::boxed::Box<dyn GatewaySessionObserver>, String>);

pub enum GatewayInterest {
    /// Service pending projections and socket I/O before notifying the observer again.
    Poll,
    /// Sleep until ordinary I/O or the given absolute monotonic deadline.
    Wait(Option<u64>),
}

pub trait GatewayIoObserver {
    fn serial_line(&mut self, line: &[u8]);
    fn after_io(
        &mut self,
        registry: &Registry,
        gateway: &dyn GatewayObservation,
        models_idle: &dyn Fn() -> bool,
    ) -> Result<GatewayInterest, String>;
}

pub struct ObserveGatewayIo(pub fn() -> alloc::boxed::Box<dyn GatewayIoObserver>);

fn mount_desk(
    r: &Registry,
    periodic: &dyn iface_event::PeriodicEvents,
) -> Result<Arc<Desk>, String> {
    let store = r.require::<Arc<dyn ObjectStore>>().clone();
    let outputs = r.require::<Arc<dyn ConversationOutputs>>().clone();
    let chat = outputs.create_conversation().map_err(err)?;
    let boot = r.require::<Arc<dyn iface_platform::BootFiles>>();
    let has_tools = crate::has_toolbox(boot.as_ref());
    let config = r.require::<Arc<dyn iface_platform::BootConfig>>();
    let trace_enabled = config.get("GATEWAY_TRACE") == Some("1");
    let workspace_capacity = r.get::<Arc<dyn iface_platform::MemoryAccounting>>()
        .and_then(|memory| memory.capacity_bytes());
    let desk = Arc::new(Desk {
        workspace_capacity,
        workspace_quota: model_harness::cli::workspace_quota(workspace_capacity, has_tools),
        route_writers: core::array::from_fn(|_| Default::default()),
        route_wait: Arc::clone(r.require()),
        trace_enabled,
        audit_tools: config.get("GATEWAY_TOOL_AUDIT") == Some("1"),
        trace_rows: TraceRows::new(),
        toolbox: has_tools.then(|| Arc::clone(r.require())),
        streams: r.get::<Arc<dyn iface_stream::ProgramStreams>>().cloned(),
        // Native commands publish logical EOF without a Linux boot toolbox.
        file_metadata: (has_tools || model_harness::cli::NATIVE_TOOLS)
            .then(|| Arc::clone(r.require())),
        metrics: metrics::Metrics::default(),
        chat: chat.clone(),
        store,
        outputs,
        records: Arc::clone(r.require()),
        objects: Arc::clone(r.require()),
        displays: Arc::clone(r.require()),
        packages: Arc::clone(r.require()),
        events: Arc::clone(r.require()),
        contexts: Arc::clone(r.require()),
        env: Arc::clone(r.require()),
        programs: Arc::clone(r.require()),
        host: Arc::clone(r.require()),
        activities: Arc::clone(r.require()),
        dispatch: Arc::clone(r.require()),
        browser_calls: Arc::clone(r.require()),
        entropy: Arc::clone(r.require()),
        clock: Arc::clone(r.require()),
        current_cpu: *r.require(),
        serial: Arc::clone(r.require()),
        model: web_agent_services::configured_model(r),
        members: ThreadLock::new(Vec::new()),
        pending_reports: inspection::PendingReports::new(),
        outbound: ActivityMessages::new(),
        pending_pins: agent_base::sync::ThreadLock::new(BTreeMap::new()),
        artifact_pins: agent_base::sync::ThreadLock::new(BTreeMap::new()),
        updates: ThreadLock::new(Vec::new()),
        stamps: ThreadLock::new(BTreeSet::new()),
    });
    if trace_enabled && desk.audit_tools && model_harness::cli::NATIVE_TOOLS
        && let Some(cli) = r.get::<Arc<model_harness::cli::CommandLine>>()
    {
        let owner = Arc::downgrade(&desk);
        cli.configure_dispatch_audit(Arc::new(move |row| {
            if let Some(desk) = owner.upgrade() {
                desk.trace("native-dispatch", || row);
            }
        }), config.get("GATEWAY_DIRECTORY_TIMES") == Some("1"));
    }
    let catalog = r.require::<Arc<dyn Builtins>>().as_ref();
    for spec in [&display::PUBLISH, &display::PROGRESS, &delivery::DECLARE, &delivery::BUFFER, &delivery::SAVE] {
        spec.register(catalog, desk.clone()).map_err(err)?;
    }
    if desk.streams.is_some() {
        for spec in [&compute::COMPUTE, &compute::RUN_FILE] {
            spec.register(catalog, desk.clone()).map_err(err)?;
        }
    }
    for (role, duty) in [
        (Role::Facade, "User conversation and display"),
        (Role::Steward, "Division of Labor and Backlog"),
        (Role::Router, "Select appropriate worker"),
        (Role::Worker, WORKER_DUTY),
        (
            Role::Inspector,
            "Check unsubmitted work, routing, and output, and notify the corresponding roles",
        ),
    ] {
        desk.mount(role, duty)?;
    }
    let inspector = desk.member(Role::Inspector)?.agent;
    desk.subscribe(
        &inspector,
        Some(iface_event::TIMER_EXPIRED),
        ObjectScope::Source(inspector.clone()),
        Delivery::Wake,
    )?;
    periodic.arm(
        &inspector,
        core::num::NonZeroU64::new(30_000_000_000).unwrap(),
    );
    Ok(desk)
}

fn rank_count_reply(line: &[u8], current: impl FnOnce() -> u64) -> Option<String> {
    (line == b"rank-count").then(|| format!("rank-count {}\n", current()))
}

pub fn serve_gateway<G: GatewaySession>(
    r: &Registry,
    open: impl FnOnce(ObjectId) -> G,
) -> Result<(), String> {
    let desk = mount_desk(
        r,
        r.require::<Arc<dyn iface_event::PeriodicEvents>>().as_ref(),
    )?;
    let config = r.require::<Arc<dyn iface_platform::BootConfig>>();
    let switches = r.require::<Arc<dyn iface_platform::MechanismSwitches>>();
    if desk.trace_enabled || !switches.overrides().map_err(err)?.is_empty() {
        // Report the implementations selected during assembly before accepting requests.
        let row = json!({"kind":"mechanisms", "time_ns":desk.clock.now_ns().to_string(),
            "effective":switches.effective().map_err(err)?});
        desk.serial
            .write(format!("m4 demo {row}\n").as_bytes())
            .map_err(err)?;
    }
    if let Some(count) = config.get("GATEWAY_WORKERS") {
        let count = count.parse::<usize>().map_err(err)?;
        if !(1..=128).contains(&count) {
            return Err("Named worker count must be 1 to 128".into());
        }
        let start = desk.clock.now_ns();
        let worker = desk.member(Role::Worker)?;
        for _ in 1..count {
            desk.create_member(Role::Worker, worker.program.clone(), WORKER_DUTY)?;
        }
        // The browser addresses actual installed workers via the usual delegation syntax.
        let workers: Vec<_> = desk
            .workers()?
            .into_iter()
            .map(|(m, _)| m.agent.to_string())
            .collect();
        let roster = json!({"workers":workers, "setup_ns":desk.clock.now_ns() - start});
        desk.serial
            .write(format!("webgw: workers {roster}\n").as_bytes())
            .map_err(err)?;
    }
    desk.observe_mechanisms()?;
    desk.host.send(
        &desk.chat,
        &desk.member(Role::Inspector)?.agent,
        None,
        Value::Text("start".into()),
    )?;
    let mut gateway = open(desk.chat.clone());
    let dispatch = r.require::<web_agent_services::Dispatch>();
    desk.poll_gateway(&mut gateway)?;
    let mut observer = r.get::<ObserveGateway>().map(|open| (open.0)(r)).transpose()?;
    desk.serial.write(b"webgw: ready\n").map_err(err)?;
    if let Some(observer) = observer.as_mut() {
        observer.ready()?;
    }
    #[cfg(target_os = "none")]
    let waiting = readiness::Waiting::start().map_err(err)?;
    #[cfg(target_os = "none")]
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(notify_gateway);
    let mut serial_line = Vec::new();
    let mut quit_when_idle = false;
    let mut io_observer = r.get::<ObserveGatewayIo>().map(|open| (open.0)());
    let broadcast = |gateway: &mut G| -> Result<(), String> {
        for update in desk.updates.with(core::mem::take) {
            agent_base::timing::mark("gateway.broadcast", 0, 0);
            gateway.broadcast(&update).map_err(err)?;
        }
        Ok(())
    };
    'serve: loop {
        #[cfg(target_os = "none")]
        let observed = waiting.generation();
        #[cfg(target_os = "none")]
        let timed = waiting.timer_due();
        #[cfg(not(target_os = "none"))]
        let timed = true;
        if let Some(observer) = observer.as_mut() {
            observer.poll(timed);
        }
        agent_base::timing::mark("gateway.poll", u64::from(timed), 0);
        broadcast(&mut gateway)?;
        desk.poll_gateway(&mut gateway)?;
        if desk.trace_enabled {
            desk.drain_notices()?;
            desk.drain_mechanisms()?;
            if desk.audit_tools {
                desk.trace_rows.flush(desk.serial.as_ref(), false)?;
            }
        }
        if let Err(e) = dispatch.take_error() {
            desk.serial
                .write(format!("m4 activity: {e}\n").as_bytes())
                .map_err(err)?;
        }
        // Commands and notices can publish another projection before the wait.
        broadcast(&mut gateway)?;
        #[cfg(target_os = "none")]
        let read_serial = waiting.serial_due(timed);
        #[cfg(not(target_os = "none"))]
        let read_serial = true;
        while read_serial {
            let byte = desk.serial.try_read().map_err(err)?;
            agent_base::timing::mark("gateway.serial_read", u64::from(byte.is_some()), 0);
            let Some(b) = byte else { break };
            if b == b'\n' || b == b'\r' {
                if let Some(reply) = rank_count_reply(&serial_line, || desk.activities.subscription_reorders()) {
                    desk.serial.write(reply.as_bytes()).map_err(err)?;
                } else if let Some(stop) = observer.as_ref().and_then(|hook| hook.exit_command(&serial_line)) {
                    if stop {
                        break 'serve;
                    }
                } else if serial_line == b"quit" {
                    break 'serve;
                } else if serial_line == b"quit-when-idle" {
                    quit_when_idle = true;
                }
                if let Some(observer) = io_observer.as_mut() {
                    observer.serial_line(&serial_line);
                }
                serial_line.clear();
            } else if serial_line.len() < 64 {
                serial_line.push(b);
            }
        }
        let observer_deadline = if let Some(observer) = io_observer.as_mut() {
            loop {
                match observer.after_io(r, &gateway, &|| desk.metrics.models_idle())? {
                    GatewayInterest::Poll => {
                        broadcast(&mut gateway)?;
                        desk.poll_gateway(&mut gateway)?;
                    }
                    GatewayInterest::Wait(deadline) => break deadline,
                }
            }
        } else {
            None
        };
        if quit_when_idle && desk.metrics.models_idle() {
            break;
        }
        #[cfg(target_os = "none")]
        {
            let network = gateway.notify_ready(wake.clone());
            if let Some(observer) = observer.as_mut() {
                observer.before_wait(&gateway)?;
            }
            let serial = waiting.arm_serial(desk.serial.as_ref());
            agent_base::timing::mark("gateway.wait", 0, 0);
            // Inbox delivery can finish a background model after the socket has gone quiet.
            waiting.wait(
                observed,
                network && serial && !quit_when_idle,
                gateway.next_idle_deadline_ns().into_iter().chain(observer_deadline).min(),
            );
        }
        #[cfg(not(target_os = "none"))]
        let _ = observer_deadline;
    }
    if let Some(observer) = observer.as_mut() {
        observer.stopped()?;
    }
    // The serial input worker stays registered for the lifetime of the device.
    dispatch.take_error()?;
    if desk.trace_enabled {
        desk.emit_mechanisms()?;
    }
    if let Some(observer) = observer.as_mut() {
        observer.finish(r)?;
    }
    desk.trace_rows.flush(desk.serial.as_ref(), true)?;
    desk.serial.write(b"m4-demo: ok\n").map_err(err)
}

#[cfg(test)]
mod serial_commands {
    use super::rank_count_reply;
    use core::cell::Cell;

    #[test]
    fn rank_count_reports_the_current_value_without_resetting_it() {
        let changes = Cell::new(7);
        let read = || rank_count_reply(b"rank-count", || changes.get());
        assert_eq!(read().as_deref(), Some("rank-count 7\n"));
        assert_eq!(read().as_deref(), Some("rank-count 7\n"));
        changes.set(8);
        assert_eq!(read().as_deref(), Some("rank-count 8\n"));
        assert_eq!(rank_count_reply(b"quit", || panic!("unexpected read")), None);
    }
}
