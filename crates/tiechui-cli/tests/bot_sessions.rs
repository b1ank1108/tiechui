#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
mod agy_support;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use agy_support::{AgyFixture, Client};
use serde_json::{Value, json};
use tempfile::TempDir;
use tiechui_protocol::app::{BotRecord, Snapshot};
use tiechui_protocol::{ApprovalDecision, ApprovalRequest, EventKind, Item, KnownItem, TurnStatus};
use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct SequenceSse(Mutex<VecDeque<String>>);

impl wiremock::Respond for SequenceSse {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        let body = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra model request");
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }
}

fn sse_chat(content: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "choices": [{
                "index": 0,
                "delta": { "content": content },
                "finish_reason": "stop"
            }]
        })
    )
}

fn sse_tool_calls(calls: &[(&str, &str, Value)]) -> String {
    let wire_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(idx, (id, name, args))| {
            json!({
                "index": idx,
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": args.to_string(),
                }
            })
        })
        .collect();
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "choices": [{
                "index": 0,
                "delta": { "tool_calls": wire_calls },
                "finish_reason": "tool_calls"
            }]
        })
    )
}

fn app_server_command(root: &Path, home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chui"));
    cmd.env("HOME", root)
        .env("TIECHUI_HOME", home)
        .env_remove("CHUI_BOT_SESSION_FILE")
        .current_dir(cwd)
        .arg("app-server");
    cmd
}

fn spawn_app_server(root: &Path, home: &Path, cwd: &Path) -> Client {
    Client::spawn(app_server_command(root, home, cwd))
}

fn write_providers_and_config(home: &Path, alpha_uri: &str, beta_uri: &str) {
    tiechui_config::private::create_dir_all(home).unwrap();
    let providers = format!(
        "[alpha]\nwire = \"openai-completions\"\nbase_url = \"{alpha_uri}/alpha\"\napi_key = \"sk-a\"\n\
         models = [{{ id = \"m1\", context_window = 128000, max_output = 4096 }}]\n\n\
         [beta]\nwire = \"openai-completions\"\nbase_url = \"{beta_uri}/beta\"\napi_key = \"sk-b\"\n\
         models = [{{ id = \"m1\", context_window = 128000, max_output = 4096 }}]\n"
    );
    let providers_path = home.join("providers.toml");
    std::fs::write(&providers_path, providers).unwrap();
    std::fs::write(home.join("config.toml"), "model = \"alpha/m1\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&providers_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(
            home.join("config.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
}

fn user_input(text: &str) -> Value {
    json!({
        "kind": "user_input",
        "delivery": "follow_up",
        "content": [{ "kind": "text", "text": text }]
    })
}

#[track_caller]
fn wait_thread_event<'a, F>(
    client: &'a mut Client,
    thread_id: &'a str,
    mut pred: F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = EventKind> + 'a>>
where
    F: FnMut(&EventKind) -> bool + 'a,
{
    let caller = std::panic::Location::caller();
    Box::pin(async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            for idx in 0..client.events.len() {
                let ev = &client.events[idx].event;
                if ev.thread_id.0 == thread_id && pred(&ev.event) {
                    return client.events.remove(idx).event.event;
                }
            }
            loop {
                let msg = client.read().await;
                if msg["method"] == "session/event" {
                    let parsed: tiechui_protocol::app::SessionEvent =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    if parsed.event.thread_id.0 == thread_id && pred(&parsed.event.event) {
                        return parsed.event.event;
                    }
                    client.events.push(parsed);
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out at {}:{} waiting for event on {thread_id}; buffered={:?}",
                caller.file(),
                caller.line(),
                client
                    .events
                    .iter()
                    .map(|e| (&e.event.thread_id.0, &e.event.event))
                    .collect::<Vec<_>>()
            )
        })
    })
}

