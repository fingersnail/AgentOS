use super::{fixtures::Fixture, *};
use alloc::{string::ToString, sync::Arc};
use iface_environment::{Builtins, Environments};
use iface_event::Events;
use iface_kernel::{Call, CallContext, CallError, CallOutcome};
use serde_json::{Value as Json, json};

struct Caller {
    catalog: Arc<dyn Builtins>,
    ctx: CallContext,
}
impl Caller {
    fn new(f: &Fixture) -> Self {
        f.env.register_tools().unwrap();
        Self {
            catalog: f.env.builtins(),
            ctx: CallContext {
                agent: id("agent", 91),
                activity: id("activity", 27),
            },
        }
    }
    fn invoke(&self, name: &str, arguments: Vec<Value>) -> Result<Vec<Value>, CallError> {
        let CallOutcome::Returned(values) = self.catalog.invoke(
            &self.ctx,
            Call {
                name: name.into(),
                arguments,
            },
        )?
        else {
            panic!("management suspended")
        };
        Ok(values)
    }
    fn object(&self, name: &str, arguments: Vec<Value>) -> ObjectId {
        let [Value::Object(id)] = &self.invoke(name, arguments).unwrap()[..] else {
            panic!("object result")
        };
        id.clone()
    }
    fn json(&self, name: &str, arguments: Vec<Value>) -> Json {
        let [Value::Text(text)] = &self.invoke(name, arguments).unwrap()[..] else {
            panic!("JSON result")
        };
        serde_json::from_str(text).unwrap()
    }
    fn declare(&self, env: &ObjectId, name: &str, kind: &str) {
        self.invoke(
            "env.declare",
            vec![Value::Object(env.clone()), t(name), t(kind), t("")],
        )
        .unwrap();
    }
    fn bind(&self, env: &ObjectId, name: &str, target: Json) -> Result<Vec<Value>, CallError> {
        self.invoke(
            "env.bind",
            vec![
                Value::Object(env.clone()),
                t(name),
                Value::Text(target.to_string()),
            ],
        )
    }
    fn resolve(&self, env: &ObjectId, name: &str) -> Json {
        self.json("env.resolve", vec![Value::Object(env.clone()), t(name)])
    }
}
fn t(s: &str) -> Value {
    Value::Text(s.into())
}
#[test]
fn named_tools_list_bind_fork_and_access_live_regions() {
    use Value::{Bytes, Object, U64};
    let f = Fixture::new();
    let c = Caller::new(&f);
    let env = c.object("env.create", vec![]);
    assert_eq!(f.events.subscriptions(&c.ctx.agent).len(), 1);
    let e = Object(env.clone());
    let tools = c.json("env.list", vec![e.clone()]);
    for row in tools.as_array().unwrap() {
        let name = row["name"].as_str().unwrap();
        let doc = c.catalog.call_doc(name).unwrap();
        assert_eq!(row["signature"]["description"], doc.description);
        assert!(!doc.description.is_empty() && doc.parameters.iter().all(|s| !s.is_empty()));
    }
    c.declare(&env, "buf", "region");
    assert_eq!(c.resolve(&env, "buf")["open"], true);
    let object = c.object("env.region.create", vec![U64(24)]);
    c.bind(
        &env,
        "buf",
        json!({"kind":"region","object":object.to_string(),"offset":8,"length":16}),
    )
    .unwrap();
    let read = |env: &ObjectId| {
        c.invoke(
            "env.region.read",
            vec![Object(env.clone()), t("buf"), U64(0), U64(2)],
        )
        .unwrap()
    };
    assert_eq!(read(&env), [Bytes(vec![0, 0])]);
    c.invoke(
        "env.region.write",
        vec![e.clone(), t("buf"), U64(0), Bytes(vec![4, 9])],
    )
    .unwrap();
    let shared = c.object("env.fork", vec![e.clone(), t("shared")]);
    let trial = c.object("env.fork", vec![e.clone(), t("trial")]);
    c.invoke(
        "env.region.write",
        vec![Object(trial.clone()), t("buf"), U64(1), Bytes(vec![7])],
    )
    .unwrap();
    assert_eq!(read(&shared), [Bytes(vec![4, 9])]);
    assert_eq!(read(&trial), [Bytes(vec![4, 7])]);
    assert!(
        c.bind(
            &env,
            "buf",
            json!({"kind":"region","object":object.to_string(),"offset":20,"length":8})
        )
        .is_err()
    );
    c.bind(&env, "buf", json!({"kind":"new_region","length":2}))
        .unwrap();
    assert_eq!(read(&env), [Bytes(vec![0, 0])]);
    f.env.boundary(&env).unwrap();
    assert_eq!(read(&env), [Bytes(vec![0, 0])]);
    c.invoke("env.unbind", vec![e.clone(), t("buf")]).unwrap();
    assert!(c.invoke("env.resolve", vec![e.clone(), t("buf")]).is_err());
    f.env.boundary(&env).unwrap();
    assert!(c.invoke("env.resolve", vec![e, t("buf")]).is_err());
    c.invoke("env.destroy", vec![Object(trial.clone())])
        .unwrap();
    assert!(f.env.list(&trial).is_err());
}

