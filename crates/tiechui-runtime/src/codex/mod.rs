//! Codex (`codex app-server`): the probe, and a backend that speaks its JSON-RPC over stdio.
//!
//! One `codex app-server` process serves one thread. Threads of Codex's own sub-agents share the
//! connection; their frames never touch the root thread's turn (see `translate`).
//!
//! Each `turn/start` carries the selected model, runtime options and permission mode.

mod goal;
mod items;
mod translate;
mod wire;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalDecision, CommandInfo, InputContent, ModelInfo, PERMISSIONS_COMMAND,
    RuntimeCapabilities, RuntimeLimitWindow, RuntimeOptions,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backend::{
    BUILTIN_MCP_TOKEN_ENV, Backend, BackendEvent, BuiltinMcpConfig, CommandAction, NativeOutcome,
    StartParams, Started, SteerOutcome, Steered, TurnStart,
};
use crate::process::{self, Process, StderrTail, overridable, seconds};
use crate::registry::{
    Driver, Launch, ModelCatalogue, Probe, at_least, parse_version, probe_at_least,
    resolve_in_path, too_old,
};
use crate::rpc::{CallError, Incoming, Rpc, RpcError};
use items::Policy;
use translate::{ClosingFork, Shared, Translator};

/// The oldest Codex the driver supports: the oldest one whose frames were recorded for it
/// (0.156.1, which has `turn/steer`, `thread/resume` without turns and sub-agent items). The
/// newest verified live is 0.171.0.
pub const MIN_VERSION: &str = "0.156.1";

/// First release with both `thread/fork.lastTurnId` and `thread/revert` (experimental
/// until 0.151.0). The driver enables experimentalApi and still requires MIN_VERSION.
const MIN_HISTORY_VERSION: &str = "0.148.0";
/// Earlier releases can acknowledge an interrupt with an unrelated turn's terminal event
/// (openai/codex#62066). Only reverts with an outstanding child turn need this fix.
const MIN_TARGETED_INTERRUPT_VERSION: &str = "0.171.0";

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// `thread/start` and `thread/resume` load models, MCP servers and history.
const THREAD_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_ID_WAIT: Duration = Duration::from_secs(5);

const HANDSHAKE_TIMEOUT_ENV: &str = "CHUI_CODEX_HANDSHAKE_TIMEOUT_MS";
const REQUEST_TIMEOUT_ENV: &str = "CHUI_CODEX_REQUEST_TIMEOUT_MS";

#[derive(Debug, Clone, Copy)]
struct Timeouts {
    handshake: Duration,
    thread: Duration,
    request: Duration,
}

impl Timeouts {
    fn current() -> Self {
        Self {
            handshake: overridable(HANDSHAKE_TIMEOUT, HANDSHAKE_TIMEOUT_ENV),
            thread: overridable(THREAD_TIMEOUT, HANDSHAKE_TIMEOUT_ENV),
            request: overridable(REQUEST_TIMEOUT, REQUEST_TIMEOUT_ENV),
        }
    }
}

fn debug(message: &str) {
    process::debug("codex", message);
}

pub struct CodexDriver;

#[async_trait]
impl Driver for CodexDriver {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn label(&self) -> &'static str {
        "Codex"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            branch: true,
            fork: true,
            rewind: true,
            retry: true,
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
            "retry",
            "run_command",
            "command_input",
            "permissions",
            "set_runtime_options",
            "set_model",
            "switch_runtime",
        ]
    }

    async fn probe(&self, launch: &Launch) -> Probe {
        probe_at_least("codex", MIN_VERSION, launch).await
    }

    async fn list_models(&self, launch: &Launch) -> Result<ModelCatalogue, String> {
        list_codex_models(launch, Timeouts::current()).await
    }

    async fn read_limits(
        &self,
        launch: &Launch,
    ) -> Result<Option<Vec<RuntimeLimitWindow>>, String> {
        read_codex_limits(launch, Timeouts::current())
            .await
            .map(Some)
    }

    fn backend(&self, launch: &Launch) -> Result<Box<dyn Backend>, String> {
        Ok(Box::new(CodexBackend {
            launch: launch.clone(),
            timeouts: Timeouts::current(),
            run: None,
            events_tx: None,
            resume_thread: None,
            history: HistorySupport::Handoff,
            policy: Policy::of(None),
            visuals: None,
            cwd: String::new(),
            env: Vec::new(),
            builtin_mcp: None,
            model: None,
            runtime_options: RuntimeOptions::default(),
            catalogue: Vec::new(),
            skills: Vec::new(),
            goals_available: false,
        }))
    }
}

struct Run {
    process: Arc<AsyncMutex<Option<Process>>>,
    rpc: Arc<Rpc>,
    shared: Arc<Shared>,
    events: mpsc::WeakSender<BackendEvent>,
    tasks: Vec<JoinHandle<()>>,
}

impl Run {
    fn spawn(&mut self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.retain(|task| !task.is_finished());
        self.tasks.push(tokio::spawn(future));
    }

    async fn release_fork(&self, thread: &str, deadline: Instant) -> Result<(), String> {
        let (closed, received) = oneshot::channel();
        *self.shared.closing_fork() = Some(ClosingFork {
            thread: thread.to_owned(),
            closed,
        });
        let result = async {
            let response = self
                .rpc
                .call(
                    "thread/unsubscribe",
                    json!({"threadId": thread}),
                    deadline.saturating_duration_since(Instant::now()),
                )
                .await
                .map_err(|error| error.describe("codex", "thread/unsubscribe"))?;
            serde_json::from_value::<wire::ThreadUnsubscribeResponse>(response)
                .map_err(|error| format!("codex thread/unsubscribe response: {error}"))?;
            tokio::time::timeout_at(deadline, received)
                .await
                .map_err(|_| format!("codex thread/closed timed out for fork {thread}"))?
                .map_err(|_| format!("codex exited before thread/closed for fork {thread}"))
        }
        .await;
        self.shared.closing_fork().take();
        result
    }

