//! Single-owner session execution over protocol submissions and events.

mod actors;
mod commands;
mod compaction;
mod cross_model_trim;
mod estimate;
mod inspection;
mod interactions;
mod interception;
mod loop_guard;
mod media_retry;
mod notification_history;
pub mod queue;
mod replay;
mod retry;
mod runaway_guard;
mod runtime;
mod session_inbox;
mod state;
mod stream;
pub mod textgen;
mod tool_window;
mod turn;
mod validation;

pub use actors::{
    ChildProgress, child_turns, deliver_child_event, drain_child_steers, next_child_steer,
    send_child_input,
};
pub use interactions::{Inbox, Interactions};
pub use notification_history::build_notification_turn;
pub use retry::{BoundedRetry, RetryPolicy};
pub use session_inbox::{
    NoticeInFlight, PendingMemoryConsolidated, SESSION_NOTICE_KIND, SessionInbox, SessionInboxItem,
    SessionInboxReceiver, SessionNotice, is_memory_consolidation_turn, prepare_session_started,
    session_notice_entry, session_started_item, upsert_memory_consolidated_turn,
};
pub use state::{
    EventBus, SessionProjection, SessionState, SubmissionReceipt, SubmissionReceiptGuard,
    is_btw_settled,
};

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::BoxStream;
use queue::{InputBatch, InputQueue, QueueChange, queued_input};
use tiechui_model::{
    Content, Message, ModelRequest, ReasoningLevel, Role, StopReason, StreamEvent, ToolCall,
    ToolResult, Usage,
};
use tiechui_module_api::{
    LifecycleContext, LifecycleEvent, LifecycleOutcome, Registry, SessionEvent, TurnInput,
};
use tiechui_protocol::*;
use tiechui_providers::{ErrorKind, ModelProvider, ProviderError};
use tiechui_session::{EntryKind, ModelRef, SessionError, SessionStore};
use tiechui_tools::{ExecutionScope, ToolContext, ToolOutput, ToolScheduler, ToolUpdate};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Fragment order and all fragment bytes are caller-owned and retained verbatim.
pub fn assemble_system_prompt(fragments: &[String]) -> String {
    fragments.join("\n\n")
}

fn extract_selected_skill_blocks(system: &str) -> Vec<String> {
    const OPEN: &str = "<selected_skill ";
    const CLOSE: &str = "</selected_skill>";
    let mut blocks = Vec::new();
    let mut rest = system;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start..];
        let Some(end) = after.find(CLOSE) else {
            break;
        };
        let block_end = end + CLOSE.len();
        blocks.push(after[..block_end].to_owned());
        rest = &after[block_end..];
    }
    blocks
}

pub struct SessionConfig {
    pub compaction: tiechui_module_api::CompactionConfig,
    pub session: tiechui_module_api::SessionBudgetConfig,
    pub model: ModelRef,
    pub thinking: Option<ReasoningLevel>,
    pub providers: BTreeMap<String, Arc<dyn ModelProvider>>,
    pub registry: Registry,
    pub retry: Arc<dyn RetryPolicy>,
    /// Prompts from interactive modules; headless sessions have none.
    pub interactions: Option<Inbox>,
    /// The first epoch. A host that replaces a client's session continues the count, so the
    /// client can tell the old session's events from the new one's.
    pub epoch: SessionEpoch,
    /// Caps message prompt-cache writes at the short retention; set for short-lived child sessions.
    pub short_cache: bool,
}

pub struct SessionHandle {
    pub submissions: mpsc::Sender<Box<Submission>>,
    pub events: broadcast::Receiver<Event>,
    pub state: Arc<SessionState>,
    pub inbox: SessionInbox,
    /// Dropping all submission senders or cancelling shutdown settles the active turn.
    pub task: JoinHandle<Result<(), String>>,
}

enum TurnRequest {
    Input(InputBatch),
    Retry(SubmissionId),
}

struct CachedBranchView {
    epoch: SessionEpoch,
    leaf: String,
    view: tiechui_module_api::BranchView,
}

#[derive(Clone, PartialEq, Eq)]
struct ProjectionCacheKey {
    epoch: SessionEpoch,
    leaf: String,
    model: ModelRef,
    tools_fingerprint: u64,
    system_hash: u64,
    cache_cold: bool,
    excluded_len: usize,
}

type HistoryEntry = (Message, Option<ModelRef>, Option<StopReason>);
type ProjectedHistory = (Vec<HistoryEntry>, Vec<Message>, bool);

struct CachedProjection {
    key: ProjectionCacheKey,
    history: Vec<HistoryEntry>,
    temporary: Vec<Message>,
    projected: bool,
}

struct PreparedRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<tiechui_model::ToolSpec>,
    pub assembled_system: bool,
    pub wire_system: Option<String>,
    pub durable: usize,
    pub projected: bool,
    pub temporary_tail: usize,
    pub input_tokens: u64,
    pub prefix_tokens: u64,
    pub meta: estimate::UsageAnchorMeta,
}

#[derive(Clone)]
struct CommittedRequestPrefix {
    model: ModelRef,
    system: Option<Message>,
    tools: Vec<tiechui_model::ToolSpec>,
}

/// All mutable session and turn state lives in this task. Worker callbacks carry epochs.
pub struct SessionActor {
    published_resources: std::sync::Mutex<Option<Vec<tiechui_protocol::Resource>>>,
    branch_view_cache: std::sync::Mutex<Option<CachedBranchView>>,
    cached_projection: Option<CachedProjection>,
    store: Option<SessionStore>,
    config: SessionConfig,
    registry: Arc<Registry>,
    scheduler: Arc<ToolScheduler>,
    thread: ThreadId,
    epoch: SessionEpoch,
    model: ModelRef,
    /// The level last asked for; `thinking` is it clamped to the current model.
    requested: Option<ReasoningLevel>,
    thinking: Option<ReasoningLevel>,
    total: Usage,
    turn_total: Usage,
    /// The latest request's usage on the current branch: what the context holds.
    context: Option<Usage>,
    excluded: HashSet<String>,
    system: String,
    system_fragments: Vec<tiechui_module_api::PromptFragment>,
    system_stale: bool,
    last_turn_input: Option<TurnInput>,
    preserved_retry_selected_skills: Vec<String>,
    staged_prefix: Option<CommittedRequestPrefix>,
    last_committed_prefix: Option<CommittedRequestPrefix>,
    last_request: Option<tiechui_module_api::RequestObservation>,
    request_meta: estimate::UsageAnchorMeta,
    usage_prefixes: VecDeque<(String, estimate::UsageAnchorMeta)>,
    /// Per-model monotonic time of the latest response that read or wrote the prompt cache.
    cache_touch: Vec<(ModelRef, std::time::Instant)>,
    session_context: Vec<String>,
    turn_context: Vec<String>,
    turn: Option<Turn>,
    last_turn: Option<TurnId>,
    turn_anchor: Option<String>,
    notification_turn: Option<String>,
    submission: Option<SubmissionId>,
    sequence: u64,
    request_sequence: u64,
    stream_items: BTreeMap<u32, ItemId>,
    stream_order: Vec<u32>,
    tool_items: BTreeMap<String, ItemId>,
    queue: InputQueue,
    /// Inputs queued by commands, numbering their submission ids.
    submitted: u64,
    navigation: Option<Submission>,
    cancel: CancellationToken,
    turn_deadline: Option<tokio::time::Instant>,
    shutdown: CancellationToken,
    closing: bool,
    ops: mpsc::Receiver<Box<Submission>>,
    events: EventBus,
    updates_tx: mpsc::UnboundedSender<ToolUpdate>,
    updates: mpsc::UnboundedReceiver<ToolUpdate>,
    inbox: Option<Inbox>,
    session_inbox: SessionInboxReceiver,
    pending_notice_guard: Option<NoticeInFlight>,
    prompts: interactions::Queue,
    commands_tx: mpsc::UnboundedSender<commands::Request>,
    commands_rx: mpsc::UnboundedReceiver<commands::Request>,
    command_cancel: CancellationToken,
    input_blocked: bool,
    automatic_input: Option<tiechui_module_api::Continuation>,
    /// Runtime extension asked first for idle work, so one cannot starve the others.
    next_extension: usize,
    settled: Option<TurnStatus>,
    turn_is_retry: bool,
    retry_available: bool,
    retry_wake: Option<CancellationToken>,
    compacting: bool,
    pending_compaction: Option<Submission>,
    pending_shell: Option<Submission>,
    breaker: compaction::Breaker,
    fork_snapshot: Arc<std::sync::Mutex<Option<Arc<actors::ForkSnapshot>>>>,
    last_wire_request: Option<Arc<actors::WireRequest>>,
    overrides: actors::ActorOverrides,
    media_cache: Arc<media_retry::RejectedMediaCache>,
    tool_window: tool_window::ToolWindow,
}

impl SessionActor {
    /// Open/create the store on a blocking thread before transferring ownership here.
    pub fn spawn(
        store: SessionStore,
        config: SessionConfig,
        shutdown: CancellationToken,
    ) -> SessionHandle {
        Self::spawn_with_overrides(store, config, actors::ActorOverrides::default(), shutdown)
    }

