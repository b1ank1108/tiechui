use std::sync::atomic::Ordering;

use tiechui_protocol::{ItemId, SubagentState};

use super::super::items::{self, Pending};
use super::super::wire::{Block, Incoming, Message};
use super::Translator;
use crate::agents;
use crate::backend::{BackendEvent, BackendItem, ChildOf, ScopedKnownItem, SubagentUpdate};

pub struct Agent {
    parent_call_id: ItemId,
    name: Option<String>,
    state: SubagentState,
    message: Option<String>,
}

impl Agent {
    fn live(&self) -> bool {
        is_live(self.state)
    }
}

fn is_live(state: SubagentState) -> bool {
    matches!(state, SubagentState::Running | SubagentState::Waiting)
}

pub struct ChildCall {
    agent: String,
    native_tool_name: String,
    open: bool,
    todo_input: Option<serde_json::Value>,
}

fn ended(status: &str) -> SubagentState {
    match status {
        "completed" => SubagentState::Completed,
        "failed" => SubagentState::Failed,
        _ => SubagentState::Interrupted,
    }
}

impl Translator {
    pub(super) async fn background_tasks_changed(&mut self, incoming: Incoming) -> bool {
        let Some(tasks) = incoming.tasks else {
            return true;
        };
        let ids = tasks.into_iter().map(|task| task.task_id).collect();
        let previous = std::mem::replace(&mut *self.shared.background_tasks(), ids);
        if !previous.is_empty() {
            self.note_outside_turn_output();
            return self.maybe_idle().await;
        }
        true
    }

    pub(super) async fn task(&mut self, incoming: Incoming) -> bool {
        let Some(agent) = incoming.task_id else {
            return true;
        };
        match incoming.subtype.as_deref() {
            Some("task_started") if incoming.task_type.as_deref() == Some("local_agent") => {
                let Some(call) = incoming.tool_use_id else {
                    return true;
                };
                let name = incoming
                    .subagent_type
                    .or(incoming.description)
                    .filter(|name| !name.is_empty());
                self.register(&agent, &call, name).await
            }
            Some("task_started") if incoming.is_backgrounded => {
                self.shared.background_tasks().insert(agent);
                true
            }
            Some("task_notification") => {
                if self.shared.background_tasks().remove(&agent)
                    && !self.agents.contains_key(&agent)
                {
                    self.note_outside_turn_output();
                    return self.maybe_idle().await;
                }
                let state = ended(incoming.status.as_deref().unwrap_or_default());
                let summary = incoming.summary.filter(|summary| !summary.is_empty());
                self.set_state(&agent, state, summary).await
            }
            _ => true,
        }
    }

    fn spawning_call_id(&self, call: &str) -> ItemId {
        match self.child_calls.get(call) {
            Some(spawner) => agents::scoped(&spawner.agent, call).into_item_id(),
            None => ItemId(call.to_owned()),
        }
    }

    async fn register(&mut self, agent: &str, call: &str, name: Option<String>) -> bool {
        if self.agents.contains_key(agent) {
            return true;
        }
        let parent_call_id = self.spawning_call_id(call);
        self.agents.insert(
            agent.to_owned(),
            Agent {
                parent_call_id: parent_call_id.clone(),
                name: name.clone(),
                state: SubagentState::Running,
                message: None,
            },
        );
        self.count_live_agents();
        self.note_outside_turn_output();
        self.out
            .emit_after_flush(BackendEvent::Subagent(SubagentUpdate {
                agent_id: agent.to_owned(),
                parent_call_id,
                name,
                state: SubagentState::Running,
                message: None,
            }))
            .await
    }

    async fn set_state(
        &mut self,
        agent: &str,
        state: SubagentState,
        message: Option<String>,
    ) -> bool {
        let Some(current) = self.agents.get(agent) else {
            return true;
        };
        let ending = !is_live(state);
        let message = message.filter(|_| ending);
        if current.state == state && current.message == message {
            return true;
        }
        if ending && current.live() && !self.end_agent(agent).await {
            return false;
        }
        let Some(update) = self.record_state(agent, state, message) else {
            return true;
        };
        self.note_outside_turn_output();
        self.out
            .emit_after_flush(BackendEvent::Subagent(update))
            .await
            && self.maybe_idle().await
    }

