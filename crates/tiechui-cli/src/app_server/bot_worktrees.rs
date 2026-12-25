#[cfg(feature = "workspace")]
use std::cmp::Reverse;
#[cfg(feature = "workspace")]
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tiechui_protocol::app::BotRecord;
#[cfg(feature = "workspace")]
use tiechui_protocol::app::SessionWorktree;
#[cfg(feature = "workspace")]
use tiechui_protocol::workspace::WorktreeEntry;
#[cfg(feature = "workspace")]
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, BotProjectEntry, BotSyncProjectsParams,
    BotSyncProjectsResult, BotWorktreeAdoptParams, BotWorktreeAdoptResult,
    BotWorktreeApproveParams, BotWorktreeApproveResult, BotWorktreeItem, BotWorktreeListResult,
    BotWorktreeReleaseParams, BotWorktreeReleaseResult, BotWorktreeSendParams,
    BotWorktreeSendResult, BotWorktreeStartParams, BotWorktreeStartResult, BotWorktreeStopParams,
    BotWorktreeStopResult, DEFAULT_RUNTIME, EventKind, InputContent, InputDelivery, Item,
    KnownItem, Op, ThreadId, Turn, TurnStatus,
};
#[cfg(feature = "workspace")]
use tiechui_session::Summary;
#[cfg(feature = "workspace")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::bot_sessions::{
    LiveSessionSnap, active_turn_id, choose_send_delivery, compact_preview,
    ensure_bot_send_permitted, ensure_target_open, find_session_file_sync, first_user_in_turns,
    fold_snapshot_events, host_default_permission_mode, live_state_name, resolve_display_title,
    snapshot_open_sessions,
};
#[cfg(feature = "workspace")]
use super::{Live, failure, internal, invalid, lock, parse, value};
use super::{Reply, Server};
use crate::bot::BotSessionAction;

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "bots/sync_projects" | "bots/worktree_release" | "bots/worktree_adopt"
    )
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, method, params);
        Err(super::internal("workspace feature is disabled"))
    }
    #[cfg(feature = "workspace")]
    match method {
        "bots/sync_projects" => sync_projects(server, params).await,
        "bots/worktree_release" => release_worktree(server, params).await,
        "bots/worktree_adopt" => adopt_worktree(server, params).await,
        _ => Err(failure(-32601, format!("unknown method {method}"))),
    }
}

#[cfg(feature = "workspace")]
async fn sync_projects(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotSyncProjectsParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let home = server.home.clone();
    let ws = server.workspace.clone();
    let exe = super::bots::resolve_chui_exe();
    let synced = tokio::task::spawn_blocking(move || {
        let env = super::workspace::git_env(&home);
        let projects = tiechui_workspace::sync_bot_projects(&home, &params.projects, &env)?;
        if let Ok(bots) = ws.bots() {
            bots.refresh_all_managed_files(&exe)?;
        }
        Ok::<_, tiechui_workspace::BotError>(projects)
    })
    .await
    .map_err(internal)?
    .map_err(super::bots::map_bot_err)?;
    value(BotSyncProjectsResult { projects: synced })
}

#[cfg(feature = "workspace")]
async fn release_worktree(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotWorktreeReleaseParams = parse(params)?;
    let home = server.home.clone();
    let path_str = params.path.clone();
    let released = tokio::task::spawn_blocking(move || {
        tiechui_workspace::release_worktree_bot_owner(&home, Path::new(&path_str))
    })
    .await
    .map_err(internal)?
    .map_err(|e| invalid(e.0))?;
    if released {
        server.notify("sessions/changed", Value::Null);
    }
    value(BotWorktreeReleaseResult {
        path: params.path,
        released,
    })
}

#[cfg(feature = "workspace")]
async fn adopt_worktree(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotWorktreeAdoptParams = parse(params)?;
    let ws = server.workspace.clone();
    let bot_id = params.bot_id.clone();
    let bot = tokio::task::spawn_blocking(move || ws.bots()?.get(&bot_id))
        .await
        .map_err(internal)?
        .map_err(super::bots::map_bot_err)?;
    if bot.paused {
        return Err(invalid(format!(
            "Bot「{}」已暂停，无法接管 Worktree",
            bot.name
        )));
    }
    let coord_id = if params.notify {
        Some(
            super::bots::ensure_bot_main_chat(server, &bot)
                .await
                .map_err(internal)?,
        )
    } else {
        bot.chat_session_id.clone()
    };
    let home = server.home.clone();
    let wt_path_str = params.path.clone();
    let owner_id = bot.id.clone();
    let coord_for_reg = coord_id.clone();
    let adopted = tokio::task::spawn_blocking(move || {
        tiechui_workspace::adopt_worktree_bot_owner(
            &home,
            Path::new(&wt_path_str),
            &owner_id,
            coord_for_reg,
        )
    })
    .await
    .map_err(internal)?
    .map_err(|e| invalid(e.0))?;
    if adopted {
        server.notify("sessions/changed", Value::Null);
    }
    let mut notified = false;
    if adopted
        && params.notify
        && let Some(target_thread) = &coord_id
    {
        let goal = params
            .goal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let notice = build_adopt_wakeup_message(server, &params.path, goal.as_deref()).await;
        match ensure_target_open(server, target_thread).await {
            Ok(_) => {
                match server
                    .submit(
                        target_thread,
                        Op::UserInput {
                            content: vec![InputContent::Text { text: notice }],
                            delivery: InputDelivery::FollowUp,
                            client_id: None,
                        },
                    )
                    .await
                {
                    Ok(_) => {
                        notified = true;
                        server.notify("sessions/changed", Value::Null);
                    }
                    Err(err) => {
                        eprintln!(
                            "chui: failed to submit worktree adopt wakeup to {}: {}",
                            target_thread.0, err.message
                        );
                    }
                }
            }
            Err(err) => {
                eprintln!(
                    "chui: failed to open bot main chat {} for worktree adopt wakeup: {err}",
                    target_thread.0
                );
            }
        }
    }
    value(BotWorktreeAdoptResult {
        path: params.path,
        bot_id: bot.id,
        coordinator_session_id: coord_id,
        adopted,
        notified,
    })
}

