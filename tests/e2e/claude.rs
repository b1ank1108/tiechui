#![allow(clippy::unwrap_used)]

mod client;
#[path = "claude/project_settings.rs"]
mod project_settings;
#[path = "claude/prompt_cache.rs"]
mod prompt_cache;
#[path = "support/runtime_e2e.rs"]
mod runtime_e2e;
#[path = "claude/runtime_limits.rs"]
mod runtime_limits;
#[path = "support/runtime_limits.rs"]
mod runtime_limits_support;
#[path = "claude/steer.rs"]
mod steer;
mod support;

use std::ops::Deref;
use std::path::Path;
use std::time::Duration;

use client::Client;
use runtime_e2e::{
    CLAUDE, RuntimeFixture, assert_script_followed, completed_status, effort_op, emit, entries,
    errors, event_errors, expect, init_git_repo_with_file, is_completed, known, listed,
    next_approval, open, permission_mode_of, recorded_efforts, session_state, snapshot, submit,
    submit_op, until_effort, until_error, until_model, until_turn_started, user_message_item_id,
};
#[cfg(unix)]
use runtime_e2e::{alive, gone_within, pid_in};
use serde_json::{Value, json};
use support::fake_runtime::{
    FAKE_CLAUDE_ENV_LOG, FAKE_CLAUDE_LOG, FAKE_CLAUDE_SCRIPT, FAKE_CLAUDE_VERSION,
};
use tiechui_protocol::app::{SessionEvent, Snapshot};
use tiechui_protocol::{
    ApprovalRequest, CommandInfo, CommandKind, DerivedReason, DerivedTurnMarker, EventKind, Item,
    KnownItem, ModelInfo, PERMISSION_MODE_EVENT, QueuePauseReason, RuntimeModelOptions,
    RuntimeOption, SubagentItem, SubagentState, SubagentStatus, TokenUsage, TurnId, TurnStatus,
};

const SESSION: &str = "fake-session";
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn handshake() -> Vec<Value> {
    initialize_with(json!({"commands": []}))
}

fn initialize_with(catalogue: Value) -> Vec<Value> {
    vec![
        expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": catalogue}})),
    ]
}

fn user_message(text: &str) -> Value {
    expect(json!({"type": "user", "message": {"role": "user",
        "content": [{"type": "text", "text": text}]}}))
}

fn frame(kind: &str, fields: Value) -> Value {
    let mut frame = json!({"type": kind, "session_id": SESSION, "parent_tool_use_id": null});
    frame
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    emit(frame)
}

fn system(subtype: &str, fields: Value) -> Value {
    let mut fields = fields;
    fields["subtype"] = json!(subtype);
    frame("system", fields)
}

fn stream(msg: &str, event: Value) -> Value {
    frame(
        "stream_event",
        json!({"event": event, "api_message_id": msg}),
    )
}

fn usage_json(input: u64, output: u64, read: u64, write: u64) -> Value {
    json!({"input_tokens": input, "output_tokens": output,
        "cache_read_input_tokens": read, "cache_creation_input_tokens": write})
}

fn message_start(msg: &str) -> Value {
    stream(
        msg,
        json!({"type": "message_start", "message": {"id": msg, "role": "assistant", "content": []}}),
    )
}

fn message_end(msg: &str, usage: Value, stop: &str) -> Vec<Value> {
    vec![
        stream(
            msg,
            json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": usage}),
        ),
        stream(msg, json!({"type": "message_stop"})),
    ]
}

fn streamed_block(msg: &str, index: u64, kind: &str, deltas: &[&str]) -> Vec<Value> {
    let (field, delta) = if kind == "text" {
        ("text", "text_delta")
    } else {
        ("thinking", "thinking_delta")
    };
    let mut steps = vec![stream(
        msg,
        json!({"type": "content_block_start", "index": index,
            "content_block": {"type": kind, field: ""}}),
    )];
    for text in deltas {
        steps.push(stream(
            msg,
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": delta, field: text}}),
        ));
    }
    steps.push(stream(
        msg,
        json!({"type": "content_block_stop", "index": index}),
    ));
    steps
}

/// A tool call as Claude sends it: a streamed `tool_use` block, then the `assistant` frame
/// carrying its complete input.
fn tool_use(msg: &str, index: u64, id: &str, name: &str, input: &Value) -> Vec<Value> {
    let text = input.to_string();
    let (head, tail) = text.split_at(text.len() / 2);
    vec![
        stream(
            msg,
            json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        ),
        stream(
            msg,
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": head}}),
        ),
        stream(
            msg,
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": tail}}),
        ),
        frame(
            "assistant",
            json!({"message": {"id": msg, "role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": name, "input": input}]}}),
        ),
        stream(msg, json!({"type": "content_block_stop", "index": index})),
    ]
}

