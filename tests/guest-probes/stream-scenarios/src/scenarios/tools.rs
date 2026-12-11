use super::{Scene, Service, attr};
use agent_assembly::Registry;
use agent_base::sync::ThreadLock;
use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use iface_event::{Delivery, Event, ObjectScope};
use iface_kernel::{CallContext, Value};
use iface_object::ObjectId;
use iface_platform::Locked;
use serde_json::{Value as Json, json};
use stream::Progress;

const CALLER: &str = ".entry main
.interface double (u64) -> (u64)
.exit done
main:
    mov r9,1
    mov r11,[result+0]
    add r11,r9
    mov [result+0],r11
    mov r8,21
    call double (r8) -> (r10)
    mov [result+8],r10
    exit done";
const DOUBLE: &str = ".entry double\ndouble:\n    add r8,r8\n    ret";

fn object(value: Value) -> ObjectId {
    let Value::Object(id) = value else {
        panic!("expected object result")
    };
    id
}
fn one(values: Vec<Value>) -> Value {
    let [v]: [Value; 1] = values.try_into().expect("single tool result");
    v
}

/// The controller uses just the named Value ABI. Its subscriptions, wakeups,
/// dispatch and the independent measurement consumer belong to the test rig.
#[derive(Clone)]
struct Tools(Arc<ThreadLock<Vec<(String, ObjectId, ObjectId)>>>);
impl Tools {
    fn call(&self, s: &Scene, ctx: &CallContext, name: &str, args: Vec<Value>) -> Vec<Value> {
        s.line(&format!(
            "stream-tools call {name} agent={} activity={} args={args:?}",
            ctx.agent.to_string(),
            ctx.activity.to_string()
        ));
        self.0
            .with(|log| log.push((name.into(), ctx.agent.clone(), ctx.activity.clone())));
        s.call(ctx, name, args)
    }
    fn one(&self, s: &Scene, ctx: &CallContext, name: &str, args: Vec<Value>) -> Value {
        one(self.call(s, ctx, name, args))
    }
    fn compare_measurements(&self, s: &Scene) {
        let mut expected = self.0.with(core::mem::take);
        loop {
            let batch = s.measurements.drain(0, 128);
            assert_eq!(batch.lost, 0);
            let more = batch.records.len() == 128;
            for r in batch.records {
                let Some(name) = r.kind.strip_prefix("kernel.call.") else {
                    continue;
                };
                let (Some(agent), Some(activity)) = (r.object, r.activity) else {
                    panic!("missing call attribution")
                };
                if let Some(i) = expected
                    .iter()
                    .position(|(n, a, t)| n == name && a == &agent && t == &activity)
                {
                    expected.remove(i);
                    s.line(&format!(
                        "stream-tools measure name={name} agent={} activity={} elapsed_ns={}",
                        agent.to_string(),
                        activity.to_string(),
                        r.value
                    ));
                }
            }
            if !more {
                break;
            }
        }
        assert!(expected.is_empty(), "missing measured calls {expected:?}");
    }
}

fn event_summary(s: &Scene, event: &Event) -> Value {
    let value = attr(event, "summary");
    let Value::Text(text) = value else {
        panic!("summary must be text")
    };
    s.line(&format!("stream-tools summary {} {text}", event.kind));
    value.clone()
}