    pub(crate) fn spawn_with_overrides(
        store: SessionStore,
        config: SessionConfig,
        overrides: actors::ActorOverrides,
        shutdown: CancellationToken,
    ) -> SessionHandle {
        let (actor, submissions, receiver, state) = Self::new(store, config, overrides, shutdown);
        let inbox = actor.session_inbox.handle();
        let task = tokio::spawn(actor.run());
        SessionHandle {
            submissions,
            events: receiver,
            state,
            inbox,
            task,
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_with_media_cache(
        store: SessionStore,
        config: SessionConfig,
        media_cache: Arc<media_retry::RejectedMediaCache>,
        shutdown: CancellationToken,
    ) -> SessionHandle {
        Self::spawn_with_overrides(
            store,
            config,
            actors::ActorOverrides {
                media_cache: Some(media_cache),
                ..actors::ActorOverrides::default()
            },
            shutdown,
        )
    }

    fn new(
        store: SessionStore,
        mut config: SessionConfig,
        overrides: actors::ActorOverrides,
        shutdown: CancellationToken,
    ) -> (
        Self,
        mpsc::Sender<Box<Submission>>,
        broadcast::Receiver<Event>,
        Arc<SessionState>,
    ) {
        let (submissions, ops) = mpsc::channel(64);
        let (events, receiver, state) = EventBus::new_with_receipts(1024);
        let (_, session_inbox) = SessionInbox::channel();
        let (updates_tx, updates) = mpsc::unbounded_channel();
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let registry = Arc::new(std::mem::take(&mut config.registry));
        let inbox = config.interactions.take();
        let epoch = config.epoch;
        let sequence = store.entries().len() as u64;
        let mut actor = Self {
            published_resources: std::sync::Mutex::new(None),
            branch_view_cache: std::sync::Mutex::new(None),
            cached_projection: None,
            thread: ThreadId(store.header().id.clone()),
            model: config.model.clone(),
            requested: config.thinking,
            thinking: config.thinking,
            system: String::new(),
            system_fragments: vec![],
            system_stale: false,
            last_turn_input: None,
            preserved_retry_selected_skills: vec![],
            staged_prefix: None,
            last_committed_prefix: None,
            last_request: None,
            request_meta: estimate::UsageAnchorMeta::default(),
            usage_prefixes: VecDeque::new(),
            cache_touch: Vec::new(),
            session_context: vec![],
            turn_context: vec![],
            config,
            store: Some(store),
            registry,
            scheduler: Arc::default(),
            epoch,
            total: Usage::default(),
            turn_total: Usage::default(),
            context: None,
            excluded: HashSet::new(),
            turn: None,
            last_turn: None,
            turn_anchor: None,
            notification_turn: None,
            submission: None,
            sequence,
            request_sequence: 0,
            stream_items: BTreeMap::new(),
            stream_order: vec![],
            tool_items: BTreeMap::new(),
            queue: InputQueue::default(),
            submitted: sequence,
            navigation: None,
            cancel: CancellationToken::new(),
            turn_deadline: None,
            shutdown: shutdown.clone(),
            closing: false,
            ops,
            events,
            updates_tx,
            updates,
            inbox,
            session_inbox,
            pending_notice_guard: None,
            prompts: interactions::Queue::default(),
            commands_tx,
            commands_rx,
            command_cancel: shutdown.child_token(),
            input_blocked: false,
            automatic_input: None,
            next_extension: 0,
            settled: None,
            turn_is_retry: false,
            retry_available: false,
            retry_wake: None,
            compacting: false,
            pending_compaction: None,
            pending_shell: None,
            breaker: compaction::Breaker::default(),
            fork_snapshot: Arc::default(),
            last_wire_request: None,
            media_cache: overrides
                .media_cache
                .clone()
                .unwrap_or_else(media_retry::process_cache),
            overrides,
            tool_window: tool_window::ToolWindow::default(),
        };
        actor.sync_inherited_tool_window();
        (actor, submissions, receiver, state)
    }

    fn store(&self) -> Result<&SessionStore, String> {
        self.store
            .as_ref()
            .ok_or_else(|| "session store unavailable".into())
    }

    fn invalidate_branch_view(&self) {
        *self
            .branch_view_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn storage<T: Send + 'static>(
        &mut self,
        operation: impl FnOnce(&mut SessionStore) -> Result<T, SessionError> + Send + 'static,
    ) -> Result<T, String> {
        let mut store = self.store.take().ok_or("session store unavailable")?;
        let (store, result) = tokio::task::spawn_blocking(move || {
            let result = operation(&mut store);
            (store, result)
        })
        .await
        .map_err(|error| error.to_string())?;
        self.store = Some(store);
        self.invalidate_branch_view();
        if let Err(error) = &result
            && error.is_disk_full()
        {
            self.emit(EventKind::Extension {
                name: tiechui_protocol::DISK_FULL_EVENT.into(),
                data: serde_json::Value::Null,
            });
        }
        result.map_err(|error| error.to_string())
    }

    async fn append(&mut self, kind: EntryKind) -> Result<String, String> {
        // Settlement writes must survive turn cancellation to close every tool call.
        self.storage(move |store| {
            store
                .append(kind, &CancellationToken::new())
                .map(|entry| entry.id.clone())
        })
        .await
    }

    fn emit(&self, event: EventKind) {
        self.emit_then(event, || {});
    }

    fn emit_then(&self, event: EventKind, after_apply: impl FnOnce()) {
        let event = Event {
            submission_id: self.submission.clone(),
            thread_id: self.thread.clone(),
            epoch: self.epoch,
            event,
        };
        if matches!(
            event.event,
            EventKind::TurnStarted { .. }
                | EventKind::TurnCompleted { .. }
                | EventKind::ItemStarted { .. }
                | EventKind::ItemDelta { .. }
                | EventKind::ItemCompleted { .. }
                | EventKind::TokenUsageUpdated { .. }
                | EventKind::Extension { .. }
        ) {
            for observer in self.registry.turn_observers() {
                observer.observe(&event);
            }
        }
        self.events.emit_then(event, after_apply);
    }

    fn publish_thread(&mut self, replay: bool) {
        *self
            .published_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.observe_session(SessionEvent::Started {
            thread_id: self.thread.clone(),
            epoch: self.epoch,
        });
        let (turns, turn_usage) = match self.history_replay() {
            Ok(replayed) => replayed,
            Err(message) => {
                self.emit(EventKind::Error { message });
                (vec![], vec![])
            }
        };
        self.last_turn = turns.last().map(|turn| turn.id.clone());
        self.emit(EventKind::ThreadStarted {
            replay,
            thread: Thread {
                id: self.thread.clone(),
                epoch: self.epoch,
                turns,
            },
        });
        for entry in turn_usage {
            self.emit(EventKind::TokenUsageUpdated {
                turn_id: entry.turn_id,
                last: entry.last,
                total: entry.total,
                turn_total: Some(tokens(entry.raw_turn_total)),
            });
        }
        if let Some(content) = self.saved_draft() {
            self.emit(EventKind::ComposerRestored { content });
        }
        self.publish_session();
        self.publish_queue();
        self.emit(EventKind::ModelsUpdated {
            models: self
                .config
                .providers
                .iter()
                .flat_map(|(provider, models)| {
                    models.models().into_iter().map(|model| ModelRef {
                        provider: provider.clone(),
                        model,
                    })
                })
                .map(|model| self.model_info(&model))
                .collect(),
        });
        self.publish_resources();
        self.emit(EventKind::CommandsUpdated {
            commands: self
                .registry
                .commands()
                .iter()
                .map(|command| command.info())
                .collect(),
        });
    }

    fn levels(&self, model: &ModelRef) -> Vec<Option<ReasoningLevel>> {
        self.config.providers.get(&model.provider).map_or_else(
            || vec![None],
            |provider| provider.thinking_levels(&model.model),
        )
    }

    fn model_info(&self, model: &ModelRef) -> ModelInfo {
        let capabilities = self
            .config
            .providers
            .get(&model.provider)
            .map(|provider| provider.capabilities(&model.model));
        ModelInfo {
            provider: model.provider.clone(),
            id: model_display_id(model).unwrap_or_default(),
            context_window: capabilities.as_ref().map_or(0, |c| c.context_window),
            reasoning: capabilities.as_ref().is_some_and(|c| c.reasoning),
            runtime_options: None,
            thinking_levels: self
                .levels(model)
                .into_iter()
                .map(protocol_thinking)
                .collect(),
        }
    }

    /// Model, thinking level and usage, for status displays.
    fn publish_resources(&self) {
        let resources = self.registry.resources();
        let mut previous = self
            .published_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if previous.as_ref() == Some(&resources) {
            return;
        }
        *previous = Some(resources.clone());
        drop(previous);
        self.emit(EventKind::ResourcesUpdated { resources });
    }

    fn bind_actors(&self) {
        if self.registry.actor_clients().is_empty() {
            return;
        }
        let runner: Arc<dyn tiechui_module_api::ChildRunner> = Arc::new(actors::Runner {
            providers: self.config.providers.clone(),
            model: self.model.clone(),
            thinking: self.requested,
            session: self.config.session.clone(),
            retry: self.config.retry.clone(),
            fork_snapshot: self.fork_snapshot.clone(),
            media_cache: self.media_cache.clone(),
        });
        for client in self.registry.actor_clients() {
            client.bind(runner.clone());
        }
    }

    fn active_thinking(&self) -> ThinkingLevel {
        protocol_thinking(if self.levels(&self.model).is_empty() {
            self.requested
        } else {
            self.thinking
        })
    }

    fn publish_session(&mut self) {
        self.bind_actors();
        if self
            .queue
            .release_reservations_except(Some(&self.queue_target()))
        {
            self.publish_queue();
        }
        self.emit(EventKind::SessionUpdated {
            model: self.model_info(&self.model),
            thinking: Some(self.active_thinking()),
            runtime_options: None,
            context: self.context.map(tokens),
            total: tokens(self.total),
        });
    }

    /// Clients render resumed sessions from the current branch.
    fn history_replay(&self) -> Result<(Vec<Turn>, Vec<notification_history::TurnUsage>), String> {
        Self::replay_branch(current_branch(self.store()?)?)
    }

    fn replay_handoff_entry(
        entry: &tiechui_session::Entry,
        data: &serde_json::Value,
        turns: &mut Vec<Turn>,
        seen_entry_ids: &HashSet<String>,
    ) {
        let Ok(handoff) = serde_json::from_value::<tiechui_protocol::RuntimeHandoff>(data.clone())
        else {
            return;
        };
        let valid = handoff
            .first_entry_id
            .as_deref()
            .is_none_or(|id| seen_entry_ids.contains(id))
            && handoff
                .last_entry_id
                .as_deref()
                .is_none_or(|id| seen_entry_ids.contains(id));
        if valid {
            turns.push(Turn {
                id: TurnId(entry.id.clone()),
                status: TurnStatus::Completed,
                items: vec![handoff.into_item()],
                started_at: entry.timestamp,
                ended_at: Some(entry.timestamp),
                error: None,
                failure: None,
                model: None,
            });
        }
    }

    fn replay_derived_turn_entry(
        entry: &tiechui_session::Entry,
        data: &serde_json::Value,
        turns: &mut Vec<Turn>,
    ) {
        let Some(derived_from) = data.get("derived_from").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(reason) = data
            .get("reason")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
        else {
            return;
        };
        let marker = tiechui_protocol::DerivedTurnMarker {
            id: ItemId(format!("{}-derived", entry.id)),
            derived_from: TurnId(derived_from.to_owned()),
            reason,
        };
        turns.push(Turn {
            id: TurnId(entry.id.clone()),
            status: TurnStatus::Completed,
            items: vec![marker.into_item()],
            started_at: entry.timestamp,
            ended_at: Some(entry.timestamp),
            error: None,
            failure: None,
            model: None,
        });
    }

    fn replay_runtime_item_entry(
        entry: &tiechui_session::Entry,
        data: &serde_json::Value,
        turns: &mut [Turn],
    ) {
        let (Some(turn), Ok(item)) = (
            turns.last_mut(),
            serde_json::from_value::<Item>(data.clone()),
        ) else {
            return;
        };
        let id = item.id();
        match id.and_then(|id| turn.items.iter().position(|k| k.id().as_ref() == Some(&id))) {
            Some(index) => turn.items[index] = item,
            None => turn.items.push(item),
        }
        turn.ended_at = Some(entry.timestamp);
    }

    fn replay_session_started_entry(
        entry: &tiechui_session::Entry,
        data: &serde_json::Value,
        turns: &mut [Turn],
    ) {
        if let Some(turn) = turns.last_mut()
            && let Some(item) = session_inbox::session_started_item(&entry.id, data)
        {
            turn.items.push(item);
        }
    }

    fn replay_custom_entry(
        entry: &tiechui_session::Entry,
        kind: &str,
        data: &serde_json::Value,
        turns: &mut Vec<Turn>,
        seen_entry_ids: &HashSet<String>,
    ) {
        match kind {
            PLAN_EVENT => {
                if let Some(turn) = turns.last_mut() {
                    turn.items.push(plan_item(entry.id.clone(), data.clone()));
                }
            }
            tiechui_protocol::SESSION_STARTED_KIND => {
                Self::replay_session_started_entry(entry, data, turns);
            }
            tiechui_protocol::HANDOFF_KIND => {
                Self::replay_handoff_entry(entry, data, turns, seen_entry_ids);
            }
            tiechui_protocol::DERIVED_TURN_KIND => {
                Self::replay_derived_turn_entry(entry, data, turns);
            }
            tiechui_protocol::BOT_MEMORY_CONSOLIDATED_KIND => {
                if let Ok(parsed) = serde_json::from_value::<
                    tiechui_protocol::BotMemoryConsolidatedData,
                >(data.clone())
                {
                    session_inbox::upsert_memory_consolidated_turn(
                        turns,
                        &entry.id,
                        entry.timestamp,
                        &parsed,
                    );
                }
            }
            "runtime.item" => Self::replay_runtime_item_entry(entry, data, turns),
            _ => {}
        }
    }

    fn replay_message_items(
        entry_id: &str,
        message: &Message,
        details: Option<&serde_json::Value>,
    ) -> Vec<KnownItem> {
        if message.role == Role::User {
            return queue::replay_users(
                queue::UserItemIds::Indexed(entry_id),
                &message.content,
                details,
            );
        }
        let mut items = Vec::new();
        for (index, content) in message.content.iter().cloned().enumerate() {
            let id = ItemId(format!("{entry_id}-{index}"));
            match (message.role, content) {
                (Role::Tool, Content::ToolResult(result)) => {
                    let is_error = result.is_error;
                    items.push(KnownItem::ToolResult {
                        id,
                        call_id: ItemId(result.call_id),
                        output: serde_json::json!({ "content": result.content, "is_error": is_error, "details": details }),
                        is_error,
                        deferred: false,
                        total_bytes: None,
                    });
                }
                (Role::Assistant, content) => items.extend(content_item(content, id)),
                _ => {}
            }
        }
        items
    }

    fn opens_new_replay_turn(
        entry: &tiechui_session::Entry,
        message: &Message,
        details: Option<&serde_json::Value>,
        turns_empty: bool,
    ) -> bool {
        let steered = details
            .and_then(|d| d.get("runtime.steer"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        (message.role == Role::User
            && !steered
            && !matches!(entry.kind, EntryKind::CustomMessage { .. }))
            || turns_empty
    }

    fn replay_message_entry(entry: &tiechui_session::Entry, turns: &mut Vec<Turn>) {
        if matches!(entry.kind, EntryKind::CustomMessage { hidden: true, .. }) {
            return;
        }
        let Some((message, model, _)) = entry.kind.context_message() else {
            return;
        };
        let details = if let EntryKind::Message { details, .. } = &entry.kind {
            details.as_ref()
        } else {
            None
        };
        let items = Self::replay_message_items(&entry.id, &message, details);
        if Self::opens_new_replay_turn(entry, &message, details, turns.is_empty()) {
            turns.push(Turn {
                id: TurnId(entry.id.clone()),
                status: TurnStatus::Completed,
                items: vec![],
                started_at: entry.timestamp,
                ended_at: None,
                error: None,
                failure: None,
                model: None,
            });
        }
        if let Some(turn) = turns.last_mut() {
            turn.items.extend(items.into_iter().map(Item::Known));
            if message.role == Role::Assistant
                && let Some(model) = model.as_ref().and_then(model_display_id)
            {
                turn.model = Some(model);
            }
            turn.ended_at = Some(entry.timestamp);
        }
    }

    fn replay_branch(
        path: Vec<&tiechui_session::Entry>,
    ) -> Result<(Vec<Turn>, Vec<notification_history::TurnUsage>), String> {
        let mut turns: Vec<Turn> = Vec::new();
        let mut turn_usage: Vec<notification_history::TurnUsage> = Vec::new();
        let mut requests = std::collections::HashMap::new();
        let mut branch_total = Usage::default();
        let mut seen_entry_ids = HashSet::new();
        for entry in path {
            let entry_id = entry.id.clone();
            if record_history_usage(
                entry,
                turns.last_mut(),
                &mut requests,
                &mut branch_total,
                &mut turn_usage,
            ) || queue::replay_late_steer(entry, turns.iter_mut())
                || notification_history::replay(&mut turns, &mut turn_usage, entry)
            {
                seen_entry_ids.insert(entry_id);
                continue;
            }
            match &entry.kind {
                EntryKind::Custom { kind, data } => {
                    Self::replay_custom_entry(entry, kind, data, &mut turns, &seen_entry_ids);
                }
                EntryKind::Compaction {
                    summary,
                    tokens_before,
                    usage,
                    details,
                    ..
                } => {
                    let turn_id = TurnId(entry.id.clone());
                    turns.push(Turn {
                        id: turn_id.clone(),
                        status: TurnStatus::Completed,
                        items: vec![Item::Known(KnownItem::Compaction {
                            id: ItemId(entry.id.clone()),
                            summary: summary.clone(),
                            tokens_before: *tokens_before,
                            degraded: details["degraded"] == true,
                        })],
                        started_at: entry.timestamp,
                        ended_at: Some(entry.timestamp),
                        error: None,
                        failure: None,
                        model: None,
                    });
                    record_compaction_usage(*usage, turn_id, &mut branch_total, &mut turn_usage);
                }
                _ => Self::replay_message_entry(entry, &mut turns),
            }
            seen_entry_ids.insert(entry_id);
        }
        Ok((turns, turn_usage))
    }

    fn apply_recovery_entry(
        kind: &EntryKind,
        retry_available: &mut bool,
        retry_notification: &mut Option<String>,
        retry_system: &mut String,
        retry_context: &mut Vec<String>,
        retry_input: &mut Option<Vec<InputContent>>,
    ) {
        match kind {
            EntryKind::Custom { kind, data } if kind == "request_recovery" => {
                *retry_available = data["system"].is_string();
                *retry_notification = data["notification_turn"].as_str().map(str::to_owned);
                *retry_system = data["system"].as_str().unwrap_or_default().into();
                *retry_context = data["context"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect();
                *retry_input = data
                    .get("input")
                    .and_then(|value| serde_json::from_value(value.clone()).ok());
            }
            EntryKind::Message { .. } | EntryKind::Compaction { .. } => {
                *retry_available = false;
                *retry_input = None;
            }
            _ => {}
        }
    }

    fn apply_branch_model_entry(
        &self,
        kind: &EntryKind,
        model: &mut ModelRef,
        explicit_model: &mut bool,
        thinking: &mut Option<ReasoningLevel>,
    ) {
        match kind {
            EntryKind::ModelChange { model: next }
                if self.config.providers.contains_key(&next.provider) =>
            {
                *model = next.clone();
                *explicit_model = true;
            }
            EntryKind::Message {
                model: Some(next), ..
            } if !*explicit_model && self.config.providers.contains_key(&next.provider) => {
                *model = next.clone();
            }
            EntryKind::ThinkingChange { level } => *thinking = *level,
            _ => {}
        }
    }

    fn apply_branch_context_entry(
        kind: &EntryKind,
        context: &mut Option<Usage>,
        excluded: &mut HashSet<String>,
    ) {
        match kind {
            EntryKind::Usage { usage, .. } => *context = Some(*usage),
            EntryKind::Compaction { .. } => *context = None,
            EntryKind::Custom { kind, data } if kind == "request_omission" => {
                if let Some(ids) = data.as_array() {
                    excluded.extend(ids.iter().filter_map(|id| id.as_str().map(str::to_owned)));
                }
            }
            _ => {}
        }
    }

    fn compute_thread_usage(entries: &[tiechui_session::Entry]) -> Usage {
        let mut total = Usage::default();
        let mut requests = std::collections::HashMap::new();
        // Usage is thread-wide, including branches that are no longer active.
        for entry in entries {
            if let EntryKind::Compaction {
                usage: Some(usage), ..
            } = &entry.kind
            {
                add_usage(&mut total, *usage);
            }
            if let EntryKind::Custom { kind, data } = &entry.kind
                && kind == compaction::FAILED_SUMMARY_USAGE
                && let Ok(usage) = serde_json::from_value(data.clone())
            {
                add_usage(&mut total, usage);
            }
            if let EntryKind::Usage {
                usage, request_id, ..
            } = &entry.kind
            {
                let id = request_id.as_ref().unwrap_or(&entry.id);
                let previous = requests.insert(id, *usage).unwrap_or_default();
                replace_usage(&mut total, previous, *usage);
            }
        }
        total
    }

    fn restore(&mut self) -> Result<(), String> {
        let store = self.store()?;
        let path = store
            .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
            .map_err(|error| error.to_string())?;
        let mut model = self.config.model.clone();
        let mut thinking = self.config.thinking;
        let mut excluded = HashSet::new();
        let mut explicit_model = false;
        let mut context = None;
        let mut retry_available = false;
        let mut retry_notification = None;
        let mut retry_system = String::new();
        let mut retry_context = Vec::new();
        let mut retry_input: Option<Vec<InputContent>> = None;
        for entry in path {
            Self::apply_recovery_entry(
                &entry.kind,
                &mut retry_available,
                &mut retry_notification,
                &mut retry_system,
                &mut retry_context,
                &mut retry_input,
            );
            self.apply_branch_model_entry(
                &entry.kind,
                &mut model,
                &mut explicit_model,
                &mut thinking,
            );
            Self::apply_branch_context_entry(&entry.kind, &mut context, &mut excluded);
        }
        let total = Self::compute_thread_usage(store.entries());
        let cwd = PathBuf::from(&store.header().cwd);
        self.queue = InputQueue::restore(store)?;
        self.thinking = clamp(thinking, &self.levels(&model));
        self.requested = thinking;
        self.model = model;
        self.excluded = excluded;
        self.turn_anchor = None;
        self.notification_turn = retry_notification.filter(|_| retry_available);
        self.retry_available = retry_available;
        if retry_available {
            self.last_turn_input = retry_input.map(|content| TurnInput { cwd, content });
            self.preserved_retry_selected_skills = if self.last_turn_input.is_none() {
                extract_selected_skill_blocks(&retry_system)
            } else {
                Vec::new()
            };
            self.system = retry_system;
            self.turn_context = retry_context;
        } else {
            self.last_turn_input = None;
            self.preserved_retry_selected_skills.clear();
        }
        self.total = total;
        self.turn_total = Usage::default();
        self.context = context;
        self.cache_touch.clear();
        Ok(())
    }

    async fn run(mut self) -> Result<(), String> {
        let result = self.run_inner().await;
        if let Err(error) = &result {
            self.fail_turn(error.clone(), None).await;
        }
        self.quiesce().await;
        self.runtime(tiechui_module_api::RuntimeEvent::Shutdown)
            .await?;
        self.command_cancel.cancel();
        self.observe_session(SessionEvent::Ended {
            thread_id: self.thread.clone(),
            epoch: self.epoch,
        });
        if !self.overrides.is_child {
            self.lifecycle(LifecycleEvent::SessionEnd, CancellationToken::new())
                .await?;
        }
        result
    }

    async fn lifecycle(
        &mut self,
        event: LifecycleEvent,
        cancel: CancellationToken,
    ) -> Result<LifecycleOutcome, String> {
        let ctx = LifecycleContext {
            session_id: self.thread.0.clone(),
            turn_id: self
                .turn
                .as_ref()
                .map(|turn| turn.id.0.clone())
                .unwrap_or_default(),
            cwd: PathBuf::from(&self.store()?.header().cwd),
            transcript_path: Some(self.store()?.path().to_owned()),
            model: self.model.model.0.clone(),
        };
        let registry = self.registry.clone();
        let outcome = self
            .drive(run_lifecycle_interceptors(registry, event, ctx, cancel))
            .await??;
        if !outcome.diagnostics.is_empty() {
            self.append(EntryKind::Custom {
                kind: "extension.diagnostics".into(),
                data: serde_json::json!(outcome.diagnostics),
            })
            .await?;
        }
        Ok(outcome)
    }

    fn observe_session(&self, event: SessionEvent) {
        for observer in self.registry.session_observers() {
            observer.observe(&event);
        }
    }

    async fn notify_session_start(&mut self) -> Result<bool, String> {
        let resumed = self.store()?.entries().iter().any(|entry| {
            matches!(&entry.kind, EntryKind::Message { message, .. } if message.role == Role::User)
        });
        let outcome = self
            .lifecycle(
                LifecycleEvent::SessionStart { resumed },
                self.shutdown.child_token(),
            )
            .await?;
        self.session_context.extend(outcome.context);
        if let Some(message) = outcome.stop {
            self.emit(EventKind::Error { message });
            return Ok(false);
        }
        Ok(true)
    }

    async fn startup_session(&mut self) -> Result<bool, String> {
        self.restore()?;
        self.clear_empty_failure_pause().await?;
        self.ensure_settings().await?;
        self.publish_thread(false);
        self.runtime(tiechui_module_api::RuntimeEvent::Restore { navigation: false })
            .await?;
        self.sync_prefix_window(false).await?;
        self.inherit_runtime().await?;
        self.emit(EventKind::RetryAvailable {
            available: self.retry_available,
        });
        self.notify_session_start().await
    }

    async fn poll_idle_select(
        &mut self,
        resources_tick: &mut tokio::time::Interval,
    ) -> Result<IdleStep, String> {
        let can_deliver_notice = self.can_deliver_session_notice();
        // Prompts first: a withdrawal sent before an answer is applied before it.
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => {
                self.closing = true;
                Ok(IdleStep::Close)
            }
            message = interactions::next(&mut self.inbox) => {
                self.interaction(message);
                Ok(IdleStep::Continue)
            }
            Some(request) = self.commands_rx.recv() => {
                self.command_request(request).await;
                Ok(IdleStep::Continue)
            }
            item = self.session_inbox.recv_item_when(true, true) => {
                self.handle_idle_inbox_item(item).await?;
                Ok(IdleStep::Continue)
            }
            op = self.ops.recv() => Ok(match op {
                Some(submission) => IdleStep::Submit(*submission),
                None => IdleStep::Close,
            }),
            _ = self.session_inbox.wait_notice_ready_when(can_deliver_notice) => {
                self.deliver_session_notices().await?;
                Ok(IdleStep::Continue)
            }
            _ = resources_tick.tick() => {
                self.publish_resources();
                self.runtime(tiechui_module_api::RuntimeEvent::Tick).await?;
                Ok(IdleStep::Continue)
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)), if !self.registry.runtime_extensions().is_empty() => {
                self.continue_idle().await?;
                Ok(IdleStep::Continue)
            }
            update = self.updates.recv() => {
                if let Some(update) = update {
                    self.tool_update(update);
                }
                Ok(IdleStep::Continue)
            }
        }
    }

    async fn retry_idle(&mut self, submission_id: SubmissionId) -> Result<(), String> {
        if let Some(message) = self.retry_blocked() {
            self.emit(EventKind::Error {
                message: message.into(),
            });
        } else if self.retry_available {
            self.run_turn(TurnRequest::Retry(submission_id)).await?;
        } else {
            self.emit(EventKind::Error {
                message: "No failed request to retry.".into(),
            });
        }
        Ok(())
    }

    async fn run_shell_and_navigate(&mut self, submission: Submission) -> Result<(), String> {
        self.shell(submission).await?;
        if let Some(navigation) = self.navigation.take() {
            self.control(navigation).await?;
        }
        Ok(())
    }

    async fn dispatch_idle_submission(&mut self, submission: Submission) -> Result<(), String> {
        match submission.op {
            Op::Compact { ref instructions } => {
                self.run_manual_compact(&submission.id, instructions.clone())
                    .await
            }
            Op::Retry => self.retry_idle(submission.id).await,
            Op::UserInput {
                content, client_id, ..
            } => {
                let input = queued_input(submission.id, content, client_id, self.queue_target());
                self.run_turn(TurnRequest::Input(input.into())).await
            }
            Op::RunShell { .. } => self.run_shell_and_navigate(submission).await,
            _ => self.control(submission).await,
        }
    }

    async fn next_idle_step(
        &mut self,
        resources_tick: &mut tokio::time::Interval,
    ) -> Result<IdleStep, String> {
        if let Some(pending) = self
            .pending_compaction
            .take()
            .or_else(|| self.pending_shell.take())
        {
            return Ok(IdleStep::Submit(pending));
        }
        if let Some(input) = self
            .queue
            .take_native(&self.queue_target(), InputDelivery::FollowUp)
        {
            if let Some(entry) = self.queue.defer_steering_entry() {
                self.append(entry).await?;
            }
            self.publish_queue();
            self.run_turn(TurnRequest::Input(input)).await?;
            return Ok(IdleStep::Continue);
        }
        self.poll_idle_select(resources_tick).await
    }

    async fn handle_idle_submission(&mut self, submission: Submission) -> Result<(), String> {
        let Some(submission) = self.accept_submission(submission, false).await? else {
            return Ok(());
        };
        self.dispatch_idle_submission(submission).await
    }

    async fn run_inner(&mut self) -> Result<(), String> {
        if !self.startup_session().await? {
            return Ok(());
        }
        let mut resources_tick = tokio::time::interval(std::time::Duration::from_secs(1));
        while !self.closing && !self.shutdown.is_cancelled() {
            match self.next_idle_step(&mut resources_tick).await? {
                IdleStep::Submit(submission) => self.handle_idle_submission(submission).await?,
                IdleStep::Continue => continue,
                IdleStep::Close => break,
            }
        }
        Ok(())
    }

    fn manual_compact_status(&mut self, outcome: compaction::CompactOutcome) -> TurnStatus {
        if self.cancel.is_cancelled() {
            return TurnStatus::Interrupted;
        }
        match outcome {
            compaction::CompactOutcome::Compacted => TurnStatus::Completed,
            compaction::CompactOutcome::Stopped(message) => {
                self.emit(EventKind::Error { message });
                TurnStatus::Failed
            }
            compaction::CompactOutcome::Terminal(_, failure) => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.failure = failure;
                }
                TurnStatus::Failed
            }
            compaction::CompactOutcome::NotCompacted => TurnStatus::Failed,
        }
    }

    async fn run_manual_compact(
        &mut self,
        submission_id: &SubmissionId,
        instructions: Option<String>,
    ) -> Result<(), String> {
        self.open_turn(submission_id, None);
        let outcome = self
            .compact(CompactionReason::Manual, instructions, false)
            .await?;
        let status = self.manual_compact_status(outcome);
        self.complete(status).await;
        if let Some(navigation) = self.navigation.take() {
            self.control(navigation).await?;
        }
        Ok(())
    }

    async fn ensure_settings(&mut self) -> Result<(), String> {
        let store = self.store()?;
        let path = store
            .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
            .map_err(|error| error.to_string())?;
        let has_model = path
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::ModelChange { .. }));
        let has_thinking = path
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::ThinkingChange { .. }));
        if !has_model {
            self.append(EntryKind::ModelChange {
                model: self.model.clone(),
            })
            .await?;
        }
        if !has_thinking {
            self.append(EntryKind::ThinkingChange {
                level: self.requested,
            })
            .await?;
        }
        Ok(())
    }

    fn accepts(&self, submission: &Submission) -> bool {
        submission.thread_id == self.thread && submission.epoch == self.epoch
    }

    async fn try_apply_queue_submission(
        &mut self,
        submission: &Submission,
    ) -> Result<bool, String> {
        let active_turn = self.turn.as_ref().map(|turn| &turn.id);
        let Some(change) = self.queue.apply(&submission.op, active_turn) else {
            return Ok(false);
        };
        if let Some(entry) = self.queue.change_entry(&submission.op, &change) {
            self.append(entry).await?;
        }
        self.clear_empty_failure_pause().await?;
        let previous = self.submission.replace(submission.id.clone());
        let result = change.and_then(|change| self.apply_queue_change(change));
        self.submission = previous;
        self.events
            .resolve_receipt(&submission.id, SubmissionReceipt::from(result));
        Ok(true)
    }

    async fn accept_submission(
        &mut self,
        submission: Submission,
        busy: bool,
    ) -> Result<Option<Submission>, String> {
        if !self.accepts(&submission) {
            self.events
                .resolve_receipt(&submission.id, SubmissionReceipt::EpochMismatch);
            return Ok(None);
        }
        if self.try_apply_queue_submission(&submission).await? {
            return Ok(None);
        }
        match submission.op {
            Op::UserInput {
                content,
                delivery,
                client_id,
            } if busy || !self.queue.can_start_directly(delivery) => {
                if self.retry_wake.is_some() {
                    self.cancel.cancel();
                }
                let input = queued_input(
                    submission.id.clone(),
                    content,
                    client_id,
                    self.queue_target(),
                );
                self.enqueue(input, delivery).await?;
                self.events
                    .resolve_receipt(&submission.id, SubmissionReceipt::QueueApplied);
                Ok(None)
            }
            _ => {
                self.events
                    .resolve_receipt(&submission.id, SubmissionReceipt::Accepted);
                Ok(Some(submission))
            }
        }
    }

    fn control_retry(&self) {
        if let Some(message) = self.retry_blocked() {
            self.emit(EventKind::Error {
                message: message.into(),
            });
        } else if let Some(wake) = &self.retry_wake {
            wake.cancel();
        } else {
            self.emit(EventKind::Error {
                message: "A request is already running.".into(),
            });
        }
    }

    async fn control_set_model(&mut self, provider: String, model: String) -> Result<(), String> {
        let model = ModelRef {
            provider,
            model: tiechui_model::ModelId(model),
        };
        if self
            .config
            .providers
            .get(&model.provider)
            .is_none_or(|provider| provider.capabilities(&model.model).context_window == 0)
        {
            self.emit(EventKind::Error {
                message: "unknown model or provider".into(),
            });
            return Ok(());
        }
        self.append(EntryKind::ModelChange {
            model: model.clone(),
        })
        .await?;
        let changed = self.model != model;
        if changed {
            self.cached_projection = None;
        }
        self.model = model;
        self.last_request = None;
        self.thinking = clamp(self.requested, &self.levels(&self.model));
        if changed {
            self.notify_prefix_window_reset("model_change").await?;
        }
        self.publish_session();
        Ok(())
    }

    async fn control_set_thinking(&mut self, level: ThinkingLevel) -> Result<(), String> {
        let next = thinking_level(level);
        if next != self.requested {
            self.append(EntryKind::ThinkingChange { level: next })
                .await?;
        }
        self.requested = next;
        self.thinking = clamp(self.requested, &self.levels(&self.model));
        self.publish_session();
        Ok(())
    }

    async fn control_branch(&mut self, entry_id: String) -> Result<(), String> {
        self.runtime(tiechui_module_api::RuntimeEvent::BeforeNavigate)
            .await?;
        match self.storage(move |store| store.branch_to(&entry_id)).await {
            Ok(()) => {
                // Keep navigation durable even when no input or image refill follows.
                self.append(EntryKind::Custom {
                    kind: "session.branch".into(),
                    data: serde_json::Value::Null,
                })
                .await?;
                self.new_epoch(true).await
            }
            Err(message) => {
                self.emit(EventKind::Error { message });
                Ok(())
            }
        }
    }

    async fn control_reload(&mut self) -> Result<(), String> {
        self.storage(|store| store.reload(&CancellationToken::new()))
            .await?;
        self.new_epoch(false).await
    }

    async fn control(&mut self, submission: Submission) -> Result<(), String> {
        let previous = self.submission.replace(submission.id);
        match submission.op {
            Op::InputState { blocked } => self.input_blocked = blocked,
            Op::InterruptIdle => {
                self.runtime(tiechui_module_api::RuntimeEvent::Interrupt)
                    .await?
            }
            Op::Retry => self.control_retry(),
            Op::SetModel { provider, model } => self.control_set_model(provider, model).await?,
            Op::SetThinking { level } => self.control_set_thinking(level).await?,
            Op::Branch { entry_id } => self.control_branch(entry_id).await?,
            Op::Reload => self.control_reload().await?,
            Op::ClearDraft => self.save_draft(vec![]).await?,
            Op::RunCommand { name, arguments } => self.command(name, arguments).await,
            Op::CommandInput { name, data } => self.command_input(name, data).await,
            Op::RunShell { .. } => self.emit(EventKind::Error {
                message: "shell commands run between turns".into(),
            }),
            Op::SwitchRuntime { .. } => self.emit(EventKind::Error {
                message: "runtime switching is handled by app-server".into(),
            }),
            Op::SetRuntimeOptions { .. } => self.emit(EventKind::Error {
                message: "runtime chui does not support set_runtime_options".into(),
            }),
            Op::ApprovalResponse {
                approval_id,
                turn_id,
                decision,
            } => self.answer_prompt(&approval_id, turn_id.as_ref(), decision),
            Op::Interrupt { turn_id } => self.interrupt_turn(&turn_id).await?,
            Op::UserInput { .. }
            | Op::Compact { .. }
            | Op::MoveQueued { .. }
            | Op::EditQueued { .. }
            | Op::DeleteQueued { .. }
            | Op::SendQueuedNow { .. }
            | Op::SendAllQueued { .. }
            | Op::SteerQueuedHead { .. }
            | Op::SetQueuePaused { .. }
            | Op::Retract { .. } => {}
        }
        self.submission = previous;
        Ok(())
    }

    async fn command_input(&mut self, name: String, data: serde_json::Value) {
        if let Some(command) = self
            .registry
            .commands()
            .iter()
            .find(|c| c.info().name == name && c.background())
            .cloned()
            && let Err(error) = self
                .background_command(command, String::new(), Some(data))
                .await
        {
            self.emit(EventKind::Error { message: error.0 });
        }
    }

    async fn interrupt_turn(&mut self, turn_id: &TurnId) -> Result<(), String> {
        if self.turn.as_ref().is_some_and(|turn| &turn.id == turn_id) {
            self.cancel.cancel();
        } else {
            self.runtime(tiechui_module_api::RuntimeEvent::InterruptTurn(
                turn_id.clone(),
            ))
            .await?;
        }
        let shown = self.shown();
        self.prompts.clear_turn(turn_id);
        self.publish_prompts(shown);
        Ok(())
    }

    fn queue_target(&self) -> QueueTarget {
        QueueTarget {
            runtime: DEFAULT_RUNTIME.into(),
            provider: self.model.provider.clone(),
            model: model_display_id(&self.model).unwrap_or_default(),
            runtime_options: RuntimeOptions::default(),
            thinking: Some(self.active_thinking()),
        }
    }

    async fn clear_empty_failure_pause(&mut self) -> Result<bool, String> {
        let Some(entry) = self.queue.clear_failure_pause_if_empty() else {
            return Ok(false);
        };
        self.append(entry).await?;
        Ok(true)
    }

    fn publish_queue(&self) {
        self.emit(self.queue.snapshot());
    }

    async fn enqueue(&mut self, input: QueuedInput, delivery: InputDelivery) -> Result<(), String> {
        let entry = self.queue.push(input, delivery);
        self.append(entry).await?;
        self.publish_queue();
        Ok(())
    }

    fn apply_queue_change(&mut self, change: QueueChange) -> Result<(), QueueError> {
        match change {
            QueueChange::Unchanged => return Ok(()),
            QueueChange::Updated => {}
            QueueChange::Retracted(inputs) => self.emit(EventKind::InputRetracted { inputs }),
            QueueChange::SendNow { message_id, count } => {
                if self.queue.pending(&message_id)?.target != self.queue_target() {
                    return Err(QueueError::TargetMismatch);
                }
                if let Some(turn) = &self.turn
                    && (turn.model.is_none() || self.cancel.is_cancelled())
                {
                    return Err(QueueError::CannotSteer);
                }
                self.queue.reserve(&message_id, count);
            }
        }
        self.publish_queue();
        Ok(())
    }

    async fn new_epoch(&mut self, replay: bool) -> Result<(), String> {
        self.quiesce().await;
        self.command_cancel.cancel();
        self.command_cancel = self.shutdown.child_token();
        self.last_request = None;
        self.staged_prefix = None;
        self.last_committed_prefix = None;
        self.cached_projection = None;
        self.cache_touch.clear();
        self.clear_fork_snapshot();
        self.invalidate_branch_view();
        self.system_fragments.clear();
        self.system_stale = self.overrides.system.is_none();
        self.last_turn_input = None;
        self.preserved_retry_selected_skills.clear();
        let shown = self.shown();
        self.prompts.clear();
        self.publish_prompts(shown);
        self.epoch.0 = self
            .epoch
            .0
            .checked_add(1)
            .ok_or("session epoch exhausted")?;
        self.pending_shell = None;
        self.restore()?;
        self.clear_empty_failure_pause().await?;
        self.ensure_settings().await?;
        self.publish_thread(replay);
        self.runtime(tiechui_module_api::RuntimeEvent::Restore { navigation: replay })
            .await?;
        self.sync_prefix_window(replay).await?;
        self.emit(EventKind::RetryAvailable {
            available: self.retry_available,
        });
        Ok(())
    }

    fn accepts_interrupt_shell(&self) -> bool {
        self.turn.is_some()
            && self.cancel.is_cancelled()
            && self.pending_compaction.is_none()
            && self.pending_shell.is_none()
            && self.navigation.is_none()
            && self.queue.is_empty()
    }

    fn schedule_busy_compact(&mut self, submission: Submission) {
        if self.compacting {
            self.emit(EventKind::Error {
                message: "Compaction is already in progress".into(),
            });
        } else {
            self.pending_compaction = Some(submission);
            self.cancel.cancel();
        }
    }

    fn schedule_busy_branch(
        &mut self,
        submission: Submission,
        entry_id: &str,
    ) -> Result<(), String> {
        if let Err(error) = self.store()?.path_to_root(entry_id) {
            self.emit(EventKind::Error {
                message: error.to_string(),
            });
        } else {
            self.navigation = Some(submission);
            self.cancel.cancel();
        }
        Ok(())
    }

    async fn dispatch_busy_op(&mut self, submission: Submission) -> Result<(), String> {
        match submission.op {
            Op::Compact { .. } => {
                self.schedule_busy_compact(submission);
                Ok(())
            }
            Op::InterruptIdle if self.compacting => {
                self.cancel.cancel();
                Ok(())
            }
            Op::RunShell { .. } if self.accepts_interrupt_shell() => {
                self.pending_shell = Some(submission);
                Ok(())
            }
            Op::Branch { ref entry_id } => {
                let entry_id = entry_id.clone();
                self.schedule_busy_branch(submission, &entry_id)
            }
            Op::Reload => {
                self.navigation = Some(submission);
                self.cancel.cancel();
                Ok(())
            }
            _ => self.control(submission).await,
        }
    }

    async fn busy(&mut self, submission: Submission) -> Result<(), String> {
        if self.navigation.is_some()
            && matches!(
                submission.op,
                Op::UserInput { .. }
                    | Op::CommandInput { .. }
                    | Op::Compact { .. }
                    | Op::RunShell { .. }
                    | Op::Retry
            )
        {
            self.events
                .resolve_receipt(&submission.id, SubmissionReceipt::EpochMismatch);
            return Ok(());
        }
        let Some(submission) = self.accept_submission(submission, true).await? else {
            return Ok(());
        };
        self.dispatch_busy_op(submission).await
    }

    async fn drive<F: Future>(&mut self, work: F) -> Result<F::Output, String> {
        tokio::pin!(work);
        let mut failure = None;
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(1),
        );
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled(), if !self.closing => { self.closing = true; self.cancel.cancel(); }
                message = interactions::next(&mut self.inbox) => self.interaction(message),
                op = self.ops.recv(), if !self.closing => {
                    if let Some(op) = op {
                        if let Err(error) = self.busy(*op).await { self.cancel.cancel(); failure.get_or_insert(error); }
                    }
                    else { self.closing = true; self.cancel.cancel(); }
                }
                started = self.session_inbox.recv_started() => {
                    self.handle_busy_session_started(started, &mut failure).await;
                }
                update = self.updates.recv() => { if let Some(update) = update { self.tool_update(update); } }
                Some(request) = self.commands_rx.recv() => self.command_request(request).await,
                result = &mut work => return match failure { Some(error) => Err(error), None => Ok(result) },
                _ = ticker.tick() => {
                    self.publish_resources();
                    if let Err(error) = self.runtime(tiechui_module_api::RuntimeEvent::Tick).await { self.cancel.cancel(); failure.get_or_insert(error); }
                },
            }
        }
    }

    fn answer_prompt(
        &mut self,
        approval_id: &ApprovalId,
        turn_id: Option<&TurnId>,
        decision: ApprovalDecision,
    ) {
        let shown = self.shown();
        match self.prompts.answer(approval_id, turn_id, decision) {
            Ok(()) => self.publish_prompts(shown),
            Err(message) => self.emit(EventKind::Error { message }),
        }
    }

    fn enqueue_prompt(&mut self, mut message: interactions::Message) {
        if let interactions::Message::Ask(prompt) = &mut message
            && prompt.bind_active_turn
            && prompt.turn_id.is_none()
        {
            prompt.turn_id = self.turn.as_ref().map(|turn| turn.id.clone());
        }
        let shown = self.shown();
        self.prompts.apply(message);
        self.publish_prompts(shown);
    }

    fn interaction(&mut self, message: Option<interactions::Message>) {
        match message {
            Some(message) => self.enqueue_prompt(message),
            None => self.inbox = None,
        }
    }

    fn shown(&self) -> Option<ApprovalId> {
        self.prompts.head().map(|prompt| prompt.id.clone())
    }

    /// Tells the client when the head of the queue changed from `shown`.
    fn publish_prompts(&self, shown: Option<ApprovalId>) {
        let head = self.prompts.head();
        if head.map(|prompt| &prompt.id) == shown.as_ref() {
            return;
        }
        if let Some(approval_id) = shown {
            self.emit(EventKind::ApprovalResolved { approval_id });
        }
        if let Some(prompt) = head {
            self.emit(EventKind::ApprovalRequested {
                turn_id: prompt.turn_id.clone(),
                approval_id: prompt.id.clone(),
                request: prompt.request.clone(),
            });
        }
    }

    async fn drain_submissions(&mut self) -> Result<(), String> {
        while let Ok(submission) = self.ops.try_recv() {
            self.busy(*submission).await?;
        }
        if self.shutdown.is_cancelled() {
            self.closing = true;
            self.cancel.cancel();
        }
        Ok(())
    }

    fn tool_update(&self, update: ToolUpdate) {
        if update.epoch == self.epoch
            && let Some(turn) = &self.turn
            && let Some(id) = self.tool_items.get(&update.call_id)
        {
            self.emit(EventKind::ItemDelta {
                turn_id: turn.id.clone(),
                item_id: id.clone(),
                delta: serde_json::to_string(&update.output).unwrap_or_default(),
            });
        }
    }

    fn item(&mut self, item: KnownItem) {
        if let Some(turn) = &self.turn {
            self.emit(EventKind::ItemStarted {
                turn_id: turn.id.clone(),
                item: Item::Known(item.clone()),
            });
        }
        self.completed_item(item);
    }

    fn completed_item(&mut self, item: KnownItem) {
        if let Some(turn) = &mut self.turn {
            let turn_id = turn.id.clone();
            let item = Item::Known(item);
            turn.items.push(item.clone());
            self.emit(EventKind::ItemCompleted { turn_id, item });
        }
    }

    fn custom_item(&mut self, item: Item) {
        if let Some(turn) = &self.turn {
            self.emit(EventKind::ItemStarted {
                turn_id: turn.id.clone(),
                item: item.clone(),
            });
        }
        if let Some(turn) = &mut self.turn {
            let turn_id = turn.id.clone();
            turn.items.push(item.clone());
            self.emit(EventKind::ItemCompleted { turn_id, item });
        }
    }

    async fn automatic_user(
        &mut self,
        input: tiechui_module_api::Continuation,
        content: Vec<InputContent>,
    ) -> Result<(), String> {
        let mut details = serde_json::json!({
            "sessionId": self.thread.0,
            "identity": input.identity,
            "generation": input.generation,
        });
        if !input.notifications.is_empty() {
            details["record_turn_end"] = true.into();
            details["notifications"] =
                serde_json::to_value(&input.notifications).map_err(|error| error.to_string())?;
        }
        let id = self
            .append(EntryKind::CustomMessage {
                kind: input.kind,
                text: input.text,
                blocks: input.blocks,
                hidden: !input.visible,
                details,
            })
            .await?;
        if !input.notifications.is_empty() {
            self.notification_turn = Some(id.clone());
            self.turn_anchor = Some(id.clone());
            self.custom_item(
                BackgroundNotification {
                    id: ItemId(id.clone()),
                    notifications: input.notifications,
                }
                .into_item(),
            );
        }
        if input.visible {
            self.item(KnownItem::UserMessage {
                id: ItemId(id),
                message_id: None,
                content,
                client_id: None,
            });
        }
        Ok(())
    }

    async fn release_rejected_input(
        &mut self,
        input: &InputBatch,
        reason: &str,
    ) -> Result<(), String> {
        if let Some(entry) = self.queue.release(input, Some(reason)) {
            self.append(entry).await?;
            self.publish_queue();
        }
        Ok(())
    }

    async fn prepare_user_system_prompt(
        &mut self,
        input: &InputBatch,
        content: &[InputContent],
    ) -> Result<bool, String> {
        if self.overrides.system.is_some() {
            return Ok(true);
        }
        let prompt = TurnInput {
            cwd: PathBuf::from(&self.store()?.header().cwd),
            content: content.to_vec(),
        };
        self.last_turn_input = Some(prompt.clone());
        if !self.rebuild_system_prompt(prompt).await? {
            self.release_rejected_input(input, "Input interrupted before delivery.")
                .await?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn record_user_input(
        &mut self,
        input: InputBatch,
        delivery: InputDelivery,
    ) -> Result<(), String> {
        let anchor = self
            .notification_turn
            .as_deref()
            .map(queue::UserAnchor::Notification);
        let entry = queue::user_entry(&input, delivery, anchor);
        let id = self.append(entry).await?;
        if delivery == InputDelivery::FollowUp {
            self.turn_anchor = Some(id.clone());
        }
        if self.saved_draft().is_some_and(|draft| !draft.is_empty()) {
            self.save_draft(vec![]).await?;
        }
        for item in input.items(queue::UserItemIds::Entry(&id)) {
            self.item(item);
        }
        let accepted = self.queue.accept(&input);
        if self.clear_empty_failure_pause().await? || accepted {
            self.publish_queue();
        }
        Ok(())
    }

    async fn apply_user_lifecycle(
        &mut self,
        input: &InputBatch,
        content: &[InputContent],
        is_automatic: bool,
    ) -> Result<bool, String> {
        if is_automatic {
            return Ok(true);
        }
        let outcome = self
            .lifecycle(
                LifecycleEvent::UserInput {
                    content: content.to_vec(),
                },
                self.cancel.clone(),
            )
            .await?;
        if let Some(message) = outcome.stop.or(outcome.block) {
            self.release_rejected_input(input, &message).await?;
            self.emit(EventKind::Error { message });
            return Ok(false);
        }
        if !outcome.system_messages.is_empty() {
            self.emit(EventKind::Extension {
                name: "module.notice".into(),
                data: serde_json::Value::String(outcome.system_messages.join("\n")),
            });
        }
        self.turn_context.extend(outcome.context);
        Ok(true)
    }

    async fn user(&mut self, input: InputBatch, delivery: InputDelivery) -> Result<bool, String> {
        let content = input.content();
        let automatic = self.automatic_input.take();
        if !self
            .apply_user_lifecycle(&input, &content, automatic.is_some())
            .await?
        {
            return Ok(false);
        }
        self.preserved_retry_selected_skills.clear();
        if !self.prepare_user_system_prompt(&input, &content).await? {
            return Ok(false);
        }
        if let Some(continuation) = automatic {
            self.automatic_user(continuation, content.into_owned())
                .await?;
            return Ok(true);
        }
        self.record_user_input(input, delivery).await?;
        Ok(true)
    }

    async fn run_turn_inner(&mut self, submission: TurnRequest) -> Result<(), String> {
        let settlement = match self.begin_turn(submission).await? {
            std::ops::ControlFlow::Break(settlement) => settlement,
            std::ops::ControlFlow::Continue(state) => self.run_turn_loop(state).await?,
        };
        self.settle_turn(settlement).await
    }

    async fn record_recovery(&mut self, error: &ProviderError) -> Result<(), String> {
        let mut data = serde_json::json!({
            "system": self.system,
            "context": self.turn_context,
            "message": error.to_string(),
        });
        if let Some(anchor) = &self.notification_turn {
            data["notification_turn"] = anchor.clone().into();
        }
        if let Some(input) = &self.last_turn_input {
            data["input"] = serde_json::to_value(&input.content).map_err(|e| e.to_string())?;
        }
        self.append(EntryKind::Custom {
            kind: "request_recovery".into(),
            data,
        })
        .await?;
        Ok(())
    }

    fn retry_event(&self, attempt: u32, delay: Option<std::time::Duration>, message: &str) {
        if let Some(turn) = &self.turn {
            self.emit(EventKind::RequestRetry {
                turn_id: turn.id.clone(),
                attempt,
                max_retries: self.config.retry.max_retries(),
                delay_ms: delay.map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
                message: message.into(),
                failure: None,
            });
        }
    }

    fn retry_blocked(&self) -> Option<&'static str> {
        if self.prompts.head().is_some() {
            Some("Finish the current interaction before retrying.")
        } else if !self.queue.is_empty()
            && self.queue.pause_reason() != Some(QueuePauseReason::TurnFailed)
        {
            Some("Finish queued messages before retrying.")
        } else {
            None
        }
    }

    fn touch_cache(&mut self, model: ModelRef, at: std::time::Instant) {
        self.cache_touch.retain(|(m, _)| m == &model);
        self.cache_touch.push((model, at));
    }

    fn cache_touched_at(&self, model: &ModelRef) -> Option<std::time::Instant> {
        self.cache_touch
            .iter()
            .rev()
            .find(|(m, _)| m == model)
            .map(|(_, at)| *at)
    }

    fn has_prompt_cache(&self, model: &ModelRef, usage: &Usage) -> bool {
        model == &self.model && (usage.cache_read > 0 || usage.cache_write > 0)
    }

    fn cached_usage_entry_ms(&self, entry: &tiechui_session::Entry) -> Option<u64> {
        if self.excluded.contains(&entry.id) {
            return None;
        }
        let matched = match &entry.kind {
            EntryKind::Message {
                usage: Some(usage),
                model: Some(model),
                stop_reason,
                ..
            } => {
                !matches!(stop_reason, Some(StopReason::Error | StopReason::Cancelled))
                    && self.has_prompt_cache(model, usage)
            }
            EntryKind::Usage {
                usage,
                model: Some(model),
                ..
            } => self.has_prompt_cache(model, usage),
            _ => false,
        };
        matched.then_some(entry.timestamp)
    }

    fn is_cross_model_assistant(&self, entry: &tiechui_session::Entry) -> bool {
        !self.excluded.contains(&entry.id)
            && matches!(
                &entry.kind,
                EntryKind::Message {
                    message,
                    model: Some(model),
                    stop_reason,
                    ..
                } if message.role == Role::Assistant
                    && model != &self.model
                    && !matches!(stop_reason, Some(StopReason::Error | StopReason::Cancelled))
            )
    }

    fn cache_warmth(&self, now: std::time::Instant) -> Option<bool> {
        let provider = self.config.providers.get(&self.model.provider)?;
        let ttl = provider.prompt_cache_ttl(&self.model.model, self.config.short_cache)?;
        let store = self.store().ok()?;
        let path = store
            .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
            .ok()?;
        for entry in path.into_iter().rev() {
            if matches!(&entry.kind, EntryKind::Compaction { .. }) {
                break;
            }
            if self.is_cross_model_assistant(entry) {
                return Some(false);
            }
            if let Some(ts) = self.cached_usage_entry_ms(entry) {
                let elapsed = self
                    .cache_touched_at(&self.model)
                    .map(|at| now.saturating_duration_since(at))
                    .unwrap_or_else(|| {
                        std::time::Duration::from_millis(
                            tiechui_session::now_ms().saturating_sub(ts),
                        )
                    });
                return Some(elapsed <= ttl);
            }
        }
        self.cache_touched_at(&self.model)
            .map(|at| now.saturating_duration_since(at) <= ttl)
    }

    fn is_cache_cold(&self, now: std::time::Instant) -> bool {
        self.cache_warmth(now) == Some(false)
    }

    fn is_cache_warm(&self, now: std::time::Instant) -> bool {
        self.cache_warmth(now) == Some(true)
    }

    fn has_fold_barrier(&self) -> Result<bool, String> {
        if self.registry.projections().is_empty() {
            return Ok(false);
        }
        let store = self.store()?;
        let path = store
            .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
            .map_err(|e| e.to_string())?;
        Ok(path.into_iter().any(|entry| match &entry.kind {
            EntryKind::Custom { kind, data } => self
                .registry
                .projections()
                .iter()
                .any(|projection| projection.fold(kind, data).is_some()),
            _ => false,
        }))
    }

    fn projection_key(
        &self,
        now: std::time::Instant,
        tools: &[tiechui_model::ToolSpec],
        system: Option<&Message>,
    ) -> Result<ProjectionCacheKey, String> {
        self.projection_key_for_model(now, tools, system, &self.model)
    }

    fn projection_key_for_model(
        &self,
        now: std::time::Instant,
        tools: &[tiechui_model::ToolSpec],
        system: Option<&Message>,
        model: &ModelRef,
    ) -> Result<ProjectionCacheKey, String> {
        let store = self.store()?;
        let leaf = store
            .current_leaf()
            .unwrap_or(&store.header().id)
            .to_owned();
        Ok(ProjectionCacheKey {
            epoch: self.epoch,
            leaf,
            model: model.clone(),
            tools_fingerprint: inspection::tools_fingerprint(tools),
            system_hash: estimate::messages_hash(system.map(std::slice::from_ref).unwrap_or(&[])),
            cache_cold: self.is_cache_cold(now),
            excluded_len: self.excluded.len(),
        })
    }

    fn same_projection_context(a: &ProjectionCacheKey, b: &ProjectionCacheKey) -> bool {
        a.epoch == b.epoch
            && a.model == b.model
            && a.tools_fingerprint == b.tools_fingerprint
            && a.system_hash == b.system_hash
            && a.excluded_len == b.excluded_len
    }

    fn is_projection_barrier(&self, entry: &tiechui_session::Entry) -> bool {
        match &entry.kind {
            EntryKind::Compaction { .. } | EntryKind::ModelChange { .. } => true,
            EntryKind::Custom { kind, data } => self
                .registry
                .projections()
                .iter()
                .any(|projection| projection.fold(kind, data).is_some()),
            _ => false,
        }
    }

    fn append_uncached_entries(
        &self,
        entries: &[&tiechui_session::Entry],
        history: &mut Vec<HistoryEntry>,
    ) -> bool {
        for entry in entries {
            if self.is_projection_barrier(entry) {
                return false;
            }
            if let Some((message, model, reason)) = entry.kind.context_message()
                && !self.excluded.contains(&entry.id)
            {
                history.push((message, model, reason));
            }
        }
        true
    }

    fn extend_cached_projection(
        &self,
        cached: &CachedProjection,
        key: &ProjectionCacheKey,
    ) -> Result<Option<ProjectedHistory>, String> {
        if cached.key == *key {
            return Ok(Some((
                cached.history.clone(),
                cached.temporary.clone(),
                cached.projected,
            )));
        }
        if !Self::same_projection_context(&cached.key, key) {
            return Ok(None);
        }
        let path = self
            .store()?
            .path_to_root(&key.leaf)
            .map_err(|e| e.to_string())?;
        let Some(pos) = path.iter().position(|entry| entry.id == cached.key.leaf) else {
            return Ok(None);
        };
        let mut history = cached.history.clone();
        let extended = self.append_uncached_entries(&path[pos + 1..], &mut history);
        Ok(extended.then_some((history, Vec::new(), cached.projected)))
    }

    fn build_projection_context(
        &self,
        history: &[HistoryEntry],
        tools: &[tiechui_model::ToolSpec],
        system: String,
        window: u64,
        cache_cold: bool,
    ) -> Result<tiechui_module_api::ProjectionContext, String> {
        let branch = self.branch_view()?;
        let path = self
            .store()?
            .path_to_root(&branch.leaf)
            .map_err(|e| e.to_string())?;
        let raw = path
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect();
        let tool_details = path
            .iter()
            .flat_map(|entry| match &entry.kind {
                EntryKind::Message {
                    message,
                    details: Some(details),
                    ..
                } => message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        Content::ToolResult(result) => {
                            Some((result.call_id.clone(), details.clone()))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => vec![],
            })
            .collect();
        Ok(tiechui_module_api::ProjectionContext {
            tool_details,
            estimate_message: |message| tiechui_providers::estimate::messages([message]),
            estimate_tools: |tools| tiechui_providers::estimate::input(&[], tools),
            branch,
            history: raw,
            messages: history
                .iter()
                .map(|(message, _, _)| message.clone())
                .collect(),
            tools: tools.to_vec(),
            system,
            window,
            cache_cold,
        })
    }

    async fn persist_projection_entries(
        &mut self,
        entries: Vec<(String, serde_json::Value)>,
    ) -> Result<bool, String> {
        for (kind, data) in entries {
            if let Err(error) = self
                .append(EntryKind::Custom {
                    kind: kind.clone(),
                    data: data.clone(),
                })
                .await
            {
                self.emit(EventKind::Extension {
                    name: "module.notice".into(),
                    data: serde_json::json!(format!(
                        "Request projection skipped: {error}. Original history remains visible."
                    )),
                });
                return Ok(false);
            }
            self.runtime(tiechui_module_api::RuntimeEvent::Extension { name: kind, data })
                .await?;
        }
        Ok(true)
    }

    fn map_projected_messages(
        history: &[HistoryEntry],
        projected: Vec<tiechui_module_api::ProjectedMessage>,
    ) -> Vec<HistoryEntry> {
        projected
            .into_iter()
            .map(|item| {
                let origin = item.source.and_then(|index| history.get(index));
                (
                    item.message,
                    origin.and_then(|(_, model, _)| model.clone()),
                    origin.and_then(|(_, _, reason)| *reason),
                )
            })
            .collect()
    }

    async fn apply_projection(
        &mut self,
        projection: Arc<dyn tiechui_module_api::RequestProjection>,
        context: tiechui_module_api::ProjectionContext,
        history: &mut Vec<HistoryEntry>,
        temporary: &mut Vec<Message>,
        projected: &mut bool,
    ) -> Result<(), String> {
        let cancel = self.cancel.clone();
        match self
            .drive(async move { projection.project(context, cancel).await })
            .await?
        {
            Ok(Some(view)) => {
                if self.persist_projection_entries(view.entries).await? {
                    let next = Self::map_projected_messages(history, view.messages);
                    *projected |= next != *history || !view.tail.is_empty();
                    *history = next;
                    temporary.extend(view.tail);
                }
            }
            Ok(None) => {}
            Err(error) => self.emit(EventKind::Extension {
                name: "module.notice".into(),
                data: serde_json::json!(format!(
                    "Request projection skipped: {error}. Original history remains visible."
                )),
            }),
        }
        Ok(())
    }

    fn try_reuse_projection(
        &self,
        key: &ProjectionCacheKey,
        allow_project: bool,
    ) -> Result<Option<ProjectedHistory>, String> {
        let Some(cached) = &self.cached_projection else {
            return Ok(None);
        };
        if cached.key != *key && allow_project {
            return Ok(None);
        }
        self.extend_cached_projection(cached, key)
    }

    async fn run_projections(
        &mut self,
        mut history: Vec<HistoryEntry>,
        tools: &[tiechui_model::ToolSpec],
        system_text: &str,
        cache_cold: bool,
        model: &ModelRef,
    ) -> Result<ProjectedHistory, String> {
        let window = self.model_info(model).context_window;
        let mut temporary = Vec::new();
        let mut projected = false;
        for projection in self.registry.clone().projections() {
            let context = self.build_projection_context(
                &history,
                tools,
                system_text.to_owned(),
                window,
                cache_cold,
            )?;
            self.apply_projection(
                projection.clone(),
                context,
                &mut history,
                &mut temporary,
                &mut projected,
            )
            .await?;
        }
        Ok((history, temporary, projected))
    }

    fn cache_projection(
        &mut self,
        now: std::time::Instant,
        tools: &[tiechui_model::ToolSpec],
        system: Option<&Message>,
        model: &ModelRef,
        result: ProjectedHistory,
    ) -> Result<ProjectedHistory, String> {
        let (history, temporary, projected) = result;
        let post_key = self.projection_key_for_model(now, tools, system, model)?;
        self.cached_projection = Some(CachedProjection {
            key: post_key,
            history: history.clone(),
            temporary: temporary.clone(),
            projected,
        });
        Ok((history, temporary, projected))
    }

    async fn project_history(
        &mut self,
        now: std::time::Instant,
        tools: &[tiechui_model::ToolSpec],
        system: Option<&Message>,
        system_text: &str,
        allow_project: bool,
        model: &ModelRef,
    ) -> Result<ProjectedHistory, String> {
        if self.registry.projections().is_empty() {
            return Ok((
                self.store()?.build_context_with_origins(&self.excluded),
                Vec::new(),
                false,
            ));
        }
        let key = self.projection_key_for_model(now, tools, system, model)?;
        if let Some(reused) = self.try_reuse_projection(&key, allow_project)? {
            return Ok(reused);
        }
        let history = self.store()?.build_context_with_origins(&self.excluded);
        if !allow_project {
            return Ok((history, Vec::new(), false));
        }
        let result = self
            .run_projections(history, tools, system_text, key.cache_cold, model)
            .await?;
        self.cache_projection(now, tools, system, model, result)
    }

    async fn prepare_request_view(
        &mut self,
        now: std::time::Instant,
        allow_project: bool,
        mode: tool_window::WindowMode,
    ) -> Result<PreparedRequest, String> {
        let model = self.model.clone();
        self.prepare_request_view_for_model(now, allow_project, &model, mode)
            .await
    }

    async fn prepare_request_view_for_model(
        &mut self,
        now: std::time::Instant,
        allow_project: bool,
        target_model: &ModelRef,
        mode: tool_window::WindowMode,
    ) -> Result<PreparedRequest, String> {
        let tools = self.visible_tools_with_mode(target_model, mode)?;
        let system = self.system_message();
        self.assemble_request_view_for_model(now, allow_project, target_model, mode, tools, system)
            .await
    }

    async fn assemble_request_view_for_model(
        &mut self,
        now: std::time::Instant,
        allow_project: bool,
        target_model: &ModelRef,
        mode: tool_window::WindowMode,
        tools: Vec<tiechui_model::ToolSpec>,
        system: Option<Message>,
    ) -> Result<PreparedRequest, String> {
        let provider = self.config.providers.get(&target_model.provider).cloned();
        let assembled_system = system.is_some();
        let wire_system = system
            .as_ref()
            .and_then(|msg| match msg.content.as_slice() {
                [Content::Text { text, .. }] => Some(text.clone()),
                _ => None,
            });
        let system_text = wire_system.clone().unwrap_or_default();
        let (history, temporary, projected) = self
            .project_history(
                now,
                &tools,
                system.as_ref(),
                &system_text,
                allow_project,
                target_model,
            )
            .await?;
        let mut prepared = if let Some(provider) = provider.as_ref() {
            replay::prepare(
                history,
                target_model,
                provider.capabilities(&target_model.model).images,
                provider.error_tool_images(),
                provider
                    .foreign_tool_call_opaque(&target_model.model)
                    .as_ref(),
                |id| provider.normalize_tool_call_id(id),
            )
        } else {
            history
                .into_iter()
                .map(|(message, origin, _)| (message, origin))
                .collect()
        };
        let context_window = self.model_info(target_model).context_window;
        let compaction_settings = self.config.compaction.for_model(&target_model.model.0);
        cross_model_trim::trim_outbound_history(
            &mut prepared,
            target_model,
            provider.as_deref(),
            context_window,
            compaction_settings.reserve_tokens,
        );
        let mut messages: Vec<Message> = prepared.into_iter().map(|(message, _)| message).collect();
        let prefix_tokens = tiechui_providers::estimate::input(system.as_slice(), &tools);
        messages.splice(0..0, system);
        let durable = messages.len();
        self.append_temporary_tail(&mut messages, temporary, mode);
        let temporary_tail = messages.len() - durable;
        let prefix = inspection::prefix(&messages, &tools);
        let durable_hash = estimate::messages_hash(&messages[..durable]);
        let tail_tokens = tiechui_providers::estimate::messages(&messages[durable..]);
        let anchor_ctx = estimate::AnchorContext {
            store: self.store()?,
            excluded: &self.excluded,
            model: target_model,
            prefix,
            projected,
            durable_messages: &messages[..durable],
            ephemeral_tail: &messages[durable..],
            usage_prefixes: &self.usage_prefixes,
            projections: self.registry.projections(),
        };
        let input_tokens = estimate::input(&anchor_ctx, &messages, &tools)?;
        let meta = estimate::UsageAnchorMeta {
            prefix,
            tail_tokens,
            durable_len: durable,
            durable_hash,
        };
        Ok(PreparedRequest {
            messages,
            tools,
            assembled_system,
            wire_system,
            durable,
            projected,
            temporary_tail,
            input_tokens,
            prefix_tokens,
            meta,
        })
    }

    #[cfg(test)]
    async fn request(
        &mut self,
        now: std::time::Instant,
    ) -> Result<
        (
            Message,
            Result<StopReason, ProviderError>,
            ModelRef,
            Usage,
            Option<ReasoningLevel>,
        ),
        String,
    > {
        let mut media_fallback = media_retry::MediaFallbackState::default();
        let (output, outcome) = self
            .request_attempt(
                now,
                &mut media_fallback,
                stream::PreCommitBufferPolicy::default(),
                false,
            )
            .await?;
        let result = match outcome {
            stream::RequestOutcome::Finished(reason) => {
                self.commit_staged_prefix_windows().await?;
                Ok(reason)
            }
            stream::RequestOutcome::LoopDetected(trip) => {
                self.discard_staged_prefix_windows().await?;
                Err(provider_error(
                    ErrorKind::InvalidRequest,
                    &trip.error_message(),
                ))
            }
            stream::RequestOutcome::BudgetTimeout => {
                self.discard_staged_prefix_windows().await?;
                Err(provider_error(
                    ErrorKind::Cancelled,
                    "turn duration budget exceeded",
                ))
            }
            stream::RequestOutcome::Error(error) => {
                self.discard_staged_prefix_windows().await?;
                Err(error)
            }
        };
        Ok((
            output.message,
            result,
            output.origin,
            output.usage,
            output.reasoning,
        ))
    }

    async fn request_attempt(
        &mut self,
        now: std::time::Instant,
        media_fallback: &mut media_retry::MediaFallbackState,
        pre_commit: stream::PreCommitBufferPolicy,
        forbid_tools: bool,
    ) -> Result<(stream::AttemptOutput, stream::RequestOutcome), String> {
        let requested_model = self.model.clone();
        let reasoning = self.thinking;
        self.request_sequence += 1;
        self.stream_items.clear();
        self.stream_order.clear();
        let request_cancel = self.cancel.child_token();
        let stream = match self
            .open_request_stream(
                now,
                &requested_model,
                reasoning,
                request_cancel.clone(),
                media_fallback,
                forbid_tools,
            )
            .await?
        {
            Ok(Some(stream)) => stream,
            Ok(None) => {
                return Ok((
                    stream::AttemptOutput {
                        message: stream::Response::default().message(),
                        requested_model: requested_model.clone(),
                        origin: requested_model,
                        usage: stream::partial_usage(),
                        reasoning,
                        silent_drop_retry_delay: None,
                    },
                    stream::RequestOutcome::BudgetTimeout,
                ));
            }
            Err(error) => {
                return Ok((
                    stream::AttemptOutput {
                        message: stream::Response::default().message(),
                        requested_model: requested_model.clone(),
                        origin: requested_model,
                        usage: stream::partial_usage(),
                        reasoning,
                        silent_drop_retry_delay: None,
                    },
                    stream::RequestOutcome::Error(error),
                ));
            }
        };
        self.consume_request_stream(
            stream,
            request_cancel,
            requested_model,
            reasoning,
            pre_commit,
        )
        .await
    }

    fn apply_outbound_media_fallback(
        &self,
        view: &mut PreparedRequest,
        requested_model: &ModelRef,
        media_fallback: &mut media_retry::MediaFallbackState,
    ) {
        let omitted =
            media_fallback.prepare_outbound(&mut view.messages, requested_model, &self.media_cache);
        if omitted > 0 {
            view.meta.durable_hash = estimate::messages_hash(&view.messages[..view.durable]);
            view.meta.tail_tokens =
                tiechui_providers::estimate::messages(&view.messages[view.durable..]);
            view.input_tokens = tiechui_providers::estimate::input(&view.messages, &view.tools);
        }
    }

    async fn open_request_stream(
        &mut self,
        now: std::time::Instant,
        requested_model: &ModelRef,
        reasoning: Option<ReasoningLevel>,
        request_cancel: CancellationToken,
        media_fallback: &mut media_retry::MediaFallbackState,
        forbid_tools: bool,
    ) -> Result<
        Result<Option<BoxStream<'static, Result<StreamEvent, ProviderError>>>, ProviderError>,
        String,
    > {
        let Some(provider) = self
            .config
            .providers
            .get(&requested_model.provider)
            .cloned()
        else {
            return Ok(Err(provider_error(
                ErrorKind::InvalidRequest,
                "unknown provider",
            )));
        };
        if !self.stage_prefix_windows().await? {
            self.discard_staged_prefix_windows().await?;
            return Ok(Err(provider_error(
                ErrorKind::Cancelled,
                "request cancelled",
            )));
        }
        let mut view = self
            .prepare_request_view_for_model(
                now,
                true,
                requested_model,
                tool_window::WindowMode::Stage,
            )
            .await?;
        self.staged_prefix = Some(CommittedRequestPrefix {
            model: requested_model.clone(),
            system: view.assembled_system.then(|| view.messages[0].clone()),
            tools: view.tools.clone(),
        });
        let durable_prefix = self
            .can_capture_fork_snapshot()
            .then(|| view.messages[usize::from(view.assembled_system)..view.durable].to_vec());
        self.apply_outbound_media_fallback(&mut view, requested_model, media_fallback);
        self.request_meta = view.meta;
        self.last_request = Some(self.observe_request(
            &view.messages[usize::from(view.assembled_system)..],
            view.assembled_system.then(|| &view.messages[0]),
            &view.tools,
        )?);
        let cache_key = self
            .overrides
            .cache_key
            .clone()
            .or_else(|| Some(self.thread.0.clone()));
        self.last_wire_request = durable_prefix.map(|durable_messages| {
            Arc::new(actors::WireRequest {
                system: view.wire_system,
                tools: view.tools.clone(),
                durable_messages,
                cache_key: cache_key.clone(),
            })
        });
        let request = ModelRequest {
            disable_cache: false,
            short_cache: self.config.short_cache,
            temporary_tail: view.temporary_tail,
            cache_key,
            input_tokens: Some(view.input_tokens),
            model: requested_model.model.clone(),
            messages: view.messages,
            tools: view.tools,
            forbid_tools,
            max_output: None,
            reasoning,
        };
        let open_cancel = request_cancel.clone();
        let deadline = self.turn_deadline;
        self.drive(async move {
            tokio::select! {
                biased;
                _ = open_cancel.cancelled() => Err(provider_error(ErrorKind::Cancelled, "request cancelled")),
                _ = sleep_until_deadline(deadline) => {
                    open_cancel.cancel();
                    Ok(None)
                }
                stream = provider.stream(request, open_cancel.clone()) => stream.map(Some),
            }
        })
        .await
    }

    fn flush_buffered_stream_events(&mut self, state: &mut stream::StreamState) {
        if !state.buffering_pre_commit {
            return;
        }
        state.buffering_pre_commit = false;
        state.buffered_bytes = 0;
        let buffered = std::mem::take(&mut state.buffered_events);
        for event in buffered {
            self.stream_delta(&event);
        }
        self.stream_order = state.response.indices();
    }

    fn discard_pre_commit_buffer(&mut self, state: &mut stream::StreamState) {
        state.buffered_events.clear();
        state.buffered_bytes = 0;
        state.buffering_pre_commit = false;
        self.stream_items.clear();
        self.stream_order.clear();
    }

    fn pre_commit_drop_retry_delay(
        &self,
        state: &stream::StreamState,
        outcome: &stream::RequestOutcome,
        policy: stream::PreCommitBufferPolicy,
    ) -> Option<std::time::Duration> {
        let stream::RequestOutcome::Error(error) = outcome else {
            return None;
        };
        if error.kind != ErrorKind::TransientNetwork
            || !state.can_discard_pre_commit()
            || self.cancel.is_cancelled()
        {
            return None;
        }
        let ctx = policy.silent_thinking_drop?;
        if self.duration_budget_exceeded(ctx.turn_started).is_some() {
            return None;
        }
        turn::decide_retry_delay(error, ctx.retries, false, false, self.config.retry.as_ref())
    }

    fn settle_pre_commit_buffer(
        &mut self,
        state: &mut stream::StreamState,
        outcome: &stream::RequestOutcome,
        policy: stream::PreCommitBufferPolicy,
    ) -> Option<std::time::Duration> {
        let silent_thinking_loop = matches!(
            outcome,
            stream::RequestOutcome::LoopDetected(trip)
                if policy.silent_thinking_loop
                    && state.can_discard_pre_commit()
                    && trip.pre_commit_thinking
                    && !self.cancel.is_cancelled()
        );
        let silent_drop_delay = self.pre_commit_drop_retry_delay(state, outcome, policy);
        if silent_thinking_loop || silent_drop_delay.is_some() {
            self.discard_pre_commit_buffer(state);
        } else {
            self.flush_buffered_stream_events(state);
        }
        silent_drop_delay
    }

    async fn consume_request_stream(
        &mut self,
        mut stream: BoxStream<'static, Result<StreamEvent, ProviderError>>,
        request_cancel: CancellationToken,
        requested_model: ModelRef,
        reasoning: Option<ReasoningLevel>,
        pre_commit: stream::PreCommitBufferPolicy,
    ) -> Result<(stream::AttemptOutput, stream::RequestOutcome), String> {
        let mut state =
            stream::StreamState::new(requested_model.clone(), pre_commit.should_buffer());
        let outcome = loop {
            let cancel = self.cancel.clone();
            let deadline = self.turn_deadline;
            let step = self
                .drive(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Some(Some(Err(provider_error(ErrorKind::Cancelled, "request cancelled")))),
                        _ = sleep_until_deadline(deadline) => None,
                        event = stream.next() => Some(event),
                    }
                })
                .await?;
            let Some(next) = step else {
                request_cancel.cancel();
                break stream::RequestOutcome::BudgetTimeout;
            };
            if let Some(outcome) = self
                .apply_stream_step(next, &request_cancel, &mut state)
                .await?
            {
                break outcome;
            }
        };
        drop(stream);
        let silent_drop_retry_delay =
            self.settle_pre_commit_buffer(&mut state, &outcome, pre_commit);
        self.emit_accounted_usage(&state.accounted);
        let usage = state.usage();
        let message = if silent_drop_retry_delay.is_some() {
            Message {
                role: Role::Assistant,
                content: Vec::new(),
                opaque: None,
            }
        } else {
            state.response.message()
        };
        Ok((
            stream::AttemptOutput {
                message,
                requested_model,
                origin: state.origin,
                usage,
                reasoning,
                silent_drop_retry_delay,
            },
            outcome,
        ))
    }

    async fn apply_stream_step(
        &mut self,
        next: Option<Result<StreamEvent, ProviderError>>,
        request_cancel: &CancellationToken,
        state: &mut stream::StreamState,
    ) -> Result<Option<stream::RequestOutcome>, String> {
        match next {
            Some(Ok(event)) => self.handle_stream_event(event, request_cancel, state).await,
            Some(Err(error)) => Ok(Some(stream::RequestOutcome::Error(error))),
            None => Ok(Some(stream::RequestOutcome::Error(provider_error(
                ErrorKind::TransientNetwork,
                "stream ended without finish",
            )))),
        }
    }

    fn emit_or_buffer_stream_event(
        &mut self,
        event: &StreamEvent,
        state: &mut stream::StreamState,
    ) {
        if !state.buffering_pre_commit {
            self.stream_delta(event);
            return;
        }
        if state.guard.has_visible_output() {
            self.flush_buffered_stream_events(state);
            self.stream_delta(event);
            return;
        }
        let event_bytes = stream::stream_event_buffered_bytes(event);
        let over_events = state.buffered_events.len() >= stream::MAX_PRE_COMMIT_BUFFERED_EVENTS;
        let over_bytes = state.buffered_bytes.saturating_add(event_bytes)
            > stream::MAX_PRE_COMMIT_BUFFERED_BYTES;
        if over_events || over_bytes {
            state.buffer_cap_exceeded = true;
            self.flush_buffered_stream_events(state);
            self.stream_delta(event);
        } else {
            state.buffered_bytes += event_bytes;
            state.buffered_events.push(event.clone());
        }
    }

    fn record_content_stream_event(
        &mut self,
        event: StreamEvent,
        request_cancel: &CancellationToken,
        state: &mut stream::StreamState,
    ) -> Option<stream::RequestOutcome> {
        if let Some(mut trip) = state.guard.feed(&event) {
            if state.buffer_cap_exceeded {
                trip.pre_commit_thinking = false;
            }
            request_cancel.cancel();
            return Some(stream::RequestOutcome::LoopDetected(trip));
        }
        self.emit_or_buffer_stream_event(&event, state);
        state.response.apply(event);
        if !state.buffering_pre_commit {
            self.stream_order = state.response.indices();
        }
        None
    }

    async fn handle_stream_event(
        &mut self,
        event: StreamEvent,
        request_cancel: &CancellationToken,
        state: &mut stream::StreamState,
    ) -> Result<Option<stream::RequestOutcome>, String> {
        match event {
            StreamEvent::Finish { reason, usage } => {
                state.reported = Some(usage);
                self.record_usage(usage, &state.origin, &mut state.accounted)
                    .await?;
                Ok(Some(stream::finish_outcome(reason)))
            }
            StreamEvent::ResponseModel { model } => {
                state.origin.model = model;
                Ok(None)
            }
            StreamEvent::Usage { usage } => {
                state.reported = Some(usage);
                self.record_usage(usage, &state.origin, &mut state.accounted)
                    .await?;
                Ok(None)
            }
            StreamEvent::ThinkingDelta { delta, .. } if delta.is_empty() => Ok(None),
            event => Ok(self.record_content_stream_event(event, request_cancel, state)),
        }
    }

    fn emit_accounted_usage(&self, accounted: &Option<(String, Usage)>) {
        if let Some((_, usage)) = accounted
            && let Some(turn) = &self.turn
        {
            self.emit(EventKind::TokenUsageUpdated {
                turn_id: turn.id.clone(),
                last: tokens(*usage),
                total: tokens(self.total),
                turn_total: Some(tokens(self.turn_total)),
            });
        }
    }

    async fn record_usage(
        &mut self,
        mut usage: Usage,
        origin: &ModelRef,
        accounted: &mut Option<(String, Usage)>,
    ) -> Result<(), String> {
        if usage
            == (Usage {
                partial: usage.partial,
                ..Usage::default()
            })
        {
            return Ok(());
        }
        usage.cost_nano_usd = self
            .config
            .providers
            .get(&origin.provider)
            .and_then(|provider| provider.cost_nano_usd(&origin.model, usage));
        if accounted
            .as_ref()
            .is_some_and(|(_, previous)| *previous == usage)
        {
            return Ok(());
        }
        let id = self
            .append(EntryKind::Usage {
                usage,
                model: Some(origin.clone()),
                request_id: accounted.as_ref().map(|(id, _)| id.clone()),
                prefix: Some(self.request_meta.prefix),
                tail_tokens: (self.request_meta.tail_tokens > 0)
                    .then_some(self.request_meta.tail_tokens),
            })
            .await?;
        if accounted.is_none() {
            self.usage_prefixes
                .push_back((id.clone(), self.request_meta));
            if self.usage_prefixes.len() > 129 {
                self.usage_prefixes.pop_front();
            }
        }
        let (id, previous) = accounted.take().unwrap_or((id, Usage::default()));
        replace_usage(&mut self.total, previous, usage);
        if self.turn.is_some() {
            replace_usage(&mut self.turn_total, previous, usage);
        }
        *accounted = Some((id, usage));
        self.context = Some(usage);
        Ok(())
    }

    fn initial_stream_item(event: &StreamEvent, id: ItemId) -> Option<KnownItem> {
        match event {
            StreamEvent::TextDelta { .. } => Some(KnownItem::AssistantMessage {
                id,
                text: String::new(),
            }),
            StreamEvent::ThinkingDelta { .. } => Some(KnownItem::Thinking {
                id,
                text: String::new(),
            }),
            StreamEvent::ToolCallStart { id, name, .. } => Some(KnownItem::ToolCall {
                id: ItemId(id.clone()),
                name: name.clone(),
                arguments: serde_json::json!({}),
            }),
            StreamEvent::ContentComplete { content, .. } => content_item(content.clone(), id),
            _ => None,
        }
    }

    fn stream_delta(&mut self, event: &StreamEvent) {
        let Some(turn) = &self.turn else {
            return;
        };
        let (index, delta) = match event {
            StreamEvent::TextDelta { index, delta }
            | StreamEvent::ThinkingDelta { index, delta }
            | StreamEvent::ToolCallArgumentsDelta { index, delta } => (*index, Some(delta.clone())),
            StreamEvent::ToolCallStart { index, .. }
            | StreamEvent::ContentComplete { index, .. } => (*index, None),
            StreamEvent::ResponseModel { .. }
            | StreamEvent::Finish { .. }
            | StreamEvent::Usage { .. } => return,
        };
        let turn_id = turn.id.clone();
        if !self.stream_items.contains_key(&index) {
            let id = ItemId(format!("{}-{}-{index}", turn_id.0, self.request_sequence));
            let Some(item) = Self::initial_stream_item(event, id) else {
                return;
            };
            self.stream_items.insert(index, item_id(&item));
            self.emit(EventKind::ItemStarted {
                turn_id: turn_id.clone(),
                item: Item::Known(item),
            });
        }
        if let Some(delta) = delta {
            self.emit(EventKind::ItemDelta {
                turn_id,
                item_id: self.stream_items[&index].clone(),
                delta,
            });
        }
    }

    async fn persist_assistant(
        &mut self,
        message: Message,
        model: ModelRef,
        reason: StopReason,
        usage: Usage,
        reasoning: Option<ReasoningLevel>,
    ) -> Result<String, String> {
        let id = self
            .append(EntryKind::Message {
                usage: Some(usage),
                stop_reason: Some(reason),
                reasoning,
                details: None,
                message: message.clone(),
                model: Some(model.clone()),
            })
            .await?;
        self.cache_touch.retain(|(m, _)| m == &model);
        if let Some(turn) = self.turn.as_mut() {
            turn.model = model_display_id(&model);
        }
        for (index, content) in message.content.into_iter().enumerate() {
            let streamed = self
                .stream_order
                .get(index)
                .and_then(|index| self.stream_items.get(index));
            let block_id = streamed
                .cloned()
                .unwrap_or_else(|| ItemId(format!("{id}-{index}")));
            if let Some(item) = content_item(content, block_id) {
                if streamed.is_some() {
                    self.completed_item(item);
                } else {
                    self.item(item);
                }
            }
        }
        Ok(id)
    }

    async fn audit_partial(
        &mut self,
        message: Message,
        origin: ModelRef,
        usage: Usage,
        reasoning: Option<ReasoningLevel>,
        aborted: bool,
    ) -> Result<(), String> {
        if message.content.is_empty() {
            return Ok(());
        }
        let calls = tool_calls(&message);
        let mut ids = vec![
            self.persist_assistant(
                message,
                origin,
                if aborted {
                    StopReason::Cancelled
                } else {
                    StopReason::Error
                },
                usage,
                reasoning,
            )
            .await?,
        ];
        for call in calls {
            ids.push(
                self.tool_result(
                    &call,
                    error_output(if aborted {
                        "Operation aborted"
                    } else {
                        "No result provided"
                    }),
                )
                .await?,
            );
        }
        self.append(EntryKind::Custom {
            kind: "request_omission".into(),
            data: serde_json::json!(ids),
        })
        .await?;
        self.excluded.extend(ids);
        Ok(())
    }

    fn prepare_tool_executions(
        &self,
        calls: &[ToolCall],
        reason: StopReason,
    ) -> (Vec<ToolCall>, Vec<Option<ToolOutput>>) {
        let mut ready = Vec::new();
        let mut immediate = Vec::new();
        for call in calls {
            let arguments = if reason == StopReason::Length {
                Err(format!(
                    "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                    call.name
                ))
            } else if self.cancel.is_cancelled() {
                Err("Operation aborted".into())
            } else {
                Ok(call.arguments.clone())
            };
            match arguments {
                Ok(arguments) => {
                    let mut prepared = call.clone();
                    prepared.arguments = arguments;
                    ready.push(prepared);
                    immediate.push(None);
                }
                Err(error) => immediate.push(Some(error_output(error))),
            }
        }
        (ready, immediate)
    }

    fn announce_tool_results(
        &mut self,
        calls: &[ToolCall],
        turn_id: &TurnId,
    ) -> Result<(), String> {
        for call in calls {
            let id = ItemId(format!(
                "{}-{}-result-{}",
                turn_id.0, self.request_sequence, call.id
            ));
            self.tool_items.insert(call.id.clone(), id.clone());
            self.emit(EventKind::ItemStarted {
                turn_id: turn_id.clone(),
                item: Item::Known(KnownItem::ToolResult {
                    id,
                    call_id: ItemId(call.id.clone()),
                    output: serde_json::to_value(ToolOutput::default())
                        .map_err(|error| error.to_string())?,
                    is_error: false,
                    deferred: false,
                    total_bytes: None,
                }),
            });
        }
        Ok(())
    }

    async fn collect_tool_results(
        &mut self,
        calls: &[ToolCall],
        immediate: Vec<Option<ToolOutput>>,
        mut results: impl Iterator<Item = ToolOutput>,
        entries: &mut mpsc::UnboundedReceiver<tiechui_tools::CustomSessionEntry>,
    ) -> Result<Vec<runaway_guard::ToolExecution>, String> {
        while let Ok(update) = self.updates.try_recv() {
            self.tool_update(update);
        }
        while let Ok(entry) = entries.try_recv() {
            self.record_tool_entry(entry).await?;
        }
        let mut executed = Vec::with_capacity(calls.len());
        for (call, immediate) in calls.iter().zip(immediate) {
            let output = match immediate {
                Some(output) => output,
                None => {
                    let output = results.next().ok_or("missing tool result")?;
                    executed.push(runaway_guard::ToolExecution::from_output(call, &output));
                    output
                }
            };
            self.tool_result(call, output).await?;
        }
        Ok(executed)
    }

    async fn execute(
        &mut self,
        calls: Vec<ToolCall>,
        reason: StopReason,
    ) -> Result<Vec<runaway_guard::ToolExecution>, String> {
        let (ready, immediate) = self.prepare_tool_executions(&calls, reason);
        let (ctx, mut entries) = self.tool_context()?;
        let turn_id = ctx.scope.turn_id.clone();
        self.announce_tool_results(&calls, &turn_id)?;
        let registry = self.registry.clone();
        let scheduler = self.scheduler.clone();
        let stub_resolver = self.tool_window.stub_resolver();
        let results = self
            .drive(async move {
                futures::future::join_all(ready.into_iter().map(|call| {
                    interception::execute_call_with_stubs(
                        &registry,
                        &scheduler,
                        Some(&stub_resolver),
                        call,
                        ctx.clone(),
                    )
                }))
                .await
            })
            .await?
            .into_iter();
        self.collect_tool_results(&calls, immediate, results, &mut entries)
            .await
    }

    async fn record_tool_entry(
        &mut self,
        entry: tiechui_tools::CustomSessionEntry,
    ) -> Result<(), String> {
        let tiechui_tools::CustomSessionEntry { kind, data } = entry;
        if kind == PLAN_EVENT {
            let plan = serde_json::from_value(data.clone()).map_err(|e| e.to_string())?;
            if !self.events.plan_changed(&plan) {
                return Ok(());
            }
        }
        let id = self
            .append(EntryKind::Custom {
                kind: kind.clone(),
                data: data.clone(),
            })
            .await?;
        if kind == PLAN_EVENT {
            self.custom_item(plan_item(id, data.clone()));
            self.emit(EventKind::Extension {
                name: kind.clone(),
                data: data.clone(),
            });
        }
        self.runtime(tiechui_module_api::RuntimeEvent::Extension { name: kind, data })
            .await
    }

    fn clear_fork_snapshot(&mut self) {
        self.last_wire_request = None;
        *self.fork_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn can_capture_fork_snapshot(&self) -> bool {
        !self.overrides.is_child && !self.registry.actor_clients().is_empty()
    }

    fn capture_fork_snapshot(
        &self,
        message: &Message,
        origin: &ModelRef,
        stop_reason: StopReason,
        reasoning: Option<ReasoningLevel>,
    ) {
        if !self.can_capture_fork_snapshot() {
            return;
        }
        if let Some(wire) = &self.last_wire_request {
            *self.fork_snapshot.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Arc::new(actors::ForkSnapshot {
                    wire: Arc::clone(wire),
                    assistant: actors::ForkAssistant {
                        message: message.clone(),
                        model: origin.clone(),
                        stop_reason,
                        reasoning,
                    },
                    model: self.model.clone(),
                    thinking: self.thinking,
                    frozen_tool_window: self.tool_window.frozen_snapshot(),
                }));
        }
    }

    fn latest_compaction_id(&self) -> Result<Option<String>, String> {
        let store = self.store()?;
        let leaf = store.current_leaf().unwrap_or(&store.header().id);
        let path = store.path_to_root(leaf).map_err(|e| e.to_string())?;
        Ok(path
            .into_iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .map(|entry| entry.id.clone()))
    }

    fn prefix_window_payload(
        &self,
        reason: Option<&str>,
        navigation: Option<bool>,
    ) -> Result<serde_json::Value, String> {
        let mut map = serde_json::Map::new();
        if let Some(reason) = reason {
            map.insert("reason".into(), serde_json::json!(reason));
        }
        if let Some(navigation) = navigation {
            map.insert("navigation".into(), serde_json::json!(navigation));
        }
        map.insert(
            "is_child".into(),
            serde_json::json!(self.overrides.is_child),
        );
        map.insert("provider".into(), serde_json::json!(self.model.provider));
        map.insert("model".into(), serde_json::json!(self.model.model.0));
        map.insert(
            "context_window".into(),
            serde_json::json!(self.model_info(&self.model).context_window),
        );
        map.insert(
            "compaction_id".into(),
            serde_json::json!(self.latest_compaction_id()?),
        );
        Ok(serde_json::Value::Object(map))
    }

    fn tool_window_anchor_for_model(
        &self,
        target_model: &ModelRef,
    ) -> Result<tool_window::ToolWindowAnchor, String> {
        let context_window = self.model_info(target_model).context_window;
        Ok(tool_window::ToolWindowAnchor {
            compaction_id: self.latest_compaction_id()?,
            provider: Some(target_model.provider.clone()),
            model: Some(target_model.model.0.clone()),
            context_window: (context_window > 0).then_some(context_window),
        })
    }

    pub(crate) async fn notify_prefix_window_reset(&mut self, reason: &str) -> Result<(), String> {
        let anchor = self.tool_window_anchor_for_model(&self.model)?;
        self.tool_window.on_reset(anchor);
        self.staged_prefix = None;
        if reason == "model_change" {
            self.last_committed_prefix = None;
        }
        let data = self.prefix_window_payload(Some(reason), None)?;
        self.runtime(tiechui_module_api::RuntimeEvent::Extension {
            name: "runtime.prefix_window_reset".into(),
            data,
        })
        .await?;
        if self.overrides.system.is_none() {
            self.system_stale = true;
        }
        Ok(())
    }

    async fn stage_prefix_windows(&mut self) -> Result<bool, String> {
        if self.system_stale && self.overrides.system.is_none() {
            let input = self.last_turn_input.clone().unwrap_or(TurnInput {
                cwd: PathBuf::from(&self.store()?.header().cwd),
                content: vec![],
            });
            if !self.rebuild_system_prompt(input).await? {
                return Ok(false);
            }
        }
        let data = self.prefix_window_payload(None, None)?;
        self.runtime(tiechui_module_api::RuntimeEvent::Extension {
            name: "runtime.prefix_window_stage".into(),
            data,
        })
        .await?;
        Ok(true)
    }

    async fn commit_staged_prefix_windows(&mut self) -> Result<(), String> {
        self.tool_window.commit_staged(self.registry.presentation());
        let data = self.prefix_window_payload(None, None)?;
        self.runtime(tiechui_module_api::RuntimeEvent::Extension {
            name: "runtime.prefix_window_commit".into(),
            data,
        })
        .await?;
        if let Some(prefix) = self.staged_prefix.take() {
            self.last_committed_prefix = Some(prefix);
        }
        Ok(())
    }

    async fn discard_staged_prefix_windows(&mut self) -> Result<(), String> {
        self.tool_window.discard_staged();
        self.staged_prefix = None;
        let data = self.prefix_window_payload(None, None)?;
        self.runtime(tiechui_module_api::RuntimeEvent::Extension {
            name: "runtime.prefix_window_discard".into(),
            data,
        })
        .await?;
        if self.overrides.system.is_none() {
            self.system_stale = true;
        }
        Ok(())
    }

    fn sync_inherited_tool_window(&mut self) {
        let Some(inherited) = self.overrides.tools.as_deref() else {
            return;
        };
        let callable = self.registry.tools().callable();
        self.tool_window.seed_from_inherited_specs(
            inherited,
            self.overrides.frozen_tool_window.as_ref(),
            &self.overrides.tool_identities,
            &callable,
            self.registry.presentation(),
        );
    }

    async fn sync_prefix_window(&mut self, navigation: bool) -> Result<(), String> {
        if self.overrides.tools.is_some() {
            self.sync_inherited_tool_window();
        } else {
            let anchor = self.tool_window_anchor_for_model(&self.model)?;
            self.tool_window.on_sync(navigation, anchor);
        }
        let data = self.prefix_window_payload(None, Some(navigation))?;
        self.runtime(tiechui_module_api::RuntimeEvent::Extension {
            name: "runtime.prefix_window_sync".into(),
            data,
        })
        .await
    }

    async fn rebuild_system_prompt(&mut self, input: TurnInput) -> Result<bool, String> {
        let registry = self.registry.clone();
        let cancel = self.cancel.clone();
        let preserved = self.preserved_retry_selected_skills.clone();
        let system = self
            .drive(async move {
                let mut fragments = Vec::new();
                let mut descriptions = Vec::new();
                for provider in registry.context_providers() {
                    let contribution = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err("Operation aborted".to_owned()),
                        result = provider.fragments(&input, cancel.clone()) => result.map_err(|e| e.to_string())?,
                    };
                    descriptions.extend(provider.describe(&contribution));
                    fragments.extend(contribution);
                }
                for block in preserved {
                    if !fragments.iter().any(|existing| existing == &block) {
                        fragments.push(block);
                    }
                }
                Ok((assemble_system_prompt(&fragments), descriptions))
            })
            .await?;
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        (self.system, self.system_fragments) = system?;
        self.system_stale = false;
        Ok(true)
    }

    /// The next request's system message, absent when every fragment is empty.
    fn system_message(&self) -> Option<Message> {
        if let Some(override_system) = &self.overrides.system {
            return override_system
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|s| Message {
                    role: Role::System,
                    content: vec![text_content(s.clone())],
                    opaque: None,
                });
        }
        let system = assemble_system_prompt(
            &self
                .session_context
                .iter()
                .cloned()
                .chain(std::iter::once(self.system.clone()))
                .collect::<Vec<_>>(),
        );
        (!system.is_empty()).then(|| Message {
            role: Role::System,
            content: vec![text_content(system)],
            opaque: None,
        })
    }

    fn append_temporary_tail(
        &self,
        messages: &mut Vec<Message>,
        temporary: Vec<Message>,
        mode: tool_window::WindowMode,
    ) {
        messages.extend(temporary);
        messages.extend(self.turn_context_message());
        for extension in self.registry.runtime_extensions() {
            messages.extend(extension.messages());
        }
        if mode == tool_window::WindowMode::Stage
            && let Some(notice) = self.tool_window.pending_notice_message()
        {
            messages.push(notice);
        }
    }

    fn turn_context_message(&self) -> Option<Message> {
        let fragments: Vec<_> = self
            .turn_context
            .iter()
            .filter(|text| !text.is_empty())
            .cloned()
            .collect();
        let text = assemble_system_prompt(&fragments);
        (!text.is_empty()).then(|| Message {
            role: Role::User,
            content: vec![text_content(text)],
            opaque: None,
        })
    }

    fn visible_tools(&self) -> Vec<tiechui_model::ToolSpec> {
        if let Some(tools) = &self.overrides.tools {
            return tools.clone();
        }
        let callable = self.registry.tools().callable();
        let reserve_gateways = self.registry.tools().has_sources();
        let window = self.model_info(&self.model).context_window;
        self.tool_window.read_only_specs(
            &callable,
            self.registry.presentation(),
            self.registry.tool_transforms(),
            window,
            reserve_gateways,
        )
    }

    fn visible_tools_with_mode(
        &mut self,
        target_model: &ModelRef,
        mode: tool_window::WindowMode,
    ) -> Result<Vec<tiechui_model::ToolSpec>, String> {
        if let Some(tools) = self.overrides.tools.clone() {
            if mode == tool_window::WindowMode::Stage {
                self.sync_inherited_tool_window();
            }
            return Ok(tools);
        }
        let callable = self.registry.tools().callable();
        let reserve_gateways = self.registry.tools().has_sources();
        let window = self.model_info(target_model).context_window;
        match mode {
            tool_window::WindowMode::ReadOnly => Ok(self.tool_window.read_only_specs(
                &callable,
                self.registry.presentation(),
                self.registry.tool_transforms(),
                window,
                reserve_gateways,
            )),
            tool_window::WindowMode::Preview => {
                let anchor = self.tool_window_anchor_for_model(target_model)?;
                Ok(self.tool_window.preview_specs(
                    &callable,
                    self.registry.presentation(),
                    self.registry.tool_transforms(),
                    &anchor,
                    window,
                    reserve_gateways,
                ))
            }
            tool_window::WindowMode::Stage => {
                let anchor = self.tool_window_anchor_for_model(target_model)?;
                Ok(self.tool_window.stage_turn(
                    &callable,
                    self.registry.presentation(),
                    self.registry.tool_transforms(),
                    anchor,
                    window,
                    reserve_gateways,
                ))
            }
        }
    }

    /// The active turn's tool context and the receiver of entries its tools append.
    fn tool_context(
        &self,
    ) -> Result<
        (
            ToolContext,
            mpsc::UnboundedReceiver<tiechui_tools::CustomSessionEntry>,
        ),
        String,
    > {
        let Some(turn) = &self.turn else {
            return Err("missing active turn".into());
        };
        let updates = self.updates_tx.clone();
        let (entries_tx, entries) = mpsc::unbounded_channel::<tiechui_tools::CustomSessionEntry>();
        let ctx = ToolContext {
            invoker: Some(Arc::new(interception::SessionInvoker {
                inner: interception::Invoker {
                    registry: self.registry.clone(),
                    scheduler: self.scheduler.clone(),
                    model: self
                        .config
                        .providers
                        .get(&self.model.provider)
                        .map(|provider| (self.model.model.clone(), provider.clone())),
                    providers: self.config.providers.clone(),
                    session_path: Some(self.store()?.path().to_path_buf()),
                },
                stub_resolver: self.tool_window.stub_resolver(),
            })),
            branch: Arc::new(self.branch_view()?.entries.to_vec()),
            parent_session: self.store()?.header().parent_session.clone(),
            cwd: PathBuf::from(&self.store()?.header().cwd),
            cancel: self.cancel.clone(),
            updates: Arc::new(move |update| {
                let _ = updates.send(update);
            }),
            append_entry: Arc::new(move |entry| {
                entries_tx
                    .send(entry)
                    .map_err(|_| tiechui_tools::ToolError("Session entry channel closed".into()))
            }),
            epoch: self.epoch,
            scope: ExecutionScope {
                thread_id: self.thread.clone(),
                turn_id: turn.id.clone(),
            },
            origin: Default::default(),
        };
        Ok((ctx, entries))
    }

    fn open_turn(&mut self, submission: &SubmissionId, model: Option<String>) {
        self.sequence += 1;
        self.submission = Some(submission.clone());
        self.turn_is_retry = false;
        self.cancel = CancellationToken::new();
        self.turn_deadline = None;
        self.turn_context.clear();
        self.turn_total = Usage::default();
        self.turn_anchor = None;
        self.notification_turn = None;
        let turn = Turn {
            id: TurnId(format!(
                "{}-{}-{}",
                self.thread.0, self.epoch.0, self.sequence
            )),
            status: TurnStatus::InProgress,
            items: vec![],
            started_at: tiechui_session::now_ms(),
            ended_at: None,
            error: None,
            failure: None,
            model,
        };
        let guard = self.pending_notice_guard.take();
        self.emit_then(EventKind::TurnStarted { turn: turn.clone() }, move || {
            if let Some(guard) = guard {
                guard.mark_started();
            }
        });
        self.turn = Some(turn);
    }

    async fn handle_busy_session_started(
        &mut self,
        started: SessionStarted,
        failure: &mut Option<String>,
    ) {
        if let Err(error) = self.record_session_started(started).await {
            self.cancel.cancel();
            failure.get_or_insert(error);
        }
    }

    async fn drain_session_started_best_effort(&mut self) {
        while self.turn.is_some() {
            let Some(started) = self.session_inbox.try_recv_started() else {
                break;
            };
            if let Err(message) = self.record_session_started(started).await {
                self.emit(EventKind::Error { message });
            }
        }
    }

    async fn handle_idle_inbox_item(&mut self, item: SessionInboxItem) -> Result<(), String> {
        match item {
            SessionInboxItem::Started(started) => self.record_session_started(started).await,
            SessionInboxItem::MemoryConsolidated(pending) => {
                let existing = self
                    .events
                    .find_memory_consolidation_turn_id(&pending.data.consolidation_id);
                let events = pending
                    .persist_events(existing, |entry| self.append(entry))
                    .await;
                pending.complete_with(events, |event| self.emit(event))
            }
        }
    }

    async fn record_session_started(&mut self, started: SessionStarted) -> Result<(), String> {
        let (entry, item) = session_inbox::prepare_session_started(started)?;
        if self.turn.is_some() {
            self.append(entry).await?;
            self.custom_item(item);
            return Ok(());
        }
        self.record_standalone_session_started(entry, item).await
    }

    async fn record_standalone_session_started(
        &mut self,
        entry: EntryKind,
        item: Item,
    ) -> Result<(), String> {
        let from = self
            .last_turn
            .clone()
            .unwrap_or_else(|| TurnId(self.thread.0.clone()));
        let turn_entry = self
            .append(EntryKind::Custom {
                kind: DERIVED_TURN_KIND.into(),
                data: serde_json::json!({
                    "derived_from": from,
                    "reason": DerivedReason::Runtime,
                }),
            })
            .await?;
        self.append(entry).await?;
        let marker = DerivedTurnMarker {
            id: ItemId(format!("{turn_entry}-derived")),
            derived_from: from,
            reason: DerivedReason::Runtime,
        }
        .into_item();
        let turn_id = TurnId(turn_entry.clone());
        let turn = Turn {
            id: turn_id.clone(),
            status: TurnStatus::InProgress,
            items: Vec::new(),
            started_at: tiechui_session::now_ms(),
            ended_at: None,
            error: None,
            failure: None,
            model: model_display_id(&self.model),
        };
        self.emit(EventKind::TurnStarted { turn: turn.clone() });
        self.turn = Some(turn);
        self.custom_item(marker);
        self.custom_item(item);
        if let Some(mut turn) = self.turn.take() {
            turn.status = TurnStatus::Completed;
            turn.ended_at = Some(tiechui_session::now_ms());
            self.record_turn_end_entry(turn_entry, &turn).await;
            self.last_turn = Some(turn_id);
            self.emit(EventKind::TurnCompleted { turn });
        }
        Ok(())
    }

    fn start_shell_tool_item(
        &mut self,
        turn_id: &TurnId,
        call: &ToolCall,
    ) -> Result<ItemId, String> {
        self.item(KnownItem::ToolCall {
            id: ItemId(call.id.clone()),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
        let result_id = ItemId(format!("{}-result", call.id));
        self.tool_items.insert(call.id.clone(), result_id.clone());
        self.emit(EventKind::ItemStarted {
            turn_id: turn_id.clone(),
            item: Item::Known(KnownItem::ToolResult {
                id: result_id.clone(),
                call_id: ItemId(call.id.clone()),
                output: serde_json::to_value(ToolOutput::default())
                    .map_err(|error| error.to_string())?,
                is_error: false,
                deferred: false,
                total_bytes: None,
            }),
        });
        Ok(result_id)
    }

    async fn finish_shell_turn(
        &mut self,
        command: &str,
        call_id: String,
        result_id: ItemId,
        output: ToolOutput,
    ) -> Result<(), String> {
        let cancelled = self.cancel.is_cancelled();
        let transcript = format_shell_transcript(command, &output, cancelled);
        let id = self
            .append(EntryKind::Message {
                reasoning: None,
                usage: None,
                stop_reason: None,
                details: None,
                message: Message {
                    role: Role::User,
                    content: vec![text_content(transcript)],
                    opaque: None,
                },
                model: None,
            })
            .await?;
        self.turn_anchor = Some(id);
        self.completed_item(KnownItem::ToolResult {
            id: result_id,
            call_id: ItemId(call_id),
            is_error: output.is_error,
            output: serde_json::to_value(output).map_err(|error| error.to_string())?,
            deferred: false,
            total_bytes: None,
        });
        self.complete(if cancelled {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Completed
        })
        .await;
        Ok(())
    }

    /// User bash: the registered `bash` tool runs the command outside the permission
    /// path, shown as a tool call, and the transcript enters the context as a user message.
    async fn shell(&mut self, submission: Submission) -> Result<(), String> {
        self.runtime(tiechui_module_api::RuntimeEvent::Shell)
            .await?;
        self.retry_available = false;
        self.emit(EventKind::RetryAvailable { available: false });
        let Op::RunShell { command } = submission.op else {
            return Ok(());
        };
        let Some(tool) = self.registry.tools().get("bash") else {
            self.emit(EventKind::Error {
                message: "the bash tool is not available".into(),
            });
            return Ok(());
        };
        self.open_turn(&submission.id, None);
        let (mut ctx, _) = self.tool_context()?;
        ctx.origin = tiechui_tools::ToolOrigin::User;
        let call = ToolCall {
            id: format!("{}-shell", ctx.scope.turn_id.0),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": command }),
            opaque: None,
        };
        let result_id = self.start_shell_tool_item(&ctx.scope.turn_id, &call)?;
        let running = call.clone();
        let output = self
            .drive(async move { tool.run(running, ctx).await })
            .await?
            .unwrap_or_else(|error| error_output(error.0));
        while let Ok(update) = self.updates.try_recv() {
            self.tool_update(update);
        }
        self.tool_items.remove(&call.id);
        self.finish_shell_turn(&command, call.id, result_id, output)
            .await
    }

    async fn run_inspect_command(
        &mut self,
        command: Arc<dyn tiechui_module_api::Command>,
        name: String,
        arguments: String,
    ) {
        let cancel = self.shutdown.child_token();
        let session = if command.needs_session_view() {
            match self.session_view(cancel.clone()).await {
                Ok(session) => session,
                Err(message) => {
                    self.emit(EventKind::Error { message });
                    return;
                }
            }
        } else {
            tiechui_module_api::SessionView::default()
        };
        match command.inspect(&arguments, session, cancel).await {
            Ok(tiechui_module_api::CommandResult::Text(text)) => {
                self.emit(EventKind::CommandOutput { name, text })
            }
            Ok(tiechui_module_api::CommandResult::Panel {
                snapshot,
                view,
                text,
            }) => self.emit(EventKind::CommandPanel {
                name,
                panel: snapshot,
                view,
                text,
            }),
            Err(error) => self.emit(EventKind::Error { message: error.0 }),
        }
    }

    async fn command(&mut self, name: String, arguments: String) {
        let Some(command) = self
            .registry
            .commands()
            .iter()
            .find(|command| command.info().name == name)
            .cloned()
        else {
            self.emit(EventKind::Error {
                message: format!("unknown command /{name}"),
            });
            return;
        };
        if command.background() {
            if let Err(error) = self.background_command(command, arguments, None).await {
                self.emit(EventKind::Error { message: error.0 });
            }
            return;
        }
        if command.interactive() {
            match self.interactive_command(command, &arguments).await {
                Ok(text) => self.emit(EventKind::CommandOutput { name, text }),
                Err(error) => self.emit(EventKind::Error { message: error.0 }),
            }
            return;
        }
        self.run_inspect_command(command, name, arguments).await;
    }

    async fn tool_result(&mut self, call: &ToolCall, output: ToolOutput) -> Result<String, String> {
        let is_error = output.is_error;
        let result = ToolResult {
            call_id: call.id.clone(),
            content: output.content.clone(),
            is_error: output.is_error,
        };
        let id = self
            .append(EntryKind::Message {
                reasoning: None,
                usage: None,
                stop_reason: None,
                details: output.details.clone(),
                message: Message {
                    role: Role::Tool,
                    content: vec![Content::ToolResult(result)],
                    opaque: None,
                },
                model: None,
            })
            .await?;
        let started = self.tool_items.remove(&call.id);
        let item = KnownItem::ToolResult {
            id: started.clone().unwrap_or_else(|| ItemId(id.clone())),
            call_id: ItemId(call.id.clone()),
            output: serde_json::to_value(output).map_err(|error| error.to_string())?,
            is_error,
            deferred: false,
            total_bytes: None,
        };
        if started.is_some() {
            self.completed_item(item);
        } else {
            self.item(item);
        }
        Ok(id)
    }

    async fn fail_turn(&mut self, message: String, failure: Option<TurnFailure>) {
        if let Some(turn) = self.turn.as_mut() {
            if !message.is_empty() {
                turn.error = Some(message.clone());
            }
            turn.failure = failure;
        }
        self.emit(EventKind::Error { message });
        self.complete(TurnStatus::Failed).await;
    }

    async fn record_turn_end_entry(&mut self, anchor: String, turn: &Turn) {
        let kind = if self.notification_turn.as_deref() == Some(anchor.as_str()) {
            notification_history::END
        } else {
            notification_history::TURN_END
        };
        let mut data = serde_json::json!({ "turn": anchor, "status": turn.status });
        if let Some(error) = &turn.error {
            data["error"] = error.clone().into();
        }
        if let Some(failure) = &turn.failure
            && let Ok(value) = serde_json::to_value(failure)
        {
            data["failure"] = value;
        }
        if let Some(model) = &turn.model {
            data["model"] = model.clone().into();
        }
        let record = EntryKind::Custom {
            kind: kind.into(),
            data,
        };
        if let Err(message) = self.append(record).await {
            self.emit(EventKind::Error { message });
        }
    }

    async fn settle_turn_queue(&mut self, status: TurnStatus, retry: bool, mut changed: bool) {
        let entry = match status {
            TurnStatus::Failed => self.queue.pause_after_turn_failed(),
            TurnStatus::Completed if retry => self.queue.clear_failure_pause(),
            _ => None,
        };
        if let Some(entry) = entry {
            if let Err(message) = self.append(entry).await {
                self.emit(EventKind::Error { message });
            }
            changed = true;
        }
        if changed {
            self.publish_queue();
        }
    }

    async fn complete(&mut self, status: TurnStatus) {
        self.drain_session_started_best_effort().await;
        let retry = std::mem::take(&mut self.turn_is_retry);
        if let Some(mut turn) = self.turn.take() {
            let released = turn.model.is_some() && self.queue.release_reservations_except(None);
            self.settled = Some(status);
            turn.status = status;
            turn.ended_at = Some(tiechui_session::now_ms());
            if status != TurnStatus::Failed {
                turn.error = None;
                turn.failure = None;
            }
            let recorded_id = self
                .turn_anchor
                .clone()
                .map(TurnId)
                .unwrap_or_else(|| turn.id.clone());
            self.last_turn = Some(recorded_id);
            if let Some(anchor) = self.turn_anchor.take() {
                self.record_turn_end_entry(anchor, &turn).await;
            }
            self.settle_turn_queue(status, retry, released).await;
            self.emit(EventKind::TurnCompleted { turn });
        }
        self.turn_total = Usage::default();
        self.turn_deadline = None;
        self.clear_fork_snapshot();
        self.submission = None;
    }
}

enum IdleStep {
    Submit(Submission),
    Continue,
    Close,
}

async fn run_lifecycle_interceptors(
    registry: Arc<Registry>,
    event: LifecycleEvent,
    ctx: LifecycleContext,
    cancel: CancellationToken,
) -> Result<LifecycleOutcome, String> {
    let mut outcome = LifecycleOutcome::default();
    for interceptor in registry.lifecycle_interceptors() {
        let next = match interceptor.on_event(&event, &ctx, cancel.clone()).await {
            Ok(next) => next,
            Err(_) if cancel.is_cancelled() => return Ok(outcome),
            Err(error) => return Err(error.to_string()),
        };
        outcome.context.extend(next.context);
        outcome.diagnostics.extend(next.diagnostics);
        outcome.system_messages.extend(next.system_messages);
        if outcome.stop.is_none() {
            outcome.stop = next.stop;
        }
        if outcome.block.is_none() {
            outcome.block = next.block;
        }
    }
    Ok(outcome)
}

fn format_shell_transcript(command: &str, output: &ToolOutput, cancelled: bool) -> String {
    let text: Vec<&str> = output
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = text.join("\n");
    let mut transcript = format!("Ran `{command}`\n");
    if text.trim().is_empty() {
        transcript.push_str("(no output)");
    } else {
        transcript.push_str(&format!("```\n{}\n```", text.trim_end()));
    }
    if cancelled {
        transcript.push_str("\n\n(command cancelled)");
    }
    transcript
}

pub(crate) async fn sleep_until_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn provider_error(kind: ErrorKind, message: &str) -> ProviderError {
    ProviderError::new(kind, message)
}
fn thinking_level(level: ThinkingLevel) -> Option<ReasoningLevel> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal => Some(ReasoningLevel::Minimal),
        ThinkingLevel::Low => Some(ReasoningLevel::Low),
        ThinkingLevel::Medium => Some(ReasoningLevel::Medium),
        ThinkingLevel::High => Some(ReasoningLevel::High),
        ThinkingLevel::Xhigh => Some(ReasoningLevel::Xhigh),
        ThinkingLevel::Max => Some(ReasoningLevel::Max),
    }
}

