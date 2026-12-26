use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde::Serialize;
use serde_json::Value;
use tiechui_core::SessionProjection;
use tiechui_protocol::app::{BotRecord, LiveState};
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, BotGrant, BotProjectEntry, DEFAULT_RUNTIME, Event, EventKind,
    Item, KnownItem, ModelInfo, NOTIFICATION_KIND, PLAN_EVENT, PlanStepStatus, RuntimeModelOptions,
    SessionPlanView, ThinkingLevel, ThreadId, Turn, TurnId, rpc,
};
use tiechui_runtime::PermissionRank;
use tiechui_session::{SessionOrigin, SessionStore, Summary};
use tokio_util::sync::CancellationToken;

use super::bot_sessions::{
    bot_id_for_cwd, compact_preview, find_session_file_sync, first_user_in_turns,
    fold_snapshot_events, live_state_name, resolve_display_title, summarize_item, turn_status_name,
    user_content_text,
};
use super::projection::Projection;
use super::{
    Live, Server, builtin_mcp, lock, orchestration_access, orchestration_control,
    orchestration_dispatch, orchestration_notices,
};
use crate::session_tools::{CallerKind, SessionAction, SessionCaller, SessionToolHost};

const KB: usize = 1024;
const LATEST_REPLY_MAX_BYTES: usize = 20 * KB;
const OTHER_TEXT_MAX_BYTES: usize = 4 * KB;
const TURN_STEPS_MAX_BYTES: usize = 4 * KB;
const PAGE_JSON_MAX_BYTES: usize = 32 * KB;
const CHUNK_TEXT_MAX_BYTES: usize = 20 * KB;

pub(super) struct SessionOrchestrationHub {
    server: Weak<Server>,
    pub(super) limiter: orchestration_dispatch::DispatchLimiter,
    pub(super) notices: orchestration_notices::NoticeTracker,
    pub(super) access: orchestration_access::AccessRegistry,
}

impl SessionOrchestrationHub {
    pub(super) fn new(server: Weak<Server>) -> Arc<Self> {
        Arc::new(Self {
            server: server.clone(),
            limiter: orchestration_dispatch::DispatchLimiter::default(),
            notices: orchestration_notices::NoticeTracker::new(server),
            access: orchestration_access::AccessRegistry::default(),
        })
    }

    pub(super) fn try_answer_access(
        &self,
        thread_id: &ThreadId,
        approval_id: &ApprovalId,
        decision: &ApprovalDecision,
    ) -> Result<bool, rpc::Error> {
        let Some(server) = self.server.upgrade() else {
            return Ok(false);
        };
        self.access
            .try_answer(&server, thread_id, approval_id, decision)
    }

    pub(super) fn withdraw_access(
        &self,
        thread_id: &ThreadId,
        projection: Option<&Mutex<Projection>>,
    ) {
        if let Some(server) = self.server.upgrade() {
            self.access.withdraw_session(&server, thread_id, projection);
        }
    }
}

#[tiechui_module_api::async_trait]
impl SessionToolHost for SessionOrchestrationHub {
    async fn execute(
        &self,
        caller: SessionCaller,
        action: SessionAction,
    ) -> Result<String, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        server.touch();
        match action {
            SessionAction::Targets { runtime } => {
                exec_targets(&server, &caller, runtime.as_deref()).await
            }
            SessionAction::List {
                project,
                dispatched_only,
                limit,
                cursor,
            } => {
                exec_list(
                    &server,
                    &caller,
                    project.as_deref(),
                    dispatched_only,
                    limit,
                    cursor.as_deref(),
                )
                .await
            }
            SessionAction::Read {
                session_id,
                limit,
                before,
                turn_id,
                offset,
            } => {
                exec_read(
                    &server,
                    &session_id,
                    limit,
                    before.as_deref(),
                    turn_id.as_deref(),
                    offset,
                )
                .await
            }
            SessionAction::Start(params) => {
                orchestration_dispatch::exec_start(&server, &caller, *params).await
            }
            SessionAction::Send {
                session_id,
                message,
                interrupt,
            } => {
                orchestration_dispatch::exec_send(
                    &server,
                    &caller,
                    &session_id,
                    &message,
                    interrupt,
                )
                .await
            }
            SessionAction::Stop {
                session_id,
                cascade,
            } => orchestration_control::exec_stop(&server, &caller, &session_id, cascade).await,
            SessionAction::SwitchRuntime(params) => {
                orchestration_control::exec_switch_runtime(&server, &caller, *params).await
            }
            SessionAction::HandoffToBot(params) => {
                orchestration_dispatch::exec_handoff(&server, &caller, *params).await
            }
        }
    }
}

#[derive(Serialize)]
struct TargetsOverview {
    projects: Vec<TargetProject>,
    runtimes: Vec<TargetRuntime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bots: Option<Vec<TargetBot>>,
}

#[derive(Serialize)]
struct TargetBot {
    name: String,
    id: String,
    paused: bool,
}

#[derive(Serialize)]
struct TargetProject {
    name: String,
    path: String,
    git: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<String>,
}

#[derive(Clone)]
pub(super) struct KnownProject {
    pub(super) name: String,
    pub(super) path: PathBuf,
    pub(super) raw_path: String,
    pub(super) key: PathBuf,
    pub(super) current: bool,
}

#[derive(Serialize)]
struct TargetRuntime {
    id: String,
    label: String,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize)]
struct TargetsRuntimeModels {
    runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model: Option<String>,
    models: Vec<TargetModel>,
}