pub fn stream_tools(r: &Registry) {
    use Value::{Bytes, Object, Text, U64};
    let (s, _claims) = Scene::manual("stream-tools", r);
    let tools = Tools(Arc::new(ThreadLock::new(vec![])));
    let boot = CallContext {
        agent: s.id("boot"),
        activity: s.id("boot"),
    };
    let home = object(tools.one(&s, &boot, "env.create", vec![]));
    let agent = s.controller("stream.tools.controller", &home);

    let t = tools.clone();
    let work = s.act(&agent, None, move |s, ctx| {
        object(t.one(s, ctx, "env.create", vec![]))
    });
    let env = Object(work.clone());
    let t = tools.clone();
    let (flow, continuation, activity) = s.act(&agent, None, move |s, ctx| {
        let Text(list) = t.one(s, ctx, "env.list", vec![env.clone()]) else {
            panic!("binding table")
        };
        let rows: Vec<Json> = serde_json::from_str(&list).unwrap();
        assert!(rows.iter().any(|row| {
            row["name"] == "stream.edit"
                && row["signature"]["description"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
        }));
        let flow = object(t.one(s, ctx, "stream.create", vec![Bytes(vec![]), env.clone()]));
        let continuation = t.one(
            s,
            ctx,
            "stream.submit",
            vec![env.clone(), Text(CALLER.into())],
        );
        t.call(
            s,
            ctx,
            "env.bind",
            vec![
                env.clone(),
                Text("result".into()),
                Text(json!({"kind":"new_region","length":16}).to_string()),
            ],
        );
        let activity = object(t.one(s, ctx, "stream.start", vec![Object(flow.clone()), env]));
        (flow, continuation, activity)
    });
    s.subscribe(
        &agent.agent,
        ObjectScope::Source(flow.clone()),
        "stream.code_missing",
    );
    // env.create has already installed the controller's wake subscription.
    s.subscribe_delivery(
        &agent.agent,
        ObjectScope::Source(work.clone()),
        "environment.missing",
        Delivery::Inbox,
    );
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let missing = s.take_event(&agent.agent, "stream.code_missing");
    let summary = event_summary(&s, &missing);
    let from = attr(&missing, "fragment").clone();
    let exit = attr(&missing, "exit").clone();
    let a = Object(activity.clone());
    let t = tools.clone();
    s.act(&agent, Some(&missing.id), move |s, ctx| {
        assert_eq!(t.one(s, ctx, "stream.describe", vec![a]), summary);
        t.call(
            s,
            ctx,
            "stream.edit",
            vec![
                Object(flow.clone()),
                from,
                exit,
                Text("append".into()),
                continuation.clone(),
            ],
        );
        t.call(
            s,
            ctx,
            "stream.edit",
            vec![
                Object(flow),
                continuation,
                U64(0),
                Text("disconnect".into()),
                Bytes(vec![1]),
            ],
        );
    });
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Waiting);
    let missing = s.take_event(&agent.agent, "environment.missing");
    assert_eq!(attr(&missing, "name"), &Text("double".into()));
    assert_eq!(attr(&missing, "argument.0"), &U64(21));
    let summary = event_summary(&s, &missing);
    let a = Object(activity.clone());
    let env = Object(work.clone());
    let t = tools.clone();
    s.act(&agent,Some(&missing.id),move |s,ctx| {
        assert_eq!(t.one(s,ctx,"stream.describe",vec![a]),summary);
        let local=object(t.one(s,ctx,"env.create",vec![]));
        let hash=t.one(s,ctx,"stream.submit",vec![Object(local.clone()),Text(DOUBLE.into())]);
        let child=object(t.one(s,ctx,"stream.create",vec![hash.clone(),Object(local.clone())]));
        let Bytes(entry)=hash else {panic!("fragment hash")};
        let target=json!({"kind":"stream","flow":child.to_string(),"entry":entry,"environment":local.to_string(),
            "signature":{"description":"返回输入的双倍","parameters":[{"name":"n","kind":"u64","description":"输入整数"}],"returns":["u64"]}});
        t.call(s,ctx,"env.bind",vec![env,Text("double".into()),Text(target.to_string())]);
    });
    s.next(&activity);
    assert_eq!(s.scheduled(&activity, Service::drive), Progress::Ended);
    let t = tools.clone();
    s.act(&agent, None, move |s, ctx| {
        let Bytes(bytes) = t.one(
            s,
            ctx,
            "env.region.read",
            vec![Object(work), Text("result".into()), U64(0), U64(16)],
        ) else {
            panic!("result bytes")
        };
        let calls = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let answer = u64::from_le_bytes(bytes[8..].try_into().unwrap());
        assert_eq!((calls, answer), (1, 42));
        s.line(&format!(
            "stream-tools result prefix_executions={calls} answer={answer}"
        ));
    });
    tools.compare_measurements(&s);
    s.line("stream-tools: ok");
}
