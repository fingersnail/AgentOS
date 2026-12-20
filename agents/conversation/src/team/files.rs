use super::*;
use iface_activity::Start;
use iface_display::gateway::{BrowserReply, GatewayCommand, PendingReply};
use iface_environment::{
    Binding, EnvironmentError, FileEntry, ForkMode, Implementor, Region, Target, TargetKind,
};
use serde::{Deserialize, Serialize};

pub(crate) struct WorkerFiles(pub Arc<dyn ObjectStore>, pub u16);

impl iface_harness::PrivateWorkspaces for WorkerFiles {
    fn file_umask(&self) -> u16 {
        self.1
    }

    fn owns_view(&self, start: &Start) -> Result<bool, CallError> {
        let Some(input) = start.input.as_ref().filter(|id| id.kind == "web-input") else {
            return Ok(false);
        };
        let assignment = read::<Assignment>(self.0.as_ref(), input).map_err(CallError::Failed)?;
        Ok(assignment.is_some_and(|work| {
            work.recipient == start.agent && work.environment.as_ref() == Some(&start.environment)
        }))
    }

    fn shell_inputs(&self, start: &Start) -> Result<Vec<iface_harness::ShellInput>, CallError> {
        if !self.owns_view(start)? {
            return Err(CallError::InvalidArguments);
        }
        let input = start.input.as_ref().ok_or(CallError::InvalidArguments)?;
        let c = read::<Computation>(self.0.as_ref(), &key("web-computation", input))
            .map_err(CallError::Failed)?;
        Ok(c.into_iter().flat_map(|c| c.files).filter_map(|f| {
            Some(iface_harness::ShellInput {
                name: f.variable?,
                path: format!("/{}", f.artifact.path),
                version: f.artifact.object?,
            })
        }).collect())
    }
}