#[derive(Serialize)]
struct TargetModel {
    id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    thinking_levels: Vec<ThinkingLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_options: Option<TargetModelOptions>,
}

#[derive(Serialize)]
struct TargetModelOptions {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    efforts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_effort: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    service_tiers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_service_tier: Option<String>,
}

async fn exec_targets(
    server: &Server,
    caller: &SessionCaller,
    runtime: Option<&str>,
) -> Result<String, String> {
    if let Some(rt) = runtime {
        return exec_targets_runtime(server, rt).await;
    }
    let home = server.home.clone();
    let caller_owned = caller.clone();
    let (projects, bots) =
        tokio::task::spawn_blocking(move || collect_targets_overview(&home, &caller_owned))
            .await
            .map_err(|e| e.to_string())?;
    let runtimes = server
        .runtimes
        .list()
        .await
        .into_iter()
        .map(|info| TargetRuntime {
            id: info.id,
            label: info.label,
            available: info.available,
            reason: (!info.available).then_some(info.reason).flatten(),
        })
        .collect();
    to_compact_json(&TargetsOverview {
        projects,
        runtimes,
        bots,
    })
}

async fn exec_targets_runtime(server: &Server, runtime: &str) -> Result<String, String> {
    let result = server
        .load_runtime_models(runtime, false)
        .await
        .map_err(|e| e.message)?;
    let is_native = runtime == DEFAULT_RUNTIME;
    let models = result
        .models
        .into_iter()
        .map(|m| to_target_model(is_native, m))
        .collect();
    let default_model = result.default_model.filter(|s| !s.is_empty());
    to_compact_json(&TargetsRuntimeModels {
        runtime: result.runtime,
        default_model,
        models,
    })
}

fn to_target_model(is_native: bool, info: ModelInfo) -> TargetModel {
    let id = if is_native {
        builtin_mcp::format_model_label(&info)
    } else {
        info.id
    };
    let thinking_levels = if is_native {
        info.thinking_levels
    } else {
        Vec::new()
    };
    let runtime_options = if is_native {
        None
    } else {
        info.runtime_options
            .and_then(|opts| compact_model_options(*opts))
    };
    TargetModel {
        id,
        thinking_levels,
        runtime_options,
    }
}

fn compact_model_options(opts: RuntimeModelOptions) -> Option<TargetModelOptions> {
    let efforts: Vec<String> = opts.efforts.into_iter().map(|o| o.value).collect();
    let service_tiers: Vec<String> = opts.service_tiers.into_iter().map(|o| o.value).collect();
    if efforts.is_empty() && service_tiers.is_empty() {
        return None;
    }
    Some(TargetModelOptions {
        efforts,
        default_effort: opts.default_effort,
        service_tiers,
        default_service_tier: opts.default_service_tier,
    })
}

fn collect_target_grants(
    home: &Path,
    caller: &SessionCaller,
    known_bots: &[BotRecord],
) -> Option<Vec<Vec<(PathBuf, PermissionRank)>>> {
    let bot_ids: Vec<&str> = match &caller.kind {
        CallerKind::Bot { bot_id } => vec![bot_id.as_str()],
        CallerKind::Handoff {
            bot_id,
            from_bot_id,
        } => {
            if !known_bots.iter().any(|b| b.id == *from_bot_id) {
                return None;
            }
            vec![bot_id.as_str(), from_bot_id.as_str()]
        }
        CallerKind::Ordinary | CallerKind::Dispatched => return None,
    };
    let lists = bot_ids
        .into_iter()
        .map(|id| {
            load_bot_project_grants(home, id)
                .into_iter()
                .map(|g| {
                    (
                        canonical_key(Path::new(&g.project_path)),
                        PermissionRank::parse(Some(&g.permission_mode)),
                    )
                })
                .collect()
        })
        .collect();
    Some(lists)
}

fn effective_target_access(
    grant_lists: Option<&[Vec<(PathBuf, PermissionRank)>]>,
    project_key: &Path,
) -> Option<String> {
    let lists = grant_lists?;
    let mut lowest: Option<PermissionRank> = None;
    for grants in lists {
        let rank = grants
            .iter()
            .find(|(key, _)| paths_same(key, project_key))
            .map(|(_, rank)| *rank)?;
        lowest = Some(lowest.map_or(rank, |prev| prev.min(rank)));
    }
    lowest.map(|r| r.as_str().to_owned())
}

fn collect_targets_overview(
    home: &Path,
    caller: &SessionCaller,
) -> (Vec<TargetProject>, Option<Vec<TargetBot>>) {
    let known_bots = list_known_bots(home);
    let grant_lists = collect_target_grants(home, caller, &known_bots);
    let projects = collect_known_projects(home, Some(caller))
        .into_iter()
        .map(|entry| TargetProject {
            name: entry.name,
            path: entry.raw_path,
            git: is_git_repo(&entry.path),
            current: entry.current.then_some(true),
            access: effective_target_access(grant_lists.as_deref(), &entry.key),
        })
        .collect();
    let bots = match &caller.kind {
        CallerKind::Bot { bot_id } => Some(
            known_bots
                .into_iter()
                .filter(|b| b.id != *bot_id)
                .map(|b| TargetBot {
                    name: b.name,
                    id: b.id,
                    paused: b.paused,
                })
                .collect(),
        ),
        CallerKind::Handoff { .. } | CallerKind::Ordinary | CallerKind::Dispatched => None,
    };
    (projects, bots)
}