fn tool_result(id: &str, content: Value, is_error: bool) -> Value {
    frame(
        "user",
        json!({"message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error}]}}),
    )
}

fn result_ok(text: &str) -> Value {
    frame(
        "result",
        json!({"subtype": "success", "is_error": false, "result": text,
            "terminal_reason": "completed"}),
    )
}

fn result_error(subtype: &str, errors: &[&str]) -> Value {
    frame(
        "result",
        json!({"subtype": subtype, "is_error": true, "result": null, "errors": errors,
            "terminal_reason": null}),
    )
}

fn recorded_script(frames: &str) -> Vec<Value> {
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(
        frames
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()),
    );
    steps
}

fn simple_turn(msg: &str, text: &str, usage: Value) -> Vec<Value> {
    let mut steps = vec![
        system("init", json!({"model": "claude-fake"})),
        message_start(msg),
    ];
    steps.extend(streamed_block(msg, 0, "text", &[text]));
    steps.extend(message_end(msg, usage, "end_turn"));
    steps.push(result_ok(text));
    steps
}

struct Fixture(RuntimeFixture);

impl Deref for Fixture {
    type Target = RuntimeFixture;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Fixture {
    fn new() -> Self {
        Self(RuntimeFixture::new(CLAUDE))
    }

    fn launches(&self) -> Vec<Vec<String>> {
        self.log()
            .iter()
            .filter_map(|line| line["argv"].as_array())
            .map(|argv| {
                argv.iter()
                    .map(|arg| arg.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|argv| argv != &["--version"])
            .collect()
    }
}

fn usages(events: &[SessionEvent]) -> Vec<TokenUsage> {
    events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::TokenUsageUpdated { last, .. } => Some(*last),
            _ => None,
        })
        .collect()
}

fn arg_after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter()
        .position(|arg| arg == flag)
        .and_then(|index| argv.get(index + 1))
        .map(String::as_str)
}

fn saved_claude_session_id(path: &str) -> String {
    fn find(value: &Value) -> Option<String> {
        match value {
            Value::Object(fields) => {
                if fields.get("custom_kind").and_then(Value::as_str) == Some("runtime.thread") {
                    return fields["data"]["id"].as_str().map(str::to_owned);
                }
                fields.values().find_map(find)
            }
            Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|line| find(&line))
        .next_back()
        .unwrap()
}

fn runtime_entry(list: &Value) -> &Value {
    runtime_e2e::runtime_entry(list, "claude")
}

#[tokio::test]
async fn the_probe_runs_only_version_and_reports_the_version_and_path() {
    let fixture = Fixture::new();
    fixture.script(vec![]);
    let mut client = fixture.client();
    let list = client.ok("runtimes/list", json!({})).await;
    let claude = runtime_entry(&list);
    assert_eq!(claude["label"], "Claude Code");
    assert_eq!(claude["available"], true, "{claude}");
    assert_eq!(claude["version"], "2.1.322");
    assert!(claude["path"].as_str().unwrap().ends_with(CLAUDE.bin_name));
    assert_eq!(claude["capabilities"]["steering"], "inject");
    for gated in [
        "branch",
        "fork",
        "rewind",
        "retry",
        "commands",
        "runtime_options",
        "model",
        "permissions",
    ] {
        assert_eq!(claude["capabilities"][gated], true, "{gated}");
    }
    for gated in ["thinking", "compact", "side_chat", "shell"] {
        assert_eq!(claude["capabilities"][gated], false, "{gated}");
    }
    let argv: Vec<_> = fixture
        .log()
        .iter()
        .filter_map(|line| line["argv"].as_array().cloned())
        .collect();
    assert!(
        !argv.is_empty() && argv.iter().all(|args| args == &[json!("--version")]),
        "{argv:?}"
    );
}

#[tokio::test]
async fn claude_older_than_the_minimum_is_unavailable_and_the_reason_names_both_versions() {
    let fixture = Fixture::new();
    fixture.script(vec![]);
    let mut client = fixture.client_with(&[(FAKE_CLAUDE_VERSION, "2.0.9")]);
    let list = client.ok("runtimes/list", json!({})).await;
    let claude = runtime_entry(&list);
    assert_eq!(claude["available"], false, "{claude}");
    assert_eq!(claude["version"], "2.0.9");
    let reason = claude["reason"].as_str().unwrap();
    assert!(
        reason.contains("2.0.9") && reason.contains("2.1.322"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_missing_claude_is_unavailable_with_a_reason() {
    let fixture = Fixture::new();
    std::fs::remove_dir_all(fixture.path("bin")).unwrap();
    std::fs::create_dir_all(fixture.path("bin")).unwrap();
    let mut client = fixture.client();
    let list = client.ok("runtimes/list", json!({})).await;
    let claude = runtime_entry(&list);
    assert_eq!(claude["available"], false);
    assert_eq!(claude["reason"], "claude is not on PATH");
}

#[tokio::test]
async fn a_turn_streams_text_and_thinking_maps_tools_counts_usage_once_and_ends_at_result() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("do it"));
    steps.extend([
        system("init", json!({"model": "claude-fake"})),
        system("status", json!({"status": "requesting"})),
        message_start("msg_1"),
    ]);
    steps.extend(streamed_block(
        "msg_1",
        0,
        "thinking",
        &["let me ", "think"],
    ));
    steps.extend(streamed_block("msg_1", 1, "text", &["I will ", "read."]));
    steps.extend(tool_use(
        "msg_1",
        2,
        "toolu_read",
        "Read",
        &json!({"file_path": "/work/a.txt", "offset": 3, "limit": 2}),
    ));
    steps.extend(tool_use(
        "msg_1",
        3,
        "toolu_bash",
        "Bash",
        &json!({"command": "ls", "description": "list"}),
    ));
    steps.extend(message_end(
        "msg_1",
        usage_json(2, 40, 1000, 300),
        "tool_use",
    ));
    steps.push(tool_result("toolu_read", json!("3\tx\n4\ty"), false));
    steps.push(tool_result("toolu_bash", json!("a.txt\nb.txt"), false));
    steps.push(system("status", json!({"status": "requesting"})));
    steps.push(message_start("msg_2"));
    steps.extend(tool_use(
        "msg_2",
        0,
        "toolu_write",
        "Write",
        &json!({"file_path": "/work/c.txt", "content": "hi\n"}),
    ));
    steps.extend(tool_use(
        "msg_2",
        1,
        "toolu_edit",
        "Edit",
        &json!({"file_path": "/work/c.txt", "old_string": "hi", "new_string": "yo", "replace_all": false}),
    ));
    steps.extend(message_end("msg_2", usage_json(2, 10, 1500, 0), "tool_use"));
    let repeated_message_delta = stream(
        "msg_2",
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
        "usage": usage_json(2, 10, 1500, 0)}),
    );
    steps.push(repeated_message_delta);
    steps.push(tool_result("toolu_write", json!("File created"), false));
    steps.push(tool_result(
        "toolu_edit",
        json!([{"type": "text", "text": "updated"}]),
        false,
    ));
    steps.push(message_start("msg_3"));
    steps.extend(streamed_block("msg_3", 0, "text", &["done"]));
    steps.extend(message_end("msg_3", usage_json(2, 5, 1700, 0), "end_turn"));
    let gap_before_result = json!({"sleep_ms": 300});
    steps.push(gap_before_result);
    steps.push(result_ok("done"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "do it", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));

    let items = known(&events);
    let find_call = |name: &str| {
        items
            .iter()
            .find_map(|item| match item {
                KnownItem::ToolCall {
                    name: n, arguments, ..
                } if n == name => Some(arguments.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {name} call in {items:?}"))
    };
    assert_eq!(
        find_call("read"),
        json!({"path": "/work/a.txt", "offset": 3, "limit": 2})
    );
    assert_eq!(find_call("bash"), json!({"command": "ls"}));
    assert_eq!(
        find_call("write"),
        json!({"path": "/work/c.txt", "content": "hi\n"})
    );
    assert_eq!(
        find_call("edit"),
        json!({"path": "/work/c.txt", "edits": [{"oldText": "hi", "newText": "yo"}]})
    );
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            KnownItem::ToolResult {
                call_id,
                output,
                is_error,
                ..
            } => Some((
                call_id.0.clone(),
                output["content"][0]["text"].as_str().unwrap().to_owned(),
                *is_error,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("toolu_read".to_owned(), "3\tx\n4\ty".to_owned(), false),
            ("toolu_bash".to_owned(), "a.txt\nb.txt".to_owned(), false),
            ("toolu_write".to_owned(), "File created".to_owned(), false),
            ("toolu_edit".to_owned(), "updated".to_owned(), false),
        ]
    );
    let texts: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            KnownItem::AssistantMessage { text, .. } => Some(text.as_str()),
            KnownItem::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["let me think", "I will read.", "done"]);

    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::ItemDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert!(deltas.concat().contains("let me think"), "{deltas:?}");
    assert!(deltas.concat().contains("I will read."), "{deltas:?}");

    let used = usages(&events);
    assert_eq!(used.len(), 3, "one usage per message id: {used:?}");
    assert_eq!(
        (
            used[0].input,
            used[0].output,
            used[0].cache_read,
            used[0].cache_write
        ),
        (2, 40, 1000, 300)
    );
    assert_eq!(used[1].output, 10);
    assert_eq!(used[2].output, 5);
    assert_script_followed(&fixture);
}

/// Frames of a real 2.1.322 turn (thinking summary, Write, Bash, Read, Edit, final text) as
/// recorded, with paths and signatures scrubbed and fixed test UUIDs.
async fn recorded_tools_turn(fixture: &Fixture) -> Vec<SessionEvent> {
    fixture.script(recorded_script(include_str!(
        "fixtures/claude-tools-turn.ndjson"
    )));
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await
}

#[tokio::test]
async fn native_turn_uses_only_the_last_live_root_assistant_uuid_of_each_turn() {
    let fixture = Fixture::new();
    let mut steps = recorded_script(include_str!("fixtures/claude-tools-turn.ndjson"));
    steps.extend([
        user_message("next"),
        frame(
            "assistant",
            json!({
                "isReplay": true, "uuid": "d93a4afa-b881-4ff7-b74c-a978433d5273",
                "message": {"role": "assistant", "content": []}
            }),
        ),
        frame(
            "assistant",
            json!({
                "parent_tool_use_id": "child", "uuid": "44b85a62-0fc8-49cb-b412-815adec1acd2",
                "message": {"role": "assistant", "content": []}
            }),
        ),
        result_ok(""),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    for text in ["go", "next"] {
        submit(&mut client, &opened.thread_id.0, text, "follow_up").await;
        let events = client.until(is_completed).await;
        assert_eq!(completed_status(&events), TurnStatus::Completed);
    }
    assert_eq!(
        runtime_e2e::recorded_native_turns(&opened.path),
        [
            json!({"thread": saved_claude_session_id(&opened.path),
                   "id": "a6a95337-7fac-4add-ac58-000000000010"}),
            Value::Null,
        ]
    );
}

const SECOND_UUID: &str = "45d597b0-a169-47d8-a69c-18377b285302";

fn native_turn(text: &str, uuid: &str) -> [Value; 3] {
    [
        user_message(text),
        frame(
            "assistant",
            json!({"uuid": uuid, "message": {"role": "assistant", "content": [
                {"type": "text", "text": "noted"}]}}),
        ),
        result_ok("noted"),
    ]
}

async fn send_turn(client: &mut Client, session: &Snapshot, text: &str) -> String {
    submit(client, &session.thread_id.0, text, "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    user_message_item_id(&events)
}

async fn three_turns(fixture: &Fixture) -> (Client, Snapshot, String, String) {
    let mut steps = handshake();
    steps.extend(native_turn("ALPHA", "45d597b0-a169-47d8-a69c-18377b285301"));
    steps.extend(native_turn("BRAVO", SECOND_UUID));
    steps.extend(native_turn(
        "CHARLIE",
        "45d597b0-a169-47d8-a69c-18377b285303",
    ));
    fixture.script_for_launch(0, steps);
    let mut client = fixture.client();
    let session = open(&mut client, fixture, None).await;
    send_turn(&mut client, &session, "ALPHA").await;
    let second = send_turn(&mut client, &session, "BRAVO").await;
    let third = send_turn(&mut client, &session, "CHARLIE").await;
    (client, session, second, third)
}

#[tokio::test]
async fn fork_branch_rewind() {
    let fixture = Fixture::new();
    fixture.script(handshake());
    let mut replacement = handshake();
    replacement.extend(native_turn(
        "edited",
        "45d597b0-a169-47d8-a69c-18377b285304",
    ));
    fixture.script_for_launch(2, replacement);
    let (mut client, source, second, third) = three_turns(&fixture).await;
    let id = saved_claude_session_id(&source.path);
    let at = json!({"thread_id": source.thread_id, "item_id": second});
    let fork = snapshot(client.ok("session/fork", at).await);
    let fork_id = saved_claude_session_id(&fork.path);
    assert_ne!(fork_id, id);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    let argv = &launches[1];
    assert_eq!(arg_after(argv, "--resume"), Some(id.as_str()));
    assert_eq!(arg_after(argv, "--resume-session-at"), Some(SECOND_UUID));
    assert!(argv.iter().any(|arg| arg == "--fork-session"));
    assert_eq!(arg_after(argv, "--session-id"), Some(fork_id.as_str()));

    let at = json!({"thread_id": source.thread_id, "item_id": third});
    client.ok("session/branch", at).await;
    let edited = send_turn(&mut client, &source, "edited").await;
    let at = json!({"thread_id": source.thread_id, "item_id": edited, "mode": "chat_only"});
    client.ok("session/rewind", at).await;
    let launches = fixture.launches();
    assert_eq!(launches.len(), 4);
    for argv in &launches[2..] {
        assert_eq!(arg_after(argv, "--resume"), Some(id.as_str()));
        assert_eq!(arg_after(argv, "--resume-session-at"), Some(SECOND_UUID));
        assert!(
            !argv
                .iter()
                .any(|arg| arg == "--fork-session" || arg == "--session-id")
        );
    }
    assert_eq!(saved_claude_session_id(&source.path), id);
    for session in [&source, &fork] {
        assert!(
            entries(&session.path, "custom")
                .iter()
                .all(|entry| entry["custom_kind"] != "runtime.handoff")
        );
    }
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn failed_fork_handshake_leaves_only_the_unchanged_source_session() {
    let fixture = Fixture::new();
    fixture.script_for_launch(
        1,
        vec![
            expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
            json!({"exit": 1}),
        ],
    );
    let (mut client, source, second, _) = three_turns(&fixture).await;
    let files = || {
        std::fs::read_dir(Path::new(&source.path).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let list = json!({"cwd": fixture.cwd});
    let sessions = client.ok("session/list", list.clone()).await;
    let before = std::fs::read(&source.path).unwrap();
    let before_files = files();

    let at = json!({"thread_id": source.thread_id, "item_id": second});
    let error = client.call("session/fork", at).await.unwrap_err();
    assert_eq!(error["message"], "claude exited");
    assert!(
        fixture.launches()[1]
            .iter()
            .any(|arg| arg == "--fork-session")
    );
    assert_eq!(std::fs::read(&source.path).unwrap(), before);
    assert_eq!(client.ok("session/list", list).await, sessions);
    assert_eq!(files(), before_files);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn respawn_after_revert_keeps_the_position_until_a_turn_completes() {
    let fixture = Fixture::new();
    let mut interrupted = handshake();
    interrupted.extend([
        user_message("interrupt"),
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        result_error("error_during_execution", &["interrupted"]),
        user_message("crash"),
        json!({"exit": 1}),
    ]);
    fixture.script_for_launch(1, interrupted);
    let mut retry = handshake();
    retry.extend(native_turn("retry", "45d597b0-a169-47d8-a69c-18377b285305"));
    fixture.script_for_launch(2, retry);
    fixture.script_for_launch(3, handshake());
    let (mut client, source, _, third) = three_turns(&fixture).await;
    let thread = &source.thread_id.0;
    let at = json!({"thread_id": thread, "item_id": third, "mode": "chat_only"});
    client.ok("session/rewind", at).await;

    submit(&mut client, thread, "interrupt", "follow_up").await;
    let turn = until_turn_started(&mut client).await;
    client.ok("session/submit", interrupt(thread, &turn)).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    submit(&mut client, thread, "crash", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    send_turn(&mut client, &source, "retry").await;
    submit_op(&mut client, thread, run_command_op("permissions", "auto")).await;
    client.until(switched_to("auto")).await;

    let launches = fixture.launches();
    assert_eq!(launches.len(), 4);
    let id = saved_claude_session_id(&source.path);
    for argv in &launches[1..] {
        assert_eq!(arg_after(argv, "--resume"), Some(id.as_str()));
    }
    assert_eq!(
        arg_after(&launches[2], "--resume-session-at"),
        Some(SECOND_UUID)
    );
    assert_eq!(arg_after(&launches[3], "--resume-session-at"), None);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn reopening_after_rewind_keeps_the_position_until_a_turn_completes() {
    let fixture = Fixture::new();
    fixture.script(handshake());
    let mut failed = handshake();
    failed.extend([user_message("try"), json!({"exit": 1})]);
    fixture.script_for_launch(3, failed);
    let mut retry = handshake();
    retry.extend(native_turn("retry", "45d597b0-a169-47d8-a69c-18377b285307"));
    fixture.script_for_launch(4, retry);
    let (mut client, source, _, third) = three_turns(&fixture).await;
    let id = saved_claude_session_id(&source.path);
    let thread = &source.thread_id.0;
    let at = json!({"thread_id": thread, "item_id": third, "mode": "chat_only"});
    let close = json!({"thread_id": thread});
    let reopen = json!({"path": source.path});
    client.ok("session/rewind", at).await;
    client.ok("session/close", close.clone()).await;
    assert!(client.finish().await.success());

    let mut client = fixture.client();
    client.ok("session/open", reopen.clone()).await;
    submit_op(&mut client, thread, run_command_op("permissions", "auto")).await;
    client.until(switched_to("auto")).await;
    submit(&mut client, thread, "try", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    client.ok("session/close", close.clone()).await;
    let session = snapshot(client.ok("session/open", reopen.clone()).await);
    send_turn(&mut client, &session, "retry").await;
    client.ok("session/close", close).await;
    client.ok("session/open", reopen).await;

    let launches = fixture.launches();
    assert_eq!(launches.len(), 6);
    for argv in &launches[2..5] {
        assert_eq!(arg_after(argv, "--resume"), Some(id.as_str()));
        assert_eq!(arg_after(argv, "--resume-session-at"), Some(SECOND_UUID));
    }
    assert_eq!(arg_after(&launches[5], "--resume"), Some(id.as_str()));
    assert_eq!(arg_after(&launches[5], "--resume-session-at"), None);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn native_revert_start_failure_returns_the_error_and_preserves_the_session() {
    let fixture = Fixture::new();
    let (mut client, source, _, third) = three_turns(&fixture).await;
    let id = saved_claude_session_id(&source.path);
    let reason = format!("No conversation found with session ID: {id}");
    fixture.script_for_launch(
        1,
        vec![
            expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
            result_error("error_during_execution", &[&reason]),
            json!({"exit": 1}),
        ],
    );
    let mut continued = handshake();
    continued.extend(native_turn(
        "continue",
        "45d597b0-a169-47d8-a69c-18377b285306",
    ));
    fixture.script_for_launch(2, continued);
    let before = std::fs::read(&source.path).unwrap();
    let at = json!({"thread_id": source.thread_id, "item_id": third, "mode": "chat_only"});
    let error = client.call("session/rewind", at).await.unwrap_err();
    assert_eq!(error["message"], reason);
    assert_eq!(std::fs::read(&source.path).unwrap(), before);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(arg_after(&launches[1], "--resume"), Some(id.as_str()));
    assert_eq!(
        arg_after(&launches[1], "--resume-session-at"),
        Some(SECOND_UUID)
    );

    send_turn(&mut client, &source, "continue").await;
    let launches = fixture.launches();
    assert_eq!(arg_after(&launches[2], "--resume"), Some(id.as_str()));
    assert_eq!(arg_after(&launches[2], "--resume-session-at"), None);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_fork_without_an_assistant_uuid_and_a_rewind_before_the_first_turn_start_fresh() {
    let fixture = Fixture::new();
    fixture.script(handshake());
    let mut steps = handshake();
    steps.extend(native_turn("first", "45d597b0-a169-47d8-a69c-18377b285301"));
    steps.extend([user_message("legacy"), result_ok("")]);
    fixture.script_for_launch(0, steps);
    let mut client = fixture.client();
    let source = open(&mut client, &fixture, None).await;
    let first = send_turn(&mut client, &source, "first").await;
    let last = send_turn(&mut client, &source, "legacy").await;
    let id = saved_claude_session_id(&source.path);

    let at = json!({"thread_id": source.thread_id, "item_id": last});
    let fork = snapshot(client.ok("session/fork", at).await);
    let handoff = entries(&fork.path, "custom")
        .into_iter()
        .find(|entry| entry["custom_kind"] == "runtime.handoff")
        .unwrap();
    assert_eq!(handoff["data"]["strategy"], "full_thread_summary");
    assert_eq!(handoff["data"]["covered_turns"], 2);

    let at = json!({"thread_id": source.thread_id, "item_id": first, "mode": "chat_only"});
    client.ok("session/rewind", at).await;
    let launches = fixture.launches();
    assert_eq!(launches.len(), 3);
    for (argv, session) in launches[1..].iter().zip([&fork, &source]) {
        let new_id = saved_claude_session_id(&session.path);
        assert_ne!(new_id, id);
        assert_eq!(arg_after(argv, "--session-id"), Some(new_id.as_str()));
        assert_eq!(arg_after(argv, "--resume"), None);
    }
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_recorded_turn_maps_like_the_synthetic_ones() {
    let fixture = Fixture::new();
    let events = recorded_tools_turn(&fixture).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    let items = known(&events);
    let calls: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            KnownItem::ToolCall { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["write", "bash", "read", "edit"]);
    let results = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                KnownItem::ToolResult {
                    is_error: false,
                    ..
                }
            )
        })
        .count();
    assert_eq!(results, 4);
    assert!(items.iter().any(|item| matches!(item,
        KnownItem::Thinking { text, .. } if text.contains("make the edit"))));
    assert!(items.iter().any(|item| matches!(item,
        KnownItem::AssistantMessage { text, .. } if text == "done")));
}

/// The values are the recording's `message_delta` totals, and the 1 h cache write of the
/// message's `message_start`, the only frame that breaks the write down.
#[tokio::test]
async fn a_recorded_turn_reports_each_messages_usage_with_its_one_hour_cache_write() {
    let fixture = Fixture::new();
    let events = recorded_tools_turn(&fixture).await;
    let recorded = |output, cache_read, cache_write, reasoning, cache_write_1h| TokenUsage {
        input: 2,
        output,
        cache_read,
        cache_write,
        reasoning,
        cache_write_1h,
        cost_nano_usd: None,
    };
    assert_eq!(
        usages(&events),
        [
            recorded(188, 10624, 11663, 0, 11663),
            recorded(282, 22287, 2165, 187, 2165),
            recorded(143, 24452, 318, 0, 318),
            recorded(3, 24770, 246, 0, 246),
        ]
    );
}

async fn assert_answered_with_an_error(request_id: &str, request: Value) {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend([
        emit(json!({"type": "control_request", "request_id": request_id, "request": request})),
        expect(json!({"type": "control_response", "response": {
            "subtype": "error", "request_id": request_id}})),
    ]);
    steps.extend(simple_turn("msg_1", "ok", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn control_requests_without_a_mapping_are_answered_so_claude_never_waits() {
    assert_answered_with_an_error(
        "hook-1",
        json!({"subtype": "hook_callback", "callback_id": "x"}),
    )
    .await;
}

#[tokio::test]
async fn a_control_request_that_does_not_parse_is_answered_so_claude_never_waits() {
    let description_not_a_string = json!({"subtype": "can_use_tool", "tool_name": "Bash",
        "input": {"command": "ls"}, "description": 7, "permission_suggestions": [],
        "tool_use_id": "toolu_ls"});
    assert_answered_with_an_error("perm-odd", description_not_a_string).await;
}

/// A `can_use_tool` request as Claude 2.1.322 sends it (recorded shape).
fn can_use_tool(request_id: &str, tool: &str, input: &Value, tool_use_id: &str) -> Value {
    can_use_tool_suggesting(request_id, tool, input, tool_use_id, json!([]))
}

fn can_use_tool_suggesting(
    request_id: &str,
    tool: &str,
    input: &Value,
    tool_use_id: &str,
    suggestions: Value,
) -> Value {
    emit(
        json!({"type": "control_request", "request_id": request_id, "request": {
        "subtype": "can_use_tool", "tool_name": tool, "display_name": tool, "input": input,
        "description": tool, "permission_suggestions": suggestions, "tool_use_id": tool_use_id}}),
    )
}

fn expect_permission_answer(request_id: &str, response: Value) -> Value {
    expect(json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request_id, "response": response}}))
}

/// The alternatives 2.1.322 suggests for a command that writes a file in the workspace.
fn bash_suggestions(command: &str) -> Value {
    json!([
        {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": command}],
            "behavior": "allow", "destination": "localSettings"},
        {"type": "addDirectories", "directories": ["/work"], "destination": "session"},
        {"type": "setMode", "mode": "acceptEdits", "destination": "session"},
    ])
}

fn reply(msg: &str, text: &str) -> Vec<Value> {
    let mut steps = vec![message_start(msg)];
    steps.extend(streamed_block(msg, 0, "text", &[text]));
    steps.extend(message_end(msg, usage_json(1, 1, 0, 0), "end_turn"));
    steps.push(result_ok(text));
    steps
}

fn tool_message(msg: &str, id: &str, name: &str, input: &Value) -> Vec<Value> {
    let mut steps = vec![message_start(msg)];
    steps.extend(tool_use(msg, 0, id, name, input));
    steps
}

#[cfg(all(unix, feature = "workspace"))]
#[tokio::test]
async fn github_only_a_successful_branch_update_links_claude_to_the_existing_pr() {
    let fixture = Fixture::new();
    support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr list --repo acme/toys --head feature/a --state open --json '*)
    echo '[{"number":9,"title":"Open","headRefName":"feature/a","headRefOid":"abc1234567890123456789012345678901234567","url":"https://github.com/acme/toys/pull/9","additions":1,"deletions":0,"isCrossRepository":false}]' ;;
  *) exit 1 ;;
esac
"#,
    );
    let link = "https://github.com/acme/toys/pull/31";
    let update = "To git@github.com:Acme/toys.git\n   1234567..abc1234  HEAD -> feature/a";
    let mut steps = handshake();
    steps.push(user_message(link));
    for (index, (command, output, error)) in [
        ("gh pr view 31", link, false),
        ("gh pr create --fill", link, true),
        ("echo 'gh pr create'", link, false),
        ("git push --dry-run origin HEAD:feature/a", update, false),
        ("git push origin HEAD:feature/a", update, true),
        (
            "git push origin HEAD:feature/a",
            "Everything up-to-date",
            false,
        ),
        ("git push origin HEAD:feature/a", update, false),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("toolu_{index}");
        let msg = format!("msg_{index}");
        steps.extend(tool_message(&msg, &id, "Bash", &json!({"command":command})));
        steps.extend(message_end(&msg, usage_json(1, 1, 0, 0), "tool_use"));
        steps.push(tool_result(&id, json!(output), error));
    }
    steps.extend(reply("done", link));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, link, "follow_up").await;
    let events = client.until(is_completed).await;
    let EventKind::TurnCompleted { turn } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    let events = tokio::time::timeout(
        Duration::from_secs(5),
        client.until(|e| {
            matches!(e,
                EventKind::Extension { name, .. } if name == "tiechui.github.pull_request"
            )
        }),
    )
    .await
    .expect("missing push attribution");
    let EventKind::Extension { data, .. } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(data["action"], "pushed");
    assert_eq!(data["turn_id"], turn.id.0);
    assert_eq!(data["pr"]["number"], 9);
    assert_eq!(
        data["pr"]["info"]["head_sha"],
        "abc1234567890123456789012345678901234567"
    );
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert_eq!(
        snap.events
            .iter()
            .filter(|e| matches!(&e.event,
                EventKind::Extension { name, .. } if name == "tiechui.github.pull_request"
            ))
            .count(),
        1
    );
    let queries = std::fs::read_to_string(fixture.path("gh-queries")).unwrap();
    assert_eq!(
        queries.lines().filter(|q| q.starts_with("pr ")).count(),
        1,
        "{queries}"
    );
    assert_script_followed(&fixture);
}

async fn answer(client: &mut Client, thread: &str, approval: &str, decision: Value) {
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "approval_response",
                "approval_id": approval, "decision": decision}}),
        )
        .await;
}

fn responses_to(fixture: &Fixture, request_id: &str) -> Vec<Value> {
    fixture
        .received()
        .into_iter()
        .filter(|line| {
            line["type"] == "control_response" && line["response"]["request_id"] == request_id
        })
        .map(|line| line["response"]["response"].clone())
        .collect()
}

fn resolved(events: &[SessionEvent], approval: &str) -> Option<usize> {
    events.iter().position(|e| {
        matches!(&e.event.event,
        EventKind::ApprovalResolved { approval_id } if approval_id.0 == approval)
    })
}

fn tool_calls_with_id(events: &[SessionEvent], id: &str) -> usize {
    known(events)
        .iter()
        .filter(|item| matches!(item, KnownItem::ToolCall { id: call, .. } if call.0 == id))
        .count()
}

#[tokio::test]
async fn builtin_mcp_set_plan_persists_in_the_calling_session_before_replying() {
    let fixture = Fixture::new();
    let input = json!({"command":"echo SHOULD_NOT_ARRIVE"});
    let mut script = handshake();
    script.push(user_message("go"));
    script.extend(tool_message("msg-1", "call-1", "Bash", &input));
    script.push(can_use_tool("perm-1", "Bash", &input, "call-1"));
    script.push(expect_permission_answer(
        "perm-1",
        json!({"behavior":"allow"}),
    ));
    script.extend(message_end("msg-1", usage_json(1, 1, 0, 0), "tool_use"));
    script.push(tool_result("call-1", json!("done"), false));
    script.extend(reply("msg-2", "done"));
    fixture.script_for_launch(0, script);
    fixture.script_for_launch(1, handshake());
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("manual")).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "go", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    let launch_argv = &fixture.launches()[0];
    let mcp_config_path = std::path::PathBuf::from(arg_after(launch_argv, "--mcp-config").unwrap());
    assert_eq!(
        mcp_config_path.parent(),
        Some(fixture.path("home").join("run").as_path()),
        "MCP config must live under $TIECHUI_HOME/run: {}",
        mcp_config_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&mcp_config_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o600);
    }
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(&mcp_config_path).unwrap()).unwrap();
    let mcp = &config["mcpServers"]["tiechui"];
    let auth_header = mcp["headers"]["Authorization"].as_str().unwrap();
    let bearer_token = auth_header.strip_prefix("Bearer ").unwrap();
    assert!(
        !launch_argv
            .iter()
            .any(|arg| arg.contains(bearer_token) || arg.contains("Authorization")),
        "bearer token must never appear in claude argv: {launch_argv:?}"
    );
    let http = reqwest::Client::new();
    let set_plan = async |id, arguments: Value| {
        let reply: Value = http
            .post(mcp["url"].as_str().unwrap())
            .header("Authorization", auth_header)
            .json(&json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"set_plan","arguments":arguments}
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"].clone()
    };
    let first = set_plan(
        1,
        json!({
            "note": "Cross-runtime plan",
            "steps": [
                {"title": "Inspect schema", "status": "completed"},
                {"title": "Implement MCP", "status": "in_progress", "owner": "ag1"}
            ]
        }),
    )
    .await;
    let result = set_plan(
        2,
        json!({
            "note":"Checks",
            "steps":[
                {"title":"Build","status":"completed"},
                {"title":"Test","status":"in_progress","active_form":"Running tests"},
                {"title":"Test","status":"pending"},
                {"title":"Publish","status":"skipped"},
                {"title":"Deploy","status":"failed"}
            ]
        }),
    )
    .await;
    assert_eq!(
        result["content"][0]["text"],
        "Plan updated: 1/5 steps completed."
    );
    let view = &result["structuredContent"];
    assert_eq!(view["source"], "set_plan");
    assert_eq!(view["explanation"], "Checks");
    assert!(view.get("agent_id").is_none());
    assert_eq!(view["steps"][1]["active_form"], "Running tests");
    assert_eq!(view["steps"][1]["id"], "p2");
    assert_eq!(view["steps"][2]["id"], "p3");
    let saved: Vec<_> = entries(&opened.path, "custom")
        .into_iter()
        .filter(|entry| entry["custom_kind"] == tiechui_protocol::PLAN_EVENT)
        .map(|entry| entry["data"].clone())
        .collect();
    assert_eq!(
        saved,
        [first["structuredContent"].clone(), view.clone()],
        "session log at MCP acknowledgement"
    );
    assert_eq!(saved[0]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(saved[0]["steps"][1]["owner"], "ag1");
    assert!(saved[0].get("agent_id").is_none());
    answer(&mut client, thread, &approval, json!({"kind":"allow_once"})).await;
    let events = client.until(is_completed).await;
    assert!(events.iter().any(
        |e| matches!(&e.event.event, EventKind::Extension { name, data }
        if name == tiechui_protocol::PLAN_EVENT && data == view)
    ));
    assert!(client.finish().await.success());
    assert!(
        !mcp_config_path.exists(),
        "MCP config temp file must be removed when session closes: {}",
        mcp_config_path.display()
    );
    let mut client = fixture.client();
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert!(
        reopened
            .events
            .iter()
            .any(|e| matches!(&e.event, EventKind::Extension { name, data }
        if name == tiechui_protocol::PLAN_EVENT && data == view))
    );
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_permission_request_waits_on_its_tool_step_and_allowing_writes_the_input_back() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch approved.txt", "description": "Create approved.txt"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
    steps.extend([
        can_use_tool_suggesting(
            "perm-1",
            "Bash",
            &input,
            "toolu_touch",
            bash_suggestions("touch approved.txt"),
        ),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": input}),
        ),
    ]);
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "tool_use"));
    steps.push(tool_result(
        "toolu_touch",
        json!("(Bash completed with no output)"),
        false,
    ));
    steps.extend(reply("msg_2", "created"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (seen, approval, request) = next_approval(&mut client).await;
    assert!(approval.starts_with("claude-"), "{approval}");
    assert_eq!(
        tool_calls_with_id(&seen, "toolu_touch"),
        1,
        "the step the card waits on exists before it"
    );
    let ApprovalRequest::Permission {
        actor,
        call_id,
        tool,
        arguments,
        values,
        session_patterns,
        origin,
        ..
    } = request
    else {
        panic!("{request:?}");
    };
    assert_eq!(actor, None);
    assert_eq!(call_id, "toolu_touch");
    assert_eq!(tool, "bash");
    assert_eq!(arguments, json!({"command": "touch approved.txt"}));
    assert_eq!(values, ["touch approved.txt"]);
    assert_eq!(session_patterns, ["Bash(touch approved.txt)"]);
    assert_eq!(origin, "claude");

    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "allow_once"}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(resolved(&events, &approval).is_some());
    assert_script_followed(&fixture);
    let sent = responses_to(&fixture, "perm-1");
    assert_eq!(
        sent,
        [json!({"behavior": "allow", "updatedInput": input})],
        "allowing once grants nothing more"
    );
}

#[tokio::test]
async fn denying_writes_the_reason_back_so_claude_sees_it() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch denied.txt"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
    steps.extend([
        can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "deny", "message": "not that file"}),
        ),
    ]);
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "tool_use"));
    steps.push(tool_result("toolu_touch", json!("not that file"), true));
    let second = json!({"command": "touch other.txt"});
    steps.extend(tool_message("msg_2", "toolu_other", "Bash", &second));
    steps.extend([
        can_use_tool("perm-2", "Bash", &second, "toolu_other"),
        expect_permission_answer("perm-2", json!({"behavior": "deny"})),
    ]);
    steps.push(tool_result("toolu_other", json!("denied"), true));
    steps.extend(reply("msg_3", "skipped"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "deny", "reason": "not that file"}),
    )
    .await;
    let (_, approval, _) = next_approval(&mut client).await;
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "deny", "reason": null}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_script_followed(&fixture);
    assert_eq!(
        responses_to(&fixture, "perm-1"),
        [json!({"behavior": "deny", "message": "not that file"})]
    );
    let without_reason = responses_to(&fixture, "perm-2");
    assert!(
        without_reason[0]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "{without_reason:?}"
    );
}

