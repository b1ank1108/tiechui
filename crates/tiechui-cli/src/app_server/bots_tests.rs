use std::path::Path;

use serde_json::{Value, json};
use tiechui_protocol::app::{
    BOTS_DISABLED_CODE, BotDeleteResult, BotMemoryUndoResult, BotMemoryUndoStatus, BotRecord,
    BotResetHomeResult, BotsChanged, ConfigValues, DaemonStatus, LiveState, SessionSummary,
    Snapshot, TrashResult,
};
use tiechui_protocol::workspace::WorktreeEntry;
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, BotGrant, BotGrantsResult, BotProjectEntry,
    BotWorktreeAdoptResult, EventKind, InputContent, InputDelivery, Op, ThreadId,
};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::tests::{TestClient, isolated_home_child, sse_chat};
use super::worktree_tests::{
    append_turn, assert_doctor_ok, init_repo, new_configured_client, run_user_turn,
    setup_mock_server_and_client, sse_tool_calls,
};

#[cfg(unix)]
fn set_mode_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn set_mode_0600(_path: &Path) {}

#[cfg(unix)]
fn assert_mode(path: &Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(
        mode,
        expected,
        "unexpected mode {mode:04o} on {}",
        path.display()
    );
}

async fn wait_bots_changed(client: &mut TestClient) -> BotsChanged {
    client
        .wait_matching("bots/changed", |msg| {
            if msg.get("method") != Some(&json!("bots/changed")) {
                return None;
            }
            Some(serde_json::from_value(msg["params"].clone()).unwrap())
        })
        .await
}

async fn attach_lightweight_title_mock(client: &mut TestClient) -> MockServer {
    let light = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(sse_chat("自动生成的会话标题"), "text/event-stream"),
        )
        .mount(&light)
        .await;
    let _: Value = client
        .call_ok(
            "providers/save",
            json!({
                "name": "light",
                "wire": "openai-completions",
                "base_url": light.uri(),
                "api_key": "sk-light"
            }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "providers/save_model",
            json!({
                "provider": "light",
                "previous": null,
                "model": {
                    "id": "fast",
                    "context_window": 64000,
                    "max_output": 2048,
                    "levels": ["off"],
                    "mapping": {},
                    "images": false
                }
            }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "lightweight_model", "value": "light/fast" }),
        )
        .await;
    light
}

fn request_system_text(req: &wiremock::Request) -> String {
    let payload: Value = serde_json::from_slice(&req.body).unwrap();
    payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| matches!(m["role"].as_str(), Some("system" | "developer")))
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn verify_removed_methods_and_empty_bots(client: &mut TestClient, home: &Path) {
    assert!(client.call("session/open", json!({})).await.is_err());
    let err = client.call("unknown/method", json!({})).await.unwrap_err();
    assert_eq!(err["code"], -32601);

    let initial: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    assert!(initial.is_empty());
    assert!(!home.join("bots").exists());
}

async fn verify_bot_turn_and_prompt_injection(
    client: &mut TestClient,
    mock: &MockServer,
    bot: &BotRecord,
) -> Snapshot {
    let opened: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    assert_eq!(opened.worktree, None);

    client.drain_notices();
    let updated: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "chat_session_id": opened.thread_id }),
        )
        .await;
    assert_eq!(updated.chat_session_id, Some(opened.thread_id.clone()));
    let changed = wait_bots_changed(client).await;
    assert_eq!(changed.bots.len(), 1);

    let _ = run_user_turn(client, &opened.thread_id, "检查工作目录与提示词").await;
    client.drain_title_tasks().await;

    let recorded_pwd = std::fs::read_to_string(bot.path.join("pwd.txt")).unwrap();
    assert_eq!(
        Path::new(recorded_pwd.trim()).canonicalize().unwrap(),
        bot.path.canonicalize().unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(bot.path.join("sub/out.txt")).unwrap(),
        "bot-ok\n"
    );

    let requests = mock.received_requests().await.unwrap();
    let sys_prompt = request_system_text(&requests[0]);
    assert!(sys_prompt.contains("<bot_soul"), "{sys_prompt}");
    assert!(
        sys_prompt.contains("负责值班巡检与日志排障。"),
        "{sys_prompt}"
    );
    assert!(sys_prompt.contains("<bot_memory"), "{sys_prompt}");
    assert!(sys_prompt.contains("参考笔记"), "{sys_prompt}");
    assert!(sys_prompt.contains("session_start"), "{sys_prompt}");
    assert!(sys_prompt.contains("session_read"), "{sys_prompt}");

    let listed: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": bot.path }))
        .await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].thread_id, opened.thread_id);
    assert_eq!(listed[0].title.as_deref(), Some("主对话"));
    assert_eq!(listed[0].live, Some(LiveState::Idle));

    opened
}

async fn verify_reset_home_reloads_updated_soul_and_truncated_memory(
    client: &mut TestClient,
    mock: &MockServer,
    bot: &BotRecord,
    old_main: &Snapshot,
) {
    std::fs::write(
        bot.path.join("SOUL.md"),
        "更新后的新职责：专门审计 SQL 慢查询。\n",
    )
    .unwrap();
    let long_memory = (1..=225)
        .map(|idx| format!("- 历史记忆第 {idx} 条"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(bot.path.join("MEMORY.md"), format!("{long_memory}\n")).unwrap();

    client.drain_notices();
    let renamed: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": bot.id,
                "name": "SQL 审计员",
                "avatar": null
            }),
        )
        .await;
    assert_eq!(renamed.name, "SQL 审计员");
    assert_eq!(renamed.avatar, None);
    assert_eq!(renamed.path, bot.path);
    let _ = wait_bots_changed(client).await;

    client.drain_notices();
    let reset: BotResetHomeResult = client
        .call_ok("bots/reset_home", json!({ "bot_id": bot.id }))
        .await;
    let _ = wait_bots_changed(client).await;
    client.wait_sessions_changed().await;
    assert_eq!(reset.previous_session_id, Some(old_main.thread_id.clone()));
    assert_ne!(reset.bot.chat_session_id, Some(old_main.thread_id.clone()));
    assert_eq!(reset.session.title.as_deref(), Some("主对话"));

    let new_snap: Snapshot = client
        .call_ok("session/open", json!({ "path": reset.session.path }))
        .await;
    let _ = run_user_turn(client, &new_snap.thread_id, "开始新的主对话").await;

    let requests = mock.received_requests().await.unwrap();
    let latest_sys = request_system_text(requests.last().unwrap());
    assert!(
        latest_sys.contains("更新后的新职责：专门审计 SQL 慢查询。"),
        "{latest_sys}"
    );
    assert!(latest_sys.contains("- 历史记忆第 200 条"), "{latest_sys}");
    assert!(!latest_sys.contains("- 历史记忆第 201 条"), "{latest_sys}");
    assert!(latest_sys.contains("25"), "{latest_sys}");

    let history: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": bot.path }))
        .await;
    assert_eq!(history.len(), 2);
    let old_entry = history
        .iter()
        .find(|s| s.thread_id == old_main.thread_id)
        .unwrap();
    assert_eq!(old_entry.live, None);
    assert_ne!(old_entry.title.as_deref(), Some("主对话"));
    assert_eq!(old_entry.first_message, "检查工作目录与提示词");
}

#[tokio::test]
async fn bots_crud_lazy_main_chat_prompt_injection_reset_home_and_doctor() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_CRUD_PROMPT_HOME",
        "app_server::bots_tests::bots_crud_lazy_main_chat_prompt_injection_reset_home_and_doctor",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let pwd = if cfg!(windows) { "pwd -W" } else { "pwd" };
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "call-bot-bash",
                "bash",
                json!({
                    "command": format!("{pwd} > pwd.txt && mkdir -m 0755 sub && printf 'bot-ok\\n' > sub/out.txt")
                }),
            )]),
            sse_chat("bot command finished"),
            sse_chat("new main chat ready"),
        ],
    )
    .await;
    let _light = attach_lightweight_title_mock(&mut client).await;

    verify_removed_methods_and_empty_bots(&mut client, &home).await;

    client.drain_notices();
    let created: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "值班巡检员",
                "avatar": "🛡️",
                "description": "负责值班巡检与日志排障。"
            }),
        )
        .await;
    let changed = wait_bots_changed(&mut client).await;
    assert_eq!(changed.bots, vec![created.clone()]);
    assert_eq!(created.chat_session_id, None);

    set_mode_0600(&home.join("providers.toml"));
    #[cfg(unix)]
    {
        assert_mode(&home.join("bots"), 0o700);
        assert_mode(&created.path, 0o700);
        assert_mode(&created.path.join("bot.json"), 0o600);
    }

    let first_main = verify_bot_turn_and_prompt_injection(&mut client, &mock, &created).await;
    verify_reset_home_reloads_updated_soul_and_truncated_memory(
        &mut client,
        &mock,
        &created,
        &first_main,
    )
    .await;

    assert_doctor_ok(&home).await;
    client.close().await;
}

