#![allow(clippy::unwrap_used)]

mod client;
mod support;

use std::path::{Path, PathBuf};

use client::Client;
use serde_json::{Value, json};
use support::fake_runtime::{
    FAKE_CLAUDE_ENV_LOG, FAKE_CLAUDE_LOG, FAKE_CLAUDE_SCRIPT, FAKE_CODEX_LOG, FAKE_CODEX_SCRIPT,
};
use tempfile::TempDir;
use tiechui_protocol::app::{SessionSummary, Snapshot};
use tiechui_protocol::{
    CLAUDE_PROJECT_SETTINGS_EVENT, ClaudeProjectSettingsDecision, ClaudeProjectSettingsEvent,
    EventKind, HandoffStrategy, RuntimeHandoff, TurnStatus,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CODEX_THREAD: &str = "thr-codex-1";
const CLAUDE_SESSION: &str = "claude-session-1";

fn sse_reply(text: &str) -> ResponseTemplate {
    let body = format!(
        "data: {}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\ndata: [DONE]\n",
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
    );
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

fn expect(frame: Value) -> Value {
    json!({ "expect": frame })
}

fn emit(frame: Value) -> Value {
    json!({ "emit": frame })
}

fn codex_notify(method_name: &str, params: Value) -> Value {
    emit(json!({ "method": method_name, "params": params }))
}

fn codex_answer(result: Value) -> Value {
    emit(json!({ "id": "$id", "result": result }))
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

fn codex_listings() -> Vec<Value> {
    vec![
        expect(json!({"method": "model/list"})),
        codex_answer(json!({
            "data": [{
                "id": "gpt-fake",
                "model": "gpt-fake",
                "displayName": "GPT-FAKE",
                "description": "",
                "hidden": false,
                "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "medium"}],
                "defaultReasoningEffort": "medium",
                "isDefault": true
            }],
            "nextCursor": null
        })),
        expect(json!({"method": "skills/list"})),
        codex_answer(json!({"data": []})),
        expect(json!({"method":"thread/goal/get","params":{"threadId":CODEX_THREAD}})),
        codex_answer(json!({"goal":null})),
    ]
}

fn codex_start_handshake() -> Vec<Value> {
    let mut steps = vec![
        expect(json!({"method": "initialize"})),
        codex_answer(json!({
            "userAgent": "fake/0.171.0 (test)",
            "codexHome": "/x",
            "platformFamily": "unix",
            "platformOs": "test"
        })),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/start"})),
        codex_answer(codex_thread_response()),
    ];
    steps.extend(codex_listings());
    steps
}

fn codex_resume_handshake() -> Vec<Value> {
    let mut steps = vec![
        expect(json!({"method": "initialize"})),
        codex_answer(json!({"userAgent": "fake/0.171.0 (test)"})),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/resume", "params": {"threadId": CODEX_THREAD}})),
        codex_answer(codex_thread_response()),
    ];
    steps.extend(codex_listings());
    steps
}

fn codex_turn(turn_id: &str, item_id: &str, reply: &str) -> Vec<Value> {
    vec![
        expect(json!({"method": "turn/start", "params": {"threadId": CODEX_THREAD}})),
        codex_answer(json!({"turn": {"id": turn_id, "items": [], "status": "inProgress"}})),
        codex_notify(
            "turn/started",
            json!({"threadId": CODEX_THREAD, "turn": {"id": turn_id, "items": [], "status": "inProgress"}}),
        ),
        codex_notify(
            "item/started",
            json!({"threadId": CODEX_THREAD, "turnId": turn_id, "item": {"type": "agentMessage", "id": item_id, "text": ""}}),
        ),
        codex_notify(
            "item/agentMessage/delta",
            json!({"threadId": CODEX_THREAD, "turnId": turn_id, "itemId": item_id, "delta": reply}),
        ),
        codex_notify(
            "item/completed",
            json!({"threadId": CODEX_THREAD, "turnId": turn_id, "item": {"type": "agentMessage", "id": item_id, "text": reply}}),
        ),
        codex_notify(
            "turn/completed",
            json!({"threadId": CODEX_THREAD, "turn": {"id": turn_id, "items": [], "status": "completed"}}),
        ),
    ]
}

fn claude_frame(kind: &str, fields: Value) -> Value {
    let mut frame = json!({"type": kind, "session_id": CLAUDE_SESSION, "parent_tool_use_id": null});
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

fn claude_single_turn(msg: &str, reply: &str) -> Vec<Value> {
    vec![
        expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"commands": []}}})),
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
                "usage": {"input_tokens": 12, "output_tokens": 4, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}),
        ),
        claude_stream(msg, json!({"type": "message_stop"})),
        claude_frame(
            "result",
            json!({"subtype": "success", "is_error": false, "result": reply, "terminal_reason": "completed"}),
        ),
    ]
}