#[tokio::test]
async fn allowing_for_the_session_grants_claudes_suggestions_for_this_session_only() {
    let fixture = Fixture::new();
    let bash = json!({"command": "touch a.txt"});
    let write = json!({"file_path": "/work/b.txt", "content": "b\n"});
    let early = json!({"file_path": "/work/c.txt", "content": "c\n"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    let narrowest_rule_for_session = json!({"type": "addRules",
        "rules": [{"toolName": "Bash", "ruleContent": "touch a.txt"}],
        "behavior": "allow", "destination": "session"});
    steps.extend(tool_message("msg_1", "toolu_bash", "Bash", &bash));
    steps.extend([
        can_use_tool_suggesting(
            "perm-1",
            "Bash",
            &bash,
            "toolu_bash",
            bash_suggestions("touch a.txt"),
        ),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": bash,
                "updatedPermissions": [narrowest_rule_for_session]}),
        ),
        tool_result("toolu_bash", json!(""), false),
    ]);
    steps.extend(tool_message("msg_2", "toolu_write", "Write", &write));
    steps.extend([
        // The suggestion 2.1.322 sends for a file write.
        can_use_tool_suggesting(
            "perm-2",
            "Write",
            &write,
            "toolu_write",
            json!([{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]),
        ),
        expect_permission_answer(
            "perm-2",
            json!({"behavior": "allow", "updatedInput": write, "updatedPermissions": [
                {"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}),
        ),
        tool_result("toolu_write", json!("File created"), false),
    ]);
    let request_before_its_assistant_frame = [
        message_start("msg_3"),
        can_use_tool("perm-3", "Write", &early, "toolu_early"),
        expect_permission_answer(
            "perm-3",
            json!({"behavior": "allow", "updatedInput": early}),
        ),
    ];
    steps.extend(request_before_its_assistant_frame);
    steps.extend(tool_use("msg_3", 0, "toolu_early", "Write", &early));
    steps.push(tool_result("toolu_early", json!("File created"), false));
    steps.extend(reply("msg_4", "done"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let session = json!({"kind": "allow_session", "both_directions": false});
    let mut seen = Vec::new();
    let mut patterns = Vec::new();
    for _ in 0..3 {
        let (events, approval, request) = next_approval(&mut client).await;
        seen.extend(events);
        let ApprovalRequest::Permission {
            session_patterns,
            call_id,
            tool,
            values,
            ..
        } = request
        else {
            panic!("{request:?}");
        };
        assert_eq!(tool_calls_with_id(&seen, &call_id), 1, "{call_id}");
        patterns.push((tool, values, session_patterns));
        answer(&mut client, &thread, &approval, session.clone()).await;
    }
    let events = client.until(is_completed).await;
    seen.extend(events);
    assert_eq!(completed_status(&seen), TurnStatus::Completed);
    assert_script_followed(&fixture);
    assert_eq!(
        patterns,
        [
            (
                "bash".to_owned(),
                vec!["touch a.txt".to_owned()],
                vec!["Bash(touch a.txt)".to_owned()]
            ),
            (
                "write".to_owned(),
                vec!["/work/b.txt".to_owned()],
                vec!["acceptEdits".to_owned()]
            ),
            ("write".to_owned(), vec!["/work/c.txt".to_owned()], vec![]),
        ]
    );
    assert_eq!(
        tool_calls_with_id(&seen, "toolu_early"),
        1,
        "the later assistant frame does not repeat the call"
    );
    assert_eq!(
        responses_to(&fixture, "perm-3"),
        [json!({"behavior": "allow", "updatedInput": early})],
        "with nothing to grant, allowing for the session allows once"
    );
}

#[tokio::test]
async fn ask_user_question_becomes_question_cards_and_the_answers_go_back_in_the_input() {
    let fixture = Fixture::new();
    let input = json!({"questions": [
        {"question": "Which color?", "header": "Color", "multiSelect": false, "options": [
            {"label": "Red", "description": "warm"}, {"label": "Blue", "description": "cool"}]},
        {"question": "Which extras?", "header": "Extras", "multiSelect": true, "options": [
            {"label": "Tests", "description": "add tests"},
            {"label": "Docs", "description": "add docs"}]},
    ]});
    let mut answered = input.clone();
    answered["answers"] = json!({"Which color?": "Blue", "Which extras?": "Tests, Docs"});
    let mut steps = handshake();
    steps.push(user_message("ask me"));
    steps.extend(tool_message(
        "msg_1",
        "toolu_ask",
        "AskUserQuestion",
        &input,
    ));
    steps.extend([
        can_use_tool("perm-1", "AskUserQuestion", &input, "toolu_ask"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": answered}),
        ),
        tool_result(
            "toolu_ask",
            json!("User has answered your questions: \"Which color?\"=\"Blue\""),
            false,
        ),
    ]);
    steps.extend(reply("msg_2", "You picked Blue"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "ask me", "follow_up").await;
    let (_, approval, request) = next_approval(&mut client).await;
    let ApprovalRequest::Questions { questions } = request else {
        panic!("{request:?}");
    };
    let shown: Vec<_> = questions
        .iter()
        .map(|q| {
            let labels: Vec<_> = q
                .options
                .iter()
                .flatten()
                .map(|o| (o.label.as_str(), o.description.as_str()))
                .collect();
            (q.header.as_str(), q.question.as_str(), labels)
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                "Color",
                "Which color?",
                vec![("Red", "warm"), ("Blue", "cool")]
            ),
            (
                "Extras",
                "Which extras?",
                vec![("Tests", "add tests"), ("Docs", "add docs")]
            ),
        ]
    );
    let answers: serde_json::Map<String, Value> = questions
        .iter()
        .zip([json!(["Blue"]), json!(["Tests", "Docs"])])
        .map(|(q, picked)| (q.id.clone(), json!({"answers": picked})))
        .collect();
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "accept", "content": {"answers": answers}}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_script_followed(&fixture);
    assert_eq!(
        responses_to(&fixture, "perm-1"),
        [json!({"behavior": "allow", "updatedInput": answered})]
    );
}

fn desktop_card_text(arguments: &Value, values: &[String]) -> String {
    arguments["command"]
        .as_str()
        .map_or_else(|| values.join(" "), str::to_owned)
}

#[tokio::test]
async fn claude_questions_and_plan_reviews_settle_once_and_reopen_without_pending_cards() {
    let fixture = Fixture::new();
    let question = json!({"questions":[{"header":"Build","question":"Which build?",
        "multiSelect":false,"options":[{"label":"Debug","description":"Fast"},{"label":"Release","description":"Optimized"}]}]});
    let mut answered = question.clone();
    answered["answers"] = json!({"Which build?":"Release"});
    let plan = json!({"plan":"Build locally"});
    let cases = [
        (
            "ask",
            "AskUserQuestion",
            &question,
            json!({"kind":"accept","content":{"answers":{"q1":{"answers":["Release"]}}}}),
            json!({"behavior":"allow","updatedInput":answered}),
        ),
        (
            "skip",
            "AskUserQuestion",
            &question,
            json!({"kind":"deny","reason":"skip this one"}),
            json!({"behavior":"deny","message":"skip this one"}),
        ),
        (
            "revise",
            "ExitPlanMode",
            &plan,
            json!({"kind":"deny","reason":"add tests"}),
            json!({"behavior":"deny","message":"add tests"}),
        ),
        (
            "proceed",
            "ExitPlanMode",
            &plan,
            json!({"kind":"allow_once"}),
            json!({"behavior":"allow","updatedInput":plan}),
        ),
    ];
    let mut steps = ultracode_handshake(applied("xhigh", true));
    steps.push(user_message("review"));
    for (id, tool, input, _, expected) in &cases {
        let call = format!("call-{id}");
        steps.extend(tool_message(id, &call, tool, input));
        let request = can_use_tool(id, tool, input, &call);
        steps.extend([
            request.clone(),
            request,
            system(
                "commands_changed",
                json!({"commands":[listed_command(id,"ready","")]}),
            ),
            expect_permission_answer(id, expected.clone()),
            tool_result(&call, json!(id), expected["behavior"] == "deny"),
        ]);
    }
    steps.extend(reply("done", "reviewed"));
    fixture.script_for_launch(0, steps);
    fixture.script_for_launch(1, ultracode_handshake(applied("xhigh", true)));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "review", "follow_up").await;
    let mut requested = Vec::new();
    let mut stream = Vec::new();
    for (id, tool, _, decision, _) in &cases {
        let events = client
            .until(|kind| {
                matches!(kind, EventKind::CommandsUpdated { commands }
                    if commands.iter().any(|command| command.name == *id))
            })
            .await;
        let cards: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.event.event {
                EventKind::ApprovalRequested {
                    approval_id,
                    request,
                    ..
                } => Some((approval_id, request)),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 1, "{id} must have one pending card");
        let (approval, request) = cards[0];
        match request {
            ApprovalRequest::Questions { questions } => {
                assert_eq!(*tool, "AskUserQuestion");
                assert_eq!(questions[0].question, "Which build?");
            }
            ApprovalRequest::Permission {
                call_id, surface, ..
            } => {
                assert_eq!(*tool, "ExitPlanMode");
                assert_eq!(surface, "plan");
                assert_eq!(call_id, &format!("call-{id}"));
            }
            _ => panic!("unexpected card: {request:?}"),
        }
        requested.push(approval.clone());
        answer(&mut client, thread, &approval.0, decision.clone()).await;
        answer(&mut client, thread, &approval.0, json!({"kind":"cancel"})).await;
        stream.extend(events);
    }
    stream.extend(client.until(is_completed).await);
    let resolved: Vec<_> = stream
        .into_iter()
        .filter_map(|event| match event.event.event {
            EventKind::ApprovalResolved { approval_id } => Some(approval_id),
            _ => None,
        })
        .collect();
    assert_eq!(resolved, requested);
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert!(
        !reopened
            .events
            .iter()
            .any(|e| matches!(e.event, EventKind::ApprovalRequested { .. }))
    );
    let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
        panic!("missing thread")
    };
    assert_eq!(thread.turns.len(), 1);
    for (id, _, _, _, expected) in cases {
        assert_eq!(responses_to(&fixture, id), std::slice::from_ref(&expected));
        let call = format!("call-{id}");
        let items = &thread.turns[0].items;
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, Item::Known(KnownItem::ToolCall { id, .. }) if id.0 == call))
                .count(),
            1
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item,
                    Item::Known(KnownItem::ToolResult { call_id, is_error, .. })
                    if call_id.0 == call && *is_error == (expected["behavior"] == "deny")
                ))
                .count(),
            1
        );
    }
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_plan_is_shown_in_full_and_both_rejecting_and_approving_let_claude_continue() {
    let fixture = Fixture::new();
    let enter = json!({});
    let first = json!({"plan": "# Plan\n\n1. Create a.txt\n2. Run the tests"});
    let second = json!({"plan": "# Plan\n\n1. Create a.txt\n2. Run the tests\n3. Update docs"});
    // As 2.1.322 does it: entering plan mode asks nothing, and the request to leave it carries
    // an empty input, the plan being only in the `tool_use` block before it.
    let exit_plan = |request_id: &str, tool_use_id: &str| {
        emit(
            json!({"type": "control_request", "request_id": request_id, "request": {
            "subtype": "can_use_tool", "tool_name": "ExitPlanMode", "display_name": "ExitPlanMode",
            "input": {}, "tool_use_id": tool_use_id, "requires_user_interaction": true}}),
        )
    };
    let mut steps = handshake();
    steps.push(user_message("plan first"));
    steps.extend(tool_message(
        "msg_1",
        "toolu_enter",
        "EnterPlanMode",
        &enter,
    ));
    steps.push(tool_result(
        "toolu_enter",
        json!("Entered plan mode."),
        false,
    ));
    steps.extend(tool_message("msg_2", "toolu_plan1", "ExitPlanMode", &first));
    steps.extend([
        exit_plan("perm-1", "toolu_plan1"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "deny", "message": "Also update the docs"}),
        ),
        tool_result("toolu_plan1", json!("Also update the docs"), true),
    ]);
    steps.extend(tool_message(
        "msg_3",
        "toolu_plan2",
        "ExitPlanMode",
        &second,
    ));
    steps.extend([
        exit_plan("perm-2", "toolu_plan2"),
        expect_permission_answer("perm-2", json!({"behavior": "allow", "updatedInput": {}})),
        tool_result(
            "toolu_plan2",
            json!("User has approved exiting plan mode. You can now proceed."),
            false,
        ),
    ]);
    steps.extend(reply("msg_4", "Starting on the plan"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "plan first", "follow_up").await;

    let mut plans = Vec::new();
    for decision in [
        json!({"kind": "deny", "reason": "Also update the docs"}),
        json!({"kind": "allow_once"}),
    ] {
        let (_, approval, request) = next_approval(&mut client).await;
        let ApprovalRequest::Permission {
            tool,
            call_id,
            values,
            arguments,
            session_patterns,
            ..
        } = request
        else {
            panic!("{request:?}");
        };
        assert_eq!(tool, "ExitPlanMode");
        assert!(call_id.starts_with("toolu_plan"), "{call_id}");
        assert!(session_patterns.is_empty());
        plans.push(desktop_card_text(&arguments, &values));
        answer(&mut client, &thread, &approval, decision).await;
    }
    assert_eq!(
        plans,
        [
            first["plan"].as_str().unwrap(),
            second["plan"].as_str().unwrap(),
        ]
    );
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_cancelled_request_is_withdrawn_and_a_late_answer_writes_nothing() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch x"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
    steps.extend([
        can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
        json!({"sleep_ms": 300}),
        emit(json!({"type": "control_cancel_request", "request_id": "perm-1"})),
        tool_result("toolu_touch", json!("cancelled"), true),
        json!({"sleep_ms": 300}),
    ]);
    steps.extend(reply("msg_2", "stopped"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    let events = client
        .until(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
        .await;
    assert!(resolved(&events, &approval).is_some());
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "allow_once"}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(responses_to(&fixture, "perm-1").is_empty());
}

#[tokio::test]
async fn an_interrupt_withdraws_the_pending_request_before_the_turn_ends() {
    // 2.1.322 cancels the request before it answers the interrupt.
    for cancels_before_interrupt_response in [true, false] {
        let fixture = Fixture::new();
        let input = json!({"command": "touch x"});
        let mut steps = handshake();
        steps.push(user_message("go"));
        steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
        steps.extend([
            can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
            expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        ]);
        if cancels_before_interrupt_response {
            steps.push(emit(
                json!({"type": "control_cancel_request", "request_id": "perm-1"}),
            ));
        }
        steps.extend([
            emit(json!({"type": "control_response", "response": {
                "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
            tool_result(
                "toolu_touch",
                json!("The user doesn't want to proceed with this tool use."),
                true,
            ),
            frame(
                "result",
                json!({"subtype": "error_during_execution", "is_error": true, "result": null,
                    "errors": [], "terminal_reason": "aborted_tools"}),
            ),
        ]);
        fixture.script(steps);

        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        let thread = opened.thread_id.0.clone();
        submit(&mut client, &thread, "go", "follow_up").await;
        let (seen, approval, _) = next_approval(&mut client).await;
        let turn = seen
            .iter()
            .find_map(|e| match &e.event.event {
                EventKind::TurnStarted { turn } => Some(turn.id.clone()),
                _ => None,
            })
            .unwrap();
        client.ok("session/submit", interrupt(&thread, &turn)).await;
        let events = client.until(is_completed).await;
        assert_eq!(completed_status(&events), TurnStatus::Interrupted);
        let withdrawn = resolved(&events, &approval).expect("withdrawn");
        assert!(
            withdrawn < events.len() - 1,
            "cancels before the interrupt response: {cancels_before_interrupt_response}"
        );
        assert_script_followed(&fixture);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(responses_to(&fixture, "perm-1").is_empty());
    }
}

#[tokio::test]
async fn a_claude_that_exits_with_a_request_pending_withdraws_it() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch x"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
    steps.extend([
        can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
        json!({"sleep_ms": 300}),
        json!({"exit": 1}),
    ]);
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    assert!(resolved(&events, &approval).is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn two_clients_allowing_the_same_request_at_once_write_one_answer() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch approved.txt"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
    steps.extend([
        can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": input}),
        ),
        tool_result("toolu_touch", json!(""), false),
    ]);
    steps.extend(reply("msg_2", "created"));
    fixture.script(steps);

    let socket_dir = tempfile::Builder::new()
        .prefix("tc-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = socket_dir.path().join("app.sock");
    let _daemon = fixture.daemon(&socket);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while tokio::net::UnixStream::connect(&socket).await.is_err() {
        assert!(std::time::Instant::now() < deadline, "no daemon socket");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut first = fixture.connect(&socket);
    let mut second = fixture.connect(&socket);
    let opened = open(&mut first, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let attached = snapshot(
        second
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert_eq!(attached.thread_id, opened.thread_id);
    submit(&mut first, &thread, "go", "follow_up").await;
    let (_, approval, _) = next_approval(&mut first).await;
    let (_, seen_by_second, _) = next_approval(&mut second).await;
    assert_eq!(approval, seen_by_second);
    let allow = json!({"kind": "allow_once"});
    tokio::join!(
        answer(&mut first, &thread, &approval, allow.clone()),
        answer(&mut second, &thread, &approval, allow),
    );
    let events = first.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(responses_to(&fixture, "perm-1").len(), 1);
    assert_script_followed(&fixture);
}

fn from_subagent(agent: &str, spawning_call: &str, step: Value) -> Value {
    let mut step = step;
    step["emit"]["parent_tool_use_id"] = json!(spawning_call);
    step["emit"]["agent_id"] = json!(agent);
    step
}

fn child_message(agent: &str, call: &str, msg: &str, block: Value) -> Value {
    from_subagent(
        agent,
        call,
        frame(
            "assistant",
            json!({"message": {"id": msg, "role": "assistant", "content": [block]}}),
        ),
    )
}

fn child_tool_use(
    agent: &str,
    call: &str,
    msg: &str,
    id: &str,
    name: &str,
    input: &Value,
) -> Value {
    child_message(
        agent,
        call,
        msg,
        json!({"type": "tool_use", "id": id, "name": name, "input": input}),
    )
}

fn child_text(agent: &str, call: &str, msg: &str, text: &str) -> Value {
    child_message(agent, call, msg, json!({"type": "text", "text": text}))
}

fn child_tool_result(agent: &str, call: &str, id: &str, content: &str) -> Value {
    from_subagent(agent, call, tool_result(id, json!(content), false))
}

fn task_started(agent: &str, call: &str, background: bool) -> Value {
    system(
        "task_started",
        json!({"task_id": agent, "tool_use_id": call, "description": "Touch a file",
            "subagent_type": "general-purpose", "is_backgrounded": background,
            "task_type": "local_agent"}),
    )
}

/// The end of a sub-agent as 2.1.322 reports it: the task's new status, then its summary.
fn task_ended(agent: &str, call: &str, status: &str, summary: &str) -> Vec<Value> {
    vec![
        system(
            "task_updated",
            json!({"task_id": agent, "patch": {"status": status}}),
        ),
        system(
            "task_notification",
            json!({"task_id": agent, "tool_use_id": call, "status": status, "summary": summary}),
        ),
    ]
}

fn child_can_use_tool(request_id: &str, agent: &str, input: &Value, tool_use_id: &str) -> Value {
    let mut step = can_use_tool(request_id, "Bash", input, tool_use_id);
    step["emit"]["request"]["agent_id"] = json!(agent);
    step
}

fn background_spawn(agent: &str, call: &str) -> Vec<Value> {
    let mut steps = vec![system("init", json!({}))];
    steps.extend(tool_message(
        "msg_1",
        call,
        "Agent",
        &json!({"description": "Touch a file", "subagent_type": "general-purpose",
            "prompt": "touch bg.txt", "run_in_background": true}),
    ));
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "tool_use"));
    steps.push(task_started(agent, call, true));
    steps.push(tool_result(
        call,
        json!("Async agent launched successfully."),
        false,
    ));
    steps.extend(reply("msg_2", "spawned"));
    steps
}

fn subagent_items(events: &[SessionEvent]) -> Vec<SubagentItem> {
    custom_items(events, SubagentItem::from_item)
}

fn subagent_states(events: &[SessionEvent]) -> Vec<SubagentStatus> {
    custom_items(events, SubagentStatus::from_item)
}

fn custom_items<T>(events: &[SessionEvent], parse: impl Fn(&Item) -> Option<T>) -> Vec<T> {
    events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::ItemCompleted { item, .. } => parse(item),
            _ => None,
        })
        .collect()
}

fn states_of(statuses: &[SubagentStatus], agent: &str) -> Vec<(SubagentState, Option<String>)> {
    statuses
        .iter()
        .filter(|status| status.agent_id == agent)
        .map(|status| (status.state, status.message.clone()))
        .collect()
}

fn markers(events: &[SessionEvent]) -> Vec<DerivedTurnMarker> {
    custom_items(events, DerivedTurnMarker::from_item)
}

fn turns_completed(events: &[SessionEvent]) -> Vec<tiechui_protocol::Turn> {
    events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::TurnCompleted { turn } => Some(turn.clone()),
            _ => None,
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct TurnShape {
    derived: Option<DerivedReason>,
    status: TurnStatus,
    subagent_item_ids: Vec<String>,
}

fn structure<'a>(events: impl Iterator<Item = &'a tiechui_protocol::Event>) -> Vec<TurnShape> {
    let mut turns: Vec<(TurnId, TurnStatus, Vec<Item>)> = vec![];
    for event in events {
        match &event.event {
            EventKind::ThreadStarted { thread, .. } => {
                turns = thread
                    .turns
                    .iter()
                    .map(|t| (t.id.clone(), t.status, t.items.clone()))
                    .collect();
            }
            EventKind::TurnStarted { turn } => {
                turns.push((turn.id.clone(), TurnStatus::InProgress, vec![]));
            }
            EventKind::ItemCompleted { turn_id, item } => {
                let turn = turns.iter_mut().find(|t| t.0 == *turn_id).unwrap();
                turn.2.push(item.clone());
            }
            EventKind::TurnCompleted { turn } => {
                let slot = turns.iter_mut().find(|t| t.0 == turn.id).unwrap();
                *slot = (turn.id.clone(), turn.status, turn.items.clone());
            }
            _ => {}
        }
    }
    turns
        .into_iter()
        .map(|(_, status, items)| {
            let mut ids: Vec<String> = vec![];
            for item in &items {
                if let Item::Custom { kind, payload } = item {
                    let id = format!("{kind}:{}", payload["id"]);
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            TurnShape {
                derived: items
                    .first()
                    .and_then(DerivedTurnMarker::from_item)
                    .map(|marker| marker.reason),
                status,
                subagent_item_ids: ids,
            }
        })
        .collect()
}

#[tokio::test]
async fn a_recorded_foreground_subagent_folds_under_its_agent_call() {
    const AGENT: &str = "a0d05e7f5294d18a0";
    const SPAWN: &str = "toolu_017Umw5jiSeU16kfK4MGLL91";
    const BASH: &str = "toolu_01MZ1aHnrFuDiJiuQtFV6chq";
    let fixture = Fixture::new();
    fixture.script(recorded_script(include_str!(
        "fixtures/claude-subagent-foreground.ndjson"
    )));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("manual")).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (before, approval, request) = next_approval(&mut client).await;
    let child_call = format!("{AGENT}:{BASH}");
    let ApprovalRequest::Permission {
        actor,
        call_id,
        values,
        ..
    } = request
    else {
        panic!("{request:?}");
    };
    assert_eq!(actor.as_deref(), Some(AGENT));
    assert_eq!(call_id, child_call);
    assert_eq!(values, ["touch sub.txt"]);
    assert!(
        subagent_items(&before)
            .iter()
            .any(|child| child.id.0 == child_call
                && matches!(&child.item, KnownItem::ToolCall { name, .. } if name == "bash")),
        "the child step the card waits on exists before it"
    );
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "allow_once"}),
    )
    .await;
    let after = client.until(is_completed).await;
    let events: Vec<SessionEvent> = before.into_iter().chain(after).collect();
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    assert!(
        markers(&events).is_empty(),
        "everything stays in the root turn"
    );
    assert_eq!(turns_completed(&events).len(), 1);

    let items = known(&events);
    assert!(items.iter().any(|item| matches!(item,
        KnownItem::ToolCall { id, name, .. } if id.0 == SPAWN && name == "Agent")));
    assert!(items.iter().any(|item| matches!(item,
        KnownItem::ToolResult { call_id, .. } if call_id.0 == SPAWN)));
    let children = subagent_items(&events);
    assert!(
        children
            .iter()
            .all(|child| child.agent_id == AGENT && child.parent_call_id.0 == SPAWN),
        "{children:?}"
    );
    let ids: Vec<&str> = children.iter().map(|child| child.id.0.as_str()).collect();
    assert_eq!(ids, [child_call.clone(), format!("{child_call}:result")]);
    assert!(
        !serde_json::to_string(&children)
            .unwrap()
            .contains("Your only job"),
        "the prompt Claude gave the sub-agent is not a step"
    );
    let statuses = subagent_states(&events);
    assert!(
        statuses
            .iter()
            .all(|status| status.parent_call_id.0 == SPAWN
                && status.name.as_deref() == Some("general-purpose")),
        "{statuses:?}"
    );
    assert_eq!(
        states_of(&statuses, AGENT),
        [
            (SubagentState::Running, None),
            (SubagentState::Waiting, None),
            (SubagentState::Running, None),
            (SubagentState::Completed, Some("sub done".to_owned())),
        ]
    );
    assert_script_followed(&fixture);
    assert_eq!(responses_to(&fixture, "perm-1").len(), 1);
}

#[tokio::test]
async fn a_recorded_background_subagent_asks_after_the_turn_and_claude_then_starts_a_turn() {
    const AGENT: &str = "a7f166598edc427a7";
    const SPAWN: &str = "toolu_01J3nzKk11UiMAwxacu8vxeQ";
    const BASH: &str = "toolu_01SF2XZpjY3cCQfB9iqnoPvx";
    let fixture = Fixture::new();
    fixture.script(recorded_script(include_str!(
        "fixtures/claude-subagent-background.ndjson"
    )));
    fixture.script_for_launch(1, handshake());
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("manual")).await;
    let thread = opened.thread_id.0.clone();
    let mut live: Vec<SessionEvent> = vec![];
    submit(&mut client, &thread, "go", "follow_up").await;
    let root = client.until(is_completed).await;
    assert_eq!(completed_status(&root), TurnStatus::Completed);
    let root_turn = turns_completed(&root)[0].id.clone();
    live.extend(root);

    let (seen, approval, request) = next_approval(&mut client).await;
    let child_call = format!("{AGENT}:{BASH}");
    let derived = seen
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::TurnStarted { turn } => Some(turn.id.clone()),
            _ => None,
        })
        .expect("the sub-agent's output opens a derived turn");
    assert!(
        seen.iter().any(|e| matches!(&e.event.event,
            EventKind::ApprovalRequested { turn_id: Some(turn), .. } if *turn == derived)),
        "the approval sits in the derived turn"
    );
    let ApprovalRequest::Permission { actor, call_id, .. } = request else {
        panic!("{request:?}");
    };
    assert_eq!(actor.as_deref(), Some(AGENT));
    assert_eq!(call_id, child_call);
    let marker = &markers(&seen)[0];
    assert_eq!(
        (marker.derived_from.clone(), marker.reason),
        (root_turn.clone(), DerivedReason::Subagent)
    );
    live.extend(seen);
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "allow_once"}),
    )
    .await;
    let closed = client.until(is_completed).await;
    let turn = turns_completed(&closed).pop().unwrap();
    assert_eq!(
        (turn.id.clone(), turn.status),
        (derived.clone(), TurnStatus::Completed),
        "Idle closes the derived turn once the sub-agent is done"
    );
    live.extend(closed);
    let own = client.until(is_completed).await;
    let marker = markers(&own)
        .pop()
        .expect("Claude's own turn is a derived turn");
    assert_eq!(marker.reason, DerivedReason::Runtime);
    assert_eq!(completed_status(&own), TurnStatus::Completed);
    assert!(known(&own).iter().any(|item| matches!(item,
        KnownItem::AssistantMessage { text, .. } if text.contains("bg done"))));
    live.extend(own);

    assert!(errors(&live).is_empty(), "{:?}", errors(&live));
    assert_script_followed(&fixture);
    assert_eq!(responses_to(&fixture, "perm-1").len(), 1);
    assert_eq!(fixture.launches().len(), 1, "the process was never reaped");
    let children = subagent_items(&live);
    let ids: Vec<&str> = children.iter().map(|child| child.id.0.as_str()).collect();
    assert_eq!(
        ids[..2],
        [child_call.clone(), format!("{child_call}:result")]
    );
    assert!(children.iter().any(|child| matches!(&child.item,
        KnownItem::AssistantMessage { text, .. } if text == "bg done")));
    assert!(children.iter().all(|child| child.parent_call_id.0 == SPAWN));
    assert_eq!(
        states_of(&subagent_states(&live), AGENT),
        [
            (SubagentState::Running, None),
            (SubagentState::Waiting, None),
            (SubagentState::Running, None),
            (SubagentState::Completed, Some("bg done".to_owned())),
        ]
    );

    let shape: Vec<_> = structure(opened.events.iter().chain(live.iter().map(|e| &e.event)));
    assert_eq!(
        shape
            .iter()
            .map(|turn| (turn.derived, turn.status))
            .collect::<Vec<_>>(),
        [
            (None, TurnStatus::Completed),
            (Some(DerivedReason::Subagent), TurnStatus::Completed),
            (Some(DerivedReason::Runtime), TurnStatus::Completed),
        ]
    );
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let mut client = fixture.client();
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert_eq!(
        structure(reopened.events.iter()),
        shape,
        "reopening rebuilds the fold and the derived turns"
    );
}

