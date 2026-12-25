use super::*;
use serde::{Deserialize, Serialize};
use tiechui_session::SessionStore;

const UPDATE: &str = "queue.update";

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Update<'a> {
    Enqueue {
        input: Cow<'a, QueuedInput>,
        delivery: InputDelivery,
    },
    Operation {
        op: Cow<'a, Op>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause_reason: Option<QueuePauseReason>,
    },
    Remove {
        message_ids: Vec<MessageId>,
    },
    Dispatch {
        message_ids: Vec<MessageId>,
        delivery: InputDelivery,
    },
    Release {
        message_ids: Vec<MessageId>,
        failure: Option<String>,
    },
    DeferSteering,
}

fn message_ids(inputs: &[QueuedInput]) -> Vec<MessageId> {
    inputs
        .iter()
        .map(|input| input.message_id.clone())
        .collect()
}

impl InputQueue {
    pub fn restore(store: &SessionStore) -> Result<Self, String> {
        let mut queue = Self {
            session_id: store.header().id.clone(),
            ..Self::default()
        };
        // Delivery survives branch navigation. Forks copy their parent's entries verbatim.
        for entry in store.entries() {
            match &entry.kind {
                EntryKind::Custom { kind, data } if kind == UPDATE => {
                    queue
                        .replay(data)
                        .map_err(|error| format!("invalid queue update {}: {error}", entry.id))?;
                }
                EntryKind::Message {
                    message,
                    details: Some(details),
                    ..
                } if message.role == Role::User && !queue.entries.is_empty() => {
                    let delivered: HashSet<_> = std::iter::once(details)
                        .chain(followers(Some(details)))
                        .filter_map(|part| part["message_id"].as_str())
                        .collect();
                    queue
                        .entries
                        .retain(|e| !delivered.contains(e.input.message_id.0.as_str()));
                }
                _ => {}
            }
        }
        Ok(queue)
    }

    fn replay_dispatch(
        &mut self,
        message_ids: Vec<MessageId>,
        delivery: InputDelivery,
    ) -> Result<(), String> {
        for id in message_ids {
            let index = self.index(&id).ok_or("unknown dispatched message")?;
            let entry = &mut self.entries[index];
            entry.delivery = delivery;
            entry.dispatch = Dispatch::InFlight;
        }
        Ok(())
    }

    fn apply_stored_op(
        &mut self,
        op: &Op,
        pause_reason: Option<QueuePauseReason>,
    ) -> Result<(), String> {
        if !matches!(self.apply(op, None), Some(Ok(QueueChange::Updated))) {
            return Err("invalid stored queue operation".into());
        }
        if matches!(op, Op::SetQueuePaused { paused: true })
            && let Some(reason) = pause_reason
        {
            self.pause = Some(reason);
        }
        Ok(())
    }

    fn apply_update(&mut self, update: Update<'_>) -> Result<(), String> {
        match update {
            Update::Enqueue { input, delivery } => self.insert(input.into_owned(), delivery),
            Update::Operation { op, pause_reason } => {
                return self.apply_stored_op(&op, pause_reason);
            }
            Update::Remove { message_ids } => {
                self.entries
                    .retain(|e| !message_ids.contains(&e.input.message_id));
            }
            Update::Dispatch {
                message_ids,
                delivery,
            } => return self.replay_dispatch(message_ids, delivery),
            Update::Release {
                message_ids,
                failure,
            } => {
                self.release_ids(&message_ids, failure.as_deref());
            }
            Update::DeferSteering => self.defer_steering(),
        }
        Ok(())
    }

    fn replay(&mut self, data: &Value) -> Result<(), String> {
        let owner = data["session_id"].as_str().ok_or("missing session id")?;
        if owner != self.session_id {
            return Ok(());
        }
        let update = Update::deserialize(&data["update"]).map_err(|e| e.to_string())?;
        self.apply_update(update)
    }

    fn entry(&self, update: Update<'_>) -> EntryKind {
        EntryKind::Custom {
            kind: UPDATE.into(),
            data: serde_json::json!({"session_id":self.session_id, "update":update}),
        }
    }

    pub fn push(&mut self, input: QueuedInput, delivery: InputDelivery) -> EntryKind {
        let entry = self.entry(Update::Enqueue {
            input: Cow::Borrowed(&input),
            delivery,
        });
        self.insert(input, delivery);
        entry
    }

    pub fn change_entry(
        &self,
        op: &Op,
        change: &Result<QueueChange, QueueError>,
    ) -> Option<EntryKind> {
        let update = match change.as_ref().ok()? {
            QueueChange::Updated => Update::Operation {
                op: Cow::Borrowed(op),
                pause_reason: None,
            },
            QueueChange::Retracted(inputs) if !inputs.is_empty() => Update::Remove {
                message_ids: message_ids(inputs),
            },
            _ => return None,
        };
        Some(self.entry(update))
    }

    fn pause_entry(&self, paused: bool, pause_reason: Option<QueuePauseReason>) -> EntryKind {
        self.entry(Update::Operation {
            op: Cow::Owned(Op::SetQueuePaused { paused }),
            pause_reason,
        })
    }

    pub fn pause_after_turn_failed(&mut self) -> Option<EntryKind> {
        if self.entries.is_empty() || self.pause.is_some() {
            return None;
        }
        self.pause = Some(QueuePauseReason::TurnFailed);
        Some(self.pause_entry(true, Some(QueuePauseReason::TurnFailed)))
    }

    pub fn clear_failure_pause(&mut self) -> Option<EntryKind> {
        if self.pause != Some(QueuePauseReason::TurnFailed) {
            return None;
        }
        self.pause = None;
        Some(self.pause_entry(false, None))
    }

    pub fn clear_failure_pause_if_empty(&mut self) -> Option<EntryKind> {
        self.entries
            .is_empty()
            .then(|| self.clear_failure_pause())
            .flatten()
    }

    pub fn dispatch_entry(&self, batch: &InputBatch, delivery: InputDelivery) -> EntryKind {
        self.entry(Update::Dispatch {
            message_ids: message_ids(batch.inputs()),
            delivery,
        })
    }

    pub fn release(&mut self, batch: &InputBatch, failure: Option<&str>) -> Option<EntryKind> {
        let message_ids = message_ids(batch.inputs());
        self.release_ids(&message_ids, failure).then(|| {
            self.entry(Update::Release {
                message_ids,
                failure: failure.map(str::to_owned),
            })
        })
    }

    pub(crate) fn defer_steering_entry(&mut self) -> Option<EntryKind> {
        if !self
            .entries
            .iter()
            .any(|e| e.delivery == InputDelivery::Steer)
        {
            return None;
        }
        self.defer_steering();
        Some(self.entry(Update::DeferSteering))
    }

    fn defer_steering(&mut self) {
        for entry in &mut self.entries {
            entry.delivery = InputDelivery::FollowUp;
        }
    }
}