async fn seed_project_and_worktree(home: &Path, repo: &Path) {
    let mut setup = new_configured_client(home).await;
    let wt: WorktreeEntry = setup
        .call_ok("worktree/create", json!({ "root": repo }))
        .await;
    let proj_snap: Snapshot = setup
        .call_ok(
            "session/open",
            json!({ "cwd": repo, "model": "fixture/m1" }),
        )
        .await;
    let wt_snap: Snapshot = setup
        .call_ok(
            "session/open",
            json!({ "cwd": wt.path, "model": "fixture/m1" }),
        )
        .await;
    setup.close().await;
    append_turn(Path::new(&proj_snap.path), "project turn");
    append_turn(Path::new(&wt_snap.path), "worktree turn");
}

async fn verify_dual_delete_policies(
    client: &mut TestClient,
    bot_keep: &BotRecord,
    bot_purge: &BotRecord,
) {
    let _: Value = client
        .call_ok(
            "terminal/create",
            json!({
                "id": "bot-keep-term",
                "cwd": bot_keep.path,
                "cols": 80,
                "rows": 24
            }),
        )
        .await;
    assert_eq!(
        client
            .call_ok::<DaemonStatus>("daemon/status", json!({}))
            .await
            .alive_terminals,
        1
    );

    client.drain_notices();
    let kept: BotDeleteResult = client
        .call_ok(
            "bots/delete",
            json!({ "bot_id": bot_keep.id, "delete_folder": false }),
        )
        .await;
    assert!(!kept.deleted_folder);
    let _ = wait_bots_changed(client).await;
    assert_eq!(
        client
            .call_ok::<DaemonStatus>("daemon/status", json!({}))
            .await
            .alive_terminals,
        0
    );
    assert!(bot_keep.path.join("SOUL.md").is_file());
    assert!(bot_keep.path.join("MEMORY.md").is_file());
    assert!(!bot_keep.path.join("bot.json").exists());

    let orig_json = std::fs::read_to_string(bot_purge.path.join("bot.json")).unwrap();
    let mut tampered: Value = serde_json::from_str(&orig_json).unwrap();
    tampered["id"] = json!("tampered-other-id");
    std::fs::write(
        bot_purge.path.join("bot.json"),
        serde_json::to_vec_pretty(&tampered).unwrap(),
    )
    .unwrap();
    set_mode_0600(&bot_purge.path.join("bot.json"));

    assert!(
        client
            .call(
                "bots/delete",
                json!({ "bot_id": bot_purge.id, "delete_folder": true })
            )
            .await
            .is_err()
    );
    assert!(bot_purge.path.join("SOUL.md").is_file());

    std::fs::write(bot_purge.path.join("bot.json"), orig_json).unwrap();
    set_mode_0600(&bot_purge.path.join("bot.json"));

    client.drain_notices();
    let purged: BotDeleteResult = client
        .call_ok(
            "bots/delete",
            json!({ "bot_id": bot_purge.id, "delete_folder": true }),
        )
        .await;
    assert!(purged.deleted_folder);
    let _ = wait_bots_changed(client).await;
    client.wait_sessions_changed().await;
    assert!(!bot_purge.path.exists());
    let remaining: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    assert!(remaining.is_empty());
}

#[tokio::test]
async fn bots_session_list_isolation_archive_trash_and_dual_delete_policies() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_ISOLATION_DELETE_HOME",
        "app_server::bots_tests::bots_session_list_isolation_archive_trash_and_dual_delete_policies",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let repo = workspace_dir.path().join("normal-repo");
    init_repo(&repo);
    seed_project_and_worktree(&home, &repo).await;

    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("r1"), sse_chat("r2"), sse_chat("r3")])
            .await;

    let bot_keep: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Keep Bot" }))
        .await;
    let bot_purge: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Purge Bot" }))
        .await;

    let s1: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot_purge.path }))
        .await;
    let _ = run_user_turn(&mut client, &s1.thread_id, "主对话提问").await;
    let s2: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot_purge.path }))
        .await;
    let _ = run_user_turn(&mut client, &s2.thread_id, "附加会话提问").await;
    let s_keep: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot_keep.path }))
        .await;
    let _ = run_user_turn(&mut client, &s_keep.thread_id, "保留目录提问").await;

    let bot_sessions: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": bot_purge.path }))
        .await;
    assert_eq!(bot_sessions.len(), 2);

    let proj_sessions: Vec<SessionSummary> =
        client.call_ok("session/list", json!({ "cwd": repo })).await;
    assert_eq!(proj_sessions.len(), 2);
    assert!(
        proj_sessions
            .iter()
            .all(|s| s.thread_id != s1.thread_id && s.thread_id != s2.thread_id)
    );

    let _: Value = client
        .call_ok(
            "session/archive",
            json!({ "path": s2.path, "archived": true }),
        )
        .await;
    let active_only: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": bot_purge.path }))
        .await;
    assert_eq!(active_only.len(), 1);
    let with_archived: Vec<SessionSummary> = client
        .call_ok(
            "session/list",
            json!({ "cwd": bot_purge.path, "archived": true }),
        )
        .await;
    assert_eq!(with_archived.len(), 2);

    let trashed: TrashResult = client
        .call_ok("session/trash", json!({ "path": s2.path }))
        .await;
    assert!(trashed.trashed);

    let s_archived: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot_purge.path }))
        .await;
    let _: Value = client
        .call_ok(
            "session/close",
            json!({ "thread_id": s_archived.thread_id }),
        )
        .await;
    append_turn(Path::new(&s_archived.path), "归档会话待删除");
    let _: Value = client
        .call_ok(
            "session/archive",
            json!({ "path": s_archived.path, "archived": true }),
        )
        .await;
    let _: Snapshot = client
        .call_ok("session/open", json!({ "path": s_archived.path }))
        .await;

    verify_dual_delete_policies(&mut client, &bot_keep, &bot_purge).await;

    let snap_err = client
        .call("session/snapshot", json!({ "thread_id": s1.thread_id }))
        .await
        .unwrap_err();
    assert_eq!(snap_err["code"], -32602);
    assert_eq!(
        snap_err["message"],
        format!("session {} is not open", s1.thread_id.0)
    );
    let archived_snap_err = client
        .call(
            "session/snapshot",
            json!({ "thread_id": s_archived.thread_id }),
        )
        .await
        .unwrap_err();
    assert_eq!(archived_snap_err["code"], -32602);
    assert_eq!(
        archived_snap_err["message"],
        format!("session {} is not open", s_archived.thread_id.0)
    );

    let recreated: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Purge Bot" }))
        .await;
    assert_eq!(recreated.path, bot_purge.path);
    let after_active: Vec<SessionSummary> = client
        .call_ok(
            "session/list",
            json!({ "cwd": recreated.path, "archived": false }),
        )
        .await;
    assert_eq!(after_active, vec![]);
    let after_archived: Vec<SessionSummary> = client
        .call_ok(
            "session/list",
            json!({ "cwd": recreated.path, "archived": true }),
        )
        .await;
    assert_eq!(after_archived, vec![]);

    set_mode_0600(&home.join("providers.toml"));
    assert_doctor_ok(&home).await;
    client.close().await;
}

