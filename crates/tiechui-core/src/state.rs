//! Authoritative folded session state shared between session actors and `app-server`
//! so a lagged broadcast consumer can rebuild its projection without missing events.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use tiechui_protocol::app::LiveState;
use tiechui_protocol::{
    ApprovalId, BOT_MEMORY_CONSOLIDATED_KIND, BTW_EVENT, BotMemoryConsolidatedData, BtwEvent,
    BtwView, Event, EventKind, Item, ItemId, KnownItem, ModelInfo, PLAN_EVENT, QueueError,
    QueuedInput, RuntimeOptions, SessionEpoch, SessionPlanView, SubmissionId, ThinkingLevel,
    TokenUsage, Turn, TurnId,
};
use tokio::sync::{broadcast, oneshot};

#[derive(Default, Clone)]
pub struct SessionProjection {
    pub epoch: SessionEpoch,
    epoch_events: u64,
    thread: Option<Event>,
    usage: Vec<Event>,
    turn: Vec<Event>,
    turn_usage_newer: bool,
    latest: BTreeMap<String, Event>,
    plans: Vec<SessionPlanView>,
    approvals: Vec<(ApprovalId, Event)>,
    error: Option<Event>,
    retry: bool,
    side_busy_id: Option<String>,
}

impl SessionProjection {
    pub fn set_epoch(&mut self, epoch: SessionEpoch) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.epoch_events = 0;
            self.plans.clear();
            self.latest.retain(|_, event| {
                !matches!(
                    event.event,
                    EventKind::Extension { .. } | EventKind::QueueUpdated { .. }
                )
            });
            self.side_busy_id = None;
        }
    }

    pub fn watermark(&self) -> (u64, u64) {
        (self.epoch.0, self.epoch_events)
    }

    pub fn state(&self) -> LiveState {
        if self.has_main_approval() {
            LiveState::Waiting
        } else if !self.turn.is_empty() {
            LiveState::Running
        } else if self.retry {
            LiveState::Failed
        } else {
            LiveState::Idle
        }
    }

    fn has_main_approval(&self) -> bool {
        self.approvals.iter().any(|(_, event)| {
            !matches!(
                &event.event,
                EventKind::ApprovalRequested {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.0.starts_with("side-")
            )
        })
    }

    /// Whether a turn, a side reply, an approval, a compaction or queued input is under way.
    pub fn busy(&self) -> bool {
        let queued = matches!(
            self.latest.get("queue").map(|e| &e.event),
            Some(EventKind::QueueUpdated { steering, follow_up, .. })
                if !steering.is_empty() || !follow_up.is_empty()
        );
        queued
            || !self.turn.is_empty()
            || !self.approvals.is_empty()
            || self.side_busy()
            || self.latest.contains_key("compaction")
    }

    pub fn has_pending_approval(&self) -> bool {
        !self.approvals.is_empty()
    }

    pub fn side_busy(&self) -> bool {
        self.side_busy_id.is_some()
    }

    /// Visits every committed and in-flight item in chronological order without cloning history.
    pub fn visit_items(&self, visit: &mut impl FnMut(&Item)) {
        if let Some(Event {
            event: EventKind::ThreadStarted { thread, .. },
            ..
        }) = &self.thread
        {
            for turn in &thread.turns {
                for item in &turn.items {
                    visit(item);
                }
            }
        }
        for event in &self.turn {
            match &event.event {
                EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn } => {
                    for item in &turn.items {
                        visit(item);
                    }
                }
                EventKind::ItemStarted { item, .. } | EventKind::ItemCompleted { item, .. } => {
                    visit(item);
                }
                _ => {}
            }
        }
    }

    pub fn completed_turns(&self) -> &[Turn] {
        match self.thread.as_ref().map(|e| &e.event) {
            Some(EventKind::ThreadStarted { thread, .. }) => &thread.turns,
            _ => &[],
        }
    }

    pub fn find_memory_consolidation_turn_id(&self, consolidation_id: &str) -> Option<TurnId> {
        self.completed_turns().iter().rev().find_map(|turn| {
            turn.items
                .iter()
                .any(|item| {
                    BotMemoryConsolidatedData::from_item(item)
                        .is_some_and(|data| data.consolidation_id == consolidation_id)
                })
                .then(|| turn.id.clone())
        })
    }

    pub fn open_turn_events(&self) -> &[Event] {
        &self.turn
    }

    pub fn queue_state(&self) -> (&[QueuedInput], &[QueuedInput], bool) {
        match self.latest.get("queue").map(|e| &e.event) {
            Some(EventKind::QueueUpdated {
                steering,
                follow_up,
                paused,
                ..
            }) => (steering, follow_up, *paused),
            _ => (&[], &[], false),
        }
    }

    pub fn has_started(&self) -> bool {
        self.thread.is_some()
    }

    pub fn has_retry_event(&self) -> bool {
        self.latest.contains_key("retry")
    }

    pub fn has_queue_state(&self) -> bool {
        self.latest.contains_key("queue")
    }

    pub fn model(&self) -> Option<&ModelInfo> {
        match &self.latest.get("session")?.event {
            EventKind::SessionUpdated { model, .. } => Some(model),
            _ => None,
        }
    }

    pub fn thinking(&self) -> Option<ThinkingLevel> {
        match &self.latest.get("session")?.event {
            EventKind::SessionUpdated { thinking, .. } => *thinking,
            _ => None,
        }
    }

    pub fn runtime_options(&self) -> Option<&RuntimeOptions> {
        match &self.latest.get("session")?.event {
            EventKind::SessionUpdated {
                runtime_options, ..
            } => runtime_options.as_ref(),
            _ => None,
        }
    }

    pub fn btw_view(&self) -> Option<BtwView> {
        let EventKind::Extension { data, .. } = &self.latest.get("extension:btw")?.event else {
            return None;
        };
        match serde_json::from_value::<BtwEvent>(data.clone()).ok()? {
            BtwEvent::Update { view, .. } => Some(view),
            _ => None,
        }
    }

    pub fn extension_data(&self, name: &str) -> Option<&Value> {
        let key = format!("extension:{name}");
        match &self.latest.get(&key)?.event {
            EventKind::Extension { data, .. } => Some(data),
            _ => None,
        }
    }

    pub fn has_command(&self, name: &str) -> bool {
        match self.latest.get("commands").map(|e| &e.event) {
            Some(EventKind::CommandsUpdated { commands }) => {
                commands.iter().any(|cmd| cmd.name == name)
            }
            _ => true,
        }
    }

    pub fn pending_approval_turn(&self, approval_id: &ApprovalId) -> Option<Option<&TurnId>> {
        self.approvals
            .iter()
            .find(|(id, _)| id == approval_id)
            .map(|(_, event)| match &event.event {
                EventKind::ApprovalRequested { turn_id, .. } => turn_id.as_ref(),
                _ => None,
            })
    }

    pub fn apply(&mut self, event: &Event) {
        self.set_epoch(event.epoch);
        self.epoch_events += 1;
        if self.apply_turn_event(event) {
            return;
        }
        self.apply_session_event(event);
    }

    fn apply_turn_event(&mut self, event: &Event) -> bool {
        match &event.event {
            EventKind::ThreadStarted { thread, .. } => {
                self.apply_thread_started(event, &thread.turns)
            }
            EventKind::TurnStarted { .. } => {
                self.turn = vec![event.clone()];
                self.turn_usage_newer = false;
                self.error = None;
            }
            EventKind::ItemStarted { .. } => self.turn.push(event.clone()),
            EventKind::ItemDelta { item_id, delta, .. } => self.delta(event, item_id, delta),
            EventKind::ItemCompleted { turn_id, item } => {
                self.apply_item_completed(event, turn_id, item)
            }
            EventKind::TurnCompleted { turn } => self.apply_turn_completed(turn),
            EventKind::ApprovalRequested { approval_id, .. } => {
                self.approvals.push((approval_id.clone(), event.clone()));
            }
            EventKind::ApprovalResolved { approval_id } => {
                self.approvals.retain(|(id, _)| id != approval_id);
            }
            _ => return false,
        }
        true
    }

    fn apply_session_event(&mut self, event: &Event) {
        if let Some(key) = latest_event_key(&event.event) {
            if matches!(&event.event, EventKind::SessionUpdated { .. }) {
                self.turn_usage_newer = false;
            }
            self.keep(key, event);
            return;
        }
        match &event.event {
            EventKind::Error { .. } => self.error = Some(event.clone()),
            EventKind::RetryAvailable { available } => {
                self.retry = *available;
                self.keep("retry", event);
            }
            EventKind::CompactionEnded { .. } => {
                self.latest.remove("compaction");
            }
            EventKind::TokenUsageUpdated {
                turn_id,
                last,
                total,
                ..
            } => self.apply_token_usage(event, turn_id, *last, *total),
            EventKind::Extension { name, data } => self.apply_extension(name, data, event),
            _ => {}
        }
    }

    fn apply_thread_started(&mut self, event: &Event, turns: &[Turn]) {
        self.plans.clear();
        for item in turns.iter().flat_map(|turn| &turn.items) {
            if let Item::Custom { kind, payload } = item
                && kind == PLAN_EVENT
                && let Some(data) = payload.get("data")
            {
                self.apply_plan(data);
            }
        }
        self.thread = Some(event.clone());
        self.usage.clear();
        self.turn.clear();
        self.turn_usage_newer = false;
        self.approvals.clear();
        self.error = None;
        self.side_busy_id = None;
        self.latest.remove("extension:btw");
    }

    fn apply_item_completed(&mut self, event: &Event, turn_id: &TurnId, item: &Item) {
        if self.apply_completed_turn_item_patch(turn_id, item) {
            return;
        }
        let id = item.id();
        self.turn.retain(|e| match &e.event {
            EventKind::ItemStarted { item, .. } => item.id() != id,
            EventKind::ItemDelta { item_id, .. } => Some(item_id) != id.as_ref(),
            _ => true,
        });
        self.turn.push(event.clone());
    }

    fn apply_completed_turn_item_patch(&mut self, turn_id: &TurnId, item: &Item) -> bool {
        let is_memory = is_bot_memory_consolidated_item(item);
        if (!is_memory && !matches!(item, Item::Known(KnownItem::UserMessage { .. })))
            || self.active_turn_id() == Some(turn_id)
        {
            return false;
        }
        let Some(turn) = self.completed_turn_mut(turn_id) else {
            return false;
        };
        if is_memory {
            upsert_item_by_id(&mut turn.items, item.clone());
        } else {
            turn.items.push(item.clone());
        }
        true
    }

    fn completed_turn_mut(&mut self, turn_id: &TurnId) -> Option<&mut Turn> {
        let EventKind::ThreadStarted { thread, .. } = &mut self.thread.as_mut()?.event else {
            return None;
        };
        thread
            .turns
            .iter_mut()
            .rev()
            .find(|turn| &turn.id == turn_id)
    }

    fn apply_turn_completed(&mut self, turn: &Turn) {
        let turn_events = std::mem::take(&mut self.turn);
        let sync_session = std::mem::take(&mut self.turn_usage_newer);
        for turn_event in turn_events {
            if let EventKind::TokenUsageUpdated {
                turn_id,
                last,
                total,
                ..
            } = &turn_event.event
            {
                let (turn_id, last, total) = (turn_id.clone(), *last, *total);
                upsert_usage_event(&mut self.usage, &turn_id, turn_event);
                if sync_session {
                    self.update_session_usage(last, total);
                }
            }
        }
        if let Some(Event {
            event: EventKind::ThreadStarted { thread, .. },
            ..
        }) = &mut self.thread
        {
            thread.turns.push(turn.clone());
        }
    }

    fn apply_token_usage(
        &mut self,
        event: &Event,
        turn_id: &TurnId,
        last: TokenUsage,
        total: TokenUsage,
    ) {
        if self.active_turn_id() == Some(turn_id) {
            upsert_usage_event(&mut self.turn, turn_id, event.clone());
            self.turn_usage_newer = true;
        } else {
            upsert_usage_event(&mut self.usage, turn_id, event.clone());
            self.update_session_usage(last, total);
        }
    }

    fn active_turn_id(&self) -> Option<&TurnId> {
        self.turn.first().and_then(|event| match &event.event {
            EventKind::TurnStarted { turn } => Some(&turn.id),
            _ => None,
        })
    }

    fn update_session_usage(&mut self, last: TokenUsage, total: TokenUsage) {
        if let Some(Event {
            event:
                EventKind::SessionUpdated {
                    context,
                    total: kept,
                    ..
                },
            ..
        }) = self.latest.get_mut("session")
        {
            *context = Some(last);
            *kept = total;
        }
    }

    fn apply_extension(&mut self, name: &str, data: &Value, event: &Event) {
        if name == PLAN_EVENT {
            self.apply_plan(data);
            return;
        }
        if name != BTW_EVENT {
            self.keep(&format!("extension:{name}"), event);
            return;
        }
        match serde_json::from_value::<BtwEvent>(data.clone()) {
            Ok(BtwEvent::Update { view, .. }) => {
                self.side_busy_id = view.busy.then_some(view.id);
                self.keep("extension:btw", event);
            }
            Ok(BtwEvent::Closed) => {
                self.side_busy_id = None;
                self.latest.remove("extension:btw");
            }
            Ok(BtwEvent::Models { .. }) => {}
            Err(_) => self.keep("extension:btw", event),
        }
    }

    fn apply_plan(&mut self, data: &Value) {
        if let Ok(plan) = serde_json::from_value::<SessionPlanView>(data.clone()) {
            self.plans.retain(|previous| !previous.same_scope(&plan));
            if !plan.steps.is_empty() {
                self.plans.push(plan);
            }
        }
    }

    /// Events that rebuild the current state, in an order a client can apply.
    pub fn snapshot(&self) -> Vec<Event> {
        let mut events: Vec<_> = self
            .thread
            .iter()
            .chain(&self.usage)
            .chain(self.latest.values())
            .chain(&self.turn)
            .chain(&self.error)
            .chain(self.approvals.iter().map(|(_, event)| event))
            .cloned()
            .collect();
        if let Some(thread) = &self.thread {
            events.extend(self.plans.iter().map(|plan| Event {
                thread_id: thread.thread_id.clone(),
                epoch: self.epoch,
                submission_id: None,
                event: EventKind::Extension {
                    name: PLAN_EVENT.into(),
                    data: serde_json::json!(plan),
                },
            }));
        }
        events
    }

    fn keep(&mut self, key: &str, event: &Event) {
        self.latest.insert(key.into(), event.clone());
    }

    fn delta(&mut self, event: &Event, id: &ItemId, delta: &str) {
        let appends = self.turn.iter().any(|e| {
            matches!(&e.event, EventKind::ItemStarted { item: Item::Known(
                KnownItem::AssistantMessage { id: started, .. }
                | KnownItem::Thinking { id: started, .. }
                | KnownItem::ToolCall { id: started, .. },
            ), .. } if started == id)
        });
        let previous = self.turn.iter_mut().rev().find_map(|e| match &mut e.event {
            EventKind::ItemDelta { item_id, delta, .. } if item_id == id => Some(delta),
            _ => None,
        });
        match previous {
            Some(previous) if appends => previous.push_str(delta),
            Some(previous) => *previous = delta.into(),
            None => self.turn.push(event.clone()),
        }
    }
}

