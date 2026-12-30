//! Turns what `codex app-server` sends into `BackendEvent`s: the root thread's turns, items and
//! usage, and the server's requests for approval. Frames of sub-agent threads never start or end
//! a root turn; `agents` maps them to sub-agent items, status updates and approvals.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalDecision, ApprovalRequest, ItemId, KnownItem, PlanSource, RuntimeOptions, TurnStatus,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{debug, goal, items};
mod agents;
pub(super) mod limits;
use agents::Agent;

use super::wire::{
    AgentMessageItem, Breakdown, CommandApproval, CommandItem, DeltaNotification, Elicitation,
    FileApproval, FileChangeItem, ItemNotification, ItemTiming, McpItem,
    McpStartupStatusNotification, OtherItem, PermissionsApproval, PlanNotification, ReasoningItem,
    ResolvedNotification, SleepItem, StatusNotification, ThreadClosedNotification,
    ThreadSettingsUpdated, TurnBody, TurnError, TurnNotification, TurnResponse, UsageNotification,
    UserInputRequest,
};
use crate::agents::ScopedItemId;
use crate::backend::{BackendEvent, BackendItem, SteerOutcome, TurnActivity, WaitReason};
use crate::process::{Outbox, StderrTail};
use crate::rpc::{CallError, Incoming, Rpc, RpcError};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnState {
    pub active: Option<String>,
    pub awaiting_turn_started: bool,
    pub generation: u64,
    pub started_gen: u64,
    pub completed_gen: u64,
}

fn is_inactive_turn_end(state: &TurnState) -> bool {
    if state.active.is_some() || state.generation == 0 {
        return false;
    }
    (state.awaiting_turn_started && state.started_gen < state.generation)
        || state.completed_gen == state.generation
}

pub struct Pending {
    rpc_id: Value,
    kind: Kind,
    thread: String,
}

enum Kind {
    Review { allow_session: bool },
    Permissions(Value),
    Elicitation,
    UserInput,
}

impl Pending {
    pub fn rpc_id(&self) -> &Value {
        &self.rpc_id
    }

    pub fn response(&self, decision: &ApprovalDecision) -> Value {
        match &self.kind {
            Kind::Review { allow_session } => {
                json!({"decision": items::review_decision(decision, *allow_session)})
            }
            Kind::Permissions(requested) => items::permissions_response(requested, decision),
            Kind::Elicitation => items::elicitation_response(decision),
            Kind::UserInput => items::user_input_response(decision),
        }
    }
}

struct AgentTurn {
    id: String,
    interrupting: bool,
}

pub(super) struct ClosingFork {
    pub thread: String,
    pub closed: oneshot::Sender<()>,
}

pub struct Shared {
    pub(super) goal: goal::Pending,
    pub thread: Mutex<Option<String>>,
    model_provider: Mutex<Option<String>>,
    closing_fork: Mutex<Option<ClosingFork>>,
    pub turn: watch::Sender<TurnState>,
    agent_turns: Mutex<HashMap<String, AgentTurn>>,
    pub approvals: Mutex<HashMap<String, Pending>>,
    pub first_frame: Notify,
    isolated: AtomicBool,
    abandoned_turns: Mutex<HashSet<String>>,
    abandoned_turn_starts: Mutex<HashSet<i64>>,
    pending_turn_starts: Mutex<HashMap<i64, u64>>,
    pending_steers: Mutex<HashMap<i64, u64>>,
    waiting_steers: Mutex<HashMap<u64, CancellationToken>>,
    pending_interrupts: Mutex<HashSet<i64>>,
    waiting_interrupts: AtomicUsize,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            goal: goal::Pending::default(),
            thread: Mutex::new(None),
            model_provider: Mutex::new(None),
            closing_fork: Mutex::default(),
            turn: watch::channel(TurnState::default()).0,
            agent_turns: Mutex::default(),
            approvals: Mutex::default(),
            first_frame: Notify::new(),
            isolated: AtomicBool::new(false),
            abandoned_turns: Mutex::default(),
            abandoned_turn_starts: Mutex::default(),
            pending_turn_starts: Mutex::default(),
            pending_steers: Mutex::default(),
            waiting_steers: Mutex::default(),
            pending_interrupts: Mutex::default(),
            waiting_interrupts: AtomicUsize::new(0),
        }
    }
}

impl Shared {
    pub(super) fn closing_fork(&self) -> std::sync::MutexGuard<'_, Option<ClosingFork>> {
        self.closing_fork.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn agent_turns(&self) -> std::sync::MutexGuard<'_, HashMap<String, AgentTurn>> {
        self.agent_turns.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn matches_agent_turn(&self, thread: &str, turn: Option<&str>) -> bool {
        self.agent_turns()
            .get(thread)
            .zip(turn)
            .is_none_or(|(active, given)| active.id == given)
    }

    pub(super) fn has_agent_turns(&self) -> bool {
        !self.agent_turns().is_empty()
    }

    pub(super) fn begin_agent_interrupt(&self) -> Option<(String, String)> {
        let mut turns = self.agent_turns();
        let (thread, turn) = turns.iter_mut().find(|(_, turn)| !turn.interrupting)?;
        turn.interrupting = true;
        Some((thread.clone(), turn.id.clone()))
    }

    pub(super) fn cancel_agent_interrupt(&self, thread: &str, id: &str) {
        if let Some(turn) = self.agent_turns().get_mut(thread)
            && turn.id == id
        {
            turn.interrupting = false;
        }
    }

    pub fn root(&self) -> Option<String> {
        self.thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_model_provider(&self, provider: Option<String>) {
        *self
            .model_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = provider;
    }

    pub fn model_provider(&self) -> Option<String> {
        self.model_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_isolated(&self) -> bool {
        self.isolated.load(Ordering::SeqCst)
    }

    pub fn mark_isolated(&self) {
        self.isolated.store(true, Ordering::SeqCst);
        let _ = self.abandon_turn();
        self.pending_interrupts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.waiting_interrupts.store(0, Ordering::SeqCst);
    }

    pub fn abandon_turn(&self) -> bool {
        let mut prev_active = None;
        let mut had_awaiting = false;
        self.turn.send_modify(|state| {
            prev_active = state.active.take();
            had_awaiting = std::mem::replace(&mut state.awaiting_turn_started, false);
            state.completed_gen = state.generation;
        });
        if let Some(turn_id) = prev_active {
            self.record_abandoned_turn(turn_id);
        }
        let stale_starts: Vec<i64> = self
            .pending_turn_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(rpc_id, _)| rpc_id)
            .collect();
        if !stale_starts.is_empty() {
            self.abandoned_turn_starts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(stale_starts);
        }
        for (_, token) in self
            .waiting_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            token.cancel();
        }
        self.pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let unanswered_interrupt = !self
            .pending_interrupts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            || self.waiting_interrupts.load(Ordering::SeqCst) > 0;
        had_awaiting || unanswered_interrupt
    }

    pub fn insert_pending_interrupt(&self, rpc_id: i64) {
        self.pending_interrupts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(rpc_id);
    }

