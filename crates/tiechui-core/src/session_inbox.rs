//! In-memory delivery channel for dispatched-session notices and started records.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tiechui_protocol::{
    BOT_MEMORY_CONSOLIDATED_KIND, BotMemoryConsolidatedData, EventKind, Item, ItemId,
    NotificationItem, SESSION_STARTED_KIND, SessionStarted, Turn, TurnId, TurnStatus,
};
use tiechui_session::EntryKind;
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

const SESSION_NOTICE_DELAY: Duration = Duration::from_millis(500);
pub const SESSION_NOTICE_KIND: &str = "runtime.session_notice";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionNotice {
    pub text: String,
    pub item: NotificationItem,
}

struct PendingNotice {
    notice: SessionNotice,
    started: oneshot::Sender<()>,
}

pub struct PendingMemoryConsolidated {
    pub data: BotMemoryConsolidatedData,
    pub done: oneshot::Sender<Result<(), String>>,
}

impl PendingMemoryConsolidated {
    pub async fn persist_events<F, Fut>(
        &self,
        existing_turn_id: Option<TurnId>,
        append: F,
    ) -> Result<Vec<EventKind>, String>
    where
        F: FnOnce(EntryKind) -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        let (entry, item) = prepare_memory_consolidated(&self.data)?;
        let entry_id = append(entry).await?;
        Ok(memory_consolidated_events(entry_id, existing_turn_id, item))
    }

    pub fn complete_with(
        self,
        events: Result<Vec<EventKind>, String>,
        mut emit: impl FnMut(EventKind),
    ) -> Result<(), String> {
        let result = events.map(|list| {
            for event in list {
                emit(event);
            }
        });
        let _ = self.done.send(result.clone());
        result
    }
}

pub enum SessionInboxItem {
    Started(SessionStarted),
    MemoryConsolidated(PendingMemoryConsolidated),
}

#[derive(Default)]
struct InboxState {
    notices: Vec<PendingNotice>,
    first_notice_at: Option<Instant>,
    in_flight: usize,
    started: VecDeque<SessionStarted>,
    memory_consolidated: VecDeque<PendingMemoryConsolidated>,
    closed: bool,
}

struct Shared {
    state: Mutex<InboxState>,
    notice_notify: Notify,
    started_notify: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, InboxState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn has_pending(&self) -> bool {
        let state = self.lock();
        !state.closed
            && (!state.notices.is_empty()
                || !state.started.is_empty()
                || !state.memory_consolidated.is_empty()
                || state.in_flight > 0)
    }
}

/// Cloneable handle for pushing session completion notices and dispatched-session records
/// into a live session without going through `Op` or `InputQueue`.
#[derive(Clone)]
pub struct SessionInbox {
    shared: Arc<Shared>,
}

pub struct SessionInboxReceiver {
    shared: Arc<Shared>,
}

/// Keeps `SessionInbox::has_pending()` true until the notice turn has emitted `TurnStarted`.
pub struct NoticeInFlight {
    shared: Arc<Shared>,
    started: Vec<oneshot::Sender<()>>,
}

impl NoticeInFlight {
    pub fn mark_started(mut self) {
        for tx in self.started.drain(..) {
            let _ = tx.send(());
        }
    }
}

impl Drop for NoticeInFlight {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.in_flight = state.in_flight.saturating_sub(1);
    }
}

impl Drop for SessionInboxReceiver {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.closed = true;
        state.notices.clear();
        state.first_notice_at = None;
        state.in_flight = 0;
        state.started.clear();
        state.memory_consolidated.clear();
    }
}

impl SessionInbox {
    pub fn channel() -> (Self, SessionInboxReceiver) {
        let shared = Arc::new(Shared {
            state: Mutex::new(InboxState::default()),
            notice_notify: Notify::new(),
            started_notify: Notify::new(),
        });
        (
            Self {
                shared: Arc::clone(&shared),
            },
            SessionInboxReceiver { shared },
        )
    }

