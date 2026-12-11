use super::*;

pub(super) const PROGRESS: CallSpec = CallSpec {
    name: "progress.publish",
    description: "Send the progress text selected by the worker to the front end, return the public output ID and version.",
    parameters: &[("text", ValueType::Text, "Visible progress to the user")],
    returns: &[ValueType::Object, ValueType::U64],
};

pub(super) const PUBLISH: CallSpec = CallSpec {
    name: "display.publish",
    description: "Display an interactive web page in the right-side presentation area of the user interface as the report for this task, and return the presentation ID. Use diagrams, step-by-step demonstrations, charts, or tables to explain the results, tailored to this problem. The HTML is a self-contained UTF-8 text that cannot reference external resources, and use /display-bridge.js to send user operations.",
    parameters: &[
        ("environment", ValueType::Object, "Environment ID used by this page"),
        ("title", ValueType::Text, "Show title"),
        ("entry_html", ValueType::Text, "Complete index.html"),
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
            .ok_or("Publisher has no worker input")?;
        let work: Assignment = self.get(&input)?;
        if work.recipient != caller.agent
            || self.current(&work.message)?.as_ref().map(|h| &h.input) != Some(&input)
        {
            return Err("This handover has ended".into());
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
