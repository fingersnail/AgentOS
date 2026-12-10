//! Authorize a worker call against its current assignment before it changes bindings or starts a stream.
use super::*;
use iface_environment::{EnvironmentError, Slot, Target, TargetKind};

pub(super) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c == '.' || c.is_alphanumeric())
}

pub(super) fn new_slot(
    env: &dyn Environments,
    view: &ObjectId,
    name: &str,
    kind: TargetKind,
) -> Result<Slot, String> {
    if !valid_name(name) {
        return Err("名字须符合 stream.isa 的标识符规则".into());
    }
    match env.find(view, name) {
        Ok(slot) if env.resolve(view, slot).map_err(err)?.target == Target::Open(kind) => Ok(slot),
        Ok(_) if kind == TargetKind::Interface => Err(format!(
            "名字 {name} 已绑定。修改源码请选新接口名。用 work.run_file 修正文件时沿用原交付路径，新接口成功执行后会替换该路径的结果。"
        )),
        Ok(_) => Err(format!("名字 {name} 已绑定，请使用已有绑定或选择新名")),
        Err(EnvironmentError::Unknown) => env.declare(view, name, kind, None).map_err(err),
        Err(error) => Err(err(error)),
    }
}

impl Desk {
    pub(super) fn work_tool(
        &self,
        caller: &CallContext,
        call: Call,
    ) -> Result<CallOutcome, CallError> {
        let activity = self
            .activities
            .get_shared(&caller.activity)
            .map_err(|_| CallError::InvalidArguments)?;
        let start = &activity.start;
        let input = start
            .input
            .as_ref()
            .filter(|id| id.kind == "web-input")
            .ok_or(CallError::InvalidArguments)?;
        let work: Assignment = self.get(input).map_err(CallError::Failed)?;
        let view = &start.environment;
        if start.agent != caller.agent
            || work.recipient != caller.agent
            || work.environment.as_ref() != Some(view)
        {
            return Err(CallError::InvalidArguments);
        }
        // Preparation is serialized with reassignment. A stream invocation returns
        // its pending request immediately, before releasing the message writer.
        self.ordered(&work.message, || {
            if self.current(&work.message)?.as_ref().map(|h| &h.input) != Some(input) {
                return Err("这次转交已结束".into());
            }
            if matches!(call.name.as_str(), "work.run_file" | "work.compute") {
                self.check_compute_mode(input)?;
            }
            match (call.name.as_str(), call.arguments.as_slice()) {
                ("work.declare_delivery", [Value::Text(mode), Value::Text(outputs)]) => {
                    self.declare_delivery(input, mode, outputs)
                }
                ("work.compute", [Value::Text(name), Value::Text(source)]) => {
                    self.call_fragment(caller, input, view, name, source)
                }
                ("work.buffer", [Value::Text(name), Value::Text(text), Value::U64(capacity)]) => {
                    self.create_buffer(view, name, text, *capacity)
                }
                (
                    "work.run_file",
                    [
                        Value::Text(name),
                        Value::Text(source),
                        Value::Text(path),
                        Value::U64(capacity),
                    ],
                ) => self.start_file_run(caller, input, view, name, source, path, *capacity),
                ("work.save", [Value::Text(region), Value::U64(length), Value::Text(path)]) => {
                    self.save_region(view, region, *length, path)
                }
                _ => Err("参数与工具签名不符".into()),
            }
        })
        .map_err(CallError::Failed)
    }
}
