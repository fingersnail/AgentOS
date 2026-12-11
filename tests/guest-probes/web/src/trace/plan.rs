//! Read only fields used in replay. Templates borrow the immutable firmware file.
use alloc::{collections::BTreeMap, format, string::String, vec::Vec};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
pub(super) struct Plan<'a> {
    pub schema: u32,
    pub route_plan_sha256: &'a str,
    #[serde(borrow)]
    pub groups: BTreeMap<&'a str, Group<'a>>,
    pub copies: Vec<Copy<'a>>,
    #[serde(default)]
    pub regression_groups: Vec<&'a str>,
    #[serde(default)]
    pub evidence: BTreeMap<&'a str, Evidence>,
}

#[derive(Deserialize)]
pub(super) struct Evidence {
    pub complete: bool,
}

#[derive(Deserialize)]
pub(super) struct Copy<'a> {
    pub instance: &'a str,
    pub template: &'a str,
    pub offset_ms: u64,
}

#[derive(Deserialize)]
pub(super) struct Group<'a> {
    #[serde(borrow)]
    pub agents: Vec<Agent<'a>>,
    pub components: Vec<Component<'a>>,
    pub wires: Vec<Wire<'a>>,
    pub events: Vec<Event<'a>>,
    pub steps: Vec<Step<'a>>,
    pub route_plan: BTreeMap<&'a str, Vec<Edge<'a>>>,
    pub messages: Vec<Message<'a>>,
    pub turns: Vec<Turn<'a>>,
}

#[derive(Deserialize)]
pub(super) struct Agent<'a> {
    pub agent_id: &'a str,
}
#[derive(Deserialize)]
pub(super) struct Component<'a> {
    pub component_id: &'a str,
    pub primitive: &'a str,
}
#[derive(Deserialize)]
pub(super) struct Wire<'a> {
    pub wire_id: &'a str,
    pub source: &'a str,
    pub target: &'a str,
}
#[derive(Deserialize)]
pub(super) struct Event<'a> {
    pub event_id: &'a str,
    pub at_ms: u64,
    pub source_component_id: Option<&'a str>,
    pub cause_turn_id: Option<&'a str>,
    #[serde(rename = "type")]
    pub kind: &'a str,
}
#[derive(Deserialize)]
pub(super) struct Step<'a> {
    pub step_id: &'a str,
    pub event_id: &'a str,
    pub node: &'a str,
    pub woken_message_id: Option<&'a str>,
}
// Field order here is the host's canonical (sorted-key) JSON order.
#[derive(Deserialize, Serialize)]
pub(super) struct Edge<'a> {
    pub from_step_id: &'a str,
    pub to_step_id: &'a str,
    pub wire_id: Option<&'a str>,
}
#[derive(Deserialize)]
pub(super) struct Message<'a> {
    pub message_id: &'a str,
    pub at_ms: u64,
    pub sender_agent_id: Option<&'a str>,
    pub receiver_agent_id: Option<&'a str>,
    pub sender_kind: Option<&'a str>,
    pub sender_turn_id: Option<&'a str>,
}
#[derive(Deserialize)]
pub(super) struct Turn<'a> {
    pub turn_id: &'a str,
    pub agent_id: &'a str,
    pub at_ms: u64,
    pub trigger_message_id: Option<&'a str>,
    pub trigger_step_id: Option<&'a str>,
    #[serde(borrow)]
    pub phases: Vec<Phase<'a>>,
    pub prefix_model: Option<Prefix<'a>>,
}
#[derive(Deserialize)]
pub(super) struct Prefix<'a> {
    pub family: &'a str,
}
#[derive(Deserialize)]
pub(super) struct Phase<'a> {
    pub segment_id: &'a str,
    pub kind: &'a str,
    pub at_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub usage_source: Option<&'a str>,
    pub tool_status: Option<&'a str>,
}

impl Plan<'_> {
    /// Hash the edges consumed by the guest, without materializing a second plan.
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"{");
        for (i, (name, g)) in self.groups.iter().enumerate() {
            if i != 0 {
                h.update(b",");
            }
            h.update(serde_json::to_vec(name).unwrap());
            h.update(b":{");
            for (j, (event, edges)) in g.route_plan.iter().enumerate() {
                if j != 0 {
                    h.update(b",");
                }
                h.update(serde_json::to_vec(event).unwrap());
                h.update(b":");
                h.update(serde_json::to_vec(edges).unwrap());
            }
            h.update(b"}");
        }
        h.update(b"}");
        format!("{:x}", h.finalize())
    }
}