pub(super) fn collect_known_projects(
    home: &Path,
    caller: Option<&SessionCaller>,
) -> Vec<KnownProject> {
    let caller_root = caller.and_then(|c| match c.kind {
        CallerKind::Bot { .. } | CallerKind::Handoff { .. } => None,
        CallerKind::Ordinary | CallerKind::Dispatched => Some(resolve_project_root(home, &c.cwd)),
    });
    let caller_key = caller_root.as_deref().map(canonical_key);
    let mut projects = Vec::new();
    let mut marked_current = false;
    for entry in load_open_projects(home) {
        marked_current |= push_synced_project(entry, caller_key.as_deref(), &mut projects);
    }
    if !marked_current && let Some(root) = caller_root.filter(|p| p.is_dir()) {
        let key = caller_key.unwrap_or_else(|| canonical_key(&root));
        projects.push(KnownProject {
            name: dir_display_name(&root),
            raw_path: root.display().to_string(),
            path: root,
            key,
            current: true,
        });
    }
    projects
}

fn push_synced_project(
    entry: BotProjectEntry,
    caller_key: Option<&Path>,
    projects: &mut Vec<KnownProject>,
) -> bool {
    let path = PathBuf::from(&entry.path);
    let key = canonical_key(&path);
    if projects.iter().any(|prev| paths_same(&prev.key, &key)) {
        return false;
    }
    let current = caller_key.is_some_and(|ck| paths_same(&key, ck));
    projects.push(KnownProject {
        name: entry.name,
        path,
        raw_path: entry.path,
        key,
        current,
    });
    current
}

#[cfg(feature = "workspace")]
fn load_bot_project_grants(home: &Path, bot_id: &str) -> Vec<BotGrant> {
    tiechui_workspace::list_bot_project_grants(home, bot_id).unwrap_or_default()
}

#[cfg(not(feature = "workspace"))]
fn load_bot_project_grants(_home: &Path, _bot_id: &str) -> Vec<BotGrant> {
    Vec::new()
}

#[cfg(feature = "workspace")]
fn load_open_projects(home: &Path) -> Vec<BotProjectEntry> {
    tiechui_workspace::load_bot_open_projects(home).unwrap_or_default()
}

#[cfg(not(feature = "workspace"))]
fn load_open_projects(_home: &Path) -> Vec<BotProjectEntry> {
    Vec::new()
}

#[cfg(feature = "workspace")]
pub(super) fn list_known_bots(home: &Path) -> Vec<BotRecord> {
    tiechui_workspace::list_bots(home).unwrap_or_default()
}

#[cfg(not(feature = "workspace"))]
pub(super) fn list_known_bots(_home: &Path) -> Vec<BotRecord> {
    Vec::new()
}

#[cfg(feature = "workspace")]
pub(super) fn resolve_project_root(home: &Path, cwd: &Path) -> PathBuf {
    tiechui_workspace::worktree_project_root(home, cwd).unwrap_or_else(|| cwd.to_path_buf())
}

#[cfg(not(feature = "workspace"))]
pub(super) fn resolve_project_root(_home: &Path, cwd: &Path) -> PathBuf {
    cwd.to_path_buf()
}

#[cfg(feature = "workspace")]
pub(super) fn is_path_within(candidate: &Path, base: &Path) -> bool {
    tiechui_workspace::is_path_within(candidate, base)
}

#[cfg(not(feature = "workspace"))]
pub(super) fn is_path_within(candidate: &Path, base: &Path) -> bool {
    candidate.starts_with(base)
}

#[cfg(feature = "workspace")]
pub(super) fn is_under_bots_root(home: &Path, cwd: &Path) -> bool {
    tiechui_workspace::is_under_bots_root(home, cwd)
}

#[cfg(not(feature = "workspace"))]
pub(super) fn is_under_bots_root(_home: &Path, _cwd: &Path) -> bool {
    false
}

#[cfg(feature = "workspace")]
pub(super) fn worktree_owner_bot_id(home: &Path, cwd: &Path) -> Option<String> {
    tiechui_workspace::session_worktree(home, cwd).and_then(|wt| wt.owner_bot_id)
}

#[cfg(not(feature = "workspace"))]
pub(super) fn worktree_owner_bot_id(_home: &Path, _cwd: &Path) -> Option<String> {
    None
}

#[cfg(feature = "workspace")]
pub(super) fn is_git_repo(path: &Path) -> bool {
    tiechui_workspace::is_git_worktree(path)
}

#[cfg(not(feature = "workspace"))]
pub(super) fn is_git_repo(path: &Path) -> bool {
    path.ancestors().any(|dir| dir.join(".git").exists())
}

pub(super) fn canonical_key(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(feature = "workspace")]
pub(super) fn paths_same(left: &Path, right: &Path) -> bool {
    tiechui_workspace::paths_equal(left, right)
}

#[cfg(not(feature = "workspace"))]
pub(super) fn paths_same(left: &Path, right: &Path) -> bool {
    left == right
}

pub(super) fn dir_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}

#[derive(Serialize)]
struct SessionListResponse {
    sessions: Vec<SessionListItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct SessionListItem {
    session_id: String,
    title: String,
    project: String,
    cwd: String,
    runtime: String,
    state: String,
    modified: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    bot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatched_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatched_by_you: Option<bool>,
}

struct LiveListMeta {
    session_id: String,
    path: PathBuf,
    cwd: PathBuf,
    runtime: String,
    state: LiveState,
    first_user: Option<String>,
    latest_ts: Option<u64>,
}

struct SessionLocation {
    project: String,
    root_key: Option<PathBuf>,
    bot_id: Option<String>,
}

struct ListContext<'a> {
    home: &'a Path,
    caller: &'a SessionCaller,
    bots: &'a [BotRecord],
    projects: &'a [KnownProject],
    filter: Option<ProjectFilter>,
    dispatched_only: bool,
    locations: HashMap<PathBuf, SessionLocation>,
}

