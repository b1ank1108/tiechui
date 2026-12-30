mod agents;
mod limits;

use std::collections::{HashMap, HashSet, hash_map};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tiechui_protocol::{
    IdleCompactionSkip, ItemId, KnownItem, PlanSource, PromptCacheEvent, TurnStatus,
};
use tokio::sync::mpsc;

use super::catalogue::SharedCatalogue;
use super::debug;
use super::items;
use super::items::Pending;
use super::run::{ActiveTurn, Handshake, Shared, SupervisorCommand, Writer};
use super::wire::{
    Block, ControlResponse, Incoming, Initialized, Message, Request, RequestIdOnly, StreamEvent,
    Usage, control_error,
};
use crate::agents::{self as runtime_agents, ScopedItemId};
use crate::backend::{BackendEvent, BackendItem, SteerOutcome};
use crate::process::{Outbox, StderrTail};
use agents::{Agent, ChildCall};

#[derive(Default)]
pub(super) struct UsageHistory {
    messages: HashMap<String, UsageStage>,
    ttl_secs: Option<u64>,
}

enum UsageStage {
    Started { cache_write_1h: u64 },
    Counted,
}

struct StreamingBlock {
    id: ItemId,
    thinking: bool,
    started: bool,
    text: String,
}

struct UnresolvedCall {
    id: String,
    native_name: String,
    input: Value,
}

struct LastReply {
    message_id: String,
    text_blocks: Vec<String>,
    has_tool_use: bool,
}

impl LastReply {
    fn record(current: &mut Option<Self>, message_id: &str, blocks: &[Block]) {
        let text_blocks = blocks
            .iter()
            .filter(|block| block.kind == "text" && !block.text.is_empty())
            .map(|block| block.text.clone());
        let has_tool_use = blocks
            .iter()
            .any(|block| matches!(block.kind.as_str(), "tool_use" | "mcp_tool_use"));
        if let Some(reply) = current.as_mut()
            && !message_id.is_empty()
            && reply.message_id == message_id
        {
            reply.text_blocks.extend(text_blocks);
            reply.has_tool_use |= has_tool_use;
            return;
        }
        *current = Some(Self {
            message_id: message_id.to_owned(),
            text_blocks: text_blocks.collect(),
            has_tool_use,
        });
    }

    fn matches(&self, result: &str) -> bool {
        let target = result.trim();
        if target.is_empty() || self.text_blocks.is_empty() {
            return false;
        }
        self.text_blocks
            .last()
            .is_some_and(|last| last.trim() == target)
            || self.text_blocks.concat().trim() == target
    }
}

pub struct Translator {
    shared: Arc<Shared>,
    writer: Writer,
    out: Outbox,
    usage: Arc<Mutex<UsageHistory>>,
    catalogue: SharedCatalogue,
    reap_grace: Duration,
    streaming_id: String,
    blocks: HashMap<u64, StreamingBlock>,
    unresolved_calls: Vec<UnresolvedCall>,
    announced: HashSet<String>,
    context_window: u64,
    stderr: StderrTail,
    agents: HashMap<String, Agent>,
    api_key_source: Option<String>,
    model: Option<String>,
    child_calls: HashMap<String, ChildCall>,
    next_child_block_index: HashMap<ScopedItemId, u32>,
    outside_turn_output_seen: bool,
    last_reply: Option<LastReply>,
    limits: limits::LimitState,
}

impl Translator {
    pub fn new(
        shared: Arc<Shared>,
        writer: Writer,
        out: mpsc::Sender<BackendEvent>,
        usage: Arc<Mutex<UsageHistory>>,
        catalogue: SharedCatalogue,
        reap_grace: Duration,
        stderr: StderrTail,
    ) -> Self {
        Self {
            shared,
            writer,
            out: Outbox::new(out),
            usage,
            catalogue,
            reap_grace,
            streaming_id: String::new(),
            blocks: HashMap::new(),
            unresolved_calls: Vec::new(),
            announced: HashSet::new(),
            context_window: 0,
            stderr,
            agents: HashMap::new(),
            api_key_source: None,
            model: None,
            child_calls: HashMap::new(),
            next_child_block_index: HashMap::new(),
            outside_turn_output_seen: false,
            last_reply: None,
            limits: limits::LimitState::default(),
        }
    }

    pub async fn run(
        mut self,
        mut frames: mpsc::Receiver<Vec<u8>>,
        mut answered: mpsc::UnboundedReceiver<String>,
    ) {
        loop {
            let alive = tokio::select! {
                biased;
                frame = frames.recv() => match frame {
                    Some(frame) => self.frame(&frame).await,
                    None => {
                        self.exited().await;
                        false
                    }
                },
                Some(agent) = answered.recv() => self.approval_settled(&agent).await,
                () = self.out.flush_due() => self.out.flush().await,
            };
            if !alive {
                break;
            }
        }
    }

    async fn exited(&mut self) {
        self.shared.usable.store(false, Ordering::SeqCst);
        self.shared.drop_replies();
        let detail = self.stderr.detail();
        if self
            .shared
            .try_finish_handshake(Handshake::Failed(format!("claude exited{detail}")))
        {
            return;
        }
        self.out.flush().await;
        self.shared.claude_turn.store(false, Ordering::SeqCst);
        let interrupted = self.shared.interrupt_sent.load(Ordering::SeqCst);
        if !self.withdraw_approvals_where(|_| true).await
            || !self.finish_open_items().await
            || !self.interrupt_agents().await
            || !self.resolve_unread_steers(interrupted, &detail).await
        {
            return;
        }
        if self.shared.turn().take().is_some() {
            self.out
                .send_now(BackendEvent::TurnCompleted {
                    status: TurnStatus::Failed,
                    error: Some(format!("claude exited{detail}")),
                    failure: None,
                })
                .await;
        } else {
            self.maybe_idle().await;
        }
    }

    async fn resolve_unread_steers(&mut self, interrupted: bool, detail: &str) -> bool {
        while self.shared.has_unread_steers() {
            let Some(permit) = self.out.reserve_after_flush().await else {
                return false;
            };
            let Some(steer) = self.shared.take_next_unread_steer() else {
                break;
            };
            let outcome = steer.exit_outcome(interrupted, || format!("claude exited{detail}"));
            permit.send(BackendEvent::SteerResolved {
                id: steer.id,
                outcome,
            });
        }
        true
    }