    async fn interrupt_agent_turns(&self, timeout: Duration) -> Result<(), String> {
        while let Some((thread, turn)) = self.shared.begin_agent_interrupt() {
            if let Err(error) = self
                .rpc
                .call(
                    "turn/interrupt",
                    json!({"threadId": thread, "turnId": turn}),
                    timeout,
                )
                .await
            {
                self.shared.cancel_agent_interrupt(&thread, &turn);
                return Err(error.describe("codex", "turn/interrupt"));
            }
        }
        Ok(())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

struct PendingSteerDispatch {
    rpc: Arc<Rpc>,
    shared: Arc<Shared>,
    events: mpsc::WeakSender<BackendEvent>,
    cancel: CancellationToken,
    thread: String,
    generation: u64,
    rpc_id: i64,
    steer_id: u64,
    payload: Vec<Value>,
    timeout: Duration,
}

enum TurnWait {
    Active(String),
    Ended,
    Closed,
    TimedOut,
}

async fn wait_for_turn_id(shared: &Shared, generation: u64, timeout: Duration) -> TurnWait {
    let mut turns = shared.turn.subscribe();
    let waited = tokio::time::timeout(
        timeout,
        turns.wait_for(|state| {
            state.generation != generation || state.active.is_some() || !state.awaiting_turn_started
        }),
    )
    .await;
    match waited {
        Ok(Ok(state)) if state.generation == generation => match state.active.clone() {
            Some(turn) => TurnWait::Active(turn),
            None => TurnWait::Ended,
        },
        Ok(Ok(_)) => TurnWait::Ended,
        Ok(Err(_)) => TurnWait::Closed,
        Err(_) => TurnWait::TimedOut,
    }
}

impl PendingSteerDispatch {
    async fn run(self) {
        let waited = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return,
            waited = wait_for_turn_id(&self.shared, self.generation, self.timeout) => waited,
        };
        if !self.shared.claim_waiting_steer(self.steer_id) {
            return;
        }
        let turn = match waited {
            TurnWait::Active(turn) => turn,
            TurnWait::Ended => {
                send_steer_outcome(
                    &self.events,
                    self.steer_id,
                    SteerOutcome::Rejected("no turn is running".into()),
                )
                .await;
                return;
            }
            TurnWait::Closed => return,
            TurnWait::TimedOut => {
                send_steer_outcome(
                    &self.events,
                    self.steer_id,
                    SteerOutcome::Rejected(CallError::Timeout.describe("codex", "turn/steer")),
                )
                .await;
                return;
            }
        };
        self.shared.insert_pending_steer(self.rpc_id, self.steer_id);
        if let Err(error) = self
            .rpc
            .write_request(
                self.rpc_id,
                "turn/steer",
                json!({
                    "threadId": self.thread,
                    "expectedTurnId": turn,
                    "input": self.payload,
                }),
            )
            .await
        {
            send_steer_outcome(
                &self.events,
                self.steer_id,
                SteerOutcome::Unconfirmed(CallError::Closed(error).describe("codex", "turn/steer")),
            )
            .await;
            return;
        }
        wait_steer_timeout(self.shared, self.events, self.rpc_id, self.timeout).await;
    }
}

async fn send_steer_outcome(
    events: &mpsc::WeakSender<BackendEvent>,
    id: u64,
    outcome: SteerOutcome,
) {
    if let Some(events) = events.upgrade() {
        let _ = events
            .send(BackendEvent::SteerResolved { id, outcome })
            .await;
    }
}

async fn watch_turn_start_timeout(
    shared: Arc<Shared>,
    events: mpsc::WeakSender<BackendEvent>,
    rpc: Arc<Rpc>,
    process: Arc<AsyncMutex<Option<Process>>>,
    rpc_id: i64,
    generation: u64,
    timeout: Duration,
) {
    tokio::time::sleep(timeout).await;
    if shared.take_pending_turn_start(rpc_id).is_none() || !shared.fail_unstarted_turn(generation) {
        return;
    }
    shared.mark_isolated();
    rpc.close();
    if let Some(proc) = process.lock().await.take() {
        proc.close().await;
    }
    if let Some(events) = events.upgrade() {
        let _ = events
            .send(BackendEvent::TurnStartFailed {
                id: generation,
                error: CallError::Timeout.describe("codex", "turn/start"),
                rejected: false,
            })
            .await;
    }
}

async fn wait_steer_timeout(
    shared: Arc<Shared>,
    events: mpsc::WeakSender<BackendEvent>,
    rpc_id: i64,
    timeout: Duration,
) {
    tokio::time::sleep(timeout).await;
    if let Some(steer_id) = shared.pending_steer(rpc_id) {
        send_steer_outcome(
            &events,
            steer_id,
            SteerOutcome::Unconfirmed(CallError::Timeout.describe("codex", "turn/steer")),
        )
        .await;
    }
}

async fn await_turn_and_interrupt(
    rpc: Arc<Rpc>,
    shared: Arc<Shared>,
    events: mpsc::WeakSender<BackendEvent>,
    thread: String,
    generation: u64,
) {
    let waited = wait_for_turn_id(&shared, generation, TURN_ID_WAIT).await;
    shared.finish_waiting_interrupt();
    let turn = match waited {
        TurnWait::Active(turn) => turn,
        TurnWait::Ended | TurnWait::Closed => return,
        TurnWait::TimedOut => {
            if let Some(events) = events.upgrade() {
                let _ = events
                    .send(BackendEvent::Error("the turn did not report its id".into()))
                    .await;
            }
            return;
        }
    };
    let rpc_id = rpc.next_id();
    shared.insert_pending_interrupt(rpc_id);
    if let Err(error) = rpc
        .write_request(
            rpc_id,
            "turn/interrupt",
            json!({"threadId": thread, "turnId": turn}),
        )
        .await
    {
        shared.take_pending_interrupt(rpc_id);
        if let Some(events) = events.upgrade() {
            let _ = events
                .send(BackendEvent::Error(
                    CallError::Closed(error).describe("codex", "turn/interrupt"),
                ))
                .await;
        }
    }
}

enum HistorySupport {
    Handoff,
    ForkOnly,
    ForkAndRevert { targeted_interrupts: bool },
}

struct CodexBackend {
    launch: Launch,
    timeouts: Timeouts,
    run: Option<Run>,
    events_tx: Option<mpsc::Sender<BackendEvent>>,
    resume_thread: Option<String>,
    history: HistorySupport,
    policy: Policy,
    visuals: Option<tiechui_session::SessionVisuals>,
    cwd: String,
    env: Vec<(String, String)>,
    builtin_mcp: Option<BuiltinMcpConfig>,
    model: Option<String>,
    runtime_options: RuntimeOptions,
    catalogue: Vec<wire::Model>,
    skills: Vec<CommandInfo>,
    goals_available: bool,
}

impl CodexBackend {
    fn running(&self) -> Result<&Run, String> {
        self.run
            .as_ref()
            .ok_or_else(|| "codex is not running".into())
    }

