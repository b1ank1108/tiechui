#![allow(clippy::unwrap_used)]

mod client;
#[path = "support/runtime_e2e.rs"]
mod runtime_e2e;
mod support;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client::Client;
use runtime_e2e::{emit, expect, snapshot};
#[cfg(unix)]
use runtime_e2e::{gone_within, pid_in};
use serde_json::{Value, json};
use support::fake_runtime::{
    FAKE_CLAUDE_LOG, FAKE_CLAUDE_SCRIPT, FAKE_CODEX_LOG, FAKE_CODEX_SCRIPT, FAKE_CODEX_VERSION,
};
use tempfile::TempDir;
use tiechui_protocol::app::Snapshot;
use tiechui_protocol::{
    AgentState, ApprovalDecision, ApprovalId, ApprovalRequest, Event, EventKind, Item, KnownItem,
    Op, SUBAGENTS_EVENT, SubagentsView, Turn, TurnId, TurnStatus,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const CODEX_THREAD: &str = "thr-sub-codex-1";
const CODEX_TURN: &str = "turn-sub-1";
const CLAUDE_SESSION: &str = "sess-sub-claude-1";

fn sse_text(text: &str) -> ResponseTemplate {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":5}}),
    );
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

fn sse_tool(id: &str, name: &str, arguments: Value) -> ResponseTemplate {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":15,"completion_tokens":7}}),
    );
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

struct SequenceResponder {
    responses: Mutex<std::collections::VecDeque<ResponseTemplate>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Respond for SequenceResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Ok(body) = serde_json::from_slice::<Value>(&request.body) {
            self.requests.lock().unwrap().push(body);
        }
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| sse_text("fallback"))
    }
}

struct Harness {
    root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    bin_dir: PathBuf,
    _server: MockServer,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
    async fn new(
        responses: Vec<ResponseTemplate>,
        install_codex: bool,
        install_claude: bool,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("work");
        let bin_dir = root.path().join("bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();

        if install_codex {
            let name = if cfg!(windows) { "codex.exe" } else { "codex" };
            let target = bin_dir.join(name);
            std::fs::copy(env!("CARGO_BIN_EXE_fake-codex"), &target).unwrap();
            let _ = std::process::Command::new(&target)
                .arg("--version")
                .output();
        }
        if install_claude {
            let name = if cfg!(windows) {
                "claude.exe"
            } else {
                "claude"
            };
            let target = bin_dir.join(name);
            std::fs::copy(env!("CARGO_BIN_EXE_fake-claude"), &target).unwrap();
            let _ = std::process::Command::new(&target)
                .arg("--version")
                .output();
        }

        let server = MockServer::start().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responder = SequenceResponder {
            responses: Mutex::new(responses.into()),
            requests: requests.clone(),
        };
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(responder)
            .mount(&server)
            .await;

        std::fs::write(home.join("config.toml"), "model = \"fixture/model\"\n").unwrap();
        std::fs::write(
            home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
                server.uri()
            ),
        )
        .unwrap();

        Self {
            root,
            home,
            cwd,
            bin_dir,
            _server: server,
            requests,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn write_script(&self, name: &str, steps: &[Value]) {
        let lines: Vec<String> = steps.iter().map(Value::to_string).collect();
        std::fs::write(self.path(name), lines.join("\n")).unwrap();
    }

    fn codex_log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("codex.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn codex_mismatches(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("codex.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("MISMATCH") || line.starts_with("EOF"))
            .map(str::to_owned)
            .collect()
    }

    fn claude_mismatches(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("claude.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("MISMATCH") || line.starts_with("EOF"))
            .map(str::to_owned)
            .collect()
    }

    fn app_server_cmd(&self, extra_env: &[(&str, &str)]) -> tokio::process::Command {
        let search = support::minimal_search_path(&[self.bin_dir.as_path()]);
        let mut command = support::command();
        command
            .env("PATH", search)
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .env(FAKE_CODEX_SCRIPT, self.path("codex.ndjson"))
            .env(FAKE_CODEX_LOG, self.path("codex.log"))
            .env(FAKE_CLAUDE_SCRIPT, self.path("claude.ndjson"))
            .env(FAKE_CLAUDE_LOG, self.path("claude.log"))
            .current_dir(&self.cwd)
            .arg("app-server");
        for (k, v) in extra_env {
            command.env(k, v);
        }
        command
    }

    fn client(&self, extra_env: &[(&str, &str)]) -> Client {
        Client::spawn(self.app_server_cmd(extra_env))
    }

    fn exec_cmd(&self, prompt: &str) -> tokio::process::Command {
        let search = support::minimal_search_path(&[self.bin_dir.as_path()]);
        let mut command = support::command();
        command
            .env("PATH", search)
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .env(FAKE_CODEX_SCRIPT, self.path("codex.ndjson"))
            .env(FAKE_CODEX_LOG, self.path("codex.log"))
            .current_dir(&self.cwd)
            .args(["exec", prompt, "--cwd"])
            .arg(&self.cwd)
            .args(["--yolo", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

fn codex_notify(method: &str, params: Value) -> Value {
    emit(json!({ "method": method, "params": params }))
}

fn codex_answer(result: Value) -> Value {
    emit(json!({ "id": "$id", "result": result }))
}

fn codex_listings() -> Vec<Value> {
    vec![
        expect(json!({"method": "model/list"})),
        codex_answer(json!({"data": [
            {"id": "gpt-fake", "model": "gpt-fake", "displayName": "GPT-FAKE", "description": "",
             "hidden": false, "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "medium"}],
             "defaultReasoningEffort": "medium", "isDefault": true}
        ], "nextCursor": null})),
        expect(json!({"method": "skills/list"})),
        codex_answer(json!({"data": []})),
        expect(json!({"method":"thread/goal/get"})),
        codex_answer(json!({"goal":null})),
    ]
}

fn codex_thread_response(thread_id: &str) -> Value {
    json!({
        "thread": {"id": thread_id, "turns": []},
        "model": "gpt-fake",
        "modelProvider": "openai",
        "approvalPolicy": "untrusted",
        "sandbox": {"type": "readOnly"},
        "cwd": "/x"
    })
}

fn codex_start_handshake(mode: (&str, &str), thread_id: &str) -> Vec<Value> {
    let mut steps = vec![
        expect(json!({"method": "initialize"})),
        codex_answer(
            json!({"userAgent": "fake/0.171.0 (test)", "codexHome": "/x",
            "platformFamily": "unix", "platformOs": "test"}),
        ),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/start", "params": {
            "approvalPolicy": mode.0, "sandbox": mode.1}})),
        codex_answer(codex_thread_response(thread_id)),
    ];
    steps.extend(codex_listings());
    steps
}

fn codex_resume_handshake(thread_id: &str) -> Vec<Value> {
    let mut steps = vec![
        expect(json!({"method": "initialize"})),
        codex_answer(
            json!({"userAgent": "fake/0.171.0 (test)", "codexHome": "/x",
            "platformFamily": "unix", "platformOs": "test"}),
        ),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/resume", "params": {"threadId": thread_id}})),
        codex_answer(codex_thread_response(thread_id)),
    ];
    steps.extend(codex_listings());
    steps
}

fn codex_turn_start(prompt: &str, turn_id: &str) -> Vec<Value> {
    vec![
        expect(
            json!({"method": "turn/start", "params": {"input": [{"type": "text", "text": prompt}]}}),
        ),
        codex_answer(json!({"turn": {"id": turn_id, "items": [], "status": "inProgress"}})),
    ]
}

fn codex_usage(thread_id: &str, turn_id: &str, input: u64, output: u64) -> Value {
    codex_notify(
        "thread/tokenUsage/updated",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "tokenUsage": {
                "last": {"inputTokens": input, "cachedInputTokens": 0, "outputTokens": output, "reasoningOutputTokens": 0, "totalTokens": input + output},
                "total": {"inputTokens": input, "cachedInputTokens": 0, "outputTokens": output, "reasoningOutputTokens": 0, "totalTokens": input + output},
                "modelContextWindow": 200000
            }
        }),
    )
}