    pub fn take_pending_interrupt(&self, rpc_id: i64) -> bool {
        self.pending_interrupts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rpc_id)
    }

    pub fn begin_waiting_interrupt(&self) {
        self.waiting_interrupts.fetch_add(1, Ordering::SeqCst);
    }

    pub fn finish_waiting_interrupt(&self) {
        self.waiting_interrupts.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn record_abandoned_turn(&self, turn_id: String) {
        self.abandoned_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(turn_id);
    }

    pub fn is_abandoned_turn(&self, turn_id: &str) -> bool {
        self.abandoned_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(turn_id)
    }

    pub fn take_abandoned_turn_start(&self, rpc_id: i64) -> bool {
        self.abandoned_turn_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rpc_id)
    }

    pub fn take_approval(&self, id: &str) -> Option<Pending> {
        self.approvals().remove(id)
    }

    pub fn approvals(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.approvals.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn begin_turn_start(&self, rpc_id: i64) -> u64 {
        let mut generation = 0;
        let mut prev_active = None;
        self.turn.send_modify(|state| {
            prev_active = state.active.take();
            state.generation += 1;
            state.awaiting_turn_started = true;
            generation = state.generation;
        });
        if let Some(turn_id) = prev_active {
            self.record_abandoned_turn(turn_id);
        }
        let mut pending = self
            .pending_turn_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stale: Vec<i64> = pending.drain().map(|(old_id, _)| old_id).collect();
        pending.insert(rpc_id, generation);
        drop(pending);
        if !stale.is_empty() {
            self.abandoned_turn_starts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(stale);
        }
        generation
    }

    pub fn abort_turn_start(&self, rpc_id: i64, generation: u64) {
        self.take_pending_turn_start(rpc_id);
        self.fail_unstarted_turn(generation);
    }

    pub fn take_pending_turn_start(&self, rpc_id: i64) -> Option<u64> {
        self.pending_turn_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rpc_id)
    }

    pub fn fail_unstarted_turn(&self, generation: u64) -> bool {
        let mut failed = false;
        self.turn.send_modify(|state| {
            if state.generation == generation
                && state.started_gen < generation
                && state.completed_gen < generation
            {
                state.awaiting_turn_started = false;
                failed = true;
            }
        });
        failed
    }

    pub fn register_waiting_steer(&self, steer_id: u64) -> CancellationToken {
        let token = CancellationToken::new();
        self.waiting_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(steer_id, token.clone());
        token
    }

    pub fn claim_waiting_steer(&self, steer_id: u64) -> bool {
        self.waiting_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&steer_id)
            .is_some_and(|token| !token.is_cancelled())
    }

    pub fn cancel_steer(&self, steer_id: u64) -> bool {
        let Some(token) = self
            .waiting_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&steer_id)
        else {
            return false;
        };
        token.cancel();
        true
    }

    pub fn insert_pending_steer(&self, rpc_id: i64, steer_id: u64) {
        self.pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(rpc_id, steer_id);
    }

    pub fn take_pending_steer(&self, rpc_id: i64) -> Option<u64> {
        self.pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rpc_id)
    }

    pub fn pending_steer(&self, rpc_id: i64) -> Option<u64> {
        self.pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&rpc_id)
            .copied()
    }
}

fn rpc_id_i64(id: &Value) -> Option<i64> {
    id.as_i64().or_else(|| id.as_str()?.parse().ok())
}

enum TrackedResponse {
    Handled(bool),
    Unhandled(Result<Value, RpcError>),
}

pub(super) struct ToolStub<Id = String> {
    pub id: Id,
    pub name: String,
    pub arguments: Value,
}

pub(super) struct ChildTool {
    pub stubs: Vec<ToolStub<ScopedItemId>>,
    pub started_at_ms: Option<i64>,
}

enum Live {
    Text {
        thinking: bool,
        started: bool,
        text: String,
    },
    Tool {
        stubs: Vec<ToolStub>,
        started_at_ms: Option<i64>,
    },
}

pub struct Translator {
    shared: Arc<Shared>,
    rpc: Arc<Rpc>,
    out: Outbox,
    live: HashMap<String, Live>,
    open: Vec<String>,
    last_total: Option<Breakdown>,
    context_window: Option<u64>,
    last_completed: Option<String>,
    sleep: Option<SleepItem>,
    waiting: Option<WaitReason>,
    outside_turn_output_seen: bool,
    agents: HashMap<String, Agent>,
    child_tools: HashMap<ScopedItemId, ChildTool>,
    limits: limits::LimitState,
    stderr: StderrTail,
}

impl Translator {
    pub fn new(
        shared: Arc<Shared>,
        rpc: Arc<Rpc>,
        out: mpsc::Sender<BackendEvent>,
        stderr: StderrTail,
    ) -> Self {
        Self {
            shared,
            rpc,
            out: Outbox::new(out),
            live: HashMap::new(),
            open: Vec::new(),
            last_total: None,
            context_window: None,
            last_completed: None,
            sleep: None,
            waiting: None,
            outside_turn_output_seen: false,
            agents: HashMap::new(),
            child_tools: HashMap::new(),
            limits: limits::LimitState::default(),
            stderr,
        }
    }

