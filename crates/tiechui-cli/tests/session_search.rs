#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
mod agy_support;

use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

use agy_support::Client;
use serde_json::{Value, json};
use tiechui_model::{Content, Message, ModelId, Role, StopReason, ToolCall, ToolResult};
use tiechui_protocol::app::BotRecord;
use tiechui_protocol::workspace::WorktreeEntry;
use tiechui_protocol::{SessionSearchHit, SessionSearchResult, SessionSearchRole};
use tiechui_session::{EntryKind, ModelRef, SessionStore};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

fn spawn_app_server(root: &Path, home: &Path, cwd: &Path) -> Client {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chui"));
    cmd.env("HOME", root)
        .env("USERPROFILE", root)
        .env("TIECHUI_HOME", home)
        .env_remove("CHUI_BOT_SESSION_FILE")
        .current_dir(cwd)
        .arg("app-server");
    Client::spawn(cmd)
}

fn model_ref() -> ModelRef {
    ModelRef {
        provider: "fixture".into(),
        model: ModelId("model".into()),
    }
}

fn user_entry(text: &str) -> EntryKind {
    EntryKind::Message {
        message: Message {
            role: Role::User,
            content: vec![Content::Text {
                text: text.into(),
                opaque: None,
            }],
            opaque: None,
        },
        usage: None,
        model: None,
        stop_reason: None,
        reasoning: None,
        details: None,
    }
}

fn assistant_entry(content: Vec<Content>) -> EntryKind {
    EntryKind::Message {
        message: Message {
            role: Role::Assistant,
            content,
            opaque: None,
        },
        usage: None,
        model: Some(model_ref()),
        stop_reason: Some(StopReason::EndTurn),
        reasoning: None,
        details: None,
    }
}

fn assistant_text(text: &str) -> EntryKind {
    assistant_entry(vec![Content::Text {
        text: text.into(),
        opaque: None,
    }])
}

async fn search(
    client: &mut Client,
    query: &str,
    cwds: &[&Path],
    limit: u32,
    request_id: Option<&str>,
) -> SessionSearchResult {
    let cwds: Vec<String> = cwds
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let mut params = json!({ "query": query, "cwds": cwds, "limit": limit });
    if let Some(id) = request_id {
        params["request_id"] = json!(id);
    }
    serde_json::from_value(client.ok("session/search", params).await).unwrap()
}

fn slice_utf16(s: &str, start: u32, end: u32) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16(&units[start as usize..end as usize]).unwrap()
}

fn matched_substrings(hit: &SessionSearchHit) -> Vec<String> {
    hit.ranges
        .iter()
        .map(|&(start, end)| slice_utf16(&hit.snippet, start, end))
        .collect()
}

