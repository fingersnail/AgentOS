//! Inject faults under the real HTTP encoder, SSE provider and model queue.
use super::*;
use iface_tcp::{Connection, Endpoint, Listener, Tcp, TcpError};

#[derive(Clone, Copy, Debug)]
enum Fault {
    Dial,
    Prefix,
    PartialTimeout,
    RateLimit,
    Rejected,
    LostReply,
    Deadline,
    Header,
    Text,
    Tool,
    MissingEnd,
    TruncatedHttp,
    Late,
    Chunked(Tail),
}

#[derive(Clone, Copy, Debug)]
enum Tail {
    Immediate,
    Delayed,
    Reset,
    Timeout,
    FinalRead(u64),
}

struct Wire {
    fault: Fault,
    clock: Arc<ManualClock>,
    attempts: Arc<Mutex<Vec<Vec<u8>>>>,
}

struct Socket {
    peer: Endpoint,
    clock: Arc<ManualClock>,
    attempts: Arc<Mutex<Vec<Vec<u8>>>>,
    index: usize,
    fault: Option<Fault>,
    response: Vec<u8>,
    offset: usize,
    split: usize,
}

const TEXT: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n";
const TOOL: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"one\",\"function\":{\"name\":\"act\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";
const END: &str = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

impl Tcp for Wire {
    fn connect(&self, peer: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
        let mut attempts = self.attempts.lock().unwrap();
        let index = attempts.len();
        attempts.push(Vec::new());
        let fault = (index == 0).then_some(self.fault);
        if matches!(fault, Some(Fault::Dial)) {
            return Err(TcpError::Refused);
        }
        let body = format!("{TOOL}{END}");
        let length = match fault {
            Some(Fault::MissingEnd) => TOOL.len(),
            Some(Fault::TruncatedHttp) => body.len() + 1,
            _ => body.len(),
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\n\r\n"
        );
        let mut split = 0;
        let response = match fault {
            Some(Fault::Chunked(_)) => {
                let mut wire = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_owned();
                let chunk = |data: &str| format!("{:x}\r\n{data}\r\n", data.len());
                let args = json!({"payload": payload()}).to_string();
                let calls = json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"one","function":{"name":"act","arguments":"{}"}},
                    {"index":1,"id":"two","function":{"name":"send","arguments":args}}
                ]}}]});
                wire += &chunk(&format!("data: {calls}\n\n"));
                split = wire.len();
                wire += &chunk("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
                wire += &chunk(END);
                wire + "0\r\n\r\n"
            }
            Some(Fault::RateLimit) => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
            Some(Fault::Rejected) => "HTTP/1.1 409 Conflict\r\nContent-Length: 7\r\n\r\nprivate".to_owned(),
            Some(Fault::LostReply) => String::new(),
            Some(Fault::Header) => head[..15].to_owned(),
            Some(Fault::Text) => format!("{head}{TEXT}"),
            Some(Fault::Tool | Fault::MissingEnd) => format!("{head}{TOOL}"),
            _ => format!("{head}{body}"),
        };
        Ok(Box::new(Socket {
            clock: self.clock.clone(),
            peer,
            attempts: self.attempts.clone(),
            index,
            fault,
            response: response.into_bytes(),
            offset: 0,
            split,
        }))
    }

    fn listen(&self, _: Endpoint, _: usize) -> Result<Box<dyn Listener>, TcpError> {
        unreachable!()
    }
}

