#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::json;
use tiechui_protocol::ThreadId;
use tiechui_protocol::project_tasks::{
    PROJECT_TASK_DESCRIPTION_MAX_CHARS, PROJECT_TASK_LABEL_MAX_CHARS,
    PROJECT_TASK_LABELS_MAX_COUNT, PROJECT_TASK_STEP_TITLE_MAX_CHARS, PROJECT_TASK_STEPS_MAX_COUNT,
    PROJECT_TASK_TITLE_MAX_CHARS, ProjectTask, ProjectTaskCreator, ProjectTaskDeleteResult,
    ProjectTaskPriority, ProjectTaskSource, ProjectTaskStatus, ProjectTasksChanged,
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
    let canonical_repo = repo.canonicalize().unwrap().display().to_string();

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
    assert_eq!(created.project_path, canonical_repo);
    assert_eq!(created.number, 1);

    let note_a = wait_tasks_changed(&mut client_a).await;
    let note_b = wait_tasks_changed(&mut client_b).await;
    assert_eq!(note_a.project_path, canonical_repo);
    assert_eq!(note_b.project_path, canonical_repo);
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
    assert_eq!(updated.project_path, canonical_repo);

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
