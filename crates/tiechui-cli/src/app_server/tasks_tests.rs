use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::json;
use tiechui_protocol::ThreadId;
use tiechui_protocol::project_tasks::{
    PROJECT_TASK_DESCRIPTION_MAX_CHARS, PROJECT_TASK_LABEL_MAX_CHARS,
    PROJECT_TASK_LABELS_MAX_COUNT, PROJECT_TASK_STEP_TITLE_MAX_CHARS, PROJECT_TASK_STEPS_MAX_COUNT,
    PROJECT_TASK_TITLE_MAX_CHARS, ProjectTask, ProjectTaskCreator, ProjectTaskDeleteResult,
    ProjectTaskLinkedSession, ProjectTaskPriority, ProjectTaskSource, ProjectTaskStatus,
    ProjectTasksChanged, TaskGroupOrigin, TaskScope,
};
use tiechui_protocol::workspace::WorktreeEntry;

use super::Server;
use super::tests::TestClient;
use super::worktree_tests::init_repo;

#[cfg(unix)]
fn assert_mode(path: &Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(
        mode,
        expected,
        "unexpected mode {mode:04o} on {}",
        path.display()
    );
}

async fn wait_tasks_changed(client: &mut TestClient) -> ProjectTasksChanged {
    client
        .wait_matching("tasks/changed", |msg| {
            if msg.get("method") != Some(&json!("tasks/changed")) {
                return None;
            }
            Some(serde_json::from_value(msg["params"].clone()).unwrap())
        })
        .await
}

fn canonical_display(path: &Path) -> String {
    let raw = path.canonicalize().unwrap().display().to_string();
    #[cfg(windows)]
    if let Some(unc) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return format!(r"\\{unc}");
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return rest.to_owned();
    }
    raw
}