#[tokio::test]
async fn bots_update_resets_cross_runtime_model_when_switching_runtime_without_model() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_RUNTIME_SWITCH_HOME",
        "app_server::bots_tests::bots_update_resets_cross_runtime_model_when_switching_runtime_without_model",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let mut client = new_configured_client(&home).await;

    let claude_bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "Claude Reviewer",
                "runtime": "claude",
                "model": "opus"
            }),
        )
        .await;
    assert_eq!(claude_bot.runtime, "claude");
    assert_eq!(claude_bot.model.as_deref(), Some("opus"));

    let switched_to_chui: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": claude_bot.id,
                "runtime": "chui"
            }),
        )
        .await;
    assert_eq!(switched_to_chui.runtime, "chui");
    assert_eq!(switched_to_chui.model, None);

    let with_native_model: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": claude_bot.id,
                "model": "fixture/m1"
            }),
        )
        .await;
    assert_eq!(with_native_model.runtime, "chui");
    assert_eq!(with_native_model.model.as_deref(), Some("fixture/m1"));

    let kept_on_same_rt: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": claude_bot.id,
                "runtime": "chui",
                "name": "Native Reviewer"
            }),
        )
        .await;
    assert_eq!(kept_on_same_rt.model.as_deref(), Some("fixture/m1"));

    let switched_to_codex: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": claude_bot.id,
                "runtime": "codex"
            }),
        )
        .await;
    assert_eq!(switched_to_codex.runtime, "codex");
    assert_eq!(switched_to_codex.model, None);

    let bad_explicit = client
        .call(
            "bots/update",
            json!({
                "bot_id": claude_bot.id,
                "runtime": "chui",
                "model": "opus"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad_explicit["code"], -32602);

    let reset_bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "Reset Runtime Bot",
                "runtime": "chui",
                "model": "fixture/m1"
            }),
        )
        .await;
    let old_main: Snapshot = client
        .call_ok(
            "session/open",
            json!({ "cwd": reset_bot.path, "runtime": "chui" }),
        )
        .await;
    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": old_main.thread_id }))
        .await;
    append_turn(Path::new(&old_main.path), "旧运行时主对话");
    let _: Snapshot = client
        .call_ok("session/open", json!({ "path": old_main.path }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": reset_bot.id, "chat_session_id": old_main.thread_id }),
        )
        .await;

    let reset: BotResetHomeResult = client
        .call_ok(
            "bots/reset_home",
            json!({ "bot_id": reset_bot.id, "runtime": "codex" }),
        )
        .await;
    assert_eq!(reset.previous_session_id, Some(old_main.thread_id.clone()));
    assert_eq!(reset.bot.runtime, "codex");
    assert_eq!(reset.bot.model, None);
    assert_eq!(
        reset.bot.chat_session_id,
        Some(reset.session.thread_id.clone())
    );
    assert_ne!(reset.session.thread_id, old_main.thread_id);
    assert_eq!(reset.session.runtime.as_deref(), Some("codex"));

    let bots_after: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    let listed_bot = bots_after.iter().find(|b| b.id == reset_bot.id).unwrap();
    assert_eq!(listed_bot.runtime, "codex");
    assert_eq!(
        listed_bot.chat_session_id,
        Some(reset.session.thread_id.clone())
    );

    let sessions: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": reset_bot.path }))
        .await;
    let old_entry = sessions
        .iter()
        .find(|s| s.thread_id == old_main.thread_id)
        .unwrap();
    assert_eq!(old_entry.runtime.as_deref(), Some("chui"));
    let new_entry = sessions
        .iter()
        .find(|s| s.thread_id == reset.session.thread_id)
        .unwrap();
    assert_eq!(new_entry.runtime.as_deref(), Some("codex"));

    client.close().await;
}

#[tokio::test]
async fn bots_p0_host_enabled_switch_and_paused_guard() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_P0_ENABLED_PAUSED_HOME",
        "app_server::bots_tests::bots_p0_host_enabled_switch_and_paused_guard",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![sse_chat("alpha replied"), sse_chat("alpha replied 2")],
    )
    .await;

    let initial_cfg: ConfigValues = client.call_ok("config/get", json!({})).await;
    assert!(initial_cfg.bots_enabled);

    let alpha: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Alpha" }))
        .await;
    let beta: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Beta" }))
        .await;
    let opened: Snapshot = client
        .call_ok("session/open", json!({ "cwd": alpha.path, "mode": "yolo" }))
        .await;

    // Disable bots on this host
    client.drain_notices();
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.enabled", "value": false }),
        )
        .await;
    let disabled_notice = wait_bots_changed(&mut client).await;
    assert!(!disabled_notice.bots_enabled);
    let cfg_off: ConfigValues = client.call_ok("config/get", json!({})).await;
    assert!(!cfg_off.bots_enabled);
    let toml_text = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(toml_text.contains("enabled = false"), "{toml_text}");

    for removed_method in ["bots/items/list", "bots/groups/list", "bots/groups/create"] {
        let legacy_err = client.call(removed_method, json!({})).await.unwrap_err();
        assert_eq!(
            legacy_err["code"],
            json!(-32601),
            "expected -32601 for removed method {removed_method}, got {legacy_err}"
        );
    }

    // Mutations and sends return BOTS_DISABLED_CODE (-32048)
    for (method, params) in [
        ("bots/create", json!({ "name": "Blocked" })),
        ("bots/reset_home", json!({ "bot_id": alpha.id })),
        (
            "tasks/create",
            json!({ "scope": { "kind": "bot", "bot_id": alpha.id }, "title": "不应创建" }),
        ),
        (
            "session/submit",
            json!({
                "thread_id": opened.thread_id,
                "op": Op::UserInput {
                    content: vec![InputContent::Text { text: "ping".into() }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                }
            }),
        ),
    ] {
        let err = client.call(method, params).await.unwrap_err();
        assert_eq!(
            err["code"],
            json!(BOTS_DISABLED_CODE),
            "expected BOTS_DISABLED_CODE for {method}, got {err}"
        );
    }

    // List and files remain intact
    let listed: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    assert_eq!(listed.len(), 2);
    assert!(alpha.path.join("SOUL.md").is_file());

    // Re-enable bots
    client.drain_notices();
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.enabled", "value": true }),
        )
        .await;
    let enabled_notice = wait_bots_changed(&mut client).await;
    assert!(enabled_notice.bots_enabled);

    let paused_beta: BotRecord = client
        .call_ok("bots/update", json!({ "bot_id": beta.id, "paused": true }))
        .await;
    assert!(paused_beta.paused);

    client.close().await;
}

#[tokio::test]
async fn bots_p0_memory_guard_forget_first_run_and_hot_sync() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_P0_MEMORY_HOTSYNC_HOME",
        "app_server::bots_tests::bots_p0_memory_guard_forget_first_run_and_hot_sync",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "call-forget",
                "bot_memory_forget",
                json!({ "fact": "临时事实待忘" }),
            )]),
            sse_tool_calls(&[(
                "call-clobber",
                "bash",
                json!({ "command": "printf '# 长期记忆\\n\\n- 新写入事实\\n' > MEMORY.md" }),
            )]),
            sse_chat("第一轮完成"),
            sse_chat("第二轮已收到热同步上下文"),
        ],
    )
    .await;

    let bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "记忆助手",
                "description": "初始职责：日常巡检。"
            }),
        )
        .await;
    assert!(bot.first_run);
    std::fs::write(
        bot.path.join("MEMORY.md"),
        "# 长期记忆\n\n- 保持零警告\n- 临时事实待忘\n",
    )
    .unwrap();

    let opened: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "chat_session_id": opened.thread_id }),
        )
        .await;

    // Turn 1: model explicitly forgets one line and accidentally deletes another via bash
    let _ = run_user_turn(&mut client, &opened.thread_id, "执行首轮记忆更新").await;

    // first_run flipped to false immediately upon TurnCompleted
    let bots_after_t1: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    assert!(!bots_after_t1[0].first_run);

    // MEMORY.md restored accidentally deleted line while keeping forgotten line removed
    let mem_after_t1 = std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap();
    assert!(mem_after_t1.contains("保持零警告"), "{mem_after_t1}");
    assert!(mem_after_t1.contains("新写入事实"), "{mem_after_t1}");
    assert!(!mem_after_t1.contains("临时事实待忘"), "{mem_after_t1}");

    // Update Bot settings & SOUL.md while session stays open
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "name": "热同步巡检官" }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "fs/write",
            json!({
                "root": bot.path,
                "path": "SOUL.md",
                "text": "# 角色与职责\n\n热更新后的新职责：专攻发布验收。\n"
            }),
        )
        .await;

    // Turn 2 on the same live session
    let _ = run_user_turn(&mut client, &opened.thread_id, "确认最新配置").await;

    let requests = mock.received_requests().await.unwrap();
    assert!(requests.len() >= 3, "expected at least 3 model requests");
    let turn1_sys = request_system_text(&requests[0]);
    assert!(turn1_sys.contains("<bot_first_run"), "{turn1_sys}");

    let turn2_body = String::from_utf8_lossy(&requests.last().unwrap().body);
    assert!(!turn2_body.contains("<bot_first_run"), "{turn2_body}");
    assert!(turn2_body.contains("<bot_context_update"), "{turn2_body}");
    assert!(turn2_body.contains("热同步巡检官"), "{turn2_body}");
    assert!(
        turn2_body.contains("热更新后的新职责：专攻发布验收。"),
        "{turn2_body}"
    );

    client.close().await;
}

#[tokio::test]
async fn bots_p0_forget_counts_after_a_rewrite_dropped_the_fact() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_P0_FORGET_AFTER_REWRITE_HOME",
        "app_server::bots_tests::bots_p0_forget_counts_after_a_rewrite_dropped_the_fact",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "call-clobber",
                "bash",
                json!({ "command": "printf '# 长期记忆\\n\\n- 新写入事实\\n' > MEMORY.md" }),
            )]),
            sse_tool_calls(&[(
                "call-forget",
                "bot_memory_forget",
                json!({ "fact": "临时事实" }),
            )]),
            sse_chat("记忆已更新"),
        ],
    )
    .await;

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "记忆助手" }))
        .await;
    let memory = bot.path.join("MEMORY.md");
    std::fs::write(
        &memory,
        "# 长期记忆\n\n- 保持零警告\n- 临时事实\n- 临时事实的归档位置\n",
    )
    .unwrap();
    let opened: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;

    let _ = run_user_turn(&mut client, &opened.thread_id, "更新记忆").await;

    assert_eq!(
        std::fs::read_to_string(&memory).unwrap(),
        "# 长期记忆\n\n- 新写入事实\n- 保持零警告\n- 临时事实的归档位置\n"
    );

    client.close().await;
}

