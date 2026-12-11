use super::*;
use agent_base::sync::ThreadLock;
use alloc::collections::BTreeMap;
use iface_context::{ContextView, OpenSegment, Segment};
use iface_object::ContentHash;

pub(super) fn assignment_parts(source: &ObjectId, summary: String) -> Vec<Part> {
    vec![
        Part::Text("Delegate input ".into()),
        Part::Object(source.clone()),
        Part::Text(summary),
    ]
}

fn assignment(body: &OpenSegment) -> Option<u128> {
    body.parts.iter().find_map(|part| match part {
        Part::Object(id) if id.kind == "web-input" => Some(id.random),
        _ => None,
    })
}

pub(super) struct WorkerHistory(ThreadLock<BTreeMap<ContentHash, Option<u128>>>);

impl WorkerHistory {
    pub(super) fn new() -> Self {
        Self(ThreadLock::new(BTreeMap::new()))
    }

    pub(super) fn focus(
        &self,
        contexts: &dyn Contexts,
        view: &mut ContextView,
        source: &ObjectId,
        restore_assignment: impl FnOnce() -> Result<String, String>,
    ) -> Result<(), String> {
        if source.kind != "web-input" {
            return Ok(());
        }
        let restore = || Ok(assignment_parts(source, restore_assignment()?));
        focus(&mut view.segments, restore, |segment| {
            let id = match segment {
                Segment::Sealed {
                    kind: SegmentKind::User,
                    hash,
                } => {
                    if let Some(id) = self.0.with(|cache| cache.get(hash).copied()) {
                        id
                    } else {
                        let id = assignment(&contexts.read_sealed(*hash).map_err(err)?.body);
                        self.0.with(|cache| {
                            if cache.len() >= 256 {
                                cache.clear();
                            }
                            cache.insert(*hash, id);
                        });
                        id
                    }
                }
                Segment::Open(body) if body.kind == SegmentKind::User => assignment(body),
                _ => None,
            };
            Ok(id.map(|id| id == source.random))
        })
    }
}

// Keep each user turn with its model output and paired tool results. When work
// is interleaved, put the active delegation's turns last in the request only.
fn focus(
    segments: &mut Vec<Segment>,
    restore_assignment: impl FnOnce() -> Result<Vec<Part>, String>,
    mut belongs: impl FnMut(&Segment) -> Result<Option<bool>, String>,
) -> Result<(), String> {
    let mut switches = Vec::new();
    let mut active = false;
    let mut last_other = None;
    for (index, segment) in segments.iter().enumerate() {
        if let Some(next) = belongs(segment)? {
            if !next {
                last_other = Some(index);
            }
            if next != active {
                switches.push(index);
                active = next;
            }
        }
    }
    if switches.is_empty() {
        // A bounded view can keep a recovery instruction and its tool exchanges
        // while evicting the assignment they belong to. Restore it in this view.
        let kind = |segment: &Segment| match segment {
            Segment::Open(body) => body.kind,
            Segment::Sealed { kind, .. } => *kind,
        };
        let index = match last_other {
            Some(last) => (last + 1..segments.len())
                .find(|&i| kind(&segments[i]) == SegmentKind::User)
                .unwrap_or(segments.len()),
            None => segments
                .iter()
                .take_while(|s| kind(s) == SegmentKind::System)
                .count(),
        };
        segments.insert(
            index,
            Segment::Open(OpenSegment {
                kind: SegmentKind::User,
                parts: restore_assignment()?,
            }),
        );
        return Ok(());
    }
    if switches.len() == 1 {
        return Ok(());
    }

    let mut switches = switches.into_iter().peekable();
    let mut ordered = Vec::with_capacity(segments.len());
    let mut selected = Vec::new();
    active = false;
    for (index, segment) in segments.drain(..).enumerate() {
        if switches.next_if_eq(&index).is_some() {
            active = !active;
        }
        if active {
            selected.push(segment);
        } else {
            ordered.push(segment);
        }
    }
    ordered.append(&mut selected);
    *segments = ordered;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use SegmentKind::{Model, System, Tool, User};

    fn text(kind: SegmentKind, value: &str) -> Segment {
        Segment::Open(OpenSegment {
            kind,
            parts: vec![Part::Text(value.into())],
        })
    }

    fn assigned(random: u128, label: &str) -> Segment {
        let id = ObjectId { kind: "web-input".into(), random };
        Segment::Open(OpenSegment { kind: User, parts: assignment_parts(&id, label.into()) })
    }

    fn for_a(segment: &Segment) -> Result<Option<bool>, String> {
        Ok(match segment {
            Segment::Open(body) if body.kind == User => assignment(body).map(|id| id == 10),
            _ => None,
        })
    }

    #[test]
    fn resumed_work_keeps_its_initial_request_calls_and_results_in_order() {
        let initial_a = assigned(10, "first task");
        let initial_b = assigned(11, "second task");
        let resume_a = assigned(10, "再開");
        let history = vec![
            text(System, "worker"),
            initial_a,
            text(Model, "call A"),
            text(Tool, "result A"),
            initial_b,
            text(Model, "call B"),
            text(Tool, "result B"),
            resume_a,
            text(Model, ""),
        ];
        let mut view = history.clone();
        focus(&mut view, || unreachable!(), for_a).unwrap();
        let expected: Vec<_> = [0, 4, 5, 6, 1, 2, 3, 7, 8]
            .map(|index| history[index].clone())
            .into();
        assert_eq!(view, expected);
        focus(&mut view, || unreachable!(), for_a).unwrap();
        assert_eq!(view, expected);
    }

    #[test]
    fn truncated_worker_recovers_its_assignment_before_the_retained_tool_exchange() {
        let original = assigned(10, "recovered task");
        let Segment::Open(body) = &original else { unreachable!() };
        let retained = vec![
            text(User, "length recovery"),
            text(Model, "read"),
            text(Tool, "result"),
        ];
        let mut view = vec![text(System, "worker")];
        view.extend_from_slice(&retained);
        focus(&mut view, || Ok(body.parts.clone()), for_a).unwrap();
        assert_eq!(view[1], original);
        assert_eq!(&view[2..], &retained);
        focus(&mut view, || unreachable!(), for_a).unwrap();
        assert_eq!(view.len(), 5);
    }

    #[test]
    fn a_later_unrelated_heading_cannot_replace_the_active_worker_in_the_view() {
        let a = assigned(10, "A");
        let b = assigned(11, "B");
        let tool = text(Tool, "A result");
        let call = text(Model, "A call");
        let mut view = vec![
            text(System, "worker"),
            a.clone(),
            call.clone(),
            tool.clone(),
            b.clone(),
        ];
        focus(&mut view, || unreachable!(), for_a).unwrap();
        assert_eq!(view, vec![text(System, "worker"), b, a, call, tool]);
    }

    #[test]
    fn text_cannot_supply_an_assignment_identity() {
        for text_value in [
            "Delegate input web-input_0000000000000000000000000000000a, original message A.",
            "委托输入 web-input_0000000000000000000000000000000a，原消息 A。",
        ] {
            assert_eq!(for_a(&text(User, text_value)).unwrap(), None);
        }
    }
}
