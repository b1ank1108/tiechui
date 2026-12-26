#[cfg(feature = "workspace")]
use std::collections::HashSet;
#[cfg(feature = "workspace")]
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
#[cfg(feature = "workspace")]
use tiechui_protocol::app::{BotRecord, SessionWorktree};
#[cfg(feature = "workspace")]
use tiechui_protocol::{
    BotProjectEntry, BotSyncProjectsParams, BotSyncProjectsResult, BotWorktreeAdoptParams,
    BotWorktreeAdoptResult, BotWorktreeReleaseParams, BotWorktreeReleaseResult, EventKind,
    InputContent, InputDelivery, Op, ThreadId, rpc,
};
#[cfg(feature = "workspace")]
use tiechui_session::Summary;
#[cfg(feature = "workspace")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::bot_sessions::{
    LiveSessionSnap, closed_target_permission_mode_at_path, ensure_target_open,
    first_user_in_turns, live_state_name, resolve_display_title, snapshot_open_sessions,
};
#[cfg(feature = "workspace")]
use super::{Live, failure, internal, invalid, lock, parse, value};
use super::{Reply, Server};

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
fn lookup_exact_worktree(home: &Path, wt_path: &Path) -> Result<SessionWorktree, rpc::Error> {
    if !wt_path.is_absolute() {
        return Err(invalid(format!(
            "{} is not an absolute path",
            wt_path.display()
        )));
    }
    tiechui_workspace::session_worktree(home, wt_path)
        .filter(|wt| tiechui_workspace::is_path_within(Path::new(&wt.path), wt_path))
        .ok_or_else(|| invalid(format!("{} is not a managed worktree", wt_path.display())))
}

#[cfg(feature = "workspace")]
fn snapshot_worktree_live_sessions(
    server: &Server,
    wt_path: &Path,
) -> Vec<(String, PathBuf, String)> {
    lock(&server.sessions)
        .iter()
        .filter(|(_, live)| {
            !live.shutdown.is_cancelled() && tiechui_workspace::is_path_within(&live.cwd, wt_path)
        })
        .map(|(tid, live)| (tid.0.clone(), live.path.clone(), live.permission_mode()))
        .collect()
}

#[cfg(feature = "workspace")]
fn live_session_archived(path: &Path, persisted: Option<&Summary>) -> Result<bool, rpc::Error> {
    match persisted {
        Some(sum) => Ok(sum.meta.archived_at.is_some()),
        None => Ok(tiechui_session::meta(path)
            .map_err(internal)?
            .archived_at
            .is_some()),
    }
}

#[cfg(feature = "workspace")]
fn persisted_session_mode(
    home: &Path,
    sum: &Summary,
    cancel: &CancellationToken,
) -> Result<Option<String>, rpc::Error> {
    if sum.meta.archived_at.is_some() {
        return Ok(None);
    }
    closed_target_permission_mode_at_path(home, &sum.path, cancel)
        .map(|mode| Some(mode.to_owned()))
        .map_err(internal)
}

#[cfg(feature = "workspace")]
fn collect_worktree_sessions_sync(
    home: &Path,
    wt_path: &Path,
    live: &[(String, PathBuf, String)],
) -> Result<Vec<(String, Option<String>)>, rpc::Error> {
    let wt = lookup_exact_worktree(home, wt_path)?;
    let wt_root = Path::new(&wt.path);
    let cancel = CancellationToken::new();
    let (summaries, _) =
        tiechui_session::summaries_without_text(home, None, &cancel).map_err(internal)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (sid, path, mode) in live {
        seen.insert(sid.clone());
        let persisted = summaries.iter().find(|s| s.header.id == *sid);
        let archived = live_session_archived(path, persisted)?;
        out.push((sid.clone(), (!archived).then(|| mode.clone())));
    }
    for sum in &summaries {
        if !tiechui_workspace::is_path_within(&sum.header.cwd, wt_root)
            || !seen.insert(sum.header.id.clone())
        {
            continue;
        }
        let mode = persisted_session_mode(home, sum, &cancel)?;
        out.push((sum.header.id.clone(), mode));
    }
    Ok(out)
}

#[cfg(feature = "workspace")]
async fn collect_worktree_sessions(
    server: &Server,
    wt_path: &str,
) -> Result<Vec<(String, Option<String>)>, rpc::Error> {
    let live = snapshot_worktree_live_sessions(server, Path::new(wt_path));
    let home = server.home.clone();
    let path = PathBuf::from(wt_path);
    tokio::task::spawn_blocking(move || collect_worktree_sessions_sync(&home, &path, &live))
        .await
        .map_err(internal)?
}

