//! A scripted backend registered as runtime `fake`, for tests. `CHUI_FAKE_RUNTIME_SCRIPT` names
//! a JSON file with the turns to play and `CHUI_FAKE_RUNTIME_LOG`, when set, a file that gets one
//! line for each start, approval answer, steer, interrupt, model or option switch and command.
//! The runtime reports a fixed model catalogue and command list (one of them a skill).
//!
//! ```json
//! { "steer": "accept", "turns": [ { "steps": [
//!   { "op": "text", "text": "hello", "chunks": 2 },
//!   { "op": "thinking", "text": "hm" },
//!   { "op": "command", "command": "ls", "output": "a\n", "is_error": false },
//!   { "op": "usage", "input": 10, "output": 5 },
//!   { "op": "approval", "tool": "bash", "values": ["touch x"], "agent": "a1" },
//!   { "op": "subagent", "id": "a1", "name": "worker", "final": "completed", "steps": [],
//!     "phase": "full" },
//!   { "op": "sleep", "ms": 50 },
//!   { "op": "hang" },
//!   { "op": "turn_end", "status": "completed" },
//!   { "op": "idle" }
//! ] } ] }
//! ```
//!
//! A `subagent` step with `"phase": "spawn"` only spawns the sub-agent (its spawn call and a
//! running status); with `"phase": "output"` it only plays the child steps and the final status,
//! as a sub-agent that outlives its parent turn does.
//!
//! Each `start_turn` plays the next turn; a turn that lacks `turn_end` and `idle` gets them at
//! its end. Steps after `turn_end` are events after the turn ended. `approval` waits for its
//! answer, then says it in an assistant text.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalDecision, ApprovalRequest, CommandInfo, CommandKind, InputContent, ItemId, KnownItem,
    ModelInfo, PERMISSIONS_COMMAND, RuntimeCapabilities, RuntimeModelOptions, RuntimeOption,
    RuntimeOptions, SubagentState, TokenUsage, TurnStatus,
};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::agents;
use crate::backend::{
    Backend, BackendEvent, BackendItem, ChildOf, CommandAction, NativeOutcome, ScopedKnownItem,
    StartParams, Started, SteerOutcome, Steered, SubagentUpdate, TurnStart,
};
use crate::registry::{Driver, Launch, ModelCatalogue, Probe};
use crate::tool_output;

pub const SCRIPT_ENV: &str = "CHUI_FAKE_RUNTIME_SCRIPT";
pub const LOG_ENV: &str = "CHUI_FAKE_RUNTIME_LOG";

pub struct FakeDriver;

#[async_trait]
impl Driver for FakeDriver {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn label(&self) -> &'static str {
        "Fake"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            branch: true,
            fork: true,
            rewind: true,
            model: true,
            runtime_options: true,
            commands: true,
            permissions: true,
            handoff: true,
            ..RuntimeCapabilities::minimal()
        }
    }

    fn gated_ops(&self) -> &'static [&'static str] {
        &[
            "branch",
            "run_command",
            "command_input",
            "permissions",
            "set_runtime_options",
            "set_model",
            "switch_runtime",
        ]
    }

    async fn probe(&self, _: &Launch) -> Probe {
        match std::env::var_os(SCRIPT_ENV) {
            Some(path) => Probe {
                available: true,
                version: Some("0.0.0-fake".into()),
                path: Some(PathBuf::from(path)),
                reason: None,
            },
            None => Probe::unavailable(format!("{SCRIPT_ENV} is not set")),
        }
    }

    async fn list_models(&self, launch: &Launch) -> Result<ModelCatalogue, String> {
        let probe = self.probe(launch).await;
        if !probe.available {
            return Err(probe
                .reason
                .unwrap_or_else(|| format!("{SCRIPT_ENV} is not set")));
        }
        if let Some(path) = std::env::var_os(LOG_ENV)
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "list_models");
        }
        let models = catalogue();
        let default_model = models.first().map(|model| model.id.clone());
        Ok(ModelCatalogue {
            models,
            default_model,
        })
    }

    fn backend(&self, _: &Launch) -> Result<Box<dyn Backend>, String> {
        let path = std::env::var_os(SCRIPT_ENV).ok_or(format!("{SCRIPT_ENV} is not set"))?;
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("{}: {error}", PathBuf::from(&path).display()))?;
        let script: Value = serde_json::from_str(&text)
            .map_err(|error| format!("{}: {error}", PathBuf::from(&path).display()))?;
        Ok(backend_for_script(
            script,
            std::env::var_os(LOG_ENV).map(PathBuf::from),
        ))
    }
}

