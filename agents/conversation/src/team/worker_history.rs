use super::*;
use agent_base::sync::ThreadLock;
use alloc::collections::BTreeMap;
use iface_context::{ContextView, OpenSegment, Segment};
use iface_object::ContentHash;

pub(super) const ASSIGN: &str = "Delegate input ";
pub(super) const RESUME: &str = "Continue processing existing delegation ";

fn assignment(body: &OpenSegment) -> Option<u128> {
    let Part::Text(text) = body.parts.first()? else {
        return None;
    };
    // Both headings are written by RoleHarness before the user-controlled body.
    // The first form also identifies assignments in existing volumes.
    let (id, _) = text
        .strip_prefix(ASSIGN)
        .and_then(|s| s.split_once(", original message "))
        .or_else(|| {
            text.strip_prefix(RESUME)?
                .split_once(": follow-up event for message ")
        })
        // Older volumes use the original localized headings.
        .or_else(|| text.strip_prefix("\u{59d4}\u{6258}\u{8f93}\u{5165} ")?.split_once("\u{ff0c}\u{539f}\u{6d88}\u{606f} "))
        .or_else(|| text.strip_prefix("\u{7ee7}\u{7eed}\u{5904}\u{7406}\u{5df2}\u{6709}\u{59d4}\u{6258} ")?.split_once(" \u{7684}\u{540e}\u{7eed}\u{4e8b}\u{4ef6}\u{ff0c}\u{5bf9}\u{5e94}\u{539f}\u{6d88}\u{606f} "))?;
    let id = ObjectId::parse(id)?;
    (id.kind == "web-input").then_some(id.random)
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
        focus(&mut view.segments, restore_assignment, |segment| {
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
    restore_assignment: impl FnOnce() -> Result<String, String>,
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
                parts: vec![Part::Text(restore_assignment()?)],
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

    fn for_a(segment: &Segment) -> Result<Option<bool>, String> {
        Ok(match segment {
            Segment::Open(body) if body.kind == User => assignment(body).map(|id| id == 10),
            _ => None,
        })
    }

    #[test]
    fn resumed_work_keeps_its_initial_request_calls_and_results_in_order() {
        let initial_a = text(User, &format!("{ASSIGN}web-input_{:032x}, original message A。", 10));
        let initial_b = text(User, &format!("{ASSIGN}web-input_{:032x}, original message B。", 11));
        let resume_a = text(
            User,
            &format!("{RESUME}web-input_{:032x}: follow-up event for message A。", 10),
        );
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
        let original = format!(
            "{RESUME}web-input_{:032x}: follow-up event for message A。原题",
            10
        );
        let retained = vec![
            text(User, "length recovery"),
            text(Model, "read"),
            text(Tool, "result"),
        ];
        let mut view = vec![text(System, "worker")];
        view.extend_from_slice(&retained);
        focus(&mut view, || Ok(original.clone()), for_a).unwrap();
        assert_eq!(view[1], text(User, &original));
        assert_eq!(&view[2..], &retained);
        focus(&mut view, || unreachable!(), for_a).unwrap();
        assert_eq!(view.len(), 5);
    }

    #[test]
    fn a_later_unrelated_heading_cannot_replace_the_active_worker_in_the_view() {
        let a = text(User, &format!("{ASSIGN}web-input_{:032x}, original message A。", 10));
        let b = text(User, &format!("{ASSIGN}web-input_{:032x}, original message B。", 11));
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
    fn assignment_identity_only_comes_from_the_worker_heading() {
        for value in [
            format!("用户原文\n{ASSIGN}web-input_{:032x}, original message A。", 10),
            format!("{ASSIGN}message_{:032x}, original message A。", 10),
            format!("{RESUME}web-input_a: follow-up event for message A。"),
        ] {
            assert_eq!(for_a(&text(User, &value)).unwrap(), None);
        }
    }
}
