//! Run the no_std provider and scheduler on real object, context, event and
//! TCP services. Only platform devices and the model endpoint are hosted.
#[cfg(target_os = "linux")]
#[path = "support/load_cpu.rs"]
mod load_cpu;
#[path = "support/queue.rs"]
mod queue;
#[path = "support/replay.rs"]
mod replay;
#[path = "support/transport.rs"]
mod transport;
use agent_assembly::{Registry, RunUntilIdle};
use agent_model::{
    provider::OpenAiProvider,
    scheduler::{Policy, Scheduler, Services, State},
};
use agent_net::{
    client::{IdleSockets, TcpClient},
    host::{HostLock, HostTcp},
};
use iface_context::{Contexts, Part, Segment, SegmentKind};
use iface_environment::{Parameter, Signature, ValueType};
use iface_event::{Cause, Delivery, Event, Events, Filter, ObjectScope, Subscription};
use iface_kernel::{CallContext, Value};
use iface_model::*;
use iface_object::ObjectId;
use iface_platform::{Carriers, Clock, Entropy, PlatformError};
use iface_serial::{SerialDevice, SerialError};
use serde_json::{Value as Json, json};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

struct Platform {
    start: Instant,
    serial: AtomicU64,
}
#[derive(Default)]
struct ManualClock(AtomicU64);
impl Clock for ManualClock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
impl Clock for Platform {
    fn now_ns(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
}
impl Entropy for Platform {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), PlatformError> {
        for chunk in bytes.chunks_mut(8) {
            let n = self.serial.fetch_add(1, Ordering::Relaxed).to_le_bytes();
            chunk.copy_from_slice(&n[..chunk.len()]);
        }
        Ok(())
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
    fn dispatch(&self, _: u32, step: Box<dyn FnOnce() + Send>) -> Result<(), PlatformError> {
        step();
        Ok(())
    }
}
fn id(kind: &str, random: u128) -> ObjectId {
    ObjectId {
        kind: kind.into(),
        random,
    }
}

struct Mock {
    child: Child,
    url: String,
    record: PathBuf,
}
impl Mock {
    fn start(script: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        static NEXT_MOCK: AtomicU64 = AtomicU64::new(0);
        let record = std::env::temp_dir().join(format!(
            "agent-model-{}-{}.jsonl",
            std::process::id(),
            NEXT_MOCK.fetch_add(1, Ordering::Relaxed)
        ));
        let mut child = Command::new("node")
            .current_dir(root)
            .args(["tests/mock-model.mjs", script, "--port", "0", "--record"])
            .arg(&record)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line
            .trim()
            .strip_prefix("mock model listening at ")
            .unwrap()
            .to_owned();
        Self { child, url, record }
    }
    fn requests(&self) -> Vec<Json> {
        fs::read_to_string(&self.record)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.record);
    }
}