pub(crate) fn backend_for_script(script: Value, log: Option<PathBuf>) -> Box<dyn Backend> {
    Box::new(FakeBackend {
        script,
        log,
        events: None,
        next_turn: 0,
        next_steer: 1,
        pending_steers: HashMap::new(),
        shared: Arc::default(),
        model: catalogue().remove(0),
        cwd: PathBuf::new(),
        env: Vec::new(),
    })
}

#[derive(Default)]
struct Shared {
    answers: Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>,
    interrupted: Notify,
}

struct FakeBackend {
    script: Value,
    log: Option<PathBuf>,
    events: Option<mpsc::Sender<BackendEvent>>,
    next_turn: usize,
    next_steer: u64,
    pending_steers: HashMap<u64, tokio::task::JoinHandle<()>>,
    shared: Arc<Shared>,
    model: ModelInfo,
    cwd: PathBuf,
    env: Vec<(String, String)>,
}

fn catalogue() -> Vec<ModelInfo> {
    let model = |id: &str, efforts: &[&str], tiers: &[&str]| ModelInfo {
        provider: "fake".into(),
        id: id.into(),
        context_window: 1000,
        reasoning: efforts.len() > 1,
        thinking_levels: Vec::new(),
        runtime_options: Some(Box::new(RuntimeModelOptions {
            efforts: efforts
                .iter()
                .map(|value| RuntimeOption::new(value))
                .collect(),
            service_tiers: tiers
                .iter()
                .map(|value| RuntimeOption::new(value))
                .collect(),
            default_effort: Some("off".into()),
            default_service_tier: None,
        })),
    };
    vec![
        model(
            "fake-model",
            &["off", "low", "medium", "high"],
            &["fast", "ultra_fast"],
        ),
        model("fake-small", &["off"], &[]),
    ]
}

fn commands() -> Vec<CommandInfo> {
    let info = |name: &str, kind| CommandInfo {
        name: name.into(),
        description: format!("fake {name}"),
        argument_hint: None,
        kind,
    };
    vec![
        info("review", CommandKind::Command),
        info("fake-skill", CommandKind::Skill),
    ]
}

impl FakeBackend {
    fn history_result<T: serde::de::DeserializeOwned>(
        &self,
        operation: &str,
    ) -> Result<NativeOutcome<T>, String> {
        let Some(response) = self.script.get(operation) else {
            return Ok(NativeOutcome::Handoff);
        };
        if let Some(error) = response["error"].as_str() {
            return Err(error.to_owned());
        }
        serde_json::from_value(response["result"].clone())
            .map(NativeOutcome::Native)
            .map_err(|error| format!("{operation}: {error}"))
    }

    fn log(&self, line: &str) {
        if let Some(path) = &self.log
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            // One write per line, so backends that share the log cannot split each other's lines.
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }
}

#[async_trait]
impl Backend for FakeBackend {
    async fn start(
        &mut self,
        params: StartParams,
    ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
        let (tx, rx) = mpsc::channel(256);
        let external_id = params
            .resume
            .clone()
            .unwrap_or_else(|| format!("fake-thread-{}", tiechui_session::new_id()));
        self.log(&format!(
            "start resume={} model={} id={external_id}",
            params.resume.as_deref().unwrap_or("none"),
            params.model.as_deref().unwrap_or("none"),
        ));
        self.cwd = params.cwd.clone();
        self.env = params.env.clone();
        if let Some(model) = catalogue()
            .into_iter()
            .find(|model| Some(&model.id) == params.model.as_ref())
        {
            self.model = model;
        }
        let _ = tx.send(BackendEvent::Models(catalogue())).await;
        let _ = tx.send(BackendEvent::Commands(commands())).await;
        self.events = Some(tx);
        Ok((
            Started {
                resumed: params.resume.is_some(),
                external_id,
                model: self.model.clone(),
                runtime_options: crate::options::resolve(
                    &self.model,
                    &RuntimeOptions::default(),
                    None,
                ),
                held_project_settings: None,
            },
            rx,
        ))
    }

