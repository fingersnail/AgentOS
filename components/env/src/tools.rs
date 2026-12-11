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
const ENV: Param = ("environment", ValueType::Object, "Environment object ID to manage");
const NAME: Param = ("name", ValueType::Text, "The name in the binding table is case-sensitive.");
const LENGTH: Param = ("length", ValueType::U64, "Byte count");
const OFFSET: Param = ("offset", ValueType::U64, "Relative byte offset from the start of the binding area");
use ValueType::{Bytes, Object, Text, U64};
const CALLS: &[CallSpec] = &[
    CallSpec {
        name: "env.create",
        parameters: &[],
        returns: &[Object],
        description: "Create an environment containing the registered built-in tools and return the environment ID. Calling Agent defaults to receiving environment missing events. Return an error when storage or subscription fails.",
    },
    CallSpec {
        name: "env.list",
        parameters: &[ENV],
        returns: &[Text],
        description: "Return JSON binding array sorted by slot number, containing name, category, open status, path, signature, and tool description. Unknown environment reports Unknown.",
    },
    CallSpec {
        name: "env.declare",
        parameters: &[
            ENV,
            NAME,
            ("kind", Text, "region or interface"),
            ("path", Text, "File view absolute path, empty string indicates no path"),
        ],
        returns: &[U64],
        description: "Declare open name or reuse existing slot of same category, return slot number. Name category conflict report TypeMismatch, path conflict report InvalidPath.",
    },
    CallSpec {
        name: "env.resolve",
        parameters: &[ENV, NAME],
        returns: &[Text],
        description: "Return a bound JSON object with the same format as env.list's item. Report Unknown if the name is not found. Items with open set to true wait to be filled.",
    },
    CallSpec {
        name: "env.bind",
        parameters: &[
            ENV,
            NAME,
            (
                "target",
                Text,
                r#"A string containing a JSON object, kind is region (object, offset, length), new_region (length), alias (environment, name), stream (flow, entry, environment) or agent (agent). entry is a 32-byte array. stream/agent may have a signature, for example {"parameters":[{"name":"n","kind":"u64","description":"input"}],"returns":["u64"],"description":"return double"}. Objects are written as type_32-bit hexadecimal."#,
            ),
        ],
        returns: &[],
        description: "Fill or rebind a declared name. alias reuses the current target of a name already bound in the source environment. On success, returns empty, open items immediately wake up waiters, rebinding immediately updates the environment table, and running fragments see the modification on their next boundary. Unnamed names must first be env.declare; category error, invalid JSON, or out of bounds will fail.",
    },
    CallSpec {
        name: "env.unbind",
        parameters: &[ENV, NAME],
        returns: &[],
        description: "Remove declared names and paths from the environment table. Bindings to the next boundary are retained when a fragment is running and has an entry point. Return empty; report Unknown if the name is not found.",
    },
    CallSpec {
        name: "env.region.create",
        parameters: &[LENGTH],
        returns: &[Object],
        description: "Create a zero-filled region of specified bytes and return object ID, which can be bound to a region target with env.bind. Report Exhausted if space is insufficient.",
    },
    CallSpec {
        name: "env.region.read",
        parameters: &[ENV, NAME, OFFSET, LENGTH],
        returns: &[Bytes],
        description: "Read length bytes starting at offset and return byte array. Use env.list's path or name to identify the file, pass name parameter as binding name. Fails on open item, type error, or out of bounds.",
    },
    CallSpec {
        name: "env.region.write",
        parameters: &[ENV, NAME, OFFSET, ("data", Bytes, "Bytes to write")],
        returns: &[],
        description: "Write to a bound area, success returns empty. Trial write to private copy, open item or out of bounds will fail.",
    },
    CallSpec {
        name: "env.fork",
        parameters: &[ENV, ("mode", Text, "shared shared area, trial write-copy")],
        returns: &[Object],
        description: "With an already effective binding-derived independent environment, return the child environment ID, call Agent to receive child environment missing event. Fail if pattern is incorrect or area version cannot be fixed.",
    },
    CallSpec {
        name: "env.save",
        parameters: &[ENV],
        returns: &[U64],
        description: "Save the effective bindings and interface description, return the version number. The version can be restored repeatedly during its retention period, and env.release_save is called after use. Fail if unknown environment or storage error occurs.",
    },
    CallSpec {
        name: "env.restore",
        parameters: &[ENV, ("version", U64, "version number returned by env.save")],
        returns: &[Object],
        description: "Create an independent environment from a saved version, return new environment ID. Fail if the version or environment does not exist.",
    },
    CallSpec {
        name: "env.release_save",
        parameters: &[ENV, ("version", U64, "version number returned by env.save")],
        returns: &[],
        description: "Release this environment's hold on the saved version, allowing recovery of old versions. The restored environment is independently available. Releasing again is successful, unknown environment fails.",
    },
    CallSpec {
        name: "env.destroy",
        parameters: &[ENV],
        returns: &[],
        description: "Destroy the environment and its held trial private area, release the default subscription. Return empty on success, Unknown for unknown environment.",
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
                    .map_err(|e| CallError::Failed(format!("Invalid binding target, {e}")))?;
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
