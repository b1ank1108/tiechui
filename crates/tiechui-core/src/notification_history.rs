use super::*;
use tiechui_session::Entry;

pub(super) const END: &str = "runtime.notification_end";
pub(super) const RETRY: &str = "runtime.notification_retry";

pub(super) fn replay(turns: &mut Vec<Turn>, entry: &Entry) -> bool {
    match &entry.kind {
        EntryKind::CustomMessage { details, .. } => {
            let Some(turn) = notification_turn(entry, details) else {
                return false;
            };
            turns.push(turn);
        }
        EntryKind::Custom { kind, .. } if kind == RETRY => {
            turns.push(new_turn(entry, TurnStatus::Interrupted, Vec::new()));
        }
        EntryKind::Custom { kind, data } if kind == END => {
            settle(turns, data, entry.timestamp);
        }
        EntryKind::Message {
            message,
            details: Some(details),
            ..
        } if message.role == Role::User => {
            return append_steer(turns, details["notification_turn"].as_str(), entry, message);
        }
        _ => return false,
    }
    true
}

fn notification_turn(entry: &Entry, details: &serde_json::Value) -> Option<Turn> {
    let items = details
        .get("notifications")
        .and_then(|value| serde_json::from_value::<Vec<NotificationItem>>(value.clone()).ok())
        .filter(|items| !items.is_empty())?;
    let notice = BackgroundNotification {
        id: ItemId(entry.id.clone()),
        notifications: items,
    };
    let status = if details["record_turn_end"] == true {
        TurnStatus::Interrupted
    } else {
        TurnStatus::Completed
    };
    Some(new_turn(entry, status, vec![notice.into_item()]))
}

fn settle(turns: &mut Vec<Turn>, data: &serde_json::Value, timestamp: u64) {
    let Some(pos) = turns
        .iter()
        .rposition(|t| data["turn"].as_str() == Some(&t.id.0))
    else {
        return;
    };
    let Ok(status) = serde_json::from_value(data["status"].clone()) else {
        return;
    };
    // Automatic compaction can add entries inside the notification turn.
    let nested = turns.split_off(pos + 1);
    let turn = &mut turns[pos];
    turn.items.extend(nested.into_iter().flat_map(|t| t.items));
    turn.status = status;
    turn.error = data["error"].as_str().map(str::to_owned);
    turn.ended_at = Some(timestamp);
}

fn append_steer(
    turns: &mut [Turn],
    anchor: Option<&str>,
    entry: &Entry,
    message: &Message,
) -> bool {
    let Some(turn) = turns.last_mut().filter(|turn| anchor == Some(&turn.id.0)) else {
        return false;
    };
    turn.items.push(Item::Known(KnownItem::UserMessage {
        id: ItemId(entry.id.clone()),
        content: input_content(&message.content),
    }));
    turn.ended_at = Some(entry.timestamp);
    true
}

fn new_turn(entry: &Entry, status: TurnStatus, items: Vec<Item>) -> Turn {
    Turn {
        id: TurnId(entry.id.clone()),
        status,
        items,
        started_at: entry.timestamp,
        ended_at: Some(entry.timestamp),
        error: None,
    }
}