fn codex_turn_completed(thread_id: &str, turn_id: &str) -> Value {
    codex_notify(
        "turn/completed",
        json!({"threadId": thread_id, "turn": {"id": turn_id, "items": [], "status": "completed"}}),
    )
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

async fn open(client: &mut Client, params: Value) -> Snapshot {
    snapshot(client.ok("session/open", params).await)
}

async fn submit(client: &mut Client, thread: &str, text: &str) {
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{ "kind": "text", "text": text }]
                }
            }),
        )
        .await;
}

async fn submit_op(client: &mut Client, thread: &str, op: Op) {
    client
        .ok("session/submit", json!({ "thread_id": thread, "op": op }))
        .await;
}

async fn next_approval(client: &mut Client) -> (Option<TurnId>, ApprovalId, ApprovalRequest) {
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        turn_id,
        approval_id,
        request,
    } = &seen.last().unwrap().event.event
    else {
        unreachable!()
    };
    (turn_id.clone(), approval_id.clone(), request.clone())
}

async fn read_subagent(client: &mut Client, thread_id: &str, agent_id: &str) -> Vec<Turn> {
    let val = client
        .ok(
            "subagents/read",
            json!({ "thread_id": thread_id, "agent_id": agent_id }),
        )
        .await;
    serde_json::from_value(val).unwrap()
}

fn parse_subagents_view(events: &[tiechui_protocol::app::SessionEvent]) -> Option<SubagentsView> {
    events.iter().rev().find_map(|ev| match &ev.event.event {
        EventKind::Extension { name, data } if name == SUBAGENTS_EVENT => {
            serde_json::from_value(data.clone()).ok()
        }
        _ => None,
    })
}