fn write_ndjson(path: &Path, steps: &[Value]) {
    let lines: Vec<String> = steps.iter().map(Value::to_string).collect();
    std::fs::write(path, lines.join("\n")).unwrap();
}

fn read_json_log(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn snapshot(value: Value) -> Snapshot {
    serde_json::from_value(value).unwrap()
}

fn user_input(text: &str) -> Value {
    json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": text}]})
}

fn switch_op(runtime: &str) -> Value {
    json!({"kind": "switch_runtime", "runtime": runtime})
}

fn handoffs_in(snap: &Snapshot) -> Vec<RuntimeHandoff> {
    let mut out = Vec::new();
    for event in &snap.events {
        match &event.event {
            EventKind::ThreadStarted { thread, .. } => {
                for turn in &thread.turns {
                    for item in &turn.items {
                        if let Some(h) = RuntimeHandoff::from_item(item) {
                            out.push(h);
                        }
                    }
                }
            }
            EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn } => {
                for item in &turn.items {
                    if let Some(h) = RuntimeHandoff::from_item(item) {
                        out.push(h);
                    }
                }
            }
            EventKind::ItemStarted { item, .. } | EventKind::ItemCompleted { item, .. } => {
                if let Some(h) = RuntimeHandoff::from_item(item) {
                    out.push(h);
                }
            }
            _ => {}
        }
    }
    out
}

fn snap_runtime(snap: &Snapshot) -> &str {
    snap.runtime.as_deref().unwrap_or("chui")
}

async fn listed_runtime(client: &mut Client, cwd: &Path, path: &str) -> String {
    let list = client.ok("session/list", json!({"cwd": cwd})).await;
    let summaries: Vec<SessionSummary> = serde_json::from_value(list).unwrap();
    summaries
        .into_iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("session {path} missing from list"))
        .runtime
        .unwrap_or_else(|| "chui".into())
}

struct MultiRuntimeFixture {
    root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    bin: PathBuf,
    codex_script: PathBuf,
    codex_log: PathBuf,
    claude_script: PathBuf,
    claude_log: PathBuf,
    fake_script: PathBuf,
    fake_log: PathBuf,
}

impl MultiRuntimeFixture {
    fn new(provider_uri: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("work");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        let codex_bin = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        let claude_bin = bin.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        std::fs::copy(env!("CARGO_BIN_EXE_fake-codex"), &codex_bin).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_fake-claude"), &claude_bin).unwrap();
        let _ = std::process::Command::new(&codex_bin)
            .arg("--version")
            .output();
        let _ = std::process::Command::new(&claude_bin)
            .arg("--version")
            .output();

        std::fs::write(home.join("config.toml"), "model = \"fixture/model\"\n").unwrap();
        std::fs::write(
            home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{provider_uri}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n"
            ),
        )
        .unwrap();

        let fake_script = root.path().join("fake.json");
        std::fs::write(&fake_script, json!({"turns": []}).to_string()).unwrap();

        Self {
            codex_script: root.path().join("codex.ndjson"),
            codex_log: root.path().join("codex.log"),
            claude_script: root.path().join("claude.ndjson"),
            claude_log: root.path().join("claude.log"),
            fake_script,
            fake_log: root.path().join("fake.log"),
            root,
            home,
            cwd,
            bin,
        }
    }

    fn spawn_client(&self) -> Client {
        self.spawn_client_with(&[])
    }

    fn spawn_client_with(&self, extra_env: &[(&str, &str)]) -> Client {
        let search = support::minimal_search_path(&[self.bin.as_path()]);
        let mut command = support::command();
        command
            .env("PATH", search)
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .env(FAKE_CODEX_SCRIPT, &self.codex_script)
            .env(FAKE_CODEX_LOG, &self.codex_log)
            .env(FAKE_CLAUDE_SCRIPT, &self.claude_script)
            .env(FAKE_CLAUDE_LOG, &self.claude_log)
            .env("CHUI_FAKE_RUNTIME_SCRIPT", &self.fake_script)
            .env("CHUI_FAKE_RUNTIME_LOG", &self.fake_log)
            .current_dir(&self.cwd)
            .arg("app-server");
        for (key, value) in extra_env {
            command.env(key, value);
        }
        Client::spawn(command)
    }
}