async fn wait_file_approving(client: &mut Client, thread_id: &str, path: &Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !path.exists() {
            if let Some(idx) = client.events.iter().position(|e| {
                e.event.thread_id.0 == thread_id
                    && matches!(e.event.event, EventKind::ApprovalRequested { .. })
            }) {
                if let EventKind::ApprovalRequested { approval_id, .. } =
                    client.events.remove(idx).event.event
                {
                    client
                        .ok(
                            "session/submit",
                            json!({
                                "thread_id": thread_id,
                                "op": {
                                    "kind": "approval_response",
                                    "approval_id": approval_id,
                                    "decision": ApprovalDecision::AllowOnce
                                }
                            }),
                        )
                        .await;
                }
                continue;
            }
            if let Ok(msg) = tokio::time::timeout(Duration::from_millis(20), client.read()).await {
                if msg["method"] == "session/event" {
                    let parsed: tiechui_protocol::app::SessionEvent =
                        serde_json::from_value(msg["params"].clone()).unwrap();
                    client.events.push(parsed);
                } else if msg.get("method").is_some() {
                    client.notifications.push(msg);
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {}", path.display()));
}

async fn wait_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {}", path.display()));
}

fn tool_result_text(output: &Value) -> String {
    output["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(unix)]
fn assert_mode_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600, "expected 0600 on {}", path.display());
}

#[cfg(not(unix))]
fn assert_mode_0600(_path: &Path) {}

fn run_doctor_ok(root: &Path, home: &Path) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_chui"))
        .env("HOME", root)
        .env("TIECHUI_HOME", home)
        .arg("doctor")
        .arg("--profile")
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

#[tokio::test]
async fn native_bot_tools_list_read_steer_with_approval_and_yolo_wake_persisted_stop_and_reject_self_or_project()
 {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("profile");
    let proj_dir = temp.path().join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();

    let gate_ready = temp.path().join("gate-ready");
    let gate_release = temp.path().join("gate-release");
    let gate_ready_stop = temp.path().join("gate-ready-stop");
    let gate_release_stop = temp.path().join("gate-release-stop");
    let reg_env_file = temp.path().join("reg-env.txt");

    let slow_cmd_1 = format!(
        "touch '{}' && while [ ! -f '{}' ]; do sleep 0.02; done && echo step1-done",
        gate_ready.display(),
        gate_release.display()
    );
    let slow_cmd_2 = format!(
        "touch '{}' && while [ ! -f '{}' ]; do sleep 0.02; done && echo step2-done",
        gate_ready_stop.display(),
        gate_release_stop.display()
    );
    let reg_cmd = format!(
        "printf '%s' \"${{CHUI_BOT_SESSION_FILE:-absent}}\" > '{}'",
        reg_env_file.display()
    );

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/alpha/v1/chat/completions"))
        .respond_with(SequenceSse(Mutex::new(VecDeque::from(vec![
            sse_chat("persisted-initial-answer"),
            sse_tool_calls(&[("reg-bash", "bash", json!({ "command": reg_cmd }))]),
            sse_chat("regular-project-done"),
            sse_tool_calls(&[("slow-1", "bash", json!({ "command": slow_cmd_1 }))]),
            sse_chat("steered-turn-completed"),
            sse_chat("woken-persisted-answer"),
            sse_tool_calls(&[("slow-2", "bash", json!({ "command": slow_cmd_2 }))]),
        ]))))
        .mount(&mock)
        .await;

    write_providers_and_config(&home, &mock.uri(), &mock.uri());
    let mut client = spawn_app_server(temp.path(), &home, &proj_dir);

    let persisted_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": proj_dir, "mode": "yolo", "model": "alpha/m1" }),
            )
            .await,
    )
    .unwrap();
    let persisted_id = persisted_snap.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({ "thread_id": &persisted_id, "op": user_input("历史问题") }),
        )
        .await;
    let _ = wait_thread_event(&mut client, &persisted_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await;
    client
        .ok("session/close", json!({ "thread_id": &persisted_id }))
        .await;

    let reg_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": proj_dir, "mode": "yolo", "model": "alpha/m1" }),
            )
            .await,
    )
    .unwrap();
    let reg_id = reg_snap.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({ "thread_id": &reg_id, "op": user_input("普通项目检查") }),
        )
        .await;
    let _ = wait_thread_event(&mut client, &reg_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await;
    assert_eq!(std::fs::read_to_string(&reg_env_file).unwrap(), "absent");
    let alpha_reqs_so_far: Vec<_> = mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == "/alpha/v1/chat/completions")
        .collect();
    let reg_body: Value = serde_json::from_slice(&alpha_reqs_so_far[1].body).unwrap();
    let reg_tool_names: Vec<&str> = reg_body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(
        reg_tool_names.iter().all(|name| !name.starts_with("bot_")),
        "regular project session leaked bot tools: {reg_tool_names:?}"
    );
    assert!(
        reg_tool_names.contains(&"session_list") && reg_tool_names.contains(&"session_start"),
        "regular project session missing session_* tools: {reg_tool_names:?}"
    );

    let running_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": proj_dir, "mode": "rules", "model": "alpha/m1" }),
            )
            .await,
    )
    .unwrap();
    let running_id = running_snap.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({ "thread_id": &running_id, "op": user_input("开始慢查询") }),
        )
        .await;
    wait_file_approving(&mut client, &running_id, &gate_ready).await;

    let bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({
                    "name": "值班助手",
                    "description": "监控并干预同机会话"
                }),
            )
            .await,
    )
    .unwrap();
    let _: Value = client
        .ok(
            "bots/grants_set",
            json!({
                "bot_id": &bot.id,
                "project_path": proj_dir.display().to_string(),
                "permission_mode": "yolo"
            }),
        )
        .await;
    std::fs::write(
        bot.path.join("MEMORY.md"),
        "# 长期记忆\n\n- 保留事实\n- 过时事实待删\n",
    )
    .unwrap();

    let bot_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": bot.path, "mode": "rules", "model": "beta/m1" }),
            )
            .await,
    )
    .unwrap();
    let bot_sess_id = bot_snap.thread_id.0.clone();

    let cred_path = home
        .join("run")
        .join(format!("bot-session-{bot_sess_id}.json"));
    assert!(cred_path.is_file(), "missing {}", cred_path.display());
    #[cfg(unix)]
    assert_mode_0600(&cred_path);
    run_doctor_ok(temp.path(), &home);

    Mock::given(method("POST"))
        .and(path("/beta/v1/chat/completions"))
        .respond_with(SequenceSse(Mutex::new(VecDeque::from(vec![
            sse_tool_calls(&[
                ("b-list", "session_list", json!({})),
                (
                    "b-read-live",
                    "session_read",
                    json!({ "session_id": &running_id, "limit": 5 }),
                ),
                (
                    "b-read-disk",
                    "session_read",
                    json!({ "session_id": &persisted_id, "limit": 5 }),
                ),
            ]),
            sse_chat("listed-and-read"),
            sse_tool_calls(&[(
                "b-send-deny",
                "session_send",
                json!({ "session_id": &running_id, "message": "被拒绝的插话" }),
            )]),
            sse_tool_calls(&[(
                "b-send-allow",
                "session_send",
                json!({ "session_id": &running_id, "message": "改用只读查询" }),
            )]),
            sse_chat("steer-dispatched"),
            sse_tool_calls(&[
                (
                    "b-wake",
                    "session_send",
                    json!({ "session_id": &persisted_id, "message": "唤醒历史会话继续处理" }),
                ),
                (
                    "b-bash-cli",
                    "bash",
                    json!({
                        "command": format!(
                            "'{}' bot memory forget --fact '过时事实待删' --json",
                            env!("CARGO_BIN_EXE_chui")
                        )
                    }),
                ),
                (
                    "b-self-send",
                    "session_send",
                    json!({ "session_id": &bot_sess_id, "message": "自指消息" }),
                ),
                (
                    "b-self-stop",
                    "session_stop",
                    json!({ "session_id": &bot_sess_id }),
                ),
            ]),
            sse_chat("woke-and-checked-self"),
            sse_tool_calls(&[(
                "b-stop",
                "session_stop",
                json!({ "session_id": &running_id }),
            )]),
            sse_chat("stopped-running-session"),
        ]))))
        .mount(&mock)
        .await;

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &bot_sess_id, "op": user_input("查看同机会话") }),
        )
        .await;
    let turn1_done = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(
            ev,
            EventKind::ApprovalRequested { .. } | EventKind::TurnCompleted { .. }
        )
    })
    .await;
    let EventKind::TurnCompleted { turn: bot_t1 } = turn1_done else {
        panic!("expected TurnCompleted without approval prompt for list/read, got {turn1_done:?}");
    };
    assert_eq!(bot_t1.status, TurnStatus::Completed);

    let find_result = |turn: &tiechui_protocol::Turn, call_id: &str| -> (String, bool) {
        turn.items
            .iter()
            .find_map(|item| match item {
                Item::Known(KnownItem::ToolResult {
                    call_id: cid,
                    output,
                    is_error,
                    ..
                }) if cid.0 == call_id => Some((tool_result_text(output), *is_error)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tool result for {call_id}"))
    };
    let (list_text, list_err) = find_result(&bot_t1, "b-list");
    assert!(!list_err, "{list_text}");
    let list_json: Value = serde_json::from_str(&list_text).unwrap();
    let sessions = list_json["sessions"].as_array().unwrap();
    let running_item = sessions
        .iter()
        .find(|s| s["session_id"] == running_id)
        .unwrap_or_else(|| panic!("missing running session in list: {list_text}"));
    assert_eq!(running_item["state"], "running", "{running_item}");
    assert!(
        sessions.iter().any(|s| s["session_id"] == persisted_id),
        "{list_text}"
    );
    assert!(
        sessions.iter().any(|s| s["bot_id"] == bot.id),
        "{list_text}"
    );

    let (read_live_text, read_live_err) = find_result(&bot_t1, "b-read-live");
    assert!(
        !read_live_err && read_live_text.contains("开始慢查询"),
        "{read_live_text}"
    );
    let (read_disk_text, read_disk_err) = find_result(&bot_t1, "b-read-disk");
    assert!(
        !read_disk_err
            && read_disk_text.contains("历史问题")
            && read_disk_text.contains("persisted-initial-answer"),
        "{read_disk_text}"
    );

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &bot_sess_id, "op": user_input("发送纠正指令") }),
        )
        .await;
    let ask1 = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(ev, EventKind::ApprovalRequested { .. })
    })
    .await;
    let EventKind::ApprovalRequested {
        approval_id: aid1,
        request: ApprovalRequest::Permission { tool: tool1, .. },
        ..
    } = ask1
    else {
        panic!("expected Permission approval for session_send, got {ask1:?}");
    };
    assert_eq!(tool1, "session_send");
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": &bot_sess_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": aid1,
                    "decision": ApprovalDecision::Deny { reason: Some("先不要发".into()) }
                }
            }),
        )
        .await;

    let ask2 = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(ev, EventKind::ApprovalRequested { .. })
    })
    .await;
    let EventKind::ApprovalRequested {
        approval_id: aid2,
        request: ApprovalRequest::Permission { tool: tool2, .. },
        ..
    } = ask2
    else {
        panic!("expected second Permission approval, got {ask2:?}");
    };
    assert_eq!(tool2, "session_send");
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": &bot_sess_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": aid2,
                    "decision": ApprovalDecision::AllowOnce
                }
            }),
        )
        .await;
    let EventKind::TurnCompleted { turn: bot_t2 } =
        wait_thread_event(&mut client, &bot_sess_id, |ev| {
            matches!(ev, EventKind::TurnCompleted { .. })
        })
        .await
    else {
        unreachable!();
    };
    let (_, deny_is_err) = find_result(&bot_t2, "b-send-deny");
    assert!(deny_is_err);
    let (allow_text, allow_is_err) = find_result(&bot_t2, "b-send-allow");
    assert!(!allow_is_err, "{allow_text}");

    std::fs::write(&gate_release, "go").unwrap();
    let EventKind::TurnCompleted { turn: steered_turn } =
        wait_thread_event(&mut client, &running_id, |ev| {
            matches!(ev, EventKind::TurnCompleted { .. })
        })
        .await
    else {
        unreachable!();
    };
    assert_eq!(steered_turn.status, TurnStatus::Completed);
    let steered_users: Vec<String> = steered_turn
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => Some(
                content
                    .iter()
                    .filter_map(|c| match c {
                        tiechui_protocol::InputContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        steered_users.len(),
        2,
        "expected Steer merged into same turn: {steered_users:?}"
    );
    assert!(
        steered_users[1].contains("[来自 Bot 值班助手]"),
        "{steered_users:?}"
    );
    assert!(
        steered_users[1].contains("改用只读查询"),
        "{steered_users:?}"
    );
    assert!(!steered_users.iter().any(|u| u.contains("被拒绝的插话")));

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": &bot_sess_id,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "yolo" }
            }),
        )
        .await;
    let _ = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(ev, EventKind::CommandOutput { .. })
    })
    .await;

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &bot_sess_id, "op": user_input("唤醒历史会话并测试自指防护") }),
        )
        .await;
    let t3_ev = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(
            ev,
            EventKind::ApprovalRequested { .. } | EventKind::TurnCompleted { .. }
        )
    })
    .await;
    let EventKind::TurnCompleted { turn: bot_t3 } = t3_ev else {
        panic!("expected zero approvals in yolo mode, got {t3_ev:?}");
    };
    let (wake_text, wake_err) = find_result(&bot_t3, "b-wake");
    assert!(!wake_err, "{wake_text}");
    let wake_json: Value = serde_json::from_str(&wake_text).unwrap();
    assert_eq!(wake_json["delivered"], "sent", "{wake_text}");
    let (bash_cli_text, bash_cli_err) = find_result(&bot_t3, "b-bash-cli");
    assert!(
        !bash_cli_err && bash_cli_text.contains("过时事实待删"),
        "{bash_cli_text}"
    );
    let mem_after = std::fs::read_to_string(bot.path.join("MEMORY.md")).unwrap();
    assert!(mem_after.contains("保留事实"), "{mem_after}");
    assert!(!mem_after.contains("过时事实待删"), "{mem_after}");
    let (self_send_text, self_send_err) = find_result(&bot_t3, "b-self-send");
    assert!(self_send_err, "self send must fail: {self_send_text}");
    let (self_stop_text, self_stop_err) = find_result(&bot_t3, "b-self-stop");
    assert!(self_stop_err, "self stop must fail: {self_stop_text}");

    let EventKind::TurnCompleted { turn: woken_turn } =
        wait_thread_event(&mut client, &persisted_id, |ev| {
            matches!(ev, EventKind::TurnCompleted { .. })
        })
        .await
    else {
        unreachable!();
    };
    assert_eq!(woken_turn.status, TurnStatus::Completed);

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &running_id, "op": user_input("第二次慢查询") }),
        )
        .await;
    wait_file_approving(&mut client, &running_id, &gate_ready_stop).await;

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &bot_sess_id, "op": user_input("中断慢查询") }),
        )
        .await;
    let _ = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await;
    let EventKind::TurnCompleted {
        turn: interrupted_turn,
    } = wait_thread_event(&mut client, &running_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await
    else {
        unreachable!();
    };
    assert_eq!(interrupted_turn.status, TurnStatus::Interrupted);

    client
        .ok("session/close", json!({ "thread_id": &bot_sess_id }))
        .await;
    assert!(
        !cred_path.exists(),
        "credential file {} was not deleted on session/close",
        cred_path.display()
    );
    run_doctor_ok(temp.path(), &home);

    let _ = client.finish().await;
}