    async fn command_lifecycle(&mut self, incoming: Incoming) -> bool {
        if incoming.is_replay {
            return true;
        }
        let (Some(uuid), Some(state)) =
            (incoming.command_uuid.as_deref(), incoming.state.as_deref())
        else {
            return true;
        };
        let Some(outcome) = steer_lifecycle_outcome(state) else {
            return true;
        };
        if !self.shared.has_unread_steer_uuid(uuid) {
            return true;
        }
        {
            let Some(permit) = self.out.reserve_after_flush().await else {
                return false;
            };
            if let Some(steer) = self.shared.take_steer_by_uuid(uuid) {
                permit.send(BackendEvent::SteerResolved {
                    id: steer.id,
                    outcome,
                });
            }
        }
        self.maybe_idle().await
    }

    async fn confirm_turn_start(&mut self, incoming: &Incoming) -> bool {
        // The child can reply before the writer task reports its successful write.
        if !incoming.is_root()
            || incoming.is_replay
            || !matches!(
                incoming.kind.as_str(),
                "stream_event" | "assistant" | "result"
            )
        {
            return true;
        }
        let starting = self.shared.starting().take();
        match starting {
            Some(id) => {
                self.out
                    .emit_after_flush(BackendEvent::TurnStartAccepted { id })
                    .await
            }
            None => true,
        }
    }

    async fn auth_status(&mut self, incoming: Incoming) -> bool {
        if incoming.is_root()
            && !incoming.is_replay
            && self.shared.user_message_sent.load(Ordering::SeqCst)
        {
            self.shared.invalidate_turn_identity();
            return self.reset_cache(IdleCompactionSkip::AccountChanged).await;
        }
        true
    }

    async fn frame(&mut self, frame: &[u8]) -> bool {
        let incoming: Incoming = match serde_json::from_slice(frame) {
            Ok(incoming) => incoming,
            Err(error) => {
                debug(&format!("dropped a frame that is not stream-json: {error}"));
                self.refuse_unreadable_request(frame, &error);
                return true;
            }
        };
        if !self.confirm_turn_start(&incoming).await {
            return false;
        }
        match incoming.kind.as_str() {
            "auth_status" => self.auth_status(incoming).await,
            "control_request" => self.control_request(incoming).await,
            "control_cancel_request" => self.cancel_request(incoming).await,
            "control_response" => self.control_response(incoming).await,
            "result" => self.result(incoming).await,
            "system" => self.system(incoming).await,
            _ => self.content(incoming).await,
        }
    }

    async fn content(&mut self, incoming: Incoming) -> bool {
        if incoming.kind == "rate_limit_event" {
            return self.rate_limit_event(incoming).await;
        }
        if incoming.kind == "command_lifecycle" {
            return self.command_lifecycle(incoming).await;
        }
        let of_child = !incoming.is_root();
        match (incoming.kind.as_str(), of_child) {
            ("stream_event", true) => true,
            ("assistant" | "user", true) => self.child_frame(incoming).await,
            ("stream_event", false) => self.stream_event(incoming).await,
            ("assistant", false) => self.assistant(incoming).await,
            ("user", false) => self.user(incoming).await,
            _ => true,
        }
    }

    async fn compact_boundary(&mut self) -> bool {
        if !self.shared.user_message_sent.load(Ordering::SeqCst) {
            return true;
        }
        self.shared.compacted();
        self.reset_cache(IdleCompactionSkip::ContextReset).await
    }

    async fn commands_changed(&mut self, incoming: Incoming) -> bool {
        let Some(commands) = incoming.commands else {
            return true;
        };
        let menu = self.catalogue.lock().set_commands(commands);
        self.out
            .emit_after_flush(BackendEvent::Commands(menu))
            .await
    }

    async fn system(&mut self, incoming: Incoming) -> bool {
        if incoming.is_replay {
            return true;
        }
        if matches!(
            incoming.subtype.as_deref(),
            Some("task_started" | "task_notification")
        ) {
            return self.task(incoming).await;
        }
        if !incoming.is_root() {
            return true;
        }
        match incoming.subtype.as_deref() {
            Some("compact_boundary") => self.compact_boundary().await,
            Some("init") => self.turn_init(incoming).await,
            Some("commands_changed") => self.commands_changed(incoming).await,
            Some("background_tasks_changed") => self.background_tasks_changed(incoming).await,
            _ => self.system_status_or_retry(incoming).await,
        }
    }

    async fn turn_init(&mut self, incoming: Incoming) -> bool {
        let account_changed = changed(&mut self.api_key_source, incoming.api_key_source);
        let model_changed = changed(&mut self.model, incoming.model);
        let invalidate = match (account_changed, model_changed) {
            (true, _) => Some(IdleCompactionSkip::AccountChanged),
            (_, true) => Some(IdleCompactionSkip::ModelChanged),
            _ => None,
        };
        if let Some(reason) = invalidate
            && !self.reset_cache(reason).await
        {
            return false;
        }
        // An init without a session turn opens Claude's own autonomous turn.
        if !self.shared.turn_active() {
            self.shared.interrupt_sent.store(false, Ordering::SeqCst);
            self.shared.claude_turn.store(true, Ordering::SeqCst);
            self.outside_turn_output_seen = true;
        }
        let Some(skills) = incoming.skills else {
            return true;
        };
        let menu = self.catalogue.lock().loaded(skills);
        match menu {
            Some(menu) => {
                self.out
                    .emit_after_flush(BackendEvent::Commands(menu))
                    .await
            }
            None => true,
        }
    }

    async fn control_response(&mut self, incoming: Incoming) -> bool {
        let Some(response) = incoming.response else {
            return true;
        };
        if response.request_id.as_deref() != Some(self.shared.initialize_request_id.as_str()) {
            self.shared.deliver_reply(response);
            return true;
        }
        self.initialized(response).await
    }

    /// The catalogue is in place before the driver learns that Claude is up.
    async fn initialized(&mut self, response: ControlResponse) -> bool {
        if response.subtype != "success" {
            let error = response.error.unwrap_or_else(|| "initialize failed".into());
            self.shared.try_finish_handshake(Handshake::Failed(error));
            return true;
        }
        let listed =
            serde_json::from_value::<Initialized>(response.response).unwrap_or_else(|error| {
                debug(&format!("cannot read what initialize listed: {error}"));
                Initialized::default()
            });
        let menu = self.catalogue.lock().initialized(listed);
        if !self.shared.try_finish_handshake(Handshake::Ready) {
            return true;
        }
        self.out.send_now(BackendEvent::Commands(menu)).await
    }

