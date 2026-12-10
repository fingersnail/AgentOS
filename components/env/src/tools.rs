use crate::{EnvironmentComponent, EnvironmentState, TRIAL_REGION_KIND, region};
use alloc::{
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use iface_environment::{
    BindingInfo, CallDoc, CallSpec, EnvironmentError, Environments, ForkMode, Implementor,
    Interface, Parameter, Region, Signature, Target, TargetKind, ValueType,
};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::{ContentHash, ObjectData, ObjectId, ObjectVersion, Objects};
use iface_platform::Locked;
use serde::Deserialize;
use serde_json::{Value as Json, json};

type Param = (&'static str, ValueType, &'static str);
const ENV: Param = ("environment", ValueType::Object, "要管理的环境对象 ID");
const NAME: Param = ("name", ValueType::Text, "绑定表中的名字，区分大小写");
const LENGTH: Param = ("length", ValueType::U64, "字节数");
const OFFSET: Param = ("offset", ValueType::U64, "相对绑定区域起点的字节偏移");
use ValueType::{Bytes, Object, Text, U64};
const CALLS: &[CallSpec] = &[
    CallSpec {
        name: "env.create",
        parameters: &[],
        returns: &[Object],
        description: "创建含已登记内置工具的环境，返回环境 ID。调用 Agent 默认接收环境缺失事件。存储或订阅失败时返回错误。",
    },
    CallSpec {
        name: "env.list",
        parameters: &[ENV],
        returns: &[Text],
        description: "返回按槽号排列的 JSON 绑定数组，含名字、类别、开放状态、路径、签名和工具说明。未知环境报 Unknown。",
    },
    CallSpec {
        name: "env.declare",
        parameters: &[
            ENV,
            NAME,
            ("kind", Text, "region 或 interface"),
            ("path", Text, "文件视图绝对路径，空串表示无路径"),
        ],
        returns: &[U64],
        description: "声明开放名字或复用同类别已有槽，返回槽号。名称类别冲突报 TypeMismatch，路径冲突报 InvalidPath。",
    },
    CallSpec {
        name: "env.resolve",
        parameters: &[ENV, NAME],
        returns: &[Text],
        description: "返回一个绑定的 JSON 对象，格式同 env.list 的一项。找不到名字报 Unknown。open 为 true 的项等待填补。",
    },
    CallSpec {
        name: "env.bind",
        parameters: &[
            ENV,
            NAME,
            (
                "target",
                Text,
                r#"含一个 JSON 对象的字符串，kind 为 region（object、offset、length）、new_region（length）、alias（environment、name）、stream（flow、entry、environment）或 agent（agent）。entry 为 32 字节数组。stream/agent 可附 signature，例如 {"parameters":[{"name":"n","kind":"u64","description":"输入"}],"returns":["u64"],"description":"返回双倍"}。对象写作 类型_32位十六进制。"#,
            ),
        ],
        returns: &[],
        description: "填补或改绑已声明的名字。alias 复用源环境中已绑定名字的当前目标。成功返回空，开放项立即唤醒等待者，改绑立即更新环境表，运行中的片段在自己的下一边界看到修改。未知名字须先 env.declare，类别错误、无效 JSON 或区域越界会失败。",
    },
    CallSpec {
        name: "env.unbind",
        parameters: &[ENV, NAME],
        returns: &[],
        description: "从环境表移除已声明的名字及路径。运行中的片段保留入口时的绑定至下一边界。返回空；找不到名字报 Unknown。",
    },
    CallSpec {
        name: "env.region.create",
        parameters: &[LENGTH],
        returns: &[Object],
        description: "创建指定字节数的全零区域并返回对象 ID，可用 env.bind 的 region 目标绑定它。空间不足报 Exhausted。",
    },
    CallSpec {
        name: "env.region.read",
        parameters: &[ENV, NAME, OFFSET, LENGTH],
        returns: &[Bytes],
        description: "按偏移读取 length 个字节并返回字节数组。用 env.list 的 path 或名字识别文件，name 参数传绑定名。开放项、种类错误或越界会失败。",
    },
    CallSpec {
        name: "env.region.write",
        parameters: &[ENV, NAME, OFFSET, ("data", Bytes, "要写入的字节")],
        returns: &[],
        description: "写入已绑定区域，成功返回空。试运行写入私有副本，开放项或越界会失败。",
    },
    CallSpec {
        name: "env.fork",
        parameters: &[ENV, ("mode", Text, "shared 共享区域，trial 写时复制")],
        returns: &[Object],
        description: "以已生效绑定派生独立环境，返回子环境 ID，调用 Agent 接收子环境缺失事件。模式错误或无法固定区域版本时失败。",
    },
    CallSpec {
        name: "env.save",
        parameters: &[ENV],
        returns: &[U64],
        description: "保存已生效的绑定及接口说明，返回版本号。需要保留该版本期间可反复恢复，用完后调用 env.release_save。未知环境或存储错误时失败。",
    },
    CallSpec {
        name: "env.restore",
        parameters: &[ENV, ("version", U64, "env.save 返回的版本号")],
        returns: &[Object],
        description: "从保存版本创建独立环境，返回新环境 ID。版本或环境不存在时失败。",
    },
    CallSpec {
        name: "env.release_save",
        parameters: &[ENV, ("version", U64, "env.save 返回的版本号")],
        returns: &[],
        description: "释放此环境对保存版本的持有，允许回收旧版本。已恢复的环境独立可用。重复释放成功，未知环境失败。",
    },
    CallSpec {
        name: "env.destroy",
        parameters: &[ENV],
        returns: &[],
        description: "销毁环境和它持有的试运行私有区域，释放默认订阅。成功返回空，未知环境报 Unknown。",
    },
];

fn failed(e: impl core::fmt::Debug) -> CallError {
    CallError::Failed(format!("{e:?}"))
}

fn object_id(s: &str) -> Result<ObjectId, CallError> {
    ObjectId::parse(s).ok_or(CallError::InvalidArguments)
}

fn kind_name(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Region => "region",
        TargetKind::Interface => "interface",
    }
}

