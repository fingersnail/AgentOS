use super::*;
use iface_measure::{Batch, Measurements, Record};
use iface_platform::UtcClock;
use iface_tcp::{Connection, Endpoint, Listener, Tcp, TcpError};
use std::time::{SystemTime, UNIX_EPOCH};

impl UtcClock for Platform {
    fn unix_seconds(&self) -> Result<u64, PlatformError> {
        Ok(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs())
    }
}

// Use the same destination identity as the guest and route its SLIRP address
// to the local TLS fixture. Certificate verification stays in the real client.
struct Loopback;
impl Tcp for Loopback {
    fn connect(&self, mut peer: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
        assert_eq!(peer.address, [10, 0, 2, 2]);
        peer.address = [127, 0, 0, 1];
        HostTcp.connect(peer)
    }
    fn listen(&self, local: Endpoint, backlog: usize) -> Result<Box<dyn Listener>, TcpError> {
        HostTcp.listen(local, backlog)
    }
}

#[derive(Default)]
struct TlsHandshakes(AtomicU64);
impl Measurements for TlsHandshakes {
    fn record(&self, record: Record) {
        if record.kind == "tls.handshake.ns" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enable(&self, _: bool) {}
    fn drain(&self, _: u32, _: usize) -> Batch {
        Batch {
            records: vec![],
            lost: 0,
        }
    }
}

struct Peer {
    child: Child,
    dir: PathBuf,
    target: String,
    ca: Option<String>,
}
impl Peer {
    fn start(script: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/model_peer.py");
        let mut child = Command::new("python3")
            .arg("-B")
            .arg(path)
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let info: Json = serde_json::from_str(&line).expect("TLS model fixture ready");
        Self {
            child,
            dir: PathBuf::from(info["directory"].as_str().unwrap()),
            target: format!(
                "https://10.0.2.2:{}/v1/chat/completions",
                info["port"].as_u64().unwrap()
            ),
            ca: Some(info["ca"].as_str().unwrap().into()),
        }
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap()
    }
    fn scheduler(
        &self,
        system: &System,
        direct: bool,
        handshakes: Arc<TlsHandshakes>,
    ) -> Scheduler<HostLock<State>> {
        let tls = agent_tls::Client::new(
            system.p.clone(),
            self.ca.as_deref(),
            agent_tls::Telemetry {
                clock: system.p.clone(),
                measurements: handshakes,
                cpu: || 0,
            },
        )
        .unwrap();
        let client =
            TcpClient::new(Arc::new(Loopback), HostLock::default()).with_tls(Arc::new(tls));
        let scheduler = system.with_provider(
            Arc::new(OpenAiProvider {
                encoded: Default::default(),
                client: Arc::new(client),
                contexts: system.contexts.clone(),
                target: self.target.clone(),
                utc: Some(system.p.clone()),
                headers: vec![],
            }),
            Policy {
                capacity: 8,
                max_retries: 0,
                ..Policy::default()
            },
        );
        let scheduler = scheduler.profile_calls(true);
        if direct {
            scheduler.without_connection_pool()
        } else {
            scheduler
        }
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn exchange(io: &Scheduler<HostLock<State>>, req: Request) -> Vec<iface_model::Chunk> {
    let caller = req.caller.clone();
    let id = io.submit(req).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(result) = io.take_result(&caller, &id) {
            return result.unwrap();
        }
        assert!(Instant::now() < deadline);
        io.poll().unwrap();
        std::thread::yield_now();
    }
}

#[test]
fn a_rejected_tls_session_counts_only_its_tcp_connection() {
    let sys = System::new();
    let mut peer = Peer::start("q3");
    peer.ca = None;
    let tls = Arc::new(TlsHandshakes::default());
    let io = peer.scheduler(&sys, true, tls.clone());
    let req = sys.request(9);
    let caller = req.caller.clone();
    let id = io.submit(req).unwrap();
    assert!(io.take_result(&caller, &id).is_none());
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(result) = io.take_result(&caller, &id) {
            assert_eq!(result, Err(ModelError::Transport));
            break;
        }
        assert!(Instant::now() < deadline);
        io.poll().unwrap();
        std::thread::yield_now();
    }
    assert_eq!(
        io.counters(),
        ModelCounters {
            connections: 1,
            ..Default::default()
        }
    );
    assert_eq!(tls.0.load(Ordering::Relaxed), 0);
    assert!(!peer.dir.join("request-connections").exists());
}

#[test]
fn fixed_https_provider_observes_equivalent_requests_and_per_path_handshakes() {
    let mut reference = None;
    for direct in [false, true] {
        let sys = System::new();
        let peer = Peer::start("q3");
        let tls = Arc::new(TlsHandshakes::default());
        let io = peer.scheduler(&sys, direct, tls.clone());
        let mut replies = vec![];
        for i in 0..4 {
            let c = sys.contexts.create(SegmentKind::User).unwrap();
            sys.contexts
                .append(&c, Part::Text(format!("M5 step {i} seed 7")))
                .unwrap();
            sys.contexts.seal(&c, SegmentKind::Model).unwrap();
            let req = Request {
                caller: CallContext {
                    agent: id("agent", 7),
                    activity: id("activity", u128::from(i)),
                },
                model: "m5-script".into(),
                context: sys.contexts.view(&c, &[0]).unwrap(),
                parameters: vec![],
                tools: vec![],
            };
            let chunks = exchange(&io, req);
            let reply: String = chunks
                .iter()
                .filter_map(|c| {
                    if let iface_model::Chunk::Text(t) = c {
                        Some(t.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(reply, format!("add {}", 8 + i));
            assert_eq!(
                chunks.last(),
                Some(&iface_model::Chunk::Finished(iface_model::Finished {
                    reason: iface_model::FinishReason::Stop,
                    usage: Usage {
                        input_tokens: 5,
                        cached_input_tokens: 0,
                        output_tokens: 3
                    }
                }))
            );
            replies.push(chunks);
            let n = if direct { i + 1 } else { 1 };
            assert_eq!(tls.0.load(Ordering::Relaxed), n);
            assert_eq!(
                io.counters(),
                ModelCounters {
                    connections: n,
                    request_connections: n,
                    tls_handshakes: n,
                    model_io_requests: if direct { 0 } else { i + 1 },
                    direct_requests: if direct { i + 1 } else { 0 },
                    prefix_cache_hits: 0,
                }
            );
        }
        assert_eq!(
            peer.read("connections").parse::<u64>().unwrap(),
            io.counters().connections
        );
        assert_eq!(
            peer.read("request-connections").parse::<u64>().unwrap(),
            io.counters().request_connections
        );
        let observed = (
            peer.read("requests.jsonl"),
            replies,
            io.usage(&id("agent", 7)),
        );
        if let Some(expected) = &reference {
            assert_eq!(&observed, expected);
        } else {
            reference = Some(observed);
        }
    }
}

#[test]
fn ordered_prefix_bytes_cache_usage_and_tls_reuse_across_readers_and_rounds() {
    let sys = System::new();
    let peer = Peer::start("prefix");
    let tls = Arc::new(TlsHandshakes::default());
    let io = peer.scheduler(&sys, false, tls.clone());
    let root = sys.contexts.create(SegmentKind::System).unwrap();
    let rules = "规则 \"A\"";
    let facts = "共同资料\n二";
    sys.contexts
        .append(&root, Part::Text(rules.into()))
        .unwrap();
    sys.contexts.seal(&root, SegmentKind::User).unwrap();
    sys.contexts
        .append(&root, Part::Text(facts.into()))
        .unwrap();
    sys.contexts.seal(&root, SegmentKind::User).unwrap();
    let readers: Vec<_> = (0..3).map(|_| sys.contexts.fork(&root).unwrap()).collect();
    let mut requests = 0;
    for round in 0..3 {
        for (reader, context) in readers.iter().enumerate() {
            sys.contexts
                .append(
                    context,
                    Part::Text(format!("reader {reader} round {round}")),
                )
                .unwrap();
            sys.contexts.seal(context, SegmentKind::Model).unwrap();
            let order: Vec<_> = (0..=2 + 2 * round).collect();
            let caller = CallContext {
                agent: id("agent", reader as u128),
                activity: id("activity", reader as u128),
            };
            let req = Request {
                caller: caller.clone(),
                model: "mock".into(),
                context: sys.contexts.view(context, &order).unwrap(),
                parameters: vec![],
                tools: vec![],
            };
            let chunks = exchange(&io, req);
            assert_eq!(
                chunks,
                vec![
                    iface_model::Chunk::Text("ok".into()),
                    iface_model::Chunk::Finished(iface_model::Finished {
                        reason: iface_model::FinishReason::Stop,
                        usage: Usage {
                            input_tokens: 7 + order.len() as u64,
                            cached_input_tokens: if requests == 0 { 0 } else { 7 },
                            output_tokens: 1,
                        }
                    })
                ]
            );
            requests += 1;
            assert_eq!(
                io.counters(),
                ModelCounters {
                    connections: 1,
                    request_connections: 1,
                    tls_handshakes: 1,
                    model_io_requests: requests,
                    direct_requests: 0,
                    prefix_cache_hits: (requests - 1) * 7,
                }
            );
            sys.contexts.seal(context, SegmentKind::User).unwrap();
        }
    }
    // A different ordering of the same sealed objects starts a new prefix.
    sys.contexts
        .append(&root, Part::Text("reader control".into()))
        .unwrap();
    sys.contexts.seal(&root, SegmentKind::Model).unwrap();
    let control = Request {
        caller: CallContext {
            agent: id("agent", 3),
            activity: id("activity", 3),
        },
        model: "mock".into(),
        context: sys.contexts.view(&root, &[1, 0, 2]).unwrap(),
        parameters: vec![],
        tools: vec![],
    };
    let control = exchange(&io, control);
    assert!(matches!(control.last(), Some(iface_model::Chunk::Finished(u)) if u.cached_input_tokens == 0));
    assert_eq!(io.counters().prefix_cache_hits, 56);
    assert_eq!(tls.0.load(Ordering::Relaxed), 1);
    let wire = peer.read("raw.jsonl");
    let bodies: Vec<_> = wire.lines().collect();
    assert_eq!(bodies.len(), 10);
    let (prefix, _) = bodies[0].split_once("reader ").unwrap();
    for body in &bodies[..9] {
        assert!(body.starts_with(prefix));
        let data: Json = serde_json::from_str(body).unwrap();
        assert_eq!(
            data["messages"][0],
            json!({"role":"system","content":rules})
        );
        assert_eq!(data["messages"][1], json!({"role":"user","content":facts}));
    }
    assert!(!bodies[9].starts_with(prefix));
}
