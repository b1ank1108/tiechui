//! The session actor owns both pending inputs and their move receipts.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;
use tiechui_model::{Content, Message, Role};
use tiechui_protocol::{
    EventKind, InputContent, InputDelivery, Item, ItemId, KnownItem, MessageId, Op, QueueError,
    QueuePosition, QueueTarget, QueuedInput, QueuedInputState, SubmissionId, Turn, TurnId,
};
use tiechui_session::EntryKind;

pub enum UserAnchor<'a> {
    Notification(&'a str),
    LateSteer(&'a TurnId),
}

pub fn user_entry(
    input: &QueuedInput,
    delivery: InputDelivery,
    anchor: Option<UserAnchor<'_>>,
) -> EntryKind {
    let mut details = serde_json::Map::new();
    details.insert("message_id".into(), input.message_id.0.clone().into());
    if let Some(anchor) = anchor {
        let (key, id) = match anchor {
            UserAnchor::Notification(id) => ("notification_turn", id),
            UserAnchor::LateSteer(id) => ("runtime.steer_turn", id.0.as_str()),
        };
        details.insert(key.into(), id.into());
    }
    if delivery == InputDelivery::Steer {
        details.insert("runtime.steer".into(), Value::Bool(true));
    }
    if let Some(client_id) = &input.client_id {
        details.insert("client_id".into(), client_id.clone().into());
    }
    EntryKind::Message {
        message: Message {
            role: Role::User,
            content: input
                .content
                .iter()
                .filter_map(|part| match part {
                    InputContent::Text { text } => Some(Content::Text {
                        text: text.clone(),
                        opaque: None,
                    }),
                    InputContent::Image { mime_type, data } => Some(Content::Image {
                        mime_type: mime_type.clone(),
                        data: data.clone(),
                    }),
                    InputContent::ImageRef { .. } => None,
                })
                .collect(),
            opaque: None,
        },
        usage: None,
        model: None,
        stop_reason: None,
        reasoning: None,
        details: Some(Value::Object(details)),
    }
}

pub fn replay_late_steer<'a>(
    entry: &tiechui_session::Entry,
    turns: impl DoubleEndedIterator<Item = &'a mut Turn>,
) -> bool {
    let EntryKind::Message {
        message:
            Message {
                role: Role::User,
                content,
                ..
            },
        details: Some(details),
        ..
    } = &entry.kind
    else {
        return false;
    };
    let Some(anchor) = details["runtime.steer_turn"].as_str() else {
        return false;
    };
    if let Some(turn) = turns.rev().find(|turn| turn.id.0 == anchor) {
        turn.items.push(Item::Known(replay_user(
            ItemId(format!("{}-0", entry.id)),
            content,
            Some(details),
        )));
    }
    true
}

pub fn replay_user(id: ItemId, content: &[Content], details: Option<&Value>) -> KnownItem {
    KnownItem::UserMessage {
        id,
        message_id: details
            .and_then(|d| d["message_id"].as_str())
            .map(|id| MessageId(id.into())),
        client_id: details
            .and_then(|d| d["client_id"].as_str())
            .map(str::to_owned),
        content: crate::input_content(content),
    }
}

pub fn queued_input(
    submission_id: SubmissionId,
    content: Vec<InputContent>,
    client_id: Option<String>,
    target: QueueTarget,
) -> QueuedInput {
    QueuedInput {
        message_id: MessageId(tiechui_session::new_id()),
        submission_id,
        client_id,
        content,
        target,
        state: QueuedInputState::Queued,
    }
}

fn edited_text(original: &str, body: &str) -> String {
    let mut rest = original;
    while let Some((_, next)) = tiechui_session::parse_leading_pasted_envelope(rest) {
        rest = next;
    }
    let attachments = original[..original.len() - rest.len()].trim_end_matches('\n');
    if attachments.is_empty() {
        body.to_owned()
    } else if body.is_empty() {
        attachments.to_owned()
    } else {
        format!("{attachments}\n\n{body}")
    }
}

struct Entry {
    input: QueuedInput,
    delivery: InputDelivery,
}

#[derive(Default)]
pub struct InputQueue {
    entries: VecDeque<Entry>,
    paused: bool,
    moves: HashMap<String, (MessageId, MessageId, QueuePosition)>,
}

