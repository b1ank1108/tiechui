use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::ArgMatches;
use tiechui_config::ConfigPaths;
use tiechui_core::SessionHandle;
use tiechui_model::ModelId;
use tiechui_protocol::*;
use tiechui_session::ModelRef;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) type Failure = (i32, String);

pub(crate) const BASE_SYSTEM_PROMPT: &str = "You are Tiechui, a coding assistant. Use the available tools to complete the user's task. Read existing files before editing them. Keep answers concise.";

pub(crate) fn config_error(error: impl ToString) -> Failure {
    (2, error.to_string())
}
pub(crate) fn runtime_error(error: impl ToString) -> Failure {
    (1, error.to_string())
}

pub(crate) async fn run(args: &ArgMatches) -> i32 {
    let (signals, mut interrupted) = mpsc::unbounded_channel();
    let force_quit = CancellationToken::new();
    let force_signal = force_quit.clone();
    let listener = tokio::spawn(async move {
        let mut count = 0;
        loop {
            match tokio::signal::ctrl_c().await {
                Ok(()) => {
                    count += 1;
                    if count >= 2 {
                        force_signal.cancel();
                        break;
                    }
                    let _ = signals.send(Ok(()));
                }
                Err(error) => {
                    let _ = signals.send(Err(error));
                    break;
                }
            }
        }
    });
    let result = tokio::select! {
        biased;
        _ = force_quit.cancelled() => Ok(130),
        res = execute(args, &mut interrupted) => res,
    };
    listener.abort();
    match result {
        Ok(code) => code,
        Err((code, message)) => {
            eprintln!("chui: {message}");
            code
        }
    }
}

#[derive(Clone)]
pub(crate) struct RuntimeRegistryRef(pub std::sync::Arc<tiechui_runtime::Registry>);

impl std::fmt::Debug for RuntimeRegistryRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeRegistryRef(..)")
    }
}

/// What the command line, or an app-server client, asks of the sessions it opens.
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    pub home: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub resume: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub mode: Option<String>,
    pub approval: Option<String>,
    pub bot_host: Option<crate::bot::BotHostRef>,
    pub task_host: Option<crate::task_cli::TaskHostRef>,
    pub runtimes: Option<RuntimeRegistryRef>,
}

impl Options {
    /// Arguments the subcommand does not define are absent.
    pub(crate) fn from_args(args: &ArgMatches) -> Self {
        let get = |id: &str| args.try_get_one::<String>(id).ok().flatten().cloned();
        let yolo = args.try_get_one::<bool>("yolo").ok().flatten().copied() == Some(true);
        Self {
            home: None,
            cwd: get("cwd").map(PathBuf::from),
            resume: get("resume"),
            model: get("model"),
            thinking: get("thinking"),
            mode: if yolo {
                Some("yolo".into())
            } else {
                get("mode")
            },
            approval: get("approval"),
            bot_host: None,
            task_host: None,
            runtimes: None,
        }
    }
}

/// The working directory as given, its canonical form, the config paths, and the Tiechui home.
pub(crate) fn locations(
    options: &Options,
) -> Result<(PathBuf, PathBuf, ConfigPaths, PathBuf), Failure> {
    let given = match &options.cwd {
        Some(path) => path.clone(),
        None => std::env::current_dir().map_err(config_error)?,
    };
    locations_with_home(given, options.home.as_deref())
}

#[cfg(feature = "workspace")]
fn restore_missing_worktree(
    given: PathBuf,
    explicit_home: Option<&std::path::Path>,
) -> Result<PathBuf, Failure> {
    if given.exists() {
        return Ok(given);
    }
    let home = match explicit_home {
        Some(h) => h.to_path_buf(),
        None => match ConfigPaths::discover_home() {
            Ok(h) => h,
            Err(_) => return Ok(given),
        },
    };
    let env = crate::setup::user_config(&home.join("config.toml"))
        .map(|c| c.network.subprocess_env())
        .unwrap_or_default();
    match tiechui_workspace::ensure_worktree_checkout(&home, &given, &env)
        .map_err(|e| config_error(e.0))?
    {
        Some(restored) => Ok(restored),
        None => Ok(given),
    }
}

pub(crate) fn locations_with_home(
    given: PathBuf,
    explicit_home: Option<&std::path::Path>,
) -> Result<(PathBuf, PathBuf, ConfigPaths, PathBuf), Failure> {
    #[cfg(feature = "workspace")]
    let given = restore_missing_worktree(given, explicit_home)?;
    let given = tiechui_session::resolve_cwd(&given).map_err(config_error)?;
    let cwd = given
        .canonicalize()
        .map_err(|error| config_error(format!("{}: {error}", given.display())))?;
    let paths = match explicit_home {
        Some(home) => ConfigPaths::for_home(home, &cwd),
        None => ConfigPaths::discover(&cwd),
    }
    .map_err(config_error)?;
    let home = paths
        .user
        .parent()
        .ok_or_else(|| config_error("missing config directory"))?
        .to_owned();
    Ok((given, cwd, paths, home))
}