/// The requested level, else the nearest supported one above it, else below.
fn clamp(
    level: Option<ReasoningLevel>,
    supported: &[Option<ReasoningLevel>],
) -> Option<ReasoningLevel> {
    let order: Vec<_> = std::iter::once(None)
        .chain(ReasoningLevel::ALL.map(Some))
        .collect();
    let index = order.iter().position(|l| *l == level).unwrap_or(0);
    let (below, above) = order.split_at(index);
    above
        .iter()
        .chain(below.iter().rev())
        .find(|l| supported.contains(l))
        .copied()
        .flatten()
}

fn protocol_thinking(level: Option<ReasoningLevel>) -> ThinkingLevel {
    match level {
        None => ThinkingLevel::Off,
        Some(ReasoningLevel::Minimal) => ThinkingLevel::Minimal,
        Some(ReasoningLevel::Low) => ThinkingLevel::Low,
        Some(ReasoningLevel::Medium) => ThinkingLevel::Medium,
        Some(ReasoningLevel::High) => ThinkingLevel::High,
        Some(ReasoningLevel::Xhigh) => ThinkingLevel::Xhigh,
        Some(ReasoningLevel::Max) => ThinkingLevel::Max,
    }
}
fn text_content(text: String) -> Content {
    Content::Text { text, opaque: None }
}
fn error_output(message: impl Into<String>) -> ToolOutput {
    ToolOutput {
        is_error: true,
        ..ToolOutput::text(message)
    }
}
fn tool_calls(message: &Message) -> Vec<ToolCall> {
    message
        .content
        .iter()
        .filter_map(|content| {
            if let Content::ToolCall(call) = content {
                Some(call.clone())
            } else {
                None
            }
        })
        .collect()
}
fn is_non_zero_usage(usage: Usage) -> bool {
    usage
        != (Usage {
            partial: usage.partial,
            ..Usage::default()
        })
}