#[tokio::test]
async fn cross_runtime_subagent_codex_background_read_and_wakeup() {
    let harness = Harness::new(
        vec![
            sse_tool(
                "call-sub-1",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "codex-worker",
                    "task": "run echo hi"
                }),
            ),
            sse_text("dispatched codex worker"),
            sse_text("codex worker finished"),
        ],
        true,
        false,
    )
    .await;

    let pid_file = harness.path("codex.pid");
    let mut steps = vec![json!({"self_pid": pid_file.display().to_string()})];
    steps.extend(codex_start_handshake(
        ("untrusted", "read-only"),
        CODEX_THREAD,
    ));
    steps.extend(codex_turn_start("run echo hi", CODEX_TURN));
    steps.push(codex_notify(
        "item/started",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN,
            "item": {"type": "reasoning", "id": "rs-1", "summary": []}}),
    ));
    steps.push(codex_notify(
        "item/reasoning/summaryTextDelta",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN, "itemId": "rs-1",
            "delta": "checking shell", "summaryIndex": 0}),
    ));
    steps.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN,
            "item": {"type": "reasoning", "id": "rs-1", "summary": ["checking shell"]}}),
    ));
    steps.push(codex_notify(
        "item/started",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN,
            "item": {"type": "commandExecution", "id": "cmd-1",
                "command": "/bin/bash -lc \"echo hi\"",
                "commandActions": [{"type": "unknown", "command": "echo hi"}],
                "cwd": "/x", "status": "inProgress"}}),
    ));
    steps.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN,
            "item": {"type": "commandExecution", "id": "cmd-1",
                "command": "/bin/bash -lc \"echo hi\"",
                "commandActions": [{"type": "unknown", "command": "echo hi"}],
                "cwd": "/x", "status": "completed", "exitCode": 0, "aggregatedOutput": "hi\n"}}),
    ));
    steps.push(codex_notify(
        "item/started",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN,
            "item": {"type": "agentMessage", "id": "msg-1", "text": ""}}),
    ));
    steps.push(codex_notify(
        "item/agentMessage/delta",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN, "itemId": "msg-1", "delta": "CODEX_DONE"}),
    ));
    steps.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": CODEX_TURN,
            "item": {"type": "agentMessage", "id": "msg-1", "text": "CODEX_DONE"}}),
    ));
    steps.push(codex_usage(CODEX_THREAD, CODEX_TURN, 42, 11));
    steps.push(codex_turn_completed(CODEX_THREAD, CODEX_TURN));
    harness.write_script("codex.ndjson", &steps);

    let mut client = harness.client(&[]);
    let snap = open(&mut client, json!({ "cwd": harness.cwd })).await;
    let thread = snap.thread_id.0.clone();

    let started = Instant::now();
    submit(&mut client, &thread, "delegate to codex").await;

    // First parent turn completes immediately (background dispatch).
    let first_turn = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "background subagent dispatch should not block parent turn"
    );
    let dispatched_tool = first_turn.iter().find_map(|ev| match &ev.event.event {
        EventKind::ItemCompleted {
            item: Item::Known(KnownItem::ToolResult { output, .. }),
            ..
        } => Some(output.clone()),
        _ => None,
    });
    assert_eq!(
        dispatched_tool.as_ref().unwrap()["structured_content"]["status"],
        json!("async_launched")
    );

    // Wait for wakeup turn triggered after Codex child finishes.
    let wakeup = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let wakeup_turn = wakeup
        .iter()
        .find_map(|ev| match &ev.event.event {
            EventKind::TurnCompleted { turn } => Some(turn),
            _ => None,
        })
        .unwrap();
    assert_eq!(wakeup_turn.status, TurnStatus::Completed);
    assert!(
        wakeup_turn.items.iter().any(|item| matches!(
            item,
            Item::Custom { kind, .. } if kind == "runtime.notification"
        )),
        "expected runtime.notification in wakeup turn: {:?}",
        wakeup_turn.items
    );

    // Check snapshot carries AgentTask with runtime: "codex" and completed output.
    let latest = snapshot(
        client
            .ok("session/snapshot", json!({ "thread_id": thread }))
            .await,
    );
    let view = latest
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            EventKind::Extension { name, data } if name == SUBAGENTS_EVENT => {
                serde_json::from_value::<SubagentsView>(data.clone()).ok()
            }
            _ => None,
        })
        .expect("SubagentsView in snapshot");
    let task = &view.records[0].tasks[0];
    assert_eq!(task.id, "ag1");
    assert_eq!(task.name.as_deref(), Some("codex-worker"));
    assert_eq!(task.runtime.as_deref(), Some("codex"));
    assert_eq!(task.state, AgentState::Completed);
    assert_eq!(task.output, "CODEX_DONE");
    assert_eq!(task.turns, 1);
    assert_eq!(task.usage.input, 42);
    assert_eq!(task.usage.output, 11);

    {
        let reqs = harness.requests.lock().unwrap();
        let subagent_tool = reqs[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "subagent")
            .expect("subagent tool spec");
        assert!(
            subagent_tool["function"]["description"]
                .as_str()
                .unwrap()
                .contains("codex"),
            "tool description should list codex: {subagent_tool}"
        );
    }

    // subagents/read replays external child steps.
    let turns = read_subagent(&mut client, &thread, "ag1").await;
    assert_eq!(turns.len(), 1);
    let items = &turns[0].items;
    assert!(items.iter().any(
        |i| matches!(i, Item::Known(KnownItem::Thinking { text, .. }) if text == "checking shell")
    ));
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Known(KnownItem::ToolCall { name, .. }) if name == "bash"))
    );
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Known(KnownItem::ToolResult { .. })))
    );
    assert!(items.iter().any(|i| matches!(i, Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "CODEX_DONE")));

    // fake-codex log contains thread/start and turn/start with the task.
    let log = harness.codex_log();
    assert!(log.iter().any(|l| l["method"] == "thread/start"));
    assert!(log.iter().any(|l| {
        l["method"] == "turn/start" && l["params"]["input"][0]["text"] == "run echo hi"
    }));
    assert!(
        harness.codex_mismatches().is_empty(),
        "{:?}",
        harness.codex_mismatches()
    );

    #[cfg(unix)]
    {
        let pid = pid_in(&pid_file);
        assert!(gone_within(pid, Duration::from_secs(5)).await);
    }

    client.finish().await;
}