#[tokio::test]
async fn bots_p0_repeated_forget_moves_on_to_facts_that_contain_the_text() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_P0_REPEATED_FORGET_HOME",
        "app_server::bots_tests::bots_p0_repeated_forget_moves_on_to_facts_that_contain_the_text",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let forget = |id| sse_tool_calls(&[(id, "bot_memory_forget", json!({ "fact": "端口" }))]);
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            forget("call-first"),
            forget("call-second"),
            sse_chat("记忆已更新"),
        ],
    )
    .await;

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "记忆助手" }))
        .await;
    let memory = bot.path.join("MEMORY.md");
    std::fs::write(
        &memory,
        "# 长期记忆\n\n- 端口\n- 端口改为 5174\n- 保持零警告\n",
    )
    .unwrap();
    let opened: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;

    let _ = run_user_turn(&mut client, &opened.thread_id, "忘掉端口").await;

    assert_eq!(
        std::fs::read_to_string(&memory).unwrap(),
        "# 长期记忆\n\n- 保持零警告\n"
    );

    client.close().await;
}

#[tokio::test]
async fn bots_p0_worktree_adopt() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_P0_WORKTREE_ADOPT_HOME",
        "app_server::bots_tests::bots_p0_worktree_adopt",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("已收到带目标交接"),
            sse_chat("已接管，请问接下来怎么处理？"),
        ],
    )
    .await;

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "交接助手" }))
        .await;
    let paused_bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "休眠助手" }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": paused_bot.id, "paused": true }),
        )
        .await;

    // Worktree adopt: create project repo & managed worktree
    let repo = home.join("sample-repo");
    init_repo(&repo);
    let wt: WorktreeEntry = client
        .call_ok("worktree/create", json!({ "root": repo }))
        .await;
    assert_eq!(wt.owner_bot_id, None);

    // Paused bot cannot adopt
    assert!(
        client
            .call(
                "bots/worktree_adopt",
                json!({ "path": wt.path, "bot_id": paused_bot.id }),
            )
            .await
            .is_err()
    );

    // Adopt with explicit goal
    let adopted_with_goal: BotWorktreeAdoptResult = client
        .call_ok(
            "bots/worktree_adopt",
            json!({
                "path": wt.path,
                "bot_id": bot.id,
                "goal": "补齐回归测试并修复 lint"
            }),
        )
        .await;
    assert!(adopted_with_goal.adopted);
    assert!(adopted_with_goal.notified);
    let coord_id = adopted_with_goal.coordinator_session_id.unwrap();
    let wt_after = tiechui_workspace::session_worktree(&home, Path::new(&wt.path)).unwrap();
    assert_eq!(wt_after.owner_bot_id.as_deref(), Some(bot.id.as_str()));
    assert_eq!(wt_after.coordinator_session_id.as_ref(), Some(&coord_id));

    // Wait for wakeup turn to complete on Bot main chat
    loop {
        let ev = client.next_event(&coord_id).await;
        if matches!(ev, tiechui_protocol::EventKind::TurnCompleted { .. }) {
            break;
        }
    }

    // Release and re-adopt WITHOUT goal
    let _: Value = client
        .call_ok("bots/worktree_release", json!({ "path": wt.path }))
        .await;
    let adopted_no_goal: BotWorktreeAdoptResult = client
        .call_ok(
            "bots/worktree_adopt",
            json!({
                "path": wt.path,
                "bot_id": bot.id
            }),
        )
        .await;
    assert!(adopted_no_goal.adopted);
    assert!(adopted_no_goal.notified);
    loop {
        let ev = client.next_event(&coord_id).await;
        if matches!(ev, tiechui_protocol::EventKind::TurnCompleted { .. }) {
            break;
        }
    }

    let requests = mock.received_requests().await.unwrap();
    let bodies: Vec<String> = requests
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies.iter().any(|b| b.contains("补齐回归测试并修复 lint")
            && b.contains("session_read")
            && b.contains("session_send")),
        "missing goal handoff request"
    );
    assert!(
        bodies.iter().any(|b| b.contains("不要擅自修改代码")),
        "missing no-goal cautious handoff request"
    );

    client.close().await;
}

#[tokio::test]
async fn bot_grants_rpcs_list_set_replace_delete_and_validate() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    let moved = dir.path().join("moved-repo");
    tiechui_config::private::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let mut client = TestClient::new(super::Server::new(home.clone()));
    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Grants Bot" }))
        .await;

    let initial: BotGrantsResult = client
        .call_ok("bots/grants_list", json!({ "bot_id": bot.id }))
        .await;
    assert_eq!(initial.grants, vec![]);

    let added: BotGrantsResult = client
        .call_ok(
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": repo, "permission_mode": "rules" }),
        )
        .await;
    assert_eq!(
        added.grants,
        vec![BotGrant {
            project_path: repo.display().to_string(),
            permission_mode: "rules".into(),
        }]
    );

    let replaced: BotGrantsResult = client
        .call_ok(
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": repo, "permission_mode": "yolo" }),
        )
        .await;
    assert_eq!(replaced.grants.len(), 1);
    assert_eq!(replaced.grants[0].permission_mode, "yolo");

    let with_moved: BotGrantsResult = client
        .call_ok(
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": moved, "permission_mode": "auto" }),
        )
        .await;
    assert_eq!(with_moved.grants.len(), 2);

    let after_null: BotGrantsResult = client
        .call_ok(
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": repo, "permission_mode": null }),
        )
        .await;
    assert_eq!(
        after_null.grants,
        vec![BotGrant {
            project_path: moved.display().to_string(),
            permission_mode: "auto".into(),
        }]
    );

    let after_absent: BotGrantsResult = client
        .call_ok(
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": moved }),
        )
        .await;
    assert_eq!(after_absent.grants, vec![]);

    for (method, params) in [
        ("bots/grants_list", json!({ "bot_id": "missing" })),
        (
            "bots/grants_set",
            json!({ "bot_id": "missing", "project_path": repo, "permission_mode": "auto" }),
        ),
        (
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": repo, "permission_mode": "readonly" }),
        ),
        (
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": "relative/dir", "permission_mode": "auto" }),
        ),
        (
            "bots/grants_set",
            json!({ "bot_id": bot.id, "project_path": bot.path, "permission_mode": "auto" }),
        ),
    ] {
        let err = client.call(method, params).await.unwrap_err();
        assert_eq!(err["code"], -32602, "{method} -> {err}");
    }

    client.close().await;
}

#[tokio::test]
async fn bot_grants_server_startup_initializes_old_bots_and_tolerates_corrupt_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("git-repo");
    let plain = dir.path().join("plain-dir");
    tiechui_config::private::create_dir_all(&home).unwrap();
    init_repo(&repo);
    std::fs::create_dir_all(&plain).unwrap();

    let env = super::workspace::git_env(&home);
    tiechui_workspace::sync_bot_projects(
        &home,
        &[
            BotProjectEntry {
                id: "p1".into(),
                name: "Git".into(),
                path: repo.display().to_string(),
            },
            BotProjectEntry {
                id: "p2".into(),
                name: "Plain".into(),
                path: plain.display().to_string(),
            },
        ],
        &env,
    )
    .unwrap();
    let old_bot = tiechui_workspace::BotRegistry::new(home.clone())
        .create(
            &tiechui_protocol::app::BotCreateParams {
                name: "Legacy Bot".into(),
                ..Default::default()
            },
            Path::new("/usr/bin/true"),
        )
        .unwrap();
    let grants_path = tiechui_workspace::bot_grants_file_path(&home).unwrap();
    std::fs::remove_file(&grants_path).unwrap();

    let mut client = TestClient::new(super::Server::new(home.clone()));
    let listed: BotGrantsResult = client
        .call_ok("bots/grants_list", json!({ "bot_id": old_bot.id }))
        .await;
    assert_eq!(listed.grants.len(), 2);
    assert!(listed.grants.iter().all(|g| g.permission_mode == "auto"));

    let new_bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Fresh Bot" }))
        .await;
    let new_listed: BotGrantsResult = client
        .call_ok("bots/grants_list", json!({ "bot_id": new_bot.id }))
        .await;
    assert_eq!(new_listed.grants, vec![]);
    client.close().await;

    std::fs::write(&grants_path, "{broken").unwrap();
    let mut corrupt_client = TestClient::new(super::Server::new(home.clone()));
    let bots: Vec<BotRecord> = corrupt_client.call_ok("bots/list", json!({})).await;
    assert_eq!(bots.len(), 2);
    let err = corrupt_client
        .call("bots/grants_list", json!({ "bot_id": old_bot.id }))
        .await
        .unwrap_err();
    assert!(
        err["message"]
            .as_str()
            .is_some_and(|m| m.contains("bots/grants.json")),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&grants_path).unwrap(), "{broken");
    corrupt_client.close().await;
}

