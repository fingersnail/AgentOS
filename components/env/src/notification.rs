use alloc::{format, string::String, vec, vec::Vec};
use iface_activity::ResumeState;
use iface_environment::{Access, BindingMissing, Slot, Target, TargetKind};
use iface_event::{Attribute, Cause, Event};
use iface_kernel::Value;
use iface_object::ObjectId;
use iface_platform::{Entropy, PlatformError};

pub const ENVIRONMENT_MISSING: &str = "environment.missing";
pub const BINDING_CHANGED: &str = "environment.binding_changed";

pub(crate) enum Notice {
    Missing {
        slot: Slot,
        missing: BindingMissing,
        summary: String,
    },
    Changed {
        environment: ObjectId,
        slot: Slot,
        name: String,
        operation: &'static str,
        transition: Option<(Option<Target>, Option<Target>)>,
    },
}

pub(crate) struct PendingEvent {
    notice: Notice,
    time_ns: u64,
    cpu: u32,
    id: Option<ObjectId>,
}

fn attr(name: &str, value: Value) -> Attribute {
    Attribute {
        name: name.into(),
        value,
    }
}

pub(crate) fn summary(m: &BindingMissing, resume: &ResumeState) -> String {
    let at = match resume {
        ResumeState::Linux { pc, registers } => format!(
            "Linux instruction address {pc:#x}, register {:?}",
            &registers[..registers.len().min(4)]
        ),
        ResumeState::System { step, .. } => format!("System program steps {step}"),
        ResumeState::Stream {
            fragment,
            instruction,
            frame,
        } => format!(
            "Fragment {:02x?} instruction {instruction}, integer frame {:?}",
            fragment.0, frame.registers
        ),
    };
    let kind = match m.expected {
        TargetKind::Region => "region",
        TargetKind::Interface => "interface",
    };
    let access = match &m.access {
        Access::Memory {
            offset,
            length,
            write,
        } => format!(
            "{} offset {offset} starting {length} bytes",
            if *write { "Write" } else { "Read" }
        ),
        Access::Call(args) => format!("Call parameter {args:?}"),
        Access::OpenPath(path) => format!("Open path {path:?}"),
    };
    let env = &m.environment;
    let activity = &m.activity;
    let name = &m.name;
    format!(
        "Activity {activity} at {at} is waiting for {kind} {name:?} in environment {env} and needs {access}. Inspect the slot with env.resolve({env}, {name:?}). Bind it with env.bind({env}, {name:?}, target JSON text) to retry."
    )
}

impl PendingEvent {
    pub(crate) fn new(notice: Notice, time_ns: u64, cpu: u32) -> Self {
        Self {
            notice,
            time_ns,
            cpu,
            id: None,
        }
    }

    pub(crate) fn measurement(&self) -> Option<iface_measure::Record> {
        let (kind, env, activity, slot) = match &self.notice {
            Notice::Missing { slot, missing, .. } => (
                "environment.missing",
                &missing.environment,
                Some(missing.activity.clone()),
                slot,
            ),
            Notice::Changed {
                environment,
                slot,
                operation: "filled",
                ..
            } => ("environment.binding_filled", environment, None, slot),
            _ => return None,
        };
        Some(iface_measure::Record {
            time_ns: self.time_ns,
            cpu: self.cpu,
            kind: kind.into(),
            object: Some(env.clone()),
            activity,
            cause: self.id.clone(),
            value: u64::from(*slot),
        })
    }

    /// Retain the ID across retries so an already accepted event can be
    /// recognized by the event service.
    pub(crate) fn event(&mut self, entropy: &dyn Entropy) -> Result<Event, PlatformError> {
        if self.id.is_none() {
            self.id = Some(ObjectId::generate("event", entropy)?);
        }
        let (kind, source, related, cause, slot, name, mut attributes) = match &self.notice {
            Notice::Changed {
                environment,
                slot,
                name,
                operation,
                transition,
            } => (
                BINDING_CHANGED,
                environment,
                Vec::new(),
                None,
                slot,
                name,
                {
                    let mut attrs = vec![attr("operation", Value::Text((*operation).into()))];
                    if let Some((before, after)) = transition {
                        for (name, target) in [("before", before), ("after", after)] {
                            let value = target.as_ref().map_or(Value::Unit, |t| {
                                Value::Text(alloc::string::ToString::to_string(&crate::tools::target_json(t, None)))
                            });
                            attrs.push(attr(name, value));
                        }
                    }
                    attrs
                },
            ),
            Notice::Missing {
                slot,
                missing,
                summary,
            } => {
                let expected = match missing.expected {
                    TargetKind::Region => "region",
                    TargetKind::Interface => "interface",
                };
                let mut attrs = vec![
                    attr("expected", Value::Text(expected.into())),
                    attr("summary", Value::Text(summary.clone())),
                ];
                match &missing.access {
                    Access::Memory {
                        offset,
                        length,
                        write,
                    } => {
                        attrs.push(attr("access", Value::Text("memory".into())));
                        attrs.push(attr("offset", Value::U64(*offset)));
                        attrs.push(attr("length", Value::U64(*length)));
                        attrs.push(attr("write", Value::Bool(*write)));
                    }
                    Access::Call(args) => {
                        attrs.push(attr("access", Value::Text("call".into())));
                        for (index, arg) in args.iter().enumerate() {
                            attrs.push(Attribute {
                                name: format!("argument.{index}"),
                                value: arg.clone(),
                            });
                        }
                    }
                    Access::OpenPath(path) => {
                        attrs.push(attr("access", Value::Text("open_path".into())));
                        attrs.push(attr("path", Value::Text(path.clone())));
                    }
                }
                (
                    ENVIRONMENT_MISSING,
                    &missing.environment,
                    vec![missing.activity.clone()],
                    Some(Cause::Activity(missing.activity.clone())),
                    slot,
                    &missing.name,
                    attrs,
                )
            }
        };
        attributes.push(attr("slot", Value::U64((*slot).into())));
        attributes.push(attr("name", Value::Text(name.clone())));
        Ok(Event {
            id: self.id.clone().ok_or(PlatformError::Unavailable)?,
            kind: kind.into(),
            source: source.clone(),
            related,
            time_ns: self.time_ns,
            cause,
            attributes,
            content: Value::Unit,
        })
    }
}