#[tokio::test]
async fn cross_runtime_subagent_claude_background_read_and_wakeup() {
    let harness = Harness::new(
        vec![
            sse_tool(
                "call-claude-1",
                "subagent",
                json!({
                    "runtime": "claude",
                    "name": "claude-worker",
                    "task": "say hello from claude"
                }),
            ),
            sse_text("dispatched claude"),
            sse_text("claude finished"),
        ],
        false,
        true,
    )
    .await;

    let steps = vec![
        expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"commands": []}}})),
        expect(json!({"type": "user", "message": {"role": "user",
            "content": [{"type": "text", "text": "say hello from claude"}]}})),
        claude_frame(
            "system",
            json!({"subtype": "init", "model": "claude-sonnet-fake", "permissionMode": "default"}),
        ),
        claude_stream(
            "m1",
            json!({"type": "message_start", "message": {"id": "m1", "role": "assistant", "content": []}}),
        ),
        claude_stream(
            "m1",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        claude_stream(
            "m1",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "CLAUDE_DONE"}}),
        ),
        claude_stream("m1", json!({"type": "content_block_stop", "index": 0})),
        claude_stream(
            "m1",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"input_tokens": 30, "output_tokens": 9, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}),
        ),
        claude_stream("m1", json!({"type": "message_stop"})),
        claude_frame(
            "assistant",
            json!({"message": {"id": "m1", "role": "assistant", "model": "claude-sonnet-fake",
            "content": [{"type": "text", "text": "CLAUDE_DONE"}]}}),
        ),
        claude_frame(
            "result",
            json!({"subtype": "success", "is_error": false, "result": "CLAUDE_DONE"}),
        ),
    ];
    harness.write_script("claude.ndjson", &steps);

    let mut client = harness.client(&[]);
    let snap = open(&mut client, json!({ "cwd": harness.cwd })).await;
    let thread = snap.thread_id.0.clone();

    submit(&mut client, &thread, "delegate to claude").await;
    let _ = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let wakeup = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(wakeup.iter().any(|ev| matches!(
        &ev.event.event,
        EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
    )));

    let latest = snapshot(
        client
            .ok("session/snapshot", json!({ "thread_id": thread }))
            .await,
    );
    let view = latest
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            EventKind::Extension { name, data } if name == SUBAGENTS_EVENT => {
                serde_json::from_value::<SubagentsView>(data.clone()).ok()
            }
            _ => None,
        })
        .unwrap();
    let task = &view.records[0].tasks[0];
    assert_eq!(task.runtime.as_deref(), Some("claude"));
    assert_eq!(task.state, AgentState::Completed);
    assert_eq!(task.output, "CLAUDE_DONE");

    let turns = read_subagent(&mut client, &thread, "ag1").await;
    assert_eq!(turns.len(), 1);
    assert!(turns[0].items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "CLAUDE_DONE"
    )));
    assert!(
        harness.claude_mismatches().is_empty(),
        "{:?}",
        harness.claude_mismatches()
    );

    client.finish().await;
}

