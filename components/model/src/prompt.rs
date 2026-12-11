use crate::chat::{self, FunctionCall, Message, ToolCall};
use agent_base::sha256::{Digest, Sha256};
use agent_base::sync::ThreadLock;
use alloc::{
    collections::{BTreeMap, VecDeque},
    format,
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::mem::{size_of, size_of_val};
use iface_context::{Contexts, OpenSegment, Part, Segment, SegmentKind};
use iface_environment::{Signature, ValueType};
use iface_kernel::{Call, Value};
use iface_model::{Chunk, ModelError, Request, Tool};
use iface_object::{ContentHash, ObjectId};
use iface_platform::Locked;
use serde_json::value::RawValue;
use serde_json::{Map, Value as Json, json};

use iface_model::value_json;

fn from_json(kind: ValueType, j: &Json) -> Option<Value> {
    Some(match kind {
        ValueType::Unit if j.is_null() => Value::Unit,
        ValueType::Bool => Value::Bool(j.as_bool()?),
        ValueType::U64 => Value::U64(j.as_u64()?),
        ValueType::I64 => Value::I64(j.as_i64()?),
        ValueType::Text => Value::Text(j.as_str()?.into()),
        ValueType::Bytes => Value::Bytes(
            j.as_array()?
                .iter()
                .map(|v| u8::try_from(v.as_u64()?).ok())
                .collect::<Option<_>>()?,
        ),
        ValueType::Object => Value::Object(ObjectId::parse(j.as_str()?)?),
        _ => return None,
    })
}
/// The public Chat Completions function namespace admits at most 64 ASCII
/// letters, digits, underscores or hyphens. Keep kernel names in the journal.
pub(crate) fn wire_name(name: &str, portable: bool) -> String {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    if !portable || (name.len() <= 64 && name.bytes().all(allowed) && !name.starts_with("aos_")) {
        return name.into();
    }
    use core::fmt::Write;
    let mut alias = String::from("aos_");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            alias.push(char::from(byte));
        } else {
            write!(alias, "_{byte:02x}").unwrap();
        }
    }
    if alias.len() > 64 {
        let hash = Sha256::digest(name.as_bytes());
        alias.truncate(29);
        alias.push_str("_h_");
        for byte in &hash[..16] {
            write!(alias, "{byte:02x}").unwrap();
        }
    }
    alias
}

mod schema;

pub(crate) fn call(
    name: String,
    arguments: &str,
    signature: &Signature,
) -> Result<Call, ModelError> {
    let map: Map<String, Json> =
        serde_json::from_str(arguments).map_err(|_| ModelError::InvalidResponse)?;
    if map.len() != signature.parameters.len() {
        return Err(ModelError::InvalidResponse);
    }
    let args = signature
        .parameters
        .iter()
        .map(|p| from_json(p.kind, map.get(&p.name)?))
        .collect::<Option<_>>()
        .ok_or(ModelError::InvalidResponse)?;
    Ok(Call {
        name,
        arguments: args,
    })
}
pub(crate) fn invocation(
    id: String,
    name: String,
    arguments: String,
    tools: &[Tool],
    portable: bool,
) -> Chunk {
    let offered = tools.iter().find(|tool| {
        if portable {
            wire_name(&tool.name, true) == name
        } else {
            tool.name == name
        }
    });
    if let Some(tool) = offered
        && let Ok(call) = self::call(tool.name.clone(), &arguments, &tool.signature)
    {
        return Chunk::Tool { id, call };
    }
    Chunk::InvalidTool {
        id,
        name: offered.map(|tool| tool.name.clone()).unwrap_or(name),
        arguments,
    }
}