fn is_bot_memory_consolidated_item(item: &Item) -> bool {
    matches!(
        item,
        Item::Custom { kind, .. } if kind == BOT_MEMORY_CONSOLIDATED_KIND
    )
}

fn upsert_item_by_id(items: &mut Vec<Item>, next: Item) {
    if let Some(item_id) = next.id()
        && let Some(slot) = items
            .iter_mut()
            .find(|existing| existing.id().as_ref() == Some(&item_id))
    {
        *slot = next;
        return;
    }
    items.push(next);
}

fn latest_event_key(kind: &EventKind) -> Option<&'static str> {
    match kind {
        EventKind::CompactionStarted { .. } | EventKind::CompactionProgress { .. } => {
            Some("compaction")
        }
        EventKind::SessionUpdated { .. } => Some("session"),
        EventKind::ModelsUpdated { .. } => Some("models"),
        EventKind::CommandsUpdated { .. } => Some("commands"),
        EventKind::ResourcesUpdated { .. } => Some("resources"),
        EventKind::QueueUpdated { .. } => Some("queue"),
        _ => None,
    }
}

fn upsert_usage_event(events: &mut Vec<Event>, turn_id: &TurnId, event: Event) {
    if let Some(existing) = events.iter_mut().find(|existing| {
        matches!(
            &existing.event,
            EventKind::TokenUsageUpdated { turn_id: id, .. } if id == turn_id
        )
    }) {
        *existing = event;
    } else {
        events.push(event);
    }
}