enum ProjectFilter {
    Roots(Vec<PathBuf>),
    Name(String),
}

impl ProjectFilter {
    fn resolve(query: &str, projects: &[KnownProject]) -> Self {
        let query_path = Path::new(query);
        if query_path.is_absolute() {
            return Self::Roots(vec![canonical_key(query_path)]);
        }
        let roots: Vec<PathBuf> = projects
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case(query))
            .map(|p| p.key.clone())
            .collect();
        if !roots.is_empty() {
            return Self::Roots(roots);
        }
        Self::Name(query.to_owned())
    }

    fn matches(&self, loc: &SessionLocation) -> bool {
        match self {
            Self::Roots(roots) => loc
                .root_key
                .as_deref()
                .is_some_and(|key| roots.iter().any(|r| paths_same(r, key))),
            Self::Name(name) => loc.project.eq_ignore_ascii_case(name),
        }
    }
}

struct ListQuery {
    project: Option<String>,
    dispatched_only: bool,
    limit: usize,
    cursor: Option<(u64, String)>,
}

async fn exec_list(
    server: &Server,
    caller: &SessionCaller,
    project: Option<&str>,
    dispatched_only: bool,
    limit: usize,
    cursor: Option<&str>,
) -> Result<String, String> {
    let query = ListQuery {
        project: project.map(str::to_owned),
        dispatched_only,
        limit,
        cursor: cursor.map(parse_list_cursor).transpose()?,
    };
    let live_metas = snapshot_live_list_metas(server);
    let home = server.home.clone();
    let caller_owned = caller.clone();
    let response = tokio::task::spawn_blocking(move || {
        build_list_response(&home, &caller_owned, live_metas, query)
    })
    .await
    .map_err(|e| e.to_string())??;
    to_compact_json(&response)
}

fn snapshot_live_list_metas(server: &Server) -> Vec<LiveListMeta> {
    lock(&server.sessions)
        .iter()
        .filter(|(_, live)| !live.shutdown.is_cancelled())
        .map(|(thread_id, live)| {
            let proj = lock(&live.projection);
            let core = proj.core();
            LiveListMeta {
                session_id: thread_id.0.clone(),
                path: live.path.clone(),
                cwd: live.cwd.clone(),
                runtime: live.runtime.clone(),
                state: core.state(),
                first_user: first_user_in_core(core),
                latest_ts: latest_ts_in_core(core),
            }
        })
        .collect()
}

pub(super) fn first_user_in_core(core: &SessionProjection) -> Option<String> {
    first_user_in_turns(core.completed_turns())
        .or_else(|| core.open_turn_events().iter().find_map(first_user_in_event))
}

fn first_user_in_event(event: &Event) -> Option<String> {
    match &event.event {
        EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn } => {
            first_user_in_turns(std::slice::from_ref(turn))
        }
        EventKind::ItemStarted { item, .. } | EventKind::ItemCompleted { item, .. } => match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => {
                compact_preview(&user_content_text(content))
            }
            _ => None,
        },
        _ => None,
    }
}

fn latest_ts_in_core(core: &SessionProjection) -> Option<u64> {
    for event in core.open_turn_events() {
        if let EventKind::TurnStarted { turn } = &event.event {
            return Some(turn.started_at);
        }
    }
    core.completed_turns()
        .last()
        .map(|turn| turn.ended_at.unwrap_or(turn.started_at))
}

fn build_list_response(
    home: &Path,
    caller: &SessionCaller,
    live_metas: Vec<LiveListMeta>,
    query: ListQuery,
) -> Result<SessionListResponse, String> {
    let cancel = CancellationToken::new();
    let bots = list_known_bots(home);
    let projects = collect_known_projects(home, Some(caller));
    let mut ctx = ListContext {
        home,
        caller,
        bots: &bots,
        projects: &projects,
        filter: query
            .project
            .as_deref()
            .map(|q| ProjectFilter::resolve(q, &projects)),
        dispatched_only: query.dispatched_only,
        locations: HashMap::new(),
    };
    let (summaries, _) =
        tiechui_session::summaries_without_text(home, None, &cancel).map_err(|e| e.to_string())?;
    let items = collect_list_entries(&mut ctx, live_metas, &summaries);
    Ok(paginate_list_entries(items, query.limit, query.cursor))
}

fn collect_list_entries(
    ctx: &mut ListContext<'_>,
    live_metas: Vec<LiveListMeta>,
    summaries: &[Summary],
) -> Vec<SessionListItem> {
    let summary_by_id: HashMap<&str, &Summary> = summaries
        .iter()
        .map(|s| (s.header.id.as_str(), s))
        .collect();
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for live in live_metas {
        seen.insert(live.session_id.clone());
        let persisted = summary_by_id.get(live.session_id.as_str()).copied();
        if let Some(item) = build_live_list_entry(ctx, live, persisted) {
            items.push(item);
        }
    }
    for sum in summaries {
        if sum.meta.archived_at.is_none()
            && seen.insert(sum.header.id.clone())
            && let Some(item) = build_closed_list_entry(ctx, sum)
        {
            items.push(item);
        }
    }
    items
}

