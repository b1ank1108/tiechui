//! Codex's own sub-agents: their threads, spawn calls and lifecycle. The spawn stays a root tool
//! call; what a sub-agent produces is reported as items that name the spawn call, and its
//! lifecycle as `Subagent` updates. A sub-agent's turn never ends the root turn.

use serde_json::{Value, json};
use tiechui_protocol::{ItemId, SubagentState};

use super::{
    AgentTurn, ChildTool, ItemTiming, ToolStub, Translator, TurnBody, debug, items, tool_dones,
    tool_starts,
};
use crate::agents::{self, ScopedItemId};
use crate::backend::{BackendEvent, BackendItem, ChildOf, ScopedKnownItem, SubagentUpdate};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SummarySource {
    None = 0,
    ActivityFallback = 1,
    CachedSendMessage = 2,
    CollabAgentsStates = 3,
    TurnAgentsStates = 4,
    TurnSendMessage = 5,
    AgentMessage = 6,
}

pub struct Agent {
    parent_thread_id: String,
    parent_call_id: ItemId,
    name: Option<String>,
    state: SubagentState,
    message: Option<String>,
    message_source: SummarySource,
    completed_turns: u64,
    turn_send_to_parent: Option<(Option<String>, String)>,
}

impl Agent {
    pub(super) fn running(&self) -> bool {
        matches!(self.state, SubagentState::Running | SubagentState::Waiting)
    }

    fn clear_turn_fallbacks(&mut self) {
        self.turn_send_to_parent = None;
    }

    fn turn_send_for(&self, turn_id: Option<&str>) -> Option<String> {
        let (cached_turn, text) = self.turn_send_to_parent.as_ref()?;
        if let (Some(cached), Some(expected)) = (cached_turn.as_deref(), turn_id)
            && cached != expected
        {
            return None;
        }
        Some(text.clone())
    }

    fn takes_message(&self, message: &Option<String>, source: SummarySource) -> bool {
        let Some(next) = message else {
            return false;
        };
        if self.message.as_deref() == Some(next.as_str()) {
            return false;
        }
        self.running() || self.message.is_none() || source > self.message_source
    }

    fn update_same_state_message(
        &mut self,
        message: Option<String>,
        source: SummarySource,
    ) -> bool {
        if self.takes_message(&message, source) {
            self.message = message;
            self.message_source = source;
            return true;
        }
        if message.is_some() && message == self.message && source > self.message_source {
            self.message_source = source;
        }
        false
    }

    fn transition_to_running(&mut self) -> bool {
        if self.state == SubagentState::Running {
            return false;
        }
        let restarting = !self.running();
        self.state = SubagentState::Running;
        self.message = None;
        self.message_source = SummarySource::None;
        if restarting {
            self.clear_turn_fallbacks();
        }
        true
    }

    fn transition_to_terminal(
        &mut self,
        state: SubagentState,
        message: Option<String>,
        source: SummarySource,
    ) -> bool {
        if !self.running() && self.state != state {
            return false;
        }
        if self.state == state {
            return self.update_same_state_message(message, source);
        }
        self.state = state;
        if message.is_some() {
            self.message = message;
            self.message_source = source;
        } else {
            self.message = None;
            self.message_source = SummarySource::None;
        }
        true
    }

    fn transition(
        &mut self,
        state: SubagentState,
        message: Option<String>,
        source: SummarySource,
    ) -> bool {
        match state {
            SubagentState::Running => self.transition_to_running(),
            SubagentState::Waiting => {
                if self.state == SubagentState::Waiting {
                    return false;
                }
                self.state = SubagentState::Waiting;
                true
            }
            SubagentState::Completed | SubagentState::Failed | SubagentState::Interrupted => {
                self.transition_to_terminal(state, message, source)
            }
        }
    }

    fn settle_turn(
        &mut self,
        state: SubagentState,
        message: Option<String>,
        source: SummarySource,
    ) -> bool {
        if self.state != state {
            self.state = state;
            self.message_source = if message.is_some() {
                source
            } else {
                SummarySource::None
            };
            self.message = message;
            return true;
        }
        self.update_same_state_message(message, source)
    }
}

fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

fn targets_thread(item: &Value, target: &str) -> bool {
    item["receiverThreadIds"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|id| id.as_str() == Some(target))
}

fn completed_send_message(item: &Value, sender_thread: &str) -> Option<String> {
    if item["type"] != "collabAgentToolCall"
        || item["tool"] != "sendMessage"
        || item["status"] != "completed"
    {
        return None;
    }
    if let Some(sender) = item["senderThreadId"].as_str()
        && sender != sender_thread
    {
        return None;
    }
    non_empty_str(&item["prompt"])
}

fn turn_agent_message(items: &[Value]) -> Option<String> {
    items
        .iter()
        .rev()
        .filter(|item| item["type"] == "agentMessage")
        .find_map(|item| non_empty_str(&item["text"]))
}

fn turn_send_message_to_parent(items: &[Value], thread: &str, parent: &str) -> Option<String> {
    items.iter().rev().find_map(|item| {
        let text = completed_send_message(item, thread)?;
        targets_thread(item, parent).then_some(text)
    })
}

fn turn_terminal_agent_state_message(
    items: &[Value],
    thread: &str,
    expected_state: SubagentState,
) -> Option<String> {
    items
        .iter()
        .rev()
        .filter(|item| item["type"] == "collabAgentToolCall")
        .find_map(|item| {
            let entry = item["agentsStates"].get(thread)?;
            let entry_state = entry["status"].as_str().and_then(state_of)?;
            (entry_state == expected_state)
                .then(|| non_empty_str(&entry["message"]))
                .flatten()
        })
}

