//! Isolated provider request. Only public stream/environment documentation and
//! the supplied workload description enter the model context.
use super::*;
use iface_context::{ContextView, Part};
use iface_model::{ModelIo, Request, Chunk};
use iface_platform::{BootConfig, BootFiles};

struct Probe {
    model: String,
    io: Arc<dyn ModelIo>,
    context: ContextView,
    pending: ThreadLock<Option<ObjectId>>,
    result: ThreadLock<Option<Json>>,
}

impl Harness for Probe {
    fn step(&self, input: Input) -> Result<Step, String> {
        let pending = self.pending.with(|id| id.clone());
        let result = match pending {
            None => match self.io.submit(Request {
                caller: input.caller,
                context: self.context.clone(),
                model: self.model.clone(),
                parameters: vec![("max_tokens".into(), Value::U64(12288))],
                tools: vec![],
            }) {
                Ok(id) => {
                    self.pending.with(|p| *p = Some(id.clone()));
                    return Ok(wait(id));
                }
                Err(e) => Err(e),
            },
            Some(id) => match self.io.take_result(&input.caller, &id) {
                Some(outcome) => outcome,
                None => return Ok(wait(id)),
            },
        };
        let row = match result {
            Err(e) => json!({"provider_error":format!("{e:?}")}),
            Ok(chunks) => {
                let mut source = String::new();
                let mut usage = Json::Null;
                for chunk in chunks {
                    match chunk {
                        Chunk::Text(text) => source.push_str(&text),
                        Chunk::Finished(u) => {
                            usage = json!({"input":u.input_tokens,"output":u.output_tokens})
                        }
                        _ => {}
                    }
                }
                json!({"answer":source,"usage":usage})
            }
        };
        self.result.with(|slot| *slot = Some(row));
        Ok(Step {
            calls: vec![],
            continuation: Continuation::Finished,
        })
    }
}
fn wait(id: ObjectId) -> Step {
    Step {
        calls: vec![],
        continuation: Continuation::Wait(WaitCondition::Model(id)),
    }
}

fn reference(s: &Scene, env: &ObjectId) -> String {
    let mut rows = Vec::new();
    for info in s.env.interface_bindings(env).unwrap() {
        let name = info.binding.name;
        if !(name.starts_with("stream.") || name.starts_with("env.")) {
            continue;
        }
        let BindingTarget::Interface(interface) = info.binding.target else {
            continue;
        };
        let doc = info.doc.expect("documented tool");
        let params: Vec<_> = interface
            .signature
            .parameters
            .iter()
            .zip(doc.parameters)
            .map(|(p, d)| json!([p.name, p.kind, d]))
            .collect();
        rows.push(json!([
            name,
            params,
            interface.signature.returns,
            doc.description
        ]));
    }
    format!(
        "工具说明（名称、参数、返回类型、说明）\n{}\n\n{}",
        Json::Array(rows),
        stream::isa_reference()
    )
}

pub fn run(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-model-probe", r);
    let config = service::<dyn BootConfig>(r);
    let Some(model) = config
        .get("MODEL_NAME")
        .filter(|_| config.get("MODEL_BASE_URL").is_some())
    else {
        s.line("probe-result {\"provider_error\":\"missing provider configuration\"}");
        return;
    };
    let files = service::<dyn BootFiles>(r);
    let prompt = core::str::from_utf8(files.get("prompt.txt").expect("workload prompt")).unwrap();
    let env = s.env.create().unwrap();
    let context = s.contexts.create(SegmentKind::System).unwrap();
    s.contexts
        .append(&context, Part::Text(reference(&s, &env)))
        .unwrap();
    s.contexts.seal(&context, SegmentKind::User).unwrap();
    s.contexts
        .append(&context, Part::Text(prompt.into()))
        .unwrap();
    s.contexts.seal(&context, SegmentKind::Model).unwrap();
    let h = Arc::new(Probe {
        model: model.into(),
        io: service(r),
        context: s.contexts.view(&context, &[0, 1]).unwrap(),
        pending: ThreadLock::new(None),
        result: ThreadLock::new(None),
    });
    let agent = s.harness_agent("stream.probe.request", &env, h.clone());
    s.runtime.send(&agent, &agent, None, Value::Unit).unwrap();
    let activity = s.runtime.wake_one().unwrap().expect("probe request");
    let deadline = s.clock.now_ns().saturating_add(200_000_000_000);
    loop {
        if s.activities.ready_queue().contains(&activity) {
            s.next(&activity);
            s.runtime.run_step(&activity).unwrap();
        }
        if let Some(row) = h.result.with(Option::take) {
            s.line(&format!("probe-result {row}"));
            break;
        }
        if s.clock.now_ns() >= deadline {
            if let Some(id) = h.pending.with(Option::take) {
                let _ = h.io.cancel(&id);
            }
            s.line("probe-result {\"provider_error\":\"deadline\"}");
            break;
        }
        #[cfg(target_os = "none")]
        agent_base::carriers::yield_now();
    }
}
