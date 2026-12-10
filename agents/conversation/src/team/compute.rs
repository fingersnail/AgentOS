//! A worker can submit a complete calculation and call its generated interface
//! in one model round. Execution and replies use the ordinary stream child.
use super::*;
use super::work::{new_slot, valid_name};
use web_agent_services::program::input_region;
use iface_environment::{
    EnvironmentError, FileEntry, ForkMode, Implementor, Interface, Region, Signature, Slot, Target, TargetKind,
};
use serde::{Deserialize, Serialize};

const WORDS: &[ValueType] = &[ValueType::U64; 4];

pub(super) const COMPUTE: CallSpec = CallSpec {
    name: "work.compute",
    description: "在本委托环境提交一个 ISA 片段，将它绑定为新命名的无参计算接口并立即执行。以 ret 返回 r8、r9、r10、r11 四个 u64。支持直接读取附件区域、写入工作区；调用会等待结果。后续可直接按名字再调用这个接口。开放出口与跨片段编辑请用 stream.submit/create/start。",
    parameters: &[
        (
            "name",
            ValueType::Text,
            "本委托中尚未使用的接口名，例如 total",
        ),
        (
            "source",
            ValueType::Text,
            "符合 stream.isa 的完整单入口片段；用 ret 结束，不声明开放出口",
        ),
    ],
    returns: WORDS,
};

pub(super) const RUN_FILE: CallSpec = CallSpec {
    name: "work.run_file",
    description: "计算并交付文件。将片段引用的输入绑定好，首次用完整 ISA 定义命名接口。片段写入全零区域 work_result，ret 时 r8 指定导出的字节数。换输入后用同名和空 source 重新计算。修改算法时用新接口名提交源码，沿用原交付 path。该路径采用最后一次成功执行的结果。",
    parameters: &[
        ("name", ValueType::Text, "此次委托中可重用的计算接口名"),
        (
            "source",
            ValueType::Text,
            "带 .entry 及 ret 的完整 ISA。读取附件区域，写 work_result；空串调用先前定义",
        ),
        ("path", ValueType::Text, "交付文件绝对路径，或含 inputs、outputs 的 v1 计算 I/O 描述"),
        ("capacity", ValueType::U64, "为本次结果预留的字节容量"),
    ],
    returns: WORDS,
};

#[derive(Serialize, Deserialize)]
struct FileRun {
    name: String,
    input: ObjectId,
    view: ObjectId,
    flow: ObjectId,
    path: String,
    #[serde(default)]
    output: Option<ObjectId>,
    #[serde(default)]
    sources: Option<ObjectId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIo {
    v: u8,
    #[serde(default)]
    inputs: Vec<(String, String)>,
    outputs: Vec<String>,
}

impl FileIo {
    fn parse(route: &str, function: &str) -> Result<Self, String> {
        let io: Self = if route.starts_with('/') {
            Self { v: 1, inputs: Vec::new(), outputs: vec![route.into()] }
        } else {
            serde_json::from_str(route).map_err(err)?
        };
        let path_ok = |p: &str| p.strip_prefix('/').is_some_and(valid_file_path);
        let mut names = BTreeSet::new();
        let mut paths = BTreeSet::new();
        if io.v != 1 || io.outputs.is_empty() || function == RESULT
            || io.inputs.iter().any(|(name, path)| {
                !valid_name(name) || name == function || name == RESULT || !names.insert(name) || !path_ok(path)
            })
            || !iface_display::valid_file_paths(io.outputs.iter().filter_map(|path| path.strip_prefix('/')))
            || io.outputs.iter().any(|path| {
                (path != "stdout" && !path_ok(path)) || !paths.insert(path)
            })
        {
            return Err("计算 I/O 需要合法的输入别名和互不重复的输出路径或 stdout".into());
        }
        Ok(io)
    }