    pub async fn run(mut self, mut frames: mpsc::Receiver<Vec<u8>>) {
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
                () = self.out.flush_due() => self.out.flush().await,
            };
            if !alive {
                break;
            }
        }
        self.shared.goal.close();
        self.shared.closing_fork().take();
        self.rpc.close();
    }

    async fn exited(&mut self) {
        if self.shared.is_isolated() {
            return;
        }
        self.out.flush().await;
        let detail = self.stderr.detail();
        self.out
            .send_now(BackendEvent::Exited(format!(
                "codex app-server exited{detail}"
            )))
            .await;
    }

    pub(super) fn parse<T: DeserializeOwned>(params: Value, what: &str) -> Option<T> {
        match serde_json::from_value(params) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                debug(&format!("cannot read {what}: {error}"));
                None
            }
        }
    }

    async fn frame(&mut self, frame: &[u8]) -> bool {
        if self.shared.is_isolated() {
            return false;
        }
        self.shared.first_frame.notify_one();
        let incoming: Incoming = match serde_json::from_slice(frame) {
            Ok(incoming) => incoming,
            Err(error) => {
                debug(&format!("dropped a frame that is not JSON-RPC: {error}"));
                return true;
            }
        };
        match (incoming.id, incoming.method) {
            (Some(id), Some(method)) => self.server_request(id, &method, incoming.params).await,
            (Some(id), None) => self.on_response(id, incoming.result, incoming.error).await,
            (None, Some(method)) => self.notification(&method, incoming.params).await,
            (None, None) => true,
        }
    }

    async fn on_response(
        &mut self,
        id: Value,
        result: Option<Value>,
        error: Option<RpcError>,
    ) -> bool {
        let outcome = match (result, error) {
            (_, Some(error)) => Err(error),
            (Some(result), None) => Ok(result),
            (None, None) => Ok(Value::Null),
        };
        if let Some(rpc_id) = rpc_id_i64(&id) {
            match self.dispatch_tracked_response(rpc_id, outcome).await {
                TrackedResponse::Handled(alive) => return alive,
                TrackedResponse::Unhandled(rest) => {
                    self.rpc.resolve(&id, rest);
                    return true;
                }
            }
        }
        self.rpc.resolve(&id, outcome);
        true
    }

    async fn dispatch_tracked_response(
        &mut self,
        rpc_id: i64,
        outcome: Result<Value, RpcError>,
    ) -> TrackedResponse {
        if let Some(goal) = self.shared.goal.take(rpc_id) {
            return TrackedResponse::Handled(goal.finish(outcome, &mut self.out).await);
        }
        if self.shared.take_abandoned_turn_start(rpc_id) {
            self.record_abandoned_start_id(outcome);
            return TrackedResponse::Handled(true);
        }
        if let Some(generation) = self.shared.take_pending_turn_start(rpc_id) {
            return TrackedResponse::Handled(
                self.on_turn_start_response(generation, outcome).await,
            );
        }
        if let Some(steer_id) = self.shared.take_pending_steer(rpc_id) {
            return TrackedResponse::Handled(self.on_steer_response(steer_id, outcome).await);
        }
        if self.shared.take_pending_interrupt(rpc_id) {
            return TrackedResponse::Handled(true);
        }
        TrackedResponse::Unhandled(outcome)
    }

    fn record_abandoned_start_id(&self, outcome: Result<Value, RpcError>) {
        if let Ok(value) = outcome
            && let Ok(response) = serde_json::from_value::<TurnResponse>(value)
        {
            self.shared.record_abandoned_turn(response.turn.id);
        }
    }

    async fn on_turn_start_response(
        &mut self,
        generation: u64,
        outcome: Result<Value, RpcError>,
    ) -> bool {
        let rejected = outcome.is_err();
        let parsed = outcome
            .map_err(|error| CallError::Rpc(error).describe("codex", "turn/start"))
            .and_then(|value| {
                serde_json::from_value::<TurnResponse>(value)
                    .map_err(|error| format!("codex turn/start response: {error}"))
            });
        match parsed {
            Ok(response) => self.root_started(response.turn.id, Some(generation)).await,
            Err(error) => {
                if self.shared.fail_unstarted_turn(generation) {
                    return self
                        .out
                        .emit_after_flush(BackendEvent::TurnStartFailed {
                            id: generation,
                            error,
                            rejected,
                        })
                        .await;
                }
                true
            }
        }
    }

    async fn on_steer_response(&mut self, steer_id: u64, outcome: Result<Value, RpcError>) -> bool {
        let outcome = match outcome {
            Ok(_) => SteerOutcome::Accepted,
            Err(error) => {
                SteerOutcome::Rejected(CallError::Rpc(error).describe("codex", "turn/steer"))
            }
        };
        self.out
            .emit_after_flush(BackendEvent::SteerResolved {
                id: steer_id,
                outcome,
            })
            .await
    }

    pub(super) fn is_root(&self, thread: &str) -> bool {
        self.shared.root().as_deref() == Some(thread)
    }

    async fn turn_notification(&mut self, method: &str, params: Value) -> bool {
        match method {
            "turn/started" => self.on_turn_started(params).await,
            "turn/completed" => self.on_turn_completed(params).await,
            "turn/plan/updated" => self.on_plan(params).await,
            _ => true,
        }
    }

    async fn thread_notification(&mut self, method: &str, params: Value) -> bool {
        match method {
            "thread/settings/updated" => self.on_thread_settings(params).await,
            "thread/goal/updated" | "thread/goal/cleared" => self.on_goal(method, params).await,
            "thread/tokenUsage/updated" => self.on_token_usage(params).await,
            "thread/status/changed" => self.on_status_changed(params).await,
            "thread/closed" => self.on_thread_closed(params).await,
            _ => true,
        }
    }

    async fn notification(&mut self, method: &str, params: Value) -> bool {
        if method.starts_with("item/") {
            return self.item_notification(method, params).await;
        }
        if method.starts_with("turn/") {
            return self.turn_notification(method, params).await;
        }
        if method.starts_with("thread/") {
            return self.thread_notification(method, params).await;
        }
        match method {
            "serverRequest/resolved" => self.on_request_resolved(params).await,
            "mcpServer/startupStatus/updated" => self.on_mcp_startup_status(params),
            "error" => self.on_error(params).await,
            "account/rateLimits/updated" => self.on_rate_limits_updated(params).await,
            _ => true,
        }
    }

    async fn on_plan(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<PlanNotification>(params, "turn/plan/updated") else {
            return true;
        };
        let root = self.is_root(&note.thread_id);
        let active = if root {
            self.shared.turn.borrow().active.as_ref() == Some(&note.turn_id)
        } else {
            self.agents.get(&note.thread_id).is_some_and(Agent::running)
                && self
                    .shared
                    .matches_agent_turn(&note.thread_id, Some(&note.turn_id))
        };
        if !active {
            return true;
        }
        let Some(mut plan) = crate::plan::from_entries(PlanSource::Codex, &note.plan, "step")
        else {
            return true;
        };
        plan.agent_id = (!root).then_some(note.thread_id);
        plan.explanation = note.explanation;
        self.out.emit_after_flush(BackendEvent::Plan(plan)).await
    }

    async fn on_goal(&mut self, method: &str, mut params: Value) -> bool {
        if !params["threadId"]
            .as_str()
            .is_some_and(|id| self.is_root(id))
        {
            return true;
        }
        let data = if method == "thread/goal/cleared" {
            Value::Null
        } else {
            let Some(goal) = Self::parse::<goal::Goal>(params["goal"].take(), method) else {
                return true;
            };
            if !self.is_root(&goal.thread_id) {
                return true;
            }
            goal.view()
        };
        self.out
            .emit_after_flush(BackendEvent::Extension {
                name: goal::VIEW,
                data,
            })
            .await
    }

    async fn on_thread_settings(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<ThreadSettingsUpdated>(params, "thread/settings/updated")
        else {
            return true;
        };
        let state = self.shared.turn.borrow().clone();
        if !self.is_root(&note.thread_id)
            || (!state.awaiting_turn_started && state.active.is_none())
        {
            return true;
        }
        self.out
            .emit_after_flush(BackendEvent::TurnSettings {
                id: state.generation,
                options: RuntimeOptions {
                    effort: note.thread_settings.effort,
                    service_tier: note.thread_settings.service_tier,
                },
            })
            .await
    }

    async fn item_notification(&mut self, method: &str, params: Value) -> bool {
        match method {
            "item/started" | "item/completed" => self.on_item(method, params).await,
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => self.on_delta(method, params).await,
            "item/reasoning/summaryPartAdded" => self.on_summary_part(params).await,
            _ => true,
        }
    }

    async fn on_turn_started(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<TurnNotification>(params, "turn/started") else {
            return true;
        };
        if self.is_root(&note.thread_id) {
            return self.root_started(note.turn.id, None).await;
        }
        self.agent_turn_started(&note.thread_id, &note.turn.id)
            .await
    }

    fn claim_root_turn_start(&self, id: &str, generation: Option<u64>) -> (bool, Option<u64>) {
        let mut accepted = None;
        let started = self.shared.turn.send_if_modified(|state| {
            if state.active.as_ref().is_some_and(|active| active == id) {
                return false;
            }
            if state.active.is_some()
                || generation.is_some_and(|g| g != state.generation || g <= state.completed_gen)
            {
                self.shared.record_abandoned_turn(id.to_owned());
                return false;
            }
            if state.awaiting_turn_started {
                accepted = Some(state.generation);
            }
            state.active = Some(id.to_owned());
            state.awaiting_turn_started = false;
            state.started_gen = state.generation;
            true
        });
        (started, accepted)
    }

    async fn root_started(&mut self, id: String, generation: Option<u64>) -> bool {
        if self.shared.is_abandoned_turn(&id) || self.last_completed.as_ref() == Some(&id) {
            return true;
        }
        let (started, accepted) = self.claim_root_turn_start(&id, generation);
        if !started {
            return true;
        }
        if let Some(id) = accepted
            && !self
                .out
                .emit_after_flush(BackendEvent::TurnStartAccepted { id })
                .await
        {
            return false;
        }
        self.sleep = None;
        self.waiting = None;
        self.report_activity().await
            && self
                .out
                .send_now(BackendEvent::NativeTurnId(Some(id)))
                .await
    }

    async fn report_activity(&mut self) -> bool {
        let waiting = self.waiting.or_else(|| {
            self.sleep.as_ref().map(|item| WaitReason::Sleep {
                duration_ms: item.duration_ms,
            })
        });
        self.out
            .emit_after_flush(BackendEvent::TurnActivity(
                waiting.map_or(TurnActivity::Running, TurnActivity::Waiting),
            ))
            .await
    }

    async fn on_turn_completed(&mut self, params: Value) -> bool {
        match Self::parse::<TurnNotification>(params, "turn/completed") {
            Some(note) if self.is_root(&note.thread_id) => self.turn_completed(note.turn).await,
            Some(note) => self.agent_turn_completed(&note.thread_id, note.turn).await,
            None => true,
        }
    }

    async fn on_sleep_item(&mut self, turn_id: Option<&str>, item: Value, started: bool) -> bool {
        if turn_id.is_none() || turn_id != self.shared.turn.borrow().active.as_deref() {
            return true;
        }
        let Some(item) = Self::parse::<SleepItem>(item, "sleep") else {
            return true;
        };
        if started {
            self.sleep = Some(item);
        } else if self.sleep.as_ref().is_some_and(|sleep| sleep.id == item.id) {
            self.sleep = None;
        } else {
            return true;
        }
        self.report_activity().await
    }

    async fn on_item(&mut self, method: &str, params: Value) -> bool {
        let Some(note) = Self::parse::<ItemNotification>(params, method) else {
            return true;
        };
        let started = method == "item/started";
        let timing = note.timing();
        if !self.is_root(&note.thread_id) {
            return self
                .child_item(
                    &note.thread_id,
                    note.turn_id.as_deref(),
                    &note.item,
                    timing,
                    started,
                )
                .await;
        }
        let kind = note.item["type"].as_str().unwrap_or_default();
        if kind == "sleep" {
            return self
                .on_sleep_item(note.turn_id.as_deref(), note.item, started)
                .await;
        }
        self.note_derived();
        if kind == "contextCompaction" {
            return self.on_compaction_item(started).await;
        }
        if kind == "subAgentActivity" {
            return self.sub_agent_activity(&note.thread_id, &note.item).await;
        }
        let ok = if started {
            self.item_started(&note.item, timing.started_at_ms).await
        } else {
            self.item_completed(&note.item, timing).await
        };
        ok && self
            .collab_effects(
                &note.thread_id,
                note.turn_id.as_deref(),
                &note.item,
                started,
            )
            .await
    }

    async fn on_delta(&mut self, method: &str, params: Value) -> bool {
        let Some(note) = Self::parse::<DeltaNotification>(params, method) else {
            return true;
        };
        if !self.is_root(&note.thread_id) {
            return true;
        }
        self.text_delta(
            &note.item_id,
            method != "item/agentMessage/delta",
            &note.delta,
        )
        .await
    }

    async fn on_summary_part(&mut self, params: Value) -> bool {
        if let Some(note) =
            Self::parse::<DeltaNotification>(params, "item/reasoning/summaryPartAdded")
            && self.is_root(&note.thread_id)
            && note.summary_index.unwrap_or(0) > 0
        {
            return self.text_delta(&note.item_id, true, "\n\n").await;
        }
        true
    }

    async fn on_token_usage(&mut self, params: Value) -> bool {
        match Self::parse::<UsageNotification>(params, "thread/tokenUsage/updated") {
            Some(note) if self.is_root(&note.thread_id) => self.token_usage(note).await,
            _ => true,
        }
    }

    async fn on_request_resolved(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<ResolvedNotification>(params, "serverRequest/resolved")
        else {
            return true;
        };
        let id = approval_id(&note.request_id);
        if self.shared.take_approval(&id).is_some()
            && !self
                .out
                .emit_after_flush(BackendEvent::ApprovalWithdrawn { id })
                .await
        {
            return false;
        }
        match note.thread_id {
            Some(thread) => self.approval_settled(&thread).await,
            None => true,
        }
    }

    async fn on_status_changed(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<StatusNotification>(params, "thread/status/changed") else {
            return true;
        };
        if !self.is_root(&note.thread_id) {
            return true;
        }
        if note.status.kind == "idle" {
            return self.maybe_idle().await;
        }
        if note.status.kind == "active" && self.shared.turn.borrow().active.is_some() {
            self.waiting = note
                .status
                .active_flags
                .iter()
                .find_map(|flag| match flag.as_str() {
                    "waitingOnApproval" => Some(WaitReason::Approval),
                    "waitingOnUserInput" => Some(WaitReason::UserInput),
                    _ => None,
                });
            return self.report_activity().await;
        }
        true
    }

    async fn on_thread_closed(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<ThreadClosedNotification>(params, "thread/closed") else {
            return true;
        };
        if let Some(fork) = self
            .shared
            .closing_fork()
            .take_if(|fork| fork.thread == note.thread_id)
        {
            let _ = fork.closed.send(());
            return true;
        }
        if self.is_root(&note.thread_id) {
            return true;
        }
        self.agent_thread_closed(&note.thread_id).await
    }

    fn on_mcp_startup_status(&self, params: Value) -> bool {
        let Some(note) =
            Self::parse::<McpStartupStatusNotification>(params, "mcpServer/startupStatus/updated")
        else {
            return true;
        };
        if let Some(thread) = note.thread_id.as_deref()
            && !self.is_root(thread)
            && !self.agents.contains_key(thread)
        {
            return true;
        }
        debug(&mcp_startup_debug_line(&note));
        true
    }

    async fn turn_completed(&mut self, turn: TurnBody) -> bool {
        let Some(status) = turn_status(&turn.status) else {
            return true;
        };
        if self.is_stale_turn_end(&turn.id) {
            return true;
        }
        if !self.finish_open_items().await {
            return false;
        }
        let root = self.shared.root();
        if !self.withdraw_approvals_of(root.as_deref()).await {
            return false;
        }
        self.shared.turn.send_modify(|state| {
            state.active = None;
            state.awaiting_turn_started = false;
            state.completed_gen = state.generation;
        });
        self.last_completed = Some(turn.id);
        self.outside_turn_output_seen = false;
        let failure = (status == TurnStatus::Failed)
            .then(|| {
                turn.error.as_ref().and_then(|error| {
                    let provider = self.shared.model_provider();
                    self.limits.classify(error, provider.as_deref())
                })
            })
            .flatten();
        let error = turn.error.map(turn_error_text);
        self.out
            .emit_after_flush(BackendEvent::TurnCompleted {
                status,
                error,
                failure,
            })
            .await
    }

    fn is_stale_turn_end(&self, turn_id: &str) -> bool {
        if self.shared.is_isolated()
            || self.last_completed.as_deref() == Some(turn_id)
            || self.shared.is_abandoned_turn(turn_id)
        {
            return true;
        }
        let state = self.shared.turn.borrow().clone();
        if state
            .active
            .as_deref()
            .is_some_and(|active| active != turn_id)
        {
            debug(&format!(
                "dropped the end of turn {turn_id}, not the active one"
            ));
            return true;
        }
        if is_inactive_turn_end(&state) {
            debug(&format!(
                "dropped the end of turn {turn_id} outside an active turn"
            ));
            return true;
        }
        false
    }

    pub(super) async fn withdraw_approvals_of(&mut self, thread: Option<&str>) -> bool {
        let withdrawn: Vec<(String, Pending)> = {
            let mut approvals = self.shared.approvals();
            let ids: Vec<String> = approvals
                .iter()
                .filter(|(_, pending)| Some(pending.thread.as_str()) == thread)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| approvals.remove(&id).map(|pending| (id, pending)))
                .collect()
        };
        for (id, pending) in withdrawn {
            if matches!(pending.kind, Kind::UserInput)
                && !self
                    .answer(
                        pending.rpc_id(),
                        pending.response(&ApprovalDecision::Cancel),
                    )
                    .await
            {
                return false;
            }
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

    async fn finish_open_items(&mut self) -> bool {
        for id in std::mem::take(&mut self.open) {
            match self.live.remove(&id) {
                Some(Live::Text {
                    thinking,
                    started: true,
                    text,
                }) => {
                    let sent = self
                        .out
                        .emit_after_flush(text_item(&id, thinking, text))
                        .await;
                    if !sent {
                        return false;
                    }
                }
                Some(Live::Tool { stubs, .. }) => {
                    for stub in stubs {
                        let output =
                            items::tool_output_text("The turn ended before this finished", true);
                        if !self
                            .complete_call(&stub.id, &stub.name, stub.arguments, output, true)
                            .await
                        {
                            return false;
                        }
                    }
                }
                _ => {}
            }
        }
        self.live.clear();
        true
    }

    async fn item_started(&mut self, item: &Value, started_at_ms: Option<i64>) -> bool {
        let kind = item["type"].as_str().unwrap_or_default();
        match kind {
            "agentMessage" => match Self::parse::<AgentMessageItem>(item.clone(), kind) {
                Some(item) => {
                    self.start_text_with_initial(&item.id, false, item.text)
                        .await
                }
                None => true,
            },
            "reasoning" => {
                if let Some(item) = Self::parse::<ReasoningItem>(item.clone(), kind) {
                    let parts = if item.summary.is_empty() {
                        item.content
                    } else {
                        item.summary
                    };
                    let initial = parts.join("\n\n");
                    if !initial.is_empty() {
                        return self.start_text_with_initial(&item.id, true, initial).await;
                    }
                    self.track(
                        &item.id,
                        Live::Text {
                            thinking: true,
                            started: false,
                            text: String::new(),
                        },
                    );
                }
                true
            }
            _ => match tool_starts(kind, item) {
                Some((id, calls)) => self.start_tools(&id, calls, started_at_ms).await,
                None => {
                    if kind != "userMessage" {
                        debug(&format!("skipped an item of kind {kind}"));
                    }
                    true
                }
            },
        }
    }

    async fn item_completed(&mut self, item: &Value, timing: ItemTiming) -> bool {
        let kind = item["type"].as_str().unwrap_or_default();
        match kind {
            "agentMessage" => {
                let Some(item) = Self::parse::<AgentMessageItem>(item.clone(), kind) else {
                    return true;
                };
                self.finish_text(&item.id, false, item.text).await
            }
            "reasoning" => {
                let Some(item) = Self::parse::<ReasoningItem>(item.clone(), kind) else {
                    return true;
                };
                let parts = if item.summary.is_empty() {
                    item.content
                } else {
                    item.summary
                };
                self.finish_text(&item.id, true, parts.join("\n\n")).await
            }
            _ => self.complete_tool_item(kind, item, timing).await,
        }
    }

    async fn complete_tool_item(&mut self, kind: &str, item: &Value, timing: ItemTiming) -> bool {
        let started_at_ms = item["id"].as_str().and_then(|id| match self.live.get(id) {
            Some(Live::Tool { started_at_ms, .. }) => *started_at_ms,
            _ => None,
        });
        let Some((id, dones)) = tool_dones(kind, item, timing.merge(started_at_ms, None)) else {
            return true;
        };
        self.live.remove(&id);
        for done in dones {
            if !self
                .complete_call(
                    &done.id,
                    &done.name,
                    done.arguments,
                    done.output,
                    done.is_error,
                )
                .await
            {
                return false;
            }
        }
        true
    }

    fn track(&mut self, id: &str, live: Live) {
        if self.live.insert(id.to_owned(), live).is_none() {
            self.open.push(id.to_owned());
        }
    }

    async fn start_text_with_initial(&mut self, id: &str, thinking: bool, initial: String) -> bool {
        self.track(
            id,
            Live::Text {
                thinking,
                started: true,
                text: initial.clone(),
            },
        );
        if !self
            .out
            .emit_after_flush(BackendEvent::ItemStarted(BackendItem::root(text_known(
                id,
                thinking,
                String::new(),
            ))))
            .await
        {
            return false;
        }
        if !initial.is_empty() {
            return self.out.push_delta(&ItemId(id.to_owned()), &initial).await;
        }
        true
    }

    async fn text_delta(&mut self, id: &str, thinking: bool, delta: &str) -> bool {
        self.note_derived();
        let start = match self.live.get_mut(id) {
            Some(Live::Text { started, text, .. }) => {
                text.push_str(delta);
                !std::mem::replace(started, true)
            }
            _ => {
                self.track(
                    id,
                    Live::Text {
                        thinking,
                        started: true,
                        text: delta.to_owned(),
                    },
                );
                true
            }
        };
        if start {
            let started = BackendItem::root(text_known(id, thinking, String::new()));
            if !self
                .out
                .emit_after_flush(BackendEvent::ItemStarted(started))
                .await
            {
                return false;
            }
        }
        self.out.push_delta(&ItemId(id.to_owned()), delta).await
    }

    async fn finish_text(&mut self, id: &str, thinking: bool, text: String) -> bool {
        let started = matches!(self.live.remove(id), Some(Live::Text { started: true, .. }));
        self.open.retain(|open| open != id);
        if text.is_empty() && !started {
            return true;
        }
        if !started
            && !self
                .out
                .emit_after_flush(BackendEvent::ItemStarted(BackendItem::root(text_known(
                    id,
                    thinking,
                    String::new(),
                ))))
                .await
        {
            return false;
        }
        self.out
            .emit_after_flush(text_item(id, thinking, text))
            .await
    }

    async fn start_tools(
        &mut self,
        id: &str,
        calls: Vec<(String, Value, String)>,
        started_at_ms: Option<i64>,
    ) -> bool {
        let mut stubs = Vec::new();
        for (name, arguments, call_id) in calls {
            let event = BackendEvent::ItemStarted(BackendItem::root(KnownItem::ToolCall {
                id: ItemId(call_id.clone()),
                name: name.clone(),
                arguments: arguments.clone(),
            }));
            if !self.out.emit_after_flush(event).await {
                return false;
            }
            stubs.push(ToolStub {
                id: call_id,
                name,
                arguments,
            });
        }
        self.track(
            id,
            Live::Tool {
                stubs,
                started_at_ms,
            },
        );
        true
    }

    pub(super) async fn complete_call(
        &mut self,
        id: &str,
        name: &str,
        arguments: Value,
        output: Value,
        is_error: bool,
    ) -> bool {
        self.out
            .complete_root_tool(id, name, arguments, output, is_error)
            .await
    }

    async fn token_usage(&mut self, note: UsageNotification) -> bool {
        let active = self.shared.turn.borrow().active.clone();
        let current = active.as_deref() == Some(note.turn_id.as_str())
            || self.last_completed.as_deref() == Some(note.turn_id.as_str());
        if !current {
            // A resume replays the usage of the thread's last turn.
            debug("dropped a usage notification of another turn");
            return true;
        }
        if self.last_total.as_ref() == Some(&note.token_usage.total) {
            return true;
        }
        self.last_total = Some(note.token_usage.total.clone());
        if let Some(window) = note.token_usage.model_context_window
            && self.context_window != Some(window)
        {
            self.context_window = Some(window);
            if !self
                .out
                .emit_after_flush(BackendEvent::ContextWindow(window))
                .await
            {
                return false;
            }
        }
        self.out
            .emit_after_flush(BackendEvent::Usage(items::usage(&note.token_usage.last)))
            .await
    }

    async fn server_request(&mut self, id: Value, method: &str, params: Value) -> bool {
        let answered = match method {
            "item/commandExecution/requestApproval" => {
                return self.command_approval(id, params).await;
            }
            "item/fileChange/requestApproval" => return self.file_approval(id, params).await,
            "item/permissions/requestApproval" => {
                return self.permissions_approval(id, params).await;
            }
            "mcpServer/elicitation/request" => return self.elicitation(id, params).await,
            "item/tool/requestUserInput" => return self.user_input(id, params).await,
            "item/tool/call" => {
                self.rpc
                    .respond(
                        &id,
                        json!({"success": false, "contentItems": [{"type": "inputText",
                            "text": "Tiechui does not provide client-side tools to Codex"}]}),
                    )
                    .await
            }
            _ => {
                debug(&format!("rejected the request {method}"));
                self.rpc
                    .reject(&id, -32601, "method not supported by tiechui")
                    .await
            }
        };
        self.after_answer(answered).await
    }

    async fn answer(&mut self, id: &Value, result: Value) -> bool {
        let answered = self.rpc.respond(id, result).await;
        self.after_answer(answered).await
    }

    async fn after_answer(&mut self, answered: Result<(), String>) -> bool {
        if let Err(error) = answered {
            debug(&error);
            return self.out.emit_after_flush(BackendEvent::Error(error)).await;
        }
        true
    }

    async fn command_approval(&mut self, id: Value, params: Value) -> bool {
        let method = "item/commandExecution/requestApproval";
        let Some(request) = Self::parse::<CommandApproval>(params, method) else {
            return self.answer(&id, json!({"decision": "decline"})).await;
        };
        let raw_command = items::raw_command_text(
            request.command.as_deref().unwrap_or_default(),
            &request.command_actions,
        );
        let thread = request.thread_id.clone();
        let allow_session = tiechui_module_permissions::is_safe_for_session_allow(raw_command);
        let command = crate::redact::redact_command(raw_command);
        let session_patterns = if allow_session {
            vec![command.clone()]
        } else {
            Vec::new()
        };
        let reason = request
            .reason
            .map(|text| crate::redact::redact_command(&text));
        let permission = self.permission(
            &thread,
            &request.item_id,
            "bash",
            json!({"command": command}),
            "command",
            vec![command],
            session_patterns,
            reason,
        );
        self.ask(id, &thread, Kind::Review { allow_session }, permission)
            .await
    }

    async fn file_approval(&mut self, id: Value, params: Value) -> bool {
        let Some(request) = Self::parse::<FileApproval>(params, "item/fileChange/requestApproval")
        else {
            return self.answer(&id, json!({"decision": "decline"})).await;
        };
        let (tool, arguments, paths) = self.file_subject(&request);
        let thread = request.thread_id.clone();
        let permission = self.permission(
            &thread,
            &request.item_id,
            &tool,
            arguments,
            "path",
            paths.clone(),
            paths,
            request.reason,
        );
        self.ask(
            id,
            &thread,
            Kind::Review {
                allow_session: true,
            },
            permission,
        )
        .await
    }

    async fn permissions_approval(&mut self, id: Value, params: Value) -> bool {
        let method = "item/permissions/requestApproval";
        let Some(request) = Self::parse::<PermissionsApproval>(params, method) else {
            return self
                .answer(&id, json!({"permissions": {}, "scope": "turn"}))
                .await;
        };
        let paths = items::requested_paths(&request.permissions);
        let thread = request.thread_id.clone();
        let permission = self.permission(
            &thread,
            &request.item_id,
            "request_permissions",
            json!({"permissions": request.permissions, "reason": request.reason}),
            "permissions",
            paths,
            vec![],
            request.reason,
        );
        self.ask(
            id,
            &thread,
            Kind::Permissions(request.permissions),
            permission,
        )
        .await
    }

    async fn elicitation(&mut self, id: Value, params: Value) -> bool {
        let Some(request) =
            Self::parse::<Elicitation>(params.clone(), "mcpServer/elicitation/request")
        else {
            return self.answer(&id, json!({"action": "decline"})).await;
        };
        self.note_derived();
        let thread = request.thread_id.clone();
        let request = ApprovalRequest::Elicitation {
            server: request.server_name,
            request: params,
        };
        self.ask(id, &thread, Kind::Elicitation, request).await
    }

    async fn user_input(&mut self, id: Value, params: Value) -> bool {
        let Some(request) = Self::parse::<UserInputRequest>(params, "item/tool/requestUserInput")
        else {
            return self.answer(&id, json!({"answers": {}})).await;
        };
        let questions = items::user_input_questions(request.questions);
        if questions.is_empty() {
            return self.answer(&id, json!({"answers": {}})).await;
        }
        self.note_derived();
        let thread = request.thread_id;
        let request = ApprovalRequest::Questions { questions };
        self.ask(id, &thread, Kind::UserInput, request).await
    }

    #[allow(clippy::too_many_arguments)]
    fn permission(
        &mut self,
        thread: &str,
        item_id: &str,
        tool: &str,
        arguments: Value,
        surface: &str,
        values: Vec<String>,
        session_patterns: Vec<String>,
        reason: Option<String>,
    ) -> ApprovalRequest {
        self.note_derived();
        let child = !self.is_root(thread);
        ApprovalRequest::Permission {
            actor: child.then(|| thread.into()),
            call_id: if child {
                crate::agents::scoped(thread, item_id).into_string()
            } else {
                item_id.to_owned()
            },
            tool: tool.to_owned(),
            arguments,
            surface: surface.to_owned(),
            values,
            matched_pattern: None,
            origin: "codex".into(),
            session_patterns,
            preview: None,
            reason: reason.filter(|text| !text.trim().is_empty()),
        }
    }

    fn first_subject<Id>(stubs: &[ToolStub<Id>]) -> Option<(String, Value, Vec<String>)> {
        let first = stubs.first()?;
        let paths = stubs
            .iter()
            .filter_map(|stub| stub.arguments["path"].as_str().map(str::to_owned))
            .collect();
        Some((first.name.clone(), first.arguments.clone(), paths))
    }

    fn file_subject(&self, request: &FileApproval) -> (String, Value, Vec<String>) {
        if let Some(Live::Tool { stubs, .. }) = self.live.get(&request.item_id)
            && let Some(subject) = Self::first_subject(stubs)
        {
            return subject;
        }
        if let Some(tool) = self
            .child_tools
            .get(&crate::agents::scoped(&request.thread_id, &request.item_id))
            && let Some(subject) = Self::first_subject(&tool.stubs)
        {
            return subject;
        }
        let paths: Vec<String> = request.grant_root.iter().cloned().collect();
        ("edit".into(), json!({"path": request.grant_root}), paths)
    }

    async fn ask(
        &mut self,
        rpc_id: Value,
        thread: &str,
        kind: Kind,
        request: ApprovalRequest,
    ) -> bool {
        let id = approval_id(&rpc_id);
        {
            let mut approvals = self.shared.approvals();
            let std::collections::hash_map::Entry::Vacant(slot) = approvals.entry(id.clone())
            else {
                return true;
            };
            slot.insert(Pending {
                rpc_id,
                kind,
                thread: thread.to_owned(),
            });
        }
        self.out
            .emit_after_flush(BackendEvent::Approval { id, request })
            .await
            && self.agent_waits(thread).await
    }
}