pub fn mount_tools(
    builtins: &dyn Builtins,
    caller: &CallContext,
    env: &dyn Environments,
    view: &ObjectId,
) -> Result<(), String> {
    let outcome = builtins
        .invoke(
            caller,
            Call {
                name: "linux.mount_tools".into(),
                arguments: vec![Value::Object(view.clone())],
            },
        )
        .map_err(err)?;
    if !matches!(outcome, CallOutcome::Returned(ref values) if matches!(values.as_slice(), [Value::U64(_)]))
    {
        return Err("Cannot confirm the mounted Linux tool package".into());
    }
    env.boundary(view).map_err(err)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Artifact {
    path: String,
    object: Option<ObjectVersion>,
    offset: u64,
    length: u64,
    // Old manifests fixed the bytes but never captured the permission bits.
    #[serde(default)]
    mode: Option<u16>,
}

impl Artifact {
    fn metadata(&self, input: &ObjectId, declared_directory: Option<bool>) -> Value {
        let mut header = json!({
            "path": self.path, "input": input.to_string(),
            "kind": if self.object.is_some() { "file" } else { "directory" },
            "mode": self.mode,
            "length": self.length,
        });
        if let Some(declared) = declared_directory {
            header["declared"] = declared.into();
        }
        Value::Text(header.to_string())
    }
}

fn within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn missing_ordinary_path(paths: &[String], files: &[Artifact]) -> Option<String> {
    paths
        .iter()
        .find(|path| {
            !files
                .iter()
                .any(|f| path.strip_prefix('/') == Some(f.path.as_str()))
        })
        .map(|path| format!("Please deliver the declared file {path} first in the entrusted environment."))
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
enum DeliveryMode {
    #[default]
    Compute,
    Undeclared,
    Ordinary,
    Mixed,
}

#[derive(Default, Serialize, Deserialize)]
struct Computation {
    #[serde(default)]
    delivery: DeliveryMode,
    paths: Vec<String>,
    #[serde(default)]
    scalar: Option<ObjectId>,
    files: Vec<ComputedFile>,
}

impl Computation {
    fn missing_delivery(&self) -> Option<String> {
        match self.delivery {
            DeliveryMode::Undeclared => {
                return Some(
                    "First call work.declare_delivery to determine whether to compute the result on the input data.".into(),
                );
            }
            DeliveryMode::Ordinary => return None,
            DeliveryMode::Mixed => return self.missing_call(),
            DeliveryMode::Compute => {}
        }
        let missing: Vec<_> = self
            .paths
            .iter()
            .filter(|p| {
                !self
                    .files
                    .iter()
                    .any(|f| p.strip_prefix('/') == Some(&f.artifact.path))
            })
            .collect();
        if !missing.is_empty() {
            return Some(format!(
                "The delivery calculation is missing the file {missing:?}. Call work.run_file to return the number of bytes written in work_result as r8."
            ));
        }
        self.missing_call()
    }

    fn missing_call(&self) -> Option<String> {
        (self.files.is_empty() && self.scalar.is_none()).then(|| "Please call the compute interface first. The numerical value is returned by work.compute, and the file is exported from the work_result area using work.run_file.".into())
    }
}

#[derive(Serialize, Deserialize)]
struct ComputedFile {
    #[serde(default)]
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    variable: Option<String>,
    interface: ObjectId,
    artifact: Artifact,
}

/// Until a handoff row claims this trial, the creating carrier owns every
/// subscription and the private environment, including on an early return.
pub(super) struct CandidateTrial<'a> {
    desk: &'a Desk,
    pub(super) view: ObjectId,
    subscriptions: Vec<ObjectId>,
    input: Option<ObjectId>,
    confirmed: bool,
    computation: Option<Computation>,
}

impl<'a> CandidateTrial<'a> {
    fn new(desk: &'a Desk, view: ObjectId) -> Self {
        Self {
            desk,
            view,
            subscriptions: Vec::new(),
            input: None,
            confirmed: false,
            computation: None,
        }
    }

    pub(super) fn require_worker_declaration(&mut self) {
        self.computation = Some(Computation {
            delivery: DeliveryMode::Undeclared,
            ..Default::default()
        });
    }

    pub(super) fn use_compute_environment(&mut self, paths: Vec<String>) -> Result<(), String> {
        self.computation = Some(Computation {
            paths,
            ..Default::default()
        });
        // Keep file tools and pending-job collection. A compute assignment does
        // not need a general program launcher or a way to remount the shell tools.
        let env = &self.desk.env;
        for name in [
            "shell_run",
            "native_run",
            "linux.run",
            "linux.mount_tools",
            "file_write",
            "work.save",
        ] {
            let slot = match env.find(&self.view, name) {
                Ok(slot) => slot,
                Err(EnvironmentError::Unknown) => continue,
                Err(error) => return Err(err(error)),
            };
            if let Target::Interface(interface) = env.resolve(&self.view, slot).map_err(err)?.target
                && matches!(interface.implementor, Implementor::Kernel { name: kernel } if kernel == name)
            {
                env.remove(&self.view, slot).map_err(err)?;
            }
        }
        env.boundary(&self.view).map_err(err)
    }

    fn watch_missing(
        mut self,
        observe_inbox: bool,
        mut subscribe: impl FnMut(&ObjectId, Delivery) -> Result<ObjectId, String>,
    ) -> Result<Self, String> {
        for delivery in
            core::iter::once(Delivery::Wake).chain(observe_inbox.then_some(Delivery::Inbox))
        {
            self.subscriptions.push(subscribe(&self.view, delivery)?);
        }
        Ok(self)
    }

    pub(super) fn handoff(
        mut self,
        message: &ObjectId,
        recipient: &ObjectId,
        instruction: String,
        expected: Option<&ObjectId>,
    ) -> Result<Option<ObjectId>, String> {
        let input = self.desk.create_input(Assignment {
            message: message.clone(),
            recipient: recipient.clone(),
            instruction,
            environment: Some(self.view.clone()),
            subscriptions: self.subscriptions.clone(),
        })?;
        self.input = Some(input.clone());
        if let Some(computation) = self.computation.take() {
            self.desk.save_computation(&input, &computation)?;
        }
        // A worker may resolve its environment as soon as the handoff is visible.
        crate::handoff::bind(self.desk.store.as_ref(), &self.view, &input)?;
        let next = Handoff {
            message: message.clone(),
            recipient: recipient.clone(),
            input: input.clone(),
        };
        let admission = match expected {
            Some(old) => self.desk.records.recover_handoff(old, next.clone()),
            None => self
                .desk
                .records
                .replace_handoff(None, next.clone())
                .map(|()| true),
        };
        match admission {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                // A provider may report a notification error after committing its row.
                if self
                    .desk
                    .records
                    .handoff_for_input(&input)
                    .map_err(err)?
                    .as_ref()
                    != Some(&next)
                {
                    return Err(err(error));
                }
            }
        }
        if let Some(old) = expected {
            self.desk.pending_pins.with(|pins| pins.remove(old));
        }
        self.confirmed = true;
        Ok(Some(input))
    }
}

impl Drop for CandidateTrial<'_> {
    fn drop(&mut self) {
        if self.confirmed {
            return;
        }
        let log = |reason: String| {
            self.desk.trace(
                "trial-cleanup-error",
                || json!({"environment": self.view.to_string(), "reason": reason}),
            )
        };
        for sub in &self.subscriptions {
            if let Err(error) = self.desk.events.unsubscribe(sub) {
                log(err(error));
            }
        }
        if let Some(input) = &self.input {
            if let Err(error) = self.desk.store.delete(&key("web-computation", input))
                && error != iface_object::ObjectError::NotFound
            {
                log(err(error));
            }
            if let Err(error) = crate::handoff::unbind(self.desk.store.as_ref(), &self.view) {
                log(error);
            }
            if let Err(error) = self.desk.objects.delete(input) {
                log(err(error));
            }
        }
        if let Err(error) = self.desk.env.destroy(&self.view) {
            log(err(error));
        }
    }
}

// A leading address selects an existing worker without interpreting the task
// body. Natural-language names and ambiguous references go to the steward.
fn addressed_worker(text: &str) -> Option<ObjectId> {
    let (address, _) = text
        .trim_start()
        .strip_prefix('@')?
        .split_once([':', '：'])?;
    ObjectId::parse(address).filter(|id| id.kind == "agent")
}

struct IncomingMessage {
    text: String,
    files: Vec<UploadedFile>,
    reply: PendingReply,
}

impl Desk {
    pub fn poll_gateway(&self, gateway: &mut dyn GatewaySession) -> Result<(), String> {
        let mut messages = Vec::new();
        let result = gateway
            .poll_commands(&mut |command| self.receive_command(command, &mut messages));
        if !messages.is_empty() {
            self.publish_messages(&mut messages);
            gateway.collect_ready().map_err(err)?;
        }
        result.map_err(err)
    }

