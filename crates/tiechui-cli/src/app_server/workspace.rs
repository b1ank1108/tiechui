use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tiechui_protocol::app::TrashWorktreePolicy;
use tiechui_protocol::rpc::Id;
use tiechui_protocol::workspace::*;
use tiechui_workspace::{self as ws, Sink, Workspace};
use tokio_util::sync::CancellationToken;

use super::{Reply, Server, SwitchTarget, check_switch_safety, internal, lock, parse, value};

#[derive(Default)]
pub(super) struct TrashPlan {
    pub(super) confirm_dirty: Option<WorktreeEntry>,
    pub(super) worktree: Option<WorktreeEntry>,
    pub(super) remove_force: Option<bool>,
}

impl TrashPlan {
    fn keep(entry: WorktreeEntry) -> Self {
        Self {
            confirm_dirty: None,
            worktree: Some(entry),
            remove_force: None,
        }
    }

    fn remove(entry: WorktreeEntry, force: bool) -> Self {
        Self {
            confirm_dirty: None,
            worktree: Some(entry),
            remove_force: Some(force),
        }
    }

    fn confirm(entry: WorktreeEntry) -> Self {
        Self {
            confirm_dirty: Some(entry),
            worktree: None,
            remove_force: None,
        }
    }
}

pub(super) fn new(home: PathBuf, sink: Sink) -> Arc<Workspace> {
    Arc::new(Workspace::with_home(home, sink))
}

pub(super) fn handles(method: &str) -> bool {
    ["fs/", "git/", "worktree/", "terminal/", "ports/"]
        .iter()
        .any(|group| method.starts_with(group))
}

pub(super) fn respond_terminal_attach(
    server: &Arc<Server>,
    client_id: u64,
    out: &super::ClientOut,
    id: Id,
    params: Value,
) {
    let parsed: TerminalParams = match parse(params) {
        Ok(p) => p,
        Err(error) => {
            server.respond(client_id, out, id, Err(error));
            return;
        }
    };
    let mut reply_id = Some(id);
    let outcome = server.workspace.attach_terminal_since_with(
        &parsed.id,
        parsed.resume_token.as_deref(),
        parsed.since_seq,
        |attached| {
            reply_id
                .take()
                .is_none_or(|id| super::enqueue_reply(out, id, value(attached)))
        },
    );
    match outcome {
        Ok(true) => {}
        Ok(false) => server.remove_client(client_id),
        Err(error) => {
            if let Some(id) = reply_id.take() {
                server.respond(client_id, out, id, Err(internal(error.0)));
            }
        }
    }
}

pub(super) async fn dispatch(
    server: &Arc<Server>,
    client_id: u64,
    rpc_id: &Id,
    method: &str,
    params: Value,
) -> Reply {
    if super::textgen::handles_git(method) {
        return super::textgen::dispatch_git(server, client_id, rpc_id, method, params).await;
    }
    if method == "git/pr_details" {
        let p: PullRequestDetailsParams = parse(params)?;
        let id = ws::github::PullRequestId::new(&p.repo, p.number)
            .ok_or_else(|| super::invalid("invalid GitHub repository or pull request number"))?;
        let home = server.home.clone();
        let github = tokio::task::spawn_blocking(move || {
            ws::root(&p.root).map(|root| ws::github::GitHub::new(root, git_env(&home)))
        })
        .await
        .map_err(internal)?
        .map_err(|error| internal(error.0))?;
        return value(github.details(&id).await);
    }
    if method == "worktree/cleanup" {
        return server.run_worktree_cleanup(true).await.and_then(value);
    }
    if method == "worktree/cleanup_status" {
        return server.worktree_cleanup_status().await.and_then(value);
    }
    if method == "fs/cancel_search" {
        return super::textgen::cancel_search(server, params);
    }
    if method == "fs/search" {
        return dispatch_search(server, client_id, rpc_id, params).await;
    }
    if method == "fs/write" {
        return dispatch_fs_write(server, params).await;
    }
    if method == "git/run" {
        return dispatch_git_run(server, params).await;
    }
    let worker = server.clone();
    let method_owned = method.to_owned();
    let reply =
        tokio::task::spawn_blocking(move || handle(&worker, client_id, &method_owned, params))
            .await
            .map_err(internal)??;
    if method == "worktree/remove" {
        server.prune_worktree_cleanup_cache();
    }
    Ok(reply)
}