    pub fn empty() -> Self {
        Self::channel().0
    }

    pub fn push_notice(&self, notice: SessionNotice) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let mut state = self.shared.lock();
        if state.closed {
            return rx;
        }
        state.notices.push(PendingNotice {
            notice,
            started: tx,
        });
        state.first_notice_at.get_or_insert_with(Instant::now);
        drop(state);
        self.shared.notice_notify.notify_waiters();
        rx
    }

    pub fn record_started(&self, started: SessionStarted) {
        let mut state = self.shared.lock();
        if state.closed {
            return;
        }
        state.started.push_back(started);
        drop(state);
        self.shared.started_notify.notify_waiters();
    }

    pub fn record_memory_consolidated(
        &self,
        data: BotMemoryConsolidatedData,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (done, rx) = oneshot::channel();
        let mut state = self.shared.lock();
        if state.closed {
            return rx;
        }
        state
            .memory_consolidated
            .push_back(PendingMemoryConsolidated { data, done });
        drop(state);
        self.shared.started_notify.notify_waiters();
        rx
    }

    pub fn hold(&self) -> NoticeInFlight {
        let mut state = self.shared.lock();
        if !state.closed {
            state.in_flight += 1;
        }
        NoticeInFlight {
            shared: Arc::clone(&self.shared),
            started: Vec::new(),
        }
    }

    pub fn has_pending(&self) -> bool {
        self.shared.has_pending()
    }
}