fn paginate_list_entries(
    mut items: Vec<SessionListItem>,
    limit: usize,
    cursor: Option<(u64, String)>,
) -> SessionListResponse {
    items.sort_by(|a, b| {
        Reverse(a.modified)
            .cmp(&Reverse(b.modified))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    if let Some((cursor_mod, cursor_id)) = cursor {
        items.retain(|item| {
            (Reverse(item.modified), item.session_id.as_str())
                > (Reverse(cursor_mod), cursor_id.as_str())
        });
    }
    let has_more = items.len() > limit;
    items.truncate(limit);
    let next_cursor = has_more
        .then(|| {
            items
                .last()
                .map(|last| encode_list_cursor(last.modified, &last.session_id))
        })
        .flatten();
    SessionListResponse {
        sessions: items,
        next_cursor,
    }
}

fn build_live_list_entry(
    ctx: &mut ListContext<'_>,
    live: LiveListMeta,
    persisted: Option<&Summary>,
) -> Option<SessionListItem> {
    let meta = persisted
        .map(|s| s.meta.clone())
        .or_else(|| tiechui_session::meta(&live.path).ok())
        .unwrap_or_default();
    if meta.archived_at.is_some() {
        return None;
    }
    let header = persisted
        .map(|s| s.header.clone())
        .or_else(|| tiechui_session::read_header(&live.path).ok());
    let first_msg = live
        .first_user
        .or_else(|| persisted.map(|s| s.first_message.clone()));
    let modified = persisted
        .map(|s| s.modified)
        .into_iter()
        .chain(live.latest_ts)
        .max()
        .unwrap_or_else(|| header.as_ref().map_or(0, |h| h.created_at));
    assemble_list_entry(
        ctx,
        ListEntrySource {
            session_id: live.session_id,
            title: resolve_display_title(meta.title.as_deref(), first_msg.as_deref()),
            cwd: &live.cwd,
            runtime: live.runtime,
            state: live_state_name(live.state).into(),
            modified,
            origin: header.as_ref().and_then(|h| h.origin.as_ref()),
        },
    )
}

fn build_closed_list_entry(ctx: &mut ListContext<'_>, sum: &Summary) -> Option<SessionListItem> {
    let runtime = sum
        .effective_runtime()
        .unwrap_or(DEFAULT_RUNTIME)
        .to_owned();
    assemble_list_entry(
        ctx,
        ListEntrySource {
            session_id: sum.header.id.clone(),
            title: resolve_display_title(sum.meta.title.as_deref(), Some(&sum.first_message)),
            cwd: &sum.header.cwd,
            runtime,
            state: "closed".into(),
            modified: sum.modified,
            origin: sum.header.origin.as_ref(),
        },
    )
}

struct ListEntrySource<'a> {
    session_id: String,
    title: String,
    cwd: &'a Path,
    runtime: String,
    state: String,
    modified: u64,
    origin: Option<&'a SessionOrigin>,
}

fn assemble_list_entry(
    ctx: &mut ListContext<'_>,
    src: ListEntrySource<'_>,
) -> Option<SessionListItem> {
    let by_you = is_dispatched_by(ctx.caller, src.origin);
    if ctx.dispatched_only && !by_you {
        return None;
    }
    let loc = ctx
        .locations
        .entry(src.cwd.to_path_buf())
        .or_insert_with(|| resolve_session_location(ctx.home, src.cwd, ctx.projects, ctx.bots));
    if let Some(filter) = &ctx.filter
        && !filter.matches(loc)
    {
        return None;
    }
    Some(SessionListItem {
        session_id: src.session_id,
        title: src.title,
        project: loc.project.clone(),
        cwd: src.cwd.display().to_string(),
        runtime: src.runtime,
        state: src.state,
        modified: src.modified,
        bot_id: loc.bot_id.clone(),
        dispatched_by: src.origin.map(|o| o.session_id.clone()),
        dispatched_by_you: by_you.then_some(true),
    })
}

fn resolve_session_location(
    home: &Path,
    cwd: &Path,
    projects: &[KnownProject],
    bots: &[BotRecord],
) -> SessionLocation {
    if let Some(bid) = bot_id_for_cwd(bots, cwd) {
        let project = bots
            .iter()
            .find(|b| b.id == bid)
            .map(|b| b.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| bid.clone());
        return SessionLocation {
            project,
            root_key: None,
            bot_id: Some(bid),
        };
    }
    let root = resolve_project_root(home, cwd);
    let root_key = canonical_key(&root);
    let project = projects
        .iter()
        .find(|p| paths_same(&p.key, &root_key))
        .map(|p| p.name.clone())
        .unwrap_or_else(|| dir_display_name(&root));
    SessionLocation {
        project,
        root_key: Some(root_key),
        bot_id: worktree_owner_bot_id(home, cwd),
    }
}

pub(super) fn is_dispatched_by(caller: &SessionCaller, origin: Option<&SessionOrigin>) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    if origin.session_id == caller.session_id {
        return true;
    }
    matches!(
        (caller.bot_id(), origin.bot_id.as_deref()),
        (Some(caller_bot), Some(origin_bot)) if caller_bot == origin_bot
    )
}

fn encode_list_cursor(modified: u64, session_id: &str) -> String {
    format!("{modified}:{session_id}")
}