fn resolve_turn_summary(
    agent: &Agent,
    thread: &str,
    turn_id: &str,
    state: SubagentState,
    items: &[Value],
) -> (Option<String>, SummarySource) {
    if let Some(message) = turn_agent_message(items) {
        return (Some(message), SummarySource::AgentMessage);
    }
    if state == SubagentState::Completed
        && let Some(message) = turn_send_message_to_parent(items, thread, &agent.parent_thread_id)
    {
        return (Some(message), SummarySource::TurnSendMessage);
    }
    if let Some(message) = turn_terminal_agent_state_message(items, thread, state) {
        return (Some(message), SummarySource::TurnAgentsStates);
    }
    if state == SubagentState::Completed
        && let Some(message) = agent.turn_send_for(Some(turn_id))
    {
        return (Some(message), SummarySource::CachedSendMessage);
    }
    (None, SummarySource::None)
}

fn snake(camel: &str) -> String {
    let mut out = String::new();
    for ch in camel.chars() {
        if ch.is_ascii_uppercase() {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn collab_call(item: &Value) -> Option<(String, Value)> {
    let name = snake(item["tool"].as_str()?);
    let mut arguments = serde_json::Map::new();
    for (key, field) in [
        ("prompt", "prompt"),
        ("model", "model"),
        ("reasoning_effort", "reasoningEffort"),
    ] {
        if let Some(text) = item[field].as_str().filter(|text| !text.is_empty()) {
            arguments.insert(key.into(), json!(text));
        }
    }
    if let Some(ids) = item["receiverThreadIds"]
        .as_array()
        .filter(|ids| !ids.is_empty())
    {
        arguments.insert("receiver_thread_ids".into(), json!(ids));
    }
    Some((name, Value::Object(arguments)))
}

pub fn collab_result(item: &Value) -> (String, bool) {
    let failed = item["status"] == "failed";
    let mut lines: Vec<String> = item["agentsStates"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(thread, state)| {
            let status = state["status"].as_str().unwrap_or("unknown");
            match state["message"].as_str().filter(|text| !text.is_empty()) {
                Some(message) => format!("{thread}: {status}: {message}"),
                None => format!("{thread}: {status}"),
            }
        })
        .collect();
    if lines.is_empty() {
        let ids: Vec<&str> = item["receiverThreadIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        lines.push(match (item["tool"].as_str(), ids.is_empty()) {
            (Some("spawnAgent"), false) => format!("Spawned {}", ids.join(", ")),
            _ if failed => "The call failed".into(),
            _ => "Done".into(),
        });
    }
    (lines.join("\n"), failed)
}

fn state_of(status: &str) -> Option<SubagentState> {
    match status {
        "completed" => Some(SubagentState::Completed),
        "interrupted" | "shutdown" => Some(SubagentState::Interrupted),
        "errored" | "notFound" | "failed" => Some(SubagentState::Failed),
        _ => None,
    }
}

impl Translator {
    fn parent_call(&self, sender: &str, call_id: &str) -> ItemId {
        if self.is_root(sender) {
            ItemId(call_id.to_owned())
        } else {
            agents::scoped(sender, call_id).into_item_id()
        }
    }

    async fn child_event(&mut self, thread: &str, item: ScopedKnownItem) -> bool {
        let Some(agent) = self.agents.get(thread) else {
            return true;
        };
        let child_of = ChildOf {
            parent_call_id: agent.parent_call_id.clone(),
            agent_id: thread.to_owned(),
        };
        self.note_derived();
        self.out
            .emit_after_flush(BackendEvent::ItemCompleted(BackendItem::child(
                child_of, item,
            )))
            .await
    }

    async fn child_call(
        &mut self,
        thread: &str,
        stub: &ToolStub<ScopedItemId>,
        result: Option<(ScopedItemId, Value, bool)>,
    ) -> bool {
        let announced = ScopedKnownItem::ToolCall {
            id: stub.id.clone(),
            name: stub.name.clone(),
            arguments: stub.arguments.clone(),
        };
        if !self.child_event(thread, announced).await {
            return false;
        }
        let Some((result_id, output, is_error)) = result else {
            return true;
        };
        self.child_event(
            thread,
            ScopedKnownItem::ToolResult {
                id: result_id,
                call_id: stub.id.clone(),
                output,
                is_error,
            },
        )
        .await
    }

    async fn complete_call_in(&mut self, thread: &str, stub: ToolStub, text: &str) -> bool {
        let output = items::tool_output_text(text, false);
        if self.is_root(thread) {
            self.complete_call(&stub.id, &stub.name, stub.arguments, output, false)
                .await
        } else {
            let result_id = agents::scoped(thread, &format!("{}:result", stub.id));
            let scoped_stub = ToolStub {
                id: agents::scoped(thread, &stub.id),
                name: stub.name,
                arguments: stub.arguments,
            };
            self.child_call(thread, &scoped_stub, Some((result_id, output, false)))
                .await
        }
    }

    pub(super) async fn child_item(
        &mut self,
        thread: &str,
        turn_id: Option<&str>,
        item: &Value,
        timing: ItemTiming,
        started: bool,
    ) -> bool {
        if !self.agents.contains_key(thread) {
            debug(&format!("dropped an item of thread {thread}"));
            return true;
        }
        let kind = item["type"].as_str().unwrap_or_default();
        if kind == "subAgentActivity" {
            return self.sub_agent_activity(thread, item).await;
        }
        let ok = match kind {
            "agentMessage" | "reasoning" if !started => self.child_text(thread, kind, item).await,
            "agentMessage" | "reasoning" | "userMessage" => true,
            _ if started => {
                self.child_tool_started(thread, kind, item, timing.started_at_ms)
                    .await
            }
            _ => self.child_tool_done(thread, kind, item, timing).await,
        };
        ok && self.collab_effects(thread, turn_id, item, started).await
    }

    async fn child_text(&mut self, thread: &str, kind: &str, item: &Value) -> bool {
        let Some(id) = item["id"].as_str() else {
            return true;
        };
        let id = agents::scoped(thread, id);
        let text = if kind == "agentMessage" {
            item["text"].as_str().unwrap_or_default().to_owned()
        } else {
            let parts = |key: &str| -> Vec<String> {
                item[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part.as_str().map(str::to_owned))
                    .collect()
            };
            let summary = parts("summary");
            let chosen = if summary.is_empty() {
                parts("content")
            } else {
                summary
            };
            chosen.join("\n\n")
        };
        if text.is_empty() {
            return true;
        }
        let known = if kind == "agentMessage" {
            ScopedKnownItem::AssistantMessage { id, text }
        } else {
            ScopedKnownItem::Thinking { id, text }
        };
        self.child_event(thread, known).await
    }

    async fn child_tool_started(
        &mut self,
        thread: &str,
        kind: &str,
        item: &Value,
        started_at_ms: Option<i64>,
    ) -> bool {
        let Some((id, calls)) = tool_starts(kind, item) else {
            return true;
        };
        let stubs: Vec<ToolStub<ScopedItemId>> = calls
            .into_iter()
            .map(|(name, arguments, call_id)| ToolStub {
                id: agents::scoped(thread, &call_id),
                name,
                arguments,
            })
            .collect();
        for stub in &stubs {
            if !self.child_call(thread, stub, None).await {
                return false;
            }
        }
        self.child_tools.insert(
            agents::scoped(thread, &id),
            ChildTool {
                stubs,
                started_at_ms,
            },
        );
        true
    }

    async fn child_tool_done(
        &mut self,
        thread: &str,
        kind: &str,
        item: &Value,
        timing: ItemTiming,
    ) -> bool {
        let started_at_ms = item["id"].as_str().and_then(|id| {
            self.child_tools
                .get(&agents::scoped(thread, id))
                .and_then(|tool| tool.started_at_ms)
        });
        let Some((id, dones)) = tool_dones(kind, item, timing.merge(started_at_ms, None)) else {
            return true;
        };
        let announced = self
            .child_tools
            .remove(&agents::scoped(thread, &id))
            .is_some();
        for done in dones {
            let call_id = agents::scoped(thread, &done.id);
            let result_id = agents::scoped(thread, &format!("{}:result", done.id));
            let sent = if announced {
                self.child_event(
                    thread,
                    ScopedKnownItem::ToolResult {
                        id: result_id,
                        call_id,
                        output: done.output,
                        is_error: done.is_error,
                    },
                )
                .await
            } else {
                let stub = ToolStub {
                    id: call_id,
                    name: done.name,
                    arguments: done.arguments,
                };
                self.child_call(thread, &stub, Some((result_id, done.output, done.is_error)))
                    .await
            };
            if !sent {
                return false;
            }
        }
        true
    }

    async fn start_sub_agent_activity(
        &mut self,
        sender: &str,
        id: &str,
        agent: &str,
        path: &str,
    ) -> bool {
        if self.agents.contains_key(agent) {
            return true;
        }
        let stub = ToolStub {
            id: id.to_owned(),
            name: "spawn_agent".into(),
            arguments: json!({"agent": path}),
        };
        if !self
            .complete_call_in(sender, stub, &format!("Started {path}"))
            .await
        {
            return false;
        }
        let name = path.rsplit('/').next().filter(|name| !name.is_empty());
        self.register_agent(sender, agent, id, name).await
    }

    pub(super) async fn sub_agent_activity(&mut self, sender: &str, item: &Value) -> bool {
        let (Some(id), Some(agent)) = (item["id"].as_str(), item["agentThreadId"].as_str()) else {
            return true;
        };
        let path = item["agentPath"].as_str().unwrap_or_default();
        let kind = item["kind"].as_str().unwrap_or_default();
        if kind == "started" {
            return self.start_sub_agent_activity(sender, id, agent, path).await;
        }
        let Some(existing) = self.agents.get(agent) else {
            return true;
        };
        if sender != existing.parent_thread_id && sender != agent {
            return true;
        }
        match kind {
            "completed" => {
                let fallback = existing.turn_send_for(
                    self.shared
                        .agent_turns()
                        .get(agent)
                        .map(|turn| turn.id.as_str()),
                );
                let source = if fallback.is_some() {
                    SummarySource::ActivityFallback
                } else {
                    SummarySource::None
                };
                self.set_state(agent, SubagentState::Completed, fallback, source)
                    .await
            }
            "interrupted" => {
                self.set_state(agent, SubagentState::Interrupted, None, SummarySource::None)
                    .await
            }
            _ => {
                self.set_state(agent, SubagentState::Running, None, SummarySource::None)
                    .await
            }
        }
    }

    pub(super) async fn collab_effects(
        &mut self,
        thread: &str,
        turn_id: Option<&str>,
        item: &Value,
        started: bool,
    ) -> bool {
        if item["type"] != "collabAgentToolCall" {
            return true;
        }
        let call_id = item["id"].as_str().unwrap_or_default().to_owned();
        if item["tool"] == "spawnAgent" {
            for receiver in item["receiverThreadIds"].as_array().into_iter().flatten() {
                if let Some(receiver) = receiver.as_str()
                    && !self.register_agent(thread, receiver, &call_id, None).await
                {
                    return false;
                }
            }
        }
        if started {
            return true;
        }
        self.record_collab_send_message(thread, turn_id, item);
        self.apply_agents_states(thread, turn_id, item).await
    }

    fn can_apply_agent_state(
        &self,
        agent_id: &str,
        source_thread: &str,
        turn_id: Option<&str>,
        next: SubagentState,
    ) -> bool {
        let Some(agent) = self.agents.get(agent_id) else {
            return false;
        };
        if source_thread == agent_id {
            if !self.shared.matches_agent_turn(agent_id, turn_id) {
                return false;
            }
        } else if source_thread != agent.parent_thread_id
            || (agent.running() && agent.completed_turns > 0)
        {
            return false;
        }
        agent.running() || agent.state == next
    }

    async fn apply_agents_states(
        &mut self,
        source_thread: &str,
        turn_id: Option<&str>,
        item: &Value,
    ) -> bool {
        if let Some(sender) = item["senderThreadId"].as_str()
            && sender != source_thread
        {
            return true;
        }
        for (agent_id, state) in item["agentsStates"].as_object().into_iter().flatten() {
            let Some(next) = state["status"].as_str().and_then(state_of) else {
                continue;
            };
            if !self.can_apply_agent_state(agent_id, source_thread, turn_id, next) {
                continue;
            }
            let message = non_empty_str(&state["message"]);
            let source = if message.is_some() {
                SummarySource::CollabAgentsStates
            } else {
                SummarySource::None
            };
            if !self.set_state(agent_id, next, message, source).await {
                return false;
            }
        }
        true
    }

    fn record_collab_send_message(&mut self, thread: &str, turn_id: Option<&str>, item: &Value) {
        if let Some(text) = completed_send_message(item, thread)
            && let Some(agent) = self.agents.get_mut(thread)
            && agent.running()
            && self.shared.matches_agent_turn(thread, turn_id)
            && targets_thread(item, &agent.parent_thread_id)
        {
            let scoped_turn = turn_id.map(str::to_owned).or_else(|| {
                self.shared
                    .agent_turns()
                    .get(thread)
                    .map(|turn| turn.id.clone())
            });
            agent.turn_send_to_parent = Some((scoped_turn, text));
        }
    }

    async fn register_agent(
        &mut self,
        sender: &str,
        thread: &str,
        call_id: &str,
        name: Option<&str>,
    ) -> bool {
        if self.agents.contains_key(thread) || self.is_root(thread) {
            return true;
        }
        let parent_call_id = self.parent_call(sender, call_id);
        let name = name.map(str::to_owned);
        self.agents.insert(
            thread.to_owned(),
            Agent {
                parent_thread_id: sender.to_owned(),
                parent_call_id: parent_call_id.clone(),
                name: name.clone(),
                state: SubagentState::Running,
                message: None,
                message_source: SummarySource::None,
                completed_turns: 0,
                turn_send_to_parent: None,
            },
        );
        self.note_derived();
        self.out
            .emit_after_flush(BackendEvent::Subagent(SubagentUpdate {
                agent_id: thread.to_owned(),
                parent_call_id,
                name,
                state: SubagentState::Running,
                message: None,
            }))
            .await
    }

    async fn emit_agent_state(&mut self, thread: &str) -> bool {
        let Some(agent) = self.agents.get(thread) else {
            return true;
        };
        let update = SubagentUpdate {
            agent_id: thread.to_owned(),
            parent_call_id: agent.parent_call_id.clone(),
            name: agent.name.clone(),
            state: agent.state,
            message: agent.message.clone(),
        };
        self.note_derived();
        self.out
            .emit_after_flush(BackendEvent::Subagent(update))
            .await
            && self.maybe_idle().await
    }

    async fn set_state(
        &mut self,
        thread: &str,
        state: SubagentState,
        message: Option<String>,
        source: SummarySource,
    ) -> bool {
        let Some(agent) = self.agents.get_mut(thread) else {
            return true;
        };
        if !agent.transition(state, message, source) {
            return true;
        }
        self.emit_agent_state(thread).await
    }

    async fn settle_turn_state(
        &mut self,
        thread: &str,
        state: SubagentState,
        message: Option<String>,
        source: SummarySource,
    ) -> bool {
        let Some(agent) = self.agents.get_mut(thread) else {
            return true;
        };
        if !agent.settle_turn(state, message, source) {
            return true;
        }
        self.emit_agent_state(thread).await
    }

    pub(super) async fn agent_turn_started(&mut self, thread: &str, turn_id: &str) -> bool {
        if let Some(agent) = self.agents.get_mut(thread) {
            self.shared.agent_turns().insert(
                thread.to_owned(),
                AgentTurn {
                    id: turn_id.to_owned(),
                    interrupting: false,
                },
            );
            agent.clear_turn_fallbacks();
        }
        self.set_state(thread, SubagentState::Running, None, SummarySource::None)
            .await
    }

    pub(super) async fn agent_turn_completed(&mut self, thread: &str, turn: TurnBody) -> bool {
        let Some(agent) = self.agents.get(thread) else {
            debug(&format!("dropped a turn/completed of thread {thread}"));
            return true;
        };
        if !self.shared.matches_agent_turn(thread, Some(&turn.id)) {
            debug(&format!(
                "dropped stale turn/completed {} of thread {thread}",
                turn.id
            ));
            return true;
        }
        if self
            .shared
            .agent_turns()
            .remove(thread)
            .is_some_and(|turn| turn.interrupting)
        {
            return self.agent_thread_closed(thread).await;
        }
        let state = state_of(&turn.status).unwrap_or(SubagentState::Completed);
        let (message, source) = resolve_turn_summary(agent, thread, &turn.id, state, &turn.items);
        if let Some(agent) = self.agents.get_mut(thread) {
            agent.clear_turn_fallbacks();
            agent.completed_turns += 1;
        }
        if !self.withdraw_approvals_of(Some(thread)).await {
            return false;
        }
        self.child_tools.retain(|id, _| !id.belongs_to(thread));
        self.settle_turn_state(thread, state, message, source).await
    }

    pub(super) async fn agent_thread_closed(&mut self, thread: &str) -> bool {
        let Some(running) = self.agents.get(thread).map(Agent::running) else {
            return true;
        };
        self.shared.agent_turns().remove(thread);
        if !self.withdraw_approvals_of(Some(thread)).await {
            return false;
        }
        self.child_tools.retain(|id, _| !id.belongs_to(thread));
        if running
            && !self
                .set_state(
                    thread,
                    SubagentState::Interrupted,
                    None,
                    SummarySource::None,
                )
                .await
        {
            return false;
        }
        self.agents.remove(thread);
        self.maybe_idle().await
    }

    pub(super) async fn agent_waits(&mut self, thread: &str) -> bool {
        match self.agents.get(thread) {
            Some(agent) if agent.state == SubagentState::Running => {
                self.set_state(thread, SubagentState::Waiting, None, SummarySource::None)
                    .await
            }
            _ => true,
        }
    }

    pub(super) async fn approval_settled(&mut self, thread: &str) -> bool {
        let waiting = self
            .agents
            .get(thread)
            .is_some_and(|agent| agent.state == SubagentState::Waiting);
        let open = self
            .shared
            .approvals()
            .values()
            .any(|pending| pending.thread == thread);
        if waiting && !open {
            return self
                .set_state(thread, SubagentState::Running, None, SummarySource::None)
                .await;
        }
        self.maybe_idle().await
    }

    pub(super) fn note_derived(&mut self) {
        if self.no_root_turn() {
            self.outside_turn_output_seen = true;
        }
    }

    fn no_root_turn(&self) -> bool {
        let turn = self.shared.turn.borrow();
        turn.active.is_none() && !turn.awaiting_turn_started
    }

    fn no_agent_active(&self) -> bool {
        !self.agents.values().any(Agent::running)
    }

    fn no_approval_pending(&self) -> bool {
        self.shared.approvals().is_empty()
    }

    pub(super) async fn maybe_idle(&mut self) -> bool {
        if !self.outside_turn_output_seen
            || !self.no_root_turn()
            || !self.no_agent_active()
            || !self.no_approval_pending()
        {
            return true;
        }
        self.outside_turn_output_seen = false;
        self.out.emit_after_flush(BackendEvent::Idle).await
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tiechui_protocol::{KnownItem, SubagentState};
    use tokio::sync::mpsc;

    use super::*;
    use crate::backend::{BackendEvent, BackendItem, SubagentUpdate};
    use crate::codex::translate::Shared;
    use crate::process::StderrTail;
    use crate::rpc::Rpc;

    const ROOT: &str = "thr-root";
    const CHILD: &str = "thr-child";
    const GRAND: &str = "thr-grand";

    struct Harness {
        translator: Translator,
        events: mpsc::Receiver<BackendEvent>,
        _child: tokio::process::Child,
    }

    impl Harness {
        fn new() -> Self {
            let mut command = if cfg!(windows) {
                let mut cmd = tokio::process::Command::new("cmd");
                cmd.args(["/C", "exit", "0"]);
                cmd
            } else {
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", "true"]);
                cmd
            };
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let shared = Arc::new(Shared::default());
            *shared.thread.lock().unwrap() = Some(ROOT.to_owned());
            let rpc = Arc::new(Rpc::new(stdin, "codex", false));
            let (tx, events) = mpsc::channel(64);
            let translator = Translator::new(shared, rpc, tx, StderrTail::default());
            Self {
                translator,
                events,
                _child: child,
            }
        }

        async fn notify(&mut self, method: &str, params: Value) {
            let bytes = json!({"method": method, "params": params})
                .to_string()
                .into_bytes();
            assert!(self.translator.frame(&bytes).await);
        }

        fn drain(&mut self) -> Vec<BackendEvent> {
            let mut out = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                out.push(event);
            }
            out
        }

        fn subagent_updates(&mut self, agent_id: &str) -> Vec<SubagentUpdate> {
            self.drain()
                .into_iter()
                .filter_map(|event| match event {
                    BackendEvent::Subagent(update) if update.agent_id == agent_id => Some(update),
                    _ => None,
                })
                .collect()
        }

        async fn spawn_child(&mut self, agent_id: &str, path: &str) {
            self.notify(
                "item/completed",
                json!({
                    "threadId": ROOT,
                    "turnId": "turn-root",
                    "item": {
                        "type": "subAgentActivity",
                        "id": format!("spawn-{agent_id}"),
                        "kind": "started",
                        "agentThreadId": agent_id,
                        "agentPath": path,
                    }
                }),
            )
            .await;
            self.notify(
                "turn/started",
                json!({
                    "threadId": agent_id,
                    "turn": {"id": "turn-c1", "items": [], "status": "inProgress"}
                }),
            )
            .await;
            let _ = self.drain();
        }

        async fn send_message_item(
            &mut self,
            id: &str,
            status: &str,
            receiver: &str,
            prompt: &str,
        ) {
            self.notify(
                "item/completed",
                json!({
                    "threadId": CHILD,
                    "turnId": "turn-c1",
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": id,
                        "tool": "sendMessage",
                        "status": status,
                        "senderThreadId": CHILD,
                        "receiverThreadIds": [receiver],
                        "prompt": prompt,
                        "agentsStates": {}
                    }
                }),
            )
            .await;
        }

        async fn finish_child_turn(&mut self, turn_id: &str, status: &str, items: Value) {
            self.notify(
                "turn/completed",
                json!({
                    "threadId": CHILD,
                    "turn": {"id": turn_id, "status": status, "items": items}
                }),
            )
            .await;
        }

        fn assert_single_child_update(&mut self, state: SubagentState, message: Option<&str>) {
            let updates = self.subagent_updates(CHILD);
            assert_eq!(updates.len(), 1, "{updates:?}");
            assert_eq!(updates[0].state, state);
            assert_eq!(updates[0].message.as_deref(), message);
        }
    }

    #[tokio::test]
    async fn legacy_subagent_with_agent_message_keeps_agent_message_as_primary() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-1", "completed", ROOT, "Progress note via sendMessage")
            .await;
        h.finish_child_turn(
            "turn-c1",
            "completed",
            json!([{"type": "agentMessage", "id": "msg-1", "text": "Primary agentMessage"}]),
        )
        .await;
        h.assert_single_child_update(SubagentState::Completed, Some("Primary agentMessage"));
    }

    #[tokio::test]
    async fn v3_subagent_without_agent_message_falls_back_to_send_message_preferring_parent() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-parent", "completed", ROOT, "Report for parent")
            .await;
        h.send_message_item("send-peer", "completed", "thr-peer", "Note to peer")
            .await;
        h.send_message_item("send-failed", "failed", ROOT, "Failed send must be ignored")
            .await;
        h.finish_child_turn("turn-c1", "completed", json!([])).await;
        h.assert_single_child_update(SubagentState::Completed, Some("Report for parent"));
    }

    #[tokio::test]
    async fn v3_subagent_extracts_send_message_from_turn_completed_items() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.finish_child_turn(
            "turn-c1",
            "completed",
            json!([
                {
                    "type": "collabAgentToolCall",
                    "id": "send-turn-item",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Final report inside turn items",
                    "agentsStates": {}
                }
            ]),
        )
        .await;
        h.assert_single_child_update(
            SubagentState::Completed,
            Some("Final report inside turn items"),
        );
    }

    #[tokio::test]
    async fn v3_subagent_falls_back_to_agents_states_without_agent_message_or_send_message() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.finish_child_turn(
            "turn-c1",
            "completed",
            json!([
                {
                    "type": "collabAgentToolCall",
                    "id": "wait-state",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Summary from agentsStates"}
                    }
                }
            ]),
        )
        .await;
        h.assert_single_child_update(SubagentState::Completed, Some("Summary from agentsStates"));
    }

    #[tokio::test]
    async fn non_terminal_agents_states_is_not_cached_and_does_not_leak_into_turn_completion() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "poll-1",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "running", "message": "Interim state message"}
                    }
                }
            }),
        )
        .await;
        let _ = h.drain();
        h.finish_child_turn("turn-c1", "completed", json!([])).await;
        h.assert_single_child_update(SubagentState::Completed, None);
    }

    #[tokio::test]
    async fn multi_turn_subagent_clears_previous_turn_send_message_on_new_turn() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-1", "completed", ROOT, "Turn 1 report")
            .await;
        h.finish_child_turn("turn-c1", "completed", json!([])).await;
        let turn1 = h.subagent_updates(CHILD);
        assert_eq!(
            turn1.last().unwrap().message.as_deref(),
            Some("Turn 1 report")
        );

        h.notify(
            "turn/started",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c2", "items": [], "status": "inProgress"}
            }),
        )
        .await;
        h.finish_child_turn("turn-c2", "completed", json!([])).await;
        let turn2 = h.subagent_updates(CHILD);
        assert_eq!(turn2.len(), 2, "{turn2:?}");
        assert_eq!(turn2[0].state, SubagentState::Running);
        assert_eq!(turn2[1].state, SubagentState::Completed);
        assert_eq!(turn2[1].message, None);
    }

    #[tokio::test]
    async fn sub_agent_activity_completed_uses_fallback_and_primary_agent_message_upgrades() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-1", "completed", ROOT, "Fallback from sendMessage")
            .await;
        let _ = h.drain();
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "subAgentActivity",
                    "id": "subagent-completed-turn-c1",
                    "kind": "completed",
                    "agentThreadId": CHILD,
                    "agentPath": "/root/worker"
                }
            }),
        )
        .await;
        h.assert_single_child_update(SubagentState::Completed, Some("Fallback from sendMessage"));

        h.finish_child_turn(
            "turn-c1",
            "completed",
            json!([{"type": "agentMessage", "id": "msg-final", "text": "Primary final answer"}]),
        )
        .await;
        h.assert_single_child_update(SubagentState::Completed, Some("Primary final answer"));
    }

    #[tokio::test]
    async fn grandchild_agents_states_do_not_leak_into_parent_subagent_summary() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "subAgentActivity",
                    "id": "spawn-grand",
                    "kind": "started",
                    "agentThreadId": GRAND,
                    "agentPath": "/root/worker/grand"
                }
            }),
        )
        .await;
        let _ = h.drain();
        h.finish_child_turn(
            "turn-c1",
            "completed",
            json!([
                {
                    "type": "collabAgentToolCall",
                    "id": "wait-grand",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [GRAND],
                    "agentsStates": {
                        GRAND: {"status": "completed", "message": "Grandchild report"}
                    }
                }
            ]),
        )
        .await;
        h.assert_single_child_update(SubagentState::Completed, None);
    }

    #[tokio::test]
    async fn command_execution_combines_envelope_started_and_completed_timestamps() {
        let mut h = Harness::new();
        h.notify(
            "item/started",
            json!({
                "threadId": ROOT,
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-1",
                    "command": "echo ok",
                    "commandActions": [],
                    "status": "inProgress",
                    "startedAtMs": 1_700_000_000_000_i64
                }
            }),
        )
        .await;
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-1",
                "completedAtMs": 1_700_000_001_250_i64,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-1",
                    "command": "echo ok",
                    "commandActions": [],
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "ok\n",
                    "durationMs": null,
                    "startedAtMs": null,
                    "completedAtMs": 1_700_000_001_250_i64
                }
            }),
        )
        .await;
        let events = h.drain();
        let output = events
            .into_iter()
            .find_map(|event| match event {
                BackendEvent::ItemCompleted(BackendItem::Root(KnownItem::ToolResult {
                    output,
                    ..
                })) => Some(output),
                _ => None,
            })
            .expect("tool result emitted");
        assert_eq!(output["structured_content"]["wall_time_seconds"], 1.3);
    }

    #[tokio::test]
    async fn mcp_startup_status_notifications_with_and_without_duration_ms_are_accepted() {
        let mut h = Harness::new();
        h.notify(
            "mcpServer/startupStatus/updated",
            json!({
                "name": "legacy_srv",
                "status": "ready"
            }),
        )
        .await;
        h.notify(
            "mcpServer/startupStatus/updated",
            json!({
                "threadId": ROOT,
                "name": "v3_srv",
                "environmentId": "local",
                "status": "failed",
                "durationMs": 482,
                "error": "timed out",
                "failureReason": "reauthenticationRequired"
            }),
        )
        .await;
        h.notify(
            "mcpServer/startupStatus/updated",
            json!({
                "threadId": null,
                "name": "starting_srv",
                "status": "starting",
                "durationMs": null
            }),
        )
        .await;
        assert!(h.drain().is_empty());
    }

    #[tokio::test]
    async fn failed_turn_does_not_reuse_prior_send_message_as_summary() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-1", "completed", ROOT, "Intermediate update")
            .await;
        h.finish_child_turn("turn-c1", "failed", json!([])).await;
        h.assert_single_child_update(SubagentState::Failed, None);
    }

    #[tokio::test]
    async fn parent_send_message_survives_mid_turn_approval_wait_and_peer_send_does_not_override_agents_states()
     {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-parent", "completed", ROOT, "Report sent to parent")
            .await;
        let approval_req = json!({
            "id": 99,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": CHILD,
                "turnId": "turn-c1",
                "itemId": "exec-wait",
                "command": "echo hi",
                "commandActions": []
            }
        })
        .to_string()
        .into_bytes();
        assert!(h.translator.frame(&approval_req).await);
        h.notify(
            "serverRequest/resolved",
            json!({"threadId": CHILD, "requestId": 99}),
        )
        .await;
        let _ = h.drain();
        h.finish_child_turn("turn-c1", "completed", json!([])).await;
        h.assert_single_child_update(SubagentState::Completed, Some("Report sent to parent"));

        let mut h2 = Harness::new();
        h2.spawn_child(CHILD, "/root/worker").await;
        h2.send_message_item(
            "send-peer",
            "completed",
            "thr-peer",
            "Asking peer for status",
        )
        .await;
        let _ = h2.drain();
        h2.finish_child_turn("turn-c1", "completed", json!([]))
            .await;
        h2.assert_single_child_update(SubagentState::Completed, None);
        h2.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "wait-after-peer",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Authoritative completion summary"}
                    }
                }
            }),
        )
        .await;
        h2.assert_single_child_update(
            SubagentState::Completed,
            Some("Authoritative completion summary"),
        );
    }

    #[tokio::test]
    async fn authoritative_completion_snapshot_promotes_earlier_activity_fallback() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.send_message_item("send-early", "completed", ROOT, "Early progress note")
            .await;
        let _ = h.drain();
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "subAgentActivity",
                    "id": "activity-done-1",
                    "kind": "completed",
                    "agentThreadId": CHILD,
                    "agentPath": "/root/worker"
                }
            }),
        )
        .await;
        h.assert_single_child_update(SubagentState::Completed, Some("Early progress note"));

        h.finish_child_turn(
            "turn-c1",
            "completed",
            json!([
                {
                    "type": "collabAgentToolCall",
                    "id": "wait-final",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Authoritative turn snapshot"}
                    }
                }
            ]),
        )
        .await;
        h.assert_single_child_update(
            SubagentState::Completed,
            Some("Authoritative turn snapshot"),
        );

        let mut h2 = Harness::new();
        h2.spawn_child(CHILD, "/root/worker").await;
        h2.send_message_item(
            "send-early-2",
            "completed",
            ROOT,
            "Speculative activity text",
        )
        .await;
        let _ = h2.drain();
        h2.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "subAgentActivity",
                    "id": "activity-done-2",
                    "kind": "completed",
                    "agentThreadId": CHILD,
                    "agentPath": "/root/worker"
                }
            }),
        )
        .await;
        h2.assert_single_child_update(SubagentState::Completed, Some("Speculative activity text"));
        h2.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "wait-parent-promote",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Parent wait snapshot"}
                    }
                }
            }),
        )
        .await;
        h2.assert_single_child_update(SubagentState::Completed, Some("Parent wait snapshot"));
    }

    #[tokio::test]
    async fn multi_turn_isolation_blocks_stale_turn_items_spoofed_sender_and_old_parent_snapshot() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.spawn_child("thr-sibling", "/root/sibling").await;

        h.send_message_item("send-t1", "completed", ROOT, "Turn 1 report")
            .await;
        h.finish_child_turn("turn-c1", "completed", json!([])).await;
        let t1 = h.subagent_updates(CHILD);
        assert_eq!(t1.last().unwrap().message.as_deref(), Some("Turn 1 report"));
        assert!(
            h.translator.agents[CHILD].turn_send_to_parent.is_none(),
            "turn/completed must clear per-turn fallback cache"
        );

        h.notify(
            "turn/started",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c2", "items": [], "status": "inProgress"}
            }),
        )
        .await;
        let _ = h.drain();

        // Delayed Turn 1 parent snapshot while Turn 2 is running must not flip Turn 2 or leak.
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "stale-wait-t1",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Stale turn 1 snapshot"}
                    }
                }
            }),
        )
        .await;
        // Delayed Turn 1 item notification on CHILD with old turnId must be rejected.
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "late-send-t1",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Late turn 1 sendMessage",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        // Spoofed senderThreadId on sibling thread must not mutate CHILD.
        h.notify(
            "item/completed",
            json!({
                "threadId": "thr-sibling",
                "turnId": "turn-c2",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "spoofed-send",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Spoofed summary from sibling",
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Spoofed state from sibling"}
                    }
                }
            }),
        )
        .await;
        assert!(h.subagent_updates(CHILD).is_empty());

        h.finish_child_turn("turn-c2", "failed", json!([])).await;
        h.assert_single_child_update(SubagentState::Failed, None);

        // Even a late parent completed snapshot after Turn 2 failed must not overwrite Failed.
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-root",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "post-fail-stale-wait",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": ROOT,
                    "receiverThreadIds": [CHILD],
                    "agentsStates": {
                        CHILD: {"status": "completed", "message": "Stale completed after fail"}
                    }
                }
            }),
        )
        .await;
        assert!(h.subagent_updates(CHILD).is_empty());
    }

    #[tokio::test]
    async fn thread_closed_cleans_up_agent_tracking_and_child_tools() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/started",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "commandExecution",
                    "id": "exec-open",
                    "command": "sleep 10",
                    "commandActions": [],
                    "status": "inProgress"
                }
            }),
        )
        .await;
        assert!(h.translator.agents.contains_key(CHILD));
        assert!(
            h.translator
                .child_tools
                .keys()
                .any(|id| id.belongs_to(CHILD))
        );
        let _ = h.drain();

        h.notify("thread/closed", json!({"threadId": CHILD})).await;
        assert!(!h.translator.agents.contains_key(CHILD));
        assert!(
            !h.translator
                .child_tools
                .keys()
                .any(|id| id.belongs_to(CHILD))
        );
        h.assert_single_child_update(SubagentState::Interrupted, None);
    }

    #[tokio::test]
    async fn out_of_range_and_negative_telemetry_timestamps_preserve_command_result_and_mcp_status()
    {
        let mut h = Harness::new();
        h.notify(
            "item/started",
            json!({
                "threadId": ROOT,
                "turnId": "turn-1",
                "startedAtMs": 9_223_372_036_854_775_808_u64,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-overflow",
                    "command": "echo resilient",
                    "commandActions": [],
                    "status": "inProgress",
                    "startedAtMs": 9_223_372_036_854_775_808_u64
                }
            }),
        )
        .await;
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-1",
                "startedAtMs": 9_223_372_036_854_775_808_u64,
                "completedAtMs": -10,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-overflow",
                    "command": "echo resilient",
                    "commandActions": [],
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "resilient output\n",
                    "durationMs": -5,
                    "startedAtMs": 9_223_372_036_854_775_808_u64,
                    "completedAtMs": -10
                }
            }),
        )
        .await;
        let events = h.drain();
        let output = events
            .into_iter()
            .find_map(|event| match event {
                BackendEvent::ItemCompleted(BackendItem::Root(KnownItem::ToolResult {
                    output,
                    is_error,
                    ..
                })) => {
                    assert!(!is_error);
                    Some(output)
                }
                _ => None,
            })
            .expect("command result must not be dropped by out-of-range telemetry");
        assert!(
            output["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("resilient output"),
            "{output}"
        );
        assert!(
            output["structured_content"]
                .get("wall_time_seconds")
                .is_none(),
            "invalid timestamps should degrade to absent wall_time_seconds: {output}"
        );

        let parsed_mcp: crate::codex::wire::McpStartupStatusNotification =
            serde_json::from_value(json!({
                "threadId": ROOT,
                "name": "neg_duration_srv",
                "status": "ready",
                "durationMs": -5
            }))
            .expect("negative durationMs must degrade to None");
        assert_eq!(parsed_mcp.name, "neg_duration_srv");
        assert_eq!(parsed_mcp.duration_ms, None);

        h.notify(
            "mcpServer/startupStatus/updated",
            json!({
                "threadId": ROOT,
                "name": "neg_duration_srv",
                "status": "ready",
                "durationMs": -5
            }),
        )
        .await;
        assert!(h.drain().is_empty());
    }

    #[tokio::test]
    async fn resumed_item_started_preserves_initial_text_and_reasoning_before_deltas() {
        let mut h = Harness::new();
        h.notify(
            "item/started",
            json!({
                "threadId": ROOT,
                "turnId": "turn-resume",
                "item": {
                    "type": "agentMessage",
                    "id": "msg-1",
                    "text": "Recovered prefix "
                }
            }),
        )
        .await;
        h.notify(
            "item/agentMessage/delta",
            json!({
                "threadId": ROOT,
                "turnId": "turn-resume",
                "itemId": "msg-1",
                "delta": "and tail"
            }),
        )
        .await;
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-resume",
                "item": {
                    "type": "agentMessage",
                    "id": "msg-1",
                    "text": "Recovered prefix and tail"
                }
            }),
        )
        .await;
        h.notify(
            "item/started",
            json!({
                "threadId": ROOT,
                "turnId": "turn-resume",
                "item": {
                    "type": "reasoning",
                    "id": "rsn-1",
                    "summary": ["Step 1"],
                    "content": []
                }
            }),
        )
        .await;
        h.notify(
            "item/reasoning/summaryTextDelta",
            json!({
                "threadId": ROOT,
                "turnId": "turn-resume",
                "itemId": "rsn-1",
                "delta": " -> Step 2"
            }),
        )
        .await;
        h.notify(
            "item/completed",
            json!({
                "threadId": ROOT,
                "turnId": "turn-resume",
                "item": {
                    "type": "reasoning",
                    "id": "rsn-1",
                    "summary": ["Step 1 -> Step 2"],
                    "content": []
                }
            }),
        )
        .await;
        let events = h.drain();
        let msg_deltas: String = events
            .iter()
            .filter_map(|event| match event {
                BackendEvent::ItemDelta { item_id, delta, .. } if item_id.0 == "msg-1" => {
                    Some(delta.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(msg_deltas, "Recovered prefix and tail");
        let rsn_deltas: String = events
            .iter()
            .filter_map(|event| match event {
                BackendEvent::ItemDelta { item_id, delta, .. } if item_id.0 == "rsn-1" => {
                    Some(delta.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(rsn_deltas, "Step 1 -> Step 2");
    }

    #[tokio::test]
    async fn approval_requests_forward_reason_and_handle_second_escalation_on_same_item_id() {
        let mut h = Harness::new();
        let first_req = json!({
            "id": 10,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": ROOT,
                "turnId": "turn-1",
                "itemId": "cmd-retry",
                "command": "curl https://example.com"
            }
        });
        assert!(h.translator.frame(first_req.to_string().as_bytes()).await);

        let second_req = json!({
            "id": 11,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": ROOT,
                "turnId": "turn-1",
                "itemId": "cmd-retry",
                "command": "curl https://example.com",
                "reason": "Sandbox blocked network; approve unsandboxed retry?"
            }
        });
        assert!(h.translator.frame(second_req.to_string().as_bytes()).await);

        let perm_req = json!({
            "id": 12,
            "method": "item/permissions/requestApproval",
            "params": {
                "threadId": ROOT,
                "turnId": "turn-1",
                "itemId": "perm-1",
                "reason": "Needs network access to fetch package index",
                "permissions": { "network": { "enabled": true } }
            }
        });
        assert!(h.translator.frame(perm_req.to_string().as_bytes()).await);

        let approvals: Vec<(String, Option<String>)> = h
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                BackendEvent::Approval {
                    id,
                    request: tiechui_protocol::ApprovalRequest::Permission { reason, .. },
                } => Some((id, reason)),
                _ => None,
            })
            .collect();
        assert_eq!(approvals.len(), 3);
        assert_ne!(approvals[0].0, approvals[1].0);
        assert_eq!(approvals[0].1, None);
        assert_eq!(
            approvals[1].1.as_deref(),
            Some("Sandbox blocked network; approve unsandboxed retry?")
        );
        assert_eq!(
            approvals[2].1.as_deref(),
            Some("Needs network access to fetch package index")
        );
    }
}
