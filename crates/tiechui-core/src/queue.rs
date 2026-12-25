//! The session actor owns both pending inputs and their move receipts.

mod history;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::Value;
use tiechui_model::{Content, Message, Role};
use tiechui_protocol::{
    EventKind, InputContent, InputDelivery, Item, ItemId, KnownItem, MessageId, Op, QueueError,
    QueuePauseReason, QueuePosition, QueueTarget, QueuedInput, QueuedInputState, SubmissionId,
    Turn, TurnId,
};
use tiechui_session::EntryKind;

pub enum UserAnchor<'a> {
    Notification(&'a str),
    LateSteer(&'a TurnId),
}

pub enum UserItemIds<'a> {
    Entry(&'a str),
    Indexed(&'a str),
}

impl UserItemIds<'_> {
    fn at(&self, index: usize) -> ItemId {
        match self {
            Self::Entry(entry) if index == 0 => ItemId((*entry).to_owned()),
            Self::Entry(entry) | Self::Indexed(entry) => ItemId(format!("{entry}-{index}")),
        }
    }
}

pub struct InputBatch(Vec<QueuedInput>);

impl From<QueuedInput> for InputBatch {
    fn from(input: QueuedInput) -> Self {
        Self(vec![input])
    }
}

impl InputBatch {
    pub fn first(&self) -> &QueuedInput {
        &self.0[0]
    }

    pub fn inputs(&self) -> &[QueuedInput] {
        &self.0
    }

    fn ids(&self) -> HashSet<&MessageId> {
        self.0.iter().map(|input| &input.message_id).collect()
    }

    pub fn content(&self) -> Cow<'_, [InputContent]> {
        if let [single] = self.0.as_slice() {
            return Cow::Borrowed(&single.content);
        }
        Cow::Owned(
            self.0
                .iter()
                .flat_map(|input| input.content.iter().cloned())
                .collect(),
        )
    }

    pub fn items(&self, ids: UserItemIds<'_>) -> impl Iterator<Item = KnownItem> {
        self.0
            .iter()
            .enumerate()
            .map(move |(index, input)| KnownItem::UserMessage {
                id: ids.at(index),
                message_id: Some(input.message_id.clone()),
                client_id: input.client_id.clone(),
                content: input.content.clone(),
            })
    }
}

fn entry_content_and_followers(inputs: &[QueuedInput]) -> (Vec<Content>, Vec<Value>) {
    let mut content = Vec::new();
    let mut followers = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        if index > 0 {
            followers.push(serde_json::json!({
                "start": content.len(), "message_id": input.message_id, "client_id": input.client_id
            }));
        }
        content.extend(input.content.iter().filter_map(|part| match part {
            InputContent::Text { text } => Some(Content::Text {
                text: text.clone(),
                opaque: None,
            }),
            InputContent::Image { mime_type, data } => Some(Content::Image {
                mime_type: mime_type.clone(),
                data: data.clone(),
            }),
            InputContent::ImageRef { .. } => None,
        }));
    }
    (content, followers)
}

pub fn user_entry(
    batch: &InputBatch,
    delivery: InputDelivery,
    anchor: Option<UserAnchor<'_>>,
) -> EntryKind {
    let input = batch.first();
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
    let (content, followers) = entry_content_and_followers(batch.inputs());
    if !followers.is_empty() {
        details.insert("queue.followers".into(), Value::Array(followers));
    }
    EntryKind::Message {
        message: Message {
            role: Role::User,
            content,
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
        turn.items.extend(
            replay_users(UserItemIds::Indexed(&entry.id), content, Some(details))
                .into_iter()
                .map(Item::Known),
        );
    }
    true
}

fn followers(details: Option<&Value>) -> impl Iterator<Item = &Value> {
    details
        .and_then(|d| d["queue.followers"].as_array())
        .into_iter()
        .flatten()
}

pub fn replay_users(
    ids: UserItemIds<'_>,
    content: &[Content],
    details: Option<&Value>,
) -> Vec<KnownItem> {
    let mut items = Vec::new();
    let mut start = 0;
    let mut current = details;
    for next in followers(details) {
        let Some(end) = next["start"].as_u64().and_then(|n| usize::try_from(n).ok()) else {
            continue;
        };
        let Some(parts) = content.get(start..end) else {
            continue;
        };
        items.push(replay_user(ids.at(items.len()), parts, current));
        current = Some(next);
        start = end;
    }
    items.push(replay_user(ids.at(items.len()), &content[start..], current));
    items
}

fn replay_user(id: ItemId, content: &[Content], details: Option<&Value>) -> KnownItem {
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
        failure: None,
    }
}