impl SessionInboxReceiver {
    pub fn handle(&self) -> SessionInbox {
        SessionInbox {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn has_pending(&self) -> bool {
        self.shared.has_pending()
    }

    fn notice_deadline(&self) -> Option<Instant> {
        let state = self.shared.lock();
        if state.notices.is_empty() {
            return None;
        }
        state.first_notice_at.map(|at| at + SESSION_NOTICE_DELAY)
    }

    pub async fn wait_notice_ready_when(&self, enabled: bool) {
        if !enabled {
            std::future::pending::<()>().await;
        }
        loop {
            let notified = self.shared.notice_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(deadline) = self.notice_deadline() {
                tokio::time::sleep_until(deadline).await;
                return;
            }
            notified.await;
        }
    }

    pub fn take_ready_notices_if(
        &self,
        ready: bool,
    ) -> Option<(Vec<SessionNotice>, NoticeInFlight)> {
        if !ready {
            return None;
        }
        let mut state = self.shared.lock();
        let due = !state.notices.is_empty()
            && state
                .first_notice_at
                .is_some_and(|at| Instant::now() >= at + SESSION_NOTICE_DELAY);
        if !due {
            return None;
        }
        let pending = std::mem::take(&mut state.notices);
        state.first_notice_at = None;
        state.in_flight += 1;
        let mut notices = Vec::with_capacity(pending.len());
        let mut started = Vec::with_capacity(pending.len());
        for entry in pending {
            notices.push(entry.notice);
            started.push(entry.started);
        }
        Some((
            notices,
            NoticeInFlight {
                shared: Arc::clone(&self.shared),
                started,
            },
        ))
    }

    pub fn try_recv_started(&self) -> Option<SessionStarted> {
        self.shared.lock().started.pop_front()
    }

    fn try_recv_item(
        &self,
        started_enabled: bool,
        memory_enabled: bool,
    ) -> Option<SessionInboxItem> {
        let mut state = self.shared.lock();
        if started_enabled && let Some(started) = state.started.pop_front() {
            return Some(SessionInboxItem::Started(started));
        }
        if memory_enabled && let Some(mc) = state.memory_consolidated.pop_front() {
            return Some(SessionInboxItem::MemoryConsolidated(mc));
        }
        None
    }

    pub async fn recv_started(&self) -> SessionStarted {
        loop {
            let notified = self.shared.started_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(started) = self.try_recv_started() {
                return started;
            }
            notified.await;
        }
    }

    pub async fn recv_item_when(
        &self,
        started_enabled: bool,
        memory_enabled: bool,
    ) -> SessionInboxItem {
        if !started_enabled && !memory_enabled {
            return std::future::pending::<SessionInboxItem>().await;
        }
        loop {
            let notified = self.shared.started_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.try_recv_item(started_enabled, memory_enabled) {
                return item;
            }
            notified.await;
        }
    }
}

pub fn is_memory_consolidation_turn(turn: &Turn) -> bool {
    turn.items.len() == 1
        && matches!(
            &turn.items[0],
            Item::Custom { kind, .. } if kind == BOT_MEMORY_CONSOLIDATED_KIND
        )
}

fn prepare_memory_consolidated(
    data: &BotMemoryConsolidatedData,
) -> Result<(EntryKind, Item), String> {
    let encoded = serde_json::to_value(data).map_err(|error| error.to_string())?;
    let entry = EntryKind::Custom {
        kind: BOT_MEMORY_CONSOLIDATED_KIND.into(),
        data: encoded,
    };
    Ok((entry, data.into_item()))
}

fn memory_consolidated_events(
    entry_id: String,
    existing_turn_id: Option<TurnId>,
    item: Item,
) -> Vec<EventKind> {
    if let Some(turn_id) = existing_turn_id {
        return vec![EventKind::ItemCompleted { turn_id, item }];
    }
    let ts = tiechui_session::now_ms();
    let turn_id = TurnId(entry_id);
    vec![
        EventKind::TurnStarted {
            turn: Turn {
                id: turn_id.clone(),
                status: TurnStatus::InProgress,
                items: vec![item.clone()],
                started_at: ts,
                ended_at: None,
                error: None,
                failure: None,
                model: None,
            },
        },
        EventKind::TurnCompleted {
            turn: Turn {
                id: turn_id,
                status: TurnStatus::Completed,
                items: vec![item],
                started_at: ts,
                ended_at: Some(ts),
                error: None,
                failure: None,
                model: None,
            },
        },
    ]
}

pub fn upsert_memory_consolidated_turn(
    turns: &mut Vec<Turn>,
    entry_id: &str,
    timestamp: u64,
    data: &BotMemoryConsolidatedData,
) {
    let item = data.into_item();
    for turn in turns.iter_mut().rev() {
        if let Some(slot) = turn.items.iter_mut().find(|existing| {
            BotMemoryConsolidatedData::from_item(existing)
                .is_some_and(|prev| prev.consolidation_id == data.consolidation_id)
        }) {
            *slot = item;
            return;
        }
    }
    turns.push(Turn {
        id: TurnId(entry_id.to_owned()),
        status: TurnStatus::Completed,
        items: vec![item],
        started_at: timestamp,
        ended_at: Some(timestamp),
        error: None,
        failure: None,
        model: None,
    });
}

pub fn session_notice_entry(
    session_id: &str,
    blocks: Vec<String>,
    notifications: &[NotificationItem],
) -> EntryKind {
    let details = serde_json::json!({
        "sessionId": session_id,
        "record_turn_end": true,
        "notifications": notifications,
    });
    EntryKind::CustomMessage {
        kind: SESSION_NOTICE_KIND.into(),
        text: String::new(),
        blocks,
        hidden: true,
        details,
    }
}

pub fn prepare_session_started(mut started: SessionStarted) -> Result<(EntryKind, Item), String> {
    if started.id.0.is_empty() {
        started.id = ItemId(tiechui_session::new_id());
    }
    let data = serde_json::to_value(&started).map_err(|error| error.to_string())?;
    let entry = EntryKind::Custom {
        kind: SESSION_STARTED_KIND.into(),
        data,
    };
    Ok((entry, started.into_item()))
}

pub fn session_started_item(entry_id: &str, data: &serde_json::Value) -> Option<Item> {
    let mut started = serde_json::from_value::<SessionStarted>(data.clone()).ok()?;
    if started.id.0.is_empty() {
        started.id = ItemId(entry_id.to_owned());
    }
    Some(started.into_item())
}
