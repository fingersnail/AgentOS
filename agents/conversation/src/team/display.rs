use super::*;

pub(super) const PROGRESS: CallSpec = CallSpec {
    name: "progress.publish",
    description: "把承接者选定的进度文字发给门面，返回公开输出的 ID 和版本。",
    parameters: &[("text", ValueType::Text, "对用户可见的进度")],
    returns: &[ValueType::Object, ValueType::U64],
};

pub(super) const PUBLISH: CallSpec = CallSpec {
    name: "display.publish",
    description: "把一个交互式网页发布到用户界面右侧的展示区，作为这次委托的汇报，返回展示 ID。用图示、分步演示、图表或表格把结果讲明白，内容按这次的问题制作。HTML 是自包含的 UTF-8 文本，不能引用外部资源，使用 /display-bridge.js 发送用户操作。",
    parameters: &[
        ("environment", ValueType::Object, "此版本网页使用的环境 ID"),
        ("title", ValueType::Text, "展示标题"),
        ("entry_html", ValueType::Text, "完整的 index.html"),
    ],
    returns: &[ValueType::Object],
};
impl Desk {
    pub fn display_input(&self, revision: &ObjectVersion) -> Result<Option<ObjectId>, String> {
        self.linked(
            &format!("web-display-input-{}", revision.version),
            &revision.id,
        )
    }
    fn publish(
        &self,
        caller: &CallContext,
        environment: &ObjectId,
        title: &str,
        html: &str,
    ) -> Result<ObjectId, String> {
        let input = crate::handoff::lookup(self.store.as_ref(), &caller.activity)?
            .ok_or("发布者没有承接输入")?;
        let work: Assignment = self.get(&input)?;
        if work.recipient != caller.agent
            || self.current(&work.message)?.as_ref().map(|h| &h.input) != Some(&input)
        {
            return Err("这次转交已结束".into());
        }
        let last: Option<Link> = read(self.store.as_ref(), &key("web-input-display", &input))?;
        let package = self
            .packages
            .pack(vec![(
                "index.html".into(),
                DisplayAsset {
                    media_type: "text/html; charset=utf-8".into(),
                    body: html.as_bytes().to_vec(),
                },
            )])
            .map_err(err)?;
        let display = self
            .displays
            .publish(
                &caller.agent,
                environment,
                package,
                last.as_ref().map(|l| &l.revision.id),
            )
            .map_err(err)?;
        let link = Link {
            revision: display.revision,
            title: title.into(),
        };
        self.put(
            &key(
                &format!("web-title-{}", link.revision.version),
                &link.revision.id,
            ),
            &link.title,
            &[&link.revision.id],
        )?;
        self.link(
            &format!("web-display-input-{}", link.revision.version),
            &link.revision.id,
            &input,
        )?;
        self.put(
            &key("web-input-display", &input),
            &link,
            &[&input, &link.revision.id],
        )?;
        self.timing(&work.message, "published");
        self.trace("display",|| json!({"owner":caller.agent.to_string(),"input":input.to_string(),"revision":wire_revision(&link.revision)}));
        Ok(link.revision.id)
    }
}
impl KernelInterface for Desk {
    fn invoke(&self, caller: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        if matches!(
            call.name.as_str(),
            "work.declare_delivery"
                | "work.compute"
                | "work.buffer"
                | "work.save"
                | "work.run_file"
        ) {
            return self.work_tool(caller, call);
        }
        if call.name == PROGRESS.name {
            let [Value::Text(text)] = call.arguments.as_slice() else {
                return Err(CallError::InvalidArguments);
            };
            if text.trim().is_empty() {
                return Err(CallError::InvalidArguments);
            }
            let input = crate::handoff::lookup(self.store.as_ref(), &caller.activity)
                .map_err(CallError::Failed)?
                .ok_or(CallError::InvalidArguments)?;
            let output = self
                .report(caller, &input, text, false)
                .map_err(CallError::Failed)?
                .ok_or(CallError::InvalidArguments)?;
            return Ok(CallOutcome::Returned(vec![
                Value::Object(output.id),
                Value::U64(output.version),
            ]));
        }
        if call.name != PUBLISH.name {
            return Err(CallError::UnknownInterface);
        }
        let [
            Value::Object(environment),
            Value::Text(title),
            Value::Text(html),
        ] = call.arguments.as_slice()
        else {
            return Err(CallError::InvalidArguments);
        };
        if title.trim().is_empty() || html.trim().is_empty() {
            return Err(CallError::InvalidArguments);
        }
        self.publish(caller, environment, title, html)
            .map(|id| CallOutcome::Returned(vec![Value::Object(id)]))
            .map_err(CallError::Failed)
    }
}