#[cfg(feature = "workspace")]
async fn build_adopt_wakeup_message(server: &Server, wt_path: &str, goal: Option<&str>) -> String {
    let home = server.home.clone();
    let path_owned = wt_path.to_owned();
    let live_snaps = snapshot_open_sessions(server);
    let info = tokio::task::spawn_blocking(move || {
        let wt = tiechui_workspace::session_worktree(&home, Path::new(&path_owned));
        let project_label = wt
            .as_ref()
            .map(|entry| resolve_worktree_project_label(&home, entry))
            .unwrap_or_else(|| path_owned.clone());
        let env = super::workspace::git_env(&home);
        let entry =
            tiechui_workspace::managed_worktree_with_env(&home, Path::new(&path_owned), &env)
                .ok()
                .flatten();
        let projects = tiechui_workspace::load_bot_projects(&home).unwrap_or_default();
        let cancel = CancellationToken::new();
        let summaries = tiechui_session::summaries_without_text(&home, None, &cancel)
            .map(|(s, _)| s)
            .unwrap_or_default();
        let item = entry.map(|e| assemble_worktree_item(e, &projects, &live_snaps, &summaries));
        (wt, project_label, item)
    })
    .await
    .ok();
    let (branch, base_branch, project_label, session_line) = match info {
        Some((Some(wt), proj, item)) => {
            let sess = item
                .and_then(|it| {
                    it.session_id.map(|sid| {
                        let title = it.title.unwrap_or_else(|| "未命名会话".into());
                        format!("{}（{}，状态：{}）", sid.0, title, it.state)
                    })
                })
                .unwrap_or_else(|| "尚无既有工作会话".into());
            (wt.branch, wt.base_branch, proj, sess)
        }
        _ => (
            "unknown".into(),
            "HEAD".into(),
            wt_path.to_owned(),
            "尚无既有工作会话".into(),
        ),
    };
    let instruction = match goal {
        Some(g) => format!(
            "- 交接目标：{g}\n请按交接目标查看该 Worktree 既有会话与代码上下文，并通过 `bot_session_read` / `bot_worktree_send` 继续推进。"
        ),
        None => "- 交接目标：（未指定）\n用户暂未填写具体交接目标。请简短确认已接管该 Worktree，并向用户询问接下来希望如何处理；在得到用户明确指示前不要擅自修改代码或向该 Worktree 派发写操作。".into(),
    };
    format!(
        "<bot_worktree_notification event=\"adopted\" branch=\"{branch}\" worktree_path=\"{wt_path}\">\n用户已将一个项目受管 Worktree 移交给你负责跟进：\n- 所属项目：{project_label}\n- Worktree 分支：{branch}（基准：{base_branch}，路径：{wt_path}）\n- 关联会话：{session_line}\n{instruction}\n</bot_worktree_notification>"
    )
}

pub(super) async fn dispatch_action(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    action: BotSessionAction,
) -> Result<Value, String> {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, caller_id, caller_bot, action);
        Err("workspace feature is disabled".into())
    }
    #[cfg(feature = "workspace")]
    match action {
        BotSessionAction::WorktreeStart(params) => {
            exec_worktree_start(server, caller_id, caller_bot, params).await
        }
        BotSessionAction::WorktreeList(params) => {
            let worktrees =
                collect_bot_worktree_items(server, Some(&caller_bot.id), params.project.as_deref())
                    .await?;
            serde_json::to_value(BotWorktreeListResult { worktrees }).map_err(|e| e.to_string())
        }
        BotSessionAction::WorktreeSend(params) => {
            let caller_mode = server.live_permission_mode(&ThreadId(caller_id.to_owned()));
            exec_worktree_send(
                server,
                caller_id,
                caller_mode.as_deref(),
                caller_bot,
                params,
            )
            .await
        }
        BotSessionAction::WorktreeStop(params) => {
            exec_worktree_stop(server, caller_id, caller_bot, params).await
        }
        BotSessionAction::WorktreeApprove(params) => {
            exec_worktree_approve(server, caller_bot, params).await
        }
        _ => Err("unsupported bot worktree action".into()),
    }
}

#[cfg(feature = "workspace")]
async fn exec_worktree_start(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    params: BotWorktreeStartParams,
) -> Result<Value, String> {
    let prompt = params.prompt.trim().to_owned();
    if prompt.is_empty() {
        return Err("prompt must not be empty".into());
    }
    let coord_id = ThreadId(caller_id.to_owned());
    let caller_mode = server.live_permission_mode(&coord_id);
    let (runtime, config) =
        resolve_dispatch_defaults(server, caller_bot, caller_mode.as_deref(), &params)?;
    let home = server.home.clone();
    let bot_id = caller_bot.id.clone();
    let project_query = params.project.clone();
    let base_branch = params.base_branch.clone();
    let (project, worktree) = tokio::task::spawn_blocking(move || {
        let env = super::workspace::git_env(&home);
        let proj = tiechui_workspace::resolve_registered_bot_project(&home, &project_query, &env)
            .map_err(|e| e.message)?;
        let wt = tiechui_workspace::create_bot_worktree_with_options(
            &home,
            Path::new(&proj.path),
            tiechui_workspace::CreateWorktreeOptions {
                base_branch,
                carry_changes: false,
                post_create_timeout: None,
            },
            &bot_id,
            &coord_id,
            &env,
        )
        .map_err(|e| e.0)?;
        Ok::<_, String>((proj, wt))
    })
    .await
    .map_err(|e| e.to_string())??;

    let worker_thread = match launch_worker_session(
        server,
        &runtime,
        PathBuf::from(&worktree.path),
        config,
        prompt,
    )
    .await
    {
        Ok(tid) => tid,
        Err(err) => {
            rollback_created_worktree(&server.home, &worktree.path).await;
            return Err(err);
        }
    };
    server.notify("sessions/changed", Value::Null);
    serde_json::to_value(BotWorktreeStartResult {
        session_id: worker_thread,
        project_name: project.name,
        worktree,
        runtime,
    })
    .map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
async fn launch_worker_session(
    server: &Arc<Server>,
    runtime: &str,
    cwd: PathBuf,
    config: super::SessionConfigParams,
    prompt: String,
) -> Result<ThreadId, String> {
    let ext_runtime = (runtime != DEFAULT_RUNTIME).then_some(runtime);
    let (worker_thread, _) = server
        .start_new(
            ext_runtime,
            cwd,
            config,
            false,
            None,
            super::AttachHolder::Headless,
        )
        .await
        .map_err(|e| e.message)?;
    if let Err(err) = server
        .submit(
            &worker_thread,
            Op::UserInput {
                content: vec![InputContent::Text { text: prompt }],
                delivery: InputDelivery::FollowUp,
                client_id: None,
            },
        )
        .await
    {
        server.close_if_unheld_idle(&worker_thread).await;
        return Err(err.message);
    }
    Ok(worker_thread)
}

#[cfg(feature = "workspace")]
async fn rollback_created_worktree(home: &Path, wt_path: &str) {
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

#[cfg(feature = "workspace")]
fn resolve_dispatch_defaults(
    server: &Server,
    caller_bot: &BotRecord,
    caller_mode: Option<&str>,
    params: &BotWorktreeStartParams,
) -> Result<(String, super::SessionConfigParams), String> {
    let mut runtime = caller_bot.runtime.clone();
    let mut model = caller_bot.model.clone();
    let mut thinking = caller_bot.thinking;
    let mut runtime_options = caller_bot.runtime_options.clone();
    if let Some(next_runtime) = params
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tiechui_workspace::BotRegistry::switch_runtime_defaults(
            &mut runtime,
            &mut model,
            &mut thinking,
            &mut runtime_options,
            next_runtime,
        );
    }
    if let Some(next_model) = params
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        model = Some(next_model.to_owned());
    }
    if let Some(next_thinking) = params.thinking {
        thinking = Some(next_thinking);
    }
    if let Some(patch) = params.runtime_options.as_ref() {
        runtime_options = Some(match runtime_options {
            Some(existing) => existing.with_patch(patch),
            None => patch.clone(),
        });
    }
    super::bots::validate_session_defaults(
        server,
        &runtime,
        model.as_deref(),
        thinking,
        runtime_options.as_ref(),
    )
    .map_err(|e| e.message)?;
    let host_default = host_default_permission_mode(&server.home);
    let mode = tiechui_runtime::clamp_child_permission_mode(caller_mode, Some(host_default));
    Ok((
        runtime,
        super::SessionConfigParams {
            model,
            thinking,
            runtime_options,
            mode: Some(mode),
        },
    ))
}