/// Which session `prepare` opens.
pub(crate) enum Open {
    /// `--resume <ID>` when given, otherwise a new session, in `--cwd`.
    Args,
    /// A new session in this directory.
    New(PathBuf),
    /// This session file, in its own working directory.
    Path(PathBuf),
}

pub(crate) struct Prepared {
    pub handle: SessionHandle,
    pub subprocesses: crate::prepare::SessionSubprocesses,
    pub mcp_hot: Option<crate::prepare::McpHotReload>,
    /// The session's thread id.
    pub id: String,
    pub tui: tiechui_config::TuiConfig,
    /// The working directory as given.
    pub cwd: PathBuf,
    pub path: PathBuf,
    pub bot_lease: Option<std::sync::Arc<dyn crate::bot::BotCredentialHandle>>,
    pub subagents: Option<tiechui_module_subagents::SubagentsHandle>,
}

/// The running session and the loaded `[tui]` settings. Problems that do not stop the
/// session are added to `warnings`, also when a later one does.
/// An interactive session asks the client through its interaction queue; others use the
/// headless approval policy and decline elicitations.
pub(crate) async fn prepare(
    options: &Options,
    cancel: CancellationToken,
    interactive: bool,
    open: Open,
    epoch: SessionEpoch,
    schedules: &tiechui_module_loop::Schedules,
    warnings: &mut Vec<String>,
) -> Result<Prepared, Failure> {
    crate::prepare::run(
        options,
        cancel,
        interactive,
        open,
        epoch,
        schedules,
        warnings,
    )
    .await
}

/// What the command line asks of a resumed session, sent once its thread starts.
pub(crate) fn startup(args: &ArgMatches) -> Result<Vec<Op>, Failure> {
    let mut ops = Vec::new();
    if let Some(model) = args.get_one::<String>("model") {
        let model = parse_model(model)?;
        ops.push(Op::SetModel {
            provider: model.provider,
            model: model.model.0,
        });
    }
    if let Some(level) = args.get_one::<String>("thinking") {
        ops.push(Op::SetThinking {
            level: serde_json::from_value(serde_json::Value::String(level.clone()))
                .map_err(config_error)?,
        });
    }
    Ok(ops)
}

pub(crate) fn parse_model(value: &str) -> Result<ModelRef, Failure> {
    let (provider, _) = value
        .split_once('/')
        .ok_or_else(|| config_error("expected <provider>/<id>"))?;
    Ok(ModelRef {
        provider: provider.into(),
        model: ModelId(value.into()),
    })
}

struct ExecCleanup {
    shutdown: CancellationToken,
    subprocesses: crate::prepare::SessionSubprocesses,
    armed: bool,
}

impl Drop for ExecCleanup {
    fn drop(&mut self) {
        if self.armed {
            self.shutdown.cancel();
            self.subprocesses.kill_now();
        }
    }
}

async fn abort_prepare_on_signal(
    shutdown: &CancellationToken,
    signal: Option<io::Result<()>>,
    prepare_fut: impl std::future::Future<Output = Result<Prepared, Failure>>,
) -> Result<i32, Failure> {
    shutdown.cancel();
    if let Ok(prepared) = prepare_fut.await {
        drop(prepared.handle.submissions);
        let _ = prepared.handle.task.await;
        prepared.subprocesses.teardown().await;
    }
    signal
        .ok_or_else(|| runtime_error("signal listener stopped"))?
        .map_err(runtime_error)?;
    Ok(130)
}

async fn execute(
    args: &ArgMatches,
    signals: &mut mpsc::UnboundedReceiver<io::Result<()>>,
) -> Result<i32, Failure> {
    let shutdown = CancellationToken::new();
    let mut warnings = Vec::new();
    let schedules = Default::default();
    let options = Options::from_args(args);
    let prepared = {
        let prepare_fut = prepare(
            &options,
            shutdown.clone(),
            false,
            Open::Args,
            SessionEpoch(0),
            &schedules,
            &mut warnings,
        );
        tokio::pin!(prepare_fut);
        tokio::select! {
            biased;
            signal = signals.recv() => {
                return abort_prepare_on_signal(&shutdown, signal, prepare_fut).await;
            }
            result = &mut prepare_fut => result,
        }
    };
    for warning in &warnings {
        eprintln!("{warning}");
    }
    let prepared = prepared?;
    let mut handle = prepared.handle;
    let mut cleanup = ExecCleanup {
        shutdown: shutdown.clone(),
        subprocesses: prepared.subprocesses,
        armed: true,
    };
    let result = drive(args, signals, &mut handle).await;
    cleanup.armed = false;
    shutdown.cancel();
    drop(handle.submissions);
    let settled = handle
        .task
        .await
        .map_err(runtime_error)?
        .map_err(runtime_error);
    std::mem::take(&mut cleanup.subprocesses).teardown().await;
    let code = result?;
    settled?;
    Ok(code)
}