/// Wire bytes shared by the model segment format and progress event format.
pub(crate) fn encode_tool_call(
    id: &str,
    name: &str,
    arguments: &str,
) -> Result<Vec<u8>, ModelError> {
    serde_json::to_vec(&ToolCall {
        id,
        function: FunctionCall { name, arguments },
    })
    .map_err(|_| ModelError::InvalidResponse)
}
pub(crate) fn tool_arguments(call: &Call, tools: &[Tool]) -> Result<String, ModelError> {
    let tool = tools
        .iter()
        .find(|t| t.name == call.name)
        .ok_or(ModelError::InvalidResponse)?;
    if tool.signature.parameters.len() != call.arguments.len() {
        return Err(ModelError::InvalidResponse);
    }
    let args: Map<_, _> = tool
        .signature
        .parameters
        .iter()
        .zip(&call.arguments)
        .map(|(p, v)| (p.name.clone(), value_json(v)))
        .collect();
    Ok(Json::Object(args).to_string())
}
use alloc::string::ToString;
fn message(s: &OpenSegment, portable: bool) -> Result<Option<Message>, ModelError> {
    let mut content = String::new();
    let mut calls = Vec::new();
    let mut tool_id = None;
    for p in &s.parts {
        match p {
            Part::Text(text) => content.push_str(text),
            Part::Object(o) => content.push_str(&o.to_string()),
            Part::Bytes(b) if s.kind == SegmentKind::Model => {
                let mut call: ToolCall =
                    serde_json::from_slice(b).map_err(|_| ModelError::InvalidRequest)?;
                call.function.name = wire_name(&call.function.name, portable);
                calls.push(call);
            }
            Part::Bytes(b) if s.kind == SegmentKind::Tool => {
                #[derive(serde::Deserialize)]
                struct ResultBody {
                    tool_call_id: String,
                    content: String,
                }
                let result: ResultBody =
                    serde_json::from_slice(b).map_err(|_| ModelError::InvalidRequest)?;
                if result.tool_call_id.is_empty() || tool_id.replace(result.tool_call_id).is_some()
                {
                    return Err(ModelError::InvalidRequest);
                }
                content.push_str(&result.content);
            }
            Part::Bytes(b) => {
                content.push_str(core::str::from_utf8(b).map_err(|_| ModelError::InvalidRequest)?)
            }
        }
    }
    Ok(match s.kind {
        SegmentKind::System => Some(Message::System { content }),
        SegmentKind::User | SegmentKind::Reference => Some(Message::User { content }),
        SegmentKind::Model if calls.is_empty() && content.is_empty() => None,
        SegmentKind::Model => Some(Message::Assistant {
            content: (!content.is_empty()).then_some(content),
            tool_calls: calls,
        }),
        SegmentKind::Tool => Some(Message::Tool {
            content,
            tool_call_id: tool_id.ok_or(ModelError::InvalidRequest)?,
        }),
    })
}
/// Account only the context bodies actually materialized while encoding.
#[derive(Default)]
pub(crate) struct SealedReads {
    pub total: u64,
    pub shared: u64,
    pub copied_bytes: u64,
    pub reused: u64,
}
type EncodedMessage = Option<Arc<RawValue>>;

#[derive(Default)]
struct Prefix {
    entries: BTreeMap<(ContentHash, bool), (SegmentKind, EncodedMessage)>,
    order: VecDeque<(ContentHash, bool)>,
    bytes: usize,
}

/// Seals belong to the provider's context store. The same segment can need a
/// distinct tool-name encoding for portable HTTPS providers. Empty model
/// segments are represented by an absent message even on a cache hit.
pub struct EncodedSegments {
    messages: ThreadLock<Prefix>,
    tool_sets: ThreadLock<VecDeque<EncodedTools>>,
}

struct EncodedTools {
    portable: bool,
    tools: Vec<Tool>,

    json: Arc<RawValue>,
}

impl Default for EncodedSegments {
    fn default() -> Self {
        Self {
            messages: ThreadLock::new(Prefix::default()),
            tool_sets: ThreadLock::new(VecDeque::new()),
        }
    }
}