#[tokio::test]
async fn agy_bot_session_preserves_credential_env_across_yolo_restart_and_runs_bot_memory_forget() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "cliVersion": "1.5.14",
        "sessionId": "agy-sess-1",
        "turns": []
    }));

    let mut client = fixture.client();
    let bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({ "name": "Agy 巡检员", "runtime": "agy" }),
            )
            .await,
    )
    .unwrap();
    let memory_path = bot.path.join("MEMORY.md");
    std::fs::write(&memory_path, "# 长期记忆\n\n- 长期规则\n- 过时备注\n").unwrap();

    let agy_bot_snap: Snapshot = serde_json::from_value(
        client
            .ok("session/open", json!({ "cwd": bot.path, "runtime": "agy" }))
            .await,
    )
    .unwrap();
    let agy_bot_thread = agy_bot_snap.thread_id.0.clone();
    let agy_bot_cred: PathBuf = fixture
        .home
        .join("run")
        .join(format!("bot-session-{agy_bot_thread}.json"));
    assert!(agy_bot_cred.is_file());
    let cred_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_bot_cred).unwrap()).unwrap();
    let secret_token = cred_json["token"].as_str().unwrap().to_owned();
    assert!(secret_token.len() >= 32);

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": &agy_bot_thread,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "yolo" }
            }),
        )
        .await;
    let _ = wait_thread_event(&mut client, &agy_bot_thread, |ev| {
        matches!(ev, EventKind::Extension { name, data } if name == tiechui_protocol::PERMISSION_MODE_EVENT && data == "yolo")
    })
    .await;

    let acp_spawns: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| {
            e["kind"] == "spawn"
                && e["argv"]
                    .as_array()
                    .is_some_and(|a| a.first().and_then(Value::as_str) == Some("acp"))
        })
        .collect();
    assert_eq!(
        acp_spawns.len(),
        2,
        "expected initial + yolo-restarted agy spawns"
    );
    for sp in &acp_spawns {
        assert_eq!(
            sp["env"]["CHUI_BOT_SESSION_FILE"].as_str(),
            Some(agy_bot_cred.display().to_string().as_str())
        );
        let env_dump = sp["env"].to_string();
        assert!(
            !env_dump.contains(&secret_token),
            "secret token leaked into child env: {env_dump}"
        );
    }

    client
        .ok(
            "session/open",
            json!({ "cwd": fixture.cwd, "runtime": "agy" }),
        )
        .await;
    let all_acp_spawns: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| {
            e["kind"] == "spawn"
                && e["argv"]
                    .as_array()
                    .is_some_and(|a| a.first().and_then(Value::as_str) == Some("acp"))
        })
        .collect();
    assert_eq!(all_acp_spawns.len(), 3);
    assert!(all_acp_spawns[2]["env"]["CHUI_BOT_SESSION_FILE"].is_null());

    let forget_out = Command::new(env!("CARGO_BIN_EXE_chui"))
        .env("HOME", fixture.root.path())
        .env("TIECHUI_HOME", &fixture.home)
        .env("CHUI_BOT_SESSION_FILE", &agy_bot_cred)
        .args(["bot", "memory", "forget", "--fact", "过时备注", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        forget_out.status.success(),
        "bot memory forget failed: {}",
        String::from_utf8_lossy(&forget_out.stderr)
    );
    let forget_json: Value = serde_json::from_slice(&forget_out.stdout).unwrap();
    assert_eq!(forget_json["removed"], json!(["- 过时备注"]));
    let mem_after = std::fs::read_to_string(&memory_path).unwrap();
    assert!(mem_after.contains("长期规则"), "{mem_after}");
    assert!(!mem_after.contains("过时备注"), "{mem_after}");

    let no_cred = Command::new(env!("CARGO_BIN_EXE_chui"))
        .env("HOME", fixture.root.path())
        .env("TIECHUI_HOME", &fixture.home)
        .env_remove("CHUI_BOT_SESSION_FILE")
        .args(["bot", "memory", "forget", "--fact", "长期规则"])
        .output()
        .await
        .unwrap();
    assert_eq!(no_cred.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&no_cred.stderr).contains("chui bot memory"),
        "{}",
        String::from_utf8_lossy(&no_cred.stderr)
    );

    client
        .ok("session/close", json!({ "thread_id": &agy_bot_thread }))
        .await;
    assert!(!agy_bot_cred.exists());
    let _ = client.finish().await;
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.name", "Tiechui Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }
    std::fs::write(dir.join("README.md"), "# Sample Biz\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "init"][..]] {
        let st = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }
}