async fn dispatch_git_run(server: &Arc<Server>, params: Value) -> Reply {
    let p: GitRunParams = parse(params)?;
    let needs_gate = matches!(
        p.op,
        GitOp::Checkout { .. }
            | GitOp::CheckoutCommit { .. }
            | GitOp::CherryPick { .. }
            | GitOp::Revert { .. }
    );
    let _gate = if needs_gate {
        Some(server.checkout_gate.write().await)
    } else {
        None
    };
    let worker = server.clone();
    let output = tokio::task::spawn_blocking(move || {
        let env = git_env(&worker.home);
        ws::run_with_checkout_check(&ws::root(&p.root)?, &p.op, &env, |root| {
            check_checkout_sessions(&worker, root)
        })
    })
    .await
    .map_err(internal)?
    .map_err(|error| internal(error.0))?;
    value(GitRunResult { output })
}

async fn dispatch_search(
    server: &Arc<Server>,
    client_id: u64,
    rpc_id: &Id,
    params: Value,
) -> Reply {
    let params: SearchParams = parse(params)?;
    let request_id = params.request_id.clone();
    let home = server.home.clone();
    super::textgen::run_cancellable(
        server,
        client_id,
        rpc_id,
        request_id.as_deref(),
        |cancel| async move {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let flag_for_watch = Arc::clone(&cancel_flag);
            let cancel_for_watch = cancel.clone();
            let watch_task = tokio::spawn(async move {
                cancel_for_watch.cancelled().await;
                flag_for_watch.store(true, Ordering::Relaxed);
            });
            let flag_for_worker = Arc::clone(&cancel_flag);
            let joined = tokio::task::spawn_blocking(move || {
                ws::search_with_home_cancellable(
                    Some(&home),
                    &ws::root(&params.root)?,
                    &params,
                    Some(&flag_for_worker),
                )
            })
            .await;
            watch_task.abort();
            joined
                .map_err(internal)?
                .map_err(|error| internal(error.0))
                .and_then(value)
        },
    )
    .await
}

async fn dispatch_fs_write(server: &Server, params: Value) -> Reply {
    let params: WriteParams = parse(params)?;
    let bot_root = params.root.clone();
    let bot_path = params.path.clone();
    let home = server.home.clone();
    let bot_sessions = Arc::clone(&server.bot_sessions);
    let reply = tokio::task::spawn_blocking(move || write_file_sync(&home, &bot_sessions, &params))
        .await
        .map_err(internal)??;
    notify_bot_file_written(server, &bot_root, &bot_path);
    Ok(reply)
}

fn normalize_rel_bot_file(rel_path: &str) -> &str {
    rel_path
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
}

fn same_bot_root(root: &Path, bot_dir: &Path) -> bool {
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let bot_canon = bot_dir
        .canonicalize()
        .unwrap_or_else(|_| bot_dir.to_path_buf());
    root_canon == bot_canon
}

fn bot_for_memory_write(
    home: &Path,
    root: &Path,
    rel_path: &str,
) -> Option<tiechui_protocol::app::BotRecord> {
    if !normalize_rel_bot_file(rel_path).eq_ignore_ascii_case("MEMORY.md") {
        return None;
    }
    let bot = ws::bot_for_cwd(home, root)?;
    same_bot_root(root, &bot.path).then_some(bot)
}

fn write_file_sync(
    home: &Path,
    bot_sessions: &super::bot_sessions::BotSessionHub,
    params: &WriteParams,
) -> Reply {
    let root = ws::root(&params.root).map_err(|error| internal(error.0))?;
    if let Some(bot) = bot_for_memory_write(home, &root, &params.path) {
        return write_bot_memory_sync(&bot, &root, bot_sessions, params);
    }
    ws::write(
        &root,
        &params.path,
        &params.text,
        params.expected.as_deref(),
    )
    .map_err(|error| internal(error.0))
    .and_then(value)
}