    fn running_mut(&mut self) -> Result<&mut Run, String> {
        self.run
            .as_mut()
            .ok_or_else(|| "codex is not running".into())
    }

    fn thread_params<'a>(&'a self, thread_id: Option<&'a str>) -> wire::ThreadParams<'a> {
        wire::ThreadParams {
            thread_id,
            cwd: &self.cwd,
            model: self.model.as_deref(),
            approval_policy: self.policy.approval,
            approvals_reviewer: self.policy.reviewer,
            sandbox: self.policy.sandbox,
            exclude_turns: thread_id.map(|_| true),
        }
    }

    async fn connect(
        &mut self,
        resume: Option<&str>,
    ) -> Result<(wire::ThreadResponse, bool), String> {
        let run = self.running()?;
        let version = self.initialize(&run.rpc, &run.shared).await?;
        let (value, resumed) = self.open_thread(&run.rpc, resume).await?;
        let thread: wire::ThreadResponse = serde_json::from_value(value)
            .map_err(|error| format!("codex thread response: {error}"))?;
        *run.shared.thread.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(thread.thread.id.clone());
        run.shared.set_model_provider(thread.model_provider.clone());
        self.history = match version.filter(|v| at_least(v, MIN_HISTORY_VERSION)) {
            None => HistorySupport::Handoff,
            Some(_) if thread.thread.history_mode == wire::HistoryMode::Legacy => {
                HistorySupport::ForkOnly
            }
            Some(version) => HistorySupport::ForkAndRevert {
                targeted_interrupts: at_least(&version, MIN_TARGETED_INTERRUPT_VERSION),
            },
        };
        self.resume_thread = Some(thread.thread.id.clone());
        Ok((thread, resumed))
    }

    async fn handshake(&mut self, params: &StartParams) -> Result<Started, String> {
        let (thread, resumed) = self.connect(params.resume.as_deref()).await?;
        let run = self.running()?;
        let (rpc, events) = (run.rpc.clone(), run.events.clone());
        let thread_model = if thread.model.is_empty() {
            self.model.as_deref().unwrap_or("codex")
        } else {
            &thread.model
        };
        self.catalogue = self.list_models(&rpc).await;
        let model = self
            .find_model(thread_model)
            .map(items::model_info)
            .unwrap_or_else(|| crate::options::model_without_options("codex", thread_model, 0));
        self.runtime_options = crate::options::resolve(
            &model,
            &RuntimeOptions {
                effort: thread.reasoning_effort,
                service_tier: thread.service_tier,
            },
            None,
        );
        self.skills = self.list_skills(&rpc).await;
        let models: Vec<ModelInfo> = self
            .catalogue
            .iter()
            .filter(|model| !model.hidden)
            .map(items::model_info)
            .collect();
        if let Some(events) = events.upgrade() {
            if !models.is_empty() {
                let _ = events.send(BackendEvent::Models(models)).await;
            }
            self.refresh_commands(&events).await;
        }
        Ok(Started {
            external_id: thread.thread.id,
            resumed,
            model,
            runtime_options: self.runtime_options.clone(),
            held_project_settings: None,
        })
    }

    async fn list_models(&self, rpc: &Rpc) -> Vec<wire::Model> {
        match fetch_models(rpc, self.timeouts.request).await {
            Ok(models) => models,
            Err(error) => {
                debug(&error);
                Vec::new()
            }
        }
    }