#[tokio::test]
async fn bot_grants_session_trash_cleans_session_grants_and_tolerates_corrupt_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    tiechui_config::private::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let mut client = new_configured_client(&home).await;
    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Trash Grants Bot" }))
        .await;
    let s1: Snapshot = client.call_ok("session/open", json!({ "cwd": work })).await;
    let s2: Snapshot = client.call_ok("session/open", json!({ "cwd": work })).await;
    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": s1.thread_id }))
        .await;
    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": s2.thread_id }))
        .await;

    tiechui_workspace::set_bot_session_grant(&home, &bot.id, &s1.thread_id.0, Some("auto"))
        .unwrap();
    tiechui_workspace::set_bot_session_grant(&home, &bot.id, &s2.thread_id.0, Some("yolo"))
        .unwrap();

    let trashed1: TrashResult = client
        .call_ok("session/trash", json!({ "path": s1.path }))
        .await;
    assert!(trashed1.trashed);
    assert_eq!(
        tiechui_workspace::bot_session_grant(&home, &bot.id, &s1.thread_id.0).unwrap(),
        None
    );
    assert_eq!(
        tiechui_workspace::bot_session_grant(&home, &bot.id, &s2.thread_id.0).unwrap(),
        Some("yolo".into())
    );

    let grants_path = tiechui_workspace::bot_grants_file_path(&home).unwrap();
    std::fs::write(&grants_path, "{broken").unwrap();
    let trashed2: TrashResult = client
        .call_ok("session/trash", json!({ "path": s2.path }))
        .await;
    assert!(trashed2.trashed);
    assert_eq!(std::fs::read_to_string(&grants_path).unwrap(), "{broken");
    client.close().await;
}

#[tokio::test]
async fn bot_memory_manual_delete_via_fs_write_records_forgotten_fact() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    tiechui_config::private::create_dir_all(&home).unwrap();
    let mut client = TestClient::new(super::Server::new(home.clone()));
    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Manual Forget Bot" }))
        .await;
    std::fs::write(
        bot.path.join("MEMORY.md"),
        "# 长期记忆\n\n- 保留事实\n- 手动删除的旧事实\n",
    )
    .unwrap();

    let _: Value = client
        .call_ok(
            "fs/write",
            json!({
                "root": bot.path,
                "path": "MEMORY.md",
                "text": "# 长期记忆\n\n- 保留事实\n"
            }),
        )
        .await;

    let state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    assert_eq!(state.forgotten_facts.len(), 1);
    assert_eq!(state.forgotten_facts[0].normalized, "手动删除的旧事实");
    assert_eq!(
        state.forgotten_facts[0].source,
        tiechui_workspace::ForgottenFactSource::ManualDelete
    );

    client.close().await;
}

async fn attach_custom_lightweight_mock(
    client: &mut TestClient,
    light: &MockServer,
    idle_secs: u64,
    cooldown_secs: u64,
) {
    let _: Value = client
        .call_ok(
            "providers/save",
            json!({
                "name": "light",
                "wire": "openai-completions",
                "base_url": light.uri(),
                "api_key": "sk-light"
            }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "providers/save_model",
            json!({
                "provider": "light",
                "previous": null,
                "model": {
                    "id": "fast",
                    "context_window": 64000,
                    "max_output": 4096,
                    "levels": ["off"],
                    "mapping": {},
                    "images": false
                }
            }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "lightweight_model", "value": "light/fast" }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.memory.idle_secs", "value": idle_secs }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.memory.cooldown_secs", "value": cooldown_secs }),
        )
        .await;
}

fn find_memory_consolidated_in_events(
    events: &[tiechui_protocol::Event],
) -> Vec<tiechui_protocol::BotMemoryConsolidatedData> {
    let mut out = Vec::new();
    for event in events {
        if let tiechui_protocol::EventKind::ThreadStarted { thread, .. } = &event.event {
            for turn in &thread.turns {
                for item in &turn.items {
                    if let Some(data) = tiechui_protocol::BotMemoryConsolidatedData::from_item(item)
                    {
                        out.push(data);
                    }
                }
            }
        }
    }
    out
}

async fn wait_memory_consolidated_event(
    client: &mut TestClient,
    thread_id: &tiechui_protocol::ThreadId,
) -> tiechui_protocol::BotMemoryConsolidatedData {
    client
        .wait_matching("bot.memory_consolidated", |msg| {
            if msg.get("method") != Some(&json!("session/event")) {
                return None;
            }
            let ev: tiechui_protocol::app::SessionEvent =
                serde_json::from_value(msg["params"].clone()).ok()?;
            if &ev.event.thread_id != thread_id {
                return None;
            }
            let tiechui_protocol::EventKind::TurnCompleted { turn } = &ev.event.event else {
                return None;
            };
            turn.items
                .iter()
                .find_map(tiechui_protocol::BotMemoryConsolidatedData::from_item)
        })
        .await
}

#[tokio::test]
async fn bot_memory_auto_consolidate_skips_disabled_and_paused_and_rejects_manual_rpc() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_SKIP_HOME",
        "app_server::bots_tests::bot_memory_auto_consolidate_skips_disabled_and_paused_and_rejects_manual_rpc",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("reply a"), sse_chat("reply b")]).await;

    let light = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                sse_chat(
                    &json!({
                        "changed": true,
                        "memory_md": "# 长期记忆\n\n- should never run\n",
                        "added": 1,
                        "merged": 0,
                        "removed": 0,
                        "summary": "never"
                    })
                    .to_string(),
                ),
                "text/event-stream",
            ),
        )
        .mount(&light)
        .await;
    attach_custom_lightweight_mock(&mut client, &light, 1, 1).await;

    assert!(
        client
            .call(
                "config/update",
                json!({ "key": "bots.memory.idle_secs", "value": 0 }),
            )
            .await
            .is_err()
    );
    for forbidden in ["bots/memory_consolidate", "bots/consolidate"] {
        let err = client
            .call(forbidden, json!({ "bot_id": "any" }))
            .await
            .unwrap_err();
        assert_eq!(err["code"], -32601);
    }

    let disabled_bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Disabled Bot" }))
        .await;
    assert!(!disabled_bot.memory_auto_consolidate);
    let paused_bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Paused Bot" }))
        .await;
    let paused_bot: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": paused_bot.id,
                "memory_auto_consolidate": true,
                "paused": true
            }),
        )
        .await;
    assert!(paused_bot.memory_auto_consolidate && paused_bot.paused);

    let s_disabled: Snapshot = client
        .call_ok("session/open", json!({ "cwd": disabled_bot.path }))
        .await;
    let _ = run_user_turn(&mut client, &s_disabled.thread_id, "禁用开关的会话").await;
    let s_paused: Snapshot = client
        .call_ok("session/open", json!({ "cwd": paused_bot.path }))
        .await;
    let _ = run_user_turn(&mut client, &s_paused.thread_id, "暂停态 Bot 的会话").await;

    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    let consolidation_requests: Vec<_> = light
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| String::from_utf8_lossy(&req.body).contains("<current_memory>"))
        .collect();
    assert!(
        consolidation_requests.is_empty(),
        "disabled/paused bots must trigger zero consolidation requests"
    );
    assert!(
        tiechui_workspace::load_bot_memory_state(&disabled_bot.path)
            .unwrap()
            .last_snapshot
            .is_none()
    );
    assert!(
        tiechui_workspace::load_bot_memory_state(&paused_bot.path)
            .unwrap()
            .last_snapshot
            .is_none()
    );

    client.close().await;
}