fn write_bot_memory_sync(
    bot: &tiechui_protocol::app::BotRecord,
    root: &Path,
    bot_sessions: &super::bot_sessions::BotSessionHub,
    params: &WriteParams,
) -> Reply {
    let written = ws::with_bot_memory_lock(&bot.path, || {
        let before = std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap_or_default();
        let written = ws::write(root, &params.path, &params.text, params.expected.as_deref())
            .map_err(|error| ws::BotError::internal(error.0))?;
        bot_sessions.refresh_memory_baseline_from_text(&bot.id, &params.text);
        if let Err(err) = ws::record_manual_memory_changes_locked(&bot.path, &before, &params.text)
        {
            eprintln!(
                "chui: failed to record manual MEMORY.md deletions: {}",
                err.message
            );
        }
        Ok(written)
    })
    .map_err(|error| internal(error.message))?;
    value(written)
}

fn notify_bot_file_written(server: &Server, root: &str, rel_path: &str) {
    let Ok(root_path) = ws::root(root) else {
        return;
    };
    let Some(bot) = ws::bot_for_cwd(&server.home, &root_path) else {
        return;
    };
    if !same_bot_root(&root_path, &bot.path) {
        return;
    }
    let normalized = normalize_rel_bot_file(rel_path);
    if normalized.eq_ignore_ascii_case("SOUL.md") {
        server
            .bot_sessions
            .mark_context_dirty(&bot.id, super::bot_sessions::BotContextChange::Soul);
    } else if normalized.eq_ignore_ascii_case("MEMORY.md") {
        server
            .bot_sessions
            .mark_context_dirty(&bot.id, super::bot_sessions::BotContextChange::Memory);
    }
}

pub(super) fn sweep_worktrees(
    home: &Path,
    live: &[ws::LiveWorktreeSession],
) -> Result<WorktreeCleanupStatus, String> {
    let config = crate::setup::user_config(&home.join("config.toml"))?;
    let policy = ws::WorktreeCleanupPolicy {
        auto_clean_idle_days: config.worktrees.auto_clean_idle_days,
        auto_clean_on_session_delete: config.worktrees.auto_clean_on_session_delete,
    };
    let env = config.network.subprocess_env();
    ws::cleanup_worktrees(home, policy, live, &env).map_err(|e| e.0)
}

pub(super) fn plan_session_trash(
    home: &Path,
    session_path: &Path,
    live_info: Option<(String, PathBuf)>,
    policy: TrashWorktreePolicy,
    live_sessions: &[ws::LiveSessionCwd],
    cancel: &CancellationToken,
) -> Result<TrashPlan, String> {
    let Some((session_id, cwd)) = resolve_session_target(session_path, live_info, cancel) else {
        return Ok(TrashPlan::default());
    };
    let env = git_env(home);
    let Some(entry) = ws::managed_worktree_with_env(home, &cwd, &env).map_err(|e| e.0)? else {
        return Ok(TrashPlan::default());
    };
    if ws::check_worktree_isolation(home, &cwd, &session_id, live_sessions)
        .map_err(|e| e.0)?
        .is_some()
    {
        return Ok(TrashPlan::keep(entry));
    }
    Ok(decide_sole_worktree_plan(entry, policy))
}

fn resolve_session_target(
    session_path: &Path,
    live_info: Option<(String, PathBuf)>,
    cancel: &CancellationToken,
) -> Option<(String, PathBuf)> {
    if live_info.is_some() {
        return live_info;
    }
    let store = tiechui_session::SessionStore::open_read_only(session_path, cancel).ok()?;
    Some((store.header().id.clone(), store.header().cwd.clone()))
}

