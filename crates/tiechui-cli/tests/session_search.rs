#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
mod agy_support;

use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

use agy_support::{AgyFixture, Client, snapshot};
use serde_json::{Value, json};
use tiechui_model::{Content, Message, ModelId, Role, StopReason, ToolCall, ToolResult};
use tiechui_protocol::app::{BotRecord, Snapshot};
use tiechui_protocol::workspace::WorktreeEntry;
use tiechui_protocol::{
    EventKind, InputContent, Item, KnownItem, SessionSearchHit, SessionSearchResult,
    SessionSearchRole, Turn, TurnStatus,
};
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

#[cfg(feature = "fake-runtime")]
mod locates {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const CODEX_THREAD: &str = "thr-search-codex";
    const CLAUDE_SESSION: &str = "sess-search-claude";

    struct SequenceSse(Mutex<VecDeque<String>>);

    impl wiremock::Respond for SequenceSse {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            let body = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra native SSE request");
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body)
        }
    }

    fn sse_reply(text: &str) -> String {
        format!(
            "data: {}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
        )
    }

    fn expect(frame: Value) -> Value {
        json!({ "expect": frame })
    }

    fn emit(frame: Value) -> Value {
        json!({ "emit": frame })
    }

    fn write_ndjson(path: &Path, steps: &[Value]) {
        let lines: Vec<String> = steps.iter().map(Value::to_string).collect();
        std::fs::write(path, lines.join("\n")).unwrap();
    }

    fn codex_listings() -> Vec<Value> {
        vec![
            expect(json!({"method": "model/list"})),
            emit(json!({"id": "$id", "result": {"data": [{
                "id": "gpt-fake",
                "model": "gpt-fake",
                "displayName": "GPT-FAKE",
                "description": "",
                "hidden": false,
                "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "medium"}],
                "defaultReasoningEffort": "medium",
                "isDefault": true
            }], "nextCursor": null}})),
            expect(json!({"method": "skills/list"})),
            emit(json!({"id": "$id", "result": {"data": []}})),
            expect(json!({"method": "thread/goal/get", "params": {"threadId": CODEX_THREAD}})),
            emit(json!({"id": "$id", "result": {"goal": null}})),
        ]
    }

    fn codex_thread_response() -> Value {
        json!({
            "thread": {"id": CODEX_THREAD, "turns": []},
            "model": "gpt-fake",
            "modelProvider": "openai",
            "approvalPolicy": "untrusted",
            "sandbox": {"type": "readOnly"},
            "cwd": "/x"
        })
    }

    fn codex_handshake(resume: bool) -> Vec<Value> {
        let method_name = if resume {
            "thread/resume"
        } else {
            "thread/start"
        };
        let mut steps = vec![
            expect(json!({"method": "initialize"})),
            emit(json!({"id": "$id", "result": {
                "userAgent": "fake/0.171.0 (test)",
                "codexHome": "/x",
                "platformFamily": "unix",
                "platformOs": "test"
            }})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": method_name})),
            emit(json!({"id": "$id", "result": codex_thread_response()})),
        ];
        steps.extend(codex_listings());
        steps
    }

    fn codex_turn(turn_id: &str, item_id: &str, reply: &str) -> Vec<Value> {
        let notify = |method_name: &str, params: Value| {
            emit(json!({ "method": method_name, "params": params }))
        };
        vec![
            expect(json!({"method": "turn/start", "params": {"threadId": CODEX_THREAD}})),
            emit(
                json!({"id": "$id", "result": {"turn": {"id": turn_id, "items": [], "status": "inProgress"}}}),
            ),
            notify(
                "turn/started",
                json!({"threadId": CODEX_THREAD, "turn": {"id": turn_id, "items": [], "status": "inProgress"}}),
            ),
            notify(
                "item/started",
                json!({"threadId": CODEX_THREAD, "turnId": turn_id, "item": {"type": "agentMessage", "id": item_id, "text": ""}}),
            ),
            notify(
                "item/agentMessage/delta",
                json!({"threadId": CODEX_THREAD, "turnId": turn_id, "itemId": item_id, "delta": reply}),
            ),
            notify(
                "item/completed",
                json!({"threadId": CODEX_THREAD, "turnId": turn_id, "item": {"type": "agentMessage", "id": item_id, "text": reply}}),
            ),
            notify(
                "turn/completed",
                json!({"threadId": CODEX_THREAD, "turn": {"id": turn_id, "items": [], "status": "completed"}}),
            ),
        ]
    }

    fn claude_frame(kind: &str, fields: Value) -> Value {
        let mut frame =
            json!({"type": kind, "session_id": CLAUDE_SESSION, "parent_tool_use_id": null});
        frame
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        emit(frame)
    }

    fn claude_stream(msg: &str, event: Value) -> Value {
        claude_frame(
            "stream_event",
            json!({"event": event, "api_message_id": msg}),
        )
    }

    fn claude_init() -> Vec<Value> {
        vec![
            expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
            emit(json!({"type": "control_response", "response": {
                "subtype": "success", "request_id": "$id", "response": {"commands": []}}})),
        ]
    }

    fn claude_turn(msg: &str, reply: &str) -> Vec<Value> {
        vec![
            expect(json!({"type": "user", "message": {"role": "user"}})),
            claude_frame("system", json!({"subtype": "init", "model": "claude-fake"})),
            claude_stream(
                msg,
                json!({"type": "message_start", "message": {"id": msg, "role": "assistant", "content": []}}),
            ),
            claude_stream(
                msg,
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ),
            claude_stream(
                msg,
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": reply}}),
            ),
            claude_stream(msg, json!({"type": "content_block_stop", "index": 0})),
            claude_stream(
                msg,
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                    "usage": {"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}),
            ),
            claude_stream(msg, json!({"type": "message_stop"})),
            claude_frame(
                "result",
                json!({"subtype": "success", "is_error": false, "result": reply, "terminal_reason": "completed"}),
            ),
        ]
    }

    fn turns_from_snapshot(snap: &Snapshot) -> Vec<Turn> {
        let mut turns = Vec::new();
        for ev in &snap.events {
            match &ev.event {
                EventKind::ThreadStarted { thread, .. } => turns = thread.turns.clone(),
                EventKind::TurnCompleted { turn } => {
                    if let Some(slot) = turns.iter_mut().find(|t| t.id == turn.id) {
                        *slot = turn.clone();
                    } else {
                        turns.push(turn.clone());
                    }
                }
                _ => {}
            }
        }
        turns
    }

    fn turn_contains_text(turn: &Turn, needle: &str) -> bool {
        turn.items.iter().any(|item| match item {
            Item::Known(KnownItem::AssistantMessage { text, .. }) => text.contains(needle),
            Item::Known(KnownItem::UserMessage { content, .. }) => content
                .iter()
                .any(|c| matches!(c, InputContent::Text { text } if text.contains(needle))),
            _ => false,
        })
    }

    fn turn_has_user_message_id(turn: &Turn, message_id: &str) -> bool {
        turn.items.iter().any(|item| {
            matches!(
                item,
                Item::Known(KnownItem::UserMessage {
                    message_id: Some(id),
                    ..
                }) if id.0 == message_id
            )
        })
    }

    async fn submit_and_wait(client: &mut Client, thread_id: &str, text: &str) {
        client
            .ok(
                "session/submit",
                json!({
                    "thread_id": thread_id,
                    "op": {
                        "kind": "user_input",
                        "delivery": "follow_up",
                        "content": [{ "kind": "text", "text": text }]
                    }
                }),
            )
            .await;
        let events = client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        assert!(matches!(
            &events.last().unwrap().event.event,
            EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
        ));
    }

    async fn verify_runtime_locates(
        client: &mut Client,
        cwd: &Path,
        runtime: Option<&str>,
        user_marker: &str,
        assistant_marker: &str,
    ) {
        let mut open_params = json!({ "cwd": cwd });
        if let Some(rt) = runtime {
            open_params["runtime"] = json!(rt);
        }
        let opened = snapshot(client.ok("session/open", open_params).await);
        let thread_id = opened.thread_id.0.clone();
        let path = opened.path.clone();

        submit_and_wait(client, &thread_id, "warmup turn").await;
        submit_and_wait(client, &thread_id, user_marker).await;

        let live_snap = snapshot(
            client
                .ok("session/snapshot", json!({ "thread_id": thread_id }))
                .await,
        );
        let live_turns = turns_from_snapshot(&live_snap);

        let mut hits = Vec::new();
        for (needle, expected_role) in [
            (user_marker, SessionSearchRole::User),
            (assistant_marker, SessionSearchRole::Assistant),
        ] {
            let res = search(client, needle, &[cwd], 10, None).await;
            assert_eq!(res.hits.len(), 1, "runtime={runtime:?} needle={needle}");
            let hit = res.hits.into_iter().next().unwrap();
            assert_eq!(hit.path, path);
            assert_eq!(hit.role, expected_role);
            let msg_id = hit
                .message_id
                .as_ref()
                .unwrap_or_else(|| panic!("missing message_id for runtime={runtime:?} {needle}"));
            let live_turn = live_turns
                .iter()
                .find(|t| turn_has_user_message_id(t, &msg_id.0))
                .unwrap_or_else(|| {
                    panic!(
                        "no live turn with message_id={} for runtime={runtime:?}",
                        msg_id.0
                    )
                });
            assert!(
                turn_contains_text(live_turn, needle),
                "live turn {} did not contain {needle:?} for runtime={runtime:?}",
                live_turn.id.0
            );
            hits.push((needle, hit));
        }

        client
            .ok("session/close", json!({ "thread_id": thread_id }))
            .await;

        let reopened = snapshot(client.ok("session/open", json!({ "path": path })).await);
        let reopened_turns = turns_from_snapshot(&reopened);
        for (needle, hit) in hits {
            let reopened_turn = reopened_turns
                .iter()
                .find(|t| t.id == hit.turn_id)
                .unwrap_or_else(|| {
                    panic!(
                        "no reopened turn {} for runtime={runtime:?} {needle}",
                        hit.turn_id.0
                    )
                });
            assert!(
                turn_contains_text(reopened_turn, needle),
                "reopened turn {} did not contain {needle:?} for runtime={runtime:?}",
                reopened_turn.id.0
            );
        }

        client
            .ok(
                "session/close",
                json!({ "thread_id": reopened.thread_id.0 }),
            )
            .await;
    }

    #[tokio::test]
    async fn session_search_locates() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(SequenceSse(Mutex::new(VecDeque::from([
                sse_reply("native warmup reply"),
                sse_reply("native_assistant_loc_needle"),
            ]))))
            .mount(&mock_server)
            .await;

        let fixture = AgyFixture::new();
        std::fs::write(
            fixture.home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_AGY_TEST_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
                mock_server.uri()
            ),
        )
        .unwrap();

        let codex_bin = fixture
            .bin
            .join(if cfg!(windows) { "codex.exe" } else { "codex" });
        let claude_bin = fixture.bin.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        std::fs::copy(env!("CARGO_BIN_EXE_fake-codex"), &codex_bin).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_fake-claude"), &claude_bin).unwrap();
        let _ = StdCommand::new(&codex_bin).arg("--version").output();
        let _ = StdCommand::new(&claude_bin).arg("--version").output();

        let codex_script = fixture.root.path().join("codex.ndjson");
        let codex_log = fixture.root.path().join("codex.log");
        let mut codex_launch0 = codex_handshake(false);
        codex_launch0.extend(codex_turn("cx-t1", "cx-m1", "codex warmup reply"));
        codex_launch0.extend(codex_turn("cx-t2", "cx-m2", "codex_assistant_loc_needle"));
        write_ndjson(
            &PathBuf::from(format!("{}.0", codex_script.display())),
            &codex_launch0,
        );
        write_ndjson(
            &PathBuf::from(format!("{}.1", codex_script.display())),
            &codex_handshake(true),
        );

        let claude_script = fixture.root.path().join("claude.ndjson");
        let claude_log = fixture.root.path().join("claude.log");
        let mut claude_launch0 = claude_init();
        claude_launch0.extend(claude_turn("cl-m1", "claude warmup reply"));
        claude_launch0.extend(claude_turn("cl-m2", "claude_assistant_loc_needle"));
        write_ndjson(
            &PathBuf::from(format!("{}.0", claude_script.display())),
            &claude_launch0,
        );
        write_ndjson(
            &PathBuf::from(format!("{}.1", claude_script.display())),
            &claude_init(),
        );

        fixture.write_scenario(&json!({
            "turns": [
                {"steps": [{"notify": {"params": {"update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "agy warmup reply"}
                }}}}]},
                {"steps": [{"notify": {"params": {"update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "agy_assistant_loc_needle"}
                }}}}]}
            ]
        }));

        let extra_env = [
            ("FAKE_CODEX_SCRIPT", codex_script.to_str().unwrap()),
            ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
            ("FAKE_CLAUDE_SCRIPT", claude_script.to_str().unwrap()),
            ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
        ];
        let mut client = fixture.client_with(&extra_env, true);
        client
            .ok("initialize", json!({ "protocol_version": 1 }))
            .await;

        verify_runtime_locates(
            &mut client,
            &fixture.cwd,
            None,
            "native_user_loc_needle",
            "native_assistant_loc_needle",
        )
        .await;
        verify_runtime_locates(
            &mut client,
            &fixture.cwd,
            Some("claude"),
            "claude_user_loc_needle",
            "claude_assistant_loc_needle",
        )
        .await;
        verify_runtime_locates(
            &mut client,
            &fixture.cwd,
            Some("codex"),
            "codex_user_loc_needle",
            "codex_assistant_loc_needle",
        )
        .await;
        verify_runtime_locates(
            &mut client,
            &fixture.cwd,
            Some("agy"),
            "agy_user_loc_needle",
            "agy_assistant_loc_needle",
        )
        .await;

        client.finish().await;
    }
}