    /// Claude waits on every control request until it is answered, so a request nothing maps is
    /// answered with an error at once.
    async fn control_request(&mut self, incoming: Incoming) -> bool {
        let (Some(id), Some(request)) = (incoming.request_id, incoming.request) else {
            return true;
        };
        if request.subtype == "can_use_tool" {
            return self.permission_request(&id, &request).await;
        }
        self.refuse(
            &id,
            &format!("unsupported control request: {}", request.subtype),
        );
        true
    }

    fn refuse_unreadable_request(&self, frame: &[u8], error: &serde_json::Error) {
        if let Ok(request) = serde_json::from_slice::<RequestIdOnly>(frame)
            && request.kind == "control_request"
        {
            self.refuse(
                &request.request_id,
                &format!("unreadable control request: {error}"),
            );
        }
    }

    fn refuse(&self, request_id: &str, reason: &str) {
        if self
            .writer
            .send(&control_error(request_id, reason))
            .is_err()
        {
            debug("cannot answer a control request: claude is not taking input");
        }
    }

    async fn resolve_permission_call_id(
        &mut self,
        request_id: &str,
        request: &Request,
        card_input: &mut Value,
    ) -> Option<String> {
        let tool = request.tool_name.as_deref().unwrap_or_default();
        match (&request.tool_use_id, &request.agent_id) {
            (Some(call), Some(agent)) => {
                if !self
                    .announce_child_once(agent, call, tool, &request.input)
                    .await
                {
                    return None;
                }
                Some(runtime_agents::scoped(agent, call).into_string())
            }
            (Some(call), None) => {
                if !self.announce_once(call, tool, &request.input).await {
                    return None;
                }
                // `ExitPlanMode` asks with an empty input: the plan is only in its `tool_use` block.
                if card_input
                    .as_object()
                    .is_some_and(serde_json::Map::is_empty)
                    && let Some(unresolved) = self
                        .unresolved_calls
                        .iter()
                        .find(|unresolved| unresolved.id == *call)
                {
                    *card_input = unresolved.input.clone();
                }
                Some(call.clone())
            }
            (None, _) => Some(request_id.to_owned()),
        }
    }

    async fn permission_request(&mut self, request_id: &str, request: &Request) -> bool {
        let id = approval_id(request_id);
        if self.shared.approvals().contains_key(&id) {
            return true;
        }
        let mut card_input = request.input.clone();
        let Some(call_id) = self
            .resolve_permission_call_id(request_id, request, &mut card_input)
            .await
        else {
            return false;
        };
        let (pending, approval) = items::ask(request_id, request, &card_input, &call_id);
        self.shared.approvals().insert(id.clone(), pending);
        self.note_outside_turn_output();
        if !self
            .out
            .emit_after_flush(BackendEvent::Approval {
                id,
                request: approval,
            })
            .await
        {
            return false;
        }
        match &request.agent_id {
            Some(agent) => self.agent_waits(agent).await,
            None => true,
        }
    }

    async fn cancel_request(&mut self, incoming: Incoming) -> bool {
        let Some(request_id) = incoming.request_id else {
            return true;
        };
        let id = approval_id(&request_id);
        let Some(pending) = self.shared.take_approval(&id) else {
            return true;
        };
        if !self
            .out
            .emit_after_flush(BackendEvent::ApprovalWithdrawn { id })
            .await
        {
            return false;
        }
        match pending.subagent_id {
            Some(agent) => self.approval_settled(&agent).await,
            None => true,
        }
    }

    async fn withdraw_approvals_where(&mut self, done: impl Fn(&Pending) -> bool) -> bool {
        let mut ids = vec![];
        self.shared.approvals().retain(|id, pending| {
            let withdraw = done(pending);
            if withdraw {
                ids.push(id.clone());
            }
            !withdraw
        });
        for id in ids {
            if !self
                .out
                .emit_after_flush(BackendEvent::ApprovalWithdrawn { id })
                .await
            {
                return false;
            }
        }
        true
    }

    fn message_id(&self, incoming: &Incoming) -> String {
        match &incoming.event {
            Some(StreamEvent {
                message: Some(message),
                ..
            }) if !message.id.is_empty() => message.id.clone(),
            _ => incoming
                .api_message_id
                .clone()
                .unwrap_or_else(|| self.streaming_id.clone()),
        }
    }

    async fn stream_event(&mut self, incoming: Incoming) -> bool {
        let id = self.message_id(&incoming);
        let Some(event) = incoming.event else {
            return true;
        };
        match event.kind.as_str() {
            "message_start" => {
                self.message_start(id, event, incoming.is_replay, incoming.ttft_ms)
                    .await
            }
            "content_block_start" => self.block_start(&event).await,
            "content_block_delta" => self.block_delta(&event).await,
            "content_block_stop" => self.block_stop(event.index).await,
            "message_delta" => self.message_usage(&id, &event).await,
            _ => true,
        }
    }

    async fn message_start(
        &mut self,
        id: String,
        event: StreamEvent,
        replay: bool,
        ttft_ms: Option<u64>,
    ) -> bool {
        let Some(usage) = event.message.and_then(|message| message.usage) else {
            self.streaming_id = id;
            return true;
        };
        let requested = super::cache::now_ms().saturating_sub(ttft_ms.unwrap_or(0));
        let cache = {
            let mut history = self.usage.lock().unwrap_or_else(|e| e.into_inner());
            let hash_map::Entry::Vacant(entry) = history.messages.entry(id.clone()) else {
                return true;
            };
            if replay || !self.shared.user_message_sent.load(Ordering::SeqCst) {
                entry.insert(UsageStage::Counted);
                return true;
            }
            self.streaming_id = id;
            entry.insert(UsageStage::Started {
                cache_write_1h: usage.cache_creation.ephemeral_1h_input_tokens,
            });
            if !matches!(
                *self.shared.turn(),
                Some(ActiveTurn::User | ActiveTurn::Reset)
            ) {
                return true;
            }
            history.observe(&usage, requested)
        };
        self.out
            .emit_after_flush(BackendEvent::PromptCache(cache))
            .await
    }

