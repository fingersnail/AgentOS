//! Inject faults under the real HTTP encoder, SSE provider and model queue.
use super::*;
use iface_tcp::{Connection, Endpoint, Listener, Tcp, TcpError};

#[derive(Clone, Copy, Debug)]
enum Fault {
    Dial,
    Prefix,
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
        let response = match fault {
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
        let n = dst.len().min(self.response.len() - self.offset);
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
    let reconnect = matches!(fault, Fault::Dial | Fault::Prefix | Fault::RateLimit);
    assert_eq!(retries.len(), usize::from(reconnect), "{fault:?}");
    assert_eq!(attempts.len(), 1 + retries.len());
    if reconnect {
        assert!(attempts[1].starts_with(&attempts[0]));
        assert!(
            retries[0]
                .attributes
                .iter()
                .any(|a| a.name == "request_sent" && a.value == Value::Bool(rejected == 1))
        );
    }
    let parts = sys.parts(&req.context.context, 2);
    if reconnect || matches!(fault, Fault::Late) {
        assert!(matches!(
            result.unwrap().as_slice(),
            [Chunk::Tool { .. }, Chunk::Finished(_)]
        ));
        assert_eq!(parts.len(), 1);
    } else {
        assert!(parts.is_empty());
        let failed = events.iter().find(|e| e.kind == MODEL_FAILED).unwrap();
        if matches!(fault, Fault::Rejected) {
            assert_eq!(result, Err(ModelError::RequestRejected { status: 409 }));
            assert_eq!(field(failed, "http_status"), 409);
        } else {
            assert_eq!(result, Err(ModelError::OutcomeUnknown));
        }
        let reason = match fault {
            Fault::Rejected => "request_rejected",
            Fault::LostReply => "timeout",
            Fault::Deadline => "deadline",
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
fn rejected_requests_report_status_once_without_publishing_a_model_answer() {
    for call in [Call::WithTools, Call::TextDecision] {
        run(Fault::Rejected, false, call);
    }
}

#[test]
fn reconnect_only_for_incomplete_uploads_or_explicit_rejection() {
    for fault in [Fault::Dial, Fault::Prefix, Fault::RateLimit, Fault::Late] {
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