    fn publish_messages(&self, messages: &mut Vec<IncomingMessage>) {
        if messages.is_empty() {
            return;
        }
        let staged = self.batch(|| {
            Ok(messages
                .iter_mut()
                .map(|input| {
                    let message = self
                        .records
                        .message_with_files(
                            &self.chat,
                            &input.text,
                            core::mem::take(&mut input.files),
                        )
                        .map_err(|e| format!("Save user message failed {e:?}"))?;
                    let addressed = match addressed_worker(&input.text) {
                        Some(id) if self.named_worker(&id)?.is_some() => Some(id),
                        _ => None,
                    };
                    let to = if addressed.is_some() {
                        Role::Facade
                    } else {
                        Role::Steward
                    };
                    let ticket = self
                        .stage_route(&message, None, "New request", addressed.as_ref())
                        .map_err(|e| format!("Register route failed {e}"))?;
                    Ok((message, ticket, to))
                })
                .collect::<Vec<Result<_, String>>>())
        });
        match staged {
            Err(reason) => {
                for input in messages.drain(..) {
                    input.reply.complete(Err(reason.clone()));
                }
            }
            Ok(staged) => {
                for (input, result) in messages.drain(..).zip(staged) {
                    input
                        .reply
                        .complete(result.and_then(|(message, ticket, to)| {
                            self.timing(&message, "received");
                            self.emit(Update::Original {
                                message,
                                text: input.text,
                            });
                            self.send_route(&ticket, to)?;
                            Ok(vec![])
                        }));
                }
            }
        }
    }