    async fn fork_thread(
        &mut self,
        last_turn_id: Option<&str>,
        at_tip: bool,
    ) -> Result<NativeOutcome<String>, String> {
        self.log(&format!(
            "fork_thread last={} at_tip={at_tip}",
            last_turn_id.unwrap_or("none")
        ));
        self.history_result("fork_thread")
    }

    async fn revert_thread(
        &mut self,
        before_turn_id: &str,
        last_turn_id: Option<&str>,
    ) -> Result<NativeOutcome<()>, String> {
        self.log(&format!(
            "revert_thread before={before_turn_id} last={}",
            last_turn_id.unwrap_or("none")
        ));
        self.history_result("revert_thread")
    }

    async fn start_turn(&mut self, input: &[InputContent]) -> Result<TurnStart, String> {
        let joined: Vec<&str> = input
            .iter()
            .filter_map(|part| match part {
                InputContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if !joined.is_empty() {
            self.log(&format!(
                "start_turn {}",
                serde_json::to_string(&joined.join("\n\n")).unwrap_or_default()
            ));
        }
        let turn = &self.script["turns"][self.next_turn];
        if let Some(id) = turn["pending_start"].as_u64() {
            self.next_turn += 1;
            return Ok(TurnStart::Pending(id));
        }
        let steps = turn["steps"]
            .as_array()
            .cloned()
            .ok_or_else(|| format!("the script has no turn {}", self.next_turn))?;
        self.next_turn += 1;
        let events = self.events.clone().ok_or("the backend is not started")?;
        tokio::spawn(play(
            steps,
            events,
            self.shared.clone(),
            self.cwd.clone(),
            self.env.clone(),
        ));
        Ok(TurnStart::Started)
    }

    async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String> {
        let text: String = input
            .iter()
            .filter_map(|part| match part {
                InputContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        self.log(&format!("steer {text}"));
        if let Some(delay) = self.script["steer_delay_ms"].as_u64() {
            self.pending_steers.retain(|_, task| !task.is_finished());
            let id = self.next_steer;
            self.next_steer += 1;
            let events = self.events.clone().ok_or("the backend is not started")?;
            let reject = self.script["steer"] == "reject";
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let outcome = if reject {
                    SteerOutcome::Rejected("the script rejects steering".into())
                } else {
                    SteerOutcome::Accepted
                };
                let _ = events
                    .send(BackendEvent::SteerResolved { id, outcome })
                    .await;
            });
            self.pending_steers.insert(id, handle);
            return Ok(Steered::Pending(id));
        }
        Ok(if self.script["steer"] == "reject" {
            Steered::Rejected("the script rejects steering".into())
        } else {
            Steered::Accepted
        })
    }

    fn cancel_steer(&mut self, steer_id: u64) -> bool {
        let Some(task) = self.pending_steers.remove(&steer_id) else {
            return false;
        };
        self.log(&format!("cancel_steer {steer_id}"));
        task.abort();
        true
    }

    async fn interrupt(&mut self) -> Result<(), String> {
        self.log("interrupt");
        self.shared.interrupted.notify_waiters();
        self.shared.interrupted.notify_one();
        Ok(())
    }

    async fn answer_approval(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        self.log(&format!(
            "answer {approval_id} {}",
            serde_json::to_value(&decision)
                .ok()
                .and_then(|value| value["kind"].as_str().map(str::to_owned))
                .unwrap_or_default()
        ));
        let waiting = self
            .shared
            .answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(approval_id);
        if let Some(waiting) = waiting {
            let _ = waiting.send(decision);
        }
        Ok(())
    }

    async fn run_command(&mut self, name: &str, arguments: &str) -> Result<CommandAction, String> {
        self.log(&format!("run_command {name} {arguments}"));
        Ok(if name == PERMISSIONS_COMMAND {
            CommandAction::PermissionMode(arguments.trim().to_owned())
        } else {
            CommandAction::Prompt(format!("/{name} {arguments}"))
        })
    }

    async fn command_input(&mut self, name: &str, _: Value) -> Result<(), String> {
        self.log(&format!("command_input {name}"));
        Ok(())
    }

    async fn set_model(&mut self, model: &str) -> Result<ModelInfo, String> {
        self.log(&format!("set_model {model}"));
        self.model = catalogue()
            .into_iter()
            .find(|candidate| candidate.id == model)
            .ok_or_else(|| format!("unknown fake model {model}"))?;
        Ok(self.model.clone())
    }

    async fn set_runtime_options(
        &mut self,
        options: &RuntimeOptions,
    ) -> Result<RuntimeOptions, String> {
        self.log(&format!("set_runtime_options {}", json!(options)));
        Ok(options.clone())
    }

    async fn shutdown(&mut self) {
        self.events = None;
    }
}

struct Player {
    events: mpsc::Sender<BackendEvent>,
    shared: Arc<Shared>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    counter: u64,
    ended: bool,
    idled: bool,
}

async fn play(
    steps: Vec<Value>,
    events: mpsc::Sender<BackendEvent>,
    shared: Arc<Shared>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
) {
    let mut player = Player {
        events,
        shared,
        cwd,
        env,
        counter: 0,
        ended: false,
        idled: false,
    };
    for step in &steps {
        if !player.step(step, None).await {
            return;
        }
    }
    if !player.ended {
        player
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Completed,
                error: None,
                failure: None,
            })
            .await;
    }
    if !player.idled {
        player.send(BackendEvent::Idle).await;
    }
}