pub enum QueueChange {
    Updated,
    Unchanged,
    Retracted(Vec<QueuedInput>),
    SendNow(MessageId),
}

impl InputQueue {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn snapshot(&self) -> EventKind {
        let mut steering = Vec::new();
        let mut follow_up = Vec::new();
        for entry in &self.entries {
            match entry.delivery {
                InputDelivery::Steer => steering.push(entry.input.clone()),
                InputDelivery::FollowUp => follow_up.push(entry.input.clone()),
            }
        }
        EventKind::QueueUpdated {
            steering,
            follow_up,
            paused: self.paused,
        }
    }

    pub fn push(&mut self, input: QueuedInput, delivery: InputDelivery) {
        let entry = Entry { input, delivery };
        if delivery == InputDelivery::Steer {
            let pos = self
                .entries
                .partition_point(|e| e.delivery == InputDelivery::Steer);
            self.entries.insert(pos, entry);
        } else {
            self.entries.push_back(entry);
        }
    }

    fn index(&self, id: &MessageId) -> Option<usize> {
        self.entries.iter().position(|e| &e.input.message_id == id)
    }

    fn queued_index(&self, id: &MessageId, missing: QueueError) -> Result<usize, QueueError> {
        let index = self.index(id).ok_or(missing)?;
        if self.entries[index].input.state == QueuedInputState::Sending {
            return Err(QueueError::InFlight);
        }
        Ok(index)
    }

    pub fn pending(&self, id: &MessageId) -> Result<&QueuedInput, QueueError> {
        let index = self.queued_index(id, QueueError::MessageNotFound)?;
        Ok(&self.entries[index].input)
    }

    pub fn apply(
        &mut self,
        op: &Op,
        active_turn: Option<&TurnId>,
    ) -> Option<Result<QueueChange, QueueError>> {
        Some(match op {
            Op::MoveQueued {
                operation_id,
                message_id,
                anchor_id,
                position,
            } => self.move_input(operation_id, message_id, anchor_id, *position),
            Op::EditQueued { message_id, text } => self.edit(message_id, text),
            Op::DeleteQueued { message_id } => self
                .queued_index(message_id, QueueError::MessageNotFound)
                .map(|index| {
                    self.entries.remove(index);
                    QueueChange::Updated
                }),
            Op::SetQueuePaused { paused } => {
                let previous = std::mem::replace(&mut self.paused, *paused);
                Ok(if previous == *paused {
                    QueueChange::Unchanged
                } else {
                    QueueChange::Updated
                })
            }
            Op::SendQueuedNow { message_id } => Ok(QueueChange::SendNow(message_id.clone())),
            Op::SteerQueuedHead {
                turn_id,
                message_id,
            } => {
                if active_turn != Some(turn_id) {
                    Err(QueueError::CannotSteer)
                } else {
                    self.steer_head(message_id)
                }
            }
            Op::Retract { message_ids } => Ok(QueueChange::Retracted(self.retract(message_ids))),
            _ => return None,
        })
    }

    fn steer_head(&self, id: &MessageId) -> Result<QueueChange, QueueError> {
        let index = self.queued_index(id, QueueError::MessageNotFound)?;
        if index != 0 || self.entries[index].delivery != InputDelivery::FollowUp {
            return Err(QueueError::NotQueueHead);
        }
        Ok(QueueChange::SendNow(id.clone()))
    }

    fn move_input(
        &mut self,
        operation_id: &str,
        message_id: &MessageId,
        anchor_id: &MessageId,
        position: QueuePosition,
    ) -> Result<QueueChange, QueueError> {
        if operation_id.trim().is_empty() {
            return Err(QueueError::InvalidOperationId);
        }
        let from = self.queued_index(message_id, QueueError::MessageNotFound)?;
        let anchor = self.queued_index(anchor_id, QueueError::AnchorNotFound)?;
        if from == anchor {
            return Err(QueueError::SameMessage);
        }
        if self.entries[from].delivery != self.entries[anchor].delivery {
            return Err(QueueError::DifferentQueue);
        }
        let movement = (message_id.clone(), anchor_id.clone(), position);
        if let Some(previous) = self.moves.get(operation_id) {
            return if previous == &movement {
                Ok(QueueChange::Unchanged)
            } else {
                Err(QueueError::OperationConflict)
            };
        }
        let to =
            anchor - usize::from(from < anchor) + usize::from(position == QueuePosition::After);
        self.moves.insert(operation_id.to_owned(), movement);
        if from == to {
            return Ok(QueueChange::Unchanged);
        }
        let entry = self.entries.remove(from).expect("validated queue position");
        self.entries.insert(to, entry);
        Ok(QueueChange::Updated)
    }

