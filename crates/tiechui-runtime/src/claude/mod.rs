//! The driver chooses the session id (`--session-id`): Claude's `system/init` only comes after
//! the first user message. `--resume` keeps the id.

pub(crate) mod cache;
mod catalogue;
mod items;
mod run;
mod translate;
mod wire;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalDecision, IdleCompactionSkip, InputContent, ModelInfo, PERMISSIONS_COMMAND,
    RuntimeCapabilities, RuntimeOptions, SteeringMode,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::backend::{
    Backend, BackendEvent, BuiltinMcpConfig, CommandAction, NativeOutcome, StartParams, Started,
    Steered, TurnStart,
};
use crate::history::NativeTurn;
use crate::process::{self, Process, StderrTail, overridable, seconds};
use crate::registry::{Driver, Launch, ModelCatalogue, Probe, probe_at_least, resolve_in_path};
use catalogue::SharedCatalogue;
use run::{ActiveTurn, Handshake, Shared, SupervisorCommand, UserWrite, Writer};
use translate::{Translator, UsageHistory};

/// The oldest Claude Code the driver supports: 2.1.322, the only version its frames were
/// recorded from. The driver relies on `--session-id` and `--resume` in stream-json mode,
/// `--permission-prompt-tool stdio`, `--thinking-display`, the `initialize`,
/// `interrupt`, `set_model`, `apply_flag_settings` and `set_max_thinking_tokens` control
/// requests, `system/commands_changed` and the per-message `stream_event` usage; a lower bound
/// needs recordings of an older version.
pub const MIN_VERSION: &str = "2.1.322";

const MODEL_PROBE_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--strict-mcp-config",
];

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const ERROR_RESULT_EXIT_GRACE: Duration = Duration::from_secs(9);
const _: () = assert!(
    ERROR_RESULT_EXIT_GRACE.as_nanos() + tiechui_exec::TERMINATE_GRACE.as_nanos()
        <= Duration::from_secs(10).as_nanos(),
    "ERROR_RESULT_EXIT_GRACE + tiechui_exec::TERMINATE_GRACE must not exceed 10 s",
);

const HANDSHAKE_TIMEOUT_ENV: &str = "CHUI_CLAUDE_HANDSHAKE_TIMEOUT_MS";
const REAP_TIMEOUT_ENV: &str = "CHUI_CLAUDE_REAP_TIMEOUT_MS";

#[derive(Debug, Clone, Copy)]
struct Timeouts {
    handshake: Duration,
    reap: Duration,
}

impl Timeouts {
    fn current() -> Self {
        Self {
            handshake: overridable(HANDSHAKE_TIMEOUT, HANDSHAKE_TIMEOUT_ENV),
            reap: overridable(ERROR_RESULT_EXIT_GRACE, REAP_TIMEOUT_ENV),
        }
    }
}

fn debug(message: &str) {
    process::debug("claude", message);
}

pub struct ClaudeDriver;

#[async_trait]
impl Driver for ClaudeDriver {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn label(&self) -> &'static str {
        "Claude Code"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            // A message written while a turn runs joins that turn (recordings of 2.1.322).
            steering: SteeringMode::Inject,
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
            "set_model",
            "set_runtime_options",
            "run_command",
            "command_input",
            "permissions",
            "switch_runtime",
        ]
    }

    async fn probe(&self, launch: &Launch) -> Probe {
        probe_at_least("claude", MIN_VERSION, launch).await
    }

    async fn list_models(&self, launch: &Launch) -> Result<ModelCatalogue, String> {
        list_claude_models(launch, Timeouts::current()).await
    }

    fn backend(&self, launch: &Launch) -> Result<Box<dyn Backend>, String> {
        Ok(Box::new(ClaudeBackend {
            launch: launch.clone(),
            timeouts: Timeouts::current(),
            params: None,
            session_id: String::new(),
            resume_at: Arc::default(),
            events: None,
            usage: Arc::default(),
            catalogue: SharedCatalogue::default(),
            effort: None,
            ultracode: UltracodeFlag::Off,
            run: None,
            requests: 0,
        }))
    }
}

static MCP_CONFIG_SEQ: AtomicU64 = AtomicU64::new(1);

struct McpConfigFile {
    path: PathBuf,
}

impl McpConfigFile {
    fn create(home: &Path, session_id: &str, cfg: &BuiltinMcpConfig) -> Result<Self, String> {
        if home.as_os_str().is_empty() {
            return Err("claude builtin MCP requires a non-empty home directory".into());
        }
        let run_dir = home.join("run");
        let safe_id = sanitize_mcp_filename_segment(session_id);
        let pid = std::process::id();
        let seq = MCP_CONFIG_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = format!("claude-mcp-{safe_id}-{pid}-{seq}.json");
        let mut bytes = serde_json::to_vec(&json!({
            "mcpServers": {
                &cfg.name: {
                    "type": "http",
                    "url": &cfg.url,
                    "headers": {
                        "Authorization": format!("Bearer {}", cfg.bearer_token),
                    }
                }
            }
        }))
        .map_err(|error| format!("cannot serialize claude MCP config: {error}"))?;
        bytes.push(b'\n');
        let path = tiechui_session::write_private_file(&run_dir, &file_name, &bytes)
            .map_err(|error| format!("cannot write claude MCP config: {error}"))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for McpConfigFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn sanitize_mcp_filename_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .take(64)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.bytes().all(|b| b == b'_') {
        "session".into()
    } else {
        cleaned
    }
}

struct Run {
    writer: Writer,
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
    _mcp_config: Option<McpConfigFile>,
}

impl Run {
    async fn close(mut self) {
        let (ack, done) = oneshot::channel();
        if self
            .shared
            .supervisor
            .send(SupervisorCommand::Close(ack))
            .is_ok()
        {
            let _ = done.await;
        }
        self.abort();
    }