type Parent<'a> = Option<(&'a str, &'a str)>;

impl Player {
    async fn send(&self, event: BackendEvent) -> bool {
        self.events.send(event).await.is_ok()
    }

    fn id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}-{}", self.counter)
    }

    fn child(call: &str, agent: &str) -> ChildOf {
        ChildOf {
            parent_call_id: ItemId(call.into()),
            agent_id: agent.into(),
        }
    }

    fn step<'a>(
        &'a mut self,
        step: &'a Value,
        parent: Parent<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            match step["op"].as_str().unwrap_or_default() {
                op @ ("text" | "thinking") => self.play_text(op, step, parent).await,
                "command" => self.play_command(step, parent).await,
                "usage" => self.play_usage(step).await,
                "approval" => self.play_approval(step, parent).await,
                "subagent" => self.play_subagent(step).await,
                op => self.play_control(op, step).await,
            }
        })
    }

    async fn play_usage(&self, step: &Value) -> bool {
        let usage = TokenUsage {
            input: step["input"].as_u64().unwrap_or(0),
            output: step["output"].as_u64().unwrap_or(0),
            ..TokenUsage::default()
        };
        self.send(BackendEvent::Usage(usage)).await
    }

    async fn play_control(&mut self, op: &str, step: &Value) -> bool {
        match op {
            "native_turn" => {
                self.send(BackendEvent::NativeTurnId(
                    step["id"].as_str().map(str::to_owned),
                ))
                .await
            }
            "sleep" => {
                tokio::time::sleep(Duration::from_millis(step["ms"].as_u64().unwrap_or(0))).await;
                true
            }
            "hang" => {
                self.shared.interrupted.notified().await;
                self.ended = true;
                self.send(BackendEvent::TurnCompleted {
                    status: TurnStatus::Interrupted,
                    error: None,
                    failure: None,
                })
                .await;
                false
            }
            "turn_end" => {
                self.ended = true;
                let status = match step["status"].as_str() {
                    Some("failed") => TurnStatus::Failed,
                    Some("interrupted") => TurnStatus::Interrupted,
                    _ => TurnStatus::Completed,
                };
                self.send(BackendEvent::TurnCompleted {
                    status,
                    error: None,
                    failure: None,
                })
                .await
            }
            "idle" => {
                self.idled = true;
                self.send(BackendEvent::Idle).await
            }
            other => {
                self.send(BackendEvent::Error(format!("unknown fake step {other:?}")))
                    .await
            }
        }
    }

    async fn play_text(&mut self, op: &str, step: &Value, parent: Parent<'_>) -> bool {
        let text = step["text"].as_str().unwrap_or_default().to_owned();
        let raw_id = self.id(op);
        if let Some((call, agent)) = parent {
            let id = agents::scoped(agent, &raw_id);
            let item = match op {
                "text" => ScopedKnownItem::AssistantMessage { id, text },
                _ => ScopedKnownItem::Thinking { id, text },
            };
            return self
                .send(BackendEvent::ItemCompleted(BackendItem::child(
                    Self::child(call, agent),
                    item,
                )))
                .await;
        }
        let id = ItemId(raw_id);
        let known = |text: String| match op {
            "text" => KnownItem::AssistantMessage {
                id: id.clone(),
                text,
            },
            _ => KnownItem::Thinking {
                id: id.clone(),
                text,
            },
        };
        let chunks = step["chunks"].as_u64().unwrap_or(1).max(1) as usize;
        let chars: Vec<char> = text.chars().collect();
        if !self
            .send(BackendEvent::ItemStarted(BackendItem::root(known(
                String::new(),
            ))))
            .await
        {
            return false;
        }
        for part in chars.chunks(chars.len().div_ceil(chunks).max(1)) {
            let delta = part.iter().collect();
            if !self
                .send(BackendEvent::ItemDelta {
                    item_id: id.clone(),
                    delta,
                })
                .await
            {
                return false;
            }
        }
        self.send(BackendEvent::ItemCompleted(BackendItem::root(known(text))))
            .await
    }

    async fn play_command(&mut self, step: &Value, parent: Parent<'_>) -> bool {
        let command = step["command"].as_str().unwrap_or_default();
        let call_raw = self.id("call");
        let result_raw = self.id("result");
        let (text, is_error) = if step["exec"].as_bool() == Some(true) {
            exec_fake_command(command, &self.cwd, &self.env).await
        } else {
            (
                step["output"].as_str().unwrap_or_default().to_owned(),
                step["is_error"].as_bool().unwrap_or(false),
            )
        };
        let output = tool_output(&text, is_error, Value::Null);
        if let Some((parent_call, agent)) = parent {
            let call = agents::scoped(agent, &call_raw);
            let result = agents::scoped(agent, &result_raw);
            let child_of = Self::child(parent_call, agent);
            return self
                .send(BackendEvent::ItemCompleted(BackendItem::child(
                    child_of.clone(),
                    ScopedKnownItem::ToolCall {
                        id: call.clone(),
                        name: "bash".into(),
                        arguments: json!({ "command": command }),
                    },
                )))
                .await
                && self
                    .send(BackendEvent::ItemCompleted(BackendItem::child(
                        child_of,
                        ScopedKnownItem::ToolResult {
                            id: result,
                            call_id: call,
                            output,
                            is_error,
                        },
                    )))
                    .await;
        }
        let call = ItemId(call_raw);
        let result = ItemId(result_raw);
        self.send(BackendEvent::ItemCompleted(BackendItem::root(
            KnownItem::ToolCall {
                id: call.clone(),
                name: "bash".into(),
                arguments: json!({ "command": command }),
            },
        )))
        .await
            && self
                .send(BackendEvent::ItemCompleted(BackendItem::root(
                    KnownItem::ToolResult {
                        id: result,
                        call_id: call,
                        output,
                        is_error,
                        deferred: false,
                        total_bytes: None,
                    },
                )))
                .await
    }

    async fn play_approval(&mut self, step: &Value, parent: Parent<'_>) -> bool {
        let id = self.id("approval");
        let (tx, rx) = oneshot::channel();
        self.shared
            .answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), tx);
        let request = ApprovalRequest::Permission {
            actor: step["agent"].as_str().map(Into::into),
            call_id: self.id("call"),
            tool: step["tool"].as_str().unwrap_or("bash").into(),
            arguments: step.get("arguments").cloned().unwrap_or(Value::Null),
            surface: "command".into(),
            values: step["values"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect(),
            matched_pattern: None,
            origin: "fake".into(),
            session_patterns: vec![],
            preview: None,
            reason: None,
        };
        if !self
            .send(BackendEvent::Approval {
                id: id.clone(),
                request,
            })
            .await
        {
            return false;
        }
        let decision = tokio::select! {
            decision = rx => decision.ok(),
            () = self.shared.interrupted.notified() => {
                self.send(BackendEvent::TurnCompleted {
                    status: TurnStatus::Interrupted,
                    error: None,
                    failure: None,
                }).await;
                self.ended = true;
                return false;
            }
        };
        let kind = decision
            .and_then(|decision| serde_json::to_value(decision).ok())
            .and_then(|value| value["kind"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "cancelled".into());
        let text = json!({ "op": "text", "text": format!("approval: {kind}") });
        self.step(&text, parent).await
    }

    async fn play_subagent(&mut self, step: &Value) -> bool {
        let agent = step["id"].as_str().unwrap_or("agent").to_owned();
        let name = step["name"].as_str().map(str::to_owned);
        let call = ItemId(format!("spawn-{agent}"));
        let update = |state, message: Option<String>| {
            BackendEvent::Subagent(SubagentUpdate {
                agent_id: agent.clone(),
                parent_call_id: call.clone(),
                name: name.clone(),
                state,
                message,
            })
        };
        let phase = step["phase"].as_str().unwrap_or("full");
        let spawned = phase == "output"
            || self.send_spawn(&agent, name.as_deref(), &call).await
                && self.send(update(SubagentState::Running, None)).await;
        if !spawned {
            return false;
        }
        if phase == "spawn" {
            return true;
        }
        for child in step["steps"].as_array().into_iter().flatten() {
            if !self
                .step(child, Some((call.0.as_str(), agent.as_str())))
                .await
            {
                return false;
            }
        }
        self.send(update(final_state(step), None)).await
    }

    async fn send_spawn(&self, agent: &str, name: Option<&str>, call: &ItemId) -> bool {
        self.send(BackendEvent::ItemCompleted(BackendItem::root(
            KnownItem::ToolCall {
                id: call.clone(),
                name: "spawn_agent".into(),
                arguments: json!({ "agent": agent, "name": name }),
            },
        )))
        .await
            && self
                .send(BackendEvent::ItemCompleted(BackendItem::root(
                    KnownItem::ToolResult {
                        id: ItemId(format!("spawn-{agent}-result")),
                        call_id: call.clone(),
                        output: tool_output("spawned", false, Value::Null),
                        is_error: false,
                        deferred: false,
                        total_bytes: None,
                    },
                )))
                .await
    }
}

