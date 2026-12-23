//! Model-facing commands operate on the caller's existing Linux file view.
//! The command's full output stays in its original region across tool rounds.
use agent_base::sync::ThreadLock;
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use iface_activity::{Activities, EndState, State, WaitCondition};
use iface_environment::{
    Builtins, CallSpec, Environments, FileEntry, Region, Target, TargetKind, ValueType::*,
};
use iface_harness::{FileCommand, FileOperation, HarnessHost, Reply};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::{
    ObjectData, ObjectError, ObjectId, ObjectStore, ObjectVersion, Objects, Reference,
    ReferenceKind, RegionPages,
};
use iface_platform::{Carriers, Clock, Entropy, Locked};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

mod file;
#[cfg(feature = "native-tools")]
mod native;
mod readiness;

const OUTPUT_CHUNK: usize = 32 * 1024;
pub const NATIVE_TOOLS: bool = cfg!(feature = "native-tools");

/// Limit new workspace bytes, including pending output and promoted inputs.
/// The grant also retains the original capacity for the combined footprint.
/// A missing capacity never grants the output capability.
pub fn workspace_quota(capacity: Option<u64>, has_toolbox: bool) -> Option<u64> {
    #[cfg(feature = "native-tools")]
    if !has_toolbox {
        return capacity.map(|n| n.min(wagent_native_core::WORKSPACE_BYTES as u64));
    }
    let _ = has_toolbox;
    capacity
}

#[derive(Clone, Copy)]
struct OutputPage {
    offset: u64,
    limit: usize,
}

impl OutputPage {
    // A command returns a short preview. An explicit shell_output read can
    // consume a larger page without changing the initial tool result.
    const PREVIEW: Self = Self {
        offset: 0,
        limit: 4096,
    };
}
#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
const PATH: (&str, iface_environment::ValueType, &str) =
    ("path", Text, "Absolute guest file path.");
const JOB: (&str, iface_environment::ValueType, &str) =
    ("activity", Object, "Activity ID returned by the command.");

pub const SPECS: &[CallSpec] = &[
    #[cfg(feature = "native-tools")]
    native::SPEC,
    CallSpec {
        name: "shell_run",
        description: "Run /bin/sh -c in the working environment. Returns an activity ID and up to 4096 published bytes. Use shell_output to resume reading the same job after the initial wait.",
        parameters: &[
            ("command", Text, "Shell source for /bin/sh -c."),
            ("wait_ms", U64, "Initial wait from submission in milliseconds. Zero returns immediately. A missing binding or process exit can end the wait sooner."),
            ("lifetime_ms", U64, "Positive job lifetime from submission in milliseconds, subject to the configured maximum. Cancellation or assignment completion can end the job sooner."),
            ("closed_paths", Bool, "True returns ENOENT for undeclared paths, including in subprocesses. False waits for a missing binding. Explicitly declared files may load on demand in either mode."),
        ],
        returns: &[Text],
    },
    CallSpec {
        name: "shell_output",
        description: "Read up to 32768 published bytes from the same activity. With wait=true, wait for completion, a missing binding, cancellation or job expiry, including after the foreground wait expired.",
        parameters: &[
            JOB,
            ("offset", U64, "Byte offset, initially zero."),
            ("wait", Bool, "Wait for a terminal or missing state."),
        ],
        returns: &[Text],
    },
    CallSpec {
        name: "shell_cancel",
        description: "Explicitly stop a running command and its Linux descendants and return its published output. Jobs also expire at their lifetime limit and are reclaimed when their owning assignment ends.",
        parameters: &[JOB],
        returns: &[Text],
    },
    CallSpec {
        name: "file_list",
        description: "List paths bound in the current guest environment.",
        parameters: &[],
        returns: &[Text],
    },
    CallSpec {
        name: "file_read",
        description: "Read a guest file to logical EOF. Page longer output with shell_output.",
        parameters: &[PATH],
        returns: &[Text],
    },
    CallSpec {
        name: "file_search",
        description: "Find literal text in a bound file. Returns byte offsets and short surrounding snippets, including for very long lines. Continue with next_offset until eof.",
        parameters: &[
            PATH,
            (
                "text",
                Text,
                "Nonempty literal UTF-8 text, up to 256 bytes.",
            ),
            (
                "offset",
                U64,
                "File byte offset to start at, initially zero.",
            ),
        ],
        returns: &[Text],
    },
    CallSpec {
        name: "file_write",
        description: "Replace a guest text file with the exact supplied text. A new destination in the assigned private workspace is created on first write. Other missing paths suspend the command.",
        parameters: &[
            PATH,
            ("text", Text, "UTF-8 text, including any final newline."),
        ],
        returns: &[Text],
    },
    CallSpec {
        name: "file_edit",
        description: "Replace one unique literal fragment in a UTF-8 text file. An absent or ambiguous fragment leaves the file intact.",
        parameters: &[
            PATH,
            ("old", Text, "Nonempty exact fragment."),
            ("replacement", Text, "Replacement text."),
        ],
        returns: &[Text],
    },
    CallSpec {
        name: "file_bind",
        description: "Fill an open file slot. To open a missing path for binding, use file_read or shell input redirection and take the path from its missing result. Executing a missing command can exit 127 without creating a slot. In a private workspace file_write creates a text file. Set source to an existing bound file and capacity to 0 to share its bytes, including executables. For new storage supply an empty source and a positive capacity in bytes. Resume the waiting job with shell_output.",
        parameters: &[
            PATH,
            (
                "source",
                Text,
                "Existing guest path, or an empty string for new storage.",
            ),
            ("capacity", U64, "Bytes for new storage; zero for an alias."),
        ],
        returns: &[Text],
    },
];

