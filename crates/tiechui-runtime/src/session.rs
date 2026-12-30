//! `ExternalSession`: one external runtime's thread as a session. It consumes the same
//! submissions and publishes the same events as `tiechui_core::SessionActor`, so the
//! app-server serves it through the same `SessionHandle`.

mod branch;
mod idle_compaction;
mod runtime_status;
#[cfg(test)]
mod session_notice_tests;
pub use branch::{SessionHistory, starts_turn};
pub use idle_compaction::IdleCompactionPolicy;
pub use runtime_status::LimitsHook;

use std::collections::{HashMap, HashSet, hash_map};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tiechui_core::queue::{
    InputBatch, InputQueue, QueueChange, UserAnchor, UserItemIds, queued_input, user_entry,
};
use tiechui_core::{
    EventBus, NoticeInFlight, SessionHandle, SessionInbox, SessionInboxItem, SessionInboxReceiver,
    SubmissionReceipt,
};
use tiechui_model::ModelId;
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, BackgroundNotification,
    CLAUDE_PROJECT_SETTINGS_EVENT, CommandInfo, DerivedReason, IdleCompactionOutcome,
    IdleCompactionSkip, InputContent, InputDelivery, Item, ItemId, MessageId, ModelInfo,
    NotificationItem, Op, PERMISSION_MODE_EVENT, PLAN_EVENT, QueueError, QueuePauseReason,
    QueueTarget, QueuedInput, RuntimeCapabilities, RuntimeHandoff, RuntimeOptions, SessionEpoch,
    SessionPlanView, SessionStarted, SubagentItem, SubagentState, SubagentStatus, Submission,
    SubmissionId, ThreadId, TokenUsage, TurnFailure, TurnId, TurnStatus,
};
use tiechui_session::{EntryKind, ModelRef, SessionStore};
#[cfg(test)]
use tokio::sync::broadcast;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backend::{
    Backend, BackendEvent, BackendItem, BuiltinMcpConfig, CommandAction, ProjectTrust, StartParams,
    Started, SteerOutcome, Steered, TurnStart,
};
use crate::{history, options};

/// How long an interrupt may take to end the turn before the session ends it itself.
pub const INTERRUPT_WINDOW: Duration = Duration::from_secs(10);

const INTERRUPT_WINDOW_ENV: &str = "CHUI_EXTERNAL_INTERRUPT_WINDOW_MS";
const EVENT_CAPACITY: usize = 8192;

/// Which session `open_session` opens.
#[derive(Debug, Clone)]
pub enum Open {
    New {
        cwd: PathBuf,
        inline_visuals: bool,
        origin: Option<tiechui_session::SessionOrigin>,
    },
    /// This session file, in its own working directory.
    Path(PathBuf),
    From {
        path: PathBuf,
        origin: SessionOrigin,
    },
    /// A child session with its own private store and no main-session side effects.
    Subagent { path: PathBuf, cwd: PathBuf },
}

type EnvHookFn =
    dyn Fn(&str, &std::path::Path) -> Result<Vec<(String, String)>, String> + Send + Sync;

#[derive(Clone)]
pub struct EnvHook(Arc<EnvHookFn>);

impl EnvHook {
    pub fn new(
        f: impl Fn(&str, &std::path::Path) -> Result<Vec<(String, String)>, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(f))
    }

    pub fn resolve(
        &self,
        id: &str,
        cwd: &std::path::Path,
    ) -> Result<Vec<(String, String)>, String> {
        (self.0)(id, cwd)
    }

    pub fn chain(self, next: Self) -> Self {
        Self::new(move |id, cwd| {
            let mut merged = self.resolve(id, cwd)?;
            for (key, value) in next.resolve(id, cwd)? {
                if let Some((_, existing)) = merged
                    .iter_mut()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&key))
                {
                    *existing = value;
                } else {
                    merged.push((key, value));
                }
            }
            Ok(merged)
        })
    }
}

impl std::fmt::Debug for EnvHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvHook(..)")
    }
}

pub struct McpPlanRequest {
    pub plan: SessionPlanView,
    pub reply: tokio::sync::oneshot::Sender<Result<(), String>>,
}

type McpHookFn = dyn Fn(
        &str,
        &std::path::Path,
        Option<&tiechui_session::SessionVisuals>,
        mpsc::Sender<McpPlanRequest>,
    ) -> Result<Option<BuiltinMcpConfig>, String>
    + Send
    + Sync;

#[derive(Clone)]
pub struct McpHook(Arc<McpHookFn>);

impl McpHook {
    pub fn new(
        f: impl Fn(
            &str,
            &std::path::Path,
            Option<&tiechui_session::SessionVisuals>,
            mpsc::Sender<McpPlanRequest>,
        ) -> Result<Option<BuiltinMcpConfig>, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(f))
    }
}

impl std::fmt::Debug for McpHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpHook(..)")
    }
}

#[derive(Debug, Clone)]
pub enum SessionOrigin {
    Switch {
        from_runtime: String,
        from_thread_id: Option<String>,
    },
    Fork {
        thread_id: String,
        source: Option<history::NativeTurn>,
    },
    Handoff {
        from_thread_id: String,
        branch_to: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub home: PathBuf,
    pub open: Open,
    pub epoch: SessionEpoch,
    pub model: Option<String>,
    pub runtime_options: Option<RuntimeOptions>,
    /// `rules`, `auto` or `yolo`.
    pub mode: Option<String>,
    pub interrupt_window: Duration,
    pub idle_compaction: Option<IdleCompactionPolicy>,
    pub env_hook: Option<EnvHook>,
    pub mcp_hook: Option<McpHook>,
    pub limits_hook: Option<LimitsHook>,
    pub project_trust: ProjectTrust,
    #[cfg(test)]
    pub(crate) end_snapshot_delay: Option<Duration>,
}

impl SessionConfig {
    pub fn new(home: PathBuf, open: Open) -> Self {
        Self {
            home,
            open,
            epoch: SessionEpoch(0),
            model: None,
            runtime_options: None,
            mode: None,
            interrupt_window: crate::process::overridable(INTERRUPT_WINDOW, INTERRUPT_WINDOW_ENV),
            idle_compaction: None,
            env_hook: None,
            mcp_hook: None,
            limits_hook: None,
            project_trust: ProjectTrust::Undecided,
            #[cfg(test)]
            end_snapshot_delay: None,
        }
    }

    pub fn push_env_hook(&mut self, hook: EnvHook) {
        self.env_hook = Some(match self.env_hook.take() {
            Some(existing) => existing.chain(hook),
            None => hook,
        });
    }
}

/// Coordinates callers that must wait for in-flight background end-of-turn snapshots.
#[derive(Clone)]
pub struct SnapshotWaiter {
    in_flight: Arc<watch::Sender<usize>>,
}

impl Default for SnapshotWaiter {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(0);
        Self {
            in_flight: Arc::new(tx),
        }
    }
}

struct SnapshotGuard {
    in_flight: Arc<watch::Sender<usize>>,
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        self.in_flight
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

impl SnapshotWaiter {
    fn enter(&self) -> SnapshotGuard {
        self.in_flight.send_modify(|count| *count += 1);
        SnapshotGuard {
            in_flight: self.in_flight.clone(),
        }
    }

    pub fn is_busy(&self) -> bool {
        *self.in_flight.borrow() > 0
    }

    pub async fn wait(&self) {
        let mut rx = self.in_flight.subscribe();
        let _ = rx.wait_for(|count| *count == 0).await;
    }
}

/// Tracks whether an external runtime has active background work (subagents or background tasks)
/// and wakes watchers when it transitions.
#[derive(Clone)]
pub struct BackgroundWork {
    busy: Arc<watch::Sender<bool>>,
}

impl Default for BackgroundWork {
    fn default() -> Self {
        Self::new(false)
    }
}

impl BackgroundWork {
    pub fn new(initial: bool) -> Self {
        let (tx, _rx) = watch::channel(initial);
        Self { busy: Arc::new(tx) }
    }

    pub fn is_busy(&self) -> bool {
        *self.busy.borrow()
    }