    fn edit(&mut self, message_id: &MessageId, text: &str) -> Result<QueueChange, QueueError> {
        let index = self.queued_index(message_id, QueueError::MessageNotFound)?;
        let content = &mut self.entries[index].input.content;
        let first = content.iter().enumerate().find_map(|(i, part)| match part {
            InputContent::Text { text } => Some((i, text.as_str())),
            _ => None,
        });
        let text = edited_text(first.map_or("", |(_, text)| text), text);
        if text.trim().is_empty() && matches!(content.as_slice(), [] | [InputContent::Text { .. }])
        {
            return Err(QueueError::EmptyMessage);
        }
        match first {
            Some((_, previous)) if previous == text => return Ok(QueueChange::Unchanged),
            Some((i, _)) if text.is_empty() => {
                content.remove(i);
            }
            Some((i, _)) => content[i] = InputContent::Text { text },
            None if !text.is_empty() => content.insert(0, InputContent::Text { text }),
            None => return Ok(QueueChange::Unchanged),
        }
        Ok(QueueChange::Updated)
    }

    fn retract(&mut self, ids: &[MessageId]) -> Vec<QueuedInput> {
        let mut inputs = Vec::new();
        for delivery in [InputDelivery::Steer, InputDelivery::FollowUp] {
            self.entries.retain(|entry| {
                if entry.delivery != delivery
                    || !ids.contains(&entry.input.message_id)
                    || (delivery == InputDelivery::FollowUp
                        && entry.input.state == QueuedInputState::Sending)
                {
                    return true;
                }
                inputs.push(entry.input.clone());
                false
            });
        }
        inputs
    }

    pub fn remove(&mut self, id: &MessageId) -> Option<QueuedInput> {
        let index = self.index(id)?;
        self.entries.remove(index).map(|entry| entry.input)
    }

    pub fn drain(&mut self) -> Vec<QueuedInput> {
        self.entries.drain(..).map(|entry| entry.input).collect()
    }

    pub fn set_steering(&mut self, id: &MessageId, sending: bool) {
        let index = self.index(id).expect("pending steering input");
        let entry = &mut self.entries[index];
        (entry.delivery, entry.input.state) = if sending {
            (InputDelivery::Steer, QueuedInputState::Sending)
        } else {
            (InputDelivery::FollowUp, QueuedInputState::Queued)
        };
    }

    pub fn reserve(&mut self, id: &MessageId) {
        let index = self.index(id).expect("validated queued input");
        self.entries[index].input.state = QueuedInputState::Sending;
    }

    pub fn release_reservations_except(&mut self, target: Option<&QueueTarget>) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.input.state == QueuedInputState::Sending && Some(&entry.input.target) != target
            {
                entry.input.state = QueuedInputState::Queued;
                changed = true;
            }
        }
        changed
    }

    fn ready_index(&self, target: &QueueTarget, steering_only: bool) -> Option<usize> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|e| e.input.state == QueuedInputState::Sending)
        {
            return (self.entries[index].input.target == *target).then_some(index);
        }
        let first = self.entries.front()?;
        (!self.paused
            && (!steering_only || first.delivery == InputDelivery::Steer)
            && first.input.target == *target)
            .then_some(0)
    }

    pub fn ready(&self, target: &QueueTarget) -> Option<&QueuedInput> {
        let index = self.ready_index(target, false)?;
        Some(&self.entries[index].input)
    }

    pub(crate) fn steering_ready(&self, target: &QueueTarget) -> bool {
        self.ready_index(target, true).is_some()
    }

    pub(crate) fn take_steering(&mut self, target: &QueueTarget) -> Option<QueuedInput> {
        let index = self.ready_index(target, true)?;
        self.entries.remove(index).map(|entry| entry.input)
    }

    pub(crate) fn take_next(&mut self, target: &QueueTarget) -> Option<QueuedInput> {
        let index = self.ready_index(target, false)?;
        let next = self.entries.remove(index)?;
        for entry in &mut self.entries {
            entry.delivery = InputDelivery::FollowUp;
        }
        Some(next.input)
    }
}
