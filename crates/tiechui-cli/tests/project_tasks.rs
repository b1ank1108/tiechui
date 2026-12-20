#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
mod agy_support;

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;

use agy_support::AgyFixture;
use serde_json::{Value, json};
use tiechui_protocol::app::{BotGroupRecord, BotRecord, Snapshot};
use tiechui_protocol::project_tasks::{
    ProjectTask, ProjectTaskCreator, ProjectTaskPriority, ProjectTaskStatus, ProjectTasksChanged,
    TaskGroupOrigin, TaskScope,
};
use tiechui_protocol::workspace::WorktreeEntry;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        let status = StdCommand::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-b", "main"]);
    std::fs::write(dir.join("README.md"), "# repo\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-m", "init"]);
}

#[cfg(unix)]
fn assert_mode(path: &Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(
        mode,
        expected,
        "expected mode {expected:04o} on {}, got {mode:04o}",
        path.display()
    );
}

#[cfg(unix)]
fn tighten_fixture_profile_permissions(home: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["config.toml", "providers.toml"] {
        let path = home.join(name);
        if path.is_file() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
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

fn run_doctor_ok(root: &Path, home: &Path) {
    let out = StdCommand::new(env!("CARGO_BIN_EXE_chui"))
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("TIECHUI_HOME", home)
        .args(["doctor", "--profile"])
        .arg(home)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("Doctor: OK"),
        "doctor failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

async fn send_raw_task_loopback(endpoint: &str, payload: Value) -> Value {
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(endpoint))
        .await
        .unwrap()
        .unwrap();
    let mut line = serde_json::to_string(&payload).unwrap();
    line.push('\n');
    stream.write_all(line.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0, "empty loopback reply");
    serde_json::from_str(&reply).unwrap()
}

async fn run_task_cli(
    root: &Path,
    home: &Path,
    cred_path: &Path,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_chui"))
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("TIECHUI_HOME", home)
        .env("TIECHUI_TASK_CREDENTIAL", cred_path)
        .arg("task")
        .args(args)
        .output()
        .await
        .unwrap()
}

#[test]
fn project_task_cli_help_omits_delete_and_rejects_delete_subcommand() {
    let help = StdCommand::new(env!("CARGO_BIN_EXE_chui"))
        .args(["task", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success(), "{help:?}");
    let stdout = String::from_utf8(help.stdout).unwrap();
    for expected in ["list", "show", "add", "update"] {
        assert!(stdout.contains(expected), "missing {expected}:\n{stdout}");
    }
    assert!(
        !stdout.to_ascii_lowercase().contains("delete"),
        "chui task --help must not contain delete:\n{stdout}"
    );

    let del = StdCommand::new(env!("CARGO_BIN_EXE_chui"))
        .args(["task", "delete", "1"])
        .output()
        .unwrap();
    assert!(!del.status.success());
}

#[tokio::test]
async fn task_credential_external_project_and_bot_sessions_loopback_cli_scope_guards_and_cleanup() {
    let fixture = AgyFixture::new();
    init_git_repo(&fixture.cwd);
    let plain_proj = fixture.root.path().join("plain-open");
    let other_proj = fixture.root.path().join("other-unopened");
    std::fs::create_dir_all(&plain_proj).unwrap();
    init_git_repo(&other_proj);
    #[cfg(unix)]
    tighten_fixture_profile_permissions(&fixture.home);

    fixture.write_scenario(&json!({
        "cliVersion": "1.5.14",
        "sessionId": "agy-task-sess",
        "useGlobalTurnCounter": true,
        "turns": []
    }));

    let stale_cred = fixture.root.path().join("stale-parent-cred.json");
    let stale_chui = fixture.root.path().join("stale-parent-chui");
    let stale_cred_str = stale_cred.display().to_string();
    let stale_chui_str = stale_chui.display().to_string();

    let mut client = fixture.client_with(
        &[
            ("TIECHUI_TASK_CREDENTIAL", stale_cred_str.as_str()),
            ("TIECHUI_TASK_CHUI", stale_chui_str.as_str()),
            ("CHUI_BOT_SESSION_FILE", "/stale/parent-bot.json"),
        ],
        true,
    );

    let _runtimes = client.ok("runtimes/list", json!({})).await;
    let probe_spawns: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|entry| {
            entry["kind"] == "spawn"
                && entry["argv"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .is_some_and(|arg| arg == "--version" || arg == "models")
        })
        .collect();
    assert!(!probe_spawns.is_empty(), "expected agy probe spawns");
    for spawn in &probe_spawns {
        assert!(
            spawn["env"]["TIECHUI_TASK_CREDENTIAL"].is_null(),
            "nested probe subprocess must strip inherited TIECHUI_TASK_CREDENTIAL: {spawn}"
        );
        assert!(
            spawn["env"]["TIECHUI_TASK_CHUI"].is_null(),
            "nested probe subprocess must strip inherited TIECHUI_TASK_CHUI: {spawn}"
        );
        assert!(
            spawn["env"]["CHUI_BOT_SESSION_FILE"].is_null(),
            "nested probe subprocess must strip inherited CHUI_BOT_SESSION_FILE: {spawn}"
        );
    }

    let _ = client
        .ok(
            "bots/sync_projects",
            json!({
                "projects": [
                    { "id": "p-main", "name": "WorkRepo", "path": fixture.cwd },
                    { "id": "p-plain", "name": "PlainOpen", "path": plain_proj }
                ]
            }),
        )
        .await;

    let wt: WorktreeEntry = serde_json::from_value(
        client
            .ok("worktree/create", json!({ "root": fixture.cwd }))
            .await,
    )
    .unwrap();
    let proj_snap: Snapshot = serde_json::from_value(
        client
            .ok("session/open", json!({ "cwd": wt.path, "runtime": "agy" }))
            .await,
    )
    .unwrap();
    let proj_thread = proj_snap.thread_id.0.clone();
    let proj_cred_path: PathBuf = fixture
        .home
        .join("run")
        .join(format!("task-session-{proj_thread}.json"));
    assert!(proj_cred_path.is_file());
    #[cfg(unix)]
    assert_mode(&proj_cred_path, 0o600);

    let proj_cred_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&proj_cred_path).unwrap()).unwrap();
    let proj_endpoint = proj_cred_json["endpoint"].as_str().unwrap().to_owned();
    let proj_token = proj_cred_json["token"].as_str().unwrap().to_owned();
    assert!(proj_token.len() >= 32);

    let acp_spawns: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| {
            e["kind"] == "spawn"
                && e["argv"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    == Some("acp")
        })
        .collect();
    assert_eq!(acp_spawns.len(), 1);
    let proj_spawn = &acp_spawns[0];
    assert_eq!(
        proj_spawn["env"]["TIECHUI_TASK_CREDENTIAL"].as_str(),
        Some(proj_cred_path.display().to_string().as_str())
    );
    let injected_chui = proj_spawn["env"]["TIECHUI_TASK_CHUI"].as_str().unwrap();
    assert_ne!(injected_chui, stale_chui_str);
    assert!(
        Path::new(injected_chui).is_absolute() && Path::new(injected_chui).is_file(),
        "TIECHUI_TASK_CHUI must be an absolute executable path: {injected_chui}"
    );
    assert!(proj_spawn["env"]["CHUI_BOT_SESSION_FILE"].is_null());
    assert!(
        !proj_spawn["env"].to_string().contains(&proj_token),
        "secret token must never appear in child environment"
    );

    client.notifications.clear();
    let add_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &[
            "add",
            "--title",
            "外部 Runtime 创建的任务",
            "--description",
            "通过 chui task 回环创建",
            "--priority",
            "high",
            "--label",
            "external",
            "--step",
            "核验回环广播",
            "--json",
        ],
    )
    .await;
    assert!(
        add_out.status.success(),
        "chui task add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let created: ProjectTask = serde_json::from_slice(&add_out.stdout).unwrap();
    let canonical_repo = canonical_display(&fixture.cwd);
    assert_eq!(created.number, 1);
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
    assert_eq!(created.priority, ProjectTaskPriority::High);
    assert_eq!(
        created.created_by,
        ProjectTaskCreator::Agent {
            session_id: proj_snap.thread_id.clone(),
            runtime: "agy".into(),
            bot_id: None,
        }
    );
    assert_eq!(created.linked_sessions.len(), 1);
    assert_eq!(created.linked_sessions[0].session_id, proj_snap.thread_id);
    assert_eq!(
        created.linked_sessions[0].worktree_path.as_deref(),
        Some(wt.path.as_str())
    );
    assert_eq!(
        created.linked_sessions[0].branch.as_deref(),
        Some(wt.branch.as_str())
    );

    let changed_msg = client.until_notification("tasks/changed").await;
    let changed: ProjectTasksChanged =
        serde_json::from_value(changed_msg["params"].clone()).unwrap();
    assert_eq!(
        changed.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );
    assert_eq!(
        changed.scope,
        TaskScope::Project {
            project_path: canonical_repo.clone()
        }
    );
    assert_eq!(changed.tasks.len(), 1);
    assert_eq!(changed.tasks[0].id, created.id);

    let upd_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &["update", "1", "--status", "in_progress", "--json"],
    )
    .await;
    assert!(
        upd_out.status.success(),
        "chui task update failed: {}",
        String::from_utf8_lossy(&upd_out.stderr)
    );
    let updated: ProjectTask = serde_json::from_slice(&upd_out.stdout).unwrap();
    assert_eq!(updated.status, ProjectTaskStatus::InProgress);
    let changed_msg_2 = client.until_notification("tasks/changed").await;
    let changed_2: ProjectTasksChanged =
        serde_json::from_value(changed_msg_2["params"].clone()).unwrap();
    assert_eq!(changed_2.tasks[0].status, ProjectTaskStatus::InProgress);

    let list_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &["list", "--json"],
    )
    .await;
    assert!(list_out.status.success());
    let listed: Vec<ProjectTask> = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(listed.len(), 1);

    let show_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &["show", "#1", "--json"],
    )
    .await;
    assert!(show_out.status.success());
    let shown: ProjectTask = serde_json::from_slice(&show_out.stdout).unwrap();
    assert_eq!(shown.id, created.id);

    let other_str = other_proj.display().to_string();
    let cross_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &["add", "--project", &other_str, "--title", "跨项目越权"],
    )
    .await;
    assert_eq!(cross_out.status.code(), Some(2));
    let cross_stderr = String::from_utf8_lossy(&cross_out.stderr);
    assert!(
        cross_stderr.contains("project scope violation"),
        "unexpected cross-project error: {cross_stderr}"
    );

    let proj_bot_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &["add", "--bot", "--title", "项目会话越权 Bot"],
    )
    .await;
    assert_eq!(proj_bot_out.status.code(), Some(2));
    let proj_grp_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &proj_cred_path,
        &["add", "--group", "--title", "项目会话越权群聊"],
    )
    .await;
    assert_eq!(proj_grp_out.status.code(), Some(2));

    let delete_resp = send_raw_task_loopback(
        &proj_endpoint,
        json!({
            "token": proj_token,
            "method": "tasks/delete",
            "params": {
                "project_path": canonical_repo,
                "task_id": created.id
            }
        }),
    )
    .await;
    assert_eq!(delete_resp["ok"], false);
    assert!(
        delete_resp["error"]
            .as_str()
            .unwrap_or("")
            .contains("tasks/delete"),
        "expected tasks/delete rejection, got {delete_resp}"
    );

    let reorder_resp = send_raw_task_loopback(
        &proj_endpoint,
        json!({
            "token": proj_token,
            "method": "tasks/reorder",
            "params": {
                "project_path": canonical_repo,
                "status": "done",
                "task_ids": [created.id]
            }
        }),
    )
    .await;
    assert_eq!(reorder_resp["ok"], false);

    run_doctor_ok(fixture.root.path(), &fixture.home);

    client
        .ok("session/close", json!({ "thread_id": &proj_thread }))
        .await;
    assert!(
        !proj_cred_path.exists(),
        "task credential file must be deleted on session/close"
    );
    let after_close_resp = send_raw_task_loopback(
        &proj_endpoint,
        json!({
            "token": proj_token,
            "method": "tasks/list",
            "params": {}
        }),
    )
    .await;
    assert_eq!(after_close_resp["ok"], false);

    let bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({ "name": "External Bot", "runtime": "agy" }),
            )
            .await,
    )
    .unwrap();
    let bot_agents = std::fs::read_to_string(bot.path.join("AGENTS.md")).unwrap();
    assert!(
        bot_agents.contains("\"$TIECHUI_TASK_CHUI\" task add"),
        "Bot AGENTS.md missing task CLI docs:\n{bot_agents}"
    );

    let bot_snap: Snapshot = serde_json::from_value(
        client
            .ok("session/open", json!({ "cwd": bot.path, "runtime": "agy" }))
            .await,
    )
    .unwrap();
    let bot_thread = bot_snap.thread_id.0.clone();
    let bot_cred_path = fixture
        .home
        .join("run")
        .join(format!("bot-session-{bot_thread}.json"));
    let bot_task_cred_path = fixture
        .home
        .join("run")
        .join(format!("task-session-{bot_thread}.json"));
    assert!(bot_cred_path.is_file());
    assert!(bot_task_cred_path.is_file());
    #[cfg(unix)]
    {
        assert_mode(&bot_cred_path, 0o600);
        assert_mode(&bot_task_cred_path, 0o600);
    }

    let acp_spawns_after: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| {
            e["kind"] == "spawn"
                && e["argv"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    == Some("acp")
        })
        .collect();
    assert_eq!(acp_spawns_after.len(), 2);
    let bot_spawn = &acp_spawns_after[1];
    assert_eq!(
        bot_spawn["env"]["CHUI_BOT_SESSION_FILE"].as_str(),
        Some(bot_cred_path.display().to_string().as_str()),
        "Bot external session must receive bot credential via composed env_hook"
    );
    assert_eq!(
        bot_spawn["env"]["TIECHUI_TASK_CREDENTIAL"].as_str(),
        Some(bot_task_cred_path.display().to_string().as_str()),
        "Bot external session must simultaneously receive task credential via composed env_hook"
    );
    assert!(
        bot_spawn["env"]["TIECHUI_TASK_CHUI"]
            .as_str()
            .is_some_and(|p| Path::new(p).is_absolute() && Path::new(p).is_file())
    );

    client.notifications.clear();
    let bot_add_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &bot_task_cred_path,
        &[
            "add",
            "--project",
            &canonical_repo,
            "--title",
            "外部 Bot 为已打开项目建任务",
            "--json",
        ],
    )
    .await;
    assert!(
        bot_add_out.status.success(),
        "Bot chui task add failed: {}",
        String::from_utf8_lossy(&bot_add_out.stderr)
    );
    let bot_created: ProjectTask = serde_json::from_slice(&bot_add_out.stdout).unwrap();
    assert_eq!(bot_created.number, 2);
    assert_eq!(
        bot_created.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );
    assert!(bot_created.linked_sessions.is_empty());
    assert_eq!(
        bot_created.created_by,
        ProjectTaskCreator::Agent {
            session_id: bot_snap.thread_id.clone(),
            runtime: "agy".into(),
            bot_id: Some(bot.id.clone()),
        }
    );
    let _ = client.until_notification("tasks/changed").await;

    // Single Bot omitting --project creates a Bot-scoped task and auto-links the session
    let bot_own_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &bot_task_cred_path,
        &["add", "--title", "外部 Bot 个人任务", "--json"],
    )
    .await;
    assert!(
        bot_own_out.status.success(),
        "Bot default chui task add failed: {}",
        String::from_utf8_lossy(&bot_own_out.stderr)
    );
    let bot_own: ProjectTask = serde_json::from_slice(&bot_own_out.stdout).unwrap();
    assert_eq!(
        bot_own.scope,
        TaskScope::Bot {
            bot_id: bot.id.clone()
        }
    );
    assert_eq!(bot_own.project_path, None);
    assert_eq!(bot_own.linked_sessions.len(), 1);
    assert_eq!(bot_own.linked_sessions[0].session_id, bot_snap.thread_id);
    let _ = client.until_notification("tasks/changed").await;

    let plain_str = plain_proj.display().to_string();
    let bot_plain_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &bot_task_cred_path,
        &[
            "add",
            "--project",
            &plain_str,
            "--title",
            "外部 Bot 非 Git 项目任务",
            "--json",
        ],
    )
    .await;
    assert!(
        bot_plain_out.status.success(),
        "Bot chui task add on non-Git open project failed: {}",
        String::from_utf8_lossy(&bot_plain_out.stderr)
    );
    let _ = client.until_notification("tasks/changed").await;

    let bot_reject_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &bot_task_cred_path,
        &["add", "--project", &other_str, "--title", "未打开项目"],
    )
    .await;
    assert_eq!(bot_reject_out.status.code(), Some(2));

    client
        .ok("session/close", json!({ "thread_id": &bot_thread }))
        .await;
    assert!(!bot_cred_path.exists());
    assert!(!bot_task_cred_path.exists());

    // External Bot Group member CLI task creation (group default, --project with group_origin, --bot)
    let peer_bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({ "name": "Peer Bot", "runtime": "agy" }),
            )
            .await,
    )
    .unwrap();
    let group: BotGroupRecord = serde_json::from_value(
        client
            .ok(
                "bots/groups/create",
                json!({ "name": "外部群聊", "resident_seat_ids": [bot.id, peer_bot.id] }),
            )
            .await,
    )
    .unwrap();
    let member = &group.members[0];
    let member_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "path": member.session_path, "runtime": "agy" }),
            )
            .await,
    )
    .unwrap();
    let member_task_cred = fixture
        .home
        .join("run")
        .join(format!("task-session-{}.json", member_snap.thread_id.0));
    assert!(member_task_cred.is_file());

    let grp_default_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &member_task_cred,
        &["add", "--title", "外部群成员默认群任务", "--json"],
    )
    .await;
    assert!(
        grp_default_out.status.success(),
        "{}",
        String::from_utf8_lossy(&grp_default_out.stderr)
    );
    let grp_task: ProjectTask = serde_json::from_slice(&grp_default_out.stdout).unwrap();
    assert_eq!(
        grp_task.scope,
        TaskScope::BotGroup {
            group_id: group.id.clone()
        }
    );
    assert_eq!(
        grp_task.group_origin,
        Some(TaskGroupOrigin {
            group_id: group.id.clone(),
            thread_id: None,
        })
    );
    assert_eq!(
        grp_task.created_by,
        ProjectTaskCreator::Agent {
            session_id: member_snap.thread_id.clone(),
            runtime: "agy".into(),
            bot_id: Some(bot.id.clone()),
        }
    );
    let _ = client.until_notification("tasks/changed").await;

    let grp_proj_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &member_task_cred,
        &[
            "add",
            "--project",
            &canonical_repo,
            "--title",
            "外部群成员建项目任务",
            "--json",
        ],
    )
    .await;
    assert!(
        grp_proj_out.status.success(),
        "{}",
        String::from_utf8_lossy(&grp_proj_out.stderr)
    );
    let grp_proj_task: ProjectTask = serde_json::from_slice(&grp_proj_out.stdout).unwrap();
    assert_eq!(
        grp_proj_task.project_path.as_deref(),
        Some(canonical_repo.as_str())
    );
    assert_eq!(
        grp_proj_task.group_origin,
        Some(TaskGroupOrigin {
            group_id: group.id.clone(),
            thread_id: None,
        })
    );
    let _ = client.until_notification("tasks/changed").await;

    let grp_bot_out = run_task_cli(
        fixture.root.path(),
        &fixture.home,
        &member_task_cred,
        &["add", "--bot", "--title", "外部群成员建个人任务", "--json"],
    )
    .await;
    assert!(
        grp_bot_out.status.success(),
        "{}",
        String::from_utf8_lossy(&grp_bot_out.stderr)
    );
    let grp_bot_task: ProjectTask = serde_json::from_slice(&grp_bot_out.stdout).unwrap();
    assert_eq!(
        grp_bot_task.scope,
        TaskScope::Bot {
            bot_id: bot.id.clone()
        }
    );
    assert_eq!(grp_bot_task.group_origin, None);
    let _ = client.until_notification("tasks/changed").await;

    client
        .ok(
            "session/close",
            json!({ "thread_id": member_snap.thread_id }),
        )
        .await;
    assert!(!member_task_cred.exists());

    assert!(!fixture.cwd.join("AGENTS.md").exists());
    assert!(!fixture.cwd.join("CLAUDE.md").exists());
    run_doctor_ok(fixture.root.path(), &fixture.home);

    let _ = client.finish().await;
}
