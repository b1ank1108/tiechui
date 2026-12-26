use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;
use tiechui_core::SessionProjection;
use tiechui_protocol::app::{BotRecord, LiveState};
#[cfg(feature = "workspace")]
use tiechui_protocol::workspace::WorktreeEntry;
use tiechui_protocol::{
    BotAccessBot, DEFAULT_RUNTIME, ItemId, RuntimeOptions, SessionStarted, ThinkingLevel, ThreadId,
};
use tiechui_session::SessionOrigin;
use tokio_util::sync::CancellationToken;

use super::bot_sessions::{
    check_send_permission_mode, closed_target_permission_mode_at_path, compact_preview,
    ensure_target_open_at_path, find_session_file_sync, host_default_permission_mode,
    resolve_display_title,
};
use super::delivery::{Delivered, DeliveryReport};
use super::orchestration::{
    KnownProject, SessionOrchestrationHub, canonical_key, collect_known_projects,
    first_user_in_core, is_dispatched_by, is_git_repo, list_known_bots, paths_same,
    to_compact_json, worktree_owner_bot_id,
};
use super::orchestration_access::{
    BotAccessSpec, PendingAccessAction, WaitingForUserResult, modes_up_to,
};
use super::orchestration_notices::{NoticeRequester, send_tracked};
use super::{AttachHolder, Live, Server, SessionConfigParams, builtin_mcp, lock};
use crate::session_tools::{SessionCaller, SessionStartParams};

pub(super) const MAX_ACTIVE_DISPATCHED: usize = 8;

#[derive(Default)]
pub(super) struct DispatchLimiter {
    next_id: AtomicU64,
    reserved: Mutex<HashMap<String, Vec<ReservedSlot>>>,
}

struct ReservedSlot {
    id: u64,
    target: Option<ThreadId>,
}

struct DispatchReservation {
    hub: Arc<SessionOrchestrationHub>,
    caller_id: String,
    id: u64,
}

impl DispatchReservation {
    fn link_target(&self, target: &ThreadId) {
        let mut map = lock(&self.hub.limiter.reserved);
        if let Some(entries) = map.get_mut(&self.caller_id)
            && let Some(slot) = entries.iter_mut().find(|entry| entry.id == self.id)
        {
            slot.target = Some(target.clone());
        }
    }
}

impl Drop for DispatchReservation {
    fn drop(&mut self) {
        let mut map = lock(&self.hub.limiter.reserved);
        if let Some(entries) = map.get_mut(&self.caller_id) {
            entries.retain(|entry| entry.id != self.id);
            if entries.is_empty() {
                map.remove(&self.caller_id);
            }
        }
    }
}