#[tokio::test]
async fn bot_memory_auto_consolidate_end_to_end_live_replay_baseline_hotsync_and_doctor() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_E2E_HOME",
        "app_server::bots_tests::bot_memory_auto_consolidate_end_to_end_live_replay_baseline_hotsync_and_doctor",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "call-forget",
                "bot_memory_forget",
                json!({ "fact": "旧端口 3000" }),
            )]),
            sse_chat("已忘记旧端口"),
            sse_chat("收到 staging-v2 环境变更"),
            sse_chat("Worktree 任务完成"),
            sse_chat("后续回合已收到热同步记忆"),
        ],
    )
    .await;

    let light = MockServer::start().await;
    let consolidated_json = json!({
        "changed": true,
        "memory_md": "# 长期记忆\n\n- 保持零警告\n- 部署环境升级为 staging-v2\n- 旧端口 3000\n- 手删旧偏好\n",
        "added": 1,
        "merged": 1,
        "removed": 2,
        "summary": "新增 staging-v2 环境并清理旧条目"
    })
    .to_string();
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(sse_chat(&consolidated_json), "text/event-stream"),
        )
        .mount(&light)
        .await;
    attach_custom_lightweight_mock(&mut client, &light, 1, 1).await;

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "记忆整理官" }))
        .await;
    std::fs::write(
        bot.path.join("MEMORY.md"),
        "# 长期记忆\n\n- 保持零警告\n- 旧端口 3000\n- 手删旧偏好\n- 待归并旧条目\n",
    )
    .unwrap();

    let main_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "chat_session_id": main_snap.thread_id }),
        )
        .await;

    let _ = run_user_turn(&mut client, &main_snap.thread_id, "忘掉旧端口 3000").await;
    let _: Value = client
        .call_ok(
            "fs/write",
            json!({
                "root": bot.path,
                "path": "MEMORY.md",
                "text": "# 长期记忆\n\n- 保持零警告\n- 待归并旧条目\n"
            }),
        )
        .await;

    let extra_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    let _ = run_user_turn(
        &mut client,
        &extra_snap.thread_id,
        "部署环境升级为 staging-v2",
    )
    .await;

    let repo = home.parent().unwrap().join("wt-repo");
    init_repo(&repo);
    let wt: WorktreeEntry = client
        .call_ok("worktree/create", json!({ "root": repo }))
        .await;
    let wt_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": wt.path, "mode": "yolo" }))
        .await;
    let _ = run_user_turn(&mut client, &wt_snap.thread_id, "DISPATCHED_WORKTREE_ONLY").await;
    client.drain_title_tasks().await;

    client.drain_notices();
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "memory_auto_consolidate": true }),
        )
        .await;

    let card = wait_memory_consolidated_event(&mut client, &main_snap.thread_id).await;
    assert_eq!(card.bot_id, bot.id);
    assert_eq!(card.added, 1);
    assert_eq!(card.merged, 1);
    assert_eq!(card.removed, 2);
    assert_eq!(card.summary, "新增 staging-v2 环境并清理旧条目");
    assert_eq!(card.model, "light/fast");
    assert!(!card.undone);

    let light_reqs: Vec<String> = light
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .filter(|body| body.contains("<current_memory>"))
        .collect();
    assert_eq!(light_reqs.len(), 1);
    assert!(light_reqs[0].contains("忘掉旧端口 3000"));
    assert!(light_reqs[0].contains("部署环境升级为 staging-v2"));
    assert!(light_reqs[0].contains("旧端口 3000"));
    assert!(light_reqs[0].contains("手删旧偏好"));
    assert!(!light_reqs[0].contains("DISPATCHED_WORKTREE_ONLY"));

    let mem_after = std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap();
    assert!(mem_after.contains("保持零警告"), "{mem_after}");
    assert!(
        mem_after.contains("部署环境升级为 staging-v2"),
        "{mem_after}"
    );
    assert!(!mem_after.contains("旧端口 3000"), "{mem_after}");
    assert!(!mem_after.contains("手删旧偏好"), "{mem_after}");
    assert!(!mem_after.contains("待归并旧条目"), "{mem_after}");

    #[cfg(unix)]
    assert_mode(&tiechui_workspace::bot_memory_state_path(&bot.path), 0o600);
    let state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    let snap = state.last_snapshot.as_ref().expect("snapshot persisted");
    assert_eq!(snap.consolidation_id, card.consolidation_id);
    assert_eq!(
        snap.after_hash,
        tiechui_workspace::memory_content_hash(mem_after.as_bytes())
    );
    assert!(state.cursors.contains_key(&main_snap.thread_id.0));
    assert!(state.cursors.contains_key(&extra_snap.thread_id.0));

    let _ = run_user_turn(&mut client, &main_snap.thread_id, "检查热同步与防误删基线").await;
    let last_main_req =
        String::from_utf8_lossy(&mock.received_requests().await.unwrap().last().unwrap().body)
            .into_owned();
    assert!(
        last_main_req.contains("<bot_context_update"),
        "{last_main_req}"
    );
    assert!(
        last_main_req.contains("部署环境升级为 staging-v2"),
        "{last_main_req}"
    );
    let mem_after_next_turn = std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap();
    assert_eq!(mem_after_next_turn, mem_after);

    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": main_snap.thread_id }))
        .await;
    let reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": main_snap.path }))
        .await;
    let replayed = find_memory_consolidated_in_events(&reopened.events);
    assert_eq!(replayed, vec![card]);

    client.close().await;
    assert_doctor_ok(&home).await;
}

#[tokio::test]
async fn bot_memory_hash_conflict_aborts_write_and_noop_skips_silently() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_CONFLICT_NOOP_HOME",
        "app_server::bots_tests::bot_memory_hash_conflict_aborts_write_and_noop_skips_silently",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("reply 1"), sse_chat("reply 2")]).await;

    struct DelayedNotifyResponder {
        started: std::sync::Arc<tokio::sync::Notify>,
        body: String,
    }
    impl wiremock::Respond for DelayedNotifyResponder {
        fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
            if String::from_utf8_lossy(&req.body).contains("<current_memory>") {
                self.started.notify_one();
                return ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(350))
                    .set_body_raw(self.body.clone(), "text/event-stream");
            }
            ResponseTemplate::new(200).set_body_raw(sse_chat("标题"), "text/event-stream")
        }
    }

    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let light = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(DelayedNotifyResponder {
            started: std::sync::Arc::clone(&started),
            body: sse_chat(
                &json!({
                    "changed": true,
                    "memory_md": "# 长期记忆\n\n- 过期的整理结果\n",
                    "added": 1,
                    "merged": 0,
                    "removed": 0,
                    "summary": "should abort"
                })
                .to_string(),
            ),
        })
        .mount(&light)
        .await;
    attach_custom_lightweight_mock(&mut client, &light, 1, 1).await;

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Conflict Bot" }))
        .await;
    std::fs::write(bot.path.join("MEMORY.md"), "# 长期记忆\n\n- 初始事实\n").unwrap();
    let main_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "chat_session_id": main_snap.thread_id }),
        )
        .await;
    let _ = run_user_turn(&mut client, &main_snap.thread_id, "触发冲突测试").await;

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "memory_auto_consolidate": true }),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("consolidation request started");

    let manual_text = "# 长期记忆\n\n- 初始事实\n- 并发人工编辑优先\n";
    let _: Value = client
        .call_ok(
            "fs/write",
            json!({
                "root": bot.path,
                "path": "MEMORY.md",
                "text": manual_text
            }),
        )
        .await;

    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        manual_text
    );
    assert!(
        tiechui_workspace::load_bot_memory_state(&bot.path)
            .unwrap()
            .last_snapshot
            .is_none()
    );

    light.reset().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                sse_chat(
                    &json!({
                        "changed": false,
                        "memory_md": "",
                        "added": 0,
                        "merged": 0,
                        "removed": 0,
                        "summary": ""
                    })
                    .to_string(),
                ),
                "text/event-stream",
            ),
        )
        .mount(&light)
        .await;

    let _ = run_user_turn(&mut client, &main_snap.thread_id, "无新事实的闲聊").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
        if state.last_consolidation_at.is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no-op consolidation should advance cursors and last_consolidation_at"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        manual_text
    );
    let state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    assert!(state.last_snapshot.is_none());
    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": main_snap.thread_id }))
        .await;
    let reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": main_snap.path }))
        .await;
    assert!(find_memory_consolidated_in_events(&reopened.events).is_empty());

    client.close().await;
}

#[tokio::test]
async fn bot_memory_undo_not_found_and_unknown_bot_errors() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    tiechui_config::private::create_dir_all(&home).unwrap();
    let mut client = TestClient::new(super::Server::new(home.clone()));

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Undo Missing Bot" }))
        .await;

    let empty_res: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({ "bot_id": bot.id, "consolidation_id": "mc-missing" }),
        )
        .await;
    assert_eq!(empty_res.status, BotMemoryUndoStatus::NotFound);
    assert_eq!(empty_res.bot_id, bot.id);
    assert_eq!(empty_res.consolidation_id, "mc-missing");
    assert!(empty_res.message.is_some());
    assert_eq!(empty_res.current_hash, None);
    assert_eq!(empty_res.expected_hash, None);
    assert_eq!(empty_res.undone_at, None);

    let before_hash = tiechui_workspace::memory_content_hash(b"before\n");
    let after_hash = tiechui_workspace::memory_content_hash(b"after\n");
    let state = tiechui_workspace::BotMemoryState {
        last_snapshot: Some(tiechui_workspace::MemoryConsolidationSnapshot {
            consolidation_id: "mc-actual".into(),
            session_id: None,
            before_memory: "before\n".into(),
            before_hash,
            after_hash,
            created_at: 1_700_000_000_000,
            undone: false,
            undone_at: None,
            added: 1,
            merged: 0,
            removed: 0,
            summary: "测试快照".into(),
            model: "light/fast".into(),
        }),
        ..Default::default()
    };
    tiechui_workspace::save_bot_memory_state(&bot.path, &state).unwrap();

    let mismatch: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({ "bot_id": bot.id, "consolidation_id": "mc-other" }),
        )
        .await;
    assert_eq!(mismatch.status, BotMemoryUndoStatus::NotFound);
    assert_eq!(mismatch.consolidation_id, "mc-other");
    let after_state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    assert!(!after_state.last_snapshot.unwrap().undone);

    let unknown_bot = client
        .call(
            "bots/memory_undo",
            json!({ "bot_id": "bot-does-not-exist", "consolidation_id": "mc-actual" }),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown_bot["code"], -32602);

    client.close().await;
}