fn git_status_short(dir: &Path) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test]
async fn project_task_rpc_crud_validation_reorder_links_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj_a = dir.path().join("project-a");
    let proj_b = dir.path().join("project-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    let server = Server::new(home.clone());
    let mut client = TestClient::new(server.clone());

    let empty: Vec<ProjectTask> = client.call_ok("tasks/list", json!({})).await;
    assert!(empty.is_empty());
    assert!(!home.join("tasks").exists());

    let t1: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "project_path": proj_a,
                "title": "  完成后端任务协议  ",
                "description": "## 目标\n- 落盘持久化",
                "priority": "high",
                "labels": ["backend", "protocol", "backend"],
                "steps": [
                    { "title": "定义类型", "done": true },
                    { "id": "step-keep", "title": "实现存储", "done": false }
                ]
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(t1.number, 1);
    assert_eq!(t1.order, 0);
    assert_eq!(t1.title, "完成后端任务协议");
    assert_eq!(t1.status, ProjectTaskStatus::Todo);
    assert_eq!(t1.priority, ProjectTaskPriority::High);
    assert_eq!(t1.labels, vec!["backend", "protocol"]);
    assert_eq!(t1.steps.len(), 2);
    assert_eq!(t1.steps[1].id, "step-keep");
    assert_eq!(t1.created_by, ProjectTaskCreator::User);
    assert_eq!(t1.source, ProjectTaskSource::Local);
    assert_eq!(t1.external_ref, None);

    #[cfg(unix)]
    {
        let tasks_dir = home.join("tasks");
        assert_mode(&tasks_dir, 0o700);
        let json_files: Vec<_> = fs::read_dir(&tasks_dir)
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name()?.to_str()?;
                (!name.starts_with('.') && name.ends_with(".json")).then_some(path)
            })
            .collect();
        assert_eq!(json_files.len(), 1);
        assert_mode(&json_files[0], 0o600);
    }
    assert_eq!(fs::read_dir(&proj_a).unwrap().count(), 0);

    let got_id: ProjectTask = client
        .call_ok(
            "tasks/get",
            json!({ "project_path": proj_a, "task_id": t1.id }),
        )
        .await;
    assert_eq!(got_id, t1);
    let got_num: ProjectTask = client
        .call_ok("tasks/get", json!({ "project_path": proj_a, "number": 1 }))
        .await;
    assert_eq!(got_num, t1);
    let got_hash: ProjectTask = client
        .call_ok(
            "tasks/get",
            json!({ "project_path": proj_a, "task_id": "#1" }),
        )
        .await;
    assert_eq!(got_hash, t1);

    let err_missing_ref = client
        .call("tasks/get", json!({ "project_path": proj_a }))
        .await
        .unwrap_err();
    assert_eq!(err_missing_ref["code"], -32602);
    let err_zero_num = client
        .call("tasks/get", json!({ "project_path": proj_a, "number": 0 }))
        .await
        .unwrap_err();
    assert_eq!(err_zero_num["code"], -32602);

    let err_long_title = client
        .call(
            "tasks/create",
            json!({
                "project_path": proj_a,
                "title": "超".repeat(PROJECT_TASK_TITLE_MAX_CHARS + 1)
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_long_title["code"], -32602);
    let err_long_desc = client
        .call(
            "tasks/update",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "description": "长".repeat(PROJECT_TASK_DESCRIPTION_MAX_CHARS + 1)
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_long_desc["code"], -32602);
    let err_many_labels = client
        .call(
            "tasks/update",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "labels": (0..=PROJECT_TASK_LABELS_MAX_COUNT).map(|i| format!("t{i}")).collect::<Vec<_>>()
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_many_labels["code"], -32602);
    let err_long_label = client
        .call(
            "tasks/update",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "labels": ["标".repeat(PROJECT_TASK_LABEL_MAX_CHARS + 1)]
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_long_label["code"], -32602);
    let err_many_steps = client
        .call(
            "tasks/update",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "steps": (0..=PROJECT_TASK_STEPS_MAX_COUNT).map(|i| json!({ "title": format!("s{i}") })).collect::<Vec<_>>()
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_many_steps["code"], -32602);
    let err_long_step = client
        .call(
            "tasks/update",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "steps": [{ "title": "步".repeat(PROJECT_TASK_STEP_TITLE_MAX_CHARS + 1) }]
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err_long_step["code"], -32602);

    let t2: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({ "project_path": proj_a, "title": "第二条任务" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    let t3: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "project_path": proj_a,
                "title": "第三条任务",
                "status": "in_progress"
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    let tb: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "project_path": proj_b,
                "title": "项目 B 任务",
                "created_by": {
                    "kind": "agent",
                    "session_id": "sess-agent",
                    "runtime": "codex"
                }
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(
        tb.created_by,
        ProjectTaskCreator::Agent {
            session_id: ThreadId("sess-agent".into()),
            runtime: "codex".into(),
            bot_id: None,
        }
    );

    let all: Vec<ProjectTask> = client.call_ok("tasks/list", json!({})).await;
    assert_eq!(all.len(), 4);
    let only_a: Vec<ProjectTask> = client
        .call_ok("tasks/list", json!({ "project_path": proj_a }))
        .await;
    assert_eq!(only_a.len(), 3);
    let both: Vec<ProjectTask> = client
        .call_ok("tasks/list", json!({ "project_paths": [proj_a, proj_b] }))
        .await;
    assert_eq!(both.len(), 4);

    let reordered: Vec<ProjectTask> = client
        .call_ok(
            "tasks/reorder",
            json!({
                "project_path": proj_a,
                "status": "in_progress",
                "task_ids": [t2.id, t3.id]
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    let in_prog: Vec<(&str, u64)> = reordered
        .iter()
        .filter(|t| t.status == ProjectTaskStatus::InProgress)
        .map(|t| (t.id.as_str(), t.order))
        .collect();
    assert_eq!(in_prog, vec![(t2.id.as_str(), 0), (t3.id.as_str(), 1)]);

    let linked: ProjectTask = client
        .call_ok(
            "tasks/link_session",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "session_id": "sess-1",
                "worktree_path": "/tmp/wt-1",
                "branch": "tiechui/wt-1",
                "advance_to_in_progress": true
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(linked.status, ProjectTaskStatus::InProgress);
    assert_eq!(linked.linked_sessions.len(), 1);
    assert_eq!(
        linked.linked_sessions[0].session_id,
        ThreadId("sess-1".into())
    );

    let unlinked: ProjectTask = client
        .call_ok(
            "tasks/unlink_session",
            json!({
                "project_path": proj_a,
                "task_id": t1.id,
                "session_id": "sess-1"
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert!(unlinked.linked_sessions.is_empty());

    let deleted: ProjectTaskDeleteResult = client
        .call_ok(
            "tasks/delete",
            json!({ "project_path": proj_a, "task_id": t2.id }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(deleted.task_id, t2.id);
    assert_eq!(deleted.number, 2);

    let t4: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({ "project_path": proj_a, "title": "编号不复用" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(t4.number, 4);

    client.close().await;
}

#[tokio::test]
async fn project_task_rpc_normalizes_managed_worktree_and_broadcasts_to_multiple_clients() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("git-repo");
    init_repo(&repo);

    let server = Server::new(home);
    let mut client_a = TestClient::new(server.clone());
    let mut client_b = TestClient::new(server.clone());

    let wt: WorktreeEntry = client_a
        .call_ok("worktree/create", json!({ "root": repo }))
        .await;
    let wt_subdir = Path::new(&wt.path).join("src/nested");
    fs::create_dir_all(&wt_subdir).unwrap();
    let canonical_repo = canonical_display(&repo);

    client_a.drain_notices();
    client_b.drain_notices();

    let created: ProjectTask = client_a
        .call_ok(
            "tasks/create",
            json!({
                "project_path": wt_subdir,
                "title": "在 Worktree 子目录建任务"
            }),
        )
        .await;
    assert_eq!(
        created.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );
    assert_eq!(
        created.scope,
        TaskScope::Project {
            project_path: canonical_repo.clone()
        }
    );
    assert_eq!(created.number, 1);

    let note_a = wait_tasks_changed(&mut client_a).await;
    let note_b = wait_tasks_changed(&mut client_b).await;
    assert_eq!(
        note_a.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );
    assert_eq!(
        note_b.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );
    assert_eq!(
        note_a.scope,
        TaskScope::Project {
            project_path: canonical_repo.clone()
        }
    );
    assert_eq!(note_a.tasks.len(), 1);
    assert_eq!(note_b.tasks, note_a.tasks);

    let updated: ProjectTask = client_b
        .call_ok(
            "tasks/update",
            json!({
                "project_path": repo,
                "task_id": "#1",
                "title": "从主仓库更新 Worktree 任务",
                "priority": "medium"
            }),
        )
        .await;
    assert_eq!(updated.id, created.id);
    assert_eq!(
        updated.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );

    let note_a2 = wait_tasks_changed(&mut client_a).await;
    let note_b2 = wait_tasks_changed(&mut client_b).await;
    assert_eq!(note_a2.tasks[0].title, "从主仓库更新 Worktree 任务");
    assert_eq!(note_b2.tasks, note_a2.tasks);

    let linked: ProjectTask = client_a
        .call_ok(
            "tasks/link_session",
            json!({
                "project_path": wt.path,
                "task_id": created.id,
                "session_id": "sess-wt-1",
                "worktree_path": wt.path,
                "branch": wt.branch,
                "advance_to_in_progress": true
            }),
        )
        .await;
    assert_eq!(linked.status, ProjectTaskStatus::InProgress);
    let note_a3 = wait_tasks_changed(&mut client_a).await;
    let note_b3 = wait_tasks_changed(&mut client_b).await;
    assert_eq!(note_a3.tasks[0].status, ProjectTaskStatus::InProgress);
    assert_eq!(note_b3.tasks, note_a3.tasks);

    let reordered: Vec<ProjectTask> = client_b
        .call_ok(
            "tasks/reorder",
            json!({
                "project_path": wt.path,
                "status": "in_review",
                "task_ids": [created.id]
            }),
        )
        .await;
    assert_eq!(reordered[0].status, ProjectTaskStatus::InReview);
    let note_a4 = wait_tasks_changed(&mut client_a).await;
    let note_b4 = wait_tasks_changed(&mut client_b).await;
    assert_eq!(note_a4.tasks[0].status, ProjectTaskStatus::InReview);
    assert_eq!(note_b4.tasks, note_a4.tasks);

    let _: ProjectTaskDeleteResult = client_a
        .call_ok(
            "tasks/delete",
            json!({ "project_path": repo, "task_id": created.id }),
        )
        .await;
    let note_a5 = wait_tasks_changed(&mut client_a).await;
    let note_b5 = wait_tasks_changed(&mut client_b).await;
    assert!(note_a5.tasks.is_empty());
    assert!(note_b5.tasks.is_empty());

    assert_eq!(git_status_short(&repo), "");
    assert_eq!(git_status_short(Path::new(&wt.path)), "");

    client_a.close().await;
    client_b.close().await;
}

fn find_tool_result(
    events: &[tiechui_protocol::EventKind],
    target_call_id: &str,
) -> (serde_json::Value, bool) {
    for ev in events {
        if let tiechui_protocol::EventKind::TurnCompleted { turn } = ev {
            for item in &turn.items {
                if let tiechui_protocol::Item::Known(tiechui_protocol::KnownItem::ToolResult {
                    call_id,
                    output,
                    is_error,
                    ..
                }) = item
                    && call_id.0 == target_call_id
                {
                    return (output.clone(), *is_error);
                }
            }
        }
    }
    panic!("missing tool result for {target_call_id}");
}

#[tokio::test]
async fn project_task_native_tools_auto_approve_normalize_worktree_auto_link_and_reject_cross_project()
 {
    use super::tests::sse_chat;
    use super::worktree_tests::sse_tool_calls;
    use tiechui_protocol::app::Snapshot;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    tiechui_config::private::create_dir_all(&home).unwrap();
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    init_repo(&repo_a);
    init_repo(&repo_b);

    let canonical_a = canonical_display(&repo_a);
    let canonical_b = canonical_display(&repo_b);

    let (mock, mut client_a) = super::worktree_tests::setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[
                (
                    "call-add",
                    "task_add",
                    json!({
                        "title": "在 Worktree 内由 Agent 建任务",
                        "description": "自动归一到主项目并关联当前会话",
                        "priority": "high",
                        "labels": ["agent", "worktree"],
                        "steps": [
                            { "title": "编写实现", "done": true },
                            { "title": "补齐测试", "done": false }
                        ]
                    }),
                ),
                (
                    "call-cross",
                    "task_add",
                    json!({
                        "project_path": canonical_b,
                        "title": "跨项目越权任务"
                    }),
                ),
                (
                    "call-bot-scope",
                    "task_add",
                    json!({
                        "scope": "bot",
                        "title": "项目会话访问 Bot 任务应被拒"
                    }),
                ),
                (
                    "call-group-scope",
                    "task_add",
                    json!({
                        "scope": "group",
                        "title": "项目会话访问群任务应被拒"
                    }),
                ),
            ]),
            sse_tool_calls(&[
                (
                    "call-update",
                    "task_update",
                    json!({
                        "task": 1,
                        "status": "in_progress",
                        "priority": "urgent"
                    }),
                ),
                ("call-list", "task_list", json!({})),
                ("call-show", "task_show", json!({ "task": "#1" })),
            ]),
            sse_chat("全部完成"),
        ],
    )
    .await;

    let mut observer = TestClient::new(client_a.server_clone());

    let wt: WorktreeEntry = client_a
        .call_ok("worktree/create", json!({ "root": repo_a }))
        .await;
    let snap: Snapshot = client_a
        .call_ok("session/open", json!({ "cwd": wt.path, "mode": "rules" }))
        .await;
    observer.drain_notices();

    let _: serde_json::Value = client_a
        .call_ok(
            "session/submit",
            json!({
                "thread_id": &snap.thread_id,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{ "kind": "text", "text": "创建并更新任务" }]
                }
            }),
        )
        .await;
    let events = client_a.wait_turn_completed(&snap.thread_id).await;
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, tiechui_protocol::EventKind::ApprovalRequested { .. })),
        "native project_task_* tools must be auto-approved in rules mode: {events:?}"
    );

    let (add_out, add_err) = find_tool_result(&events, "call-add");
    assert!(!add_err, "task_add failed: {add_out}");
    let created: ProjectTask =
        serde_json::from_value(add_out["structured_content"].clone()).unwrap();
    assert_eq!(created.number, 1);
    assert_eq!(created.project_path.as_deref(), Some(canonical_a.as_str()));
    assert_eq!(
        created.scope,
        TaskScope::Project {
            project_path: canonical_a.clone()
        }
    );
    assert_eq!(
        created.created_by,
        ProjectTaskCreator::Agent {
            session_id: snap.thread_id.clone(),
            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
            bot_id: None,
        }
    );
    assert_eq!(created.linked_sessions.len(), 1);
    assert_eq!(created.linked_sessions[0].session_id, snap.thread_id);
    assert_eq!(
        created.linked_sessions[0].worktree_path.as_deref(),
        Some(wt.path.as_str())
    );
    assert_eq!(
        created.linked_sessions[0].branch.as_deref(),
        Some(wt.branch.as_str())
    );

    let (cross_out, cross_err) = find_tool_result(&events, "call-cross");
    assert!(cross_err, "cross-project task add must fail: {cross_out}");
    let (bot_scope_out, bot_scope_err) = find_tool_result(&events, "call-bot-scope");
    assert!(
        bot_scope_err,
        "project session must reject bot scope: {bot_scope_out}"
    );
    let (group_scope_out, group_scope_err) = find_tool_result(&events, "call-group-scope");
    assert!(
        group_scope_err,
        "project session must reject group scope: {group_scope_out}"
    );

    let (upd_out, upd_err) = find_tool_result(&events, "call-update");
    assert!(!upd_err, "task_update failed: {upd_out}");
    let updated: ProjectTask =
        serde_json::from_value(upd_out["structured_content"].clone()).unwrap();
    assert_eq!(updated.status, ProjectTaskStatus::InProgress);
    assert_eq!(updated.priority, ProjectTaskPriority::Urgent);

    let (list_out, list_err) = find_tool_result(&events, "call-list");
    assert!(!list_err, "{list_out}");
    let listed: Vec<ProjectTask> =
        serde_json::from_value(list_out["structured_content"].clone()).unwrap();
    assert_eq!(listed.len(), 1);

    let (show_out, show_err) = find_tool_result(&events, "call-show");
    assert!(!show_err, "{show_out}");
    let shown: ProjectTask =
        serde_json::from_value(show_out["structured_content"].clone()).unwrap();
    assert_eq!(shown.id, created.id);

    let note_add = wait_tasks_changed(&mut observer).await;
    assert_eq!(note_add.project_path.as_deref(), Some(canonical_a.as_str()));
    assert_eq!(note_add.tasks.len(), 1);
    let note_upd = wait_tasks_changed(&mut observer).await;
    assert_eq!(note_upd.project_path.as_deref(), Some(canonical_a.as_str()));
    assert_eq!(note_upd.tasks[0].status, ProjectTaskStatus::InProgress);

    let tasks_b: Vec<ProjectTask> = client_a
        .call_ok("tasks/list", json!({ "project_path": repo_b }))
        .await;
    assert!(tasks_b.is_empty());

    let requests = mock.received_requests().await.unwrap();
    let first_body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let tool_names: Vec<&str> = first_body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    for required in ["task_list", "task_show", "task_add", "task_update"] {
        assert!(
            tool_names.contains(&required),
            "missing {required} in {tool_names:?}"
        );
    }
    assert!(
        !tool_names
            .iter()
            .any(|name| name.contains("task_delete") || name.contains("bot_item_")),
        "delete and legacy bot_item tools must not be registered: {tool_names:?}"
    );
    let system_prompt = first_body["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        system_prompt.contains("<tasks_guidelines>") && system_prompt.contains("task_add"),
        "missing task instructions in system prompt:\n{system_prompt}"
    );

    assert!(!repo_a.join("AGENTS.md").exists());
    assert!(!repo_a.join("CLAUDE.md").exists());
    assert_eq!(git_status_short(&repo_a), "");
    assert_eq!(git_status_short(Path::new(&wt.path)), "");

    observer.close().await;
    client_a.close().await;
}

#[tokio::test]
async fn project_task_native_bot_session_scopes_to_opened_projects_without_auto_link() {
    use super::tests::sse_chat;
    use super::worktree_tests::sse_tool_calls;
    use tiechui_protocol::app::{BotRecord, Snapshot};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    tiechui_config::private::create_dir_all(&home).unwrap();
    let git_proj = dir.path().join("open-git");
    let plain_proj = dir.path().join("open-plain");
    let closed_proj = dir.path().join("unopened-repo");
    init_repo(&git_proj);
    fs::create_dir_all(&plain_proj).unwrap();
    init_repo(&closed_proj);

    let canonical_git = canonical_display(&git_proj);
    let canonical_plain = canonical_display(&plain_proj);
    let canonical_closed = canonical_display(&closed_proj);

    let (mock, mut client) = super::worktree_tests::setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[
                (
                    "bot-add-git",
                    "task_add",
                    json!({
                        "project_path": canonical_git,
                        "title": "Bot 为 Git 项目建任务",
                        "priority": "medium"
                    }),
                ),
                (
                    "bot-add-plain",
                    "task_add",
                    json!({
                        "project_path": canonical_plain,
                        "title": "Bot 为非 Git 打开项目建任务"
                    }),
                ),
                (
                    "bot-add-closed",
                    "task_add",
                    json!({
                        "project_path": canonical_closed,
                        "title": "未打开项目应被拒"
                    }),
                ),
                (
                    "bot-add-own",
                    "task_add",
                    json!({
                        "title": "Bot 自身归属任务"
                    }),
                ),
                (
                    "bot-add-group-denied",
                    "task_add",
                    json!({
                        "scope": "group",
                        "title": "单 Bot 不可操作群任务"
                    }),
                ),
            ]),
            sse_tool_calls(&[
                (
                    "bot-update",
                    "task_update",
                    json!({
                        "project_path": canonical_git,
                        "task": 1,
                        "status": "in_review"
                    }),
                ),
                ("bot-list-own", "task_list", json!({})),
                (
                    "bot-list-open-projects",
                    "task_list",
                    json!({ "scope": "project" }),
                ),
            ]),
            sse_chat("Bot 任务操作完成"),
        ],
    )
    .await;

    let mut observer = TestClient::new(client.server_clone());

    let _: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "project_path": closed_proj,
                "title": "未打开项目已有任务"
            }),
        )
        .await;

    let bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "Task Coordinator", "permission_mode": "rules" }),
        )
        .await;
    let _: serde_json::Value = client
        .call_ok(
            "bots/sync_projects",
            json!({
                "projects": [
                    { "id": "p-git", "name": "OpenGit", "path": git_proj },
                    { "id": "p-plain", "name": "OpenPlain", "path": plain_proj }
                ]
            }),
        )
        .await;

    let bot_agents = fs::read_to_string(bot.path.join("AGENTS.md")).unwrap();
    assert!(
        bot_agents.contains("\"$TIECHUI_TASK_CHUI\" task list")
            && bot_agents.contains("\"$TIECHUI_TASK_CHUI\" task show")
            && bot_agents.contains("\"$TIECHUI_TASK_CHUI\" task add")
            && bot_agents.contains("\"$TIECHUI_TASK_CHUI\" task update"),
        "Bot managed AGENTS.md must document $TIECHUI_TASK_CHUI task usage:\n{bot_agents}"
    );
    assert!(!git_proj.join("AGENTS.md").exists());
    assert!(!plain_proj.join("AGENTS.md").exists());

    let snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "rules" }))
        .await;
    observer.drain_notices();

    let _: serde_json::Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": &snap.thread_id,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{ "kind": "text", "text": "帮已打开项目建任务" }]
                }
            }),
        )
        .await;
    let events = client.wait_turn_completed(&snap.thread_id).await;
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, tiechui_protocol::EventKind::ApprovalRequested { .. })),
        "native project_task_* tools in Bot session must be auto-approved"
    );

    let (git_out, git_err) = find_tool_result(&events, "bot-add-git");
    assert!(!git_err, "{git_out}");
    let git_task: ProjectTask =
        serde_json::from_value(git_out["structured_content"].clone()).unwrap();
    assert_eq!(
        git_task.project_path.as_deref(),
        Some(canonical_git.as_str())
    );
    assert_eq!(
        git_task.created_by,
        ProjectTaskCreator::Agent {
            session_id: snap.thread_id.clone(),
            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
            bot_id: Some(bot.id.clone()),
        }
    );
    assert!(
        git_task.linked_sessions.is_empty(),
        "Bot-created project tasks must not auto-link Bot session"
    );

    let (plain_out, plain_err) = find_tool_result(&events, "bot-add-plain");
    assert!(!plain_err, "{plain_out}");
    let plain_task: ProjectTask =
        serde_json::from_value(plain_out["structured_content"].clone()).unwrap();
    assert_eq!(
        plain_task.project_path.as_deref(),
        Some(canonical_plain.as_str())
    );
    assert!(plain_task.linked_sessions.is_empty());

    let (closed_out, closed_err) = find_tool_result(&events, "bot-add-closed");
    assert!(
        closed_err,
        "unopened project must be rejected: {closed_out}"
    );
    let (own_out, own_err) = find_tool_result(&events, "bot-add-own");
    assert!(
        !own_err,
        "Bot default add should create Bot-scoped task: {own_out}"
    );
    let own_task: ProjectTask =
        serde_json::from_value(own_out["structured_content"].clone()).unwrap();
    assert_eq!(
        own_task.scope,
        TaskScope::Bot {
            bot_id: bot.id.clone()
        }
    );
    assert_eq!(own_task.project_path, None);
    assert_eq!(own_task.linked_sessions.len(), 1);
    assert_eq!(own_task.linked_sessions[0].session_id, snap.thread_id);
    assert_eq!(
        own_task.created_by,
        ProjectTaskCreator::Agent {
            session_id: snap.thread_id.clone(),
            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
            bot_id: Some(bot.id.clone()),
        }
    );

    let (group_denied_out, group_denied_err) = find_tool_result(&events, "bot-add-group-denied");
    assert!(
        group_denied_err,
        "single Bot must reject group scope: {group_denied_out}"
    );

    let (upd_out, upd_err) = find_tool_result(&events, "bot-update");
    assert!(!upd_err, "{upd_out}");
    let updated: ProjectTask =
        serde_json::from_value(upd_out["structured_content"].clone()).unwrap();
    assert_eq!(updated.status, ProjectTaskStatus::InReview);

    let (list_own_out, list_own_err) = find_tool_result(&events, "bot-list-own");
    assert!(!list_own_err, "{list_own_out}");
    let listed_own: Vec<ProjectTask> =
        serde_json::from_value(list_own_out["structured_content"].clone()).unwrap();
    assert_eq!(listed_own.len(), 1);
    assert_eq!(listed_own[0].id, own_task.id);

    let (list_proj_out, list_proj_err) = find_tool_result(&events, "bot-list-open-projects");
    assert!(!list_proj_err, "{list_proj_out}");
    let listed_proj: Vec<ProjectTask> =
        serde_json::from_value(list_proj_out["structured_content"].clone()).unwrap();
    assert_eq!(listed_proj.len(), 2);
    assert!(
        !listed_proj
            .iter()
            .any(|t| t.project_path.as_deref() == Some(canonical_closed.as_str())),
        "Bot list must not leak unopened project tasks: {listed_proj:?}"
    );

    let _ = wait_tasks_changed(&mut observer).await;
    let _ = wait_tasks_changed(&mut observer).await;
    let _ = wait_tasks_changed(&mut observer).await;
    let last_note = wait_tasks_changed(&mut observer).await;
    assert_eq!(
        last_note.project_path.as_deref(),
        Some(canonical_git.as_str())
    );
    assert_eq!(last_note.tasks[0].status, ProjectTaskStatus::InReview);

    let requests = mock.received_requests().await.unwrap();
    let first_body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let system_prompt = first_body["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        system_prompt.contains("<tasks_guidelines>")
            && system_prompt.contains("OpenGit")
            && system_prompt.contains("OpenPlain")
            && !system_prompt.contains("bot_item_")
            && !system_prompt.contains("chui bot item"),
        "Bot system prompt must include unified task guidelines without bot_item refs:\n{system_prompt}"
    );

    observer.close().await;
    client.close().await;
}