#[cfg(feature = "workspace")]
async fn collect_bot_worktree_items(
    server: &Server,
    bot_id_filter: Option<&str>,
    project_filter: Option<&str>,
) -> Result<Vec<BotWorktreeItem>, String> {
    let home = server.home.clone();
    let live_snaps = snapshot_open_sessions(server);
    let bot_id = bot_id_filter.map(str::to_owned);
    let proj_query = project_filter.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        build_bot_worktree_items(&home, live_snaps, bot_id.as_deref(), proj_query.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(feature = "workspace")]
fn build_bot_worktree_items(
    home: &Path,
    live_snaps: Vec<LiveSessionSnap>,
    bot_id_filter: Option<&str>,
    project_filter: Option<&str>,
) -> Result<Vec<BotWorktreeItem>, String> {
    let env = super::workspace::git_env(home);
    let entries = tiechui_workspace::list_worktrees_with_env(home, None, &env).map_err(|e| e.0)?;
    let projects = tiechui_workspace::load_bot_projects(home).map_err(|e| e.message)?;
    let cancel = CancellationToken::new();
    let (summaries, _) =
        tiechui_session::summaries_without_text(home, None, &cancel).map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    for entry in entries {
        if !matches_worktree_filters(&entry, &projects, bot_id_filter, project_filter) {
            continue;
        }
        items.push(assemble_worktree_item(
            entry,
            &projects,
            &live_snaps,
            &summaries,
        ));
    }
    sort_worktree_items(&mut items);
    Ok(items)
}

#[cfg(feature = "workspace")]
fn matches_worktree_filters(
    entry: &WorktreeEntry,
    projects: &[BotProjectEntry],
    bot_id_filter: Option<&str>,
    project_filter: Option<&str>,
) -> bool {
    let Some(owner) = entry.owner_bot_id.as_deref() else {
        return false;
    };
    if let Some(expected_bot) = bot_id_filter
        && owner != expected_bot
    {
        return false;
    }
    let Some(raw_proj) = project_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let proj_name = find_project_name(projects, &entry.project_root);
    entry.project_root == raw_proj
        || proj_name.is_some_and(|n| n.eq_ignore_ascii_case(raw_proj))
        || projects.iter().any(|p| {
            p.id == raw_proj
                && tiechui_workspace::is_path_within(
                    Path::new(&entry.project_root),
                    Path::new(&p.path),
                )
        })
}

#[cfg(feature = "workspace")]
fn find_project_name<'a>(projects: &'a [BotProjectEntry], project_root: &str) -> Option<&'a str> {
    projects
        .iter()
        .find(|p| {
            tiechui_workspace::is_path_within(Path::new(project_root), Path::new(&p.path))
                && tiechui_workspace::is_path_within(Path::new(&p.path), Path::new(project_root))
        })
        .map(|p| p.name.as_str())
}

#[cfg(feature = "workspace")]
fn assemble_worktree_item(
    worktree: WorktreeEntry,
    projects: &[BotProjectEntry],
    live_snaps: &[LiveSessionSnap],
    summaries: &[Summary],
) -> BotWorktreeItem {
    let wt_path = Path::new(&worktree.path);
    let project_name = find_project_name(projects, &worktree.project_root)
        .map(str::to_owned)
        .or_else(|| {
            Path::new(&worktree.project_root)
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        });
    if let Some(live) = live_snaps
        .iter()
        .find(|s| tiechui_workspace::is_path_within(&s.cwd, wt_path))
    {
        let persisted = summaries
            .iter()
            .find(|sum| sum.header.id == live.session_id);
        let meta = persisted
            .map(|s| s.meta.clone())
            .or_else(|| tiechui_session::meta(&live.path).ok())
            .unwrap_or_default();
        let first_user = first_user_in_turns(&live.folded.turns)
            .or_else(|| persisted.map(|s| s.first_message.clone()));
        let modified = persisted.map_or(worktree.created_at, |s| s.modified);
        let pending_approval_id = live
            .folded
            .pending_approvals
            .last()
            .map(|(id, _)| id.clone());
        return BotWorktreeItem {
            worktree,
            project_name,
            session_id: Some(ThreadId(live.session_id.clone())),
            title: Some(resolve_display_title(
                meta.title.as_deref(),
                first_user.as_deref(),
            )),
            runtime: Some(live.runtime.clone()),
            state: live_state_name(live.state).into(),
            pending_approval_id,
            modified,
        };
    }
    if let Some(sum) = summaries
        .iter()
        .filter(|s| {
            s.meta.archived_at.is_none()
                && tiechui_workspace::is_path_within(&s.header.cwd, wt_path)
        })
        .max_by_key(|s| s.modified)
    {
        let runtime = sum
            .header
            .runtime
            .clone()
            .unwrap_or_else(|| DEFAULT_RUNTIME.into());
        return BotWorktreeItem {
            worktree,
            project_name,
            session_id: Some(ThreadId(sum.header.id.clone())),
            title: Some(resolve_display_title(
                sum.meta.title.as_deref(),
                Some(&sum.first_message),
            )),
            runtime: Some(runtime),
            state: "persisted".into(),
            pending_approval_id: None,
            modified: sum.modified,
        };
    }
    BotWorktreeItem {
        modified: worktree.created_at,
        worktree,
        project_name,
        session_id: None,
        title: None,
        runtime: None,
        state: "idle".into(),
        pending_approval_id: None,
    }
}

#[cfg(feature = "workspace")]
fn sort_worktree_items(items: &mut [BotWorktreeItem]) {
    let urgency = |state: &str| match state {
        "waiting" => 0_u8,
        "running" => 1,
        "failed" => 2,
        _ => 3,
    };
    items.sort_by(|a, b| {
        urgency(&a.state)
            .cmp(&urgency(&b.state))
            .then_with(|| Reverse(a.modified).cmp(&Reverse(b.modified)))
            .then_with(|| a.worktree.name.cmp(&b.worktree.name))
    });
}