#[tokio::test]
async fn bot_worktree_dispatch_defaults_hangs_under_bot_falls_back_to_main_and_releases_on_delete()
{
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("profile");
    let biz_repo = temp.path().join("sample-biz");
    let unreg_repo = temp.path().join("unregistered-repo");
    init_git_repo(&biz_repo);
    init_git_repo(&unreg_repo);

    let orphan_cmd = "touch .orphan-ready && while [ ! -f .orphan-release ]; do sleep 0.02; done && echo orphan-done";

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/alpha/v1/chat/completions"))
        .respond_with(SequenceSse(Mutex::new(VecDeque::from(vec![
            sse_chat("worker-1-completed-summary"),
            sse_tool_calls(&[("w2-bash", "bash", json!({ "command": orphan_cmd }))]),
            sse_chat("worker-2-orphan-completed"),
        ]))))
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(path("/beta/v1/chat/completions"))
        .respond_with(SequenceSse(Mutex::new(VecDeque::from(vec![
            sse_tool_calls(&[
                (
                    "bad-unreg",
                    "session_start",
                    json!({
                        "project": unreg_repo.display().to_string(),
                        "prompt": "should fail"
                    }),
                ),
                (
                    "bad-model",
                    "session_start",
                    json!({
                        "project": "sample-biz",
                        "prompt": "测试启动失败回滚",
                        "model": "missing-provider/nope"
                    }),
                ),
                (
                    "good-start-1",
                    "session_start",
                    json!({
                        "project": "sample-biz",
                        "prompt": "检查 README 并给出摘要",
                        "model": "alpha/m1"
                    }),
                ),
            ]),
            sse_chat("dispatched-worker-1"),
            sse_chat("coord-summarized-worker-1"),
            sse_tool_calls(&[(
                "good-start-2",
                "session_start",
                json!({
                    "project": biz_repo.display().to_string(),
                    "prompt": "执行慢任务验证孤儿回退",
                    "model": "alpha/m1"
                }),
            )]),
            sse_chat("dispatched-worker-2"),
            sse_chat("main-chat-summarized-orphan-worker-2"),
        ]))))
        .mount(&mock)
        .await;

    write_providers_and_config(&home, &mock.uri(), &mock.uri());
    let mut client = spawn_app_server(temp.path(), &home, &biz_repo);

    let synced: tiechui_protocol::BotSyncProjectsResult = serde_json::from_value(
        client
            .ok(
                "bots/sync_projects",
                json!({
                    "projects": [{
                        "id": "proj-biz",
                        "name": "sample-biz",
                        "path": biz_repo.display().to_string(),
                    }]
                }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(synced.projects.len(), 1);
    assert_mode_0600(&home.join("bots/projects.json"));

    let reg_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": &biz_repo, "mode": "yolo", "model": "alpha/m1" }),
            )
            .await,
    )
    .unwrap();
    assert!(reg_snap.worktree.is_none());

    let bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({
                    "name": "研发总控",
                    "model": "beta/m1",
                    "permission_mode": "yolo"
                }),
            )
            .await,
    )
    .unwrap();
    let _: Value = client
        .ok(
            "bots/grants_set",
            json!({
                "bot_id": &bot.id,
                "project_path": biz_repo.display().to_string(),
                "permission_mode": "yolo"
            }),
        )
        .await;
    let reset_res: tiechui_protocol::app::BotResetHomeResult = serde_json::from_value(
        client
            .ok("bots/reset_home", json!({ "bot_id": &bot.id }))
            .await,
    )
    .unwrap();
    let main_chat_id = reset_res.session.thread_id.0.clone();

    let add1_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": &bot.path, "mode": "yolo", "model": "beta/m1" }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(Path::new(&add1_snap.cwd), bot.path.as_path());
    let add1_id = add1_snap.thread_id.0.clone();

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &add1_id, "op": user_input("派发任务一") }),
        )
        .await;

    let EventKind::TurnCompleted { turn: add1_t1 } =
        wait_thread_event(&mut client, &add1_id, |ev| {
            matches!(ev, EventKind::TurnCompleted { .. })
        })
        .await
    else {
        unreachable!();
    };
    let find_tool = |turn: &tiechui_protocol::Turn, cid: &str| -> (Value, bool) {
        turn.items
            .iter()
            .find_map(|it| match it {
                Item::Known(KnownItem::ToolResult {
                    call_id,
                    output,
                    is_error,
                    ..
                }) if call_id.0 == cid => Some((output.clone(), *is_error)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tool result {cid}"))
    };
    let (bad_out, bad_err) = find_tool(&add1_t1, "bad-unreg");
    assert!(bad_err, "unregistered repo must be rejected: {bad_out}");
    let (bad_model_out, bad_model_err) = find_tool(&add1_t1, "bad-model");
    assert!(bad_model_err, "unknown model must fail: {bad_model_out}");
    let (start1_out, start1_err) = find_tool(&add1_t1, "good-start-1");
    assert!(!start1_err, "{start1_out}");
    let start1: Value = serde_json::from_str(&tool_result_text(&start1_out)).unwrap();
    let worker1_id = start1["session_id"].as_str().unwrap().to_owned();
    let wt1_path = start1["cwd"].as_str().unwrap().to_owned();
    let wt1_branch = start1["branch"].as_str().unwrap().to_owned();
    assert!(
        Path::new(&wt1_path).starts_with(biz_repo.join(".tiechui/worktrees")),
        "unexpected worktree path {wt1_path}"
    );
    assert!(wt1_branch.starts_with("tiechui/"), "{wt1_branch}");
    let wts_after_start1: Vec<tiechui_protocol::workspace::WorktreeEntry> = serde_json::from_value(
        client
            .ok("worktree/list", json!({ "root": &biz_repo }))
            .await,
    )
    .unwrap();
    assert_eq!(
        wts_after_start1.len(),
        1,
        "failed bad-model launch must not leave an orphan worktree: {wts_after_start1:?}"
    );
    assert_eq!(
        wts_after_start1[0].owner_bot_id.as_deref(),
        Some(bot.id.as_str())
    );
    assert_eq!(
        wts_after_start1[0]
            .coordinator_session_id
            .as_ref()
            .map(|t| t.0.as_str()),
        Some(add1_id.as_str())
    );

    let EventKind::TurnCompleted { turn: add1_wakeup } =
        wait_thread_event(&mut client, &add1_id, |ev| {
            matches!(ev, EventKind::TurnCompleted { .. })
        })
        .await
    else {
        unreachable!();
    };
    let add1_bg = add1_wakeup
        .items
        .iter()
        .find_map(tiechui_protocol::BackgroundNotification::from_item)
        .unwrap_or_else(|| {
            panic!("expected session notice item in coordinator turn: {add1_wakeup:?}")
        });
    assert_eq!(add1_bg.notifications.len(), 1);
    assert_eq!(
        add1_bg.notifications[0].source,
        tiechui_protocol::NotificationSource::Session
    );
    assert_eq!(add1_bg.notifications[0].task_id, worker1_id);
    assert_eq!(
        add1_bg.notifications[0].outcome,
        tiechui_protocol::NotificationOutcome::Completed
    );
    let add1_wakeup_dump = format!("{:?}", add1_wakeup.items);
    assert!(
        !add1_wakeup_dump.contains("worker-1-completed-summary")
            && add1_wakeup_dump.contains("coord-summarized-worker-1"),
        "expected completion wakeup in coordinator session without worker output:\n{add1_wakeup_dump}"
    );

    let add2_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": &bot.path, "mode": "yolo", "model": "beta/m1" }),
            )
            .await,
    )
    .unwrap();
    let add2_id = add2_snap.thread_id.0.clone();
    let add2_path = add2_snap.path.clone();

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &add2_id, "op": user_input("派发孤儿回退任务") }),
        )
        .await;
    let EventKind::TurnCompleted { turn: add2_t1 } =
        wait_thread_event(&mut client, &add2_id, |ev| {
            matches!(ev, EventKind::TurnCompleted { .. })
        })
        .await
    else {
        unreachable!();
    };
    let (start2_out, start2_err) = find_tool(&add2_t1, "good-start-2");
    assert!(!start2_err, "{start2_out}");
    let start2: Value = serde_json::from_str(&tool_result_text(&start2_out)).unwrap();
    let worker2_id = start2["session_id"].as_str().unwrap().to_owned();
    let wt2_path = start2["cwd"].as_str().unwrap().to_owned();

    let EventKind::ApprovalRequested {
        approval_id: w2_aid,
        ..
    } = wait_thread_event(&mut client, &worker2_id, |ev| {
        matches!(ev, EventKind::ApprovalRequested { .. })
    })
    .await
    else {
        unreachable!();
    };
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": &worker2_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": w2_aid,
                    "decision": ApprovalDecision::AllowOnce
                }
            }),
        )
        .await;
    let wt2_dir = PathBuf::from(&wt2_path);
    wait_file(&wt2_dir.join(".orphan-ready")).await;

    client
        .ok("session/close", json!({ "thread_id": &add2_id }))
        .await;
    client
        .ok("session/trash", json!({ "path": &add2_path }))
        .await;
    client
        .ok("session/open", json!({ "path": &reset_res.session.path }))
        .await;

    std::fs::write(wt2_dir.join(".orphan-release"), "go").unwrap();
    let EventKind::TurnCompleted {
        turn: main_fallback_turn,
    } = wait_thread_event(&mut client, &main_chat_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await
    else {
        unreachable!();
    };
    let fallback_bg = main_fallback_turn
        .items
        .iter()
        .find_map(tiechui_protocol::BackgroundNotification::from_item)
        .unwrap_or_else(|| {
            panic!("expected session notice item on main chat fallback: {main_fallback_turn:?}")
        });
    assert_eq!(fallback_bg.notifications.len(), 1);
    assert_eq!(
        fallback_bg.notifications[0].source,
        tiechui_protocol::NotificationSource::Session
    );
    assert_eq!(fallback_bg.notifications[0].task_id, worker2_id);
    assert_eq!(
        fallback_bg.notifications[0].outcome,
        tiechui_protocol::NotificationOutcome::Completed
    );
    let fallback_dump = format!("{:?}", main_fallback_turn.items);
    assert!(
        !fallback_dump.contains("worker-2-orphan-completed")
            && fallback_dump.contains("main-chat-summarized-orphan-worker-2"),
        "expected fallback wakeup on main chat without worker output:\n{fallback_dump}"
    );

    let main_cred = home
        .join("run")
        .join(format!("bot-session-{main_chat_id}.json"));
    assert!(main_cred.is_file());
    let mem_path = bot.path.join("MEMORY.md");
    std::fs::write(&mem_path, "# 长期记忆\n\n- 长期规范\n- 旧记录\n").unwrap();
    let forget_out = Command::new(env!("CARGO_BIN_EXE_chui"))
        .env("HOME", temp.path())
        .env("TIECHUI_HOME", &home)
        .env("CHUI_BOT_SESSION_FILE", &main_cred)
        .args(["bot", "memory", "forget", "--fact", "旧记录", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        forget_out.status.success(),
        "cli memory forget failed: {}",
        String::from_utf8_lossy(&forget_out.stderr)
    );
    let mem_after = std::fs::read_to_string(&mem_path).unwrap();
    assert!(mem_after.contains("长期规范") && !mem_after.contains("旧记录"));

    let rel_res: tiechui_protocol::BotWorktreeReleaseResult = serde_json::from_value(
        client
            .ok("bots/worktree_release", json!({ "path": &wt1_path }))
            .await,
    )
    .unwrap();
    assert!(rel_res.released);
    assert!(Path::new(&wt1_path).is_dir());

    client
        .ok(
            "bots/delete",
            json!({ "bot_id": &bot.id, "delete_folder": true }),
        )
        .await;
    assert!(!bot.path.exists());
    assert!(Path::new(&wt2_path).is_dir());

    let listed_sessions: Vec<tiechui_protocol::app::SessionSummary> =
        serde_json::from_value(client.ok("session/list", json!({ "cwd": &biz_repo })).await)
            .unwrap();
    let wt_sessions: Vec<_> = listed_sessions
        .iter()
        .filter_map(|s| s.worktree.as_ref())
        .collect();
    assert_eq!(wt_sessions.len(), 2, "{listed_sessions:?}");
    for wt in wt_sessions {
        assert_eq!(
            wt.owner_bot_id, None,
            "expected owner_bot_id cleared after release/delete: {wt:?}"
        );
        assert_eq!(wt.coordinator_session_id, None);
    }

    std::fs::write(
        home.join("config.toml"),
        "model = \"alpha/m1\"\n[worktrees]\nauto_clean_idle_days = 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            home.join("config.toml"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let cleanup_res: tiechui_protocol::workspace::WorktreeCleanupStatus =
        serde_json::from_value(client.ok("worktree/cleanup", json!({})).await).unwrap();
    assert!(
        cleanup_res.removed.iter().any(|r| r.path == wt1_path),
        "completed unheld native Bot worktree must be eligible for idle cleanup: {cleanup_res:?}"
    );

    run_doctor_ok(temp.path(), &home);
    let _ = client.finish().await;
}

#[tokio::test]
async fn bot_worktree_adopt_allows_send_without_card() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("profile");
    let repo = temp.path().join("adopt-repo");
    init_git_repo(&repo);

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/alpha/v1/chat/completions"))
        .respond_with(SequenceSse(Mutex::new(VecDeque::from(vec![
            sse_chat("wt-initial-reply"),
            sse_chat("wt-followup-from-bot"),
        ]))))
        .mount(&mock)
        .await;

    write_providers_and_config(&home, &mock.uri(), &mock.uri());
    let mut client = spawn_app_server(temp.path(), &home, &repo);

    let wt: tiechui_protocol::workspace::WorktreeEntry =
        serde_json::from_value(client.ok("worktree/create", json!({ "root": &repo })).await)
            .unwrap();
    let wt_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": &wt.path, "mode": "rules", "model": "alpha/m1" }),
            )
            .await,
    )
    .unwrap();
    let wt_sess_id = wt_snap.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({ "thread_id": &wt_sess_id, "op": user_input("worktree 初始任务") }),
        )
        .await;
    let _ = wait_thread_event(&mut client, &wt_sess_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await;

    let bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({
                    "name": "接管助手",
                    "model": "beta/m1",
                    "permission_mode": "yolo"
                }),
            )
            .await,
    )
    .unwrap();
    let adopted: tiechui_protocol::BotWorktreeAdoptResult = serde_json::from_value(
        client
            .ok(
                "bots/worktree_adopt",
                json!({ "path": &wt.path, "bot_id": &bot.id, "notify": false }),
            )
            .await,
    )
    .unwrap();
    assert!(adopted.adopted);

    Mock::given(method("POST"))
        .and(path("/beta/v1/chat/completions"))
        .respond_with(SequenceSse(Mutex::new(VecDeque::from(vec![
            sse_tool_calls(&[(
                "adopt-send",
                "session_send",
                json!({ "session_id": &wt_sess_id, "message": "继续推进接管任务" }),
            )]),
            sse_chat("sent-without-card"),
            sse_chat("acked-wt-completion"),
        ]))))
        .mount(&mock)
        .await;

    let bot_snap: Snapshot = serde_json::from_value(
        client
            .ok(
                "session/open",
                json!({ "cwd": &bot.path, "mode": "yolo", "model": "beta/m1" }),
            )
            .await,
    )
    .unwrap();
    let bot_sess_id = bot_snap.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({ "thread_id": &bot_sess_id, "op": user_input("给接管的会话发消息") }),
        )
        .await;
    let ev = wait_thread_event(&mut client, &bot_sess_id, |ev| {
        matches!(
            ev,
            EventKind::ApprovalRequested { .. } | EventKind::TurnCompleted { .. }
        )
    })
    .await;
    let EventKind::TurnCompleted { turn } = ev else {
        panic!("expected session_send after adopt without any approval card, got {ev:?}");
    };
    let send_out = turn
        .items
        .iter()
        .find_map(|it| match it {
            Item::Known(KnownItem::ToolResult {
                call_id,
                output,
                is_error,
                ..
            }) if call_id.0 == "adopt-send" => {
                assert!(!is_error, "{output}");
                Some(tool_result_text(output))
            }
            _ => None,
        })
        .unwrap();
    let send_json: Value = serde_json::from_str(&send_out).unwrap();
    assert_eq!(send_json["delivered"], "sent", "{send_out}");

    let _ = wait_thread_event(&mut client, &wt_sess_id, |ev| {
        matches!(ev, EventKind::TurnCompleted { .. })
    })
    .await;
    let _ = client.finish().await;
}

#[tokio::test]
async fn bot_removed_subcommands_fail_as_unknown() {
    for sub in ["session", "worktree"] {
        let out = Command::new(env!("CARGO_BIN_EXE_chui"))
            .args(["bot", sub, "list"])
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("unrecognized subcommand"),
            "expected unknown subcommand error for {sub}, status={:?}, stderr={stderr}",
            out.status
        );
    }
}