fn turn_status(status: &str) -> Option<TurnStatus> {
    match status {
        "completed" => Some(TurnStatus::Completed),
        "interrupted" => Some(TurnStatus::Interrupted),
        "failed" => Some(TurnStatus::Failed),
        _ => None,
    }
}

fn turn_error_text(error: TurnError) -> String {
    match error.additional_details {
        Some(details) if !details.is_empty() => format!("{}: {details}", error.message),
        _ => error.message,
    }
}

fn text_known(id: &str, thinking: bool, text: String) -> KnownItem {
    let id = ItemId(id.to_owned());
    if thinking {
        KnownItem::Thinking { id, text }
    } else {
        KnownItem::AssistantMessage { id, text }
    }
}

fn text_item(id: &str, thinking: bool, text: String) -> BackendEvent {
    BackendEvent::ItemCompleted(BackendItem::root(text_known(id, thinking, text)))
}

pub fn approval_id(rpc_id: &Value) -> String {
    match rpc_id.as_str() {
        Some(text) => format!("codex-{text}"),
        None => format!("codex-{rpc_id}"),
    }
}

type Starts = (String, Vec<(String, Value, String)>);

pub struct ToolDone {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub output: Value,
    pub is_error: bool,
}

pub fn tool_starts(kind: &str, item: &Value) -> Option<Starts> {
    match kind {
        "commandExecution" => command_starts(item),
        "fileChange" => file_starts(item),
        "mcpToolCall" => mcp_starts(item),
        "collabAgentToolCall" => collab_starts(item),
        _ => other_starts(kind, item),
    }
}