impl Connection for Socket {
    fn peer(&self) -> Endpoint {
        self.peer
    }
    fn close(&mut self) -> Result<(), TcpError> {
        Ok(())
    }
    fn write(&mut self, src: &[u8]) -> Result<usize, TcpError> {
        let mut attempts = self.attempts.lock().unwrap();
        let bytes = &mut attempts[self.index];
        // Accept headers, then just part of the POST body. No complete request
        // can reach the peer from this connection.
        if matches!(self.fault, Some(Fault::Prefix)) && !bytes.is_empty() {
            if bytes.ends_with(b"\r\n\r\n") {
                bytes.extend_from_slice(&src[..7]);
                return Ok(7);
            }
            return Err(TcpError::Reset);
        }
        if matches!(self.fault, Some(Fault::PartialTimeout)) {
            let count = src.len().min(256468usize.saturating_sub(bytes.len()));
            if count == 0 {
                return Err(TcpError::TimedOut);
            }
            bytes.extend_from_slice(&src[..count]);
            return Ok(count);
        }
        bytes.extend_from_slice(src);
        Ok(src.len())
    }
    fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
        if self.clock.now_ns() == 0 {
            let wait = match self.fault {
                Some(Fault::Late) => 90_845_000_000,
                Some(Fault::Deadline) => Policy::default().timeout_ns,
                _ => 0,
            };
            if wait != 0 {
                self.clock.0.store(wait, Ordering::Relaxed);
                return Err(TcpError::Busy);
            }
        }
        if self.offset == self.response.len() {
            return match self.fault {
                Some(Fault::LostReply) => Err(TcpError::TimedOut),
                Some(Fault::Text | Fault::Tool) => Err(TcpError::Reset),
                _ => Ok(0),
            };
        }
        let mut end = self.response.len();
        if let Some(Fault::Chunked(tail)) = self.fault {
            // The entire tool delta arrives before a quiet interval. Receiving
            // its arguments alone must never authorize tool execution.
            if self.offset < self.split {
                end = self.split;
            } else if !matches!(tail, Tail::Immediate) {
                if self.clock.now_ns() == 0 {
                    self.clock.0.store(90_845_000_000, Ordering::Relaxed);
                    return Err(TcpError::Busy);
                }
                match tail {
                    Tail::Reset => return Err(TcpError::Reset),
                    Tail::Timeout => return Err(TcpError::TimedOut),
                    Tail::FinalRead(_) if self.offset < end - 5 => end -= 5,
                    Tail::FinalRead(at) => {
                        // Only the HTTP terminator remains when the poll crosses the deadline.
                        self.clock.0.store(at, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
            end = end.min(self.offset + 509);
        }
        let n = dst.len().min(end - self.offset);
        dst[..n].copy_from_slice(&self.response[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
}

#[derive(Clone, Copy)]
enum Call {
    WithTools,
    TextDecision,
}

fn payload() -> String {
    "ab界".repeat(15_000)
}

fn run(fault: Fault, diagnostics: bool, call: Call) {
    let sys = System::new();
    let clock = Arc::new(ManualClock::default());
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let wire = Wire {
        fault,
        clock: clock.clone(),
        attempts: attempts.clone(),
    };
    let mut sched = sys.with_clock(
        Arc::new(OpenAiProvider {
            encoded: Default::default(),
            client: Arc::new(TcpClient::new(
                Arc::new(wire),
                HostLock::<IdleSockets>::default(),
            )),
            contexts: sys.contexts.clone(),
            target: "http://127.0.0.1/model".into(),
            headers: vec![],
            utc: None,
        }),
        Policy {
            backoff_ns: 0,
            ..Policy::default()
        },
        clock,
    );
    if diagnostics {
        sched = sched.on_publication(Arc::new(|_| {}));
    }
    let mut req = sys.request(7);
    if matches!(fault, Fault::PartialTimeout | Fault::LostReply) {
        req.model = "m".repeat(275_000);
    }
    let id = match call {
        Call::WithTools => {
            req.tools.push(Tool {
                name: "act".into(),
                description: "perform one action".into(),
                parameter_descriptions: vec![],
                signature: Signature {
                    parameters: vec![],
                    returns: vec![],
                },
            });
            if matches!(fault, Fault::Chunked(_)) {
                req.tools.push(Tool {
                    name: "send".into(),
                    description: "send text".into(),
                    parameter_descriptions: vec![],
                    signature: Signature::new(
                        vec![Parameter::new("payload", ValueType::Text)],
                        vec![],
                    ),
                });
            }
            sched.submit(req.clone()).unwrap()
        }
        Call::TextDecision => sched
            .submit_turn(req.clone(), SubmitOptions::default())
            .unwrap(),
    };
    sys.watch(&id, &req.caller.agent);
    let result = (0..100)
        .find_map(|_| {
            sched.poll().unwrap();
            sched.take_result(&req.caller, &id)
        })
        .expect("terminal result");
    while sched.poll().unwrap() {}
    let events = sys.events.drain(&req.caller.agent, Delivery::Inbox, 32);
    let attempts = attempts.lock().unwrap();
    let complete = attempts
        .iter()
        .filter(|bytes| {
            let Some(end) = bytes.windows(4).position(|s| s == b"\r\n\r\n") else {
                return false;
            };
            let head = std::str::from_utf8(&bytes[..end])
                .unwrap()
                .to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            bytes.len() == end + 4 + len
        })
        .count();
    // A 429 rejects one complete request. All other successful reconnects
    // follow a failed dial or an incomplete upload.
    let rejected = usize::from(matches!(fault, Fault::RateLimit));
    assert_eq!(complete, 1 + rejected, "{fault:?}: complete POSTs");
    assert_eq!(sched.counters().model_io_requests, complete as u64);
    let retries: Vec<_> = events.iter().filter(|e| e.kind == MODEL_RETRY).collect();
    let reconnect = matches!(
        fault,
        Fault::Dial | Fault::Prefix | Fault::PartialTimeout | Fault::RateLimit
    );
    assert_eq!(retries.len(), usize::from(reconnect), "{fault:?}");
    assert_eq!(attempts.len(), 1 + retries.len());
    if reconnect {
        if matches!(fault, Fault::PartialTimeout) {
            assert_eq!(text_field(retries[0], "retry_reason"), Some("timeout"));
            assert_eq!(attempts[0].len(), 256468);
        }
        if matches!(fault, Fault::Prefix | Fault::PartialTimeout) {
            assert_eq!(
                field(retries[0], "request_bytes_written"),
                attempts[0].len() as u64
            );
            assert_eq!(
                field(retries[0], "request_bytes_expected"),
                attempts[1].len() as u64
            );
            assert_eq!(field(retries[0], "response_bytes_read"), 0);
        }
        assert!(attempts[1].starts_with(&attempts[0]));
        assert!(
            retries[0]
                .attributes
                .iter()
                .any(|a| a.name == "request_sent" && a.value == Value::Bool(rejected == 1))
        );
    }
    let parts = sys.parts(&req.context.context, 2);
    let completed = events.iter().filter(|e| e.kind == MODEL_COMPLETED).count();
    assert_eq!(completed, usize::from(result.is_ok()), "{fault:?}");
    if matches!(fault, Fault::Chunked(Tail::Immediate | Tail::Delayed))
        || matches!(fault, Fault::Chunked(Tail::FinalRead(at)) if at < Policy::default().timeout_ns)
    {
        assert!(matches!(result.unwrap().as_slice(),
            [Chunk::Tool { id: a, .. }, Chunk::Tool { id: b, call }, Chunk::Finished(_)]
            if a == "one" && b == "two" && call.arguments == [Value::Text(payload())]));
        assert_eq!(parts.len(), 2);
    } else if reconnect || matches!(fault, Fault::Late) {
        assert!(matches!(
            result.unwrap().as_slice(),
            [Chunk::Tool { .. }, Chunk::Finished(_)]
        ));
        assert_eq!(parts.len(), 1);
    } else {
        assert!(
            result.is_err(),
            "{fault:?}: published success with {} context parts",
            parts.len()
        );
        assert!(parts.is_empty());
        let failed = events.iter().find(|e| e.kind == MODEL_FAILED).unwrap();
        if matches!(fault, Fault::Rejected) {
            assert_eq!(result, Err(ModelError::RequestRejected { status: 409 }));
            assert_eq!(field(failed, "http_status"), 409);
        } else {
            assert_eq!(result, Err(ModelError::OutcomeUnknown));
        }
        assert_eq!(
            field(failed, "request_bytes_expected"),
            attempts[0].len() as u64
        );
        if matches!(fault, Fault::Chunked(Tail::FinalRead(_))) {
            assert_eq!(field(failed, "input_tokens"), 4);
            assert_eq!(field(failed, "output_tokens"), 1);
        }
        let received = field(failed, "response_bytes_read");
        assert_eq!(
            received == 0,
            matches!(fault, Fault::LostReply | Fault::Deadline)
        );
        if matches!(fault, Fault::Header) {
            assert_eq!(received, 15);
        }
        assert!(
            failed
                .attributes
                .iter()
                .any(|a| a.name == "connection_reused" && a.value == Value::Bool(false))
        );
        let reason = match fault {
            Fault::Rejected => "request_rejected",
            Fault::Chunked(Tail::Reset) => "reset",
            Fault::Chunked(Tail::Timeout) | Fault::LostReply => "timeout",
            Fault::Chunked(Tail::FinalRead(_)) | Fault::Deadline => "deadline",
            Fault::Text | Fault::Tool => "reset",
            Fault::MissingEnd => "transport",
            _ => "closed",
        };
        assert_eq!(
            text_field(failed, "failure_reason"),
            Some(reason),
            "{fault:?}"
        );
        assert!(
            failed
                .attributes
                .iter()
                .any(|a| a.name == "request_sent" && a.value == Value::Bool(true))
        );
        assert_eq!(
            field(failed, "request_bytes_written"),
            attempts[0].len() as u64
        );
    }
    assert!(sched.take_result(&req.caller, &id).is_none());
}

#[test]
fn chunked_tools_wait_for_the_tail_and_are_delivered_once() {
    for tail in [Tail::Immediate, Tail::Delayed, Tail::Reset, Tail::Timeout] {
        run(Fault::Chunked(tail), false, Call::WithTools);
    }
}

#[test]
fn chunked_tools_expiring_during_final_read_are_rolled_back() {
    let deadline = Policy::default().timeout_ns;
    for at in [deadline - 1, deadline, deadline + 1] {
        run(Fault::Chunked(Tail::FinalRead(at)), false, Call::WithTools);
    }
}

#[test]
fn rejected_requests_report_status_once_without_publishing_a_model_answer() {
    for call in [Call::WithTools, Call::TextDecision] {
        run(Fault::Rejected, false, call);
    }
}

#[test]
fn reconnect_only_for_incomplete_uploads_or_explicit_rejection() {
    for fault in [
        Fault::Dial,
        Fault::Prefix,
        Fault::PartialTimeout,
        Fault::RateLimit,
        Fault::Late,
    ] {
        run(fault, false, Call::WithTools);
    }
}

#[test]
fn a_sent_tool_request_is_never_replayed_on_a_broken_response() {
    for fault in [
        Fault::LostReply,
        Fault::Deadline,
        Fault::Header,
        Fault::Text,
        Fault::Tool,
        Fault::MissingEnd,
        Fault::TruncatedHttp,
    ] {
        for diagnostics in [false, true] {
            run(fault, diagnostics, Call::WithTools);
        }
    }
}

#[test]
fn a_text_decision_is_also_an_agent_turn() {
    run(Fault::Text, false, Call::TextDecision);
}

// Each connection delivers one readable edge. Once the edge has fired all
// remaining bytes are already available, even if a poll exhausts its budget.
#[test]
fn fragmented_responses_drain_without_another_interrupt() {
    use iface_tcp::{Interest, ReadyWake};
    #[derive(Default)]
    struct Gate {
        wakes: Mutex<Vec<ReadyWake>>,
        posts: Mutex<Vec<Vec<u8>>>,
    }
    struct Network(Arc<Gate>);
    struct Fragmented {
        peer: Endpoint,
        gate: Arc<Gate>,
        index: usize,
        response: Vec<u8>,
        offset: usize,
        armed: bool,
    }
    impl Tcp for Network {
        fn listen(&self, _: Endpoint, _: usize) -> Result<Box<dyn Listener>, TcpError> {
            unreachable!()
        }
        fn connect(&self, peer: Endpoint) -> Result<Box<dyn Connection>, TcpError> {
            let mut posts = self.0.posts.lock().unwrap();
            let index = posts.len();
            posts.push(Vec::new());
            let body = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{index}\"}},\"finish_reason\":\"stop\"}}]}}\n\n{END}"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            Ok(Box::new(Fragmented {
                peer,
                gate: self.0.clone(),
                index,
                response: response.into_bytes(),
                offset: 0,
                armed: false,
            }))
        }
    }
    impl Connection for Fragmented {
        fn peer(&self) -> Endpoint {
            self.peer
        }
        fn close(&mut self) -> Result<(), TcpError> {
            Ok(())
        }
        fn write(&mut self, bytes: &[u8]) -> Result<usize, TcpError> {
            self.gate.posts.lock().unwrap()[self.index].extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn read(&mut self, dst: &mut [u8]) -> Result<usize, TcpError> {
            if !self.armed {
                return Err(TcpError::Busy);
            }
            let len = (self.response.len() - self.offset)
                .min(dst.len())
                .min(if self.offset == 0 { 80 } else { 3 });
            dst[..len].copy_from_slice(&self.response[self.offset..self.offset + len]);
            self.offset += len;
            Ok(len)
        }
        fn notify_ready(&mut self, interest: Interest, wake: ReadyWake) -> bool {
            assert_eq!(interest, Interest::Read);
            if self.armed {
                wake();
            } else {
                self.armed = true;
                self.gate.wakes.lock().unwrap().push(wake);
            }
            true
        }
    }
    let sys = System::new();
    let gate = Arc::new(Gate::default());
    let sched = sys.with_clock(
        Arc::new(OpenAiProvider {
            encoded: Default::default(),
            client: Arc::new(TcpClient::new(
                Arc::new(Network(gate.clone())),
                HostLock::<IdleSockets>::default(),
            )),
            contexts: sys.contexts.clone(),
            target: "http://127.0.0.1/model".into(),
            headers: vec![],
            utc: None,
        }),
        Policy {
            in_flight: 128,
            ..Policy::default()
        },
        Arc::new(ManualClock::default()),
    );
    let requests: Vec<_> = (0..128)
        .map(|i| {
            let req = sys.request(1 + i);
            (
                req.caller.clone(),
                sched.submit_turn(req, SubmitOptions::default()).unwrap(),
            )
        })
        .collect();
    let drain = || {
        for _ in 0..5000 {
            if !sched.poll().unwrap() {
                return;
            }
        }
        panic!("pump kept polling an idle connection");
    };
    drain();
    let wakes = std::mem::take(&mut *gate.wakes.lock().unwrap());
    assert_eq!(wakes.len(), 128);
    let mut wakes = wakes.into_iter();
    for range in [0..64, 64..128] {
        for wake in wakes.by_ref().take(64) {
            wake();
        }
        drain();
        if range.start == 0 {
            for (caller, id) in &requests[64..] {
                assert!(sched.take_result(caller, id).is_none());
            }
        }
        for i in range {
            let (caller, id) = &requests[i];
            let result = sched
                .take_result(caller, id)
                .expect("stalled with readable data")
                .unwrap();
            assert!(
                matches!(result.as_slice(),[Chunk::Text(text),Chunk::Finished(_)] if text==&i.to_string())
            );
            assert!(sched.take_result(caller, id).is_none());
        }
    }
    let posts = gate.posts.lock().unwrap();
    assert_eq!(posts.len(), 128);
    assert!(posts.iter().all(|post| post.starts_with(b"POST ")
        && post.windows(5).filter(|w| *w == b"POST ").count() == 1));
}
