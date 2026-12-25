use super::*;

use tiechui_protocol::{
    CLAUDE_PROJECT_SETTINGS_EVENT, ClaudeProjectSettingItem, ClaudeProjectSettingKind,
    ClaudeProjectSettingsDecision, ClaudeProjectSettingsEvent,
};

const ADDITIONAL_DIRS_ENV: &str = "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=1";

fn write_project_hooks_and_mcp(dir: &Path) {
    let claude_dir = dir.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        claude_dir.join("settings.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo project-hook"}]}]}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".mcp.json"),
        r#"{"mcpServers":{"proj":{"command":"proj-mcp","args":["--serve"]}}}"#,
    )
    .unwrap();
}

fn project_settings_event(snap: &Snapshot) -> Option<Value> {
    snap.events.iter().rev().find_map(|ev| match &ev.event {
        EventKind::Extension { name, data } if name == CLAUDE_PROJECT_SETTINGS_EVENT => {
            Some(data.clone())
        }
        _ => None,
    })
}

fn env_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn assert_held_launch(argv: &[String], env_log: &Path, cwd: &Path) {
    assert_eq!(
        arg_after(argv, "--setting-sources"),
        Some("user"),
        "{argv:?}"
    );
    let expected_add_dir = format!("--add-dir={}", cwd.display());
    assert!(
        argv.iter().any(|arg| arg == &expected_add_dir),
        "expected {expected_add_dir} in {argv:?}"
    );
    let env = env_lines(env_log);
    assert!(
        env.iter().any(|line| line == ADDITIONAL_DIRS_ENV),
        "expected {ADDITIONAL_DIRS_ENV} in env"
    );
}

fn assert_unheld_launch(argv: &[String], env_log: &Path) {
    assert_eq!(arg_after(argv, "--setting-sources"), None, "{argv:?}");
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--add-dir=")),
        "unexpected --add-dir= in {argv:?}"
    );
    let env = env_lines(env_log);
    assert!(
        !env.iter()
            .any(|line| line.starts_with("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=")),
        "unexpected CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD in env"
    );
}

fn expected_items() -> Vec<ClaudeProjectSettingItem> {
    vec![
        ClaudeProjectSettingItem {
            source: ".claude/settings.json".into(),
            kind: ClaudeProjectSettingKind::Hook,
            label: Some("SessionStart".into()),
            command: "echo project-hook".into(),
        },
        ClaudeProjectSettingItem {
            source: ".mcp.json".into(),
            kind: ClaudeProjectSettingKind::McpServer,
            label: Some("proj".into()),
            command: "proj-mcp --serve".into(),
        },
    ]
}