fn encoded(segment: &OpenSegment, portable: bool) -> Result<EncodedMessage, ModelError> {
    message(segment, portable)?
        .map(|msg| {
            serde_json::value::to_raw_value(&msg)
                .map(Arc::from)
                .map_err(|_| ModelError::InvalidRequest)
        })
        .transpose()
}

impl EncodedSegments {
    fn load_seal(
        &self,
        contexts: &dyn Contexts,
        hash: ContentHash,
        kind: SegmentKind,
        portable: bool,
        reads: &mut SealedReads,
    ) -> Result<EncodedMessage, ModelError> {
        let key = (hash, portable);
        let resolved = contexts
            .read_sealed(hash)
            .map_err(|_| ModelError::Context)?;
        reads.total += 1;
        reads.shared += u64::from(resolved.shared);
        reads.copied_bytes += resolved.copied_bytes as u64;
        reads.reused += u64::from(resolved.shared && resolved.copied_bytes == 0);
        if resolved.body.kind != kind {
            return Err(ModelError::Context);
        }
        let bytes = encoded(&resolved.body, portable)?;
        let len = bytes.as_ref().map_or(0, |value| value.get().len());
        // Evict by insertion order. Bound tiny and empty entries independently
        // of the byte budget. Readers retain immutable handles across eviction.
        const MAX_BYTES: usize = 8 * 1024 * 1024;
        const MAX_ENTRIES: usize = 8192;
        if len <= MAX_BYTES {
            self.messages.with(|cache| {
                if cache.entries.contains_key(&key) {
                    return;
                }
                while cache.bytes + len > MAX_BYTES || cache.entries.len() >= MAX_ENTRIES {
                    let oldest = cache.order.pop_front().unwrap();
                    if let Some((_, Some(evicted))) = cache.entries.remove(&oldest) {
                        cache.bytes -= evicted.get().len();
                    }
                }
                cache.bytes += len;
                cache.order.push_back(key);
                cache.entries.insert(key, (kind, bytes.clone()));
            });
        }
        Ok(bytes)
    }

    fn tools(
        &self,
        tools: &[Tool],
        portable: bool,

    ) -> Result<Option<Arc<RawValue>>, ModelError> {
        if tools.is_empty() {
            return Ok(None);
        }
        let lookup = |cache: &VecDeque<EncodedTools>| {
            cache
                .iter()
                .rev()
                .find(|entry| {
                    entry.portable == portable && entry.tools == tools
                })
                .map(|entry| entry.json.clone())
        };
        if let Some(hit) = self.tool_sets.with(|cache| lookup(cache)) {
            return Ok(Some(hit));
        }
        let json = schema::encode(tools, portable)?;
        // Return types and surplus documentation are part of the lookup key
        // but do not appear on the wire. Bound their retained storage too.
        let key_bytes = tools
            .iter()
            .map(|t| {
                size_of::<Tool>()
                    + t.name.len()
                    + t.description.len()
                    + size_of_val(t.parameter_descriptions.as_slice())
                    + t.parameter_descriptions.iter().map(String::len).sum::<usize>()
                    + size_of_val(t.signature.returns.as_slice())
                    + size_of_val(t.signature.parameters.as_slice())
                    + t.signature
                        .parameters
                        .iter()
                        .map(|p| p.name.len())
                        .sum::<usize>()
            })
            .sum::<usize>();
        if json.get().len().saturating_add(key_bytes) <= 256 * 1024 {
            let new = EncodedTools {
                portable,
                tools: tools.to_vec(),
                json: json.clone(),
            };
            self.tool_sets.with(|cache| {
                if lookup(cache).is_none() {
                    if cache.len() == 16 {
                        cache.pop_front();
                    }
                    cache.push_back(new);
                }
            });
        }
        Ok(Some(json))
    }
}