    async fn block_start(&mut self, event: &StreamEvent) -> bool {
        let thinking = match event
            .content_block
            .as_ref()
            .map(|block| block.kind.as_str())
        {
            Some("text") => false,
            Some("thinking") => true,
            _ => return true,
        };
        self.blocks.insert(
            event.index,
            StreamingBlock {
                id: ItemId(format!("{}:{}", self.streaming_id, event.index)),
                thinking,
                started: false,
                text: String::new(),
            },
        );
        true
    }

    async fn block_delta(&mut self, event: &StreamEvent) -> bool {
        let Some(delta) = &event.delta else {
            return true;
        };
        let text = match delta.kind.as_str() {
            "text_delta" => &delta.text,
            "thinking_delta" => &delta.thinking,
            _ => return true,
        };
        if text.is_empty() {
            return true;
        }
        let Some(open) = self.blocks.get_mut(&event.index) else {
            return true;
        };
        open.text.push_str(text);
        let (id, thinking, started) = (open.id.clone(), open.thinking, open.started);
        open.started = true;
        if !started
            && !self
                .out
                .emit_after_flush(BackendEvent::ItemStarted(BackendItem::root(text_item(
                    &id,
                    thinking,
                    String::new(),
                ))))
                .await
        {
            return false;
        }
        self.out.push_delta(&id, text).await
    }

    async fn block_stop(&mut self, index: u64) -> bool {
        let Some(open) = self.blocks.remove(&index) else {
            return true;
        };
        self.finish_block(open).await
    }

    async fn finish_block(&mut self, open: StreamingBlock) -> bool {
        if !open.started {
            return true;
        }
        self.out
            .emit_after_flush(BackendEvent::ItemCompleted(BackendItem::root(text_item(
                &open.id,
                open.thinking,
                open.text,
            ))))
            .await
    }

    async fn message_usage(&mut self, id: &str, event: &StreamEvent) -> bool {
        let Some(usage) = &event.usage else {
            return true;
        };
        let previous = self
            .usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .messages
            .insert(id.to_owned(), UsageStage::Counted);
        if !self.shared.user_message_sent.load(Ordering::SeqCst) {
            return true;
        }
        let cache_write_1h = match previous {
            Some(UsageStage::Started { cache_write_1h }) => cache_write_1h,
            Some(UsageStage::Counted) if !id.is_empty() => return true,
            _ => 0,
        };
        self.out
            .emit_after_flush(BackendEvent::Usage(items::usage(usage, cache_write_1h)))
            .await
    }

    /// The `assistant` frame carries a tool call's complete input; its stream deltas do not.
    async fn assistant(&mut self, incoming: Incoming) -> bool {
        let blocks = incoming
            .message
            .as_ref()
            .map(Message::blocks)
            .unwrap_or_default();
        self.record_reply(&incoming, &blocks);
        self.limits.record_assistant_error(&incoming);
        if incoming.message.is_none() {
            return true;
        }
        if !incoming.is_replay
            && !self
                .out
                .emit_after_flush(BackendEvent::NativeTurnId(incoming.uuid))
                .await
        {
            return false;
        }
        for block in blocks {
            if block.kind == "tool_use"
                && !self
                    .announce_once(&block.id, &block.name, &block.input)
                    .await
            {
                return false;
            }
        }
        true
    }

    fn record_reply(&mut self, incoming: &Incoming, blocks: &[Block]) {
        if incoming.is_replay {
            return;
        }
        if has_error(&incoming.error) {
            self.last_reply = None;
            return;
        }
        let Some(message) = incoming.message.as_ref() else {
            return;
        };
        if message.model.as_deref() == Some("<synthetic>") {
            self.last_reply = None;
            return;
        }
        let id = message.id.as_deref().unwrap_or_default();
        LastReply::record(&mut self.last_reply, id, blocks);
    }

    async fn announce_once(&mut self, id: &str, tool: &str, input: &Value) -> bool {
        if !self.announced.insert(id.to_owned()) {
            return true;
        }
        let (name, arguments) = items::native_tool_call(tool, input);
        self.unresolved_calls.push(UnresolvedCall {
            id: id.to_owned(),
            native_name: name.clone(),
            input: input.clone(),
        });
        let call = KnownItem::ToolCall {
            id: ItemId(id.to_owned()),
            name,
            arguments,
        };
        self.out
            .emit_after_flush(BackendEvent::ItemCompleted(BackendItem::root(call)))
            .await
    }

    async fn user(&mut self, incoming: Incoming) -> bool {
        let Some(message) = incoming.message else {
            return true;
        };
        for block in message.blocks() {
            if block.kind == "tool_result" {
                if !incoming.is_replay {
                    self.last_reply = None;
                }
                if !self.tool_result(&block).await {
                    return false;
                }
            }
        }
        true
    }

    async fn tool_result(&mut self, block: &Block) -> bool {
        let Some(position) = self
            .unresolved_calls
            .iter()
            .position(|unresolved| unresolved.id == block.tool_use_id)
        else {
            return true;
        };
        let call = self.unresolved_calls.remove(position);
        let output = items::tool_result(&call.native_name, &block.content, block.is_error);
        if !self.emit_result(call.id, output, block.is_error).await {
            return false;
        }
        if !block.is_error && call.native_name == "TodoWrite" {
            return self.publish_todos(&call.input, None).await;
        }
        true
    }

    async fn publish_todos(&mut self, input: &Value, agent: Option<&str>) -> bool {
        let Some(mut plan) = input["todos"]
            .as_array()
            .and_then(|todos| crate::plan::from_entries(PlanSource::Claude, todos, "content"))
        else {
            return true;
        };
        plan.agent_id = agent.map(str::to_owned);
        self.out.emit_after_flush(BackendEvent::Plan(plan)).await
    }

    async fn emit_result(&mut self, call: String, output: Value, is_error: bool) -> bool {
        let result = result_item(call, output, is_error);
        self.out
            .emit_after_flush(BackendEvent::ItemCompleted(BackendItem::root(result)))
            .await
    }