fn last_user_message_text(req: &wiremock::Request) -> String {
    let payload: Value = serde_json::from_slice(&req.body).unwrap();
    let msg = payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"].as_str() == Some("user"))
        .unwrap();
    match &msg["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

async fn wait_memory_consolidated_item_update(
    client: &mut TestClient,
    thread_id: &ThreadId,
) -> tiechui_protocol::BotMemoryConsolidatedData {
    client
        .wait_matching("bot.memory_consolidated item_completed", |msg| {
            if msg.get("method") != Some(&json!("session/event")) {
                return None;
            }
            let ev: tiechui_protocol::app::SessionEvent =
                serde_json::from_value(msg["params"].clone()).ok()?;
            if &ev.event.thread_id != thread_id {
                return None;
            }
            let EventKind::ItemCompleted { item, .. } = &ev.event.event else {
                return None;
            };
            tiechui_protocol::BotMemoryConsolidatedData::from_item(item)
        })
        .await
}

async fn wait_approval_requested(client: &mut TestClient, thread_id: &ThreadId) -> ApprovalId {
    loop {
        if let EventKind::ApprovalRequested { approval_id, .. } = client.next_event(thread_id).await
        {
            return approval_id;
        }
    }
}

async fn wait_turn_completed(client: &mut TestClient, thread_id: &ThreadId) {
    loop {
        if matches!(
            client.next_event(thread_id).await,
            EventKind::TurnCompleted { .. }
        ) {
            return;
        }
    }
}

async fn setup_consolidated_bot_fixture(
    client: &mut TestClient,
    bot_name: &str,
    mode: &str,
    before_memory: &str,
    consolidated_memory: &str,
) -> (
    MockServer,
    BotRecord,
    Snapshot,
    tiechui_protocol::BotMemoryConsolidatedData,
) {
    let light = MockServer::start().await;
    let payload = json!({
        "changed": true,
        "memory_md": consolidated_memory,
        "added": 1,
        "merged": 1,
        "removed": 1,
        "summary": "新增整理条目并合并旧记录"
    })
    .to_string();
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse_chat(&payload), "text/event-stream"),
        )
        .mount(&light)
        .await;
    attach_custom_lightweight_mock(client, &light, 1, 1).await;

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": bot_name }))
        .await;
    std::fs::write(bot.path.join("MEMORY.md"), before_memory).unwrap();

    let main_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": mode }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "chat_session_id": main_snap.thread_id }),
        )
        .await;

    let _ = run_user_turn(client, &main_snap.thread_id, "记录新的长期偏好").await;
    client.drain_title_tasks().await;
    client.drain_notices();

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "memory_auto_consolidate": true }),
        )
        .await;
    let card = wait_memory_consolidated_event(client, &main_snap.thread_id).await;
    (light, bot, main_snap, card)
}

#[tokio::test]
async fn bot_memory_undo_restores_snapshot_updates_live_and_replay_and_is_idempotent() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_UNDO_HAPPY_HOME",
        "app_server::bots_tests::bot_memory_undo_restores_snapshot_updates_live_and_replay_and_is_idempotent",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("第一轮回复"), sse_chat("撤销后回复")])
            .await;

    let before_memory = "# 长期记忆\n\n- 保持零警告\n- 整理前原有事实\n";
    let consolidated_memory = "# 长期记忆\n\n- 保持零警告\n- 整理新增事实\n";
    let (_light, bot, main_snap, card) = setup_consolidated_bot_fixture(
        &mut client,
        "撤销演示官",
        "yolo",
        before_memory,
        consolidated_memory,
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        consolidated_memory
    );

    client.drain_notices();
    let undone: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({ "bot_id": bot.id, "consolidation_id": card.consolidation_id }),
        )
        .await;
    assert_eq!(undone.status, BotMemoryUndoStatus::Restored);
    assert_eq!(undone.bot_id, bot.id);
    assert_eq!(undone.consolidation_id, card.consolidation_id);
    assert_eq!(undone.message, None);
    assert_eq!(undone.current_hash, None);
    assert_eq!(undone.expected_hash, None);
    let undone_at = undone.undone_at.expect("undone_at set");

    let live_updated =
        wait_memory_consolidated_item_update(&mut client, &main_snap.thread_id).await;
    assert_eq!(live_updated.consolidation_id, card.consolidation_id);
    assert!(live_updated.undone);
    assert_eq!(live_updated.undone_at, Some(undone_at));

    let restored_bytes = std::fs::read(bot.path.join("MEMORY.md")).unwrap();
    assert_eq!(restored_bytes, before_memory.as_bytes());
    #[cfg(unix)]
    assert_mode(&tiechui_workspace::bot_memory_state_path(&bot.path), 0o600);
    let state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    let snap = state.last_snapshot.as_ref().expect("snapshot persisted");
    assert!(snap.undone);
    assert_eq!(snap.undone_at, Some(undone_at));

    let live_snap: Snapshot = client
        .call_ok(
            "session/snapshot",
            json!({ "thread_id": main_snap.thread_id }),
        )
        .await;
    assert_eq!(
        find_memory_consolidated_in_events(&live_snap.events),
        vec![live_updated.clone()]
    );

    let _ = run_user_turn(&mut client, &main_snap.thread_id, "确认恢复后的记忆").await;
    let last_user = last_user_message_text(mock.received_requests().await.unwrap().last().unwrap());
    assert!(last_user.contains("<bot_context_update"), "{last_user}");
    assert!(last_user.contains("整理前原有事实"), "{last_user}");
    assert!(!last_user.contains("整理新增事实"), "{last_user}");
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        before_memory
    );

    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": main_snap.thread_id }))
        .await;
    let reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": main_snap.path }))
        .await;
    assert_eq!(
        find_memory_consolidated_in_events(&reopened.events),
        vec![live_updated]
    );

    let newer_edit = "# 长期记忆\n\n- 保持零警告\n- 整理前原有事实\n- 撤销后手动新增\n";
    let _: Value = client
        .call_ok(
            "fs/write",
            json!({ "root": bot.path, "path": "MEMORY.md", "text": newer_edit }),
        )
        .await;
    let repeat: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({
                "bot_id": bot.id,
                "consolidation_id": card.consolidation_id,
                "force": true
            }),
        )
        .await;
    assert_eq!(repeat.status, BotMemoryUndoStatus::Restored);
    assert_eq!(repeat.undone_at, Some(undone_at));
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        newer_edit
    );

    client.close().await;
    assert_doctor_ok(&home).await;
}

#[tokio::test]
async fn bot_memory_undo_conflict_force_overwrite_and_active_turn_baseline_refresh() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_UNDO_CONFLICT_HOME",
        "app_server::bots_tests::bot_memory_undo_conflict_force_overwrite_and_active_turn_baseline_refresh",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("首轮完成"),
            sse_tool_calls(&[(
                "call-probe",
                "bash",
                json!({ "command": "printf ok > probe.txt" }),
            )]),
            sse_chat("工具回合完成"),
        ],
    )
    .await;

    let before_memory = "# 长期记忆\n\n- 保持零警告\n- 整理前原有事实\n";
    let consolidated_memory = "# 长期记忆\n\n- 保持零警告\n- 整理新增事实\n";
    let (_light, bot, main_snap, card) = setup_consolidated_bot_fixture(
        &mut client,
        "冲突覆盖官",
        "rules",
        before_memory,
        consolidated_memory,
    )
    .await;
    let expected_hash = tiechui_workspace::memory_content_hash(consolidated_memory.as_bytes());

    let manual_edit = "# 长期记忆\n\n- 保持零警告\n- 整理新增事实\n- 整理后人工追加\n";
    let _: Value = client
        .call_ok(
            "fs/write",
            json!({ "root": bot.path, "path": "MEMORY.md", "text": manual_edit }),
        )
        .await;
    let manual_hash = tiechui_workspace::memory_content_hash(manual_edit.as_bytes());

    let conflict: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({ "bot_id": bot.id, "consolidation_id": card.consolidation_id }),
        )
        .await;
    assert_eq!(conflict.status, BotMemoryUndoStatus::Conflict);
    assert_eq!(conflict.current_hash.as_deref(), Some(manual_hash.as_str()));
    assert_eq!(
        conflict.expected_hash.as_deref(),
        Some(expected_hash.as_str())
    );
    assert!(conflict.message.is_some());
    assert_eq!(conflict.undone_at, None);
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        manual_edit
    );
    assert!(
        !tiechui_workspace::load_bot_memory_state(&bot.path)
            .unwrap()
            .last_snapshot
            .unwrap()
            .undone
    );

    client.drain_notices();
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": main_snap.thread_id,
                "op": Op::UserInput {
                    content: vec![InputContent::Text { text: "执行受检命令".into() }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                }
            }),
        )
        .await;
    let approval_id = wait_approval_requested(&mut client, &main_snap.thread_id).await;

    let forced: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({
                "bot_id": bot.id,
                "consolidation_id": card.consolidation_id,
                "force": true
            }),
        )
        .await;
    assert_eq!(forced.status, BotMemoryUndoStatus::Restored);
    let undone_at = forced.undone_at.expect("forced undone_at set");
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        before_memory
    );

    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": main_snap.thread_id,
                "op": Op::ApprovalResponse {
                    approval_id,
                    turn_id: None,
                    decision: ApprovalDecision::AllowOnce,
                }
            }),
        )
        .await;
    wait_turn_completed(&mut client, &main_snap.thread_id).await;
    let deferred_card =
        wait_memory_consolidated_item_update(&mut client, &main_snap.thread_id).await;
    assert!(deferred_card.undone);
    assert_eq!(deferred_card.undone_at, Some(undone_at));
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        before_memory
    );

    let last_user = last_user_message_text(mock.received_requests().await.unwrap().last().unwrap());
    assert!(last_user.contains("<bot_context_update"), "{last_user}");
    assert!(last_user.contains("整理前原有事实"), "{last_user}");
    assert!(!last_user.contains("整理新增事实"), "{last_user}");
    assert!(!last_user.contains("整理后人工追加"), "{last_user}");

    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": main_snap.thread_id }))
        .await;
    let reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": main_snap.path }))
        .await;
    assert_eq!(
        find_memory_consolidated_in_events(&reopened.events),
        vec![deferred_card]
    );

    client.close().await;
    assert_doctor_ok(&home).await;
}