    pub fn work_environment(
        &self,
        caller: &CallContext,
        worker: &Member,
        message: &ObjectId,
    ) -> Result<CandidateTrial<'_>, String> {
        let attachments = self
            .records
            .message_files(&self.chat, message)
            .map_err(err)?;
        if let Some(catalog) = &self.toolbox {
            mount_tools(
                catalog.as_ref(),
                caller,
                self.env.as_ref(),
                &worker.environment,
            )?;
        }
        let view = self
            .env
            .fork(&worker.environment, ForkMode::TrialCopyOnWrite)
            .map_err(err)?;
        let trial = CandidateTrial::new(self, view);
        let inputs = self.attach_files(&trial.view, &attachments)?;
        // A toolbox-free native worker still has a private HOME and TMPDIR.
        // Create it once per assignment, after attaching the input tree.
        // Never replace an existing directory, file or its permissions.
        if model_harness::cli::NATIVE_TOOLS && self.toolbox.is_none() {
            let tmp = self.env.observe_native_file(&trial.view, "/tmp").map_err(err)?;
            if tmp == FileEntry::Absent {
                self.env.mkdir(&trial.view, "/tmp", 0o700).map_err(err)?;
            }
            // A redirect opens an empty file before its producer runs. A
            // missing binding filled at that point would fix its capacity at
            // one page. Cover the worker's cwd and implicit parents too.
            // More specific declarations retain their own quota.
            if self.env.local_directory(&trial.view, "/").map_err(err)?.is_none() {
                self.env.set_local_directory(&trial.view, "/", Some(iface_environment::LocalDirectory {
                    quota_bytes: self.workspace_quota,
                })).map_err(err)?;
            }
            if let (Some(limit), Some(capacity)) = (self.workspace_quota, self.workspace_capacity) {
                self.env.grant_workspace(&trial.view, limit, capacity, &inputs).map_err(err)?;
            }
        }
        trial.watch_missing(self.trace_enabled, |view, delivery| {
            self.subscribe(
                &worker.agent,
                Some("environment.missing"),
                ObjectScope::Source(view.clone()),
                delivery,
            )
        })
    }

    fn attach_files(
        &self, view: &ObjectId, attachments: &[MessageFile],
    ) -> Result<Vec<(iface_environment::Slot, ObjectVersion)>, String> {
        let mut inputs = Vec::new();
        if attachments.is_empty() {
            return Ok(inputs);
        }
        let files: BTreeSet<_> = attachments
            .iter()
            .filter(|f| f.object.is_some())
            .map(|f| f.path.as_str())
            .collect();
        let mut directories = BTreeSet::new();
        for entry in attachments {
            let path = entry.path.as_str();
            directories.extend(path.match_indices('/').map(|(i, _)| &path[..i]));
            if entry.object.is_none() {
                directories.insert(path);
            }
        }
        // The private view must be a reachable file tree even when the package has
        // a file where the upload needs a directory, or children below an uploaded file.
        // Most uploads introduce their own workspace roots. An absent root has
        // no published descendants, so those uploads need no tool-volume scan.
        let roots: BTreeSet<_> = attachments.iter()
            .filter_map(|file| file.path.split('/').next())
            .collect();
        let mut existing = Vec::new();
        for root in roots {
            if self.env.observe_native_file(view, &format!("/{root}")).map_err(err)?
                != FileEntry::Absent
            {
                existing = self.env.observe_file_view(view).map_err(err)?;
                break;
            }
        }
        let mut removed = false;
        for binding in existing {
            if let Some(path) = binding.path.as_deref().and_then(|p| p.strip_prefix('/'))
                && (directories.contains(path)
                    || path
                        .match_indices('/')
                        .any(|(i, _)| files.contains(&path[..i])))
            {
                self.env.remove(view, binding.slot).map_err(err)?;
                removed = true;
            }
        }
        if removed {
            self.env.boundary(view).map_err(err)?;
        }
        // Materialize the parents of explicit directories even when the whole subtree
        // is empty. Byte-only uploads retain the normal implicit-parent behavior.
        let explicit: BTreeSet<_> = attachments
            .iter()
            .filter(|f| f.object.is_none())
            .map(|f| f.path.as_str())
            .collect();
        let mut parents = explicit.clone();
        for name in &explicit {
            parents.extend(name.match_indices('/').map(|(i, _)| &name[..i]));
        }
        for name in parents {
            let path = format!("/{name}");
            match self.env.lookup_file(view, &path).map_err(err)? {
                FileEntry::Directory => (),
                FileEntry::Absent => self.env.mkdir(view, &path, 0o755).map_err(err)?,
                FileEntry::File(_) => return Err(format!("Attachment directory and file conflict {path}")),
            }
            // An uploaded directory is part of this worker's writable workspace.
            // Linux applies its mode on every access. Keep inherited creation quotas.
            if explicit.contains(name)
                && self
                    .env
                    .local_directory(view, &path)
                    .map_err(err)?
                    .is_none()
            {
                self.env
                    .set_local_directory(
                        view,
                        &path,
                        Some(iface_environment::LocalDirectory {
                            quota_bytes: self.workspace_quota,
                        }),
                    )
                    .map_err(err)?;
            }
        }
        for (index, file) in attachments.iter().enumerate() {
            let Some(revision) = &file.object else { continue };
            let length = match self.store.revision_byte_len(revision) {
                Ok(length) => length,
                // A provider may own the revision outside the mounted store.
                Err(iface_object::ObjectError::NotFound | iface_object::ObjectError::Unsupported) => {
                    self.objects.retain_version(revision).and_then(|pin| pin.read()).map_err(err)?.data.bytes.len()
                }
                Err(error) => return Err(err(error)),
            };
            let region = Region::from_revision(self.objects.as_ref(), revision, length as u64).map_err(err)?;
            let path = format!("/{}", file.path);
            let name = self.attachment_name(view, index, &region)?;
            let existing = self.env.lookup_file(view, &path).map_err(err)?;
            let file_slot = match existing {
                FileEntry::Directory => return Err(format!("Attachment path is directory {path}")),
                FileEntry::File(binding) => binding.slot,
                FileEntry::Absent => self
                    .env
                    .declare(view, &name, TargetKind::Region, Some(&path))
                    .map_err(err)?,
            };
            self.env
                .bind(view, file_slot, Target::Region(region.clone()))
                .map_err(err)?;
            // Only revisions supplied by this message can be input grants.
            // A missing mode retains normal writable attachment semantics.
            if file.mode.is_some_and(|mode| mode & 0o222 == 0) {
                inputs.push((file_slot, revision.clone()));
            }
            // Keep a pre-existing file slot visible to its other callers. Both names refer
            // to the same writable bytes in this handoff, including writes made by Linux.
            if self.env.find(view, &name).ok() != Some(file_slot) {
                let alias = self
                    .env
                    .declare(view, &name, TargetKind::Region, None)
                    .map_err(err)?;
                self.env
                    .bind(view, alias, Target::Region(region))
                    .map_err(err)?;
            }
        }
        self.env.boundary(view).map_err(err)?;
        for entry in attachments {
            if let Some(mode) = entry.mode {
                self.env
                    .chmod(view, &format!("/{}", entry.path), mode)
                    .map_err(err)?;
            }
        }
        Ok(inputs)
    }

    pub(super) fn attachment_name(
        &self,
        view: &ObjectId,
        index: usize,
        region: &Region,
    ) -> Result<String, String> {
        let mut name = format!("upload{index}");
        loop {
            match self.env.find(view, &name) {
                Err(EnvironmentError::Unknown) => return Ok(name),
                Err(error) => return Err(err(error)),
                Ok(slot) => {
                    if self.env.resolve(view, slot).map_err(err)?.target
                        == Target::Region(region.clone())
                    {
                        return Ok(name);
                    }
                    name.push('_');
                }
            }
        }
    }

    fn receive_command(
        &self,
        command: GatewayCommand,
        messages: &mut Vec<IncomingMessage>,
    ) -> Result<BrowserReply, String> {
        if !matches!(command, GatewayCommand::Message { .. }) {
            self.publish_messages(messages);
        }
        let mut enqueue = |text, files| {
            self.model.as_ref().map_err(Clone::clone)?;
            let reply = web_agent_services::pending_reply();
            messages.push(IncomingMessage {
                text,
                files,
                reply: reply.clone(),
            });
            Ok(BrowserReply::Pending(reply))
        };
        match command {
            GatewayCommand::Message { text, files } => enqueue(text, files),
            GatewayCommand::Select(rev) => {
                self.select(rev)?;
                Ok(BrowserReply::Ready(vec![]))
            }
            GatewayCommand::Interact(interaction) => {
                if let Some(input) = self.display_input(&interaction.display)? {
                    let work: Assignment = self.get(&input)?;
                    self.timing(&work.message, "click-received");
                }
                self.displays.interact(interaction).map_err(err)?;
                Ok(BrowserReply::Ready(vec![]))
            }
            GatewayCommand::Call { display, call } => {
                self.browser_calls.submit(display, call)
            }
            GatewayCommand::Files { message, metadata } => {
                let (handoff, files) = self.delivered_files(&message)?;
                let mut declared = BTreeSet::new();
                if metadata
                    && let Some(c) = read::<Computation>(
                        self.store.as_ref(),
                        &key("web-computation", &handoff.input),
                    )?
                {
                    declared.extend(c.paths);
                }
                agent_base::timing::mark("gateway.message_step", message.random as u64, 0);
                Ok(BrowserReply::Ready(
                    files
                        .into_iter()
                        .filter(|f| metadata || f.object.is_some())
                        .map(|f| {
                            if metadata {
                                let directory = f
                                    .object
                                    .is_none()
                                    .then(|| declared.contains(&format!("/{}", f.path)));
                                f.metadata(&handoff.input, directory)
                            } else {
                                Value::Text(f.path)
                            }
                        })
                        .collect(),
                ))
            }
            GatewayCommand::Export {
                message,
                path,
                offset,
                metadata,
            } => {
                let (handoff, files) = self.delivered_files(&message)?;
                let file = files
                    .iter()
                    .find(|f| f.path == path)
                    .ok_or("The path is not found in the product")?;
                let Some(revision) = file.object.as_ref() else {
                    if !metadata || offset != 0 {
                        return Err("Directory has no file content".into());
                    }
                    return Ok(BrowserReply::Ready(vec![
                        Value::U64(0),
                        Value::Bytes(Vec::new()),
                        Value::Object(handoff.input.clone()),
                        file.metadata(&handoff.input, None),
                    ]));
                };
                let length = file
                    .length
                    .checked_sub(offset)
                    .ok_or("Offset exceeds end of file")?
                    .min(8192);
                let start = usize::try_from(file.offset.checked_add(offset).ok_or("Offset Overflow")?)
                    .map_err(err)?;
                let end = start.checked_add(length as usize).ok_or("Offset Overflow")?;
                let pin = self
                    .artifact_pins
                    .with(|pins| pins.get(revision).cloned())
                    .ok_or("Product file version not retained")?;
                let pages = match self.objects.region_pages(pin.revision()) {
                    Err(iface_object::ObjectError::Unsupported) => {
                        self.store.read_pages(pin.revision()).map(|r| r.pages)
                    }
                    result => result,
                };
                let bytes = match pages {
                    Ok(pages) => {
                        let mut bytes = vec![0; length as usize];
                        pages.read_range(start, &mut bytes).map_err(err)?;
                        bytes
                    }
                    Err(
                        iface_object::ObjectError::NotFound
                        | iface_object::ObjectError::Unsupported,
                    ) => pin
                        .read()
                        .map_err(err)?
                        .data
                        .bytes
                        .get(start..end)
                        .ok_or("Invalid file scope")?
                        .to_vec(),
                    Err(error) => return Err(err(error)),
                };
                let mut values = vec![
                    Value::U64(file.length), Value::Bytes(bytes), Value::Object(handoff.input.clone()),
                ];
                if metadata {
                    values.push(file.metadata(&handoff.input, None));
                }
                Ok(BrowserReply::Ready(values))
            }
        }
    }

    fn delivered_files(&self, message: &ObjectId) -> Result<(Handoff, Vec<Artifact>), String> {
        self.records
            .message_files(&self.chat, message)
            .map_err(err)?;
        let h = self.current(message)?.ok_or("Message has not been handed over")?;
        if self.linked("web-delivered", &h.input)?.is_none() {
            return Err("Worker has not delivered the file yet".into());
        }
        let files = self
            .saved_artifacts(&key("web-artifacts", &h.input))?
            .ok_or("The handoff is missing its pinned delivery manifest")?;
        Ok((h, files))
    }

    fn saved_artifacts(&self, key: &ObjectId) -> Result<Option<Vec<Artifact>>, String> {
        let files = read::<Vec<Artifact>>(self.store.as_ref(), key)?;
        if let Some(files) = &files {
            let pins = self.new_artifact_pins(files)?;
            self.artifact_pins.with(|owned| owned.extend(pins));
        }
        Ok(files)
    }

    fn delivery_bindings(&self, env: &ObjectId, roots: &[String]) -> Result<Vec<Binding>, String> {
        if roots.is_empty() {
            return self.env.observe_file_view(env).map_err(err);
        }
        // A declared delivery may occupy only a few slots alongside a large
        // tool volume. Follow the published paths and preserve their slot order.
        let mut files = BTreeMap::new();
        let mut directories = Vec::new();
        for root in roots {
            match self.env.observe_native_file(env, root).map_err(err)? {
                FileEntry::File(file) if matches!(file.target, Target::Region(_)) => {
                    files.insert(file.slot, file);
                }
                FileEntry::Directory => directories.push(root.clone()),
                _ => {}
            }
        }
        let mut visited = BTreeSet::new();
        while let Some(path) = directories.pop() {
            let prefix = format!("{path}/");
            if !visited.insert(path) {
                continue;
            }
            self.env.visit_directory_children(env, &prefix, &mut |name, child| {
                match child {
                    Some(file) if matches!(file.target, Target::Region(_)) => {
                        files.entry(file.slot).or_insert_with(|| file.clone());
                    }
                    None => directories.push(format!("{prefix}{name}")),
                    _ => {}
                }
                Ok(())
            }).map_err(err)?;
        }
        Ok(files.into_values().collect())
    }

    fn verify_artifacts(
        &self,
        input: &ObjectId,
        paths: &[String],
    ) -> Result<Vec<Artifact>, String> {
        let work: Assignment = self.get(input)?;
        let Some(env) = work.environment else {
            return Ok(Vec::new());
        };
        let base = self
            .members
            .with(|m| m.iter().find(|m| m.agent == work.recipient).cloned())
            .ok_or("Worker does not exist")?;
        let entries = self
            .records
            .message_files(&self.chat, &work.message)
            .map_err(err)?;
        let attached: BTreeSet<_> = entries.iter().map(|f| f.path.as_str()).collect();
        let attached_dirs: BTreeSet<_> = entries
            .iter()
            .filter(|f| f.object.is_none())
            .map(|f| format!("/{}", f.path))
            .collect();
        let inherited: alloc::collections::BTreeMap<_, _> = self
            .delivery_bindings(&base.environment, paths)?
            .into_iter()
            .filter_map(|b| match (b.path, b.target) {
                (Some(path), Target::Region(region)) => Some((path, region)),
                _ => None,
            })
            .collect();
        // Tool aliases can share a backing object. Resolve each source revision
        // once, so an unchanged inherited tool stays outside the handoff.
        let mut pinned = alloc::collections::BTreeMap::new();
        let mut source = |id: &ObjectId| -> Result<ObjectVersion, String> {
            if let Some(version) = pinned.get(id) {
                return Ok(ObjectVersion::clone(version));
            }
            let version = self.env.mapping_pin(id).map_err(err)?.source;
            pinned.insert(id.clone(), version.clone());
            Ok(version)
        };
        let mut files = Vec::new();
        for b in self.delivery_bindings(&env, paths)? {
            if let (Some(path), Target::Region(region)) = (b.path, b.target)
                && let Some(relative) = path.strip_prefix('/')
                && valid_file_path(relative)
            {
                // An untouched trial region can still point to the original
                // file. Pin the revision Linux maps, including embedded NULs.
                let version = source(&region.object)?;
                let mode = self.env.file_mode(&env, &path).map_err(err)?;
                if !attached.contains(relative)
                    && let Some(original) = inherited.get(&path)
                    && region.offset == original.offset
                    && region.length == original.length
                    && version == source(&original.object)?
                    && mode == self.env.file_mode(&base.environment, &path).map_err(err)?
                {
                    continue;
                }
                files.push(Artifact {
                    path: relative.into(),
                    object: Some(version),
                    // The Linux view uses 0555 for immutable ambient files and
                    // 0777 for ordinary regions until the first explicit chmod.
                    mode: Some(mode.unwrap_or(match region.object.kind.as_str() {
                        "linux-readonly-file" | "linux-tool-volume-file" => 0o555,
                        _ => 0o777,
                    })),
                    offset: region.offset,
                    length: self
                        .file_metadata
                        .as_ref()
                        .map_or(region.length, |metadata| metadata.committed_len(&region)),
                });
            }
        }
        self.append_directories(&env, &base.environment, &attached_dirs, paths, &mut files)?;
        Ok(files)
    }

    fn append_directories(
        &self,
        env: &ObjectId,
        base: &ObjectId,
        attached: &BTreeSet<String>,
        paths: &[String],
        files: &mut Vec<Artifact>,
    ) -> Result<(), String> {
        // directories() includes empty explicit directories. Ancestors of
        // published bindings are also directories in the Linux view.
        let mut candidates: BTreeSet<_> = self
            .env
            .directories(env)
            .map_err(err)?
            .into_iter()
            .collect();
        let mut selected = BTreeSet::new();
        for file in files.iter() {
            selected.extend(
                file.path
                    .match_indices('/')
                    .map(|(i, _)| format!("/{}", &file.path[..i])),
            );
        }
        for path in paths {
            if !files
                .iter()
                .any(|f| path.strip_prefix('/') == Some(f.path.as_str()))
                && self.env.lookup_file(env, path).map_err(err)? == FileEntry::Directory
            {
                candidates.insert(path.clone());
                selected.insert(path.clone());
            }
        }
        candidates.extend(attached.iter().cloned());
        for path in candidates {
            if !path.strip_prefix('/').is_some_and(valid_file_path) {
                continue;
            }
            if attached.contains(&path) || paths.iter().any(|root| within(&path, root)) {
                if self.env.lookup_file(env, &path).map_err(err)? == FileEntry::Directory {
                    selected.insert(path);
                }
            } else if (paths.is_empty() || attached.iter().any(|root| within(&path, root)))
                && (self.env.lookup_file(base, &path).map_err(err)? != FileEntry::Directory
                    || self.env.file_mode(base, &path).map_err(err)?
                        != self.env.file_mode(env, &path).map_err(err)?)
            {
                selected.insert(path);
            }
        }
        let ancestors: BTreeSet<_> = selected
            .iter()
            .flat_map(|p| {
                p.match_indices('/')
                    .filter(|(i, _)| *i != 0)
                    .map(|(i, _)| String::from(&p[..i]))
            })
            .collect();
        selected.extend(ancestors);
        for path in selected {
            let mode = self
                .env
                .file_mode(env, &path)
                .map_err(err)?
                .unwrap_or(0o755);
            files.push(Artifact {
                path: path[1..].into(),
                object: None,
                offset: 0,
                length: 0,
                mode: Some(mode),
            });
        }
        Ok(())
    }

    fn new_artifact_pins(
        &self,
        files: &[Artifact],
    ) -> Result<BTreeMap<ObjectVersion, VersionHandle>, String> {
        let mut pins = BTreeMap::new();
        for revision in files.iter().filter_map(|f| f.object.clone()) {
            if !pins.contains_key(&revision)
                && !self
                    .artifact_pins
                    .with(|owned| owned.contains_key(&revision))
            {
                let pin = self.objects.retain_version(&revision).map_err(err)?;
                pins.insert(revision, pin);
            }
        }
        Ok(pins)
    }

    pub(super) fn check_compute_mode(&self, input: &ObjectId) -> Result<(), String> {
        if let Some(c) = read::<Computation>(self.store.as_ref(), &key("web-computation", input))?
            && !matches!(c.delivery, DeliveryMode::Compute | DeliveryMode::Mixed)
        {
            return Err("Select the compute delivery mode for this assignment first".into());
        }
        Ok(())
    }

    pub(super) fn declare_delivery(
        &self,
        input: &ObjectId,
        mode: &str,
        outputs: &str,
    ) -> Result<CallOutcome, String> {
        let mut c: Computation = self.get(&key("web-computation", input))?;
        let paths: Vec<String> = serde_json::from_str(outputs).map_err(err)?;
        if paths
            .iter()
            .any(|p| !p.strip_prefix('/').is_some_and(valid_file_path))
        {
            return Err("The result file needs a valid absolute path".into());
        }
        let delivery = match mode {
            "compute" => DeliveryMode::Compute,
            "mixed" => DeliveryMode::Mixed,
            "ordinary" => DeliveryMode::Ordinary,
            _ => return Err("Please select compute, mixed, or ordinary delivery method".into()),
        };
        if c.delivery != DeliveryMode::Undeclared && c.delivery != delivery {
            return Err("The delivery method for this commission has been determined.".into());
        }
        let mut changed = c.delivery != delivery;
        c.delivery = delivery;
        for path in paths {
            if !c.paths.contains(&path) {
                c.paths.push(path);
                changed = true;
            }
        }
        if changed {
            // The caller holds the message writer through this update. Once
            // published, the handoff names exactly the revisions already pinned.
            match self.store.latest_version(&key("web-artifacts", input)) {
                Ok(_) => return Err("The list of documents to be transferred has been sealed.".into()),
                Err(iface_object::ObjectError::NotFound) => {}
                Err(error) => return Err(err(error)),
            }
            self.save_computation(input, &c)?;
        }
        Ok(CallOutcome::Returned(Vec::new()))
    }

    fn mixed_artifacts(&self, input: &ObjectId, c: &Computation) -> Result<Vec<Artifact>, String> {
        let mut files = self.verify_artifacts(input, &c.paths)?;
        let mut retained = BTreeMap::new();
        for computed in &c.files {
            let artifact = &computed.artifact;
            let path = format!("/{}", artifact.path);
            if c.paths.is_empty() || c.paths.iter().any(|root| within(&path, root)) {
                retained.insert(artifact.path.as_str(), artifact);
            }
        }
        // A subsequent shell command may chmod or rewrite a computed file. Deliver
        // the actual mode and the immutable revision produced by its last computation.
        for file in &mut files {
            if let Some(artifact) = retained.remove(file.path.as_str()) {
                let mode = file.mode.or(artifact.mode);
                *file = artifact.clone();
                file.mode = mode;
            }
        }
        files.extend(retained.into_values().cloned());
        Ok(files)
    }

    pub(super) fn missing_computed_file(&self, input: &ObjectId) -> Result<Option<String>, String> {
        let Some(c) = read::<Computation>(self.store.as_ref(), &key("web-computation", input))?
        else {
            return Ok(None);
        };
        if let Some(reason) = c.missing_delivery() {
            return Ok(Some(reason));
        }
        if c.delivery == DeliveryMode::Mixed && !c.paths.is_empty() {
            return Ok(missing_ordinary_path(&c.paths, &self.mixed_artifacts(input, &c)?));
        }
        if c.delivery == DeliveryMode::Ordinary && !c.paths.is_empty() {
            let files = self.verify_artifacts(input, &c.paths)?;
            return Ok(missing_ordinary_path(&c.paths, &files));
        }
        Ok(None)
    }

    pub(super) fn file_delivery_hint(
        &self,
        input: &ObjectId,
    ) -> Result<Option<String>, String> {
        let c = read::<Computation>(self.store.as_ref(), &key("web-computation", input))?;
        Ok(c.and_then(|c| match c.delivery {
            DeliveryMode::Compute if !c.paths.is_empty() => c.missing_delivery(),
            DeliveryMode::Ordinary if !c.paths.is_empty() => Some(format!(
                "Current standard delivery list: {:?}. Export only these paths and their sub-items under the listed directories. Please refer to the user's requirements, including files generated by running the program; any missing paths can be appended using work.declare_delivery in the same pattern before the final answer.",
                c.paths
            )),
            _ => None,
        }))
    }

    pub(super) fn recorded_scalar(
        &self,
        input: &ObjectId,
        caller: &CallContext,
        success: bool,
    ) -> Result<(), String> {
        let pending = key("web-scalar-run", &caller.activity);
        let Some(flow) = read::<ObjectId>(self.store.as_ref(), &pending)? else {
            return Ok(());
        };
        if crate::handoff::lookup(self.store.as_ref(), &flow)?.as_ref() != Some(input) {
            return Ok(());
        }
        if success {
            let assignment: Assignment = self.get(input)?;
            self.ordered(&assignment.message, || {
                if self
                    .current(&assignment.message)?
                    .as_ref()
                    .is_some_and(|h| h.input == *input)
                    && let Some(mut computation) =
                        read::<Computation>(self.store.as_ref(), &key("web-computation", input))?
                {
                    computation.scalar = Some(flow);
                    self.save_computation(input, &computation)?;
                }
                Ok(())
            })?;
        }
        self.store.delete(&pending).map_err(err)
    }

    fn save_computation(&self, input: &ObjectId, c: &Computation) -> Result<(), String> {
        let refs: Vec<_> = core::iter::once(input)
            .chain(c.scalar.iter())
            .chain(
                c.files
                    .iter()
                    .flat_map(|f| core::iter::once(&f.interface).chain(f.artifact.object.as_ref().map(|v| &v.id))),
            )
            .collect();
        self.put(&key("web-computation", input), c, &refs)
    }

    pub(super) fn record_exports(
        &self,
        input: &ObjectId,
        view: &ObjectId,
        name: &str,
        flow: &ObjectId,
        results: Vec<(&str, ObjectVersion, u64)>,
        shell: &[(String, String)],
    ) -> Result<(), String> {
        let Some(mut c) = read::<Computation>(self.store.as_ref(), &key("web-computation", input))? else {
            return Ok(());
        };
        if results.is_empty() {
            c.scalar = Some(flow.clone());
        }
        let mut pins = BTreeMap::new();
        for (path, version, length) in results {
            pins.insert(path.into(), self.objects.retain_version(&version).map_err(err)?);
            let artifact = Artifact {
                path: path.trim_start_matches('/').into(),
                object: Some(version),
                mode: Some(self.env.file_mode(view, path).map_err(err)?.unwrap_or(0o777)),
                offset: 0,
                length,
            };
            c.files.retain(|f| f.artifact.path != artifact.path);
            let variable = shell.iter().find(|(_, p)| p == path).map(|(key, _)| key.clone());
            c.files.push(ComputedFile { name: name.into(), variable, interface: flow.clone(), artifact });
        }
        self.save_computation(input, &c)?;
        self.pending_pins.with(|owned| owned.entry(input.clone()).or_default().extend(pins));
        Ok(())
    }

    pub fn pin_reply_files(&self, handoff: &Handoff) -> Result<(), String> {
        let manifest = key("web-artifacts", &handoff.input);
        if self.saved_artifacts(&manifest)?.is_none() {
            let computation =
                read::<Computation>(self.store.as_ref(), &key("web-computation", &handoff.input))?;
            let files = match computation {
                Some(c) if c.delivery == DeliveryMode::Mixed => {
                    if let Some(reason) = c.missing_call() {
                        return Err(reason);
                    }
                    let files = self.mixed_artifacts(&handoff.input, &c)?;
                    if let Some(reason) = missing_ordinary_path(&c.paths, &files) {
                        return Err(reason);
                    }
                    files
                }
                Some(c) if c.delivery != DeliveryMode::Ordinary => {
                    if let Some(reason) = c.missing_delivery() {
                        return Err(reason);
                    }
                    let paths = c.paths;
                    let mut files: Vec<_> = c.files.into_iter().map(|f| f.artifact).collect();
                    if !files.is_empty() {
                        let work: Assignment = self.get(&handoff.input)?;
                        let env = work.environment.ok_or("Calculation delivery is missing environment")?;
                        for f in &mut files {
                            // work.run_file publishes a fresh writable output region.
                            f.mode = Some(self.env.file_mode(&env, &format!("/{}", f.path))
                                .map_err(err)?.unwrap_or(0o777));
                        }
                        let base = self.members.with(|m| m.iter().find(|m| m.agent == work.recipient).cloned())
                            .ok_or("Worker does not exist")?;
                        let attached = self.records.message_files(&self.chat, &work.message).map_err(err)?
                            .into_iter().filter(|f| f.object.is_none()).map(|f| format!("/{}", f.path)).collect();
                        self.append_directories(&env, &base.environment, &attached, &paths, &mut files)?;
                    }
                    files
                }
                declaration => {
                    let paths = declaration.as_ref().map_or(&[][..], |c| c.paths.as_slice());
                    let files = self.verify_artifacts(&handoff.input, paths)?;
                    if let Some(reason) = missing_ordinary_path(paths, &files) {
                        return Err(reason);
                    }
                    files
                }
            };
            let refs: Vec<_> = core::iter::once(&handoff.input)
                .chain(files.iter().filter_map(|f| f.object.as_ref().map(|r| &r.id)))
                .collect();
            let pins = self.new_artifact_pins(&files)?;
            self.put(&manifest, &files, &refs)?;
            self.artifact_pins.with(|owned| owned.extend(pins));
        }
        self.pending_pins.with(|pins| pins.remove(&handoff.input));
        Ok(())
    }
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod tests;