#[tokio::test]
async fn a_nested_subagent_hangs_under_the_child_call_that_spawned_it() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.push(system("init", json!({})));
    steps.extend(tool_message(
        "msg_1",
        "toolu_agent",
        "Agent",
        &json!({"description": "outer", "subagent_type": "general-purpose", "prompt": "do"}),
    ));
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "tool_use"));
    steps.push(task_started("a1", "toolu_agent", false));
    steps.push(from_subagent(
        "a1",
        "toolu_agent",
        frame(
            "user",
            json!({"message": {"role": "user", "content": [{"type": "text", "text": "do"}]}}),
        ),
    ));
    steps.push(child_message(
        "a1",
        "toolu_agent",
        "msg_c1",
        json!({"type": "thinking", "thinking": "plan it", "signature": ""}),
    ));
    steps.push(child_tool_use(
        "a1",
        "toolu_agent",
        "msg_c1",
        "toolu_inner",
        "Agent",
        &json!({"description": "inner", "subagent_type": "Explore", "prompt": "look"}),
    ));
    steps.push(system(
        "task_started",
        json!({"task_id": "a2", "tool_use_id": "toolu_inner", "description": "inner",
            "subagent_type": "Explore", "is_backgrounded": false, "task_type": "local_agent"}),
    ));
    let mut child_stream_event = stream(
        "msg_c2",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "streamed"}}),
    );
    child_stream_event["emit"]["parent_tool_use_id"] = json!("toolu_inner");
    steps.push(child_stream_event);
    steps.push(child_text("a2", "toolu_inner", "msg_c2", "nested words"));
    steps.extend(task_ended("a2", "toolu_inner", "completed", "nested words"));
    steps.push(child_tool_result(
        "a1",
        "toolu_agent",
        "toolu_inner",
        "nested words",
    ));
    // A background shell command is a task too, but no sub-agent.
    steps.push(system(
        "task_started",
        json!({"task_id": "b1", "tool_use_id": "toolu_shell", "description": "sleep",
            "is_backgrounded": true, "task_type": "local_bash"}),
    ));
    steps.extend(task_ended("a1", "toolu_agent", "completed", "outer done"));
    steps.push(tool_result("toolu_agent", json!("outer done"), false));
    steps.extend(reply("msg_2", "parent words"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let children = subagent_items(&events);
    let shape: Vec<(&str, &str, &str)> = children
        .iter()
        .map(|c| {
            (
                c.agent_id.as_str(),
                c.parent_call_id.0.as_str(),
                c.id.0.as_str(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("a1", "toolu_agent", "a1:msg_c1:0"),
            ("a1", "toolu_agent", "a1:toolu_inner"),
            ("a2", "a1:toolu_inner", "a2:msg_c2:0"),
            ("a1", "toolu_agent", "a1:toolu_inner:result"),
        ]
    );
    assert!(matches!(&children[0].item, KnownItem::Thinking { text, .. } if text == "plan it"));
    assert!(matches!(&children[1].item, KnownItem::ToolCall { name, .. } if name == "Agent"));
    let text = serde_json::to_string(&children).unwrap();
    assert!(!text.contains("streamed"), "{text}");
    let statuses = subagent_states(&events);
    assert!(statuses.iter().all(|s| s.agent_id != "b1"), "{statuses:?}");
    let inner: Vec<_> = statuses.iter().filter(|s| s.agent_id == "a2").collect();
    assert!(inner.iter().all(|s| s.parent_call_id.0 == "a1:toolu_inner"
        && s.name.as_deref() == Some("Explore")));
    assert_eq!(
        states_of(&statuses, "a2"),
        [
            (SubagentState::Running, None),
            (SubagentState::Completed, Some("nested words".to_owned())),
        ]
    );
    assert_eq!(
        states_of(&statuses, "a1").last().unwrap(),
        &(SubagentState::Completed, Some("outer done".to_owned()))
    );
}

#[tokio::test]
async fn a_turn_claude_starts_itself_while_a_subagent_waits_leaves_the_approval_open() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch bg.txt"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        child_tool_use("a1", "toolu_agent", "msg_c1", "toolu_bg", "Bash", &input),
        child_can_use_tool("perm-1", "a1", &input, "toolu_bg"),
        json!({"sleep_ms": 200}),
        // A background shell command finished: Claude runs a turn of its own.
        system("init", json!({})),
        message_start("msg_3"),
    ]);
    steps.extend(streamed_block("msg_3", 0, "text", &["noticed"]));
    steps.extend(message_end("msg_3", usage_json(1, 1, 0, 0), "end_turn"));
    steps.extend([
        result_ok("noticed"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": input}),
        ),
        child_tool_result(
            "a1",
            "toolu_agent",
            "toolu_bg",
            "(Bash completed with no output)",
        ),
    ]);
    steps.extend(task_ended("a1", "toolu_agent", "completed", "bg done"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("manual")).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    client.until(is_completed).await;
    let (_, approval, _) = next_approval(&mut client).await;
    let noticed = client
        .until(|kind| {
            matches!(kind, EventKind::ItemCompleted { item: Item::Known(
            KnownItem::AssistantMessage { text, .. }), .. } if text == "noticed")
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    let shape = structure(snap.events.iter());
    assert_eq!(
        shape.last().map(|turn| (turn.derived, turn.status)),
        Some((Some(DerivedReason::Subagent), TurnStatus::InProgress)),
        "Claude's own turn ended inside the derived turn, which stays open: {shape:?}"
    );
    assert!(resolved(&noticed, &approval).is_none());
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "allow_once"}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    assert_eq!(
        states_of(&subagent_states(&events), "a1").last().unwrap(),
        &(SubagentState::Completed, Some("bg done".to_owned()))
    );
    assert_script_followed(&fixture);
    assert_eq!(responses_to(&fixture, "perm-1").len(), 1);
}

#[tokio::test]
async fn a_result_with_no_turn_running_changes_nothing() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("first"));
    steps.extend(simple_turn("msg_1", "one", usage_json(1, 1, 0, 0)));
    steps.push(result_ok("stray"));
    steps.push(user_message("second"));
    steps.extend(simple_turn("msg_2", "two", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "first", "follow_up").await;
    client.until(is_completed).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    submit(&mut client, &thread, "second", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(known(&events).iter().any(|item| matches!(item,
        KnownItem::AssistantMessage { text, .. } if text == "two")));
    assert!(markers(&events).is_empty(), "no derived turn: {events:?}");
    assert_eq!(turns_completed(&events).len(), 1);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
}

#[tokio::test]
async fn a_claude_that_exits_while_a_subagent_waits_withdraws_the_approval_and_interrupts_it() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch bg.txt"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        child_tool_use("a1", "toolu_agent", "msg_c1", "toolu_bg", "Bash", &input),
        child_can_use_tool("perm-1", "a1", &input, "toolu_bg"),
        json!({"sleep_ms": 300}),
        json!({"exit": 1}),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("manual")).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await;
    let (_, approval, _) = next_approval(&mut client).await;
    let events = client.until(is_completed).await;
    assert!(resolved(&events, &approval).is_some());
    assert_eq!(
        states_of(&subagent_states(&events), "a1").last().unwrap().0,
        SubagentState::Interrupted
    );
    let unfinished: Vec<_> = subagent_items(&events)
        .into_iter()
        .filter(|c| matches!(&c.item, KnownItem::ToolResult { is_error: true, .. }))
        .collect();
    assert_eq!(unfinished.len(), 1, "the waiting call is settled");
    assert_eq!(completed_status(&events), TurnStatus::Completed);
}