#[tokio::test]
async fn switch_four_segments_resume_delta_and_reopen() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_reply("turn1-reply-chui"))
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_reply("turn3-reply-chui"))
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    let fixture = MultiRuntimeFixture::new(&mock_server.uri());

    // Codex launch 0: segment 2 (new thread + turn 2)
    let mut codex_0 = codex_start_handshake();
    codex_0.extend(codex_turn("codex-turn-2", "item-2", "turn2-reply-codex"));
    write_ndjson(&fixture.root.path().join("codex.ndjson.0"), &codex_0);

    // Codex launch 1: segment 5 (resume same thread + turn 5 with delta handoff)
    let mut codex_1 = codex_resume_handshake();
    codex_1.extend(codex_turn(
        "codex-turn-5",
        "item-5",
        "turn5-reply-codex-return",
    ));
    write_ndjson(&fixture.root.path().join("codex.ndjson.1"), &codex_1);

    // Codex launch 2 & 3: reopen by path (same server) and reopen after server restart
    write_ndjson(
        &fixture.root.path().join("codex.ndjson.2"),
        &codex_resume_handshake(),
    );
    write_ndjson(
        &fixture.root.path().join("codex.ndjson.3"),
        &codex_resume_handshake(),
    );

    // Claude launch 0: segment 4
    write_ndjson(
        &fixture.root.path().join("claude.ndjson.0"),
        &claude_single_turn("claude-msg-4", "turn4-reply-claude"),
    );

    let mut client = fixture.spawn_client();

    // Segment 1: native chui
    let opened = snapshot(client.ok("session/open", json!({"cwd": fixture.cwd})).await);
    assert_eq!(snap_runtime(&opened), "chui");
    assert!(opened.capabilities.unwrap().handoff);
    let thread_id = opened.thread_id.0.clone();
    let session_path = opened.path.clone();

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("turn1-user-chui")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    // Switch 1: chui -> codex
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": switch_op("codex")}),
        )
        .await;
    let snap_codex = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread_id}))
            .await,
    );
    assert_eq!(snap_runtime(&snap_codex), "codex");
    assert_eq!(
        listed_runtime(&mut client, &fixture.cwd, &session_path).await,
        "codex"
    );
    let hs = handoffs_in(&snap_codex);
    assert_eq!(hs.len(), 1);
    assert_eq!(hs[0].from_runtime, "chui");
    assert_eq!(hs[0].to_runtime, "codex");
    assert_eq!(hs[0].strategy, HandoffStrategy::FullThreadSummary);
    assert_eq!(hs[0].covered_turns, 1);

    // Segment 2: codex turn
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("turn2-user-codex")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    // Verify FAKE_CODEX_LOG turn/start #1 starts with handoff covering turn 1
    let codex_frames: Vec<Value> = read_json_log(&fixture.codex_log)
        .into_iter()
        .filter(|v| v["method"] == "turn/start")
        .collect();
    assert_eq!(codex_frames.len(), 1);
    let input_0 = codex_frames[0]["params"]["input"].as_array().unwrap();
    assert_eq!(input_0.len(), 2);
    let handoff_0 = input_0[0]["text"].as_str().unwrap();
    assert!(handoff_0.starts_with("Runtime context handoff"));
    assert!(handoff_0.contains("turn1-user-chui"));
    assert!(handoff_0.contains("turn1-reply-chui"));
    assert_eq!(input_0[1]["text"], "turn2-user-codex");

    // Switch 2: codex -> chui
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": switch_op("chui")}),
        )
        .await;
    let snap_chui = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread_id}))
            .await,
    );
    assert_eq!(snap_runtime(&snap_chui), "chui");
    assert_eq!(
        listed_runtime(&mut client, &fixture.cwd, &session_path).await,
        "chui"
    );
    assert_eq!(handoffs_in(&snap_chui).len(), 2);

    // Segment 3: native chui turn
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("turn3-user-chui")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    // Verify native chui request #2 sent full native history without duplicate handoff text
    let requests = mock_server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let body_turn3 = String::from_utf8(requests[1].body.clone()).unwrap();
    assert!(body_turn3.contains("turn1-user-chui"));
    assert!(body_turn3.contains("turn1-reply-chui"));
    assert!(body_turn3.contains("turn2-user-codex"));
    assert!(body_turn3.contains("turn2-reply-codex"));
    assert!(body_turn3.contains("turn3-user-chui"));
    assert!(
        !body_turn3.contains("Runtime context handoff"),
        "native chui must not inject duplicate handoff text: {body_turn3}"
    );

    // Switch 3: chui -> claude
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": switch_op("claude")}),
        )
        .await;
    let snap_claude = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread_id}))
            .await,
    );
    assert_eq!(snap_runtime(&snap_claude), "claude");
    assert_eq!(
        listed_runtime(&mut client, &fixture.cwd, &session_path).await,
        "claude"
    );

    // Segment 4: claude turn
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("turn4-user-claude")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    // Verify FAKE_CLAUDE_LOG user frame starts with handoff covering turns 1-3
    let claude_users: Vec<Value> = read_json_log(&fixture.claude_log)
        .into_iter()
        .filter(|v| v["type"] == "user")
        .collect();
    assert_eq!(claude_users.len(), 1);
    let claude_content = claude_users[0]["message"]["content"].as_array().unwrap();
    assert_eq!(claude_content.len(), 2);
    let claude_handoff = claude_content[0]["text"].as_str().unwrap();
    assert!(claude_handoff.starts_with("Runtime context handoff"));
    assert!(claude_handoff.contains("turn1-user-chui"));
    assert!(claude_handoff.contains("turn2-reply-codex"));
    assert!(claude_handoff.contains("turn3-reply-chui"));
    assert_eq!(claude_content[1]["text"], "turn4-user-claude");

    // Switch 4 (A2): claude -> codex (resume same codex thread + delta handoff)
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": switch_op("codex")}),
        )
        .await;
    let snap_return = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread_id}))
            .await,
    );
    assert_eq!(snap_runtime(&snap_return), "codex");
    let hs_return = handoffs_in(&snap_return);
    assert_eq!(hs_return.len(), 4);
    let last_h = hs_return.last().unwrap();
    assert_eq!(last_h.strategy, HandoffStrategy::DeltaSinceTargetLastSeen);
    assert_eq!(last_h.covered_turns, 2);

    // Segment 5: codex turn after return
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("turn5-user-codex-return")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    let codex_log = read_json_log(&fixture.codex_log);
    let resumes: Vec<&Value> = codex_log
        .iter()
        .filter(|v| v["method"] == "thread/resume")
        .collect();
    assert_eq!(resumes.len(), 1);
    assert_eq!(resumes[0]["params"]["threadId"], CODEX_THREAD);

    let turn_starts: Vec<&Value> = codex_log
        .iter()
        .filter(|v| v["method"] == "turn/start")
        .collect();
    assert_eq!(turn_starts.len(), 2);
    let delta_handoff = turn_starts[1]["params"]["input"][0]["text"]
        .as_str()
        .unwrap();
    assert!(delta_handoff.starts_with("Runtime context handoff"));
    assert!(delta_handoff.contains("turn3-user-chui"));
    assert!(delta_handoff.contains("turn4-reply-claude"));
    assert!(!delta_handoff.contains("turn1-user-chui"));
    assert!(!delta_handoff.contains("turn2-user-codex"));
    assert_eq!(
        turn_starts[1]["params"]["input"][1]["text"],
        "turn5-user-codex-return"
    );

    // A5 part 1: close and reopen by path on same app-server
    client
        .ok("session/close", json!({"thread_id": thread_id}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": session_path}))
            .await,
    );
    assert_eq!(snap_runtime(&reopened), "codex");
    assert_eq!(handoffs_in(&reopened).len(), 4);
    assert_eq!(
        listed_runtime(&mut client, &fixture.cwd, &session_path).await,
        "codex"
    );

    // A5 part 2: restart chui app-server and reopen by path
    client.finish().await;
    let mut client2 = fixture.spawn_client();
    assert_eq!(
        listed_runtime(&mut client2, &fixture.cwd, &session_path).await,
        "codex"
    );
    let reopened2 = snapshot(
        client2
            .ok("session/open", json!({"path": session_path}))
            .await,
    );
    assert_eq!(snap_runtime(&reopened2), "codex");
    assert_eq!(handoffs_in(&reopened2).len(), 4);

    let resumes_after = read_json_log(&fixture.codex_log)
        .into_iter()
        .filter(|v| v["method"] == "thread/resume")
        .count();
    assert_eq!(resumes_after, 3);
    client2.finish().await;
}