#[derive(Default)]
struct DriveState {
    thread: Option<(ThreadId, SessionEpoch)>,
    turn: Option<TurnId>,
    in_turn: bool,
    subagents_pending: bool,
    was_interrupted: bool,
    status: Option<TurnStatus>,
}

impl DriveState {
    fn exit_code(&self) -> i32 {
        if self.was_interrupted || self.status == Some(TurnStatus::Interrupted) {
            130
        } else if self.status == Some(TurnStatus::Completed) {
            0
        } else {
            1
        }
    }

    fn should_finish(&self, turn_status: TurnStatus) -> bool {
        self.was_interrupted || turn_status != TurnStatus::Completed || !self.subagents_pending
    }

    fn update_extension(&mut self, name: &str, data: &serde_json::Value) {
        if name == SUBAGENTS_EVENT
            && let Ok(view) = serde_json::from_value::<SubagentsView>(data.clone())
        {
            self.subagents_pending = view.has_pending_work();
        }
    }

    async fn on_signal(
        &mut self,
        signal: Option<io::Result<()>>,
        handle: &SessionHandle,
    ) -> Result<bool, Failure> {
        signal
            .ok_or_else(|| runtime_error("signal listener stopped"))?
            .map_err(runtime_error)?;
        self.was_interrupted = true;
        eprintln!("interrupting; press Ctrl-C again to force quit");
        if self.in_turn {
            if let (Some((id, epoch)), Some(turn_id)) = (&self.thread, &self.turn) {
                submit(
                    handle,
                    id,
                    *epoch,
                    Op::Interrupt {
                        turn_id: turn_id.clone(),
                    },
                )
                .await?;
            }
            return Ok(false);
        }
        if let Some((id, epoch)) = &self.thread {
            submit(handle, id, *epoch, Op::InterruptIdle).await?;
        }
        Ok(true)
    }

    async fn start_thread(
        &mut self,
        args: &ArgMatches,
        handle: &SessionHandle,
        thread_id: ThreadId,
        epoch: SessionEpoch,
    ) -> Result<(), Failure> {
        self.thread = Some((thread_id.clone(), epoch));
        for op in startup(args)? {
            submit(handle, &thread_id, epoch, op).await?;
        }
        let text = args
            .get_one::<String>("prompt")
            .cloned()
            .unwrap_or_default();
        submit(
            handle,
            &thread_id,
            epoch,
            Op::UserInput {
                content: vec![InputContent::Text { text }],
                delivery: InputDelivery::FollowUp,
                client_id: None,
            },
        )
        .await
    }

    async fn on_event(
        &mut self,
        args: &ArgMatches,
        handle: &SessionHandle,
        event: Event,
    ) -> Result<bool, Failure> {
        match event.event {
            EventKind::ThreadStarted { .. } => {
                self.start_thread(args, handle, event.thread_id, event.epoch)
                    .await?;
            }
            EventKind::TurnStarted { turn } => {
                self.in_turn = true;
                if self.was_interrupted {
                    submit(
                        handle,
                        &event.thread_id,
                        event.epoch,
                        Op::Interrupt {
                            turn_id: turn.id.clone(),
                        },
                    )
                    .await?;
                }
                self.turn = Some(turn.id);
            }
            EventKind::Extension { name, data } => self.update_extension(&name, &data),
            EventKind::TurnCompleted { turn } => {
                self.in_turn = false;
                self.turn = None;
                self.status = Some(turn.status);
                return Ok(self.should_finish(turn.status));
            }
            EventKind::Error { .. } => self.status = Some(TurnStatus::Failed),
            _ => {}
        }
        Ok(false)
    }
}

async fn drive(
    args: &ArgMatches,
    signals: &mut mpsc::UnboundedReceiver<io::Result<()>>,
    handle: &mut SessionHandle,
) -> Result<i32, Failure> {
    let mut output = Output {
        json: args.get_flag("json"),
        assistants: HashMap::new(),
        line_open: false,
    };
    let mut state = DriveState::default();
    loop {
        tokio::select! {
            biased;
            signal = signals.recv() => {
                if state.on_signal(signal, handle).await? {
                    break;
                }
            }
            received = handle.events.recv() => {
                let event = received.map_err(runtime_error)?;
                output.event(&event).map_err(runtime_error)?;
                if state.on_event(args, handle, event).await? {
                    break;
                }
            }
        }
    }
    Ok(state.exit_code())
}