#[tokio::test]
async fn new_open_yolo_reopen_and_reload_follow_project_trust() {
    let fixture = Fixture::new();
    write_project_hooks_and_mcp(&fixture.cwd);
    fixture.script(handshake());
    let env_log = fixture.path("env.log");
    let mut client = fixture.client_with(&[(FAKE_CLAUDE_ENV_LOG, env_log.to_str().unwrap())]);

    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "claude", "mode": "yolo" }),
            )
            .await,
    );
    let session_id = saved_claude_session_id(&opened.path);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(
        arg_after(&launches[0], "--permission-mode"),
        Some("bypassPermissions")
    );
    assert_held_launch(&launches[0], &env_log, &fixture.cwd);
    let held: ClaudeProjectSettingsEvent = serde_json::from_value(
        project_settings_event(&opened).expect("missing project settings event on open"),
    )
    .unwrap();
    assert_eq!(held.decision, ClaudeProjectSettingsDecision::Undecided);
    assert_eq!(held.items, expected_items());

    client
        .ok("trust", json!({ "cwd": fixture.cwd, "allow": false }))
        .await;
    client
        .ok("session/close", json!({ "thread_id": opened.thread_id }))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({ "path": opened.path }))
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(
        arg_after(&launches[1], "--resume"),
        Some(session_id.as_str())
    );
    assert_held_launch(&launches[1], &env_log, &fixture.cwd);
    let denied: ClaudeProjectSettingsEvent = serde_json::from_value(
        project_settings_event(&reopened).expect("missing project settings event on reopen"),
    )
    .unwrap();
    assert_eq!(denied.decision, ClaudeProjectSettingsDecision::Denied);
    assert_eq!(denied.items, expected_items());

    client.events.clear();
    client
        .ok("trust", json!({ "cwd": fixture.cwd, "allow": true }))
        .await;
    let reloaded = snapshot(
        client
            .ok("session/reload", json!({ "thread_id": reopened.thread_id }))
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 3);
    assert_eq!(
        arg_after(&launches[2], "--resume"),
        Some(session_id.as_str())
    );
    assert_unheld_launch(&launches[2], &env_log);
    assert_eq!(project_settings_event(&reloaded), Some(Value::Null));
    let reload_epoch = reloaded.events[0].epoch;
    assert!(
        client.events.iter().any(|ev| {
            ev.event.epoch == reload_epoch
                && matches!(
                    &ev.event.event,
                    EventKind::Extension { name, data }
                        if name == CLAUDE_PROJECT_SETTINGS_EVENT && data.is_null()
                )
        }),
        "expected broadcast null event on reload: {:?}",
        client.events
    );

    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn controls_trusted_project_and_untrusted_without_settings_launch_unheld() {
    let fixture = Fixture::new();
    let trusted_dir = fixture.path("trusted-repo");
    let clean_dir = fixture.path("clean-repo");
    std::fs::create_dir_all(&trusted_dir).unwrap();
    std::fs::create_dir_all(clean_dir.join(".claude")).unwrap();
    write_project_hooks_and_mcp(&trusted_dir);
    std::fs::write(
        clean_dir.join(".claude/settings.json"),
        r#"{"permissions":{"allow":["Bash(git status)"]}}"#,
    )
    .unwrap();
    fixture.script(handshake());
    let env_log = fixture.path("env.log");
    let mut client = fixture.client_with(&[(FAKE_CLAUDE_ENV_LOG, env_log.to_str().unwrap())]);

    client
        .ok("trust", json!({ "cwd": trusted_dir, "allow": true }))
        .await;
    let trusted_snap = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": trusted_dir, "runtime": "claude" }),
            )
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 1);
    assert_unheld_launch(&launches[0], &env_log);
    assert_eq!(project_settings_event(&trusted_snap), Some(Value::Null));

    let clean_snap = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": clean_dir, "runtime": "claude" }),
            )
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert_unheld_launch(&launches[1], &env_log);
    assert_eq!(project_settings_event(&clean_snap), Some(Value::Null));

    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn fork_holds_untrusted_project_settings() {
    let fixture = Fixture::new();
    write_project_hooks_and_mcp(&fixture.cwd);
    let mut launch0 = handshake();
    launch0.extend(native_turn("ALPHA", "45d597b0-a169-47d8-a69c-18377b285301"));
    fixture.script_for_launch(0, launch0);
    fixture.script_for_launch(1, handshake());
    let env_log = fixture.path("env.log");
    let mut client = fixture.client_with(&[(FAKE_CLAUDE_ENV_LOG, env_log.to_str().unwrap())]);

    let source = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "claude" }),
            )
            .await,
    );
    let first_item = send_turn(&mut client, &source, "ALPHA").await;
    let forked = snapshot(
        client
            .ok(
                "session/fork",
                json!({ "thread_id": source.thread_id, "item_id": first_item }),
            )
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert!(launches[1].iter().any(|arg| arg == "--fork-session"));
    assert_held_launch(&launches[1], &env_log, &fixture.cwd);
    let held: ClaudeProjectSettingsEvent = serde_json::from_value(
        project_settings_event(&forked).expect("missing project settings event on fork"),
    )
    .unwrap();
    assert_eq!(held.decision, ClaudeProjectSettingsDecision::Undecided);
    assert_eq!(held.items, expected_items());

    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn managed_worktree_inherits_project_root_trust() {
    let fixture = Fixture::new();
    let repo = fixture.path("wt-repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_git_repo_with_file(&repo, "README.md", "hello\n");
    write_project_hooks_and_mcp(&repo);
    runtime_e2e::git(&repo, &["add", ".claude/settings.json", ".mcp.json"]);
    runtime_e2e::git(
        &repo,
        &["commit", "-q", "-m", "add project claude settings"],
    );
    fixture.script(handshake());
    let env_log = fixture.path("env.log");
    let mut client = fixture.client_with(&[(FAKE_CLAUDE_ENV_LOG, env_log.to_str().unwrap())]);

    let wt = client.ok("worktree/create", json!({ "root": repo })).await;
    let wt_path = std::path::PathBuf::from(wt["path"].as_str().unwrap());

    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": wt_path, "runtime": "claude", "mode": "yolo" }),
            )
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(
        arg_after(&launches[0], "--permission-mode"),
        Some("bypassPermissions")
    );
    assert_held_launch(&launches[0], &env_log, &wt_path);
    let held: ClaudeProjectSettingsEvent = serde_json::from_value(
        project_settings_event(&opened).expect("missing project settings event in worktree"),
    )
    .unwrap();
    assert_eq!(held.decision, ClaudeProjectSettingsDecision::Undecided);
    assert_eq!(held.items, expected_items());

    client
        .ok("trust", json!({ "cwd": repo, "allow": true }))
        .await;
    let reloaded = snapshot(
        client
            .ok("session/reload", json!({ "thread_id": opened.thread_id }))
            .await,
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert_unheld_launch(&launches[1], &env_log);
    assert_eq!(project_settings_event(&reloaded), Some(Value::Null));

    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_home_holds_untrusted_project_settings_and_reloads_after_trust() {
    let fixture = Fixture::new();
    let real_home = fixture.path("home").canonicalize().unwrap();
    let link_home = fixture.path("link-home");
    std::os::unix::fs::symlink(&real_home, &link_home).unwrap();
    write_project_hooks_and_mcp(&fixture.cwd);
    fixture.script(handshake());
    let env_log = fixture.path("env.log");
    let mut client = fixture.client_with(&[
        ("TIECHUI_HOME", link_home.to_str().unwrap()),
        (FAKE_CLAUDE_ENV_LOG, env_log.to_str().unwrap()),
    ]);

    let opened = open(&mut client, &fixture, None).await;
    let launches = fixture.launches();
    assert_eq!(launches.len(), 1);
    assert_held_launch(&launches[0], &env_log, &fixture.cwd);
    let event = project_settings_event(&opened).expect("missing project settings event");
    let held: ClaudeProjectSettingsEvent = serde_json::from_value(event).unwrap();
    assert_eq!(held.decision, ClaudeProjectSettingsDecision::Undecided);
    assert_eq!(held.items, expected_items());

    let trust = json!({ "cwd": fixture.cwd, "allow": true });
    assert_eq!(client.ok("trust", trust).await["allowed"], true);
    let reload = json!({ "thread_id": opened.thread_id });
    let reloaded = snapshot(client.ok("session/reload", reload).await);
    assert_eq!(project_settings_event(&reloaded), Some(Value::Null));
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert_unheld_launch(&launches[1], &env_log);
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}