    pub fn set(&self, busy: bool) {
        self.busy.send_if_modified(|current| {
            if *current == busy {
                false
            } else {
                *current = busy;
                true
            }
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.busy.subscribe()
    }
}

/// A started session.
pub struct Opened {
    pub handle: SessionHandle,
    pub history: SessionHistory,
    pub initial_handoff: Option<RuntimeHandoff>,
    pub visuals: Option<tiechui_session::SessionVisuals>,
    /// The local session id.
    pub id: String,
    /// The backend's actual thread id after starting or resuming.
    pub external_id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub end_snapshots: SnapshotWaiter,
    pub background_work: BackgroundWork,
}

async fn open_runtime_store(
    runtime: &str,
    config: &SessionConfig,
    shutdown: &CancellationToken,
) -> Result<(SessionStore, Option<tiechui_session::SessionVisuals>), String> {
    let runtime_id = runtime.to_owned();
    let has_origin = matches!(config.open, Open::From { .. });
    let (home, open, cancel) = (config.home.clone(), config.open.clone(), shutdown.clone());
    tokio::task::spawn_blocking(move || {
        let store = match open {
            Open::New {
                cwd,
                inline_visuals,
                origin,
            } => SessionStore::create_for_runtime(
                &home,
                &cwd,
                Some(&runtime_id),
                inline_visuals,
                origin,
                &cancel,
            ),
            Open::Path(path) => SessionStore::open(&path, &cancel),
            Open::From { path, origin } => open_from_origin(&path, origin, &cancel),
            Open::Subagent { path, cwd } => {
                SessionStore::open_or_create_for_runtime(&path, &cwd, &runtime_id, &cancel)
            }
        }
        .map_err(|error| error.to_string())?;
        if !has_origin {
            let stored = tiechui_session::stored_runtime(&store);
            if stored.as_deref() != Some(runtime_id.as_str()) {
                return Err(format!(
                    "{} belongs to runtime {}, not {runtime_id}",
                    store.path().display(),
                    stored.as_deref().unwrap_or("chui")
                ));
            }
        }
        let visuals = store.visuals(&home).map_err(|error| error.to_string())?;
        Ok((store, visuals))
    })
    .await
    .map_err(|error| error.to_string())?
}

fn open_from_origin(
    path: &std::path::Path,
    origin: SessionOrigin,
    cancel: &CancellationToken,
) -> Result<SessionStore, tiechui_session::SessionError> {
    let mut store = SessionStore::open(path, cancel)?;
    if let SessionOrigin::Handoff {
        branch_to: Some(entry),
        ..
    } = origin
    {
        store.branch_to(&entry)?;
    }
    Ok(store)
}

fn resolve_start_env(
    hook: Option<&EnvHook>,
    id: &str,
    cwd: &std::path::Path,
) -> Result<Vec<(String, String)>, String> {
    match hook {
        Some(hook) => hook.resolve(id, cwd),
        None => Ok(Vec::new()),
    }
}

async fn configure_options(
    backend: &mut dyn Backend,
    started: &mut Started,
    stored: &RuntimeOptions,
    patch: Option<&RuntimeOptions>,
) -> Result<RuntimeOptions, String> {
    let mut requested = if let Some(patch) = patch {
        options::validate(&started.model, patch)?;
        stored.with_patch(patch)
    } else {
        stored.clone()
    };
    let effective = options::resolve(&started.model, &requested, Some(&started.runtime_options));
    started.runtime_options = if !requested.is_empty() && !effective.is_empty() {
        let applied = backend.set_runtime_options(&effective).await?;
        if applied != effective {
            requested = applied.clone();
        }
        applied
    } else {
        effective
    };
    Ok(requested)
}

struct ResumePoint {
    stored_thread: Option<String>,
    resume: Option<String>,
    resume_at: Option<history::NativeTurn>,
}

fn select_resume_point(
    store: &SessionStore,
    runtime: &str,
    origin: Option<&SessionOrigin>,
) -> ResumePoint {
    let stored_thread = history::external_id_for(store, runtime);
    let (resume, resume_at) = match origin {
        Some(SessionOrigin::Fork { thread_id, source }) => {
            (Some(thread_id.clone()), source.clone())
        }
        Some(SessionOrigin::Handoff { .. }) => (None, None),
        _ => (
            stored_thread.clone(),
            stored_thread
                .as_deref()
                .and_then(|thread| history::pending_revert(store, thread)),
        ),
    };
    ResumePoint {
        stored_thread,
        resume,
        resume_at,
    }
}

struct LaunchInputs {
    is_subagent: bool,
    is_new: bool,
    stored_model: Option<String>,
    requested_model: Option<String>,
    stored_options: RuntimeOptions,
    requested_mode: Option<&'static str>,
    effective_mode: String,
    persist_initial_mode: bool,
}

fn prepare_launch_inputs(
    store: &SessionStore,
    runtime: &str,
    config: &SessionConfig,
) -> LaunchInputs {
    let is_subagent = matches!(config.open, Open::Subagent { .. });
    let is_new =
        matches!(config.open, Open::New { .. }) || (is_subagent && store.entries().is_empty());
    let stored_model = history::stored_model(store, runtime);
    let requested_model = config
        .model
        .as_deref()
        .map(|m| strip_runtime_prefix(runtime, m))
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .or_else(|| stored_model.clone());
    let stored_options = history::stored_options(store, runtime).unwrap_or_default();
    let stored_mode = tiechui_session::stored_permission_mode(store);
    let explicit_mode = config
        .mode
        .as_deref()
        .map(|mode| tiechui_session::normalize_permission_mode(mode).unwrap_or("rules"));
    let requested_mode = explicit_mode.or(stored_mode);
    LaunchInputs {
        is_subagent,
        is_new,
        stored_model,
        requested_model,
        stored_options,
        requested_mode,
        effective_mode: requested_mode.unwrap_or("rules").to_owned(),
        persist_initial_mode: explicit_mode.is_some() && explicit_mode != stored_mode,
    }
}

struct StartedBackend {
    started: Started,
    backend_events: mpsc::Receiver<BackendEvent>,
    thread_options: RuntimeOptions,
    requested_options: RuntimeOptions,
}

async fn start_and_configure_backend(
    runtime: &str,
    backend: &mut dyn Backend,
    origin: Option<&SessionOrigin>,
    config: &SessionConfig,
    params: StartParams,
    stored_options: &RuntimeOptions,
) -> Result<StartedBackend, String> {
    let (mut started, backend_events) = match backend.start(params).await {
        Ok(started) => started,
        Err(error) => {
            backend.shutdown().await;
            return Err(error);
        }
    };
    if matches!(origin, Some(SessionOrigin::Fork { .. })) && !started.resumed {
        backend.shutdown().await;
        return Err(format!("{runtime} could not resume the forked thread"));
    }
    let thread_options = started.runtime_options.clone();
    let requested_options = match configure_options(
        backend,
        &mut started,
        stored_options,
        config.runtime_options.as_ref(),
    )
    .await
    {
        Ok(options) => options,
        Err(error) => {
            backend.shutdown().await;
            return Err(error);
        }
    };
    if let Some(patch) = &config.runtime_options
        && let Some(error) = options::rejection(runtime, patch, &started.runtime_options)
    {
        backend.shutdown().await;
        return Err(error);
    }
    Ok(StartedBackend {
        started,
        backend_events,
        thread_options,
        requested_options,
    })
}

fn select_handoff_state(
    store: &SessionStore,
    runtime: &str,
    origin: Option<&SessionOrigin>,
    resume: Option<&str>,
    started: &Started,
) -> (
    Option<String>,
    Option<RuntimeHandoff>,
    Option<RuntimeHandoff>,
) {
    let initial_switch = origin.and_then(|_| {
        let from = tiechui_session::stored_runtime(store)
            .unwrap_or_else(|| tiechui_protocol::DEFAULT_RUNTIME.to_owned());
        (from != runtime).then_some(from)
    });
    let handoff_from = match origin {
        Some(SessionOrigin::Switch {
            from_runtime,
            from_thread_id,
        }) => Some((
            from_runtime.as_str(),
            from_thread_id.as_deref(),
            started.resumed,
        )),
        Some(SessionOrigin::Handoff { from_thread_id, .. }) => {
            Some((runtime, Some(from_thread_id.as_str()), false))
        }
        None if resume.is_some() && !started.resumed => Some((runtime, resume, false)),
        _ => None,
    };
    let (initial_handoff, pending_handoff) = if let Some((from, thread, resumed)) = handoff_from {
        let handoff = crate::handoff::build_handoff(
            store,
            from,
            thread,
            runtime,
            Some(&started.external_id),
            resumed,
        );
        (handoff, None)
    } else {
        let pending = crate::handoff::pending_handoff_for(store, runtime, &started.external_id);
        (None, pending)
    };
    (initial_switch, initial_handoff, pending_handoff)
}

struct SessionAssembly {
    runtime: String,
    capabilities: RuntimeCapabilities,
    backend: Box<dyn Backend>,
    config: SessionConfig,
    shutdown: CancellationToken,
    store: SessionStore,
    visuals: Option<tiechui_session::SessionVisuals>,
    queue: InputQueue,
    mcp_plans: mpsc::Receiver<McpPlanRequest>,
    launch: LaunchInputs,
    stored_thread: Option<String>,
    had_resume: bool,
    replay_on_start: bool,
    started_backend: StartedBackend,
    initial_switch: Option<String>,
    initial_handoff: Option<RuntimeHandoff>,
    pending_handoff: Option<RuntimeHandoff>,
}

/// Opens or creates the session file, starts the backend's thread (resuming the one the file
/// names) and runs the session until `shutdown` is cancelled, its submissions close or the
/// backend goes away.
pub async fn open_session(
    runtime: &str,
    capabilities: RuntimeCapabilities,
    mut backend: Box<dyn Backend>,
    config: SessionConfig,
    shutdown: CancellationToken,
) -> Result<Opened, String> {
    let (store, visuals) = open_runtime_store(runtime, &config, &shutdown).await?;
    let cwd = store.header().cwd.clone();
    let id = store.header().id.clone();
    let queue = InputQueue::restore(&store)?;
    let origin = match &config.open {
        Open::From { origin, .. } => Some(origin),
        _ => None,
    };
    let resume_point = select_resume_point(&store, runtime, origin);
    let launch = prepare_launch_inputs(&store, runtime, &config);
    let env = resolve_start_env(config.env_hook.as_ref(), &id, &cwd)?;
    let (plan_tx, mcp_plans) = mpsc::channel(1);
    let builtin_mcp = config
        .mcp_hook
        .as_ref()
        .map(|hook| (hook.0)(&id, &cwd, visuals.as_ref(), plan_tx))
        .transpose()?
        .flatten();
    let start_params = StartParams {
        cwd: cwd.clone(),
        home: config.home.clone(),
        visuals: visuals.clone(),
        model: launch.requested_model.clone(),
        mode: launch.requested_mode.map(str::to_owned),
        resume: resume_point.resume.clone(),
        resume_at: resume_point.resume_at,
        env,
        builtin_mcp,
        project_trust: config.project_trust,
    };
    let started_backend = start_and_configure_backend(
        runtime,
        &mut *backend,
        origin,
        &config,
        start_params,
        &launch.stored_options,
    )
    .await?;
    let (initial_switch, initial_handoff, pending_handoff) = select_handoff_state(
        &store,
        runtime,
        origin,
        resume_point.resume.as_deref(),
        &started_backend.started,
    );
    let replay_on_start = origin.is_some();
    Ok(spawn_opened_session(SessionAssembly {
        runtime: runtime.to_owned(),
        capabilities,
        backend,
        config,
        shutdown,
        store,
        visuals,
        queue,
        mcp_plans,
        launch,
        stored_thread: resume_point.stored_thread,
        had_resume: resume_point.resume.is_some(),
        replay_on_start,
        started_backend,
        initial_switch,
        initial_handoff,
        pending_handoff,
    }))
}

fn spawn_opened_session(assembly: SessionAssembly) -> Opened {
    let SessionAssembly {
        runtime,
        capabilities,
        backend,
        config,
        shutdown,
        store,
        visuals,
        queue,
        mcp_plans,
        launch,
        stored_thread,
        had_resume,
        replay_on_start,
        started_backend,
        initial_switch,
        initial_handoff,
        pending_handoff,
    } = assembly;
    let path = store.path().to_owned();
    let cwd = store.header().cwd.clone();
    let id = store.header().id.clone();
    let (events, receiver, state) = EventBus::new_with_receipts(EVENT_CAPACITY);
    let (inbox, session_inbox) = SessionInbox::channel();
    let (submissions, ops) = mpsc::channel(64);
    let (history, history_requests) = branch::channel();
    let StartedBackend {
        started,
        backend_events,
        thread_options,
        requested_options,
    } = started_backend;
    let model_ref = ModelRef {
        provider: runtime.clone(),
        model: ModelId(started.model.id.clone()),
    };
    let (context, total) = history::usage(&store);
    let tracks_turn_end = history::tracks_turn_end(&store);
    let initial_models = vec![started.model.clone()];
    let explicit_model_changed =
        config.model.is_some() && launch.stored_model.as_deref() != Some(started.model.id.as_str());
    let persist_initial_model = launch
        .requested_model
        .is_some_and(|m| launch.is_new || explicit_model_changed || m != started.model.id);
    let end_snapshots = SnapshotWaiter::default();
    let background_work = BackgroundWork::default();
    let resume_failed = had_resume && !started.resumed;
    let external_id = started.external_id.clone();
    let session = Session {
        runtime,
        capabilities,
        backend,
        startup_events: backend_events.len(),
        backend_events,
        history_requests,
        mcp_plans,
        session_inbox,
        store: Some(store),
        path: path.clone(),
        mode: launch.effective_mode,
        persist_initial_mode: launch.persist_initial_mode,
        persist_initial_options: requested_options != launch.stored_options,
        requested_options,
        accepted_options: options::matching_preferences(&launch.stored_options, &thread_options),
        thread_options,
        started,
        models: initial_models,
        commands: Vec::new(),
        model_ref,
        persist_initial_model,
        initial_switch,
        initial_handoff: initial_handoff.clone(),
        pending_handoff,
        in_flight_handoff: None,
        replay_on_start,
        publishing: false,
        tracks_turn_end,
        turns: turn_state::TurnLog::new(ThreadId(id.clone()), config.epoch, events),
        last_turn: None,
        queue,
        starting_turn: None,
        pending_turn_start: None,
        pending_completion: None,
        pending_steers: HashMap::new(),
        withdrawn_steers: Vec::new(),
        approvals: Vec::new(),
        active_subagents: HashSet::new(),
        background_work: background_work.clone(),
        context,
        total,
        interrupt_at: None,
        interrupt_window: config.interrupt_window,
        persisted: HashSet::new(),
        persist_thread: stored_thread.as_ref() != Some(&external_id),
        resume_failed,
        home: config.home.clone(),
        cwd: cwd.clone(),
        cancel: shutdown.clone(),
        end_snapshots: end_snapshots.clone(),
        is_subagent: launch.is_subagent,
        compaction: idle_compaction::State::default(),
        idle_compaction: config.idle_compaction,
        runtime_compaction: runtime_status::RuntimeCompaction::default(),
        limits_hook: config.limits_hook,
        #[cfg(test)]
        end_snapshot_delay: config.end_snapshot_delay,
    };
    let task = tokio::spawn(session.run(ops, shutdown));
    Opened {
        history,
        initial_handoff,
        visuals,
        handle: SessionHandle {
            submissions,
            events: receiver,
            state,
            inbox,
            task,
        },
        id,
        external_id,
        path,
        cwd,
        end_snapshots,
        background_work,
    }
}

mod turn_state {
    use tiechui_core::EventBus;
    use tiechui_protocol::{
        ApprovalId, ApprovalRequest, CommandInfo, Event, EventKind, Item, ItemId, ModelInfo,
        QueueTarget, QueuedInput, RuntimeOptions, SessionEpoch, SubmissionId, Thread, ThreadId,
        TokenUsage, Turn, TurnFailure, TurnId, TurnStatus,
    };
    use tiechui_session::{EntryKind, ModelRef};

    use crate::{TurnActivity, history};

    const ACTIVITY: &str = "tiechui.runtime.activity";

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum TurnKind {
        Root { retry: bool },
        Derived,
    }

    impl TurnKind {
        pub(super) fn is_derived(self) -> bool {
            matches!(self, Self::Derived)
        }

        pub(super) fn is_retry(self) -> bool {
            matches!(self, Self::Root { retry: true })
        }
    }

    struct OpenTurn {
        turn: Turn,
        kind: TurnKind,
        native_turn_id: Option<String>,
        model_ref: ModelRef,
        runtime_options: RuntimeOptions,
        activity: Option<TurnActivity>,
    }

    pub(super) struct ClosingTurn {
        turn: Turn,
        kind: TurnKind,
        native_turn_id: Option<String>,
    }

    impl ClosingTurn {
        pub(super) fn turn_id(&self) -> &TurnId {
            &self.turn.id
        }

        pub(super) fn end_entry(&self, thread: &str) -> EntryKind {
            history::turn_end_entry(
                &self.turn.id,
                self.turn.status,
                self.turn.error.as_deref(),
                self.turn.failure.clone(),
                self.turn.model.as_deref(),
                self.turn.items.is_empty().then_some(self.turn.started_at),
                self.native_turn_id.as_ref().map(|id| history::NativeTurn {
                    thread: thread.to_owned(),
                    id: id.clone(),
                }),
            )
        }

        pub(super) fn is_derived(&self) -> bool {
            self.kind.is_derived()
        }

        pub(super) fn is_retry(&self) -> bool {
            self.kind.is_retry()
        }
    }

    /// Owns the live `EventBus` and currently open `Turn` snapshot so item and turn lifecycle
    /// mutations cannot diverge from the emitted event stream.
    pub(super) struct TurnLog {
        thread: ThreadId,
        epoch: SessionEpoch,
        events: EventBus,
        turn: Option<OpenTurn>,
        submission: Option<SubmissionId>,
        turn_totals: std::collections::HashMap<TurnId, TokenUsage>,
    }

    impl TurnLog {
        pub(super) fn new(thread: ThreadId, epoch: SessionEpoch, events: EventBus) -> Self {
            Self {
                thread,
                epoch,
                events,
                turn: None,
                submission: None,
                turn_totals: std::collections::HashMap::new(),
            }
        }

        pub(super) fn thread(&self) -> &ThreadId {
            &self.thread
        }

        pub(super) fn advance_epoch(&mut self) {
            self.epoch.0 += 1;
        }

        pub(super) fn accepts(&self, submission: &tiechui_protocol::Submission) -> bool {
            self.thread == submission.thread_id && self.epoch == submission.epoch
        }

        pub(super) fn receipt(&self, id: &SubmissionId, receipt: tiechui_core::SubmissionReceipt) {
            self.events.resolve_receipt(id, receipt);
        }

        pub(super) fn set_submission(
            &mut self,
            submission: Option<SubmissionId>,
        ) -> Option<SubmissionId> {
            std::mem::replace(&mut self.submission, submission)
        }

        pub(super) fn turn_id(&self) -> Option<TurnId> {
            self.turn.as_ref().map(|open| open.turn.id.clone())
        }

        pub(super) fn turn_model_ref(&self) -> Option<&ModelRef> {
            self.turn.as_ref().map(|open| &open.model_ref)
        }

        pub(super) fn matches_target(&self, target: &QueueTarget) -> bool {
            self.turn.as_ref().is_some_and(|turn| {
                turn.model_ref.provider == target.runtime
                    && turn.model_ref.model.0 == target.model
                    && turn.runtime_options == target.runtime_options
            })
        }

        pub(super) fn is_open(&self) -> bool {
            self.turn.is_some()
        }

        pub(super) fn open_root(&self) -> bool {
            self.turn
                .as_ref()
                .is_some_and(|open| !open.kind.is_derived())
        }

        pub(super) fn open_derived(&self) -> bool {
            self.turn
                .as_ref()
                .is_some_and(|open| open.kind.is_derived())
        }

        pub(super) fn receiving_turn(&self) -> Option<&TurnId> {
            self.turn
                .as_ref()
                .filter(|open| !open.kind.is_derived() || open.activity.is_some())
                .map(|open| &open.turn.id)
        }

        pub(super) fn find_memory_consolidation_turn_id(
            &self,
            consolidation_id: &str,
        ) -> Option<TurnId> {
            self.events
                .find_memory_consolidation_turn_id(consolidation_id)
        }

        pub(super) fn emit(&self, event: EventKind) {
            self.events.emit(Event {
                submission_id: self.submission.clone(),
                thread_id: self.thread.clone(),
                epoch: self.epoch,
                event,
            });
        }

        pub(super) fn start_turn(
            &mut self,
            id: TurnId,
            kind: TurnKind,
            model_ref: ModelRef,
            runtime_options: RuntimeOptions,
        ) {
            self.start_turn_with_hook(id, kind, model_ref, runtime_options, || {});
        }

        pub(super) fn start_turn_with_hook(
            &mut self,
            id: TurnId,
            kind: TurnKind,
            model_ref: ModelRef,
            runtime_options: RuntimeOptions,
            after_apply: impl FnOnce(),
        ) {
            self.turn_totals.remove(&id);
            let turn = Turn {
                id,
                status: TurnStatus::InProgress,
                items: vec![],
                started_at: tiechui_session::now_ms(),
                ended_at: None,
                error: None,
                failure: None,
                model: tiechui_core::model_display_id(&model_ref),
            };
            self.events.emit_then(
                Event {
                    submission_id: self.submission.clone(),
                    thread_id: self.thread.clone(),
                    epoch: self.epoch,
                    event: EventKind::TurnStarted { turn: turn.clone() },
                },
                after_apply,
            );
            self.turn = Some(OpenTurn {
                turn,
                kind,
                native_turn_id: None,
                model_ref,
                runtime_options,
                activity: None,
            });
        }

        pub(super) fn set_native_turn_id(&mut self, id: Option<String>) {
            if let Some(open) = &mut self.turn {
                open.native_turn_id = id;
            }
        }

        pub(super) fn set_failure(&mut self, failure: Option<TurnFailure>) {
            if let Some(open) = &mut self.turn {
                open.turn.failure = failure;
            }
        }

        pub(super) fn activity(&mut self, activity: TurnActivity) {
            if let Some(open) = &mut self.turn
                && open.activity.replace(activity) != Some(activity)
            {
                self.emit_extension(ACTIVITY.into(), serde_json::json!(activity));
            }
        }

        pub(super) fn start_item(&self, item: Item) {
            if let Some(turn_id) = self.turn_id() {
                self.emit(EventKind::ItemStarted { turn_id, item });
            }
        }

        pub(super) fn item_delta(&self, item_id: ItemId, delta: String) {
            if let Some(turn_id) = self.turn_id() {
                self.emit(EventKind::ItemDelta {
                    turn_id,
                    item_id,
                    delta,
                });
            }
        }

        /// Single write boundary for completed items: updates the open turn snapshot and emits
        /// `EventKind::ItemCompleted` together so they cannot drift out of sync.
        pub(super) fn complete_item(&mut self, item: Item) {
            if let Some(open) = &mut self.turn {
                let turn_id = open.turn.id.clone();
                history::upsert(&mut open.turn, item.clone());
                self.emit(EventKind::ItemCompleted { turn_id, item });
            }
        }

        pub(super) fn show_item(&mut self, item: Item) {
            self.start_item(item.clone());
            self.complete_item(item);
        }

        pub(super) fn show_steer(&mut self, closed_turn: Option<TurnId>, item: Item) {
            if let Some(turn_id) = closed_turn {
                self.emit(EventKind::ItemCompleted { turn_id, item });
            } else {
                self.show_item(item);
            }
        }

        pub(super) fn begin_close(
            &mut self,
            status: TurnStatus,
            error: Option<String>,
        ) -> Option<ClosingTurn> {
            let open = self.turn.take()?;
            if open.activity.is_some() {
                self.emit_extension(ACTIVITY.into(), serde_json::json!({"state":"idle"}));
            }
            let mut turn = open.turn;
            turn.status = status;
            turn.ended_at = Some(tiechui_session::now_ms());
            turn.error = history::turn_error(status, error.as_deref());
            turn.failure = history::turn_failure(status, turn.failure);
            Some(ClosingTurn {
                turn,
                kind: open.kind,
                native_turn_id: open.native_turn_id,
            })
        }

        pub(super) fn finish_close(&mut self, closing: ClosingTurn) {
            self.emit(EventKind::TurnCompleted { turn: closing.turn });
            self.submission = None;
        }

        pub(super) fn emit_error(&self, message: String) {
            self.emit(EventKind::Error { message });
        }

        pub(super) fn emit_thread_started(&mut self, turns: Vec<Turn>, replay: bool) {
            self.turn_totals.clear();
            self.emit(EventKind::ThreadStarted {
                thread: Thread {
                    id: self.thread.clone(),
                    epoch: self.epoch,
                    turns,
                },
                replay,
            });
        }

        pub(super) fn emit_replayed_token_usage(
            &mut self,
            turn_id: TurnId,
            last: TokenUsage,
            total: TokenUsage,
            turn_total: TokenUsage,
        ) {
            self.turn_totals.insert(turn_id.clone(), turn_total);
            self.emit(EventKind::TokenUsageUpdated {
                turn_id,
                last,
                total,
                turn_total: Some(turn_total),
            });
        }

        pub(super) fn emit_token_usage(
            &mut self,
            turn_id: TurnId,
            last: TokenUsage,
            total: TokenUsage,
        ) {
            let entry = self.turn_totals.entry(turn_id.clone()).or_default();
            entry.accumulate(last);
            let turn_total = *entry;
            self.emit(EventKind::TokenUsageUpdated {
                turn_id,
                last,
                total,
                turn_total: Some(turn_total),
            });
        }

        pub(super) fn emit_extension(&self, name: String, data: serde_json::Value) {
            self.emit(EventKind::Extension { name, data });
        }

        pub(super) fn plan_update(
            &self,
            plan: &tiechui_protocol::SessionPlanView,
        ) -> Option<serde_json::Value> {
            self.events
                .plan_changed(plan)
                .then(|| serde_json::json!(plan))
        }

        pub(super) fn emit_command_output(&self, name: String, text: String) {
            self.emit(EventKind::CommandOutput { name, text });
        }

        pub(super) fn emit_session_updated(
            &self,
            model: ModelInfo,
            runtime_options: RuntimeOptions,
            context: Option<TokenUsage>,
            total: TokenUsage,
        ) {
            self.emit(EventKind::SessionUpdated {
                model,
                thinking: None,
                runtime_options: Some(runtime_options),
                context,
                total,
            });
        }

        pub(super) fn emit_models_updated(&self, models: Vec<ModelInfo>) {
            self.emit(EventKind::ModelsUpdated { models });
        }

        pub(super) fn emit_commands_updated(&self, commands: Vec<CommandInfo>) {
            self.emit(EventKind::CommandsUpdated { commands });
        }

        pub(super) fn emit_retry_available(&self, available: bool) {
            self.emit(EventKind::RetryAvailable { available });
        }

        pub(super) fn emit_queue_updated(&self, queue: &super::InputQueue) {
            self.emit(queue.snapshot());
        }

        pub(super) fn emit_input_retracted(&self, inputs: Vec<QueuedInput>) {
            self.emit(EventKind::InputRetracted { inputs });
        }

        pub(super) fn emit_approval_requested(
            &self,
            turn_id: Option<TurnId>,
            approval_id: ApprovalId,
            request: ApprovalRequest,
        ) {
            self.emit(EventKind::ApprovalRequested {
                turn_id,
                approval_id,
                request,
            });
        }

        pub(super) fn emit_approval_resolved(&self, approval_id: ApprovalId) {
            self.emit(EventKind::ApprovalResolved { approval_id });
        }
    }
}

enum QueuedDelivery {
    StartTurn,
    Steer(TurnId),
}

struct PendingSteer {
    turn_id: TurnId,
    batch: InputBatch,
    source: TurnSource,
    unconfirmed: bool,
}

struct StartingTurn {
    input: InputBatch,
    kind: StartKind,
    entry: String,
    snapshot: tokio::task::JoinHandle<()>,
    after_start: Vec<Submission>,
}

enum StartKind {
    Direct {
        retry: bool,
    },
    Queue,
    Notice {
        notifications: Vec<NotificationItem>,
        guard: Option<NoticeInFlight>,
    },
}

impl StartKind {
    fn is_queue(&self) -> bool {
        matches!(self, Self::Queue)
    }

    fn is_retry(&self) -> bool {
        matches!(self, Self::Direct { retry: true })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnSource {
    Direct,
    Retry,
    Queue,
}

struct PendingTurnStart {
    id: u64,
    turn_id: TurnId,
    queued: Option<InputBatch>,
    options: TurnOptions,
}

enum TurnOptions {
    Sent {
        effective: RuntimeOptions,
        preferences: RuntimeOptions,
    },
    Rejected(String),
}

enum InboxStep {
    McpPlan(McpPlanRequest),
    SessionItem(SessionInboxItem),
    SessionNotice,
}

enum DriveStep {
    History(branch::Request),
    Op(Submission),
    Backend(Option<BackendEvent>),
    Inbox(InboxStep),
    StartSnapshotReady,
    EndSnapshotsIdle,
    Expired,
    Compact(Option<IdleCompactionSkip>),
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn wait_start_snapshot(starting: &mut Option<StartingTurn>) {
    match starting {
        Some(turn) => {
            let _ = (&mut turn.snapshot).await;
        }
        None => std::future::pending().await,
    }
}

async fn wait_end_snapshots(enabled: bool, waiter: &SnapshotWaiter) {
    if enabled {
        waiter.wait().await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn recv_backend_when(
    enabled: bool,
    rx: &mut mpsc::Receiver<BackendEvent>,
) -> Option<BackendEvent> {
    if enabled {
        rx.recv().await
    } else {
        std::future::pending().await
    }
}

fn record_external_snapshot(
    home: &std::path::Path,
    cwd: &std::path::Path,
    session: &str,
    anchor: &str,
    cancel: &CancellationToken,
) {
    let Ok(store) =
        tiechui_module_rewind::store::Store::new(&home.join("state/rewind"), cwd, session)
    else {
        return;
    };
    tiechui_module_rewind::record_turn_snapshot(
        &store,
        &tiechui_module_rewind::SnapshotOptions::default(),
        cwd,
        session,
        anchor,
        cancel,
    );
}

#[cfg(any(test, feature = "fake-runtime"))]
fn maybe_delay_end_snapshot(override_delay: Option<Duration>, cancel: &CancellationToken) {
    let delay = override_delay.or_else(|| {
        std::env::var("CHUI_EXTERNAL_END_SNAPSHOT_DELAY_MS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
    });
    let Some(delay) = delay else {
        return;
    };
    let deadline = std::time::Instant::now() + delay;
    while !cancel.is_cancelled() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn partition_stop_event(
    event: BackendEvent,
    keep_other: bool,
    resolved: &mut Vec<(u64, SteerOutcome)>,
    deferred: &mut Vec<BackendEvent>,
) {
    match event {
        BackendEvent::SteerResolved { id, outcome } => resolved.push((id, outcome)),
        other if keep_other => deferred.push(other),
        _ => {}
    }
}

fn strip_runtime_prefix<'a>(runtime: &str, model: &'a str) -> &'a str {
    if runtime.is_empty() {
        return model;
    }
    match model.split_once('/') {
        Some((prefix, rest)) if prefix == runtime && !rest.is_empty() => rest,
        _ => model,
    }
}

struct Session {
    runtime: String,
    capabilities: RuntimeCapabilities,
    backend: Box<dyn Backend>,
    startup_events: usize,
    backend_events: mpsc::Receiver<BackendEvent>,
    history_requests: mpsc::Receiver<branch::Request>,
    mcp_plans: mpsc::Receiver<McpPlanRequest>,
    session_inbox: SessionInboxReceiver,
    store: Option<SessionStore>,
    path: PathBuf,
    mode: String,
    persist_initial_mode: bool,
    requested_options: RuntimeOptions,
    thread_options: RuntimeOptions,
    accepted_options: RuntimeOptions,
    persist_initial_options: bool,
    started: Started,
    models: Vec<ModelInfo>,
    commands: Vec<CommandInfo>,
    model_ref: ModelRef,
    persist_initial_model: bool,
    initial_switch: Option<String>,
    initial_handoff: Option<RuntimeHandoff>,
    pending_handoff: Option<RuntimeHandoff>,
    in_flight_handoff: Option<RuntimeHandoff>,
    replay_on_start: bool,
    publishing: bool,
    tracks_turn_end: bool,
    turns: turn_state::TurnLog,
    last_turn: Option<TurnId>,
    queue: InputQueue,
    starting_turn: Option<StartingTurn>,
    pending_turn_start: Option<PendingTurnStart>,
    pending_completion: Option<(TurnStatus, Option<String>)>,
    pending_steers: HashMap<u64, PendingSteer>,
    withdrawn_steers: Vec<InputBatch>,
    approvals: Vec<(String, Option<TurnId>)>,
    active_subagents: HashSet<String>,
    background_work: BackgroundWork,
    context: Option<TokenUsage>,
    total: TokenUsage,
    interrupt_at: Option<Instant>,
    interrupt_window: Duration,
    persisted: HashSet<ItemId>,
    persist_thread: bool,
    resume_failed: bool,
    home: PathBuf,
    cwd: PathBuf,
    cancel: CancellationToken,
    end_snapshots: SnapshotWaiter,
    is_subagent: bool,
    compaction: idle_compaction::State,
    idle_compaction: Option<IdleCompactionPolicy>,
    runtime_compaction: runtime_status::RuntimeCompaction,
    limits_hook: Option<LimitsHook>,
    #[cfg(test)]
    end_snapshot_delay: Option<Duration>,
}

impl Session {
    async fn run(
        mut self,
        mut ops: mpsc::Receiver<Box<Submission>>,
        shutdown: CancellationToken,
    ) -> Result<(), String> {
        let result = self.drive(&mut ops, &shutdown).await;
        let closed = self.close(result.as_ref().err().map(String::as_str)).await;
        result.and(closed)
    }

    async fn drive(
        &mut self,
        ops: &mut mpsc::Receiver<Box<Submission>>,
        shutdown: &CancellationToken,
    ) -> Result<(), String> {
        self.persist_initial_entries().await?;
        self.publish_thread(self.replay_on_start).await?;
        loop {
            let deadline = self.interrupt_at;
            let waiting_end = self.waiting_on_end_snapshots();
            let can_read_backend = self.starting_turn.is_none();
            let can_deliver_notice = self.can_deliver_notice();
            let step = tokio::select! {
                biased;
                () = shutdown.cancelled() => return Ok(()),
                submission = ops.recv() => match submission {
                    Some(submission) => DriveStep::Op(*submission),
                    None => return Ok(()),
                },
                Some(request) = self.history_requests.recv() => DriveStep::History(request),
                () = wait_start_snapshot(&mut self.starting_turn) => DriveStep::StartSnapshotReady,
                Some(request) = self.mcp_plans.recv(), if can_read_backend => DriveStep::Inbox(InboxStep::McpPlan(request)),
                item = self.session_inbox.recv_item_when(can_read_backend, can_read_backend && !self.turns.is_open()) => DriveStep::Inbox(InboxStep::SessionItem(item)),
                event = recv_backend_when(can_read_backend, &mut self.backend_events) => DriveStep::Backend(event),
                () = wait_end_snapshots(waiting_end, &self.end_snapshots) => DriveStep::EndSnapshotsIdle,
                () = sleep_until_opt(deadline) => DriveStep::Expired,
                () = self.session_inbox.wait_notice_ready_when(can_deliver_notice) => DriveStep::Inbox(InboxStep::SessionNotice),
                blocker = self.compaction.wait(&mut self.idle_compaction, self.turns.thread()) => DriveStep::Compact(blocker),
            };
            self.apply_step(step).await?;
        }
    }

    fn awaiting_steers(&self) -> bool {
        self.pending_steers.values().any(|steer| !steer.unconfirmed)
    }

    fn is_turn_idle(&self, waiting_steers: bool) -> bool {
        !waiting_steers
            && !self.compaction.in_flight()
            && !self.turns.is_open()
            && self.starting_turn.is_none()
    }

    fn can_deliver_notice_without_snapshots(&self) -> bool {
        self.is_turn_idle(self.awaiting_steers())
            && self.pending_completion.is_none()
            && self.pending_steers.is_empty()
            && self.approvals.is_empty()
            && self.interrupt_at.is_none()
            && !self.cancel.is_cancelled()
            && !self.queue.ready(&self.queue_target())
    }

    fn can_deliver_notice(&self) -> bool {
        !self.end_snapshots.is_busy() && self.can_deliver_notice_without_snapshots()
    }

    fn waiting_on_end_snapshots(&self) -> bool {
        let queue_ready =
            self.is_turn_idle(self.awaiting_steers()) && self.queue.ready(&self.queue_target());
        let notice_idle =
            self.end_snapshots.is_busy() && self.can_deliver_notice_without_snapshots();
        queue_ready || notice_idle
    }

    fn can_start_direct_turn(&self, delivery: InputDelivery) -> bool {
        let blocked_by_snapshot =
            self.end_snapshots.is_busy() && self.queue.pause_reason().is_none();
        !blocked_by_snapshot
            && self.starting_turn.is_none()
            && !self.awaiting_steers()
            && self.queue.can_start_directly(delivery)
    }

    async fn apply_inbox_step(&mut self, step: InboxStep) -> Result<(), String> {
        match step {
            InboxStep::McpPlan(request) => {
                let result = self.record_plan(request.plan).await;
                let _ = request.reply.send(result.clone());
                result
            }
            InboxStep::SessionItem(SessionInboxItem::Started(started)) => {
                self.record_session_started(started).await
            }
            InboxStep::SessionItem(SessionInboxItem::MemoryConsolidated(pending)) => {
                let existing = self
                    .turns
                    .find_memory_consolidation_turn_id(&pending.data.consolidation_id);
                let events = pending
                    .persist_events(existing, |entry| self.append(entry))
                    .await;
                pending.complete_with(events, |event| self.turns.emit(event))
            }
            InboxStep::SessionNotice => self.deliver_session_notices().await,
        }
    }

    async fn apply_step(&mut self, step: DriveStep) -> Result<(), String> {
        match step {
            DriveStep::Op(submission) => self.handle_op(submission).await,
            DriveStep::History(request) => {
                self.handle_history(request).await;
                Ok(())
            }
            DriveStep::Backend(Some(event)) => self.handle_backend(event).await,
            DriveStep::Backend(None) => Err(format!("{} exited", self.runtime)),
            DriveStep::Inbox(step) => self.apply_inbox_step(step).await,
            DriveStep::StartSnapshotReady => self.finish_starting_turn().await,
            DriveStep::EndSnapshotsIdle => self.drain_queue().await,
            DriveStep::Expired => self.interrupt_expired().await,
            DriveStep::Compact(blocker) => {
                self.try_idle_compaction(blocker);
                Ok(())
            }
        }
    }

    async fn close(&mut self, error: Option<&str>) -> Result<(), String> {
        if let Some(mut starting) = self.starting_turn.take() {
            starting.snapshot.abort();
            if self.turns.open_derived() {
                self.close_derived(TurnStatus::Completed).await;
            }
            self.open_root_turn(&mut starting);
        }
        let cancelled = self.cancel_unsent_steers().await;
        self.cancel_approvals(ApprovalDecision::Cancel).await;
        let settled = self.settle_stopped_steers(true, true).await.map(|_| ());
        if let Some(message) = error.filter(|_| self.interrupt_at.is_none()) {
            self.turns.emit_error(message.to_owned());
            self.complete(TurnStatus::Failed, Some(message.to_owned()))
                .await;
        } else {
            self.complete(TurnStatus::Interrupted, None).await;
        }
        self.end_snapshots.wait().await;
        cancelled.and(settled)
    }

    async fn append(&mut self, kind: EntryKind) -> Result<String, String> {
        self.append_with_id(tiechui_session::new_id(), kind).await
    }

    async fn append_with_id(&mut self, id: String, kind: EntryKind) -> Result<String, String> {
        let mut store = self.store.take().ok_or("session store unavailable")?;
        let (store, result) = tokio::task::spawn_blocking(move || {
            let result = store
                .append_with_id(id, kind, &CancellationToken::new())
                .map(|entry| entry.id.clone());
            (store, result)
        })
        .await
        .map_err(|error| error.to_string())?;
        self.store = Some(store);
        if let Err(error) = &result
            && error.is_disk_full()
        {
            self.turns.emit_extension(
                tiechui_protocol::DISK_FULL_EVENT.into(),
                serde_json::Value::Null,
            );
        }
        result.map_err(|error| error.to_string())
    }

    fn store(&self) -> Result<&SessionStore, String> {
        self.store
            .as_ref()
            .ok_or_else(|| "session store unavailable".into())
    }

    fn sync_background_work(&self) {
        let busy = !self.active_subagents.is_empty() || self.backend.has_background_work();
        self.background_work.set(busy);
    }

    async fn persist_initial_switch(&mut self) -> Result<(), String> {
        let Some(from_runtime) = self.initial_switch.take() else {
            return Ok(());
        };
        self.append(tiechui_session::runtime_switch_entry(
            &from_runtime,
            &self.runtime,
        ))
        .await?;
        let path = self.path.clone();
        let runtime = self.runtime.clone();
        let _ = tokio::task::spawn_blocking(move || {
            tiechui_session::update_meta(&path, |meta| meta.runtime = Some(runtime))
        })
        .await;
        Ok(())
    }

    async fn persist_initial_settings(&mut self) -> Result<(), String> {
        if std::mem::take(&mut self.persist_initial_model) {
            self.append(EntryKind::ModelChange {
                model: self.model_ref.clone(),
            })
            .await?;
        }
        if std::mem::take(&mut self.persist_initial_options) {
            self.append(history::runtime_options_entry(
                &self.runtime,
                &self.requested_options,
            ))
            .await?;
        }
        if std::mem::take(&mut self.persist_initial_mode)
            && let Some(entry) = tiechui_session::permission_mode_entry(&self.mode)
        {
            self.append(entry).await?;
        }
        Ok(())
    }

    async fn persist_initial_entries(&mut self) -> Result<(), String> {
        self.clear_empty_failure_pause().await?;
        self.persist_initial_switch().await?;
        if self.persist_thread {
            let kind = history::thread_entry(&self.runtime, &self.started.external_id);
            self.append(kind).await?;
            self.tracks_turn_end = true;
        }
        if let Some(handoff) = self.initial_handoff.take() {
            self.append(history::handoff_entry(&handoff)).await?;
            self.pending_handoff = Some(handoff);
        }
        self.persist_initial_settings().await
    }

    async fn publish_thread(&mut self, replay: bool) -> Result<(), String> {
        let (turns, turn_usage) = history::turns_with_usage(self.store()?);
        self.last_turn = turns.last().map(|turn| turn.id.clone());
        self.turns.emit_thread_started(turns, replay);
        for entry in turn_usage {
            self.turns.emit_replayed_token_usage(
                entry.turn_id,
                entry.last,
                entry.total,
                entry.turn_total,
            );
        }
        self.turns
            .emit_extension(PERMISSION_MODE_EVENT.into(), self.mode.clone().into());
        self.emit_project_settings();
        self.emit_session_updated();
        self.turns.emit_models_updated(self.models.clone());
        self.turns.emit_commands_updated(self.commands.clone());
        self.publish_queue();
        let pending = std::mem::take(&mut self.startup_events);
        self.publishing = true;
        let published = self.publish_pending_events(pending).await;
        self.publishing = false;
        published?;
        if std::mem::take(&mut self.resume_failed) {
            self.turns.emit_error(format!(
                "{} could not resume its thread; this session continues on a new one",
                self.runtime
            ));
        }
        self.turns.emit_retry_available(self.can_retry());
        Ok(())
    }

    fn retry_input(&self) -> Option<Vec<InputContent>> {
        if !self.capabilities.retry {
            return None;
        }
        self.store().ok().and_then(history::retryable_input)
    }

    fn can_retry(&self) -> bool {
        !self.turns.is_open() && self.retry_input().is_some()
    }

    fn emit_retry_available(&self, available: bool) {
        if self.capabilities.retry && !self.publishing {
            self.turns.emit_retry_available(available);
        }
    }

    fn emit_project_settings(&self) {
        if self.runtime == "claude" || self.started.held_project_settings.is_some() {
            let data = serde_json::to_value(&self.started.held_project_settings)
                .unwrap_or(serde_json::Value::Null);
            self.turns
                .emit_extension(CLAUDE_PROJECT_SETTINGS_EVENT.into(), data);
        }
    }

    fn handle_extension_event(&mut self, name: &'static str, data: serde_json::Value) {
        if name == CLAUDE_PROJECT_SETTINGS_EVENT
            && let Ok(held) = serde_json::from_value(data.clone())
        {
            self.started.held_project_settings = held;
        }
        self.turns.emit_extension(name.into(), data);
    }

    async fn publish_pending_events(&mut self, count: usize) -> Result<(), String> {
        for _ in 0..count {
            if let Ok(event) = self.backend_events.try_recv() {
                self.handle_backend(event).await?;
            }
        }
        Ok(())
    }

    fn queue_target(&self) -> QueueTarget {
        QueueTarget {
            runtime: self.runtime.clone(),
            provider: self.started.model.provider.clone(),
            model: self.started.model.id.clone(),
            runtime_options: self.started.runtime_options.clone(),
            thinking: None,
        }
    }

    async fn clear_empty_failure_pause(&mut self) -> Result<(), String> {
        if let Some(entry) = self.queue.clear_failure_pause_if_empty() {
            self.append(entry).await?;
        }
        Ok(())
    }

    async fn settle_turn_queue(&mut self, status: TurnStatus, retry: bool) {
        let entry = match status {
            TurnStatus::Failed => self.queue.pause_after_turn_failed(),
            TurnStatus::Completed if retry => self.queue.clear_failure_pause(),
            _ => None,
        };
        let Some(entry) = entry else {
            return;
        };
        if let Err(message) = self.append(entry).await {
            self.turns.emit_error(message);
        }
        self.publish_queue();
    }

    fn publish_queue(&self) {
        self.turns.emit_queue_updated(&self.queue);
    }

    async fn cancel_unsent_steers(&mut self) -> Result<(), String> {
        let mut releases = Vec::new();
        self.pending_steers.retain(|id, pending| {
            if !self.backend.cancel_steer(*id) {
                pending.unconfirmed = true;
                return true;
            }
            let reason =
                (pending.source == TurnSource::Queue).then_some("Input cancelled before delivery.");
            if let Some(entry) = self.queue.release(&pending.batch, reason) {
                releases.push(entry);
            }
            false
        });
        if !releases.is_empty() {
            for entry in releases {
                self.append(entry).await?;
            }
            self.publish_queue();
        }
        Ok(())
    }

    async fn release_inputs(
        &mut self,
        batch: &InputBatch,
        failure: Option<&str>,
    ) -> Result<(), String> {
        if let Some(entry) = self.queue.release(batch, failure) {
            self.append(entry).await?;
        }
        Ok(())
    }

    async fn ensure_turn_end_tracking(&mut self) -> Result<(), String> {
        if !self.tracks_turn_end {
            let kind = history::thread_entry(&self.runtime, &self.started.external_id);
            self.append(kind).await?;
            self.tracks_turn_end = true;
        }
        Ok(())
    }

    fn open_root_turn(&mut self, starting: &mut StartingTurn) -> TurnId {
        self.persisted.clear();
        let input = starting.input.first();
        self.turns.set_submission(Some(input.submission_id.clone()));
        let turn_id = TurnId(starting.entry.clone());
        let retry = starting.kind.is_retry();
        let notice_guard = match &mut starting.kind {
            StartKind::Notice { guard, .. } => guard.take(),
            StartKind::Direct { .. } | StartKind::Queue => None,
        };
        self.turns.start_turn_with_hook(
            turn_id.clone(),
            turn_state::TurnKind::Root { retry },
            self.model_ref.clone(),
            input.target.runtime_options.clone(),
            move || {
                if let Some(guard) = notice_guard {
                    guard.mark_started();
                }
            },
        );
        self.emit_retry_available(false);
        match &mut starting.kind {
            StartKind::Direct { .. } => {
                for item in starting.input.items(UserItemIds::Indexed(&starting.entry)) {
                    self.turns.show_item(Item::Known(item));
                }
            }
            StartKind::Notice { notifications, .. } => {
                let notifications = std::mem::take(notifications);
                if !notifications.is_empty() {
                    self.turns.show_item(
                        BackgroundNotification {
                            id: ItemId(starting.entry.clone()),
                            notifications,
                        }
                        .into_item(),
                    );
                }
            }
            StartKind::Queue => {}
        }
        turn_id
    }

    async fn begin_root_turn(
        &mut self,
        input: InputBatch,
        source: TurnSource,
    ) -> Result<(), String> {
        self.ensure_turn_end_tracking().await?;
        let (entry, kind) = match source {
            TurnSource::Direct | TurnSource::Retry => (
                self.append(user_entry(&input, InputDelivery::FollowUp, None))
                    .await?,
                StartKind::Direct {
                    retry: source == TurnSource::Retry,
                },
            ),
            TurnSource::Queue => (tiechui_session::new_id(), StartKind::Queue),
        };
        let snapshot = self.capture_snapshot(&entry);
        self.starting_turn = Some(StartingTurn {
            input,
            kind,
            entry,
            snapshot,
            after_start: Vec::new(),
        });
        Ok(())
    }

    async fn deliver_session_notices(&mut self) -> Result<(), String> {
        let can = self.can_deliver_notice();
        let Some((notices, guard)) = self.session_inbox.take_ready_notices_if(can) else {
            return Ok(());
        };
        self.cancel_compaction(IdleCompactionSkip::NewMessage);
        let blocks: Vec<String> = notices.iter().map(|n| n.text.clone()).collect();
        let notifications: Vec<NotificationItem> = notices.into_iter().map(|n| n.item).collect();
        let joined = blocks.join("\n\n");
        let entry_kind =
            tiechui_core::session_notice_entry(&self.turns.thread().0, blocks, &notifications);
        self.ensure_turn_end_tracking().await?;
        let entry = self.append(entry_kind).await?;
        let snapshot = self.capture_snapshot(&entry);
        let input = queued_input(
            SubmissionId(format!("notice-{entry}")),
            vec![InputContent::Text { text: joined }],
            None,
            self.queue_target(),
        );
        self.starting_turn = Some(StartingTurn {
            input: input.into(),
            kind: StartKind::Notice {
                notifications,
                guard: Some(guard),
            },
            entry,
            snapshot,
            after_start: Vec::new(),
        });
        Ok(())
    }

    async fn accept_queued_start(
        &mut self,
        turn_id: &TurnId,
        batch: InputBatch,
    ) -> Result<(), String> {
        self.append_with_id(
            turn_id.0.clone(),
            user_entry(&batch, InputDelivery::FollowUp, None),
        )
        .await?;
        self.queue.accept(&batch);
        self.clear_empty_failure_pause().await?;
        for item in batch.items(UserItemIds::Indexed(&turn_id.0)) {
            self.turns.show_item(Item::Known(item));
        }
        self.publish_queue();
        Ok(())
    }

    async fn accept_pending_start(&mut self, id: u64) -> Result<(), String> {
        if self.compaction.accept(id, &self.turns) {
            return Ok(());
        }
        if let Some(pending) = self.pending_turn_start.as_mut().filter(|p| p.id == id)
            && let Some(batch) = pending.queued.take()
        {
            let turn_id = pending.turn_id.clone();
            self.accept_queued_start(&turn_id, batch).await?;
        }
        Ok(())
    }

    async fn settle_started_turn(
        &mut self,
        turn_id: TurnId,
        input: InputBatch,
        from_queue: bool,
        handoff: Option<RuntimeHandoff>,
        result: Result<TurnStart, String>,
    ) -> Result<(), String> {
        let rejected = result.is_err();
        match result {
            Ok(TurnStart::Started) => {
                if from_queue {
                    self.accept_queued_start(&turn_id, input).await?;
                }
                self.pending_turn_start = None;
                self.pending_handoff = None;
                self.in_flight_handoff = None;
            }
            Ok(TurnStart::Pending(id)) => {
                self.pending_turn_start = Some(PendingTurnStart {
                    id,
                    turn_id,
                    queued: from_queue.then_some(input),
                    options: TurnOptions::Sent {
                        effective: self.started.runtime_options.clone(),
                        preferences: options::matching_preferences(
                            &self.requested_options,
                            &self.started.runtime_options,
                        ),
                    },
                });
                self.pending_handoff = None;
                self.in_flight_handoff = handoff;
            }
            Ok(TurnStart::Unconfirmed(error)) | Err(error) => {
                if rejected && from_queue {
                    self.release_inputs(&input, Some(&error)).await?;
                    self.publish_queue();
                }
                self.turns.emit_error(error.clone());
                self.complete(TurnStatus::Failed, Some(error)).await;
            }
        }
        Ok(())
    }

    async fn finish_starting_turn(&mut self) -> Result<(), String> {
        let Some(mut starting) = self.starting_turn.take() else {
            return Ok(());
        };
        if self.turns.open_derived() {
            self.close_derived(TurnStatus::Completed).await;
        }
        let turn_id = self.open_root_turn(&mut starting);
        self.interrupt_at = None;
        let handoff = self
            .pending_handoff
            .as_ref()
            .filter(|h| !h.text.is_empty())
            .cloned();
        let handoff_text = handoff.as_ref().map(|h| h.text.as_str());
        let from_queue = starting.kind.is_queue();
        if from_queue {
            self.append(
                self.queue
                    .dispatch_entry(&starting.input, InputDelivery::FollowUp),
            )
            .await?;
        }
        let result = self
            .backend
            .start_turn_with_handoff(&starting.input.content(), handoff_text)
            .await;
        self.settle_started_turn(turn_id, starting.input, from_queue, handoff, result)
            .await?;
        self.apply_after_start(starting.after_start).await
    }

    async fn apply_after_start(&mut self, settings: Vec<Submission>) -> Result<(), String> {
        for setting in settings {
            let id = setting.id.clone();
            self.handle_gated_op(setting).await?;
            self.turns.receipt(&id, SubmissionReceipt::Accepted);
        }
        self.drain_queue().await
    }

    async fn flush_and_close_derived(&mut self) -> Result<(), String> {
        if self.turns.open_derived() {
            self.backend.finish_derived().await;
            while let Ok(event) = self.backend_events.try_recv() {
                self.handle_backend(event).await?;
            }
            self.close_derived(TurnStatus::Completed).await;
        }
        Ok(())
    }

    fn capture_snapshot(&self, anchor: &str) -> tokio::task::JoinHandle<()> {
        if self.is_subagent {
            return tokio::spawn(async {});
        }
        let end_snapshots = self.end_snapshots.clone();
        let (home, cwd, anchor) = (self.home.clone(), self.cwd.clone(), anchor.to_owned());
        let (session, cancel) = (self.turns.thread().0.clone(), self.cancel.clone());
        tokio::spawn(async move {
            end_snapshots.wait().await;
            let _ = tokio::task::spawn_blocking(move || {
                record_external_snapshot(&home, &cwd, &session, &anchor, &cancel);
            })
            .await;
        })
    }

    fn spawn_end_snapshot(&self, anchor: String) {
        if self.is_subagent {
            return;
        }
        let guard = self.end_snapshots.enter();
        let (home, cwd) = (self.home.clone(), self.cwd.clone());
        let (session, cancel) = (self.turns.thread().0.clone(), self.cancel.clone());
        #[cfg(test)]
        let test_delay = self.end_snapshot_delay;
        #[cfg(all(not(test), feature = "fake-runtime"))]
        let test_delay: Option<Duration> = None;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            #[cfg(any(test, feature = "fake-runtime"))]
            maybe_delay_end_snapshot(test_delay, &cancel);
            record_external_snapshot(&home, &cwd, &session, &anchor, &cancel);
        });
    }

    async fn ensure_turn(&mut self, reason: DerivedReason) -> Result<(), String> {
        if self.turns.is_open() {
            return Ok(());
        }
        let from = self
            .last_turn
            .clone()
            .unwrap_or_else(|| TurnId(self.turns.thread().0.clone()));
        self.ensure_turn_end_tracking().await?;
        let entry = self.append(history::derived_entry(&from, reason)).await?;
        let marker = history::marker_item(&entry, &from, reason);
        self.turns.start_turn(
            TurnId(entry),
            turn_state::TurnKind::Derived,
            self.model_ref.clone(),
            self.started.runtime_options.clone(),
        );
        self.emit_retry_available(false);
        self.turns.show_item(marker);
        Ok(())
    }

    async fn close_derived(&mut self, status: TurnStatus) {
        if self.turns.open_derived() {
            self.complete(status, None).await;
        }
    }

    async fn drain_session_started_best_effort(&mut self) {
        while self.turns.is_open() {
            let Some(started) = self.session_inbox.try_recv_started() else {
                break;
            };
            if let Err(message) = self.record_session_started_in_open_turn(started).await {
                self.turns.emit_error(message);
            }
        }
    }

    async fn flush_withdrawn_steers_best_effort(&mut self) {
        if let Err(message) = self.flush_withdrawn_steers().await {
            self.turns.emit_error(message);
        }
    }

    async fn complete(&mut self, status: TurnStatus, error: Option<String>) {
        self.abort_runtime_compaction();
        self.drain_session_started_best_effort().await;
        self.flush_withdrawn_steers_best_effort().await;
        self.pending_completion = None;
        let keep_interrupt = self.turns.open_root()
            && status == TurnStatus::Completed
            && self.backend.has_background_work();
        if !keep_interrupt {
            self.interrupt_at = None;
        }
        self.pending_turn_start = None;
        self.in_flight_handoff = None;
        if let Some(closing) = self.turns.begin_close(status, error) {
            self.last_turn = Some(closing.turn_id().clone());
            let entry = closing.end_entry(&self.started.external_id);
            if let Err(message) = self.append(entry).await {
                self.turns.emit_error(message);
            } else {
                self.tracks_turn_end = true;
            }
            if !closing.is_derived() {
                self.settle_turn_queue(status, closing.is_retry()).await;
                self.schedule_compaction(status);
                self.spawn_end_snapshot(tiechui_module_rewind::end_anchor(&closing.turn_id().0));
            }
            self.sync_background_work();
            self.emit_retry_available(status == TurnStatus::Failed && self.can_retry());
            self.turns.finish_close(closing);
        } else {
            self.turns.set_submission(None);
            self.sync_background_work();
        }
    }

    async fn drain_queue(&mut self) -> Result<(), String> {
        let waiting = self.awaiting_steers();
        if let Some((status, error)) = self
            .pending_completion
            .take_if(|(status, _)| *status == TurnStatus::Interrupted || !waiting)
        {
            self.complete(status, error).await;
        }
        if !self.is_turn_idle(waiting) || self.end_snapshots.is_busy() {
            return Ok(());
        }
        if let Some(input) = self.queue.start_next(&self.queue_target()) {
            self.publish_queue();
            self.begin_root_turn(input, TurnSource::Queue).await?;
            return Ok(());
        }
        self.deliver_session_notices().await
    }

    async fn try_handle_queue_op(&mut self, submission: &Submission) -> Result<bool, String> {
        if let Op::Retract { message_ids } = &submission.op {
            self.cancel_retracted_steers(message_ids);
        }
        let Some(change) = self
            .queue
            .apply(&submission.op, self.turns.receiving_turn())
        else {
            return Ok(false);
        };
        if let Some(entry) = self.queue.change_entry(&submission.op, &change) {
            self.append(entry).await?;
        }
        self.clear_empty_failure_pause().await?;
        let previous = self.turns.set_submission(Some(submission.id.clone()));
        let receipt = self.apply_queue_change(change).await?;
        self.turns.set_submission(previous);
        self.turns.receipt(&submission.id, receipt);
        if receipt == SubmissionReceipt::QueueApplied {
            self.drain_queue().await?;
        }
        Ok(true)
    }

    async fn dispatch_accepted_op(&mut self, submission: Submission) -> Result<(), String> {
        match submission.op {
            Op::Interrupt { turn_id } => self.interrupt_turn(&turn_id).await,
            Op::InterruptIdle => self.interrupt().await,
            Op::ApprovalResponse {
                approval_id,
                turn_id,
                decision,
            } => self.answer(approval_id, turn_id, decision).await,
            Op::InputState { .. } | Op::ClearDraft | Op::Reload => Ok(()),
            _ => {
                self.handle_gated_op(submission).await?;
                self.drain_queue().await
            }
        }
    }

    async fn handle_op(&mut self, submission: Submission) -> Result<(), String> {
        if !self.turns.accepts(&submission) {
            self.turns
                .receipt(&submission.id, SubmissionReceipt::EpochMismatch);
            return Ok(());
        }
        if self.try_handle_queue_op(&submission).await? {
            return Ok(());
        }
        if let Some(entry) = self.capabilities.unsupported_op(&submission.op) {
            self.turns
                .receipt(&submission.id, SubmissionReceipt::Accepted);
            self.turns
                .emit_error(format!("runtime {} does not support {entry}", self.runtime));
            return Ok(());
        }
        if let Some(starting) = &mut self.starting_turn
            && matches!(
                submission.op,
                Op::SetModel { .. } | Op::SetRuntimeOptions { .. }
            )
        {
            starting.after_start.push(submission);
            return Ok(());
        }
        if let Op::UserInput {
            content,
            delivery,
            client_id,
        } = submission.op
        {
            let input = queued_input(
                submission.id.clone(),
                content,
                client_id,
                self.queue_target(),
            );
            let receipt = self.user_input(input, delivery).await?;
            self.turns.receipt(&submission.id, receipt);
            return Ok(());
        }
        self.turns
            .receipt(&submission.id, SubmissionReceipt::Accepted);
        self.dispatch_accepted_op(submission).await
    }

    async fn handle_gated_op(&mut self, submission: Submission) -> Result<(), String> {
        if let Op::RunCommand { name, arguments } = submission.op.clone() {
            return self.run_command(submission, name, arguments).await;
        }
        let submission_id = submission.id.clone();
        let previous = self.turns.set_submission(Some(submission.id));
        let result = match submission.op {
            Op::Retry => self.retry(submission_id).await,
            Op::CommandInput { name, data } => {
                if let Err(message) = self.backend.command_input(&name, data).await {
                    self.turns.emit_error(message);
                }
                Ok(())
            }
            Op::SetModel { provider, model } => self.set_model(&provider, &model).await,
            Op::SetRuntimeOptions { options } => self.set_runtime_options(&options).await,
            op => {
                self.turns
                    .emit_error(format!("runtime {} cannot run {op:?}", self.runtime));
                Ok(())
            }
        };
        self.turns.set_submission(previous);
        result
    }

    fn retry_blocked(&self) -> Option<&'static str> {
        if !self.approvals.is_empty() {
            Some("Finish the current interaction before retrying.")
        } else if !self.queue.is_empty()
            && self.queue.pause_reason() != Some(QueuePauseReason::TurnFailed)
        {
            Some("Finish queued messages before retrying.")
        } else if self.turns.is_open()
            || self.starting_turn.is_some()
            || self.compaction.in_flight()
            || !self.pending_steers.is_empty()
        {
            Some("A request is already running.")
        } else {
            None
        }
    }

    async fn retry(&mut self, submission_id: SubmissionId) -> Result<(), String> {
        if let Some(message) = self.retry_blocked() {
            self.turns.emit_error(message.into());
            return Ok(());
        }
        let Some(content) = self.retry_input() else {
            self.turns.emit_error("No failed request to retry.".into());
            return Ok(());
        };
        self.cancel_compaction(IdleCompactionSkip::NewMessage);
        let input = queued_input(submission_id, content, None, self.queue_target());
        self.begin_root_turn(input.into(), TurnSource::Retry).await
    }

    async fn run_command(
        &mut self,
        submission: Submission,
        name: String,
        arguments: String,
    ) -> Result<(), String> {
        let action = self.backend.run_command(&name, &arguments).await;
        if matches!(action, Ok(CommandAction::Output(_))) {
            self.publish_pending_events(self.backend_events.len())
                .await?;
        }
        let previous = self.turns.set_submission(Some(submission.id.clone()));
        let result = match action {
            Ok(CommandAction::Prompt(prompt)) => {
                let content = vec![InputContent::Text { text: prompt }];
                let input = queued_input(submission.id, content, None, self.queue_target());
                self.user_input(input, InputDelivery::FollowUp)
                    .await
                    .map(|_| ())
            }
            Ok(CommandAction::Output(text)) => {
                self.turns.emit_command_output(name, text);
                Ok(())
            }
            Ok(CommandAction::PermissionMode(mode)) => self.set_permission_mode(mode).await,
            Err(message) => {
                self.turns.emit_error(message);
                Ok(())
            }
        };
        self.turns.set_submission(previous);
        result
    }

    async fn set_model(&mut self, provider: &str, model: &str) -> Result<(), String> {
        let scope = if provider.is_empty() {
            self.runtime.as_str()
        } else {
            provider
        };
        let id = strip_runtime_prefix(scope, model);
        match self.backend.set_model(id).await {
            Ok(info) => self.apply_model_change(info).await,
            Err(message) => {
                self.turns.emit_error(message);
                Ok(())
            }
        }
    }

    async fn set_runtime_options(&mut self, patch: &RuntimeOptions) -> Result<(), String> {
        match configure_options(
            &mut *self.backend,
            &mut self.started,
            &self.requested_options,
            Some(patch),
        )
        .await
        {
            Ok(requested) => {
                if let Some(message) =
                    options::rejection(&self.runtime, patch, &self.started.runtime_options)
                {
                    self.turns.emit_error(message);
                }
                self.record_options(requested).await
            }
            Err(message) => {
                self.turns.emit_error(message);
                Ok(())
            }
        }
    }

    async fn record_options(&mut self, requested: RuntimeOptions) -> Result<(), String> {
        if requested != self.requested_options {
            self.append(history::runtime_options_entry(&self.runtime, &requested))
                .await?;
            self.requested_options = requested;
        }
        self.emit_session_updated();
        Ok(())
    }

    async fn follow_model(&mut self, info: &ModelInfo) {
        self.thread_options = RuntimeOptions::default();
        let effective = options::resolve(info, &self.requested_options, None);
        if !effective.is_empty() || !self.started.runtime_options.is_empty() {
            match self.backend.set_runtime_options(&effective).await {
                Ok(applied) => {
                    if let Some(message) = options::rejection(&self.runtime, &effective, &applied) {
                        self.turns.emit_error(message);
                    }
                    self.started.runtime_options = applied;
                }
                Err(message) => {
                    self.started.runtime_options = RuntimeOptions::default();
                    self.turns.emit_error(message);
                }
            }
        }
    }

    async fn apply_model_change(&mut self, info: ModelInfo) -> Result<(), String> {
        self.follow_model(&info).await;
        self.started.model = info.clone();
        self.model_ref = ModelRef {
            provider: self.runtime.clone(),
            model: ModelId(info.id.clone()),
        };
        self.append(EntryKind::ModelChange {
            model: self.model_ref.clone(),
        })
        .await?;
        self.emit_session_updated();
        match self.models.iter_mut().find(|item| item.id == info.id) {
            Some(existing) => *existing = info,
            None => self.models.push(info),
        }
        self.turns.emit_models_updated(self.models.clone());
        Ok(())
    }

    fn emit_session_updated(&mut self) {
        if self
            .queue
            .release_reservations_except(Some(&self.queue_target()))
        {
            self.publish_queue();
        }
        self.turns.emit_session_updated(
            self.started.model.clone(),
            self.started.runtime_options.clone(),
            self.context,
            self.total,
        );
    }

    async fn set_permission_mode(&mut self, mode: String) -> Result<(), String> {
        let mode = tiechui_session::normalize_permission_mode(&mode)
            .map(str::to_owned)
            .unwrap_or(mode);
        if let Some(entry) = tiechui_session::permission_mode_entry(&mode) {
            self.append(entry).await?;
        }
        self.mode = mode.clone();
        self.turns
            .emit_extension(PERMISSION_MODE_EVENT.into(), mode.into());
        Ok(())
    }

    fn cancel_retracted_steers(&mut self, message_ids: &[MessageId]) {
        self.pending_steers.retain(|id, pending| {
            if let [input] = pending.batch.inputs()
                && message_ids.contains(&input.message_id)
                && self.backend.cancel_steer(*id)
            {
                self.queue.release(&pending.batch, None);
                return false;
            }
            true
        });
    }

    async fn apply_queue_change(
        &mut self,
        change: Result<QueueChange, QueueError>,
    ) -> Result<SubmissionReceipt, String> {
        match change {
            Err(error) => return Ok(SubmissionReceipt::QueueRejected(error)),
            Ok(QueueChange::Unchanged) => return Ok(SubmissionReceipt::QueueApplied),
            Ok(QueueChange::Updated) => {}
            Ok(QueueChange::Retracted(inputs)) => self.turns.emit_input_retracted(inputs),
            Ok(QueueChange::SendNow { message_id, count }) => match self.send_delivery(&message_id)
            {
                Err(error) => return Ok(SubmissionReceipt::QueueRejected(error)),
                Ok(QueuedDelivery::StartTurn) => self.queue.reserve(&message_id, count),
                Ok(QueuedDelivery::Steer(turn_id)) => {
                    if !self
                        .steer_queued(turn_id, &message_id, count, TurnSource::Queue)
                        .await?
                    {
                        return Ok(SubmissionReceipt::QueueRejected(QueueError::CannotSteer));
                    }
                }
            },
        }
        self.publish_queue();
        Ok(SubmissionReceipt::QueueApplied)
    }

    fn check_steer_delivery(
        &self,
        target: &QueueTarget,
        turn_id: &TurnId,
    ) -> Result<QueuedDelivery, QueueError> {
        if !self.turns.matches_target(target)
            || self
                .pending_turn_start
                .as_ref()
                .is_some_and(|start| matches!(start.options, TurnOptions::Rejected(_)))
        {
            return Err(QueueError::TargetMismatch);
        }
        if self.pending_completion.is_some() || self.interrupt_at.is_some() {
            return Err(QueueError::CannotSteer);
        }
        self.backend.check_steering(self.capabilities.steering)?;
        Ok(QueuedDelivery::Steer(turn_id.clone()))
    }

    fn send_delivery(&self, id: &MessageId) -> Result<QueuedDelivery, QueueError> {
        let target = &self.queue.pending(id)?.target;
        if self.compaction.in_flight() {
            return Err(QueueError::CannotSteer);
        }
        if let Some(turn_id) = self.turns.receiving_turn() {
            return self.check_steer_delivery(target, turn_id);
        }
        if self.turns.is_open() || self.starting_turn.is_some() || self.awaiting_steers() {
            return Err(QueueError::CannotSteer);
        }
        if *target != self.queue_target() {
            return Err(QueueError::TargetMismatch);
        }
        Ok(QueuedDelivery::StartTurn)
    }

    async fn accept_steer(&mut self, turn_id: TurnId, input: InputBatch) -> Result<(), String> {
        let closed_turn = (self.turns.receiving_turn() != Some(&turn_id)).then_some(turn_id);
        let anchor = closed_turn.as_ref().map(UserAnchor::LateSteer);
        let entry = self
            .append(user_entry(&input, InputDelivery::Steer, anchor))
            .await?;
        self.queue.accept(&input);
        self.clear_empty_failure_pause().await?;
        for item in input.items(UserItemIds::Indexed(&entry)) {
            self.turns
                .show_steer(closed_turn.clone(), Item::Known(item));
        }
        Ok(())
    }

    async fn flush_withdrawn_steers(&mut self) -> Result<bool, String> {
        if self.withdrawn_steers.is_empty() {
            return Ok(false);
        }
        let batches = std::mem::take(&mut self.withdrawn_steers);
        let mut message_ids = Vec::new();
        for batch in &batches {
            self.queue.release(batch, None);
            message_ids.extend(batch.inputs().iter().map(|input| input.message_id.clone()));
        }
        let op = Op::Retract { message_ids };
        let Some(change) = self.queue.apply(&op, None) else {
            return Ok(false);
        };
        if let Some(entry) = self.queue.change_entry(&op, &change) {
            self.append(entry).await?;
        }
        self.clear_empty_failure_pause().await?;
        let Ok(QueueChange::Retracted(inputs)) = change else {
            return Ok(false);
        };
        if inputs.is_empty() {
            return Ok(false);
        }
        self.turns.emit_input_retracted(inputs);
        self.publish_queue();
        Ok(true)
    }

    async fn apply_rejected_steer(
        &mut self,
        pending: PendingSteer,
        reason: String,
        release_as_waiting: bool,
    ) -> Result<bool, String> {
        let explicit = !release_as_waiting && pending.source == TurnSource::Queue;
        self.release_inputs(&pending.batch, explicit.then_some(&reason))
            .await?;
        if explicit {
            self.turns.emit_error(reason);
        }
        Ok(true)
    }

    async fn apply_steer_outcome(
        &mut self,
        id: u64,
        outcome: SteerOutcome,
        release_as_waiting: bool,
    ) -> Result<bool, String> {
        let hash_map::Entry::Occupied(mut entry) = self.pending_steers.entry(id) else {
            return Ok(false);
        };
        match outcome {
            SteerOutcome::Unconfirmed(error) => {
                entry.get_mut().unconfirmed = true;
                self.turns.emit_error(error);
                Ok(false)
            }
            SteerOutcome::Accepted => {
                let pending = entry.remove();
                self.accept_steer(pending.turn_id, pending.batch).await?;
                Ok(true)
            }
            SteerOutcome::Rejected(reason) => {
                let pending = entry.remove();
                self.apply_rejected_steer(pending, reason, release_as_waiting)
                    .await
            }
            SteerOutcome::Withdrawn => {
                self.withdrawn_steers.push(entry.remove().batch);
                Ok(false)
            }
        }
    }

    async fn stop_backend_and_drain_steers(
        &mut self,
        shutdown: bool,
    ) -> (Vec<(u64, SteerOutcome)>, Vec<BackendEvent>) {
        let mut resolved = Vec::new();
        let mut deferred = Vec::new();
        let keep_other = !shutdown;
        let stop = async {
            if shutdown {
                self.backend.shutdown().await;
            } else {
                self.backend.abandon_turn().await;
            }
        };
        tokio::pin!(stop);
        let mut events_open = true;
        loop {
            tokio::select! {
                () = &mut stop => break,
                event = recv_backend_when(events_open, &mut self.backend_events) => match event {
                    Some(event) => {
                        partition_stop_event(event, keep_other, &mut resolved, &mut deferred);
                    }
                    None => events_open = false,
                }
            }
        }
        while let Ok(event) = self.backend_events.try_recv() {
            partition_stop_event(event, keep_other, &mut resolved, &mut deferred);
        }
        (resolved, deferred)
    }

    async fn settle_stopped_steers(
        &mut self,
        shutdown: bool,
        release_as_waiting: bool,
    ) -> Result<Vec<BackendEvent>, String> {
        let (resolved, deferred) = self.stop_backend_and_drain_steers(shutdown).await;
        let mut queue_changed = false;
        for (id, outcome) in resolved {
            queue_changed |= self
                .apply_steer_outcome(id, outcome, release_as_waiting)
                .await?;
        }
        let flushed = self.flush_withdrawn_steers().await?;
        if queue_changed && !flushed {
            self.publish_queue();
        }
        Ok(deferred)
    }

    async fn resolve_steer(&mut self, id: u64, outcome: SteerOutcome) -> Result<(), String> {
        let queue_changed = self.apply_steer_outcome(id, outcome, false).await?;
        let flushed = if !self.awaiting_steers() {
            self.flush_withdrawn_steers().await?
        } else {
            false
        };
        if queue_changed && !flushed {
            self.publish_queue();
        }
        self.drain_queue().await
    }

    async fn reject_steer(
        &mut self,
        input: &InputBatch,
        reason: String,
        explicit: bool,
        report_error: bool,
    ) -> Result<(), String> {
        self.release_inputs(input, explicit.then_some(&reason))
            .await?;
        if report_error {
            self.turns.emit_error(reason);
        }
        if explicit {
            self.publish_queue();
        }
        Ok(())
    }

    async fn settle_steer_result(
        &mut self,
        turn_id: TurnId,
        input: InputBatch,
        source: TurnSource,
        result: Result<Steered, String>,
    ) -> Result<bool, String> {
        let explicit = source == TurnSource::Queue;
        let report_error = explicit || result.is_err();
        let (id, uncertainty) = match result {
            Ok(Steered::Accepted) => {
                self.accept_steer(turn_id, input).await?;
                return Ok(true);
            }
            Ok(Steered::Pending(id)) => (id, None),
            Ok(Steered::Unconfirmed { id, reason }) => (id, Some(reason)),
            Ok(Steered::Rejected(reason)) | Err(reason) => {
                self.reject_steer(&input, reason, explicit, report_error)
                    .await?;
                return Ok(false);
            }
        };
        self.pending_steers.insert(
            id,
            PendingSteer {
                turn_id,
                batch: input,
                source,
                unconfirmed: uncertainty.is_some(),
            },
        );
        if let Some(reason) = uncertainty {
            self.turns.emit_error(reason);
        }
        Ok(true)
    }

    async fn steer_queued(
        &mut self,
        turn_id: TurnId,
        message_id: &MessageId,
        count: usize,
        source: TurnSource,
    ) -> Result<bool, String> {
        let input = self.queue.begin_steer(message_id, count);
        self.append(self.queue.dispatch_entry(&input, InputDelivery::Steer))
            .await?;
        let result = self.backend.steer(&input.content()).await;
        self.settle_steer_result(turn_id, input, source, result)
            .await
    }

    async fn try_start_direct_turn(
        &mut self,
        input: QueuedInput,
        delivery: InputDelivery,
    ) -> Result<Option<QueuedInput>, String> {
        if self.compaction.in_flight() || self.turns.receiving_turn().is_some() {
            return Ok(Some(input));
        }
        self.flush_and_close_derived().await?;
        if self.can_start_direct_turn(delivery) {
            self.begin_root_turn(input.into(), TurnSource::Direct)
                .await?;
            return Ok(None);
        }
        Ok(Some(input))
    }

    async fn user_input(
        &mut self,
        input: QueuedInput,
        delivery: InputDelivery,
    ) -> Result<SubmissionReceipt, String> {
        self.cancel_compaction(if self.queue.can_start_directly(delivery) {
            IdleCompactionSkip::NewMessage
        } else {
            IdleCompactionSkip::Queued
        });
        let Some(input) = self.try_start_direct_turn(input, delivery).await? else {
            return Ok(SubmissionReceipt::Accepted);
        };
        let id = input.message_id.clone();
        let entry = self.queue.push(input, InputDelivery::FollowUp);
        self.append(entry).await?;
        if delivery == InputDelivery::Steer
            && let Ok(QueuedDelivery::Steer(turn_id)) = self.send_delivery(&id)
        {
            self.steer_queued(turn_id, &id, 1, TurnSource::Direct)
                .await?;
        }
        self.publish_queue();
        self.drain_queue().await?;
        Ok(SubmissionReceipt::QueueApplied)
    }

    async fn interrupt_starting_turn(&mut self) -> Result<bool, String> {
        let Some(mut starting) = self.starting_turn.take() else {
            return Ok(false);
        };
        starting.snapshot.abort();
        if self.turns.open_derived() {
            self.close_derived(TurnStatus::Completed).await;
        }
        self.open_root_turn(&mut starting);
        if starting.kind.is_queue() {
            self.release_inputs(&starting.input, Some("Input interrupted before delivery."))
                .await?;
            self.publish_queue();
        }
        self.complete(TurnStatus::Interrupted, None).await;
        self.apply_after_start(starting.after_start).await?;
        Ok(true)
    }

    async fn interrupt_turn(&mut self, turn_id: &TurnId) -> Result<(), String> {
        if self
            .starting_turn
            .as_ref()
            .is_some_and(|starting| starting.entry == turn_id.0)
        {
            self.interrupt_starting_turn().await?;
            return Ok(());
        }
        if self.turns.turn_id().as_ref() != Some(turn_id) {
            return Ok(());
        }
        self.interrupt_backend().await
    }

    async fn interrupt(&mut self) -> Result<(), String> {
        self.cancel_compaction(IdleCompactionSkip::Cancelled);
        if self.interrupt_starting_turn().await? {
            return Ok(());
        }
        if !self.compaction.in_flight()
            && !self.runtime_compaction.is_running()
            && !self.turns.is_open()
            && !self.backend.has_background_work()
        {
            return Ok(());
        }
        self.interrupt_backend().await
    }

    async fn interrupt_backend(&mut self) -> Result<(), String> {
        self.abort_runtime_compaction();
        if let Err(error) = self.backend.interrupt().await {
            self.turns.emit_error(error);
        }
        self.interrupt_at = Some(Instant::now() + self.interrupt_window);
        Ok(())
    }

    async fn interrupt_expired(&mut self) -> Result<(), String> {
        self.interrupt_at = None;
        if self.compaction.in_flight() {
            self.backend.abandon_turn().await;
            self.compaction.finish(
                IdleCompactionOutcome::Failed {
                    reason: "compaction interrupt timed out".into(),
                },
                &self.turns,
            );
            self.close_derived(TurnStatus::Interrupted).await;
            return self.drain_queue().await;
        }
        if self.turns.is_open() {
            self.turns.emit_error(format!(
                "{} did not confirm the interrupt within {} s",
                self.runtime,
                self.interrupt_window.as_secs()
            ));
            self.cancel_approvals(ApprovalDecision::Cancel).await;
            self.cancel_unsent_steers().await?;
            let deferred = self.settle_stopped_steers(false, false).await?;
            self.complete(TurnStatus::Interrupted, None).await;
            for event in deferred {
                self.handle_backend(event).await?;
            }
            self.drain_queue().await?;
        }
        Ok(())
    }

    async fn answer(
        &mut self,
        approval_id: ApprovalId,
        turn_id: Option<TurnId>,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        let Some(index) = self
            .approvals
            .iter()
            .position(|(id, _)| *id == approval_id.0)
        else {
            if let Some(provided) = &turn_id {
                self.turns.emit_error(format!(
                    "Approval {} is no longer pending (turn {})",
                    approval_id.0, provided.0
                ));
            }
            return Ok(());
        };
        let expected = &self.approvals[index].1;
        if let Some(provided) = &turn_id
            && expected.as_ref() != Some(provided)
        {
            let expected = expected.as_ref().map_or("none", |turn| turn.0.as_str());
            self.turns.emit_error(format!(
                "Approval {} belongs to turn {expected}, not {}",
                approval_id.0, provided.0
            ));
            return Ok(());
        }
        self.approvals.remove(index);
        if let Err(error) = self.backend.answer_approval(&approval_id.0, decision).await {
            self.turns.emit_error(error);
        }
        self.turns.emit_approval_resolved(approval_id);
        Ok(())
    }

    async fn cancel_approvals(&mut self, decision: ApprovalDecision) {
        for (id, _) in std::mem::take(&mut self.approvals) {
            let _ = self.backend.answer_approval(&id, decision.clone()).await;
            self.turns.emit_approval_resolved(ApprovalId(id));
        }
    }

    async fn handle_backend(&mut self, event: BackendEvent) -> Result<(), String> {
        match event {
            BackendEvent::ItemStarted(item) => self.item_started(item).await,
            BackendEvent::ItemDelta { item_id, delta } => {
                self.turns.item_delta(item_id, delta);
                Ok(())
            }
            BackendEvent::ItemCompleted(item) => self.item_completed(item).await,
            BackendEvent::Plan(plan) => self.record_plan(plan).await,
            BackendEvent::Usage(usage) => self.usage(usage).await,
            BackendEvent::ContextWindow(window) => {
                self.context_window(window);
                Ok(())
            }
            BackendEvent::Subagent(update) => self.subagent(update).await,
            other => self.handle_flow(other).await,
        }
    }

    async fn handle_flow(&mut self, event: BackendEvent) -> Result<(), String> {
        match event {
            BackendEvent::Approval { id, request } => self.approval(id, request).await,
            BackendEvent::ApprovalWithdrawn { id } => {
                self.withdraw_approval(id);
                Ok(())
            }
            BackendEvent::TurnActivity(activity) => {
                self.ensure_turn(DerivedReason::Runtime).await?;
                self.turns.activity(activity);
                Ok(())
            }
            BackendEvent::NativeTurnId(id) => {
                self.turns.set_native_turn_id(id);
                Ok(())
            }
            BackendEvent::TurnCompleted {
                status,
                error,
                failure,
            } => self.handle_turn_completed(status, error, failure).await,
            BackendEvent::TurnSettings { id, options } => {
                self.handle_turn_settings(id, options).await
            }
            BackendEvent::TurnStartAccepted { id } => self.accept_pending_start(id).await,
            BackendEvent::TurnStartFailed {
                id,
                error,
                rejected,
            } => self.handle_turn_start_failed(id, error, rejected).await,
            BackendEvent::SteerResolved { id, outcome } => self.resolve_steer(id, outcome).await,
            BackendEvent::Idle => self.handle_idle().await,
            BackendEvent::Exited(message) => Err(message),
            BackendEvent::Error(message) => {
                self.turns.emit_error(message);
                Ok(())
            }
            other => self.handle_meta(other).await,
        }
    }

    async fn handle_turn_completed(
        &mut self,
        status: TurnStatus,
        error: Option<String>,
        failure: Option<TurnFailure>,
    ) -> Result<(), String> {
        if self.compaction.in_flight() {
            self.interrupt_at = None;
            let outcome = match status {
                TurnStatus::Completed => IdleCompactionOutcome::Succeeded,
                _ => IdleCompactionOutcome::Failed {
                    reason: error.unwrap_or_else(|| "compaction interrupted".into()),
                },
            };
            self.compaction.finish(outcome, &self.turns);
            self.close_derived(status).await;
            return self.drain_queue().await;
        }
        self.abort_runtime_compaction();
        if let Some(pending) = self.pending_turn_start.take() {
            match pending.options {
                TurnOptions::Sent { preferences, .. } => {
                    self.accepted_options = self.accepted_options.with_patch(&preferences);
                }
                TurnOptions::Rejected(message) => {
                    self.turns.set_failure(None);
                    self.pending_completion = Some((TurnStatus::Failed, Some(message)));
                    return self.drain_queue().await;
                }
            }
        }
        self.turns
            .set_failure(history::turn_failure(status, failure));
        if let Some(message) = &error {
            self.turns.emit_error(message.clone());
        }
        self.pending_completion = Some((status, error));
        self.drain_queue().await
    }

    async fn restore_rejected_turn_options(
        &mut self,
        options: TurnOptions,
        error: &str,
        rejected: bool,
    ) -> Result<(), String> {
        if let TurnOptions::Sent {
            effective,
            preferences,
        } = options
        {
            self.turns.emit_error(error.to_owned());
            if rejected && !effective.is_empty() {
                self.restore_options(&preferences).await?;
            }
        }
        Ok(())
    }

    async fn fail_pending_turn_start(
        &mut self,
        pending: PendingTurnStart,
        error: String,
        rejected: bool,
    ) -> Result<(), String> {
        if rejected && let Some(batch) = pending.queued {
            self.release_inputs(&batch, Some(&error)).await?;
            self.publish_queue();
        }
        if let Some(handoff) = self.in_flight_handoff.take() {
            self.pending_handoff = Some(handoff);
        }
        self.restore_rejected_turn_options(pending.options, &error, rejected)
            .await?;
        self.cancel_unsent_steers().await?;
        self.complete(TurnStatus::Failed, Some(error)).await;
        self.drain_queue().await
    }

    async fn handle_turn_start_failed(
        &mut self,
        id: u64,
        error: String,
        rejected: bool,
    ) -> Result<(), String> {
        if matches!(self.compaction, idle_compaction::State::Sending(_, pending) if pending == id) {
            self.compaction
                .finish(IdleCompactionOutcome::Failed { reason: error }, &self.turns);
            return self.drain_queue().await;
        }
        if let Some(pending) = self.pending_turn_start.take_if(|pending| {
            pending.id == id
                && self.turns.open_root()
                && self.turns.turn_id().as_ref() == Some(&pending.turn_id)
        }) {
            self.fail_pending_turn_start(pending, error, rejected)
                .await?;
        }
        Ok(())
    }

    async fn handle_turn_settings(
        &mut self,
        id: u64,
        reported: RuntimeOptions,
    ) -> Result<(), String> {
        let Some(pending) = self
            .pending_turn_start
            .as_mut()
            .filter(|pending| pending.id == id)
        else {
            return Ok(());
        };
        if let TurnOptions::Sent {
            effective,
            preferences,
        } = &pending.options
            && let Some(message) = options::rejection(&self.runtime, effective, &reported)
        {
            let preferences = preferences.clone();
            pending.options = TurnOptions::Rejected(message.clone());
            self.turns.emit_error(message);
            self.restore_options(&preferences).await?;
        }
        Ok(())
    }

    async fn restore_options(&mut self, sent: &RuntimeOptions) -> Result<(), String> {
        let mut requested = self.requested_options.clone();
        if sent.effort.is_some() && requested.effort == sent.effort {
            requested.effort.clone_from(&self.accepted_options.effort);
        }
        if sent.service_tier.is_some() && requested.service_tier == sent.service_tier {
            requested
                .service_tier
                .clone_from(&self.accepted_options.service_tier);
        }
        let effective =
            options::resolve(&self.started.model, &requested, Some(&self.thread_options));
        self.started.runtime_options = self.backend.set_runtime_options(&effective).await?;
        self.record_options(requested).await
    }

    async fn handle_idle(&mut self) -> Result<(), String> {
        self.abort_runtime_compaction();
        self.sync_background_work();
        if !self.turns.open_root() {
            self.cancel_compaction(IdleCompactionSkip::BackgroundWork);
        }
        let status = if self.interrupt_at.is_some() {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Completed
        };
        if self.turns.open_derived() {
            self.pending_completion = Some((status, None));
        }
        self.drain_queue().await
    }

    async fn handle_options_not_restored(
        &mut self,
        model: String,
        requested: RuntimeOptions,
        applied: RuntimeOptions,
    ) -> Result<(), String> {
        if self.started.model.id != model || self.started.runtime_options != requested {
            return Ok(());
        }
        if let Some(error) = options::rejection(&self.runtime, &requested, &applied) {
            self.turns.emit_error(error);
        }
        self.started.runtime_options = applied.clone();
        self.record_options(applied).await
    }

    fn handle_prompt_cache_invalidated(&mut self, reason: IdleCompactionSkip) {
        if !self.is_subagent {
            self.turns.emit_extension(
                tiechui_protocol::PROMPT_CACHE_EVENT.into(),
                serde_json::json!(tiechui_protocol::PromptCacheEvent::Reset),
            );
            self.cancel_compaction(reason);
        }
    }

    fn handle_prompt_cache(&mut self, cache: tiechui_protocol::PromptCacheEvent) {
        if !self.is_subagent {
            self.compaction.observe(cache);
            self.turns.emit_extension(
                tiechui_protocol::PROMPT_CACHE_EVENT.into(),
                serde_json::json!(cache),
            );
        }
    }

    async fn handle_meta(&mut self, event: BackendEvent) -> Result<(), String> {
        match event {
            BackendEvent::IdleCompactionRejected(reason) => {
                self.compaction
                    .finish(IdleCompactionOutcome::Rejected { reason }, &self.turns);
                self.close_derived(TurnStatus::Failed).await;
                self.drain_queue().await
            }
            BackendEvent::PromptCacheInvalidated(reason) => {
                self.handle_prompt_cache_invalidated(reason);
                Ok(())
            }
            BackendEvent::PromptCache(cache) => {
                self.handle_prompt_cache(cache);
                Ok(())
            }
            BackendEvent::OptionsNotRestored {
                model,
                requested,
                applied,
            } => {
                self.handle_options_not_restored(model, requested, applied)
                    .await
            }
            BackendEvent::Extension { name, data } => {
                self.handle_extension_event(name, data);
                Ok(())
            }
            BackendEvent::Commands(commands) => {
                self.commands = commands.clone();
                self.turns.emit_commands_updated(commands);
                Ok(())
            }
            BackendEvent::Models(models) => {
                self.update_models(models).await;
                Ok(())
            }
            other => self.handle_runtime_status(other),
        }
    }

    async fn update_models(&mut self, models: Vec<ModelInfo>) {
        let current = &self.started.model;
        let mut next = models
            .iter()
            .find(|m| m.id == current.id)
            .cloned()
            .unwrap_or_else(|| {
                options::model_without_options(&self.runtime, &current.id, current.context_window)
            });
        if next.context_window == 0 {
            next.context_window = current.context_window;
        }
        if next != *current {
            if next.runtime_options != self.started.model.runtime_options {
                self.follow_model(&next).await;
            }
            self.started.model = next;
            self.emit_session_updated();
        }
        self.models = models.clone();
        self.turns.emit_models_updated(models);
    }

    async fn record_session_started_in_open_turn(
        &mut self,
        started: SessionStarted,
    ) -> Result<(), String> {
        if let Some(pending) = &self.pending_turn_start {
            self.accept_pending_start(pending.id).await?;
        }
        let (entry, item) = tiechui_core::prepare_session_started(started)?;
        self.append(entry).await?;
        self.turns.show_item(item);
        Ok(())
    }

    async fn record_session_started(&mut self, started: SessionStarted) -> Result<(), String> {
        let standalone = !self.turns.is_open();
        self.ensure_turn(DerivedReason::Runtime).await?;
        self.record_session_started_in_open_turn(started).await?;
        if standalone {
            self.close_derived(TurnStatus::Completed).await;
        }
        Ok(())
    }

    async fn record_plan(&mut self, plan: SessionPlanView) -> Result<(), String> {
        if plan.source == tiechui_protocol::PlanSource::SetPlan
            && let Some(pending) = &self.pending_turn_start
        {
            self.accept_pending_start(pending.id).await?;
        }
        let Some(data) = self.turns.plan_update(&plan) else {
            return Ok(());
        };
        let reason = if plan.agent_id.is_some() {
            DerivedReason::Subagent
        } else {
            DerivedReason::Runtime
        };
        let standalone = !self.turns.is_open();
        self.ensure_turn(reason).await?;
        let id = self
            .append(EntryKind::Custom {
                kind: PLAN_EVENT.into(),
                data: data.clone(),
            })
            .await?;
        self.turns
            .complete_item(tiechui_protocol::plan_item(id, data.clone()));
        self.turns.emit_extension(PLAN_EVENT.into(), data);
        if standalone {
            self.close_derived(TurnStatus::Completed).await;
        }
        Ok(())
    }

    async fn item_started(&mut self, item: BackendItem) -> Result<(), String> {
        let BackendItem::Root(mut item) = item else {
            return Ok(());
        };
        crate::redact::redact_known_item(&mut item);
        self.ensure_turn(DerivedReason::Runtime).await?;
        self.turns.start_item(Item::Known(item));
        Ok(())
    }

    fn context_window(&mut self, window: u64) {
        if self.started.model.context_window == window {
            return;
        }
        self.started.model.context_window = window;
        if let Some(entry) = self
            .models
            .iter_mut()
            .find(|m| m.id == self.started.model.id)
        {
            entry.context_window = window;
        }
        self.emit_session_updated();
        self.turns.emit_models_updated(self.models.clone());
    }

    fn withdraw_approval(&mut self, id: String) {
        if let Some(index) = self
            .approvals
            .iter()
            .position(|(pending, _)| *pending == id)
        {
            self.approvals.remove(index);
            self.turns.emit_approval_resolved(ApprovalId(id));
        }
    }

    async fn subagent(&mut self, update: crate::backend::SubagentUpdate) -> Result<(), String> {
        match update.state {
            SubagentState::Running | SubagentState::Waiting => {
                self.active_subagents.insert(update.agent_id.clone());
            }
            SubagentState::Completed | SubagentState::Failed | SubagentState::Interrupted => {
                self.active_subagents.remove(&update.agent_id);
            }
        }
        self.sync_background_work();
        self.ensure_turn(DerivedReason::Subagent).await?;
        let status = SubagentStatus {
            id: SubagentStatus::item_id(&update.agent_id),
            parent_call_id: update.parent_call_id,
            agent_id: update.agent_id,
            name: update.name,
            state: update.state,
            message: update.message,
        }
        .into_item();
        let kind = history::item_entry(&status);
        self.append(kind).await?;
        self.turns.complete_item(status);
        Ok(())
    }

    async fn item_completed(&mut self, item: BackendItem) -> Result<(), String> {
        let item = match item {
            BackendItem::Child { mut item, child_of } => {
                crate::redact::redact_scoped_item(&mut item);
                self.ensure_turn(DerivedReason::Subagent).await?;
                let item = SubagentItem {
                    id: item.id().to_item_id(),
                    parent_call_id: child_of.parent_call_id,
                    agent_id: child_of.agent_id,
                    item: item.into_known(),
                }
                .into_item();
                let kind = history::item_entry(&item);
                self.append(kind).await?;
                item
            }
            BackendItem::Root(mut item) => {
                crate::redact::redact_known_item(&mut item);
                self.ensure_turn(DerivedReason::Runtime).await?;
                let model_ref = self
                    .turns
                    .turn_model_ref()
                    .unwrap_or(&self.model_ref)
                    .clone();
                if let Some(id) = history::item_id(&Item::Known(item.clone()))
                    && self.persisted.insert(id)
                    && let Some(kind) = history::item_message(&item, &model_ref)
                {
                    self.append(kind).await?;
                }
                Item::Known(item)
            }
        };
        self.turns.complete_item(item);
        Ok(())
    }

    async fn approval(&mut self, id: String, mut request: ApprovalRequest) -> Result<(), String> {
        crate::redact::redact_approval_request(&mut request);
        self.ensure_turn(DerivedReason::Approval).await?;
        let turn_id = self.turns.turn_id();
        self.approvals.push((id.clone(), turn_id.clone()));
        self.turns
            .emit_approval_requested(turn_id, ApprovalId(id), request);
        Ok(())
    }

    async fn usage(&mut self, usage: TokenUsage) -> Result<(), String> {
        let model_ref = self
            .turns
            .turn_model_ref()
            .unwrap_or(&self.model_ref)
            .clone();
        let kind = history::usage_entry(&usage, model_ref);
        self.append(kind).await?;
        self.context = Some(usage);
        self.total.input += usage.input;
        self.total.output += usage.output;
        self.total.cache_read += usage.cache_read;
        self.total.cache_write += usage.cache_write;
        self.total.reasoning += usage.reasoning;
        self.total.cache_write_1h += usage.cache_write_1h;
        self.total.cost_nano_usd = match (self.total.cost_nano_usd, usage.cost_nano_usd) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
        let turn_id = self
            .turns
            .turn_id()
            .or_else(|| self.last_turn.clone())
            .unwrap_or_else(|| TurnId(self.turns.thread().0.clone()));
        self.turns.emit_token_usage(turn_id, usage, self.total);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tiechui_protocol::{
        DerivedTurnMarker, Event, EventKind, KnownItem, ModelInfo, SubmissionId, Turn,
    };

    use super::*;

    pub(super) type TurnStarts = Arc<Mutex<VecDeque<Result<TurnStart, String>>>>;

    pub(super) struct Mock {
        pub(super) calls: Arc<Mutex<Vec<String>>>,
        pub(super) events: Option<mpsc::Receiver<BackendEvent>>,
        pub(super) steer: Steered,
        pub(super) starts: TurnStarts,
    }

    #[async_trait]
    impl Backend for Mock {
        async fn start(
            &mut self,
            params: StartParams,
        ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
            let external_id = params.resume.clone().unwrap_or_else(|| "ext-1".into());
            Ok((
                Started {
                    external_id,
                    resumed: params.resume.is_some(),
                    model: options::model_without_options("mock", "m", 0),
                    runtime_options: RuntimeOptions::default(),
                    held_project_settings: None,
                },
                self.events.take().unwrap(),
            ))
        }
        async fn start_turn(&mut self, input: &[InputContent]) -> Result<TurnStart, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("turn {}", text(input)));
            self.starts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(TurnStart::Started))
        }
        async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("steer {}", text(input)));
            Ok(self.steer.clone())
        }
        fn cancel_steer(&mut self, steer_id: u64) -> bool {
            self.steer == Steered::Pending(steer_id)
        }
        async fn interrupt(&mut self) -> Result<(), String> {
            self.calls.lock().unwrap().push("interrupt".into());
            Ok(())
        }
        async fn answer_approval(&mut self, id: &str, _: ApprovalDecision) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("answer {id}"));
            Ok(())
        }
        async fn shutdown(&mut self) {
            self.calls.lock().unwrap().push("shutdown".into());
        }
        async fn set_model(&mut self, model: &str) -> Result<ModelInfo, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("set_model {model}"));
            Ok(options::model_without_options("mock", model, 0))
        }
        async fn set_runtime_options(
            &mut self,
            options: &RuntimeOptions,
        ) -> Result<RuntimeOptions, String> {
            Ok(options.clone())
        }
    }

    fn text(input: &[InputContent]) -> String {
        input
            .iter()
            .filter_map(|part| match part {
                InputContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub(super) struct Harness {
        pub(super) _home: tempfile::TempDir,
        pub(super) thread_id: ThreadId,
        pub(super) path: PathBuf,
        pub(super) submissions: mpsc::Sender<Box<Submission>>,
        pub(super) events: broadcast::Receiver<Event>,
        pub(super) state: Arc<tiechui_core::SessionState>,
        pub(super) inbox: SessionInbox,
        pub(super) backend: mpsc::Sender<BackendEvent>,
        pub(super) calls: Arc<Mutex<Vec<String>>>,
        pub(super) starts: TurnStarts,
        pub(super) task: tokio::task::JoinHandle<Result<(), String>>,
        pub(super) shutdown: CancellationToken,
        pub(super) next: u64,
    }

    pub(super) async fn harness(
        steer: Steered,
        capabilities: RuntimeCapabilities,
        window: Duration,
    ) -> Harness {
        harness_with_snapshot_delay(steer, capabilities, window, None).await
    }

    pub(super) async fn harness_with_snapshot_delay(
        steer: Steered,
        capabilities: RuntimeCapabilities,
        window: Duration,
        end_snapshot_delay: Option<Duration>,
    ) -> Harness {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let (backend, rx) = mpsc::channel(64);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let starts = Arc::new(Mutex::new(VecDeque::new()));
        let mut config = SessionConfig::new(
            home.path().join("home"),
            Open::New {
                cwd,
                inline_visuals: false,
                origin: None,
            },
        );
        config.interrupt_window = window;
        config.end_snapshot_delay = end_snapshot_delay;
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "mock",
            capabilities,
            Box::new(Mock {
                calls: calls.clone(),
                events: Some(rx),
                steer,
                starts: starts.clone(),
            }),
            config,
            shutdown.clone(),
        )
        .await
        .unwrap();
        Harness {
            _home: home,
            thread_id: ThreadId(opened.id),
            path: opened.path,
            submissions: opened.handle.submissions,
            events: opened.handle.events,
            state: opened.handle.state,
            inbox: opened.handle.inbox,
            backend,
            calls,
            starts,
            task: opened.handle.task,
            shutdown,
            next: 0,
        }
    }

    impl Harness {
        pub(super) async fn submit(&mut self, op: Op) -> SubmissionId {
            self.next += 1;
            let id = SubmissionId(format!("s{}", self.next));
            self.submissions
                .send(Box::new(Submission {
                    id: id.clone(),
                    thread_id: self.thread_id.clone(),
                    epoch: SessionEpoch(0),
                    op,
                }))
                .await
                .unwrap();
            id
        }

        pub(super) async fn input(&mut self, text: &str, delivery: InputDelivery) -> SubmissionId {
            self.submit(Op::UserInput {
                content: vec![InputContent::Text { text: text.into() }],
                delivery,
                client_id: None,
            })
            .await
        }

        pub(super) async fn until(
            &mut self,
            matches: impl Fn(&EventKind) -> bool,
        ) -> Vec<EventKind> {
            let mut seen = Vec::new();
            loop {
                let event = tokio::time::timeout(Duration::from_secs(5), self.events.recv())
                    .await
                    .expect("no event")
                    .unwrap();
                let done = matches(&event.event);
                seen.push(event.event);
                if done {
                    return seen;
                }
            }
        }

        pub(super) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        pub(super) async fn calls_len(&self, count: usize) -> Vec<String> {
            for _ in 0..100 {
                if self.calls().len() >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.calls()
        }
    }

    pub(super) fn completed() -> BackendEvent {
        BackendEvent::TurnCompleted {
            status: TurnStatus::Completed,
            error: None,
            failure: None,
        }
    }

    pub(super) fn is_turn_completed(kind: &EventKind) -> bool {
        matches!(kind, EventKind::TurnCompleted { .. })
    }

    pub(super) fn started(kind: &EventKind) -> bool {
        matches!(kind, EventKind::TurnStarted { .. })
    }

    pub(super) const WINDOW: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn a_rejected_steer_runs_after_the_turn_in_order() {
        let mut h = harness(
            Steered::Rejected("no".into()),
            RuntimeCapabilities::minimal(),
            WINDOW,
        )
        .await;
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;
        let steered = h.input("second", InputDelivery::Steer).await;
        let queued = h
            .until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if !follow_up.is_empty()))
            .await;
        let EventKind::QueueUpdated { follow_up, .. } = queued.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(follow_up[0].submission_id, steered);
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        h.until(started).await;
        assert_eq!(
            h.calls_len(3).await,
            ["turn first", "steer second", "turn second"]
        );
    }

    #[tokio::test]
    async fn a_queue_runtime_never_steers_and_input_can_be_retracted() {
        let queue = RuntimeCapabilities {
            steering: tiechui_protocol::SteeringMode::Queue,
            ..RuntimeCapabilities::minimal()
        };
        let mut h = harness(Steered::Accepted, queue, WINDOW).await;
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;
        let steered = h.input("second", InputDelivery::Steer).await;
        let queued = h.until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1))
            .await;
        let EventKind::QueueUpdated { follow_up, .. } = queued.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(follow_up[0].submission_id, steered);
        h.submit(Op::Retract {
            message_ids: vec![follow_up[0].message_id.clone()],
        })
        .await;
        let seen = h.until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.is_empty())).await;
        assert!(
            seen.iter().any(
                |kind| matches!(kind, EventKind::InputRetracted { inputs } if inputs.len() == 1)
            )
        );
        assert_eq!(h.calls(), ["turn first"]);
    }

    #[tokio::test]
    async fn an_accepted_steer_joins_the_running_turn() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.input("more", InputDelivery::Steer).await;
        let seen = h
            .until(|kind| matches!(kind, EventKind::ItemCompleted { item: Item::Known(KnownItem::UserMessage { content, .. }), .. } if text(content) == "more"))
            .await;
        assert!(
            !seen
                .iter()
                .any(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        );
        assert_eq!(h.calls(), ["turn first", "steer more"]);
    }

    async fn start_turn_id(h: &mut Harness, text: &str) -> TurnId {
        h.input(text, InputDelivery::FollowUp).await;
        let started_events = h.until(started).await;
        let EventKind::TurnStarted { turn } = started_events.last().unwrap() else {
            unreachable!()
        };
        turn.id.clone()
    }

    #[tokio::test]
    async fn an_unconfirmed_interrupt_ends_the_turn_when_the_window_passes() {
        let mut h = harness(
            Steered::Accepted,
            RuntimeCapabilities::minimal(),
            Duration::from_millis(100),
        )
        .await;
        let turn_id = start_turn_id(&mut h, "long").await;
        h.submit(Op::Interrupt { turn_id }).await;
        let seen = h.until(is_turn_completed).await;
        assert!(seen
            .iter()
            .any(|kind| matches!(kind, EventKind::Error { message } if message.contains("did not confirm"))));
        let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(turn.status, TurnStatus::Interrupted);
        assert!(h.calls().contains(&"interrupt".to_string()));
    }

    #[tokio::test]
    async fn a_confirmed_interrupt_ends_the_turn_with_the_backends_status() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        let turn_id = start_turn_id(&mut h, "long").await;
        h.submit(Op::Interrupt { turn_id }).await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                error: None,
                failure: None,
            })
            .await
            .unwrap();
        let seen = h.until(is_turn_completed).await;
        assert!(
            !seen
                .iter()
                .any(|kind| matches!(kind, EventKind::Error { .. }))
        );
    }

    #[tokio::test]
    async fn output_after_the_turn_opens_a_derived_turn_that_idle_closes() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("go", InputDelivery::FollowUp).await;
        let first = h.until(started).await;
        let EventKind::TurnStarted { turn: root } = first.last().unwrap() else {
            unreachable!()
        };
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        h.backend
            .send(BackendEvent::Approval {
                id: "ap".into(),
                request: ApprovalRequest::Information {
                    title: "t".into(),
                    text: "x".into(),
                },
            })
            .await
            .unwrap();
        let seen = h
            .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
            .await;
        let EventKind::TurnStarted { turn: derived } = &seen[0] else {
            panic!("{seen:?}");
        };
        let marker = DerivedTurnMarker::from_item(match &seen[2] {
            EventKind::ItemCompleted { item, .. } => item,
            other => panic!("{other:?}"),
        })
        .unwrap();
        assert_eq!(marker.derived_from, root.id);
        assert_eq!(marker.reason, DerivedReason::Approval);
        let EventKind::ApprovalRequested { turn_id, .. } = seen.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(turn_id.as_ref(), Some(&derived.id));
        h.backend.send(BackendEvent::Idle).await.unwrap();
        let done = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = done.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(turn.id, derived.id);
        assert!(DerivedTurnMarker::from_item(&turn.items[0]).is_some());
    }

    #[tokio::test]
    async fn a_new_user_turn_closes_an_open_derived_turn_first() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("go", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        h.backend
            .send(BackendEvent::Error("late".into()))
            .await
            .unwrap();
        h.backend
            .send(BackendEvent::ItemCompleted(BackendItem::root(
                KnownItem::AssistantMessage {
                    id: ItemId("late".into()),
                    text: "late text".into(),
                },
            )))
            .await
            .unwrap();
        h.until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::AssistantMessage { .. }),
                    ..
                }
            )
        })
        .await;
        h.input("again", InputDelivery::Steer).await;
        let seen = h
            .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
            .await;
        assert!(
            matches!(&seen[0], EventKind::TurnCompleted { .. }),
            "{seen:?}"
        );
        assert_eq!(h.calls_len(2).await, ["turn go", "turn again"]);
    }

    #[tokio::test]
    async fn an_idle_decided_before_a_queued_turn_starts_does_not_close_it() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("go", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend.send(BackendEvent::Idle).await.unwrap();
        h.backend
            .send(BackendEvent::ItemCompleted(BackendItem::root(
                KnownItem::AssistantMessage {
                    id: ItemId("reply".into()),
                    text: "still the same turn".into(),
                },
            )))
            .await
            .unwrap();
        h.backend.send(completed()).await.unwrap();
        let done = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = done.last().unwrap() else {
            unreachable!()
        };
        assert!(
            turn.items.iter().any(|item| matches!(item,
                Item::Known(KnownItem::AssistantMessage { id, .. }) if id.0 == "reply")),
            "{:?}",
            turn.items
        );
        assert!(DerivedTurnMarker::from_item(&turn.items[0]).is_none());
    }

    #[tokio::test]
    async fn the_backend_going_away_settles_the_turn_and_fails_the_task() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("go", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend
            .send(BackendEvent::Approval {
                id: "ap".into(),
                request: ApprovalRequest::Information {
                    title: "t".into(),
                    text: "x".into(),
                },
            })
            .await
            .unwrap();
        drop(std::mem::replace(&mut h.backend, mpsc::channel(1).0));
        let seen = h.until(is_turn_completed).await;
        assert!(
            seen.iter()
                .any(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
        );
        let result = h.task.await.unwrap();
        assert_eq!(result.unwrap_err(), "mock exited");
    }

    #[tokio::test]
    async fn shutdown_settles_approvals_and_stops_the_backend() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("go", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.shutdown.cancel();
        h.until(is_turn_completed).await;
        let calls = h.calls.clone();
        h.task.await.unwrap().unwrap();
        assert_eq!(
            calls.lock().unwrap().last().map(String::as_str),
            Some("shutdown")
        );
    }

    #[tokio::test]
    async fn a_gated_op_that_reaches_the_actor_is_refused_not_run() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.submit(Op::Retry).await;
        let seen = h
            .until(|kind| matches!(kind, EventKind::Error { message } if message.contains("does not support retry")))
            .await;
        assert!(!seen.is_empty());
    }

    #[tokio::test]
    async fn reopening_resumes_the_stored_external_thread_and_rebuilds_turns() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let first = {
            let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
            h.input("remember", InputDelivery::FollowUp).await;
            h.until(started).await;
            h.backend
                .send(BackendEvent::ItemCompleted(BackendItem::root(
                    KnownItem::AssistantMessage {
                        id: ItemId("a".into()),
                        text: "answer".into(),
                    },
                )))
                .await
                .unwrap();
            h.backend.send(completed()).await.unwrap();
            h.until(is_turn_completed).await;
            h.shutdown.cancel();
            let _ = h.task.await;
            let path = std::fs::read_dir(h._home.path().join("home/sessions"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let file = std::fs::read_dir(path)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let copy = home.path().join("kept.jsonl");
            std::fs::copy(&file, &copy).unwrap();
            copy
        };
        let store = SessionStore::open_read_only(&first, &CancellationToken::new()).unwrap();
        assert_eq!(store.header().runtime.as_deref(), Some("mock"));
        assert_eq!(history::external_id(&store).as_deref(), Some("ext-1"));
        let turns = history::turns(&store);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
    }

    #[tokio::test]
    async fn live_and_reopened_turns_preserve_failed_errors_interrupted_and_derived_status() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;

        h.input("fail backend", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                error: Some("backend 503".into()),
                failure: None,
            })
            .await
            .unwrap();
        let seen = h.until(is_turn_completed).await;
        assert!(
            seen.iter()
                .any(|e| matches!(e, EventKind::Error { message } if message == "backend 503"))
        );
        let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(
            (turn.status, turn.error.as_deref()),
            (TurnStatus::Failed, Some("backend 503"))
        );

        h.starts
            .lock()
            .unwrap()
            .push_back(Err("start_turn rejected".into()));
        h.input("fail start", InputDelivery::FollowUp).await;
        let seen = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(
            (turn.status, turn.error.as_deref()),
            (TurnStatus::Failed, Some("start_turn rejected"))
        );

        h.input("interrupt me", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                error: Some("ignored non-failure error".into()),
                failure: None,
            })
            .await
            .unwrap();
        let seen = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(
            (turn.status, turn.error.as_deref()),
            (TurnStatus::Interrupted, None)
        );

        h.backend
            .send(BackendEvent::ItemCompleted(BackendItem::root(
                KnownItem::AssistantMessage {
                    id: ItemId("late".into()),
                    text: "derived text".into(),
                },
            )))
            .await
            .unwrap();
        h.until(started).await;
        h.backend.send(BackendEvent::Idle).await.unwrap();
        let seen = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(
            (turn.status, turn.error.as_deref()),
            (TurnStatus::Completed, None)
        );

        let path = h.path.clone();
        h.shutdown.cancel();
        let _ = h.task.await;

        let store = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
        let summary: Vec<_> = history::turns(&store)
            .into_iter()
            .map(|t| (t.status, t.error))
            .collect();
        assert_eq!(
            summary,
            vec![
                (TurnStatus::Failed, Some("backend 503".into())),
                (TurnStatus::Failed, Some("start_turn rejected".into())),
                (TurnStatus::Interrupted, None),
                (TurnStatus::Completed, None),
            ]
        );
    }

    #[tokio::test]
    async fn reopened_legacy_session_tracks_new_turns_without_reclassifying_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut store = SessionStore::create_for_runtime(
            &home,
            &cwd,
            Some("mock"),
            false,
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        store
            .append(
                EntryKind::Custom {
                    kind: history::THREAD_ENTRY.into(),
                    data: serde_json::json!({ "id": "ext-legacy" }),
                },
                &CancellationToken::new(),
            )
            .unwrap();
        store
            .append(
                history::sample_user("old turn", InputDelivery::FollowUp),
                &CancellationToken::new(),
            )
            .unwrap();
        let path = store.path().to_path_buf();
        drop(store);

        let (backend, rx) = mpsc::channel(64);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "mock",
            RuntimeCapabilities::minimal(),
            Box::new(Mock {
                calls,
                events: Some(rx),
                steer: Steered::Accepted,
                starts: Arc::default(),
            }),
            SessionConfig::new(home, Open::Path(path.clone())),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let mut h = Harness {
            _home: dir,
            thread_id: ThreadId(opened.id),
            path: opened.path,
            submissions: opened.handle.submissions,
            events: opened.handle.events,
            state: opened.handle.state,
            inbox: opened.handle.inbox,
            backend,
            calls: Arc::new(Mutex::new(Vec::new())),
            starts: Arc::default(),
            task: opened.handle.task,
            shutdown,
            next: 0,
        };
        let initial = h
            .until(|kind| matches!(kind, EventKind::ThreadStarted { .. }))
            .await;
        let EventKind::ThreadStarted { thread, .. } = initial.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(thread.turns.len(), 1);
        assert_eq!(thread.turns[0].status, TurnStatus::Completed);

        h.input("new turn", InputDelivery::FollowUp).await;
        h.until(started).await;
        let crashed_copy = h._home.path().join("crashed.jsonl");
        std::fs::copy(&path, &crashed_copy).unwrap();
        let crashed_store =
            SessionStore::open_read_only(&crashed_copy, &CancellationToken::new()).unwrap();
        assert_eq!(
            history::turns(&crashed_store)
                .into_iter()
                .map(|t| t.status)
                .collect::<Vec<_>>(),
            vec![TurnStatus::Completed, TurnStatus::Interrupted]
        );

        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        h.shutdown.cancel();
        let _ = h.task.await;
        let completed_store =
            SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
        assert_eq!(
            history::turns(&completed_store)
                .into_iter()
                .map(|t| t.status)
                .collect::<Vec<_>>(),
            vec![TurnStatus::Completed, TurnStatus::Completed]
        );
    }

    #[tokio::test]
    async fn reopening_replays_per_turn_token_usage_after_thread_started() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        let u1 = TokenUsage {
            input: 100,
            output: 20,
            cache_read: 10,
            ..Default::default()
        };
        let u2 = TokenUsage {
            input: 150,
            output: 30,
            cache_read: 40,
            ..Default::default()
        };
        let u3 = TokenUsage {
            input: 200,
            output: 50,
            cache_read: 60,
            ..Default::default()
        };

        h.input("turn one", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend.send(BackendEvent::Usage(u1)).await.unwrap();
        h.backend.send(BackendEvent::Usage(u2)).await.unwrap();
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;

        h.input("turn two", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend.send(BackendEvent::Usage(u3)).await.unwrap();
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;

        let path = h.path.clone();
        let home = h._home.path().join("home");
        h.shutdown.cancel();
        let _ = h.task.await;

        let (_backend_tx, rx) = mpsc::channel(64);
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "mock",
            RuntimeCapabilities::minimal(),
            Box::new(Mock {
                calls: Arc::new(Mutex::new(Vec::new())),
                events: Some(rx),
                steer: Steered::Accepted,
                starts: Arc::default(),
            }),
            SessionConfig::new(home, Open::Path(path)),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let mut events = opened.handle.events;
        let mut startup = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .event;
            let done = matches!(ev, EventKind::RetryAvailable { .. });
            startup.push(ev);
            if done {
                break;
            }
        }
        let EventKind::ThreadStarted { thread, .. } = &startup[0] else {
            panic!("expected ThreadStarted first: {startup:?}");
        };
        assert_eq!(thread.turns.len(), 2);
        let session_idx = startup
            .iter()
            .position(|e| matches!(e, EventKind::SessionUpdated { .. }))
            .expect("missing SessionUpdated");
        let replayed: Vec<_> = startup[..session_idx]
            .iter()
            .filter_map(|e| match e {
                EventKind::TokenUsageUpdated {
                    turn_id,
                    last,
                    total,
                    turn_total,
                } => Some((turn_id.clone(), *last, *total, *turn_total)),
                _ => None,
            })
            .collect();
        assert_eq!(
            replayed,
            vec![
                (
                    thread.turns[0].id.clone(),
                    u2,
                    TokenUsage {
                        input: 250,
                        output: 50,
                        cache_read: 50,
                        ..Default::default()
                    },
                    Some(TokenUsage {
                        input: 250,
                        output: 50,
                        cache_read: 50,
                        ..Default::default()
                    }),
                ),
                (
                    thread.turns[1].id.clone(),
                    u3,
                    TokenUsage {
                        input: 450,
                        output: 100,
                        cache_read: 110,
                        ..Default::default()
                    },
                    Some(u3),
                ),
            ]
        );
        shutdown.cancel();
        let _ = opened.handle.task.await;
    }

    #[tokio::test]
    async fn permission_mode_persists_restores_and_emits_effective_default_on_startup() {
        struct ModeMock {
            started_modes: Arc<Mutex<Vec<Option<String>>>>,
            events: Option<mpsc::Receiver<BackendEvent>>,
        }

        #[async_trait]
        impl Backend for ModeMock {
            async fn start(
                &mut self,
                params: StartParams,
            ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
                self.started_modes.lock().unwrap().push(params.mode);
                let external_id = params.resume.clone().unwrap_or_else(|| "ext-mode".into());
                Ok((
                    Started {
                        external_id,
                        resumed: params.resume.is_some(),
                        model: options::model_without_options("mock", "m", 0),
                        runtime_options: RuntimeOptions::default(),
                        held_project_settings: None,
                    },
                    self.events.take().unwrap(),
                ))
            }
            async fn start_turn(&mut self, _: &[InputContent]) -> Result<TurnStart, String> {
                Ok(TurnStart::Started)
            }
            async fn steer(&mut self, _: &[InputContent]) -> Result<Steered, String> {
                Ok(Steered::Accepted)
            }
            async fn interrupt(&mut self) -> Result<(), String> {
                Ok(())
            }
            async fn answer_approval(
                &mut self,
                _: &str,
                _: ApprovalDecision,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn run_command(
                &mut self,
                name: &str,
                arguments: &str,
            ) -> Result<CommandAction, String> {
                assert_eq!(name, tiechui_protocol::PERMISSIONS_COMMAND);
                Ok(CommandAction::PermissionMode(arguments.trim().to_owned()))
            }
            async fn shutdown(&mut self) {}
        }

        async fn collect_startup_mode(events: &mut broadcast::Receiver<Event>) -> Option<String> {
            let mut mode = None;
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .event;
                if let EventKind::Extension { name, data } = &ev
                    && name == PERMISSION_MODE_EVENT
                {
                    mode = data.as_str().map(str::to_owned);
                }
                if matches!(ev, EventKind::RetryAvailable { .. }) {
                    return mode;
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let caps = RuntimeCapabilities {
            permissions: true,
            ..RuntimeCapabilities::minimal()
        };
        let started_modes = Arc::new(Mutex::new(Vec::new()));

        let (_tx1, rx1) = mpsc::channel(16);
        let shutdown1 = CancellationToken::new();
        let mut opened1 = open_session(
            "mock",
            caps,
            Box::new(ModeMock {
                started_modes: started_modes.clone(),
                events: Some(rx1),
            }),
            SessionConfig::new(
                home.clone(),
                Open::New {
                    cwd: cwd.clone(),
                    inline_visuals: false,
                    origin: None,
                },
            ),
            shutdown1.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            collect_startup_mode(&mut opened1.handle.events)
                .await
                .as_deref(),
            Some("rules")
        );
        let legacy_path = opened1.path.clone();
        shutdown1.cancel();
        let _ = opened1.handle.task.await;
        let legacy_store =
            SessionStore::open_read_only(&legacy_path, &CancellationToken::new()).unwrap();
        assert_eq!(tiechui_session::stored_permission_mode(&legacy_store), None);

        let (_tx2, rx2) = mpsc::channel(16);
        let shutdown2 = CancellationToken::new();
        let mut config2 = SessionConfig::new(home.clone(), Open::Path(legacy_path.clone()));
        config2.mode = None;
        let mut opened2 = open_session(
            "mock",
            caps,
            Box::new(ModeMock {
                started_modes: started_modes.clone(),
                events: Some(rx2),
            }),
            config2,
            shutdown2.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            collect_startup_mode(&mut opened2.handle.events)
                .await
                .as_deref(),
            Some("rules")
        );
        opened2
            .handle
            .submissions
            .send(Box::new(Submission {
                id: SubmissionId("s-perm".into()),
                thread_id: ThreadId(opened2.id.clone()),
                epoch: SessionEpoch(0),
                op: Op::RunCommand {
                    name: tiechui_protocol::PERMISSIONS_COMMAND.into(),
                    arguments: "auto".into(),
                },
            }))
            .await
            .unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), opened2.handle.events.recv())
                .await
                .unwrap()
                .unwrap()
                .event;
            if matches!(ev, EventKind::Extension { ref name, ref data } if name == PERMISSION_MODE_EVENT && data == "auto")
            {
                break;
            }
        }
        shutdown2.cancel();
        let _ = opened2.handle.task.await;

        let (_tx3, rx3) = mpsc::channel(16);
        let shutdown3 = CancellationToken::new();
        let mut opened3 = open_session(
            "mock",
            caps,
            Box::new(ModeMock {
                started_modes: started_modes.clone(),
                events: Some(rx3),
            }),
            SessionConfig::new(home.clone(), Open::Path(legacy_path.clone())),
            shutdown3.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            collect_startup_mode(&mut opened3.handle.events)
                .await
                .as_deref(),
            Some("auto")
        );
        shutdown3.cancel();
        let _ = opened3.handle.task.await;

        let (_tx4, rx4) = mpsc::channel(16);
        let shutdown4 = CancellationToken::new();
        let mut config4 = SessionConfig::new(
            home.clone(),
            Open::New {
                cwd,
                inline_visuals: false,
                origin: None,
            },
        );
        config4.mode = Some("yolo".into());
        let mut opened4 = open_session(
            "mock",
            caps,
            Box::new(ModeMock {
                started_modes: started_modes.clone(),
                events: Some(rx4),
            }),
            config4,
            shutdown4.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            collect_startup_mode(&mut opened4.handle.events)
                .await
                .as_deref(),
            Some("yolo")
        );
        let yolo_path = opened4.path.clone();
        shutdown4.cancel();
        let _ = opened4.handle.task.await;

        let (_tx5, rx5) = mpsc::channel(16);
        let shutdown5 = CancellationToken::new();
        let mut opened5 = open_session(
            "mock",
            caps,
            Box::new(ModeMock {
                started_modes: started_modes.clone(),
                events: Some(rx5),
            }),
            SessionConfig::new(home, Open::Path(yolo_path)),
            shutdown5.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            collect_startup_mode(&mut opened5.handle.events)
                .await
                .as_deref(),
            Some("yolo")
        );
        shutdown5.cancel();
        let _ = opened5.handle.task.await;

        assert_eq!(
            *started_modes.lock().unwrap(),
            vec![
                None,
                None,
                Some("auto".into()),
                Some("yolo".into()),
                Some("yolo".into()),
            ]
        );
    }

    #[tokio::test]
    async fn external_session_state_recovers_approval_and_completion_after_broadcast_lag() {
        let mut h = harness(
            Steered::Rejected("not supported".into()),
            RuntimeCapabilities::minimal(),
            Duration::from_secs(5),
        )
        .await;
        let state = h.state.clone();
        let mut lagged_rx = h.events.resubscribe();

        h.submit(Op::UserInput {
            content: vec![InputContent::Text { text: "go".into() }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        })
        .await;
        h.backend
            .send(BackendEvent::ItemStarted(BackendItem::root(
                KnownItem::AssistantMessage {
                    id: ItemId("a1".into()),
                    text: String::new(),
                },
            )))
            .await
            .unwrap();
        for _ in 0..(EVENT_CAPACITY + 128) {
            h.backend
                .send(BackendEvent::ItemDelta {
                    item_id: ItemId("a1".into()),
                    delta: ".".into(),
                })
                .await
                .unwrap();
        }
        h.backend
            .send(BackendEvent::Approval {
                id: "ext-appr-1".into(),
                request: ApprovalRequest::Information {
                    title: "confirm".into(),
                    text: "continue".into(),
                },
            })
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (proj, _) = state.resync();
            if proj.snapshot().iter().any(|ev| {
                matches!(
                    &ev.event,
                    EventKind::ApprovalRequested { approval_id, .. } if approval_id.0 == "ext-appr-1"
                )
            }) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for external approval in authoritative state"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(matches!(
            lagged_rx.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));

        let (rebuilt, next_rx) = state.resync();
        let mut live_rx = next_rx.expect("external session should still be open");
        assert!(rebuilt.snapshot().iter().any(|ev| matches!(
            &ev.event,
            EventKind::ApprovalRequested { approval_id, .. } if approval_id.0 == "ext-appr-1"
        )));

        h.submit(Op::ApprovalResponse {
            approval_id: ApprovalId("ext-appr-1".into()),
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Completed,
                error: None,
                failure: None,
            })
            .await
            .unwrap();

        let mut saw_completed = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), live_rx.recv()).await {
            if matches!(
                ev.event,
                EventKind::TurnCompleted {
                    turn: Turn {
                        status: TurnStatus::Completed,
                        ..
                    }
                }
            ) {
                saw_completed = true;
                break;
            }
        }
        assert!(saw_completed);
        let (final_proj, _) = state.resync();
        assert!(final_proj.snapshot().iter().any(|ev| matches!(
            &ev.event,
            EventKind::ThreadStarted { thread, .. } if thread.turns.len() == 1
        )));

        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[tokio::test]
    async fn async_pending_steer_allows_concurrent_approval_and_rejected_steer_runs_in_order() {
        let mut h = harness(Steered::Pending(42), RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;

        let steered = h.input("second", InputDelivery::Steer).await;
        let follow = h.input("third", InputDelivery::FollowUp).await;
        h.until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1))
            .await;

        h.backend
            .send(BackendEvent::Approval {
                id: "ap-pending".into(),
                request: ApprovalRequest::Information {
                    title: "ok".into(),
                    text: "allow".into(),
                },
            })
            .await
            .unwrap();
        h.until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
            .await;
        h.submit(Op::ApprovalResponse {
            approval_id: ApprovalId("ap-pending".into()),
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
        h.until(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
            .await;

        h.backend
            .send(BackendEvent::SteerResolved {
                id: 42,
                outcome: SteerOutcome::Rejected("busy".into()),
            })
            .await
            .unwrap();
        let queued = h
            .until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 2))
            .await;
        let EventKind::QueueUpdated { follow_up, .. } = queued.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(follow_up[0].submission_id, steered);
        assert_eq!(follow_up[1].submission_id, follow);

        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        h.until(started).await;
        assert_eq!(
            h.calls_len(4).await,
            [
                "turn first",
                "steer second",
                "answer ap-pending",
                "turn second"
            ]
        );
    }

    #[tokio::test]
    async fn async_pending_steer_accepted_joins_turn_and_retract_cancels_pending_steer() {
        let mut h = harness(Steered::Pending(7), RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;

        h.input("joined", InputDelivery::Steer).await;
        h.backend
            .send(BackendEvent::SteerResolved {
                id: 7,
                outcome: SteerOutcome::Accepted,
            })
            .await
            .unwrap();
        let seen = h
            .until(|kind| matches!(kind, EventKind::ItemCompleted { item: Item::Known(KnownItem::UserMessage { content, .. }), .. } if text(content) == "joined"))
            .await;
        assert!(
            !seen
                .iter()
                .any(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        );

        let retracted = h.input("drop me", InputDelivery::Steer).await;
        let queued = h
            .until(|kind| {
                matches!(kind, EventKind::QueueUpdated { steering, .. }
            if steering.iter().any(|input| input.submission_id == retracted))
            })
            .await;
        let EventKind::QueueUpdated { steering, .. } = queued.last().unwrap() else {
            unreachable!()
        };
        h.submit(Op::Retract {
            message_ids: vec![steering[0].message_id.clone()],
        })
        .await;
        let seen = h
            .until(|kind| matches!(kind, EventKind::InputRetracted { .. }))
            .await;
        assert!(seen.iter().any(|kind| matches!(
            kind,
            EventKind::InputRetracted { inputs } if inputs.len() == 1 && inputs[0].submission_id == retracted
        )));

        h.backend
            .send(BackendEvent::SteerResolved {
                id: 7,
                outcome: SteerOutcome::Rejected("late".into()),
            })
            .await
            .unwrap();
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        assert_eq!(h.calls(), ["turn first", "steer joined", "steer drop me"]);
    }

    #[tokio::test]
    async fn async_turn_start_failure_fails_open_root_turn_and_ignores_late_failure() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.starts
            .lock()
            .unwrap()
            .push_back(Ok(TurnStart::Pending(1)));
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.input("second", InputDelivery::FollowUp).await;
        h.until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1))
            .await;

        h.backend
            .send(BackendEvent::TurnStartFailed {
                id: 1,
                error: "start failed".into(),
                rejected: false,
            })
            .await
            .unwrap();
        let failed = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = failed.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(turn.status, TurnStatus::Failed);
        assert_eq!(turn.error.as_deref(), Some("start failed"));
        assert!(failed.iter().any(|kind| matches!(
            kind,
            EventKind::QueueUpdated {
                paused: true,
                pause_reason: Some(tiechui_protocol::QueuePauseReason::TurnFailed),
                follow_up,
                ..
            } if follow_up.len() == 1
        )));
        h.submit(Op::SetQueuePaused { paused: false }).await;
        h.until(started).await;
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;

        h.backend
            .send(BackendEvent::TurnStartFailed {
                id: 1,
                error: "stale".into(),
                rejected: false,
            })
            .await
            .unwrap();
        h.input("third", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend.send(completed()).await.unwrap();
        let clean = h.until(is_turn_completed).await;
        assert!(
            !clean
                .iter()
                .any(|kind| matches!(kind, EventKind::Error { .. })),
            "stale start failure must not emit error: {clean:?}"
        );
    }

    struct DelayedSnapshotRig {
        _root: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
        calls: Arc<Mutex<Vec<String>>>,
        backend_tx: mpsc::Sender<BackendEvent>,
        opened: Opened,
        shutdown: CancellationToken,
    }

    async fn open_delayed_snapshot_rig(delay_ms: u64, init_git: bool) -> DelayedSnapshotRig {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        if init_git {
            for args in [
                &["init", "-q"][..],
                &["config", "user.name", "Tiechui"][..],
                &["config", "user.email", "tiechui@example.com"][..],
            ] {
                assert!(
                    std::process::Command::new("git")
                        .current_dir(&cwd)
                        .args(args)
                        .status()
                        .unwrap()
                        .success()
                );
            }
            std::fs::write(cwd.join("file.txt"), "v0\n").unwrap();
            for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
                assert!(
                    std::process::Command::new("git")
                        .current_dir(&cwd)
                        .args(args)
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (backend_tx, backend_rx) = mpsc::channel(32);
        let mock = Mock {
            calls: calls.clone(),
            events: Some(backend_rx),
            steer: Steered::Accepted,
            starts: Arc::default(),
        };
        let shutdown = CancellationToken::new();
        let mut config = SessionConfig::new(
            home.clone(),
            Open::New {
                cwd: cwd.clone(),
                inline_visuals: false,
                origin: None,
            },
        );
        config.end_snapshot_delay = Some(Duration::from_millis(delay_ms));
        let mut opened = open_session(
            "mock",
            RuntimeCapabilities::minimal(),
            Box::new(mock),
            config,
            shutdown.clone(),
        )
        .await
        .unwrap();
        recv_matching(&mut opened.handle.events, |k| {
            matches!(k, EventKind::ThreadStarted { .. })
        })
        .await;
        DelayedSnapshotRig {
            _root: root,
            home,
            cwd,
            calls,
            backend_tx,
            opened,
            shutdown,
        }
    }

    async fn recv_matching(
        events: &mut broadcast::Receiver<Event>,
        pred: impl Fn(&EventKind) -> bool,
    ) -> EventKind {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            if pred(&ev.event) {
                return ev.event;
            }
        }
    }

    async fn send_rig_follow_up(
        submissions: &mpsc::Sender<Box<Submission>>,
        thread_id: &str,
        sub_id: &str,
        text: &str,
    ) {
        submissions
            .send(Box::new(Submission {
                id: SubmissionId(sub_id.into()),
                thread_id: ThreadId(thread_id.into()),
                epoch: SessionEpoch(0),
                op: Op::UserInput {
                    content: vec![InputContent::Text { text: text.into() }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn end_of_turn_snapshot_runs_async_without_delaying_turn_completed_and_serializes_next_turn()
     {
        use tiechui_module_rewind::store::{SnapshotRecord, Store as RewindStore};

        let mut rig = open_delayed_snapshot_rig(500, true).await;
        let id = rig.opened.id.clone();
        send_rig_follow_up(&rig.opened.handle.submissions, &id, "s1", "t1").await;
        let EventKind::TurnStarted { turn: t1 } =
            recv_matching(&mut rig.opened.handle.events, started).await
        else {
            unreachable!();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while rig.calls.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("start_turn not called after start snapshot");
        std::fs::write(rig.cwd.join("file.txt"), "v1\n").unwrap();

        let sent_complete = std::time::Instant::now();
        rig.backend_tx.send(completed()).await.unwrap();
        recv_matching(&mut rig.opened.handle.events, is_turn_completed).await;
        let completed_latency = sent_complete.elapsed();
        assert!(
            completed_latency < Duration::from_millis(50),
            "TurnCompleted waited on end snapshot: {completed_latency:?}"
        );

        let after_completed = std::time::Instant::now();
        send_rig_follow_up(&rig.opened.handle.submissions, &id, "s2", "t2").await;

        let waiter = rig.opened.end_snapshots.clone();
        let events = &mut rig.opened.handle.events;
        let ((), (_, t2_started_elapsed)) = tokio::join!(
            async {
                waiter.wait().await;
            },
            async {
                let ev = recv_matching(events, started).await;
                (ev, after_completed.elapsed())
            }
        );
        assert!(
            t2_started_elapsed >= Duration::from_millis(400),
            "next turn started before end snapshot finished: {t2_started_elapsed:?}"
        );

        let rewind = RewindStore::new(&rig.home.join("state/rewind"), &rig.cwd, &id).unwrap();
        let end_snap = rewind
            .snapshot(&tiechui_module_rewind::end_anchor(&t1.id.0))
            .unwrap();
        assert!(
            matches!(end_snap, Some(SnapshotRecord::Ready { .. })),
            "expected ready end snapshot: {end_snap:?}"
        );

        rig.shutdown.cancel();
        let _ = rig.opened.handle.task.await;
    }

    #[test]
    fn turn_log_complete_item_keeps_snapshot_and_events_in_lockstep() {
        let (bus, mut rx, _state) = EventBus::new(32);
        let mut log = turn_state::TurnLog::new(ThreadId("t1".into()), SessionEpoch(1), bus);

        let orphan = Item::Known(KnownItem::AssistantMessage {
            id: ItemId("orphan".into()),
            text: "ignored".into(),
        });
        log.complete_item(orphan);
        assert!(rx.try_recv().is_err());

        log.start_turn(
            TurnId("turn-1".into()),
            turn_state::TurnKind::Root { retry: false },
            ModelRef {
                provider: "mock".into(),
                model: ModelId("m".into()),
            },
            RuntimeOptions::default(),
        );
        let first = Item::Known(KnownItem::AssistantMessage {
            id: ItemId("m1".into()),
            text: "draft".into(),
        });
        let updated = Item::Known(KnownItem::AssistantMessage {
            id: ItemId("m1".into()),
            text: "final".into(),
        });
        let second = Item::Known(KnownItem::AssistantMessage {
            id: ItemId("m2".into()),
            text: "second".into(),
        });
        log.complete_item(first);
        log.complete_item(updated.clone());
        log.complete_item(second.clone());

        let closing = log.begin_close(TurnStatus::Completed, None).unwrap();
        log.finish_close(closing);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev.event);
        }
        let completed_items: Vec<Item> = events
            .iter()
            .filter_map(|ev| match ev {
                EventKind::ItemCompleted { item, .. } => Some(item.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(completed_items.len(), 3);
        let EventKind::TurnCompleted { turn } = events.last().unwrap() else {
            panic!("expected TurnCompleted last: {events:?}");
        };
        assert_eq!(turn.items, vec![updated, second]);
    }

    #[tokio::test]
    async fn a_late_accepted_steer_is_delivered_once_before_the_next_queued_input() {
        let mut h = harness(Steered::Pending(77), RuntimeCapabilities::minimal(), WINDOW).await;
        h.input("first", InputDelivery::FollowUp).await;
        h.until(started).await;

        h.input("second", InputDelivery::Steer).await;
        let follow = h.input("third", InputDelivery::FollowUp).await;
        let pending = h
            .until(|kind| {
                matches!(
                    kind,
                    EventKind::QueueUpdated { steering, follow_up, .. }
                        if steering.len() == 1 && follow_up.len() == 1
                )
            })
            .await;
        let EventKind::QueueUpdated { steering, .. } = pending.last().unwrap() else {
            unreachable!()
        };
        let id = &steering[0].message_id;
        h.backend.send(completed()).await.unwrap();
        assert_eq!(h.calls(), ["turn first", "steer second"]);

        h.backend
            .send(BackendEvent::SteerResolved {
                id: 77,
                outcome: SteerOutcome::Accepted,
            })
            .await
            .unwrap();
        let seen = h.until(started).await;
        assert!(
            seen.iter()
                .any(|kind| matches!(kind, EventKind::TurnCompleted { turn }
                    if turn.items.iter().any(|item| matches!(item, Item::Known(
                        KnownItem::UserMessage { message_id: Some(message_id), .. }
                    ) if message_id == id))
                )),
            "accepted steering input missing from the completed turn: {seen:?}"
        );
        assert!(seen.iter().any(|kind| matches!(
            kind,
            EventKind::QueueUpdated { steering, follow_up, .. }
                if steering.is_empty() && follow_up.len() == 1 && follow_up[0].submission_id == follow
        )));
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;

        assert_eq!(h.calls(), ["turn first", "steer second", "turn third"]);
    }

    #[tokio::test]
    async fn delayed_end_snapshot_keeps_drive_loop_responsive_to_retract_and_busy() {
        let mut rig = open_delayed_snapshot_rig(600, false).await;
        let id = rig.opened.id.clone();
        send_rig_follow_up(&rig.opened.handle.submissions, &id, "s1", "t1").await;
        recv_matching(&mut rig.opened.handle.events, started).await;
        rig.backend_tx.send(completed()).await.unwrap();
        recv_matching(&mut rig.opened.handle.events, is_turn_completed).await;

        let retract_started = std::time::Instant::now();
        send_rig_follow_up(&rig.opened.handle.submissions, &id, "s2", "t2").await;
        let queued = recv_matching(
            &mut rig.opened.handle.events,
            |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1),
        )
        .await;
        let EventKind::QueueUpdated { follow_up, .. } = queued else {
            unreachable!()
        };
        let (proj, _) = rig.opened.handle.state.resync();
        assert!(
            proj.busy(),
            "session must report busy while queued turn awaits end snapshot"
        );

        rig.opened
            .handle
            .submissions
            .send(Box::new(Submission {
                id: SubmissionId("s3".into()),
                thread_id: ThreadId(id),
                epoch: SessionEpoch(0),
                op: Op::Retract {
                    message_ids: vec![follow_up[0].message_id.clone()],
                },
            }))
            .await
            .unwrap();
        recv_matching(
            &mut rig.opened.handle.events,
            |k| matches!(k, EventKind::InputRetracted { inputs } if inputs.len() == 1),
        )
        .await;
        assert!(
            retract_started.elapsed() < Duration::from_millis(250),
            "retract blocked on end snapshot: {:?}",
            retract_started.elapsed()
        );
        rig.opened.end_snapshots.wait().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*rig.calls.lock().unwrap(), ["turn t1"]);

        rig.shutdown.cancel();
        let _ = rig.opened.handle.task.await;
    }

    #[tokio::test]
    async fn a_model_change_after_send_now_cannot_retarget_the_starting_message() {
        let caps = RuntimeCapabilities {
            model: true,
            ..RuntimeCapabilities::minimal()
        };
        let mut h = harness(Steered::Accepted, caps, WINDOW).await;
        h.submit(Op::SetQueuePaused { paused: true }).await;
        h.input("selected", InputDelivery::FollowUp).await;
        let events = h
            .until(|kind| {
                matches!(kind,
            EventKind::QueueUpdated { follow_up, paused: true, .. } if follow_up.len() == 1)
            })
            .await;
        let EventKind::QueueUpdated { follow_up, .. } = events.last().unwrap() else {
            unreachable!()
        };
        h.submit(Op::SendQueuedNow {
            message_id: follow_up[0].message_id.clone(),
        })
        .await;
        h.submit(Op::SetModel {
            provider: "mock".into(),
            model: "m2".into(),
        })
        .await;
        let events = h
            .until(|event| {
                matches!(event,
            EventKind::SessionUpdated { model, .. } if model.id == "m2")
            })
            .await;
        assert!(
            events.iter().any(|event| matches!(event,
                EventKind::TurnStarted { turn } if turn.model.as_deref() == Some("m")
            )),
            "queued input must start with its captured model: {events:?}"
        );
        assert_eq!(h.calls(), ["turn selected", "set_model m2"]);
    }

    #[tokio::test]
    async fn external_session_preserves_turn_model_across_mid_turn_switch_failure_and_reopen() {
        let caps = RuntimeCapabilities {
            model: true,
            ..RuntimeCapabilities::minimal()
        };
        let mut h = harness(Steered::Accepted, caps, WINDOW).await;

        h.input("first", InputDelivery::FollowUp).await;
        let started_1 = h.until(started).await;
        let EventKind::TurnStarted { turn: t1_start } = started_1.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(t1_start.model.as_deref(), Some("m"));

        h.submit(Op::SetModel {
            provider: "mock".into(),
            model: "mock/m2".into(),
        })
        .await;
        h.until(|kind| matches!(kind, EventKind::SessionUpdated { model, .. } if model.id == "m2"))
            .await;

        h.backend
            .send(BackendEvent::ItemCompleted(BackendItem::root(
                KnownItem::AssistantMessage {
                    id: ItemId("a1".into()),
                    text: "reply one".into(),
                },
            )))
            .await
            .unwrap();
        h.backend.send(completed()).await.unwrap();
        let done_1 = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn: t1_done } = done_1.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(t1_done.model.as_deref(), Some("m"));

        h.input("second", InputDelivery::FollowUp).await;
        let started_2 = h.until(started).await;
        let EventKind::TurnStarted { turn: t2_start } = started_2.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(t2_start.model.as_deref(), Some("m2"));
        h.backend
            .send(BackendEvent::ItemCompleted(BackendItem::root(
                KnownItem::AssistantMessage {
                    id: ItemId("a2".into()),
                    text: "reply two".into(),
                },
            )))
            .await
            .unwrap();
        h.backend.send(completed()).await.unwrap();
        let done_2 = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn: t2_done } = done_2.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(t2_done.model.as_deref(), Some("m2"));

        h.input("third", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                error: Some("backend error".into()),
                failure: None,
            })
            .await
            .unwrap();
        let done_3 = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn: t3_done } = done_3.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(t3_done.model.as_deref(), Some("m2"));

        let path = h.path.clone();
        let home = h._home.path().join("home");
        h.shutdown.cancel();
        let _ = h.task.await;

        let (_tx, rx) = mpsc::channel(64);
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "mock",
            caps,
            Box::new(Mock {
                calls: Arc::new(Mutex::new(Vec::new())),
                events: Some(rx),
                steer: Steered::Accepted,
                starts: Arc::default(),
            }),
            SessionConfig::new(home, Open::Path(path)),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let mut events = opened.handle.events;
        let first_event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        let EventKind::ThreadStarted { thread, .. } = first_event.event else {
            panic!("expected ThreadStarted: {first_event:?}");
        };
        let models: Vec<Option<&str>> = thread.turns.iter().map(|t| t.model.as_deref()).collect();
        assert_eq!(models, vec![Some("m"), Some("m2"), Some("m2")]);
        shutdown.cancel();
        let _ = opened.handle.task.await;
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn fake_runtime_populates_turn_model_live_and_on_reopen() {
        use crate::registry::Driver;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = serde_json::json!({
            "turns": [
                { "steps": [{ "op": "text", "text": "from fake-model" }] },
                { "steps": [{ "op": "text", "text": "from fake-small" }] }
            ]
        });
        let caps = crate::fake::FakeDriver.capabilities();
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "fake",
            caps,
            crate::fake::backend_for_script(script.clone(), None),
            SessionConfig::new(
                home.clone(),
                Open::New {
                    cwd,
                    inline_visuals: false,
                    origin: None,
                },
            ),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let thread_id = ThreadId(opened.id.clone());
        let path = opened.path.clone();
        let submissions = opened.handle.submissions;
        let mut events = opened.handle.events;

        recv_matching(&mut events, |k| {
            matches!(k, EventKind::RetryAvailable { .. })
        })
        .await;

        send_rig_follow_up(&submissions, &thread_id.0, "s1", "hello 1").await;
        let EventKind::TurnStarted { turn: t1_start } = recv_matching(&mut events, started).await
        else {
            unreachable!()
        };
        assert_eq!(t1_start.model.as_deref(), Some("fake-model"));
        let EventKind::TurnCompleted { turn: t1_done } =
            recv_matching(&mut events, is_turn_completed).await
        else {
            unreachable!()
        };
        assert_eq!(t1_done.model.as_deref(), Some("fake-model"));

        submissions
            .send(Box::new(Submission {
                id: SubmissionId("set-model".into()),
                thread_id: thread_id.clone(),
                epoch: SessionEpoch(0),
                op: Op::SetModel {
                    provider: "fake".into(),
                    model: "fake/fake-small".into(),
                },
            }))
            .await
            .unwrap();
        recv_matching(
            &mut events,
            |k| matches!(k, EventKind::SessionUpdated { model, .. } if model.id == "fake-small"),
        )
        .await;

        send_rig_follow_up(&submissions, &thread_id.0, "s2", "hello 2").await;
        let EventKind::TurnStarted { turn: t2_start } = recv_matching(&mut events, started).await
        else {
            unreachable!()
        };
        assert_eq!(t2_start.model.as_deref(), Some("fake-small"));
        let EventKind::TurnCompleted { turn: t2_done } =
            recv_matching(&mut events, is_turn_completed).await
        else {
            unreachable!()
        };
        assert_eq!(t2_done.model.as_deref(), Some("fake-small"));

        shutdown.cancel();
        let _ = opened.handle.task.await;

        let reopen_shutdown = CancellationToken::new();
        let reopened = open_session(
            "fake",
            caps,
            crate::fake::backend_for_script(script, None),
            SessionConfig::new(home, Open::Path(path)),
            reopen_shutdown.clone(),
        )
        .await
        .unwrap();
        let mut reopened_events = reopened.handle.events;
        let EventKind::ThreadStarted { thread, .. } = recv_matching(&mut reopened_events, |k| {
            matches!(k, EventKind::ThreadStarted { .. })
        })
        .await
        else {
            unreachable!()
        };
        let models: Vec<Option<&str>> = thread.turns.iter().map(|t| t.model.as_deref()).collect();
        assert_eq!(models, vec![Some("fake-model"), Some("fake-small")]);

        reopen_shutdown.cancel();
        let _ = reopened.handle.task.await;
    }

    async fn request_info_approval(h: &mut Harness, id: &str) -> Vec<EventKind> {
        h.backend
            .send(BackendEvent::Approval {
                id: id.into(),
                request: ApprovalRequest::Information {
                    title: "confirm".into(),
                    text: "allow?".into(),
                },
            })
            .await
            .unwrap();
        h.until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
            .await
    }

    #[tokio::test]
    async fn approval_response_with_mismatched_turn_id_errors_without_settling() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        let active_turn = start_turn_id(&mut h, "go").await;
        let asked = request_info_approval(&mut h, "ap-mismatch").await;
        assert!(matches!(
            asked.last().unwrap(),
            EventKind::ApprovalRequested {
                turn_id: Some(turn_id),
                approval_id,
                ..
            } if turn_id == &active_turn && approval_id.0 == "ap-mismatch"
        ));

        h.submit(Op::ApprovalResponse {
            approval_id: ApprovalId("ap-mismatch".into()),
            turn_id: Some(TurnId("stale-turn".into())),
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
        let err = h
            .until(|kind| matches!(kind, EventKind::Error { message } if message.contains("ap-mismatch")))
            .await;
        assert!(matches!(
            err.last().unwrap(),
            EventKind::Error { message } if message.contains(&active_turn.0) && message.contains("stale-turn")
        ));
        assert!(
            !h.calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "answer ap-mismatch")
        );

        h.submit(Op::ApprovalResponse {
            approval_id: ApprovalId("ap-mismatch".into()),
            turn_id: Some(active_turn),
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
        h.until(|kind| matches!(kind, EventKind::ApprovalResolved { approval_id } if approval_id.0 == "ap-mismatch"))
            .await;
        assert_eq!(
            h.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| *call == "answer ap-mismatch")
                .count(),
            1
        );

        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[tokio::test]
    async fn stale_turn_interrupt_is_ignored_while_matching_turn_and_interrupt_idle_work() {
        let mut h = harness(
            Steered::Accepted,
            RuntimeCapabilities::minimal(),
            Duration::from_millis(80),
        )
        .await;
        let old_turn_id = start_turn_id(&mut h, "first").await;
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;

        start_turn_id(&mut h, "second").await;
        h.submit(Op::Interrupt {
            turn_id: old_turn_id,
        })
        .await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!h.calls().contains(&"interrupt".to_string()));
        h.backend.send(completed()).await.unwrap();
        let done_second = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn: second_turn } = done_second.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(second_turn.status, TurnStatus::Completed);

        start_turn_id(&mut h, "third").await;
        h.submit(Op::InterruptIdle).await;
        let done_third = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn: third_turn } = done_third.last().unwrap() else {
            unreachable!()
        };
        assert_eq!(third_turn.status, TurnStatus::Interrupted);
        assert_eq!(
            h.calls().iter().filter(|call| *call == "interrupt").count(),
            1
        );

        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[tokio::test]
    async fn approval_response_for_expired_or_unknown_with_turn_id_errors_while_none_is_idempotent()
    {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        let active_turn = start_turn_id(&mut h, "go").await;
        request_info_approval(&mut h, "ap-once").await;

        h.submit(Op::ApprovalResponse {
            approval_id: ApprovalId("ap-once".into()),
            turn_id: Some(active_turn.clone()),
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
        h.until(|kind| matches!(kind, EventKind::ApprovalResolved { approval_id } if approval_id.0 == "ap-once"))
            .await;

        for stale_id in ["ap-once", "ap-unknown"] {
            h.submit(Op::ApprovalResponse {
                approval_id: ApprovalId(stale_id.into()),
                turn_id: Some(active_turn.clone()),
                decision: ApprovalDecision::AllowOnce,
            })
            .await;
            let err = h
                .until(|kind| matches!(kind, EventKind::Error { message } if message.contains(stale_id)))
                .await;
            assert!(matches!(
                err.last().unwrap(),
                EventKind::Error { message } if message.contains("no longer pending") && message.contains(&active_turn.0)
            ));
        }

        h.submit(Op::ApprovalResponse {
            approval_id: ApprovalId("ap-unknown".into()),
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
        h.backend.send(completed()).await.unwrap();
        let done = h.until(is_turn_completed).await;
        assert!(
            !done
                .iter()
                .any(|kind| matches!(kind, EventKind::Error { .. }))
        );

        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[test]
    fn task_credential_env_hook_composes_multiple_hooks_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = SessionConfig::new(
            dir.path().to_path_buf(),
            Open::New {
                cwd: dir.path().to_path_buf(),
                inline_visuals: false,
                origin: None,
            },
        );
        config.push_env_hook(EnvHook::new(|id, _| {
            Ok(vec![(
                crate::backend::BOT_SESSION_FILE_ENV.into(),
                format!("/tmp/bot-session-{id}.json"),
            )])
        }));
        config.push_env_hook(EnvHook::new(|id, _| {
            Ok(vec![
                (
                    crate::backend::TASK_CREDENTIAL_ENV.into(),
                    format!("/tmp/task-session-{id}.json"),
                ),
                (crate::backend::TASK_CHUI_ENV.into(), "/usr/bin/chui".into()),
            ])
        }));
        let merged = resolve_start_env(config.env_hook.as_ref(), "sess-42", dir.path()).unwrap();
        assert_eq!(
            merged,
            vec![
                (
                    crate::backend::BOT_SESSION_FILE_ENV.into(),
                    "/tmp/bot-session-sess-42.json".into()
                ),
                (
                    crate::backend::TASK_CREDENTIAL_ENV.into(),
                    "/tmp/task-session-sess-42.json".into()
                ),
                (crate::backend::TASK_CHUI_ENV.into(), "/usr/bin/chui".into()),
            ]
        );
    }

    mod queue_hold_tests {
        use super::*;
        use tiechui_protocol::QueuePauseReason;

        fn latest_queue(
            state: &tiechui_core::SessionState,
        ) -> (
            Vec<QueuedInput>,
            Vec<QueuedInput>,
            bool,
            Option<QueuePauseReason>,
        ) {
            let (view, _) = state.resync();
            view.snapshot()
                .into_iter()
                .find_map(|event| match event.event {
                    EventKind::QueueUpdated {
                        steering,
                        follow_up,
                        paused,
                        pause_reason,
                    } => Some((steering, follow_up, paused, pause_reason)),
                    _ => None,
                })
                .expect("snapshot must contain queue_updated")
        }

        fn failed(error: &str) -> BackendEvent {
            BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                error: Some(error.into()),
                failure: None,
            }
        }

        async fn fail_root_with_queued(queued: &[&str]) -> (Harness, Vec<QueuedInput>) {
            let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
            h.input("start", InputDelivery::FollowUp).await;
            h.until(started).await;
            for body in queued {
                h.input(body, InputDelivery::FollowUp).await;
            }
            let expected = queued.len();
            let events = h
                .until(|k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == expected))
                .await;
            let EventKind::QueueUpdated { follow_up, .. } = events.last().unwrap() else {
                unreachable!()
            };
            let follow_up = follow_up.clone();
            h.backend.send(failed("backend 500")).await.unwrap();
            let done = h.until(is_turn_completed).await;
            assert!(matches!(
                done.last().unwrap(),
                EventKind::TurnCompleted {
                    turn: Turn {
                        status: TurnStatus::Failed,
                        ..
                    }
                }
            ));
            (h, follow_up)
        }

        fn texts(inputs: &[QueuedInput]) -> Vec<String> {
            inputs.iter().map(|input| text(&input.content)).collect()
        }

        fn stored_pause_updates(path: &std::path::Path) -> Vec<serde_json::Value> {
            let store = SessionStore::open(path, &CancellationToken::new()).unwrap();
            store
                .entries()
                .iter()
                .filter_map(|entry| match &entry.kind {
                    EntryKind::Custom { kind, data }
                        if kind == "queue.update"
                            && data["update"]["kind"] == "operation"
                            && data["update"]["op"]["kind"] == "set_queue_paused" =>
                    {
                        Some(data["update"].clone())
                    }
                    _ => None,
                })
                .collect()
        }

        #[tokio::test]
        async fn failed_turn_pauses_nonempty_queue_with_turn_failed_without_dequeuing() {
            let (h, queued) = fail_root_with_queued(&["A", "B"]).await;
            let (steering, follow_up, paused, reason) = latest_queue(&h.state);
            assert!(steering.is_empty());
            assert_eq!(follow_up, queued);
            assert!(paused);
            assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(h.calls(), ["turn start"]);
            h.shutdown.cancel();
            let _ = h.task.await;

            let mut empty =
                harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
            empty.input("start", InputDelivery::FollowUp).await;
            empty.until(started).await;
            empty.backend.send(failed("backend 500")).await.unwrap();
            empty.until(is_turn_completed).await;
            let (_, follow_up, paused, reason) = latest_queue(&empty.state);
            assert!(follow_up.is_empty());
            assert!(!paused);
            assert_eq!(reason, None);
            empty.shutdown.cancel();
            let _ = empty.task.await;
        }

        fn is_unpaused_empty(kind: &EventKind) -> bool {
            matches!(
                kind,
                EventKind::QueueUpdated {
                    steering,
                    follow_up,
                    paused: false,
                    pause_reason: None,
                } if steering.is_empty() && follow_up.is_empty()
            )
        }

        #[tokio::test]
        async fn interrupted_turn_does_not_pause_queue_and_dequeues_next() {
            let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
            h.input("start", InputDelivery::FollowUp).await;
            let started_events = h.until(started).await;
            let EventKind::TurnStarted { turn } = started_events.last().unwrap() else {
                unreachable!()
            };
            let turn_id = turn.id.clone();
            h.input("next", InputDelivery::FollowUp).await;
            h.until(
                |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1),
            )
            .await;
            h.submit(Op::Interrupt { turn_id }).await;
            h.backend
                .send(BackendEvent::TurnCompleted {
                    status: TurnStatus::Interrupted,
                    error: None,
                    failure: None,
                })
                .await
                .unwrap();
            h.until(is_turn_completed).await;
            h.until(started).await;
            h.backend.send(completed()).await.unwrap();
            h.until(is_turn_completed).await;
            assert_eq!(h.calls(), ["turn start", "interrupt", "turn next"]);
            let (_, follow_up, paused, reason) = latest_queue(&h.state);
            assert!(follow_up.is_empty());
            assert!(!paused);
            assert_eq!(reason, None);
            h.shutdown.cancel();
            let _ = h.task.await;
        }

        #[tokio::test]
        async fn user_pause_is_preserved_across_failure_and_empty_queue() {
            let mut u = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
            u.input("start", InputDelivery::FollowUp).await;
            u.until(started).await;
            u.submit(Op::SetQueuePaused { paused: true }).await;
            u.input("A", InputDelivery::FollowUp).await;
            u.until(
                |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1),
            )
            .await;
            u.backend.send(failed("backend 500")).await.unwrap();
            u.until(is_turn_completed).await;
            let (_, follow_up, paused, reason) = latest_queue(&u.state);
            assert!(paused);
            assert_eq!(reason, Some(QueuePauseReason::User));
            assert_eq!(texts(&follow_up), ["A"]);
            let a_id = follow_up[0].message_id.clone();

            u.input("B", InputDelivery::FollowUp).await;
            u.until(
                |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 2),
            )
            .await;
            let (_, both, _, _) = latest_queue(&u.state);
            assert_eq!(texts(&both), ["A", "B"]);
            assert_eq!(u.calls(), ["turn start"]);

            let b_id = both[1].message_id.clone();
            u.submit(Op::DeleteQueued { message_id: a_id }).await;
            u.submit(Op::DeleteQueued { message_id: b_id }).await;
            u.until(
                |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.is_empty()),
            )
            .await;
            let (_, follow_up, paused, reason) = latest_queue(&u.state);
            assert!(follow_up.is_empty());
            assert!(paused);
            assert_eq!(reason, Some(QueuePauseReason::User));
            u.shutdown.cancel();
            let _ = u.task.await;
        }

        #[tokio::test]
        async fn new_input_runs_directly_during_failure_pause_even_while_end_snapshot_runs() {
            let mut rig = open_delayed_snapshot_rig(250, false).await;
            let id = rig.opened.id.clone();
            send_rig_follow_up(&rig.opened.handle.submissions, &id, "s1", "start").await;
            recv_matching(&mut rig.opened.handle.events, started).await;
            send_rig_follow_up(&rig.opened.handle.submissions, &id, "s2", "A").await;
            send_rig_follow_up(&rig.opened.handle.submissions, &id, "s3", "B").await;
            let queued = recv_matching(
                &mut rig.opened.handle.events,
                |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 2),
            )
            .await;
            let EventKind::QueueUpdated {
                follow_up: original,
                ..
            } = queued
            else {
                unreachable!()
            };
            rig.backend_tx.send(failed("backend 500")).await.unwrap();
            recv_matching(&mut rig.opened.handle.events, is_turn_completed).await;
            assert!(
                rig.opened.end_snapshots.is_busy(),
                "end snapshot should still be running"
            );

            send_rig_follow_up(&rig.opened.handle.submissions, &id, "s4", "fresh").await;
            recv_matching(&mut rig.opened.handle.events, started).await;
            send_rig_follow_up(&rig.opened.handle.submissions, &id, "s5", "C").await;
            recv_matching(
                &mut rig.opened.handle.events,
                |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 3),
            )
            .await;
            rig.backend_tx.send(completed()).await.unwrap();
            recv_matching(&mut rig.opened.handle.events, is_turn_completed).await;

            let (steering, follow_up, paused, reason) = latest_queue(&rig.opened.handle.state);
            assert!(steering.is_empty());
            assert!(paused);
            assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
            assert_eq!(texts(&follow_up), ["A", "B", "C"]);
            assert_eq!(follow_up[0].message_id, original[0].message_id);
            assert_eq!(follow_up[1].message_id, original[1].message_id);
            assert_eq!(*rig.calls.lock().unwrap(), ["turn start", "turn fresh"]);

            rig.shutdown.cancel();
            let _ = rig.opened.handle.task.await;
        }

        #[tokio::test]
        async fn resume_lifts_failure_pause_and_runs_queued_messages() {
            let (mut h, _) = fail_root_with_queued(&["A", "B"]).await;
            h.submit(Op::SetQueuePaused { paused: false }).await;
            h.until(started).await;
            h.backend.send(completed()).await.unwrap();
            h.until(is_turn_completed).await;
            h.until(started).await;
            h.backend.send(completed()).await.unwrap();
            h.until(is_turn_completed).await;
            assert_eq!(h.calls(), ["turn start", "turn A", "turn B"]);
            let (_, follow_up, paused, reason) = latest_queue(&h.state);
            assert!(follow_up.is_empty());
            assert!(!paused);
            assert_eq!(reason, None);
            h.shutdown.cancel();
            let _ = h.task.await;
        }

        #[tokio::test]
        async fn clearing_queue_lifts_failure_pause() {
            let (mut del, queued) = fail_root_with_queued(&["A"]).await;
            del.submit(Op::DeleteQueued {
                message_id: queued[0].message_id.clone(),
            })
            .await;
            del.until(is_unpaused_empty).await;
            let del_path = del.path.clone();
            del.shutdown.cancel();
            let _ = del.task.await;
            assert_eq!(
                stored_pause_updates(&del_path),
                [
                    serde_json::json!({"kind": "operation", "op": {"kind": "set_queue_paused", "paused": true}, "pause_reason": "turn_failed"}),
                    serde_json::json!({"kind": "operation", "op": {"kind": "set_queue_paused", "paused": false}}),
                ]
            );

            let (mut ret, queued) = fail_root_with_queued(&["A"]).await;
            ret.submit(Op::Retract {
                message_ids: vec![queued[0].message_id.clone()],
            })
            .await;
            ret.until(is_unpaused_empty).await;
            ret.shutdown.cancel();
            let _ = ret.task.await;

            let (mut now, queued) = fail_root_with_queued(&["A"]).await;
            now.submit(Op::SendQueuedNow {
                message_id: queued[0].message_id.clone(),
            })
            .await;
            now.until(started).await;
            now.backend.send(completed()).await.unwrap();
            now.until(is_turn_completed).await;
            let (_, follow_up, paused, reason) = latest_queue(&now.state);
            assert!(follow_up.is_empty());
            assert!(!paused);
            assert_eq!(reason, None);
            now.shutdown.cancel();
            let _ = now.task.await;

            let (mut steer, queued) = fail_root_with_queued(&["A"]).await;
            steer.input("fresh", InputDelivery::FollowUp).await;
            steer.until(started).await;
            steer
                .submit(Op::SendQueuedNow {
                    message_id: queued[0].message_id.clone(),
                })
                .await;
            steer.until(is_unpaused_empty).await;
            steer.backend.send(completed()).await.unwrap();
            steer.until(is_turn_completed).await;
            assert_eq!(steer.calls(), ["turn start", "turn fresh", "steer A"]);
            steer.shutdown.cancel();
            let _ = steer.task.await;
        }

        #[tokio::test]
        async fn reopen_preserves_failure_pause_and_uses_legacy_set_queue_paused_records() {
            let (h, queued) = fail_root_with_queued(&["A"]).await;
            let path = h.path.clone();
            let home = h._home.path().join("home");
            h.shutdown.cancel();
            let _ = h.task.await;

            assert_eq!(
                stored_pause_updates(&path),
                [serde_json::json!({
                    "kind": "operation",
                    "op": {"kind": "set_queue_paused", "paused": true},
                    "pause_reason": "turn_failed"
                })]
            );

            let calls = Arc::new(Mutex::new(Vec::new()));
            let (_tx, rx) = mpsc::channel(64);
            let shutdown = CancellationToken::new();
            let opened = open_session(
                "mock",
                RuntimeCapabilities::minimal(),
                Box::new(Mock {
                    calls: calls.clone(),
                    events: Some(rx),
                    steer: Steered::Accepted,
                    starts: Arc::default(),
                }),
                SessionConfig::new(home, Open::Path(path)),
                shutdown.clone(),
            )
            .await
            .unwrap();
            let mut events = opened.handle.events;
            let initial =
                recv_matching(&mut events, |k| matches!(k, EventKind::QueueUpdated { .. })).await;
            assert_eq!(
                initial,
                EventKind::QueueUpdated {
                    steering: vec![],
                    follow_up: queued,
                    paused: true,
                    pause_reason: Some(QueuePauseReason::TurnFailed),
                }
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(calls.lock().unwrap().is_empty());
            shutdown.cancel();
            let _ = opened.handle.task.await;
        }
    }

    async fn initial_project_settings_event(
        events: &mut broadcast::Receiver<Event>,
    ) -> Option<serde_json::Value> {
        let mut seen = None;
        while let Ok(ev) = events.recv().await {
            if let EventKind::Extension { name, data } = &ev.event
                && name == CLAUDE_PROJECT_SETTINGS_EVENT
            {
                seen = Some(data.clone());
            }
            if matches!(ev.event, EventKind::RetryAvailable { .. }) {
                break;
            }
        }
        seen
    }

    async fn next_project_settings_event(
        events: &mut broadcast::Receiver<Event>,
    ) -> serde_json::Value {
        loop {
            let ev = events.recv().await.unwrap();
            if let EventKind::Extension { name, data } = ev.event
                && name == CLAUDE_PROJECT_SETTINGS_EVENT
            {
                return data;
            }
        }
    }

    #[tokio::test]
    async fn project_settings_event_flows_from_session_config_and_syncs_on_restart() {
        use tiechui_protocol::{
            ClaudeProjectSettingItem, ClaudeProjectSettingKind, ClaudeProjectSettingsDecision,
            ClaudeProjectSettingsEvent,
        };

        struct TrustBackend {
            seen_trust: Arc<Mutex<Option<ProjectTrust>>>,
            held: Option<ClaudeProjectSettingsEvent>,
            events: Option<mpsc::Receiver<BackendEvent>>,
        }

        #[async_trait]
        impl Backend for TrustBackend {
            async fn start(
                &mut self,
                params: StartParams,
            ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
                *self.seen_trust.lock().unwrap() = Some(params.project_trust);
                Ok((
                    Started {
                        external_id: "claude-1".into(),
                        resumed: params.resume.is_some(),
                        model: options::model_without_options("claude", "default", 0),
                        runtime_options: RuntimeOptions::default(),
                        held_project_settings: self.held.clone(),
                    },
                    self.events.take().unwrap(),
                ))
            }
            async fn start_turn(&mut self, _: &[InputContent]) -> Result<TurnStart, String> {
                Ok(TurnStart::Started)
            }
            async fn steer(&mut self, _: &[InputContent]) -> Result<Steered, String> {
                Ok(Steered::Accepted)
            }
            async fn interrupt(&mut self) -> Result<(), String> {
                Ok(())
            }
            async fn answer_approval(
                &mut self,
                _: &str,
                _: ApprovalDecision,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn shutdown(&mut self) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();

        let held_event = ClaudeProjectSettingsEvent {
            decision: ClaudeProjectSettingsDecision::Denied,
            items: vec![ClaudeProjectSettingItem {
                source: ".claude/settings.json".into(),
                kind: ClaudeProjectSettingKind::Hook,
                label: Some("SessionStart".into()),
                command: "echo hi".into(),
            }],
        };

        let seen = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel(16);
        let mut config = SessionConfig::new(
            home.clone(),
            Open::New {
                cwd: cwd.clone(),
                inline_visuals: false,
                origin: None,
            },
        );
        assert_eq!(config.project_trust, ProjectTrust::Undecided);
        config.project_trust = ProjectTrust::Denied;
        let shutdown = CancellationToken::new();
        let mut opened = open_session(
            "claude",
            RuntimeCapabilities::default(),
            Box::new(TrustBackend {
                seen_trust: seen.clone(),
                held: Some(held_event.clone()),
                events: Some(rx),
            }),
            config,
            shutdown.clone(),
        )
        .await
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), Some(ProjectTrust::Denied));
        assert_eq!(
            initial_project_settings_event(&mut opened.handle.events).await,
            Some(serde_json::json!(held_event))
        );

        tx.send(BackendEvent::Extension {
            name: CLAUDE_PROJECT_SETTINGS_EVENT,
            data: serde_json::Value::Null,
        })
        .await
        .unwrap();
        let cleared = next_project_settings_event(&mut opened.handle.events).await;
        assert!(cleared.is_null(), "{cleared}");
        shutdown.cancel();
        let _ = opened.handle.task.await;

        let seen_trusted = Arc::new(Mutex::new(None));
        let (_tx2, rx2) = mpsc::channel(8);
        let mut config2 = SessionConfig::new(home, Open::Path(opened.path));
        config2.project_trust = ProjectTrust::Trusted;
        let shutdown2 = CancellationToken::new();
        let mut reloaded = open_session(
            "claude",
            RuntimeCapabilities::default(),
            Box::new(TrustBackend {
                seen_trust: seen_trusted.clone(),
                held: None,
                events: Some(rx2),
            }),
            config2,
            shutdown2.clone(),
        )
        .await
        .unwrap();
        assert_eq!(*seen_trusted.lock().unwrap(), Some(ProjectTrust::Trusted));
        assert_eq!(
            initial_project_settings_event(&mut reloaded.handle.events).await,
            Some(serde_json::Value::Null)
        );
        shutdown2.cancel();
        let _ = reloaded.handle.task.await;
    }

    #[tokio::test]
    async fn session_origin_open_new_writes_header_origin() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let origin = tiechui_session::SessionOrigin {
            session_id: "origin-ext-1".into(),
            bot_id: Some("bot-42".into()),
        };
        let (_tx, rx) = mpsc::channel(8);
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "mock",
            RuntimeCapabilities::default(),
            Box::new(Mock {
                calls: Arc::new(Mutex::new(Vec::new())),
                events: Some(rx),
                steer: Steered::Accepted,
                starts: Arc::new(Mutex::new(VecDeque::new())),
            }),
            SessionConfig::new(
                home,
                Open::New {
                    cwd,
                    inline_visuals: false,
                    origin: Some(origin.clone()),
                },
            ),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let header = tiechui_session::read_header(&opened.path).unwrap();
        assert_eq!(header.origin, Some(origin));
        shutdown.cancel();
        let _ = opened.handle.task.await;
    }

    struct SeqSteerMock {
        events: Option<mpsc::Receiver<BackendEvent>>,
        next_id: u64,
    }

    #[async_trait]
    impl Backend for SeqSteerMock {
        async fn start(
            &mut self,
            _: StartParams,
        ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
            Ok((
                Started {
                    external_id: "ext-1".into(),
                    resumed: false,
                    model: options::model_without_options("claude", "default", 0),
                    runtime_options: RuntimeOptions::default(),
                    held_project_settings: None,
                },
                self.events.take().unwrap(),
            ))
        }
        async fn start_turn(&mut self, _: &[InputContent]) -> Result<TurnStart, String> {
            Ok(TurnStart::Started)
        }
        async fn steer(&mut self, _: &[InputContent]) -> Result<Steered, String> {
            self.next_id += 1;
            Ok(Steered::Pending(self.next_id))
        }
        async fn interrupt(&mut self) -> Result<(), String> {
            Ok(())
        }
        async fn answer_approval(&mut self, _: &str, _: ApprovalDecision) -> Result<(), String> {
            Ok(())
        }
        async fn shutdown(&mut self) {}
    }

    async fn collect_until_turn_completed(
        events: &mut broadcast::Receiver<Event>,
    ) -> Vec<EventKind> {
        let mut seen = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .event;
            let done = is_turn_completed(&ev);
            seen.push(ev);
            if done {
                return seen;
            }
        }
    }

    fn assert_single_retract_before_queue_and_completion(seen: &[EventKind], expected: &[&str]) {
        let retracted: Vec<&Vec<QueuedInput>> = seen
            .iter()
            .filter_map(|e| match e {
                EventKind::InputRetracted { inputs } => Some(inputs),
                _ => None,
            })
            .collect();
        assert_eq!(retracted.len(), 1, "{seen:?}");
        let texts: Vec<_> = retracted[0].iter().map(|i| text(&i.content)).collect();
        assert_eq!(texts, expected);
        let retract_pos = seen
            .iter()
            .position(|e| matches!(e, EventKind::InputRetracted { .. }))
            .unwrap();
        let queue_pos = seen
            .iter()
            .position(|e| {
                matches!(
                    e,
                    EventKind::QueueUpdated { steering, follow_up, .. }
                        if steering.is_empty() && follow_up.is_empty()
                )
            })
            .unwrap();
        assert!(
            retract_pos < queue_pos && queue_pos < seen.len() - 1,
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn claude_steer_withdrawn_batches_in_queue_order_before_turn_completed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let (backend, rx) = mpsc::channel(32);
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "claude",
            RuntimeCapabilities::minimal(),
            Box::new(SeqSteerMock {
                events: Some(rx),
                next_id: 0,
            }),
            SessionConfig::new(
                home,
                Open::New {
                    cwd,
                    inline_visuals: false,
                    origin: None,
                },
            ),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let thread = ThreadId(opened.id);
        let mut events = opened.handle.events;
        let send = |id: &str, body: &str, delivery: InputDelivery| Submission {
            id: SubmissionId(id.into()),
            thread_id: thread.clone(),
            epoch: SessionEpoch(0),
            op: Op::UserInput {
                content: vec![InputContent::Text { text: body.into() }],
                delivery,
                client_id: None,
            },
        };
        for (id, body, delivery) in [
            ("s1", "go", InputDelivery::FollowUp),
            ("s2", "first", InputDelivery::Steer),
            ("s3", "second", InputDelivery::Steer),
        ] {
            opened
                .handle
                .submissions
                .send(Box::new(send(id, body, delivery)))
                .await
                .unwrap();
            if id == "s1" {
                recv_matching(&mut events, started).await;
            }
        }
        recv_matching(
            &mut events,
            |k| matches!(k, EventKind::QueueUpdated { steering, .. } if steering.len() == 2),
        )
        .await;

        for event in [
            BackendEvent::SteerResolved {
                id: 2,
                outcome: SteerOutcome::Withdrawn,
            },
            BackendEvent::SteerResolved {
                id: 1,
                outcome: SteerOutcome::Withdrawn,
            },
            BackendEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                error: None,
                failure: None,
            },
        ] {
            backend.send(event).await.unwrap();
        }

        let seen = collect_until_turn_completed(&mut events).await;
        assert_single_retract_before_queue_and_completion(&seen, &["first", "second"]);

        shutdown.cancel();
        let _ = opened.handle.task.await;

        let store = SessionStore::open_read_only(&opened.path, &CancellationToken::new()).unwrap();
        let updates: Vec<&str> = store
            .entries()
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Custom { kind, data } if kind == "queue.update" => {
                    data["update"]["kind"].as_str()
                }
                _ => None,
            })
            .collect();
        assert!(updates.contains(&"remove"), "{updates:?}");
        assert!(!updates.contains(&"release"), "{updates:?}");
        assert!(InputQueue::restore(&store).unwrap().is_empty());
    }

    struct StopEmitMock {
        events: Option<mpsc::Receiver<BackendEvent>>,
        tx: mpsc::Sender<BackendEvent>,
        on_stop: Arc<Mutex<Vec<BackendEvent>>>,
        started_turns: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Backend for StopEmitMock {
        async fn start(
            &mut self,
            _: StartParams,
        ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
            Ok((
                Started {
                    external_id: "stop-ext".into(),
                    resumed: false,
                    model: options::model_without_options("mock", "m", 0),
                    runtime_options: RuntimeOptions::default(),
                    held_project_settings: None,
                },
                self.events.take().unwrap(),
            ))
        }
        async fn start_turn(&mut self, input: &[InputContent]) -> Result<TurnStart, String> {
            self.started_turns.lock().unwrap().push(text(input));
            Ok(TurnStart::Started)
        }
        async fn steer(&mut self, _: &[InputContent]) -> Result<Steered, String> {
            Ok(Steered::Rejected("unused".into()))
        }
        async fn interrupt(&mut self) -> Result<(), String> {
            Ok(())
        }
        async fn abandon_turn(&mut self) {
            let events: Vec<_> = self.on_stop.lock().unwrap().drain(..).collect();
            for event in events {
                let _ = self.tx.send(event).await;
            }
        }
        async fn answer_approval(&mut self, _: &str, _: ApprovalDecision) -> Result<(), String> {
            Ok(())
        }
        async fn shutdown(&mut self) {
            let events: Vec<_> = self.on_stop.lock().unwrap().drain(..).collect();
            for event in events {
                let _ = self.tx.send(event).await;
            }
        }
    }

    async fn open_stop_mock(
        on_stop: Vec<BackendEvent>,
    ) -> (
        tempfile::TempDir,
        Opened,
        Arc<Mutex<Vec<String>>>,
        CancellationToken,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let (tx, rx) = mpsc::channel(32);
        let started_turns = Arc::new(Mutex::new(Vec::new()));
        let mut config = SessionConfig::new(
            home,
            Open::New {
                cwd,
                inline_visuals: false,
                origin: None,
            },
        );
        config.interrupt_window = Duration::from_millis(50);
        let shutdown = CancellationToken::new();
        let opened = open_session(
            "mock",
            RuntimeCapabilities::minimal(),
            Box::new(StopEmitMock {
                events: Some(rx),
                tx,
                on_stop: Arc::new(Mutex::new(on_stop)),
                started_turns: started_turns.clone(),
            }),
            config,
            shutdown.clone(),
        )
        .await
        .unwrap();
        (dir, opened, started_turns, shutdown)
    }

    fn stop_subagent_end_events() -> Vec<BackendEvent> {
        vec![
            BackendEvent::Subagent(crate::backend::SubagentUpdate {
                agent_id: "a1".into(),
                parent_call_id: ItemId("spawn-1".into()),
                name: Some("worker".into()),
                state: SubagentState::Interrupted,
                message: None,
            }),
            BackendEvent::Idle,
        ]
    }

    async fn send_mock_text(
        submissions: &mpsc::Sender<Box<Submission>>,
        thread: &ThreadId,
        id: &str,
        body: &str,
    ) {
        submissions
            .send(Box::new(Submission {
                id: SubmissionId(id.into()),
                thread_id: thread.clone(),
                epoch: SessionEpoch(0),
                op: Op::UserInput {
                    content: vec![InputContent::Text { text: body.into() }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn forced_stop_replays_collected_events_before_queue() {
        let (_dir, opened, started_turns, shutdown) =
            open_stop_mock(stop_subagent_end_events()).await;
        let thread = ThreadId(opened.id.clone());
        let mut events = opened.handle.events;
        send_mock_text(&opened.handle.submissions, &thread, "s1", "go").await;
        let EventKind::TurnStarted { turn } = recv_matching(&mut events, started).await else {
            unreachable!()
        };
        send_mock_text(&opened.handle.submissions, &thread, "s2", "queued").await;
        opened
            .handle
            .submissions
            .send(Box::new(Submission {
                id: SubmissionId("s3".into()),
                thread_id: thread.clone(),
                epoch: SessionEpoch(0),
                op: Op::Interrupt {
                    turn_id: turn.id.clone(),
                },
            }))
            .await
            .unwrap();

        let mut seen = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .event;
            let queued_started = matches!(
                &ev,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::UserMessage { content, .. }),
                    ..
                } if content == &vec![InputContent::Text { text: "queued".into() }]
            );
            seen.push(ev);
            if queued_started {
                break;
            }
        }
        let stopped_idx = seen
            .iter()
            .position(|e| matches!(e, EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Interrupted))
            .expect("forced stop turn completed");
        let subagent_idx = seen
            .iter()
            .position(|e| matches!(e, EventKind::ItemCompleted { item, .. } if SubagentStatus::from_item(item).is_some_and(|s| s.state == SubagentState::Interrupted)))
            .expect("deferred subagent end replayed");
        assert!(stopped_idx < subagent_idx && subagent_idx < seen.len() - 1);
        assert_eq!(*started_turns.lock().unwrap(), vec!["go", "queued"]);
        shutdown.cancel();
        let _ = opened.handle.task.await;
    }

    #[tokio::test]
    async fn close_drops_collected_events_during_shutdown() {
        let (_dir, opened, _, shutdown) = open_stop_mock(stop_subagent_end_events()).await;
        let thread = ThreadId(opened.id.clone());
        let mut events = opened.handle.events;
        send_mock_text(&opened.handle.submissions, &thread, "c1", "go").await;
        recv_matching(&mut events, started).await;
        shutdown.cancel();
        opened.handle.task.await.unwrap().unwrap();
        let mut closed_events = Vec::new();
        while let Ok(ev) = events.try_recv() {
            closed_events.push(ev.event);
        }
        assert!(
            !closed_events.iter().any(|e| matches!(
                e,
                EventKind::ItemCompleted { item, .. } if SubagentStatus::from_item(item).is_some()
            )),
            "close() must keep dropping deferred events: {closed_events:?}"
        );
    }

    async fn retry_harness(steer: Steered) -> Harness {
        let caps = RuntimeCapabilities {
            retry: true,
            branch: true,
            ..RuntimeCapabilities::minimal()
        };
        let mut h = harness(steer, caps, Duration::from_secs(5)).await;
        recv_matching(&mut h.events, |k| {
            matches!(k, EventKind::RetryAvailable { available: false })
        })
        .await;
        h
    }

    async fn assert_next_error(h: &mut Harness, expected: &str) {
        let EventKind::Error { message } =
            recv_matching(&mut h.events, |k| matches!(k, EventKind::Error { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(message, expected);
    }

    #[tokio::test]
    async fn runtime_manual_retry_refusals_and_derived_turn() {
        let mut h = retry_harness(Steered::Pending(7)).await;
        h.submit(Op::UserInput {
            content: vec![InputContent::Text { text: "go".into() }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        })
        .await;
        recv_matching(&mut h.events, started).await;
        h.submit(Op::Retry).await;
        assert_next_error(&mut h, "A request is already running.").await;

        h.submit(Op::UserInput {
            content: vec![InputContent::Text {
                text: "steer-wait".into(),
            }],
            delivery: InputDelivery::Steer,
            client_id: None,
        })
        .await;
        recv_matching(
            &mut h.events,
            |k| matches!(k, EventKind::QueueUpdated { steering, .. } if steering.len() == 1),
        )
        .await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                error: Some("err".into()),
                failure: None,
            })
            .await
            .unwrap();
        h.submit(Op::Retry).await;
        assert_next_error(&mut h, "Finish queued messages before retrying.").await;

        h.backend
            .send(BackendEvent::SteerResolved {
                id: 7,
                outcome: SteerOutcome::Accepted,
            })
            .await
            .unwrap();
        let failed_events = collect_until_turn_completed(&mut h.events).await;
        assert!(
            failed_events
                .iter()
                .any(|e| matches!(e, EventKind::RetryAvailable { available: true }))
        );

        h.submit(Op::SetQueuePaused { paused: true }).await;
        h.submit(Op::UserInput {
            content: vec![InputContent::Text {
                text: "queued".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        })
        .await;
        recv_matching(
            &mut h.events,
            |k| matches!(k, EventKind::QueueUpdated { follow_up, paused: true, .. } if follow_up.len() == 1),
        )
        .await;
        h.submit(Op::Retry).await;
        assert_next_error(&mut h, "Finish queued messages before retrying.").await;

        h.backend
            .send(BackendEvent::Approval {
                id: "ap-1".into(),
                request: ApprovalRequest::Information {
                    title: "t".into(),
                    text: "x".into(),
                },
            })
            .await
            .unwrap();
        recv_matching(&mut h.events, |k| {
            matches!(k, EventKind::RetryAvailable { available: false })
        })
        .await;
        recv_matching(&mut h.events, |k| {
            matches!(k, EventKind::ApprovalRequested { .. })
        })
        .await;
        h.submit(Op::Retry).await;
        assert_next_error(&mut h, "Finish the current interaction before retrying.").await;

        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[tokio::test]
    async fn runtime_manual_retry_uses_last_read_steer() {
        let mut h = retry_harness(Steered::Accepted).await;
        h.submit(Op::UserInput {
            content: vec![InputContent::Text {
                text: "initial".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        })
        .await;
        recv_matching(&mut h.events, started).await;
        h.submit(Op::UserInput {
            content: vec![InputContent::Text {
                text: "steered".into(),
            }],
            delivery: InputDelivery::Steer,
            client_id: None,
        })
        .await;
        recv_matching(&mut h.events, |k| {
            matches!(
                k,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::UserMessage { content, .. }),
                    ..
                } if content == &vec![InputContent::Text { text: "steered".into() }]
            )
        })
        .await;
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                error: Some("boom".into()),
                failure: None,
            })
            .await
            .unwrap();
        collect_until_turn_completed(&mut h.events).await;

        h.submit(Op::Retry).await;
        recv_matching(&mut h.events, |k| {
            matches!(k, EventKind::RetryAvailable { available: false })
        })
        .await;
        assert_eq!(
            h.calls.lock().unwrap().as_slice(),
            &["turn initial", "steer steered", "turn steered"]
        );
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Completed,
                error: None,
                failure: None,
            })
            .await
            .unwrap();
        collect_until_turn_completed(&mut h.events).await;
        h.shutdown.cancel();
        let _ = h.task.await;
    }

    struct NativeRevertMock(Option<mpsc::Receiver<BackendEvent>>);

    #[async_trait]
    impl Backend for NativeRevertMock {
        async fn start(
            &mut self,
            _: StartParams,
        ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
            Ok((
                Started {
                    external_id: "rev-ext".into(),
                    resumed: false,
                    model: options::model_without_options("mock", "m", 0),
                    runtime_options: RuntimeOptions::default(),
                    held_project_settings: None,
                },
                self.0.take().unwrap(),
            ))
        }
        async fn start_turn(&mut self, _: &[InputContent]) -> Result<TurnStart, String> {
            Ok(TurnStart::Started)
        }
        async fn steer(&mut self, _: &[InputContent]) -> Result<Steered, String> {
            Ok(Steered::Rejected("unused".into()))
        }
        async fn interrupt(&mut self) -> Result<(), String> {
            Ok(())
        }
        async fn answer_approval(&mut self, _: &str, _: ApprovalDecision) -> Result<(), String> {
            Ok(())
        }
        async fn revert_thread(
            &mut self,
            _: &str,
            _: Option<&str>,
        ) -> Result<crate::NativeOutcome<()>, String> {
            Ok(crate::NativeOutcome::Native(()))
        }
        async fn shutdown(&mut self) {}
    }

    #[tokio::test]
    async fn runtime_manual_retry_rewind_publishes_retry_available_last() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let (tx, rx) = mpsc::channel(32);
        let shutdown = CancellationToken::new();
        let caps = RuntimeCapabilities {
            retry: true,
            branch: true,
            ..RuntimeCapabilities::minimal()
        };
        let opened = open_session(
            "mock",
            caps,
            Box::new(NativeRevertMock(Some(rx))),
            SessionConfig::new(
                home,
                Open::New {
                    cwd,
                    inline_visuals: false,
                    origin: None,
                },
            ),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let thread = ThreadId(opened.id.clone());
        let mut events = opened.handle.events;
        recv_matching(&mut events, |k| {
            matches!(k, EventKind::RetryAvailable { available: false })
        })
        .await;

        send_mock_text(&opened.handle.submissions, &thread, "s1", "first").await;
        recv_matching(&mut events, started).await;
        tx.send(BackendEvent::NativeTurnId(Some("nt-1".into())))
            .await
            .unwrap();
        tx.send(BackendEvent::TurnCompleted {
            status: TurnStatus::Failed,
            error: Some("fail".into()),
            failure: None,
        })
        .await
        .unwrap();
        collect_until_turn_completed(&mut events).await;

        let store = SessionStore::open_read_only(&opened.path, &CancellationToken::new()).unwrap();
        let failed_end = store.current_leaf().unwrap().to_owned();
        drop(store);
        opened.end_snapshots.wait().await;

        send_mock_text(&opened.handle.submissions, &thread, "s2", "second").await;
        recv_matching(&mut events, started).await;
        tx.send(BackendEvent::NativeTurnId(Some("nt-2".into())))
            .await
            .unwrap();
        tx.send(BackendEvent::TurnCompleted {
            status: TurnStatus::Completed,
            error: None,
            failure: None,
        })
        .await
        .unwrap();
        collect_until_turn_completed(&mut events).await;

        let origin = opened
            .history
            .branch(failed_end, SubmissionId("rewind".into()))
            .await
            .unwrap();
        assert!(origin.is_none());

        let mut replayed = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .event;
            let done = matches!(ev, EventKind::RetryAvailable { .. });
            replayed.push(ev);
            if done {
                break;
            }
        }
        assert!(events.try_recv().is_err(), "RetryAvailable must come last");
        assert!(matches!(
            replayed.last(),
            Some(EventKind::RetryAvailable { available: true })
        ));
        shutdown.cancel();
        let _ = opened.handle.task.await;
    }

    #[tokio::test]
    async fn external_session_disk_full_emits_once_before_error() {
        for (kind, expect_disk_full) in [
            (std::io::ErrorKind::StorageFull, true),
            (std::io::ErrorKind::QuotaExceeded, true),
            (std::io::ErrorKind::PermissionDenied, false),
        ] {
            let mut h = retry_harness(Steered::Accepted).await;
            let _guard = SessionStore::fail_writes_at(&h.path, kind);
            h.submit(Op::UserInput {
                content: vec![InputContent::Text {
                    text: "hello".into(),
                }],
                delivery: InputDelivery::FollowUp,
                client_id: None,
            })
            .await;
            assert!(
                h.task.await.unwrap().is_err(),
                "{kind:?}: session must close with error"
            );
            let events: Vec<EventKind> = std::iter::from_fn(|| h.events.try_recv().ok())
                .map(|ev| ev.event)
                .collect();
            let disk_full_count = events
                .iter()
                .filter(|ev| {
                    matches!(
                        ev,
                        EventKind::Extension { name, data }
                            if name == tiechui_protocol::DISK_FULL_EVENT && data.is_null()
                    )
                })
                .count();
            let first_disk_full = events.iter().position(|ev| {
                matches!(ev, EventKind::Extension { name, .. } if name == tiechui_protocol::DISK_FULL_EVENT)
            });
            let first_error = events
                .iter()
                .position(|ev| matches!(ev, EventKind::Error { .. }))
                .expect("missing Error event");
            assert_eq!(
                disk_full_count,
                usize::from(expect_disk_full),
                "{kind:?}: {events:?}"
            );
            assert!(
                first_disk_full.is_none_or(|idx| idx < first_error),
                "{kind:?}"
            );
        }
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn external_session_redacts_events_approvals_and_jsonl_without_altering_executed_command()
    {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();

        let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
        let sk = ["sk", "proj", "AbCdEfGhIjKlMnOpQrSt_012345-6789"].join("-");
        let aws = ["AKIA", "0123456789ABCDEF"].join("");
        let secret_val = "topsecret9988";
        let exec_cmd = if cfg!(unix) {
            format!("GITHUB_TOKEN={pat} sh -c 'printf %s \"$GITHUB_TOKEN\" > captured.txt'")
        } else {
            format!("echo GITHUB_TOKEN={pat}")
        };
        let child_cmd = format!(
            "OPENAI_API_KEY=\"{sk}\" AWS_ACCESS_KEY_ID={aws} password={secret_val} echo child"
        );
        let script = serde_json::json!({
            "turns": [{
                "steps": [
                    {
                        "op": "approval",
                        "tool": "bash",
                        "arguments": { "command": exec_cmd },
                        "values": [exec_cmd]
                    },
                    {
                        "op": "command",
                        "command": exec_cmd,
                        "exec": cfg!(unix)
                    },
                    {
                        "op": "subagent",
                        "id": "sub-1",
                        "name": "worker",
                        "final": "completed",
                        "steps": [
                            { "op": "command", "command": child_cmd, "output": "child" }
                        ]
                    }
                ]
            }]
        });

        let shutdown = CancellationToken::new();
        let opened = open_session(
            "fake",
            RuntimeCapabilities::minimal(),
            crate::fake::backend_for_script(script, None),
            SessionConfig::new(
                home,
                Open::New {
                    cwd: cwd.clone(),
                    inline_visuals: false,
                    origin: None,
                },
            ),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let mut events = opened.handle.events.resubscribe();
        let thread = ThreadId(opened.id.clone());
        send_mock_text(&opened.handle.submissions, &thread, "s1", "run secret").await;

        let mut seen = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .event;
            if let EventKind::ApprovalRequested {
                ref approval_id, ..
            } = ev
            {
                opened
                    .handle
                    .submissions
                    .send(Box::new(Submission {
                        id: SubmissionId("approve-1".into()),
                        thread_id: thread.clone(),
                        epoch: SessionEpoch(0),
                        op: Op::ApprovalResponse {
                            approval_id: approval_id.clone(),
                            turn_id: None,
                            decision: ApprovalDecision::AllowOnce,
                        },
                    }))
                    .await
                    .unwrap();
            }
            let done = matches!(ev, EventKind::TurnCompleted { .. });
            seen.push(ev);
            if done {
                break;
            }
        }

        let events_json = serde_json::to_string(&seen).unwrap();
        let jsonl = std::fs::read_to_string(&opened.path).unwrap();
        for secret in [pat.as_str(), sk.as_str(), aws.as_str(), secret_val] {
            assert!(
                !events_json.contains(secret),
                "event stream leaked secret {secret}: {events_json}"
            );
            assert!(
                !jsonl.contains(secret),
                "session jsonl leaked secret {secret}: {jsonl}"
            );
        }
        assert!(events_json.contains("[REDACTED_SECRET]"));
        assert!(jsonl.contains("[REDACTED_SECRET]"));
        if cfg!(unix) {
            let captured = std::fs::read_to_string(cwd.join("captured.txt")).unwrap();
            assert_eq!(captured, pat);
        }

        shutdown.cancel();
        let _ = opened.handle.task.await;
    }
}