async fn submit(
    handle: &SessionHandle,
    thread: &ThreadId,
    epoch: SessionEpoch,
    op: Op,
) -> Result<(), Failure> {
    handle
        .submissions
        .send(Box::new(Submission {
            id: SubmissionId("exec".into()),
            thread_id: thread.clone(),
            epoch,
            op,
        }))
        .await
        .map_err(runtime_error)
}

struct Output {
    json: bool,
    assistants: HashMap<ItemId, usize>,
    line_open: bool,
}

impl Output {
    fn event(&mut self, event: &Event) -> io::Result<()> {
        let mut stdout = io::stdout().lock();
        if self.json {
            serde_json::to_writer(&mut stdout, event)?;
            writeln!(stdout)?;
        } else {
            match &event.event {
                EventKind::ItemStarted {
                    item: Item::Known(KnownItem::AssistantMessage { id, .. }),
                    ..
                } => {
                    self.assistants.insert(id.clone(), 0);
                }
                EventKind::ItemDelta { item_id, delta, .. } => {
                    if let Some(bytes) = self.assistants.get_mut(item_id) {
                        write!(stdout, "{delta}")?;
                        if !delta.is_empty() {
                            self.line_open = !delta.ends_with('\n');
                        }
                        *bytes += delta.len();
                    }
                }
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::AssistantMessage { id, text }),
                    ..
                } => {
                    let bytes = self.assistants.remove(id).unwrap_or(0);
                    if let Some(suffix) = text.get(bytes..) {
                        write!(stdout, "{suffix}")?;
                        if !suffix.is_empty() {
                            self.line_open = !suffix.ends_with('\n');
                        }
                    }
                    self.end_line(&mut stdout)?;
                }
                _ => {}
            }
        }
        // Usage can arrive before ItemCompleted while streamed text is still open.
        if matches!(
            &event.event,
            EventKind::ThreadStarted { .. }
                | EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::ToolCall { .. }),
                    ..
                }
                | EventKind::TokenUsageUpdated { .. }
                | EventKind::Error { .. }
                | EventKind::CompactionStarted { .. }
                | EventKind::CompactionProgress { .. }
                | EventKind::CompactionEnded { .. }
                | EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::Compaction { degraded: true, .. }),
                    ..
                }
                | EventKind::RequestRetry { .. }
                | EventKind::TurnCompleted { .. }
        ) {
            self.end_line(&mut stdout)?;
        }
        stdout.flush()?;
        match &event.event {
            EventKind::ThreadStarted { .. } => eprintln!("session: {}", event.thread_id.0),
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::ToolCall { name, .. }),
                ..
            } => eprintln!("tool: {name}"),
            EventKind::TokenUsageUpdated { last, .. } => eprintln!(
                "usage: input={} output={} cache_read={} cache_write={}",
                last.input, last.output, last.cache_read, last.cache_write
            ),
            EventKind::Error { message } => eprintln!("error: {message}"),
            EventKind::CompactionStarted { reason } => eprintln!("compaction: {reason:?}"),
            EventKind::CompactionProgress {
                phase,
                retries,
                shrinks,
                ..
            } => eprintln!("compaction: {phase:?} (retries={retries} input_reductions={shrinks})"),
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::Compaction { degraded: true, .. }),
                ..
            } => eprintln!("compaction: degraded; earlier messages were omitted from the summary"),
            EventKind::CompactionEnded {
                aborted,
                error,
                paused,
                ..
            } => {
                if *aborted {
                    eprintln!("Compaction cancelled");
                } else if let Some(error) = error {
                    eprintln!("{error}");
                }
                if let Some(paused) = paused {
                    eprintln!("{paused}");
                }
            }
            EventKind::RequestRetry {
                attempt,
                max_retries,
                delay_ms,
                message,
                ..
            } => {
                let limit = max_retries.map(|max| format!("/{max}")).unwrap_or_default();
                let state = delay_ms
                    .map(|ms| format!("in {ms}ms"))
                    .unwrap_or_else(|| "starting".into());
                eprintln!(
                    "retry: {attempt}{limit} {state}: {}",
                    message.replace(['\n', '\r'], " ")
                );
            }
            EventKind::TurnCompleted { turn } => eprintln!("turn: {:?}", turn.status),
            _ => {}
        }
        Ok(())
    }

    fn end_line(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        if self.line_open {
            writeln!(stdout)?;
            self.line_open = false;
        }
        Ok(())
    }
}