fn command_starts(item: &Value) -> Option<Starts> {
    let item = Translator::parse::<CommandItem>(item.clone(), "commandExecution")?;
    let arguments = json!({"command": items::command_text(&item.command, &item.command_actions)});
    Some((item.id.clone(), vec![("bash".into(), arguments, item.id)]))
}

fn file_starts(item: &Value) -> Option<Starts> {
    let item = Translator::parse::<FileChangeItem>(item.clone(), "fileChange")?;
    let calls = items::file_calls(&item.id, &item.changes)
        .into_iter()
        .map(|call| (call.name.to_owned(), call.arguments, call.id))
        .collect();
    Some((item.id, calls))
}

fn mcp_starts(item: &Value) -> Option<Starts> {
    let item = Translator::parse::<McpItem>(item.clone(), "mcpToolCall")?;
    let call = (
        items::mcp_name(&item),
        item.arguments.clone(),
        item.id.clone(),
    );
    Some((item.id, vec![call]))
}

fn collab_starts(item: &Value) -> Option<Starts> {
    let (name, arguments) = agents::collab_call(item)?;
    let id = item["id"].as_str()?.to_owned();
    Some((id.clone(), vec![(name, arguments, id)]))
}

fn other_starts(kind: &str, item: &Value) -> Option<Starts> {
    let other = Translator::parse::<OtherItem>(item.clone(), kind)?;
    let (name, arguments, _, _) = items::other_call(kind, &other)?;
    Some((other.id.clone(), vec![(name, arguments, other.id)]))
}