#[tokio::test]
async fn cross_runtime_subagent_codex_approval_allow_and_deny() {
    let harness = Harness::new(
        vec![
            // Turn 1: dispatch ag1 (will be approved)
            sse_tool(
                "call-appr-1",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "approvable",
                    "task": "create ok.txt"
                }),
            ),
            sse_text("launched approvable"),
            // Wakeup for ag1
            sse_text("approvable done"),
            // Turn 2: dispatch ag2 (will be denied)
            sse_tool(
                "call-appr-2",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "deniable",
                    "task": "delete file"
                }),
            ),
            sse_text("launched deniable"),
            // Wakeup for ag2
            sse_text("deniable done"),
        ],
        true,
        false,
    )
    .await;

    // Launch 0: expects accept
    let mut s0 = codex_start_handshake(("untrusted", "read-only"), "thr-appr-1");
    s0.extend(codex_turn_start("create ok.txt", "t-appr-1"));
    s0.push(codex_notify(
        "item/started",
        json!({"threadId": "thr-appr-1", "turnId": "t-appr-1",
            "item": {"type": "commandExecution", "id": "exec-allow",
                "command": "/bin/bash -lc \"touch ok.txt\"",
                "commandActions": [{"type": "unknown", "command": "touch ok.txt"}],
                "cwd": "/x", "status": "inProgress"}}),
    ));
    s0.push(emit(json!({
        "id": 91,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": "thr-appr-1", "turnId": "t-appr-1", "itemId": "exec-allow",
            "startedAtMs": 1,
            "command": "/bin/bash -lc \"touch ok.txt\"",
            "commandActions": [{"type": "unknown", "command": "touch ok.txt"}],
            "cwd": "/x"
        }
    })));
    s0.push(expect(json!({"id": 91, "result": {"decision": "accept"}})));
    s0.push(codex_notify(
        "item/completed",
        json!({"threadId": "thr-appr-1", "turnId": "t-appr-1",
            "item": {"type": "commandExecution", "id": "exec-allow",
                "command": "/bin/bash -lc \"touch ok.txt\"",
                "commandActions": [{"type": "unknown", "command": "touch ok.txt"}],
                "cwd": "/x", "status": "completed", "exitCode": 0, "aggregatedOutput": ""}}),
    ));
    s0.push(codex_notify(
        "item/completed",
        json!({"threadId": "thr-appr-1", "turnId": "t-appr-1",
            "item": {"type": "agentMessage", "id": "m-allow", "text": "ALLOWED_OK"}}),
    ));
    s0.push(codex_usage("thr-appr-1", "t-appr-1", 10, 4));
    s0.push(codex_turn_completed("thr-appr-1", "t-appr-1"));
    harness.write_script("codex.ndjson.0", &s0);

    // Launch 1: expects decline
    let mut s1 = codex_start_handshake(("untrusted", "read-only"), "thr-appr-2");
    s1.extend(codex_turn_start("delete file", "t-appr-2"));
    s1.push(codex_notify(
        "item/started",
        json!({"threadId": "thr-appr-2", "turnId": "t-appr-2",
            "item": {"type": "commandExecution", "id": "exec-deny",
                "command": "/bin/bash -lc \"rm danger.txt\"",
                "commandActions": [{"type": "unknown", "command": "rm danger.txt"}],
                "cwd": "/x", "status": "inProgress"}}),
    ));
    s1.push(emit(json!({
        "id": 92,
        "method": "item/commandExecution/requestApproval",
        "params": {
            "threadId": "thr-appr-2", "turnId": "t-appr-2", "itemId": "exec-deny",
            "startedAtMs": 1,
            "command": "/bin/bash -lc \"rm danger.txt\"",
            "commandActions": [{"type": "unknown", "command": "rm danger.txt"}],
            "cwd": "/x"
        }
    })));
    s1.push(expect(json!({"id": 92, "result": {"decision": "decline"}})));
    s1.push(codex_notify(
        "item/completed",
        json!({"threadId": "thr-appr-2", "turnId": "t-appr-2",
            "item": {"type": "commandExecution", "id": "exec-deny",
                "command": "/bin/bash -lc \"rm danger.txt\"",
                "commandActions": [{"type": "unknown", "command": "rm danger.txt"}],
                "cwd": "/x", "status": "declined"}}),
    ));
    s1.push(codex_notify(
        "item/completed",
        json!({"threadId": "thr-appr-2", "turnId": "t-appr-2",
            "item": {"type": "agentMessage", "id": "m-deny", "text": "COMMAND_DECLINED"}}),
    ));
    s1.push(codex_usage("thr-appr-2", "t-appr-2", 10, 4));
    s1.push(codex_turn_completed("thr-appr-2", "t-appr-2"));
    harness.write_script("codex.ndjson.1", &s1);

    let mut client = harness.client(&[]);
    let snap = open(&mut client, json!({ "cwd": harness.cwd, "mode": "rules" })).await;
    let thread = snap.thread_id.0.clone();

    // Case 1: allow
    submit(&mut client, &thread, "run approvable").await;
    let (turn_id, approval_id, request) = next_approval(&mut client).await;
    match request {
        ApprovalRequest::Permission {
            actor,
            tool,
            values,
            ..
        } => {
            assert_eq!(actor.as_deref(), Some("ag1"));
            assert_eq!(tool, "bash");
            assert_eq!(values, vec!["touch ok.txt"]);
        }
        other => panic!("expected Permission approval, got {other:?}"),
    }
    submit_op(
        &mut client,
        &thread,
        Op::ApprovalResponse {
            approval_id,
            turn_id,
            decision: ApprovalDecision::AllowOnce,
        },
    )
    .await;
    // Wait for wakeup turn of ag1
    loop {
        let evs = client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        if evs.iter().any(|ev| matches!(
            &ev.event.event,
            EventKind::TurnCompleted { turn }
                if turn.items.iter().any(|i| matches!(i, Item::Custom { kind, .. } if kind == "runtime.notification"))
        )) {
            break;
        }
    }

    // Case 2: deny
    submit(&mut client, &thread, "run deniable").await;
    let (turn_id, approval_id, request) = next_approval(&mut client).await;
    match request {
        ApprovalRequest::Permission {
            actor,
            tool,
            values,
            ..
        } => {
            assert_eq!(actor.as_deref(), Some("ag2"));
            assert_eq!(tool, "bash");
            assert_eq!(values, vec!["rm danger.txt"]);
        }
        other => panic!("expected Permission approval, got {other:?}"),
    }
    submit_op(
        &mut client,
        &thread,
        Op::ApprovalResponse {
            approval_id,
            turn_id,
            decision: ApprovalDecision::Deny {
                reason: Some("not allowed".into()),
            },
        },
    )
    .await;
    loop {
        let evs = client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        if evs.iter().any(|ev| matches!(
            &ev.event.event,
            EventKind::TurnCompleted { turn }
                if turn.items.iter().any(|i| matches!(i, Item::Custom { kind, .. } if kind == "runtime.notification"))
        )) {
            break;
        }
    }

    let log = harness.codex_log();
    assert!(
        log.iter()
            .any(|l| l["id"] == 91 && l["result"]["decision"] == "accept")
    );
    assert!(
        log.iter()
            .any(|l| l["id"] == 92 && l["result"]["decision"] == "decline")
    );
    assert!(
        harness.codex_mismatches().is_empty(),
        "{:?}",
        harness.codex_mismatches()
    );

    client.finish().await;
}

