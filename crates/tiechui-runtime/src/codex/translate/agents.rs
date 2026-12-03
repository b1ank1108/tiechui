//! Codex's own sub-agents: their threads, spawn calls and lifecycle. The spawn stays a root tool
//! call; what a sub-agent produces is reported as items that name the spawn call, and its
//! lifecycle as `Subagent` updates. A sub-agent's turn never ends the root turn.

use serde_json::{Value, json};
use tiechui_protocol::{ItemId, SubagentState};

use super::{
    ChildTool, ItemTiming, ToolStub, Translator, TurnBody, debug, items, tool_dones, tool_starts,
};
use crate::agents::{self, ScopedItemId};
use crate::backend::{BackendEvent, BackendItem, ChildOf, ScopedKnownItem, SubagentUpdate};

pub struct Agent {
    parent_thread_id: String,
    parent_call_id: ItemId,
    name: Option<String>,
    state: SubagentState,
    message: Option<String>,
    message_from_fallback: bool,
    turn_send_to_parent: Option<String>,
    turn_send_any: Option<String>,
    turn_state_message: Option<String>,
}

impl Agent {
    fn running(&self) -> bool {
        matches!(self.state, SubagentState::Running | SubagentState::Waiting)
    }

    fn clear_turn_fallbacks(&mut self) {
        self.turn_send_to_parent = None;
        self.turn_send_any = None;
        self.turn_state_message = None;
    }

    fn record_send_message(&mut self, item: &Value, text: String) {
        if targets_thread(item, &self.parent_thread_id) {
            self.turn_send_to_parent = Some(text.clone());
        }
        self.turn_send_any = Some(text);
    }

    fn turn_fallback_message(&self) -> Option<String> {
        self.turn_send_to_parent
            .clone()
            .or_else(|| self.turn_send_any.clone())
            .or_else(|| self.turn_state_message.clone())
    }

    fn takes_message(&self, message: &Option<String>, from_fallback: bool) -> bool {
        message.is_some()
            && *message != self.message
            && (self.running()
                || self.message.is_none()
                || (!from_fallback && self.message_from_fallback))
    }