    fn abort(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.abort();
    }
}

enum SpawnFailure {
    ResumeNotFound,
    Other(String),
}

impl From<SpawnFailure> for String {
    fn from(failure: SpawnFailure) -> Self {
        match failure {
            SpawnFailure::ResumeNotFound => "claude has no such conversation".into(),
            SpawnFailure::Other(error) => error,
        }
    }
}

#[derive(Clone, Copy)]
enum SessionStart<'a> {
    New,
    Resume,
    Fork(&'a NativeTurn),
    Revert(&'a str),
}

struct OpenedRun {
    run: Run,
    resumed: bool,
}

/// Why Claude did not do what a control request asked.
struct Refusal {
    message: String,
    code: Option<String>,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            message,
            code: None,
        }
    }
}

#[derive(PartialEq, Eq)]
enum UltracodeFlag {
    Off,
    Requested,
    Unconfirmed,
}

impl From<&wire::AppliedSettings> for UltracodeFlag {
    fn from(applied: &wire::AppliedSettings) -> Self {
        if applied.ultracode_requested == Some(true) || applied.ultracode == Some(true) {
            Self::Requested
        } else {
            Self::Off
        }
    }
}

struct ClaudeBackend {
    launch: Launch,
    timeouts: Timeouts,
    params: Option<StartParams>,
    session_id: String,
    resume_at: Arc<Mutex<Option<String>>>,
    events: Option<mpsc::Sender<BackendEvent>>,
    usage: Arc<Mutex<UsageHistory>>,
    catalogue: SharedCatalogue,
    effort: Option<String>,
    ultracode: UltracodeFlag,
    run: Option<Run>,
    requests: u64,
}