#[tokio::test]
async fn cross_runtime_subagent_stop_reaps_process_and_send_resumes_after_restart() {
    let harness = Harness::new(
        vec![
            // Turn 1: launch hanging codex child ag1
            sse_tool(
                "call-hang",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "slow-worker",
                    "task": "hang forever"
                }),
            ),
            sse_text("launched slow worker"),
            // Turn 2: launch completing codex child ag2
            sse_tool(
                "call-ok",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "resumable",
                    "task": "first turn"
                }),
            ),
            sse_text("launched resumable"),
            // Wakeup for ag2
            sse_text("resumable finished first turn"),
            // Turn 3 (after app-server restart!): subagent_send to ag2
            sse_tool(
                "call-resume",
                "subagent_send",
                json!({
                    "to": "ag2",
                    "message": "second turn"
                }),
            ),
            sse_text("resumed ag2"),
            // Wakeup for ag2 resumed turn
            sse_text("ag2 finished second turn"),
        ],
        true,
        false,
    )
    .await;

    let hang_pid = harness.path("hang.pid");
    let hang_grandchild = harness.path("hang.gc.pid");
    let mut s0 = vec![
        json!({"self_pid": hang_pid.display().to_string()}),
        json!({"grandchild": hang_grandchild.display().to_string()}),
    ];
    s0.extend(codex_start_handshake(
        ("untrusted", "read-only"),
        "thr-hang",
    ));
    s0.extend(codex_turn_start("hang forever", "turn-hang"));
    s0.push(json!({"hang": true}));
    harness.write_script("codex.ndjson.0", &s0);

    let mut s1 = codex_start_handshake(("untrusted", "read-only"), CODEX_THREAD);
    s1.extend(codex_turn_start("first turn", "turn-r1"));
    s1.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": "turn-r1",
            "item": {"type": "agentMessage", "id": "m-r1", "text": "FIRST_OK"}}),
    ));
    s1.push(codex_usage(CODEX_THREAD, "turn-r1", 20, 6));
    s1.push(codex_turn_completed(CODEX_THREAD, "turn-r1"));
    harness.write_script("codex.ndjson.1", &s1);

    let mut s2 = codex_resume_handshake(CODEX_THREAD);
    s2.extend(codex_turn_start("second turn", "turn-r2"));
    s2.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": "turn-r2",
            "item": {"type": "agentMessage", "id": "m-r2", "text": "SECOND_OK"}}),
    ));
    s2.push(codex_usage(CODEX_THREAD, "turn-r2", 25, 8));
    s2.push(codex_turn_completed(CODEX_THREAD, "turn-r2"));
    harness.write_script("codex.ndjson.2", &s2);

    // Server instance 1
    let mut client = harness.client(&[]);
    let snap = open(&mut client, json!({ "cwd": harness.cwd })).await;
    let thread = snap.thread_id.0.clone();
    let session_path = snap.path.clone();

    // 1. Launch hanging child ag1 and wait until its pid file appears (process is running).
    submit(&mut client, &thread, "start hanging child").await;
    let _ = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !hang_grandchild.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(hang_pid.exists(), "fake-codex should have started");

    // Stop ag1 via CommandInput (same op as UI Stop button).
    submit_op(
        &mut client,
        &thread,
        Op::CommandInput {
            name: "subagents".into(),
            data: json!({ "stop": "ag1" }),
        },
    )
    .await;

    // Wait until SubagentsView marks ag1 Cancelled.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let evs = client
            .until(|e| matches!(e, EventKind::Extension { name, .. } if name == SUBAGENTS_EVENT))
            .await;
        if let Some(view) = parse_subagents_view(&evs)
            && view
                .records
                .iter()
                .flat_map(|r| &r.tasks)
                .any(|t| t.id == "ag1" && t.state == AgentState::Cancelled)
        {
            break;
        }
        assert!(Instant::now() < deadline, "ag1 did not become Cancelled");
    }

    #[cfg(unix)]
    {
        let p = pid_in(&hang_pid);
        let gc = pid_in(&hang_grandchild);
        assert!(
            gone_within(p, Duration::from_secs(5)).await,
            "fake-codex pid {p} still alive"
        );
        assert!(
            gone_within(gc, Duration::from_secs(5)).await,
            "grandchild pid {gc} still alive"
        );
    }

    // 2. Launch completing child ag2 and wait for wakeup.
    submit(&mut client, &thread, "start resumable child").await;
    let _ = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let _ = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let turns_before = read_subagent(&mut client, &thread, "ag2").await;
    assert_eq!(turns_before.len(), 1);

    // Close and completely restart app-server!
    client
        .ok("session/close", json!({ "thread_id": thread }))
        .await;
    client.finish().await;

    // Server instance 2: reopen by path (A5).
    let mut client2 = harness.client(&[]);
    let reopened = open(&mut client2, json!({ "path": session_path })).await;
    assert_eq!(reopened.thread_id.0, thread);
    let view_reopened = reopened
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            EventKind::Extension { name, data } if name == SUBAGENTS_EVENT => {
                serde_json::from_value::<SubagentsView>(data.clone()).ok()
            }
            _ => None,
        })
        .expect("SubagentsView restored after restart");
    let ag2 = view_reopened
        .records
        .iter()
        .flat_map(|r| &r.tasks)
        .find(|t| t.id == "ag2")
        .expect("ag2 restored");
    assert_eq!(ag2.runtime.as_deref(), Some("codex"));
    assert_eq!(ag2.output, "FIRST_OK");

    let turns_after = read_subagent(&mut client2, &thread, "ag2").await;
    assert_eq!(turns_after.len(), turns_before.len());
    assert_eq!(turns_after[0].items.len(), turns_before[0].items.len());

    // 3. subagent_send to ag2 after restart resumes original Codex thread!
    submit(&mut client2, &thread, "follow up ag2").await;
    let _ = client2
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let _ = client2
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let turns_resumed = read_subagent(&mut client2, &thread, "ag2").await;
    assert_eq!(turns_resumed.len(), 2);
    assert!(turns_resumed[1].items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "SECOND_OK"
    )));

    let log = harness.codex_log();
    assert!(
        log.iter()
            .any(|l| { l["method"] == "thread/resume" && l["params"]["threadId"] == CODEX_THREAD }),
        "expected thread/resume with {CODEX_THREAD} in log: {log:?}"
    );
    assert!(
        harness.codex_mismatches().is_empty(),
        "{:?}",
        harness.codex_mismatches()
    );

    client2.finish().await;
}