/// Ordinary requests use the caller's context. Producers that build views
/// from shared prefixes supply those prefixes' source snapshots at admission.
pub(crate) fn pin_source(
    contexts: &dyn Contexts,
    req: &Request,
) -> Result<Vec<Arc<iface_context::PinnedSnapshot>>, ModelError> {
    if !req
        .context
        .segments
        .iter()
        .any(|s| matches!(s, Segment::Sealed { .. }))
    {
        return Ok(Vec::new());
    }
    let snapshot = contexts
        .snapshot_pinned(&req.context.context)
        .map_err(|_| ModelError::Context)?;
    Ok(alloc::vec![Arc::new(snapshot)])
}

pub(crate) fn request(
    req: &Request,
    contexts: &dyn Contexts,
    cache: &EncodedSegments,
    target: &str,
    portable: bool,

    reads: &mut SealedReads,
    sources: &[Arc<iface_context::PinnedSnapshot>],
) -> Result<iface_http::Request, ModelError> {
    if req.model.is_empty() {
        return Err(ModelError::InvalidRequest);
    }
    // Copy immutable handles together. Store reads and JSON encoding on a miss
    // run after releasing the prefix table, even when another caller fills it.
    let segments = &req.context.segments;
    // A view can join several pinned snapshots. Canonical hashes still name
    // the prefix, while each private segment is encoded from its own revision.
    let private = sources.iter().any(|s| s.has_private_bodies()).then(|| {
        segments
            .iter()
            .map(|segment| match segment {
                Segment::Sealed { hash, .. } => sources.iter().find_map(|s| s.private_body(*hash)),
                Segment::Open(_) => None,
            })
            .collect::<Vec<_>>()
    });
    let mut hits = Vec::with_capacity(segments.len());
    cache.messages.with(|cache| {
        hits.extend(
            segments
                .iter()
                .enumerate()
                .map(|(i, segment)| match segment {
                    Segment::Sealed { .. } if private.as_ref().is_some_and(|p| p[i].is_some()) => {
                        None
                    }
                    Segment::Sealed { hash, .. } => cache.entries.get(&(*hash, portable)).cloned(),
                    Segment::Open(_) => None,
                }),
        );
    });
    let mut messages = Vec::with_capacity(segments.len());
    let mut message_bytes = 0;
    for (i, (seg, hit)) in segments.iter().zip(hits).enumerate() {
        let msg = match (seg, hit) {
            (Segment::Open(open), _) => encoded(open, portable)?,
            (Segment::Sealed { kind, .. }, _)
                if let Some(body) = private.as_ref().and_then(|p| p[i]) =>
            {
                if body.kind != *kind {
                    return Err(ModelError::Context);
                }
                reads.total += 1;
                reads.copied_bytes += body.bytes() as u64;
                encoded(body, portable)?
            }
            (Segment::Sealed { kind, .. }, Some((stored, msg))) if stored == *kind => msg,
            (Segment::Sealed { .. }, Some(_)) => return Err(ModelError::Context),
            (Segment::Sealed { hash, kind }, None) => {
                cache.load_seal(contexts, *hash, *kind, portable, reads)?
            }
        };
        if let Some(msg) = msg {
            message_bytes += msg.get().len() + 1;
            messages.push(msg);
        }
    }
    let tools = cache.tools(&req.tools, portable)?;
    let mut options = Map::new();
    if let Some(Segment::Sealed { hash, .. }) = segments.first() {
        let hash = Sha256::new()
            .chain_update(req.model.as_bytes())
            .chain_update(hash.0);
        options.insert(
            "prompt_cache_key".into(),
            format!("{:x}", hash.finalize()).into(),
        );
    }
    for (key, val) in &req.parameters {
        if key.is_empty()
            || matches!(
                key.as_str(),
                "model" | "messages" | "tools" | "stream" | "stream_options" | "prompt_cache_key"
            )
            || (key == "n" && value_json(val) != json!(1))
            || options.insert(key.clone(), value_json(val)).is_some()
        {
            return Err(ModelError::InvalidRequest);
        }
    }
    // Raw fragments already have their wire lengths. Reserve space before the
    // serializer writes them to avoid repeatedly growing and copying the body.
    let capacity =
        message_bytes + tools.as_ref().map_or(0, |t| t.get().len()) + req.model.len() + 192;
    chat::encode_cached(
        target,
        &req.model,
        &messages,
        tools.as_deref(),
        &options,
        capacity,
    )
    .map_err(|_| ModelError::InvalidRequest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn cached_declarations_preserve_wire_order_and_check_the_whole_signature() {
        use iface_environment::Parameter;

        let cache = EncodedSegments::default();
        let mut tools = vec![Tool {
            name: "reader.get".into(),
            parameter_descriptions: vec!["offset".into(), String::new()],
            description: "read a record".into(),
            signature: Signature {
                parameters: vec![
                    Parameter::new("z", ValueType::U64),
                    Parameter::new("a", ValueType::Bytes),
                ],
                returns: vec![ValueType::Text],
            },
        }];
        let first = cache.tools(&tools, false).unwrap().unwrap();
        assert_eq!(
            first.get(),
            concat!(
                r#"[{"type":"function","function":{"name":"reader.get","description":"read a record","#,
                r#""parameters":{"additionalProperties":false,"properties":{"a":{"items":{"maximum":255,"minimum":0,"type":"integer"},"type":"array"},"#,
                r#""z":{"description":"offset","minimum":0,"type":"integer"}},"required":["z","a"],"type":"object"}}}]"#
            )
        );
        assert!(Arc::ptr_eq(
            &first,
            &cache.tools(&tools, false).unwrap().unwrap()
        ));
        tools[0].parameter_descriptions[0] = "index".into();
        assert!(
            cache
                .tools(&tools, false)
                .unwrap()
                .unwrap()
                .get()
                .contains("index")
        );
        assert!(
            cache
                .tools(&tools, true)
                .unwrap()
                .unwrap()
                .get()
                .contains("aos_reader_2eget")
        );
        let mut changed = tools.clone();
        changed[0].signature.parameters.swap(0, 1);
        assert!(
            cache
                .tools(&changed, false)
                .unwrap()
                .unwrap()
                .get()
                .contains(r#""required":["a","z"]"#)
        );
        changed[0].signature.parameters[0].name = "z".into();
        assert!(matches!(
            cache.tools(&changed, false),
            Err(ModelError::InvalidRequest)
        ));
        assert!(matches!(
            cache.tools(&[tools[0].clone(), tools[0].clone()], false),
            Err(ModelError::InvalidRequest)
        ));
    }

    #[test]
    fn https_tool_name_is_stable_in_declaration_dispatch_and_history() {
        let tool = Tool {
            name: "clock.now".into(),
            parameter_descriptions: vec![],
            description: String::new(),
            signature: Signature {
                parameters: vec![],
                returns: vec![],
            },
        };
        let bytes =
            schema::encode(core::slice::from_ref(&tool), true).unwrap();
        let declarations: Json = serde_json::from_str(bytes.get()).unwrap();
        let name = String::from(declarations[0]["function"]["name"].as_str().unwrap());
        assert_eq!(name, "aos_clock_2enow");
        let offered = core::slice::from_ref(&tool);
        let Chunk::Tool { call, id } =
            invocation("id".into(), name.clone(), "{}".into(), offered, true)
        else {
            panic!("expected a bound kernel tool");
        };
        assert_eq!(call.name, "clock.now");
        let args = tool_arguments(&call, offered).unwrap();
        let part = encode_tool_call(&id, &call.name, &args).unwrap();
        let segment = OpenSegment {
            kind: SegmentKind::Model,
            parts: vec![Part::Bytes(part)],
        };
        let Some(Message::Assistant { tool_calls, .. }) = message(&segment, true).unwrap() else {
            panic!("expected assistant call");
        };
        assert_eq!(tool_calls[0].function.name, name);
        assert_eq!(tool_calls[0].id, id);
        assert_ne!(wire_name(&name, true), name);
        let long = wire_name(&"方法.".repeat(32), true);
        assert_eq!(long.len(), 64);
        assert!(long.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    }
}

#[cfg(test)]
mod private_tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use iface_context::{ContextView, PinnedSnapshot, ResolvedSegment, Snapshot};
    use iface_object::ObjectError;

    struct Corpus(AtomicUsize, OpenSegment);

    impl Contexts for Corpus {
        fn create(&self, _: SegmentKind) -> Result<ObjectId, ObjectError> {
            unreachable!()
        }
        fn append(&self, _: &ObjectId, _: Part) -> Result<(), ObjectError> {
            unreachable!()
        }
        fn seal(&self, _: &ObjectId, _: SegmentKind) -> Result<ContentHash, ObjectError> {
            unreachable!()
        }
        fn fork(&self, _: &ObjectId) -> Result<ObjectId, ObjectError> {
            unreachable!()
        }
        fn view(&self, _: &ObjectId, _: &[usize]) -> Result<ContextView, ObjectError> {
            unreachable!()
        }
        fn resolve(&self, _: ContentHash) -> Result<OpenSegment, ObjectError> {
            unreachable!()
        }
        fn compress(
            &self,
            _: &ObjectId,
            _: usize,
            _: usize,
            _: OpenSegment,
        ) -> Result<(), ObjectError> {
            unreachable!()
        }
        fn read_sealed(&self, _: ContentHash) -> Result<ResolvedSegment, ObjectError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(ResolvedSegment {
                copied_bytes: self.1.bytes(),
                body: Arc::new(self.1.clone()),
                shared: true,
            })
        }
    }

    #[test]
    fn encoding_a_private_snapshot_bypasses_the_shared_prefix_and_preserves_request_bytes() {
        let kind = SegmentKind::System;
        let body = OpenSegment {
            kind,
            parts: alloc::vec![Part::Text("private system prompt".into())],
        };
        let hash = ContentHash([5; 32]);
        let ctx = Corpus(AtomicUsize::new(0), body.clone());
        let cache = EncodedSegments::default();
        let id = |kind: &str| ObjectId {
            kind: kind.into(),
            random: 7,
        };
        let req = Request {
            caller: iface_kernel::CallContext {
                agent: id("agent"),
                activity: id("activity"),
            },
            model: "test".into(),
            context: ContextView {
                context: id("context"),
                segments: alloc::vec![Segment::Sealed { hash, kind }],
            },
            parameters: Vec::new(),
            tools: Vec::new(),
        };
        let run = |cache: &EncodedSegments, sources: &[Arc<PinnedSnapshot>]| {
            let mut reads = SealedReads::default();
            let http = request(
                &req,
                &ctx,
                cache,
                "/chat",
                false,
                &mut reads,
                sources,
            )
            .unwrap();
            (http.body, reads)
        };
        let (wire, shared) = run(&cache, &[]);
        assert_eq!((shared.total, shared.shared), (1, 1));
        assert_eq!(run(&cache, &[]).1.total, 0);
        let revision = iface_object::ObjectVersion { id: req.context.context.clone(), version: 1 };
        let pin = iface_object::VersionHandle::new(revision.clone(), move || {
            Ok(iface_object::ObjectRecord {
                revision: revision.clone(),
                data: iface_object::ObjectData { bytes: Vec::new(), references: Vec::new() },
            })
        });
        let pin = PinnedSnapshot::with_pin(Snapshot::new(1, Vec::new()), pin)
            .with_private_bodies(BTreeMap::from([(hash, Arc::new(body.clone()))]));
        let sources = [Arc::new(pin)];
        for target in [&cache, &EncodedSegments::default()] {
            let (private_wire, reads) = run(target, &sources);
            assert_eq!(wire, private_wire);
            assert_eq!(
                (reads.total, reads.shared, reads.copied_bytes),
                (1, 0, body.bytes() as u64)
            );
        }
        assert_eq!(ctx.0.load(Ordering::Relaxed), 1);
    }
}