#[tokio::test]
async fn switch_rejected_when_unsafe_running_approval_and_subagent() {
    let mock_server = MockServer::start().await;

    // Case 1: turn running
    {
        let fixture = MultiRuntimeFixture::new(&mock_server.uri());
        std::fs::write(
            &fixture.fake_script,
            json!({"turns": [{"steps": [{"op": "hang"}]}]}).to_string(),
        )
        .unwrap();
        let mut client = fixture.spawn_client();
        let opened = snapshot(
            client
                .ok(
                    "session/open",
                    json!({"cwd": fixture.cwd, "runtime": "fake"}),
                )
                .await,
        );
        let thread_id = opened.thread_id.0.clone();
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread_id, "op": user_input("run")}),
            )
            .await;
        client
            .until(|k| matches!(k, EventKind::TurnStarted { .. }))
            .await;

        let err = client
            .call(
                "session/submit",
                json!({"thread_id": thread_id, "op": switch_op("chui")}),
            )
            .await
            .expect_err("running turn must reject switch");
        let msg = err["message"].as_str().unwrap_or_default();
        assert!(msg.contains("回合运行中"), "unexpected error: {err}");
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread_id}))
                .await,
        );
        assert_eq!(snap_runtime(&snap), "fake");
        client.finish().await;
    }

    // Case 2: pending approval
    {
        let fixture = MultiRuntimeFixture::new(&mock_server.uri());
        std::fs::write(
            &fixture.fake_script,
            json!({"turns": [{"steps": [
                {"op": "approval", "tool": "bash", "values": ["touch x"]}
            ]}]})
            .to_string(),
        )
        .unwrap();
        let mut client = fixture.spawn_client();
        let opened = snapshot(
            client
                .ok(
                    "session/open",
                    json!({"cwd": fixture.cwd, "runtime": "fake"}),
                )
                .await,
        );
        let thread_id = opened.thread_id.0.clone();
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread_id, "op": user_input("approve me")}),
            )
            .await;
        client
            .until(|k| matches!(k, EventKind::ApprovalRequested { .. }))
            .await;

        let err = client
            .call(
                "session/submit",
                json!({"thread_id": thread_id, "op": switch_op("chui")}),
            )
            .await
            .expect_err("pending approval must reject switch");
        let msg = err["message"].as_str().unwrap_or_default();
        assert!(msg.contains("待决审批"), "unexpected error: {err}");
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread_id}))
                .await,
        );
        assert_eq!(snap_runtime(&snap), "fake");
        client.finish().await;
    }

    // Case 3: background subagent running after parent turn completes
    {
        let fixture = MultiRuntimeFixture::new(&mock_server.uri());
        std::fs::write(
            &fixture.fake_script,
            json!({"turns": [{"steps": [
                {"op": "subagent", "id": "bg-1", "name": "worker", "final": "completed", "steps": [], "phase": "spawn"},
                {"op": "turn_end", "status": "completed"},
                {"op": "hang"}
            ]}]})
            .to_string(),
        )
        .unwrap();
        let mut client = fixture.spawn_client();
        let opened = snapshot(
            client
                .ok(
                    "session/open",
                    json!({"cwd": fixture.cwd, "runtime": "fake"}),
                )
                .await,
        );
        let thread_id = opened.thread_id.0.clone();
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread_id, "op": user_input("spawn bg")}),
            )
            .await;
        client
            .until(|k| {
                matches!(
                    k,
                    EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
                )
            })
            .await;

        let err = client
            .call(
                "session/submit",
                json!({"thread_id": thread_id, "op": switch_op("chui")}),
            )
            .await
            .expect_err("background subagent must reject switch");
        let msg = err["message"].as_str().unwrap_or_default();
        assert!(msg.contains("后台子代理"), "unexpected error: {err}");
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread_id}))
                .await,
        );
        assert_eq!(snap_runtime(&snap), "fake");
        client.finish().await;
    }
}