    fn unpack(&self, bytes: Vec<u8>) -> Result<Vec<Vec<u8>>, String> {
        if self.outputs.len() == 1 {
            return Ok(vec![bytes]);
        }
        // Each ordered result has a little-endian u64 length followed by its
        // bytes. Validate the entire frame before publishing any of its files.
        let mut rest = bytes.as_slice();
        let mut fields = Vec::with_capacity(self.outputs.len());
        for _ in &self.outputs {
            let (size, tail) = rest.split_at_checked(8).ok_or("缺少计算输出长度")?;
            let size = usize::try_from(u64::from_le_bytes(size.try_into().map_err(err)?)).map_err(err)?;
            let (field, tail) = tail.split_at_checked(size).ok_or("计算输出超出返回长度")?;
            fields.push(field.to_vec());
            rest = tail;
        }
        if !rest.is_empty() {
            return Err("计算输出帧末尾有多余字节".into());
        }
        Ok(fields)
    }
}

const RESULT: &str = "work_result";

impl Desk {
    pub(super) fn call_fragment(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        view: &ObjectId,
        name: &str,
        source: &str,
    ) -> Result<CallOutcome, String> {
        let (slot, interface) = self.define_function(caller, input, view, view, name, source)?;
        if let Implementor::Stream { flow, .. } = interface.implementor {
            self.link("web-scalar-run", &caller.activity, &flow)?;
        }
        self.invoke_function(caller, input, view, slot)
    }

    fn define_function(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        view: &ObjectId,
        execution_view: &ObjectId,
        name: &str,
        source: &str,
    ) -> Result<(Slot, Interface), String> {
        let streams = self.streams.as_ref().ok_or("程序流服务不可用")?;
        let fragment = streams.submit_for_agent(&caller.agent, source, execution_view).map_err(err)?;
        if self.trace_enabled {
            self.metrics.segment(input);
        }
        if !fragment.exits.is_empty() {
            return Err("work.compute 的计算片段用 ret 返回；开放出口请用 stream.create 和 stream.edit 连接".into());
        }
        let slot = new_slot(&*self.env, view, name, TargetKind::Interface)?;
        if execution_view != view
            && let Some(bindings) = self.env.fragment_bindings(execution_view, fragment.hash).map_err(err)?
        {
            for binding in bindings {
                if let Target::Open(kind) = binding.target {
                    self.env.declare(view, &binding.name, kind, None).map_err(err)?;
                }
            }
        }
        let flow = streams.create(fragment.hash, execution_view).map_err(err)?;
        crate::handoff::bind(self.store.as_ref(), &flow, input)?;
        let interface = Interface {
            signature: Signature::new(vec![], WORDS.to_vec()),
            implementor: Implementor::Stream {
                flow,
                entry: fragment.hash,
                environment: view.clone(),
            },
        };
        self.env
            .bind(view, slot, Target::Interface(interface.clone()))
            .map_err(err)?;
        Ok((slot, interface))
    }

    fn invoke_function(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        view: &ObjectId,
        slot: Slot,
    ) -> Result<CallOutcome, String> {
        let result = self.env.invoke(caller, view, slot, vec![]).map_err(err)?;
        if let CallOutcome::Pending(request) = &result
            && let Some(child) = iface_environment::stream_reply_child(request)
        {
            crate::handoff::bind(self.store.as_ref(), &child, input)?;
            self.activities.delegate_to_executor(&child);
        }
        Ok(result)
    }

    fn file_input_names(
        &self,
        view: &ObjectId,
        flow: &ObjectId,
        entry: iface_object::ContentHash,
    ) -> Result<Vec<String>, String> {
        // Slot numbers and the verifier cache belong to the submitting view.
        // Names are stable when the same interface is run on a later snapshot.
        let inputs = key("web-file-inputs", flow);
        if let Some(names) = read(self.store.as_ref(), &inputs)? {
            return Ok(names);
        }
        let Some(bindings) = self.env.fragment_bindings(view, entry).map_err(err)? else {
            return Ok(Vec::new());
        };
        let names: Vec<_> = bindings.into_iter().map(|binding| binding.name).collect();
        self.put(&inputs, &names, &[flow])?;
        Ok(names)
    }