fn init_git_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
    ] {
        assert!(
            StdCommand::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
        assert!(
            StdCommand::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test]
async fn session_search_match() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let cancel = CancellationToken::new();

    let mut s1 = SessionStore::create(&home, &proj, &cancel).unwrap();
    s1.append(user_entry("排查登录按钮主题颜色问题 first_only"), &cancel)
        .unwrap();
    s1.append(
        assistant_text("Updated ButtonColor and say \"quoted\" second_only"),
        &cancel,
    )
    .unwrap();
    s1.append(
        assistant_text("再次确认主题样式与 buttoncolor 修复完成"),
        &cancel,
    )
    .unwrap();
    let s1_id = s1.header().id.clone();

    std::thread::sleep(Duration::from_millis(20));
    let mut s2 = SessionStore::create(&home, &proj, &cancel).unwrap();
    s2.append(user_entry("shared_limit_token session two"), &cancel)
        .unwrap();
    let s2_id = s2.header().id.clone();

    std::thread::sleep(Duration::from_millis(20));
    let mut s3 = SessionStore::create(&home, &proj, &cancel).unwrap();
    s3.append(user_entry("shared_limit_token session three"), &cancel)
        .unwrap();
    let s3_id = s3.header().id.clone();

    std::thread::sleep(Duration::from_millis(20));
    let mut s4 = SessionStore::create(&home, &proj, &cancel).unwrap();
    s4.append(user_entry("shared_limit_token session four"), &cancel)
        .unwrap();
    let s4_id = s4.header().id.clone();

    let mut client = spawn_app_server(dir.path(), &home, &proj);
    client
        .ok("initialize", json!({ "protocol_version": 1 }))
        .await;

    let empty = search(&mut client, "   \t  ", &[&proj], 10, None).await;
    assert!(empty.hits.is_empty() && !empty.more);

    struct MatchExpect {
        role: SessionSearchRole,
        count: u32,
        substrings: &'static [&'static str],
    }

    let cases = [
        (
            "主题",
            Some(MatchExpect {
                role: SessionSearchRole::Assistant,
                count: 2,
                substrings: &["主题"],
            }),
        ),
        (
            "buttoncolor",
            Some(MatchExpect {
                role: SessionSearchRole::Assistant,
                count: 2,
                substrings: &["buttoncolor"],
            }),
        ),
        (
            "主题 BUTTONCOLOR",
            Some(MatchExpect {
                role: SessionSearchRole::Assistant,
                count: 1,
                substrings: &["主题", "buttoncolor"],
            }),
        ),
        (
            "\"quoted\"",
            Some(MatchExpect {
                role: SessionSearchRole::Assistant,
                count: 1,
                substrings: &["\"quoted\""],
            }),
        ),
        ("first_only second_only", None),
    ];
    for (query, expected) in cases {
        let res = search(&mut client, query, &[&proj], 10, None).await;
        match expected {
            None => assert!(res.hits.is_empty(), "query {query:?} must not match"),
            Some(expect) => {
                assert_eq!(res.hits.len(), 1, "query {query:?}: {:?}", res.hits);
                let hit = &res.hits[0];
                assert_eq!(hit.thread_id.0, s1_id);
                assert_eq!(hit.role, expect.role);
                assert_eq!(hit.count, expect.count);
                let want: Vec<String> = expect.substrings.iter().map(|s| (*s).to_owned()).collect();
                assert_eq!(matched_substrings(hit), want, "query {query:?}");
            }
        }
    }

    let limited = search(&mut client, "shared_limit_token", &[&proj], 2, None).await;
    assert!(limited.more);
    assert_eq!(
        limited
            .hits
            .iter()
            .map(|h| h.thread_id.0.as_str())
            .collect::<Vec<_>>(),
        vec![s4_id.as_str(), s3_id.as_str()]
    );

    let all = search(&mut client, "shared_limit_token", &[&proj], 3, None).await;
    assert!(!all.more);
    assert_eq!(
        all.hits
            .iter()
            .map(|h| h.thread_id.0.as_str())
            .collect::<Vec<_>>(),
        vec![s4_id.as_str(), s3_id.as_str(), s2_id.as_str()]
    );

    let cancel_reply = client
        .ok(
            "session/cancel_search",
            json!({ "request_id": "req-cancel-1" }),
        )
        .await;
    assert_eq!(cancel_reply, Value::Null);
    let err = client
        .call(
            "session/search",
            json!({
                "query": "主题",
                "cwds": [proj],
                "limit": 10,
                "request_id": "req-cancel-1"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err["code"], -32800, "{err}");

    let after = search(&mut client, "主题", &[&proj], 10, Some("req-ok-2")).await;
    assert_eq!(after.hits.len(), 1);
    client.finish().await;
}

#[tokio::test]
async fn session_search_scope() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    let missing = dir.path().join("does-not-exist");
    std::fs::create_dir_all(&home).unwrap();
    init_git_repo(&repo);
    let cancel = CancellationToken::new();

    let mut scope_store = SessionStore::create(&home, &repo, &cancel).unwrap();
    let keep_entry = scope_store
        .append(user_entry("keep_root_anchor"), &cancel)
        .unwrap()
        .id
        .clone();
    scope_store
        .append(user_entry("rewound_branch_secret"), &cancel)
        .unwrap();
    scope_store.branch_to(&keep_entry).unwrap();
    scope_store
        .append(
            user_entry(
                "<pasted-text label=\"粘贴文本 #1\">\npaste_attachment_secret\n</pasted-text>\n\nvisible_after_paste",
            ),
            &cancel,
        )
        .unwrap();
    scope_store
        .append(
            user_entry("<pasted-text label=\"粘贴文本 #2\">\npaste_only_secret\n</pasted-text>"),
            &cancel,
        )
        .unwrap();
    scope_store
        .append(
            assistant_entry(vec![
                Content::Thinking {
                    text: "thinking_only_secret".into(),
                    redacted: false,
                    opaque: None,
                },
                Content::ToolCall(ToolCall {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "tool_arg_secret.rs" }),
                    opaque: None,
                }),
                Content::Text {
                    text: "assistant_visible_reply".into(),
                    opaque: None,
                },
            ]),
            &cancel,
        )
        .unwrap();
    scope_store
        .append(
            EntryKind::Message {
                message: Message {
                    role: Role::Tool,
                    content: vec![Content::ToolResult(ToolResult {
                        call_id: "call-1".into(),
                        content: vec![Content::Text {
                            text: "tool_output_secret".into(),
                            opaque: None,
                        }],
                        is_error: false,
                    })],
                    opaque: None,
                },
                usage: None,
                model: None,
                stop_reason: None,
                reasoning: None,
                details: None,
            },
            &cancel,
        )
        .unwrap();
    scope_store
        .append(
            EntryKind::Compaction {
                summary: "compaction_summary_secret".into(),
                tokens_before: 100,
                usage: None,
                details: json!({}),
                from_extension: false,
                first_kept_entry_id: None,
                system_message: None,
            },
            &cancel,
        )
        .unwrap();
    scope_store
        .append(
            EntryKind::CustomMessage {
                hidden: false,
                kind: "notice".into(),
                text: "custom_notice_secret".into(),
                blocks: vec![],
                details: json!({}),
            },
            &cancel,
        )
        .unwrap();

    let mut archived_store = SessionStore::create(&home, &repo, &cancel).unwrap();
    archived_store
        .append(user_entry("archived_session_needle"), &cancel)
        .unwrap();
    let archived_path = archived_store.path().to_path_buf();

    let mut trashed_store = SessionStore::create(&home, &repo, &cancel).unwrap();
    trashed_store
        .append(user_entry("trashed_session_needle"), &cancel)
        .unwrap();
    let trashed_path = trashed_store.path().to_path_buf();

    let mut client = spawn_app_server(dir.path(), &home, &repo);
    client
        .ok("initialize", json!({ "protocol_version": 1 }))
        .await;

    client
        .ok(
            "session/rename",
            json!({ "path": archived_path, "title": "已归档会话标题" }),
        )
        .await;
    client
        .ok(
            "session/archive",
            json!({ "path": archived_path, "archived": true }),
        )
        .await;
    client
        .ok("session/trash", json!({ "path": trashed_path }))
        .await;

    let wt: WorktreeEntry =
        serde_json::from_value(client.ok("worktree/create", json!({ "root": repo })).await)
            .unwrap();
    let wt_path = Path::new(&wt.path);
    let mut wt_store = SessionStore::create(&home, wt_path, &cancel).unwrap();
    wt_store
        .append(user_entry("worktree_session_needle"), &cancel)
        .unwrap();

    let bot: BotRecord = serde_json::from_value(
        client
            .ok("bots/create", json!({ "name": "搜索测试机器人" }))
            .await,
    )
    .unwrap();
    let mut bot_store = SessionStore::create(&home, &bot.path, &cancel).unwrap();
    bot_store
        .append(user_entry("bot_session_needle"), &cancel)
        .unwrap();

    for excluded in [
        "tool_output_secret",
        "tool_arg_secret",
        "thinking_only_secret",
        "paste_attachment_secret",
        "paste_only_secret",
        "rewound_branch_secret",
        "compaction_summary_secret",
        "custom_notice_secret",
        "trashed_session_needle",
    ] {
        let res = search(
            &mut client,
            excluded,
            &[&missing, &repo, &bot.path],
            10,
            None,
        )
        .await;
        assert!(
            res.hits.is_empty(),
            "excluded query {excluded:?} matched unexpectedly: {:?}",
            res.hits
        );
    }

    for included in ["visible_after_paste", "assistant_visible_reply"] {
        let res = search(&mut client, included, &[&missing, &repo], 10, None).await;
        assert_eq!(res.hits.len(), 1, "expected hit for {included:?}");
    }

    let archived = search(
        &mut client,
        "archived_session_needle",
        &[&missing, &repo],
        10,
        None,
    )
    .await;
    assert_eq!(archived.hits.len(), 1);
    assert!(archived.hits[0].archived_at.is_some());
    assert_eq!(archived.hits[0].title.as_deref(), Some("已归档会话标题"));
    assert_eq!(archived.hits[0].first_message, "archived_session_needle");

    let wt_res = search(
        &mut client,
        "worktree_session_needle",
        &[&missing, &repo],
        10,
        None,
    )
    .await;
    assert_eq!(wt_res.hits.len(), 1);
    assert_eq!(wt_res.hits[0].root, repo.to_string_lossy());
    assert_eq!(wt_res.hits[0].cwd, wt.path);

    let bot_in_repo = search(&mut client, "bot_session_needle", &[&repo], 10, None).await;
    assert!(bot_in_repo.hits.is_empty());

    let bot_res = search(
        &mut client,
        "bot_session_needle",
        &[&missing, &repo, &bot.path],
        10,
        None,
    )
    .await;
    assert_eq!(bot_res.hits.len(), 1);
    assert_eq!(bot_res.hits[0].root, bot.path.to_string_lossy());

    client.finish().await;
}

