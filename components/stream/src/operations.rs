use crate::{NativeFrame, StreamRuntime, StreamState, runtime::read_buffer};
use alloc::{format, vec, vec::Vec};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_object::ContentHash;
use iface_platform::Locked;
use iface_stream::{
    BoundaryFrame, Capture, Edit, Exit, Observation, ProgramStreams, StreamError, Trial,
};

fn hash(bytes: &[u8]) -> Result<ContentHash, CallError> {
    Ok(ContentHash(
        bytes.try_into().map_err(|_| CallError::InvalidArguments)?,
    ))
}
fn edge(bytes: &[u8], number: u64) -> Result<Exit, CallError> {
    Ok(Exit {
        fragment: hash(bytes)?,
        number: number.try_into().map_err(|_| CallError::InvalidArguments)?,
    })
}
fn frame(bytes: &[u8]) -> Result<BoundaryFrame, CallError> {
    if bytes.len() != core::mem::size_of::<NativeFrame>() {
        return Err(CallError::InvalidArguments);
    }
    let mut frame = NativeFrame::default();
    let word_bytes = core::mem::size_of_val(&frame.words);
    for (dst, word) in frame.words.iter_mut().zip(bytes[..word_bytes].chunks_exact(8)) {
        *dst = u64::from_le_bytes(word.try_into().map_err(|_| CallError::InvalidArguments)?);
    }
    for (dst, lane) in frame.vectors.iter_mut().zip(bytes[word_bytes..].chunks_exact(16)) {
        dst.copy_from_slice(lane);
    }
    Ok(frame.boundary())
}
fn encode(frame: BoundaryFrame) -> Value {
    let mut bytes = Vec::with_capacity(core::mem::size_of::<NativeFrame>());
    for word in frame.registers {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    for lane in frame.vectors {
        bytes.extend_from_slice(&lane);
    }
    Value::Bytes(bytes)
}
fn failure(e: StreamError) -> CallError {
    match e {
        StreamError::InvalidFragment(diagnostic) => CallError::Failed(diagnostic),
        other => CallError::Failed(format!("{other:?}")),
    }
}
fn edit(from: Exit, op: &str, args: &[Value]) -> Result<Edit, CallError> {
    use Value::*;
    Ok(match (op, args) {
        ("append", [Bytes(h)]) => Edit::Append {
            edge: from,
            fragment: hash(h)?,
        },
        ("replace", [Bytes(h)]) => Edit::Replace {
            edge: from,
            fragment: hash(h)?,
        },
        ("redirect", [Bytes(h)]) => Edit::Redirect {
            edge: from,
            target: hash(h)?,
        },
        ("insert", [Bytes(h), U64(next)]) => Edit::Insert {
            edge: from,
            fragment: hash(h)?,
            onward_exit: (*next)
                .try_into()
                .map_err(|_| CallError::InvalidArguments)?,
        },
        ("insert", [Bytes(payload)]) if payload.len() == 36 => Edit::Insert {
            edge: from,
            fragment: hash(&payload[..32])?,
            onward_exit: u32::from_le_bytes(
                payload[32..]
                    .try_into()
                    .map_err(|_| CallError::InvalidArguments)?,
            ),
        },
        ("disconnect", [Bytes(flag)]) if matches!(flag.as_slice(), [0] | [1]) => Edit::Disconnect {
            edge: from,
            end: flag[0] == 1,
        },
        ("disconnect", [Bool(end)]) => Edit::Disconnect {
            edge: from,
            end: *end,
        },
        _ => return Err(CallError::InvalidArguments),
    })
}
fn captures(mut args: &[Value]) -> Result<Vec<Capture>, CallError> {
    use Value::*;
    let mut fields = Vec::new();
    while !args.is_empty() {
        let (field, rest) = match args {
            [Text(kind), U64(n), rest @ ..] if kind == "register" || kind == "vector" => {
                let n = (*n).try_into().map_err(|_| CallError::InvalidArguments)?;
                (
                    if kind == "register" {
                        Capture::Register(n)
                    } else {
                        Capture::Vector(n)
                    },
                    rest,
                )
            }
            [Text(kind), Text(name), U64(offset), U64(length), rest @ ..] if kind == "region" => (
                Capture::Region {
                    name: name.clone(),
                    offset: *offset,
                    length: *length,
                },
                rest,
            ),
            _ => return Err(CallError::InvalidArguments),
        };
        fields.push(field);
        args = rest;
    }
    Ok(fields)
}

impl<L: Locked<StreamState> + Send + Sync> KernelInterface for StreamRuntime<L> {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        use Value::*;
        let values = match (call.name.as_str(), call.arguments.as_slice()) {
            ("stream.isa", []) => vec![Text(crate::isa_reference().into())],
            ("stream.submit", [Object(env), Text(text)]) => vec![Bytes(
                self.submit_for_agent(&caller.agent, text, env).map_err(failure)?.hash.0.to_vec(),
            )],
            ("stream.create", [Bytes(entry), Object(env)]) => {
                let entry = if entry.is_empty() {
                    self.submit_for_agent(&caller.agent, ".entry start\n.exit next\nstart:\nexit next\n", env)
                        .map_err(failure)?
                        .hash
                } else {
                    hash(entry)?
                };
                vec![Object(self.create(entry, env).map_err(failure)?)]
            }
            ("stream.start", [Object(flow), Object(env)]) => vec![Object(
                self.launch_child(flow, env, caller, None, None)
                    .map_err(failure)?,
            )],
            ("stream.edit", [Object(flow), Bytes(from), U64(number), Text(op), args @ ..]) => {
                self.edit(flow, edit(edge(from, *number)?, op, args)?)
                    .map_err(failure)?;
                vec![]
            }
            ("stream.frame.read", [Object(activity)]) => {
                vec![encode(self.read_frame(activity).map_err(failure)?)]
            }
            ("stream.describe", [Object(activity)]) => {
                vec![Text(self.describe(activity).map_err(failure)?)]
            }
            ("stream.frame.write", [Object(activity), Bytes(bytes)]) => {
                self.write_frame(activity, frame(bytes)?).map_err(failure)?;
                vec![]
            }
            ("stream.region.read", [Object(activity), Text(name), U64(offset), U64(length)]) => {
                let mut bytes = read_buffer(*length).map_err(failure)?;
                self.read_region(activity, name, *offset, &mut bytes)
                    .map_err(failure)?;
                vec![Bytes(bytes)]
            }
            ("stream.region.write", [Object(activity), Text(name), U64(offset), Bytes(bytes)]) => {
                self.write_region(activity, name, *offset, bytes)
                    .map_err(failure)?;
                vec![]
            }
            ("stream.repair", [Object(activity)]) => {
                self.repair(activity, None).map_err(failure)?;
                vec![]
            }
            ("stream.repair" | "stream.repair.at", [Object(activity), Bytes(h)]) => {
                self.repair(activity, Some(hash(h)?)).map_err(failure)?;
                vec![]
            }
            ("stream.reply.values", [Object(activity), Object(request), Text(json)]) => {
                let values: Vec<Value> =
                    serde_json::from_str(json).map_err(|_| CallError::InvalidArguments)?;
                self.reply(activity, request, &caller.agent, &values)
                    .map_err(failure)?;
                vec![]
            }
            ("stream.reply", [Object(activity), Object(request), values @ ..]) => {
                self.reply(activity, request, &caller.agent, values)
                    .map_err(failure)?;
                vec![]
            }
            ("stream.end", [Object(activity)]) => {
                self.end(activity).map_err(failure)?;
                vec![]
            }
            (
                "stream.observe",
                [
                    Object(flow),
                    Object(id),
                    Bytes(from),
                    U64(number),
                    args @ ..,
                ],
            ) => {
                self.observe(
                    flow,
                    Observation {
                        id: id.clone(),
                        edge: edge(from, *number)?,
                        fields: captures(args)?,
                    },
                )
                .map_err(failure)?;
                vec![]
            }
            (
                "stream.observe.region",
                [
                    Object(flow),
                    Object(id),
                    Bytes(from),
                    U64(number),
                    Text(name),
                    U64(offset),
                    U64(length),
                ],
            ) => {
                self.observe(
                    flow,
                    Observation {
                        id: id.clone(),
                        edge: edge(from, *number)?,
                        fields: vec![Capture::Region {
                            name: name.clone(),
                            offset: *offset,
                            length: *length,
                        }],
                    },
                )
                .map_err(failure)?;
                vec![]
            }
            ("stream.unobserve", [Object(flow), Object(id)]) => {
                self.unobserve(flow, id).map_err(failure)?;
                vec![]
            }
            ("stream.trial.fork", [Object(activity)]) => {
                let t = self.fork_trial(activity).map_err(failure)?;
                vec![Object(t.flow), Object(t.environment), Object(t.activity)]
            }
            ("stream.trial.commit", [Object(f), Object(env), Object(a), Object(main)]) => {
                self.commit_edits(
                    &Trial {
                        flow: f.clone(),
                        environment: env.clone(),
                        activity: a.clone(),
                    },
                    main,
                )
                .map_err(failure)?;
                vec![]
            }
            ("stream.trial.discard", [Object(f), Object(env), Object(a)]) => {
                self.discard_trial(Trial {
                    flow: f.clone(),
                    environment: env.clone(),
                    activity: a.clone(),
                })
                .map_err(failure)?;
                vec![]
            }
            (name, _) if !crate::STREAM_CALLS.iter().any(|spec| spec.name == name) => {
                return Err(CallError::UnknownInterface);
            }
            _ => return Err(CallError::InvalidArguments),
        };
        Ok(CallOutcome::Returned(values))
    }
}
