use super::super::compute::pending_file;
use super::*;
use web_agent_services::program::{bind_input, input_region};
use alloc::boxed::Box;
use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};
use iface_activity::{EndState, State, WaitCondition};
use iface_event::{Cause, PeriodicEvents, TIMER_EXPIRED};
use iface_platform::{BootConfig, BootFiles, Carriers, CpuId, PlatformError};
use iface_serial::SerialError;

#[path = "service_lifecycle_tests.rs"]
mod service_lifecycle_tests;
#[path = "delegation_tests.rs"]
mod delegation_tests;

#[derive(Default)]
struct Platform(AtomicU64);
impl iface_harness::FileMetadata for Platform {
    fn committed_len(&self, region: &Region) -> u64 {
        // The fixture publishes exact-length regions without a file writer.
        region.length
    }
}
impl iface_platform::MemoryAccounting for Platform {
    fn snapshot(&self) -> iface_platform::MemoryUsage {
        iface_platform::MemoryUsage {
            kernel_image_bytes: 0, heap_allocated_bytes: 0, heap_reserved_bytes: 0,
            frame_bytes: 0, used_bytes: 0,
        }
    }
    fn capacity_bytes(&self) -> Option<u64> { Some(64 << 20) }
}
impl Clock for Platform {
    fn now_ns(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
}
impl Entropy for Platform {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&self.now_ns().to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}
impl BootConfig for Platform {
    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "GATEWAY_TRACE" => Some("1"),
            "MODEL_BASE_URL" => Some("http://127.0.0.1/v1"),
            "MODEL_NAME" => Some("mock"),
            _ => None,
        }
    }
}
impl BootFiles for Platform {
    fn get(&self, _: &str) -> Option<&[u8]> {
        None
    }
    fn names(&self) -> Vec<&str> {
        Vec::new()
    }
}
impl SerialDevice for Platform {
    fn write(&self, _: &[u8]) -> Result<(), SerialError> {
        Ok(())
    }
    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}