impl ClaudeBackend {
    fn args(
        &self,
        params: &StartParams,
        start: SessionStart<'_>,
        mcp_config: Option<&Path>,
    ) -> Vec<String> {
        let mut args: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--thinking-display",
            "summarized",
            "--permission-mode",
            items::permission_mode(params.mode.as_deref()),
        ]
        .map(str::to_owned)
        .into();
        let id = self.session_id.as_str();
        let session_args: &[&str] = match start {
            SessionStart::New => &["--session-id", id],
            SessionStart::Resume => &["--resume", id],
            SessionStart::Fork(source) => &[
                "--resume",
                &source.thread,
                "--resume-session-at",
                &source.id,
                "--fork-session",
                "--session-id",
                id,
            ],
            SessionStart::Revert(turn) => &["--resume", id, "--resume-session-at", turn],
        };
        args.extend(session_args.iter().map(|arg| (*arg).to_owned()));
        if let Some(model) = &params.model {
            args.extend(["--model".to_owned(), model.clone()]);
        }
        if let Some(path) = mcp_config {
            args.extend(["--mcp-config".to_owned(), path.display().to_string()]);
        }
        args
    }

    async fn spawn_run(&mut self, start: SessionStart<'_>) -> Result<Run, SpawnFailure> {
        let run = self.spawn_process(start).await?;
        let run = self.handshake(run, start).await?;
        let applied = if self.catalogue.lock().has_ultracode_candidate() {
            let first_id = self.next_request_id();
            let retry_id = self.next_request_id();
            self.probe_settings(&run, first_id, retry_id).await
        } else {
            wire::AppliedSettings::default()
        };
        self.catalogue.lock().ultracode_available = applied.available();
        if let Some(events) = &self.events {
            let models = self.catalogue.lock().models();
            let _ = events.send(BackendEvent::Models(models)).await;
        }
        self.effort = applied.selection();
        self.ultracode = UltracodeFlag::from(&applied);
        Ok(run)
    }

    async fn probe_settings(
        &self,
        run: &Run,
        first_id: String,
        retry_id: String,
    ) -> wire::AppliedSettings {
        match self.read_settings_raw(run, first_id).await {
            Ok(applied) => applied,
            Err(first) if is_unsupported_get_settings(&first) => {
                debug(&first.message);
                wire::AppliedSettings::default()
            }
            Err(first) => {
                debug(&format!(
                    "get_settings failed once ({}); retrying",
                    first.message
                ));
                match self.read_settings_raw(run, retry_id).await {
                    Ok(applied) => applied,
                    Err(second) => {
                        eprintln!(
                            "chui claude: warning: get_settings probe failed after retry: {}",
                            second.message
                        );
                        wire::AppliedSettings::default()
                    }
                }
            }
        }
    }

    async fn read_settings(&self, run: &Run, id: String) -> Result<wire::AppliedSettings, String> {
        self.read_settings_raw(run, id)
            .await
            .map_err(|err| err.message)
    }

    async fn read_settings_raw(
        &self,
        run: &Run,
        id: String,
    ) -> Result<wire::AppliedSettings, Refusal> {
        let reply = self.ask(run, id, json!({"subtype":"get_settings"})).await?;
        serde_json::from_value::<wire::Settings>(reply)
            .map(|settings| settings.applied)
            .map_err(|error| Refusal::from(format!("claude get_settings: {error}")))
    }

    async fn update_availability(&self, available: bool) {
        let models = {
            let mut catalogue = self.catalogue.lock();
            if catalogue.ultracode_available == available {
                return;
            }
            catalogue.ultracode_available = available;
            catalogue.models()
        };
        if let Some(events) = &self.events {
            let _ = events.send(BackendEvent::Models(models)).await;
        }
    }

    async fn spawn_process(&self, start: SessionStart<'_>) -> Result<Run, SpawnFailure> {
        let (Some(params), Some(events)) = (&self.params, &self.events) else {
            return Err(SpawnFailure::Other("claude is not started".into()));
        };
        let binary = resolve_in_path("claude", self.launch.path.as_deref())
            .ok_or_else(|| SpawnFailure::Other("claude is not on PATH".into()))?;
        let mcp_config = if let Some(cfg) = params.builtin_mcp.clone() {
            let home = params.home.clone();
            let session_id = self.session_id.clone();
            let file = tokio::task::spawn_blocking(move || {
                McpConfigFile::create(&home, &session_id, &cfg)
            })
            .await
            .map_err(|error| SpawnFailure::Other(error.to_string()))?
            .map_err(SpawnFailure::Other)?;
            Some(file)
        } else {
            None
        };
        let mut args = self.args(params, start, mcp_config.as_ref().map(McpConfigFile::path));
        if let Some(visuals) = &params.visuals {
            let plugin = crate::visuals::install_plugin(visuals)
                .await
                .map_err(SpawnFailure::Other)?;
            args.extend([
                "--plugin-dir".into(),
                plugin.display().to_string(),
                "--add-dir".into(),
                visuals.directory().display().to_string(),
            ]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut process = Process::spawn_env(
            &binary,
            &args,
            &params.cwd,
            self.launch.path.as_ref(),
            items::is_host_variable,
            &params.env,
        )
        .map_err(|error| {
            SpawnFailure::Other(format!("cannot start {}: {error}", binary.display()))
        })?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (
            process.stdin.take(),
            process.stdout.take(),
            process.stderr.take(),
        ) else {
            return Err(SpawnFailure::Other(
                "claude started without its stdio".into(),
            ));
        };
        let (shared, commands, answered) =
            Shared::new("tiechui-init".into(), self.resume_at.clone());
        let (writer, write_task) = Writer::spawn(stdin, shared.clone(), events.clone());
        let tail = StderrTail::default();
        let (frames, inbound) = mpsc::channel(256);
        let translator = Translator::new(
            shared.clone(),
            writer.clone(),
            events.clone(),
            self.usage.clone(),
            self.catalogue.clone(),
            self.timeouts.reap,
            tail.clone(),
        );
        let tasks = vec![
            write_task,
            tokio::spawn(process::read_frames("claude", stdout, frames)),
            tokio::spawn(process::read_stderr("claude", stderr, tail)),
            tokio::spawn(translator.run(inbound, answered)),
            tokio::spawn(run::supervise(process, commands, shared.clone())),
        ];
        Ok(Run {
            writer,
            shared,
            tasks,
            _mcp_config: mcp_config,
        })
    }

    async fn handshake(&self, run: Run, start: SessionStart<'_>) -> Result<Run, SpawnFailure> {
        let mut state = run.shared.handshake.subscribe();
        let sent = run
            .writer
            .send(&wire::initialize_request(&run.shared.initialize_request_id));
        let outcome = match sent {
            Ok(()) => tokio::time::timeout(
                self.timeouts.handshake,
                state.wait_for(|state| *state != Handshake::Pending),
            )
            .await
            .map(|result| result.map(|state| state.clone())),
            Err(error) => Ok(Ok(Handshake::Failed(error))),
        };
        let failure = match outcome {
            Ok(Ok(Handshake::Ready)) => return Ok(run),
            Ok(Ok(Handshake::Failed(reason)))
                if matches!(start, SessionStart::Resume)
                    && reason.contains("No conversation found") =>
            {
                SpawnFailure::ResumeNotFound
            }
            Ok(Ok(Handshake::Failed(reason))) => SpawnFailure::Other(reason),
            Ok(Ok(Handshake::Pending) | Err(_)) => SpawnFailure::Other("claude exited".into()),
            Err(_) => SpawnFailure::Other(format!(
                "claude timed out: no answer to initialize within {}",
                seconds(self.timeouts.handshake)
            )),
        };
        run.close().await;
        Err(failure)
    }

    async fn open(
        &mut self,
        resume: Option<String>,
        resume_at: Option<NativeTurn>,
    ) -> Result<OpenedRun, String> {
        if let Some(id) = resume {
            self.session_id = id;
            let start = match &resume_at {
                Some(turn) if turn.thread == self.session_id => SessionStart::Revert(&turn.id),
                Some(source) => SessionStart::Fork(source),
                None => SessionStart::Resume,
            };
            match self.spawn_run(start).await {
                Ok(run) => {
                    if let SessionStart::Revert(turn) = start {
                        self.remember_revert(turn);
                    }
                    return Ok(OpenedRun { run, resumed: true });
                }
                Err(SpawnFailure::ResumeNotFound) => debug("--resume found no conversation"),
                Err(SpawnFailure::Other(error)) => return Err(error),
            }
        }
        self.session_id = items::new_session_id();
        let run = self.spawn_run(SessionStart::New).await?;
        Ok(OpenedRun {
            run,
            resumed: false,
        })
    }

    fn remember_revert(&self, turn: &str) {
        *self.resume_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(turn.to_owned());
    }

    async fn respawn_resuming(&mut self) -> Result<(), String> {
        let point = self
            .resume_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.restart(
            point
                .as_deref()
                .map_or(SessionStart::Resume, SessionStart::Revert),
        )
        .await
    }

    async fn restart(&mut self, start: SessionStart<'_>) -> Result<(), String> {
        if let Some(old) = self.run.take() {
            old.close().await;
            self.invalidate_cache(IdleCompactionSkip::AccountChanged)
                .await;
        }
        let desired = self.effort.clone();
        let run = match self.spawn_run(start).await {
            Ok(run) => run,
            Err(SpawnFailure::ResumeNotFound) => self.spawn_run(SessionStart::New).await?,
            Err(SpawnFailure::Other(error)) => return Err(error),
        };
        self.run = Some(run);
        if let Some(desired) = desired
            && let Err(error) = self.restore_effort(desired).await
        {
            if let Some(run) = self.run.take() {
                run.close().await;
            }
            return Err(error);
        }
        Ok(())
    }

    async fn restore_effort(&mut self, desired: String) -> Result<(), String> {
        let model = self.current_model();
        let selected = crate::options::resolve(
            &model,
            &RuntimeOptions {
                effort: Some(desired),
                service_tier: None,
            },
            None,
        );
        let applied = self.apply_options(&selected).await?;
        if applied != selected
            && let Some(events) = &self.events
        {
            let _ = events
                .send(BackendEvent::OptionsNotRestored {
                    model: model.id,
                    requested: selected,
                    applied,
                })
                .await;
        }
        Ok(())
    }

    async fn apply_options(&mut self, options: &RuntimeOptions) -> Result<RuntimeOptions, String> {
        if self.effort == options.effort && self.ultracode != UltracodeFlag::Unconfirmed {
            return Ok(options.clone());
        }
        if options.effort.is_some() {
            crate::options::validate(&self.current_model(), options)?;
        }
        let lift_cap = self.effort.as_deref() == Some("off");
        if lift_cap {
            self.control(thinking_cap(None))
                .await
                .map_err(|refusal| refusal.message)?;
        }
        let applied = self.change_effort(options.effort.as_deref()).await;
        if let Err(message) = &applied
            && lift_cap
        {
            self.control(thinking_cap(Some(0)))
                .await
                .map_err(|restore| {
                    format!(
                        "{message}; could not restore thinking cap: {}",
                        restore.message
                    )
                })?;
        }
        self.effort = applied?;
        Ok(RuntimeOptions {
            effort: self.effort.clone(),
            service_tier: None,
        })
    }

    async fn change_effort(&mut self, target: Option<&str>) -> Result<Option<String>, String> {
        let leaving = self.ultracode != UltracodeFlag::Off && target != Some("ultracode");
        let effort = target.filter(|value| *value != "off");
        if effort.is_some() || leaving {
            self.control(effort_request(effort, leaving))
                .await
                .map_err(|error| error.message)?;
        }
        if leaving || target == Some("ultracode") {
            self.ultracode = UltracodeFlag::Unconfirmed;
            let id = self.next_request_id();
            let applied = self.read_settings(self.running()?, id).await?;
            self.ultracode = UltracodeFlag::from(&applied);
            self.update_availability(applied.available()).await;
            if effort.is_some() || applied.ultracode == Some(true) {
                return Ok(applied.selection());
            }
        }
        if target == Some("off") {
            self.control(thinking_cap(Some(0)))
                .await
                .map_err(|error| error.message)?;
        }
        Ok(target.map(str::to_owned))
    }

    /// Without `--model` Claude runs the model its catalogue calls `default`. A model the
    /// catalogue does not list has no known levels.
    fn model(&self, name: Option<&str>) -> ModelInfo {
        let name = name.unwrap_or("default");
        self.catalogue
            .lock()
            .model(name)
            .unwrap_or_else(|| crate::options::model_without_options("claude", name, 0))
    }

    fn current_model(&self) -> ModelInfo {
        self.model(
            self.params
                .as_ref()
                .and_then(|params| params.model.as_deref()),
        )
    }

    async fn control(&mut self, request: Value) -> Result<Value, Refusal> {
        let id = self.next_request_id();
        let run = self.running()?;
        self.ask(run, id, request).await
    }

    async fn ask(&self, run: &Run, id: String, request: Value) -> Result<Value, Refusal> {
        let subtype = request["subtype"].as_str().unwrap_or_default().to_owned();
        let Some(answer) = run.shared.expect_reply(&id) else {
            return Err(String::from("claude is not running").into());
        };
        if let Err(error) = run.writer.send(&wire::control_request(&id, request)) {
            run.shared.forget_reply(&id);
            return Err(error.into());
        }
        match tokio::time::timeout(self.timeouts.handshake, answer).await {
            Ok(Ok(response)) if response.subtype == "success" => Ok(response.response),
            Ok(Ok(response)) => Err(Refusal {
                message: response
                    .error
                    .unwrap_or_else(|| format!("claude refused {subtype}")),
                code: response.error_code,
            }),
            Ok(Err(_)) => Err(String::from("claude exited").into()),
            Err(_) => {
                run.shared.forget_reply(&id);
                Err(format!(
                    "claude timed out: no answer to {subtype} within {}",
                    seconds(self.timeouts.handshake)
                )
                .into())
            }
        }
    }

    /// Claude only stops for a mode change at its start: the process is restarted on the same
    /// conversation, which has to be quiet.
    async fn switch_permissions(&mut self, mode: &str) -> Result<CommandAction, String> {
        let mode = match mode {
            "auto" | "yolo" => mode,
            _ => "rules",
        };
        let current = self
            .params
            .as_ref()
            .and_then(|params| params.mode.as_deref());
        if items::permission_mode(current) == items::permission_mode(Some(mode)) {
            return Ok(CommandAction::PermissionMode(mode.to_owned()));
        }
        let restart = match self.running() {
            Ok(run) => {
                let shared = &run.shared;
                if !shared.approvals().is_empty() {
                    return Err("有待处理的审批，无法切换权限".into());
                }
                if shared.turn_active() || shared.claude_turn() {
                    return Err("回合运行中无法切换权限".into());
                }
                if shared.live_agents.load(Ordering::SeqCst) > 0 {
                    return Err("后台子代理仍在运行，无法切换权限".into());
                }
                true
            }
            Err(_) => false,
        };
        let previous = self
            .params
            .as_mut()
            .and_then(|params| params.mode.replace(mode.to_owned()));
        if restart && let Err(error) = self.respawn_resuming().await {
            if let Some(params) = &mut self.params {
                params.mode = previous;
            }
            return Err(format!("claude 未能以新的权限档位重启：{error}"));
        }
        Ok(CommandAction::PermissionMode(mode.to_owned()))
    }

    fn running(&self) -> Result<&Run, String> {
        self.run
            .as_ref()
            .filter(|run| run.shared.is_usable())
            .ok_or_else(|| "claude is not running".into())
    }

    async fn invalidate_cache(&self, reason: IdleCompactionSkip) {
        self.usage.lock().unwrap_or_else(|e| e.into_inner()).reset();
        if let Some(events) = &self.events {
            let _ = events
                .send(BackendEvent::PromptCacheInvalidated(reason))
                .await;
        }
    }

    fn enqueue_turn(&mut self, input: &[InputContent], turn: ActiveTurn) -> Result<u64, String> {
        let id = self.next_id();
        let run = self.running()?;
        let shared = &run.shared;
        shared.interrupt_sent.store(false, Ordering::SeqCst);
        *shared.turn() = Some(turn);
        let first_message = !shared.user_message_sent.swap(true, Ordering::SeqCst);
        let mut starting = shared.starting();
        *starting = Some(id);
        let sent = run
            .writer
            .enqueue(&wire::user_message(input), Some(UserWrite::Start(id)));
        if sent.is_err() {
            *starting = None;
            shared.turn().take();
            shared
                .user_message_sent
                .store(!first_message, Ordering::SeqCst);
        }
        sent.map(|()| id)
    }

    fn next_id(&mut self) -> u64 {
        self.requests += 1;
        self.requests
    }

    fn next_request_id(&mut self) -> String {
        format!("tiechui-{}", self.next_id())
    }
}

#[async_trait]
impl Backend for ClaudeBackend {
    async fn start(
        &mut self,
        mut params: StartParams,
    ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
        let (events, received) = mpsc::channel(1024);
        self.events = Some(events);
        self.catalogue
            .lock()
            .set_skill_roots(catalogue::skill_roots(&params.cwd));
        let resume = params.resume.take();
        let resume_at = params.resume_at.take();
        self.params = Some(params);
        let opened = self.open(resume, resume_at).await?;
        self.run = Some(opened.run);
        let model = self.current_model();
        let runtime_options = crate::options::resolve(
            &model,
            &RuntimeOptions {
                effort: self.effort.clone(),
                service_tier: None,
            },
            None,
        );
        let started = Started {
            external_id: self.session_id.clone(),
            resumed: opened.resumed,
            model,
            runtime_options,
        };
        Ok((started, received))
    }

    async fn fork_thread(
        &mut self,
        last_turn_id: Option<&str>,
        _at_tip: bool,
    ) -> Result<NativeOutcome<String>, String> {
        Ok(match last_turn_id {
            Some(_) => NativeOutcome::Native(items::new_session_id()),
            None => NativeOutcome::Handoff,
        })
    }

    async fn revert_thread(
        &mut self,
        _before_turn_id: &str,
        last_turn_id: Option<&str>,
    ) -> Result<NativeOutcome<()>, String> {
        let Some(last) = last_turn_id else {
            return Ok(NativeOutcome::Handoff);
        };
        self.restart(SessionStart::Revert(last)).await?;
        self.remember_revert(last);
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
        if self.running().is_err() {
            self.respawn_resuming().await?;
        }
        let mut dispatched = self.catalogue.lock().dispatch(input);
        if let Some(handoff) = handoff.filter(|text| !text.is_empty()) {
            dispatched.insert(
                0,
                InputContent::Text {
                    text: handoff.to_owned(),
                },
            );
        }
        let turn = match dispatched.last() {
            Some(InputContent::Text { text })
                if matches!(text.split_whitespace().next(), Some("/clear" | "/compact")) =>
            {
                ActiveTurn::Reset
            }
            _ => ActiveTurn::User,
        };
        self.enqueue_turn(&dispatched, turn).map(TurnStart::Pending)
    }

    fn idle_compaction_available(&self) -> bool {
        self.running().is_ok() && self.catalogue.lock().can_compact()
    }

    fn start_idle_compaction(&mut self) -> Result<u64, String> {
        self.enqueue_turn(
            &[InputContent::Text {
                text: "/compact".into(),
            }],
            ActiveTurn::IdleCompaction,
        )
    }

    async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String> {
        let id = self.next_id();
        let Ok(run) = self.running() else {
            return Ok(Steered::Rejected("claude is not running".into()));
        };
        if !run.shared.turn_active() {
            return Ok(Steered::Rejected("no turn is running".into()));
        }
        let input = self.catalogue.lock().dispatch(input);
        let mut message = wire::user_message(&input);
        message["priority"] = json!("next");
        Ok(
            match run.writer.enqueue(&message, Some(UserWrite::Steer(id))) {
                Ok(()) => Steered::Pending(id),
                Err(error) => Steered::Rejected(error),
            },
        )
    }

    fn has_background_work(&self) -> bool {
        self.running()
            .is_ok_and(|run| run.shared.has_background_work())
    }

    async fn abandon_turn(&mut self) {
        if let Some(run) = self.run.take() {
            run.shared.turn().take();
            run.close().await;
        }
    }

    async fn interrupt(&mut self) -> Result<(), String> {
        let id = self.next_request_id();
        let Ok(run) = self.running() else {
            return Ok(());
        };
        let active = run.shared.turn_active() || run.shared.has_background_work();
        if !active {
            return Ok(());
        }
        run.shared.interrupt_sent.store(true, Ordering::SeqCst);
        run.writer.send(&wire::interrupt_request(&id))
    }

    async fn answer_approval(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        let Some(run) = &self.run else {
            return Ok(());
        };
        let Some(pending) = run.shared.take_for_answer(approval_id) else {
            return Ok(());
        };
        run.writer.send(&wire::control_success(
            &pending.request_id,
            pending.response(&decision),
        ))
    }

    async fn run_command(&mut self, name: &str, arguments: &str) -> Result<CommandAction, String> {
        if name == PERMISSIONS_COMMAND {
            return self.switch_permissions(arguments.trim()).await;
        }
        if !self.catalogue.lock().offers(name) {
            return Err(format!("claude 没有命令或技能 /{name}"));
        }
        let arguments = arguments.trim();
        Ok(CommandAction::Prompt(if arguments.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {arguments}")
        }))
    }

    async fn command_input(&mut self, name: &str, _: Value) -> Result<(), String> {
        Err(format!("claude 的命令 /{name} 不接受额外输入"))
    }

    async fn set_model(&mut self, model: &str) -> Result<ModelInfo, String> {
        if self.running().is_err() {
            self.respawn_resuming().await?;
        }
        if let Err(refusal) = self
            .control(json!({"subtype": "set_model", "model": model}))
            .await
        {
            return Err(model_refused(model, refusal));
        }
        if self.current_model().id != model {
            if let Some(run) = &self.run {
                run.shared.invalidate_turn_identity();
            }
            self.invalidate_cache(IdleCompactionSkip::ModelChanged)
                .await;
        }
        if let Some(params) = &mut self.params {
            params.model = Some(model.to_owned());
        }
        if self
            .catalogue
            .lock()
            .find_model(model)
            .is_some_and(wire::Model::supports_ultracode)
        {
            let first_id = self.next_request_id();
            let retry_id = self.next_request_id();
            let applied = self
                .probe_settings(self.running()?, first_id, retry_id)
                .await;
            self.update_availability(applied.available()).await;
            if self.effort.as_deref() != Some("off") {
                self.effort = applied.selection();
            }
            self.ultracode = UltracodeFlag::from(&applied);
        }
        Ok(self.model(Some(model)))
    }

    async fn set_runtime_options(
        &mut self,
        options: &RuntimeOptions,
    ) -> Result<RuntimeOptions, String> {
        if self.running().is_err() {
            self.respawn_resuming().await?;
        }
        self.apply_options(options).await
    }

    async fn shutdown(&mut self) {
        self.events = None;
        if let Some(run) = self.run.take() {
            run.close().await;
        }
    }
}