    async fn finish_open_items(&mut self) -> bool {
        let mut open: Vec<_> = self.blocks.drain().collect();
        open.sort_by_key(|(index, _)| *index);
        for (_, block) in open {
            if !self.finish_block(block).await {
                return false;
            }
        }
        for call in std::mem::take(&mut self.unresolved_calls) {
            if !self
                .emit_result(call.id, items::unfinished_result(), true)
                .await
            {
                return false;
            }
        }
        self.announced.clear();
        true
    }

    async fn finish_active_turn(
        &mut self,
        turn: ActiveTurn,
        failed: bool,
        aborted: bool,
        message: String,
        last_error: Option<String>,
    ) -> bool {
        self.outside_turn_output_seen = false;
        if failed && !aborted && turn == ActiveTurn::IdleCompaction {
            return self
                .out
                .send_now(BackendEvent::IdleCompactionRejected(message))
                .await;
        }
        let (status, error) = turn_end(failed, aborted, message);
        let failure = (status == TurnStatus::Failed)
            .then(|| {
                self.limits
                    .classify(last_error.as_deref(), self.api_key_source.as_deref())
            })
            .flatten();
        if status == TurnStatus::Completed {
            if !matches!(turn, ActiveTurn::IdleCompaction | ActiveTurn::Compacted) {
                self.shared
                    .resume_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
            if matches!(turn, ActiveTurn::Reset | ActiveTurn::IdleCompaction)
                && !self.reset_cache(IdleCompactionSkip::ContextReset).await
            {
                return false;
            }
        }
        if status == TurnStatus::Failed {
            self.reap_after_error();
        }
        self.out
            .send_now(BackendEvent::TurnCompleted {
                status,
                error,
                failure,
            })
            .await
    }

    async fn result(&mut self, incoming: Incoming) -> bool {
        let last_reply = self.last_reply.take();
        let last_error = self.limits.take_assistant_error();
        let (failed, message) = outcome(&incoming, last_reply.as_ref());
        if failed
            && self
                .shared
                .try_finish_handshake(Handshake::Failed(message.clone()))
        {
            return true;
        }
        if !self
            .withdraw_approvals_where(|pending| pending.subagent_id.is_none())
            .await
            || !self.finish_open_items().await
            || !self.report_context_window(&incoming).await
        {
            return false;
        }
        let aborted = self.aborted(&incoming, failed);
        self.shared.claude_turn.store(false, Ordering::SeqCst);
        let turn = self.shared.turn().take();
        match turn {
            Some(turn) => {
                self.finish_active_turn(turn, failed, aborted, message, last_error)
                    .await
            }
            None => {
                self.end_result_outside_session_turn(failed, aborted, message)
                    .await
            }
        }
    }

    async fn reset_cache(&mut self, reason: IdleCompactionSkip) -> bool {
        self.usage.lock().unwrap_or_else(|e| e.into_inner()).reset();
        self.out
            .emit_after_flush(BackendEvent::PromptCacheInvalidated(reason))
            .await
    }

    async fn report_context_window(&mut self, incoming: &Incoming) -> bool {
        let window = incoming
            .model_usage
            .values()
            .map(|usage| usage.context_window)
            .max()
            .unwrap_or(0);
        if window <= self.context_window {
            return true;
        }
        self.context_window = window;
        self.out.send_now(BackendEvent::ContextWindow(window)).await
    }

    fn aborted(&self, incoming: &Incoming, failed: bool) -> bool {
        let terminal_aborted = incoming
            .terminal_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("aborted"));
        if terminal_aborted {
            self.shared.interrupt_sent.store(false, Ordering::SeqCst);
            return true;
        }
        failed && self.shared.interrupt_sent.swap(false, Ordering::SeqCst)
    }

    async fn end_result_outside_session_turn(
        &mut self,
        failed: bool,
        aborted: bool,
        message: String,
    ) -> bool {
        if failed && !aborted {
            self.reap_after_error();
            if !self.out.send_now(BackendEvent::Error(message)).await {
                return false;
            }
        }
        self.maybe_idle().await
    }

    fn reap_after_error(&self) {
        if !self.shared.has_unread_steers() {
            self.stop_after_error_grace();
        }
    }

    fn stop_after_error_grace(&self) {
        self.shared.usable.store(false, Ordering::SeqCst);
        let _ = self
            .shared
            .supervisor
            .send(SupervisorCommand::ReapAfter(self.reap_grace));
    }
}

impl UsageHistory {
    pub(super) fn reset(&mut self) {
        self.ttl_secs = None;
    }

    fn observe(&mut self, usage: &Usage, last_request_at: u64) -> PromptCacheEvent {
        let context_tokens = usage
            .input_tokens
            .saturating_add(usage.cache_read_input_tokens)
            .saturating_add(usage.cache_creation_input_tokens)
            .saturating_add(usage.output_tokens);
        self.ttl_secs = if usage.cache_creation.ephemeral_5m_input_tokens > 0 {
            Some(300)
        } else if usage.cache_creation.ephemeral_1h_input_tokens > 0 {
            Some(super::cache::HOUR_SECS)
        } else if usage.cache_read_input_tokens > 0 && usage.cache_creation_input_tokens == 0 {
            self.ttl_secs
        } else {
            None
        };
        match self.ttl_secs {
            Some(ttl_secs) => PromptCacheEvent::Measured {
                last_request_at,
                context_tokens,
                ttl_secs,
            },
            None => PromptCacheEvent::None {
                last_request_at,
                context_tokens,
            },
        }
    }
}

fn steer_lifecycle_outcome(state: &str) -> Option<SteerOutcome> {
    match state {
        "started" | "completed" => Some(SteerOutcome::Accepted),
        "cancelled" => Some(SteerOutcome::Withdrawn),
        "discarded" => Some(SteerOutcome::Rejected(
            "claude discarded the message".into(),
        )),
        "refused" => Some(SteerOutcome::Rejected("claude refused the message".into())),
        _ => None,
    }
}

fn changed(previous: &mut Option<String>, current: Option<String>) -> bool {
    let Some(current) = current else { return false };
    let changed = previous.as_ref().is_some_and(|initial| *initial != current);
    *previous = Some(current);
    changed
}

fn approval_id(request_id: &str) -> String {
    format!("claude-{request_id}")
}

fn text_item(id: &ItemId, thinking: bool, text: String) -> KnownItem {
    let id = id.clone();
    if thinking {
        KnownItem::Thinking { id, text }
    } else {
        KnownItem::AssistantMessage { id, text }
    }
}