#[cfg(unix)]
#[tokio::test]
async fn closing_the_session_while_a_subagent_waits_withdraws_the_approval_and_leaves_no_process() {
    let fixture = Fixture::new();
    let (pid, kid) = (fixture.path("fake.pid"), fixture.path("child.pid"));
    let input = json!({"command": "touch bg.txt"});
    let mut steps = vec![json!({"self_pid": pid}), json!({"grandchild": kid})];
    steps.extend(handshake());
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        child_tool_use("a1", "toolu_agent", "msg_c1", "toolu_bg", "Bash", &input),
        child_can_use_tool("perm-1", "a1", &input, "toolu_bg"),
        json!({"hang": true}),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("manual")).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await;
    let (_, approval, _) = next_approval(&mut client).await;
    let (fake, grandchild) = (pid_in(&pid), pid_in(&kid));
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let events = client
        .until(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
        .await;
    assert!(resolved(&events, &approval).is_some());
    assert!(gone_within(fake, Duration::from_secs(6)).await);
    assert!(gone_within(grandchild, Duration::from_secs(6)).await);
    let status = client.finish().await;
    assert!(status.success(), "{status:?}");
}

#[tokio::test]
async fn a_new_session_launches_with_its_id_and_flags_and_saves_the_id_as_the_thread() {
    let fixture = Fixture::new();
    let mut steps = initialize_with(json!({"models": [listed_model("haiku", "haiku", &["high"])]}));
    steps.extend(effort("high"));
    steps.push(user_message("go"));
    steps.extend(simple_turn("msg_1", "ok", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd, "runtime": "claude", "model": "haiku",
                    "runtime_options": {"effort": "high"}, "mode": "yolo"}),
            )
            .await,
    );
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await;
    let launches = fixture.launches();
    assert_eq!(launches.len(), 1);
    let argv = &launches[0];
    for flag in ["-p", "--verbose", "--include-partial-messages"] {
        assert!(argv.iter().any(|arg| arg == flag), "{flag} in {argv:?}");
    }
    assert_eq!(arg_after(argv, "--input-format"), Some("stream-json"));
    assert_eq!(arg_after(argv, "--output-format"), Some("stream-json"));
    assert_eq!(arg_after(argv, "--permission-prompt-tool"), Some("stdio"));
    assert_eq!(
        arg_after(argv, "--permission-mode"),
        Some("bypassPermissions")
    );
    assert_eq!(arg_after(argv, "--thinking-display"), Some("summarized"));
    assert_eq!(arg_after(argv, "--model"), Some("haiku"));
    assert_eq!(arg_after(argv, "--effort"), None);
    assert_eq!(session_state(&opened.events).1, "high");
    assert_script_followed(&fixture);
    assert!(!argv.iter().any(|arg| arg == "--resume"), "{argv:?}");
    let id = arg_after(argv, "--session-id").unwrap();
    assert_eq!(id.len(), 36, "{id}");
    assert_eq!(saved_claude_session_id(&opened.path), id);
}

#[tokio::test]
async fn permission_modes_use_flags_and_efforts_are_checked_after_initialize() {
    for (mode, expected) in [
        (None, "manual"),
        (Some("rules"), "manual"),
        (Some("auto"), "auto"),
        (Some("yolo"), "bypassPermissions"),
    ] {
        let fixture = Fixture::new();
        fixture.script(handshake());
        let mut client = fixture.client();
        open(&mut client, &fixture, mode).await;
        let launches = fixture.launches();
        assert_eq!(
            arg_after(&launches[0], "--permission-mode"),
            Some(expected),
            "{mode:?}"
        );
        assert_eq!(arg_after(&launches[0], "--effort"), None);
        assert_eq!(arg_after(&launches[0], "--model"), None);
    }
    for level in ["low", "medium", "xhigh", "max"] {
        let fixture = Fixture::new();
        let mut steps = listing_handshake();
        steps.extend(effort(level));
        fixture.script(steps);
        let mut client = fixture.client();
        let opened = open_with(
            &mut client,
            &fixture,
            json!({"runtime_options": {"effort": level}}),
        )
        .await;
        assert_eq!(session_state(&opened.events).1, level);
        assert_eq!(arg_after(&fixture.launches()[0], "--effort"), None);
        assert_script_followed(&fixture);
    }
    let fixture = Fixture::new();
    fixture.script(handshake());
    let mut client = fixture.client();
    let error = client
        .call(
            "session/open",
            json!({
                "cwd": fixture.cwd, "runtime": "claude", "runtime_options": {"effort": "minimal"}
            }),
        )
        .await
        .unwrap_err();
    assert!(error["message"].as_str().unwrap().contains("minimal"));
    assert_eq!(arg_after(&fixture.launches()[0], "--effort"), None);
    assert_script_followed(&fixture);
}

/// `--thinking disabled` cannot be undone during the session, a zero thinking-token cap can:
/// `off` is the cap, set right after `initialize`.
#[tokio::test]
async fn thinking_off_is_a_thinking_token_cap_sent_after_initialize_not_a_flag() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend(answered(json!({"subtype": "set_max_thinking_tokens",
        "max_thinking_tokens": 0})));
    steps.push(user_message("go"));
    steps.extend(simple_turn("msg_1", "ok", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd, "runtime": "claude", "runtime_options": {"effort": "off"}}),
            )
            .await,
    );
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await;
    let argv = &fixture.launches()[0];
    for flag in ["--thinking", "--effort"] {
        assert!(!argv.iter().any(|arg| arg == flag), "{flag} in {argv:?}");
    }
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn reopening_resumes_the_same_session_and_usage_is_not_counted_twice() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("remember 4217"));
    steps.extend(simple_turn("msg_1", "noted", usage_json(2, 7, 100, 50)));
    fixture.script(steps);
    let (path, id) = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        submit(
            &mut client,
            &opened.thread_id.0,
            "remember 4217",
            "follow_up",
        )
        .await;
        let events = client.until(is_completed).await;
        assert_eq!(usages(&events).len(), 1);
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        let id = saved_claude_session_id(&opened.path);
        (opened.path, id)
    };
    let msg_1_usage_before_input = message_end("msg_1", usage_json(2, 7, 100, 50), "end_turn");
    let mut steps = handshake();
    steps.push(message_start("msg_1"));
    steps.extend(msg_1_usage_before_input);
    steps.push(user_message("what was it"));
    steps.extend(simple_turn("msg_2", "4217", usage_json(1, 3, 200, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2);
    assert_eq!(arg_after(&launches[1], "--resume"), Some(id.as_str()));
    assert!(
        !launches[1].iter().any(|arg| arg == "--session-id"),
        "{:?}",
        launches[1]
    );
    assert!(
        event_errors(reopened.events.iter()).is_empty(),
        "{:?}",
        event_errors(reopened.events.iter())
    );
    let reopened_usage: Vec<TokenUsage> = reopened
        .events
        .iter()
        .filter_map(|e| match &e.event {
            EventKind::TokenUsageUpdated { last, .. } => Some(*last),
            _ => None,
        })
        .collect();
    assert_eq!(reopened_usage.len(), 1, "{reopened_usage:?}");
    assert_eq!(reopened_usage[0].output, 7);
    submit(
        &mut client,
        &reopened.thread_id.0,
        "what was it",
        "follow_up",
    )
    .await;
    let events = client.until(is_completed).await;
    let post_open: Vec<_> = events
        .iter()
        .filter(|e| e.seq > reopened.seq)
        .cloned()
        .collect();
    let used = usages(&post_open);
    assert_eq!(used.len(), 1, "msg_1 was already counted: {used:?}");
    assert_eq!(used[0].output, 3);
    let EventKind::TokenUsageUpdated { total, .. } = events
        .iter()
        .rev()
        .find(|e| matches!(e.event.event, EventKind::TokenUsageUpdated { .. }))
        .unwrap()
        .event
        .event
        .clone()
    else {
        unreachable!()
    };
    assert_eq!((total.output, total.cache_read), (10, 300), "{total:?}");
    assert_eq!(saved_claude_session_id(&path), id, "resume keeps the id");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_failed_resume_starts_a_new_session_and_says_so() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("hello"));
    steps.extend(simple_turn("msg_1", "hi", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let (path, old) = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        submit(&mut client, &opened.thread_id.0, "hello", "follow_up").await;
        client.until(is_completed).await;
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        let old = saved_claude_session_id(&opened.path);
        (opened.path, old)
    };
    fixture.script_for_launch(
        1,
        vec![
            expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
            result_error(
                "error_during_execution",
                &["No conversation found with session ID: x"],
            ),
            json!({"stderr": "No conversation found with session ID: x"}),
            json!({"exit": 1}),
        ],
    );
    let mut steps = handshake();
    steps.push(user_message("again"));
    steps.extend(simple_turn("msg_9", "fresh", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(2, steps);
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert!(
        reopened.events.iter().any(|e| matches!(&e.event,
            EventKind::Error { message } if message.contains("could not resume"))),
        "{:?}",
        reopened.events
    );
    let launches = fixture.launches();
    assert_eq!(launches.len(), 3, "{launches:?}");
    assert_eq!(arg_after(&launches[1], "--resume"), Some(old.as_str()));
    let fresh = arg_after(&launches[2], "--session-id").unwrap();
    assert_ne!(fresh, old);
    assert_eq!(saved_claude_session_id(&path), fresh);
    submit(&mut client, &reopened.thread_id.0, "again", "follow_up").await;
    client.until(is_completed).await;
}

#[tokio::test]
async fn a_resume_that_finds_nothing_after_the_process_died_starts_anew_under_the_same_id() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.push(json!({"exit": 1}));
    fixture.script_for_launch(0, steps);
    fixture.script_for_launch(
        1,
        vec![
            expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
            result_error(
                "error_during_execution",
                &["No conversation found with session ID: x"],
            ),
            json!({"exit": 1}),
        ],
    );
    let mut steps = handshake();
    steps.push(user_message("again"));
    steps.extend(simple_turn("msg_1", "fresh", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(2, steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    submit(&mut client, &thread, "again", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 3, "{launches:?}");
    let id = arg_after(&launches[0], "--session-id").unwrap();
    assert_eq!(arg_after(&launches[1], "--resume"), Some(id));
    assert_eq!(arg_after(&launches[2], "--session-id"), Some(id));
    assert_eq!(saved_claude_session_id(&opened.path), id);
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn a_closed_claude_pipe_cannot_confirm_a_queued_batch() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.extend([
        user_message("start"),
        json!({"close_stdin":true}),
        result_ok("done"),
        json!({"hang":true}),
    ]);
    fixture.script(steps);
    runtime_e2e::assert_batch_unconfirmed_after_disconnect(&fixture).await;
}

#[tokio::test]
async fn send_now_gives_only_the_selected_claude_message_same_turn_priority() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.extend([
        user_message("start"),
        message_start("msg_1"),
        expect(json!({"type":"user"})),
        steer::command_lifecycle("started"),
    ]);
    steps.extend(streamed_block("msg_1", 0, "text", &["done"]));
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "end_turn"));
    steps.push(result_ok("done"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "start", "follow_up").await;
    until_turn_started(&mut client).await;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"set_queue_paused","paused":true}),
    )
    .await;
    submit(&mut client, thread, "A", "follow_up").await;
    submit_content(
        &mut client,
        thread,
        json!([
            {"kind":"image","mime_type":"image/png","data":PNG_1X1},
            {"kind":"text","text":"B"}
        ]),
        "follow_up",
    )
    .await;
    let queued = runtime_e2e::follow_ups(&mut client, 2).await;
    let selected = &queued[1].message_id;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"send_queued_now","message_id":selected}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(known(&events).iter().any(|item| matches!(item,
        KnownItem::UserMessage { message_id: Some(id), content, .. }
            if id == selected && content == &queued[1].content)));
    assert!(events.iter().any(|e| matches!(&e.event.event,
        EventKind::QueueUpdated { follow_up, paused: true, .. } if follow_up == &queued[..1])));
    let frames = fixture.received();
    let users: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "user")
        .collect();
    assert_eq!(users.len(), 2);
    assert!(users[0].get("priority").is_none());
    assert_eq!(users[1]["priority"], "next");
    assert_eq!(
        users[1]["message"],
        json!({"role":"user","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG_1X1}},
            {"type":"text","text":"B"}
        ]})
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_message_written_during_a_turn_joins_it_and_does_not_start_another() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("first"));
    steps.extend([
        system("init", json!({})),
        message_start("msg_1"),
        user_message("also this"),
        steer::command_lifecycle("started"),
    ]);
    steps.extend(streamed_block("msg_1", 0, "text", &["both"]));
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "end_turn"));
    steps.push(result_ok("both"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "first", "follow_up").await;
    client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    submit(&mut client, &thread, "also this", "steer").await;
    let events = client.until(is_completed).await;
    assert!(
        known(&events).iter().any(|item| matches!(item,
            KnownItem::UserMessage { content, .. } if format!("{content:?}").contains("also this"))),
        "the steered message joined the turn"
    );
    let writes = fixture
        .received()
        .iter()
        .filter(|line| line["type"] == "user")
        .count();
    assert_eq!(writes, 2);
    assert_script_followed(&fixture);
}

fn interrupt(thread: &str, turn: &TurnId) -> Value {
    json!({"thread_id": thread, "op": {"kind": "interrupt", "turn_id": turn}})
}

