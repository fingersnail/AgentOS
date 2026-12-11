//! Isolate CPU spent in the model scheduler, request encoding and SSE/usage
//! decoding from the TCP stack, disk barriers and the provider's idle time.
//! The QEMU companion measures those services end to end with the same deltas.
use super::*;
use iface_context::{ContextView, OpenSegment};
use iface_http::{Error, HttpClient, ResponseHead, ResponsePart, ResponseStream};
use iface_object::{ContentHash, ObjectError};
use std::collections::{BTreeMap, VecDeque};

struct Sink;
impl Contexts for Sink {
    fn begin_output(&self, _: &ObjectId, _: &ObjectId) -> Result<(), ObjectError> {
        Ok(())
    }
    fn append_output(&self, _: &ObjectId, _: &ObjectId, _: Part) -> Result<(), ObjectError> {
        Ok(())
    }
    fn commit_output(&self, _: &ObjectId, _: &ObjectId) -> Result<(), ObjectError> {
        Ok(())
    }
    fn create(&self, _: SegmentKind) -> Result<ObjectId, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn append(&self, _: &ObjectId, _: Part) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn seal(&self, _: &ObjectId, _: SegmentKind) -> Result<ContentHash, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn fork(&self, _: &ObjectId) -> Result<ObjectId, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn view(&self, _: &ObjectId, _: &[usize]) -> Result<ContextView, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn resolve(&self, _: ContentHash) -> Result<OpenSegment, ObjectError> {
        Err(ObjectError::Unsupported)
    }
    fn compress(
        &self,
        _: &ObjectId,
        _: usize,
        _: usize,
        _: OpenSegment,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::Unsupported)
    }
}

struct Frames(Arc<Vec<ResponsePart>>);
struct Reply(Arc<Vec<ResponsePart>>, usize, Option<Vec<u8>>);
impl ResponseStream for Reply {
    fn poll(&mut self) -> Result<Option<ResponsePart>, Error> {
        let next = if self.1 == 1 {
            self.2.take().map(ResponsePart::Body)
        } else {
            self.0.get(self.1).cloned()
        };
        self.1 += 1;
        Ok(next)
    }
}
impl HttpClient for Frames {
    fn start(
        &self,
        req: iface_http::Request,
        _: iface_http::ExchangeOptions,
    ) -> Result<Box<dyn ResponseStream>, Error> {
        let body: Json = serde_json::from_slice(&req.body).unwrap();
        let owner = body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .strip_prefix("model-load ")
            .unwrap();
        let frame = format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"content":owner}}]})
        );
        Ok(Box::new(Reply(self.0.clone(), 0, Some(frame.into_bytes()))))
    }
}

fn frames() -> Frames {
    let mut parts = vec![ResponsePart::Head(ResponseHead {
        status: 200,
        headers: vec![("Content-Type".into(), b"text/event-stream".to_vec())],
    })];
    for _ in 0..24 {
        parts.push(ResponsePart::Body(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\".\"}}]}\n\n".to_vec(),
        ));
    }
    parts.push(ResponsePart::Body(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":24}}\n\ndata: [DONE]\n\n".to_vec()));
    parts.push(ResponsePart::End);
    Frames(Arc::new(parts))
}

static DONE: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());
fn tap(kind: &'static str, id: u64, _: u64) {
    if matches!(kind, "model.completed" | "model.failed") {
        DONE.lock().unwrap().push_back(id);
    }
}
fn thread_cpu() -> u64 {
    std::thread::yield_now();
    fs::read_to_string("/proc/thread-self/schedstat")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
#[ignore = "explicit Linux CPU benchmark, use --release --ignored --nocapture"]
fn model_component_cpu() {
    let sys = System::new();
    let ctx = Arc::new(Sink);
    let provider = Arc::new(OpenAiProvider {
        encoded: Default::default(),
        client: Arc::new(frames()),
        contexts: ctx.clone(),
        target: "http://127.0.0.1/v1/chat/completions".into(),
        headers: vec![],
        utc: None,
    });
    for n in [1usize, 32, 256, 1024, 10000] {
        let repetitions = if n == 1 { 64 } else { 1 };
        let mut cpu = 0;
        let mut admitted = 0;
        for _ in 0..repetitions {
            let sched = Scheduler::observed(
                Services {
                    activities: sys.activities.clone(),
                    contexts: ctx.clone(),
                    provider: provider.clone(),
                    clock: sys.p.clone(),
                    entropy: sys.p.clone(),
                    events: sys.events.clone(),
                    candidates: Arc::new(|_| {}),
                    measurements: None,
                    current_cpu: || 0,
                },
                Policy::default(),
                HostLock::default(),
                Some(tap),
            );
            let requests = (0..n)
                .map(|i| Request {
                    caller: CallContext {
                        agent: id("agent", i as u128),
                        activity: id("activity", i as u128),
                    },
                    context: ContextView {
                        context: id("context", i as u128),
                        segments: vec![Segment::Open(OpenSegment {
                            kind: SegmentKind::User,
                            parts: vec![Part::Text(format!("model-load {i}"))],
                        })],
                    },
                    model: "load-script".into(),
                    parameters: vec![],
                    tools: vec![],
                })
                .collect::<Vec<_>>();
            let start = thread_cpu();
            let mut pending = BTreeMap::new();
            for req in requests {
                let caller = req.caller.clone();
                match sched.submit(req) {
                    Ok(key) => {
                        pending.insert(key.random as u64, (caller, key));
                    }
                    Err(ModelError::QueueFull) => {}
                    Err(e) => panic!("admission {e:?}"),
                }
            }
            admitted += pending.len();
            while !pending.is_empty() {
                sched.poll().unwrap();
                if let Some(key) = DONE.lock().unwrap().pop_front() {
                    let (caller, id) = pending.remove(&key).unwrap();
                    let chunks = sched.take_result(&caller, &id).unwrap().unwrap();
                    assert!(
                        matches!(&chunks[0], iface_model::Chunk::Text(value) if value == &caller.agent.random.to_string())
                    );
                    assert_eq!(chunks.len(), 25);
                    assert_eq!(sched.usage(&caller.agent).output_tokens, 24);
                    assert!(sched.take_result(&caller, &id).is_none());
                    assert!(
                        matches!(chunks.last(),Some(iface_model::Chunk::Finished(u)) if u.output_tokens==24)
                    );
                }
            }
            cpu += thread_cpu() - start;
        }
        println!(
            "model-cpu {}",
            json!({"n":n,"admitted":admitted/repetitions,"repetitions":repetitions,
            "cpu_ns":cpu,"cpu_ns_per_completed":cpu/admitted as u64})
        );
    }
}