#[cfg(feature = "workspace")]
fn sync_worktree_grants_sync(
    home: &Path,
    prev_owner: Option<&str>,
    next_owner: Option<&str>,
    sessions: &[(String, Option<String>)],
) -> tiechui_workspace::BotResult<()> {
    if let Some(owner) = next_owner {
        for (sid, mode) in sessions {
            if let Some(mode) = mode.as_deref() {
                tiechui_workspace::set_bot_session_grant(home, owner, sid, Some(mode))?;
            }
        }
    }
    if let Some(prev) = prev_owner.filter(|p| Some(*p) != next_owner) {
        for (sid, _) in sessions {
            tiechui_workspace::set_bot_session_grant(home, prev, sid, None)?;
        }
    }
    Ok(())
}

#[cfg(feature = "workspace")]
fn release_worktree_with_grants_sync(
    home: &Path,
    wt_path: &Path,
    sessions: &[(String, Option<String>)],
) -> Result<bool, rpc::Error> {
    let wt = lookup_exact_worktree(home, wt_path)?;
    if let Some(owner) = wt.owner_bot_id.as_deref() {
        sync_worktree_grants_sync(home, Some(owner), None, sessions)
            .map_err(super::bots::map_bot_err)?;
    }
    tiechui_workspace::release_worktree_bot_owner(home, wt_path).map_err(|e| invalid(e.0))
}

#[cfg(feature = "workspace")]
fn adopt_worktree_with_grants_sync(
    home: &Path,
    wt_path: &Path,
    owner_id: &str,
    coord_id: Option<ThreadId>,
    sessions: &[(String, Option<String>)],
) -> Result<bool, rpc::Error> {
    let wt = lookup_exact_worktree(home, wt_path)?;
    sync_worktree_grants_sync(home, wt.owner_bot_id.as_deref(), Some(owner_id), sessions)
        .map_err(super::bots::map_bot_err)?;
    tiechui_workspace::adopt_worktree_bot_owner(home, wt_path, owner_id, coord_id)
        .map_err(|e| invalid(e.0))
}

#[cfg(feature = "workspace")]
async fn release_worktree(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotWorktreeReleaseParams = parse(params)?;
    let sessions = collect_worktree_sessions(server, &params.path).await?;
    let released = {
        let _guard = server.bots_lock.lock().await;
        let home = server.home.clone();
        let path_str = params.path.clone();
        tokio::task::spawn_blocking(move || {
            release_worktree_with_grants_sync(&home, Path::new(&path_str), &sessions)
        })
        .await
        .map_err(internal)??
    };
    if released {
        server.notify("sessions/changed", Value::Null);
    }
    value(BotWorktreeReleaseResult {
        path: params.path,
        released,
    })
}

#[cfg(feature = "workspace")]
async fn apply_adopt_worktree(
    server: &Server,
    wt_path: &str,
    owner_id: String,
    coord_id: Option<ThreadId>,
) -> Result<bool, rpc::Error> {
    let sessions = collect_worktree_sessions(server, wt_path).await?;
    let _guard = server.bots_lock.lock().await;
    let home = server.home.clone();
    let path = PathBuf::from(wt_path);
    tokio::task::spawn_blocking(move || {
        adopt_worktree_with_grants_sync(&home, &path, &owner_id, coord_id, &sessions)
    })
    .await
    .map_err(internal)?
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
    let adopted =
        apply_adopt_worktree(server, &params.path, bot.id.clone(), coord_id.clone()).await?;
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
fn worktree_session_summary(
    wt_path: &Path,
    live_snaps: &[LiveSessionSnap],
    summaries: &[Summary],
) -> Option<(String, String, &'static str)> {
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
        let first_user =
            first_user_in_turns(&live.turns).or_else(|| persisted.map(|s| s.first_message.clone()));
        let title = resolve_display_title(meta.title.as_deref(), first_user.as_deref());
        return Some((live.session_id.clone(), title, live_state_name(live.state)));
    }
    summaries
        .iter()
        .filter(|s| {
            s.meta.archived_at.is_none()
                && tiechui_workspace::is_path_within(&s.header.cwd, wt_path)
        })
        .max_by_key(|s| s.modified)
        .map(|sum| {
            let title = resolve_display_title(sum.meta.title.as_deref(), Some(&sum.first_message));
            (sum.header.id.clone(), title, "persisted")
        })
}