    async fn list_skills(&self, rpc: &Rpc) -> Vec<CommandInfo> {
        let listed = rpc
            .call(
                "skills/list",
                json!({"cwds": [self.cwd]}),
                self.timeouts.request,
            )
            .await
            .map_err(|error| error.describe("codex", "skills/list"))
            .and_then(|value| {
                serde_json::from_value::<wire::SkillList>(value)
                    .map_err(|error| format!("codex skills/list response: {error}"))
            });
        match listed {
            Ok(list) => items::skill_commands(list.data),
            Err(error) => {
                debug(&error);
                Vec::new()
            }
        }
    }

    fn find_model(&self, name: &str) -> Option<&wire::Model> {
        self.catalogue
            .iter()
            .find(|model| model.id == name || model.model == name)
    }

    fn input(&self, content: &[InputContent]) -> Vec<Value> {
        let content: Vec<InputContent> = content
            .iter()
            .map(|part| match part {
                InputContent::Text { text } => InputContent::Text {
                    text: items::skill_mentions(text, &self.skills),
                },
                image => image.clone(),
            })
            .collect();
        wire::user_input(&content)
    }

    async fn initialize(&self, rpc: &Rpc, shared: &Shared) -> Result<Option<String>, String> {
        let timeouts = self.timeouts;
        let (_, initialized) = rpc
            .send("initialize", wire::initialize_params())
            .await
            .map_err(|error| error.describe("codex", "initialize"))?;
        tokio::time::timeout(timeouts.handshake, shared.first_frame.notified())
            .await
            .map_err(|_| {
                format!(
                    "codex app-server timed out: no output within {} of starting",
                    seconds(timeouts.handshake)
                )
            })?;
        let response = tokio::time::timeout(timeouts.handshake, initialized)
            .await
            .map_err(|_| {
                format!(
                    "codex app-server timed out: no answer to initialize within {}",
                    seconds(timeouts.handshake)
                )
            })?
            .map_err(|_| "codex exited before it answered initialize".to_owned())?
            .map_err(|error| format!("codex initialize: {}", error.message))?;
        let agent = response["userAgent"].as_str().unwrap_or_default();
        let version = parse_version(agent);
        if let Some(version) = &version
            && let Some(reason) = too_old("codex", version, MIN_VERSION)
        {
            return Err(reason);
        }
        rpc.notify("initialized").await?;
        if let Some(visuals) = &self.visuals {
            let plugin = crate::visuals::install_plugin(visuals).await?;
            rpc.call(
                "skills/extraRoots/set",
                json!({"extraRoots": [plugin.join("skills")]}),
                timeouts.request,
            )
            .await
            .map_err(|error| error.describe("codex", "skills/extraRoots/set"))?;
        }
        Ok(version)
    }

    async fn open_thread(
        &self,
        rpc: &Rpc,
        resume: Option<&str>,
    ) -> Result<(serde_json::Value, bool), String> {
        let timeouts = self.timeouts;
        if let Some(id) = resume {
            match rpc
                .call(
                    "thread/resume",
                    self.thread_params(Some(id)),
                    timeouts.thread,
                )
                .await
            {
                Ok(value) => return Ok((value, true)),
                Err(CallError::Rpc(error)) if is_rollout_not_found(&error) => {
                    debug(&format!(
                        "thread/resume found no rollout: {}",
                        error.message
                    ));
                }
                Err(error) => return Err(error.describe("codex", "thread/resume")),
            }
        }
        let value = rpc
            .call("thread/start", self.thread_params(None), timeouts.thread)
            .await
            .map_err(|error| error.describe("codex", "thread/start"))?;
        Ok((value, false))
    }

    fn thread_id(&self) -> Result<String, String> {
        self.running()?
            .shared
            .root()
            .ok_or_else(|| "codex has no thread yet".into())
    }

    fn spawn_run(&mut self, events: mpsc::Sender<BackendEvent>) -> Result<(), String> {
        let binary =
            resolve_in_path("codex", self.launch.path.as_deref()).ok_or("codex is not on PATH")?;
        let (owned_args, env) = spawn_args_and_env(&self.env, self.builtin_mcp.as_ref());
        let args: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        let mut process = Process::spawn_env(
            &binary,
            &args,
            std::path::Path::new(&self.cwd),
            self.launch.path.as_ref(),
            |_| false,
            &env,
        )
        .map_err(|error| format!("cannot start {}: {error}", binary.display()))?;
        let (stdin, stdout, stderr) = process.take_stdio("codex")?;
        let rpc = Arc::new(Rpc::new(stdin, "codex", false));
        let shared = Arc::new(Shared::default());
        let tail = StderrTail::default();
        let weak = events.downgrade();
        let (frames, inbound) = mpsc::channel(256);
        let translator = Translator::new(shared.clone(), rpc.clone(), events, tail.clone());
        let tasks = vec![
            tokio::spawn(process::read_frames("codex", stdout, frames)),
            tokio::spawn(process::read_stderr("codex", stderr, tail)),
            tokio::spawn(translator.run(inbound)),
        ];
        self.run = Some(Run {
            process: Arc::new(AsyncMutex::new(Some(process))),
            rpc,
            shared,
            events: weak,
            tasks,
        });
        Ok(())
    }

    async fn isolate_run(&mut self) {
        if let Some(run) = self.run.take() {
            run.shared.mark_isolated();
            for task in &run.tasks {
                task.abort();
            }
            run.rpc.close();
            if let Some(process) = run.process.lock().await.take() {
                process.close().await;
            }
        }
    }