impl DispatchLimiter {
    fn reserve(
        &self,
        server: &Arc<Server>,
        caller_id: &str,
        target: Option<&ThreadId>,
    ) -> Result<DispatchReservation, String> {
        let mut map = lock(&self.reserved);
        let live_active = active_dispatched_ids(server, caller_id);
        let entries = map.get(caller_id).map(Vec::as_slice).unwrap_or(&[]);
        let already_counted = target.is_some_and(|tid| {
            live_active.contains(tid) || entries.iter().any(|r| r.target.as_ref() == Some(tid))
        });
        if !already_counted
            && count_active_and_reserved(&live_active, entries) >= MAX_ACTIVE_DISPATCHED
        {
            return Err(format!(
                "dispatch limit reached: at most {MAX_ACTIVE_DISPATCHED} dispatched sessions may be running or waiting for approval at a time"
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        map.entry(caller_id.to_owned())
            .or_default()
            .push(ReservedSlot {
                id,
                target: target.cloned(),
            });
        Ok(DispatchReservation {
            hub: Arc::clone(&server.orchestration),
            caller_id: caller_id.to_owned(),
            id,
        })
    }
}

fn active_dispatched_ids(server: &Server, caller_id: &str) -> HashSet<ThreadId> {
    lock(&server.sessions)
        .iter()
        .filter(|(_, live)| {
            !live.shutdown.is_cancelled()
                && live
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.session_id == caller_id)
                && matches!(
                    lock(&live.projection).state(),
                    LiveState::Running | LiveState::Waiting
                )
        })
        .map(|(thread_id, _)| thread_id.clone())
        .collect()
}

fn count_active_and_reserved(live_active: &HashSet<ThreadId>, entries: &[ReservedSlot]) -> usize {
    let mut distinct: HashSet<&ThreadId> = live_active.iter().collect();
    let mut unnamed = 0usize;
    for slot in entries {
        match &slot.target {
            Some(tid) => {
                distinct.insert(tid);
            }
            None => unnamed += 1,
        }
    }
    distinct.len() + unnamed
}

pub(super) struct DispatchDefaults {
    runtime: String,
    model: Option<String>,
    thinking: Option<ThinkingLevel>,
    runtime_options: Option<RuntimeOptions>,
}

impl DispatchDefaults {
    pub(super) fn from_bot(bot: &BotRecord) -> Self {
        Self {
            runtime: bot.runtime.clone(),
            model: bot.model.clone(),
            thinking: bot.thinking,
            runtime_options: bot.runtime_options.clone().filter(|opts| !opts.is_empty()),
        }
    }

    fn from_live(live: &Live) -> Self {
        let proj = lock(&live.projection);
        let core = proj.core();
        Self {
            runtime: live.runtime.clone(),
            model: core_model_id(&live.runtime, core),
            thinking: core.thinking(),
            runtime_options: core
                .runtime_options()
                .filter(|opts| !opts.is_empty())
                .cloned(),
        }
    }

    pub(super) fn apply(
        &mut self,
        runtime: Option<&str>,
        model: Option<&str>,
        thinking: Option<ThinkingLevel>,
        runtime_options: Option<&RuntimeOptions>,
    ) {
        if let Some(next_rt) = runtime.map(str::trim).filter(|s| !s.is_empty())
            && next_rt != self.runtime
        {
            self.runtime = next_rt.to_owned();
            self.model = None;
            self.thinking = None;
            self.runtime_options = None;
        }
        if let Some(next_model) = model.map(str::trim).filter(|s| !s.is_empty()) {
            self.model = Some(next_model.to_owned());
        }
        if let Some(next_thinking) = thinking {
            self.thinking = Some(next_thinking);
        }
        if let Some(patch) = runtime_options {
            self.runtime_options = Some(match self.runtime_options.take() {
                Some(existing) => existing.with_patch(patch),
                None => patch.clone(),
            });
        }
    }

    pub(super) fn into_config(
        self,
        server: &Server,
        mode: String,
    ) -> Result<(String, SessionConfigParams), String> {
        super::bots::validate_session_defaults(
            server,
            &self.runtime,
            self.model.as_deref(),
            self.thinking,
            self.runtime_options.as_ref(),
        )
        .map_err(|e| e.message)?;
        Ok((
            self.runtime,
            SessionConfigParams {
                model: self.model,
                thinking: self.thinking,
                runtime_options: self.runtime_options,
                mode: Some(mode),
            },
        ))
    }
}

pub(super) fn core_model_id(runtime: &str, core: &SessionProjection) -> Option<String> {
    let info = core.model()?;
    let id = if runtime == DEFAULT_RUNTIME {
        builtin_mcp::format_model_label(info)
    } else {
        info.id.clone()
    };
    (!id.is_empty()).then_some(id)
}

#[cfg(feature = "workspace")]
pub(super) fn create_dispatch_worktree_sync(
    home: &Path,
    project_root: &Path,
    base_branch: Option<String>,
    bot_owner: Option<(&str, &ThreadId)>,
) -> Result<WorktreeEntry, String> {
    let env = super::workspace::git_env(home);
    let options = tiechui_workspace::CreateWorktreeOptions {
        base_branch,
        carry_changes: false,
        post_create_timeout: None,
    };
    let res = match bot_owner {
        Some((bot_id, coord_id)) => tiechui_workspace::create_bot_worktree_with_options(
            home,
            project_root,
            options,
            bot_id,
            coord_id,
            &env,
        ),
        None => tiechui_workspace::create_worktree_with_options(home, project_root, options, &env),
    };
    res.map_err(|e| e.0)
}

#[cfg(feature = "workspace")]
pub(super) async fn rollback_created_worktree(home: &Path, wt_path: &str) {
    let home = home.to_path_buf();
    let path = PathBuf::from(wt_path);
    let res = tokio::task::spawn_blocking(move || {
        let env = super::workspace::git_env(&home);
        tiechui_workspace::remove_worktree_with_env(&home, &path, true, &env)
    })
    .await;
    if let Ok(Err(err)) = res {
        eprintln!("chui: failed to roll back worktree {wt_path}: {}", err.0);
    }
}

async fn create_optional_worktree(
    server: &Server,
    caller: &SessionCaller,
    project_path: &Path,
    want_worktree: bool,
    base_branch: Option<String>,
) -> Result<(PathBuf, Option<String>, Option<String>), String> {
    if !want_worktree {
        return Ok((project_path.to_path_buf(), None, None));
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, caller, base_branch);
        Err("worktrees require the workspace feature".into())
    }
    #[cfg(feature = "workspace")]
    {
        let home = server.home.clone();
        let root = project_path.to_path_buf();
        let bot_id = caller.bot_id().map(str::to_owned);
        let coord_id = ThreadId(caller.session_id.clone());
        let wt = tokio::task::spawn_blocking(move || {
            let owner = bot_id.as_deref().map(|id| (id, &coord_id));
            create_dispatch_worktree_sync(&home, &root, base_branch, owner)
        })
        .await
        .map_err(|e| e.to_string())??;
        let path = PathBuf::from(&wt.path);
        Ok((path, Some(wt.branch), Some(wt.path)))
    }
}

async fn rollback_started_session(server: &Arc<Server>, thread_id: &ThreadId, path: &Path) {
    server.force_close(thread_id).await;
    let home = server.home.clone();
    let path_buf = path.to_path_buf();
    let res = tokio::task::spawn_blocking(move || {
        super::move_session_to_trash(&home, &path_buf, &CancellationToken::new())
    })
    .await;
    if let Ok(Err(err)) = res {
        eprintln!(
            "chui: failed to roll back session {}: {err}",
            path.display()
        );
    }
}

pub(super) async fn start_headless_worker(
    server: &Arc<Server>,
    runtime: &str,
    cwd: PathBuf,
    config: SessionConfigParams,
    origin: Option<SessionOrigin>,
) -> Result<(ThreadId, Arc<Live>), String> {
    let ext_runtime = (runtime != DEFAULT_RUNTIME).then_some(runtime);
    server
        .start_new(
            ext_runtime,
            cwd,
            config,
            false,
            origin,
            AttachHolder::Headless,
        )
        .await
        .map_err(|e| e.message)
}

pub(super) async fn send_first_or_rollback(
    server: &Arc<Server>,
    thread_id: &ThreadId,
    live: &Arc<Live>,
    title: Option<String>,
    prompt: String,
    requester: NoticeRequester,
    session_grant: Option<(String, String)>,
) -> Result<DeliveryReport, String> {
    let res = async {
        if let Some((bot_id, mode)) = session_grant {
            super::bot_grants::set_session_grant(server, &bot_id, &thread_id.0, &mode).await?;
        }
        if let Some(title) = title {
            let path = live.path.clone();
            tokio::task::spawn_blocking(move || {
                tiechui_session::update_meta(&path, move |meta| meta.title = Some(title))
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())??;
        }
        let caller_id = requester.session_id.0.clone();
        send_tracked(
            server,
            &caller_id,
            thread_id,
            live,
            prompt,
            false,
            Some(requester),
        )
        .await
    }
    .await;
    if res.is_err() {
        rollback_started_session(server, thread_id, &live.path).await;
    }
    res
}

#[derive(Serialize)]
pub(super) struct SessionStartResult {
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    project: String,
    cwd: String,
    runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
}

pub(super) enum StartAccess {
    CheckOrPrompt,
    RequireGrant,
    Once(String),
}

pub(super) enum StartOutcome {
    Started(SessionStartResult, PathBuf),
    Waiting(WaitingForUserResult),
}

#[derive(Serialize)]
struct SessionSendResult {
    session_id: String,
    delivered: Delivered,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<bool>,
}

pub(super) fn load_caller_bot(
    home: &Path,
    bot_id: Option<&str>,
) -> Result<Option<BotRecord>, String> {
    let Some(bot_id) = bot_id else {
        return Ok(None);
    };
    if !super::bots::bots_enabled_for_home(home) {
        return Err(super::bots::BOTS_DISABLED_ERR.to_owned());
    }
    list_known_bots(home)
        .into_iter()
        .find(|bot| bot.id == bot_id)
        .map(Some)
        .ok_or_else(|| format!("bot {bot_id} not found"))
}

pub(super) async fn exec_start(
    server: &Arc<Server>,
    caller: &SessionCaller,
    params: SessionStartParams,
) -> Result<String, String> {
    let caller_tid = ThreadId(caller.session_id.clone());
    let caller_live = server.live(&caller_tid).map_err(|e| e.message)?;
    let server = Arc::clone(server);
    let caller = caller.clone();
    let outcome = tokio::spawn(async move {
        run_start_with_access(
            server,
            caller,
            caller_live,
            params,
            StartAccess::CheckOrPrompt,
        )
        .await
    })
    .await
    .map_err(|e| format!("session_start task failed: {e}"))??;
    match outcome {
        StartOutcome::Started(result, _) => to_compact_json(&result),
        StartOutcome::Waiting(waiting) => to_compact_json(&waiting),
    }
}

struct StartConfig {
    runtime: String,
    params: SessionConfigParams,
    mode: String,
}

fn resolve_start_config(
    server: &Server,
    caller_live: &Live,
    bot_and_default: Option<&(BotRecord, &'static str)>,
    params: &SessionStartParams,
) -> Result<StartConfig, String> {
    let caller_mode = caller_live.permission_mode();
    let (mut defaults, host_default) = match bot_and_default {
        Some((bot, host_default)) => (DispatchDefaults::from_bot(bot), Some(*host_default)),
        None => (DispatchDefaults::from_live(caller_live), None),
    };
    defaults.apply(
        params.runtime.as_deref(),
        params.model.as_deref(),
        params.thinking,
        params.runtime_options.as_ref(),
    );
    let mode = tiechui_runtime::clamp_child_permission_mode(Some(&caller_mode), host_default);
    let (runtime, params) = defaults.into_config(server, mode.clone())?;
    Ok(StartConfig {
        runtime,
        params,
        mode,
    })
}

enum BotStartAccess {
    Granted {
        mode: String,
        session_grant: Option<(String, String)>,
    },
    Missing(Box<BotAccessSpec>),
}

async fn resolve_bot_start_access(
    server: &Server,
    caller: &SessionCaller,
    params: &SessionStartParams,
    bot: Option<&BotRecord>,
    project: &KnownProject,
    requested_mode: &str,
    access: StartAccess,
) -> Result<BotStartAccess, String> {
    let Some(bot) = bot else {
        return Ok(BotStartAccess::Granted {
            mode: requested_mode.to_owned(),
            session_grant: None,
        });
    };
    if let StartAccess::Once(chosen) = access {
        let mode =
            tiechui_runtime::clamp_child_permission_mode(Some(requested_mode), Some(&chosen));
        return Ok(BotStartAccess::Granted {
            session_grant: Some((bot.id.clone(), mode.clone())),
            mode,
        });
    }
    if let Some(grant_mode) =
        super::bot_grants::project_grant(server, &bot.id, &project.path).await?
    {
        let mode =
            tiechui_runtime::clamp_child_permission_mode(Some(requested_mode), Some(&grant_mode));
        return Ok(BotStartAccess::Granted {
            mode,
            session_grant: None,
        });
    }
    if matches!(access, StartAccess::RequireGrant) {
        return Err(format!(
            "bot '{}' has no grant for project '{}'",
            bot.name, project.name
        ));
    }
    let subject = params
        .title
        .clone()
        .or_else(|| compact_preview(&params.prompt))
        .unwrap_or_default();
    Ok(BotStartAccess::Missing(Box::new(BotAccessSpec {
        bots: vec![BotAccessBot {
            id: bot.id.clone(),
            name: bot.name.clone(),
        }],
        project: project.clone(),
        caller: caller.clone(),
        subject,
        modes: modes_up_to(requested_mode),
        action: PendingAccessAction::Start(params.clone()),
    })))
}

pub(super) async fn run_start_with_access(
    server: Arc<Server>,
    caller: SessionCaller,
    caller_live: Arc<Live>,
    params: SessionStartParams,
    access: StartAccess,
) -> Result<StartOutcome, String> {
    let want_worktree = params.worktree.unwrap_or_else(|| caller.bot_id().is_some());
    if params.base_branch.is_some() && !want_worktree {
        return Err("'base_branch' requires 'worktree: true'".into());
    }
    let (project, bot_and_default) =
        prepare_start(&server, &caller, params.project.as_deref(), want_worktree).await?;
    let mut start_cfg =
        resolve_start_config(&server, &caller_live, bot_and_default.as_ref(), &params)?;
    let caller_tid = ThreadId(caller.session_id.clone());
    let slot = server
        .orchestration
        .limiter
        .reserve(&server, &caller.session_id, None)?;
    let bot = bot_and_default.as_ref().map(|(bot, _)| bot);
    let session_grant = match resolve_bot_start_access(
        &server,
        &caller,
        &params,
        bot,
        &project,
        &start_cfg.mode,
        access,
    )
    .await?
    {
        BotStartAccess::Granted {
            mode,
            session_grant,
        } => {
            start_cfg.params.mode = Some(mode);
            session_grant
        }
        BotStartAccess::Missing(spec) => {
            let waiting = server
                .orchestration
                .access
                .raise_or_join(&server, &caller_tid, *spec)?;
            return Ok(StartOutcome::Waiting(waiting));
        }
    };
    launch_worker(
        &server,
        &caller,
        params,
        project,
        slot,
        start_cfg,
        session_grant,
    )
    .await
}

async fn launch_worker(
    server: &Arc<Server>,
    caller: &SessionCaller,
    params: SessionStartParams,
    project: KnownProject,
    slot: DispatchReservation,
    start_cfg: StartConfig,
    session_grant: Option<(String, String)>,
) -> Result<StartOutcome, String> {
    let want_worktree = params.worktree.unwrap_or_else(|| caller.bot_id().is_some());
    let requested_model = start_cfg.params.model.clone();
    let (cwd, branch, created_wt_path) = create_optional_worktree(
        server,
        caller,
        &project.path,
        want_worktree,
        params.base_branch.clone(),
    )
    .await?;
    let caller_tid = ThreadId(caller.session_id.clone());
    let origin = SessionOrigin {
        session_id: caller.session_id.clone(),
        bot_id: caller.bot_id().map(str::to_owned),
    };
    let requester = NoticeRequester {
        session_id: caller_tid.clone(),
        bot_id: origin.bot_id.clone(),
    };
    let started = async {
        let (tid, live) = start_headless_worker(
            server,
            &start_cfg.runtime,
            cwd.clone(),
            start_cfg.params,
            Some(origin),
        )
        .await?;
        slot.link_target(&tid);
        send_first_or_rollback(
            server,
            &tid,
            &live,
            params.title.clone(),
            params.prompt.clone(),
            requester,
            session_grant,
        )
        .await?;
        Ok::<_, String>((tid, live))
    }
    .await;
    let (worker_thread, worker_live) = match started {
        Ok(pair) => pair,
        Err(err) => {
            #[cfg(feature = "workspace")]
            if let Some(path) = created_wt_path.as_deref() {
                rollback_created_worktree(&server.home, path).await;
            }
            #[cfg(not(feature = "workspace"))]
            let _ = &created_wt_path;
            return Err(err);
        }
    };
    let model = core_model_id(&worker_live.runtime, lock(&worker_live.projection).core())
        .or(requested_model);
    record_caller_started(
        server,
        &caller_tid,
        &worker_thread,
        &params,
        &project,
        &start_cfg.runtime,
        branch.as_deref(),
    );
    server.notify("sessions/changed", Value::Null);
    server.arm_headless_idle_close(&worker_thread, &worker_live);
    drop(slot);
    let result = SessionStartResult {
        session_id: worker_thread.0,
        title: params.title,
        project: project.name,
        cwd: cwd.display().to_string(),
        runtime: start_cfg.runtime,
        model,
        branch,
    };
    Ok(StartOutcome::Started(result, cwd))
}

async fn prepare_start(
    server: &Server,
    caller: &SessionCaller,
    project_query: Option<&str>,
    want_worktree: bool,
) -> Result<(KnownProject, Option<(BotRecord, &'static str)>), String> {
    let home = server.home.clone();
    let caller_owned = caller.clone();
    let query = project_query.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let bot_and_default = load_caller_bot(&home, caller_owned.bot_id())?
            .map(|bot| (bot, host_default_permission_mode(&home)));
        let projects = collect_known_projects(&home, Some(&caller_owned));
        let project =
            resolve_target_project(projects, query.as_deref(), caller_owned.bot_id().is_some())?;
        if want_worktree && !is_git_repo(&project.path) {
            return Err(format!(
                "project '{}' ({}) is not a Git repository; worktree cannot be created",
                project.name, project.raw_path
            ));
        }
        Ok((project, bot_and_default))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn resolve_target_project(
    projects: Vec<KnownProject>,
    query: Option<&str>,
    require_explicit: bool,
) -> Result<KnownProject, String> {
    let Some(needle) = query else {
        if require_explicit {
            return Err("'project' is required for Bot sessions".into());
        }
        return projects
            .into_iter()
            .find(|p| p.current)
            .ok_or_else(|| "current session project directory does not exist".into());
    };
    let query_path = Path::new(needle);
    if query_path.is_absolute() {
        let key = canonical_key(query_path);
        return projects
            .into_iter()
            .find(|p| paths_same(&p.key, &key) || p.raw_path == needle)
            .ok_or_else(|| format!("project '{needle}' is not in session_targets"));
    }
    let mut matches: Vec<KnownProject> = projects
        .into_iter()
        .filter(|p| p.name.eq_ignore_ascii_case(needle))
        .collect();
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(format!("project '{needle}' is not in session_targets")),
        _ => Err(format!(
            "project name '{needle}' is ambiguous; pass its absolute path from session_targets"
        )),
    }
}

fn record_caller_started(
    server: &Server,
    caller_tid: &ThreadId,
    worker_thread: &ThreadId,
    params: &SessionStartParams,
    project: &KnownProject,
    runtime: &str,
    branch: Option<&str>,
) {
    let Ok(caller_live) = server.live(caller_tid) else {
        return;
    };
    let title = params
        .title
        .clone()
        .or_else(|| compact_preview(&params.prompt))
        .unwrap_or_default();
    caller_live.inbox.record_started(SessionStarted {
        id: ItemId(tiechui_session::new_id()),
        session_id: worker_thread.clone(),
        title,
        runtime: runtime.to_owned(),
        project: project.name.clone(),
        project_path: project.raw_path.clone(),
        branch: branch.map(str::to_owned),
        bot_id: None,
    });
}

pub(super) async fn exec_send(
    server: &Arc<Server>,
    caller: &SessionCaller,
    target_id: &str,
    message: &str,
    interrupt: bool,
) -> Result<String, String> {
    let caller_tid = ThreadId(caller.session_id.clone());
    let caller_live = server.live(&caller_tid).map_err(|e| e.message)?;
    if target_id == caller.session_id {
        return Err(format!("refusing to send to current session {target_id}"));
    }
    let target_tid = ThreadId(target_id.to_owned());
    let prepared = prepare_send(server, caller, &caller_live, &target_tid).await?;
    let text = format!("{}\n{message}", prepared.prefix);
    let server_owned = Arc::clone(server);
    let caller_owned = caller.clone();
    let report = tokio::spawn(async move {
        run_send_detached(
            server_owned,
            caller_owned,
            prepared,
            target_tid,
            text,
            interrupt,
        )
        .await
    })
    .await
    .map_err(|e| format!("session_send task failed: {e}"))??;
    to_compact_json(&SessionSendResult {
        session_id: target_id.to_owned(),
        delivered: report.delivered,
        pending: report.pending.then_some(true),
    })
}

async fn run_send_detached(
    server: Arc<Server>,
    caller: SessionCaller,
    prepared: PreparedSend,
    target_tid: ThreadId,
    text: String,
    interrupt: bool,
) -> Result<DeliveryReport, String> {
    let _slot = prepared
        .dispatched_by_caller
        .then(|| {
            server
                .orchestration
                .limiter
                .reserve(&server, &caller.session_id, Some(&target_tid))
        })
        .transpose()?;
    let requester = prepared.wants_notice.then(|| NoticeRequester {
        session_id: ThreadId(caller.session_id.clone()),
        bot_id: caller.bot_id().map(str::to_owned),
    });
    let (live, opened_by_us) =
        ensure_target_open_at_path(&server, &target_tid, prepared.target_path).await?;
    let res = send_tracked(
        &server,
        &caller.session_id,
        &target_tid,
        &live,
        text,
        interrupt,
        requester,
    )
    .await;
    if opened_by_us {
        server.arm_headless_idle_close(&target_tid, &live);
    }
    let report = res?;
    server.notify("sessions/changed", Value::Null);
    Ok(report)
}

pub(super) struct PreparedSend {
    pub(super) target_path: PathBuf,
    dispatched_by_caller: bool,
    wants_notice: bool,
    prefix: String,
}

pub(super) async fn prepare_send(
    server: &Server,
    caller: &SessionCaller,
    caller_live: &Live,
    target_tid: &ThreadId,
) -> Result<PreparedSend, String> {
    let caller_mode = caller_live.permission_mode();
    let caller_path = caller_live.path.clone();
    let caller_first_user = caller
        .bot_id()
        .is_none()
        .then(|| first_user_in_core(lock(&caller_live.projection).core()))
        .flatten();
    let target_live = server.live(target_tid).ok().map(|live| {
        (
            live.path.clone(),
            live.cwd.clone(),
            live.origin.clone(),
            live.permission_mode(),
        )
    });
    let home = server.home.clone();
    let caller_owned = caller.clone();
    let target_id = target_tid.0.clone();
    tokio::task::spawn_blocking(move || {
        let cancel = CancellationToken::new();
        let prefix = match load_caller_bot(&home, caller_owned.bot_id())? {
            Some(bot) => format!("[来自 Bot {}]", bot.name),
            None => {
                let meta_title = tiechui_session::meta(&caller_path)
                    .ok()
                    .and_then(|meta| meta.title);
                let title =
                    resolve_display_title(meta_title.as_deref(), caller_first_user.as_deref());
                format!("[来自会话「{title}」]")
            }
        };
        validate_send_target_sync(
            &home,
            &caller_owned,
            &caller_mode,
            &target_id,
            target_live,
            prefix,
            &cancel,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

fn load_send_target_sync(
    home: &Path,
    target_id: &str,
    target_live: Option<(PathBuf, PathBuf, Option<SessionOrigin>, String)>,
    cancel: &CancellationToken,
) -> Result<(PathBuf, PathBuf, Option<SessionOrigin>, String), String> {
    if let Some(live) = target_live {
        return Ok(live);
    }
    let path = find_session_file_sync(home, target_id, cancel)?;
    let header = tiechui_session::read_header(&path).map_err(|e| e.to_string())?;
    let mode = closed_target_permission_mode_at_path(home, &path, cancel)?.to_owned();
    Ok((path, header.cwd, header.origin, mode))
}

pub(super) fn check_control_origin(
    caller: &SessionCaller,
    origin: Option<&SessionOrigin>,
    target_id: &str,
) -> Result<bool, String> {
    let dispatched_by_caller = origin.is_some_and(|o| o.session_id == caller.session_id);
    if caller.bot_id().is_none() && !dispatched_by_caller {
        return Err(format!(
            "session {target_id} was not dispatched by this session"
        ));
    }
    Ok(dispatched_by_caller)
}

fn validate_send_target_sync(
    home: &Path,
    caller: &SessionCaller,
    caller_mode: &str,
    target_id: &str,
    target_live: Option<(PathBuf, PathBuf, Option<SessionOrigin>, String)>,
    prefix: String,
    cancel: &CancellationToken,
) -> Result<PreparedSend, String> {
    let (target_path, target_cwd, origin, target_mode) =
        load_send_target_sync(home, target_id, target_live, cancel)?;
    let dispatched_by_caller = check_control_origin(caller, origin.as_ref(), target_id)?;
    let meta = tiechui_session::meta(&target_path).map_err(|e| e.to_string())?;
    if meta.archived_at.is_some() {
        return Err(format!("session {target_id} is archived"));
    }
    check_send_permission_mode(target_id, Some(caller_mode), &target_mode)?;
    let wants_notice = is_dispatched_by(caller, origin.as_ref())
        || caller
            .bot_id()
            .is_some_and(|bid| worktree_owner_bot_id(home, &target_cwd).as_deref() == Some(bid));
    Ok(PreparedSend {
        target_path,
        dispatched_by_caller,
        wants_notice,
        prefix,
    })
}

#[cfg(test)]
#[path = "orchestration_dispatch_tests.rs"]
mod tests;