#[cfg(feature = "workspace")]
async fn build_adopt_wakeup_message(server: &Server, wt_path: &str, goal: Option<&str>) -> String {
    let home = server.home.clone();
    let path_owned = wt_path.to_owned();
    let live_snaps = snapshot_open_sessions(server);
    let info = tokio::task::spawn_blocking(move || {
        let path = Path::new(&path_owned);
        let wt = tiechui_workspace::session_worktree(&home, path);
        let project_label = wt
            .as_ref()
            .map(|entry| resolve_worktree_project_label(&home, entry))
            .unwrap_or_else(|| path_owned.clone());
        let cancel = CancellationToken::new();
        let summaries = tiechui_session::summaries_without_text(&home, None, &cancel)
            .map(|(s, _)| s)
            .unwrap_or_default();
        let session = worktree_session_summary(path, &live_snaps, &summaries);
        (wt, project_label, session)
    })
    .await
    .ok();
    let (branch, base_branch, project_label, session_line) = match info {
        Some((Some(wt), proj, session)) => {
            let sess = session
                .map(|(sid, title, state)| format!("{sid}（{title}，状态：{state}）"))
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
            "- 交接目标：{g}\n请按交接目标查看该 Worktree 既有会话与代码上下文，并通过 `session_read` / `session_send` 继续推进。"
        ),
        None => "- 交接目标：（未指定）\n用户暂未填写具体交接目标。请简短确认已接管该 Worktree，并向用户询问接下来希望如何处理；在得到用户明确指示前不要擅自修改代码或向该 Worktree 派发写操作。".into(),
    };
    format!(
        "<bot_worktree_notification event=\"adopted\" branch=\"{branch}\" worktree_path=\"{wt_path}\">\n用户已将一个项目受管 Worktree 移交给你负责跟进：\n- 所属项目：{project_label}\n- Worktree 分支：{branch}（基准：{base_branch}，路径：{wt_path}）\n- 关联会话：{session_line}\n{instruction}\n</bot_worktree_notification>"
    )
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
pub(super) fn on_session_event(server: &Arc<Server>, live: &Arc<Live>, event_kind: &EventKind) {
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
    if wt.owner_bot_id.is_none() {
        return;
    }
    server.notify("sessions/changed", Value::Null);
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
pub(super) async fn fallback_to_bot_main_chat(
    server: &Arc<Server>,
    bot: &BotRecord,
    target_cwd: &Path,
) -> Result<ThreadId, String> {
    let main_id = super::bots::ensure_bot_main_chat(server, bot).await?;
    let (home, bid, wt_cwd, mid) = (
        server.home.clone(),
        bot.id.clone(),
        target_cwd.to_path_buf(),
        main_id.clone(),
    );
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(wt) = tiechui_workspace::session_worktree(&home, &wt_cwd)
            && wt.owner_bot_id.as_deref() == Some(bid.as_str())
            && wt.coordinator_session_id.as_ref() != Some(&mid)
            && let Err(err) =
                tiechui_workspace::update_worktree_coordinator(&home, Path::new(&wt.path), mid)
        {
            eprintln!(
                "chui: failed to repoint worktree {} to main chat: {}",
                wt.path, err.0
            );
        }
    })
    .await;
    Ok(main_id)
}

#[cfg(test)]
mod project_settings_tests {
    #[cfg(all(unix, feature = "workspace"))]
    use std::path::PathBuf;

    #[cfg(all(unix, feature = "workspace"))]
    use tiechui_protocol::app::BotCreateParams;
    #[cfg(all(unix, feature = "workspace"))]
    use tiechui_protocol::{
        BotProjectEntry, CLAUDE_PROJECT_SETTINGS_EVENT, ClaudeProjectSettingsDecision,
        ClaudeProjectSettingsEvent,
    };