    pub(super) fn start_file_run(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        view: &ObjectId,
        name: &str,
        source: &str,
        path: &str,
        capacity: u64,
    ) -> Result<CallOutcome, String> {
        let io = FileIo::parse(path, name)?;
        for (alias, _) in &io.inputs {
            new_slot(&*self.env, view, alias, TargetKind::Region)?;
        }
        match self.env.find(view, RESULT) {
            Err(EnvironmentError::Unknown) => {
                self.create_buffer(view, RESULT, "", capacity)?;
            }
            Ok(slot)
                if matches!(
                    self.env.resolve(view, slot).map_err(err)?.target,
                    Target::Region(_)
                ) => {}
            Ok(_) => return Err("work_result 已被绑定为其他类型".into()),
            Err(error) => return Err(err(error)),
        }
        let run_view = self.env.fork(view, ForkMode::TrialCopyOnWrite).map_err(err)?;
        let key = key("web-file-run", &caller.activity);
        let mut temporary = None;
        let mut sources = None;
        let result = (|| -> Result<CallOutcome, String> {
            self.bind_file_inputs(view, &run_view, &io, &mut sources)?;
            temporary = Some(self.bind_file_output(&run_view, capacity)?);
            self.env.boundary(&run_view).map_err(err)?;

            // The worker can run programs with different capacities in one assignment.
            // Verify constant offsets against this invocation's actual input and output regions.
            let interface = if source.is_empty() {
                let slot = self.env.find(view, name).map_err(err)?;
                let Target::Interface(interface) = self.env.resolve(view, slot).map_err(err)?.target
                else {
                    return Err("指定名字尚未绑定程序流接口".into());
                };
                interface
            } else {
                self.define_function(caller, input, view, &run_view, name, source)?.1
            };
            let Implementor::Stream { ref flow, entry, .. } = interface.implementor else {
                return Err("请指定本次委托的程序流接口".into());
            };
            if crate::handoff::lookup(self.store.as_ref(), flow)?.as_ref() != Some(input) {
                return Err("计算接口不属于本次委托".into());
            }
            let definition = if source.is_empty() { view } else { &run_view };
            let inputs = self.file_input_names(definition, flow, entry)?;
            // Every invocation sees the current inputs and an empty result. Only
            // this stream can write the private output before the return is captured.
            for binding in inputs {
                match self
                    .env
                    .find(&run_view, &binding)
                    .and_then(|slot| self.env.resolve(&run_view, slot))
                {
                    Ok(binding) if !matches!(binding.target, Target::Open(_)) => continue,
                    Ok(_) | Err(EnvironmentError::Unknown) => {
                        return Err(format!(
                            "接口 {name} 引用的 {binding} 尚未绑定。请在工作环境绑定该名字，再以相同 name 和空 source 调用 work.run_file。"
                        ));
                    }
                    Err(error) => return Err(err(error)),
                }
            }
            let slot = self.env.declare(&run_view, name, TargetKind::Interface, None).map_err(err)?;
            self.env
                .bind(
                    &run_view,
                    slot,
                    Target::Interface(Interface {
                        signature: interface.signature,
                        implementor: Implementor::Stream {
                            flow: flow.clone(),
                            entry,
                            environment: run_view.clone(),
                        },
                    }),
                )
                .map_err(err)?;
            self.env.boundary(&run_view).map_err(err)?;
            self.put(
                &key,
                &FileRun {
                    name: name.into(),
                    input: input.clone(),
                    view: run_view.clone(),
                    flow: flow.clone(),
                    path: path.into(),
                    output: temporary.clone(),
                    sources: sources.clone(),
                },
                &[input, &run_view, flow],
            )?;
            self.invoke_function(caller, input, &run_view, slot)
        })();
        if result.is_err() {
            self.release_file_run(&key, &run_view, temporary.as_ref(), sources.as_ref())?;
        }
        result
    }