    async fn respawn_resuming(&mut self) -> Result<(), String> {
        self.isolate_run().await;
        let events = self
            .events_tx
            .clone()
            .ok_or_else(|| "codex is not running".to_owned())?;
        self.spawn_run(events.clone())?;
        let resume = self.resume_thread.clone();
        if let Err(error) = self.connect(resume.as_deref()).await {
            self.isolate_run().await;
            return Err(error);
        }
        self.refresh_commands(&events).await;
        Ok(())
    }
}

#[async_trait]
impl Backend for CodexBackend {
    async fn start(
        &mut self,
        params: StartParams,
    ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
        if self.run.is_some() {
            return Err("codex is already running".into());
        }
        self.policy = Policy::of(params.mode.as_deref());
        self.visuals = params.visuals.clone();
        self.cwd = params.cwd.display().to_string();
        self.env = params.env.clone();
        self.builtin_mcp = params.builtin_mcp.clone();
        self.model = params.model.clone();
        let (events, received) = mpsc::channel(1024);
        self.events_tx = Some(events.clone());
        if let Err(error) = self.spawn_run(events) {
            self.events_tx = None;
            return Err(error);
        }
        match self.handshake(&params).await {
            Ok(started) => Ok((started, received)),
            Err(error) => {
                self.shutdown().await;
                Err(error)
            }
        }
    }

    async fn fork_thread(
        &mut self,
        last_turn_id: Option<&str>,
        at_tip: bool,
    ) -> Result<NativeOutcome<String>, String> {
        if matches!(self.history, HistorySupport::Handoff) || (last_turn_id.is_none() && !at_tip) {
            return Ok(NativeOutcome::Handoff);
        }
        let run = self.running()?;
        let params = wire::ThreadForkParams {
            thread_id: &self.thread_id()?,
            last_turn_id,
            exclude_turns: true,
            config: json!({"thread_unload_delay_secs": 0}),
        };
        let deadline = Instant::now() + self.timeouts.thread;
        let value = run
            .rpc
            .call("thread/fork", params, self.timeouts.thread)
            .await
            .map_err(|error| error.describe("codex", "thread/fork"))?;
        let fork: wire::ThreadResponse = serde_json::from_value(value)
            .map_err(|error| format!("codex thread/fork response: {error}"))?;
        run.release_fork(&fork.thread.id, deadline).await?;
        Ok(NativeOutcome::Native(fork.thread.id))
    }

    async fn revert_thread(
        &mut self,
        before_turn_id: &str,
        _last_turn_id: Option<&str>,
    ) -> Result<NativeOutcome<()>, String> {
        let HistorySupport::ForkAndRevert {
            targeted_interrupts,
        } = self.history
        else {
            return Ok(NativeOutcome::Handoff);
        };
        let run = self.running()?;
        if targeted_interrupts {
            run.interrupt_agent_turns(self.timeouts.request).await?;
        } else if run.shared.has_agent_turns() {
            return Ok(NativeOutcome::Handoff);
        }
        let params = wire::ThreadRevertParams {
            thread_id: &self.thread_id()?,
            before_turn_id,
        };
        run.rpc
            .call("thread/revert", params, self.timeouts.thread)
            .await
            .map_err(|error| error.describe("codex", "thread/revert"))?;
        Ok(NativeOutcome::Native(()))
    }

    async fn start_turn(&mut self, input: &[InputContent]) -> Result<TurnStart, String> {
        self.start_turn_with_handoff(input, None).await
    }

    async fn start_turn_with_handoff(
        &mut self,
        input: &[InputContent],
        handoff: Option<&str>,
    ) -> Result<TurnStart, String> {
        if self.run.as_ref().is_none_or(|run| run.shared.is_isolated()) {
            self.respawn_resuming().await?;
        }
        let thread = self.thread_id()?;
        let mut wire_input = Vec::new();
        if let Some(handoff) = handoff.filter(|text| !text.is_empty()) {
            wire_input.push(json!({ "type": "text", "text": handoff }));
        }
        wire_input.extend(self.input(input));
        let params = serde_json::to_value(wire::TurnStartParams {
            thread_id: &thread,
            input: wire_input,
            cwd: &self.cwd,
            model: self.model.as_deref(),
            approval_policy: self.policy.approval,
            approvals_reviewer: self.policy.reviewer,
            sandbox_policy: self.policy.sandbox_policy(self.visuals.as_ref())?,
            effort: self.runtime_options.effort.as_deref(),
            service_tier: self.runtime_options.service_tier.as_deref(),
            summary: "auto",
        })
        .map_err(|error| error.to_string())?;
        let timeout = self.timeouts.request;
        let run = self.running_mut()?;
        let rpc_id = run.rpc.next_id();
        let generation = run.shared.begin_turn_start(rpc_id);
        if let Err(error) = run.rpc.write_request(rpc_id, "turn/start", params).await {
            run.shared.abort_turn_start(rpc_id, generation);
            return Ok(TurnStart::Unconfirmed(
                CallError::Closed(error).describe("codex", "turn/start"),
            ));
        }
        run.spawn(watch_turn_start_timeout(
            run.shared.clone(),
            run.events.clone(),
            run.rpc.clone(),
            run.process.clone(),
            rpc_id,
            generation,
            timeout,
        ));
        Ok(TurnStart::Pending(generation))
    }

