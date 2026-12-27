use super::*;
use tiechui_session::Entry;

pub(super) const END: &str = "runtime.notification_end";
pub(super) const RETRY: &str = "runtime.notification_retry";
pub(super) const TURN_END: &str = "runtime.turn_end";
pub(super) const TURN_RETRY: &str = "runtime.turn_retry";

pub(super) struct TurnUsage {
    pub(super) turn_id: TurnId,
    pub(super) last: TokenUsage,
    pub(super) total: TokenUsage,
    pub(super) raw_turn_total: Usage,
}

pub(super) fn replay(turns: &mut Vec<Turn>, usage: &mut Vec<TurnUsage>, entry: &Entry) -> bool {
    match &entry.kind {
        EntryKind::CustomMessage { details, .. } => {
            let Some(turn) = build_notification_turn(entry, details) else {
                return false;
            };
            turns.push(turn);
            true
        }
        EntryKind::Custom { kind, data } => replay_custom(turns, usage, entry, kind, data),
        EntryKind::Message {
            message,
            details: Some(details),
            ..
        } if message.role == Role::User => append_steer(turns, details, entry, message),
        _ => false,
    }
}

fn replay_custom(
    turns: &mut Vec<Turn>,
    usage: &mut Vec<TurnUsage>,
    entry: &Entry,
    kind: &str,
    data: &serde_json::Value,
) -> bool {
    match kind {
        RETRY | TURN_RETRY => turns.push(new_turn(entry, TurnStatus::Interrupted, Vec::new())),
        END | TURN_END => {
            if let (Some(id), Some(start)) =
                (data["turn"].as_str(), data["empty_started_at"].as_u64())
            {
                let mut turn = new_turn(entry, TurnStatus::Interrupted, Vec::new());
                turn.id = TurnId(id.to_owned());
                turn.started_at = start;
                turns.push(turn);
            }
            settle(turns, usage, data, entry.timestamp);
        }
        _ => return false,
    }
    true
}

pub fn build_notification_turn(entry: &Entry, details: &serde_json::Value) -> Option<Turn> {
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

fn settle(
    turns: &mut Vec<Turn>,
    usage: &mut Vec<TurnUsage>,
    data: &serde_json::Value,
    timestamp: u64,
) {
    let Some(pos) = turns
        .iter()
        .rposition(|t| data["turn"].as_str() == Some(&t.id.0))
    else {
        return;
    };
    let Ok(status) = serde_json::from_value(data["status"].clone()) else {
        return;
    };
    let nested = turns.split_off(pos + 1);
    let target_id = turns[pos].id.clone();
    if !nested.is_empty() {
        let nested_ids: Vec<TurnId> = nested.iter().map(|t| t.id.clone()).collect();
        fold_turn_usage(usage, &target_id, &nested_ids);
    }
    let nested_model = nested.iter().rev().find_map(|t| t.model.clone());
    let turn = &mut turns[pos];
    turn.items.extend(nested.into_iter().flat_map(|t| t.items));
    if let Some(model) = nested_model {
        turn.model = Some(model);
    }
    if turn.model.is_none() {
        turn.model = data["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    turn.status = status;
    turn.error = (status == TurnStatus::Failed)
        .then(|| {
            data["error"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .flatten();
    turn.failure = (status == TurnStatus::Failed)
        .then(|| {
            data.get("failure")
                .and_then(|value| serde_json::from_value::<TurnFailure>(value.clone()).ok())
        })
        .flatten();
    turn.ended_at = Some(timestamp);
}

fn fold_turn_usage(usage: &mut Vec<TurnUsage>, target: &TurnId, nested: &[TurnId]) {
    let mut latest = None;
    let mut nested_turn_total = Usage::default();
    usage.retain(|item| {
        if nested.contains(&item.turn_id) {
            latest = Some((item.last, item.total));
            add_usage(&mut nested_turn_total, item.raw_turn_total);
            false
        } else {
            true
        }
    });
    if let Some((last, total)) = latest {
        if let Some(existing) = usage.iter_mut().find(|item| &item.turn_id == target) {
            existing.last = last;
            existing.total = total;
            add_usage(&mut existing.raw_turn_total, nested_turn_total);
        } else {
            usage.push(TurnUsage {
                turn_id: target.clone(),
                last,
                total,
                raw_turn_total: nested_turn_total,
            });
        }
    }
}

pub(super) fn upsert_turn_usage(
    usage: &mut Vec<TurnUsage>,
    turn_id: TurnId,
    previous: Usage,
    next: Usage,
    total: TokenUsage,
) {
    let last = tokens(next);
    if let Some(existing) = usage.iter_mut().find(|item| item.turn_id == turn_id) {
        existing.last = last;
        existing.total = total;
        replace_usage(&mut existing.raw_turn_total, previous, next);
    } else {
        let mut raw_turn_total = Usage::default();
        replace_usage(&mut raw_turn_total, previous, next);
        usage.push(TurnUsage {
            turn_id,
            last,
            total,
            raw_turn_total,
        });
    }
}

fn append_steer(
    turns: &mut [Turn],
    details: &serde_json::Value,
    entry: &Entry,
    message: &Message,
) -> bool {
    let anchor = details["notification_turn"].as_str();
    let Some(turn) = turns.last_mut().filter(|turn| anchor == Some(&turn.id.0)) else {
        return false;
    };
    turn.items.extend(
        queue::replay_users(
            queue::UserItemIds::Entry(&entry.id),
            &message.content,
            Some(details),
        )
        .into_iter()
        .map(Item::Known),
    );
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
        failure: None,
        model: None,
    }
}