impl Carriers for Platform {
    fn dispatch(&self, _: CpuId, work: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError> {
        work();
        Ok(())
    }
}
impl iface_http::HttpClient for Platform {
    fn start(
        &self,
        _: iface_http::Request,
        _: iface_http::ExchangeOptions,
    ) -> Result<Box<dyn iface_http::ResponseStream>, iface_http::Error> {
        panic!("unexpected model request in handoff test")
    }
}
struct Timer(ThreadLock<Option<(ObjectId, NonZeroU64)>>);
impl PeriodicEvents for Timer {
    fn arm(&self, source: &ObjectId, period: NonZeroU64) {
        self.0.with(|slot| *slot = Some((source.clone(), period)));
    }
}
struct Fixture {
    desk: Arc<Desk>,
    runtime: Arc<agent_runtime::Runtime>,
    timer: Arc<Timer>,
}
impl Fixture {
    fn new() -> Self {
        Self::with_config(Platform::default())
    }
    fn with_config(config: impl BootConfig + 'static) -> Self {
        Self::with_registry(config, None).0
    }
    fn with_registry(
        config: impl BootConfig + 'static,
        http: Option<Arc<dyn iface_http::HttpClient>>,
    ) -> (Self, Registry) {
        let mut r = Registry::default();
        let platform = Arc::new(Platform::default());
        r.provide::<Arc<dyn Clock>>(platform.clone());
        r.provide::<Arc<dyn iface_platform::MemoryAccounting>>(platform.clone());
        r.provide::<Arc<dyn Entropy>>(platform.clone());
        r.provide::<Arc<dyn BootFiles>>(platform.clone());
        r.provide::<Arc<dyn BootConfig>>(Arc::new(config));
        r.provide::<Arc<dyn Carriers>>(platform.clone());
        r.provide::<Arc<dyn SerialDevice>>(platform.clone());
        r.provide::<Arc<dyn iface_harness::FileMetadata>>(platform.clone());
        r.provide::<Arc<dyn iface_http::HttpClient>>(http.unwrap_or(platform));
        r.provide((|| 0) as fn() -> u32);
        r.provide(agent_assembly::RunUntilIdle(|| {}));
        agent_services::install(&mut r);
        agent_env::install(&mut r);
        web_agent_services::install(
            &mut r,
            crate::worker_workspaces,
            |r| agent_model::install(r, Default::default()),
            webgw::records::install,
        );
        let timer = Arc::new(Timer(ThreadLock::new(None)));
        let runtime = Arc::clone(r.require());
        let desk = super::super::mount_desk(&r, timer.as_ref()).unwrap();
        desk.activities.set_manual_claims(true);
        (Self { desk, runtime, timer }, r)
    }
    fn advance(&self, activity: &ObjectId) -> State {
        let active = self.desk.activities.next_shared(0).unwrap();
        assert_eq!(&active.id, activity);
        let watch = self
            .desk
            .activities
            .watch_reclamation(activity)
            .unwrap()
            .unwrap();
        self.runtime.run_claimed(&active).unwrap();
        watch
            .result
            .terminal()
            .map(State::Ended)
            .unwrap_or_else(|| self.desk.activities.get(activity).unwrap().state)
    }
    fn message(&self) -> ObjectId {
        self.desk
            .records
            .message(&self.desk.chat, "handoff")
            .unwrap()
    }
    fn trial(&self, message: &ObjectId) -> (Member, CandidateTrial<'_>) {
        let desk = &self.desk;
        let worker = desk.member(Role::Worker).unwrap();
        let caller = CallContext {
            activity: desk.new_id("activity").unwrap(),
            agent: desk.member(Role::Facade).unwrap().agent,
        };
        let trial = desk.work_environment(&caller, &worker, message).unwrap();
        (worker, trial)
    }
}

#[test]
fn unavailable_model_rejects_browser_messages_before_saving_them() {
    use iface_display::{EntryKind, UploadedFile};

    struct Values(&'static [(&'static str, &'static str)]);
    impl BootConfig for Values {
        fn get(&self, key: &str) -> Option<&str> {
            self.0.iter().find_map(|&(name, value)| (name == key).then_some(value))
        }
    }
    let cases = [
        (Values(&[]), web_agent_services::MODEL_CONFIGURATION),
        (
            Values(&[
                ("MODEL_BASE_URL", "http://provider.example/v1"),
                ("MODEL_NAME", "example"),
                ("MODEL_API_KEY", "test-placeholder"),
            ]),
            "MODEL_API_KEY requires an HTTPS MODEL_BASE_URL",
        ),
        (
            Values(&[
                ("MODEL_BASE_URL", "http://provider.example/v1"),
                ("MODEL_NAME", "example"),
                ("MODEL_IN_FLIGHT", "0"),
            ]),
            "MODEL_IN_FLIGHT must be greater than zero",
        ),
    ];
    for (config, reason) in cases {
        let f = Fixture::with_config(config);
        let desk = &f.desk;
        let mut messages = Vec::new();
        let before = desk.records.entries(&desk.chat).unwrap();
        for command in [
            GatewayCommand::Message { text: "hello".into(), files: vec![] },
            GatewayCommand::Message {
                text: "read this".into(),
                files: vec![UploadedFile {
                    path: "note.txt".into(),
                    bytes: b"sample".to_vec(),
                    kind: EntryKind::File,
                    mode: None,
                }],
            },
        ] {
            let error = desk.receive_command(command, &mut messages).err();
            assert_eq!(error.as_deref(), Some(reason));
        }
        assert!(messages.is_empty());
        assert_eq!(desk.records.entries(&desk.chat).unwrap(), before);
        let clear_display = GatewayCommand::Select(None);
        assert!(matches!(
            desk.receive_command(clear_display, &mut messages),
            Ok(BrowserReply::Ready(_))
        ));
    }
}

#[test]
fn named_worker_requires_an_installed_worker_and_a_live_environment() {
    let f = Fixture::new();
    let desk = &f.desk;
    let first = desk.member(Role::Worker).unwrap();
    let second = desk
        .create_member(Role::Worker, first.program.clone(), "second worker")
        .unwrap();
    let facade = desk.member(Role::Facade).unwrap();
    assert!(desk.named_worker(&facade.agent).unwrap().is_none());
    assert!(desk.named_worker(&desk.new_id("agent").unwrap()).unwrap().is_none());
    assert_eq!(desk.named_worker(&second.agent).unwrap().unwrap().agent, second.agent);

    desk.store.delete(&first.environment).unwrap();
    assert!(desk.named_worker(&first.agent).unwrap().is_none());
    assert_eq!(desk.workers().unwrap().len(), 1);
    assert_eq!(desk.named_worker(&second.agent).unwrap().unwrap().agent, second.agent);
    desk.store.delete(&second.agent).unwrap();
    assert!(desk.named_worker(&second.agent).unwrap().is_none());
    assert!(desk.workers().unwrap().is_empty());
}

#[test]
fn browser_address_hands_the_original_to_the_named_worker_without_a_model() {
    let f = Fixture::new();
    let d = &f.desk;
    let worker = d.member(Role::Worker).unwrap().agent;
    let text = format!("@{}：计算输入数据的总数，导出到 /count", worker.to_string());
    let reply = web_agent_services::pending_reply();
    d.publish_messages(&mut vec![IncomingMessage {
        text: text.clone(),
        files: vec![],
        reply: reply.clone(),
    }]);
    reply.take().unwrap().unwrap();
    let message = d
        .records
        .entries(&d.chat)
        .unwrap()
        .into_iter()
        .find_map(|entry| match entry {
            ConversationEntry::Original {
                message,
                text: original,
            } if original == text => Some(message.id),
            _ => None,
        })
        .unwrap();
    let ticket = d.linked("web-current-route", &message).unwrap().unwrap();
    assert_eq!(d.get::<Ticket>(&ticket).unwrap().stage, Stage::Direct);
    let root = d.host.wake_one().unwrap().unwrap();
    assert_eq!(f.advance(&root), State::Ended(EndState::Completed(None)));
    let handoff = d.current(&message).unwrap().unwrap();
    assert_eq!(handoff.recipient, worker);
    assert!(d.pin_reply_files(&handoff).is_err());
    d.declare_delivery(&handoff.input, "compute", r#"["/count"]"#)
        .unwrap();
    assert!(
        d.declare_delivery(&handoff.input, "ordinary", "[]")
            .is_err()
    );
    let assignment: Assignment = d.get(&handoff.input).unwrap();
    let view = assignment.environment.unwrap();
    bind_input(
        d.env.as_ref(),
        &view,
        "/count",
        input_region(d.objects.as_ref(), b"unverified").unwrap(),
    )
    .unwrap();
    d.env.boundary(&view).unwrap();
    assert!(d.pin_reply_files(&handoff).is_err());
    let caller = CallContext {
        agent: worker.clone(),
        activity: d.new_id("activity").unwrap(),
    };
    let (run_key, output) = pending_file(d, &caller, &handoff.input, &view, "/count", b"42");
    d.finish_file_run(&caller, &handoff.input, Ok(vec![Value::U64(2)]))
        .unwrap();
    assert!(matches!(
        d.objects.read(&output, None),
        Err(iface_object::ObjectError::NotFound)
    ));
    assert!(read::<Json>(d.store.as_ref(), &run_key).unwrap().is_none());
    d.pin_reply_files(&handoff).unwrap();
    let files = d
        .saved_artifacts(&key("web-artifacts", &handoff.input))
        .unwrap()
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "count");
    assert_eq!(files[0].length, 2);
    let published = d
        .objects
        .retain_version(files[0].object.as_ref().unwrap())
        .unwrap();
    assert_eq!(published.read().unwrap().data.bytes, b"42");
    for role in [Role::Steward, Role::Router] {
        assert!(
            d.events
                .pending_wakes(&d.member(role).unwrap().agent)
                .is_empty()
        );
    }
}

#[test]
fn declared_directory_delivery_visits_each_published_file_once_in_slot_order() {
    let f = Fixture::new();
    let desk = &f.desk;
    let (_, trial) = f.trial(&f.message());
    let env = &trial.view;
    for path in ["/app/z/result", "/usr/bin/tool", "/app/a", "/app-extra/leak"] {
        bind_input(
            desk.env.as_ref(),
            env,
            path,
            input_region(desk.objects.as_ref(), path.as_bytes()).unwrap(),
        )
        .unwrap();
    }
    desk.env.boundary(env).unwrap();
    let roots = ["/app/z", "/missing", "/app", "/app/a"].map(String::from);
    let files = desk.delivery_bindings(env, &roots).unwrap();
    let expected: Vec<_> = desk.env.observe_file_view(env).unwrap().into_iter()
        .filter(|file| file.path.as_deref().is_some_and(|p| p.starts_with("/app/")))
        .collect();
    assert_eq!(files, expected);
    assert_eq!(files.len(), 2);
}

#[test]
fn declared_ordinary_files_must_exist_and_only_the_named_revisions_are_published() {
    let f = Fixture::new();
    let desk = &f.desk;
    let message = f.message();
    let (worker, mut trial) = f.trial(&message);
    let view = trial.view.clone();
    trial.require_worker_declaration();
    let input = trial
        .handoff(&message, &worker.agent, "work".into(), None)
        .unwrap()
        .unwrap();
    let handoff = desk.current(&message).unwrap().unwrap();
    desk.declare_delivery(&input, "ordinary", r#"["/answer"]"#)
        .unwrap();
    assert!(desk.missing_computed_file(&input).unwrap().is_some());
    assert!(desk.pin_reply_files(&handoff).is_err());
    desk.declare_delivery(&input, "ordinary", r#"["/revised","/revised"]"#)
        .unwrap();
    desk.declare_delivery(&input, "ordinary", r#"["/answer"]"#)
        .unwrap();
    desk.declare_delivery(&input, "ordinary", "[]").unwrap();
    let hint = desk.file_delivery_hint(&input).unwrap().unwrap();
    assert!(hint.contains("/answer") && hint.contains("/revised"));
    for name in ["/scratch", "/answer", "/revised"] {
        bind_input(
            desk.env.as_ref(),
            &view,
            name,
            input_region(desk.objects.as_ref(), b"a\0b").unwrap(),
        )
        .unwrap();
    }
    desk.env.boundary(&view).unwrap();
    assert!(desk.missing_computed_file(&input).unwrap().is_none());
    desk.pin_reply_files(&handoff).unwrap();
    let files = desk
        .saved_artifacts(&key("web-artifacts", &input))
        .unwrap()
        .unwrap();
    let mut paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["answer", "revised"]);
    // Idempotent retries remain valid after publication.
    desk.declare_delivery(&input, "ordinary", r#"["/answer"]"#)
        .unwrap();
    assert!(
        desk.declare_delivery(&input, "ordinary", r#"["/scratch"]"#)
            .is_err()
    );
    assert!(desk.declare_delivery(&input, "compute", "[]").is_err());
    assert_eq!(files[0].length, 3);
}

#[test]
fn equal_uploads_keep_independent_writable_views_and_immutable_originals() {
    use iface_display::{EntryKind, UploadedFile};

    let fixture = Fixture::new();
    let desk = &fixture.desk;
    let mut contents = vec![0x6a; 256 * 1024];
    contents[..5].copy_from_slice(b"input");
    let initial_store_bytes = desk.store.store_usage().unwrap().bytes;
    let upload = || {
        desk.records
            .message_with_files(
                &desk.chat,
                "work",
                vec![UploadedFile {
                    path: "input".into(),
                    bytes: contents.clone(),
                    kind: EntryKind::File,
                    mode: Some(0o640),
                }],
            )
            .unwrap()
    };
    let messages = [upload(), upload()];
    let trials = messages.each_ref().map(|message| fixture.trial(message).1);
    let retained = desk.store.store_usage().unwrap().bytes - initial_store_bytes;
    assert!((contents.len()..2 * contents.len()).contains(&retained));
    let slots = trials.each_ref().map(|trial| {
        let FileEntry::File(file) = desk.env.lookup_file(&trial.view, "/input").unwrap() else {
            panic!("uploaded file is missing");
        };
        file.slot
    });
    desk.env
        .write_region(&trials[0].view, slots[0], 0, b"other")
        .unwrap();
    for (index, expected) in [b"other", b"input"].into_iter().enumerate() {
        let mut bytes = [0; 5];
        desk.env
            .read_region(&trials[index].view, slots[index], 0, &mut bytes)
            .unwrap();
        assert_eq!(&bytes, expected);
        assert_eq!(
            desk.env.file_mode(&trials[index].view, "/input").unwrap(),
            Some(0o640)
        );
        let original = desk
            .records
            .message_files(&desk.chat, &messages[index])
            .unwrap();
        let pin = desk
            .objects
            .retain_version(original[0].object.as_ref().unwrap())
            .unwrap();
        assert_eq!(pin.read().unwrap().data.bytes, contents);
    }
}

#[test]
fn worker_publishes_the_committed_modes_and_empty_directories() {
    use iface_display::{EntryKind, UploadedFile};

    let f = Fixture::new();
    let desk = &f.desk;
    let file = |path: &str, mode| UploadedFile {
        path: path.into(),
        kind: EntryKind::File,
        mode: Some(mode),
        bytes: b"script\n".to_vec(),
    };
    let private = UploadedFile {
        path: "work/private".into(),
        kind: EntryKind::Directory,
        mode: Some(0o700),
        bytes: vec![],
    };
    let message = desk
        .records
        .message_with_files(
            &desk.chat,
            "交付",
            vec![
                file("work/run", 0o644),
                private,
                file("work/unchanged", 0o640),
            ],
        )
        .unwrap();
    let (worker, mut trial) = f.trial(&message);
    let view = trial.view.clone();
    assert_eq!(desk.env.file_mode(&view, "/work/run").unwrap(), Some(0o644));
    if model_harness::cli::NATIVE_TOOLS && desk.toolbox.is_none() {
        for path in ["/new", "/work/new", "/tmp/new"] {
            let policy = desk.env.local_directory(&view, path).unwrap().unwrap();
            assert_eq!(policy.quota_bytes, desk.workspace_quota);
        }
    }
    assert_eq!(
        desk.env.lookup_file(&view, "/work/private").unwrap(),
        FileEntry::Directory
    );
    assert!(
        desk.env
            .local_directory(&view, "/work/private/new")
            .unwrap()
            .is_some()
    );
    trial.require_worker_declaration();
    let input = trial
        .handoff(&message, &worker.agent, "work".into(), None)
        .unwrap()
        .unwrap();
    desk.declare_delivery(&input, "ordinary", r#"["/work/run","/work/unchanged"]"#)
        .unwrap();
    desk.env.chmod(&view, "/work/run", 0o755).unwrap();
    let handoff = desk.current(&message).unwrap().unwrap();
    desk.pin_reply_files(&handoff).unwrap();
    desk.env.chmod(&view, "/work/run", 0o600).unwrap();
    desk.env.chmod(&view, "/work/private", 0o755).unwrap();
    let files = desk
        .saved_artifacts(&key("web-artifacts", &input))
        .unwrap()
        .unwrap();
    let get = |path| files.iter().find(|f| f.path == path).unwrap();
    assert_eq!(get("work/run").mode, Some(0o755));
    assert_eq!(get("work/unchanged").mode, Some(0o640));
    let directory = get("work/private");
    assert_eq!(
        (directory.object.as_ref(), directory.length, directory.mode),
        (None, 0, Some(0o700))
    );
    assert!(!files.iter().any(|f| f.path.starts_with("work/private/")));
}

#[test]
fn computed_file_exports_preserve_the_effective_permissions() {
    let f = Fixture::new();
    let d = &f.desk;
    let message = f.message();
    let (worker, mut trial) = f.trial(&message);
    trial.require_worker_declaration();
    let view = trial.view.clone();
    let input = trial
        .handoff(&message, &worker.agent, "work".into(), None)
        .unwrap()
        .unwrap();
    d.declare_delivery(&input, "compute", r#"["/new","/replace","/legacy","/chmod"]"#)
        .unwrap();
    let pending = d.file_delivery_hint(&input).unwrap().unwrap();
    assert!(pending.contains("/replace") && pending.contains("work.run_file"));
    for path in ["/replace", "/legacy"] {
        bind_input(d.env.as_ref(), &view, path, input_region(d.objects.as_ref(), b"old").unwrap())
            .unwrap();
    }
    d.env.boundary(&view).unwrap();
    d.env.chmod(&view, "/replace", 0o750).unwrap();

    let caller = CallContext {
        agent: worker.agent,
        activity: d.new_id("activity").unwrap(),
    };
    for path in ["/new", "/replace", "/legacy", "/chmod"] {
        pending_file(d, &caller, &input, &view, path, b"output");
        d.finish_file_run(&caller, &input, Ok(vec![Value::U64(6)])).unwrap();
        let remaining = d.file_delivery_hint(&input).unwrap().unwrap_or_default();
        assert!(!remaining.contains(path));
    }
    assert!(d.file_delivery_hint(&input).unwrap().is_none());
    assert_eq!(d.env.file_mode(&view, "/new").unwrap(), Some(0o644));
    assert_eq!(d.env.file_mode(&view, "/replace").unwrap(), Some(0o750));
    assert_eq!(d.env.file_mode(&view, "/legacy").unwrap(), None);
    d.env.chmod(&view, "/chmod", 0o600).unwrap();

    d.pin_reply_files(&d.current(&message).unwrap().unwrap()).unwrap();
    let files = d.saved_artifacts(&key("web-artifacts", &input)).unwrap().unwrap();
    for (path, mode) in [("new", 0o644), ("replace", 0o750), ("legacy", 0o777), ("chmod", 0o600)] {
        let file = files.iter().find(|f| f.path == path).unwrap();
        assert_eq!(file.mode, Some(mode), "{path}");
        let pinned = d.objects.retain_version(file.object.as_ref().unwrap()).unwrap();
        assert_eq!(pinned.read().unwrap().data.bytes, b"output");
    }
}

#[test]
fn mixed_delivery_keeps_computed_revisions_and_captures_stdout() {
    let f = Fixture::new();
    let d = &f.desk;
    let message = f.message();
    let (worker, mut trial) = f.trial(&message);
    trial.require_worker_declaration();
    let view = trial.view.clone();
    let input = trial.handoff(&message, &worker.agent, "mix".into(), None).unwrap().unwrap();
    let handoff = d.current(&message).unwrap().unwrap();
    d.declare_delivery(&input, "mixed", r#"["/report","/script"]"#).unwrap();
    let caller = CallContext { agent: worker.agent, activity: d.new_id("activity").unwrap() };
    let publish = |path, bytes: &[u8]| {
        bind_input(d.env.as_ref(), &view, path, input_region(d.objects.as_ref(), bytes).unwrap()).unwrap();
        d.env.boundary(&view).unwrap();
    };
    publish("/script", b"shell");
    assert!(d.pin_reply_files(&handoff).is_err());
    let route = r#"{"v":1,"outputs":["stdout"]}"#;
    pending_file(d, &caller, &input, &view, route, b"answer\n");
    assert_eq!(d.finish_file_run(&caller, &input, Ok(vec![Value::U64(7)])).unwrap(), vec![Value::Text("answer\n".into())]);
    assert!(d.missing_computed_file(&input).unwrap().unwrap().contains("/report"));
    let route = r#"{"v":1,"outputs":["/report","/intermediate"]}"#;
    let frame = [3u64.to_le_bytes().as_slice(), b"old", &1u64.to_le_bytes(), b"x"].concat();
    for conflict in [
        r#"{"v":1,"outputs":["/new","/new/child"]}"#,
        r#"{"v":1,"outputs":["/new","/script/child"]}"#,
    ] {
        pending_file(d, &caller, &input, &view, conflict, &frame);
        assert!(d.finish_file_run(&caller, &input, Ok(vec![Value::U64(frame.len() as u64)])).is_err());
        assert_eq!(d.env.lookup_file(&view, "/new").unwrap(), FileEntry::Absent);
    }
    pending_file(d, &caller, &input, &view, route, &frame);
    assert!(d.finish_file_run(&caller, &input, Ok(vec![Value::U64(12)])).is_err());
    assert_eq!(d.env.lookup_file(&view, "/report").unwrap(), FileEntry::Absent);
    pending_file(d, &caller, &input, &view, route, &frame);
    d.finish_file_run(&caller, &input, Ok(vec![Value::U64(frame.len() as u64)])).unwrap();
    assert!(matches!(d.env.lookup_file(&view, "/intermediate").unwrap(), FileEntry::File(_)));
    publish("/report", b"overwritten");
    d.env.chmod(&view, "/report", 0o640).unwrap();
    d.pin_reply_files(&handoff).unwrap();
    let files = d.saved_artifacts(&key("web-artifacts", &input)).unwrap().unwrap();
    assert_eq!(files.len(), 2);
    let report = files.iter().find(|f| f.path == "report").unwrap();
    assert_eq!(report.mode, Some(0o640));
    let pin = d.objects.retain_version(report.object.as_ref().unwrap()).unwrap();
    assert_eq!(pin.read().unwrap().data.bytes, b"old");
    assert!(files.iter().any(|f| f.path == "script" && f.length == 5));
}

#[test]
fn private_stream_channels_require_declared_outputs_and_the_owning_worker() {
    use iface_harness::PrivateWorkspaces;
    let f = Fixture::new();
    let d = &f.desk;
    let message = f.message();
    let (worker, mut trial) = f.trial(&message);
    trial.require_worker_declaration();
    let view = trial.view.clone();
    let input = trial.handoff(&message, &worker.agent, "values".into(), None).unwrap().unwrap();
    d.declare_delivery(&input, "mixed", r#"["/final"]"#).unwrap();
    let caller = CallContext { agent: worker.agent.clone(), activity: d.new_id("activity").unwrap() };
    for bad in [
        r#"[["x","/undeclared"]]"#,
        r#"[["x.y","/result"]]"#,
        r#"[["x","/result"],["y","/result"]]"#,
        r#"[["x","stdout"]]"#,
    ] {
        let route = format!(r#"{{"v":1,"outputs":["/result"],"shell":{bad}}}"#);
        pending_file(d, &caller, &input, &view, &route, b"v");
        assert!(d.finish_file_run(&caller, &input, Ok(vec![Value::U64(1)])).is_err());
        assert_eq!(d.env.lookup_file(&view, "/result").unwrap(), FileEntry::Absent);
    }
    let route = r#"{"v":1,"outputs":["/result"],"shell":[["v_2","/result"]]}"#;
    pending_file(d, &caller, &input, &view, route, b"$text\n");
    let result = d.finish_file_run(&caller, &input, Ok(vec![Value::U64(6)]));
    if !model_harness::cli::NATIVE_TOOLS {
        assert!(result.is_err());
        return;
    }
    result.unwrap();
    let FileEntry::File(binding) = d.env.lookup_file(&view, "/result").unwrap() else { panic!() };
    let Target::Region(region) = binding.target else { panic!() };
    // FileBytes reports the pinned byte source, not the trial wrapper.
    let version = d.env.mapping_pin(&region.object).unwrap().source;
    let bytes = d.objects.retain_version(&version).unwrap().read().unwrap().data.bytes;
    assert_eq!(bytes, b"$text\n");
    let files = WorkerFiles(d.store.clone(), 0);
    let mut start = Start {
        agent: worker.agent,
        program: version.clone(),
        environment: view,
        input: Some(input),
        cause: None,
        parent: None,
        resume: iface_activity::ResumeState::System { step: 0, saved: vec![] },
    };
    let channels = files.shell_inputs(&start).unwrap();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].name, "v_2");
    assert_eq!(channels[0].path, "/result");
    assert_eq!(channels[0].version, version);
    start.agent = d.new_id("agent").unwrap();
    assert!(files.shell_inputs(&start).is_err());
}

#[test]
fn successive_file_runs_bind_the_requested_capacity_in_the_private_view() {
    let fixture = Fixture::new();
    let desk = &fixture.desk;
    let parent = desk.env.create().unwrap();
    let slot = desk.env.declare(&parent, "work_result", TargetKind::Region, None).unwrap();
    let original = input_region(desk.objects.as_ref(), b"keep").unwrap();
    desk.env.bind(&parent, slot, Target::Region(original.clone())).unwrap();
    desk.env.boundary(&parent).unwrap();

    for capacity in [4, 128, 8] {
        let view = desk.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
        let object = desk.bind_file_output(&view, capacity).unwrap();
        desk.env.boundary(&view).unwrap();
        let Target::Region(region) = desk.env.resolve(&view, slot).unwrap().target else { panic!() };
        assert_eq!(region.length, capacity);
        assert_ne!(region.object, original.object);
        let mut last = [1];
        desk.env.read_region(&view, slot, capacity - 1, &mut last).unwrap();
        assert_eq!(last, [0]);
        assert!(desk.env.read_region(&view, slot, capacity, &mut last).is_err());
        desk.env.destroy(&view).unwrap();
        desk.objects.delete(&object).unwrap();
    }
    assert_eq!(desk.env.resolve(&parent, slot).unwrap().target, Target::Region(original));
    let mut bytes = [0; 4];
    desk.env.read_region(&parent, slot, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"keep");
}

#[test]
fn failed_and_cancelled_file_runs_release_their_private_output() {
    let f = Fixture::new();
    let msg = f.message();
    let (worker, trial) = f.trial(&msg);
    let parent = trial.view.clone();
    let input = trial
        .handoff(&msg, &worker.agent, "work".into(), None)
        .unwrap()
        .unwrap();
    let d = &f.desk;
    let caller = CallContext {
        agent: worker.agent,
        activity: d.new_id("activity").unwrap(),
    };
    for cancel in [false, true] {
        let (run, output) = pending_file(d, &caller, &input, &parent, "/count", b"0");
        if cancel {
            d.discard_pending_computation(&caller, &input).unwrap();
        } else {
            assert_eq!(
                d.finish_file_run(&caller, &input, Err(CallError::InvalidArguments)),
                Err(CallError::InvalidArguments)
            );
        }
        d.discard_pending_computation(&caller, &input).unwrap();
        assert!(matches!(
            d.objects.read(&output, None),
            Err(iface_object::ObjectError::NotFound)
        ));
        assert!(read::<Json>(d.store.as_ref(), &run).unwrap().is_none());
    }
}

#[test]
fn replacing_a_computed_path_before_publication_releases_its_previous_pin() {
    let f = Fixture::new();
    let msg = f.message();
    let (worker, mut trial) = f.trial(&msg);
    trial
        .use_compute_environment(vec!["/count".into()])
        .unwrap();
    let d = &f.desk;
    let view = trial.view.clone();
    let input = trial
        .handoff(&msg, &worker.agent, "count".into(), None)
        .unwrap()
        .unwrap();
    let flow = d.new_id("stream").unwrap();
    let object = input_region(d.objects.as_ref(), b"1").unwrap().object;
    let original = d.objects.read(&object, None).unwrap().revision;
    d.record_exports(&input, &view, "count", &flow, vec![("/count", original.clone(), 1)], &[])
        .unwrap();
    let revised = d
        .objects
        .update(
            &object,
            iface_object::ObjectData {
                bytes: b"2".to_vec(),
                references: vec![],
            },
        )
        .unwrap();
    let revised = ObjectVersion {
        id: object,
        version: revised,
    };
    d.record_exports(&input, &view, "count", &flow, vec![("/count", revised.clone(), 1)], &[])
        .unwrap();
    assert!(
        d.pending_pins
            .with(|pins| pins[&input].len() == 1 && pins[&input]["/count"].revision() == &revised)
    );
    assert!(d.artifact_pins.with(|pins| !pins.contains_key(&original)));
    assert!(d.artifact_pins.with(|pins| !pins.contains_key(&revised)));
    d.pin_reply_files(&d.current(&msg).unwrap().unwrap())
        .unwrap();
    assert!(d.artifact_pins.with(|pins| pins.contains_key(&revised)));
    assert!(d.pending_pins.with(|pins| !pins.contains_key(&input)));
}

#[test]
fn only_a_unique_steward_choice_for_new_work_skips_the_router() {
    for (choices, create, recover, stage) in [
        (vec![1, 1], false, false, Stage::Direct),
        (vec![], false, false, Stage::Router),
        (vec![1, 2], false, false, Stage::Router),
        (vec![1], true, false, Stage::Router),
        (vec![1], false, true, Stage::Router),
    ] {
        let f = Fixture::new();
        let d = &f.desk;
        let msg = f.message();
        let worker = d.member(Role::Worker).unwrap().agent;
        let previous = recover.then(|| {
            let (_, trial) = f.trial(&msg);
            trial
                .handoff(&msg, &worker, "原委托".into(), None)
                .unwrap()
                .unwrap()
        });
        let id = d.stage_route(&msg, previous, "", None).unwrap();
        let mut ticket: Ticket = d.get(&id).unwrap();
        ticket.offered = vec![
            OfferedWorker { recipient: worker.clone(), responsibility: "处理文件".into() },
            OfferedWorker { recipient: d.new_id("agent").unwrap(), responsibility: "复核文件".into() },
        ];
        d.put(&id, &ticket, &[&msg]).unwrap();
        let steward = roles::RoleObserver {
            desk: d.clone(),
            role: Role::Steward,
            history: worker_history::WorkerHistory::new(),
        };
        let caller = CallContext {
            agent: d.member(Role::Steward).unwrap().agent,
            activity: d.new_id("activity").unwrap(),
        };
        let mut decision =
            json!({"candidates":choices, "environment":"compute", "reason":"对附件排序"});
        if create {
            decision["create"] = json!({"responsibility":"新职责"});
        }
        d.outbound
            .root_step(&caller.activity, || {
                steward.observe(&caller, &id, Notice::Finished(&decision.to_string()))
            })
            .unwrap();
        let saved: Ticket = d.get(&id).unwrap();
        assert_eq!(saved.stage, stage);
        if stage == Stage::Direct {
            assert_eq!(saved.decision["recipient"], worker.to_string());
            assert_eq!(saved.decision["environment"], "compute");
            assert_eq!(saved.decision["reason"], "对附件排序");
        }
    }
}

#[test]
fn facade_parks_until_its_directed_ticket_can_be_admitted() {
    let f = Fixture::new();
    let d = &f.desk;
    let msg = f.message();
    let id = d.stage_route(&msg, None, "", None).unwrap();
    let mut t: Ticket = d.get(&id).unwrap();
    t.stage = Stage::Router;
    d.put(&id, &t, &[&msg]).unwrap();
    let facade = d.member(Role::Facade).unwrap().agent;
    let steward = d.member(Role::Steward).unwrap().agent;
    let router = d.member(Role::Router).unwrap().agent;
    d.host
        .send(&steward, &facade, None, Value::Object(id.clone()))
        .unwrap();
    let root = d.host.wake_one().unwrap().unwrap();
    for i in 0..32 {
        d.host.send(&steward, &router, None, Value::U64(i)).unwrap();
    }
    assert!(matches!(
        f.advance(&root),
        State::Waiting(WaitCondition::InterfaceReply(_))
    ));
    assert_eq!(d.events.pending_wakes(&router).len(), 32);
    assert_eq!(
        d.events.drain(&router, Delivery::Wake, 1)[0].content,
        Value::U64(0)
    );
    assert_eq!(f.advance(&root), State::Ended(EndState::Completed(None)));
    let rows = d.events.drain(&router, Delivery::Wake, 64);
    assert_eq!(rows.len(), 32);
    for (i, row) in rows[..31].iter().enumerate() {
        assert_eq!(row.content, Value::U64(i as u64 + 1));
    }
    let sent = rows.last().unwrap();
    assert_eq!(sent.source, facade);
    assert_eq!(sent.cause, Some(Cause::Activity(root)));
    assert_eq!(sent.content, Value::Object(id));
}

#[test]
fn correcting_a_decision_never_waits_for_space_in_the_senders_own_inbox() {
    for role in [Role::Steward, Role::Router] {
        let f = Fixture::new();
        let d = &f.desk;
        let msg = f.message();
        let id = d.stage_route(&msg, None, "", None).unwrap();
        let mut ticket: Ticket = d.get(&id).unwrap();
        ticket.stage = if role == Role::Steward {
            Stage::Steward
        } else {
            Stage::Router
        };
        d.put(&id, &ticket, &[&msg]).unwrap();
        let observer = roles::RoleObserver {
            desk: d.clone(),
            role,
            history: worker_history::WorkerHistory::new(),
        };
        let facade = d.member(Role::Facade).unwrap().agent;
        let owner = d.member(role).unwrap().agent;
        let caller = CallContext {
            agent: owner.clone(),
            activity: d.new_id("activity").unwrap(),
        };
        let step = d
            .outbound
            .root_step(&caller.activity, || {
                observer.observe(&caller, &id, Notice::Finished("invalid choice"))
            })
            .unwrap();
        let next = d.linked("web-current-route", &msg).unwrap().unwrap();
        assert_ne!(next, id);
        assert_eq!(
            step.calls,
            [Call {
                name: iface_kernel::AGENT_SEND.into(),
                arguments: vec![Value::Object(facade.clone()), Value::Object(next.clone())]
            }]
        );
        d.host
            .send(
                &owner,
                &facade,
                Some(Cause::Activity(caller.activity)),
                Value::Object(next.clone()),
            )
            .unwrap();
        let root = d.host.wake_one().unwrap().unwrap();
        for i in 0..32 {
            d.host.send(&facade, &owner, None, Value::U64(i)).unwrap();
        }
        assert!(matches!(
            f.advance(&root),
            State::Waiting(WaitCondition::InterfaceReply(_))
        ));
        d.events.drain(&owner, Delivery::Wake, 1);
        assert_eq!(f.advance(&root), State::Ended(EndState::Completed(None)));
        let rows = d.events.drain(&owner, Delivery::Wake, 33);
        assert_eq!(rows.len(), 32);
        assert_eq!(rows[31].content, Value::Object(next));
        assert_eq!(rows[31].cause, Some(Cause::Activity(root)));
        assert_eq!(rows[31].source, facade);
    }
}

#[test]
fn each_inspection_tick_finishes_and_releases_the_next_root() {
    let f = Fixture::new();
    let d = &f.desk;
    let inspector = d.member(Role::Inspector).unwrap().agent;
    let (source, period) = f.timer.0.with(|slot| slot.clone()).unwrap();
    assert_eq!(source, inspector);
    assert_eq!(period.get(), 30_000_000_000);
    let mut roots = BTreeSet::new();
    for number in 1..=3 {
        if number == 2 {
            d.host
                .send(&d.chat, &inspector, None, Value::Text("other wake".into()))
                .unwrap();
        } else {
            d.events
                .publish(Event {
                    id: d.new_id("event").unwrap(),
                    kind: TIMER_EXPIRED.into(),
                    source: source.clone(),
                    time_ns: period.get() * number,
                    related: vec![],
                    cause: None,
                    attributes: vec![],
                    content: Value::Unit,
                })
                .unwrap();
        }
        let root = d.host.wake_one().unwrap().unwrap();
        assert_eq!(f.advance(&root), State::Ended(EndState::Completed(None)));
        assert!(roots.insert(root));
    }
}

#[test]
fn backlog_and_worker_handoffs_publish_readable_created_inputs() {
    let f = Fixture::new();
    let d = &f.desk;
    let msg = f.message();
    let watcher = d.new_id("observer").unwrap();
    d.subscribe(
        &watcher,
        Some("object.created"),
        ObjectScope::Any,
        Delivery::Inbox,
    )
    .unwrap();
    let id = d.stage_route(&msg, None, "", None).unwrap();
    d.backlog(&id, &mut d.get(&id).unwrap(), "no candidates")
        .unwrap();
    let first = d.current(&msg).unwrap().unwrap();
    let (worker, trial) = f.trial(&msg);
    let input = trial
        .handoff(&msg, &worker.agent, "work".into(), Some(&first.input))
        .unwrap()
        .unwrap();
    let second = d.current(&msg).unwrap().unwrap();
    assert_eq!(second.input, input);
    let created: Vec<_> = d
        .events
        .drain(&watcher, Delivery::Inbox, 64)
        .into_iter()
        .filter(|e| e.source.kind == HANDOFF_INPUT)
        .map(|e| e.source)
        .collect();
    assert_eq!(created, [first.input.clone(), second.input.clone()]);
    for handoff in [first, second] {
        let record = d.objects.read(&handoff.input, None).unwrap();
        let assignment: Assignment = serde_json::from_slice(&record.data.bytes).unwrap();
        assert_eq!(assignment.message, msg);
        assert_eq!(assignment.recipient, handoff.recipient);
        assert!(record.data.references.iter().any(|r| r.target == msg));
    }
}

#[test]
fn pin_failure_leaves_reply_pending_and_browser_reads_only_the_committed_file() {
    let f = Fixture::new();
    let d = &f.desk;
    let msg = f.message();
    let (worker, trial) = f.trial(&msg);
    let env = trial.view.clone();
    let bind = |bytes: &[u8]| {
        let region = input_region(d.objects.as_ref(), bytes).unwrap();
        bind_input(d.env.as_ref(), &env, "/answer", region).unwrap();
        d.env.boundary(&env).unwrap();
    };
    bind(b"first");
    let input = trial
        .handoff(&msg, &worker.agent, "work".into(), None)
        .unwrap()
        .unwrap();
    let output = d
        .outputs
        .write_output(
            None,
            TextOutput {
                text: "answer".into(),
                displays: vec![],
            },
        )
        .unwrap();
    let id = d.new_id("web-report").unwrap();
    let report = Report {
        from: worker.agent.clone(),
        input: input.clone(),
        output: output.clone(),
        finished: true,
    };
    d.put(&id, &report, &[&input, &output.id]).unwrap();
    d.pending_reports.written(&id);
    let manifest = key("web-artifacts", &input);
    let missing = Artifact {
        mode: Some(0o600),
        path: "answer".into(),
        object: ObjectVersion {
            id: d.new_id("environment-region").unwrap(),
            version: 1,
        }
        .into(),
        offset: 0,
        length: 5,
    };
    d.put(&manifest, &vec![missing], &[&input]).unwrap();
    d.project(&id, &worker.agent).unwrap();
    assert!(d.records.history(&d.chat).unwrap().is_empty());
    assert!(d.linked("web-delivered", &input).unwrap().is_none());
    assert!(d.linked("web-projected", &id).unwrap().is_none());
    d.store.delete(&manifest).unwrap();
    d.project(&id, &worker.agent).unwrap();
    d.project(&id, &worker.agent).unwrap();
    assert_eq!(d.records.history(&d.chat).unwrap().len(), 1);
    assert_eq!(d.linked("web-delivered", &input).unwrap(), Some(output.id));
    bind(b"a different length");
    let export = || {
        d.receive_command(
            GatewayCommand::Export {
                message: msg.clone(),
                path: "answer".into(),
                offset: 0,
                metadata: false,
            },
            &mut Vec::new(),
        )
    };
    let BrowserReply::Ready(values) = export().unwrap() else {
        panic!("export still pending")
    };
    assert_eq!(
        values,
        [
            Value::U64(5),
            Value::Bytes(b"first".to_vec()),
            Value::Object(input)
        ]
    );
    d.store.delete(&manifest).unwrap();
    assert!(export().is_err());
}

#[test]
fn losing_a_handoff_reclaims_only_the_candidate_trial_and_its_subscriptions() {
    let f = Fixture::new();
    let d = &f.desk;
    let msg = f.message();
    let (worker, winner) = f.trial(&msg);
    let winner_view = winner.view.clone();
    let input = winner
        .handoff(&msg, &worker.agent, "first".into(), None)
        .unwrap()
        .unwrap();
    let saved: Assignment = d.get(&input).unwrap();
    let (_, loser) = f.trial(&msg);
    let losing_view = loser.view.clone();
    let losing_subs = loser.subscriptions.clone();
    assert_eq!(losing_subs.len(), 2);
    assert!(
        loser
            .handoff(
                &msg,
                &worker.agent,
                "late".into(),
                Some(&d.new_id(HANDOFF_INPUT).unwrap())
            )
            .unwrap()
            .is_none()
    );
    assert!(d.env.file_view(&losing_view).is_err());
    assert!(
        crate::handoff::lookup(d.store.as_ref(), &losing_view)
            .unwrap()
            .is_none()
    );
    let subscriptions = d.events.subscriptions(&worker.agent);
    assert!(
        losing_subs
            .iter()
            .all(|id| subscriptions.iter().all(|s| &s.id != id))
    );
    assert!(
        saved
            .subscriptions
            .iter()
            .all(|id| subscriptions.iter().any(|s| &s.id == id))
    );
    assert!(d.env.file_view(&winner_view).is_ok());
    assert_eq!(d.current(&msg).unwrap().unwrap().input, input);

    let view = d
        .env
        .fork(&worker.environment, ForkMode::TrialCopyOnWrite)
        .unwrap();
    let trial = CandidateTrial::new(d, view.clone());
    let partial = trial.watch_missing(true, |source, delivery| {
        if delivery == Delivery::Inbox {
            return Err("inbox registration failed".into());
        }
        d.subscribe(
            &worker.agent,
            Some("environment.missing"),
            ObjectScope::Source(source.clone()),
            delivery,
        )
    });
    assert!(partial.is_err());
    assert!(d.env.file_view(&view).is_err());
    assert_eq!(subscriptions, d.events.subscriptions(&worker.agent));
}

#[test]
fn pending_progress_and_reply_keep_their_order_when_the_worker_finishes_its_step() {
    let f = Fixture::new();
    let d = &f.desk;
    let message = f.message();
    let (_, trial) = f.trial(&message);
    let caller = CallContext {
        agent: d.member(Role::Worker).unwrap().agent,
        activity: d.new_id("activity").unwrap(),
    };
    let input = trial
        .handoff(&message, &caller.agent, "work".into(), None)
        .unwrap()
        .unwrap();
    let facade = d.member(Role::Facade).unwrap().agent;
    let progress = d.report(&caller, &input, "first", false).unwrap().unwrap();
    let reply = d.report(&caller, &input, "last", true).unwrap().unwrap();
    let next = d.new_id("web-route").unwrap();
    let step = d
        .outbound
        .finish(
            &caller.activity,
            Ok(Step {
                calls: vec![Call {
                    name: iface_kernel::AGENT_SEND.into(),
                    arguments: vec![Value::Object(facade.clone()), Value::Object(next.clone())],
                }],
                continuation: Continuation::Finished,
            }),
        )
        .unwrap();
    assert_eq!(step.calls.len(), 3);
    assert_eq!(step.calls[2].arguments[1], Value::Object(next));
    for (call, (revision, finished)) in step.calls[..2]
        .iter()
        .zip([(&progress, false), (&reply, true)])
    {
        let [Value::Object(recipient), Value::Object(id)] = call.arguments.as_slice() else {
            panic!("expected a report sent to the facade");
        };
        assert_eq!(call.name, iface_kernel::AGENT_SEND);
        assert_eq!(recipient, &facade);
        let report: Report = d.get(id).unwrap();
        assert_eq!((&report.output, report.finished), (revision, finished));
        d.project(id, &caller.agent).unwrap();
    }
    let history = d.records.history(&d.chat).unwrap();
    assert_eq!(
        history.iter().map(|p| &p.kind).collect::<Vec<_>>(),
        [&ProjectionKind::Progress, &ProjectionKind::Reply]
    );
    assert_eq!(
        d.records.projected_version(&d.chat, &reply.id).unwrap(),
        Some(reply.version)
    );
}

#[test]
fn public_readers_observe_uncommitted_forks_and_watches() {
    let fixture = Fixture::new();
    let desk = &fixture.desk;
    let worker = desk.member(Role::Worker).unwrap();
    let parent = &worker.environment;
    let before = desk.objects.list(&parent.kind).unwrap();
    let view = desk.env.fork(parent, ForkMode::TrialCopyOnWrite).unwrap();
    assert!(!before.iter().any(|row| row.id == view));
    assert!(
        desk.objects
            .list(&parent.kind)
            .unwrap()
            .iter()
            .any(|row| row.id == view)
    );
    desk.env.destroy(&view).unwrap();

    let watches = desk.events.subscriptions(&worker.agent);
    let (_, trial) = fixture.trial(&fixture.message());
    assert!(
        desk.objects
            .list(&parent.kind)
            .unwrap()
            .iter()
            .any(|row| row.id == trial.view)
    );
    let visible = desk.events.subscriptions(&worker.agent);
    assert_eq!(visible.len(), watches.len() + 2);
    drop(trial);
    assert_eq!(desk.events.subscriptions(&worker.agent), watches);
    assert_eq!(desk.objects.list(&parent.kind).unwrap(), before);
}

#[test]
fn native_workspace_reserves_only_the_uploaded_immutable_inputs_separately() {
    use iface_display::{EntryKind, UploadedFile};
    if !model_harness::cli::NATIVE_TOOLS { return; }
    let f = Fixture::new();
    let desk = &f.desk;
    let file = |path: &str, mode| UploadedFile {
        path: path.into(),
        kind: EntryKind::File,
        mode: Some(mode),
        bytes: b"input".to_vec(),
    };
    let message = desk.records.message_with_files(
        &desk.chat, "files", vec![file("work/a", 0o440), file("work/b", 0o640)],
    ).unwrap();
    let (_, trial) = f.trial(&message);
    let view = &trial.view;
    let writer = &message;
    let limit = desk.workspace_quota.unwrap();
    desk.env.chmod(view, "/work/b", 0o440).unwrap();
    desk.env.reserve_local_output(view, writer, "/tmp/r", limit - 5).unwrap();
    assert!(desk.env.reserve_local_output(view, writer, "/work/extra", 1).is_err());
    assert!(desk.env.chmod(view, "/work/a", 0o640).is_err());
    desk.env.cancel_local_outputs(view, writer, None);
    desk.env.chmod(view, "/work/a", 0o640).unwrap();
    desk.env.reserve_local_output(view, writer, "/tmp/r", limit - 10).unwrap();
    assert!(desk.env.reserve_local_output(view, writer, "/work/extra", 1).is_err());
}