fn error(e: impl core::fmt::Debug) -> CallError {
    CallError::Failed(format!("{e:?}"))
}
fn answer(value: Json) -> CallOutcome {
    CallOutcome::Returned(vec![Value::Text(value.to_string())])
}
fn page_end(begin: usize, total: usize, limit: usize) -> Result<usize, CallError> {
    if begin > total {
        return Err(CallError::InvalidArguments);
    }
    Ok(begin.saturating_add(limit).min(total))
}
fn page_bytes(pages: &RegionPages, begin: usize, limit: usize) -> Result<Vec<u8>, CallError> {
    let end = page_end(begin, pages.len(), limit)?;
    let mut bytes = alloc::vec![0; end - begin];
    pages
        .read_range(begin, &mut bytes)
        .map_err(|_| CallError::InvalidArguments)?;
    Ok(bytes)
}
pub(crate) fn is_tool(name: &str) -> bool {
    SPECS.iter().any(|spec| spec.name == name)
}
pub(crate) fn structured(name: &str, values: &[Value]) -> Option<String> {
    let [Value::Text(value)] = values else {
        return None;
    };
    is_tool(name).then(|| value.clone())
}
fn key(id: &ObjectId) -> ObjectId {
    ObjectId {
        kind: "harness-shell-job".into(),
        random: id.random,
    }
}

