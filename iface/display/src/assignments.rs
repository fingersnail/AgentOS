use super::{ConversationEntry, ObjectError, ObjectId, ProjectionKind};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecipientAssignments {
    /// One-based position among handoffs in this conversation.
    pub last_position: u64,
    pub assignment_count: usize,
    pub active_count: usize,
    pub active_inputs: Vec<ObjectId>,
    pub recent_subjects: Vec<(ObjectId, String)>,
}

impl RecipientAssignments {
    pub const RECENT: usize = 3;
    pub const SUBJECT_CHARS: usize = 160;

    /// Journal implementation for record providers without a routing index.
    pub fn from_entries(
        entries: &[ConversationEntry],
        recipients: &[ObjectId],
    ) -> Result<BTreeMap<ObjectId, Self>, ObjectError> {
        let wanted: BTreeSet<_> = recipients.iter().collect();
        let mut originals = BTreeMap::new();
        let mut current = BTreeMap::new();
        let mut replied = BTreeSet::new();
        let mut handoffs = 0;
        for entry in entries {
            match entry {
                ConversationEntry::Original { message, text } => {
                    originals.insert(&message.id, text);
                }
                ConversationEntry::Handoff(link) => {
                    handoffs += 1;
                    current.insert(&link.message, handoffs);
                }
                ConversationEntry::Output(p) if p.kind == ProjectionKind::Reply => {
                    replied.insert(&p.handoff.input);
                }
                _ => {}
            }
        }
        let mut recipients = BTreeMap::<ObjectId, Self>::new();
        let mut position = 0;
        for row in entries {
            let ConversationEntry::Handoff(link) = row else {
                continue;
            };
            position += 1;
            if !wanted.contains(&link.recipient) {
                continue;
            }
            let recipient = recipients.entry(link.recipient.clone()).or_default();
            recipient.last_position = position;
            recipient.assignment_count += 1;
            let original = originals
                .get(&link.message)
                .ok_or(ObjectError::InvalidData)?;
            if recipient.recent_subjects.len() == Self::RECENT {
                recipient.recent_subjects.remove(0);
            }
            recipient.recent_subjects.push((
                link.message.clone(),
                original.chars().take(Self::SUBJECT_CHARS).collect(),
            ));
            if current.get(&link.message) == Some(&position) && !replied.contains(&link.input) {
                recipient.active_count += 1;
                if recipient.active_inputs.len() == Self::RECENT {
                    recipient.active_inputs.remove(0);
                }
                recipient.active_inputs.push(link.input.clone());
            }
        }
        Ok(recipients)
    }
}