    fn bind_file_inputs(
        &self, view: &ObjectId, run_view: &ObjectId, io: &FileIo, sources: &mut Option<ObjectId>,
    ) -> Result<(), String> {
        if io.inputs.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        let mut slices = Vec::with_capacity(io.inputs.len());
        for (name, path) in &io.inputs {
            let FileEntry::File(binding) = self.env.lookup_file(view, path).map_err(err)? else {
                return Err(format!("缺少计算输入文件 {path}"));
            };
            let Target::Region(region) = binding.target else {
                return Err(format!("计算输入 {path} 不是文件区域"));
            };
            let length = self.file_metadata.as_ref()
                .map_or(region.length, |metadata| metadata.committed_len(&region));
            let size = usize::try_from(length).map_err(err)?.checked_add(8).ok_or("输入长度溢出")?;
            let offset = bytes.len();
            bytes.try_reserve_exact(size).map_err(err)?;
            bytes.extend_from_slice(&length.to_le_bytes());
            bytes.resize(offset + size, 0);
            self.env.read_region(view, binding.slot, 0, &mut bytes[offset + 8..]).map_err(err)?;
            slices.push((self.env.find(run_view, name).map_err(err)?, offset as u64, size as u64));
        }
        // Aliases are private to this invocation. Prefix each snapshot with its
        // current byte length so a reused stream also handles growing or empty files.
        let backing = input_region(self.objects.as_ref(), bytes)?;
        *sources = Some(backing.object.clone());
        for (slot, offset, length) in slices {
            let region = Region { object: backing.object.clone(), offset, length };
            self.env.bind(run_view, slot, Target::Region(region)).map_err(err)?;
        }
        self.env.boundary(run_view).map_err(err)?;
        Ok(())
    }

    pub(super) fn bind_file_output(&self, view: &ObjectId, capacity: u64) -> Result<ObjectId, String> {
        let slot = self.env.find(view, RESULT).map_err(err)?;
        let output = self.zero_buffer(capacity)?;
        let object = output.object.clone();
        if let Err(error) = self.env.bind(view, slot, Target::Region(output)) {
            self.objects.delete(&object).map_err(err)?;
            return Err(err(error));
        }
        Ok(object)
    }

    fn zero_buffer(&self, capacity: u64) -> Result<iface_environment::Region, String> {
        let size = usize::try_from(capacity).map_err(err)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(err)?;
        bytes.resize(size, 0);
        input_region(self.objects.as_ref(), bytes)
    }