pub fn is_btw_settled(kind: &EventKind) -> bool {
    let EventKind::Extension { name, data } = kind else {
        return false;
    };
    name == BTW_EVENT
        && matches!(
            serde_json::from_value::<BtwEvent>(data.clone()),
            Ok(BtwEvent::Closed)
                | Ok(BtwEvent::Update {
                    view: BtwView { busy: false, .. },
                    ..
                })
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionReceipt {
    Accepted,
    QueueApplied,
    QueueRejected(QueueError),
    EpochMismatch,
    Rejected(&'static str),
    Closed,
}

impl From<Result<(), QueueError>> for SubmissionReceipt {
    fn from(result: Result<(), QueueError>) -> Self {
        match result {
            Ok(()) => Self::QueueApplied,
            Err(error) => Self::QueueRejected(error),
        }
    }
}

pub struct SubmissionReceiptGuard {
    state: Arc<SessionState>,
    id: SubmissionId,
    rx: Option<oneshot::Receiver<SubmissionReceipt>>,
}

impl SubmissionReceiptGuard {
    pub async fn recv(mut self) -> SubmissionReceipt {
        let Some(rx) = self.rx.take() else {
            return SubmissionReceipt::Closed;
        };
        rx.await.unwrap_or(SubmissionReceipt::Closed)
    }
}

impl Drop for SubmissionReceiptGuard {
    fn drop(&mut self) {
        self.state.lock().receipts.remove(&self.id);
    }
}

struct StateInner {
    projection: SessionProjection,
    sender: Option<broadcast::Sender<Event>>,
    tracks_receipts: bool,
    receipts: HashMap<SubmissionId, oneshot::Sender<SubmissionReceipt>>,
}

/// Authoritative session projection synchronized with the actor's broadcast sender.
pub struct SessionState {
    inner: Mutex<StateInner>,
}

impl SessionState {
    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StateInner {
                projection: SessionProjection::default(),
                sender: None,
                tracks_receipts: false,
                receipts: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, StateInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn watermark(&self) -> (u64, u64) {
        self.lock().projection.watermark()
    }

    pub fn read_projection<R>(&self, f: impl FnOnce(&SessionProjection) -> R) -> R {
        f(&self.lock().projection)
    }

    /// Registers a submission receipt if this session actor tracks submission acknowledgements.
    pub fn register_receipt(self: &Arc<Self>, id: SubmissionId) -> Option<SubmissionReceiptGuard> {
        let mut inner = self.lock();
        if !inner.tracks_receipts {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        if inner.sender.is_none() {
            let _ = tx.send(SubmissionReceipt::Closed);
        } else {
            inner.receipts.insert(id.clone(), tx);
        }
        Some(SubmissionReceiptGuard {
            state: Arc::clone(self),
            id,
            rx: Some(rx),
        })
    }

    /// Returns a linearizable projection snapshot together with a fresh broadcast receiver
    /// subscribed at the exact same event boundary (or `None` once the actor has exited).
    pub fn resync(&self) -> (SessionProjection, Option<broadcast::Receiver<Event>>) {
        let inner = self.lock();
        (
            inner.projection.clone(),
            inner.sender.as_ref().map(broadcast::Sender::subscribe),
        )
    }
}

/// Actor-owned event publisher that keeps `SessionState` synchronized with `broadcast::Sender`.
pub struct EventBus {
    state: Arc<SessionState>,
}

impl EventBus {
    pub fn new(capacity: usize) -> (Self, broadcast::Receiver<Event>, Arc<SessionState>) {
        Self::create(capacity, false)
    }

    pub fn new_with_receipts(
        capacity: usize,
    ) -> (Self, broadcast::Receiver<Event>, Arc<SessionState>) {
        Self::create(capacity, true)
    }

    fn create(
        capacity: usize,
        tracks_receipts: bool,
    ) -> (Self, broadcast::Receiver<Event>, Arc<SessionState>) {
        let (sender, receiver) = broadcast::channel(capacity);
        let state = Arc::new(SessionState {
            inner: Mutex::new(StateInner {
                projection: SessionProjection::default(),
                sender: Some(sender),
                tracks_receipts,
                receipts: HashMap::new(),
            }),
        });
        (
            Self {
                state: state.clone(),
            },
            receiver,
            state,
        )
    }

    pub fn emit(&self, event: Event) {
        self.emit_then(event, || {});
    }

    pub fn emit_then(&self, event: Event, after_apply: impl FnOnce()) {
        let mut inner = self.state.lock();
        inner.projection.apply(&event);
        after_apply();
        if let Some(sender) = &inner.sender {
            let _ = sender.send(event);
        }
    }

    pub fn plan_changed(&self, plan: &SessionPlanView) -> bool {
        let state = self.state.lock();
        match state.projection.plans.iter().find(|p| p.same_scope(plan)) {
            Some(previous) => {
                previous.steps != plan.steps || previous.explanation != plan.explanation
            }
            None => !plan.steps.is_empty(),
        }
    }

    pub fn find_memory_consolidation_turn_id(&self, consolidation_id: &str) -> Option<TurnId> {
        self.state
            .lock()
            .projection
            .find_memory_consolidation_turn_id(consolidation_id)
    }

    pub fn resolve_receipt(&self, id: &SubmissionId, receipt: SubmissionReceipt) {
        let tx = self.state.lock().receipts.remove(id);
        if let Some(tx) = tx {
            let _ = tx.send(receipt);
        }
    }
}

impl Drop for EventBus {
    fn drop(&mut self) {
        let mut inner = self.state.lock();
        inner.sender = None;
        for (_, tx) in inner.receipts.drain() {
            let _ = tx.send(SubmissionReceipt::Closed);
        }
    }
}