    async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String> {
        let thread = self.thread_id()?;
        let payload = self.input(input);
        let timeout = self.timeouts.request;
        let run = self.running_mut()?;
        let state = run.shared.turn.borrow().clone();
        let rpc_id = run.rpc.next_id();
        let steer_id = rpc_id as u64;
        if let Some(turn) = state.active {
            run.shared.insert_pending_steer(rpc_id, steer_id);
            if let Err(error) = run
                .rpc
                .write_request(
                    rpc_id,
                    "turn/steer",
                    json!({"threadId": thread, "expectedTurnId": turn, "input": payload}),
                )
                .await
            {
                return Ok(Steered::Unconfirmed {
                    id: steer_id,
                    reason: CallError::Closed(error).describe("codex", "turn/steer"),
                });
            }
            let (shared, events) = (run.shared.clone(), run.events.clone());
            run.spawn(wait_steer_timeout(shared, events, rpc_id, timeout));
            return Ok(Steered::Pending(steer_id));
        }
        if !state.awaiting_turn_started {
            return Ok(Steered::Rejected("no turn is running".into()));
        }
        let cancel = run.shared.register_waiting_steer(steer_id);
        let dispatch = PendingSteerDispatch {
            rpc: run.rpc.clone(),
            shared: run.shared.clone(),
            events: run.events.clone(),
            cancel,
            thread,
            generation: state.generation,
            rpc_id,
            steer_id,
            payload,
            timeout,
        };
        run.spawn(dispatch.run());
        Ok(Steered::Pending(steer_id))
    }

    fn cancel_steer(&mut self, steer_id: u64) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.shared.cancel_steer(steer_id))
    }

    async fn interrupt(&mut self) -> Result<(), String> {
        if self.run.as_ref().is_none_or(|run| run.shared.is_isolated()) {
            return Ok(());
        }
        let thread = self.thread_id()?;
        let run = self.running_mut()?;
        let state = run.shared.turn.borrow().clone();
        if let Some(turn) = state.active {
            let rpc_id = run.rpc.next_id();
            run.shared.insert_pending_interrupt(rpc_id);
            if let Err(error) = run
                .rpc
                .write_request(
                    rpc_id,
                    "turn/interrupt",
                    json!({"threadId": thread, "turnId": turn}),
                )
                .await
            {
                run.shared.take_pending_interrupt(rpc_id);
                return Err(CallError::Closed(error).describe("codex", "turn/interrupt"));
            }
            return Ok(());
        }
        if !state.awaiting_turn_started {
            return Ok(());
        }
        run.shared.begin_waiting_interrupt();
        let (rpc, shared, events) = (run.rpc.clone(), run.shared.clone(), run.events.clone());
        run.spawn(await_turn_and_interrupt(
            rpc,
            shared,
            events,
            thread,
            state.generation,
        ));
        Ok(())
    }

    async fn abandon_turn(&mut self) {
        let should_isolate = self
            .run
            .as_ref()
            .is_some_and(|run| run.shared.abandon_turn());
        if should_isolate {
            self.isolate_run().await;
        }
    }

    async fn answer_approval(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        let Some(run) = &self.run else {
            return Ok(());
        };
        let Some(pending) = run.shared.take_approval(approval_id) else {
            return Ok(());
        };
        run.rpc
            .respond(pending.rpc_id(), pending.response(&decision))
            .await
    }

    async fn run_command(&mut self, name: &str, arguments: &str) -> Result<CommandAction, String> {
        if name == PERMISSIONS_COMMAND {
            self.policy = Policy::of(Some(arguments.trim()));
            return Ok(CommandAction::PermissionMode(self.policy.mode.into()));
        }
        if name == "goal" && self.goals_available {
            return self.goal_command(arguments).await;
        }
        if !self.skills.iter().any(|skill| skill.name == name) {
            return Err(format!("codex has no skill {name}"));
        }
        let arguments = arguments.trim();
        Ok(CommandAction::Prompt(if arguments.is_empty() {
            format!("${name}")
        } else {
            format!("${name} {arguments}")
        }))
    }

    async fn command_input(&mut self, name: &str, _: Value) -> Result<(), String> {
        Err(format!("codex takes no command input (for {name})"))
    }

    async fn set_model(&mut self, model: &str) -> Result<ModelInfo, String> {
        let chosen = self
            .find_model(model)
            .ok_or_else(|| format!("codex does not list model {model}"))?;
        let info = items::model_info(chosen);
        self.model = Some(chosen.model.clone());
        Ok(info)
    }

    async fn set_runtime_options(
        &mut self,
        options: &RuntimeOptions,
    ) -> Result<RuntimeOptions, String> {
        self.runtime_options = options.clone();
        Ok(options.clone())
    }

    async fn shutdown(&mut self) {
        self.events_tx = None;
        self.isolate_run().await;
    }
}

async fn fetch_models(rpc: &Rpc, timeout: Duration) -> Result<Vec<wire::Model>, String> {
    const MAX_PAGES: usize = 32;
    let mut models = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        let value = rpc
            .call("model/list", params, timeout)
            .await
            .map_err(|error| error.describe("codex", "model/list"))?;
        let page: wire::ModelPage = serde_json::from_value(value)
            .map_err(|error| format!("codex model/list response: {error}"))?;
        models.extend(page.data);
        match page.next_cursor.filter(|next| !next.is_empty()) {
            Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
            _ => break,
        }
    }
    Ok(models)
}

async fn forward_probe_rpc(mut frames: mpsc::Receiver<Vec<u8>>, rpc: Arc<Rpc>) {
    while let Some(frame) = frames.recv().await {
        let Ok(incoming) = serde_json::from_slice::<Incoming>(&frame) else {
            continue;
        };
        let Some(id) = incoming.id else {
            continue;
        };
        if incoming.method.is_some() {
            let _ = rpc.reject(&id, -32601, "unsupported").await;
            continue;
        }
        let outcome = match incoming.error {
            Some(error) => Err(error),
            None => Ok(incoming.result.unwrap_or(Value::Null)),
        };
        rpc.resolve(&id, outcome);
    }
    rpc.close();
}