    async fn end_agent(&mut self, agent: &str) -> bool {
        self.withdraw_approvals_where(|pending| pending.subagent_id.as_deref() == Some(agent))
            .await
            && self.fail_and_forget_child_calls(agent).await
    }

    fn record_state(
        &mut self,
        agent: &str,
        state: SubagentState,
        message: Option<String>,
    ) -> Option<SubagentUpdate> {
        let current = self.agents.get_mut(agent)?;
        current.state = state;
        current.message = message;
        let update = SubagentUpdate {
            agent_id: agent.to_owned(),
            parent_call_id: current.parent_call_id.clone(),
            name: current.name.clone(),
            state,
            message: current.message.clone(),
        };
        self.count_live_agents();
        Some(update)
    }

    fn count_live_agents(&self) {
        let live = self.agents.values().filter(|agent| agent.live()).count();
        self.shared.live_agents.store(live, Ordering::SeqCst);
    }

    pub(super) async fn interrupt_agents(&mut self) -> bool {
        let mut live: Vec<String> = self
            .agents
            .iter()
            .filter(|(_, agent)| agent.live())
            .map(|(id, _)| id.clone())
            .collect();
        live.sort();
        for agent in live {
            if !self
                .set_state(&agent, SubagentState::Interrupted, None)
                .await
            {
                return false;
            }
        }
        true
    }

    /// Sub-agents stream nothing: their `assistant` frames carry complete blocks, their `user`
    /// frames the tool results (and the prompt, which is no step).
    pub(super) async fn child_frame(&mut self, incoming: Incoming) -> bool {
        let (Some(call), Some(agent), Some(message)) = (
            incoming.parent_tool_use_id,
            incoming.agent_id,
            incoming.message,
        ) else {
            return true;
        };
        if !self.register(&agent, &call, None).await {
            return false;
        }
        if incoming.kind == "assistant" {
            self.child_assistant(&agent, &message).await
        } else {
            self.child_results(&agent, &message).await
        }
    }

    async fn child_assistant(&mut self, agent: &str, message: &Message) -> bool {
        let msg = message.id.clone().unwrap_or_default();
        for block in message.blocks() {
            let sent = match block.kind.as_str() {
                "text" | "thinking" => self.child_text(agent, &msg, &block).await,
                "tool_use" => {
                    self.announce_child_once(agent, &block.id, &block.name, &block.input)
                        .await
                }
                _ => true,
            };
            if !sent {
                return false;
            }
        }
        true
    }

    async fn child_text(&mut self, agent: &str, msg: &str, block: &Block) -> bool {
        let thinking = block.kind == "thinking";
        let text = if thinking {
            &block.thinking
        } else {
            &block.text
        };
        if text.is_empty() {
            return true;
        }
        let index = self
            .next_child_block_index
            .entry(agents::scoped(agent, msg))
            .or_default();
        let id = agents::scoped(agent, &format!("{msg}:{index}"));
        *index += 1;
        let item = if thinking {
            ScopedKnownItem::Thinking {
                id,
                text: text.clone(),
            }
        } else {
            ScopedKnownItem::AssistantMessage {
                id,
                text: text.clone(),
            }
        };
        self.child_event(agent, item).await
    }

    pub(super) async fn announce_child_once(
        &mut self,
        agent: &str,
        call: &str,
        tool: &str,
        input: &serde_json::Value,
    ) -> bool {
        if self.child_calls.contains_key(call) || !self.agents.contains_key(agent) {
            return true;
        }
        let (name, arguments) = items::native_tool_call(tool, input);
        self.child_calls.insert(
            call.to_owned(),
            ChildCall {
                agent: agent.to_owned(),
                native_tool_name: name.clone(),
                open: true,
                todo_input: (tool == "TodoWrite").then(|| input.clone()),
            },
        );
        let call = ScopedKnownItem::ToolCall {
            id: agents::scoped(agent, call),
            name,
            arguments,
        };
        self.child_event(agent, call).await
    }

