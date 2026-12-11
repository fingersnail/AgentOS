use alloc::{format, string::String, vec::Vec};
use iface_context::{ContextView, Contexts, Part, PinnedSnapshot, SegmentKind};
use iface_event::Event;
use iface_kernel::Value;
use iface_model::value_json;
use iface_object::ObjectId;
use serde_json::{Value as Json, json};

use crate::failure;

pub(crate) fn window_view(
    contexts: &dyn Contexts,
    id: &ObjectId,
    budget: Option<usize>,
) -> Result<(ContextView, PinnedSnapshot), String> {
    let snapshot = contexts.snapshot_pinned(id).map_err(failure)?;
    let rows = &snapshot.segments;
    let segments = match budget {
        Some(budget) if snapshot.bytes() > budget => bounded_window(contexts, rows, budget)?,
        _ => rows.iter().map(|row| row.segment.clone()).collect(),
    };
    Ok((
        ContextView {
            context: id.clone(),
            segments,
        },
        snapshot,
    ))
}

/// Preserve the system prefix and the latest user input. Evict older complete
/// turns first, then whole assistant/tool exchanges within an oversized turn.
fn window(rows: &[iface_context::SegmentInfo], budget: usize) -> Vec<&iface_context::SegmentInfo> {
    use iface_context::Segment;
    let kind = |i: usize| match &rows[i].segment {
        Segment::Sealed { kind, .. } => *kind,
        Segment::Open(body) => body.kind,
    };
    let users: Vec<_> = (0..rows.len())
        .filter(|&i| kind(i) == SegmentKind::User)
        .collect();
    let Some(&last) = users.last() else {
        return rows.iter().collect();
    };
    let first = users[0];
    let bytes = |range: core::ops::Range<usize>| rows[range].iter().map(|r| r.bytes).sum::<usize>();
    let mut left = budget.saturating_sub(bytes(0..first) + rows[last].bytes);
    let mut tail = rows.len();
    // An empty writable model tail follows the latest tool result. Keep the
    // most recent nonempty exchange even if a single tool result exceeds budget.
    let mut have_exchange = false;
    for start in (last + 1..rows.len())
        .rev()
        .filter(|&i| kind(i) == SegmentKind::Model)
    {
        let cost = bytes(start..tail);
        if cost > left && have_exchange {
            break;
        }
        left = left.saturating_sub(cost);
        have_exchange |= cost != 0;
        tail = start;
    }
    let mut begin = last;
    if tail == last + 1 {
        for &previous in users[..users.len() - 1].iter().rev() {
            let cost = bytes(previous..begin);
            if cost > left {
                break;
            }
            left -= cost;
            begin = previous;
        }
    }
    rows[..first]
        .iter()
        .chain(&rows[begin..=last])
        .chain(&rows[tail..])
        .collect()
}

// The last exchange can contain several multi-megabyte listings. Keep call IDs
// and the original transcript, but give each tool a share of the model view.
fn bounded_window(
    contexts: &dyn Contexts,
    rows: &[iface_context::SegmentInfo],
    budget: usize,
) -> Result<Vec<iface_context::Segment>, String> {
    use iface_context::{OpenSegment, Segment};
    let selected = window(rows, budget);
    let is_tool = |r: &iface_context::SegmentInfo| match &r.segment {
        Segment::Sealed { kind, .. } => *kind == SegmentKind::Tool,
        Segment::Open(body) => body.kind == SegmentKind::Tool,
    };
    let bytes: usize = selected.iter().map(|r| r.bytes).sum();
    // window() already evicted older exchanges. A mandatory input or call
    // larger than the entire window must travel intact with its replies.
    // Charging it again here would clip even a short JSON acknowledgement.
    let fixed: usize = selected
        .iter()
        .filter(|r| !is_tool(r) && r.bytes <= budget)
        .map(|r| r.bytes)
        .sum();
    let tools = selected.iter().filter(|r| is_tool(r)).count();
    let share = budget.saturating_sub(fixed) / tools.max(1);
    selected
        .into_iter()
        .map(|r| {
            if bytes <= budget || !is_tool(r) || r.bytes <= share {
                return Ok(r.segment.clone());
            }
            let resolved;
            let body = match &r.segment {
                Segment::Open(body) => body,
                Segment::Sealed { hash, .. } => {
                    resolved = contexts.read_sealed(*hash).map_err(failure)?;
                    &resolved.body
                }
            };
            let mut parts = Vec::with_capacity(body.parts.len());
            for part in &body.parts {
                if let Part::Bytes(raw) = part {
                    let mut result: Json = serde_json::from_slice(raw).map_err(failure)?;
                    if let Some(content) = result.get_mut("content")
                        && let Some(text) = content.as_str()
                    {
                        // Leave room for the indication and JSON quoting in the view.
                        let end = text.floor_char_boundary((share / 2).min(text.len()));
                        if end < text.len() {
                            *content = Json::String(format!(
                                "{}\n[tool output truncated: {} bytes total]",
                                &text[..end],
                                text.len()
                            ));
                            parts.push(Part::Bytes(serde_json::to_vec(&result).map_err(failure)?));
                            continue;
                        }
                    }
                }
                parts.push(part.clone());
            }
            Ok(Segment::Open(OpenSegment { kind: body.kind, parts }))
        })
        .collect()
}