#[tokio::test]
async fn tasks_resolve_paths_normalizes_symlinks_tmp_and_managed_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo-main");
    init_repo(&repo);
    let canonical_repo = canonical_display(&repo);

    let server = Server::new(home.clone());
    let mut client = TestClient::new(server);

    let empty: serde_json::Value = client
        .call_ok("tasks/resolve_paths", json!({ "project_paths": [] }))
        .await;
    assert_eq!(empty["resolved"], json!({}));
    assert!(!home.join("tasks").exists());

    let wt: WorktreeEntry = client
        .call_ok("worktree/create", json!({ "root": repo }))
        .await;
    let wt_sub = Path::new(&wt.path).join("nested/sub");
    fs::create_dir_all(&wt_sub).unwrap();

    let mut inputs = vec![
        repo.display().to_string(),
        wt.path.clone(),
        wt_sub.display().to_string(),
    ];

    #[cfg(unix)]
    let link_str = {
        let link = dir.path().join("tc-link-repo");
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        let s = link.display().to_string();
        inputs.push(s.clone());
        s
    };

    #[cfg(target_os = "macos")]
    let tmp_alias_str = {
        let tmp_name = format!(
            "tc-resolve-paths-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let alias = Path::new("/tmp").join(&tmp_name);
        fs::create_dir_all(&alias).unwrap();
        let s = alias.display().to_string();
        inputs.push(s.clone());
        s
    };

    let result: serde_json::Value = client
        .call_ok("tasks/resolve_paths", json!({ "project_paths": inputs }))
        .await;
    let resolved = result["resolved"].as_object().unwrap();
    assert_eq!(resolved[&repo.display().to_string()], canonical_repo);
    assert_eq!(resolved[&wt.path], canonical_repo);
    assert_eq!(resolved[&wt_sub.display().to_string()], canonical_repo);

    #[cfg(unix)]
    assert_eq!(resolved[&link_str], canonical_repo);

    let repo_trailing = format!("{}/", repo.display());
    #[cfg(unix)]
    let trailing_inputs = vec![repo_trailing.clone(), format!("{link_str}/")];
    #[cfg(not(unix))]
    let trailing_inputs = vec![repo_trailing.clone()];
    let trailing_res: serde_json::Value = client
        .call_ok(
            "tasks/resolve_paths",
            json!({ "project_paths": trailing_inputs }),
        )
        .await;
    assert_eq!(trailing_res["resolved"][&repo_trailing], canonical_repo);
    #[cfg(unix)]
    {
        let link_trailing = format!("{link_str}/");
        assert_eq!(trailing_res["resolved"][&link_trailing], canonical_repo);

        let created: ProjectTask = client
            .call_ok(
                "tasks/create",
                json!({
                    "project_path": link_str,
                    "title": "通过软链接创建任务"
                }),
            )
            .await;
        let _ = wait_tasks_changed(&mut client).await;
        assert_eq!(
            created.project_path.as_deref(),
            Some(canonical_repo.as_str())
        );
        assert_eq!(
            created.scope,
            TaskScope::Project {
                project_path: canonical_repo.clone(),
            }
        );

        let listed_by_link: Vec<ProjectTask> = client
            .call_ok("tasks/list", json!({ "project_paths": [link_str] }))
            .await;
        assert_eq!(listed_by_link, vec![created.clone()]);

        let listed_by_real: Vec<ProjectTask> = client
            .call_ok("tasks/list", json!({ "project_paths": [canonical_repo] }))
            .await;
        assert_eq!(listed_by_real, vec![created]);
    }

    #[cfg(target_os = "macos")]
    {
        let expected_tmp = Path::new(&tmp_alias_str)
            .canonicalize()
            .unwrap()
            .display()
            .to_string();
        assert_eq!(resolved[&tmp_alias_str], expected_tmp);
        assert!(expected_tmp.starts_with("/private/tmp/"));
        let _ = fs::remove_dir_all(&tmp_alias_str);
    }

    let err = client
        .call(
            "tasks/resolve_paths",
            json!({ "project_paths": ["relative/path"] }),
        )
        .await
        .unwrap_err();
    assert_eq!(err["code"], -32602);

    client.close().await;
}