#[tokio::test]
async fn cross_runtime_subagent_rejects_unknown_unavailable_fork_and_keeps_native() {
    let harness = Harness::new(
        vec![
            // 1. Unknown runtime
            sse_tool(
                "call-unk",
                "subagent",
                json!({ "runtime": "does-not-exist", "task": "hi" }),
            ),
            // 2. Registered but unavailable (codex too old)
            sse_tool(
                "call-unavail",
                "subagent",
                json!({ "runtime": "codex", "task": "hi" }),
            ),
            // 3. fork: true with external runtime
            sse_tool(
                "call-fork",
                "subagent",
                json!({ "runtime": "codex", "fork": true, "task": "hi" }),
            ),
            // 4. Native subagent (no runtime) still works!
            sse_tool(
                "call-native",
                "subagent",
                json!({ "task": "native task", "background": false }),
            ),
            // Child native model answer
            sse_text("NATIVE_CHILD_OK"),
            // Parent final answer
            sse_text("ALL_CHECKED"),
        ],
        true,
        false,
    )
    .await;

    let mut client = harness.client(&[(FAKE_CODEX_VERSION, "0.100.0")]);
    let snap = open(&mut client, json!({ "cwd": harness.cwd })).await;
    let thread = snap.thread_id.0.clone();

    submit(&mut client, &thread, "run rejection checks").await;
    let events = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let results: Vec<(String, bool, String)> = events
        .iter()
        .filter_map(|ev| match &ev.event.event {
            EventKind::ItemCompleted {
                item:
                    Item::Known(KnownItem::ToolResult {
                        call_id,
                        output,
                        is_error,
                        ..
                    }),
                ..
            } => Some((
                call_id.0.clone(),
                *is_error,
                output["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )),
            _ => None,
        })
        .collect();

    let by_id = |id: &str| {
        results
            .iter()
            .find(|(cid, _, _)| cid == id)
            .unwrap_or_else(|| panic!("missing result for {id}: {results:?}"))
    };

    let (_, unk_err, unk_msg) = by_id("call-unk");
    assert!(*unk_err, "unknown runtime must error: {unk_msg}");
    assert!(unk_msg.contains("Unknown runtime"), "{unk_msg}");

    let (_, unavail_err, unavail_msg) = by_id("call-unavail");
    assert!(
        *unavail_err,
        "unavailable runtime must error: {unavail_msg}"
    );
    assert!(
        unavail_msg.contains("unavailable") && unavail_msg.contains("0.100.0"),
        "{unavail_msg}"
    );

    let (_, fork_err, fork_msg) = by_id("call-fork");
    assert!(
        *fork_err,
        "fork with external runtime must error: {fork_msg}"
    );
    assert!(fork_msg.contains("fork: true"), "{fork_msg}");

    let (_, nat_err, nat_msg) = by_id("call-native");
    assert!(!nat_err, "native subagent must succeed: {nat_msg}");
    assert!(nat_msg.contains("NATIVE_CHILD_OK"), "{nat_msg}");

    client.finish().await;
}

#[tokio::test]
async fn cross_runtime_subagent_chui_exec_dispatches_and_exits_cleanly() {
    let harness = Harness::new(
        vec![
            sse_tool(
                "call-exec-1",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "exec-codex",
                    "task": "compute answer"
                }),
            ),
            sse_text("dispatched in exec"),
            sse_text("EXEC_WAKEUP_DONE"),
        ],
        true,
        false,
    )
    .await;

    let pid_file = harness.path("exec_codex.pid");
    let mut steps = vec![json!({"self_pid": pid_file.display().to_string()})];
    steps.extend(codex_start_handshake(
        ("never", "danger-full-access"),
        "thr-exec-1",
    ));
    steps.extend(codex_turn_start("compute answer", "turn-exec-1"));
    steps.push(codex_notify(
        "item/completed",
        json!({"threadId": "thr-exec-1", "turnId": "turn-exec-1",
            "item": {"type": "agentMessage", "id": "m-exec", "text": "EXEC_CHILD_OK"}}),
    ));
    steps.push(codex_usage("thr-exec-1", "turn-exec-1", 18, 7));
    steps.push(codex_turn_completed("thr-exec-1", "turn-exec-1"));
    harness.write_script("codex.ndjson", &steps);

    let output = harness
        .exec_cmd("run codex subagent")
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "stderr: {stderr}\nstdout: {stdout}"
    );

    let events: Vec<Event> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events.iter().any(|e| matches!(
            &e.event,
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::ToolResult { output, .. }),
                ..
            } if output["structured_content"]["status"] == "async_launched"
        )),
        "expected async_launched in chui exec --json output"
    );
    assert!(
        events.iter().any(|e| matches!(
            &e.event,
            EventKind::TurnCompleted { turn }
                if turn.items.iter().any(|i| matches!(
                    i,
                    Item::Known(KnownItem::AssistantMessage { text, .. }) if text.contains("EXEC_WAKEUP_DONE")
                ))
        )),
        "expected wakeup turn completion in chui exec --json output"
    );
    assert!(
        harness.codex_mismatches().is_empty(),
        "{:?}",
        harness.codex_mismatches()
    );

    #[cfg(unix)]
    {
        let pid = pid_in(&pid_file);
        assert!(gone_within(pid, Duration::from_secs(5)).await);
    }
}