pub fn model_display_id(model: &ModelRef) -> Option<String> {
    let qualified = &model.model.0;
    let id = qualified
        .strip_prefix(&format!("{}/", model.provider))
        .unwrap_or(qualified);
    (!id.is_empty()).then(|| id.to_owned())
}

fn current_branch(store: &SessionStore) -> Result<Vec<&tiechui_session::Entry>, String> {
    store
        .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
        .map_err(|error| error.to_string())
}

fn record_history_usage<'a>(
    entry: &'a tiechui_session::Entry,
    active_turn: Option<&mut Turn>,
    requests: &mut std::collections::HashMap<&'a str, Usage>,
    branch_total: &mut Usage,
    turn_usage: &mut Vec<notification_history::TurnUsage>,
) -> bool {
    match &entry.kind {
        EntryKind::Usage {
            usage,
            model,
            request_id,
            ..
        } => {
            let id = request_id.as_deref().unwrap_or(&entry.id);
            let previous = requests.insert(id, *usage).unwrap_or_default();
            replace_usage(branch_total, previous, *usage);
            if let Some(turn) = active_turn {
                if turn.model.is_none()
                    && let Some(model) = model.as_ref().and_then(model_display_id)
                {
                    turn.model = Some(model);
                }
                notification_history::upsert_turn_usage(
                    turn_usage,
                    turn.id.clone(),
                    previous,
                    *usage,
                    tokens(*branch_total),
                );
            }
            true
        }
        EntryKind::Custom { kind, data } if kind == compaction::FAILED_SUMMARY_USAGE => {
            if let Ok(usage) = serde_json::from_value::<Usage>(data.clone()) {
                add_usage(branch_total, usage);
            }
            true
        }
        _ => false,
    }
}