fn mcp_startup_debug_line(note: &McpStartupStatusNotification) -> String {
    let mut line = format!("mcp server {} {}", note.name, note.status);
    if let Some(ms) = note.duration_ms {
        line.push_str(&format!(" ({ms}ms)"));
    }
    if let Some(error) = note.error.as_deref().filter(|text| !text.is_empty()) {
        line.push_str(&format!(": {error}"));
    }
    line
}

pub fn tool_dones(kind: &str, item: &Value, timing: ItemTiming) -> Option<(String, Vec<ToolDone>)> {
    match kind {
        "commandExecution" => command_dones(item, timing),
        "fileChange" => file_dones(item),
        "mcpToolCall" => mcp_dones(item),
        "collabAgentToolCall" => collab_dones(item),
        _ => other_dones(kind, item),
    }
}

fn command_dones(item: &Value, timing: ItemTiming) -> Option<(String, Vec<ToolDone>)> {
    let mut item = Translator::parse::<CommandItem>(item.clone(), "commandExecution")?;
    item.timing = item
        .timing
        .merge(timing.started_at_ms, timing.completed_at_ms);
    let arguments = json!({"command": items::command_text(&item.command, &item.command_actions)});
    let (output, is_error) = items::command_result(&item);
    let done = ToolDone {
        id: item.id.clone(),
        name: "bash".into(),
        arguments,
        output,
        is_error,
    };
    Some((item.id, vec![done]))
}