fn decide_sole_worktree_plan(entry: WorktreeEntry, policy: TrashWorktreePolicy) -> TrashPlan {
    match (entry.dirty, policy) {
        (false, TrashWorktreePolicy::Keep) => TrashPlan::keep(entry),
        (false, _) => TrashPlan::remove(entry, false),
        (true, TrashWorktreePolicy::AskIfDirty) => TrashPlan::confirm(entry),
        (true, TrashWorktreePolicy::ForceRemove) => TrashPlan::remove(entry, true),
        (true, TrashWorktreePolicy::Auto | TrashWorktreePolicy::Keep) => TrashPlan::keep(entry),
    }
}

pub(super) fn remove_trashed_worktree(
    home: &Path,
    wt_path: &Path,
    force: bool,
) -> Result<bool, String> {
    match ws::remove_worktree_with_env(home, wt_path, force, &git_env(home)) {
        Ok(_) => Ok(true),
        Err(err) if !force && err.0.contains("uncommitted changes") => Ok(false),
        Err(err) => Err(err.0),
    }
}

fn call<P: DeserializeOwned, R: Serialize>(
    params: Value,
    work: impl FnOnce(P) -> ws::Result<R>,
) -> Reply {
    work(parse(params)?)
        .map_err(|error| internal(error.0))
        .and_then(value)
}

pub(super) fn git_env(home: &Path) -> BTreeMap<String, String> {
    crate::setup::user_config(&home.join("config.toml"))
        .map(|config| config.network.subprocess_env())
        .unwrap_or_default()
}

fn check_checkout_sessions(server: &Server, root: &Path) -> ws::Result<()> {
    let sessions: Vec<_> = lock(&server.sessions).values().cloned().collect();
    if sessions.is_empty() {
        return Ok(());
    }
    let worktrees = ws::WorktreeRegistrySnapshot::load(&server.home);
    for live in sessions {
        if !ws::is_path_within(&live.cwd, root) {
            continue;
        }
        if let Some(wt_path) = worktrees.worktree_path_for_cwd(&live.cwd)
            && !ws::is_path_within(root, wt_path)
        {
            continue;
        }
        check_switch_safety(&live, SwitchTarget::Branch)
            .map_err(|reason| ws::Error(format!("{reason}，无法切换分支")))?;
    }
    Ok(())
}

fn handle(server: &Server, client_id: u64, method: &str, params: Value) -> Reply {
    let home = &server.home;
    let workspace = &server.workspace;
    match method {
        "fs/tree" => call(params, |p: RootParams| {
            ws::tree_with_home(Some(home), &ws::root(&p.root)?)
        }),
        "fs/list" => call(params, |p: FileParams| {
            ws::list(&ws::root(&p.root)?, &p.path)
        }),
        "fs/read" => call(params, |p: FileParams| {
            ws::read(&ws::root(&p.root)?, &p.path)
        }),
        "fs/create" => call(params, |p: FileParams| {
            ws::create(&ws::root(&p.root)?, &p.path)
        }),
        "fs/mkdir" => call(params, |p: FileParams| {
            ws::mkdir(&ws::root(&p.root)?, &p.path)
        }),
        "fs/delete" => call(params, |p: FileParams| {
            ws::delete(&ws::root(&p.root)?, &p.path)
        }),
        "fs/rename" => call(params, |p: MoveParams| {
            ws::rename(&ws::root(&p.root)?, &p.from, &p.to)
        }),
        "fs/watch" => call(params, |p: RootParams| workspace.watch(&ws::root(&p.root)?)),
        "fs/unwatch" => call(params, |p: RootParams| {
            workspace.unwatch(&ws::root(&p.root)?);
            Ok(())
        }),
        "git/status" => call(params, |p: RootParams| {
            ws::status_with_env(&ws::root(&p.root)?, &git_env(home))
        }),
        "git/compare" => call(params, |p: CompareParams| {
            ws::compare_with_env(&ws::root(&p.root)?, &p.base, &git_env(home))
        }),
        "git/log" => call(params, |p: LogParams| {
            ws::log_with_env(&ws::root(&p.root)?, p.limit, &git_env(home))
        }),
        "git/graph" => call(params, |p: GraphParams| {
            ws::graph_with_env(
                &ws::root(&p.root)?,
                p.limit,
                p.cursor.as_deref(),
                &git_env(home),
            )
        }),
        "git/commit_files" => call(params, |p: CommitFilesParams| {
            ws::commit_files_with_env(&ws::root(&p.root)?, &p.hash, &git_env(home))
        }),
        "git/show" => call(params, |p: ShowParams| {
            ws::show_with_env(&ws::root(&p.root)?, &p.rev, &p.path, &git_env(home))
        }),
        "git/branches" => call(params, |p: RootParams| {
            ws::branches_with_env(&ws::root(&p.root)?, &git_env(home))
        }),
        "git/pr" => call(params, |p: RootParams| {
            ws::pull_request_with_env(&ws::root(&p.root)?, &git_env(home))
        }),
        _ if method.starts_with("worktree/") => handle_worktree(home, method, params),
        "terminal/shells" => value(workspace.terminal_shells()),
        "terminal/create" => call(params, |p: TerminalCreateParams| {
            workspace.create_terminal(p)
        }),
        "terminal/write" => call(params, |p: TerminalWriteParams| {
            workspace.write_terminal(&p.id, &p.data)
        }),
        "terminal/resize" => call(params, |p: TerminalResizeParams| {
            workspace.resize_terminal(&p)
        }),
        "terminal/kill" => call(params, |p: TerminalParams| {
            workspace.kill_terminal(&p.id);
            Ok(())
        }),
        "ports/list" => call(params, |p: PortsListParams| {
            workspace.list_ports_for_client(client_id, &p.roots)
        }),
        "ports/stop" => call(params, |p: PortStopParams| workspace.stop_port(&p)),
        _ => handle_transfer(workspace, client_id, method, params),
    }
}