    pub(super) fn finish_file_run(
        &self,
        caller: &CallContext,
        input: &ObjectId,
        result: Result<Vec<Value>, CallError>,
    ) -> Result<Vec<Value>, CallError> {
        let k = key("web-file-run", &caller.activity);
        let Some(run) = read::<FileRun>(self.store.as_ref(), &k).map_err(CallError::Failed)? else {
            return result.and_then(|_| Err(CallError::Failed("缺少文件计算的执行记录".into())));
        };
        if run.input != *input {
            return Err(CallError::InvalidArguments);
        }
        let outcome = result.and_then(|values| {
            let [Value::U64(length), ..] = values.as_slice() else {
                return Err(CallError::InvalidArguments);
            };
            let length = *length;
            let assignment: Assignment = self.get(input).map_err(CallError::Failed)?;
            let parent = assignment
                .environment
                .as_ref()
                .ok_or(CallError::InvalidArguments)?;
            self.ordered(&assignment.message, || {
                if self
                    .current(&assignment.message)?
                    .as_ref()
                    .map(|h| &h.input)
                    != Some(input)
                {
                    return Err("这次转交已结束".into());
                }
                let io = FileIo::parse(&run.path, &run.name)?;
                let bytes = self.region_bytes(&run.view, RESULT, length)?;
                let fields = io.unpack(bytes)?;
                if io.outputs.len() > 1 {
                    for path in io.outputs.iter().filter(|p| p.starts_with('/')) {
                        for (i, _) in path.match_indices('/').skip(1) {
                            if matches!(self.env.lookup_file(parent, &path[..i]).map_err(err)?, FileEntry::File(_)) {
                                return Err(format!("计算输出的父路径不是目录 {}", &path[..i]));
                            }
                        }
                        if self.env.lookup_file(parent, path).map_err(err)? == FileEntry::Directory {
                            return Err(format!("计算输出路径是目录 {path}"));
                        }
                    }
                }
                let mut stdout = None;
                let mut results = Vec::new();
                for (path, field) in io.outputs.iter().zip(fields) {
                    if path == "stdout" {
                        stdout = Some(match String::from_utf8(field) {
                            Ok(text) => Value::Text(text),
                            Err(error) => Value::Bytes(error.into_bytes()),
                        });
                    } else {
                        let size = field.len() as u64;
                        let version = self.publish_snapshot(parent, path, field, iface_harness::publish_computed_file)?;
                        results.push((path.as_str(), version, size));
                        self.trace("computed-file", || {
                            json!({"message":assignment.message.to_string(),"input":input.to_string(),
                                "flow":run.flow.to_string(),"name":run.name,"path":path,"bytes":size})
                        });
                    }
                }
                self.record_outputs(input, parent, &run.name, &run.flow, results)?;
                // The stream ABI returns four words. Its worker observer presents
                // captured stdout to the caller after the stream has returned.
                Ok(stdout.map_or(values, |value| vec![value]))
            })
            .map_err(CallError::Failed)
        });
        self.release_file_run(&k, &run.view, run.output.as_ref(), run.sources.as_ref())
            .map_err(CallError::Failed)?;
        outcome
    }

    fn release_file_run(
        &self,
        key: &ObjectId,
        view: &ObjectId,
        output: Option<&ObjectId>,
        sources: Option<&ObjectId>,
    ) -> Result<(), String> {
        if let Err(error) = self.env.destroy(view)
            && error != EnvironmentError::Unknown
        {
            return Err(err(error));
        }
        for object in output.into_iter().chain(sources) {
            if let Err(error) = self.objects.delete(object)
                && error != iface_object::ObjectError::NotFound {
                return Err(err(error));
            }
        }
        match self.store.delete(key) {
            Ok(()) | Err(iface_object::ObjectError::NotFound) => Ok(()),
            Err(error) => Err(err(error)),
        }
    }

    pub(super) fn discard_pending_computation(
        &self,
        caller: &CallContext,
        input: &ObjectId,
    ) -> Result<(), String> {
        let key = key("web-file-run", &caller.activity);
        if let Some(run) = read::<FileRun>(self.store.as_ref(), &key)?
            && run.input == *input
        {
            self.release_file_run(&key, &run.view, run.output.as_ref(), run.sources.as_ref())?;
        }
        self.recorded_scalar(input, caller, false)
    }
}

// Recreate the persisted return boundary with a real trial environment and output region.
#[cfg(test)]
pub(super) fn pending_file(
    d: &Desk,
    caller: &CallContext,
    input: &ObjectId,
    parent: &ObjectId,
    path: &str,
    bytes: &[u8],
) -> (ObjectId, ObjectId) {
    let view = d.env.fork(parent, ForkMode::TrialCopyOnWrite).unwrap();
    let output = input_region(d.objects.as_ref(), bytes).unwrap();
    let id = output.object.clone();
    let slot = d
        .env
        .declare(&view, "work_result", TargetKind::Region, None)
        .unwrap();
    d.env.bind(&view, slot, Target::Region(output)).unwrap();
    d.env.boundary(&view).unwrap();
    let run = key("web-file-run", &caller.activity);
    let flow = d.new_id("stream").unwrap();
    d.put(
        &run,
        &FileRun {
            view: view.clone(),
            flow: flow.clone(),
            input: input.clone(),
            output: Some(id.clone()),
            sources: None,
            path: path.into(),
            name: "count".into(),
        },
        &[input, &view, &flow],
    )
    .unwrap();
    (run, id)
}