#[cfg(unix)]
#[tokio::test]
async fn an_interrupt_is_a_control_request_and_the_aborted_result_ends_the_turn_without_a_reap() {
    let fixture = Fixture::new();
    let pid = fixture.path("fake.pid");
    let mut steps = vec![json!({"self_pid": pid})];
    steps.extend(handshake());
    steps.push(user_message("go"));
    steps.extend([
        message_start("msg_1"),
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
        frame(
            "result",
            json!({"subtype": "error_during_execution", "is_error": true, "result": null,
                "errors": ["[ede_diagnostic] result_type=user"], "terminal_reason": "aborted_streaming"}),
        ),
        user_message("after"),
    ]);
    steps.extend(simple_turn("msg_2", "after", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let started = client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn } = &started.last().unwrap().event.event else {
        unreachable!()
    };
    client
        .ok("session/submit", interrupt(&thread, &turn.id))
        .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(alive(pid_in(&pid)));
    submit(&mut client, &thread, "after", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_eq!(fixture.launches().len(), 1);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn interrupting_a_turn_claude_started_itself_sends_the_interrupt_and_ends_it_promptly() {
    let fixture = Fixture::new();
    let input = json!({"command": "sleep 40"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(simple_turn("msg_1", "one", usage_json(1, 1, 0, 0)));
    // As recorded with 2.1.322: after an interrupted turn Claude acted on the steer in a turn of
    // its own and ran the command again.
    steps.extend([
        json!({"sleep_ms": 200}),
        system("init", json!({})),
        message_start("msg_2"),
    ]);
    steps.extend(tool_use("msg_2", 0, "toolu_long", "Bash", &input));
    steps.extend(message_end("msg_2", usage_json(1, 1, 0, 0), "tool_use"));
    steps.extend([
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
        tool_result(
            "toolu_long",
            json!("The user doesn't want to proceed with this tool use."),
            true,
        ),
        frame(
            "result",
            json!({"subtype": "error_during_execution", "is_error": true, "result": null,
                "errors": [], "terminal_reason": "aborted_tools"}),
        ),
        user_message("after"),
    ]);
    steps.extend(simple_turn("msg_3", "after", usage_json(1, 1, 0, 0)));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    client.until(is_completed).await;
    let running = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::ToolCall { .. }),
                    ..
                }
            )
        })
        .await;
    assert_eq!(
        markers(&running)
            .iter()
            .map(|marker| marker.reason)
            .collect::<Vec<_>>(),
        vec![DerivedReason::Runtime]
    );
    let EventKind::ItemCompleted { turn_id, .. } = &running.last().unwrap().event.event else {
        unreachable!()
    };
    let derived = turn_id.clone();
    let asked = std::time::Instant::now();
    client
        .ok("session/submit", interrupt(&thread, &derived))
        .await;
    let events = client.until(is_completed).await;
    assert!(
        asked.elapsed() < tiechui_runtime::INTERRUPT_WINDOW / 2,
        "{:?}",
        asked.elapsed()
    );
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    let ended = turns_completed(&events);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].id, derived);
    submit(&mut client, &thread, "after", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_eq!(fixture.launches().len(), 1);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn interrupting_a_background_subagent_after_root_turn_ends_stops_it_promptly_without_timeout()
{
    let fixture = Fixture::new();
    let input = json!({"command": "sleep 25"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        json!({"sleep_ms": 150}),
        child_tool_use(
            "a1",
            "toolu_agent",
            "msg_c1",
            "toolu_bg_bash",
            "Bash",
            &input,
        ),
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        system(
            "task_updated",
            json!({"task_id": "a1", "patch": {"status": "killed"}}),
        ),
        system(
            "task_notification",
            json!({"task_id": "a1", "tool_use_id": "toolu_agent", "status": "stopped",
                "summary": "Agent stopped"}),
        ),
        system("background_tasks_changed", json!({"tasks": []})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
        from_subagent(
            "a1",
            "toolu_agent",
            tool_result("toolu_bg_bash", json!("Interrupted"), true),
        ),
        from_subagent(
            "a1",
            "toolu_agent",
            frame(
                "user",
                json!({"message": {"role": "user", "content": [
                    {"type": "text", "text": "[Request interrupted by user for tool use]"}
                ]}}),
            ),
        ),
        user_message("after"),
    ]);
    steps.extend(simple_turn("msg_3", "after", usage_json(1, 1, 0, 0)));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let root = client.until(is_completed).await;
    assert_eq!(completed_status(&root), TurnStatus::Completed);

    let child_started = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted { item, .. } if SubagentItem::from_item(item).is_some()
            )
        })
        .await;
    assert_eq!(
        markers(&child_started)
            .iter()
            .map(|marker| marker.reason)
            .collect::<Vec<_>>(),
        vec![DerivedReason::Subagent]
    );
    let EventKind::ItemCompleted { turn_id, .. } = &child_started.last().unwrap().event.event
    else {
        unreachable!()
    };
    let derived = turn_id.clone();

    let asked = std::time::Instant::now();
    client
        .ok("session/submit", interrupt(&thread, &derived))
        .await;
    let events = client.until(is_completed).await;
    assert!(
        asked.elapsed() < tiechui_runtime::INTERRUPT_WINDOW / 2,
        "background subagent interrupt waited too long: {:?}",
        asked.elapsed()
    );
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    let ended = turns_completed(&events);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].id, derived);
    assert_eq!(ended[0].status, TurnStatus::Interrupted);
    assert_eq!(
        states_of(&subagent_states(&events), "a1"),
        vec![(SubagentState::Interrupted, Some("Agent stopped".into()))]
    );

    submit(&mut client, &thread, "after", "follow_up").await;
    let follow = client.until(is_completed).await;
    assert_eq!(completed_status(&follow), TurnStatus::Completed);
    assert!(errors(&follow).is_empty(), "{:?}", errors(&follow));
    assert_eq!(fixture.launches().len(), 1);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn interrupting_a_background_subagent_waiting_on_approval_withdraws_it_promptly() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch bg.txt"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        json!({"sleep_ms": 150}),
        child_can_use_tool("req_bg_1", "a1", &input, "toolu_bg_ap"),
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        frame("control_cancel_request", json!({"request_id": "req_bg_1"})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
    ]);
    steps.extend(task_ended("a1", "toolu_agent", "stopped", "Agent stopped"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    client.until(is_completed).await;

    let asked_approval = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        turn_id: Some(derived),
        ..
    } = &asked_approval.last().unwrap().event.event
    else {
        unreachable!()
    };
    let derived = derived.clone();

    let asked = std::time::Instant::now();
    client
        .ok("session/submit", interrupt(&thread, &derived))
        .await;
    let events = client.until(is_completed).await;
    assert!(
        asked.elapsed() < tiechui_runtime::INTERRUPT_WINDOW / 2,
        "background approval interrupt waited too long: {:?}",
        asked.elapsed()
    );
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    assert!(
        events
            .iter()
            .any(|e| matches!(e.event.event, EventKind::ApprovalResolved { .. })),
        "{events:?}"
    );
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert_eq!(
        states_of(&subagent_states(&events), "a1").last(),
        Some(&(SubagentState::Interrupted, Some("Agent stopped".into())))
    );
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn an_error_result_fails_the_turn_and_the_process_group_is_reaped_within_the_grace() {
    let fixture = Fixture::new();
    let (pid, child) = (fixture.path("fake.pid"), fixture.path("child.pid"));
    let mut steps = vec![json!({"self_pid": pid}), json!({"grandchild": child})];
    steps.extend(handshake());
    steps.push(user_message("go"));
    steps.extend([
        message_start("msg_1"),
        result_error("error_during_execution", &["API Error: 529 overloaded"]),
        json!({"hang": true}),
    ]);
    fixture.script_for_launch(0, steps);
    let mut steps = handshake();
    steps.push(user_message("retry"));
    steps.extend(simple_turn("msg_2", "recovered", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(1, steps);
    fixture.script(vec![]);
    let mut client = fixture.client_with(&[("CHUI_CLAUDE_REAP_TIMEOUT_MS", "800")]);
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    assert!(
        errors(&events).iter().any(|m| m.contains("529 overloaded")),
        "{:?}",
        errors(&events)
    );
    let (fake, grandchild) = (pid_in(&pid), pid_in(&child));
    assert!(alive(fake), "still alive right after the result");
    let began = std::time::Instant::now();
    assert!(gone_within(fake, Duration::from_secs(10)).await, "reaped");
    assert!(
        gone_within(grandchild, Duration::from_secs(10)).await,
        "grandchild reaped"
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    submit(&mut client, &thread, "retry", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2, "{launches:?}");
    let id = saved_claude_session_id(&opened.path);
    assert_eq!(arg_after(&launches[1], "--resume"), Some(id.as_str()));
}

#[tokio::test]
async fn a_false_error_result_completes_without_reaping_and_keeps_the_same_process() {
    let fixture = Fixture::new();
    let pid = fixture.path("fake.pid");
    let mut steps = vec![json!({"self_pid": pid})];
    steps.extend(handshake());
    steps.push(user_message("go"));
    steps.extend([
        system("init", json!({"model": "claude-fake"})),
        message_start("msg_1"),
    ]);
    steps.extend(streamed_block("msg_1", 0, "text", &["all good"]));
    steps.push(frame(
        "assistant",
        json!({"message": {"id": "msg_1", "model": "claude-fake", "role": "assistant",
            "content": [{"type": "text", "text": "all good"}]}}),
    ));
    steps.extend(message_end("msg_1", usage_json(1, 2, 0, 0), "end_turn"));
    steps.push(frame(
        "result",
        json!({"subtype": "success", "is_error": true, "result": "all good",
            "terminal_reason": "completed", "stop_reason": "end_turn", "api_error_status": null}),
    ));
    steps.push(user_message("next"));
    steps.extend(simple_turn("msg_2", "still here", usage_json(1, 2, 0, 0)));
    fixture.script(steps);

    let mut client = fixture.client_with(&[("CHUI_CLAUDE_REAP_TIMEOUT_MS", "300")]);
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();

    submit(&mut client, &thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    assert!(matches!(
        &events.last().unwrap().event.event,
        EventKind::TurnCompleted { turn } if turn.error.is_none()
    ));

    tokio::time::sleep(Duration::from_millis(700)).await;
    #[cfg(unix)]
    assert!(alive(pid_in(&pid)), "process stayed alive past reap grace");

    submit(&mut client, &thread, "next", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(errors(&events).is_empty(), "{:?}", errors(&events));
    assert!(
        known(&events).iter().any(
            |item| matches!(item, KnownItem::AssistantMessage { text, .. } if text == "still here")
        ),
        "{:?}",
        known(&events)
    );
    assert_eq!(fixture.launches().len(), 1);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_follow_up_queued_before_an_error_result_runs_in_a_new_process_that_resumes() {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend([
        system("init", json!({})),
        message_start("msg_1"),
        json!({"sleep_ms": 1000}),
        result_error("error_during_execution", &["API Error: 529 overloaded"]),
        json!({"hang": true}),
    ]);
    fixture.script_for_launch(0, steps);
    let mut steps = handshake();
    steps.push(user_message("next"));
    steps.extend(simple_turn("msg_2", "resumed", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(1, steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    submit(&mut client, &thread, "next", "follow_up").await;
    client
        .until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1))
        .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    assert!(events.iter().any(|ev| matches!(
        &ev.event.event,
        EventKind::QueueUpdated {
            paused: true,
            pause_reason: Some(QueuePauseReason::TurnFailed),
            follow_up,
            ..
        } if follow_up.len() == 1
    )));
    assert_eq!(fixture.launches().len(), 1);
    submit_op(
        &mut client,
        &thread,
        json!({"kind": "set_queue_paused", "paused": false}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2, "{launches:?}");
    let id = arg_after(&launches[0], "--session-id").unwrap();
    assert_eq!(arg_after(&launches[1], "--resume"), Some(id));
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn after_claude_stops_taking_input_the_next_turn_runs_in_a_new_process_that_resumes() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch a.txt"});
    let mut steps = handshake();
    steps.push(user_message("one"));
    steps.extend(tool_message("msg_1", "toolu_touch", "Bash", &input));
    steps.extend([
        json!({"close_stdin": true}),
        can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
        json!({"sleep_ms": 1000}),
        result_ok("done"),
        json!({"hang": true}),
    ]);
    fixture.script_for_launch(0, steps);
    let mut steps = handshake();
    steps.push(user_message("two"));
    steps.extend(simple_turn("msg_2", "resumed", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(1, steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "one", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    let answer_write_fails = json!({"kind": "allow_once"});
    answer(&mut client, &thread, &approval, answer_write_fails).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    submit(&mut client, &thread, "two", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2, "{launches:?}");
    let id = arg_after(&launches[0], "--session-id").unwrap();
    assert_eq!(arg_after(&launches[1], "--resume"), Some(id));
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn closing_the_session_leaves_no_claude_or_grandchild_behind() {
    let fixture = Fixture::new();
    let (pid, child) = (fixture.path("fake.pid"), fixture.path("child.pid"));
    let mut steps = vec![json!({"self_pid": pid}), json!({"grandchild": child})];
    steps.extend(handshake());
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (fake, grandchild) = (pid_in(&pid), pid_in(&child));
    assert!(alive(fake) && alive(grandchild));
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    assert!(gone_within(fake, Duration::from_secs(6)).await);
    assert!(gone_within(grandchild, Duration::from_secs(6)).await);
    let status = client.finish().await;
    assert!(status.success(), "{status:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_client_reaps_fake_and_grandchild_even_when_stdin_reaches_eof() {
    for tail in [
        None,
        Some(user_message("never sent")),
        Some(json!({"hang": true})),
    ] {
        let fixture = Fixture::new();
        let (pid, child) = (fixture.path("fake.pid"), fixture.path("child.pid"));
        let mut steps = vec![json!({"self_pid": pid}), json!({"grandchild": child})];
        steps.extend(handshake());
        steps.extend(tail);
        fixture.script(steps);
        let mut client = fixture.client();
        open(&mut client, &fixture, None).await;
        let (fake, grandchild) = (pid_in(&pid), pid_in(&child));
        drop(client);
        assert!(gone_within(fake, Duration::from_secs(3)).await);
        assert!(gone_within(grandchild, Duration::from_secs(3)).await);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_claude_that_never_answers_initialize_times_out_and_is_killed() {
    let fixture = Fixture::new();
    let pid = fixture.path("fake.pid");
    fixture.script(vec![
        json!({"self_pid": pid}),
        expect(json!({"type": "control_request"})),
        json!({"hang": true}),
    ]);
    let mut client = fixture.client_with(&[("CHUI_CLAUDE_HANDSHAKE_TIMEOUT_MS", "1500")]);
    let error = client
        .call(
            "session/open",
            json!({"cwd": fixture.cwd, "runtime": "claude"}),
        )
        .await
        .unwrap_err();
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("timed out"), "{message}");
    assert!(gone_within(pid_in(&pid), Duration::from_secs(6)).await);
}

#[tokio::test]
async fn host_environment_variables_do_not_reach_claude() {
    let fixture = Fixture::new();
    fixture.script(handshake());
    let log = fixture.path("env.log");
    let stripped = [
        ("CLAUDECODE", "1"),
        ("CLAUDE_CODE_SESSION_ID", "outer"),
        ("CLAUDE_CODE_CHILD_SESSION", "1"),
        ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ("CLAUDE_CODE_EXECPATH", "/usr/bin/claude"),
        ("CLAUDE_CODE_MESSAGING_SOCKET", "/tmp/outer.sock"),
        ("CLAUDE_CODE_MESSAGING_TOKEN", "outer-token"),
        ("CLAUDE_CODE_SESSION_ATTENDED", "1"),
        ("CLAUDE_CODE_CHILD_NOTES_DIR", "/tmp/notes"),
        ("CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS", "1"),
        ("CLAUDE_CODE_SSE_PORT", "1234"),
        ("ELECTRON_RUN_AS_NODE", "1"),
    ];
    let kept = [
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        ("CLAUDE_CODE_USE_VERTEX", "1"),
        ("CLAUDE_CODE_USE_FOUNDRY", "1"),
        ("CLAUDE_CODE_USE_MANTLE", "1"),
        ("CLAUDE_CODE_PLUGIN_DIRS", "/keep/plugins"),
        ("CLAUDE_CODE_FORCE_TERMINAL_IMAGES", "1"),
        ("CLAUDE_CONFIG_DIR", "/keep/config"),
        ("ANTHROPIC_API_KEY", "keep-key"),
    ];
    let mut vars = vec![(FAKE_CLAUDE_ENV_LOG, log.to_str().unwrap())];
    vars.extend(stripped);
    vars.extend(kept);
    let mut client = fixture.client_with(&vars);
    open(&mut client, &fixture, None).await;
    let env = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = env.lines().collect();
    let names: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect();
    for (name, _) in stripped {
        assert!(!names.contains(&name), "{name} leaked:\n{env}");
    }
    for (name, value) in kept {
        let entry = format!("{name}={value}");
        assert!(lines.contains(&entry.as_str()), "{entry} missing:\n{env}");
    }
    assert!(
        env.contains(&format!("HOME={}", fixture.root.path().display())),
        "HOME is left alone:\n{env}"
    );
}

#[tokio::test]
async fn a_claude_turn_gets_snapshots_and_can_be_undone() {
    let fixture = Fixture::new();
    init_git_repo_with_file(&fixture.cwd, "src/hello.ts", "original\n");
    let mut steps = handshake();
    steps.push(user_message("edit"));
    steps.push(json!({"write": {"path": "src/hello.ts", "content": "changed by claude\n"}}));
    steps.extend(simple_turn("msg_1", "edited", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "edit", "follow_up").await;
    let events = client.until(is_completed).await;
    let item = user_message_item_id(&events);
    let at = json!({"thread_id": thread, "item_id": item});
    let rewind = client.ok("turn/rewind_check", at.clone()).await;
    assert_eq!(rewind["mode"], "snapshot", "{rewind}");
    assert!(rewind["snapshot_ref"].as_str().is_some(), "{rewind}");
    let check = client.ok("turn/check", at.clone()).await;
    assert_eq!(check["safe"], json!(["src/hello.ts"]), "{check}");
    client.ok("turn/undo", at).await;
    assert_eq!(
        std::fs::read_to_string(fixture.cwd.join("src/hello.ts")).unwrap(),
        "original\n"
    );
}

fn control(request: Value) -> Value {
    expect(json!({"type": "control_request", "request": request}))
}

fn control_ok(response: Value) -> Value {
    emit(json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": "$id", "response": response}}))
}

fn control_failed(error: &str, code: &str) -> Value {
    emit(json!({"type": "control_response", "response": {
        "subtype": "error", "request_id": "$id", "error": error, "error_code": code}}))
}

fn answered(request: Value) -> Vec<Value> {
    vec![control(request), control_ok(Value::Null)]
}

fn effort(level: &str) -> Vec<Value> {
    answered(json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": level}}))
}

fn thinking_cap(tokens: Value) -> Vec<Value> {
    answered(json!({"subtype": "set_max_thinking_tokens", "max_thinking_tokens": tokens}))
}

fn set_model(model: &str, resolved: &str) -> Vec<Value> {
    vec![
        control(json!({"subtype": "set_model", "model": model})),
        control_ok(json!({"model": resolved})),
    ]
}

fn listed_model(value: &str, resolved: &str, levels: &[&str]) -> Value {
    json!({"value": value, "resolvedModel": resolved, "displayName": value,
        "description": format!("{value} for tests"), "supportsEffort": !levels.is_empty(),
        "supportedEffortLevels": levels, "supportsAdaptiveThinking": true,
        "supportsThinkingOff": false})
}

fn listed_command(name: &str, description: &str, hint: &str) -> Value {
    json!({"name": name, "description": description, "argumentHint": hint})
}

fn builtin_command(name: &str) -> Value {
    json!({"name": name, "description": "built in", "argumentHint": "", "builtin": true,
        "aliases": [format!("{name}-alias")]})
}

/// `default` takes every effort; `lite` takes `low` and `medium` and one Claude level tiechui has
/// no name for.
fn catalogue() -> Value {
    json!({
        "models": [
            listed_model("default", "claude-fake-5", &["low", "medium", "high", "xhigh", "max"]),
            listed_model("lite", "claude-lite-5", &["low", "medium", "turbo"]),
        ],
        "commands": [
            listed_command("fix", "fix things (project)", "<bug>"),
            listed_command("review", "look it over (user)", ""),
            listed_command("deploy", "ship it (project)", "[env]"),
            builtin_command("compact"),
            listed_command("plug:tool", "a plugin skill (plugin)", ""),
        ],
    })
}

fn listing_handshake() -> Vec<Value> {
    let mut steps = initialize_with(catalogue());
    steps.extend([
        control(json!({"subtype":"get_settings"})),
        control_failed("unsupported get_settings", "unknown"),
    ]);
    steps
}

fn settings(applied: Value) -> [Value; 2] {
    [
        control(json!({"subtype":"get_settings"})),
        control_ok(json!({"applied":applied})),
    ]
}

fn ultracode_handshake(applied: Value) -> Vec<Value> {
    let mut steps = initialize_with(catalogue());
    steps.extend(settings(applied));
    steps
}

fn applied(effort: &str, ultracode: bool) -> Value {
    json!({"effort":effort,"ultracode":ultracode,"ultracodeAvailable":true})
}

fn apply_settings(flags: Value, observed: Value) -> Vec<Value> {
    let mut steps = answered(json!({"subtype":"apply_flag_settings","settings":flags}));
    steps.extend(settings(observed));
    steps
}

fn settings_sent(fixture: &Fixture) -> Vec<Value> {
    fixture
        .received()
        .into_iter()
        .filter(|frame| frame["request"]["subtype"] == "apply_flag_settings")
        .map(|frame| frame["request"]["settings"].clone())
        .collect()
}

async fn select_effort(client: &mut Client, thread: &str, effort: &str) {
    submit_op(client, thread, effort_op(effort)).await;
    let events = client
        .until(|kind| {
            matches!(kind, EventKind::Error { .. })
                || matches!(kind, EventKind::SessionUpdated {
                    runtime_options: Some(options), thinking: None, ..
                } if options.effort.as_deref() == Some(effort))
        })
        .await;
    assert!(errors(&events).is_empty(), "{events:?}");
}

#[tokio::test]
async fn get_settings_probe_retries_once_on_transient_error_and_recovers_ultracode() {
    let fixture = Fixture::new();
    let mut steps = initialize_with(catalogue());
    steps.extend([
        control(json!({"subtype":"get_settings"})),
        control_failed("temporary settings read timeout", "check_failed"),
    ]);
    steps.extend(settings(applied("high", false)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (models, _) = listed(&mut client, &opened).await;
    let default = models
        .iter()
        .find(|m| m.id == "default")
        .expect("default model listed");
    let efforts = &default
        .runtime_options
        .as_ref()
        .expect("runtime_options")
        .efforts;
    assert!(
        efforts.iter().any(|choice| choice.value == "ultracode"),
        "expected ultracode to recover after transient retry: {efforts:?}"
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn unconfirmed_ultracode_can_be_cleared_by_reselecting_the_previous_effort() {
    let fixture = Fixture::new();
    let enable = json!({"effortLevel":"xhigh","ultracode":true});
    let disable = json!({"effortLevel":"high","ultracode":false});
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(answered(
        json!({"subtype":"apply_flag_settings","settings":enable}),
    ));
    steps.extend([
        control(json!({"subtype":"get_settings"})),
        control_failed("cannot confirm", "unknown"),
    ]);
    steps.extend(apply_settings(disable.clone(), applied("high", false)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit_op(&mut client, thread, effort_op("ultracode")).await;
    until_error(&mut client, "cannot confirm").await;
    assert!(recorded_efforts(&opened.path).is_empty());
    select_effort(&mut client, thread, "high").await;
    assert_eq!(settings_sent(&fixture), [enable, disable]);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn ultracode_that_claude_does_not_restore_after_restart_is_not_reported_as_active() {
    let fixture = Fixture::new();
    let enable = json!({"effortLevel":"xhigh","ultracode":true});
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    fixture.script_for_launch(0, steps);
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(apply_settings(enable, applied("xhigh", false)));
    steps.push(user_message("check"));
    steps.extend(reply("post-restart", "ok"));
    fixture.script_for_launch(1, steps);
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options":{"effort":"ultracode"}}),
    )
    .await;
    let thread = &opened.thread_id.0;
    submit_op(&mut client, thread, run_command_op("permissions", "auto")).await;
    client.until(switched_to("auto")).await;
    submit(&mut client, thread, "check", "follow_up").await;
    client.until(is_completed).await;
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(json!(snap.runtime_options), json!({"effort":"xhigh"}));
    assert_eq!(
        recorded_efforts(&opened.path),
        [json!("ultracode"), json!("xhigh")]
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_model_switch_that_resets_ultracode_reapplies_the_same_confirmed_choice() {
    let fixture = Fixture::new();
    let mut models = catalogue();
    models["models"][1] = listed_model("other", "claude-other", &["high", "xhigh"]);
    let mut steps = initialize_with(models);
    steps.extend(settings(applied("high", false)));
    let enable = json!({"effortLevel":"xhigh","ultracode":true});
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    steps.extend(set_model("other", "claude-other"));
    steps.extend(settings(applied("high", false)));
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options":{"effort":"ultracode"}}),
    )
    .await;
    submit_op(&mut client, &opened.thread_id.0, set_model_op("other")).await;
    assert_eq!(until_model(&mut client, "other").await, "ultracode");
    assert_eq!(settings_sent(&fixture), [enable.clone(), enable]);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn selecting_a_normal_effort_clears_an_unapplied_ultracode_request() {
    let fixture = Fixture::new();
    let mut steps = ultracode_handshake(applied("high", false));
    let enable = json!({"effortLevel":"xhigh","ultracode":true});
    let disable = json!({"effortLevel":"medium","ultracode":false});
    steps.extend(apply_settings(
        enable.clone(),
        json!({
            "effort":"xhigh","ultracode":false,"ultracodeRequested":true,"ultracodeAvailable":false
        }),
    ));
    steps.extend(apply_settings(
        disable.clone(),
        json!({
            "effort":"medium","ultracode":false,"ultracodeRequested":false,"ultracodeAvailable":false
        }),
    ));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit_op(&mut client, thread, effort_op("ultracode")).await;
    until_error(&mut client, "ultracode").await;
    until_effort(&mut client, "xhigh").await;
    select_effort(&mut client, thread, "medium").await;
    assert_script_followed(&fixture);
    assert_eq!(settings_sent(&fixture), [enable, disable]);
}

#[tokio::test]
async fn ultracode_follows_the_selected_model_and_is_rechecked_after_a_permission_restart() {
    let fixture = Fixture::new();
    let enable = json!({"effortLevel":"xhigh","ultracode":true});
    let disable = json!({"effortLevel":"medium","ultracode":false});
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    steps.extend(set_model("lite", "claude-lite-5"));
    steps.extend(apply_settings(
        disable.clone(),
        json!({"effort":"medium","ultracode":false,"ultracodeAvailable":false}),
    ));
    steps.extend(set_model("default", "claude-fake-5"));
    steps.extend(settings(applied("high", false)));
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    fixture.script_for_launch(0, steps);
    let mut restart = ultracode_handshake(applied("high", false));
    restart.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    restart.push(user_message("continue"));
    restart.extend(reply("after-restart", "done"));
    fixture.script_for_launch(1, restart);
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options":{"effort":"ultracode"}}),
    )
    .await;
    let thread = &opened.thread_id.0;
    submit_op(&mut client, thread, set_model_op("lite")).await;
    assert_eq!(until_model(&mut client, "lite").await, "medium");
    submit_op(&mut client, thread, effort_op("ultracode")).await;
    until_error(&mut client, "does not support").await;
    submit_op(&mut client, thread, set_model_op("default")).await;
    let events = client
        .until(|kind| {
            matches!(kind, EventKind::Error { .. })
                || matches!(kind, EventKind::SessionUpdated { model, .. } if model.id == "default")
        })
        .await;
    assert_script_followed(&fixture);
    assert!(
        matches!(&events.last().unwrap().event.event, EventKind::SessionUpdated {
            runtime_options: Some(options), ..
        } if options.effort.as_deref() == Some("ultracode")),
        "{events:?}"
    );
    submit_op(&mut client, thread, run_command_op("permissions", "auto")).await;
    client.until(switched_to("auto")).await;
    submit(&mut client, thread, "continue", "follow_up").await;
    client.until(is_completed).await;
    assert_eq!(
        settings_sent(&fixture),
        [enable.clone(), disable, enable.clone(), enable]
    );
    assert_eq!(recorded_efforts(&opened.path), [json!("ultracode")]);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn ultracode_is_disabled_even_when_the_next_choice_is_the_off_cap() {
    let fixture = Fixture::new();
    let mut steps = ultracode_handshake(applied("xhigh", true));
    steps.extend(apply_settings(
        json!({"ultracode":false}),
        applied("xhigh", false),
    ));
    steps.extend(thinking_cap(json!(0)));
    steps.extend(thinking_cap(Value::Null));
    steps.extend(apply_settings(
        json!({"ultracode":true,"effortLevel":"xhigh"}),
        applied("xhigh", true),
    ));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    for next in ["off", "ultracode"] {
        select_effort(&mut client, thread, next).await;
    }
    assert_script_followed(&fixture);
    assert_eq!(
        settings_sent(&fixture),
        [
            json!({"ultracode":false}),
            json!({"ultracode":true,"effortLevel":"xhigh"})
        ]
    );
    assert_eq!(
        recorded_efforts(&opened.path),
        [json!("off"), json!("ultracode")]
    );
}

#[tokio::test]
async fn ultracode_rejected_by_applied_settings_reports_xhigh_and_drops_the_unavailable_choice() {
    let fixture = Fixture::new();
    let requested = json!({"effortLevel":"xhigh","ultracode":true});
    let observed = json!({"effort":"xhigh","ultracode":false,"ultracodeRequested":true,"ultracodeAvailable":false});
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(apply_settings(requested.clone(), observed.clone()));
    fixture.script_for_launch(0, steps);
    fixture.script_for_launch(1, ultracode_handshake(observed));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    let receipt = client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":effort_op("ultracode")}),
        )
        .await;
    let events = client
        .until(|kind| matches!(kind, EventKind::Error { .. }))
        .await;
    let refusal = &events.last().unwrap().event;
    assert_eq!(json!(refusal.submission_id), receipt["submission_id"]);
    assert!(
        matches!(&refusal.event, EventKind::Error { message }
            if message.contains("ultracode") && message.contains("xhigh")),
        "{refusal:?}"
    );
    let corrected = client
        .until(|kind| matches!(kind, EventKind::SessionUpdated { .. }))
        .await;
    let update = &corrected.last().unwrap().event;
    assert_eq!(json!(update.submission_id), receipt["submission_id"]);
    assert!(matches!(&update.event, EventKind::SessionUpdated {
            thinking: None, runtime_options: Some(options), ..
        } if options.effort.as_deref() == Some("xhigh")));
    let events = client
        .until(|kind| matches!(kind, EventKind::ModelsUpdated { .. }))
        .await;
    let EventKind::ModelsUpdated { models } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    assert!(!models.is_empty());
    for model in models {
        let options = model.runtime_options.as_ref().unwrap();
        assert!(options.efforts.iter().all(|item| item.value != "ultracode"));
    }
    submit_op(&mut client, thread, effort_op("ultracode")).await;
    until_error(&mut client, "does not support").await;
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert_eq!(session_state(&reopened.events).1, "xhigh");
    assert_eq!(recorded_efforts(&opened.path), [json!("xhigh")]);
    assert_eq!(settings_sent(&fixture), [requested]);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn ultracode_applies_as_xhigh_and_a_flag_and_clears_on_the_same_conversation_after_reopen() {
    let fixture = Fixture::new();
    let enable = json!({"effortLevel":"xhigh","ultracode":true});
    let disable = json!({"effortLevel":"high","ultracode":false});
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    steps.push(user_message("one"));
    steps.extend(reply("msg_1", "ready"));
    fixture.script_for_launch(0, steps);
    let mut steps = ultracode_handshake(applied("high", false));
    steps.extend(apply_settings(enable.clone(), applied("xhigh", true)));
    steps.extend(apply_settings(disable.clone(), applied("high", false)));
    steps.push(user_message("two"));
    steps.extend(reply("msg_2", "done"));
    fixture.script_for_launch(1, steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    select_effort(&mut client, thread, "ultracode").await;
    assert_script_followed(&fixture);
    submit(&mut client, thread, "one", "follow_up").await;
    client.until(is_completed).await;
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert_eq!(
        json!(reopened.runtime_options),
        json!({"effort":"ultracode"})
    );
    assert_eq!(session_state(&reopened.events).1, "ultracode");
    select_effort(&mut client, thread, "high").await;
    submit(&mut client, thread, "two", "follow_up").await;
    client.until(is_completed).await;
    let current = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(json!(current.runtime_options), json!({"effort":"high"}));
    assert_eq!(settings_sent(&fixture), [enable.clone(), enable, disable]);
    assert_eq!(
        recorded_efforts(&opened.path),
        [json!("ultracode"), json!("high")]
    );
    let launches = fixture.launches();
    assert_eq!(
        arg_after(&launches[1], "--resume"),
        arg_after(&launches[0], "--session-id")
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn ultracode_needs_xhigh_and_session_availability_and_reflects_applied_settings() {
    for available in [true, false] {
        let fixture = Fixture::new();
        let mut models = catalogue();
        let mut fixed = listed_model("fixed", "claude-fixed", &["xhigh"]);
        fixed["supportsEffort"] = json!(false);
        models["models"].as_array_mut().unwrap().push(fixed);
        let mut steps = initialize_with(models);
        steps.extend([
            control(json!({"subtype":"get_settings"})),
            control_ok(json!({
                "effective":{"effortLevel":"xhigh","ultracode":true},
                "applied":{"effort":"xhigh","ultracode":available,
                    "ultracodeRequested":true,"ultracodeAvailable":available}
            })),
        ]);
        fixture.script(steps);
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        let (models, _) = listed(&mut client, &opened).await;
        let offered: Vec<_> = models
            .iter()
            .flat_map(|model| {
                assert!(model.thinking_levels.is_empty());
                model
                    .runtime_options
                    .as_ref()
                    .unwrap()
                    .efforts
                    .iter()
                    .filter(|item| item.value == "ultracode")
                    .map(|item| (model.id.as_str(), item.label.as_str()))
            })
            .collect();
        let expected = if available {
            vec![("default", "Ultracode")]
        } else {
            vec![]
        };
        assert_eq!(offered, expected);
        let current = if available { "ultracode" } else { "xhigh" };
        assert_eq!(session_state(&opened.events).1, current);
        assert_eq!(json!(opened.runtime_options), json!({"effort":current}));
        if !available {
            submit_op(&mut client, &opened.thread_id.0, effort_op("ultracode")).await;
            until_error(&mut client, "ultracode").await;
        }
        assert!(recorded_efforts(&opened.path).is_empty());
        assert!(settings_sent(&fixture).is_empty());
        assert_script_followed(&fixture);
    }
}

/// `fix` is a project skill, `review` a user skill (`HOME` is the fixture's root); `deploy` is a
/// custom command and has no skill directory.
fn write_skill_dirs(fixture: &Fixture) {
    for dir in [
        fixture.cwd.join(".claude/skills/fix"),
        fixture.path(".claude/skills/review"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\ndescription: test\n---\nDo it.\n",
        )
        .unwrap();
    }
    let commands = fixture.cwd.join(".claude/commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("deploy.md"), "Ship it.\n").unwrap();
}

fn claude_model(id: &str, efforts: &[&str], default: &str) -> ModelInfo {
    ModelInfo {
        provider: "claude".into(),
        id: id.into(),
        context_window: 0,
        reasoning: true,
        runtime_options: Some(Box::new(RuntimeModelOptions {
            efforts: efforts
                .iter()
                .map(|value| RuntimeOption::new(value))
                .collect(),
            default_effort: Some(default.to_owned()),
            ..RuntimeModelOptions::default()
        })),
        thinking_levels: Vec::new(),
    }
}

fn menu_entry(name: &str, description: &str, hint: Option<&str>, kind: CommandKind) -> CommandInfo {
    CommandInfo {
        name: name.into(),
        description: description.into(),
        argument_hint: hint.map(str::to_owned),
        kind,
    }
}

fn set_model_op(model: &str) -> Value {
    json!({"kind": "set_model", "provider": "claude", "model": model})
}

fn run_command_op(name: &str, arguments: &str) -> Value {
    json!({"kind": "run_command", "name": name, "arguments": arguments})
}

fn command_lists(events: &[SessionEvent]) -> Vec<Vec<CommandInfo>> {
    events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::CommandsUpdated { commands } => Some(commands.clone()),
            _ => None,
        })
        .collect()
}

async fn open_with(client: &mut Client, fixture: &Fixture, extra: Value) -> Snapshot {
    let mut params = json!({"cwd": fixture.cwd, "runtime": "claude"});
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    snapshot(client.ok("session/open", params).await)
}

#[tokio::test]
async fn the_catalogue_and_the_menu_are_listed_with_skills_told_apart_and_kept_current() {
    use CommandKind::{Command, Skill};
    let fixture = Fixture::new();
    write_skill_dirs(&fixture);
    let mut steps = listing_handshake();
    steps.push(user_message("go"));
    steps.push(system(
        "init",
        json!({"model": "claude-fake", "skills": ["fix", "review", "plug:tool"]}),
    ));
    steps.extend(reply("msg_1", "ok"));
    steps.push(system(
        "commands_changed",
        json!({"commands": [
            listed_command("fix", "fix things (project)", "<bug>"),
            listed_command("plug:tool", "a plugin skill (plugin)", ""),
            listed_command("lint", "lint it (project)", ""),
            builtin_command("compact"),
        ]}),
    ));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (models, commands) = listed(&mut client, &opened).await;
    let default = claude_model(
        "default",
        &["off", "low", "medium", "high", "xhigh", "max"],
        "high",
    );
    assert_eq!(
        models,
        [
            default.clone(),
            claude_model("lite", &["off", "low", "medium", "turbo"], "medium")
        ]
    );
    let fix = menu_entry("fix", "fix things (project)", Some("<bug>"), Skill);
    assert_eq!(
        commands,
        [
            fix.clone(),
            menu_entry("review", "look it over (user)", None, Skill),
            menu_entry("deploy", "ship it (project)", Some("[env]"), Command),
            menu_entry("plug:tool", "a plugin skill (plugin)", None, Command),
        ],
        "no built-ins; a skill directory makes a skill"
    );
    assert_eq!(
        session_state(&opened.events),
        (default, "high"),
        "Claude's default model at the effort it runs without one"
    );

    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client
        .until(|kind| {
            matches!(kind, EventKind::CommandsUpdated { commands }
                if commands.iter().any(|command| command.name == "lint"))
        })
        .await;
    let plugin = menu_entry("plug:tool", "a plugin skill (plugin)", None, Skill);
    let lists = command_lists(&events);
    assert_eq!(
        lists[lists.len() - 2..],
        [
            vec![
                fix.clone(),
                menu_entry("review", "look it over (user)", None, Skill),
                menu_entry("deploy", "ship it (project)", Some("[env]"), Command),
                plugin.clone(),
            ],
            vec![
                fix,
                plugin,
                menu_entry("lint", "lint it (project)", None, Command)
            ],
        ],
        "`init` names the skills Claude loaded; `commands_changed` replaces the menu"
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_model_switch_is_a_set_model_request_recorded_in_the_session_and_refusals_say_why() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend([
        control(json!({"subtype": "set_model", "model": "nope"})),
        control_failed("Model nope was not found", "not_found"),
        control(json!({"subtype": "set_model", "model": "locked"})),
        control_failed(
            "Your organization does not allow locked",
            "restricted_by_org",
        ),
        control(json!({"subtype": "set_model", "model": "gone"})),
        control_failed("Invalid API key · Please run /login", "auth_failed"),
        control(json!({"subtype": "set_model", "model": "odd"})),
        control_failed("API error: 503 · model not changed", "check_failed"),
    ]);
    steps.extend(set_model("lite", "claude-lite-5"));
    steps.extend(effort("medium"));
    steps.push(user_message("go"));
    steps.extend(simple_turn("msg_1", "ok", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();

    submit_op(&mut client, &thread, set_model_op("nope")).await;
    assert_eq!(
        until_error(&mut client, "nope").await,
        "claude 找不到模型 nope"
    );
    submit_op(&mut client, &thread, set_model_op("locked")).await;
    let refused = until_error(&mut client, "locked").await;
    assert!(refused.contains("受限"), "{refused}");
    submit_op(&mut client, &thread, set_model_op("gone")).await;
    let refused = until_error(&mut client, "登录").await;
    assert!(refused.contains("未登录"), "{refused}");
    submit_op(&mut client, &thread, set_model_op("odd")).await;
    until_error(&mut client, "API error: 503 · model not changed").await;
    submit_op(&mut client, &thread, set_model_op("lite")).await;
    assert_eq!(until_model(&mut client, "lite").await, "medium");
    submit(&mut client, &thread, "go", "follow_up").await;
    client.until(is_completed).await;

    assert_script_followed(&fixture);
    let models: Vec<_> = entries(&opened.path, "model_change")
        .iter()
        .map(|entry| entry["model"].clone())
        .collect();
    assert_eq!(models, [json!({"provider": "claude", "model": "lite"})]);
    assert!(recorded_efforts(&opened.path).is_empty());
}

#[tokio::test]
async fn effort_and_thinking_switches_are_control_requests_that_apply_from_the_next_turn() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend(effort("low"));
    steps.extend([
        user_message("one"),
        system("init", json!({})),
        message_start("msg_1"),
    ]);
    // Taken while the turn runs.
    steps.extend(effort("high"));
    steps.extend(streamed_block("msg_1", 0, "text", &["one"]));
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "end_turn"));
    steps.push(result_ok("one"));
    steps.extend(thinking_cap(json!(0)));
    steps.push(user_message("two"));
    steps.extend(simple_turn("msg_2", "two", usage_json(1, 1, 0, 0)));
    // Leaving `off` lifts the cap before the effort.
    steps.extend(thinking_cap(Value::Null));
    steps.extend(effort("medium"));
    steps.push(user_message("three"));
    steps.extend(simple_turn("msg_3", "three", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options": {"effort": "low"}}),
    )
    .await;
    assert_eq!(session_state(&opened.events).1, "low");
    assert_eq!(arg_after(&fixture.launches()[0], "--effort"), None);
    let thread = opened.thread_id.0.clone();

    submit(&mut client, &thread, "one", "follow_up").await;
    until_turn_started(&mut client).await;
    submit_op(&mut client, &thread, effort_op("high")).await;
    until_effort(&mut client, "high").await;
    submit_op(&mut client, &thread, effort_op("minimal")).await;
    let refused = until_error(&mut client, "minimal").await;
    assert!(
        refused.contains("low, medium, high, xhigh, max"),
        "{refused}"
    );
    client.until(is_completed).await;
    submit_op(&mut client, &thread, effort_op("off")).await;
    until_effort(&mut client, "off").await;
    submit(&mut client, &thread, "two", "follow_up").await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, effort_op("medium")).await;
    until_effort(&mut client, "medium").await;
    submit(&mut client, &thread, "three", "follow_up").await;
    client.until(is_completed).await;

    assert_script_followed(&fixture);
    let levels = recorded_efforts(&opened.path);
    assert_eq!(
        levels,
        [json!("low"), json!("high"), json!("off"), json!("medium")]
    );
}

#[tokio::test]
async fn a_model_without_the_requested_effort_uses_its_default_and_the_request_comes_back() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend(effort("low"));
    steps.extend(effort("high"));
    steps.extend(set_model("lite", "claude-lite-5"));
    steps.extend(effort("medium"));
    steps.extend(set_model("default", "claude-fake-5"));
    steps.extend(settings(
        json!({"ultracode":false,"ultracodeAvailable":false}),
    ));
    steps.extend(effort("high"));
    steps.push(user_message("go"));
    steps.extend(simple_turn("msg_1", "ok", usage_json(1, 1, 0, 0)));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options": {"effort": "low"}}),
    )
    .await;
    let thread = opened.thread_id.0.clone();

    submit_op(&mut client, &thread, effort_op("high")).await;
    until_effort(&mut client, "high").await;
    submit_op(&mut client, &thread, set_model_op("lite")).await;
    assert_eq!(until_model(&mut client, "lite").await, "medium");
    submit_op(&mut client, &thread, set_model_op("default")).await;
    assert_eq!(until_model(&mut client, "default").await, "high");
    submit(&mut client, &thread, "go", "follow_up").await;
    client.until(is_completed).await;
    assert_script_followed(&fixture);
}

fn switched_to(mode: &'static str) -> impl Fn(&EventKind) -> bool {
    move |kind| {
        matches!(kind, EventKind::Extension { name, data }
            if name == PERMISSION_MODE_EVENT && *data == mode)
    }
}

#[tokio::test]
async fn a_restart_without_a_catalogue_drops_the_old_choices_and_selection() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend(effort("low"));
    fixture.script_for_launch(0, steps);
    fixture.script_for_launch(1, handshake());
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options": {"effort": "low"}}),
    )
    .await;
    let thread = opened.thread_id.0;
    submit_op(&mut client, &thread, run_command_op("permissions", "auto")).await;
    client.until(switched_to("auto")).await;
    client
        .until(|kind| matches!(kind, EventKind::ModelsUpdated { models } if models.is_empty()))
        .await;
    let current = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(json!(current.runtime_options), json!({}));
    let model = current
        .events
        .iter()
        .find_map(|ev| match &ev.event {
            EventKind::SessionUpdated { model, .. } => Some(model),
            _ => None,
        })
        .unwrap();
    assert!(model.runtime_options.as_ref().unwrap().efforts.is_empty());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn an_idle_permission_switch_restarts_claude_on_the_same_session_with_its_model_and_effort() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend(effort("medium"));
    steps.extend(set_model("lite", "claude-lite-5"));
    steps.push(user_message("one"));
    steps.extend(simple_turn("msg_1", "one", usage_json(2, 7, 100, 50)));
    fixture.script_for_launch(0, steps);
    let mut steps = listing_handshake();
    steps.extend(effort("medium"));
    steps.push(message_start("msg_1"));
    steps.extend(message_end("msg_1", usage_json(2, 7, 100, 50), "end_turn"));
    steps.push(user_message("two"));
    steps.extend(simple_turn("msg_2", "two", usage_json(1, 3, 200, 0)));
    fixture.script_for_launch(1, steps);
    let mut client = fixture.client();
    let opened = open_with(
        &mut client,
        &fixture,
        json!({"runtime_options": {"effort": "medium"}}),
    )
    .await;
    let thread = opened.thread_id.0.clone();

    submit_op(&mut client, &thread, set_model_op("lite")).await;
    until_model(&mut client, "lite").await;
    submit(&mut client, &thread, "one", "follow_up").await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, run_command_op("permissions", "auto")).await;
    client.until(switched_to("auto")).await;
    submit(&mut client, &thread, "two", "follow_up").await;
    let events = client.until(is_completed).await;

    assert_script_followed(&fixture);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 2, "{launches:?}");
    let id = arg_after(&launches[0], "--session-id").unwrap();
    let argv = &launches[1];
    assert_eq!(arg_after(argv, "--permission-mode"), Some("auto"));
    assert_eq!(arg_after(argv, "--resume"), Some(id));
    assert!(!argv.iter().any(|arg| arg == "--session-id"), "{argv:?}");
    assert_eq!(arg_after(argv, "--model"), Some("lite"));
    assert_eq!(arg_after(argv, "--effort"), None);
    assert_eq!(saved_claude_session_id(&opened.path), id);
    let used = usages(&events);
    assert_eq!(used.len(), 1, "msg_1 was already counted: {used:?}");
    let replies: Vec<_> = known(&events)
        .into_iter()
        .filter_map(|item| match item {
            KnownItem::AssistantMessage { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(replies, ["two"]);
}

#[tokio::test]
async fn a_permission_switch_is_refused_while_a_turn_runs_an_approval_waits_or_an_agent_runs() {
    let fixture = Fixture::new();
    let input = json!({"command": "touch a.txt", "description": "Create a.txt"});
    let mut steps = listing_handshake();
    steps.extend([
        user_message("one"),
        system("init", json!({})),
        message_start("msg_a"),
        user_message("go on"),
        steer::command_lifecycle("started"),
    ]);
    steps.extend(streamed_block("msg_a", 0, "text", &["done"]));
    steps.extend(message_end("msg_a", usage_json(1, 1, 0, 0), "end_turn"));
    steps.push(result_ok("done"));
    steps.extend([user_message("two"), system("init", json!({}))]);
    steps.extend(tool_message("msg_b", "toolu_touch", "Bash", &input));
    steps.extend([
        can_use_tool("perm-1", "Bash", &input, "toolu_touch"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": input}),
        ),
    ]);
    steps.extend(message_end("msg_b", usage_json(1, 1, 0, 0), "tool_use"));
    steps.push(tool_result("toolu_touch", json!("ok"), false));
    steps.extend(reply("msg_c", "touched"));
    steps.push(user_message("three"));
    steps.extend(background_spawn("agent-1", "toolu_agent"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let switch = run_command_op("permissions", "yolo");

    submit(&mut client, &thread, "one", "follow_up").await;
    until_turn_started(&mut client).await;
    submit_op(&mut client, &thread, switch.clone()).await;
    until_error(&mut client, "回合运行中无法切换权限").await;
    submit(&mut client, &thread, "go on", "steer").await;
    client.until(is_completed).await;

    submit(&mut client, &thread, "two", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    submit_op(&mut client, &thread, switch.clone()).await;
    until_error(&mut client, "有待处理的审批").await;
    answer(
        &mut client,
        &thread,
        &approval,
        json!({"kind": "allow_once"}),
    )
    .await;
    client.until(is_completed).await;

    submit(&mut client, &thread, "three", "follow_up").await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, switch).await;
    let events = client
        .until(|kind| matches!(kind, EventKind::Error { message } if message.contains("后台子代理仍在运行")))
        .await;
    assert!(
        !events.iter().any(|e| switched_to("yolo")(&e.event.event)),
        "no switch was made"
    );
    assert_eq!(fixture.launches().len(), 1);
    assert_script_followed(&fixture);
}

async fn submit_content(client: &mut Client, thread: &str, content: Value, delivery: &str) {
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": delivery,
                "content": content}}),
        )
        .await;
}

#[tokio::test]
async fn the_last_skill_mentioned_opens_the_message_and_commands_run_as_prompts() {
    let image = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": PNG_1X1}});
    let fixture = Fixture::new();
    write_skill_dirs(&fixture);
    let mut steps = listing_handshake();
    steps.extend([
        user_message("/fix please $review this, then it"),
        system("init", json!({})),
        message_start("msg_1"),
        user_message("/review and"),
        steer::command_lifecycle("started"),
    ]);
    steps.extend(streamed_block("msg_1", 0, "text", &["ok"]));
    steps.extend(message_end("msg_1", usage_json(1, 1, 0, 0), "end_turn"));
    steps.push(result_ok("ok"));
    let mut turn = 1;
    for sent in [
        "/review the diff",
        "/fix the bug, then $review it",
        "/deploy now, with $review",
        "keep $deploy, src/fix, /fixer and price$review",
    ] {
        turn += 1;
        steps.push(user_message(sent));
        steps.extend(simple_turn(
            &format!("msg_{turn}"),
            "ok",
            usage_json(1, 1, 0, 0),
        ));
    }
    steps.push(expect(json!({"type": "user", "message": {"role": "user",
        "content": [image, {"type": "text", "text": "/review look at"}]}})));
    steps.extend(simple_turn("msg_7", "ok", usage_json(1, 1, 0, 0)));
    for (sent, msg) in [("/fix the tests", "msg_8"), ("/deploy", "msg_9")] {
        steps.push(user_message(sent));
        steps.extend(simple_turn(msg, "ok", usage_json(1, 1, 0, 0)));
    }
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    listed(&mut client, &opened).await;

    submit(
        &mut client,
        &thread,
        "please $review this, then /fix it",
        "follow_up",
    )
    .await;
    until_turn_started(&mut client).await;
    submit(&mut client, &thread, "and $review", "steer").await;
    client.until(is_completed).await;
    for typed in [
        "$review the diff",
        "/fix the bug, then $review it",
        "/deploy now, with $review",
        "keep $deploy, src/fix, /fixer and price$review",
    ] {
        submit(&mut client, &thread, typed, "follow_up").await;
        client.until(is_completed).await;
    }
    submit_content(
        &mut client,
        &thread,
        json!([{"kind": "text", "text": "look at $review"},
            {"kind": "image", "mime_type": "image/png", "data": PNG_1X1}]),
        "follow_up",
    )
    .await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, run_command_op("nope", "")).await;
    until_error(&mut client, "nope").await;
    submit_op(
        &mut client,
        &thread,
        json!({"kind": "command_input", "name": "fix", "data": {}}),
    )
    .await;
    until_error(&mut client, "fix").await;
    submit_op(&mut client, &thread, run_command_op("fix", "  the tests ")).await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, run_command_op("deploy", "")).await;
    client.until(is_completed).await;
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn reopening_and_a_restart_after_an_error_keep_the_switched_model_and_thinking() {
    let fixture = Fixture::new();
    let mut steps = listing_handshake();
    steps.extend(effort("low"));
    steps.extend(set_model("lite", "claude-lite-5"));
    steps.extend(thinking_cap(json!(0)));
    steps.push(user_message("one"));
    steps.extend(simple_turn("msg_1", "one", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(0, steps);
    let mut steps = listing_handshake();
    steps.extend(thinking_cap(json!(0)));
    steps.extend([
        user_message("two"),
        system("init", json!({})),
        message_start("msg_2"),
        result_error("error_during_execution", &["API Error: 529 overloaded"]),
    ]);
    fixture.script_for_launch(1, steps);
    let mut steps = listing_handshake();
    steps.extend(thinking_cap(json!(0)));
    steps.push(user_message("three"));
    steps.extend(simple_turn("msg_3", "three", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(2, steps);

    let path = {
        let mut client = fixture.client();
        let opened = open_with(
            &mut client,
            &fixture,
            json!({"runtime_options": {"effort": "low"}}),
        )
        .await;
        let thread = opened.thread_id.0.clone();
        submit_op(&mut client, &thread, set_model_op("lite")).await;
        until_model(&mut client, "lite").await;
        submit_op(&mut client, &thread, effort_op("off")).await;
        until_effort(&mut client, "off").await;
        submit(&mut client, &thread, "one", "follow_up").await;
        client.until(is_completed).await;
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        opened.path
    };
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    let (model, effort) = session_state(&reopened.events);
    assert_eq!((model.id.as_str(), effort), ("lite", "off"));
    let thread = reopened.thread_id.0.clone();
    submit(&mut client, &thread, "two", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    submit(&mut client, &thread, "three", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);

    assert_script_followed(&fixture);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 3, "{launches:?}");
    let id = arg_after(&launches[0], "--session-id").unwrap();
    for argv in &launches[1..] {
        assert_eq!(arg_after(argv, "--resume"), Some(id), "{argv:?}");
        assert_eq!(arg_after(argv, "--model"), Some("lite"), "{argv:?}");
        for flag in ["--thinking", "--effort"] {
            assert!(!argv.iter().any(|arg| arg == flag), "{flag} in {argv:?}");
        }
    }
}

#[tokio::test]
async fn reopening_restores_multiple_failed_errors_interrupted_and_completed_turns() {
    let fixture = Fixture::new();
    let mut launch0 = handshake();
    launch0.extend([
        user_message("fail one"),
        system("init", json!({})),
        message_start("msg_1"),
        result_error("error_during_execution", &["API Error: 529 overloaded"]),
    ]);
    fixture.script_for_launch(0, launch0);

    let mut launch1 = handshake();
    launch1.extend([
        user_message("stop me"),
        message_start("msg_2"),
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
        frame(
            "result",
            json!({"subtype": "error_during_execution", "is_error": true, "result": null,
                "errors": ["[ede_diagnostic]"], "terminal_reason": "aborted_streaming"}),
        ),
        user_message("fail two"),
        message_start("msg_3"),
        result_error("error_during_execution", &["quota exceeded for model"]),
    ]);
    fixture.script_for_launch(1, launch1);

    let mut launch2 = handshake();
    launch2.push(user_message("succeed"));
    launch2.extend(simple_turn("msg_4", "all good", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(2, launch2);
    fixture.script_for_launch(3, handshake());

    let expected = vec![
        (TurnStatus::Failed, Some("API Error: 529 overloaded".into())),
        (TurnStatus::Interrupted, None),
        (TurnStatus::Failed, Some("quota exceeded for model".into())),
        (TurnStatus::Completed, None),
    ];

    let path = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        let thread = opened.thread_id.0.clone();

        submit(&mut client, &thread, "fail one", "follow_up").await;
        let t1 = turns_completed(&client.until(is_completed).await)
            .pop()
            .unwrap();
        assert_eq!(
            (t1.status, t1.error.as_deref()),
            (TurnStatus::Failed, Some("API Error: 529 overloaded"))
        );

        submit(&mut client, &thread, "stop me", "follow_up").await;
        let started = client
            .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
            .await;
        let EventKind::TurnStarted { turn } = &started.last().unwrap().event.event else {
            unreachable!()
        };
        client
            .ok("session/submit", interrupt(&thread, &turn.id))
            .await;
        let t2 = turns_completed(&client.until(is_completed).await)
            .pop()
            .unwrap();
        assert_eq!(
            (t2.status, t2.error.as_deref()),
            (TurnStatus::Interrupted, None)
        );

        submit(&mut client, &thread, "fail two", "follow_up").await;
        let t3 = turns_completed(&client.until(is_completed).await)
            .pop()
            .unwrap();
        assert_eq!(
            (t3.status, t3.error.as_deref()),
            (TurnStatus::Failed, Some("quota exceeded for model"))
        );

        submit(&mut client, &thread, "succeed", "follow_up").await;
        let t4 = turns_completed(&client.until(is_completed).await)
            .pop()
            .unwrap();
        assert_eq!(
            (t4.status, t4.error.as_deref()),
            (TurnStatus::Completed, None)
        );

        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread}))
                .await,
        );
        let EventKind::ThreadStarted { thread: live, .. } = &snap.events[0].event else {
            panic!("expected ThreadStarted first: {:?}", snap.events[0].event);
        };
        assert_eq!(
            live.turns
                .iter()
                .map(|t| (t.status, t.error.clone()))
                .collect::<Vec<_>>(),
            expected
        );

        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        opened.path
    };

    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    let EventKind::ThreadStarted {
        thread: restored, ..
    } = &reopened.events[0].event
    else {
        panic!(
            "expected ThreadStarted first: {:?}",
            reopened.events[0].event
        );
    };
    assert_eq!(
        restored
            .turns
            .iter()
            .map(|t| (t.status, t.error.clone()))
            .collect::<Vec<_>>(),
        expected
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn permission_mode_persists_on_reopen_and_legacy_reports_default_rules() {
    let fixture = Fixture::new();
    fixture.script_for_launch(0, listing_handshake());
    fixture.script_for_launch(1, listing_handshake());
    fixture.script_for_launch(2, listing_handshake());
    fixture.script_for_launch(3, listing_handshake());

    let path = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        assert_eq!(permission_mode_of(&opened).as_deref(), Some("rules"));
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        opened.path
    };
    let legacy_store = tiechui_session::SessionStore::open_read_only(
        Path::new(&path),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(tiechui_session::stored_permission_mode(&legacy_store), None);

    {
        let mut client = fixture.client();
        let legacy = snapshot(client.ok("session/open", json!({"path": path})).await);
        assert_eq!(permission_mode_of(&legacy).as_deref(), Some("rules"));
        submit_op(
            &mut client,
            &legacy.thread_id.0,
            run_command_op("permissions", "auto"),
        )
        .await;
        client.until(switched_to("auto")).await;
        client
            .ok("session/close", json!({"thread_id": legacy.thread_id}))
            .await;
    }

    {
        let mut client = fixture.client();
        let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
        assert_eq!(permission_mode_of(&reopened).as_deref(), Some("auto"));
        client
            .ok("session/close", json!({"thread_id": reopened.thread_id}))
            .await;
    }

    assert_script_followed(&fixture);
    let launches = fixture.launches();
    assert_eq!(launches.len(), 4, "{launches:?}");
    assert_eq!(arg_after(&launches[0], "--permission-mode"), Some("manual"));
    assert_eq!(arg_after(&launches[1], "--permission-mode"), Some("manual"));
    assert_eq!(arg_after(&launches[2], "--permission-mode"), Some("auto"));
    assert_eq!(arg_after(&launches[3], "--permission-mode"), Some("auto"));
}

#[test]
fn unknown_script_step_key_causes_fake_claude_to_fail_with_clear_error() {
    let cases = [
        (json!({"expekt": {"type": "user"}}), "expekt"),
        (
            json!({"write": {"path": "a.txt", "content": "hi", "extra_key": true}}),
            "extra_key",
        ),
    ];
    for (bad_step, expected_needle) in cases {
        let fixture = Fixture::new();
        fixture.script(vec![bad_step]);
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_fake-claude"))
            .env(FAKE_CLAUDE_SCRIPT, fixture.path("script.ndjson"))
            .env(FAKE_CLAUDE_LOG, fixture.path("fake.log"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "fake-claude must exit non-zero on unknown key `{expected_needle}`"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("invalid script step") && stderr.contains(expected_needle),
            "expected clear error mentioning `{expected_needle}`, got stderr:\n{stderr}"
        );
    }
}

#[tokio::test]
async fn interrupt_right_after_root_turn_ends_before_derived_turn_opens_still_reaches_background_subagent()
 {
    let fixture = Fixture::new();
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "$id", "response": {"still_queued": []}}})),
    ]);
    steps.extend(task_ended("a1", "toolu_agent", "stopped", "Agent stopped"));
    steps.push(user_message("after"));
    steps.extend(simple_turn("msg_after", "ok", usage_json(1, 1, 0, 0)));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();

    submit(&mut client, &thread, "go", "follow_up").await;
    let root = client.until(is_completed).await;
    assert_eq!(completed_status(&root), TurnStatus::Completed);

    submit_op(&mut client, &thread, json!({"kind": "interrupt_idle"})).await;
    let derived_events = client.until(is_completed).await;
    assert_eq!(completed_status(&derived_events), TurnStatus::Interrupted);
    assert_eq!(
        states_of(&subagent_states(&derived_events), "a1").last(),
        Some(&(SubagentState::Interrupted, Some("Agent stopped".into())))
    );

    submit(&mut client, &thread, "after", "follow_up").await;
    let after = client.until(is_completed).await;
    assert_eq!(completed_status(&after), TurnStatus::Completed);
    assert_script_followed(&fixture);
}

fn claude_mcp_files_in(home: &Path) -> Vec<std::path::PathBuf> {
    let run_dir = home.join("run");
    let Ok(entries) = std::fs::read_dir(run_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("claude-mcp-") && name.ends_with(".json"))
        })
        .collect()
}

#[tokio::test]
async fn builtin_mcp_config_file_is_private_rotated_on_respawn_and_cleaned_up_on_close_or_failure()
{
    let fixture = Fixture::new();
    fixture.script_for_launch(0, handshake());
    fixture.script_for_launch(1, handshake());
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("rules")).await;
    let thread = opened.thread_id.0.clone();

    let first_argv = fixture.launches()[0].clone();
    let first_path = std::path::PathBuf::from(arg_after(&first_argv, "--mcp-config").unwrap());
    let run_dir = fixture.path("home").join("run");
    assert_eq!(first_path.parent(), Some(run_dir.as_path()));
    assert!(first_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&run_dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&first_path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }
    let first_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&first_path).unwrap()).unwrap();
    let token = first_json["mcpServers"]["tiechui"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap()
        .to_owned();
    assert!(!token.is_empty());
    assert!(
        !first_argv.iter().any(|arg| arg.contains(&token)),
        "token leaked into first launch argv: {first_argv:?}"
    );

    submit_op(
        &mut client,
        &thread,
        json!({"kind": "run_command", "name": "permissions", "arguments": "auto"}),
    )
    .await;
    client.until(switched_to("auto")).await;

    let launches = fixture.launches();
    assert_eq!(launches.len(), 2, "{launches:?}");
    let second_path = std::path::PathBuf::from(arg_after(&launches[1], "--mcp-config").unwrap());
    assert_ne!(first_path, second_path);
    assert!(
        !first_path.exists(),
        "previous MCP config file must be cleaned up after respawn"
    );
    assert!(second_path.is_file());
    assert!(
        !launches[1].iter().any(|arg| arg.contains(&token)),
        "token leaked into respawned argv: {:?}",
        launches[1]
    );
    let second_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&second_path).unwrap()).unwrap();
    assert_eq!(
        second_json["mcpServers"]["tiechui"]["headers"]["Authorization"],
        first_json["mcpServers"]["tiechui"]["headers"]["Authorization"]
    );

    let _ = client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    assert!(
        !second_path.exists(),
        "MCP config file must be cleaned up on session/close"
    );
    assert!(
        claude_mcp_files_in(&fixture.path("home")).is_empty(),
        "unexpected leftover MCP files: {:?}",
        claude_mcp_files_in(&fixture.path("home"))
    );
    assert!(client.finish().await.success());

    let fail_fixture = Fixture::new();
    fail_fixture.script(vec![json!({"exit": 1})]);
    let mut fail_client = fail_fixture.client();
    let err = fail_client
        .call(
            "session/open",
            json!({
                "cwd": fail_fixture.cwd.to_str().unwrap(),
                "runtime": "claude"
            }),
        )
        .await
        .unwrap_err();
    assert!(!err.is_null(), "expected startup error: {err}");
    assert!(
        claude_mcp_files_in(&fail_fixture.path("home")).is_empty(),
        "failed startup must not leave claude-mcp-*.json behind: {:?}",
        claude_mcp_files_in(&fail_fixture.path("home"))
    );
    assert!(fail_client.finish().await.success());
}