fn final_state(step: &Value) -> SubagentState {
    match step["final"].as_str() {
        Some("failed") => SubagentState::Failed,
        Some("interrupted") => SubagentState::Interrupted,
        Some("waiting") => SubagentState::Waiting,
        Some("running") => SubagentState::Running,
        _ => SubagentState::Completed,
    }
}

async fn exec_fake_command(
    command: &str,
    cwd: &std::path::Path,
    env: &[(String, String)],
) -> (String, bool) {
    let shell = match tiechui_exec::resolve_shell() {
        Ok(shell) => shell,
        Err(error) => return (error.to_string(), true),
    };
    let run_dir = if cwd.is_dir() {
        cwd
    } else {
        std::path::Path::new(".")
    };
    let spawned =
        crate::process::Process::spawn_env(&shell, &["-c", command], run_dir, None, |_| false, env);
    let mut proc = match spawned {
        Ok(proc) => proc,
        Err(error) => return (error.to_string(), true),
    };
    drop(proc.stdin.take());
    collect_fake_output(&mut proc).await
}

async fn collect_fake_output(proc: &mut crate::process::Process) -> (String, bool) {
    use tokio::io::AsyncReadExt;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut out) = proc.stdout.take() {
        let _ = out.read_to_end(&mut stdout).await;
    }
    if let Some(mut err) = proc.stderr.take() {
        let _ = err.read_to_end(&mut stderr).await;
    }
    let ok = proc.child.wait().await.is_ok_and(|s| s.success());
    let mut combined = String::from_utf8_lossy(&stdout).into_owned();
    if !stderr.is_empty() {
        combined.push_str(&String::from_utf8_lossy(&stderr));
    }
    (combined, !ok)
}