fn parse_claude_init_models(response: wire::ControlResponse) -> Result<ModelCatalogue, String> {
    if response.subtype != "success" {
        return Err(response
            .error
            .unwrap_or_else(|| "claude initialize failed".into()));
    }
    let listed: wire::Initialized = serde_json::from_value(response.response)
        .map_err(|error| format!("claude initialize response: {error}"))?;
    let models: Vec<ModelInfo> = listed
        .models
        .iter()
        .map(|model| catalogue::model_info(model, false))
        .collect();
    let default_model = models
        .iter()
        .find(|model| model.id == "default")
        .map(|model| model.id.clone());
    Ok(ModelCatalogue {
        models,
        default_model,
    })
}

fn format_claude_probe_error(incoming: &wire::Incoming) -> String {
    if !incoming.errors.is_empty() {
        return incoming.errors.join("; ");
    }
    incoming
        .result
        .clone()
        .or_else(|| incoming.subtype.clone())
        .unwrap_or_else(|| "claude initialize failed".into())
}

fn classify_claude_init_frame(frame: &[u8]) -> Option<Result<ModelCatalogue, String>> {
    let incoming = serde_json::from_slice::<wire::Incoming>(frame).ok()?;
    if incoming.kind == "result" && incoming.is_error {
        return Some(Err(format_claude_probe_error(&incoming)));
    }
    if incoming.kind == "control_response"
        && let Some(response) = incoming.response
        && response.request_id.as_deref() == Some("tiechui-init")
    {
        return Some(parse_claude_init_models(response));
    }
    None
}