#[tokio::test]
async fn subagents_send_direct_does_not_wake_parent_and_set_plan_and_check_holder_work() {
    let harness = Harness::new(
        vec![
            sse_tool(
                "call-plan",
                "set_plan",
                json!({
                    "steps": [
                        { "title": "Spawn codex worker", "status": "completed" },
                        { "title": "Review result", "status": "in_progress", "owner": "ag1" }
                    ]
                }),
            ),
            sse_tool(
                "call-sub",
                "subagent",
                json!({
                    "runtime": "codex",
                    "name": "direct-worker",
                    "task": "first pass"
                }),
            ),
            sse_text("dispatched worker"),
            sse_text("parent wakeup after first pass"),
        ],
        true,
        false,
    )
    .await;

    let mut s0 = codex_start_handshake(("untrusted", "read-only"), CODEX_THREAD);
    s0.extend(codex_turn_start("first pass", "turn-d1"));
    s0.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": "turn-d1",
            "item": {"type": "agentMessage", "id": "m-d1", "text": "FIRST_PASS_OK"}}),
    ));
    s0.push(codex_usage(CODEX_THREAD, "turn-d1", 10, 4));
    s0.push(codex_turn_completed(CODEX_THREAD, "turn-d1"));
    harness.write_script("codex.ndjson.0", &s0);

    let mut s1 = codex_resume_handshake(CODEX_THREAD);
    s1.extend(codex_turn_start("user direct follow-up", "turn-d2"));
    s1.push(codex_notify(
        "item/completed",
        json!({"threadId": CODEX_THREAD, "turnId": "turn-d2",
            "item": {"type": "agentMessage", "id": "m-d2", "text": "DIRECT_FOLLOWUP_OK"}}),
    ));
    s1.push(codex_usage(CODEX_THREAD, "turn-d2", 12, 5));
    s1.push(codex_turn_completed(CODEX_THREAD, "turn-d2"));
    harness.write_script("codex.ndjson.1", &s1);

    let mut client = harness.client(&[]);
    let snap = open(&mut client, json!({ "cwd": harness.cwd })).await;
    let thread = snap.thread_id.0.clone();

    submit(&mut client, &thread, "plan and run worker").await;
    let turn1_evs = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(
        turn1_evs.iter().any(|ev| matches!(
            &ev.event.event,
            EventKind::Extension { name, data }
                if name == tiechui_protocol::PLAN_EVENT
                    && data["steps"].as_array().is_some_and(|s| s.len() == 2)
        )),
        "expected tiechui.plan extension event from native set_plan"
    );

    // Wait for first wakeup after background subagent completes.
    let _ = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let before_direct = read_subagent(&mut client, &thread, "ag1").await;
    assert_eq!(before_direct.len(), 1);

    // session/check_holder returns held_outside = false cleanly.
    let holder = client
        .ok("session/check_holder", json!({ "thread_id": thread }))
        .await;
    assert_eq!(holder["held_outside"], false);

    // subagents/send with wake_parent: false resumes child WITHOUT triggering a parent turn.
    let sent = client
        .ok(
            "subagents/send",
            json!({
                "thread_id": thread,
                "agent_id": "ag1",
                "message": "user direct follow-up",
                "wake_parent": false
            }),
        )
        .await;
    assert_eq!(sent["agent_id"], "ag1");
    assert_eq!(sent["status"], "resumed");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut turns_after = Vec::new();
    while Instant::now() < deadline {
        turns_after = read_subagent(&mut client, &thread, "ag1").await;
        if turns_after.len() >= 2
            && turns_after[1].items.iter().any(|i| matches!(
                i,
                Item::Known(KnownItem::AssistantMessage { text, .. }) if text.contains("DIRECT_FOLLOWUP_OK")
            ))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(
        turns_after.len(),
        2,
        "expected 2 turns in child session after subagents/send"
    );

    // Verify parent was NOT woken up after direct subagent follow-up (model request count stayed at 4).
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        harness.requests.lock().unwrap().len(),
        4,
        "direct user subagents/send with wake_parent=false must not auto-wake parent"
    );

    client.finish().await;
}