fn first_text_part(content: &[InputContent]) -> Option<(usize, &str)> {
    content.iter().enumerate().find_map(|(i, part)| {
        if let InputContent::Text { text } = part {
            Some((i, text.as_str()))
        } else {
            None
        }
    })
}

fn apply_edited_text(
    content: &mut Vec<InputContent>,
    first_index: Option<usize>,
    text: String,
) -> QueueChange {
    match first_index {
        Some(i) if text.is_empty() => {
            content.remove(i);
            QueueChange::Updated
        }
        Some(i) => {
            content[i] = InputContent::Text { text };
            QueueChange::Updated
        }
        None if !text.is_empty() => {
            content.insert(0, InputContent::Text { text });
            QueueChange::Updated
        }
        None => QueueChange::Unchanged,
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
    dispatch: Dispatch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    Waiting,
    Reserved(usize),
    ConsumedSteer,
    InFlight,
}

impl Entry {
    fn snapshot(&self) -> QueuedInput {
        let mut input = self.input.clone();
        if self.dispatch != Dispatch::Waiting {
            input.state = QueuedInputState::Sending;
            input.failure = None;
        }
        input
    }
}

#[derive(Default)]
pub struct InputQueue {
    session_id: String,
    queued_client_ids: HashSet<String>,
    entries: VecDeque<Entry>,
    pause: Option<QueuePauseReason>,
    moves: HashMap<String, (MessageId, MessageId, QueuePosition)>,
}

pub enum QueueChange {
    Updated,
    Unchanged,
    Retracted(Vec<QueuedInput>),
    SendNow { message_id: MessageId, count: usize },
}

impl InputQueue {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn pause_reason(&self) -> Option<QueuePauseReason> {
        self.pause
    }

    pub fn can_start_directly(&self, delivery: InputDelivery) -> bool {
        delivery == InputDelivery::Steer
            || self.pause == Some(QueuePauseReason::TurnFailed)
            || (self.pause.is_none() && self.is_empty())
    }

    pub fn snapshot(&self) -> EventKind {
        let mut steering = Vec::new();
        let mut follow_up = Vec::new();
        for entry in &self.entries {
            if entry.dispatch == Dispatch::ConsumedSteer {
                continue;
            }
            match entry.delivery {
                InputDelivery::Steer => steering.push(entry.snapshot()),
                InputDelivery::FollowUp => follow_up.push(entry.snapshot()),
            }
        }
        EventKind::QueueUpdated {
            steering,
            follow_up,
            paused: self.pause.is_some(),
            pause_reason: self.pause,
        }
    }

    fn insert(&mut self, input: QueuedInput, delivery: InputDelivery) {
        if let Some(id) = &input.client_id
            && !id.is_empty()
        {
            self.queued_client_ids.insert(id.clone());
        }
        let entry = Entry {
            input,
            delivery,
            dispatch: Dispatch::Waiting,
        };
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
        if self.entries[index].dispatch != Dispatch::Waiting {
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
            Op::UserInput {
                client_id: Some(id),
                ..
            } if self.queued_client_ids.contains(id) => Ok(QueueChange::Unchanged),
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
                if self.pause.is_some() == *paused {
                    Ok(QueueChange::Unchanged)
                } else {
                    self.pause = paused.then_some(QueuePauseReason::User);
                    Ok(QueueChange::Updated)
                }
            }
            Op::SendQueuedNow { message_id } => Ok(QueueChange::SendNow {
                message_id: message_id.clone(),
                count: 1,
            }),
            Op::SendAllQueued { message_id } => self.send_head(message_id, true),
            Op::SteerQueuedHead {
                turn_id,
                message_id,
            } => {
                if active_turn != Some(turn_id) {
                    Err(QueueError::CannotSteer)
                } else {
                    self.send_head(message_id, false)
                }
            }
            Op::Retract { message_ids } => Ok(QueueChange::Retracted(self.retract(message_ids))),
            _ => return None,
        })
    }

    fn count_batch_followers(
        &self,
        start: usize,
        target: &QueueTarget,
    ) -> Result<usize, QueueError> {
        let mut count = 0;
        for entry in self.entries.range(start..) {
            if entry.delivery != InputDelivery::FollowUp || entry.input.target != *target {
                break;
            }
            if entry.dispatch != Dispatch::Waiting {
                return Err(QueueError::InFlight);
            }
            count += 1;
        }
        Ok(count)
    }

    fn send_head(&self, id: &MessageId, all: bool) -> Result<QueueChange, QueueError> {
        let index = self.queued_index(id, QueueError::MessageNotFound)?;
        let head = &self.entries[index];
        if head.delivery != InputDelivery::FollowUp
            || (!all && index != 0)
            || self
                .entries
                .range(..index)
                .any(|e| e.delivery == InputDelivery::FollowUp)
        {
            return Err(QueueError::NotQueueHead);
        }
        let extra = if all {
            self.count_batch_followers(index + 1, &head.input.target)?
        } else {
            0
        };
        Ok(QueueChange::SendNow {
            message_id: id.clone(),
            count: 1 + extra,
        })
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
        let movement = (message_id.clone(), anchor_id.clone(), position);
        if let Some(previous) = self.moves.get(operation_id) {
            return if previous == &movement {
                Ok(QueueChange::Unchanged)
            } else {
                Err(QueueError::OperationConflict)
            };
        }
        let from = self.queued_index(message_id, QueueError::MessageNotFound)?;
        let anchor = self.queued_index(anchor_id, QueueError::AnchorNotFound)?;
        if from == anchor {
            return Err(QueueError::SameMessage);
        }
        if self.entries[from].delivery != self.entries[anchor].delivery {
            return Err(QueueError::DifferentQueue);
        }
        let to =
            anchor - usize::from(from < anchor) + usize::from(position == QueuePosition::After);
        self.moves.insert(operation_id.to_owned(), movement);
        if from != to {
            let entry = self.entries.remove(from).expect("validated queue position");
            self.entries.insert(to, entry);
        }
        Ok(QueueChange::Updated)
    }

    fn edit(&mut self, message_id: &MessageId, text: &str) -> Result<QueueChange, QueueError> {
        let index = self.queued_index(message_id, QueueError::MessageNotFound)?;
        let content = &mut self.entries[index].input.content;
        let first = first_text_part(content);
        let text = edited_text(first.map_or("", |(_, text)| text), text);
        if text.trim().is_empty() && matches!(content.as_slice(), [] | [InputContent::Text { .. }])
        {
            return Err(QueueError::EmptyMessage);
        }
        if first.is_some_and(|(_, previous)| previous == text) {
            return Ok(QueueChange::Unchanged);
        }
        let first_index = first.map(|(i, _)| i);
        Ok(apply_edited_text(content, first_index, text))
    }

    fn retract(&mut self, ids: &[MessageId]) -> Vec<QueuedInput> {
        let mut inputs = Vec::new();
        for delivery in [InputDelivery::Steer, InputDelivery::FollowUp] {
            self.entries.retain(|entry| {
                if entry.delivery != delivery
                    || !ids.contains(&entry.input.message_id)
                    || entry.dispatch != Dispatch::Waiting
                {
                    return true;
                }
                inputs.push(entry.input.clone());
                false
            });
        }
        inputs
    }

    pub fn accept(&mut self, batch: &InputBatch) -> bool {
        let ids = batch.ids();
        let mut changed = false;
        self.entries.retain(|entry| {
            let accepted = ids.contains(&entry.input.message_id);
            changed |= accepted && entry.dispatch != Dispatch::ConsumedSteer;
            !accepted
        });
        changed
    }

    fn release_ids(&mut self, ids: &[MessageId], failure: Option<&str>) -> bool {
        let ids: HashSet<_> = ids.iter().collect();
        let mut changed = false;
        for entry in self
            .entries
            .iter_mut()
            .filter(|e| ids.contains(&e.input.message_id))
        {
            entry.dispatch = Dispatch::Waiting;
            entry.input.failure = failure.map(str::to_owned);
            entry.delivery = InputDelivery::FollowUp;
            changed = true;
        }
        changed
    }

    pub fn reserve(&mut self, id: &MessageId, count: usize) {
        let index = self.index(id).expect("validated queued input");
        for (i, entry) in self.entries.range_mut(index..index + count).enumerate() {
            entry.dispatch = Dispatch::Reserved(count - i);
        }
    }

    pub fn release_reservations_except(&mut self, target: Option<&QueueTarget>) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if matches!(entry.dispatch, Dispatch::Reserved(_))
                && Some(&entry.input.target) != target
            {
                entry.dispatch = Dispatch::Waiting;
                changed = true;
            }
        }
        changed
    }

    fn ready_index(&self, target: &QueueTarget, steering_only: bool) -> Option<usize> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|e| matches!(e.dispatch, Dispatch::Reserved(_)))
        {
            return (self.entries[index].input.target == *target).then_some(index);
        }
        let (index, first) = self.entries.iter().enumerate().find(|(_, entry)| {
            entry.dispatch == Dispatch::Waiting && entry.input.failure.is_none()
        })?;
        (self.pause.is_none()
            && (!steering_only || first.delivery == InputDelivery::Steer)
            && first.input.target == *target)
            .then_some(index)
    }

    pub fn ready(&self, target: &QueueTarget) -> bool {
        self.ready_index(target, false).is_some()
    }

    pub(crate) fn steering_ready(&self, target: &QueueTarget) -> bool {
        self.ready_index(target, true).is_some()
    }

    pub(crate) fn take_native(
        &mut self,
        target: &QueueTarget,
        delivery: InputDelivery,
    ) -> Option<InputBatch> {
        let index = self.ready_index(target, delivery == InputDelivery::Steer)?;
        let dispatch = match self.entries[index].delivery {
            InputDelivery::Steer => Dispatch::ConsumedSteer,
            InputDelivery::FollowUp => Dispatch::InFlight,
        };
        Some(self.begin(index, dispatch))
    }

    pub fn start_next(&mut self, target: &QueueTarget) -> Option<InputBatch> {
        let index = self.ready_index(target, false)?;
        Some(self.begin(index, Dispatch::InFlight))
    }

    fn begin(&mut self, index: usize, dispatch: Dispatch) -> InputBatch {
        let count = match self.entries[index].dispatch {
            Dispatch::Reserved(count) => count,
            Dispatch::Waiting => 1,
            _ => unreachable!("only ready inputs can start"),
        };
        let inputs = self
            .entries
            .range_mut(index..index + count)
            .map(|entry| {
                entry.dispatch = dispatch;
                entry.input.clone()
            })
            .collect();
        InputBatch(inputs)
    }

    pub fn begin_steer(&mut self, id: &MessageId, count: usize) -> InputBatch {
        let index = self.index(id).expect("validated steering input");
        self.reserve(id, count);
        for entry in self.entries.range_mut(index..index + count) {
            entry.delivery = InputDelivery::Steer;
        }
        self.begin(index, Dispatch::InFlight)
    }
}