fn result_item(call: String, output: Value, is_error: bool) -> KnownItem {
    KnownItem::ToolResult {
        id: ItemId(format!("{call}:result")),
        call_id: ItemId(call),
        output,
        is_error,
        deferred: false,
        total_bytes: None,
    }
}

fn has_error(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(_) => true,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

fn has_api_error_status(value: &Value) -> bool {
    match value {
        Value::Number(code) => code.as_f64().is_some_and(|status| status >= 400.0),
        Value::String(text) => !text.trim().is_empty(),
        _ => false,
    }
}

fn result_fields_completed(incoming: &Incoming) -> bool {
    incoming.subtype.as_deref() == Some("success")
        && incoming.errors.iter().all(|error| error.trim().is_empty())
        && !has_api_error_status(&incoming.api_error_status)
        && matches!(
            incoming.terminal_reason.as_deref(),
            None | Some("completed")
        )
        && matches!(
            incoming.stop_reason.as_deref(),
            None | Some("end_turn" | "stop_sequence")
        )
}

fn is_false_error(incoming: &Incoming, last_reply: Option<&LastReply>) -> bool {
    let Some(reply) = last_reply else {
        return false;
    };
    incoming.is_error
        && !reply.has_tool_use
        && result_fields_completed(incoming)
        && incoming
            .result
            .as_deref()
            .is_some_and(|text| reply.matches(text))
}

fn outcome(incoming: &Incoming, last_reply: Option<&LastReply>) -> (bool, String) {
    let subtype = incoming.subtype.as_deref().unwrap_or_default();
    let failed = (incoming.is_error && !is_false_error(incoming, last_reply))
        || !matches!(subtype, "" | "success");
    (failed, failure_text(incoming, subtype))
}

fn turn_end(failed: bool, aborted: bool, message: String) -> (TurnStatus, Option<String>) {
    match (failed, aborted) {
        (false, _) => (TurnStatus::Completed, None),
        (true, true) => (TurnStatus::Interrupted, None),
        (true, false) => (TurnStatus::Failed, Some(message)),
    }
}

fn failure_text(incoming: &Incoming, subtype: &str) -> String {
    if !incoming.errors.is_empty() {
        return incoming.errors.join("; ");
    }
    match incoming.result.as_deref() {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ if subtype.is_empty() => "claude reported an error".to_owned(),
        _ => format!("claude reported {subtype}"),
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use serde_json::json;

    use super::*;

    fn translator(out: mpsc::Sender<BackendEvent>) -> (Translator, Arc<Shared>) {
        let (shared, _supervisor, _answered) = Shared::new("init".into(), Arc::default());
        shared.try_finish_handshake(Handshake::Ready);
        let (writer, _) = Writer::spawn(tokio::io::sink(), shared.clone(), out.clone());
        let translator = Translator::new(
            shared.clone(),
            writer,
            out,
            Arc::default(),
            SharedCatalogue::default(),
            Duration::from_secs(9),
            StderrTail::default(),
        );
        (translator, shared)
    }

    fn error_result() -> Vec<u8> {
        json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
            "errors": ["boom"]})
        .to_string()
        .into_bytes()
    }

    #[tokio::test]
    async fn an_error_result_marks_the_run_unusable_before_it_fails_the_turn() {
        let (out, mut events) = mpsc::channel(1);
        let fills_the_channel = BackendEvent::Idle;
        out.try_send(fills_the_channel).unwrap();
        let (mut translator, shared) = translator(out);
        *shared.turn() = Some(ActiveTurn::User);
        let frame = error_result();
        let mut handling = std::pin::pin!(translator.frame(&frame));
        let first_poll = std::future::poll_fn(|cx| Poll::Ready(handling.as_mut().poll(cx))).await;
        assert!(first_poll.is_pending(), "waiting to send TurnCompleted");
        assert!(!shared.is_usable());
        assert!(matches!(events.recv().await, Some(BackendEvent::Idle)));
        assert!(handling.await);
        assert!(matches!(
            events.recv().await,
            Some(BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn an_interrupt_flag_left_from_an_earlier_turn_does_not_hide_an_error_of_claudes_own_turn()
     {
        let (out, mut events) = mpsc::channel(8);
        let (mut translator, shared) = translator(out);
        let interrupt_after_the_last_result = true;
        shared
            .interrupt_sent
            .store(interrupt_after_the_last_result, Ordering::SeqCst);
        assert!(
            translator
                .frame(br#"{"type": "system", "subtype": "init"}"#)
                .await
        );
        assert!(translator.frame(&error_result()).await);
        assert!(matches!(events.try_recv(), Ok(BackendEvent::Error(message)) if message == "boom"));
    }

    fn assistant_frame(id: &str, blocks: Value) -> Value {
        json!({
            "type": "assistant",
            "message": {"id": id, "model": "claude-opus-4-6", "content": blocks},
        })
    }

    fn text_block(text: &str) -> Value {
        json!({"type": "text", "text": text})
    }

    fn tool_block(kind: &str) -> Value {
        json!({"type": kind, "id": "tu_1", "name": "Bash", "input": {"command": "ls"}})
    }

    fn false_error_result() -> Value {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": "Done.",
            "terminal_reason": "completed",
            "stop_reason": "end_turn",
            "api_error_status": null,
        })
    }

    fn with_field(mut frame: Value, key: &str, value: Value) -> Value {
        frame[key] = value;
        frame
    }

    fn tool_result_frame() -> Value {
        json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1", "content": "ok", "is_error": false}
            ]},
        })
    }

    async fn run_turn_frames(frames: &[Value]) -> (TurnStatus, Option<String>, bool) {
        let (out, mut events) = mpsc::channel(32);
        let (mut translator, shared) = translator(out);
        for frame in frames {
            if shared.turn().is_none() {
                *shared.turn() = Some(ActiveTurn::User);
            }
            let bytes = frame.to_string().into_bytes();
            assert!(translator.frame(&bytes).await);
        }
        let mut completed = None;
        while let Ok(event) = events.try_recv() {
            if let BackendEvent::TurnCompleted { status, error, .. } = event {
                completed = Some((status, error));
            }
        }
        let (status, error) = completed.expect("turn should complete");
        (status, error, shared.is_usable())
    }

    fn accepted_false_error_cases() -> Vec<(&'static str, Vec<Value>)> {
        let reply = assistant_frame("m1", json!([text_block("Done.")]));
        let result = false_error_result();
        let result_with =
            |key: &str, value: Value| vec![reply.clone(), with_field(result.clone(), key, value)];
        let split_reply = |result_text: &str| {
            vec![
                assistant_frame("m1", json!([text_block("First. ")])),
                assistant_frame("m1", json!([text_block("Second.")])),
                with_field(result.clone(), "result", json!(result_text)),
            ]
        };
        let replay_synthetic = json!({
            "type": "assistant",
            "isReplay": true,
            "message": {"id": "m2", "model": "<synthetic>", "content": [text_block("old")]},
        });
        vec![
            ("base sample", vec![reply.clone(), result.clone()]),
            (
                "stop_sequence stop_reason",
                result_with("stop_reason", json!("stop_sequence")),
            ),
            ("null stop_reason", result_with("stop_reason", Value::Null)),
            (
                "missing terminal_reason",
                result_with("terminal_reason", Value::Null),
            ),
            (
                "whitespace-only errors",
                result_with("errors", json!(["  "])),
            ),
            (
                "api_error_status below 400",
                result_with("api_error_status", json!(399)),
            ),
            (
                "blank api_error_status string",
                result_with("api_error_status", json!("  ")),
            ),
            (
                "empty assistant error",
                vec![
                    with_field(reply.clone(), "error", json!("")),
                    result.clone(),
                ],
            ),
            (
                "trimmed last block of multi-frame reply",
                split_reply(" Second. "),
            ),
            (
                "joined blocks of multi-frame reply",
                split_reply("First. Second."),
            ),
            (
                "replayed synthetic frame does not erase real reply",
                vec![reply.clone(), replay_synthetic, result.clone()],
            ),
            (
                "subagent tool_result does not erase root reply",
                vec![
                    reply.clone(),
                    with_field(tool_result_frame(), "parent_tool_use_id", json!("tu_sub")),
                    result.clone(),
                ],
            ),
            (
                "thinking block on same message id keeps text blocks",
                vec![
                    reply,
                    assistant_frame("m1", json!([{"type": "thinking", "thinking": "hmm"}])),
                    result,
                ],
            ),
        ]
    }

    fn rejected_false_error_cases() -> Vec<(&'static str, Vec<Value>)> {
        let reply = assistant_frame("m1", json!([text_block("Done.")]));
        let result = false_error_result();
        let result_with =
            |key: &str, value: Value| vec![reply.clone(), with_field(result.clone(), key, value)];
        let synthetic = json!({
            "type": "assistant",
            "message": {"id": "m_syn", "model": "<synthetic>", "content": [text_block("Done.")]},
        });
        let stream_only = vec![
            json!({"type": "stream_event", "api_message_id": "m1",
                "event": {"type": "content_block_start", "index": 0, "content_block": text_block("")}}),
            json!({"type": "stream_event", "api_message_id": "m1",
                "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Done."}}}),
            result.clone(),
        ];
        let prior_aborted_result = json!({
            "type": "result", "subtype": "success", "is_error": false,
            "result": "Done.", "terminal_reason": "aborted_streaming",
        });
        vec![
            (
                "non-success subtype",
                result_with("subtype", json!("error_during_execution")),
            ),
            ("missing subtype", result_with("subtype", Value::Null)),
            (
                "non-empty errors",
                result_with("errors", json!(["Stop hook failed"])),
            ),
            (
                "api_error_status number >= 400",
                result_with("api_error_status", json!(400)),
            ),
            (
                "api_error_status non-empty string",
                result_with("api_error_status", json!("503")),
            ),
            (
                "non-completed terminal_reason",
                result_with("terminal_reason", json!("blocking_limit")),
            ),
            (
                "non-normal stop_reason",
                result_with("stop_reason", json!("tool_use")),
            ),
            ("blank result", result_with("result", json!("   "))),
            ("null result", result_with("result", Value::Null)),
            (
                "mismatched result text",
                result_with("result", json!("API Error: 503")),
            ),
            (
                "first block only of multi-block reply",
                vec![
                    assistant_frame("m1", json!([text_block("First.")])),
                    assistant_frame("m1", json!([text_block("Second.")])),
                    with_field(result.clone(), "result", json!("First.")),
                ],
            ),
            ("stream_event only without assistant frame", stream_only),
            (
                "replayed assistant frame only",
                vec![
                    with_field(reply.clone(), "isReplay", json!(true)),
                    result.clone(),
                ],
            ),
            (
                "subagent assistant frame only",
                vec![
                    with_field(reply.clone(), "parent_tool_use_id", json!("tu_sub")),
                    result.clone(),
                ],
            ),
            ("synthetic model", vec![synthetic.clone(), result.clone()]),
            (
                "synthetic frame after real reply forgets it",
                vec![reply.clone(), synthetic, result.clone()],
            ),
            (
                "assistant string error",
                vec![
                    with_field(reply.clone(), "error", json!("server_error")),
                    result.clone(),
                ],
            ),
            (
                "assistant object error",
                vec![
                    with_field(reply.clone(), "error", json!({"type": "api_error"})),
                    result.clone(),
                ],
            ),
            (
                "assistant error after real reply forgets it",
                vec![
                    reply.clone(),
                    with_field(
                        assistant_frame("m2", json!([text_block("err")])),
                        "error",
                        json!("overloaded"),
                    ),
                    result.clone(),
                ],
            ),
            (
                "tool_use in same assistant frame",
                vec![
                    assistant_frame("m1", json!([text_block("Done."), tool_block("tool_use")])),
                    result.clone(),
                ],
            ),
            (
                "tool_use in later frame of same message id",
                vec![
                    reply.clone(),
                    assistant_frame("m1", json!([tool_block("tool_use")])),
                    result.clone(),
                ],
            ),
            (
                "mcp_tool_use in assistant frame",
                vec![
                    assistant_frame(
                        "m1",
                        json!([text_block("Done."), tool_block("mcp_tool_use")]),
                    ),
                    result.clone(),
                ],
            ),
            (
                "root user tool_result forgets reply",
                vec![reply.clone(), tool_result_frame(), result.clone()],
            ),
            (
                "previous result forgets reply",
                vec![reply, prior_aborted_result, result],
            ),
        ]
    }

    #[tokio::test]
    async fn false_error_result_detection_table() {
        for (case, frames) in accepted_false_error_cases() {
            let (status, error, usable) = run_turn_frames(&frames).await;
            assert_eq!(
                status,
                TurnStatus::Completed,
                "accepted case failed: {case}"
            );
            assert_eq!(error, None, "accepted case had error: {case}");
            assert!(usable, "accepted case marked unusable: {case}");
        }
        for (case, frames) in rejected_false_error_cases() {
            let (status, error, usable) = run_turn_frames(&frames).await;
            assert_eq!(
                status,
                TurnStatus::Failed,
                "rejected case did not fail: {case}"
            );
            assert!(error.is_some(), "rejected case lost error text: {case}");
            assert!(!usable, "rejected case stayed usable: {case}");
        }
    }

    fn lifecycle_frame(command_uuid: &str, state: &str) -> Vec<u8> {
        json!({
            "type": "command_lifecycle",
            "command_uuid": command_uuid,
            "state": state,
        })
        .to_string()
        .into_bytes()
    }

    #[tokio::test]
    async fn claude_steer_command_lifecycle_states_and_unknown_uuid() {
        let (out, mut events) = mpsc::channel(32);
        let (mut translator, shared) = translator(out);
        for (id, uuid) in [
            (1, "u-started"),
            (2, "u-completed"),
            (3, "u-cancelled"),
            (4, "u-discarded"),
            (5, "u-refused"),
        ] {
            shared.push_unread_steer(id, uuid.into());
        }

        let frames = [
            lifecycle_frame("u-unknown", "started"),
            lifecycle_frame("u-started", "queued"),
            lifecycle_frame("u-started", "started"),
            lifecycle_frame("u-started", "completed"),
            lifecycle_frame("u-completed", "completed"),
            lifecycle_frame("u-cancelled", "cancelled"),
            lifecycle_frame("u-discarded", "discarded"),
            lifecycle_frame("u-refused", "refused"),
        ];
        for frame in &frames {
            assert!(translator.frame(frame).await);
        }

        let mut resolved = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let BackendEvent::SteerResolved { id, outcome } = event {
                resolved.push((id, outcome));
            }
        }
        assert_eq!(
            resolved,
            vec![
                (1, SteerOutcome::Accepted),
                (2, SteerOutcome::Accepted),
                (3, SteerOutcome::Withdrawn),
                (
                    4,
                    SteerOutcome::Rejected("claude discarded the message".into())
                ),
                (
                    5,
                    SteerOutcome::Rejected("claude refused the message".into())
                ),
            ]
        );
        assert!(!shared.has_unread_steers());
    }

    #[tokio::test]
    async fn claude_steer_exited_resolves_unread_before_turn_completed() {
        for interrupted in [false, true] {
            let (out, mut events) = mpsc::channel(16);
            let (mut translator, shared) = translator(out);
            *shared.turn() = Some(ActiveTurn::User);
            shared.push_unread_steer(11, "u-1".into());
            shared.push_unread_steer(12, "u-2".into());
            if interrupted {
                shared.interrupt_sent.store(true, Ordering::SeqCst);
            }
            translator.exited().await;

            let mut seen = Vec::new();
            while let Ok(event) = events.try_recv() {
                seen.push(event);
            }
            let expected = if interrupted {
                SteerOutcome::Withdrawn
            } else {
                SteerOutcome::Rejected("claude exited".into())
            };
            assert_eq!(
                seen,
                vec![
                    BackendEvent::SteerResolved {
                        id: 11,
                        outcome: expected.clone(),
                    },
                    BackendEvent::SteerResolved {
                        id: 12,
                        outcome: expected,
                    },
                    BackendEvent::TurnCompleted {
                        status: TurnStatus::Failed,
                        error: Some("claude exited".into()),
                        failure: None,
                    },
                ]
            );
        }
    }

    #[tokio::test]
    async fn claude_steer_failed_result_keeps_run_usable_while_steer_unread() {
        let (out, _events) = mpsc::channel(16);
        let (mut translator, shared) = translator(out);
        *shared.turn() = Some(ActiveTurn::User);
        shared.push_unread_steer(1, "u-1".into());
        assert!(translator.frame(&error_result()).await);
        assert!(shared.is_usable(), "unread steer must prevent error reap");

        assert!(translator.frame(&lifecycle_frame("u-1", "started")).await);
        assert!(translator.frame(&error_result()).await);
        assert!(!shared.is_usable(), "next failed result marks run unusable");
    }

    #[tokio::test]
    async fn claude_translator_redacts_bash_tool_and_approval_while_returning_raw_input() {
        let (out, mut events) = mpsc::channel(16);
        let (mut translator, shared) = translator(out);
        let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
        let raw_cmd = format!("GITHUB_TOKEN={pat} gh pr list");
        let expected_cmd = "GITHUB_TOKEN=[REDACTED_SECRET] gh pr list";
        let frame = json!({
            "type": "control_request",
            "request_id": "req-secret",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "tool_use_id": "toolu_secret",
                "input": { "command": raw_cmd },
                "permission_suggestions": []
            }
        })
        .to_string()
        .into_bytes();

        assert!(translator.frame(&frame).await);
        let BackendEvent::ItemCompleted(BackendItem::Root(KnownItem::ToolCall {
            name,
            arguments,
            ..
        })) = events.try_recv().expect("announced tool call")
        else {
            panic!("expected announced bash tool call");
        };
        assert_eq!(name, "bash");
        assert_eq!(arguments, json!({ "command": expected_cmd }));

        let BackendEvent::Approval {
            id,
            request:
                tiechui_protocol::ApprovalRequest::Permission {
                    arguments, values, ..
                },
        } = events.try_recv().expect("approval event")
        else {
            panic!("expected permission approval");
        };
        assert_eq!(arguments, json!({ "command": expected_cmd }));
        assert_eq!(values, vec![expected_cmd.to_owned()]);

        let pending = shared.take_approval(&id).expect("pending approval");
        let reply = pending.response(&tiechui_protocol::ApprovalDecision::AllowOnce);
        assert_eq!(reply["updatedInput"]["command"], raw_cmd);
    }
}
