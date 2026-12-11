#![no_std]
#![forbid(unsafe_code)]
//! Program-driven echo on a real wake activity. The original and the input
//! context are distinct objects joined by the recorded handoff.
extern crate alloc;
use alloc::{format, string::String, sync::Arc, vec::Vec};
use iface_context::{Contexts, OpenSegment, Part, Segment, SegmentKind};
use iface_display::{
    ConversationOutputs, ConversationRecords, ProjectionKind, TextOutput, VersionedProjection,
};
use iface_event::{Event, MESSAGE_KIND};
use iface_harness::{Continuation, Harness, Input, Step};
use iface_kernel::{CallContext, Value};
use iface_object::{ObjectId, ObjectVersion};

pub trait Observer: Send + Sync {
    fn wake(&self, caller: &CallContext, event: &Event, original: &ObjectId);
    fn reply(
        &self,
        caller: &CallContext,
        original: &ObjectId,
        output: &ObjectVersion,
        text: String,
    );
}
pub struct Echo {
    pub contexts: Arc<dyn Contexts>,
    pub records: Arc<dyn ConversationRecords>,
    pub outputs: Arc<dyn ConversationOutputs>,
    pub observer: Arc<dyn Observer>,
}
fn user_text(segment: OpenSegment) -> Result<String, String> {
    if segment.kind != SegmentKind::User {
        return Err("Input transfer is missing user message".into());
    }
    let mut text = String::new();
    for part in segment.parts {
        if let Part::Text(s) = part {
            text.push_str(&s);
        }
    }
    if text.is_empty() {
        return Err("The input transfer has no text".into());
    }
    Ok(text)
}

/// Read the user segment referenced by a conversation handoff.
pub fn input_text(contexts: &dyn Contexts, id: &ObjectId) -> Result<String, String> {
    let view = contexts.view(id, &[0]).map_err(|e| format!("{e:?}"))?;
    let segment = view.segments.into_iter().next().ok_or("Missing user fragment")?;
    user_text(match segment {
        Segment::Open(s) => s,
        Segment::Sealed { hash, .. } => contexts.resolve(hash).map_err(|e| format!("{e:?}"))?,
    })
}
impl Harness for Echo {
    fn step(&self, input: Input) -> Result<Step, String> {
        for event in &input.events {
            if event.kind != MESSAGE_KIND || !event.related.contains(&input.caller.agent) {
                continue;
            }
            let Value::Object(id) = &event.content else {
                return Err("Missing transfer input".into());
            };
            let link = self
                .records
                .handoff_for_input(id)
                .map_err(|e| format!("{e:?}"))?
                .ok_or("No transfer relationship found")?;
            if link.recipient != input.caller.agent {
                return Err("The target of transfer does not match the wake-up object".into());
            }
            self.observer.wake(&input.caller, event, &link.message);
            let text = input_text(self.contexts.as_ref(), id)?;
            let output = self
                .outputs
                .write_output(
                    None,
                    TextOutput {
                        text: text.clone(),
                        displays: Vec::new(),
                    },
                )
                .map_err(|e| format!("{e:?}"))?;
            self.records
                .project_version(VersionedProjection {
                    handoff: link.clone(),
                    kind: ProjectionKind::Reply,
                    content: output.clone(),
                })
                .map_err(|e| format!("{e:?}"))?;
            self.observer
                .reply(&input.caller, &link.message, &output, text);
        }
        Ok(Step {
            calls: Vec::new(),
            continuation: Continuation::Finished,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn echo_preserves_split_user_text_and_rejects_non_user_segments() {
        let mut s = OpenSegment {
            kind: SegmentKind::User,
            parts: alloc::vec![Part::Text("  回".into()), Part::Text("显\n".into())],
        };
        assert_eq!(user_text(s.clone()).unwrap(), "  回显\n");
        s.kind = SegmentKind::Tool;
        assert!(user_text(s).is_err());
    }
}