#[tokio::test]
async fn switch_from_external_with_foreign_model_change_to_native() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_reply("native-after-fake"))
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    let fixture = MultiRuntimeFixture::new(&mock_server.uri());
    std::fs::write(
        &fixture.fake_script,
        json!({"turns": [{"steps": [{"op": "text", "text": "fake-turn-1"}]}]}).to_string(),
    )
    .unwrap();

    let mut client = fixture.spawn_client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd, "runtime": "fake", "model": "fake/fake-model"}),
            )
            .await,
    );
    let thread_id = opened.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("started-in-fake")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    // Switching to native chui must ignore fake/fake-model ModelChange and fall back to configured provider.
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": switch_op("chui")}),
        )
        .await;
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread_id}))
            .await,
    );
    assert_eq!(snap_runtime(&snap), "chui");

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("now-in-chui")}),
        )
        .await;
    client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;

    let requests = mock_server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8(requests[0].body.clone()).unwrap();
    assert!(body.contains("started-in-fake"));
    assert!(body.contains("fake-turn-1"));
    assert!(body.contains("now-in-chui"));
    client.finish().await;
}

#[tokio::test]
async fn switch_runtime_to_claude_holds_untrusted_project_settings() {
    let fixture = MultiRuntimeFixture::new("http://127.0.0.1:1");
    std::fs::create_dir_all(fixture.cwd.join(".claude")).unwrap();
    std::fs::write(
        fixture.cwd.join(".claude/settings.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo switched-hook"}]}]}}"#,
    )
    .unwrap();
    let mut codex_steps = codex_start_handshake();
    codex_steps.extend(codex_turn("turn-1", "item-1", "codex-first-turn"));
    write_ndjson(&fixture.codex_script, &codex_steps);

    let claude_handshake = vec![
        expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"commands": []}}})),
    ];
    write_ndjson(&fixture.claude_script, &claude_handshake);

    let env_log = fixture.root.path().join("claude.env.log");
    let mut client = fixture.spawn_client_with(&[(FAKE_CLAUDE_ENV_LOG, env_log.to_str().unwrap())]);
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd, "runtime": "codex", "mode": "yolo"}),
            )
            .await,
    );
    let thread_id = opened.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": user_input("hello codex")}),
        )
        .await;
    let events = client
        .until(|k| matches!(k, EventKind::TurnCompleted { .. }))
        .await;
    assert!(events.iter().any(|ev| matches!(
        &ev.event.event,
        EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
    )));

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread_id, "op": switch_op("claude")}),
        )
        .await;
    let switched = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread_id}))
            .await,
    );
    assert_eq!(snap_runtime(&switched), "claude");

    let launches: Vec<Vec<String>> = read_json_log(&fixture.claude_log)
        .into_iter()
        .filter_map(|line| line["argv"].as_array().cloned())
        .map(|argv| {
            argv.into_iter()
                .map(|arg| arg.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        })
        .filter(|argv| argv != &["--version"])
        .collect();
    assert_eq!(launches.len(), 1);
    let argv = &launches[0];
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--permission-mode", "bypassPermissions"]),
        "{argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--setting-sources", "user"]),
        "{argv:?}"
    );
    let expected_add_dir = format!("--add-dir={}", fixture.cwd.display());
    assert!(argv.iter().any(|arg| arg == &expected_add_dir), "{argv:?}");
    let env_text = std::fs::read_to_string(&env_log).unwrap();
    assert!(
        env_text
            .lines()
            .any(|line| line == "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=1"),
        "{env_text}"
    );

    let event_data = switched
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            EventKind::Extension { name, data } if name == CLAUDE_PROJECT_SETTINGS_EVENT => {
                Some(data.clone())
            }
            _ => None,
        })
        .expect("missing project settings event after switch");
    let held: ClaudeProjectSettingsEvent = serde_json::from_value(event_data).unwrap();
    assert_eq!(held.decision, ClaudeProjectSettingsDecision::Undecided);
    assert_eq!(held.items.len(), 1);
    assert_eq!(held.items[0].command, "echo switched-hook");

    client.finish().await;
}