async fn initialize_probe(rpc: &Rpc, timeouts: Timeouts) -> Result<(), String> {
    let response = rpc
        .call("initialize", wire::initialize_params(), timeouts.handshake)
        .await
        .map_err(|error| error.describe("codex", "initialize"))?;
    let agent = response["userAgent"].as_str().unwrap_or_default();
    if let Some(version) = parse_version(agent)
        && let Some(reason) = too_old("codex", &version, MIN_VERSION)
    {
        return Err(reason);
    }
    rpc.notify("initialized").await
}

async fn with_codex_probe<T, F, Fut>(
    launch: &Launch,
    timeouts: Timeouts,
    query: F,
) -> Result<T, String>
where
    F: FnOnce(Arc<Rpc>, Timeouts) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let probe = probe_at_least("codex", MIN_VERSION, launch).await;
    if !probe.available {
        return Err(probe
            .reason
            .unwrap_or_else(|| "codex is not available".into()));
    }
    let binary = probe
        .path
        .ok_or_else(|| "codex is not on PATH".to_owned())?;
    let mut process = Process::spawn_env(
        &binary,
        &["app-server", "--listen", "stdio://"],
        &std::env::temp_dir(),
        launch.path.as_ref(),
        |_| false,
        &[],
    )
    .map_err(|error| format!("cannot start {}: {error}", binary.display()))?;
    let (stdin, stdout, stderr) = process.take_stdio("codex")?;
    let rpc = Arc::new(Rpc::new(stdin, "codex", false));
    let tail = StderrTail::default();
    let (frames, inbound) = mpsc::channel(64);
    let read_task = tokio::spawn(process::read_frames("codex", stdout, frames));
    let stderr_task = tokio::spawn(process::read_stderr("codex", stderr, tail.clone()));
    let dispatch_task = tokio::spawn(forward_probe_rpc(inbound, rpc.clone()));

    let outcome = async {
        initialize_probe(&rpc, timeouts).await?;
        query(rpc.clone(), timeouts).await
    }
    .await;

    rpc.close();
    read_task.abort();
    dispatch_task.abort();
    process.close().await;
    let _ = stderr_task.await;
    outcome.map_err(|error| {
        if error.contains("exited") {
            format!("{error}{}", tail.detail())
        } else {
            error
        }
    })
}

async fn list_codex_models(launch: &Launch, timeouts: Timeouts) -> Result<ModelCatalogue, String> {
    with_codex_probe(launch, timeouts, |rpc, timeouts| async move {
        let raw = fetch_models(&rpc, timeouts.request).await?;
        let mut default_model = None;
        let mut models = Vec::new();
        for model in raw.iter().filter(|model| !model.hidden) {
            if default_model.is_none() && model.is_default {
                default_model = Some(model.id.clone());
            }
            models.push(items::model_info(model));
        }
        Ok(ModelCatalogue {
            models,
            default_model,
        })
    })
    .await
}

async fn read_codex_limits(
    launch: &Launch,
    timeouts: Timeouts,
) -> Result<Vec<RuntimeLimitWindow>, String> {
    with_codex_probe(launch, timeouts, |rpc, timeouts| async move {
        match rpc
            .call("account/rateLimits/read", json!({}), timeouts.request)
            .await
        {
            Ok(value) => {
                let response: wire::RateLimitsResponse = serde_json::from_value(value)
                    .map_err(|error| format!("codex account/rateLimits/read response: {error}"))?;
                Ok(translate::limits::map_snapshot(response.rate_limits).unwrap_or_default())
            }
            Err(CallError::Rpc(error)) if error.code == -32600 => Ok(Vec::new()),
            Err(error) => Err(error.describe("codex", "account/rateLimits/read")),
        }
    })
    .await
}

/// `codex app-server` (0.171.0) reports missing rollouts with `-32600` and
/// `"no rollout found for thread id …"`, and reuses `-32600` for other invalid requests.
fn is_rollout_not_found(error: &RpcError) -> bool {
    error.code == -32600
        && error
            .message
            .to_ascii_lowercase()
            .contains("no rollout found")
}