#[test]
fn documented_targets_follow_the_binding_across_edits_aliases_and_saved_versions() {
    use Value::{Object, U64};
    let f = Fixture::new();
    let c = Caller::new(&f);
    let env = c.object("env.create", vec![]);
    let e = Object(env.clone());
    c.declare(&env, "compute", "interface");
    let sig = json!({"parameters":[{"name":"n","kind":"u64","description":"输入整数"}],"returns":["u64"],"description":"计算双倍"});
    let entry = [0u8; 32];
    c.bind(&env,"compute",json!({"kind":"stream","flow":f.object("stream-flow",0).to_string(),"entry":entry,"environment":env.to_string(),"signature":sig})).unwrap();
    assert_eq!(c.resolve(&env, "compute")["signature"], sig);
    let [U64(version)] = c.invoke("env.save", vec![e.clone()]).unwrap()[..] else {
        panic!("version")
    };
    let restored = c.object("env.restore", vec![e.clone(), U64(version)]);
    for _ in 0..2 {
        assert!(c.invoke("env.release_save", vec![e.clone(), U64(version)]).unwrap().is_empty());
    }
    assert_eq!(c.resolve(&restored, "compute")["signature"], sig);
    c.declare(&env, "alias", "interface");
    c.bind(
        &env,
        "alias",
        json!({"kind":"alias","environment":env.to_string(),"name":"compute"}),
    )
    .unwrap();
    c.bind(
        &env,
        "compute",
        json!({"kind":"agent","agent":f.object("agent",0).to_string(),"signature":{"description":"返回状态"}}),
    )
    .unwrap();
    assert_eq!(c.resolve(&env, "compute")["signature"]["description"], "返回状态");
    f.env.boundary(&env).unwrap();
    let agent = c.resolve(&env, "compute");
    assert_eq!(agent["implementor"]["kind"], "agent");
    assert_eq!(agent["signature"]["description"], "返回状态");
    assert_eq!(c.resolve(&env, "alias")["signature"], sig);
    let before = f.objects.list(TRIAL_REGION_KIND).unwrap();
    assert!(
        c.bind(&env, "alias", json!({"kind":"new_region","length":3}))
            .is_err()
    );
    assert_eq!(f.objects.list(TRIAL_REGION_KIND).unwrap(), before);
}

#[test]
fn snapshot_rejects_obsolete_encoding() {
    let old = ObjectData {
        bytes: b"ENV\x01\x00\x01\x01\x00\x00\x00x\x00\x00".to_vec(),
        references: vec![],
    };
    assert_eq!(BindingSnapshot::decode(&old), Err(iface_object::ObjectError::InvalidData));
}

#[test]
fn management_region_reads_leave_immutable_volume_files_shared() {
    use iface_environment::ForkMode;
    use Value::{Bytes, Object, U64};

    let f = Fixture::new();
    let caller = Caller::new(&f);
    let parent = f.env.create().unwrap();
    let file = f.object(iface_environment::TOOL_VOLUME_FILE_KIND, 4);
    let slot = f.env.declare(&parent, "tool", TargetKind::Region, Some("/tool")).unwrap();
    f.env.bind(&parent, slot, region(&file, 0, 4)).unwrap();
    f.env.finish_tool_volume_mount(&parent).unwrap();
    let mut writes = 0;
    let mut bytes = 0;
    let initial_objects = f.objects.list(TRIAL_REGION_KIND).unwrap().len();
    let mut children = Vec::new();
    for _ in 0..16 {
        let env = f.env.fork(&parent, ForkMode::TrialCopyOnWrite).unwrap();
        let before = f.objects.current_version(&env).unwrap();
        let args = vec![Object(env.clone()), t("tool"), U64(1), U64(2)];
        assert_eq!(caller.invoke("env.region.read", args).unwrap(), [Bytes(vec![0, 0])]);
        let after = f.objects.current_version(&env).unwrap();
        writes += after - before;
        for version in before + 1..=after {
            bytes += f.objects.read(&env, Some(version)).unwrap().data.bytes.len();
        }
        children.push(env);
    }
    let objects = f.objects.list(TRIAL_REGION_KIND).unwrap().len() - initial_objects;
    std::println!("region_read sessions=16 private_objects={objects} environment_revisions={writes} saved_body_bytes={bytes}");
    assert_eq!((objects, writes, bytes), (0, 0, 0));
    let env = &children[0];
    caller.invoke("env.region.write", vec![Object(env.clone()), t("tool"), U64(0), Bytes(vec![7])]).unwrap();
    for (target, expected) in [(env, 7), (&children[1], 0), (&parent, 0)] {
        let args = vec![Object(target.clone()), t("tool"), U64(0), U64(1)];
        assert_eq!(caller.invoke("env.region.read", args).unwrap(), [Bytes(vec![expected])]);
    }
}