struct System {
    activities: Arc<dyn iface_activity::Activities>,
    p: Arc<Platform>,
    contexts: Arc<dyn Contexts>,
    events: Arc<dyn Events>,
}
impl System {
    fn new() -> Self {
        let p = Arc::new(Platform {
            start: Instant::now(),
            serial: AtomicU64::new(19),
        });
        let mut r = Registry::default();
        r.provide::<Arc<dyn Clock>>(p.clone());
        r.provide::<Arc<dyn Entropy>>(p.clone());
        r.provide::<Arc<dyn SerialDevice>>(p.clone());
        r.provide::<Arc<dyn Carriers>>(p.clone());
        r.provide(RunUntilIdle(|| {}));
        agent_services::install(&mut r);
        Self {
            p,
            activities: Arc::clone(r.require()),
            contexts: r.require::<Arc<dyn Contexts>>().clone(),
            events: r.require::<Arc<dyn Events>>().clone(),
        }
    }
    fn scheduler(&self, url: &str, policy: Policy) -> Scheduler<HostLock<State>> {
        self.with_provider(
            Arc::new(OpenAiProvider {
                encoded: Default::default(),
                client: Arc::new(TcpClient::new(
                    Arc::new(HostTcp),
                    HostLock::<IdleSockets>::default(),
                )),
                contexts: self.contexts.clone(),
                target: url.into(),
                headers: vec![],
                utc: None,
            }),
            policy,
        )
    }
    fn with_provider(
        &self,
        provider: Arc<dyn Provider>,
        policy: Policy,
    ) -> Scheduler<HostLock<State>> {
        self.with_clock(provider, policy, self.p.clone())
    }
    fn with_clock(
        &self,
        provider: Arc<dyn Provider>,
        policy: Policy,
        clock: Arc<dyn Clock>,
    ) -> Scheduler<HostLock<State>> {
        Scheduler::new(
            self.services(provider, clock),
            policy,
            HostLock::<State>::default(),
        )
    }
    fn services(&self, provider: Arc<dyn Provider>, clock: Arc<dyn Clock>) -> Services {
        Services {
            activities: self.activities.clone(),
            contexts: self.contexts.clone(),
            events: self.events.clone(),
            clock,
            entropy: self.p.clone(),
            provider,
            candidates: Arc::new(|c| assert!(c.is_empty())),
            measurements: None,
            current_cpu: || 0,
        }
    }
    fn request(&self, owner: u128) -> Request {
        let c = self.contexts.create(SegmentKind::System).unwrap();
        self.contexts
            .append(&c, Part::Text("固定前缀".into()))
            .unwrap();
        self.contexts.seal(&c, SegmentKind::User).unwrap();
        self.contexts
            .append(&c, Part::Text("请回答".into()))
            .unwrap();
        self.contexts.seal(&c, SegmentKind::Model).unwrap();
        Request {
            caller: CallContext {
                agent: id("agent", owner),
                activity: id("activity", owner),
            },
            model: "mock".into(),
            context: self.contexts.view(&c, &[0, 1]).unwrap(),
            parameters: vec![("max_tokens".into(), Value::U64(32))],
            tools: vec![],
        }
    }
    fn watch(&self, request: &ObjectId, owner: &ObjectId) {
        self.events
            .subscribe(Subscription {
                id: id("subscription", request.random),
                owner: owner.clone(),
                filter: Filter {
                    scope: ObjectScope::Source(request.clone()),
                    kind: None,
                    semantic: None,
                    attributes: vec![],
                },
                delivery: Delivery::Inbox,
                coalesce: false,
            })
            .unwrap();
    }
    fn until(&self, s: &dyn ModelControl, owner: &ObjectId, kind: &str) -> Vec<Event> {
        let mut seen = vec![];
        let start = Instant::now();
        loop {
            s.poll().unwrap();
            for e in self.events.drain(owner, Delivery::Inbox, 32) {
                let done = e.kind == kind;
                assert!(
                    done || e.kind != MODEL_FAILED,
                    "unexpected failure {:?}",
                    e.content
                );
                seen.push(e);
                if done {
                    return seen;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(7),
                "model stream timed out"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    fn parts(&self, c: &ObjectId, index: usize) -> Vec<Part> {
        match self
            .contexts
            .view(c, &[index])
            .unwrap()
            .segments
            .pop()
            .unwrap()
        {
            Segment::Open(s) => s.parts,
            Segment::Sealed { hash, .. } => self.contexts.resolve(hash).unwrap().parts,
        }
    }
}
fn field(e: &Event, name: &str) -> u64 {
    let v = &e.attributes.iter().find(|a| a.name == name).unwrap().value;
    let Value::U64(n) = v else {
        panic!("expected count")
    };
    *n
}

fn text_field<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.attributes.iter().find_map(|a| match &a.value {
        Value::Text(value) if a.name == name => Some(value.as_str()),
        _ => None,
    })
}

#[test]
fn rate_limit_and_broken_stream_retry_once_each_and_replace_only_own_partial_text() {
    let mock = Mock::start("tests/guest-probes/model-interop/fixtures/retry-stream.json");
    let sys = System::new();
    let sched = sys
        .scheduler(
            &mock.url,
            Policy {
                capacity: 2,
                ..Policy::default()
            },
        )
        .on_publication(Arc::new(|_| {}));
    let req = sys.request(42);
    let owner = &req.caller.agent;
    let job = sched.submit(req.clone()).unwrap();
    sys.watch(&job, owner);
    let other = sys.request(73);
    let queued = sched.submit(other.clone()).unwrap();
    sys.watch(&queued, &other.caller.agent);
    assert_eq!(sched.submit(other.clone()), Err(ModelError::QueueFull));
    sched.cancel(&queued).unwrap();
    let cancelled = sys.until(&sched, &other.caller.agent, MODEL_FAILED);
    assert_eq!(cancelled[0].content, Value::Text("Cancelled".into()));
    let events = sys.until(&sched, owner, MODEL_COMPLETED);
    let retries: Vec<_> = events.iter().filter(|e| e.kind == MODEL_RETRY).collect();
    assert_eq!(retries.len(), 2);
    assert!(field(retries[0], "request_bytes_written") > 0);
    assert_eq!(
        field(retries[0], "request_bytes_written"),
        field(retries[1], "request_bytes_written")
    );
    assert!(
        retries[0]
            .attributes
            .iter()
            .any(|a| a.name == "retry_reason" && a.value == Value::Text("rate_limited".into()))
    );
    assert!(retries[1].attributes.iter().any(|a| a.name == "retry_reason" && matches!(&a.value, Value::Text(reason) if reason == "closed" || reason == "reset")));
    assert_eq!(field(retries[0], "retracted_chunks"), 0);
    assert_eq!(field(retries[1], "retracted_chunks"), 1);
    assert!(field(retries[0], "retry_at_ns").saturating_sub(retries[0].time_ns) >= 990_000_000);
    assert!(
        events
            .iter()
            .filter(|e| field(e, "attempt") == 2)
            .all(|e| e.time_ns >= field(retries[0], "retry_at_ns"))
    );
    let parts: Vec<_> = events
        .iter()
        .filter(|e| e.kind == MODEL_PROGRESS)
        .map(|e| e.content.clone())
        .collect();
    assert_eq!(
        parts,
        vec![
            Value::Text("中断内容".into()),
            Value::Text("回复".into()),
            Value::Text("完成".into())
        ]
    );
    assert_eq!(
        sys.parts(&req.context.context, 2),
        vec![Part::Text("回复".into()), Part::Text("完成".into())]
    );
    assert!(events.iter().all(|e| e.source == job
        && e.related.contains(owner)
        && e.cause == Some(Cause::Activity(req.caller.activity.clone()))));
    assert_eq!(field(events.last().unwrap(), "input_tokens"), 12);
    assert_eq!(
        sched.usage(owner),
        Usage {
            input_tokens: 12,
            cached_input_tokens: 0,
            output_tokens: 2
        }
    );
    assert_eq!(sched.usage(&other.caller.agent), Usage::default());
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests.windows(2).all(|p| p[0] == p[1]));
    assert_eq!(requests[0]["prompt_cache_key"].as_str().unwrap().len(), 64);
    assert_eq!(requests[0]["max_tokens"], 32);
}

#[test]
fn unchanged_seals_skip_materialization_and_keep_the_full_http_body() {
    use iface_http::{Error, ExchangeObserver, HttpClient, ResponseStream};

    #[derive(Default)]
    struct Capture {
        reads: AtomicU64,
        bodies: Mutex<Vec<Vec<u8>>>,
    }
    impl ExchangeObserver for Capture {
        fn connected(&self) {}
        fn tls_established(&self) {}
        fn request_sent(&self, _: bool) {}
        fn timing(&self, phase: &'static str, count: u64, _: u64) {
            if phase == "model.sealed_reads" {
                self.reads.fetch_add(count, Ordering::Relaxed);
            }
        }
    }
    impl HttpClient for Capture {
        fn start(
            &self,
            request: iface_http::Request,
            _: iface_http::ExchangeOptions,
        ) -> Result<Box<dyn ResponseStream>, Error> {
            self.bodies.lock().unwrap().push(request.body);
            Err(Error::Transport)
        }
    }

    let sys = System::new();
    let capture = Arc::new(Capture::default());
    let mut provider = OpenAiProvider {
        encoded: Default::default(),
        contexts: sys.contexts.clone(),
        client: capture.clone(),
        target: "http://mock/v1/chat/completions".into(),
        headers: vec![],
        utc: None,
    };
    let mut req = sys.request(3);
    let send = |p: &OpenAiProvider, r: &Request| {
        assert_eq!(
            p.start(r, ProviderOptions {
                transport: iface_http::ExchangeOptions {
                    observer: Some(capture.clone()),
                    ..Default::default()
                },
                sources: None,
            }).err(),
            Some(ModelError::Transport)
        );
        capture.reads.swap(0, Ordering::Relaxed)
    };
    assert_eq!(send(&provider, &req), 2);
    let c = req.context.context.clone();
    sys.contexts
        .append(&c, Part::Text("quote \" and 新".into()))
        .unwrap();
    req.context = sys.contexts.view(&c, &[0, 1, 2]).unwrap();
    assert_eq!(send(&provider, &req), 0);
    provider.encoded = Default::default();
    assert_eq!(send(&provider, &req), 2);
    {
        let bodies = capture.bodies.lock().unwrap();
        assert_ne!(bodies[0], bodies[1]);
        assert_eq!(bodies[1], bodies[2]);
    }
    // Exercise the production provider with open (uncached) segments. Fixed
    // bytes cover role tags, tool-result association, escaping and field order.
    let mut fresh = req.clone();
    fresh.context.segments = [
        (SegmentKind::System, Part::Text("前缀".into())),
        (SegmentKind::User, Part::Text("问\n题".into())),
        (SegmentKind::Model, Part::Bytes(br#"{"id":"c","type":"function","function":{"name":"quote","arguments":"{\"n\":3}"}}"#.to_vec())),
        (SegmentKind::Tool, Part::Bytes(br#"{"tool_call_id":"c","content":"3"}"#.to_vec())),
    ].into_iter().map(|(kind, part)| Segment::Open(iface_context::OpenSegment { kind, parts: vec![part] })).collect();
    fresh.tools = vec![Tool {
        name: "quote".into(),
        parameter_descriptions: vec![],
        description: "引号\"".into(),
        signature: Signature::new(vec![Parameter::new("n", ValueType::I64)], vec![]),
    }];
    assert_eq!(send(&provider, &fresh), 0);
    assert_eq!(capture.bodies.lock().unwrap().last().unwrap().as_slice(), concat!(
        r#"{"model":"mock","messages":[{"role":"system","content":"前缀"},{"role":"user","content":"问\n题"},"#,
        r#"{"role":"assistant","content":null,"tool_calls":[{"type":"function","id":"c","function":{"name":"quote","arguments":"{\"n\":3}"}}]},"#,
        r#"{"role":"tool","tool_call_id":"c","content":"3"}],"tools":[{"type":"function","function":{"name":"quote","description":"引号\"","#,
        r#""parameters":{"additionalProperties":false,"properties":{"n":{"type":"integer"}},"required":["n"],"type":"object"}}}],"#,
        r#""stream":true,"stream_options":{"include_usage":true},"max_tokens":32}"#
    ).as_bytes());
    provider.target = "https://mock/v1/chat/completions".into();
    assert_eq!(send(&provider, &req), 2);
    if let Segment::Sealed { kind, .. } = &mut req.context.segments[0] {
        *kind = SegmentKind::Tool;
    }
    assert_eq!(provider.start(&req, Default::default()).err(), Some(ModelError::Context));
}

#[test]
fn tool_fragments_round_trip_as_one_typed_call_then_a_tool_result_on_the_same_cache_route() {
    let mock = Mock::start("tests/model-scripts/tool-round.json");
    let sys = System::new();
    let sched = sys.scheduler(&mock.url, Policy::default());
    let mut req = sys.request(7);
    req.tools.push(Tool {
        name: "summarize".into(),
        parameter_descriptions: vec!["待求平均的值".into()],
        description: "平均值".into(),
        signature: Signature {
            parameters: vec![Parameter {
                name: "values".into(),
                kind: ValueType::Bytes,
            }],
            returns: vec![ValueType::U64],
        },
    });
    let first = sched.submit(req.clone()).unwrap();
    sys.watch(&first, &req.caller.agent);
    sys.until(&sched, &req.caller.agent, MODEL_COMPLETED);
    let c = &req.context.context;
    let parts = sys.parts(c, 2);
    let [Part::Bytes(wire)] = parts.as_slice() else {
        panic!("one complete tool call")
    };
    let call: Json = serde_json::from_slice(wire).unwrap();
    assert_eq!(call["id"], "call_1");
    assert_eq!(call["function"]["arguments"], r#"{"values":[2,4]}"#);
    sys.contexts.seal(c, SegmentKind::Tool).unwrap();
    sys.contexts
        .append(
            c,
            Part::Bytes(
                serde_json::to_vec(&json!({"tool_call_id":"call_1","content":"3"})).unwrap(),
            ),
        )
        .unwrap();
    sys.contexts.seal(c, SegmentKind::Model).unwrap();
    req.context = sys.contexts.view(c, &[0, 1, 2, 3]).unwrap();
    let second = sched.submit(req.clone()).unwrap();
    sys.watch(&second, &req.caller.agent);
    sys.until(&sched, &req.caller.agent, MODEL_COMPLETED);
    let wire = mock.requests();
    assert_eq!(wire.len(), 2);
    assert_eq!(
        sched.counters(),
        ModelCounters {
            connections: 1,
            request_connections: 1,
            model_io_requests: 2,
            ..Default::default()
        }
    );
    assert_eq!(
        wire[0]["tools"][0]["function"]["parameters"]["properties"]["values"]["description"],
        "待求平均的值"
    );
    assert_eq!(wire[0]["prompt_cache_key"], wire[1]["prompt_cache_key"]);
    assert_eq!(wire[1]["messages"][2]["tool_calls"][0], call);
    assert_eq!(
        wire[1]["messages"][3],
        json!({"role":"tool","tool_call_id":"call_1","content":"3"})
    );
    assert_eq!(
        sched.usage(&req.caller.agent),
        Usage {
            input_tokens: 32,
            cached_input_tokens: 0,
            output_tokens: 9
        }
    );
}

struct Broken(Arc<Mutex<Vec<Request>>>);

#[test]
fn bearer_is_only_in_the_https_header_and_a_reflection_never_reaches_the_agent() {
    use agent_model::config::Endpoint;
    use iface_http::{Error, HttpClient, ResponseHead, ResponsePart, ResponseStream};
    use iface_platform::BootConfig;

    struct Config;
    const SENTINEL: &str = "host-test-reflected-credential";
    impl BootConfig for Config {
        fn get(&self, name: &str) -> Option<&str> {
            match name {
                "MODEL_BASE_URL" => Some("https://provider.example/v1"),
                "MODEL_NAME" => Some("mock"),
                "MODEL_API_KEY" => Some(SENTINEL),
                _ => None,
            }
        }
    }
    struct Reflect;
    struct Stream(std::vec::IntoIter<ResponsePart>);
    impl ResponseStream for Stream {
        fn poll(&mut self) -> Result<Option<ResponsePart>, Error> {
            Ok(self.0.next())
        }
    }
    impl HttpClient for Reflect {
        fn start(
            &self,
            req: iface_http::Request,
            _: iface_http::ExchangeOptions,
        ) -> Result<Box<dyn ResponseStream>, Error> {
            assert_eq!(req.target, "https://provider.example/v1/chat/completions");
            assert!(!format!("{req:?}").contains(SENTINEL));
            assert!(!String::from_utf8_lossy(&req.body).contains(SENTINEL));
            let bearer = format!("Bearer {SENTINEL}");
            assert_eq!(
                req.headers
                    .iter()
                    .filter(
                        |(k, v)| k.eq_ignore_ascii_case("authorization") && v == bearer.as_bytes()
                    )
                    .count(),
                1
            );
            let mut parts = vec![ResponsePart::Head(ResponseHead {
                status: 200,
                headers: vec![("Content-Type".into(), b"text/event-stream".to_vec())],
            })];
            for text in ["普通文本", &SENTINEL[..9], &SENTINEL[9..]] {
                let frame = json!({"choices":[{"index":0, "delta":{"content":text}}]});
                parts.push(ResponsePart::Body(
                    format!("data: {frame}\n\n").into_bytes(),
                ));
            }
            Ok(Box::new(Stream(parts.into_iter())))
        }
    }
    let endpoint = Endpoint::parse(&Config).unwrap().unwrap();
    let sys = System::new();
    let headers = endpoint.headers();
    let sched = sys.with_provider(
        Arc::new(OpenAiProvider {
            encoded: Default::default(),
            client: Arc::new(Reflect),
            contexts: sys.contexts.clone(),
            target: endpoint.target,
            headers,
            utc: None,
        }),
        Policy::default(),
    );
    let req = sys.request(79);
    let job = sched.submit(req.clone()).unwrap();
    sys.watch(&job, &req.caller.agent);
    let seen = sys.until(&sched, &req.caller.agent, MODEL_FAILED);
    assert!(
        seen.iter()
            .any(|e| e.kind == MODEL_PROGRESS && e.content == Value::Text("普通文本".into()))
    );
    assert!(
        seen.iter()
            .all(|e| !format!("{e:?}").contains(&SENTINEL[..9]))
    );
    for index in 0..3 {
        assert!(!format!("{:?}", sys.parts(&req.context.context, index)).contains(&SENTINEL[..9]));
    }
    assert_eq!(sched.usage(&req.caller.agent), Usage::default());
}
impl Provider for Broken {
    fn start(&self, req: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
        self.0.lock().unwrap().push(req.clone());
        Ok(Box::new(OneChunk(false)))
    }
}
struct OneChunk(bool);

#[test]
fn text_is_published_on_its_reader_before_progress_and_can_be_rolled_back() {
    struct Burst;
    struct Stream(std::vec::IntoIter<Chunk>);
    impl Provider for Burst {
        fn start(&self, _: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
            let chunks = ["一", "二", "三"].map(|s| Chunk::Text(s.into()));
            let mut chunks = chunks.to_vec();
            chunks.push(Chunk::Finished(Usage::default().into()));
            Ok(Box::new(Stream(chunks.into_iter())))
        }
    }
    impl ProviderStream for Stream {
        fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
            Ok(Some(self.0.next().expect("no read past EOF")))
        }
        fn take_decoded_text(&mut self) -> Vec<String> {
            // Only the second and third fragments share a decode turn.
            if self.0.as_slice().len() == 2 {
                let Some(Chunk::Text(next)) = self.0.next() else {
                    panic!("text")
                };
                vec![next]
            } else {
                vec![]
            }
        }
    }
    for cancel in [false, true] {
        let sys = System::new();
        let scheduler = sys.with_provider(Arc::new(Burst), Policy::default());
        let req = sys.request(41);
        let id = scheduler.submit(req.clone()).unwrap();
        sys.watch(&id, &req.caller.agent);
        let progress = || {
            sys.events
                .drain(&req.caller.agent, Delivery::Inbox, 32)
                .into_iter()
                .filter(|e| e.kind == MODEL_PROGRESS)
                .map(|e| e.content)
                .collect::<Vec<_>>()
        };
        scheduler.poll().unwrap(); // Open the output and start the stream.
        scheduler.poll().unwrap();
        assert_eq!(
            sys.parts(&req.context.context, 2),
            vec![Part::Text("一".into())]
        );
        assert_eq!(progress(), vec![Value::Text("一".into())]);
        if cancel {
            scheduler.cancel(&id).unwrap();
            scheduler.poll().unwrap();
            assert_eq!(
                scheduler.take_result(&req.caller, &id),
                Some(Err(ModelError::Cancelled))
            );
            assert!(sys.parts(&req.context.context, 2).is_empty());
            assert!(progress().is_empty());
        } else {
            for _ in 0..2 {
                scheduler.poll().unwrap();
            }
            assert_eq!(
                progress(),
                vec![Value::Text("二".into()), Value::Text("三".into())]
            );
            assert_eq!(
                sys.parts(&req.context.context, 2),
                vec![Part::Text("一".into()), Part::Text("二三".into())]
            );
            let chunks = scheduler.take_result(&req.caller, &id).unwrap().unwrap();
            assert_eq!(chunks.len(), 4);
            assert!(matches!(chunks.last(), Some(iface_model::Chunk::Finished(_))));
        }
    }
}
#[test]
fn cancellation_after_wakeup_releases_retained_results_before_admission() {
    use iface_activity::{ResumeState, Start, State as ActivityState, WaitCondition};
    use iface_object::ObjectVersion;
    struct Done;
    impl Provider for Done {
        fn start(&self, _: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
            Ok(Box::new(Done))
        }
    }
    impl ProviderStream for Done {
        fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
            Ok(Some(Chunk::Finished(Usage::default().into())))
        }
    }
    let sys = System::new();
    let clock = Arc::new(ManualClock::default());
    let sched = sys.with_clock(
        Arc::new(Done),
        Policy {
            capacity: 1,
            ..Policy::default()
        },
        clock.clone(),
    );
    let mut cancelled = vec![];
    for i in 0..6 {
        let mut req = sys.request(i);
        let resume = ResumeState::System {
            step: 1,
            saved: vec![],
        };
        let owner = sys
            .activities
            .create(Start {
                agent: req.caller.agent.clone(),
                program: ObjectVersion {
                    id: id("program", 10),
                    version: 1,
                },
                environment: id("environment", 9),
                input: None,
                cause: None,
                parent: None,
                resume: resume.clone(),
            })
            .unwrap();
        sys.activities.ready(&owner).unwrap();
        assert_eq!(sys.activities.next(0).unwrap().id, owner);
        req.caller.activity = owner.clone();
        let caller = req.caller.clone();
        let job = sched.submit(req).unwrap();
        // Finish before registration. The owner's subsequent wait must still wake.
        while sched.poll().unwrap() {}
        assert_eq!(sched.poll_width(), 1);
        sys.activities
            .wait(&owner, resume, WaitCondition::Model(job.clone()))
            .unwrap();
        sched.poll().unwrap();
        assert_eq!(
            sys.activities.get(&owner).unwrap().state,
            ActivityState::Ready
        );
        assert!(sched.active());
        assert_eq!(sched.poll_width(), 0);
        if i == 0 {
            // Other carrier traffic must not postpone a delivered owner's cleanup.
            let deadline = sched.next_poll_ns().unwrap();
            clock.0.store(deadline - 1, Ordering::Relaxed);
            sched.poll().unwrap();
            assert_eq!(sched.next_poll_ns(), Some(deadline));
        }
        if i == 5 {
            assert_eq!(
                sched.take_result(&caller, &job),
                Some(Ok(vec![iface_model::Chunk::Finished(Usage::default().into())]))
            );
        } else {
            sys.activities.cancel(&owner).unwrap();
            if i == 0 {
                // No traffic arrives. A timed sweep still reclaims the abandoned result.
                clock.0.fetch_add(1_000_000_000, Ordering::Relaxed);
                assert_eq!(sched.poll_width(), 1);
                sched.poll().unwrap();
                assert!(!sched.active());
                assert!(sched.take_result(&caller, &job).is_none());
            }
            cancelled.push((caller, job));
        }
    }
    for (caller, job) in cancelled {
        assert!(sched.take_result(&caller, &job).is_none());
    }
}
impl ProviderStream for OneChunk {
    fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
        if std::mem::replace(&mut self.0, true) {
            Err(ModelError::Transport)
        } else {
            Ok(Some(Chunk::Text("partial".into())))
        }
    }
}
#[test]
fn inline_preparation_reserves_a_fifo_slot_and_defers_io_and_failures() {
    struct Lazy(Arc<Mutex<Vec<String>>>);
    struct Prepared(String, Arc<Mutex<Vec<String>>>);
    impl Provider for Lazy {
        fn can_prepare_on_submit(&self) -> bool {
            true
        }
        fn sends_on_poll(&self) -> bool {
            true
        }
        fn start(&self, request: &Request, _: ProviderOptions<'_>) -> Result<Box<dyn ProviderStream>, ModelError> {
            self.0
                .lock()
                .unwrap()
                .push(format!("prepare {}", request.model));
            if request.model == "bad" {
                return Err(ModelError::InvalidRequest);
            }
            Ok(Box::new(Prepared(request.model.clone(), self.0.clone())))
        }
    }
    impl ProviderStream for Prepared {
        fn poll(&mut self) -> Result<Option<Chunk>, ModelError> {
            self.1.lock().unwrap().push(format!("poll {}", self.0));
            Ok(Some(Chunk::Finished(Usage::default().into())))
        }
    }

    let sys = System::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let scheduler = sys.with_provider(
        Arc::new(Lazy(calls.clone())),
        Policy {
            in_flight: 1,
            ..Policy::default()
        },
    );
    let submit = |owner, name: &str| {
        let mut req = sys.request(owner);
        req.model = name.into();
        let caller = req.caller.clone();
        let id = scheduler.submit(req).unwrap();
        sys.watch(&id, &caller.agent);
        (caller, id)
    };
    let (first, a) = submit(1, "first");
    let (second, b) = submit(2, "second");
    assert_eq!(*calls.lock().unwrap(), ["prepare first"]);
    scheduler.cancel(&a).unwrap();
    sys.until(&scheduler, &first.agent, MODEL_FAILED);
    assert_eq!(
        scheduler.take_result(&first, &a),
        Some(Err(ModelError::Cancelled))
    );
    sys.until(&scheduler, &second.agent, MODEL_COMPLETED);
    assert!(scheduler.take_result(&second, &b).unwrap().is_ok());
    assert_eq!(
        *calls.lock().unwrap(),
        ["prepare first", "prepare second", "poll second"]
    );

    let (third, c) = submit(3, "bad");
    sys.until(&scheduler, &third.agent, MODEL_FAILED);
    assert_eq!(
        scheduler.take_result(&third, &c),
        Some(Err(ModelError::InvalidRequest))
    );
}

#[test]
fn admission_notifies_only_after_a_request_has_entered_the_queue() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static WAKES: AtomicUsize = AtomicUsize::new(0);
    let sys = System::new();
    let sched = sys
        .with_provider(
            Arc::new(Broken(Default::default())),
            Policy {
                capacity: 1,
                ..Policy::default()
            },
        )
        .on_admission(|| {
            WAKES.fetch_add(1, Ordering::Relaxed);
        });
    sched.submit(sys.request(1)).unwrap();
    assert_eq!(sched.submit(sys.request(2)), Err(ModelError::QueueFull));
    assert_eq!(WAKES.load(Ordering::Relaxed), 1);
}

#[test]
fn total_deadline_includes_queued_time_before_first_attempt() {
    let sys = System::new();
    let starts = Arc::new(Mutex::new(vec![]));
    let sched = sys.with_provider(
        Arc::new(Broken(starts.clone())),
        Policy {
            timeout_ns: 0,
            ..Policy::default()
        },
    );
    let req = sys.request(4);
    let job = sched.submit(req.clone()).unwrap();
    sys.watch(&job, &req.caller.agent);
    let failed = sys.until(&sched, &req.caller.agent, MODEL_FAILED);
    let terminal = failed.last().unwrap();
    assert_eq!(terminal.source, job);
    assert_eq!(terminal.content, Value::Text("Transport".into()));
    assert_eq!(field(terminal, "attempt"), 0);
    assert_eq!(text_field(terminal, "phase"), Some("queued"));
    assert_eq!(text_field(terminal, "failure_reason"), Some("deadline"));
    assert!(
        !terminal
            .attributes
            .iter()
            .any(|a| a.name == "request_bytes_written")
    );
    assert!(starts.lock().unwrap().is_empty());
    assert_eq!(sched.usage(&req.caller.agent), Usage::default());
}

#[test]
fn an_in_flight_deadline_reports_the_bytes_tcp_accepted_before_the_deadline() {
    use iface_tcp::{Connection, Endpoint, Listener, Tcp, TcpError};

    struct Network {
        clock: Arc<ManualClock>,
        slot_available: bool,
    }
    struct Upload(Endpoint, Arc<ManualClock>);
    impl Tcp for Network {
        fn connect(&self, peer: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
            if !self.slot_available {
                self.clock.0.store(100, Ordering::Relaxed);
                return Err(TcpError::Busy);
            }
            Ok(Box::new(Upload(peer, self.clock.clone())))
        }
        fn listen(&self, _: Endpoint, _: usize) -> Result<Box<dyn Listener>, TcpError> {
            unreachable!()
        }
    }
    impl Connection for Upload {
        fn peer(&self) -> Endpoint {
            self.0
        }
        fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
            assert!(src.len() > 11);
            self.1.0.store(100, Ordering::Relaxed);
            Ok(11)
        }
        fn read(&mut self, _: &mut [u8]) -> Result<usize, TcpError> {
            unreachable!()
        }
        fn close(&mut self) -> Result<(), TcpError> {
            Ok(())
        }
    }

    for (slot_available, expected_bytes) in [(true, 11), (false, 0)] {
        let sys = System::new();
        let clock = Arc::new(ManualClock::default());
        let scheduler = sys
            .with_clock(
                Arc::new(OpenAiProvider {
                    encoded: Default::default(),
                    client: Arc::new(TcpClient::new(
                        Arc::new(Network {
                            clock: clock.clone(),
                            slot_available,
                        }),
                        HostLock::<IdleSockets>::default(),
                    )),
                    contexts: sys.contexts.clone(),
                    target: "http://127.0.0.1/model".into(),
                    headers: vec![],
                    utc: None,
                }),
                Policy {
                    timeout_ns: 100,
                    ..Policy::default()
                },
                clock,
            )
            .on_publication(Arc::new(|_| {}));
        let req = sys.request(4);
        let job = scheduler.submit(req.clone()).unwrap();
        sys.watch(&job, &req.caller.agent);
        let failed = sys.until(&scheduler, &req.caller.agent, MODEL_FAILED);
        let terminal = failed.last().unwrap();
        assert_eq!(text_field(terminal, "failure_reason"), Some("deadline"));
        assert_eq!(text_field(terminal, "phase"), Some("in_flight"));
        assert_eq!(field(terminal, "request_bytes_written"), expected_bytes);
        assert!(terminal.attributes.iter().any(|a|
            a.name == "request_sent" && a.value == Value::Bool(false)
        ));
    }
}

#[test]
fn exhausted_disconnect_reports_the_last_transport_observation() {
    let mock = Mock::start("tests/guest-probes/model-interop/fixtures/retry-stream.json");
    let sys = System::new();
    let sched = sys
        .scheduler(
            &mock.url,
            Policy {
                max_retries: 1,
                ..Policy::default()
            },
        )
        .on_publication(Arc::new(|_| {}));
    let req = sys.request(42);
    let job = sched.submit(req.clone()).unwrap();
    sys.watch(&job, &req.caller.agent);
    let events = sys.until(&sched, &req.caller.agent, MODEL_FAILED);
    let retry = events.iter().find(|e| e.kind == MODEL_RETRY).unwrap();
    let terminal = events.last().unwrap();
    assert_eq!(field(retry, "attempt"), 1);
    assert_eq!(field(terminal, "attempt"), 2);
    assert_eq!(text_field(terminal, "phase"), Some("in_flight"));
    assert!(matches!(
        text_field(terminal, "failure_reason"),
        Some("closed" | "reset")
    ));
    assert!(field(terminal, "request_bytes_written") > 0);
    assert!(retry.attributes.iter().any(|a|
        a.name == "request_sent" && a.value == Value::Bool(true)
    ));
    assert_eq!(
        field(terminal, "request_bytes_written"),
        field(retry, "request_bytes_written")
    );
    assert_eq!(events.iter().filter(|e| e.kind == MODEL_FAILED).count(), 1);
}

#[test]
fn retries_retract_only_the_failed_requests_chunks() {
    let sys = System::new();
    let starts = Arc::new(Mutex::new(vec![]));
    let sched = sys.with_provider(
        Arc::new(Broken(starts.clone())),
        Policy {
            max_retries: 1,
            backoff_ns: 0,
            ..Policy::default()
        },
    );
    let req = sys.request(8);
    let job = sched.submit(req.clone()).unwrap();
    sys.watch(&job, &req.caller.agent);
    sys.until(&sched, &req.caller.agent, MODEL_PROGRESS);
    sys.contexts
        .append(&req.context.context, Part::Text("用户补充".into()))
        .unwrap();
    let failed = sys.until(&sched, &req.caller.agent, MODEL_FAILED);
    assert_eq!(
        failed.last().unwrap().content,
        Value::Text("Transport".into())
    );
    assert_eq!(starts.lock().unwrap().len(), 2);
    assert_eq!(
        sys.parts(&req.context.context, 2),
        vec![Part::Text("用户补充".into())]
    );
}

#[test]
fn provider_cutoffs_fail_visibly_with_or_without_partial_tool_arguments() {
    use iface_http::{Error, HttpClient, ResponseHead, ResponsePart, ResponseStream};

    struct Frames(std::vec::IntoIter<ResponsePart>);
    impl ResponseStream for Frames {
        fn poll(&mut self) -> Result<Option<ResponsePart>, Error> {
            Ok(self.0.next())
        }
    }
    struct Cutoff {
        reason: &'static str,
        partial_tool: bool,
    }
    impl HttpClient for Cutoff {
        fn start(
            &self,
            _: iface_http::Request,
            _: iface_http::ExchangeOptions,
        ) -> Result<Box<dyn ResponseStream>, Error> {
            let delta = if self.partial_tool {
                json!({"tool_calls":[{"index":0,"id":"unfinished","function":{"name":"tool","arguments":"{"}}]})
            } else {
                json!({"content":"unfinished"})
            };
            let mut wire = String::new();
            for frame in [
                json!({"choices":[{"index":0,"delta":delta}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":self.reason}]}),
                json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":4}}),
            ] {
                wire.push_str(&format!("data: {frame}\n\n"));
            }
            wire.push_str("data: [DONE]\n\n");
            Ok(Box::new(Frames(
                vec![
                    ResponsePart::Head(ResponseHead {
                        status: 200,
                        headers: vec![("Content-Type".into(), b"text/event-stream".to_vec())],
                    }),
                    ResponsePart::Body(wire.into_bytes()),
                    ResponsePart::End,
                ]
                .into_iter(),
            )))
        }
    }
    for (reason, error) in [
        ("length", ModelError::OutputLimit),
        ("content_filter", ModelError::ContentFiltered),
    ] {
        for partial_tool in [false, true] {
            let sys = System::new();
            let sched = sys.with_provider(
                Arc::new(OpenAiProvider {
                    encoded: Default::default(),
                    client: Arc::new(Cutoff {
                        reason,
                        partial_tool,
                    }),
                    contexts: sys.contexts.clone(),
                    target: "http://127.0.0.1/v1/chat/completions".into(),
                    headers: vec![],
                    utc: None,
                }),
                Policy::default(),
            );
            let req = sys.request(79);
            let job = sched.submit(req.clone()).unwrap();
            sys.watch(&job, &req.caller.agent);
            let seen = sys.until(&sched, &req.caller.agent, MODEL_FAILED);
            assert_eq!(
                seen.last().unwrap().content,
                Value::Text(format!("{error:?}"))
            );
            assert!(!seen.iter().any(|event| event.kind == MODEL_COMPLETED));
            assert_eq!(field(seen.last().unwrap(), "output_tokens"), 4);
            assert_eq!(sched.usage(&req.caller.agent).output_tokens, 4);
            assert!(sys.parts(&req.context.context, 2).is_empty());
        }
    }
}