fn record_compaction_usage(
    usage: Option<Usage>,
    turn_id: TurnId,
    branch_total: &mut Usage,
    turn_usage: &mut Vec<notification_history::TurnUsage>,
) {
    let Some(usage) = usage else {
        return;
    };
    add_usage(branch_total, usage);
    if is_non_zero_usage(usage) {
        notification_history::upsert_turn_usage(
            turn_usage,
            turn_id,
            Usage::default(),
            usage,
            tokens(*branch_total),
        );
    }
}

fn replace_usage(total: &mut Usage, previous: Usage, next: Usage) {
    total.input = total.input.saturating_sub(previous.input);
    total.output = total.output.saturating_sub(previous.output);
    total.cache_read = total.cache_read.saturating_sub(previous.cache_read);
    total.cache_write = total.cache_write.saturating_sub(previous.cache_write);
    total.reasoning = total.reasoning.saturating_sub(previous.reasoning);
    total.cache_write_1h = total.cache_write_1h.saturating_sub(previous.cache_write_1h);
    if let Some(cost) = &mut total.cost_nano_usd {
        *cost = cost.saturating_sub(previous.cost_nano_usd.unwrap_or(0));
    }
    add_usage(total, next);
}

fn add_usage(total: &mut Usage, usage: Usage) {
    total.input = total.input.saturating_add(usage.input);
    total.output = total.output.saturating_add(usage.output);
    total.cache_read = total.cache_read.saturating_add(usage.cache_read);
    total.cache_write = total.cache_write.saturating_add(usage.cache_write);
    total.reasoning = total.reasoning.saturating_add(usage.reasoning);
    total.cache_write_1h = total.cache_write_1h.saturating_add(usage.cache_write_1h);
    if let Some(cost) = usage.cost_nano_usd {
        total.cost_nano_usd = Some(total.cost_nano_usd.unwrap_or(0).saturating_add(cost));
    }
}
fn tokens(usage: Usage) -> TokenUsage {
    TokenUsage {
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
        reasoning: usage.reasoning,
        cache_write_1h: usage.cache_write_1h,
        cost_nano_usd: usage.cost_nano_usd,
    }
}
/// Text and image inputs from a stored user message in protocol order.
pub fn input_content(parts: &[Content]) -> Vec<InputContent> {
    parts
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(InputContent::Text { text: text.clone() }),
            Content::Image { mime_type, data } => Some(InputContent::Image {
                mime_type: mime_type.clone(),
                data: data.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn content_item(content: Content, id: ItemId) -> Option<KnownItem> {
    match content {
        Content::Text { text, .. } => Some(KnownItem::AssistantMessage { id, text }),
        Content::Thinking { text, .. } => Some(KnownItem::Thinking { id, text }),
        Content::ToolCall(call) => Some(KnownItem::ToolCall {
            id: ItemId(call.id),
            name: call.name,
            arguments: call.arguments,
        }),
        _ => None,
    }
}
fn item_id(item: &KnownItem) -> ItemId {
    match item {
        KnownItem::Compaction { id, .. } => id.clone(),
        KnownItem::UserMessage { id, .. }
        | KnownItem::AssistantMessage { id, .. }
        | KnownItem::Thinking { id, .. }
        | KnownItem::ToolCall { id, .. }
        | KnownItem::ToolResult { id, .. } => id.clone(),
    }
}

#[cfg(test)]
mod prefix_window_tests;
#[cfg(test)]
mod tests;