fn file_dones(item: &Value) -> Option<(String, Vec<ToolDone>)> {
    let item = Translator::parse::<FileChangeItem>(item.clone(), "fileChange")?;
    let failed = matches!(item.status.as_str(), "failed" | "declined");
    let dones = items::file_calls(&item.id, &item.changes)
        .into_iter()
        .map(|call| {
            let text = match item.status.as_str() {
                "declined" => "The change was declined".to_owned(),
                "failed" => "The change failed".to_owned(),
                _ => call.summary,
            };
            ToolDone {
                id: call.id,
                name: call.name.to_owned(),
                arguments: call.arguments,
                output: items::tool_output_text(&text, failed),
                is_error: failed,
            }
        })
        .collect();
    Some((item.id, dones))
}

fn mcp_dones(item: &Value) -> Option<(String, Vec<ToolDone>)> {
    let item = Translator::parse::<McpItem>(item.clone(), "mcpToolCall")?;
    let (output, is_error) = items::mcp_result(&item);
    let done = ToolDone {
        id: item.id.clone(),
        name: items::mcp_name(&item),
        arguments: item.arguments.clone(),
        output,
        is_error,
    };
    Some((item.id, vec![done]))
}

fn collab_dones(item: &Value) -> Option<(String, Vec<ToolDone>)> {
    let (name, arguments) = agents::collab_call(item)?;
    let id = item["id"].as_str()?.to_owned();
    let (text, is_error) = agents::collab_result(item);
    let done = ToolDone {
        id: id.clone(),
        name,
        arguments,
        output: items::tool_output_text(&text, is_error),
        is_error,
    };
    Some((id, vec![done]))
}