    async fn child_results(&mut self, agent: &str, message: &Message) -> bool {
        for block in message.blocks() {
            if block.kind != "tool_result" {
                continue;
            }
            let (name, todo_input) = match self.child_calls.get_mut(&block.tool_use_id) {
                Some(call) if call.open && call.agent == agent => {
                    call.open = false;
                    (call.native_tool_name.clone(), call.todo_input.take())
                }
                _ => continue,
            };
            let output = items::tool_result(&name, &block.content, block.is_error);
            if !self
                .child_result(agent, &block.tool_use_id, output, block.is_error)
                .await
            {
                return false;
            }
            if !block.is_error
                && let Some(input) = todo_input
                && !self.publish_todos(&input, Some(agent)).await
            {
                return false;
            }
        }
        true
    }

    async fn child_result(
        &mut self,
        agent: &str,
        call: &str,
        output: serde_json::Value,
        is_error: bool,
    ) -> bool {
        let result = ScopedKnownItem::ToolResult {
            id: agents::scoped(agent, &format!("{call}:result")),
            call_id: agents::scoped(agent, call),
            output,
            is_error,
        };
        self.child_event(agent, result).await
    }

    async fn fail_and_forget_child_calls(&mut self, agent: &str) -> bool {
        let mut open: Vec<String> = self
            .child_calls
            .iter()
            .filter(|(_, call)| call.agent == agent && call.open)
            .map(|(id, _)| id.clone())
            .collect();
        open.sort();
        for call in open {
            if !self
                .child_result(agent, &call, items::unfinished_result(), true)
                .await
            {
                return false;
            }
        }
        self.child_calls.retain(|_, call| call.agent != agent);
        self.next_child_block_index
            .retain(|id, _| !id.belongs_to(agent));
        true
    }

    async fn child_event(&mut self, agent: &str, item: ScopedKnownItem) -> bool {
        let Some(spawned) = self.agents.get(agent) else {
            return true;
        };
        let child_of = ChildOf {
            parent_call_id: spawned.parent_call_id.clone(),
            agent_id: agent.to_owned(),
        };
        self.note_outside_turn_output();
        self.out
            .emit_after_flush(BackendEvent::ItemCompleted(BackendItem::child(
                child_of, item,
            )))
            .await
    }

    pub(super) async fn agent_waits(&mut self, agent: &str) -> bool {
        match self.agents.get(agent) {
            Some(current) if current.state == SubagentState::Running => {
                self.set_state(agent, SubagentState::Waiting, None).await
            }
            _ => true,
        }
    }

    pub(super) async fn approval_settled(&mut self, agent: &str) -> bool {
        let waiting = self
            .agents
            .get(agent)
            .is_some_and(|current| current.state == SubagentState::Waiting);
        let open = self
            .shared
            .approvals()
            .values()
            .any(|pending: &Pending| pending.subagent_id.as_deref() == Some(agent));
        if waiting && !open {
            return self.set_state(agent, SubagentState::Running, None).await;
        }
        self.maybe_idle().await
    }

    pub(super) fn note_outside_turn_output(&mut self) {
        if !self.shared.turn_active() {
            self.outside_turn_output_seen = true;
        }
    }

    pub(super) async fn maybe_idle(&mut self) -> bool {
        let busy = self.shared.turn_active() || self.shared.has_background_work();
        if !self.outside_turn_output_seen || busy {
            return true;
        }
        self.outside_turn_output_seen = false;
        self.shared.interrupt_sent.store(false, Ordering::SeqCst);
        self.out.emit_after_flush(BackendEvent::Idle).await
    }
}