#[tokio::test]
async fn tasks_rpc_unified_scopes_migration_and_bots_items_removed() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let bot_dir = home.join("bots/migrator");
    let group_dir = home.join("bot-groups/ops");
    fs::create_dir_all(&bot_dir).unwrap();
    fs::create_dir_all(&group_dir).unwrap();
    fs::write(
        bot_dir.join("bot.json"),
        json!({ "id": "bot-mig", "name": "Migrator", "slug": "migrator" }).to_string(),
    )
    .unwrap();
    fs::write(
        group_dir.join("group.json"),
        json!({ "id": "bg-ops", "name": "Ops", "slug": "ops" }).to_string(),
    )
    .unwrap();
    fs::write(
        bot_dir.join("items.json"),
        json!({
            "format_version": 1,
            "next_number": 3,
            "next_event_seq": 3,
            "items": [
                {
                    "id": "old-1",
                    "bot_id": "bot-mig",
                    "number": 1,
                    "title": "旧 Bot 事项",
                    "status": "working",
                    "created_at": 100,
                    "updated_at": 200
                },
                {
                    "id": "old-2",
                    "bot_id": "bot-mig",
                    "number": 2,
                    "title": "旧群事项",
                    "status": "needs_you",
                    "group_origin": { "group_id": "bg-ops", "thread_id": "gt-1" },
                    "created_at": 300,
                    "updated_at": 400
                }
            ],
            "events": []
        })
        .to_string(),
    )
    .unwrap();

    let server = Server::new(home.clone());
    let mut client = TestClient::new(server);

    // bots/items/* is completely removed -> -32601
    let removed_err = client
        .call("bots/items/list", json!({ "bot_id": "bot-mig" }))
        .await
        .unwrap_err();
    assert_eq!(removed_err["code"], -32601);

    // tasks/list triggers one-time migration and returns both Bot & BotGroup tasks
    let migrated: Vec<ProjectTask> = client.call_ok("tasks/list", json!({})).await;
    assert_eq!(migrated.len(), 2);
    assert!(!bot_dir.join("items.json").exists());
    assert!(bot_dir.join("items.json.migrated.bak").is_file());

    let bot_task = migrated
        .iter()
        .find(|t| matches!(&t.scope, TaskScope::Bot { bot_id } if bot_id == "bot-mig"))
        .unwrap();
    assert_eq!(bot_task.title, "旧 Bot 事项");
    assert_eq!(bot_task.status, ProjectTaskStatus::InProgress);
    assert_eq!(bot_task.project_path, None);

    let grp_task = migrated
        .iter()
        .find(|t| matches!(&t.scope, TaskScope::BotGroup { group_id } if group_id == "bg-ops"))
        .unwrap();
    assert_eq!(grp_task.title, "旧群事项");
    assert_eq!(grp_task.status, ProjectTaskStatus::InReview);
    assert_eq!(
        grp_task.group_origin,
        Some(TaskGroupOrigin {
            group_id: "bg-ops".into(),
            thread_id: Some("gt-1".into()),
        })
    );

    // Create, update, reorder, link_session, and delete on BotGroup scope via RPC
    let created: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "scope": { "kind": "bot_group", "group_id": "bg-ops" },
                "title": "新群协作任务",
                "group_origin": { "group_id": "bg-ops" }
            }),
        )
        .await;
    assert_eq!(created.number, 2);
    let note = wait_tasks_changed(&mut client).await;
    assert_eq!(
        note.scope,
        TaskScope::BotGroup {
            group_id: "bg-ops".into()
        }
    );
    assert_eq!(note.project_path, None);
    assert_eq!(note.tasks.len(), 2);

    let reordered: Vec<ProjectTask> = client
        .call_ok(
            "tasks/reorder",
            json!({
                "scope": { "kind": "bot_group", "group_id": "bg-ops" },
                "status": "in_review",
                "task_ids": [created.id, grp_task.id]
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(reordered[0].id, created.id);
    assert_eq!(reordered[0].order, 0);

    let deleted: ProjectTaskDeleteResult = client
        .call_ok(
            "tasks/delete",
            json!({
                "scope": { "kind": "bot_group", "group_id": "bg-ops" },
                "task_id": created.id
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(
        deleted.scope,
        TaskScope::BotGroup {
            group_id: "bg-ops".into()
        }
    );
    assert_eq!(deleted.project_path, None);

    // No-op update, reorder, and unlink must not broadcast tasks/changed.
    let _: ProjectTask = client
        .call_ok(
            "tasks/update",
            json!({
                "scope": { "kind": "bot_group", "group_id": "bg-ops" },
                "task_id": grp_task.id,
                "title": grp_task.title
            }),
        )
        .await;
    let _: Vec<ProjectTask> = client
        .call_ok(
            "tasks/reorder",
            json!({
                "scope": { "kind": "bot_group", "group_id": "bg-ops" },
                "status": "in_review",
                "task_ids": [grp_task.id]
            }),
        )
        .await;
    let _: ProjectTask = client
        .call_ok(
            "tasks/unlink_session",
            json!({
                "scope": { "kind": "bot_group", "group_id": "bg-ops" },
                "task_id": grp_task.id,
                "session_id": "sess-never-linked"
            }),
        )
        .await;
    let unexpected = tokio::time::timeout(
        std::time::Duration::from_millis(120),
        wait_tasks_changed(&mut client),
    )
    .await;
    assert!(
        unexpected.is_err(),
        "no-op task mutations must not broadcast tasks/changed: {unexpected:?}"
    );

    client.close().await;
}

#[tokio::test]
async fn tasks_rpc_bot_and_bot_group_scopes_crud_list_links_and_monotonic_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    let server = Server::new(home);
    let mut client = TestClient::new(server);

    let bot_scope = TaskScope::Bot {
        bot_id: "bot-alpha".into(),
    };
    let group_scope = TaskScope::BotGroup {
        group_id: "grp-1".into(),
    };

    let _: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({ "project_path": proj, "title": "项目任务" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;

    let b1: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({ "scope": bot_scope, "title": "Bot 任务一" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    let b2: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({ "scope": bot_scope, "title": "Bot 任务二" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    let g1: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "scope": group_scope,
                "title": "群任务一",
                "group_origin": { "group_id": "grp-1" }
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;

    assert_eq!(b1.number, 1);
    assert_eq!(b2.number, 2);
    assert_eq!(b1.scope, bot_scope);
    assert_eq!(b1.project_path, None);
    assert_eq!(g1.number, 1);
    assert_eq!(g1.scope, group_scope);
    assert_eq!(g1.project_path, None);

    let bot_only: Vec<ProjectTask> = client
        .call_ok("tasks/list", json!({ "scope": bot_scope }))
        .await;
    assert_eq!(bot_only, vec![b1.clone(), b2.clone()]);
    let group_only: Vec<ProjectTask> = client
        .call_ok("tasks/list", json!({ "scope": group_scope }))
        .await;
    assert_eq!(group_only, vec![g1.clone()]);

    let got_bot: ProjectTask = client
        .call_ok("tasks/get", json!({ "scope": bot_scope, "number": 2 }))
        .await;
    assert_eq!(got_bot, b2);
    let got_group: ProjectTask = client
        .call_ok(
            "tasks/get",
            json!({ "scope": group_scope, "task_id": g1.id }),
        )
        .await;
    assert_eq!(got_group, g1);

    let updated_bot: ProjectTask = client
        .call_ok(
            "tasks/update",
            json!({ "scope": bot_scope, "task_id": b1.id, "status": "in_review" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(updated_bot.status, ProjectTaskStatus::InReview);

    let updated_group: ProjectTask = client
        .call_ok(
            "tasks/update",
            json!({ "scope": group_scope, "task_id": g1.id, "status": "in_review" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(updated_group.status, ProjectTaskStatus::InReview);

    let reordered_bot: Vec<ProjectTask> = client
        .call_ok(
            "tasks/reorder",
            json!({
                "scope": bot_scope,
                "status": "in_progress",
                "task_ids": [b2.id, b1.id]
            }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(
        reordered_bot
            .iter()
            .map(|t| (t.id.as_str(), t.status, t.order))
            .collect::<Vec<_>>(),
        vec![
            (b2.id.as_str(), ProjectTaskStatus::InProgress, 0),
            (b1.id.as_str(), ProjectTaskStatus::InProgress, 1),
        ]
    );

    let linked_bot: ProjectTask = client
        .call_ok(
            "tasks/link_session",
            json!({ "scope": bot_scope, "task_id": b2.id, "session_id": "bs-1" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(
        linked_bot.linked_sessions,
        vec![ProjectTaskLinkedSession {
            session_id: ThreadId("bs-1".into()),
            worktree_path: None,
            branch: None,
        }]
    );
    let unlinked_bot: ProjectTask = client
        .call_ok(
            "tasks/unlink_session",
            json!({ "scope": bot_scope, "task_id": b2.id, "session_id": "bs-1" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(unlinked_bot.linked_sessions, vec![]);

    let linked_group: ProjectTask = client
        .call_ok(
            "tasks/link_session",
            json!({ "scope": group_scope, "task_id": g1.id, "session_id": "gs-1" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(
        linked_group.linked_sessions,
        vec![ProjectTaskLinkedSession {
            session_id: ThreadId("gs-1".into()),
            worktree_path: None,
            branch: None,
        }]
    );
    let unlinked_group: ProjectTask = client
        .call_ok(
            "tasks/unlink_session",
            json!({ "scope": group_scope, "task_id": g1.id, "session_id": "gs-1" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(unlinked_group.linked_sessions, vec![]);

    let deleted_group: ProjectTaskDeleteResult = client
        .call_ok(
            "tasks/delete",
            json!({ "scope": group_scope, "task_id": g1.id }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(
        deleted_group,
        ProjectTaskDeleteResult {
            scope: group_scope.clone(),
            project_path: None,
            task_id: g1.id,
            number: 1,
        }
    );

    let g2: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({ "scope": group_scope, "title": "删除后编号递增" }),
        )
        .await;
    let _ = wait_tasks_changed(&mut client).await;
    assert_eq!(g2.number, 2);

    client.close().await;
}