fn other_dones(kind: &str, item: &Value) -> Option<(String, Vec<ToolDone>)> {
    let other = Translator::parse::<OtherItem>(item.clone(), kind)?;
    let (name, arguments, text, failed) = items::other_call(kind, &other)?;
    let done = ToolDone {
        id: other.id.clone(),
        name,
        arguments,
        output: items::tool_output_text(&text, failed),
        is_error: failed,
    };
    Some((other.id, vec![done]))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_translator(
        root: &str,
    ) -> (
        Arc<Shared>,
        Translator,
        mpsc::Receiver<BackendEvent>,
        tokio::process::Child,
    ) {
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
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let shared = Arc::new(Shared::default());
        *shared.thread.lock().unwrap() = Some(root.into());
        let (out_tx, out_rx) = mpsc::channel(32);
        let translator = Translator::new(
            Arc::clone(&shared),
            Arc::new(Rpc::new(stdin, "codex", false)),
            out_tx,
            StderrTail::default(),
        );
        (shared, translator, out_rx, child)
    }

    #[tokio::test]
    async fn unsafe_command_approval_clears_session_patterns_and_downgrades_allow_session() {
        let (shared, mut translator, mut out_rx, _child) = test_translator("thr-root");
        let allow_session = ApprovalDecision::AllowSession {
            both_directions: false,
        };

        for (idx, cmd) in [
            "sudo -u root sh -c 'id'",
            "env -u X bash -c 'id'",
            "bash -ec 'id'",
            "python3.12 -c 'import os'",
            "node -p '1+1'",
            "'sh' -c 'id'",
            "sh < x.sh",
        ]
        .iter()
        .enumerate()
        {
            let req = json!({
                "id": idx + 1,
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "threadId": "thr-root",
                    "turnId": "turn-1",
                    "itemId": format!("cmd-{idx}"),
                    "command": cmd,
                    "commandActions": []
                }
            });
            assert!(translator.frame(req.to_string().as_bytes()).await);
            let Some(BackendEvent::Approval {
                id,
                request:
                    ApprovalRequest::Permission {
                        session_patterns, ..
                    },
            }) = out_rx.try_recv().ok()
            else {
                panic!("expected approval event for {cmd}");
            };
            assert!(
                session_patterns.is_empty(),
                "expected empty session_patterns for {cmd}"
            );
            let pending = shared.take_approval(&id).expect("pending approval");
            assert_eq!(
                pending.response(&allow_session),
                json!({"decision": "accept"}),
                "AllowSession must downgrade to accept for {cmd}"
            );
        }

        let safe_req = json!({
            "id": 99,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thr-root",
                "turnId": "turn-1",
                "itemId": "cmd-safe",
                "command": "git status",
                "commandActions": []
            }
        });
        assert!(translator.frame(safe_req.to_string().as_bytes()).await);
        let Some(BackendEvent::Approval {
            id,
            request:
                ApprovalRequest::Permission {
                    session_patterns, ..
                },
        }) = out_rx.try_recv().ok()
        else {
            panic!("expected safe approval event");
        };
        assert_eq!(session_patterns, vec!["git status"]);
        let pending = shared.take_approval(&id).expect("pending approval");
        assert_eq!(
            pending.response(&allow_session),
            json!({"decision": "acceptForSession"})
        );
    }

    #[tokio::test]
    async fn codex_command_events_and_approvals_redact_secrets_and_keep_safety_checks_raw() {
        let (shared, mut translator, mut out_rx, _child) = test_translator("thr-root");
        let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
        let safe_cmd = format!(
            "curl -H 'Authorization: Bearer abcDEF0123456789+/==' https://api.example/{pat}"
        );
        let start_frame = json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-root",
                "turnId": "turn-1",
                "item": {
                    "type": "commandExecution",
                    "id": "cmd-secret",
                    "command": safe_cmd,
                    "commandActions": [],
                    "status": "inProgress"
                }
            }
        });
        assert!(translator.frame(start_frame.to_string().as_bytes()).await);
        let BackendEvent::ItemStarted(BackendItem::Root(KnownItem::ToolCall { arguments, .. })) =
            out_rx.try_recv().expect("started tool call")
        else {
            panic!("expected started bash tool call");
        };
        assert_eq!(
            arguments["command"],
            "curl -H 'Authorization: Bearer [REDACTED_SECRET]' https://api.example/[REDACTED_SECRET]"
        );

        let approval_req = json!({
            "id": 77,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thr-root",
                "turnId": "turn-1",
                "itemId": "cmd-secret",
                "command": safe_cmd,
                "commandActions": [],
                "reason": format!("Run with token={pat}")
            }
        });
        assert!(translator.frame(approval_req.to_string().as_bytes()).await);
        let BackendEvent::Approval {
            id,
            request:
                ApprovalRequest::Permission {
                    arguments,
                    values,
                    session_patterns,
                    reason,
                    ..
                },
        } = out_rx.try_recv().expect("approval event")
        else {
            panic!("expected permission approval");
        };
        let expected = "curl -H 'Authorization: Bearer [REDACTED_SECRET]' https://api.example/[REDACTED_SECRET]";
        assert_eq!(arguments["command"], expected);
        assert_eq!(values, vec![expected.to_owned()]);
        assert_eq!(session_patterns, vec![expected.to_owned()]);
        assert_eq!(reason.as_deref(), Some("Run with token=[REDACTED_SECRET]"));
        let pending = shared.take_approval(&id).expect("pending approval");
        assert_eq!(
            pending.response(&ApprovalDecision::AllowOnce),
            json!({"decision": "accept"})
        );

        let unsafe_req = json!({
            "id": 78,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thr-root",
                "turnId": "turn-1",
                "itemId": "cmd-unsafe-secret",
                "command": "echo token=abcdefgh1234|sh",
                "commandActions": []
            }
        });
        assert!(translator.frame(unsafe_req.to_string().as_bytes()).await);
        let BackendEvent::Approval {
            id,
            request:
                ApprovalRequest::Permission {
                    values,
                    session_patterns,
                    ..
                },
        } = out_rx.try_recv().expect("unsafe approval event")
        else {
            panic!("expected unsafe permission approval");
        };
        assert_eq!(values, vec!["echo token=[REDACTED_SECRET]".to_owned()]);
        assert!(session_patterns.is_empty());
        let pending = shared.take_approval(&id).expect("pending unsafe approval");
        assert_eq!(
            pending.response(&ApprovalDecision::AllowSession {
                both_directions: false,
            }),
            json!({"decision": "accept"})
        );
    }
}