async fn read_claude_init_models(
    frames: &mut mpsc::Receiver<Vec<u8>>,
    timeout: Duration,
) -> Result<ModelCatalogue, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let next = tokio::time::timeout_at(deadline, frames.recv())
            .await
            .map_err(|_| {
                format!(
                    "claude timed out: no answer to initialize within {}",
                    seconds(timeout)
                )
            })?;
        let Some(frame) = next else {
            return Err("claude exited".into());
        };
        if let Some(outcome) = classify_claude_init_frame(&frame) {
            return outcome;
        }
    }
}

async fn write_claude_init(
    stdin: &mut tokio::process::ChildStdin,
    timeout: Duration,
) -> Result<(), String> {
    let mut line = serde_json::to_vec(&wire::initialize_request("tiechui-init"))
        .map_err(|error| error.to_string())?;
    line.push(b'\n');
    let write = async {
        stdin.write_all(&line).await?;
        stdin.flush().await
    };
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| "claude stopped reading its input".to_owned())?
        .map_err(|error| format!("cannot write to claude: {error}"))
}

async fn list_claude_models(launch: &Launch, timeouts: Timeouts) -> Result<ModelCatalogue, String> {
    let probe = probe_at_least("claude", MIN_VERSION, launch).await;
    if !probe.available {
        return Err(probe
            .reason
            .unwrap_or_else(|| "claude is not available".into()));
    }
    let binary = probe
        .path
        .ok_or_else(|| "claude is not on PATH".to_owned())?;
    let mut process = Process::spawn_env(
        &binary,
        MODEL_PROBE_ARGS,
        &std::env::temp_dir(),
        launch.path.as_ref(),
        items::is_host_variable,
        &[],
    )
    .map_err(|error| format!("cannot start {}: {error}", binary.display()))?;
    let (mut stdin, stdout, stderr) = process.take_stdio("claude")?;
    let tail = StderrTail::default();
    let (frames, mut inbound) = mpsc::channel(64);
    let read_task = tokio::spawn(process::read_frames("claude", stdout, frames));
    let stderr_task = tokio::spawn(process::read_stderr("claude", stderr, tail.clone()));

    let outcome = match write_claude_init(&mut stdin, timeouts.handshake).await {
        Ok(()) => read_claude_init_models(&mut inbound, timeouts.handshake).await,
        Err(error) => Err(error),
    };

    drop(stdin);
    read_task.abort();
    process.close().await;
    let _ = stderr_task.await;
    outcome.map_err(|error| {
        if error == "claude exited" {
            format!("{error}{}", tail.detail())
        } else {
            error
        }
    })
}