fn handle_transfer(workspace: &Workspace, client_id: u64, method: &str, params: Value) -> Reply {
    match method {
        "fs/stat_many" => call(params, |p: StatManyParams| {
            ws::stat_many(Path::new(&p.root), &p.paths)
        }),
        "fs/upload_start" => call(params, |p: UploadStartParams| {
            workspace.upload_start(client_id, &p)
        }),
        "fs/upload_write" => call(params, |p: UploadWriteParams| {
            workspace.upload_write(client_id, &p)
        }),
        "fs/upload_finish" => call(params, |p: TransferParams| {
            workspace.upload_finish(client_id, &p.transfer_id)
        }),
        "fs/upload_abort" => call(params, |p: TransferParams| {
            workspace.upload_abort(client_id, &p.transfer_id)
        }),
        "fs/download_start" => call(params, |p: DownloadStartParams| {
            workspace.download_start_with_id(client_id, &p.root, &p.path, p.transfer_id.as_deref())
        }),
        "fs/download_read" => call(params, |p: DownloadReadParams| {
            workspace.download_read(client_id, &p)
        }),
        "fs/download_abort" => call(params, |p: TransferParams| {
            workspace.download_abort(client_id, &p.transfer_id)
        }),
        _ => Err(super::failure(-32601, format!("unknown method {method}"))),
    }
}