pub struct ShellServices {
    /// An absent cap allows any lifetime representable by the guest clock.
    pub max_job_lifetime_ms: Option<u64>,
    pub current_cpu: fn() -> u32,
    pub monitor_program: ObjectVersion,
    pub carriers: Arc<dyn Carriers>,
    pub workspaces: Arc<dyn iface_harness::PrivateWorkspaces>,
    pub activities: Arc<dyn Activities>,
    pub env: Arc<dyn Environments>,
    pub catalog: Arc<dyn Builtins>,
    pub objects: Arc<dyn Objects>,
    pub store: Arc<dyn ObjectStore>,
    pub clock: Arc<dyn Clock>,
    pub entropy: Arc<dyn Entropy>,
    pub host: Arc<dyn HarnessHost>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Job {
    owner: ObjectId,
    environment: ObjectId,
    activity: ObjectId,
    output: ObjectId,
    deadline: u64,
    terminal: Option<(String, Option<i64>)>,
}
type JobState = (&'static str, Option<i64>, Option<String>);

struct Reader {
    caller: ObjectId,
    request: ObjectId,
    page: OutputPage,
    wait_deadline: Option<u64>,
}
struct Live {
    job: Job,
    reclamation: Option<Arc<iface_activity::ReclamationWatch>>,
    readers: Vec<Reader>,
    reader_revision: u64,
    execution: u64,
    waiting: Option<WaitCondition>,
}
struct ShellCommand {
    source: String,
    closed_paths: bool,
    deadline: u64,
    wait_deadline: u64,
}

enum Operation {
    Run(ShellCommand),
    Output {
        activity: ObjectId,
        offset: u64,
        wait: bool,
    },
    Cancel(ObjectId),
    Bind {
        path: String,
        source: String,
        capacity: u64,
    },
}
struct Launch {
    caller: CallContext,
    environment: ObjectId,
    operation: Operation,
    request: ObjectId,
}
pub struct CommandLine {
    s: ShellServices,
    shell_envp: String,
    files: iface_harness::BoundFilesBinding,
    live: ThreadLock<BTreeMap<ObjectId, Live>>,
    this: Weak<Self>,
    delivery_error: ThreadLock<Option<CallError>>,
    file_tickets: ThreadLock<BTreeMap<ObjectId, file::Ticket>>,
    #[cfg(feature = "native-tools")]
    native_sessions: ThreadLock<BTreeMap<ObjectId, native::Shell>>,
    #[cfg(feature = "native-tools")]
    native_jobs: ThreadLock<BTreeMap<ObjectId, native::Job>>,
    #[cfg(feature = "native-tools")]
    dispatch_observer: ThreadLock<Option<(DispatchObserver, bool)>>,
}

type DispatchObserver = Arc<dyn Fn(Json) + Send + Sync>;

impl CommandLine {
    pub fn install(s: ShellServices) -> Result<Arc<Self>, CallError> {
        Self::install_with_path(s, None)
    }

    /// Set the guest shell's PATH once at installation. An explicit PATH has
    /// the usual shell search order, including any application tool directories.
    pub fn install_with_path(s: ShellServices, path: Option<&str>) -> Result<Arc<Self>, CallError> {
        let path = path.unwrap_or("/bin:/usr/bin");
        if path.as_bytes().contains(&0) {
            return Err(CallError::InvalidArguments);
        }
        let search_path = alloc::format!("PATH={path}");
        let shell_envp = serde_json::to_string(&[search_path.as_str(), "LC_ALL=C"]).map_err(error)?;
        let service = Arc::new_cyclic(|this| Self {
            s,
            shell_envp,
            files: iface_harness::BoundFilesBinding::new(),
            live: ThreadLock::new(BTreeMap::new()),
            this: this.clone(),
            delivery_error: ThreadLock::new(None),
            file_tickets: ThreadLock::new(BTreeMap::new()),
            #[cfg(feature = "native-tools")]
            native_sessions: ThreadLock::new(BTreeMap::new()),
            #[cfg(feature = "native-tools")]
            native_jobs: ThreadLock::new(BTreeMap::new()),
            #[cfg(feature = "native-tools")]
            dispatch_observer: ThreadLock::new(None),
        });
        service.register_monitor()?;
        for spec in SPECS {
            spec.register(service.s.catalog.as_ref(), service.clone())
                .map_err(error)?;
        }
        Ok(service)
    }
    /// Optional guest-side evidence channel. It never changes program replies.
    pub fn observe_native_dispatch(&self, observer: DispatchObserver) {
        self.configure_dispatch_audit(observer, false);
    }
    /// Only a trusted boot policy can request untimed directory metadata.
    /// Install it atomically with its sink. The default observer stays unchanged.
    pub fn configure_dispatch_audit(&self, observer: DispatchObserver, directory_times: bool) {
        #[cfg(feature = "native-tools")]
        self.dispatch_observer.with(|slot| *slot = Some((observer, directory_times)));
        #[cfg(not(feature = "native-tools"))]
        let _ = (observer, directory_times);
    }
    pub fn bind_files(&self, files: Arc<dyn iface_harness::BoundFiles>) {
        self.files.call_once(|| files);
    }

    fn kernel(&self, c: &CallContext, n: &str, args: Vec<Value>) -> Result<Vec<Value>, CallError> {
        match self.s.catalog.invoke(
            c,
            Call {
                name: n.into(),
                arguments: args,
            },
        )? {
            CallOutcome::Returned(values) => Ok(values),
            CallOutcome::Pending(_) => Err(error("unexpected deferred Linux primitive")),
        }
    }
    fn object(&self, c: &CallContext, n: &str, args: Vec<Value>) -> Result<ObjectId, CallError> {
        match self.kernel(c, n, args)?.as_slice() {
            [Value::Object(id)] => Ok(id.clone()),
            _ => Err(CallError::InvalidArguments),
        }
    }
    fn save(&self, j: &Job) -> Result<(), CallError> {
        let references = [&j.owner, &j.environment, &j.output]
            .into_iter()
            .map(|id| Reference {
                target: id.clone(),
                kind: ReferenceKind::Ordinary,
            })
            .collect();
        self.s
            .store
            .write(
                &key(&j.activity),
                ObjectData {
                    bytes: serde_json::to_vec(j).map_err(error)?,
                    references,
                },
            )
            .map_err(error)?;
        Ok(())
    }
    fn job(&self, id: &ObjectId, caller: &CallContext, env: &ObjectId) -> Result<Job, CallError> {
        let live = self.live.with(|map| map.get(id).map(|l| l.job.clone()));
        let j: Job = match live {
            Some(j) => j,
            None => serde_json::from_slice(
                &self.s.store.read(&key(id), None).map_err(error)?.data.bytes,
            )
            .map_err(error)?,
        };
        if j.owner != caller.agent || &j.environment != env || &j.activity != id {
            return Err(CallError::InvalidArguments);
        }
        Ok(j)
    }
    fn start(
        &self,
        c: &CallContext,
        env: &ObjectId,
        cmd: &str,
        wait_ms: u64,
        lifetime_ms: u64,
        closed_paths: bool,
    ) -> Result<CallOutcome, CallError> {
        if cmd.contains('\0') || lifetime_ms == 0
            || self.s.max_job_lifetime_ms.is_some_and(|max| lifetime_ms > max)
        {
            return Err(CallError::InvalidArguments);
        }
        let now = self.s.clock.now_ns();
        let until = |ms: u64| {
            ms.checked_mul(1_000_000)
                .and_then(|ns| now.checked_add(ns))
                .ok_or(CallError::InvalidArguments)
        };
        // A zero wait is already due when the launch reads its first page.
        // The monitor enforces the independent lifetime from the same submission time.
        let wait_deadline = until(wait_ms)?;
        let deadline = until(lifetime_ms)?;
        self.enqueue(
            c,
            env,
            Operation::Run(ShellCommand {
                source: cmd.into(),
                closed_paths,
                deadline,
                wait_deadline,
            }),
        )
    }
    fn enqueue(
        &self,
        c: &CallContext,
        env: &ObjectId,
        operation: Operation,
    ) -> Result<CallOutcome, CallError> {
        let request = self.request_id()?;
        let service = self
            .this
            .upgrade()
            .ok_or_else(|| error("command service closed"))?;
        let launch = Launch {
            caller: c.clone(),
            environment: env.clone(),
            operation,
            request: request.clone(),
        };
        agent_base::timing::mark("cli.submit", request.random as u64, 0);
        self.s
            .carriers
            .dispatch_any(
                (self.s.current_cpu)(),
                Box::new(move || {
                    if agent_base::timing::active() {
                        let at = agent_base::timing::now();
                        let request = launch.request.random as u64;
                        let cpu = u64::from((service.s.current_cpu)());
                        agent_base::timing::at(at, "cli.carrier", request, cpu);
                        agent_base::timing::at(at, agent_base::timing::tracepoint::cli::DISPATCH_CPU, cpu, request);
                    }
                    if let Err(reason) = service.run_launch(launch) {
                        service.delivery_error.with(|first| {
                            first.get_or_insert(reason);
                        });
                    }
                }),
            )
            .map_err(error)?;
        Ok(CallOutcome::Pending(request))
    }
    fn request_id(&self) -> Result<ObjectId, CallError> {
        ObjectId::generate("shell-wait", self.s.entropy.as_ref()).map_err(error)
    }
    // Loading an ELF can page in a full executable. Run it after the model
    // step releases its carrier stack. The Harness waits on the same request
    // whether Linux finishes immediately or the output reader completes later.
    fn launch(&self, launch: &Launch, command: &ShellCommand) -> Result<CallOutcome, CallError> {
        let c = &launch.caller;
        let env = &launch.environment;
        let activity = self.object(
            c,
            "linux.run",
            vec![
                Value::Object(env.clone()),
                Value::Text("/bin/sh".into()),
                Value::Text(serde_json::to_string(&["sh", "-c", command.source.as_str()]).map_err(error)?),
                Value::Text(self.shell_envp.clone()),
                Value::Bool(command.closed_paths),
            ],
        )?;
        let output = self.object(c, "linux.output", vec![Value::Object(activity.clone())]);
        if output.is_err() {
            let _ = self.s.activities.cancel(&activity);
        }
        let output = output?;
        agent_base::timing::mark(
            "cli.job",
            launch.request.random as u64,
            activity.random as u64,
        );
        let result = (|| {
            let j = Job {
                owner: c.agent.clone(),
                environment: env.clone(),
                activity: activity.clone(),
                output,
                deadline: command.deadline,
                terminal: None,
            };
            self.save(&j)?;
            if let Err(reason) = self.start_monitor(&j) {
                self.live.with(|jobs| jobs.remove(&activity));
                return Err(reason);
            }
            self.s.activities.delegate_to_executor(&activity);
            self.read(
                c,
                &j,
                OutputPage::PREVIEW,
                true,
                &launch.request,
                Some(command.wait_deadline),
            )
        })();
        if result.is_err() {
            let _ = self.s.activities.cancel(&activity);
        }
        result
    }
    fn state(&self, j: &Job) -> Result<JobState, CallError> {
        self.observe(j, |_, _| {})
    }
    fn terminal(j: &Job) -> Option<JobState> {
        let (name, code) = j.terminal.as_ref()?;
        Some((
            match name.as_str() {
                "completed" => "completed",
                "timed_out" => "timed_out",
                "cancelled" => "cancelled",
                _ => "interrupted",
            },
            *code,
            None,
        ))
    }
    fn saved_terminal(&self, id: &ObjectId) -> Result<Option<JobState>, CallError> {
        let row = self.s.store.read(&key(id), None).map_err(error)?;
        let job: Job = serde_json::from_slice(&row.data.bytes).map_err(error)?;
        Ok(Self::terminal(&job))
    }
    fn observed_terminal(&self, id: &ObjectId) -> Result<Option<JobState>, CallError> {
        // The monitor saves the job before removing the live row. Take the
        // witness first so a concurrent save and removal cannot hide both.
        let watch = self
            .live
            .with(|jobs| jobs.get(id).and_then(|j| j.reclamation.clone()));
        Ok(self
            .saved_terminal(id)?
            .or_else(|| readiness::recovered_terminal(watch.as_deref())))
    }
    fn observe(
        &self,
        j: &Job,
        mut watch: impl FnMut(&ObjectId, &'static str),
    ) -> Result<JobState, CallError> {
        if let Some(end) = Self::terminal(j) {
            return Ok(end);
        }
        watch(&j.output, "object.updated");
        watch(&j.activity, "activity.state");
        let a = match self.s.activities.get_shared(&j.activity) {
            Ok(activity) => activity,
            Err(iface_activity::ActivityError::Unknown) => {
                return Ok(self.observed_terminal(&j.activity)?.unwrap_or((
                    "interrupted",
                    None,
                    None,
                )));
            }
            Err(reason) => return Err(error(reason)),
        };
        match &a.state {
            State::Ended(EndState::Completed(_)) => {
                let caller = CallContext {
                    agent: j.owner.clone(),
                    activity: j.activity.clone(),
                };
                let values = match self.kernel(
                    &caller,
                    "linux.result",
                    vec![Value::Object(j.activity.clone())],
                ) {
                    Ok(values) => values,
                    // The monitor can record and release this command between
                    // the activity snapshot and the Linux status lookup.
                    Err(e) => return self.observed_terminal(&j.activity)?.ok_or(e),
                };
                let [Value::I64(code), _] = values.as_slice() else {
                    return Err(CallError::InvalidArguments);
                };
                return Ok(("completed", Some(*code), None));
            }
            State::Ended(EndState::Cancelled) => return Ok(("cancelled", None, None)),
            State::Ended(EndState::Failed(_)) => return Ok(("interrupted", None, None)),
            _ => {}
        }
        if self.s.clock.now_ns() >= j.deadline {
            return Ok(("timed_out", None, None));
        }
        if let Some(owner) = &a.start.parent {
            watch(owner, "activity.state");
            match self.s.activities.get_shared(owner) {
                Ok(parent) if !matches!(parent.state, State::Ended(_)) => {}
                Ok(_) | Err(iface_activity::ActivityError::Unknown) => {
                    if let Err(e) = self.s.activities.cancel(&j.activity) {
                        if e == iface_activity::ActivityError::Unknown
                            && let Some(end) = self.observed_terminal(&j.activity)?
                        {
                            return Ok(end);
                        }
                        return Err(error(e));
                    }
                    return Ok(("cancelled", None, None));
                }
                Err(reason) => return Err(error(reason)),
            }
        }
        let mut state = a.state.clone();
        while let State::Waiting(why) = state {
            match why {
                WaitCondition::Binding { environment, name } if environment == j.environment => {
                    let slot = self.s.env.find(&environment, &name).map_err(error)?;
                    let binding = self.s.env.resolve(&environment, slot).map_err(error)?;
                    if matches!(binding.target, Target::Open(_)) {
                        return Ok(("missing", None, Some(binding.path.unwrap_or(name))));
                    }
                    break;
                }
                WaitCondition::Activity(child) => {
                    watch(&child, "activity.state");
                    // waitpid may reap the child after we read the parent's wait.
                    // The monitor also watches the parent and rechecks it after parking.
                    match self.s.activities.get(&child) {
                        Ok(child) => state = child.state,
                        Err(iface_activity::ActivityError::Unknown) => break,
                        Err(error_kind) => return Err(error(error_kind)),
                    }
                }
                _ => break,
            }
        }
        Ok(("running", None, None))
    }
    fn preview(
        &self,
        j: &Job,
        state: &str,
        code: Option<i64>,
        missing: Option<&str>,
        page: OutputPage,
    ) -> Result<CallOutcome, CallError> {
        let begin = usize::try_from(page.offset).map_err(error)?;
        let mut pinned = None;
        let versioned = self.s.store.latest_version(&j.output).and_then(|version| {
            let revision = ObjectVersion {
                id: j.output.clone(),
                version,
            };
            let pin = pinned.insert(self.s.objects.retain_version(&revision)?);
            self.s
                .objects
                .region_pages(pin.revision())
                .map(|pages| (version, pages))
        });
        let (version, total, slice) = match versioned {
            Ok((version, pages)) => {
                let bytes = page_bytes(&pages, begin, page.limit)?;
                agent_base::timing::mark(
                    "cli.preview_bytes",
                    bytes.len() as u64,
                    bytes.len() as u64,
                );
                (version, pages.len(), bytes)
            }
            Err(ObjectError::Unsupported | ObjectError::NotFound) => {
                // Byte-backed revisions created by earlier providers remain readable.
                let record = match pinned {
                    Some(pin) => pin.read(),
                    None => self.s.objects.read(&j.output, None),
                }
                .map_err(error)?;
                let total = record.data.bytes.len();
                let end = page_end(begin, total, page.limit)?;
                agent_base::timing::mark("cli.preview_bytes", total as u64, (end - begin) as u64);
                (
                    record.revision.version,
                    total,
                    record.data.bytes[begin..end].to_vec(),
                )
            }
            Err(e) => return Err(error(e)),
        };
        let end = begin + slice.len();
        let mut v = json!({"activity":j.activity.to_string(),"state":state,"exit_code":code,"stream":"stdout+stderr","output":j.output.to_string(),"version":version,"offset":begin,"next_offset":end,"total_bytes":total,"truncated":end<total,"text":String::from_utf8_lossy(&slice)});
        if core::str::from_utf8(&slice).is_err() {
            v["bytes"] = json!(slice);
        }
        if let Some(slot) = missing {
            v["missing"] = json!(slot);
        }
        Ok(answer(v))
    }
    fn read(
        &self,
        c: &CallContext,
        j: &Job,
        page: OutputPage,
        wait: bool,
        request: &ObjectId,
        wait_deadline: Option<u64>,
    ) -> Result<CallOutcome, CallError> {
        let (state, code, missing) = self.state(j)?;
        if wait && state == "running" && wait_deadline.is_none_or(|t| self.s.clock.now_ns() < t) {
            let registered = self.live.with(|map| {
                let job = map.get_mut(&j.activity)?;
                job.readers.push(Reader {
                    caller: c.activity.clone(),
                    request: request.clone(),
                    page,
                    wait_deadline,
                });
                job.reader_revision = job.reader_revision.wrapping_add(1);
                Some(job.waiting.clone())
            });
            if let Some(condition) = registered {
                if let Some(condition) = condition
                    && let WaitCondition::EventSources(source) = &condition
                {
                    self.s
                        .activities
                        .interrupt_wait(&source.activity, &condition);
                }
                return Ok(CallOutcome::Pending(request.clone()));
            }
            return self.read(
                c,
                &self.job(&j.activity, c, &j.environment)?,
                page,
                false,
                request,
                None,
            );
        }
        self.preview(j, state, code, missing.as_deref(), page)
    }
    /// Read the requested page of a job’s currently published output.
    pub fn output_page(
        &self,
        caller: &CallContext,
        env: &ObjectId,
        id: &ObjectId,
        offset: u64,
    ) -> Result<CallOutcome, CallError> {
        let job = self.job(id, caller, env)?;
        let (state, code, missing) = self.state(&job)?;
        self.preview(
            &job,
            state,
            code,
            missing.as_deref(),
            OutputPage {
                offset,
                limit: OUTPUT_CHUNK,
            },
        )
    }
    fn perform(&self, launch: &Launch) -> Result<CallOutcome, CallError> {
        // ELF loading, output reads and binding publication enter the object and
        // event stores. Run them after the model step releases its carrier stack.
        let caller = &launch.caller;
        let env = &launch.environment;
        match &launch.operation {
            Operation::Run(cmd) => self.launch(launch, cmd),
            Operation::Output {
                activity,
                offset,
                wait: false,
            } => self.output_page(caller, env, activity, *offset),
            Operation::Output {
                activity,
                offset,
                wait,
            } => self.read(
                caller,
                &self.job(activity, caller, env)?,
                OutputPage {
                    offset: *offset,
                    limit: OUTPUT_CHUNK,
                },
                *wait,
                &launch.request,
                None,
            ),
            Operation::Cancel(activity) => {
                let job = self.job(activity, caller, env)?;
                if job.terminal.is_none()
                    && !self
                        .s
                        .activities
                        .get_shared(activity)
                        .is_ok_and(|a| matches!(a.state, State::Ended(_)))
                {
                    if let Err(e) = self.s.activities.cancel(activity) {
                        if e != iface_activity::ActivityError::Unknown
                            || self.saved_terminal(activity)?.is_none()
                        {
                            return Err(error(e));
                        }
                    }
                }
                self.read(
                    caller,
                    &job,
                    OutputPage::PREVIEW,
                    false,
                    &launch.request,
                    None,
                )
            }
            Operation::Bind {
                path,
                source,
                capacity,
            } => self.bind_file(caller, env, path, source, *capacity),
        }
    }
    fn run_launch(&self, launch: Launch) -> Result<(), CallError> {
        let result = self.perform(&launch);
        if !matches!(result, Ok(CallOutcome::Pending(_))) {
            self.s
                .host
                .deliver_reply(
                    &launch.caller.activity,
                    Reply::Interface {
                        request: launch.request,
                        result,
                    },
                )
                .map_err(CallError::Failed)?;
        }
        Ok(())
    }
    pub fn take_error(&self) -> Result<(), CallError> {
        self.delivery_error.with(Option::take).map_or(Ok(()), Err)
    }
    fn bind_file(
        &self,
        c: &CallContext,
        env: &ObjectId,
        path: &str,
        source: &str,
        capacity: u64,
    ) -> Result<CallOutcome, CallError> {
        let dest = match self.s.env.observe_native_file(env, path).map_err(error)? {
            FileEntry::File(binding) => Some(binding),
            _ => None,
        }.ok_or_else(|| error(
            "no waiting file slot at this path; open the absolute path and use the missing path from that operation",
        ))?;
        if !matches!(dest.target, Target::Open(TargetKind::Region)) {
            return Err(error("file already bound"));
        }
        let region = if source.is_empty() && capacity > 0 {
            let object = self.object(c, "env.region.create", vec![Value::U64(capacity)])?;
            Region {
                object,
                offset: 0,
                length: capacity,
            }
        } else if !source.is_empty() && capacity == 0 {
            match self.s.env.lookup_file(env, source).map_err(error)? {
                FileEntry::File(iface_environment::Binding {
                    target: Target::Region(region),
                    ..
                }) => region,
                _ => {
                    return Err(error(
                        "source path is not bound in this environment; file_list lists bound paths",
                    ));
                }
            }
        } else {
            return Err(error(
                "a new file needs an empty source and positive capacity in bytes; an existing source needs capacity 0",
            ));
        };
        let created = source.is_empty().then(|| region.object.clone());
        if let Err(reason) = self
            .s
            .env
            .fill_if_open(env, dest.slot, Target::Region(region))
        {
            if let Some(object) = created {
                self.s.objects.delete(&object).map_err(error)?;
            }
            return Err(error(reason));
        }
        Ok(answer(json!({"path":path,"state":"bound"})))
    }
}
fn valid_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains('\0')
}
impl KernelInterface for CommandLine {
    fn invoke(&self, c: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        let entered = agent_base::timing::now();
        let a = self.s.activities.get_shared(&c.activity).map_err(error)?;
        if a.start.agent != c.agent {
            return Err(CallError::InvalidArguments);
        }
        let env = &a.start.environment;
        let args = call.arguments.as_slice();
        agent_base::timing::mark("cli.enter", 0, 0);
        let outcome = match (call.name.as_str(), args) {
            #[cfg(feature = "native-tools")]
            ("native_run", [Value::Text(cmd), Value::Text(cwd), Value::Text(mode), Value::U64(wait), Value::U64(lifetime)]) => {
                self.native_run(c, &a.start, cmd, cwd, mode, *wait, *lifetime)
            }
            #[cfg(feature = "native-tools")]
            ("shell_output", [Value::Object(id), Value::U64(offset), Value::Bool(wait)]) if id.kind == native::TOKEN => {
                self.native_page(c,id,*offset,*wait,false)
            }
            #[cfg(feature = "native-tools")]
            ("shell_cancel", [Value::Object(id)]) if id.kind == native::TOKEN => {
                self.native_page(c,id,0,true,true)
            }
            ("shell_run", [Value::Text(cmd), Value::U64(wait), Value::U64(lifetime), Value::Bool(closed)]) => {
                self.start(c, env, cmd, *wait, *lifetime, *closed)
            }
            ("shell_output", [Value::Object(id), Value::U64(offset), Value::Bool(_)])
                if id.kind == file::TOKEN =>
            {
                self.file_page(c, &a.start, id, *offset)
            }
            ("shell_cancel", [Value::Object(id)]) if id.kind == file::TOKEN => {
                self.cancel_file(c, env, id)
            }
            ("shell_output", [Value::Object(id), Value::U64(offset), Value::Bool(wait)]) => self
                .enqueue(
                    c,
                    env,
                    Operation::Output {
                        activity: id.clone(),
                        offset: *offset,
                        wait: *wait,
                    },
                ),
            ("shell_cancel", [Value::Object(id)]) => {
                self.enqueue(c, env, Operation::Cancel(id.clone()))
            }
            ("file_list", []) => Ok(answer(
                json!({"files":self.s.env.observe_file_view(env).map_err(error)?.iter().filter(|b|matches!(b.target, Target::Region(_))).filter_map(|b|b.path.as_deref()).collect::<Vec<_>>()}),
            )),
            ("file_read", [Value::Text(p)]) if valid_path(p) => {
                self.file_call(c, &a.start, p, FileOperation::Read)
            }
            ("file_search", [Value::Text(path), Value::Text(text), Value::U64(offset)])
                if valid_path(path) && !text.is_empty() && text.len() <= 256 =>
            {
                self.search_file(c, env, path, text, *offset)
            }
            ("file_write", [Value::Text(p), Value::Text(t)])
                if valid_path(p) && !t.contains('\0') =>
            {
                self.file_call(c, &a.start, p, FileOperation::Write(t.clone()))
            }
            ("file_edit", [Value::Text(p), Value::Text(old), Value::Text(new)])
                if valid_path(p)
                    && !old.is_empty()
                    && !old.contains('\0')
                    && !new.contains('\0') =>
            {
                self.file_call(
                    c,
                    &a.start,
                    p,
                    FileOperation::Edit {
                        old: old.clone(),
                        new: new.clone(),
                    },
                )
            }
            ("file_bind", [Value::Text(p), Value::Text(source), Value::U64(capacity)]) => self
                .enqueue(
                    c,
                    env,
                    Operation::Bind {
                        path: p.clone(),
                        source: source.clone(),
                        capacity: *capacity,
                    },
                ),
            _ => Err(CallError::InvalidArguments),
        };
        if entered != 0 {
            let kind = match call.name.as_str() {
                "file_read" => Some("cli.region.read"),
                "file_write" => Some("cli.region.write"),
                "file_edit" => Some("cli.region.edit"),
                _ => None,
            };
            if let Some(kind) = kind {
                agent_base::timing::at(
                    entered,
                    kind,
                    c.activity.random as u64,
                    agent_base::timing::now().saturating_sub(entered),
                );
            } else if let Ok(CallOutcome::Pending(request)) = &outcome {
                agent_base::timing::at(entered, "cli.call.other", request.random as u64, 0);
            }
        }
        agent_base::timing::mark("cli.return", 0, 0);
        outcome
    }
}