fn spawn_args_and_env(
    base_env: &[(String, String)],
    builtin_mcp: Option<&BuiltinMcpConfig>,
) -> (Vec<String>, Vec<(String, String)>) {
    let mut args = vec![
        "app-server".to_owned(),
        "--listen".to_owned(),
        "stdio://".to_owned(),
    ];
    let mut env = base_env.to_vec();
    if let Some(cfg) = builtin_mcp {
        let url = serde_json::to_string(&cfg.url).unwrap_or_else(|_| format!("\"{}\"", cfg.url));
        let token_env = serde_json::to_string(BUILTIN_MCP_TOKEN_ENV)
            .unwrap_or_else(|_| format!("\"{BUILTIN_MCP_TOKEN_ENV}\""));
        args.push("-c".to_owned());
        args.push(format!("mcp_servers.{}.url={url}", cfg.name));
        args.push("-c".to_owned());
        args.push(format!(
            "mcp_servers.{}.bearer_token_env_var={token_env}",
            cfg.name
        ));
        env.retain(|(k, _)| k != BUILTIN_MCP_TOKEN_ENV);
        env.push((BUILTIN_MCP_TOKEN_ENV.to_owned(), cfg.bearer_token.clone()));
    }
    (args, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc_error(code: i64, message: &str) -> RpcError {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }

    #[test]
    fn rollout_not_found_matches_only_codex_missing_rollout_error() {
        assert!(is_rollout_not_found(&rpc_error(
            -32600,
            "no rollout found for thread id 01999999-9999-7999-8999-999999999999",
        )));
        assert!(is_rollout_not_found(&rpc_error(
            -32600,
            "No Rollout Found for thread id thr-1",
        )));
        assert!(!is_rollout_not_found(&rpc_error(
            -32600,
            "invalid session id: not-a-uuid",
        )));
        assert!(!is_rollout_not_found(&rpc_error(
            -32001,
            "authentication required",
        )));
        assert!(!is_rollout_not_found(&rpc_error(
            -32603,
            "internal server error",
        )));
        assert!(!is_rollout_not_found(&rpc_error(
            -32603,
            "no rollout found for thread id 01999999-9999-7999-8999-999999999999",
        )));
    }

    #[test]
    fn builtin_mcp_injects_codex_config_args_and_keeps_token_in_env() {
        let cfg = BuiltinMcpConfig {
            name: "tiechui".into(),
            url: "http://127.0.0.1:41234/mcp".into(),
            bearer_token: "secret-tok-xyz".into(),
        };
        let (args, env) = spawn_args_and_env(&[("FOO".into(), "bar".into())], Some(&cfg));
        assert!(args.contains(&"mcp_servers.tiechui.url=\"http://127.0.0.1:41234/mcp\"".into()));
        assert!(args.contains(&format!(
            "mcp_servers.tiechui.bearer_token_env_var=\"{BUILTIN_MCP_TOKEN_ENV}\""
        )));
        assert!(
            args.iter().all(|arg| !arg.contains("secret-tok-xyz")),
            "bearer token must never appear in CLI args: {args:?}"
        );
        assert!(env.contains(&("FOO".into(), "bar".into())));
        assert!(env.contains(&(BUILTIN_MCP_TOKEN_ENV.into(), "secret-tok-xyz".into())));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtimes_codex_list_models_paginates_filters_hidden_and_rejects_old_version() {
        let dir = tempfile::tempdir().unwrap();
        let mode_file = dir.path().join("mode.txt");
        let log = dir.path().join("calls.log");
        let script = dir.path().join("mock-codex.mjs");
        std::fs::write(
            &script,
            r#"
import fs from "node:fs";
import readline from "node:readline";
const log = process.argv[2];
const rl = readline.createInterface({ input: process.stdin });
for await (const line of rl) {
  const msg = JSON.parse(line);
  fs.appendFileSync(log, msg.method + "\n");
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({ id: msg.id, result: { userAgent: "fake/0.171.0" } }) + "\n");
  } else if (msg.method === "model/list") {
    if (!msg.params?.cursor) {
      process.stdout.write(JSON.stringify({
        id: msg.id,
        result: {
          data: [
            { id: "hidden-m", model: "hidden-m", hidden: true, isDefault: true },
            {
              id: "gpt-5.5-codex",
              model: "gpt-5.5-codex",
              hidden: false,
              isDefault: true,
              supportedReasoningEfforts: [
                { reasoningEffort: "high", label: "High", description: "Deep" },
                { reasoningEffort: "persistent", label: "Persistent" }
              ],
              defaultReasoningEffort: "high",
              serviceTiers: [{ id: "fast", name: "Fast", description: "Priority" }],
              defaultServiceTier: "fast"
            }
          ],
          nextCursor: "page-2"
        }
      }) + "\n");
    } else {
      process.stdout.write(JSON.stringify({
        id: msg.id,
        result: {
          data: [{ id: "gpt-5.4-mini", model: "gpt-5.4-mini", hidden: false }],
          nextCursor: null
        }
      }) + "\n");
    }
  }
}
"#,
        )
        .unwrap();
        let node =
            resolve_in_path("node", std::env::var_os("PATH").as_deref()).expect("node on PATH");
        let launch = crate::registry::install_versioned_cli(
            dir.path(),
            "codex",
            &mode_file,
            "codex-cli 0.150.0",
            "codex-cli 0.171.0",
            &format!(
                "if [ \"$mode\" = \"old\" ]; then echo ran >> \"{}\"; exit 2; fi\nexec \"{}\" \"{}\" \"{}\"",
                log.display(),
                node.display(),
                script.display(),
                log.display(),
            ),
        );

        let err = CodexDriver.list_models(&launch).await.unwrap_err();
        assert!(err.contains(MIN_VERSION), "{err}");
        assert!(!log.exists(), "old codex must not spawn app-server");

        std::fs::write(&mode_file, "ok").unwrap();
        let catalogue = CodexDriver.list_models(&launch).await.unwrap();
        let ids: Vec<&str> = catalogue.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-5.5-codex", "gpt-5.4-mini"]);
        assert_eq!(catalogue.default_model.as_deref(), Some("gpt-5.5-codex"));
        let opts = catalogue.models[0].runtime_options.as_deref().unwrap();
        let efforts: Vec<&str> = opts.efforts.iter().map(|e| e.value.as_str()).collect();
        let tiers: Vec<&str> = opts
            .service_tiers
            .iter()
            .map(|t| t.value.as_str())
            .collect();
        assert_eq!(efforts, vec!["high", "persistent"]);
        assert_eq!(tiers, vec!["fast"]);
        assert_eq!(opts.default_effort.as_deref(), Some("high"));
        assert_eq!(opts.default_service_tier.as_deref(), Some("fast"));

        let methods = std::fs::read_to_string(&log).unwrap();
        assert!(
            !methods.contains("thread/start"),
            "must not start thread: {methods}"
        );
        assert_eq!(
            methods.lines().collect::<Vec<_>>(),
            vec!["initialize", "initialized", "model/list", "model/list"]
        );
    }
}