fn parse_list_cursor(raw: &str) -> Result<(u64, String), String> {
    let (ts, id) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid cursor '{raw}'"))?;
    let modified = ts
        .parse::<u64>()
        .map_err(|_| format!("invalid cursor '{raw}'"))?;
    if id.is_empty() {
        return Err(format!("invalid cursor '{raw}'"));
    }
    Ok((modified, id.to_owned()))
}

#[derive(Default)]
struct PlanTracker {
    plans: Vec<SessionPlanView>,
}

impl PlanTracker {
    fn apply_item(&mut self, item: &Item) {
        let Item::Custom { kind, payload } = item else {
            return;
        };
        let Some(plan) = (kind == PLAN_EVENT)
            .then(|| payload.get("data"))
            .flatten()
            .and_then(|d| serde_json::from_value::<SessionPlanView>(d.clone()).ok())
            .filter(|p| p.agent_id.is_none())
        else {
            return;
        };
        self.plans.retain(|prev| !prev.same_scope(&plan));
        if !plan.steps.is_empty() {
            self.plans.push(plan);
        }
    }

    fn open_steps(&self) -> Option<u64> {
        let count = self
            .plans
            .iter()
            .flat_map(|plan| &plan.steps)
            .filter(|step| {
                matches!(
                    step.status,
                    PlanStepStatus::Pending | PlanStepStatus::InProgress
                )
            })
            .count() as u64;
        (count > 0).then_some(count)
    }
}

pub(super) fn count_open_steps(visit: impl FnOnce(&mut &mut dyn FnMut(&Item))) -> Option<u64> {
    let mut tracker = PlanTracker::default();
    let mut apply = |item: &Item| tracker.apply_item(item);
    let mut sink: &mut dyn FnMut(&Item) = &mut apply;
    visit(&mut sink);
    tracker.open_steps()
}

#[derive(Serialize)]
struct SessionReadPage {
    session_id: String,
    title: String,
    project: String,
    cwd: String,
    runtime: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_steps: Option<u64>,
    turns: Vec<SessionReadTurn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_before: Option<String>,
}