#[cfg(feature = "workspace")]
async fn resolve_owned_target(
    server: &Server,
    caller_bot_id: &str,
    raw_target: &str,
) -> Result<(WorktreeEntry, ThreadId), String> {
    let target = raw_target.trim();
    if target.is_empty() {
        return Err("target must not be empty".into());
    }
    let items = collect_bot_worktree_items(server, Some(caller_bot_id), None).await?;
    let matched = items
        .into_iter()
        .find(|item| {
            item.session_id.as_ref().is_some_and(|id| id.0 == target)
                || item.worktree.name == target
                || item.worktree.path == target
        })
        .ok_or_else(|| format!("no managed worktree owned by this Bot matches '{target}'"))?;
    let session_id = matched.session_id.ok_or_else(|| {
        format!(
            "worktree {} has no associated worker session",
            matched.worktree.name
        )
    })?;
    Ok((matched.worktree, session_id))
}

#[cfg(feature = "workspace")]
async fn exec_worktree_send(
    server: &Arc<Server>,
    caller_id: &str,
    caller_mode: Option<&str>,
    caller_bot: &BotRecord,
    params: BotWorktreeSendParams,
) -> Result<Value, String> {
    let trimmed = params.message.trim();
    if trimmed.is_empty() {
        return Err("message must not be empty".into());
    }
    let (worktree, target_thread) =
        resolve_owned_target(server, &caller_bot.id, &params.target).await?;
    if target_thread.0 == caller_id {
        return Err("refusing self-targeted send on current bot session".into());
    }
    ensure_bot_send_permitted(server, caller_mode, &target_thread).await?;
    let home = server.home.clone();
    let wt_path = worktree.path.clone();
    let new_coord = ThreadId(caller_id.to_owned());
    if let Ok(Err(err)) = tokio::task::spawn_blocking(move || {
        tiechui_workspace::update_worktree_coordinator(&home, Path::new(&wt_path), new_coord)
    })
    .await
    {
        eprintln!(
            "chui: failed to update worktree coordinator on {}: {}",
            worktree.path, err.0
        );
    }

    let (live, woke) = ensure_target_open(server, &target_thread).await?;
    let (delivery, label) = choose_send_delivery(&live, woke);
    let prefixed = format!("[来自 Bot {}]\n{trimmed}", caller_bot.name);
    let submitted = server
        .submit(
            &target_thread,
            Op::UserInput {
                content: vec![InputContent::Text { text: prefixed }],
                delivery,
                client_id: None,
            },
        )
        .await
        .map_err(|e| e.message)?;
    server.notify("sessions/changed", Value::Null);
    serde_json::to_value(BotWorktreeSendResult {
        session_id: target_thread,
        worktree_path: worktree.path,
        delivery: label.into(),
        submission_id: submitted.submission_id,
    })
    .map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
async fn exec_worktree_stop(
    server: &Server,
    caller_id: &str,
    caller_bot: &BotRecord,
    params: BotWorktreeStopParams,
) -> Result<Value, String> {
    let (_, target_thread) = resolve_owned_target(server, &caller_bot.id, &params.target).await?;
    if target_thread.0 == caller_id {
        return Err("refusing self-targeted stop on current bot session".into());
    }
    let live = server.live(&target_thread).map_err(|_| {
        format!(
            "worktree session {} is not currently running",
            target_thread.0
        )
    })?;
    let turn_id = active_turn_id(&live).ok_or_else(|| {
        format!(
            "worktree session {} has no active turn to interrupt",
            target_thread.0
        )
    })?;
    let submitted = server
        .submit(
            &target_thread,
            Op::Interrupt {
                turn_id: turn_id.clone(),
            },
        )
        .await
        .map_err(|e| e.message)?;
    serde_json::to_value(BotWorktreeStopResult {
        session_id: target_thread,
        turn_id,
        submission_id: submitted.submission_id,
    })
    .map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
async fn exec_worktree_approve(
    server: &Server,
    caller_bot: &BotRecord,
    params: BotWorktreeApproveParams,
) -> Result<Value, String> {
    let reason = validate_bot_approval_decision(&params.decision)?;
    let (_, target_thread) = resolve_owned_target(server, &caller_bot.id, &params.target).await?;
    let live = server.live(&target_thread).map_err(|_| {
        format!(
            "worktree session {} has no open approval prompt",
            target_thread.0
        )
    })?;
    let approval_id = resolve_pending_approval_id(&live, params.approval_id)?;
    let turn_id = lock(&live.projection)
        .pending_approval_turn(&approval_id)
        .flatten()
        .cloned();
    let submitted = server
        .submit(
            &target_thread,
            Op::ApprovalResponse {
                approval_id: approval_id.clone(),
                turn_id,
                decision: ApprovalDecision::Deny {
                    reason: Some(reason),
                },
            },
        )
        .await
        .map_err(|e| e.message)?;
    serde_json::to_value(BotWorktreeApproveResult {
        session_id: target_thread,
        approval_id,
        submission_id: submitted.submission_id,
    })
    .map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
fn validate_bot_approval_decision(decision: &ApprovalDecision) -> Result<String, String> {
    match decision {
        ApprovalDecision::Deny { reason } => reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "denying a worktree approval requires a non-empty reason".into()),
        ApprovalDecision::AllowOnce
        | ApprovalDecision::AllowSession { .. }
        | ApprovalDecision::Accept { .. } => Err(
            "permission approval 'allow' requires human confirmation in the desktop UI; bots may only deny with a reason".into(),
        ),
        ApprovalDecision::Decline | ApprovalDecision::Cancel => Err(
            "bots may only deny pending tool approvals with an explicit reason".into(),
        ),
    }
}

#[cfg(feature = "workspace")]
fn resolve_pending_approval_id(
    live: &Live,
    requested: Option<ApprovalId>,
) -> Result<ApprovalId, String> {
    let events = lock(&live.projection).snapshot();
    let folded = fold_snapshot_events(&events);
    match requested {
        Some(id) => {
            if folded.pending_approvals.iter().any(|(cur, _)| cur == &id) {
                Ok(id)
            } else {
                Err(format!(
                    "approval {} is not pending on this worktree session",
                    id.0
                ))
            }
        }
        None => folded
            .pending_approvals
            .last()
            .map(|(id, _)| id.clone())
            .ok_or_else(|| "worktree session has no pending tool approval".into()),
    }
}

#[cfg(feature = "workspace")]
pub(super) fn on_session_event(
    server: &Arc<Server>,
    thread: &ThreadId,
    live: &Arc<Live>,
    event_kind: &EventKind,
) {
    if !matches!(
        event_kind,
        EventKind::TurnStarted { .. }
            | EventKind::TurnCompleted { .. }
            | EventKind::ApprovalRequested { .. }
            | EventKind::ApprovalResolved { .. }
    ) {
        return;
    }
    let Some(wt) = tiechui_workspace::session_worktree(&server.home, &live.cwd) else {
        return;
    };
    let Some(owner_bot_id) = wt.owner_bot_id.clone() else {
        return;
    };
    server.notify("sessions/changed", Value::Null);
    match event_kind {
        EventKind::ApprovalRequested {
            turn_id,
            approval_id,
            request,
        } => {
            if turn_id.as_ref().is_some_and(|id| id.0.starts_with("side-")) {
                return;
            }
            let srv = server.clone();
            let worker_id = thread.clone();
            let aid = approval_id.clone();
            let req = request.clone();
            tokio::spawn(async move {
                let message = format_waiting_wakeup(&srv.home, &wt, &worker_id, &aid, &req);
                if let Err(err) = deliver_wakeup_to_bot(&srv, &wt, &owner_bot_id, message).await {
                    eprintln!(
                        "chui: failed to deliver waiting wakeup from {}: {err}",
                        worker_id.0
                    );
                }
            });
        }
        EventKind::TurnCompleted { turn } => {
            let full_turn = extract_folded_turn(live, turn);
            let srv = server.clone();
            let worker_id = thread.clone();
            tokio::spawn(async move {
                let message = format_completed_wakeup(&srv.home, &wt, &worker_id, &full_turn);
                if let Err(err) = deliver_wakeup_to_bot(&srv, &wt, &owner_bot_id, message).await {
                    eprintln!(
                        "chui: failed to deliver completion wakeup from {}: {err}",
                        worker_id.0
                    );
                }
                srv.close_if_unheld_idle(&worker_id).await;
            });
        }
        _ => {}
    }
}

#[cfg(feature = "workspace")]
fn extract_folded_turn(live: &Live, raw_turn: &Turn) -> Turn {
    let events = lock(&live.projection).snapshot();
    let folded = fold_snapshot_events(&events);
    folded
        .turns
        .into_iter()
        .rev()
        .find(|t| t.id == raw_turn.id)
        .unwrap_or_else(|| raw_turn.clone())
}

#[cfg(feature = "workspace")]
fn resolve_worktree_project_label(home: &Path, wt: &SessionWorktree) -> String {
    let root = tiechui_workspace::worktree_project_root(home, Path::new(&wt.path));
    let projects = match tiechui_workspace::load_bot_projects(home) {
        Ok(list) => list,
        Err(err) => {
            eprintln!(
                "chui: failed to load bots/projects.json for wakeup label: {}",
                err.message
            );
            Vec::new()
        }
    };
    if let Some(root_path) = &root {
        let root_str = root_path.display().to_string();
        if let Some(name) = find_project_name(&projects, &root_str) {
            return format!("{name} ({root_str})");
        }
        return root_str;
    }
    wt.path.clone()
}

#[cfg(feature = "workspace")]
fn format_completed_wakeup(
    home: &Path,
    wt: &SessionWorktree,
    worker_id: &ThreadId,
    turn: &Turn,
) -> String {
    let (status_key, status_zh) = match turn.status {
        TurnStatus::Completed => ("completed", "已完成"),
        TurnStatus::Failed => ("failed", "执行失败"),
        TurnStatus::Interrupted => ("interrupted", "已中断"),
        TurnStatus::InProgress => ("in_progress", "运行中"),
    };
    let project_label = resolve_worktree_project_label(home, wt);
    let summary = summarize_completed_turn(turn);
    format!(
        "<bot_worktree_notification event=\"turn_completed\" status=\"{status_key}\" session_id=\"{}\" branch=\"{}\" worktree_path=\"{}\">\n后台 Worktree 工作会话回合{status_zh}，请汇总处理结果并向用户汇报：\n- 工作会话 ID：{}\n- 所属项目：{project_label}\n- Worktree 分支：{}（基准：{}，路径：{}）\n- 回合状态：{status_zh}\n- 结果摘要：{summary}\n</bot_worktree_notification>",
        worker_id.0, wt.branch, wt.path, worker_id.0, wt.branch, wt.base_branch, wt.path
    )
}

#[cfg(feature = "workspace")]
fn summarize_completed_turn(turn: &Turn) -> String {
    let assistant = turn.items.iter().rev().find_map(|item| match item {
        Item::Known(KnownItem::AssistantMessage { text, .. }) => compact_preview(text),
        _ => None,
    });
    match (assistant, turn.error.as_deref().and_then(compact_preview)) {
        (Some(reply), Some(err)) => format!("{reply}（错误：{err}）"),
        (Some(reply), None) => reply,
        (None, Some(err)) => format!("错误：{err}"),
        (None, None) => "（无文本输出，可按需调用 bot_session_read 查看详细步骤）".into(),
    }
}

#[cfg(feature = "workspace")]
fn format_waiting_wakeup(
    home: &Path,
    wt: &SessionWorktree,
    worker_id: &ThreadId,
    approval_id: &ApprovalId,
    request: &ApprovalRequest,
) -> String {
    let project_label = resolve_worktree_project_label(home, wt);
    let reason = describe_approval_wait(request);
    format!(
        "<bot_worktree_notification event=\"waiting_approval\" status=\"waiting\" session_id=\"{}\" approval_id=\"{}\" branch=\"{}\" worktree_path=\"{}\">\n后台 Worktree 工作会话正在等待真人审批或确认：\n- 工作会话 ID：{}\n- 审批 ID：{}\n- 所属项目：{project_label}\n- Worktree 分支：{}（路径：{}）\n- 等待原因：{reason}\n- 权限边界说明：工具权限的“允许”操作仅限用户在桌面端界面点击批准（禁止代点允许）；若需引导工作会话改用无需高危权限的方案，可调用拒绝接口附带说明。\n</bot_worktree_notification>",
        worker_id.0,
        approval_id.0,
        wt.branch,
        wt.path,
        worker_id.0,
        approval_id.0,
        wt.branch,
        wt.path
    )
}

#[cfg(feature = "workspace")]
fn describe_approval_wait(request: &ApprovalRequest) -> String {
    match request {
        ApprovalRequest::Permission { tool, values, .. } => {
            let detail = values.join(", ");
            if detail.is_empty() {
                format!("工具 `{tool}` 请求执行权限")
            } else {
                format!(
                    "工具 `{tool}` 请求执行权限（{}）",
                    compact_preview(&detail).unwrap_or(detail)
                )
            }
        }
        ApprovalRequest::Questions { questions } => {
            let qs = questions
                .iter()
                .map(|q| q.question.as_str())
                .collect::<Vec<_>>()
                .join("；");
            format!(
                "提问卡片等待用户回答：{}",
                compact_preview(&qs).unwrap_or(qs)
            )
        }
        _ => "等待桌面端交互确认".into(),
    }
}

#[cfg(feature = "workspace")]
async fn deliver_wakeup_to_bot(
    server: &Arc<Server>,
    wt: &SessionWorktree,
    owner_bot_id: &str,
    message: String,
) -> Result<(), String> {
    let ws = server.workspace.clone();
    let bot_id = owner_bot_id.to_owned();
    let bot = tokio::task::spawn_blocking(move || ws.bots()?.get(&bot_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.message)?;
    if bot.paused || !super::bots::bots_enabled_for_home(&server.home) {
        return Ok(());
    }
    let (target_thread, fell_back) = resolve_wakeup_target(server, &bot, wt).await?;
    let final_text = if fell_back {
        format!("[原发起附加会话已关闭或删除，通知已自动回退至主对话]\n{message}")
    } else {
        message
    };
    let _ = ensure_target_open(server, &target_thread).await?;
    server
        .submit(
            &target_thread,
            Op::UserInput {
                content: vec![InputContent::Text { text: final_text }],
                delivery: InputDelivery::FollowUp,
                client_id: None,
            },
        )
        .await
        .map_err(|e| e.message)?;
    server.notify("sessions/changed", Value::Null);
    Ok(())
}

#[cfg(feature = "workspace")]
async fn resolve_wakeup_target(
    server: &Arc<Server>,
    bot: &BotRecord,
    wt: &SessionWorktree,
) -> Result<(ThreadId, bool), String> {
    if let Some(coord_id) = &wt.coordinator_session_id
        && is_coordinator_usable(server, bot, coord_id).await
    {
        return Ok((coord_id.clone(), false));
    }
    let main_id = super::bots::ensure_bot_main_chat(server, bot).await?;
    let had_other_coord = wt
        .coordinator_session_id
        .as_ref()
        .is_some_and(|c| c != &main_id);
    let home = server.home.clone();
    let wt_path = wt.path.clone();
    let next_coord = main_id.clone();
    if let Ok(Err(err)) = tokio::task::spawn_blocking(move || {
        tiechui_workspace::update_worktree_coordinator(&home, Path::new(&wt_path), next_coord)
    })
    .await
    {
        eprintln!(
            "chui: failed to repoint orphan worktree {} to main chat: {}",
            wt.path, err.0
        );
    }
    Ok((main_id, had_other_coord))
}

#[cfg(feature = "workspace")]
async fn is_coordinator_usable(server: &Server, bot: &BotRecord, coord_id: &ThreadId) -> bool {
    let is_main = bot.chat_session_id.as_ref() == Some(coord_id);
    if !is_main && server.live(coord_id).is_err() {
        return false;
    }
    let home = server.home.clone();
    let id = coord_id.0.clone();
    let bot_dir = bot.path.clone();
    tokio::task::spawn_blocking(move || {
        let Ok(path) = find_session_file_sync(&home, &id, &CancellationToken::new()) else {
            return false;
        };
        let Ok(header) = tiechui_session::read_header(&path) else {
            return false;
        };
        if !tiechui_workspace::is_path_within(&header.cwd, &bot_dir) {
            return false;
        }
        tiechui_session::meta(&path)
            .map(|m| m.archived_at.is_none())
            .unwrap_or(true)
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod project_settings_tests {
    #[cfg(all(unix, feature = "workspace"))]
    use super::*;
    #[cfg(all(unix, feature = "workspace"))]
    use tiechui_protocol::{
        BotProjectEntry, CLAUDE_PROJECT_SETTINGS_EVENT, ClaudeProjectSettingsDecision,
        ClaudeProjectSettingsEvent,
    };

    #[cfg(all(unix, feature = "workspace"))]
    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Tiechui",
                "-c",
                "user.email=tiechui@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    #[cfg(all(unix, feature = "workspace"))]
    fn worker_project_settings(server: &Server, thread_id: &str) -> Option<Value> {
        let live = server.live(&ThreadId(thread_id.to_owned())).unwrap();
        super::super::lock(&live.projection)
            .extension_data(CLAUDE_PROJECT_SETTINGS_EVENT)
            .cloned()
    }

    #[cfg(all(unix, feature = "workspace"))]
    #[tokio::test]
    async fn bot_worktree_dispatch_project_settings_inherit_project_root_trust() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = dir.path().join("bot-repo");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        tiechui_config::private::create_dir_all(&home).unwrap();

        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        crate::trust::mock_claude::write_hook(&repo, "echo bot-worktree-hook");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let git_env = super::super::workspace::git_env(&home);
        tiechui_workspace::sync_bot_projects(
            &home,
            &[BotProjectEntry {
                id: "proj-1".into(),
                name: "bot-repo".into(),
                path: repo.display().to_string(),
            }],
            &git_env,
        )
        .unwrap();

        let (launch, launch_log) = crate::trust::mock_claude::install(&bin);
        let server = Server::with_runtimes(
            home.clone(),
            Arc::new(tiechui_runtime::Registry::builtin(launch)),
        );
        let bot = BotRecord {
            id: "bot-1".into(),
            name: "claude-bot".into(),
            slug: "claude-bot".into(),
            avatar: None,
            runtime: "claude".into(),
            model: None,
            thinking: None,
            runtime_options: None,
            permission_mode: Some("yolo".into()),
            paused: false,
            first_run: false,
            chat_session_id: None,
            path: home.join("bots/claude-bot"),
            sidebar_order: 0,
            created_at: 0,
            updated_at: 0,
        };
        let dispatch = |prompt: &str| {
            let server = server.clone();
            let bot = bot.clone();
            let prompt = prompt.to_owned();
            async move {
                dispatch_action(
                    &server,
                    "coord-1",
                    &bot,
                    BotSessionAction::WorktreeStart(BotWorktreeStartParams {
                        project: "bot-repo".into(),
                        prompt,
                        base_branch: None,
                        runtime: Some("claude".into()),
                        model: None,
                        thinking: None,
                        runtime_options: None,
                    }),
                )
                .await
                .unwrap()
            }
        };

        let first = dispatch("first task").await;
        let wt1_path = PathBuf::from(first["worktree"]["path"].as_str().unwrap());
        let wt1_thread = first["session_id"].as_str().unwrap();
        let launches = crate::trust::mock_claude::read_launches(&launch_log);
        assert_eq!(launches.len(), 1);
        crate::trust::mock_claude::assert_held(&launches[0], &wt1_path, "manual");
        let held: ClaudeProjectSettingsEvent = serde_json::from_value(
            worker_project_settings(&server, wt1_thread)
                .expect("missing project settings event on bot worker"),
        )
        .unwrap();
        assert_eq!(held.decision, ClaudeProjectSettingsDecision::Undecided);
        assert_eq!(held.items.len(), 1);
        assert_eq!(held.items[0].command, "echo bot-worktree-hook");

        tiechui_config::TrustStore::new(&home)
            .set(&repo, Some(true), &CancellationToken::new())
            .unwrap();
        let second = dispatch("second task").await;
        let wt2_thread = second["session_id"].as_str().unwrap();
        let launches = crate::trust::mock_claude::read_launches(&launch_log);
        assert_eq!(launches.len(), 2);
        crate::trust::mock_claude::assert_unheld(&launches[1]);
        assert_eq!(
            worker_project_settings(&server, wt2_thread),
            Some(Value::Null)
        );

        server.shutdown_all().await;
    }
}

#[cfg(test)]
mod bot_permission_tests {
    #[cfg(all(unix, feature = "workspace"))]
    mod inner {
        #[cfg(feature = "fake-runtime")]
        use std::os::unix::fs::PermissionsExt;

        use serde_json::json;
        use tiechui_protocol::{BotProjectEntry, PERMISSION_MODE_EVENT};
        #[cfg(feature = "fake-runtime")]
        use tiechui_session::SessionStore;

        #[cfg(feature = "fake-runtime")]
        use super::super::super::bot_sessions::bot_permission_tests::install_fake_agy;
        use super::super::super::bot_sessions::bot_permission_tests::{
            assert_refused_naming_both, make_bot_record, open_live_with_mode, write_test_home,
        };
        use super::super::*;

        fn init_repo_and_project(home: &Path, repo: &Path) {
            std::fs::create_dir_all(repo).unwrap();
            for args in [
                &["init", "-q"][..],
                &["config", "user.name", "Tiechui"][..],
                &["config", "user.email", "tiechui@example.com"][..],
                &["config", "commit.gpgsign", "false"][..],
            ] {
                let st = std::process::Command::new("git")
                    .current_dir(repo)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(st.success());
            }
            std::fs::write(repo.join("README.md"), "hello\n").unwrap();
            for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
                let st = std::process::Command::new("git")
                    .current_dir(repo)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(st.success());
            }
            let git_env = super::super::super::workspace::git_env(home);
            tiechui_workspace::sync_bot_projects(
                home,
                &[BotProjectEntry {
                    id: "proj-1".into(),
                    name: "bot-repo".into(),
                    path: repo.display().to_string(),
                }],
                &git_env,
            )
            .unwrap();
        }

        #[cfg(feature = "fake-runtime")]
        fn install_fake_codex(dir: &Path, bin: &Path) -> PathBuf {
            let script = dir.join("codex.ndjson");
            let log = dir.join("codex.log");
            let steps = [
                json!({"expect": {"method": "initialize"}}),
                json!({"emit": {"id": "$id", "result": {
                    "userAgent": "fake/0.171.0 (test)",
                    "codexHome": "/x",
                    "platformFamily": "unix",
                    "platformOs": "test"
                }}}),
                json!({"expect": {"method": "initialized"}}),
                json!({"expect": {"method": "thread/start"}}),
                json!({"emit": {"id": "$id", "result": {
                    "thread": {"id": "thr-bot-perm", "turns": []},
                    "model": "gpt-fake",
                    "modelProvider": "openai",
                    "approvalPolicy": "untrusted",
                    "sandbox": {"type": "readOnly"},
                    "cwd": "/x"
                }}}),
                json!({"expect": {"method": "model/list"}}),
                json!({"emit": {"id": "$id", "result": {"data": [{
                    "id": "gpt-fake",
                    "model": "gpt-fake",
                    "displayName": "GPT-FAKE",
                    "description": "",
                    "hidden": false,
                    "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "medium"}],
                    "defaultReasoningEffort": "medium",
                    "isDefault": true
                }], "nextCursor": null}}}),
                json!({"expect": {"method": "skills/list"}}),
                json!({"emit": {"id": "$id", "result": {"data": []}}}),
                json!({"expect": {"method": "thread/goal/get"}}),
                json!({"emit": {"id": "$id", "result": {"goal": null}}}),
                json!({"expect": {"method": "turn/start"}}),
                json!({"emit": {"id": "$id", "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}}),
                json!({"emit": {"method": "turn/completed", "params": {"threadId": "thr-bot-perm", "turn": {"id": "turn-1", "items": [], "status": "completed"}}}}),
            ];
            let body: Vec<String> = steps.iter().map(Value::to_string).collect();
            std::fs::write(&script, body.join("\n")).unwrap();
            let exe = std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(format!("fake-codex{}", std::env::consts::EXE_SUFFIX));
            assert!(
                exe.is_file(),
                "missing fake-codex binary at {}",
                exe.display()
            );
            let wrapper = bin.join("codex");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\nFAKE_CODEX_SCRIPT=\"{}\" FAKE_CODEX_LOG=\"{}\" exec \"{}\" \"$@\"\n",
                    script.display(),
                    log.display(),
                    exe.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            log
        }

        #[cfg(feature = "fake-runtime")]
        fn read_jsonl(path: &Path) -> Vec<Value> {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }

        #[cfg(feature = "fake-runtime")]
        fn assert_claude_wire_mode(expected: &str, claude_log: &Path) {
            let launches = crate::trust::mock_claude::read_launches(claude_log);
            let argv = launches.last().unwrap()["argv"].as_array().unwrap();
            let flag = if expected == "yolo" {
                "bypassPermissions"
            } else {
                "manual"
            };
            assert!(
                argv.windows(2)
                    .any(|pair| pair[0] == "--permission-mode" && pair[1] == flag),
                "claude expected --permission-mode {flag}, got {argv:?}"
            );
        }

        #[cfg(feature = "fake-runtime")]
        fn assert_codex_wire_mode(expected: &str, codex_log: &Path) {
            let starts: Vec<Value> = read_jsonl(codex_log)
                .into_iter()
                .filter(|entry| entry["method"] == "thread/start")
                .collect();
            let params = &starts.last().unwrap()["params"];
            let (approval, sandbox) = if expected == "yolo" {
                ("never", "danger-full-access")
            } else {
                ("untrusted", "read-only")
            };
            assert_eq!(params["approvalPolicy"], approval, "{params}");
            assert_eq!(params["sandbox"], sandbox, "{params}");
        }

        #[cfg(feature = "fake-runtime")]
        fn assert_agy_wire_mode(expected: &str, agy_log: &Path) {
            let spawns: Vec<Value> = read_jsonl(agy_log)
                .into_iter()
                .filter(|e| {
                    e["kind"] == "spawn"
                        && e["argv"]
                            .as_array()
                            .is_some_and(|a| a.first().and_then(Value::as_str) == Some("acp"))
                })
                .collect();
            let argv = spawns.last().unwrap()["argv"].as_array().unwrap();
            let has_skip = argv
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions");
            assert_eq!(has_skip, expected == "yolo", "agy argv: {argv:?}");
        }

        #[cfg(feature = "fake-runtime")]
        fn assert_runtime_wire_mode(
            runtime: &str,
            expected: &str,
            claude_log: &Path,
            codex_log: &Path,
            agy_log: &Path,
        ) {
            match runtime {
                "claude" => assert_claude_wire_mode(expected, claude_log),
                "codex" => assert_codex_wire_mode(expected, codex_log),
                "agy" => assert_agy_wire_mode(expected, agy_log),
                _ => {}
            }
        }

        fn worktree_start_action(runtime: &str, prompt: String) -> BotSessionAction {
            BotSessionAction::WorktreeStart(BotWorktreeStartParams {
                project: "bot-repo".into(),
                prompt,
                base_branch: None,
                runtime: Some(runtime.into()),
                model: (runtime == DEFAULT_RUNTIME).then(|| "alpha/m1".into()),
                thinking: None,
                runtime_options: None,
            })
        }

        #[cfg(feature = "fake-runtime")]
        async fn read_worker_mode(server: &Server, worker_id: &ThreadId) -> String {
            if let Ok(live) = server.live(worker_id) {
                let _ = super::super::super::wait_projection(&live, |p| {
                    p.extension_data(PERMISSION_MODE_EVENT).is_some()
                })
                .await;
                if let Some(mode) = lock(&live.projection)
                    .extension_data(PERMISSION_MODE_EVENT)
                    .and_then(Value::as_str)
                {
                    return mode.to_owned();
                }
            }
            let path =
                find_session_file_sync(&server.home, &worker_id.0, &CancellationToken::new())
                    .unwrap();
            let store = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
            tiechui_session::stored_permission_mode(&store)
                .unwrap_or("rules")
                .to_owned()
        }

        fn setup_worktree_env() -> (tempfile::TempDir, PathBuf, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let repo = dir.path().join("bot-repo");
            let bin = dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            write_test_home(&home, Some("yolo"));
            init_repo_and_project(&home, &repo);
            (dir, home, bin)
        }

        fn worktree_coordinator(home: &Path, wt_path: &Path) -> Option<ThreadId> {
            tiechui_workspace::session_worktree(home, wt_path)
                .unwrap()
                .coordinator_session_id
        }

        #[cfg(feature = "fake-runtime")]
        #[tokio::test]
        async fn bot_permission_dispatch_clamps_to_lower_of_caller_and_host_default_across_all_runtimes()
         {
            let (dir, home, bin) = setup_worktree_env();
            let (launch, claude_log) = crate::trust::mock_claude::install(&bin);
            let codex_log = install_fake_codex(dir.path(), &bin);
            let agy_log = install_fake_agy(dir.path(), &bin);
            let server = Server::with_runtimes(
                home.clone(),
                Arc::new(tiechui_runtime::Registry::builtin(launch)),
            );
            let bot = make_bot_record(&home, "bot-dispatch", DEFAULT_RUNTIME);

            for (host_mode, bot_mode, expected) in [
                ("yolo", "rules", "rules"),
                ("rules", "yolo", "rules"),
                ("yolo", "yolo", "yolo"),
            ] {
                write_test_home(&home, Some(host_mode));
                let (coord_id, _) =
                    open_live_with_mode(&server, None, bot.path.clone(), bot_mode).await;
                for runtime in [DEFAULT_RUNTIME, "claude", "codex", "agy"] {
                    let prompt = format!("check {host_mode}/{bot_mode}/{runtime}");
                    let res = dispatch_action(
                        &server,
                        &coord_id.0,
                        &bot,
                        worktree_start_action(runtime, prompt),
                    )
                    .await
                    .unwrap();
                    let worker_id = ThreadId(res["session_id"].as_str().unwrap().to_owned());
                    let actual = read_worker_mode(&server, &worker_id).await;
                    assert_eq!(
                        actual, expected,
                        "runtime={runtime} host={host_mode} bot={bot_mode}"
                    );
                    assert_runtime_wire_mode(runtime, expected, &claude_log, &codex_log, &agy_log);
                    let path =
                        find_session_file_sync(&home, &worker_id.0, &CancellationToken::new())
                            .unwrap();
                    let store =
                        SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
                    assert_eq!(
                        tiechui_session::stored_permission_mode(&store),
                        Some(expected),
                        "stored mode mismatch for runtime={runtime} host={host_mode} bot={bot_mode}"
                    );
                    server.force_close(&worker_id).await;
                }
                server.force_close(&coord_id).await;
            }
            server.shutdown_all().await;
        }

        #[tokio::test]
        async fn bot_permission_worktree_send_enforces_mode_ceiling() {
            let (_dir, home, bin) = setup_worktree_env();
            let (launch, _claude_log) = crate::trust::mock_claude::install(&bin);
            let server = Server::with_runtimes(
                home.clone(),
                Arc::new(tiechui_runtime::Registry::builtin(launch)),
            );
            let bot = make_bot_record(&home, "bot-wt-send", "claude");
            let (coord_yolo, _) =
                open_live_with_mode(&server, None, bot.path.clone(), "yolo").await;
            let (coord_rules, _) =
                open_live_with_mode(&server, None, bot.path.clone(), "rules").await;

            let started_yolo = dispatch_action(
                &server,
                &coord_yolo.0,
                &bot,
                worktree_start_action("claude", "initial yolo work".into()),
            )
            .await
            .unwrap();
            let worker_yolo = ThreadId(started_yolo["session_id"].as_str().unwrap().to_owned());
            let wt_yolo_path = PathBuf::from(started_yolo["worktree"]["path"].as_str().unwrap());
            server.force_close(&worker_yolo).await;

            let send = |target: &ThreadId, message: &str| {
                BotSessionAction::WorktreeSend(BotWorktreeSendParams {
                    target: target.0.clone(),
                    message: message.into(),
                })
            };

            let err = dispatch_action(&server, &coord_rules.0, &bot, send(&worker_yolo, "blocked"))
                .await
                .expect_err("rules bot must not send to closed yolo worktree session");
            assert_refused_naming_both(&err, "rules", "yolo");
            assert!(
                server.live(&worker_yolo).is_err(),
                "refused closed worktree worker must stay closed"
            );
            assert_eq!(
                worktree_coordinator(&home, &wt_yolo_path),
                Some(coord_yolo.clone()),
                "coordinator must not change on refused closed worktree send"
            );

            let (live_yolo, _) = ensure_target_open(&server, &worker_yolo).await.unwrap();
            super::super::super::wait_projection(&live_yolo, |p| {
                p.extension_data(PERMISSION_MODE_EVENT)
                    .and_then(Value::as_str)
                    == Some("yolo")
            })
            .await
            .unwrap();
            let turns_before = fold_snapshot_events(&lock(&live_yolo.projection).snapshot())
                .turns
                .len();

            let err = dispatch_action(&server, &coord_rules.0, &bot, send(&worker_yolo, "blocked"))
                .await
                .expect_err("rules bot must not send to open yolo worktree session");
            assert_refused_naming_both(&err, "rules", "yolo");
            assert_eq!(
                worktree_coordinator(&home, &wt_yolo_path),
                Some(coord_yolo.clone()),
                "coordinator must not change on refused open worktree send"
            );
            assert_eq!(
                fold_snapshot_events(&lock(&live_yolo.projection).snapshot())
                    .turns
                    .len(),
                turns_before,
                "nothing should be submitted to refused open worktree worker"
            );

            let ok_eq = dispatch_action(&server, &coord_yolo.0, &bot, send(&worker_yolo, "eq-ok"))
                .await
                .expect("equal-mode worktree send must succeed");
            assert_eq!(ok_eq["session_id"], json!(worker_yolo.0));

            let started_rules = dispatch_action(
                &server,
                &coord_rules.0,
                &bot,
                worktree_start_action("claude", "initial rules work".into()),
            )
            .await
            .unwrap();
            let worker_rules = ThreadId(started_rules["session_id"].as_str().unwrap().to_owned());
            let wt_rules_path = PathBuf::from(started_rules["worktree"]["path"].as_str().unwrap());
            let ok_lo = dispatch_action(&server, &coord_yolo.0, &bot, send(&worker_rules, "lo-ok"))
                .await
                .expect("higher caller sending to lower worktree worker must succeed");
            assert_eq!(ok_lo["session_id"], json!(worker_rules.0));
            assert_eq!(
                worktree_coordinator(&home, &wt_rules_path),
                Some(coord_yolo.clone())
            );

            server.shutdown_all().await;
        }
    }
}