    fn transition(
        &mut self,
        state: SubagentState,
        message: Option<String>,
        from_fallback: bool,
    ) -> bool {
        let new_message = self.takes_message(&message, from_fallback);
        if self.state == state && !new_message {
            return false;
        }
        let restarting = !self.running() && state == SubagentState::Running;
        self.state = state;
        if state == SubagentState::Running {
            self.message = None;
            self.message_from_fallback = false;
            if restarting {
                self.clear_turn_fallbacks();
            }
        } else if new_message {
            self.message = message;
            self.message_from_fallback = from_fallback;
        }
        true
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

fn turn_send_message(
    items: &[Value],
    thread: &str,
    parent: &str,
) -> (Option<String>, Option<String>) {
    let mut to_parent = None;
    let mut any = None;
    for item in items.iter().rev() {
        let Some(text) = completed_send_message(item, thread) else {
            continue;
        };
        if any.is_none() {
            any = Some(text.clone());
        }
        if targets_thread(item, parent) {
            to_parent = Some(text);
            break;
        }
    }
    (to_parent, any)
}

fn turn_agent_state_message(items: &[Value], thread: &str) -> Option<String> {
    items
        .iter()
        .rev()
        .filter(|item| item["type"] == "collabAgentToolCall")
        .find_map(|item| {
            item["agentsStates"]
                .get(thread)
                .and_then(|state| non_empty_str(&state["message"]))
        })
}

fn resolve_turn_summary(
    agent: &Agent,
    thread: &str,
    state: SubagentState,
    items: &[Value],
) -> (Option<String>, bool) {
    if let Some(message) = turn_agent_message(items) {
        return (Some(message), false);
    }
    if state == SubagentState::Completed {
        let (to_parent, any) = turn_send_message(items, thread, &agent.parent_thread_id);
        if let Some(message) = to_parent
            .or_else(|| agent.turn_send_to_parent.clone())
            .or(any)
            .or_else(|| agent.turn_send_any.clone())
        {
            return (Some(message), true);
        }
    }
    let from_state =
        turn_agent_state_message(items, thread).or_else(|| agent.turn_state_message.clone());
    (from_state, true)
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
        ok && self.collab_effects(thread, item).await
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

    pub(super) async fn sub_agent_activity(&mut self, sender: &str, item: &Value) -> bool {
        let (Some(id), Some(agent)) = (item["id"].as_str(), item["agentThreadId"].as_str()) else {
            return true;
        };
        let path = item["agentPath"].as_str().unwrap_or_default();
        match item["kind"].as_str().unwrap_or_default() {
            "started" => {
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
            "completed" => {
                let fallback = self
                    .agents
                    .get(agent)
                    .and_then(Agent::turn_fallback_message);
                self.set_state(agent, SubagentState::Completed, fallback, true)
                    .await
            }
            "interrupted" => {
                self.set_state(agent, SubagentState::Interrupted, None, false)
                    .await
            }
            _ => {
                self.set_state(agent, SubagentState::Running, None, false)
                    .await
            }
        }
    }

    pub(super) async fn collab_effects(&mut self, thread: &str, item: &Value) -> bool {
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
        self.record_collab_send_message(thread, item);
        self.apply_agents_states(item).await
    }

    async fn apply_agents_states(&mut self, item: &Value) -> bool {
        for (agent_id, state) in item["agentsStates"].as_object().into_iter().flatten() {
            let message = non_empty_str(&state["message"]);
            if let Some(text) = &message
                && let Some(agent) = self.agents.get_mut(agent_id)
            {
                agent.turn_state_message = Some(text.clone());
            }
            let Some(next) = state["status"].as_str().and_then(state_of) else {
                continue;
            };
            if !self.set_state(agent_id, next, message, true).await {
                return false;
            }
        }
        true
    }

    fn record_collab_send_message(&mut self, thread: &str, item: &Value) {
        let sender = item["senderThreadId"].as_str().unwrap_or(thread);
        if let Some(text) = completed_send_message(item, sender)
            && let Some(agent) = self.agents.get_mut(sender)
        {
            agent.record_send_message(item, text);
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
                message_from_fallback: false,
                turn_send_to_parent: None,
                turn_send_any: None,
                turn_state_message: None,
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

    async fn set_state(
        &mut self,
        thread: &str,
        state: SubagentState,
        message: Option<String>,
        from_fallback: bool,
    ) -> bool {
        let Some(agent) = self.agents.get_mut(thread) else {
            return true;
        };
        if !agent.transition(state, message, from_fallback) {
            return true;
        }
        let update = SubagentUpdate {
            agent_id: thread.to_owned(),
            parent_call_id: agent.parent_call_id.clone(),
            name: agent.name.clone(),
            state,
            message: agent.message.clone(),
        };
        self.note_derived();
        self.out
            .emit_after_flush(BackendEvent::Subagent(update))
            .await
            && self.maybe_idle().await
    }

    pub(super) async fn agent_turn_started(&mut self, thread: &str) -> bool {
        if let Some(agent) = self.agents.get_mut(thread) {
            agent.clear_turn_fallbacks();
        }
        self.set_state(thread, SubagentState::Running, None, false)
            .await
    }

    pub(super) async fn agent_turn_completed(&mut self, thread: &str, turn: TurnBody) -> bool {
        let Some(agent) = self.agents.get(thread) else {
            debug(&format!("dropped a turn/completed of thread {thread}"));
            return true;
        };
        let state = state_of(&turn.status).unwrap_or(SubagentState::Completed);
        let (message, from_fallback) = resolve_turn_summary(agent, thread, state, &turn.items);
        if !self.withdraw_approvals_of(Some(thread)).await {
            return false;
        }
        self.child_tools.retain(|id, _| !id.belongs_to(thread));
        self.set_state(thread, state, message, from_fallback).await
    }

    pub(super) async fn agent_waits(&mut self, thread: &str) -> bool {
        match self.agents.get(thread) {
            Some(agent) if agent.state == SubagentState::Running => {
                self.set_state(thread, SubagentState::Waiting, None, false)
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
                .set_state(thread, SubagentState::Running, None, false)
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
#[allow(clippy::unwrap_used)]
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
    }

    #[tokio::test]
    async fn legacy_subagent_with_agent_message_keeps_agent_message_as_primary() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-1",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Progress note via sendMessage",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {
                    "id": "turn-c1",
                    "status": "completed",
                    "items": [
                        {"type": "agentMessage", "id": "msg-1", "text": "Primary agentMessage"}
                    ]
                }
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(updates[0].message.as_deref(), Some("Primary agentMessage"));
    }

    #[tokio::test]
    async fn v3_subagent_without_agent_message_falls_back_to_send_message_preferring_parent() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-parent",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Report for parent",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-peer",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": ["thr-peer"],
                    "prompt": "Note to peer",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-failed",
                    "tool": "sendMessage",
                    "status": "failed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Failed send must be ignored",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c1", "status": "completed", "items": []}
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(updates[0].message.as_deref(), Some("Report for parent"));
    }

    #[tokio::test]
    async fn v3_subagent_extracts_send_message_from_turn_completed_items() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {
                    "id": "turn-c1",
                    "status": "completed",
                    "items": [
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
                    ]
                }
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(
            updates[0].message.as_deref(),
            Some("Final report inside turn items")
        );
    }

    #[tokio::test]
    async fn v3_subagent_falls_back_to_agents_states_without_agent_message_or_send_message() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {
                    "id": "turn-c1",
                    "status": "completed",
                    "items": [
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
                    ]
                }
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(
            updates[0].message.as_deref(),
            Some("Summary from agentsStates")
        );
    }

    #[tokio::test]
    async fn v3_subagent_uses_non_terminal_agents_states_recorded_before_turn_completed() {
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
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c1", "status": "completed", "items": []}
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(updates[0].message.as_deref(), Some("Interim state message"));
    }

    #[tokio::test]
    async fn multi_turn_subagent_clears_previous_turn_send_message_on_new_turn() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-1",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Turn 1 report",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c1", "status": "completed", "items": []}
            }),
        )
        .await;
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
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c2", "status": "completed", "items": []}
            }),
        )
        .await;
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
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-1",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Fallback from sendMessage",
                    "agentsStates": {}
                }
            }),
        )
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
        let first = h.subagent_updates(CHILD);
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(
            first[0].message.as_deref(),
            Some("Fallback from sendMessage")
        );

        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {
                    "id": "turn-c1",
                    "status": "completed",
                    "items": [
                        {"type": "agentMessage", "id": "msg-final", "text": "Primary final answer"}
                    ]
                }
            }),
        )
        .await;
        let upgraded = h.subagent_updates(CHILD);
        assert_eq!(upgraded.len(), 1, "{upgraded:?}");
        assert_eq!(upgraded[0].message.as_deref(), Some("Primary final answer"));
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
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {
                    "id": "turn-c1",
                    "status": "completed",
                    "items": [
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
                    ]
                }
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(updates[0].message, None);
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
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-1",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [ROOT],
                    "prompt": "Intermediate update",
                    "agentsStates": {}
                }
            }),
        )
        .await;
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c1", "status": "failed", "items": []}
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Failed);
        assert_eq!(updates[0].message, None);
    }

    #[tokio::test]
    async fn send_message_fallback_survives_mid_turn_approval_wait_and_falls_back_to_any_target() {
        let mut h = Harness::new();
        h.spawn_child(CHILD, "/root/worker").await;
        h.notify(
            "item/completed",
            json!({
                "threadId": CHILD,
                "turnId": "turn-c1",
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "send-peer",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": ["thr-other"],
                    "prompt": "Report sent to peer",
                    "agentsStates": {}
                }
            }),
        )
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
        h.notify(
            "turn/completed",
            json!({
                "threadId": CHILD,
                "turn": {"id": "turn-c1", "status": "completed", "items": []}
            }),
        )
        .await;
        let updates = h.subagent_updates(CHILD);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].state, SubagentState::Completed);
        assert_eq!(updates[0].message.as_deref(), Some("Report sent to peer"));
    }
}