fn binding_json(info: BindingInfo) -> Json {
    let b = info.binding;
    let mut row = target_json(&b.target, info.doc.as_ref());
    row["slot"] = b.slot.into();
    row["name"] = b.name.into();
    row["path"] = json!(b.path);
    row
}

pub(crate) fn target_json(target: &Target, doc: Option<&CallDoc>) -> Json {
    let mut row = json!({"open":false});
    match target {
        Target::Open(kind) => {
            row["open"] = true.into();
            row["kind"] = kind_name(*kind).into();
        }
        Target::Region(r) => {
            row["kind"] = "region".into();
            row["region"] =
                json!({"object":r.object.to_string(),"offset":r.offset,"length":r.length});
        }
        Target::Interface(i) => {
            row["kind"] = "interface".into();
            let parameters: Vec<_> = i.signature.parameters.iter().enumerate().map(|(n,p)| json!({
                "name":p.name, "kind":p.kind, "description":doc.and_then(|d|d.parameters.get(n)).map_or("", String::as_str)
            })).collect();
            row["signature"] = json!({"description":doc.map_or("",|d|d.description.as_str()),"parameters":parameters, "returns":i.signature.returns});
            row["implementor"] = match &i.implementor {
                Implementor::Kernel { name } => json!({"kind":"kernel","name":name}),
                Implementor::Stream {
                    flow,
                    entry,
                    environment,
                } => {
                    json!({"kind":"stream","flow":flow.to_string(),"entry":entry.0,"environment":environment.to_string()})
                }
                Implementor::Agent(id) => json!({"kind":"agent","agent":id.to_string()}),
                Implementor::Device(id) => json!({"kind":"device","device":id.to_string()}),
            };
        }
    }
    row
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputParameter {
    name: String,
    kind: ValueType,
    #[serde(default)]
    description: String,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InputSignature {
    parameters: Vec<InputParameter>,
    returns: Vec<ValueType>,
    description: String,
}
impl InputSignature {
    fn interface(self, implementor: Implementor) -> Result<(Target, Option<CallDoc>), CallError> {
        let mut params = Vec::new();
        let mut descriptions = Vec::new();
        for p in self.parameters {
            if p.name.is_empty()
                || params
                    .iter()
                    .any(|previous: &Parameter| previous.name == p.name)
            {
                return Err(CallError::InvalidArguments);
            }
            params.push(Parameter::new(p.name, p.kind));
            descriptions.push(p.description);
        }
        Ok((
            Target::Interface(Interface {
                signature: Signature::new(params, self.returns),
                implementor,
            }),
            Some(CallDoc {
                description: self.description,
                parameters: descriptions,
            }),
        ))
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum BindTarget {
    Region {
        object: String,
        offset: u64,
        length: u64,
    },
    NewRegion {
        length: u64,
    },
    Alias {
        environment: String,
        name: String,
    },
    Stream {
        flow: String,
        entry: [u8; 32],
        environment: String,
        #[serde(default)]
        signature: InputSignature,
    },
    Agent {
        agent: String,
        #[serde(default)]
        signature: InputSignature,
    },
}

fn zero_bytes(n: u64) -> Result<Vec<u8>, EnvironmentError> {
    let n = usize::try_from(n).map_err(|_| EnvironmentError::Exhausted)?;
    let mut v = Vec::new();
    v.try_reserve_exact(n)
        .map_err(|_| EnvironmentError::OutOfMemory)?;
    v.resize(n, 0);
    Ok(v)
}

fn create_region(objects: &dyn Objects, length: u64) -> Result<ObjectId, CallError> {
    let data = ObjectData {
        bytes: zero_bytes(length).map_err(failed)?,
        references: vec![],
    };
    Ok(objects.create(TRIAL_REGION_KIND, data).map_err(failed)?.id)
}

struct Management<L>(Weak<EnvironmentComponent<L>>);

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> EnvironmentComponent<L> {
    pub fn register_tools(self: &Arc<Self>) -> Result<(), EnvironmentError> {
        let catalog = self.builtins();
        let handler = Arc::new(Management(Arc::downgrade(self)));
        for spec in CALLS {
            spec.register(catalog.as_ref(), handler.clone())?;
        }
        Ok(())
    }

    fn bind_tool_target(
        &self,
        env: &ObjectId,
        name: &str,
        spec: BindTarget,
    ) -> Result<(), CallError> {
        let slot = self.find(env, name).map_err(failed)?;
        let objects = self.services.objects.as_ref();
        let (target, doc) = match spec {
            BindTarget::Region {
                object,
                offset,
                length,
            } => {
                let r = Region {
                    object: object_id(&object)?,
                    offset,
                    length,
                };
                region::read_region(objects, &r, length, &mut []).map_err(failed)?;
                (Target::Region(r), None)
            }
            BindTarget::NewRegion { length } => {
                let object = create_region(objects, length)?;
                let target = Target::Region(Region {
                    object: object.clone(),
                    offset: 0,
                    length,
                });
                if let Err(e) = self.bind(env, slot, target) {
                    objects.delete(&object).map_err(failed)?;
                    return Err(failed(e));
                }
                return Ok(());
            }
            BindTarget::Alias { environment, name } => {
                let source = object_id(&environment)?;
                let binding = self
                    .describe_binding(&source, self.find(&source, &name).map_err(failed)?)
                    .map_err(failed)?;
                if matches!(binding.binding.target, Target::Open(_)) {
                    return Err(failed(EnvironmentError::Unknown));
                }
                (binding.binding.target, binding.doc)
            }
            BindTarget::Stream {
                flow,
                entry,
                environment,
                signature,
            } => signature.interface(Implementor::Stream {
                flow: object_id(&flow)?,
                entry: ContentHash(entry),
                environment: object_id(&environment)?,
            })?,
            BindTarget::Agent { agent, signature } => {
                signature.interface(Implementor::Agent(object_id(&agent)?))?
            }
        };
        self.bind_documented(env, slot, target, doc).map_err(failed)
    }
}

impl<L: Locked<EnvironmentState> + Send + Sync + 'static> KernelInterface for Management<L> {
    fn invoke(&self, ctx: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        use Value::*;
        let env = self.0.upgrade().ok_or(CallError::UnknownInterface)?;
        let values = match (call.name.as_str(), call.arguments.as_slice()) {
            ("env.create", []) => vec![Object(env.create_for(&ctx.agent).map_err(failed)?)],
            ("env.list", [Object(e)]) => {
                let rows = env
                    .list(e)
                    .map_err(failed)?
                    .into_iter()
                    .map(binding_json)
                    .collect();
                vec![Text(Json::Array(rows).to_string())]
            }
            ("env.declare", [Object(e), Text(name), Text(kind), Text(path)]) => {
                let kind = match kind.as_str() {
                    "region" => TargetKind::Region,
                    "interface" => TargetKind::Interface,
                    _ => return Err(CallError::InvalidArguments),
                };
                if name.is_empty() {
                    return Err(CallError::InvalidArguments);
                }
                vec![U64(env
                    .declare(e, name, kind, (!path.is_empty()).then_some(path.as_str()))
                    .map_err(failed)?
                    .into())]
            }
            ("env.resolve", [Object(e), Text(name)]) => {
                let b = env
                    .describe_binding(e, env.find(e, name).map_err(failed)?)
                    .map_err(failed)?;
                vec![Text(binding_json(b).to_string())]
            }
            ("env.bind", [Object(e), Text(name), Text(target)]) => {
                let target = serde_json::from_str(target)
                    .map_err(|e| CallError::Failed(format!("无效绑定目标，{e}")))?;
                env.bind_tool_target(e, name, target)?;
                vec![]
            }
            ("env.unbind", [Object(e), Text(name)]) => {
                env.remove(e, env.find(e, name).map_err(failed)?)
                    .map_err(failed)?;
                vec![]
            }
            ("env.region.create", [U64(n)]) => {
                vec![Object(create_region(env.services.objects.as_ref(), *n)?)]
            }
            ("env.region.read", [Object(e), Text(name), U64(offset), U64(n)]) => {
                let slot = env.find(e, name).map_err(failed)?;
                let Target::Region(r) = env.observe_slot(e, slot).map_err(failed)?.target else {
                    return Err(failed(EnvironmentError::TypeMismatch));
                };
                if offset.checked_add(*n).is_none_or(|end| end > r.length) {
                    return Err(failed(EnvironmentError::OutOfBounds));
                }
                let mut bytes = zero_bytes(*n).map_err(failed)?;
                region::read_region(env.services.objects.as_ref(), &r, *offset, &mut bytes)
                    .map_err(failed)?;
                vec![Bytes(bytes)]
            }
            ("env.region.write", [Object(e), Text(name), U64(offset), Bytes(bytes)]) => {
                env.write_region(e, env.find(e, name).map_err(failed)?, *offset, bytes)
                    .map_err(failed)?;
                vec![]
            }
            ("env.fork", [Object(e), Text(mode)]) => {
                let mode = match mode.as_str() {
                    "shared" => ForkMode::Shared,
                    "trial" => ForkMode::TrialCopyOnWrite,
                    _ => return Err(CallError::InvalidArguments),
                };
                vec![Object(
                    env.watch_new_environment(env.fork(e, mode).map_err(failed)?, &ctx.agent)
                        .map_err(failed)?,
                )]
            }
            ("env.save", [Object(e)]) => vec![U64(env.save(e).map_err(failed)?.version)],
            ("env.restore", [Object(e), U64(version)]) => {
                let restored = env
                    .restore_version(&ObjectVersion {
                        id: e.clone(),
                        version: *version,
                    })
                    .map_err(failed)?;
                vec![Object(
                    env.watch_new_environment(restored, &ctx.agent)
                        .map_err(failed)?,
                )]
            }
            ("env.release_save", [Object(e), U64(version)]) => {
                env.release_save(&ObjectVersion { id: e.clone(), version: *version })
                    .map_err(failed)?;
                vec![]
            }
            ("env.destroy", [Object(e)]) => {
                env.destroy(e).map_err(failed)?;
                vec![]
            }
            _ => return Err(CallError::InvalidArguments),
        };
        Ok(CallOutcome::Returned(values))
    }
}