#[tokio::test]
async fn bot_memory_undo_updates_closed_main_chat_on_disk() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_UNDO_CLOSED_HOME",
        "app_server::bots_tests::bot_memory_undo_updates_closed_main_chat_on_disk",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("第一轮完成")]).await;

    let before_memory = "# 长期记忆\n\n- 离线撤销前事实\n";
    let consolidated_memory = "# 长期记忆\n\n- 离线撤销前事实\n- 整理后新增事实\n";
    let (_light, bot, main_snap, card) = setup_consolidated_bot_fixture(
        &mut client,
        "离线撤销官",
        "yolo",
        before_memory,
        consolidated_memory,
    )
    .await;

    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": main_snap.thread_id }))
        .await;

    let undone: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({ "bot_id": bot.id, "consolidation_id": card.consolidation_id }),
        )
        .await;
    assert_eq!(undone.status, BotMemoryUndoStatus::Restored);
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        before_memory
    );

    let reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": main_snap.path }))
        .await;
    let cards = find_memory_consolidated_in_events(&reopened.events);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].consolidation_id, card.consolidation_id);
    assert!(cards[0].undone);
    assert_eq!(cards[0].undone_at, undone.undone_at);

    client.close().await;
}

fn seed_memory_snapshot_state(
    bot_dir: &Path,
    consolidation_id: &str,
    before_memory: &str,
    after_memory: &str,
) {
    std::fs::write(bot_dir.join("MEMORY.md"), after_memory).unwrap();
    let state = tiechui_workspace::BotMemoryState {
        last_snapshot: Some(tiechui_workspace::MemoryConsolidationSnapshot {
            consolidation_id: consolidation_id.into(),
            session_id: None,
            before_memory: before_memory.into(),
            before_hash: tiechui_workspace::memory_content_hash(before_memory.as_bytes()),
            after_hash: tiechui_workspace::memory_content_hash(after_memory.as_bytes()),
            created_at: 1_700_000_000_000,
            undone: false,
            undone_at: None,
            added: 1,
            merged: 0,
            removed: 0,
            summary: "测试快照".into(),
            model: "light/fast".into(),
        }),
        ..Default::default()
    };
    tiechui_workspace::save_bot_memory_state(bot_dir, &state).unwrap();
}

fn new_memory_undo_client() -> (tempfile::TempDir, TestClient) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    tiechui_config::private::create_dir_all(&home).unwrap();
    (dir, TestClient::new(super::Server::new(home)))
}

#[tokio::test]
async fn bot_memory_undo_rejected_when_bots_disabled() {
    let (_dir, mut client) = new_memory_undo_client();

    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Disabled Undo Bot" }))
        .await;
    let before_memory = "# 长期记忆\n\n- 禁用前原始事实\n";
    let after_memory = "# 长期记忆\n\n- 整理后事实\n";
    seed_memory_snapshot_state(&bot.path, "mc-disabled", before_memory, after_memory);

    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.enabled", "value": false }),
        )
        .await;

    let err = client
        .call(
            "bots/memory_undo",
            json!({
                "bot_id": bot.id,
                "consolidation_id": "mc-disabled",
                "force": true
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err["code"], json!(BOTS_DISABLED_CODE));
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        after_memory
    );
    let after_state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    assert!(!after_state.last_snapshot.unwrap().undone);
    let sessions: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": bot.path }))
        .await;
    assert!(sessions.is_empty());

    client.close().await;
}

#[tokio::test]
async fn bot_memory_undo_targets_original_session_after_reset_home_and_never_creates_session() {
    let Some(home) = isolated_home_child(
        "TC_BOTS_MEMORY_UNDO_RESET_HOME",
        "app_server::bots_tests::bot_memory_undo_targets_original_session_after_reset_home_and_never_creates_session",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("第一轮完成")]).await;

    let before_memory = "# 长期记忆\n\n- S1 整理前事实\n";
    let consolidated_memory = "# 长期记忆\n\n- S1 整理前事实\n- S1 新增事实\n";
    let (_light, bot, s1_snap, card) = setup_consolidated_bot_fixture(
        &mut client,
        "重开主对话撤销官",
        "yolo",
        before_memory,
        consolidated_memory,
    )
    .await;
    let persisted_state = tiechui_workspace::load_bot_memory_state(&bot.path).unwrap();
    assert_eq!(
        persisted_state
            .last_snapshot
            .as_ref()
            .and_then(|s| s.session_id.as_deref()),
        Some(s1_snap.thread_id.0.as_str())
    );

    let reset: BotResetHomeResult = client
        .call_ok("bots/reset_home", json!({ "bot_id": bot.id }))
        .await;
    assert_eq!(reset.previous_session_id, Some(s1_snap.thread_id.clone()));
    assert_ne!(reset.session.thread_id, s1_snap.thread_id);
    let s2_snap: Snapshot = client
        .call_ok("session/open", json!({ "path": reset.session.path }))
        .await;

    let undone: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({ "bot_id": bot.id, "consolidation_id": card.consolidation_id }),
        )
        .await;
    assert_eq!(undone.status, BotMemoryUndoStatus::Restored);
    let undone_at = undone.undone_at.expect("undone_at set");
    assert_eq!(
        std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap(),
        before_memory
    );

    let s2_live: Snapshot = client
        .call_ok(
            "session/snapshot",
            json!({ "thread_id": s2_snap.thread_id }),
        )
        .await;
    assert!(
        find_memory_consolidated_in_events(&s2_live.events).is_empty(),
        "undo must not inject an orphan card into S2"
    );
    let _: Value = client
        .call_ok("session/close", json!({ "thread_id": s2_snap.thread_id }))
        .await;
    let s2_reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": s2_snap.path }))
        .await;
    assert!(find_memory_consolidated_in_events(&s2_reopened.events).is_empty());

    let s1_reopened: Snapshot = client
        .call_ok("session/open", json!({ "path": s1_snap.path }))
        .await;
    let s1_cards = find_memory_consolidated_in_events(&s1_reopened.events);
    assert_eq!(s1_cards.len(), 1);
    assert_eq!(s1_cards[0].consolidation_id, card.consolidation_id);
    assert!(s1_cards[0].undone);
    assert_eq!(s1_cards[0].undone_at, Some(undone_at));

    let headless_bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "无会话撤销官" }))
        .await;
    assert_eq!(headless_bot.chat_session_id, None);
    let headless_before = "# 长期记忆\n\n- 旧事实\n";
    let headless_after = "# 长期记忆\n\n- 新事实\n";
    seed_memory_snapshot_state(
        &headless_bot.path,
        "mc-no-session",
        headless_before,
        headless_after,
    );

    let headless_undone: BotMemoryUndoResult = client
        .call_ok(
            "bots/memory_undo",
            json!({
                "bot_id": headless_bot.id,
                "consolidation_id": "mc-no-session"
            }),
        )
        .await;
    assert_eq!(headless_undone.status, BotMemoryUndoStatus::Restored);
    assert_eq!(
        std::fs::read_to_string(headless_bot.path.join("MEMORY.md")).unwrap(),
        headless_before
    );
    let listed_bots: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    let reloaded_bot = listed_bots
        .iter()
        .find(|b| b.id == headless_bot.id)
        .unwrap();
    assert_eq!(reloaded_bot.chat_session_id, None);
    let headless_sessions: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": headless_bot.path }))
        .await;
    assert!(headless_sessions.is_empty());

    client.close().await;
}