    #[cfg(all(unix, feature = "workspace"))]
    use super::super::bot_sessions::bot_permission_tests::{open_live_with_mode, write_test_home};
    #[cfg(all(unix, feature = "workspace"))]
    use super::super::orchestration::tests::grant_bot_project;
    #[cfg(all(unix, feature = "workspace"))]
    use super::*;
    #[cfg(all(unix, feature = "workspace"))]
    use crate::session_tools::{
        CallerKind, SessionAction, SessionCaller, SessionStartParams, SessionToolHost as _,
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
        write_test_home(&home, Some("rules"));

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
        let bot = server
            .workspace
            .bots()
            .unwrap()
            .create(
                &BotCreateParams {
                    name: "claude-bot".into(),
                    runtime: Some("claude".into()),
                    permission_mode: Some("yolo".into()),
                    ..Default::default()
                },
                Path::new("/usr/bin/true"),
            )
            .unwrap();
        grant_bot_project(&home, &bot.id, &repo, "yolo");
        let (coord_id, _) = open_live_with_mode(&server, None, bot.path.clone(), "yolo").await;
        let dispatch = |prompt: &str| {
            let server = server.clone();
            let bot = bot.clone();
            let coord_id = coord_id.clone();
            let prompt = prompt.to_owned();
            async move {
                let caller = SessionCaller {
                    session_id: coord_id.0,
                    cwd: bot.path.clone(),
                    kind: CallerKind::Bot {
                        bot_id: bot.id.clone(),
                    },
                };
                let text = server
                    .orchestration
                    .execute(
                        caller,
                        SessionAction::Start(Box::new(SessionStartParams {
                            prompt,
                            project: Some("bot-repo".into()),
                            title: None,
                            worktree: None,
                            base_branch: None,
                            runtime: Some("claude".into()),
                            model: None,
                            thinking: None,
                            runtime_options: None,
                        })),
                    )
                    .await
                    .unwrap();
                serde_json::from_str::<Value>(&text).unwrap()
            }
        };

        let first = dispatch("first task").await;
        let wt1_path = PathBuf::from(first["cwd"].as_str().unwrap());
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
pub(super) mod bot_permission_tests {
    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) mod inner {
        use std::path::PathBuf;

        use serde_json::json;
        use tiechui_protocol::{BotProjectEntry, PERMISSION_MODE_EVENT};
        use tiechui_session::SessionStore;

        use super::super::super::bot_sessions::{
            bot_permission_tests::{codex_handshake_steps, install_fake_codex_script},
            find_session_file_sync,
        };
        use super::super::super::lock;
        use super::super::*;

        pub(in crate::app_server) fn init_repo_and_project(home: &Path, repo: &Path) {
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

        pub(in crate::app_server) fn install_fake_codex(dir: &Path, bin: &Path) -> PathBuf {
            let mut steps = codex_handshake_steps("thr-bot-perm");
            steps.extend([
                json!({"expect": {"method": "turn/start"}}),
                json!({"emit": {"id": "$id", "result": {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}}}),
                json!({"emit": {"method": "turn/completed", "params": {"threadId": "thr-bot-perm", "turn": {"id": "turn-1", "items": [], "status": "completed"}}}}),
            ]);
            install_fake_codex_script(dir, bin, &steps)
        }

        fn read_jsonl(path: &Path) -> Vec<Value> {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }

        fn assert_claude_wire_mode(expected: &str, claude_log: &Path) {
            let launches = crate::trust::mock_claude::read_launches(claude_log);
            let argv = launches.last().unwrap()["argv"].as_array().unwrap();
            let flag = match expected {
                "yolo" => "bypassPermissions",
                "auto" => "auto",
                _ => "manual",
            };
            assert!(
                argv.windows(2)
                    .any(|pair| pair[0] == "--permission-mode" && pair[1] == flag),
                "claude expected --permission-mode {flag}, got {argv:?}"
            );
        }

        fn assert_codex_wire_mode(expected: &str, codex_log: &Path) {
            let starts: Vec<Value> = read_jsonl(codex_log)
                .into_iter()
                .filter(|entry| entry["method"] == "thread/start")
                .collect();
            let params = &starts.last().unwrap()["params"];
            let (approval, sandbox) = match expected {
                "yolo" => ("never", "danger-full-access"),
                "auto" => ("on-request", "workspace-write"),
                _ => ("untrusted", "read-only"),
            };
            assert_eq!(params["approvalPolicy"], approval, "{params}");
            assert_eq!(params["sandbox"], sandbox, "{params}");
        }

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

        pub(in crate::app_server) fn assert_runtime_wire_mode(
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

        pub(in crate::app_server) async fn read_worker_mode(
            server: &Server,
            worker_id: &ThreadId,
        ) -> String {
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
    }
}