/// Text, object IDs and byte arrays use the same representation in tool results
/// and in the observer's serial trace.
pub fn values_json(values: &[Value]) -> Json {
    Json::Array(values.iter().map(value_json).collect())
}

pub(crate) fn result_text(values: &[Value]) -> String {
    values_json(values).to_string()
}

/// Render a wake as the text presented to the model, including producer-supplied details.
pub fn summary(event: &Event) -> String {
    let body = match &event.content {
        Value::Bytes(bytes) => Some(bytes.as_slice()),
        Value::Text(text) => Some(text.as_bytes()),
        _ => None,
    };
    if let Some(Json::Object(mut fields)) = body.and_then(|b| serde_json::from_slice(b).ok())
        && let Some(Json::String(s)) = fields.remove("summary")
    {
        return s;
    }
    // Producers can attach a snapshot (frame, open exit, or binding) as
    // metadata. Include its event identity so the model can route a repair.
    if let Some(text) = event.attributes.iter().find_map(|a| match &a.value {
        Value::Text(text) if a.name == "summary" => Some(text),
        _ => None,
    }) {
        return format!("{} from {}: {text}", event.kind, event.source.to_string())
            .chars()
            .take(2048)
            .collect();
    }
    let rendered = match &event.content {
        Value::Bytes(b) => String::from_utf8_lossy(&b[..b.len().min(512)]).into_owned(),
        Value::Text(s) => s.chars().take(512).collect(),
        v => value_json(v).to_string(),
    };
    let related: Vec<_> = event
        .related
        .iter()
        .take(8)
        .map(ToString::to_string)
        .collect();
    let fields: serde_json::Map<_, _> = event
        .attributes
        .iter()
        .take(16)
        .map(|a| (a.name.clone(), value_json(&a.value)))
        .collect();
    format!(
        "{} from {}: {} related={} attributes={}",
        event.kind,
        event.source.to_string(),
        rendered,
        related.join(","),
        Json::Object(fields)
    )
    .chars()
    .take(2048)
    .collect()
}

pub(crate) fn wake(contexts: &dyn Contexts, id: &ObjectId, events: &[Event]) -> Result<(), String> {
    wake_text(
        contexts,
        id,
        events.iter().map(summary).collect::<Vec<_>>().join("\n"),
    )
}

pub(crate) fn wake_text(
    contexts: &dyn Contexts,
    id: &ObjectId,
    text: String,
) -> Result<(), String> {
    wake_parts(contexts, id, alloc::vec![Part::Text(text)])
}

pub(crate) fn wake_parts(
    contexts: &dyn Contexts,
    id: &ObjectId,
    parts: Vec<Part>,
) -> Result<(), String> {
    contexts.seal(id, SegmentKind::User).map_err(failure)?;
    for part in parts {
        contexts.append(id, part).map_err(failure)?;
    }
    contexts.seal(id, SegmentKind::Model).map_err(failure)?;
    Ok(())
}

pub(crate) fn tool_result(
    contexts: &dyn Contexts,
    context: &ObjectId,
    id: &str,
    text: &str,
) -> Result<(), String> {
    contexts.seal(context, SegmentKind::Tool).map_err(failure)?;
    let bytes = serde_json::to_vec(&json!({"tool_call_id":id,"content":text})).map_err(failure)?;
    contexts
        .append(context, Part::Bytes(bytes))
        .map_err(failure)
}

use alloc::string::ToString;

#[cfg(test)]
mod window_tests {
    use super::*;
    use iface_context::{OpenSegment, Segment, SegmentInfo, SegmentKind::*};

    #[test]
    fn budget_keeps_latest_input_and_whole_tool_exchanges() {
        let rows: Vec<_> = [
            (System, 5),
            (User, 10),
            (Model, 10),
            (User, 5),
            (Model, 4),
            (Tool, 6),
            (Model, 3),
            (Tool, 8),
            (Model, 0),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (kind, bytes))| SegmentInfo {
            segment: Segment::Open(OpenSegment {
                kind,
                parts: alloc::vec![Part::Text(format!("{i}"))],
            }),
            bytes,
            protected: kind == User,
        })
        .collect();
        for (budget, selected) in [
            (1, &[0, 3, 6, 7, 8][..]),
            (21, &[0, 3, 6, 7, 8][..]),
            (31, &[0, 3, 4, 5, 6, 7, 8][..]),
            (51, &[0, 1, 2, 3, 4, 5, 6, 7, 8][..]),
        ] {
            let expected: Vec<_> = selected
                .iter()
                .map(|&i: &usize| rows[i].segment.clone())
                .collect();
            assert_eq!(
                window(&rows, budget)
                    .into_iter()
                    .map(|r| r.segment.clone())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
}