fn effort_request(effort: Option<&str>, leaving_ultracode: bool) -> Value {
    let mut settings = match effort {
        Some("ultracode") => json!({"effortLevel":"xhigh", "ultracode":true}),
        Some(level) => json!({"effortLevel":level}),
        None => json!({}),
    };
    if leaving_ultracode {
        settings["ultracode"] = false.into();
    }
    json!({"subtype":"apply_flag_settings","settings":settings})
}

/// `None` lifts the cap: Claude goes back to the thinking it was started with.
fn thinking_cap(tokens: Option<u64>) -> Value {
    json!({"subtype": "set_max_thinking_tokens", "max_thinking_tokens": tokens})
}

fn is_unsupported_get_settings(refusal: &Refusal) -> bool {
    let msg = refusal.message.to_ascii_lowercase();
    msg.contains("unsupported")
        || msg.contains("unknown control")
        || msg.contains("unknown subtype")
}

fn model_refused(model: &str, refusal: Refusal) -> String {
    match refusal.code.as_deref() {
        Some("not_found" | "catalog_unknown") => format!("claude 找不到模型 {model}"),
        Some("auth_failed") => "claude 未登录或登录已过期，请在终端运行 claude 完成登录".into(),
        Some("restricted_by_org" | "unavailable_for_account" | "not_offered") => {
            format!("模型 {model} 受限：{}", refusal.message)
        }
        _ => refusal.message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_mcp_writes_private_config_file_and_keeps_token_out_of_argv() {
        let home = tempfile::tempdir().unwrap();
        let backend = ClaudeBackend {
            launch: Launch::default(),
            timeouts: Timeouts::current(),
            params: None,
            session_id: "sess-1".into(),
            resume_at: Arc::default(),
            events: None,
            usage: Arc::default(),
            catalogue: SharedCatalogue::default(),
            effort: None,
            ultracode: UltracodeFlag::Off,
            run: None,
            requests: 0,
        };
        let cfg = BuiltinMcpConfig {
            name: "tiechui".into(),
            url: "http://127.0.0.1:45678/mcp".into(),
            bearer_token: "claude-secret-tok".into(),
        };
        let config_file = McpConfigFile::create(home.path(), &backend.session_id, &cfg).unwrap();
        let path = config_file.path().to_path_buf();
        assert_eq!(path.parent(), Some(home.path().join("run").as_path()));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("claude-mcp-sess-1-") && name.ends_with(".json"),
            "unexpected filename: {name}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let run_mode = std::fs::metadata(home.path().join("run"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(run_mode, 0o700);
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(file_mode, 0o600);
        }

        let params = StartParams {
            cwd: PathBuf::from("/tmp"),
            home: home.path().to_path_buf(),
            visuals: None,
            model: None,
            mode: Some("auto".into()),
            resume: None,
            resume_at: None,
            env: Vec::new(),
            builtin_mcp: Some(cfg),
        };
        let args = backend.args(&params, SessionStart::New, Some(config_file.path()));
        assert!(
            !args.iter().any(|a| a == "--strict-mcp-config"),
            "must preserve user MCP configs"
        );
        assert!(
            !args.iter().any(|a| a.contains("claude-secret-tok")),
            "bearer token must not appear in argv: {args:?}"
        );
        let idx = args
            .iter()
            .position(|a| a == "--mcp-config")
            .expect("missing --mcp-config");
        assert_eq!(PathBuf::from(&args[idx + 1]), path);

        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["mcpServers"]["tiechui"]["type"], "http");
        assert_eq!(
            parsed["mcpServers"]["tiechui"]["url"],
            "http://127.0.0.1:45678/mcp"
        );
        assert_eq!(
            parsed["mcpServers"]["tiechui"]["headers"]["Authorization"],
            "Bearer claude-secret-tok"
        );

        drop(config_file);
        assert!(
            !path.exists(),
            "MCP config file must be deleted on Drop: {}",
            path.display()
        );
    }

    #[test]
    fn mcp_config_file_sanitizes_session_id_and_allocates_unique_paths() {
        let home = tempfile::tempdir().unwrap();
        let cfg = BuiltinMcpConfig {
            name: "tiechui".into(),
            url: "http://127.0.0.1:45678/mcp".into(),
            bearer_token: "tok".into(),
        };
        let first = McpConfigFile::create(home.path(), "../evil/session", &cfg).unwrap();
        let second = McpConfigFile::create(home.path(), "../evil/session", &cfg).unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(
            first.path().parent(),
            Some(home.path().join("run").as_path())
        );
        assert_eq!(
            second.path().parent(),
            Some(home.path().join("run").as_path())
        );
        let p1 = first.path().to_path_buf();
        let p2 = second.path().to_path_buf();
        drop(first);
        assert!(!p1.exists());
        assert!(p2.exists());
        drop(second);
        assert!(!p2.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtimes_claude_list_models_enforces_min_version_and_no_persistence() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        let mode_file = dir.path().join("mode.txt");
        let argv_log = dir.path().join("argv.log");
        let script = dir.path().join("mock-claude.mjs");
        std::fs::write(
            &script,
            r#"
import fs from "node:fs";
import readline from "node:readline";
const argvLog = process.argv[2];
fs.writeFileSync(argvLog, JSON.stringify(process.argv.slice(3)));
const rl = readline.createInterface({ input: process.stdin });
for await (const line of rl) {
  const msg = JSON.parse(line);
  if (msg.type === "control_request" && msg.request?.subtype === "initialize") {
    process.stdout.write(JSON.stringify({
      type: "control_response",
      response: {
        subtype: "success",
        request_id: msg.request_id,
        response: {
          commands: [],
          models: [
            { value: "default", resolvedModel: "claude-sonnet-4-6", supportsEffort: true, supportedEffortLevels: ["low", "medium", "high"] },
            { value: "haiku", resolvedModel: "claude-haiku-4-5", supportsEffort: false, supportedEffortLevels: [] }
          ]
        }
      }
    }) + "\n");
    break;
  }
}
"#,
        )
        .unwrap();
        let node =
            resolve_in_path("node", std::env::var_os("PATH").as_deref()).expect("node on PATH");
        std::fs::write(&mode_file, "old").unwrap();
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nmode=$(cat \"{}\")\nif [ \"$1\" = \"--version\" ]; then\n  if [ \"$mode\" = \"old\" ]; then echo '2.1.310 (Claude Code)'; else echo '2.1.322 (Claude Code)'; fi\n  exit 0\nfi\nif [ \"$mode\" = \"old\" ]; then echo \"$*\" >> \"{}\"; exit 2; fi\nexec \"{}\" \"{}\" \"{}\" \"$@\"\n",
                mode_file.display(),
                argv_log.display(),
                node.display(),
                script.display(),
                argv_log.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::process::Command::new(&bin).arg("--version").output();

        let search =
            std::env::join_paths([dir.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let launch = Launch { path: Some(search) };

        let err = ClaudeDriver.list_models(&launch).await.unwrap_err();
        assert_eq!(
            err,
            "claude 2.1.310 is older than the minimum supported version 2.1.322"
        );
        assert!(!argv_log.exists(), "old claude must not spawn -p");

        std::fs::write(&mode_file, "ok").unwrap();
        let catalogue = ClaudeDriver.list_models(&launch).await.unwrap();
        let ids: Vec<&str> = catalogue.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["default", "haiku"]);
        assert_eq!(catalogue.default_model.as_deref(), Some("default"));
        let opts = catalogue.models[0].runtime_options.as_deref().unwrap();
        let efforts: Vec<&str> = opts.efforts.iter().map(|e| e.value.as_str()).collect();
        assert_eq!(efforts, vec!["off", "low", "medium", "high"]);
        assert_eq!(opts.default_effort.as_deref(), Some("high"));

        let args: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&argv_log).unwrap()).unwrap();
        assert!(
            args.iter().any(|a| a == "--no-session-persistence"),
            "{args:?}"
        );
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--session-id"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--resume"), "{args:?}");
    }
}