#[derive(Clone, Serialize)]
struct SessionReadTurn {
    turn_id: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    steps: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct SessionReadChunk {
    session_id: String,
    turn_id: String,
    offset: usize,
    text: String,
    total_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
}

struct LiveReadState {
    path: PathBuf,
    cwd: PathBuf,
    runtime: String,
    state: &'static str,
    active_turn: Option<Turn>,
}

async fn exec_read(
    server: &Server,
    session_id: &str,
    limit: usize,
    before: Option<&str>,
    turn_id: Option<&str>,
    offset: Option<usize>,
) -> Result<String, String> {
    let thread_id = ThreadId(session_id.to_owned());
    let live_state = server
        .live(&thread_id)
        .ok()
        .map(|live| read_live_state(&thread_id, &live));
    let home = server.home.clone();
    let sid = session_id.to_owned();
    let before_owned = before.map(str::to_owned);
    let turn_id_owned = turn_id.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let cancel = CancellationToken::new();
        let path = match &live_state {
            Some(live) => live.path.clone(),
            None => find_session_file_sync(&home, &sid, &cancel)?,
        };
        let store = SessionStore::open_read_only(&path, &cancel).map_err(|e| e.to_string())?;
        let turns = load_merged_turns(
            &store,
            live_state.as_ref().and_then(|l| l.active_turn.clone()),
        );
        if let Some(tid) = turn_id_owned.as_deref() {
            return build_turn_chunk_json(&sid, &turns, tid, offset.unwrap_or(0));
        }
        let bots = list_known_bots(&home);
        let open_steps =
            count_open_steps(|visit| turns.iter().flat_map(|t| &t.items).for_each(visit));
        let header =
            build_read_header(&home, &path, &store, live_state.as_ref(), &bots, open_steps);
        build_turns_page_json(header, &turns, limit, before_owned.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn read_live_state(thread_id: &ThreadId, live: &Live) -> LiveReadState {
    let proj = lock(&live.projection);
    let core = proj.core();
    let active_turn = fold_snapshot_events(core.open_turn_events())
        .pop()
        .map(|mut turn| {
            turn.id = TurnId(stable_turn_id(&thread_id.0, &turn));
            turn
        });
    LiveReadState {
        path: live.path.clone(),
        cwd: live.cwd.clone(),
        runtime: live.runtime.clone(),
        state: live_state_name(core.state()),
        active_turn,
    }
}

fn stable_turn_id(thread_id: &str, turn: &Turn) -> String {
    if is_ephemeral_native_turn_id(thread_id, &turn.id.0)
        && let Some(anchor) = turn_anchor_item_id(&turn.items)
    {
        return anchor.to_owned();
    }
    turn.id.0.clone()
}

fn is_ephemeral_native_turn_id(thread_id: &str, id: &str) -> bool {
    let Some(rest) = id.strip_prefix(thread_id).and_then(|s| s.strip_prefix('-')) else {
        return false;
    };
    let Some((epoch, seq)) = rest.split_once('-') else {
        return false;
    };
    !epoch.is_empty()
        && !seq.is_empty()
        && epoch.bytes().all(|b| b.is_ascii_digit())
        && seq.bytes().all(|b| b.is_ascii_digit())
}

fn turn_anchor_item_id(items: &[Item]) -> Option<&str> {
    for item in items {
        match item {
            Item::Known(KnownItem::UserMessage { id, .. })
            | Item::Known(KnownItem::Compaction { id, .. }) => return Some(&id.0),
            Item::Custom { kind, payload } if kind == NOTIFICATION_KIND => {
                if let Some(id) = payload.get("id").and_then(Value::as_str) {
                    return Some(id);
                }
            }
            _ => {}
        }
    }
    None
}

fn load_merged_turns(store: &SessionStore, active_turn: Option<Turn>) -> Vec<Turn> {
    let mut turns = tiechui_runtime::turns(store);
    if let Some(active) = active_turn {
        if let Some(last) = turns.last_mut().filter(|last| last.id == active.id) {
            *last = active;
        } else {
            turns.push(active);
        }
    }
    turns
}

struct ReadHeader {
    session_id: String,
    meta_title: Option<String>,
    project: String,
    cwd: String,
    runtime: String,
    state: String,
    open_steps: Option<u64>,
}

fn build_read_header(
    home: &Path,
    path: &Path,
    store: &SessionStore,
    live: Option<&LiveReadState>,
    bots: &[BotRecord],
    open_steps: Option<u64>,
) -> ReadHeader {
    let meta = tiechui_session::meta(path).ok().unwrap_or_default();
    let header = store.header();
    let cwd = live.map_or(header.cwd.as_path(), |l| l.cwd.as_path());
    let runtime = live
        .map(|l| l.runtime.clone())
        .or(meta.runtime.clone())
        .or_else(|| tiechui_session::stored_runtime(store))
        .unwrap_or_else(|| DEFAULT_RUNTIME.into());
    let state = live.map_or("closed", |l| l.state).to_owned();
    let projects = collect_known_projects(home, None);
    let loc = resolve_session_location(home, cwd, &projects, bots);
    ReadHeader {
        session_id: header.id.clone(),
        meta_title: meta.title,
        project: loc.project,
        cwd: cwd.display().to_string(),
        runtime,
        state,
        open_steps,
    }
}

fn build_turns_page_json(
    header: ReadHeader,
    turns: &[Turn],
    limit: usize,
    before: Option<&str>,
) -> Result<String, String> {
    let first_user = first_user_in_turns(turns);
    let title = resolve_display_title(header.meta_title.as_deref(), first_user.as_deref());
    let (start_idx, end_idx) = resolve_read_window(turns, limit, before)?;
    let mut page = SessionReadPage {
        session_id: header.session_id,
        title,
        project: header.project,
        cwd: header.cwd,
        runtime: header.runtime,
        state: header.state,
        open_steps: header.open_steps,
        turns: Vec::new(),
        next_before: None,
    };
    if start_idx == end_idx {
        return to_compact_json(&page);
    }
    let selected = select_page_turns(&mut page, turns, start_idx, end_idx, before.is_none())?;
    let oldest_idx = end_idx - selected.len();
    page.next_before = (oldest_idx > 0).then(|| selected[0].turn_id.clone());
    page.turns = selected;
    to_compact_json(&page)
}

fn resolve_read_window(
    turns: &[Turn],
    limit: usize,
    before: Option<&str>,
) -> Result<(usize, usize), String> {
    let end_idx = match before {
        Some(cursor) => turns
            .iter()
            .position(|t| t.id.0 == cursor)
            .ok_or_else(|| format!("unknown before cursor '{cursor}'"))?,
        None => turns.len(),
    };
    Ok((end_idx.saturating_sub(limit), end_idx))
}

fn select_page_turns(
    page: &mut SessionReadPage,
    turns: &[Turn],
    start_idx: usize,
    end_idx: usize,
    is_latest_page: bool,
) -> Result<Vec<SessionReadTurn>, String> {
    let mut selected_rev: Vec<SessionReadTurn> = Vec::new();
    for idx in (start_idx..end_idx).rev() {
        let reply_budget = if is_latest_page && idx + 1 == end_idx {
            LATEST_REPLY_MAX_BYTES
        } else {
            OTHER_TEXT_MAX_BYTES
        };
        let (candidate, raw_reply_len) = build_turn_view(&turns[idx], reply_budget);
        let next_before = (idx > 0).then(|| candidate.turn_id.clone());
        selected_rev.push(candidate);
        let len = page_json_len(page, &selected_rev, next_before)?;
        if len <= PAGE_JSON_MAX_BYTES {
            continue;
        }
        if let Some(only) = selected_rev.pop().filter(|_| selected_rev.is_empty()) {
            let shrunk = shrunk_reply_budget(&only, raw_reply_len, len - PAGE_JSON_MAX_BYTES);
            selected_rev.push(build_turn_view(&turns[idx], shrunk).0);
        }
        break;
    }
    selected_rev.reverse();
    Ok(selected_rev)
}

fn page_json_len(
    page: &mut SessionReadPage,
    selected_rev: &[SessionReadTurn],
    next_before: Option<String>,
) -> Result<usize, String> {
    page.turns = selected_rev.iter().rev().cloned().collect();
    page.next_before = next_before;
    let len = to_compact_json(page)?.len();
    page.turns.clear();
    page.next_before = None;
    Ok(len)
}

fn shrunk_reply_budget(turn: &SessionReadTurn, raw_reply_len: usize, excess: usize) -> usize {
    let current = turn.reply.as_deref().map_or(0, json_escaped_len);
    let extra = if turn.reply_bytes.is_none() {
        format!(",\"reply_bytes\":{raw_reply_len}").len()
    } else {
        0
    };
    current.saturating_sub(excess + extra)
}

fn build_turn_view(turn: &Turn, reply_budget: usize) -> (SessionReadTurn, usize) {
    let last_asst_idx = last_assistant_index(&turn.items);
    let raw_reply = last_asst_idx.and_then(|idx| assistant_text(&turn.items[idx]));
    let raw_reply_len = raw_reply.map_or(0, str::len);
    let (reply, reply_bytes) = match raw_reply {
        Some(raw) => {
            let cut = cut_json_escaped(raw, reply_budget);
            let truncated = cut.len() < raw.len();
            (Some(cut.to_owned()), truncated.then_some(raw.len()))
        }
        None => (None, None),
    };
    let user = collect_turn_user(&turn.items)
        .map(|text| cut_json_escaped(&text, OTHER_TEXT_MAX_BYTES).to_owned());
    let steps = collect_turn_steps(&turn.items, last_asst_idx);
    let error = turn
        .error
        .as_deref()
        .filter(|e| !e.is_empty())
        .map(|e| cut_json_escaped(e, OTHER_TEXT_MAX_BYTES).to_owned());
    (
        SessionReadTurn {
            turn_id: turn.id.0.clone(),
            status: turn_status_name(turn.status).into(),
            user,
            reply,
            reply_bytes,
            steps,
            error,
        },
        raw_reply_len,
    )
}

fn last_assistant_index(items: &[Item]) -> Option<usize> {
    items
        .iter()
        .rposition(|item| assistant_text(item).is_some_and(|text| !text.is_empty()))
}

fn assistant_text(item: &Item) -> Option<&str> {
    match item {
        Item::Known(KnownItem::AssistantMessage { text, .. }) => Some(text.as_str()),
        _ => None,
    }
}

fn collect_turn_user(items: &[Item]) -> Option<String> {
    let parts: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => {
                let text = user_content_text(content);
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn format_turn_step(item: &Item) -> Option<String> {
    let view = summarize_item(item)?;
    let line = if view.summary.is_empty() {
        view.kind
    } else {
        format!("{}: {}", view.kind, view.summary)
    };
    Some(cut_json_escaped(&line, OTHER_TEXT_MAX_BYTES).to_owned())
}

fn json_string_bytes(s: &str) -> usize {
    2 + json_escaped_len(s)
}

fn omitted_steps_line(omitted: usize) -> String {
    if omitted == 1 {
        "... (1 earlier step omitted)".into()
    } else {
        format!("... ({omitted} earlier steps omitted)")
    }
}

fn collect_turn_steps(items: &[Item], last_asst_idx: Option<usize>) -> Vec<String> {
    let all: Vec<String> = items
        .iter()
        .enumerate()
        .filter(|(idx, item)| {
            Some(*idx) != last_asst_idx
                && !matches!(item, Item::Known(KnownItem::UserMessage { .. }))
        })
        .filter_map(|(_, item)| format_turn_step(item))
        .collect();
    fit_tail_steps(all)
}

fn fit_tail_steps(all: Vec<String>) -> Vec<String> {
    let total_bytes: usize =
        2 + all.iter().map(|s| json_string_bytes(s)).sum::<usize>() + all.len().saturating_sub(1);
    if total_bytes <= TURN_STEPS_MAX_BYTES {
        return all;
    }
    let mut kept_bytes = 0usize;
    let mut keep_start = all.len();
    for idx in (1..all.len()).rev() {
        let next_kept = kept_bytes + json_string_bytes(&all[idx]) + 1;
        let header_bytes = json_string_bytes(&omitted_steps_line(idx));
        if 2 + header_bytes + next_kept > TURN_STEPS_MAX_BYTES {
            break;
        }
        kept_bytes = next_kept;
        keep_start = idx;
    }
    let mut out = Vec::with_capacity(1 + all.len() - keep_start);
    out.push(omitted_steps_line(keep_start));
    out.extend(all.into_iter().skip(keep_start));
    out
}

fn build_turn_chunk_json(
    session_id: &str,
    turns: &[Turn],
    turn_id: &str,
    offset: usize,
) -> Result<String, String> {
    let turn = turns
        .iter()
        .find(|t| t.id.0 == turn_id)
        .ok_or_else(|| format!("turn '{turn_id}' was not found in session '{session_id}'"))?;
    let raw_reply = last_assistant_index(&turn.items)
        .and_then(|idx| assistant_text(&turn.items[idx]))
        .unwrap_or("");
    let total_bytes = raw_reply.len();
    if offset > total_bytes {
        return Err(format!(
            "offset {offset} is past the end of reply ({total_bytes} bytes)"
        ));
    }
    if !raw_reply.is_char_boundary(offset) {
        return Err(format!(
            "offset {offset} is not on a UTF-8 character boundary"
        ));
    }
    let rest = &raw_reply[offset..];
    let text = cut_json_escaped(rest, CHUNK_TEXT_MAX_BYTES);
    let next = offset + text.len();
    let next_offset = (next < total_bytes).then_some(next);
    to_compact_json(&SessionReadChunk {
        session_id: session_id.to_owned(),
        turn_id: turn_id.to_owned(),
        offset,
        text: text.to_owned(),
        total_bytes,
        next_offset,
    })
}

fn json_escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

fn json_escaped_len(raw: &str) -> usize {
    raw.chars().map(json_escaped_char_len).sum()
}

fn cut_json_escaped(raw: &str, max_escaped_bytes: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in raw.char_indices() {
        let cost = json_escaped_char_len(ch);
        if used + cost > max_escaped_bytes {
            break;
        }
        used += cost;
        end = idx + ch.len_utf8();
    }
    &raw[..end]
}

pub(super) fn to_compact_json<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "orchestration_tests.rs"]
pub(super) mod tests;