#[tokio::test]
async fn session_search_carries_message_id_into_turns_without_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let cancel = CancellationToken::new();

    let mut store = SessionStore::create(&home, &proj, &cancel).unwrap();
    let turn1_id = store
        .append(
            EntryKind::Message {
                message: Message {
                    role: Role::User,
                    content: vec![Content::Text {
                        text: "start background task".into(),
                        opaque: None,
                    }],
                    opaque: None,
                },
                usage: None,
                model: None,
                stop_reason: None,
                reasoning: None,
                details: Some(json!({ "message_id": "msg-before-derived" })),
            },
            &cancel,
        )
        .unwrap()
        .id
        .clone();
    store
        .append(assistant_text("task launched"), &cancel)
        .unwrap();
    let derived_turn_id = store
        .append(
            EntryKind::Custom {
                kind: tiechui_runtime::DERIVED_ENTRY.into(),
                data: json!({
                    "derived_from": turn1_id,
                    "reason": "subagent"
                }),
            },
            &cancel,
        )
        .unwrap()
        .id
        .clone();
    store
        .append(assistant_text("derived_turn_hit_needle"), &cancel)
        .unwrap();
    let notification_turn_id = store
        .append(
            EntryKind::CustomMessage {
                hidden: false,
                kind: "notification".into(),
                text: String::new(),
                blocks: vec![],
                details: json!({
                    "notifications": [{
                        "source": "shell",
                        "task_id": "bg-1",
                        "outcome": "completed",
                        "summary": "background build finished",
                        "timestamp": 1
                    }]
                }),
            },
            &cancel,
        )
        .unwrap()
        .id
        .clone();
    store
        .append(assistant_text("notification_turn_hit_needle"), &cancel)
        .unwrap();

    let mut client = spawn_app_server(dir.path(), &home, &proj);
    client
        .ok("initialize", json!({ "protocol_version": 1 }))
        .await;

    for (needle, expected_turn_id) in [
        ("derived_turn_hit_needle", derived_turn_id.as_str()),
        (
            "notification_turn_hit_needle",
            notification_turn_id.as_str(),
        ),
    ] {
        let res = search(&mut client, needle, &[&proj], 10, None).await;
        assert_eq!(res.hits.len(), 1, "query {needle:?}: {:?}", res.hits);
        let hit = &res.hits[0];
        assert_eq!(hit.turn_id.0, expected_turn_id, "query {needle:?}");
        assert_eq!(
            hit.message_id.as_ref().map(|id| id.0.as_str()),
            Some("msg-before-derived"),
            "query {needle:?} should inherit prior user message_id"
        );
    }

    client.finish().await;
}