fn handle_worktree(home: &Path, method: &str, params: Value) -> Reply {
    match method {
        "worktree/create" => call(params, |p: WorktreeCreateParams| {
            ws::create_worktree_with_options(
                home,
                &ws::root(&p.root)?,
                ws::CreateWorktreeOptions {
                    base_branch: p.base_branch,
                    carry_changes: p.carry_changes,
                    post_create_timeout: None,
                },
                &git_env(home),
            )
        }),
        "worktree/list" => call(params, |p: WorktreeListParams| {
            let root = p.root.as_deref().map(ws::root).transpose()?;
            ws::list_worktrees_with_env(home, root.as_deref(), &git_env(home))
        }),
        "worktree/remove" => call(params, |p: WorktreeRemoveParams| {
            ws::remove_worktree_with_env(home, &ws::root(&p.path)?, p.force, &git_env(home))
        }),
        _ => Err(super::failure(-32601, format!("unknown method {method}"))),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;

    fn assert_frame_order_around_attach(frames: &[Value], idx: usize, attached: &TerminalAttached) {
        for before in &frames[..idx] {
            match before.get("method").and_then(Value::as_str) {
                Some("terminal/output") => {
                    let seq = before["params"]["seq"].as_u64().unwrap();
                    assert!(
                        seq <= attached.seq,
                        "output seq {seq} preceded attach reply seq {}",
                        attached.seq
                    );
                }
                Some("terminal/exit") => {
                    assert!(
                        attached.exit.is_some(),
                        "terminal/exit preceded attach reply with exit=None"
                    );
                }
                _ => {}
            }
        }
        for after in &frames[idx + 1..] {
            if after.get("method").and_then(Value::as_str) == Some("terminal/output") {
                let seq = after["params"]["seq"].as_u64().unwrap();
                assert!(
                    seq > attached.seq,
                    "stale output seq {seq} <= attach reply seq {} arrived after reply",
                    attached.seq
                );
            }
        }
    }

    #[tokio::test]
    async fn terminal_attach_reply_is_ordered_with_live_output_and_exit_broadcasts() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let server = Server::new(home);
        let (client_id, out, mut rx) = server.add_client();

        server
            .workspace
            .create_terminal(TerminalCreateParams {
                id: "t-order".into(),
                cwd: work.to_string_lossy().into_owned(),
                cols: 80,
                rows: 24,
                env: None,
            })
            .unwrap();

        #[cfg(unix)]
        let script = concat!(
            "printf '\\033[6n\\033[31mRED\\033[0m\\n'; ",
            "i=0; while [ $i -lt 40 ]; do printf 'burst-%02d\\n' $i; i=$((i+1)); done; ",
            "exit 0\n"
        );
        #[cfg(windows)]
        let script = "for /L %i in (1,1,40) do @echo burst-%i\r\nexit 0\r\n";

        server.workspace.write_terminal("t-order", script).unwrap();

        let mut frames = Vec::<Value>::new();
        let mut saw_exit = false;
        let mut next_id = 1_i64;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !saw_exit && Instant::now() < deadline {
            respond_terminal_attach(
                &server,
                client_id,
                &out,
                Id::Number(next_id),
                json!({ "id": "t-order" }),
            );
            next_id += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
            while let Some(line) = rx.try_recv() {
                let parsed: Value = serde_json::from_str(&line).unwrap();
                if parsed.get("method").and_then(Value::as_str) == Some("terminal/exit") {
                    saw_exit = true;
                }
                frames.push(parsed);
            }
        }
        assert!(saw_exit, "terminal should exit within timeout");

        let final_id = next_id;
        respond_terminal_attach(
            &server,
            client_id,
            &out,
            Id::Number(final_id),
            json!({ "id": "t-order" }),
        );
        while let Some(line) = rx.try_recv() {
            frames.push(serde_json::from_str(&line).unwrap());
        }

        let mut reply_count = 0usize;
        let mut final_buffer = String::new();
        for (idx, frame) in frames.iter().enumerate() {
            let Some(result) = frame.get("result") else {
                continue;
            };
            reply_count += 1;
            let attached: TerminalAttached = serde_json::from_value(result.clone()).unwrap();
            if frame.get("id").and_then(Value::as_i64) == Some(final_id) {
                final_buffer = attached.buffer.clone();
            }
            assert_frame_order_around_attach(&frames, idx, &attached);
        }
        assert!(reply_count >= 2, "expected multiple attach replies");
        #[cfg(unix)]
        {
            let live_stream: String = frames
                .iter()
                .filter(|f| f.get("method").and_then(Value::as_str) == Some("terminal/output"))
                .filter_map(|f| f["params"]["data"].as_str())
                .collect();
            assert!(
                live_stream.contains("\x1b[6n"),
                "live terminal/output must pass device queries through untouched"
            );
            assert!(
                !final_buffer.contains("\x1b[6n"),
                "device query leaked into replay buffer: {final_buffer:?}"
            );
            assert!(
                final_buffer.contains("\x1b[31mRED\x1b[0m"),
                "SGR sequence missing from replay buffer: {final_buffer:?}"
            );
        }

        server.workspace.kill_terminal("t-order");
        server.shutdown.cancel();
    }
}
