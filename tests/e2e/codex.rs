#![allow(clippy::unwrap_used)]

mod client;
#[path = "support/runtime_e2e.rs"]
mod runtime_e2e;
#[path = "codex/runtime_limits.rs"]
mod runtime_limits;
#[path = "support/runtime_limits.rs"]
mod runtime_limits_support;
mod support;

use std::ops::Deref;
use std::path::Path;
use std::time::Duration;

use client::Client;
use runtime_e2e::{
    CODEX, RuntimeFixture, assert_script_followed, completed_status, effort_op, emit, entries,
    expect, git, init_git_repo_with_file, is_completed, known, listed, next_approval, open,
    permission_mode_of, recorded_efforts, runtime_entry, session_state, snapshot, submit,
    submit_op, until_effort, until_error, until_model, until_turn_started, user_message_item_id,
};
#[cfg(unix)]
use runtime_e2e::{alive, gone_within, pid_in};
use serde_json::{Value, json};
use support::fake_runtime::{FAKE_CODEX_LOG, FAKE_CODEX_SCRIPT, FAKE_CODEX_VERSION};
use tiechui_protocol::app::{SessionEvent, SessionSummary, Snapshot};
use tiechui_protocol::{
    ApprovalRequest, CommandInfo, CommandKind, DerivedReason, DerivedTurnMarker, EventKind, Item,
    KnownItem, ModelInfo, PERMISSION_MODE_EVENT, Question, QuestionOption, RuntimeCapabilities,
    RuntimeModelOptions, RuntimeOption, SubagentItem, SubagentState, SubagentStatus, TokenUsage,
    TurnId, TurnStatus,
};

const THREAD: &str = "thr-root";
const TURN: &str = "turn-1";
const VERSION: &str = "0.171.0";

fn notify(method: &str, params: Value) -> Value {
    emit(json!({ "method": method, "params": params }))
}

fn answer(result: Value) -> Value {
    emit(json!({ "id": "$id", "result": result }))
}

fn handshake(mode: (&str, &str)) -> Vec<Value> {
    start_handshake(mode, VERSION, THREAD)
}

fn start_handshake(mode: (&str, &str), version: &str, thread: &str) -> Vec<Value> {
    let mut response = thread_response();
    response["thread"]["id"] = json!(thread);
    vec![
        expect(json!({"method": "initialize", "params": {"clientInfo": {"name": "tiechui"}}})),
        answer(
            json!({"userAgent": format!("fake/{version} (test)"), "codexHome": "/x",
            "platformFamily": "unix", "platformOs": "test"}),
        ),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/start", "params": {
            "approvalPolicy": mode.0, "sandbox": mode.1}})),
        answer(response),
    ]
    .into_iter()
    .chain(listings())
    .collect()
}

fn resume_handshake(params: Value, response: Value) -> Vec<Value> {
    let mut steps = vec![
        expect(json!({"method": "initialize"})),
        answer(json!({"userAgent": format!("fake/{VERSION} (test)")})),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/resume", "params": params})),
        answer(response),
    ];
    steps.extend(listings());
    steps
}

fn resumed() -> Vec<Value> {
    resume_handshake(json!({"threadId": THREAD}), thread_response())
}

fn thread_response() -> Value {
    json!({"thread": {"id": THREAD, "turns": [], "historyMode": "paginated"}, "model": "gpt-fake",
        "modelProvider": "openai", "approvalPolicy": "untrusted", "sandbox": {"type": "readOnly"},
        "cwd": "/x"})
}

fn thread_goal(status: &str) -> Value {
    json!({"threadId": THREAD, "objective": "Verify the build", "status": status,
        "tokenBudget": 5000, "tokensUsed": 120, "timeUsedSeconds": 7,
        "createdAt": 100, "updatedAt": 107})
}

fn goal_command(arguments: &str) -> Value {
    json!({"kind":"run_command", "name":"goal", "arguments": arguments})
}

async fn current_snapshot(client: &mut Client, thread: &str) -> Snapshot {
    snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    )
}

fn goal_view(snapshot: &Snapshot) -> &Value {
    snapshot
        .events
        .iter()
        .find_map(|e| extension(&e.event, "tiechui.goal.view"))
        .expect("missing goal in snapshot")
}

fn goal_output(kind: &EventKind) -> bool {
    matches!(kind, EventKind::CommandOutput { name, .. } if name == "goal")
}

#[tokio::test]
async fn native_and_codex_goals_stay_independent_across_runtime_switches() {
    let fixture = Fixture::new();
    let provider = wiremock::MockServer::start().await;
    std::fs::write(
        fixture.path("home/config.toml"),
        "model = \"fixture/model\"\n",
    )
    .unwrap();
    std::fs::write(fixture.path("home/providers.toml"), format!(
        "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
        provider.uri())).unwrap();
    let mut steps = with_goal(handshake(("untrusted", "read-only")), thread_goal("paused"));
    steps.extend(turn_start("go", TURN));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client_with(&[("TC_E2E_FAKE_KEY", "fixture")]);
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "go", "follow_up").await;
    client.until(is_completed).await;
    fixture.script(with_goal(resumed(), thread_goal("paused")));
    for (runtime, expected) in [
        ("chui", Value::Null),
        ("codex", json!("Verify the build")),
        ("chui", json!("Native only")),
    ] {
        submit_op(
            &mut client,
            thread,
            json!({"kind":"switch_runtime","runtime":runtime}),
        )
        .await;
        let snap = current_snapshot(&mut client, thread).await;
        assert_eq!(snap.runtime.as_deref(), Some(runtime));
        assert_eq!(goal_view(&snap)["objective"], expected);
        let foreign = if runtime == "chui" {
            "tiechui.runtime.activity"
        } else {
            "tiechui.goal.status"
        };
        assert!(
            !snap
                .events
                .iter()
                .any(|e| extension(&e.event, foreign).is_some()),
            "{foreign} leaked into {runtime}"
        );
        if expected.is_null() {
            submit_op(
                &mut client,
                thread,
                json!({"kind":"input_state","blocked":true}),
            )
            .await;
            for args in ["Native only", "pause"] {
                submit_op(&mut client, thread, goal_command(args)).await;
                client.until(goal_output).await;
            }
            submit_op(
                &mut client,
                thread,
                json!({"kind":"input_state","blocked":false}),
            )
            .await;
        }
    }
    assert!(provider.received_requests().await.unwrap().is_empty());
    assert_eq!(turn_starts(&fixture).len(), 1);
    assert_script_followed(&fixture);
}

fn with_goal(mut steps: Vec<Value>, goal: Value) -> Vec<Value> {
    let query = steps
        .iter()
        .position(|step| step["expect"]["method"] == "thread/goal/get")
        .unwrap();
    steps[query] = expect(json!({"method":"thread/goal/get","params":{"threadId":THREAD}}));
    steps[query + 1] = answer(json!({"goal":goal}));
    steps
}

fn extension<'a>(kind: &'a EventKind, key: &str) -> Option<&'a Value> {
    match kind {
        EventKind::Extension { name, data } if name == key => Some(data),
        _ => None,
    }
}

#[tokio::test]
async fn a_goal_notification_before_a_command_reply_cannot_replace_the_newer_receipt() {
    let fixture = Fixture::new();
    let mut steps = with_goal(handshake(("untrusted", "read-only")), thread_goal("active"));
    steps.extend([
        expect(json!({"method":"thread/goal/set","params":{"status":"paused"}})),
        notify(
            "thread/goal/updated",
            json!({"threadId":THREAD,"turnId":null,"goal":thread_goal("active")}),
        ),
        answer(json!({"goal":thread_goal("paused")})),
    ]);
    steps.extend(turn_start("observe", TURN));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit_op(&mut client, thread, goal_command("pause")).await;
    client.until(goal_output).await;
    submit(&mut client, thread, "observe", "follow_up").await;
    client.until(is_completed).await;
    let snap = current_snapshot(&mut client, thread).await;
    assert_eq!(goal_view(&snap)["status"], "paused");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn codex_goal_reopens_from_the_thread_and_follows_only_its_notifications() {
    let fixture = Fixture::new();
    let path = saved_session_path(&fixture).await;
    let mut steps = with_goal(resumed(), thread_goal("paused"));
    steps.extend(turn_start("check", "check-turn"));
    let mut child = thread_goal("complete");
    child["threadId"] = json!("child");
    steps.extend([
        notify(
            "thread/goal/updated",
            json!({"threadId":"child","turnId":null,"goal":child}),
        ),
        notify(
            "thread/goal/updated",
            json!({"threadId":THREAD,"turnId":"check-turn","goal":thread_goal("budgetLimited")}),
        ),
        notify("thread/goal/cleared", json!({"threadId":"child"})),
        turn_done("check-turn", "completed"),
    ]);
    steps.extend(turn_start("finish", "last"));
    steps.extend([
        notify("thread/goal/cleared", json!({"threadId":THREAD})),
        turn_done("last", "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path":path})).await);
    let key = "tiechui.goal.view";
    assert_eq!(goal_view(&reopened)["status"], "paused");
    let thread = &reopened.thread_id.0;
    submit(&mut client, thread, "check", "follow_up").await;
    let events = client.until(is_completed).await;
    let views: Vec<_> = events
        .iter()
        .filter(|e| e.seq > reopened.seq)
        .filter_map(|e| extension(&e.event.event, key))
        .collect();
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(views[0]["status"], "budget_limited");
    submit(&mut client, thread, "finish", "follow_up").await;
    let events = client.until(is_completed).await;
    let views: Vec<_> = events
        .iter()
        .filter_map(|e| extension(&e.event.event, key))
        .collect();
    assert_eq!(views, [&Value::Null]);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn codex_goal_commands_use_the_thread_receipt_without_starting_turns() {
    let fixture = Fixture::new();
    let mut steps = with_goal(handshake(("untrusted", "read-only")), Value::Null);
    steps.extend([
        expect(
            json!({"method":"thread/goal/set","params":{"threadId":THREAD,
            "origin":"user","objective":"Verify the build","status":"active"}}),
        ),
        answer(json!({"goal":thread_goal("active")})),
        expect(
            json!({"method":"thread/goal/set","params":{"threadId":THREAD,
            "origin":"user","status":"paused"}}),
        ),
        answer(json!({"goal":thread_goal("paused")})),
        expect(
            json!({"method":"thread/goal/set","params":{"threadId":THREAD,
            "origin":"user","status":"active"}}),
        ),
        answer(json!({"goal":thread_goal("usageLimited")})),
        expect(json!({"method":"thread/goal/clear","params":{"threadId":THREAD,"origin":"user"}})),
        emit(json!({"id":"$id","error":{"code":-32600,"message":"goal is locked"}})),
        expect(json!({"method":"thread/goal/clear","params":{"threadId":THREAD,"origin":"user"}})),
        answer(json!({"cleared":true})),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (_, commands) = listed(&mut client, &opened).await;
    assert!(
        commands
            .iter()
            .any(|c| c.name == "goal" && c.kind == CommandKind::Command),
        "thread/goal/get succeeded but no goal command was listed: {commands:?}"
    );
    for (args, status, rejected) in [
        ("Verify the build", "active", false),
        ("pause", "paused", false),
        ("resume", "usage_limited", false),
        ("clear", "usage_limited", true),
        ("clear", "", false),
    ] {
        let receipt = client
            .ok(
                "session/submit",
                json!({"thread_id":opened.thread_id,"op":goal_command(args)}),
            )
            .await;
        let events = client
            .until(|kind| goal_output(kind) || matches!(kind, EventKind::Error { .. }))
            .await;
        let event = &events.last().unwrap().event;
        assert_eq!(json!(event.submission_id), receipt["submission_id"]);
        if rejected {
            assert!(
                matches!(&event.event, EventKind::Error {message} if message.contains("goal is locked"))
            );
        } else {
            assert!(matches!(event.event, EventKind::CommandOutput { .. }));
        }
        let snap = current_snapshot(&mut client, &opened.thread_id.0).await;
        let view = goal_view(&snap);
        if status.is_empty() {
            assert_eq!(view, &Value::Null);
        } else {
            assert_eq!(
                view,
                &json!({"objective":"Verify the build","status":status,
                "deferred":false,"usage_complete":true,"tokens_used":120,"time_used_seconds":7,
                "token_budget":5000})
            );
        }
    }
    let frames = fixture.received();
    let updates: Vec<_> = frames
        .iter()
        .filter(|f| f["method"] == "thread/goal/set")
        .collect();
    assert_eq!(updates.len(), 3);
    for frame in &updates[1..] {
        assert!(
            frame["params"].get("objective").is_none()
                && frame["params"].get("tokenBudget").is_none()
        );
    }
    assert!(turn_starts(&fixture).is_empty());
    assert_script_followed(&fixture);
}

fn model_entry(id: &str, hidden: bool, efforts: &[&str], default: &str) -> Value {
    let efforts: Vec<Value> = efforts
        .iter()
        .map(|effort| json!({"reasoningEffort": effort, "description": effort}))
        .collect();
    json!({"id": id, "model": id, "displayName": id.to_uppercase(), "description": "",
        "hidden": hidden, "supportedReasoningEfforts": efforts,
        "defaultReasoningEffort": default, "isDefault": id == "gpt-fake"})
}

fn skill(name: &str, description: &str, enabled: bool) -> Value {
    json!({"name": name, "description": description, "path": format!("/s/{name}/SKILL.md"),
        "scope": "user", "enabled": enabled, "pluginId": null})
}

/// What Codex lists once the thread is open: a model catalogue over two pages (with a hidden
/// model and the `ultra` effort) and the skills of two roots (a disabled one, a
/// duplicate name, one described only by its interface).
fn listings() -> Vec<Value> {
    let mut review = skill("review", "", true);
    review["interface"] = json!({"displayName": "Review", "shortDescription": "look it over"});
    vec![
        expect(json!({"method": "model/list"})),
        answer(json!({"data": [
            model_entry("gpt-fake", false, &["low", "medium", "high", "ultra"], "medium"),
            model_entry("gpt-secret", true, &["low"], "low"),
        ], "nextCursor": "page-2"})),
        expect(json!({"method": "model/list", "params": {"cursor": "page-2"}})),
        answer(
            json!({"data": [model_entry("gpt-lite", false, &["low", "medium"], "low")],
            "nextCursor": null}),
        ),
        expect(json!({"method": "skills/list"})),
        answer(json!({"data": [
            {"cwd": "/x", "errors": [], "skills": [
                skill("fix", "fix things", true), skill("parked", "not now", false)]},
            {"cwd": "/y", "errors": [], "skills": [review, skill("fix", "again", true)]},
        ]})),
        expect(json!({"method":"thread/goal/get"})),
        emit(json!({"id":"$id","error":{"code":-32601,"message":"method not found"}})),
    ]
}

fn turn_start(text: &str, turn: &str) -> Vec<Value> {
    vec![
        expect(json!({"method": "turn/start", "params": {
            "threadId": THREAD, "input": [{"type": "text", "text": text}]}})),
        answer(json!({"turn": {"id": turn, "items": [], "status": "inProgress"}})),
        notify(
            "turn/started",
            json!({"threadId": THREAD, "turn": {"id": turn, "items": [], "status": "inProgress"}}),
        ),
    ]
}

fn turn_done(turn: &str, status: &str) -> Value {
    notify(
        "turn/completed",
        json!({"threadId": THREAD, "turn": {"id": turn, "items": [], "status": status}}),
    )
}

#[cfg(all(unix, feature = "workspace"))]
#[tokio::test]
async fn github_codex_uses_only_unambiguous_creation_output_from_completed_commands() {
    let fixture = Fixture::new();
    support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr view 42 --repo tools/demo '*)
    echo '{"number":42,"title":"Release","url":"https://github.com/tools/demo/pull/42","headRefOid":"1234512345123451234512345123451234512345","headRefName":"release","additions":0,"deletions":0}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    let other = "https://github.com/elsewhere/demo/pull/11";
    for (index, (command, output, exit)) in [
        ("gh pr create --fill", other, 1),
        ("gh pr create --repo tools/demo", other, 0),
        ("gh pr create --fill || gh pr view 11", other, 0),
        ("printf '%s' 'gh pr create'", other, 0),
        ("cat <<'EOF'\ngh pr create\nEOF", other, 0),
        (
            "gh pr create --fill",
            "https://github.com@elsewhere.invalid/tools/demo/pull/11",
            0,
        ),
        (
            "gh pr create --fill",
            "https://github.com/tools/demo/pull/11\nhttps://github.com/tools/demo/pull/12",
            0,
        ),
        (
            "/bin/zsh -lc 'cd project && gh --repo Tools/demo pr create --fill'",
            "https://github.com/tools/demo/pull/42\n",
            0,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        steps.push(notify(
            "item/completed",
            json!({"threadId":THREAD,"turnId":TURN,"item":{
                "type":"commandExecution","id":format!("exec{index}"),"command":command,
                "commandActions":[],"cwd":"/x","status":if exit == 0 {"completed"} else {"failed"},
                "aggregatedOutput":output,"exitCode":exit,"durationMs":5
            }}),
        ));
    }
    steps.extend(agent_text("msg", TURN, &[other]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let events = tokio::time::timeout(Duration::from_secs(5), client.until(|e|
        matches!(e, EventKind::Extension { name, .. } if name == "tiechui.github.pull_request")
    )).await.expect("missing creation from Codex");
    let EventKind::Extension { data, .. } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(data["action"], "created");
    assert_eq!(data["pr"]["number"], 42);
    assert_eq!(data["pr"]["info"]["additions"], 0);
    let log = std::fs::read_to_string(fixture.path("gh-queries")).unwrap();
    assert_eq!(
        log.lines().filter(|q| q.starts_with("pr ")).count(),
        1,
        "{log}"
    );
    assert_script_followed(&fixture);
}

fn agent_text(id: &str, turn: &str, deltas: &[&str]) -> Vec<Value> {
    let item = |text: &str| json!({"type": "agentMessage", "id": id, "text": text});
    let mut steps = vec![notify(
        "item/started",
        json!({"threadId": THREAD, "turnId": turn, "item": item("")}),
    )];
    for delta in deltas {
        steps.push(notify(
            "item/agentMessage/delta",
            json!({"threadId": THREAD, "turnId": turn, "itemId": id, "delta": delta}),
        ));
    }
    steps.push(notify(
        "item/completed",
        json!({"threadId": THREAD, "turnId": turn, "item": item(&deltas.concat())}),
    ));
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
        Self(RuntimeFixture::new(CODEX))
    }
}

#[cfg(unix)]
async fn gone(pid: i32) -> bool {
    gone_within(pid, Duration::from_secs(6)).await
}

#[tokio::test]
async fn codex_older_than_the_minimum_is_unavailable_and_the_reason_names_both_versions() {
    let fixture = Fixture::new();
    fixture.script(vec![]);
    let mut client = fixture.client_with(&[(FAKE_CODEX_VERSION, "0.100.2")]);
    let list = client.ok("runtimes/list", json!({})).await;
    let codex = runtime_entry(&list, "codex");
    assert_eq!(codex["available"], false, "{codex}");
    assert_eq!(codex["version"], "0.100.2");
    let reason = codex["reason"].as_str().unwrap();
    assert!(
        reason.contains("0.100.2") && reason.contains("0.156.1"),
        "{reason}"
    );
}

#[tokio::test]
async fn the_turn_ends_only_on_the_root_threads_turn_completed() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        notify(
            "turn/started",
            json!({"threadId": "thr-child", "turn": {"id": "turn-c", "items": [], "status": "inProgress"}}),
        ),
    ]);
    steps.extend({
        let mut child = agent_text("msg-child", "turn-c", &["child words"]);
        for step in &mut child {
            let params = step["emit"]["params"].as_object_mut().unwrap();
            params.insert("threadId".into(), json!("thr-child"));
        }
        child
    });
    steps.push(notify(
        "turn/completed",
        json!({"threadId": "thr-child", "turn": {"id": "turn-c", "items": [], "status": "completed"}}),
    ));
    steps.push(json!({"sleep_ms": 300}));
    steps.extend(agent_text("msg-root", TURN, &["root ", "words"]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let items = known(&events);
    let texts: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            KnownItem::AssistantMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        ["root words"],
        "the child's text stays out: {items:?}"
    );
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

fn command_approval(id: u64) -> Value {
    emit(
        json!({"id": id, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": THREAD, "turnId": TURN, "itemId": "exec-1", "startedAtMs": 1,
        "command": "/bin/bash -lc \"touch approved.txt\"",
        "commandActions": [{"type": "unknown", "command": "touch approved.txt"}],
        "cwd": "/x"}}),
    )
}

fn approval_turn() -> Vec<Value> {
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.push(notify(
        "item/started",
        json!({"threadId": THREAD, "turnId": TURN, "item": {"type": "commandExecution",
            "id": "exec-1", "command": "/bin/bash -lc \"touch approved.txt\"",
            "commandActions": [{"type": "unknown", "command": "touch approved.txt"}],
            "cwd": "/x", "status": "inProgress"}}),
    ));
    steps.push(command_approval(7));
    steps
}

async fn wait_for_approval(client: &mut Client) -> (String, ApprovalRequest) {
    let (_, id, request) = next_approval(client).await;
    (id, request)
}

fn approval_response(thread: &str, id: &str, decision: Value) -> Value {
    json!({"thread_id": thread, "op": {"kind": "approval_response",
        "approval_id": id, "decision": decision}})
}

fn responses(fixture: &Fixture, id: u64) -> Vec<Value> {
    fixture
        .received()
        .into_iter()
        .filter(|frame| frame["id"] == id && frame.get("result").is_some())
        .collect()
}

#[tokio::test]
async fn an_approval_answered_twice_at_once_reaches_codex_once() {
    let fixture = Fixture::new();
    let mut steps = approval_turn();
    steps.extend([
        expect(json!({"id": 7, "result": {"decision": "accept"}})),
        notify(
            "serverRequest/resolved",
            json!({"threadId": THREAD, "requestId": 7}),
        ),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (approval, request) = wait_for_approval(&mut client).await;
    let ApprovalRequest::Permission {
        tool,
        call_id,
        arguments,
        values,
        ..
    } = request
    else {
        panic!("{request:?}");
    };
    assert_eq!(tool, "bash");
    assert_eq!(call_id, "exec-1", "the card attaches to the command step");
    assert_eq!(arguments["command"], "touch approved.txt");
    assert_eq!(values, ["touch approved.txt"]);

    let first = client
        .send(
            "session/submit",
            approval_response(&thread, &approval, json!({"kind": "allow_once"})),
        )
        .await;
    let second = client
        .send(
            "session/submit",
            approval_response(&thread, &approval, json!({"kind": "deny", "reason": null})),
        )
        .await;
    client.reply(first).await.unwrap();
    client.reply(second).await.unwrap();
    client.until(is_completed).await;
    let sent = responses(&fixture, 7);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"]["decision"], "accept");
}

#[tokio::test]
async fn a_denied_approval_is_written_as_decline() {
    let fixture = Fixture::new();
    let mut steps = approval_turn();
    steps.extend([
        expect(json!({"id": 7, "result": {"decision": "decline"}})),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (approval, _) = wait_for_approval(&mut client).await;
    client
        .ok(
            "session/submit",
            approval_response(&thread, &approval, json!({"kind": "deny", "reason": null})),
        )
        .await;
    client.until(is_completed).await;
    assert_eq!(responses(&fixture, 7).len(), 1);
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn an_approval_codex_resolves_itself_is_withdrawn() {
    let fixture = Fixture::new();
    let mut steps = approval_turn();
    steps.extend([
        notify(
            "serverRequest/resolved",
            json!({"threadId": THREAD, "requestId": 7}),
        ),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let kinds: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e.event.event,
                EventKind::ApprovalRequested { .. } | EventKind::ApprovalResolved { .. }
            )
        })
        .collect();
    assert_eq!(kinds.len(), 2, "{kinds:?}");
    assert!(responses(&fixture, 7).is_empty(), "nothing is written back");
}

#[tokio::test]
async fn requests_without_a_mapping_are_declined_explicitly() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        emit(
            json!({"id": 11, "method": "item/tool/requestUserInput", "params": {
            "threadId": THREAD, "turnId": TURN, "itemId": "q", "isBlocking": true,
            "questions": []}}),
        ),
        expect(json!({"id": 11, "result": {"answers": {}}})),
        emit(json!({"id": 12, "method": "item/tool/call", "params": {
            "threadId": THREAD, "turnId": TURN, "callId": "c", "tool": "t", "arguments": {}}})),
        expect(json!({"id": 12, "result": {"success": false}})),
        emit(json!({"id": 13, "method": "somethingNew/request", "params": {}})),
        expect(json!({"id": 13, "error": {"code": -32601}})),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await;
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

fn user_input_request(id: u64, questions: Value) -> Value {
    emit(json!({
        "id": id,
        "method": "item/tool/requestUserInput",
        "params": {
            "threadId": THREAD,
            "turnId": TURN,
            "itemId": format!("ask-{id}"),
            "isBlocking": true,
            "questions": questions,
        }
    }))
}

fn sample_question(id: &str) -> Value {
    json!([{
        "id": id,
        "header": "Mode",
        "question": "Which mode?",
        "isOther": true,
        "isSecret": false,
        "options": [
            {"label": "Fast", "description": "Quick run"},
            {"label": "Full", "description": "Deep run"}
        ]
    }])
}

#[tokio::test]
async fn user_input_request_maps_questions_writes_answers_and_ignores_duplicate_reply() {
    let fixture = Fixture::new();
    let questions = json!([
        {
            "id": "scope",
            "header": "Scope",
            "question": "Which target?",
            "isOther": true,
            "isSecret": false,
            "options": [
                {"label": "Local", "description": "This machine"},
                {"label": "Remote", "description": "Over SSH"}
            ]
        },
        {
            "id": "notes",
            "header": "Notes",
            "question": "Any extra details?",
            "isOther": false,
            "isSecret": false,
            "options": null
        },
        {
            "id": "token",
            "header": "API Token",
            "question": "Paste token",
            "isOther": false,
            "isSecret": true,
            "options": []
        }
    ]);
    let expected_answers = json!({
        "scope": {"answers": ["Local"]},
        "notes": {"answers": ["none"]},
        "token": {"answers": ["tok_123"]}
    });
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        user_input_request(21, questions.clone()),
        user_input_request(21, questions),
        notify(
            "thread/status/changed",
            json!({"threadId":THREAD,
            "status":{"type":"active","activeFlags":["waitingOnUserInput"]}}),
        ),
        expect(json!({"id": 21, "result": {"answers": expected_answers}})),
        notify(
            "serverRequest/resolved",
            json!({"threadId": THREAD, "requestId": 21}),
        ),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let (approval, request) = wait_for_approval(&mut client).await;
    assert_eq!(approval, "codex-21");
    let waiting = client
        .until(|kind| {
            extension(kind, "tiechui.runtime.activity")
                .is_some_and(|data| data["reason"] == "user_input")
        })
        .await;
    assert!(
        !waiting
            .iter()
            .any(|e| matches!(e.event.event, EventKind::ApprovalRequested { .. })),
        "repeated requestUserInput opened a duplicate card"
    );
    let ApprovalRequest::Questions { questions } = request else {
        panic!("{request:?}");
    };
    assert_eq!(
        questions,
        vec![
            Question {
                id: "scope".into(),
                header: "Scope".into(),
                question: "Which target?".into(),
                options: Some(vec![
                    QuestionOption {
                        label: "Local".into(),
                        description: "This machine".into(),
                    },
                    QuestionOption {
                        label: "Remote".into(),
                        description: "Over SSH".into(),
                    },
                ]),
                secret: false,
                fixed_options: false,
            },
            Question {
                id: "notes".into(),
                header: "Notes".into(),
                question: "Any extra details?".into(),
                options: None,
                secret: false,
                fixed_options: false,
            },
            Question {
                id: "token".into(),
                header: "API Token".into(),
                question: "Paste token".into(),
                options: None,
                secret: true,
                fixed_options: false,
            },
        ]
    );

    let first = client
        .send(
            "session/submit",
            approval_response(
                &thread,
                &approval,
                json!({"kind": "accept", "content": {"answers": expected_answers}}),
            ),
        )
        .await;
    let second = client
        .send(
            "session/submit",
            approval_response(&thread, &approval, json!({"kind": "cancel"})),
        )
        .await;
    client.reply(first).await.unwrap();
    client.reply(second).await.unwrap();
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let resolved_count = events
        .iter()
        .filter(|e| matches!(e.event.event, EventKind::ApprovalResolved { .. }))
        .count();
    assert_eq!(resolved_count, 1, "{events:?}");
    let sent = responses(&fixture, 21);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"], json!({"answers": expected_answers}));
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    fixture.script(resumed());
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert!(
        !reopened
            .events
            .iter()
            .any(|e| matches!(&e.event, EventKind::ApprovalRequested { .. }))
    );
    assert!(
        matches!(&reopened.events[0].event,EventKind::ThreadStarted {thread,..}
        if thread.turns.len()==1 && thread.turns[0].status==TurnStatus::Completed)
    );
    assert!(!json!(reopened.events).to_string().contains("tok_123"));
    assert_eq!(responses(&fixture, 21).len(), 1);
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn user_input_cancel_decline_and_deny_write_empty_answers() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    for id in [31, 32, 33] {
        steps.push(user_input_request(id, sample_question("q")));
        steps.push(expect(json!({"id": id, "result": {"answers": {}}})));
    }
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let decisions = [
        (31u64, json!({"kind": "cancel"})),
        (32u64, json!({"kind": "decline"})),
        (33u64, json!({"kind": "deny", "reason": "skip"})),
    ];
    for (id, decision) in decisions {
        let (approval, request) = wait_for_approval(&mut client).await;
        assert_eq!(approval, format!("codex-{id}"));
        assert!(matches!(request, ApprovalRequest::Questions { .. }));
        client
            .ok(
                "session/submit",
                approval_response(&thread, &approval, decision),
            )
            .await;
        client
            .until(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
            .await;
    }
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    for id in [31, 32, 33] {
        let sent = responses(&fixture, id);
        assert_eq!(sent.len(), 1, "id {id}: {sent:?}");
        assert_eq!(sent[0]["result"], json!({"answers": {}}));
    }
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn user_input_resolved_by_codex_withdraws_card_without_writing_back() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        user_input_request(41, sample_question("q")),
        notify(
            "serverRequest/resolved",
            json!({"threadId": THREAD, "requestId": 41}),
        ),
        turn_done(TURN, "completed"),
    ]);
    steps.extend(turn_start("sync", "turn-2"));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let approval_events: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e.event.event,
                EventKind::ApprovalRequested { .. } | EventKind::ApprovalResolved { .. }
            )
        })
        .collect();
    assert_eq!(approval_events.len(), 2, "{approval_events:?}");
    client
        .ok(
            "session/submit",
            approval_response(
                &thread,
                "codex-41",
                json!({"kind": "accept", "content": {"answers": {"q": {"answers": ["Fast"]}}}}),
            ),
        )
        .await;
    submit(&mut client, &thread, "sync", "follow_up").await;
    client.until(is_completed).await;
    assert!(responses(&fixture, 41).is_empty(), "nothing written back");
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn user_input_pending_at_turn_end_writes_empty_answers_and_resolves_card() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        user_input_request(51, sample_question("q")),
        turn_done(TURN, "completed"),
        expect(json!({"id": 51, "result": {"answers": {}}})),
    ]);
    steps.extend(turn_start("sync", "turn-2"));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(events.iter().any(|e| matches!(
        &e.event.event,
        EventKind::ApprovalRequested { approval_id, .. } if approval_id.0 == "codex-51"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.event.event,
        EventKind::ApprovalResolved { approval_id } if approval_id.0 == "codex-51"
    )));
    submit(&mut client, &thread, "sync", "follow_up").await;
    client.until(is_completed).await;
    let sent = responses(&fixture, 51);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"], json!({"answers": {}}));
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

async fn assert_user_input_interrupted(id: u64, codex_confirms: bool) {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        user_input_request(id, sample_question("q")),
        expect(json!({"method": "turn/interrupt", "params": {
            "threadId": THREAD, "turnId": TURN}})),
        answer(json!({})),
    ]);
    if codex_confirms {
        steps.push(turn_done(TURN, "interrupted"));
    }
    steps.push(expect(json!({"id": id, "result": {"answers": {}}})));
    steps.extend(turn_start("sync", "turn-2"));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        turn_id,
        approval_id,
        ..
    } = seen.last().unwrap().event.event.clone()
    else {
        unreachable!()
    };
    let expected_approval = format!("codex-{id}");
    assert_eq!(approval_id.0, expected_approval);
    client
        .ok("session/submit", interrupt(&thread, &turn_id.unwrap()))
        .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(events.iter().any(|e| matches!(
        &e.event.event,
        EventKind::ApprovalResolved { approval_id } if approval_id.0 == expected_approval
    )));
    submit(&mut client, &thread, "sync", "follow_up").await;
    client.until(is_completed).await;
    let sent = responses(&fixture, id);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"], json!({"answers": {}}));
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn user_input_interrupted_when_codex_confirms_writes_empty_answers_and_resolves_card() {
    assert_user_input_interrupted(61, true).await;
}

#[tokio::test]
async fn user_input_interrupted_on_timeout_writes_empty_answers_and_resolves_card() {
    assert_user_input_interrupted(71, false).await;
}

#[tokio::test]
async fn malformed_user_input_request_replies_empty_answers_without_asking() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        emit(json!({
            "id": 81,
            "method": "item/tool/requestUserInput",
            "params": {"threadId": THREAD}
        })),
        expect(json!({"id": 81, "result": {"answers": {}}})),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event.event, EventKind::ApprovalRequested { .. }))
    );
    let sent = responses(&fixture, 81);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"], json!({"answers": {}}));
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn a_steer_codex_rejects_runs_as_the_next_turn() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("first", TURN));
    steps.extend([
        expect(json!({"method": "turn/steer", "params": {
            "threadId": THREAD, "expectedTurnId": TURN,
            "input": [{"type": "text", "text": "also this"}]}})),
        emit(json!({"id": "$id", "error": {"code": -32600, "message": "turn is not steerable"}})),
        turn_done(TURN, "completed"),
    ]);
    steps.extend(turn_start("also this", "turn-2"));
    steps.extend(agent_text("msg-2", "turn-2", &["done"]));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "first", "follow_up").await;
    client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    submit(&mut client, &thread, "also this", "steer").await;
    let first = client.until(is_completed).await;
    assert_eq!(completed_status(&first), TurnStatus::Completed);
    let second = client.until(is_completed).await;
    assert!(
        known(&second).iter().any(|item| matches!(item,
            KnownItem::AssistantMessage { text, .. } if text == "done")),
        "the queued input ran as its own turn"
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn accepted_steer_and_backend_exit_reopen_as_one_failed_turn() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("first", TURN));
    steps.extend([
        expect(json!({"method": "turn/steer", "params": {"expectedTurnId": TURN}})),
        answer(json!({"turnId": TURN})),
        json!({"exit": 2}),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "first", "follow_up").await;
    client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    submit(&mut client, &thread, "more", "steer").await;
    let events = client.until(is_completed).await;
    assert!(
        known(&events).iter().any(|item| matches!(item,
            KnownItem::UserMessage { content, .. } if format!("{content:?}").contains("more"))),
        "the steered message joined the turn"
    );
    let turn_starts = fixture
        .received()
        .iter()
        .filter(|frame| frame["method"] == "turn/start")
        .count();
    assert_eq!(turn_starts, 1);
    let EventKind::TurnCompleted { turn: finished } = &events.last().unwrap().event.event else {
        panic!("missing turn end");
    };
    assert_eq!(finished.status, TurnStatus::Failed);
    assert_eq!(finished.error.as_deref(), Some("codex app-server exited"));
    drop(client);
    fixture.script(resumed());
    let mut again = fixture.client();
    let reopened = snapshot(again.ok("session/open", json!({"path": opened.path})).await);
    let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
        panic!("missing thread");
    };
    let [restored] = thread.turns.as_slice() else {
        panic!("expected a single turn after reopening: {:?}", thread.turns);
    };
    assert_eq!(restored.id, finished.id);
    assert_eq!(restored.items, finished.items);
    assert_eq!(restored.status, finished.status);
    assert_eq!(restored.error, finished.error);
}

async fn running_turn(fixture: &Fixture) -> (Client, String, TurnId) {
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let started = client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn } = &started.last().unwrap().event.event else {
        unreachable!()
    };
    let turn_id = turn.id.clone();
    (client, thread, turn_id)
}

fn interrupt(thread: &str, turn: &TurnId) -> Value {
    json!({"thread_id": thread, "op": {"kind": "interrupt", "turn_id": turn}})
}

fn sleep_item(method: &str, turn: &str, id: &str, duration: u64) -> Value {
    notify(
        method,
        json!({"threadId":THREAD,"turnId":turn,
        "item":{"type":"sleep","id":id,"durationMs":duration}}),
    )
}

fn activity(events: &[SessionEvent]) -> Vec<&Value> {
    events
        .iter()
        .filter_map(|e| extension(&e.event.event, "tiechui.runtime.activity"))
        .collect()
}

#[tokio::test]
async fn a_codex_started_goal_turn_accepts_steering_and_idle_interrupt_while_asleep() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(with_goal(
        handshake(("untrusted", "read-only")),
        thread_goal("active"),
    ));
    steps.extend(turn_start("first", TURN));
    steps.extend([
        turn_done(TURN, "completed"),
        notify(
            "turn/started",
            json!({"threadId":THREAD,"turn":{"id":"autonomous","items":[],"status":"inProgress"}}),
        ),
        sleep_item("item/started", "autonomous", "wait", 45_000),
        notify(
            "thread/goal/updated",
            json!({"threadId":THREAD,"turnId":"autonomous","goal":thread_goal("active")}),
        ),
    ]);
    steps.extend(steered("autonomous", "look at the logs"));
    steps.extend([
        expect(
            json!({"method":"turn/interrupt","params":{"threadId":THREAD,"turnId":"autonomous"}}),
        ),
        answer(json!({})),
        turn_done("autonomous", "interrupted"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "first", "follow_up").await;
    client.until(is_completed).await;
    let events = client
        .until(|kind| extension(kind, "tiechui.goal.view").is_some())
        .await;
    assert_eq!(
        activity(&events),
        [
            &json!({"state":"running"}),
            &json!({"state":"waiting","reason":"sleep","duration_ms":45_000})
        ]
    );
    submit(&mut client, thread, "look at the logs", "steer").await;
    client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::UserMessage { .. }),
                    ..
                }
            )
        })
        .await;
    submit_op(&mut client, thread, json!({"kind":"interrupt_idle"})).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    fixture.script(with_goal(resumed(), thread_goal("paused")));
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
        panic!("missing thread")
    };
    assert_eq!(thread.turns.len(), 2);
    assert_eq!(thread.turns[1].status, TurnStatus::Interrupted);
    assert!(thread.turns[1].items.iter().any(|i| matches!(i,
        Item::Known(KnownItem::UserMessage { content, .. }) if json!(content)[0]["text"] == "look at the logs")));
    assert_eq!(turn_starts(&fixture).len(), 1);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn persistent_waits_follow_the_root_turn_and_accept_steer_and_stop() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(with_goal(
        handshake(("untrusted", "read-only")),
        Value::Null,
    ));
    steps.extend(turn_start("go", TURN));
    let status = |flags: Value| {
        notify(
            "thread/status/changed",
            json!({"threadId":THREAD,
        "status":{"type":"active","activeFlags":flags}}),
        )
    };
    steps.extend([
        status(json!(["waitingOnApproval"])),
        status(json!([])),
        status(json!(["waitingOnUserInput"])),
        status(json!([])),
        sleep_item("item/started", TURN, "wait-1", 20_000),
        sleep_item("item/completed", TURN, "wrong-id", 4),
        sleep_item("item/completed", "other-turn", "wait-1", 20_000),
        notify(
            "thread/status/changed",
            json!({"threadId":"child",
            "status":{"type":"active","activeFlags":["waitingOnApproval"]}}),
        ),
        notify(
            "thread/goal/updated",
            json!({"threadId":THREAD,"turnId":TURN,"goal":thread_goal("active")}),
        ),
    ]);
    steps.extend(steered(TURN, "more"));
    steps.extend([
        sleep_item("item/completed", TURN, "wait-1", 20_000),
        sleep_item("item/started", TURN, "wait-2", 10_000),
        expect(json!({"method":"turn/interrupt","params":{"threadId":THREAD,"turnId":TURN}})),
        answer(json!({})),
        turn_done(TURN, "interrupted"),
    ]);
    fixture.script(steps);
    let (mut client, thread, turn) = running_turn(&fixture).await;
    let events = client
        .until(|kind| extension(kind, "tiechui.goal.view").is_some())
        .await;
    let running = json!({"state":"running"});
    let waiting = json!({"state":"waiting","reason":"sleep","duration_ms":20_000});
    assert_eq!(
        activity(&events),
        [
            &running,
            &json!({"state":"waiting","reason":"approval"}),
            &running,
            &json!({"state":"waiting","reason":"user_input"}),
            &running,
            &waiting,
        ]
    );
    let snap = current_snapshot(&mut client, &thread).await;
    assert_eq!(
        snap.events
            .iter()
            .find_map(|e| extension(&e.event, "tiechui.runtime.activity")),
        Some(&waiting)
    );
    submit(&mut client, &thread, "more", "steer").await;
    let events = client
        .until(|kind| {
            extension(kind, "tiechui.runtime.activity")
                .is_some_and(|data| data["duration_ms"] == 10_000)
        })
        .await;
    assert_eq!(
        activity(&events),
        [
            &running,
            &json!({"state":"waiting","reason":"sleep","duration_ms":10_000})
        ]
    );
    assert_eq!(
        known(&events)
            .iter()
            .filter(|i| matches!(i, KnownItem::UserMessage { .. }))
            .count(),
        1
    );
    client.ok("session/submit", interrupt(&thread, &turn)).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert_eq!(activity(&events), [&json!({"state":"idle"})]);
    let starts = turn_starts(&fixture);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["effort"], "persistent");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn an_interrupt_is_sent_and_the_turn_ends_when_codex_confirms_it() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        expect(json!({"method": "turn/interrupt", "params": {
            "threadId": THREAD, "turnId": TURN}})),
        answer(json!({})),
        turn_done(TURN, "interrupted"),
    ]);
    fixture.script(steps);
    let (mut client, thread, turn) = running_turn(&fixture).await;
    client.ok("session/submit", interrupt(&thread, &turn)).await;
    let started = std::time::Instant::now();
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.event.event, EventKind::Error { .. }))
    );
}

#[tokio::test]
async fn an_interrupt_codex_never_confirms_ends_as_interrupted_after_the_window() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    let fake_pid = fixture.path("fake.pid");
    steps.insert(0, json!({"self_pid": fake_pid}));
    steps.extend([
        expect(json!({"method": "turn/interrupt"})),
        answer(json!({})),
        json!({"hang": true}),
    ]);
    fixture.script(steps);
    let (mut client, thread, turn) = running_turn(&fixture).await;
    client.ok("session/submit", interrupt(&thread, &turn)).await;
    let started = std::time::Instant::now();
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(
        started.elapsed() >= Duration::from_secs(9),
        "waited the window"
    );
    #[cfg(unix)]
    {
        let fake = pid_in(&fake_pid);
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        assert!(gone(fake).await, "the hung codex outlived the session");
    }
    client.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn closing_the_session_and_exiting_leaves_no_codex_or_grandchild_behind() {
    let fixture = Fixture::new();
    let (fake_pid, child_pid) = (fixture.path("fake.pid"), fixture.path("child.pid"));
    let mut steps = vec![
        json!({"self_pid": fake_pid}),
        json!({"grandchild": child_pid}),
    ];
    steps.extend(handshake(("untrusted", "read-only")));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (fake, child) = (pid_in(&fake_pid), pid_in(&child_pid));
    assert!(alive(fake) && alive(child));
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    assert!(gone(fake).await && gone(child).await, "closed session");
    let status = client.finish().await;
    assert!(status.success(), "{status:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn exiting_the_app_server_without_closing_reaps_the_process_group() {
    let fixture = Fixture::new();
    let (fake_pid, child_pid) = (fixture.path("fake.pid"), fixture.path("child.pid"));
    let mut steps = vec![
        json!({"self_pid": fake_pid}),
        json!({"grandchild": child_pid}),
    ];
    steps.extend(handshake(("untrusted", "read-only")));
    fixture.script(steps);
    let mut client = fixture.client();
    open(&mut client, &fixture, None).await;
    let (fake, child) = (pid_in(&fake_pid), pid_in(&child_pid));
    client.finish().await;
    assert!(gone(fake).await && gone(child).await, "app-server exit");
}

#[cfg(unix)]
#[tokio::test]
async fn a_codex_that_never_answers_initialize_times_out_and_is_killed() {
    let fixture = Fixture::new();
    let pid = fixture.path("fake.pid");
    fixture.script(vec![
        json!({"self_pid": pid}),
        expect(json!({"method": "initialize"})),
        json!({"hang": true}),
    ]);
    let mut client = fixture.client_with(&[("CHUI_CODEX_HANDSHAKE_TIMEOUT_MS", "2000")]);
    let error = client
        .call(
            "session/open",
            json!({"cwd": fixture.cwd, "runtime": "codex"}),
        )
        .await
        .unwrap_err();
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("timed out"), "{message}");
    assert!(gone(pid_in(&pid)).await, "the process group was killed");
}

#[tokio::test]
async fn a_codex_that_talks_but_never_answers_initialize_times_out_too() {
    let fixture = Fixture::new();
    fixture.script(vec![
        expect(json!({"method": "initialize"})),
        notify("configWarning", json!({"summary": "hi"})),
        json!({"hang": true}),
    ]);
    let mut client = fixture.client_with(&[("CHUI_CODEX_HANDSHAKE_TIMEOUT_MS", "2000")]);
    let error = client
        .call(
            "session/open",
            json!({"cwd": fixture.cwd, "runtime": "codex"}),
        )
        .await
        .unwrap_err();
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("timed out") && message.contains("initialize"),
        "{message}"
    );
}

#[tokio::test]
async fn reopening_by_path_resumes_the_saved_thread() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("remember 4217", TURN));
    steps.extend(agent_text("msg-1", TURN, &["noted"]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let path = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        submit(
            &mut client,
            &opened.thread_id.0,
            "remember 4217",
            "follow_up",
        )
        .await;
        client.until(is_completed).await;
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        opened.path
    };
    fixture.script(resumed());
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    let text = serde_json::to_string(&reopened.events[0].event).unwrap();
    assert!(
        text.contains("remember 4217") && text.contains("noted"),
        "{text}"
    );
    assert!(
        !reopened
            .events
            .iter()
            .any(|e| matches!(&e.event, EventKind::Error { .. })),
        "a resumed thread reports no error"
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

async fn saved_session_path(fixture: &Fixture) -> String {
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("hello", TURN));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "hello", "follow_up").await;
    client.until(is_completed).await;
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    client.finish().await;
    opened.path
}

#[tokio::test]
async fn a_failed_resume_starts_a_new_thread_and_says_so() {
    let fixture = Fixture::new();
    let path = saved_session_path(&fixture).await;
    let mut steps = vec![
        expect(json!({"method": "initialize"})),
        answer(json!({"userAgent": "fake/0.171.0 (test)"})),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "thread/resume", "params": {"threadId": THREAD}})),
        emit(json!({
            "id": "$id",
            "error": {
                "code": -32600,
                "message": format!("no rollout found for thread id {THREAD}")
            }
        })),
        expect(json!({"method": "thread/start"})),
    ];
    steps.push(answer(
        json!({"thread": {"id": "thr-new", "turns": []}, "model": "gpt-fake"}),
    ));
    steps.extend(listings());
    steps.extend([
        expect(json!({"method": "turn/start", "params": {"threadId": "thr-new"}})),
        answer(json!({"turn": {"id": "turn-9", "items": [], "status": "inProgress"}})),
        notify(
            "turn/completed",
            json!({"threadId": "thr-new", "turn": {"id": "turn-9", "items": [], "status": "completed"}}),
        ),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert!(
        reopened.events.iter().any(|e| matches!(&e.event,
            EventKind::Error { message } if message.contains("could not resume"))),
        "{:?}",
        reopened.events
    );
    submit(&mut client, &reopened.thread_id.0, "again", "follow_up").await;
    client.until(is_completed).await;
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn non_rollout_resume_rpc_errors_fail_open_without_starting_a_new_thread() {
    let fixture = Fixture::new();
    let path = saved_session_path(&fixture).await;
    let cases = [
        (-32001, "authentication required"),
        (-32603, "internal server error"),
        (-32600, "invalid session id: not-a-uuid"),
    ];
    for (code, reason) in cases {
        let _ = std::fs::remove_file(fixture.path("fake.log"));
        fixture.script(vec![
            expect(json!({"method": "initialize"})),
            answer(json!({"userAgent": "fake/0.171.0 (test)"})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": "thread/resume", "params": {"threadId": THREAD}})),
            emit(json!({"id": "$id", "error": {"code": code, "message": reason}})),
        ]);
        let mut client = fixture.client_with(&[("CHUI_CODEX_HANDSHAKE_TIMEOUT_MS", "2000")]);
        let error = client
            .call("session/open", json!({"path": path}))
            .await
            .unwrap_err();
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains(reason),
            "case ({code}, {reason:?}) lost original error: {message}"
        );
        let methods: Vec<String> = fixture
            .received()
            .into_iter()
            .filter_map(|frame| frame["method"].as_str().map(str::to_owned))
            .collect();
        assert!(
            methods.iter().any(|method| method == "thread/resume"),
            "case ({code}, {reason:?}): {methods:?}"
        );
        assert!(
            !methods.iter().any(|method| method == "thread/start"),
            "case ({code}, {reason:?}) fell back to thread/start: {methods:?}"
        );
        assert!(
            fixture.mismatches().is_empty(),
            "case ({code}, {reason:?}): {:?}",
            fixture.mismatches()
        );
        client.finish().await;
    }
}

#[tokio::test]
async fn permission_modes_map_to_codex_approval_policy_and_sandbox() {
    let cases = [
        (None, "untrusted", "read-only", "readOnly"),
        (Some("rules"), "untrusted", "read-only", "readOnly"),
        (
            Some("auto"),
            "on-request",
            "workspace-write",
            "workspaceWrite",
        ),
        (
            Some("yolo"),
            "never",
            "danger-full-access",
            "dangerFullAccess",
        ),
    ];
    for (mode, policy, sandbox, policy_type) in cases {
        let fixture = Fixture::new();
        let mut steps = handshake((policy, sandbox));
        steps.push(expect(json!({"method": "turn/start", "params": {
            "approvalPolicy": policy, "sandboxPolicy": {"type": policy_type}}})));
        steps.push(answer(
            json!({"turn": {"id": TURN, "items": [], "status": "inProgress"}}),
        ));
        steps.push(turn_done(TURN, "completed"));
        fixture.script(steps);
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, mode).await;
        submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
        client.until(is_completed).await;
        assert!(
            fixture.mismatches().is_empty(),
            "{mode:?}: {:?}",
            fixture.mismatches()
        );
        if mode == Some("auto") {
            let start = fixture
                .received()
                .into_iter()
                .find(|frame| frame["method"] == "turn/start")
                .unwrap();
            assert_eq!(start["params"]["approvalsReviewer"], "auto_review");
        }
    }
}

fn steered(turn: &str, text: &str) -> Vec<Value> {
    vec![
        expect(
            json!({"method": "turn/steer", "params": {"threadId": THREAD,
            "expectedTurnId": turn, "input": [{"type": "text", "text": text}]}}),
        ),
        answer(json!({"turnId": turn})),
    ]
}

async fn queue_head_shortcut(client: &mut Client, thread: &str, text: &str) -> Value {
    let turn = until_turn_started(client).await;
    submit(client, thread, text, "follow_up").await;
    let head = runtime_e2e::follow_ups(client, 1).await;
    json!({"kind":"steer_queued_head","message_id":head[0].message_id,"turn_id":turn})
}

fn turn_starts(fixture: &Fixture) -> Vec<Value> {
    fixture
        .received()
        .into_iter()
        .filter(|frame| frame["method"] == "turn/start")
        .map(|frame| frame["params"].clone())
        .collect()
}

fn codex_model(id: &str, efforts: &[&str], default: &str) -> ModelInfo {
    ModelInfo {
        provider: "codex".into(),
        id: id.into(),
        context_window: 0,
        reasoning: true,
        runtime_options: Some(Box::new(RuntimeModelOptions {
            efforts: efforts
                .iter()
                .map(|value| RuntimeOption {
                    description: Some((*value).to_owned()),
                    ..RuntimeOption::new(value)
                })
                .collect(),
            default_effort: Some(default.to_owned()),
            ..RuntimeModelOptions::default()
        })),
        thinking_levels: Vec::new(),
    }
}

fn catalogued_model<'a>(steps: &'a mut [Value], id: &str) -> &'a mut Value {
    steps
        .iter_mut()
        .filter_map(|step| step.pointer_mut("/emit/result/data")?.as_array_mut())
        .flatten()
        .find(|model| model["id"] == id)
        .unwrap()
}

fn with_native_options(mut steps: Vec<Value>) -> Vec<Value> {
    let model = catalogued_model(&mut steps, "gpt-fake");
    model["supportedReasoningEfforts"] = json!([
        {"reasoningEffort":"none", "description":"Direct reply"},
        {"reasoningEffort":"max", "description":"Maximum reasoning"},
        {"reasoningEffort":"ultra", "description":"Deep reasoning"},
        {"reasoningEffort":"persistent", "description":"Keep working"}
    ]);
    model["defaultReasoningEffort"] = json!("persistent");
    model["defaultServiceTier"] = json!("fast");
    model["serviceTiers"] = json!([
        {"id":"fast", "name":"Fast", "description":"Shorter wait"},
        {"id":"ultra_fast", "name":"Ultra Fast", "description":"Shortest wait"}
    ]);
    steps
}

#[tokio::test]
async fn model_catalogue_keeps_runtime_efforts_and_service_tiers_independent() {
    let fixture = Fixture::new();
    fixture.script(with_native_options(handshake(("untrusted", "read-only"))));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (models, _) = listed(&mut client, &opened).await;
    assert_eq!(
        json!(opened.runtime_options),
        json!({"effort":"persistent", "service_tier":"fast"})
    );
    let models = serde_json::to_value(models).unwrap();
    assert_eq!(
        models[0]["runtime_options"],
        json!({
            "efforts": [
                {"value":"none", "label":"none", "description":"Direct reply"},
                {"value":"max", "label":"max", "description":"Maximum reasoning"},
                {"value":"ultra", "label":"ultra", "description":"Deep reasoning"},
                {"value":"persistent", "label":"persistent", "description":"Keep working"}
            ],
            "default_effort":"persistent",
            "default_service_tier":"fast",
            "service_tiers": [
                {"value":"fast", "label":"Fast", "description":"Shorter wait"},
                {"value":"ultra_fast", "label":"Ultra Fast", "description":"Shortest wait"}
            ]
        })
    );
    assert_eq!(models[1]["runtime_options"]["service_tiers"], json!([]));
    assert_eq!(models[0]["thinking_levels"], json!([]));
    assert_script_followed(&fixture);
}

async fn select_options(client: &mut Client, thread: &str, patch: Value) -> Value {
    let receipt = client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "set_runtime_options", "options": patch}}),
        )
        .await;
    loop {
        let events = client
            .until(|kind| {
                matches!(
                    kind,
                    EventKind::SessionUpdated { .. } | EventKind::Error { .. }
                )
            })
            .await;
        let event = &events.last().unwrap().event;
        if json!(event.submission_id) == receipt["submission_id"] {
            let EventKind::SessionUpdated {
                runtime_options, ..
            } = &event.event
            else {
                panic!("option selection failed: {event:?}");
            };
            return json!(runtime_options);
        }
    }
}

async fn select_model(client: &mut Client, thread: &str, model: &str) -> String {
    submit_op(
        client,
        thread,
        json!({"kind": "set_model", "provider": "codex", "model": model}),
    )
    .await;
    until_model(client, model).await
}

fn successful_turn(text: &str) -> impl Iterator<Item = Value> {
    turn_start(text, text)
        .into_iter()
        .chain([turn_done(text, "completed")])
}

async fn complete_turn(client: &mut Client, thread: &str, text: &str) -> String {
    submit(client, thread, text, "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(runtime_e2e::errors(&events).is_empty());
    user_message_item_id(&events)
}

fn history_entries(session: &Snapshot, kind: &str) -> Vec<Value> {
    entries(&session.path, "custom")
        .into_iter()
        .filter(|entry| entry["custom_kind"] == kind)
        .map(|mut entry| entry["data"].take())
        .collect()
}

fn history_script(version: &str) -> Vec<Value> {
    let mut steps = start_handshake(("untrusted", "read-only"), version, THREAD);
    for (text, id) in [("ALPHA", TURN), ("BRAVO", "turn-2"), ("CHARLIE", "turn-3")] {
        steps.extend(turn_start(text, id));
        steps.push(turn_done(id, "completed"));
    }
    steps
}

async fn three_turns(fixture: &Fixture) -> (Client, Snapshot, String, String) {
    let mut client = fixture.client();
    let session = open(&mut client, fixture, None).await;
    let thread = &session.thread_id.0;
    complete_turn(&mut client, thread, "ALPHA").await;
    let second = complete_turn(&mut client, thread, "BRAVO").await;
    let third = complete_turn(&mut client, thread, "CHARLIE").await;
    (client, session, second, third)
}

fn expect_revert(turn: &str) -> Value {
    expect(json!({"method":"thread/revert", "params":{"threadId":THREAD, "beforeTurnId":turn}}))
}

fn rewind_params(session: &Snapshot, item: &str) -> Value {
    json!({"thread_id":session.thread_id, "item_id":item, "mode":"chat_only"})
}

const FORK: &str = "thr-copy";

fn fork_and_unsubscribe(fixture: &Fixture, launch: usize) -> [Value; 2] {
    let mut copied = thread_response();
    copied["thread"]["id"] = json!(FORK);
    let mut resume = resume_handshake(json!({"threadId":FORK,"excludeTurns":true}), copied.clone());
    resume.extend([
        expect(json!({"method":"turn/start","params":{"threadId":FORK}})),
        answer(json!({"turn":{"id":"fork-turn","items":[],"status":"inProgress"}})),
        notify(
            "turn/completed",
            json!({"threadId":FORK,"turn":{"id":"fork-turn","items":[],"status":"completed"}}),
        ),
    ]);
    fixture.script_for_launch(launch, resume);
    [
        answer(copied),
        expect(json!({"method":"thread/unsubscribe","params":{"threadId":FORK}})),
    ]
}

#[tokio::test]
async fn fork_branch_rewind() {
    let fixture = Fixture::new();
    let mut steps = history_script("0.156.1");
    steps.push(expect(json!({"method":"thread/fork", "params":{
        "threadId":THREAD, "lastTurnId":"turn-2", "excludeTurns":true,
        "config":{"thread_unload_delay_secs":0}
    }})));
    steps.extend(fork_and_unsubscribe(&fixture, 1));
    steps.push(answer(json!({"status":"unsubscribed"})));
    let closed = notify("thread/closed", json!({"threadId":FORK}));
    steps.push(closed.clone());
    steps.push(expect_revert("turn-3"));
    steps.push(answer(thread_response()));
    steps.extend(turn_start("edited", "turn-3-edited"));
    steps.push(turn_done("turn-3-edited", "completed"));
    steps.push(expect_revert("turn-3-edited"));
    steps.push(answer(thread_response()));
    fixture.script(steps);

    let (mut client, session, second, third) = three_turns(&fixture).await;
    let thread = &session.thread_id;
    let at = json!({"thread_id":thread, "item_id":second});
    let result = client.call("session/fork", at).await;
    assert_script_followed(&fixture);
    let fork = snapshot(result.unwrap());
    let log = fixture.log();
    let closed_at = log.iter().position(|frame| *frame == closed).unwrap();
    let resumed_at = log
        .iter()
        .position(|frame| frame["method"] == "thread/resume")
        .unwrap();
    assert!(closed_at < resumed_at);
    assert_eq!(
        history_entries(&fork, "runtime.thread").last().unwrap()["id"],
        FORK
    );
    complete_turn(&mut client, &fork.thread_id.0, "on the fork").await;
    assert!(history_entries(&fork, "runtime.handoff").is_empty());

    let edit = json!({"thread_id":thread, "item_id":third});
    client.ok("session/branch", edit).await;
    let edited = complete_turn(&mut client, &thread.0, "edited").await;
    client
        .ok("session/rewind", rewind_params(&session, &edited))
        .await;
    assert!(history_entries(&session, "runtime.handoff").is_empty());
    assert_eq!(history_entries(&session, "runtime.thread").len(), 1);
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|frame| frame["method"] == "thread/revert")
            .count(),
        2
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn fork_close_timeout_leaves_only_the_usable_source_session() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(successful_turn("source"));
    steps.push(expect(json!({"method":"thread/fork"})));
    steps.extend(fork_and_unsubscribe(&fixture, 1));
    steps.push(answer(json!({"status":"unsubscribed"})));
    steps.push(notify("thread/closed", json!({"threadId":"thr-other"})));
    steps.extend(successful_turn("continue"));
    fixture.script(steps);

    let mut client = fixture.client_with(&[("CHUI_CODEX_HANDSHAKE_TIMEOUT_MS", "2000")]);
    let source = open(&mut client, &fixture, None).await;
    let item = complete_turn(&mut client, &source.thread_id.0, "source").await;
    let files = || {
        std::fs::read_dir(Path::new(&source.path).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let list = json!({"cwd":fixture.cwd});
    let sessions = client.ok("session/list", list.clone()).await;
    let before_files = files();
    let before = std::fs::read(&source.path).unwrap();

    let at = json!({"thread_id":source.thread_id, "item_id":item});
    let result = client.call("session/fork", at).await;
    assert!(
        !fixture
            .received()
            .iter()
            .any(|frame| frame["method"] == "thread/resume"),
        "resumed the fork without its thread/closed"
    );
    let error = result.unwrap_err();
    assert_eq!(
        error["message"],
        "codex thread/closed timed out for fork thr-copy"
    );
    assert_eq!(files(), before_files);
    assert_eq!(std::fs::read(&source.path).unwrap(), before);
    assert_eq!(client.ok("session/list", list).await, sessions);
    complete_turn(&mut client, &source.thread_id.0, "continue").await;
    assert_script_followed(&fixture);
}

async fn assert_rewind_handoff(
    fixture: &Fixture,
    client: &mut Client,
    session: &Snapshot,
    third: &str,
) {
    client
        .ok("session/rewind", rewind_params(session, third))
        .await;
    assert!(
        !fixture
            .received()
            .iter()
            .any(|frame| frame["method"] == "thread/revert")
    );
    let handoffs = history_entries(session, "runtime.handoff");
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0]["from_thread_id"], THREAD);
    assert_eq!(handoffs[0]["to_thread_id"], "thr-new");
    assert_eq!(handoffs[0]["strategy"], "full_thread_summary");
    assert_eq!(handoffs[0]["covered_turns"], 2);
    assert_script_followed(fixture);
}

#[tokio::test]
async fn rewind_without_a_reported_protocol_version() {
    let fixture = Fixture::new();
    fixture.script(history_script("unknown"));
    fixture.script_for_launch(
        1,
        start_handshake(("untrusted", "read-only"), "unknown", "thr-new"),
    );
    let (mut client, session, _, third) = three_turns(&fixture).await;
    assert_rewind_handoff(&fixture, &mut client, &session, &third).await;
}

#[tokio::test]
async fn rewind_below_version_floor_for_targeted_interrupts() {
    let fixture = Fixture::new();
    let mut steps = start_handshake(("untrusted", "read-only"), "0.170.0", THREAD);
    steps.extend(successful_turn("ALPHA"));
    steps.extend(successful_turn("BRAVO"));
    steps.extend(turn_with_open_child("CHARLIE"));
    fixture.script(steps);
    fixture.script_for_launch(
        1,
        start_handshake(("untrusted", "read-only"), "0.170.0", "thr-new"),
    );
    let (mut client, session, _, third) = three_turns(&fixture).await;
    assert_rewind_handoff(&fixture, &mut client, &session, &third).await;
    assert!(
        !fixture
            .received()
            .iter()
            .any(|frame| frame["method"] == "turn/interrupt")
    );
}

#[tokio::test]
async fn rewind_legacy_thread() {
    let fixture = Fixture::new();
    fixture.script(history_script(VERSION));
    let (mut client, session, _, third) = three_turns(&fixture).await;
    client
        .ok("session/close", json!({"thread_id":session.thread_id}))
        .await;

    let mut legacy = thread_response();
    legacy["thread"]["historyMode"] = json!("legacy");
    fixture.script_for_launch(1, resume_handshake(json!({"threadId":THREAD}), legacy));
    fixture.script_for_launch(
        2,
        start_handshake(("untrusted", "read-only"), VERSION, "thr-new"),
    );
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path":session.path}))
            .await,
    );
    assert_rewind_handoff(&fixture, &mut client, &reopened, &third).await;
}

async fn reopen_without_native_id(
    fixture: &Fixture,
    steps: Vec<Value>,
) -> (Client, Snapshot, String) {
    fixture.script_for_launch(0, history_script(VERSION));
    fixture.script_for_launch(1, steps);
    let (mut client, session, _, third) = three_turns(fixture).await;
    client
        .ok("session/close", json!({"thread_id":session.thread_id}))
        .await;
    let mut log = String::new();
    for line in std::fs::read_to_string(&session.path).unwrap().lines() {
        let mut entry: Value = serde_json::from_str(line).unwrap();
        if entry["custom_kind"] == "runtime.turn_end"
            && entry["data"]["native_turn"]["id"] == "turn-3"
        {
            entry["data"].as_object_mut().unwrap().remove("native_turn");
        }
        log.push_str(&entry.to_string());
        log.push('\n');
    }
    std::fs::write(&session.path, log).unwrap();
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path":session.path}))
            .await,
    );
    (client, reopened, third)
}

#[tokio::test]
async fn rewind_without_native_id() {
    let fixture = Fixture::new();
    fixture.script_for_launch(
        2,
        start_handshake(("untrusted", "read-only"), VERSION, "thr-new"),
    );
    let (mut client, session, third) = reopen_without_native_id(&fixture, resumed()).await;
    assert_rewind_handoff(&fixture, &mut client, &session, &third).await;
}

#[tokio::test]
async fn fork_at_tip_without_native_id_copies_the_whole_thread() {
    let fixture = Fixture::new();
    let mut steps = resumed();
    steps.push(expect(json!({"method":"thread/fork"})));
    steps.extend(fork_and_unsubscribe(&fixture, 2));
    steps.push(notify("thread/closed", json!({"threadId":FORK})));
    steps.push(answer(json!({"status":"notLoaded"})));
    let (mut client, session, third) = reopen_without_native_id(&fixture, steps).await;
    let at = json!({"thread_id":session.thread_id, "item_id":third});
    let fork = snapshot(client.ok("session/fork", at).await);
    let frames = fixture.received();
    let request = frames
        .iter()
        .find(|frame| frame["method"] == "thread/fork")
        .unwrap();
    assert_eq!(
        request["params"],
        json!({"threadId":THREAD, "excludeTurns":true, "config":{"thread_unload_delay_secs":0}})
    );
    complete_turn(&mut client, &fork.thread_id.0, "on the fork").await;
    assert!(history_entries(&fork, "runtime.handoff").is_empty());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn rewind_native_error() {
    let fixture = Fixture::new();
    let mut steps = history_script(VERSION);
    steps.push(expect_revert("turn-3"));
    steps.push(emit(
        json!({"id":"$id", "error":{"code":-32600, "message":"unknown beforeTurnId"}}),
    ));
    steps.extend(successful_turn("continue"));
    fixture.script(steps);
    let (mut client, session, _, third) = three_turns(&fixture).await;
    let before = std::fs::read(&session.path).unwrap();
    let error = client
        .call("session/rewind", rewind_params(&session, &third))
        .await
        .unwrap_err();
    assert_eq!(
        error["message"],
        "codex thread/revert: unknown beforeTurnId"
    );
    assert_eq!(std::fs::read(&session.path).unwrap(), before);
    assert_eq!(
        history_entries(&session, "runtime.thread").last().unwrap()["id"],
        THREAD
    );
    complete_turn(&mut client, &session.thread_id.0, "continue").await;
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn send_now_matches_the_selected_codex_message_to_the_active_turn() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(handshake(("untrusted", "read-only")));
    steps.extend(turn_start("start", TURN));
    steps.extend(steered(TURN, "B"));
    steps.push(turn_done(TURN, "completed"));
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
    for text in ["A", "B"] {
        submit(&mut client, thread, text, "follow_up").await;
    }
    let mut queued = runtime_e2e::follow_ups(&mut client, 2).await;
    let send = |input: &tiechui_protocol::QueuedInput| {
        json!({"thread_id":thread, "op":{
            "kind":"send_queued_now", "message_id":input.message_id
        }})
    };
    for (text, options) in [
        ("C", json!({"effort":"ultra"})),
        (
            "D",
            json!({"effort":"persistent","service_tier":"ultra_fast"}),
        ),
    ] {
        select_options(&mut client, thread, options).await;
        submit(&mut client, thread, text, "steer").await;
        queued = runtime_e2e::follow_ups(&mut client, queued.len() + 1).await;
        let error = client
            .call("session/submit", send(queued.last().unwrap()))
            .await
            .unwrap_err();
        assert_eq!(error["code"], -32012);
        assert_eq!(error["data"]["kind"], "target_mismatch");
    }
    let selected = queued.remove(1);
    client.ok("session/submit", send(&selected)).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(known(&events).iter().any(|item| matches!(item,
        KnownItem::UserMessage { message_id: Some(id), .. } if id == &selected.message_id)));
    let switch = json!({"thread_id":thread,"op":{"kind":"switch_runtime","runtime":"chui"}});
    let error = client.call("session/submit", switch).await.unwrap_err();
    assert_eq!(error["code"], -32602);
    assert_eq!(error["message"], "当前会话忙，无法切换运行时");
    let view = current_snapshot(&mut client, thread).await;
    assert_eq!(view.runtime.as_deref(), Some("codex"));
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { follow_up, steering, paused: true, .. }
            if follow_up == &queued && steering.is_empty())));
    let starts = turn_starts(&fixture);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["effort"], "persistent");
    assert_eq!(starts[0]["serviceTier"], "fast");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn each_turn_sends_the_selected_effort_and_speed_across_reopen_and_model_switch() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(handshake(("untrusted", "read-only")));
    steps.extend(
        ["one", "two", "three"]
            .into_iter()
            .flat_map(successful_turn),
    );
    fixture.script(steps);
    let mut client = fixture.client();
    let runtimes = client.ok("runtimes/list", json!({})).await;
    assert_eq!(
        runtime_entry(&runtimes, "codex")["capabilities"]["runtime_options"],
        true
    );
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    for (text, effort, tier) in [
        ("one", "ultra", "fast"),
        ("two", "persistent", "ultra_fast"),
        ("three", "max", "ultra_fast"),
    ] {
        if text == "two" {
            assert_eq!(
                select_options(&mut client, thread, json!({"service_tier": "ultra_fast"})).await,
                json!({"effort": "ultra", "service_tier": "ultra_fast"})
            );
        }
        assert_eq!(
            select_options(&mut client, thread, json!({"effort": effort})).await,
            json!({"effort": effort, "service_tier": tier})
        );
        complete_turn(&mut client, thread, text).await;
    }
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;

    let mut steps = with_native_options(resumed());
    *catalogued_model(&mut steps, "gpt-lite") =
        model_entry("gpt-lite", false, &["low", "max"], "low");
    steps.extend(successful_turn("again"));
    steps.extend(successful_turn("restricted"));
    fixture.script(steps);
    let mut client = fixture.client();
    let reopened = client
        .ok("session/open", json!({"path": opened.path}))
        .await;
    assert_eq!(
        reopened["runtime_options"],
        json!({"effort": "max", "service_tier": "ultra_fast"})
    );
    complete_turn(&mut client, thread, "again").await;
    assert_eq!(select_model(&mut client, thread, "gpt-lite").await, "max");
    submit_op(&mut client, thread, effort_op("ultra")).await;
    until_error(&mut client, "ultra").await;
    submit_op(
        &mut client,
        thread,
        json!({"kind": "set_runtime_options",
        "options": {"effort": "low", "service_tier": "ultra_fast"}}),
    )
    .await;
    until_error(&mut client, "ultra_fast").await;
    let snap = client
        .ok("session/snapshot", json!({"thread_id": thread}))
        .await;
    assert_eq!(snap["runtime_options"], json!({"effort": "max"}));
    complete_turn(&mut client, thread, "restricted").await;
    let sent = turn_starts(&fixture);
    assert_eq!(sent.len(), 5);
    for (frame, (effort, speed)) in sent.iter().zip([
        ("ultra", Some("fast")),
        ("persistent", Some("ultra_fast")),
        ("max", Some("ultra_fast")),
        ("max", Some("ultra_fast")),
        ("max", None),
    ]) {
        assert_eq!(frame["effort"], effort);
        assert_eq!(
            frame.get("serviceTier"),
            speed.map(|s| json!(s)).as_ref(),
            "{frame}"
        );
    }
    assert_script_followed(&fixture);
}

async fn assert_options_rejected(
    client: &mut Client,
    thread: &str,
    reason: &str,
    restored: &Value,
) {
    let receipt = client
        .ok(
            "session/submit",
            json!({"thread_id": thread,
                "op": {"kind": "user_input", "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "attempt"}]}
            }),
        )
        .await;
    until_turn_started(client).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Failed);
    let mut updates = Vec::new();
    let mut errors = Vec::new();
    for event in events {
        match event.event.event {
            EventKind::Error { message } => errors.push(message),
            EventKind::SessionUpdated {
                runtime_options, ..
            } => updates.push(json!(runtime_options)),
            _ => continue,
        }
        assert_eq!(json!(event.event.submission_id), receipt["submission_id"]);
    }
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains(reason), "{errors:?}");
    assert_eq!(updates.as_slice(), std::slice::from_ref(restored));
    let snap = client
        .ok("session/snapshot", json!({"thread_id": thread}))
        .await;
    assert_eq!(&snap["runtime_options"], restored);
}

fn saved_options(path: &str) -> Value {
    entries(path, "custom")
        .into_iter()
        .rev()
        .find(|entry| entry["custom_kind"] == "runtime.options")
        .unwrap()["data"]["options"]
        .clone()
}

#[cfg(unix)]
#[tokio::test]
async fn losing_the_codex_connection_during_a_queued_start_is_not_a_rejection() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("start", TURN));
    steps.extend([
        json!({"close_stdin":true}),
        turn_done(TURN, "completed"),
        json!({"hang":true}),
    ]);
    fixture.script(steps);
    runtime_e2e::assert_batch_unconfirmed_after_disconnect(&fixture).await;
    assert_eq!(turn_starts(&fixture).len(), 1);
}

#[tokio::test]
async fn codex_rejecting_a_queued_batch_leaves_no_receipt_until_the_retry_starts() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    let start = expect(json!({"method":"turn/start","params":{"threadId":THREAD}}));
    steps.extend([
        start.clone(),
        emit(json!({"id":"$id","error":{"code":-32602,"message":"batch refused"}})),
        start,
        answer(json!({"turn":{"id":TURN,"items":[],"status":"inProgress"}})),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"set_queue_paused","paused":true}),
    )
    .await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    for text in ["A", "B"] {
        submit_op(&mut client, thread, json!({
            "kind":"user_input","delivery":"follow_up","client_id":text,
            "content":[{"kind":"text","text":text},{"kind":"image","mime_type":"image/png","data":png}]
        })).await;
    }
    let queued = runtime_e2e::follow_ups(&mut client, 2).await;
    let send = json!({"kind":"send_all_queued","message_id":queued[0].message_id});
    submit_op(&mut client, thread, send.clone()).await;
    let failed = client.until(is_completed).await;
    assert_eq!(completed_status(&failed), TurnStatus::Failed);
    assert!(
        runtime_e2e::errors(&failed)
            .iter()
            .any(|e| e.contains("batch refused"))
    );
    assert!(
        !known(&failed)
            .iter()
            .any(|item| matches!(item, KnownItem::UserMessage { .. })),
        "turn/start rejection must not produce delivery receipts"
    );
    let view = current_snapshot(&mut client, thread).await;
    let mut rejected = queued.clone();
    for input in &mut rejected {
        input.failure = Some("codex turn/start: batch refused".into());
    }
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { paused:true, follow_up, .. } if follow_up == &rejected)));
    submit_op(&mut client, thread, send).await;
    let success = client.until(is_completed).await;
    assert_eq!(completed_status(&success), TurnStatus::Completed);
    let ids = |items: Vec<KnownItem>| {
        items
            .into_iter()
            .filter_map(|item| match item {
                KnownItem::UserMessage { message_id, .. } => message_id,
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let expected = [queued[0].message_id.clone(), queued[1].message_id.clone()];
    assert_eq!(ids(known(&success)), expected);
    let requests = turn_starts(&fixture);
    assert_eq!(requests.len(), 2);
    let image = json!({"type":"image","url":format!("data:image/png;base64,{png}")});
    for params in requests {
        assert_eq!(
            params["input"],
            json!([
                {"type":"text","text":"A","text_elements":[]}, image,
                {"type":"text","text":"B","text_elements":[]}, image
            ])
        );
    }
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    fixture.script(resumed());
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
        unreachable!()
    };
    let items = thread
        .turns
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(|item| match item {
            Item::Known(item) => Some(item.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids(items), expected);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_rejected_turn_start_restores_the_last_accepted_options_even_after_reopen() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(handshake(("untrusted", "read-only")));
    steps.extend(successful_turn("first"));
    steps.extend(successful_turn("restricted"));
    steps.push(expect(json!({"method": "turn/start", "params": {
        "threadId": THREAD, "effort": "persistent", "serviceTier": "fast"
    }})));
    steps.push(emit(json!({"id": "$id", "error": {
        "code": -32602, "message": "persistent effort is unavailable for this account"
    }})));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    let accepted = json!({"effort": "ultra", "service_tier": "ultra_fast"});
    select_options(&mut client, thread, accepted.clone()).await;
    complete_turn(&mut client, thread, "first").await;
    assert_eq!(select_model(&mut client, thread, "gpt-lite").await, "low");
    complete_turn(&mut client, thread, "restricted").await;
    assert_eq!(select_model(&mut client, thread, "gpt-fake").await, "ultra");
    select_options(
        &mut client,
        thread,
        json!({"effort": "persistent", "service_tier": "fast"}),
    )
    .await;
    assert_options_rejected(
        &mut client,
        thread,
        "persistent effort is unavailable",
        &accepted,
    )
    .await;
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;

    let mut steps = with_native_options(resumed());
    steps.extend(successful_turn("retry"));
    fixture.script(steps);
    let mut client = fixture.client();
    let reopened = client
        .ok("session/open", json!({"path": opened.path}))
        .await;
    assert_eq!(reopened["runtime_options"], accepted);
    complete_turn(&mut client, thread, "retry").await;
    let sent = turn_starts(&fixture);
    assert_eq!(sent[3]["effort"], "ultra");
    assert_eq!(sent[3]["serviceTier"], "ultra_fast");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn rejecting_a_reopen_override_preserves_the_preferences_confirmed_by_the_thread() {
    let fixture = Fixture::new();
    fixture.script(with_native_options(handshake(("untrusted", "read-only"))));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    let accepted = json!({"effort": "ultra", "service_tier": "ultra_fast"});
    select_options(&mut client, thread, accepted.clone()).await;
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;

    let mut response = thread_response();
    response["reasoningEffort"] = json!("ultra");
    response["serviceTier"] = json!("ultra_fast");
    let mut steps = with_native_options(resume_handshake(json!({"threadId": THREAD}), response));
    steps.push(expect(
        json!({"method": "turn/start", "params": {"effort": "max", "serviceTier": "ultra_fast"}}),
    ));
    steps.push(emit(
        json!({"id": "$id", "error": {"code": -32600, "message": "effort max denied"}}),
    ));
    fixture.script(steps);
    let mut client = fixture.client();
    client
        .ok(
            "session/open",
            json!({"path": opened.path, "runtime_options": {"effort": "max"}}),
        )
        .await;
    assert_options_rejected(&mut client, thread, "effort max denied", &accepted).await;
    assert_eq!(saved_options(&opened.path), accepted);
    assert_script_followed(&fixture);
}

fn settings(thread: &str, effort: &str) -> Value {
    notify(
        "thread/settings/updated",
        json!({
            "threadId": thread, "threadSettings": {
                "model": "gpt-fake", "effort": effort, "serviceTier": "fast"
            }
        }),
    )
}

#[tokio::test]
async fn thread_settings_reject_a_speed_without_reporting_a_successful_turn() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(handshake(("untrusted", "read-only")));
    let thread_response = steps
        .iter_mut()
        .find_map(|step| {
            step.pointer_mut("/emit/result")
                .filter(|r| r["thread"]["id"] == THREAD)
        })
        .unwrap();
    thread_response["reasoningEffort"] = json!("max");
    steps.extend(turn_start("attempt", TURN));
    steps.push(settings(THREAD, "max"));
    steps.push(turn_done(TURN, "completed"));
    steps.extend(turn_start("retry", "turn-2"));
    steps.push(settings("thr-child", "ultra"));
    steps.push(settings(THREAD, "max"));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    assert_eq!(
        json!(opened.runtime_options),
        json!({"effort": "max", "service_tier": "fast"})
    );
    assert_eq!(
        select_options(&mut client, thread, json!({"service_tier": "ultra_fast"})).await,
        json!({"effort": "max", "service_tier": "ultra_fast"})
    );
    assert_options_rejected(
        &mut client,
        thread,
        "ultra_fast",
        &json!(opened.runtime_options),
    )
    .await;
    assert_eq!(
        saved_options(&opened.path),
        json!({}),
        "the model default is not an explicit choice"
    );
    complete_turn(&mut client, thread, "retry").await;
    let sent = turn_starts(&fixture);
    assert_eq!(sent[0]["serviceTier"], "ultra_fast");
    assert_eq!(sent[1]["effort"], "max");
    assert_eq!(sent[1]["serviceTier"], "fast");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_codex_turn_that_rejected_its_tier_cannot_consume_a_queued_message_for_it() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(handshake(("untrusted", "read-only")));
    steps.extend(turn_start("start", TURN));
    steps.extend([
        settings(THREAD, "persistent"),
        expect(json!({"method":"turn/interrupt","params":{"turnId":TURN}})),
        turn_done(TURN, "interrupted"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    select_options(&mut client, thread, json!({"service_tier":"ultra_fast"})).await;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"set_queue_paused","paused":true}),
    )
    .await;
    submit(&mut client, thread, "B", "follow_up").await;
    let queued = runtime_e2e::follow_ups(&mut client, 1).await;
    submit(&mut client, thread, "start", "steer").await;
    let turn = until_turn_started(&mut client).await;
    until_error(&mut client, "ultra_fast").await;
    let send = json!({"thread_id":thread, "op":{
        "kind":"send_queued_now", "message_id":queued[0].message_id
    }});
    let error = client.call("session/submit", send).await.unwrap_err();
    assert_eq!(error["data"]["kind"], "target_mismatch");
    client.ok("session/submit", interrupt(thread, &turn)).await;
    client.until(is_completed).await;
    let view = current_snapshot(&mut client, thread).await;
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { follow_up, paused:true, .. } if follow_up == &queued)));
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_late_settings_rejection_keeps_newer_choices_and_never_confirms_unsent_ones() {
    let fixture = Fixture::new();
    let mut steps = with_native_options(handshake(("untrusted", "read-only")));
    steps.extend(successful_turn("restricted"));
    steps.extend(turn_start("attempt", "turn-2"));
    steps.extend(steered("turn-2", "continue"));
    steps.push(settings(THREAD, "ultra"));
    steps.push(turn_done("turn-2", "completed"));
    steps.extend(successful_turn("retry"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    select_options(
        &mut client,
        thread,
        json!({"effort": "ultra", "service_tier": "ultra_fast"}),
    )
    .await;
    select_model(&mut client, thread, "gpt-lite").await;
    complete_turn(&mut client, thread, "restricted").await;
    select_model(&mut client, thread, "gpt-fake").await;
    submit(&mut client, thread, "attempt", "follow_up").await;
    let shortcut = queue_head_shortcut(&mut client, thread, "continue").await;
    select_options(&mut client, thread, json!({"effort": "max"})).await;
    submit_op(&mut client, thread, shortcut).await;
    assert_eq!(
        completed_status(&client.until(is_completed).await),
        TurnStatus::Failed
    );
    complete_turn(&mut client, thread, "retry").await;
    let sent = turn_starts(&fixture);
    assert_eq!(sent[0].get("serviceTier"), None);
    assert_eq!(sent[1]["effort"], "ultra");
    assert_eq!(sent[1]["serviceTier"], "ultra_fast");
    assert_eq!(sent[2]["effort"], "max");
    assert_eq!(sent[2]["serviceTier"], "fast");
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_removed_effort_on_reopen_yields_to_the_threads_current_listed_effort() {
    let fixture = Fixture::new();
    fixture.script(handshake(("untrusted", "read-only")));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit_op(&mut client, &opened.thread_id.0, effort_op("high")).await;
    until_effort(&mut client, "high").await;
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let mut response = thread_response();
    response["reasoningEffort"] = json!("low");
    let mut steps = resume_handshake(json!({"threadId": THREAD}), response);
    *catalogued_model(&mut steps, "gpt-fake") =
        model_entry("gpt-fake", false, &["low", "medium"], "medium");
    fixture.script(steps);
    let mut client = fixture.client();
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert_eq!(session_state(&reopened.events).1, "low");
    assert_eq!(json!(reopened.runtime_options), json!({"effort": "low"}));
    assert_eq!(recorded_efforts(&opened.path), [json!("high")]);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn the_model_catalogue_and_the_enabled_skills_are_listed_once_the_thread_opens() {
    let fixture = Fixture::new();
    fixture.script(handshake(("untrusted", "read-only")));
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let (models, commands) = listed(&mut client, &opened).await;
    assert_eq!(
        models,
        [
            codex_model("gpt-fake", &["low", "medium", "high", "ultra"], "medium"),
            codex_model("gpt-lite", &["low", "medium"], "low")
        ]
    );
    let skill = |name: &str, description: &str| CommandInfo {
        name: name.into(),
        description: description.into(),
        argument_hint: None,
        kind: CommandKind::Skill,
    };
    assert_eq!(
        commands,
        [skill("fix", "fix things"), skill("review", "look it over")]
    );
    assert_eq!(
        session_state(&opened.events),
        (
            codex_model("gpt-fake", &["low", "medium", "high", "ultra"], "medium"),
            "medium"
        ),
        "the thread runs on the listed model at its default effort"
    );
    let frames = fixture.received();
    let method = |name: &str| {
        frames
            .iter()
            .find(|frame| frame["method"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        method("skills/list")["params"],
        json!({"cwds": [method("thread/start")["params"]["cwd"]]})
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn model_and_effort_switches_go_out_with_the_next_turn_and_are_recorded() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("one", TURN));
    steps.extend(steered(TURN, "and then"));
    steps.push(turn_done(TURN, "completed"));
    steps.extend(turn_start("two", "turn-2"));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let model = |id: &str| json!({"kind": "set_model", "provider": "codex", "model": id});

    submit_op(&mut client, &thread, effort_op("off")).await;
    let refused = until_error(&mut client, "off").await;
    assert!(refused.contains("low, medium, high, ultra"), "{refused}");
    submit_op(&mut client, &thread, effort_op("xhigh")).await;
    until_error(&mut client, "xhigh").await;
    submit_op(&mut client, &thread, model("gpt-none")).await;
    until_error(&mut client, "gpt-none").await;
    submit_op(&mut client, &thread, effort_op("high")).await;
    until_effort(&mut client, "high").await;
    submit_op(&mut client, &thread, model("gpt-lite")).await;
    until_model(&mut client, "gpt-lite").await;

    submit(&mut client, &thread, "one", "follow_up").await;
    let shortcut = queue_head_shortcut(&mut client, &thread, "and then").await;
    submit_op(&mut client, &thread, model("gpt-fake")).await;
    until_model(&mut client, "gpt-fake").await;
    submit_op(&mut client, &thread, effort_op("medium")).await;
    until_effort(&mut client, "medium").await;
    submit_op(&mut client, &thread, shortcut).await;
    client.until(is_completed).await;
    submit(&mut client, &thread, "two", "follow_up").await;
    client.until(is_completed).await;

    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
    let sent: Vec<_> = turn_starts(&fixture)
        .iter()
        .map(|params| (params["model"].clone(), params["effort"].clone()))
        .collect();
    assert_eq!(
        sent,
        [
            (json!("gpt-lite"), json!("low")),
            (json!("gpt-fake"), json!("medium"))
        ]
    );
    let models: Vec<_> = entries(&opened.path, "model_change")
        .iter()
        .map(|entry| entry["model"].clone())
        .collect();
    assert_eq!(
        models,
        [
            json!({"provider": "codex", "model": "gpt-lite"}),
            json!({"provider": "codex", "model": "gpt-fake"})
        ]
    );
    let levels = recorded_efforts(&opened.path);
    assert_eq!(levels, [json!("high"), json!("medium")]);
}

#[tokio::test]
async fn an_unavailable_effort_uses_the_new_models_default_and_comes_back_later() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    for (text, turn) in [("one", TURN), ("two", "turn-2")] {
        steps.extend(turn_start(text, turn));
        steps.push(turn_done(turn, "completed"));
    }
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let model = |id: &str| json!({"kind": "set_model", "provider": "codex", "model": id});

    submit_op(&mut client, &thread, effort_op("high")).await;
    until_effort(&mut client, "high").await;
    submit_op(&mut client, &thread, model("gpt-lite")).await;
    assert_eq!(
        until_model(&mut client, "gpt-lite").await,
        "low",
        "gpt-lite declares low as its default"
    );
    submit(&mut client, &thread, "one", "follow_up").await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, model("gpt-fake")).await;
    assert_eq!(until_model(&mut client, "gpt-fake").await, "high");
    submit(&mut client, &thread, "two", "follow_up").await;
    client.until(is_completed).await;

    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
    let sent: Vec<_> = turn_starts(&fixture)
        .iter()
        .map(|params| (params["model"].clone(), params["effort"].clone()))
        .collect();
    assert_eq!(
        sent,
        [
            (json!("gpt-lite"), json!("low")),
            (json!("gpt-fake"), json!("high"))
        ]
    );
    let levels = recorded_efforts(&opened.path);
    assert_eq!(levels, [json!("high")], "the model default is not recorded");
}

#[tokio::test]
async fn a_permission_switch_goes_out_with_the_next_turn_even_when_made_during_one() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("one", TURN));
    steps.extend(steered(TURN, "go on"));
    steps.push(turn_done(TURN, "completed"));
    for (text, turn) in [("two", "turn-2"), ("three", "turn-3")] {
        steps.extend(turn_start(text, turn));
        steps.push(turn_done(turn, "completed"));
    }
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let switch =
        |mode: &str| json!({"kind": "run_command", "name": "permissions", "arguments": mode});
    let switched = |mode: &'static str| {
        move |kind: &EventKind| {
            matches!(kind, EventKind::Extension { name, data }
                if name == PERMISSION_MODE_EVENT && *data == mode)
        }
    };

    submit(&mut client, &thread, "one", "follow_up").await;
    until_turn_started(&mut client).await;
    submit_op(&mut client, &thread, switch("auto")).await;
    client.until(switched("auto")).await;
    submit(&mut client, &thread, "go on", "steer").await;
    client.until(is_completed).await;
    submit(&mut client, &thread, "two", "follow_up").await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, switch("yolo")).await;
    client.until(switched("yolo")).await;
    submit(&mut client, &thread, "three", "follow_up").await;
    client.until(is_completed).await;

    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
    let policies: Vec<_> = turn_starts(&fixture)
        .iter()
        .map(|params| {
            (
                params["approvalPolicy"].clone(),
                params["approvalsReviewer"].clone(),
                params["sandboxPolicy"].clone(),
            )
        })
        .collect();
    assert_eq!(
        policies,
        [
            (
                json!("untrusted"),
                json!("user"),
                json!({"type": "readOnly"})
            ),
            (
                json!("on-request"),
                json!("auto_review"),
                json!({"type": "workspaceWrite"})
            ),
            (
                json!("never"),
                json!("user"),
                json!({"type": "dangerFullAccess"})
            ),
        ]
    );
}

#[tokio::test]
async fn skill_mentions_reach_codex_as_dollar_names_and_a_skill_command_starts_a_turn() {
    let typed = "/fix the bug, then $review it; not /foo, src/fix or /fixer";
    let sent = "$fix the bug, then $review it; not /foo, src/fix or /fixer";
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start(sent, TURN));
    steps.extend(steered(TURN, "and $review"));
    steps.push(turn_done(TURN, "completed"));
    for (text, turn) in [("$fix the tests", "turn-2"), ("$review", "turn-3")] {
        steps.extend(turn_start(text, turn));
        steps.push(turn_done(turn, "completed"));
    }
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let command = |name: &str, arguments: &str| json!({"kind": "run_command", "name": name, "arguments": arguments});

    submit(&mut client, &thread, typed, "follow_up").await;
    until_turn_started(&mut client).await;
    submit(&mut client, &thread, "and /review", "steer").await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, command("nope", "")).await;
    until_error(&mut client, "nope").await;
    submit_op(
        &mut client,
        &thread,
        json!({"kind": "command_input", "name": "fix", "data": {}}),
    )
    .await;
    until_error(&mut client, "command input").await;
    submit_op(&mut client, &thread, command("fix", " the tests ")).await;
    client.until(is_completed).await;
    submit_op(&mut client, &thread, command("review", "")).await;
    client.until(is_completed).await;

    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn reopening_restores_the_recorded_model_on_resume_and_the_effort_on_the_next_turn() {
    let fixture = Fixture::new();
    fixture.script(handshake(("untrusted", "read-only")));
    let path = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        let thread = opened.thread_id.0.clone();
        submit_op(
            &mut client,
            &thread,
            json!({"kind": "set_model", "provider": "codex", "model": "gpt-lite"}),
        )
        .await;
        until_model(&mut client, "gpt-lite").await;
        submit_op(&mut client, &thread, effort_op("medium")).await;
        until_effort(&mut client, "medium").await;
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        opened.path
    };
    let mut response = thread_response();
    response["model"] = json!("gpt-lite");
    let mut steps = resume_handshake(json!({"threadId": THREAD, "model": "gpt-lite"}), response);
    steps.extend(turn_start("again", TURN));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    let (model, effort) = session_state(&reopened.events);
    assert_eq!(
        (model.id.as_str(), effort),
        ("gpt-lite", "medium"),
        "gpt-lite defaults to low; medium is the recorded effort"
    );
    submit(&mut client, &reopened.thread_id.0, "again", "follow_up").await;
    client.until(is_completed).await;
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
    let sent = &turn_starts(&fixture)[0];
    assert_eq!(
        (&sent["model"], &sent["effort"]),
        (&json!("gpt-lite"), &json!("medium"))
    );
}

#[tokio::test]
async fn one_turn_maps_text_reasoning_commands_file_changes_and_usage() {
    let fixture = Fixture::new();
    let ids = |turn: &str| json!({"threadId": THREAD, "turnId": turn});
    let with = |extra: Value| {
        let mut base = ids(TURN);
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        base
    };
    let usage = |last: Value, total: Value, turn: &str| {
        notify(
            "thread/tokenUsage/updated",
            json!({"threadId": THREAD, "turnId": turn, "tokenUsage": {
                "last": last, "total": total, "modelContextWindow": 258400}}),
        )
    };
    let counts = |input: u64, cached: u64, output: u64, reasoning: u64| {
        json!({"totalTokens": input + output, "inputTokens": input, "cachedInputTokens": cached,
            "cacheWriteInputTokens": 0, "outputTokens": output, "reasoningOutputTokens": reasoning})
    };
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    // A replay of an earlier turn's usage after the request, as a resume does.
    steps.push(usage(counts(500, 0, 5, 0), counts(500, 0, 5, 0), "turn-0"));
    steps.extend([
        notify(
            "item/started",
            with(json!({"item": {"type": "userMessage", "id": "u1",
            "content": [{"type": "text", "text": "go"}]}})),
        ),
        notify(
            "item/completed",
            with(json!({"item": {"type": "userMessage", "id": "u1",
            "content": [{"type": "text", "text": "go"}]}})),
        ),
        notify(
            "item/started",
            with(json!({"item": {"type": "reasoning", "id": "rs1",
            "summary": [], "content": []}})),
        ),
        notify(
            "item/reasoning/summaryPartAdded",
            with(json!({"itemId": "rs1", "summaryIndex": 0})),
        ),
        notify(
            "item/reasoning/summaryTextDelta",
            with(json!({"itemId": "rs1", "summaryIndex": 0,
            "delta": "Checking "})),
        ),
        notify(
            "item/reasoning/summaryTextDelta",
            with(json!({"itemId": "rs1", "summaryIndex": 0,
            "delta": "files"})),
        ),
        notify(
            "item/completed",
            with(json!({"item": {"type": "reasoning", "id": "rs1",
            "summary": ["Checking files"], "content": []}})),
        ),
    ]);
    steps.extend(agent_text("msg1", TURN, &["Let ", "me ", "run it."]));
    steps.extend([
        notify(
            "item/started",
            with(json!({"item": {"type": "commandExecution", "id": "exec1",
            "command": "/bin/bash -lc \"ls missing\"",
            "commandActions": [{"type": "unknown", "command": "ls missing"}],
            "cwd": "/x", "status": "inProgress"}})),
        ),
        notify(
            "item/commandExecution/outputDelta",
            with(json!({"itemId": "exec1",
            "delta": "ls: missing\n"})),
        ),
        notify(
            "item/completed",
            with(json!({"item": {"type": "commandExecution", "id": "exec1",
            "command": "/bin/bash -lc \"ls missing\"",
            "commandActions": [{"type": "unknown", "command": "ls missing"}],
            "cwd": "/x", "status": "failed", "aggregatedOutput": "ls: missing\n", "exitCode": 1,
            "durationMs": 120}})),
        ),
        notify(
            "item/started",
            with(json!({"item": {"type": "fileChange", "id": "fc1",
            "status": "inProgress", "changes": [
                {"path": "/x/new.txt", "kind": {"type": "add"}, "diff": "hello\n"},
                {"path": "/x/old.txt", "kind": {"type": "update", "move_path": null},
                 "diff": "@@ -1,3 +1,3 @@\n keep\n-before\n+after\n tail\n"},
                {"path": "/x/gone.txt", "kind": {"type": "delete"}, "diff": "bye\n"}]}})),
        ),
        notify(
            "item/completed",
            with(json!({"item": {"type": "fileChange", "id": "fc1",
            "status": "completed", "changes": [
                {"path": "/x/new.txt", "kind": {"type": "add"}, "diff": "hello\n"},
                {"path": "/x/old.txt", "kind": {"type": "update", "move_path": null},
                 "diff": "@@ -1,3 +1,3 @@\n keep\n-before\n+after\n tail\n"},
                {"path": "/x/gone.txt", "kind": {"type": "delete"}, "diff": "bye\n"}]}})),
        ),
        notify(
            "item/started",
            with(json!({"item": {"type": "mcpToolCall", "id": "mcp1",
            "server": "docs", "tool": "search", "arguments": {"q": "x"}, "status": "inProgress"}})),
        ),
        notify(
            "item/completed",
            with(json!({"item": {"type": "mcpToolCall", "id": "mcp1",
            "server": "docs", "tool": "search", "arguments": {"q": "x"}, "status": "completed",
            "result": {"content": [{"type": "text", "text": "found it"}]}}})),
        ),
        usage(counts(1000, 400, 50, 20), counts(1000, 400, 50, 20), TURN),
        usage(counts(1200, 1000, 30, 0), counts(2200, 1400, 80, 20), TURN),
        usage(counts(1200, 1000, 30, 0), counts(2200, 1400, 80, 20), TURN),
        turn_done(TURN, "completed"),
    ]);
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;

    let items = known(&events);
    let call = |id: &str| {
        items
            .iter()
            .find_map(|item| match item {
                KnownItem::ToolCall {
                    id: found,
                    name,
                    arguments,
                } if found.0 == id => Some((name.clone(), arguments.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no call {id}: {items:?}"))
    };
    let result = |call_id: &str| {
        items
            .iter()
            .find_map(|item| match item {
                KnownItem::ToolResult {
                    call_id: found,
                    output,
                    is_error,
                    ..
                } if found.0 == call_id => Some((output.clone(), *is_error)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no result for {call_id}: {items:?}"))
    };
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, KnownItem::UserMessage { .. }))
            .count(),
        1,
        "only the session's own user message: Codex's echo is skipped"
    );
    assert!(items.iter().any(|item| matches!(item,
        KnownItem::Thinking { text, .. } if text == "Checking files")));
    let text_events: Vec<_> = events
        .iter()
        .filter(|e| match &e.event.event {
            EventKind::ItemStarted { item, .. } => {
                matches!(item, Item::Known(KnownItem::AssistantMessage { .. }))
            }
            EventKind::ItemDelta { item_id, .. } => item_id.0 == "msg1",
            _ => false,
        })
        .collect();
    assert!(matches!(
        text_events[0].event.event,
        EventKind::ItemStarted { .. }
    ));
    let streamed: String = text_events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::ItemDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, "Let me run it.");
    assert!(
        text_events.len() <= 4,
        "deltas are merged: {}",
        text_events.len()
    );

    assert_eq!(
        call("exec1"),
        ("bash".into(), json!({"command": "ls missing"}))
    );
    let (output, is_error) = result("exec1");
    assert!(is_error);
    let text = output["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("ls: missing") && text.ends_with("Command exited with code 1"),
        "{text}"
    );

    assert_eq!(
        call("fc1"),
        (
            "write".into(),
            json!({"path": "/x/new.txt", "content": "hello\n"})
        )
    );
    assert_eq!(
        call("fc1:1"),
        (
            "edit".into(),
            json!({"path": "/x/old.txt", "edits": [{"oldText": "before\n", "newText": "after\n"}]})
        )
    );
    assert_eq!(call("fc1:2").0, "delete");
    assert!(!result("fc1").1 && !result("fc1:1").1);

    assert_eq!(
        call("mcp1"),
        ("mcp__docs__search".into(), json!({"q": "x"}))
    );
    let (output, is_error) = result("mcp1");
    assert!(!is_error && output["content"][0]["text"] == "found it");

    let usages: Vec<TokenUsage> = events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::TokenUsageUpdated { last, .. } => Some(*last),
            _ => None,
        })
        .collect();
    assert_eq!(
        usages.len(),
        2,
        "a repeat and a replay are not new requests: {usages:?}"
    );
    assert_eq!(
        (
            usages[0].input,
            usages[0].cache_read,
            usages[0].output,
            usages[0].reasoning
        ),
        (600, 400, 50, 20)
    );
    assert_eq!(
        (usages[1].input, usages[1].cache_read, usages[1].output),
        (200, 1000, 30)
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

// Sub-agent frames shaped like t3code's codex_transcript fixtures (Codex 0.156.1).

const CHILD: &str = "thr-child";
const CHILD_TURN: &str = "turn-c";
const SPAWN: &str = "call-spawn";

fn on(thread: &str, turn: &str, extra: Value) -> Value {
    let mut base = json!({"threadId": thread, "turnId": turn});
    base.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    base
}

fn v2_spawn() -> Vec<Value> {
    let item = json!({"type": "subAgentActivity", "id": SPAWN, "kind": "started",
        "agentThreadId": CHILD, "agentPath": "/root/fixture_writer"});
    vec![
        notify("item/started", on(THREAD, TURN, json!({"item": item}))),
        notify("item/completed", on(THREAD, TURN, json!({"item": item}))),
    ]
}

fn v2_finished() -> Vec<Value> {
    let item = json!({"type": "subAgentActivity", "id": "subagent-completed-turn-c",
        "kind": "completed", "agentThreadId": CHILD, "agentPath": "/root/fixture_writer"});
    vec![
        notify("item/started", on(THREAD, TURN, json!({"item": item}))),
        notify("item/completed", on(THREAD, TURN, json!({"item": item}))),
    ]
}

fn child_turn_started() -> Value {
    notify(
        "turn/started",
        json!({"threadId": CHILD, "turn": {"id": CHILD_TURN, "items": [], "status": "inProgress"}}),
    )
}

const CHILD_COMMAND: &str = "/bin/bash -lc \"touch sub.txt\"";

fn child_command(status: &str) -> Value {
    json!({"type": "commandExecution", "id": "exec-sub", "command": CHILD_COMMAND,
        "commandActions": [{"type": "unknown", "command": "touch sub.txt"}],
        "cwd": "/x", "status": status, "aggregatedOutput": if status == "completed" { json!("") } else { Value::Null },
        "exitCode": if status == "completed" { json!(0) } else { Value::Null }})
}

fn child_command_started() -> Value {
    notify(
        "item/started",
        on(
            CHILD,
            CHILD_TURN,
            json!({"item": child_command("inProgress")}),
        ),
    )
}

fn child_command_completed() -> Value {
    notify(
        "item/completed",
        on(
            CHILD,
            CHILD_TURN,
            json!({"item": child_command("completed")}),
        ),
    )
}

fn child_approval(id: u64) -> Value {
    emit(
        json!({"id": id, "method": "item/commandExecution/requestApproval", "params": {
        "kind": "command", "threadId": CHILD, "turnId": CHILD_TURN, "itemId": "exec-sub",
        "startedAtMs": 1, "command": CHILD_COMMAND,
        "commandActions": [{"type": "unknown", "command": "touch sub.txt"}], "cwd": "/x"}}),
    )
}

fn child_message(text: &str) -> Vec<Value> {
    let item = json!({"type": "agentMessage", "id": "msg-sub", "text": text});
    vec![
        notify(
            "item/started",
            on(
                CHILD,
                CHILD_TURN,
                json!({"item": {"type": "agentMessage", "id": "msg-sub", "text": ""}}),
            ),
        ),
        notify(
            "item/agentMessage/delta",
            on(
                CHILD,
                CHILD_TURN,
                json!({"itemId": "msg-sub", "delta": text}),
            ),
        ),
        notify(
            "item/completed",
            on(CHILD, CHILD_TURN, json!({"item": item})),
        ),
    ]
}

fn child_turn_done(text: &str) -> Value {
    notify(
        "turn/completed",
        json!({"threadId": CHILD, "turn": {"id": CHILD_TURN, "status": "completed",
            "items": [{"type": "agentMessage", "id": "msg-sub", "text": text}]}}),
    )
}

fn turn_with_open_child(text: &str) -> Vec<Value> {
    let mut steps = turn_start(text, TURN);
    steps.extend(v2_spawn());
    steps.push(child_turn_started());
    steps.extend(v2_finished());
    steps.push(turn_done(TURN, "completed"));
    steps
}

#[tokio::test]
async fn rewind_interrupts_a_child_turn_still_open_after_the_parent_reports_completion() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_with_open_child("go"));
    let interrupt = expect(json!({"method":"turn/interrupt", "params":{
        "threadId":CHILD, "turnId":CHILD_TURN
    }}));
    steps.push(interrupt.clone());
    steps.push(emit(
        json!({"id":"$id", "error":{"code":-32603, "message":"interrupt failed"}}),
    ));
    steps.push(interrupt);
    steps.push(notify(
        "turn/completed",
        json!({
            "threadId":CHILD, "turn":{"id":CHILD_TURN, "status":"interrupted", "items":[]}
        }),
    ));
    steps.push(answer(json!({})));
    steps.push(expect_revert(TURN));
    steps.push(answer(thread_response()));
    steps.extend(successful_turn("after rewind"));
    fixture.script(steps);

    let mut client = fixture.client();
    let session = open(&mut client, &fixture, None).await;
    let item = complete_turn(&mut client, &session.thread_id.0, "go").await;
    let params = rewind_params(&session, &item);
    let before = std::fs::read(&session.path).unwrap();
    let error = client
        .call("session/rewind", params.clone())
        .await
        .unwrap_err();
    assert_eq!(error["message"], "codex turn/interrupt: interrupt failed");
    assert_eq!(std::fs::read(&session.path).unwrap(), before);
    let result = client.call("session/rewind", params).await;
    assert_script_followed(&fixture);
    result.unwrap();
    submit(
        &mut client,
        &session.thread_id.0,
        "after rewind",
        "follow_up",
    )
    .await;
    let events = client.until(is_completed).await;
    assert!(history_entries(&session, "runtime.derived_turn").is_empty());
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(history_entries(&session, "runtime.handoff").is_empty());
}

fn custom_items(events: &[tiechui_protocol::Event]) -> (Vec<SubagentItem>, Vec<SubagentStatus>) {
    let mut children = vec![];
    let mut statuses = vec![];
    for event in events {
        if let EventKind::ItemCompleted { item, .. } = &event.event {
            if let Some(child) = SubagentItem::from_item(item) {
                children.push(child);
            }
            if let Some(status) = SubagentStatus::from_item(item) {
                statuses.push(status);
            }
        }
    }
    (children, statuses)
}

fn structure(events: &[tiechui_protocol::Event]) -> Vec<(String, String, Vec<String>)> {
    let describe = |item: &Item| match item {
        Item::Known(known) => serde_json::to_value(known).unwrap()["id"].to_string(),
        Item::Custom { kind, payload } => format!("{kind}:{}", payload["id"]),
    };
    let mut turns: Vec<(String, String, Vec<String>)> = vec![];
    for event in events {
        match &event.event {
            EventKind::ThreadStarted { thread, .. } => {
                turns = thread
                    .turns
                    .iter()
                    .map(|t| {
                        (
                            t.id.0.clone(),
                            format!("{:?}", t.status),
                            t.items.iter().map(describe).collect(),
                        )
                    })
                    .collect();
            }
            EventKind::TurnStarted { turn } => {
                turns.push((turn.id.0.clone(), "InProgress".into(), vec![]));
            }
            EventKind::ItemCompleted { turn_id, item } => {
                let turn = turns
                    .iter_mut()
                    .find(|t| t.0 == turn_id.0)
                    .expect("item outside a turn");
                let described = describe(item);
                match turn.2.iter().position(|d| *d == described) {
                    Some(index) => turn.2[index] = described,
                    None => turn.2.push(described),
                }
            }
            EventKind::TurnCompleted { turn } => {
                let slot = turns
                    .iter_mut()
                    .find(|t| t.0 == turn.id.0)
                    .expect("unknown turn");
                slot.1 = format!("{:?}", turn.status);
                slot.2 = turn.items.iter().map(describe).collect();
            }
            _ => {}
        }
    }
    turns
}

#[tokio::test]
async fn a_subagent_that_finishes_first_folds_under_its_spawn_and_the_parent_turn_runs_on() {
    let fixture = Fixture::new();
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("go", TURN));
    steps.extend(v2_spawn());
    steps.extend([
        child_turn_started(),
        child_command_started(),
        child_command_completed(),
    ]);
    steps.extend(child_message("Written."));
    steps.push(child_turn_done("Written."));
    steps.extend(v2_finished());
    steps.push(json!({"sleep_ms": 300}));
    steps.extend(agent_text("msg-root", TURN, &["Written."]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let live: Vec<_> = events.iter().map(|e| e.event.clone()).collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| is_completed(&e.event.event))
            .count(),
        1,
        "only the root thread's turn/completed ends a turn"
    );
    assert_eq!(
        runtime_e2e::recorded_native_turns(&opened.path),
        [json!({"thread": THREAD, "id": TURN})]
    );
    let (children, statuses) = custom_items(&live);
    assert!(
        children
            .iter()
            .all(|c| c.parent_call_id.0 == SPAWN && c.agent_id == CHILD),
        "{children:?}"
    );
    let ids: Vec<_> = children.iter().map(|c| c.id.0.as_str()).collect();
    assert_eq!(
        ids,
        [
            "thr-child:exec-sub",
            "thr-child:exec-sub:result",
            "thr-child:msg-sub"
        ],
        "completed items only, call before result"
    );
    let states: Vec<_> = statuses.iter().map(|s| s.state).collect();
    assert_eq!(states, [SubagentState::Running, SubagentState::Completed]);
    assert_eq!(statuses[0].name.as_deref(), Some("fixture_writer"));
    assert_eq!(statuses[1].message.as_deref(), Some("Written."));
    let root = known(&events);
    assert!(root.iter().any(|item| matches!(item,
        KnownItem::ToolCall { id, name, .. } if id.0 == SPAWN && name == "spawn_agent")));
    assert!(root.iter().any(|item| matches!(item,
        KnownItem::AssistantMessage { text, .. } if text == "Written.")));
    let turns = structure(&live);
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(
        turns[0]
            .2
            .iter()
            .filter(|d| d.contains("subagent-status"))
            .count(),
        1,
        "{turns:?}"
    );
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

fn late_subagent_script(fixture: &Fixture) {
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend(v2_spawn());
    steps.push(child_turn_started());
    steps.extend(agent_text("msg-root", TURN, &["spawned"]));
    steps.push(turn_done(TURN, "completed"));
    steps.push(json!({"sleep_ms": 200}));
    steps.push(child_command_started());
    steps.push(child_approval(9));
    steps.push(expect(json!({"id": 9, "result": {"decision": "accept"}})));
    steps.push(child_command_completed());
    steps.extend(child_message("Written."));
    steps.push(child_turn_done("Written."));
    steps.extend(v2_finished());
    fixture.script(steps);
}

#[tokio::test]
async fn output_and_an_approval_of_a_subagent_after_the_root_turn_open_one_derived_turn() {
    let fixture = Fixture::new();
    late_subagent_script(&fixture);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let mut live = opened.events.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let first = client.until(is_completed).await;
    let root_turn = match &first.last().unwrap().event.event {
        EventKind::TurnCompleted { turn } => turn.id.clone(),
        _ => unreachable!(),
    };
    live.extend(first.iter().map(|e| e.event.clone()));
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    live.extend(seen.iter().map(|e| e.event.clone()));
    let EventKind::ApprovalRequested {
        turn_id: Some(approval_turn),
        approval_id,
        request:
            ApprovalRequest::Permission {
                actor,
                call_id,
                values,
                ..
            },
    } = seen.last().unwrap().event.event.clone()
    else {
        panic!("not a permission approval");
    };
    assert_eq!(actor.as_deref(), Some(CHILD));
    assert_eq!(call_id, "thr-child:exec-sub");
    assert_eq!(values, ["touch sub.txt"]);
    let (children, _) = custom_items(&live);
    assert!(
        children.iter().any(|c| matches!(&c.item,
            KnownItem::ToolCall { id, arguments, .. }
                if id.0 == call_id && arguments["command"] == "touch sub.txt")),
        "the approval's call_id is the id of the child ToolCall with the same command: {children:?}"
    );
    let derived_start = live
        .iter()
        .find_map(|e| match &e.event {
            EventKind::TurnStarted { turn }
                if turn.id != root_turn && turn.id.0 == approval_turn.0 =>
            {
                Some(turn.clone())
            }
            _ => None,
        })
        .expect("a derived turn opened");
    assert_ne!(derived_start.id, root_turn);
    let waiting = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted { item, .. }
                    if SubagentStatus::from_item(item)
                        .is_some_and(|s| s.state == SubagentState::Waiting)
            )
        })
        .await;
    live.extend(waiting.iter().map(|e| e.event.clone()));
    let mid = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(structure(&mid.events), structure(&live));
    assert_eq!(structure(&live)[1].1, "InProgress");

    client
        .ok(
            "session/submit",
            approval_response(&thread, &approval_id.0, json!({"kind": "allow_once"})),
        )
        .await;
    let done = client.until(is_completed).await;
    live.extend(done.iter().map(|e| e.event.clone()));
    assert_eq!(completed_status(&done), TurnStatus::Completed);
    assert_eq!(
        responses(&fixture, 9).len(),
        1,
        "one answer, on the child's request id"
    );

    let turns = structure(&live);
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(turns[1].1, "Completed");
    let after = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(structure(&after.events), turns, "snapshot vs live");
    let EventKind::ThreadStarted {
        thread: started, ..
    } = &after.events[0].event
    else {
        panic!()
    };
    let marker = DerivedTurnMarker::from_item(&started.turns[1].items[0]).expect("marker");
    assert_eq!(marker.derived_from, root_turn);
    assert_eq!(marker.reason, DerivedReason::Subagent);
    let (_, statuses) = custom_items(&live);
    let last = statuses.last().unwrap();
    assert_eq!(last.state, SubagentState::Completed);
    assert!(
        statuses.iter().any(|s| s.state == SubagentState::Waiting),
        "the agent waits while its approval is open: {statuses:?}"
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );

    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    fixture.script(resumed());
    let mut again = fixture.client();
    let reopened = snapshot(again.ok("session/open", json!({"path": opened.path})).await);
    let keep = |turns: Vec<(String, String, Vec<String>)>| -> Vec<(String, String, Vec<String>)> {
        turns
            .into_iter()
            .map(|(id, status, items)| {
                let items = items
                    .into_iter()
                    .map(|item| {
                        if item.starts_with("runtime.") || item == "\"call-spawn\"" {
                            item
                        } else {
                            "known".into()
                        }
                    })
                    .collect();
                (id, status, items)
            })
            .collect()
    };
    assert_eq!(
        keep(structure(&reopened.events)),
        keep(turns),
        "reopened vs live"
    );
}

#[tokio::test]
async fn a_followup_turn_started_right_after_turn_completed_is_not_cut_short_by_a_subagent() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend(v2_spawn());
    steps.push(child_turn_started());
    steps.push(turn_done(TURN, "completed"));
    steps.extend(turn_start("again", "turn-2"));
    steps.extend(child_message("late"));
    steps.push(child_turn_done("late"));
    steps.push(json!({"sleep_ms": 300}));
    steps.extend(agent_text("msg-2", "turn-2", &["second"]));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    submit(&mut client, &opened.thread_id.0, "again", "follow_up").await;
    let first = client.until(is_completed).await;
    assert_eq!(completed_status(&first), TurnStatus::Completed);
    let second = client.until(is_completed).await;
    assert_eq!(completed_status(&second), TurnStatus::Completed);
    assert!(
        known(&second).iter().any(|item| matches!(item,
        KnownItem::AssistantMessage { text, .. } if text == "second")),
        "the second turn ran to its own end"
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn collab_tool_calls_spawn_and_wait_map_to_tool_calls_and_agent_states() {
    let fixture = Fixture::new();
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("go", TURN));
    let spawn = |status: &str, receivers: Value, states: Value| {
        json!({"type": "collabAgentToolCall", "id": "exec-spawn", "tool": "spawnAgent",
            "status": status, "senderThreadId": THREAD, "receiverThreadIds": receivers,
            "prompt": "Read package.json", "model": "gpt-x", "reasoningEffort": "medium",
            "agentsStates": states})
    };
    steps.push(notify(
        "item/started",
        on(
            THREAD,
            TURN,
            json!({"item": spawn("inProgress", json!([]), json!({}))}),
        ),
    ));
    steps.push(notify(
        "item/completed",
        on(
            THREAD,
            TURN,
            json!({"item": spawn("completed", json!([CHILD]),
            json!({CHILD: {"status": "pendingInit", "message": null}}))}),
        ),
    ));
    steps.push(child_turn_started());
    steps.extend(child_message("summary"));
    steps.push(child_turn_done("summary"));
    let wait = |status: &str, states: Value| {
        json!({"type": "collabAgentToolCall", "id": "exec-wait", "tool": "wait",
            "status": status, "senderThreadId": THREAD, "receiverThreadIds": [CHILD],
            "prompt": null, "model": null, "reasoningEffort": null, "agentsStates": states})
    };
    steps.push(notify(
        "item/started",
        on(THREAD, TURN, json!({"item": wait("inProgress", json!({}))})),
    ));
    steps.push(notify(
        "item/completed",
        on(
            THREAD,
            TURN,
            json!({"item": wait("completed",
            json!({CHILD: {"status": "completed", "message": "summary"}}))}),
        ),
    ));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let live: Vec<_> = events.iter().map(|e| e.event.clone()).collect();
    let calls: Vec<_> = known(&events)
        .into_iter()
        .filter_map(|item| match item {
            KnownItem::ToolCall { id, name, .. } => Some((id.0, name)),
            _ => None,
        })
        .collect();
    assert!(
        calls.contains(&("exec-spawn".into(), "spawn_agent".into())),
        "{calls:?}"
    );
    assert!(
        calls.contains(&("exec-wait".into(), "wait".into())),
        "{calls:?}"
    );
    let (children, statuses) = custom_items(&live);
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].parent_call_id.0, "exec-spawn");
    assert_eq!(
        statuses.iter().map(|s| s.state).collect::<Vec<_>>(),
        [SubagentState::Running, SubagentState::Completed]
    );
    assert_eq!(structure(&live).len(), 1);
}

#[tokio::test]
async fn a_subagent_spawned_by_a_subagent_folds_under_the_nested_spawn_call() {
    let fixture = Fixture::new();
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("go", TURN));
    steps.extend(v2_spawn());
    steps.push(child_turn_started());
    let nested = json!({"type": "subAgentActivity", "id": "call-nested", "kind": "started",
        "agentThreadId": "thr-grand", "agentPath": "/root/fixture_writer/grand"});
    steps.push(notify(
        "item/started",
        on(CHILD, CHILD_TURN, json!({"item": nested})),
    ));
    steps.push(notify(
        "turn/started",
        json!({"threadId": "thr-grand", "turn": {"id": "turn-g", "items": [], "status": "inProgress"}}),
    ));
    steps.push(notify(
        "item/completed",
        on(
            "thr-grand",
            "turn-g",
            json!({"item": {"type": "agentMessage", "id": "msg-g", "text": "hi"}}),
        ),
    ));
    steps.push(notify(
        "turn/completed",
        json!({"threadId": "thr-grand", "turn": {"id": "turn-g", "status": "completed", "items": []}}),
    ));
    steps.push(child_turn_done("done"));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let live: Vec<_> = events.iter().map(|e| e.event.clone()).collect();
    let (children, statuses) = custom_items(&live);
    let nested_call = children
        .iter()
        .find(|c| c.id.0 == "thr-child:call-nested")
        .expect("the nested spawn is a child tool call");
    assert_eq!(nested_call.parent_call_id.0, SPAWN);
    let grand = children
        .iter()
        .find(|c| c.id.0 == "thr-grand:msg-g")
        .expect("the nested agent's text");
    assert_eq!(grand.parent_call_id.0, "thr-child:call-nested");
    assert_eq!(grand.agent_id, "thr-grand");
    assert!(
        statuses
            .iter()
            .any(|s| s.agent_id == "thr-grand" && s.parent_call_id.0 == "thr-child:call-nested")
    );
}

#[tokio::test]
async fn v3_subagent_send_message_and_timing_fields_produce_summary_and_wall_time() {
    let fixture = Fixture::new();
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("go", TURN));
    steps.push(notify(
        "mcpServer/startupStatus/updated",
        json!({"name": "legacy-mcp", "status": "ready"}),
    ));
    steps.push(notify(
        "mcpServer/startupStatus/updated",
        json!({
            "threadId": THREAD,
            "name": "v3-mcp",
            "environmentId": "local",
            "status": "ready",
            "durationMs": 215,
            "error": null,
            "failureReason": null
        }),
    ));
    steps.extend(v2_spawn());
    steps.push(child_turn_started());
    steps.push(notify(
        "item/started",
        on(
            CHILD,
            CHILD_TURN,
            json!({
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-v3",
                    "command": CHILD_COMMAND,
                    "commandActions": [{"type": "unknown", "command": "touch sub.txt"}],
                    "cwd": "/x",
                    "status": "inProgress",
                    "aggregatedOutput": null,
                    "exitCode": null,
                    "durationMs": null,
                    "startedAtMs": 1_700_000_000_000_i64,
                    "completedAtMs": null
                }
            }),
        ),
    ));
    steps.push(notify(
        "item/completed",
        on(
            CHILD,
            CHILD_TURN,
            json!({
                "completedAtMs": 1_700_000_001_250_i64,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-v3",
                    "command": CHILD_COMMAND,
                    "commandActions": [{"type": "unknown", "command": "touch sub.txt"}],
                    "cwd": "/x",
                    "status": "completed",
                    "aggregatedOutput": "ok\n",
                    "exitCode": 0,
                    "durationMs": null,
                    "startedAtMs": null,
                    "completedAtMs": 1_700_000_001_250_i64
                }
            }),
        ),
    ));
    steps.push(notify(
        "item/completed",
        on(
            CHILD,
            CHILD_TURN,
            json!({
                "completedAtMs": 1_700_000_001_400_i64,
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "call-send-v3",
                    "tool": "sendMessage",
                    "status": "completed",
                    "senderThreadId": CHILD,
                    "receiverThreadIds": [THREAD],
                    "prompt": "V3 worker finished: 4 tests passed.",
                    "model": null,
                    "reasoningEffort": null,
                    "agentsStates": {},
                    "startedAtMs": 1_700_000_001_300_i64,
                    "completedAtMs": 1_700_000_001_400_i64
                }
            }),
        ),
    ));
    steps.push(notify(
        "turn/completed",
        json!({"threadId": CHILD, "turn": {"id": CHILD_TURN, "status": "completed", "items": []}}),
    ));
    steps.extend(v2_finished());

    let child2 = "thr-child-2";
    let spawn2 = json!({
        "type": "subAgentActivity",
        "id": "call-spawn-2",
        "kind": "started",
        "agentThreadId": child2,
        "agentPath": "/root/state_worker"
    });
    steps.push(notify(
        "item/completed",
        on(THREAD, TURN, json!({"item": spawn2})),
    ));
    steps.push(notify(
        "turn/started",
        json!({"threadId": child2, "turn": {"id": "turn-c2", "items": [], "status": "inProgress"}}),
    ));
    steps.push(notify(
        "turn/completed",
        json!({"threadId": child2, "turn": {"id": "turn-c2", "status": "completed", "items": []}}),
    ));
    steps.push(notify(
        "item/completed",
        on(
            THREAD,
            TURN,
            json!({
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "call-wait-2",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": THREAD,
                    "receiverThreadIds": [child2],
                    "prompt": null,
                    "model": null,
                    "reasoningEffort": null,
                    "agentsStates": {
                        child2: {"status": "completed", "message": "Fallback from agentsStates"}
                    }
                }
            }),
        ),
    ));
    steps.extend(agent_text("msg-root", TURN, &["All workers reported."]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let live: Vec<_> = events.iter().map(|e| e.event.clone()).collect();
    let (children, statuses) = custom_items(&live);

    let cmd_result = children
        .iter()
        .find_map(|child| match &child.item {
            KnownItem::ToolResult { id, output, .. } if id.0 == "thr-child:exec-v3:result" => {
                Some(output)
            }
            _ => None,
        })
        .expect("subagent command result");
    assert_eq!(cmd_result["structured_content"]["wall_time_seconds"], 1.3);

    let child1_final = statuses
        .iter()
        .rev()
        .find(|status| status.agent_id == CHILD)
        .expect("child 1 status");
    assert_eq!(child1_final.state, SubagentState::Completed);
    assert_eq!(
        child1_final.message.as_deref(),
        Some("V3 worker finished: 4 tests passed.")
    );

    let child2_final = statuses
        .iter()
        .rev()
        .find(|status| status.agent_id == child2)
        .expect("child 2 status");
    assert_eq!(child2_final.state, SubagentState::Completed);
    assert_eq!(
        child2_final.message.as_deref(),
        Some("Fallback from agentsStates")
    );
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn a_turn_that_edits_files_can_be_undone_from_its_start_of_turn_snapshot() {
    let fixture = Fixture::new();
    init_git_repo_with_file(&fixture.cwd, "src/hello.ts", "original\n");
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("edit", TURN));
    steps.push(json!({"write": {"path": "src/hello.ts", "content": "changed by codex\n"}}));
    steps.push(json!({"write": {"path": "new.txt", "content": "new\n"}}));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "edit", "follow_up").await;
    let events = client.until(is_completed).await;
    let item = user_message_item_id(&events);
    end_snapshot_is_ready(&mut client, &thread, &item).await;
    assert_eq!(
        std::fs::read_to_string(fixture.cwd.join("src/hello.ts")).unwrap(),
        "changed by codex\n"
    );

    let rewind = client
        .ok(
            "turn/rewind_check",
            json!({"thread_id": thread, "item_id": item}),
        )
        .await;
    assert_eq!(rewind["mode"], "snapshot", "{rewind}");
    assert_eq!(rewind["files"], json!([]));
    assert!(
        rewind["snapshot_ref"]
            .as_str()
            .unwrap()
            .starts_with("refs/tiechui/checkpoints/"),
        "{rewind}"
    );
    let check = client
        .ok("turn/check", json!({"thread_id": thread, "item_id": item}))
        .await;
    assert_eq!(
        check,
        json!({"safe": ["new.txt", "src/hello.ts"], "unsafe": [], "ignored": []})
    );
    let undone = client
        .ok("turn/undo", json!({"thread_id": thread, "item_id": item}))
        .await;
    assert_eq!(
        undone,
        json!({"changes": [
            {"path": "new.txt", "before": null, "after": "new\n"},
            {"path": "src/hello.ts", "before": "original\n", "after": "changed by codex\n"}],
            "reverted": true})
    );
    assert_eq!(undone["reverted"], true, "{undone}");
    assert_eq!(
        std::fs::read_to_string(fixture.cwd.join("src/hello.ts")).unwrap(),
        "original\n"
    );
    assert!(!fixture.cwd.join("new.txt").exists());
    assert_eq!(
        git(&fixture.cwd, &["status", "--porcelain"]),
        "",
        "no stray changes"
    );
}

#[tokio::test]
async fn a_failed_snapshot_is_recorded_as_missing_and_the_turn_still_runs() {
    let fixture = Fixture::new(); // not a git repository
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("go", TURN));
    steps.extend(agent_text("msg-1", TURN, &["ok"]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    let item = events
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { id, .. }),
                ..
            } => Some(id.0.clone()),
            _ => None,
        })
        .unwrap();
    let error = client
        .call("turn/undo", json!({"thread_id": thread, "item_id": item}))
        .await
        .unwrap_err();
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("snapshot"), "{message}");
}

fn repo_with_three_files(fixture: &Fixture) {
    git(&fixture.cwd, &["init", "-q"]);
    for name in ["a", "b", "c"] {
        std::fs::write(
            fixture.cwd.join(format!("{name}.txt")),
            format!("{name}0\n"),
        )
        .unwrap();
    }
    git(&fixture.cwd, &["add", "."]);
    git(&fixture.cwd, &["commit", "-q", "-m", "init"]);
}

fn write_step(path: &str, content: &str) -> Value {
    json!({"write": {"path": path, "content": content}})
}

fn read_file(fixture: &Fixture, name: &str) -> String {
    std::fs::read_to_string(fixture.cwd.join(name)).unwrap()
}

fn script_turns(fixture: &Fixture, turns: &[&[(&str, &str)]]) {
    let mut steps = handshake(("never", "danger-full-access"));
    for (index, writes) in turns.iter().enumerate() {
        let id = format!("turn-{}", index + 1);
        steps.extend(turn_start(&format!("turn {}", index + 1), &id));
        steps.extend(
            writes
                .iter()
                .map(|(path, content)| write_step(path, content)),
        );
        steps.push(turn_done(&id, "completed"));
    }
    fixture.script(steps);
}

async fn run_turn(client: &mut Client, thread: &str, text: &str) -> String {
    submit(client, thread, text, "follow_up").await;
    let events = client.until(is_completed).await;
    let item = events
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { id, .. }),
                ..
            } => Some(id.0.clone()),
            _ => None,
        })
        .unwrap();
    end_snapshot_is_ready(client, thread, &item).await;
    item
}

async fn end_snapshot_is_ready(client: &mut Client, thread: &str, item: &str) {
    if let Err(error) = client.call("turn/check", at(thread, item)).await {
        panic!("turn/check right after TurnCompleted: {error}");
    }
}

fn at(thread: &str, item: &str) -> Value {
    json!({"thread_id": thread, "item_id": item})
}

#[tokio::test]
async fn a_turns_changes_are_its_own_and_undoing_it_leaves_later_turns_alone() {
    let fixture = Fixture::new();
    repo_with_three_files(&fixture);
    script_turns(
        &fixture,
        &[
            &[("a.txt", "a1\n")],
            &[("b.txt", "b2\n"), ("new.txt", "n\n")],
        ],
    );
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    let first = run_turn(&mut client, &thread, "turn 1").await;
    let second = run_turn(&mut client, &thread, "turn 2").await;

    let changes = client.ok("turn/changes", at(&thread, &first)).await;
    assert_eq!(
        changes,
        json!({"changes": [{"path": "a.txt", "before": "a0\n", "after": "a1\n"}],
            "reverted": false})
    );
    let later = client.ok("turn/changes", at(&thread, &second)).await;
    assert_eq!(
        later,
        json!({"changes": [
            {"path": "b.txt", "before": "b0\n", "after": "b2\n"},
            {"path": "new.txt", "before": null, "after": "n\n"}],
            "reverted": false})
    );
    let check = client.ok("turn/check", at(&thread, &first)).await;
    assert_eq!(
        check,
        json!({"safe": ["a.txt"], "unsafe": [], "ignored": []})
    );

    let undone = client.ok("turn/undo", at(&thread, &first)).await;
    assert_eq!(undone["reverted"], true, "{undone}");
    assert_eq!(read_file(&fixture, "a.txt"), "a0\n");
    assert_eq!(read_file(&fixture, "b.txt"), "b2\n", "turn 2 is untouched");
    assert_eq!(read_file(&fixture, "new.txt"), "n\n");
}

#[tokio::test]
async fn undo_is_refused_for_a_file_edited_after_the_turn_and_names_it() {
    let fixture = Fixture::new();
    repo_with_three_files(&fixture);
    script_turns(&fixture, &[&[("a.txt", "a1\n"), ("b.txt", "b1\n")]]);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    let item = run_turn(&mut client, &thread, "turn 1").await;
    std::fs::write(fixture.cwd.join("a.txt"), "edited by hand\n").unwrap();

    let check = client.ok("turn/check", at(&thread, &item)).await;
    assert_eq!(
        check,
        json!({"safe": ["b.txt"], "unsafe": ["a.txt"], "ignored": []})
    );
    let error = client
        .call("turn/undo", at(&thread, &item))
        .await
        .unwrap_err();
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("changed since the turn") && message.contains("a.txt"),
        "{message}"
    );
    assert_eq!(read_file(&fixture, "a.txt"), "edited by hand\n");
    assert_eq!(read_file(&fixture, "b.txt"), "b1\n", "nothing is restored");
}

#[tokio::test]
async fn undo_never_touches_a_file_the_turn_did_not_change() {
    let fixture = Fixture::new();
    repo_with_three_files(&fixture);
    script_turns(&fixture, &[&[("a.txt", "a1\n")]]);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    let item = run_turn(&mut client, &thread, "turn 1").await;
    std::fs::write(fixture.cwd.join("c.txt"), "c edited later\n").unwrap();
    std::fs::write(fixture.cwd.join("stray.txt"), "stray\n").unwrap();

    let check = client.ok("turn/check", at(&thread, &item)).await;
    assert_eq!(check["unsafe"], json!([]), "{check}");
    client.ok("turn/undo", at(&thread, &item)).await;
    assert_eq!(read_file(&fixture, "a.txt"), "a0\n");
    assert_eq!(read_file(&fixture, "c.txt"), "c edited later\n");
    assert_eq!(read_file(&fixture, "stray.txt"), "stray\n");
}

#[cfg(unix)]
#[tokio::test]
async fn undo_restores_a_removed_executable_with_its_mode_and_a_removed_symlink_as_a_link() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    git(&fixture.cwd, &["init", "-q"]);
    let script = fixture.cwd.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("run.sh", fixture.cwd.join("link")).unwrap();
    git(&fixture.cwd, &["add", "."]);
    git(&fixture.cwd, &["commit", "-q", "-m", "init"]);
    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("turn 1", "turn-1"));
    steps.extend([json!({"remove": "run.sh"}), json!({"remove": "link"})]);
    steps.push(turn_done("turn-1", "completed"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    let item = run_turn(&mut client, &thread, "turn 1").await;

    client.ok("turn/undo", at(&thread, &item)).await;
    let mode = std::fs::metadata(&script).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    let target = std::fs::read_link(fixture.cwd.join("link")).unwrap();
    assert_eq!(target, std::path::Path::new("run.sh"));
    let check = client.ok("turn/check", at(&thread, &item)).await;
    assert_eq!(check["unsafe"], json!([]), "{check}");
    client.ok("turn/undo", at(&thread, &item)).await;
    assert!(!script.exists());
    assert!(std::fs::symlink_metadata(fixture.cwd.join("link")).is_err());
}

#[tokio::test]
async fn undo_twice_reapplies_the_turn_and_the_reverted_state_survives_reopening() {
    let fixture = Fixture::new();
    repo_with_three_files(&fixture);
    script_turns(&fixture, &[&[("a.txt", "a1\n")]]);
    let (path, thread, item) = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, Some("yolo")).await;
        let thread = opened.thread_id.0.clone();
        let item = run_turn(&mut client, &thread, "turn 1").await;
        let undone = client.ok("turn/undo", at(&thread, &item)).await;
        assert_eq!(undone["reverted"], true, "{undone}");
        assert_eq!(read_file(&fixture, "a.txt"), "a0\n");
        let check = client.ok("turn/check", at(&thread, &item)).await;
        assert_eq!(
            check,
            json!({"safe": ["a.txt"], "unsafe": [], "ignored": []})
        );
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        (opened.path, thread, item)
    };
    fixture.script(resumed());
    let mut client = fixture.client();
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(reopened.thread_id.0, thread);
    let changes = client.ok("turn/changes", at(&thread, &item)).await;
    assert_eq!(changes["reverted"], true, "{changes}");
    let again = client.ok("turn/undo", at(&thread, &item)).await;
    assert_eq!(again["reverted"], false, "{again}");
    assert_eq!(read_file(&fixture, "a.txt"), "a1\n");
    client.ok("turn/undo", at(&thread, &item)).await;
    std::fs::write(fixture.cwd.join("a.txt"), "mine\n").unwrap();
    let error = client
        .call("turn/undo", at(&thread, &item))
        .await
        .unwrap_err();
    assert!(error["message"].as_str().unwrap().contains("a.txt"));
    assert_eq!(read_file(&fixture, "a.txt"), "mine\n");
}

#[tokio::test]
async fn permission_mode_persists_on_reopen_and_legacy_reports_default_rules() {
    let fixture = Fixture::new();
    fixture.script(handshake(("untrusted", "read-only")));
    let legacy_path = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, None).await;
        assert_eq!(permission_mode_of(&opened).as_deref(), Some("rules"));
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        opened.path
    };
    let legacy_store = tiechui_session::SessionStore::open_read_only(
        Path::new(&legacy_path),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(tiechui_session::stored_permission_mode(&legacy_store), None);

    fixture.script(resume_handshake(
        json!({
            "threadId": THREAD,
            "approvalPolicy": "untrusted",
            "sandbox": "read-only"
        }),
        thread_response(),
    ));
    {
        let mut client = fixture.client();
        let reopened = snapshot(
            client
                .ok("session/open", json!({"path": legacy_path}))
                .await,
        );
        assert_eq!(permission_mode_of(&reopened).as_deref(), Some("rules"));
        submit_op(
            &mut client,
            &reopened.thread_id.0,
            json!({"kind": "run_command", "name": "permissions", "arguments": "auto"}),
        )
        .await;
        client
            .until(|kind| {
                matches!(kind, EventKind::Extension { name, data }
                    if name == PERMISSION_MODE_EVENT && *data == "auto")
            })
            .await;
        client
            .ok("session/close", json!({"thread_id": reopened.thread_id}))
            .await;
    }

    fixture.script(resume_handshake(
        json!({
            "threadId": THREAD,
            "approvalPolicy": "on-request",
            "approvalsReviewer": "auto_review",
            "sandbox": "workspace-write"
        }),
        thread_response(),
    ));
    {
        let mut client = fixture.client();
        let reopened_auto = snapshot(
            client
                .ok("session/open", json!({"path": legacy_path}))
                .await,
        );
        assert_eq!(permission_mode_of(&reopened_auto).as_deref(), Some("auto"));
        client
            .ok(
                "session/close",
                json!({"thread_id": reopened_auto.thread_id}),
            )
            .await;
    }

    fixture.script(handshake(("never", "danger-full-access")));
    let yolo_path = {
        let mut client = fixture.client();
        let opened = open(&mut client, &fixture, Some("yolo")).await;
        assert_eq!(permission_mode_of(&opened).as_deref(), Some("yolo"));
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        opened.path
    };
    fixture.script(resume_handshake(
        json!({
            "threadId": THREAD,
            "approvalPolicy": "never",
            "sandbox": "danger-full-access"
        }),
        thread_response(),
    ));
    let mut client = fixture.client();
    let reopened_yolo = snapshot(client.ok("session/open", json!({"path": yolo_path})).await);
    assert_eq!(permission_mode_of(&reopened_yolo).as_deref(), Some("yolo"));
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn hung_turn_start_does_not_block_approval_or_interrupt() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend([
        expect(json!({"method": "turn/start", "params": {
            "threadId": THREAD, "input": [{"type": "text", "text": "go"}]}})),
        notify(
            "turn/started",
            json!({"threadId": THREAD, "turn": {"id": TURN, "items": [], "status": "inProgress"}}),
        ),
        command_approval(7),
        expect(json!({"id": 7, "result": {"decision": "accept"}})),
        expect(json!({"method": "turn/interrupt", "params": {
            "threadId": THREAD, "turnId": TURN}})),
        turn_done(TURN, "interrupted"),
    ]);
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let began = std::time::Instant::now();
    submit(&mut client, &thread, "go", "follow_up").await;
    let started = client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn } = &started.last().unwrap().event.event else {
        unreachable!()
    };
    let turn_id = turn.id.clone();

    let (approval, _) = wait_for_approval(&mut client).await;
    client
        .ok(
            "session/submit",
            approval_response(&thread, &approval, json!({"kind": "allow_once"})),
        )
        .await;
    client
        .until(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
        .await;
    client
        .ok("session/submit", interrupt(&thread, &turn_id))
        .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "approval and interrupt waited on hung turn/start: {:?}",
        began.elapsed()
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.event.event, EventKind::Error { .. })),
        "{events:?}"
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn hung_turn_start_delivers_interrupt_as_soon_as_turn_started_arrives() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend([
        expect(json!({"method": "turn/start", "params": {
            "threadId": THREAD, "input": [{"type": "text", "text": "go"}]}})),
        json!({"sleep_ms": 250}),
        notify(
            "turn/started",
            json!({"threadId": THREAD, "turn": {"id": TURN, "items": [], "status": "inProgress"}}),
        ),
        expect(json!({"method": "turn/interrupt", "params": {
            "threadId": THREAD, "turnId": TURN}})),
        turn_done(TURN, "interrupted"),
    ]);
    fixture.script(steps);

    let began = std::time::Instant::now();
    let (mut client, thread, turn) = running_turn(&fixture).await;
    client.ok("session/submit", interrupt(&thread, &turn)).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "interrupt waited on hung turn/start: {:?}",
        began.elapsed()
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.event.event, EventKind::Error { .. })),
        "{events:?}"
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn hung_turn_steer_does_not_block_approval_and_rejected_steer_runs_as_follow_up() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("first", TURN));
    steps.extend([
        json!({
            "expect": {"method": "turn/steer", "params": {
                "threadId": THREAD, "expectedTurnId": TURN,
                "input": [{"type": "text", "text": "also this"}]}},
            "save_id": "steer"
        }),
        command_approval(7),
        expect(json!({"id": 7, "result": {"decision": "accept"}})),
        emit(
            json!({"id": "$steer", "error": {"code": -32600, "message": "turn is not steerable"}}),
        ),
        turn_done(TURN, "completed"),
    ]);
    steps.extend(turn_start("also this", "turn-2"));
    steps.extend(agent_text("msg-2", "turn-2", &["queued ran"]));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    let began = std::time::Instant::now();
    submit(&mut client, &thread, "first", "follow_up").await;
    until_turn_started(&mut client).await;
    submit(&mut client, &thread, "also this", "steer").await;

    let (approval, _) = wait_for_approval(&mut client).await;
    client
        .ok(
            "session/submit",
            approval_response(&thread, &approval, json!({"kind": "allow_once"})),
        )
        .await;
    let first = client.until(is_completed).await;
    assert_eq!(completed_status(&first), TurnStatus::Completed);
    let second = client.until(is_completed).await;
    assert_eq!(completed_status(&second), TurnStatus::Completed);
    assert!(
        known(&second).iter().any(|item| matches!(
            item,
            KnownItem::AssistantMessage { text, .. } if text == "queued ran"
        )),
        "rejected async steer did not run as follow-up: {:?}",
        known(&second)
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "approval waited on hung turn/steer: {:?}",
        began.elapsed()
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn a_rejected_explicit_steer_does_not_auto_retry_the_batch_on_turn_end() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    let input = json!([{"type":"text","text":"A"},{"type":"text","text":"B"}]);
    steps.extend(turn_start("start", TURN));
    steps.extend([
        expect(json!({"method":"turn/steer","params":{"expectedTurnId":TURN,"input":input}})),
        emit(json!({"id":"$id","error":{"code":-32600,"message":"cannot take this batch"}})),
        turn_done(TURN, "completed"),
        expect(json!({"method":"turn/start","params":{"input":input}})),
        answer(json!({"turn":{"id":"retry","items":[],"status":"inProgress"}})),
        turn_done("retry", "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "start", "follow_up").await;
    until_turn_started(&mut client).await;
    let pause = |paused| json!({"kind":"set_queue_paused","paused":paused});
    submit_op(&mut client, thread, pause(true)).await;
    for text in ["A", "B"] {
        submit(&mut client, thread, text, "follow_up").await;
    }
    let queued = runtime_e2e::follow_ups(&mut client, 2).await;
    let send = json!({"kind":"send_all_queued","message_id":queued[0].message_id});
    submit_op(&mut client, thread, pause(false)).await;
    submit_op(&mut client, thread, send.clone()).await;
    let ended = client.until(is_completed).await;
    assert!(
        runtime_e2e::errors(&ended)
            .iter()
            .any(|e| e.contains("cannot take this batch")),
        "explicit rejection must tell the caller why this batch needs a retry"
    );
    let view = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let failed = view
        .events
        .iter()
        .find_map(|e| match &e.event {
            EventKind::QueueUpdated {
                paused: false,
                follow_up,
                steering,
                ..
            } if steering.is_empty() => Some(json!(follow_up)),
            _ => None,
        })
        .unwrap();
    let mut expected = json!(queued);
    for input in expected.as_array_mut().unwrap() {
        input["failure"] = json!("codex turn/steer: cannot take this batch");
    }
    assert_eq!(
        failed, expected,
        "the retry reason must survive reconnect for each original ID"
    );
    submit_op(&mut client, thread, send).await;
    let retry = client.until(is_completed).await;
    assert_eq!(completed_status(&retry), TurnStatus::Completed);
    let receipts: Vec<_> = known(&retry)
        .into_iter()
        .filter_map(|item| match item {
            KnownItem::UserMessage { message_id, .. } => message_id,
            _ => None,
        })
        .collect();
    assert_eq!(
        receipts,
        [queued[0].message_id.clone(), queued[1].message_id.clone()]
    );
    assert_eq!(turn_starts(&fixture).len(), 2);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn timed_out_batch_waits_for_the_late_steer_receipt_before_reconciling() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("start", TURN));
    steps.extend([
        json!({"expect":{"method":"turn/steer","params":{"expectedTurnId":TURN,
            "input":[{"type":"text","text":"A"},{"type":"text","text":"B"}]}},"save_id":"batch"}),
        command_approval(7),
        expect(json!({"id":7,"result":{"decision":"accept"}})),
        turn_done(TURN, "completed"),
    ]);
    steps.extend(turn_start("C", "next"));
    steps.extend([
        emit(json!({"id":"$batch","result":{"turnId":TURN}})),
        turn_done("next", "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client_with(&[("CHUI_CODEX_REQUEST_TIMEOUT_MS", "500")]);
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
    for text in ["A", "B"] {
        submit(&mut client, thread, text, "follow_up").await;
    }
    let queued = runtime_e2e::follow_ups(&mut client, 2).await;
    let send = json!({"thread_id":thread,"op":{"kind":"send_all_queued","message_id":queued[0].message_id}});
    client.ok("session/submit", send.clone()).await;
    let (approval, _) = wait_for_approval(&mut client).await;
    until_error(&mut client, "timed out").await;
    let pending = current_snapshot(&mut client, thread).await;
    assert!(pending.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { steering, follow_up, paused:true, .. }
            if follow_up.is_empty() && steering.len() == 2 && steering.iter().zip(&queued).all(|(actual, original)|
                actual.message_id == original.message_id && actual.state == tiechui_protocol::QueuedInputState::Sending))),
        "a missing receipt cannot make a dispatched batch retryable");
    assert_eq!(
        client
            .call("session/submit", send.clone())
            .await
            .unwrap_err()["data"]["kind"],
        "in_flight"
    );
    submit_op(
        &mut client,
        thread,
        json!({"kind":"retract","message_ids":[queued[1].message_id]}),
    )
    .await;
    let retracted = client
        .until(|e| matches!(e, EventKind::InputRetracted { .. }))
        .await;
    assert!(
        matches!(&retracted.last().unwrap().event.event, EventKind::InputRetracted { inputs } if inputs.is_empty())
    );
    client
        .ok(
            "session/submit",
            approval_response(thread, &approval, json!({"kind":"allow_once"})),
        )
        .await;
    let done = client.until(is_completed).await;
    assert_eq!(completed_status(&done), TurnStatus::Completed);
    submit(&mut client, thread, "C", "follow_up").await;
    let next = runtime_e2e::follow_ups(&mut client, 1).await;
    let send_next =
        json!({"thread_id":thread,"op":{"kind":"send_all_queued","message_id":next[0].message_id}});
    client
        .call("session/submit", send_next)
        .await
        .expect("unconfirmed steering messages cannot occupy the follow-up head");
    let done = client.until(is_completed).await;
    assert_eq!(completed_status(&done), TurnStatus::Completed);
    let view = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let EventKind::ThreadStarted {
        thread: history, ..
    } = &view.events[0].event
    else {
        unreachable!()
    };
    let [original, later] = history.turns.as_slice() else {
        panic!("unexpected turns: {:?}", history.turns)
    };
    assert!(matches!(later.items.as_slice(),
        [Item::Known(KnownItem::UserMessage {message_id:Some(id),..})] if id == &next[0].message_id));
    let ids: Vec<_> = original
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage {
                message_id: Some(id),
                ..
            }) => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(&ids[1..], [&queued[0].message_id, &queued[1].message_id]);
    assert_eq!(
        client.call("session/submit", send).await.unwrap_err()["data"]["kind"],
        "message_not_found"
    );
    assert_eq!(turn_starts(&fixture).len(), 2);
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|f| f["method"] == "turn/steer")
            .count(),
        1
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_steer_accepted_after_codex_confirms_interrupt_stays_in_the_original_turn() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("start", TURN));
    steps.extend([
        json!({"expect":{"method":"turn/steer","params":{"expectedTurnId":TURN}},"save_id":"steer"}),
        command_approval(7),
        expect(json!({"method":"turn/interrupt","params":{"turnId":TURN}})),
        turn_done(TURN, "interrupted"),
        notify("turn/started", json!({"threadId":THREAD,
            "turn":{"id":"autonomous","items":[],"status":"inProgress"}})),
        emit(json!({"id":"$steer","result":{"turnId":TURN}})),
        turn_done("autonomous", "completed"),
    ]);
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "start", "follow_up").await;
    let turn = until_turn_started(&mut client).await;
    submit(&mut client, thread, "B", "follow_up").await;
    let queued = runtime_e2e::follow_ups(&mut client, 1).await;
    let id = &queued[0].message_id;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"send_queued_now","message_id":id}),
    )
    .await;
    wait_for_approval(&mut client).await;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"retract","message_ids":[id]}),
    )
    .await;
    let retracted = client
        .until(|e| matches!(e, EventKind::InputRetracted { .. }))
        .await;
    assert!(
        matches!(&retracted.last().unwrap().event.event,
        EventKind::InputRetracted { inputs } if inputs.is_empty()),
        "a dispatched steer cannot be returned to the composer"
    );
    client.ok("session/submit", interrupt(thread, &turn)).await;
    let ended = client.until(is_completed).await;
    assert_eq!(completed_status(&ended), TurnStatus::Interrupted);
    let late = client
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { steering, follow_up, .. }
        if steering.is_empty() && follow_up.is_empty())
        })
        .await;
    assert!(late.iter().any(|e| matches!(&e.event.event,
        EventKind::ItemCompleted { turn_id, item:Item::Known(KnownItem::UserMessage { message_id: Some(mid), .. }) }
        if turn_id == &turn && mid == id)), "missing late receipt: {late:?}");
    client.until(is_completed).await;
    let live = current_snapshot(&mut client, thread).await;
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    fixture.script(resumed());
    let replay = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    for view in [&live, &replay] {
        let EventKind::ThreadStarted { thread, .. } = &view.events[0].event else {
            unreachable!()
        };
        let [original, autonomous] = thread.turns.as_slice() else {
            panic!("unexpected turns: {:?}", thread.turns)
        };
        assert!(
            !autonomous
                .items
                .iter()
                .any(|item| matches!(item, Item::Known(KnownItem::UserMessage { .. }))),
            "late input joined the new turn"
        );
        assert_eq!(original.id, turn);
        assert_eq!(original.status, TurnStatus::Interrupted);
        assert_eq!(
            original
                .items
                .iter()
                .filter(|item| matches!(item,
            Item::Known(KnownItem::UserMessage {message_id:Some(mid), ..}) if mid == id))
                .count(),
            1
        );
    }
    assert_eq!(turn_starts(&fixture).len(), 1);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn hung_turn_steer_does_not_block_interrupt() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("go", TURN));
    steps.extend([
        notify(
            "item/started",
            json!({"threadId": THREAD, "turnId": TURN, "item": {
                "type": "agentMessage", "id": "msg-hung", "text": ""}}),
        ),
        notify(
            "item/agentMessage/delta",
            json!({"threadId": THREAD, "turnId": TURN, "itemId": "msg-hung", "delta": "hi"}),
        ),
        expect(json!({"method": "turn/steer", "params": {
            "threadId": THREAD, "expectedTurnId": TURN,
            "input": [{"type": "text", "text": "steer while hung"}]}})),
        expect(json!({"method": "turn/interrupt", "params": {
            "threadId": THREAD, "turnId": TURN}})),
        turn_done(TURN, "interrupted"),
    ]);
    fixture.script(steps);

    let began = std::time::Instant::now();
    let (mut client, thread, turn) = running_turn(&fixture).await;
    client
        .until(|kind| matches!(kind, EventKind::ItemStarted { item: Item::Known(KnownItem::AssistantMessage { id, .. }), .. } if id.0 == "msg-hung"))
        .await;
    submit(&mut client, &thread, "steer while hung", "steer").await;
    client.ok("session/submit", interrupt(&thread, &turn)).await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Interrupted);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "interrupt waited on hung turn/steer: {:?}",
        began.elapsed()
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn delayed_end_snapshot_does_not_block_turn_completed_while_changes_and_next_turn_wait() {
    let fixture = Fixture::new();
    git(&fixture.cwd, &["init", "-q"]);
    std::fs::create_dir_all(fixture.cwd.join("src")).unwrap();
    std::fs::write(fixture.cwd.join("src/hello.ts"), "original\n").unwrap();
    git(&fixture.cwd, &["add", "."]);
    git(&fixture.cwd, &["commit", "-q", "-m", "init"]);

    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("turn 1", "turn-1"));
    steps.push(write_step("src/hello.ts", "turn1\n"));
    steps.extend(agent_text("msg-1", "turn-1", &["turn 1 ok"]));
    steps.push(turn_done("turn-1", "completed"));
    steps.extend(turn_start("turn 2", "turn-2"));
    steps.push(write_step("src/hello.ts", "turn2\n"));
    steps.extend(agent_text("msg-2", "turn-2", &["turn 2 ok"]));
    steps.push(turn_done("turn-2", "completed"));
    fixture.script(steps);

    let mut client = fixture.client_with(&[("CHUI_EXTERNAL_END_SNAPSHOT_DELAY_MS", "500")]);
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();

    submit(&mut client, &thread, "turn 1", "follow_up").await;
    let before_done = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::AssistantMessage { .. }),
                    ..
                }
            )
        })
        .await;
    let msg_done_at = std::time::Instant::now();
    let item1 = before_done
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { id, .. }),
                ..
            } => Some(id.0.clone()),
            _ => None,
        })
        .unwrap();

    client.until(is_completed).await;
    let completed_latency = msg_done_at.elapsed();
    assert!(
        completed_latency < Duration::from_millis(50),
        "TurnCompleted blocked on delayed end snapshot: {completed_latency:?}"
    );

    let after_completed = std::time::Instant::now();
    let changes_id = client.send("turn/changes", at(&thread, &item1)).await;
    let submit_id = client
        .send(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "turn 2"}]
                }
            }),
        )
        .await;

    let mut changes_reply: Option<(Value, Duration)> = None;
    let mut submit_ack = false;
    let mut turn2_started_at: Option<Duration> = None;
    let mut item2: Option<String> = None;
    let mut turn2_completed = false;

    while changes_reply.is_none() || !submit_ack || !turn2_completed {
        let message = client.read().await;
        if message["id"] == changes_id {
            assert!(
                message.get("error").is_none(),
                "turn/changes failed while awaiting delayed end snapshot: {message}"
            );
            changes_reply = Some((message["result"].clone(), after_completed.elapsed()));
            continue;
        }
        if message["id"] == submit_id {
            assert!(message.get("error").is_none(), "submit failed: {message}");
            submit_ack = true;
            continue;
        }
        if message["method"] == "session/event" {
            let ev: SessionEvent = serde_json::from_value(message["params"].clone()).unwrap();
            match ev.event.event {
                EventKind::TurnStarted { .. } if turn2_started_at.is_none() => {
                    turn2_started_at = Some(after_completed.elapsed());
                }
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::UserMessage { id, .. }),
                    ..
                } => {
                    item2 = Some(id.0);
                }
                EventKind::TurnCompleted { .. } => {
                    turn2_completed = true;
                }
                _ => {}
            }
        }
    }

    let (changes1, changes1_elapsed) = changes_reply.unwrap();
    assert!(
        changes1_elapsed >= Duration::from_millis(400),
        "turn/changes returned before end snapshot delay elapsed: {changes1_elapsed:?}"
    );
    assert_eq!(
        changes1,
        json!({
            "changes": [{
                "path": "src/hello.ts",
                "before": "original\n",
                "after": "turn1\n"
            }],
            "reverted": false
        })
    );
    let turn2_started_elapsed = turn2_started_at.expect("missing TurnStarted for turn 2");
    assert!(
        turn2_started_elapsed >= Duration::from_millis(400),
        "turn 2 started before turn 1 end snapshot completed: {turn2_started_elapsed:?}"
    );

    let item2 = item2.expect("missing user item for turn 2");
    let changes2 = client.ok("turn/changes", at(&thread, &item2)).await;
    assert_eq!(
        changes2,
        json!({
            "changes": [{
                "path": "src/hello.ts",
                "before": "turn1\n",
                "after": "turn2\n"
            }],
            "reverted": false
        })
    );
    let check2 = client.ok("turn/check", at(&thread, &item2)).await;
    assert_eq!(
        check2,
        json!({"safe": ["src/hello.ts"], "unsafe": [], "ignored": []})
    );
    client.ok("turn/undo", at(&thread, &item2)).await;
    assert_eq!(read_file(&fixture, "src/hello.ts"), "turn1\n");
    client.ok("turn/undo", at(&thread, &item1)).await;
    assert_eq!(read_file(&fixture, "src/hello.ts"), "original\n");
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn external_turn_undo_preserves_exact_lf_bytes_under_autocrlf_true_and_gitattributes() {
    let fixture = Fixture::new();
    git(&fixture.cwd, &["init", "-q"]);
    git(&fixture.cwd, &["config", "core.autocrlf", "true"]);
    std::fs::create_dir_all(fixture.cwd.join("src")).unwrap();
    let orig_ts = b"export const a = 1;\nexport const b = 2;\n";
    let orig_crlf = b"key=one\nval=two\n";
    let edited_ts = b"export const a = 10;\nexport const b = 20;\n";
    let edited_crlf = b"key=ten\nval=twenty\n";
    std::fs::write(
        fixture.cwd.join(".gitattributes"),
        b"* text=auto\n*.crlf text eol=crlf\n",
    )
    .unwrap();
    std::fs::write(fixture.cwd.join("src/hello.ts"), orig_ts).unwrap();
    std::fs::write(fixture.cwd.join("config.crlf"), orig_crlf).unwrap();
    git(
        &fixture.cwd,
        &["-c", "core.autocrlf=false", "-c", "core.eol=lf", "add", "."],
    );
    git(&fixture.cwd, &["commit", "-q", "-m", "init lf"]);
    std::fs::write(fixture.cwd.join("src/hello.ts"), orig_ts).unwrap();
    std::fs::write(fixture.cwd.join("config.crlf"), orig_crlf).unwrap();

    let mut steps = handshake(("never", "danger-full-access"));
    steps.extend(turn_start("edit lf files", TURN));
    steps.push(write_step(
        "src/hello.ts",
        std::str::from_utf8(edited_ts).unwrap(),
    ));
    steps.push(write_step(
        "config.crlf",
        std::str::from_utf8(edited_crlf).unwrap(),
    ));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, Some("yolo")).await;
    let thread = opened.thread_id.0.clone();
    let item = run_turn(&mut client, &thread, "edit lf files").await;

    let check = client.ok("turn/check", at(&thread, &item)).await;
    assert_eq!(
        check,
        json!({"safe": ["config.crlf", "src/hello.ts"], "unsafe": [], "ignored": []})
    );

    let undone = client.ok("turn/undo", at(&thread, &item)).await;
    assert_eq!(undone["reverted"], true, "{undone}");
    assert_eq!(
        std::fs::read(fixture.cwd.join("src/hello.ts")).unwrap(),
        orig_ts
    );
    assert_eq!(
        std::fs::read(fixture.cwd.join("config.crlf")).unwrap(),
        orig_crlf
    );

    let redone = client.ok("turn/undo", at(&thread, &item)).await;
    assert_eq!(redone["reverted"], false, "{redone}");
    assert_eq!(
        std::fs::read(fixture.cwd.join("src/hello.ts")).unwrap(),
        edited_ts
    );
    assert_eq!(
        std::fs::read(fixture.cwd.join("config.crlf")).unwrap(),
        edited_crlf
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn fake_codex_wildcard_expect_matches_any_value_and_still_rejects_mismatches() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend([
        expect(json!({
            "id": "*",
            "method": "turn/start",
            "params": {
                "threadId": "*",
                "input": [{"type": "text", "text": "*"}]
            }
        })),
        answer(json!({"turn": {"id": TURN, "items": [], "status": "inProgress"}})),
        notify(
            "turn/started",
            json!({"threadId": THREAD, "turn": {"id": TURN, "items": [], "status": "inProgress"}}),
        ),
    ]);
    steps.extend(agent_text("msg-wild", TURN, &["matched wildcard"]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    submit(
        &mut client,
        &opened.thread_id.0,
        "arbitrary prompt",
        "follow_up",
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert_script_followed(&fixture);

    // Also verify a mismatched sibling field alongside `"*"` still fails with exit code 3.
    let bad = Fixture::new();
    bad.script(vec![expect(
        json!({"id": "*", "method": "expected/method"}),
    )]);
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_fake-codex"))
        .arg("app-server")
        .env(FAKE_CODEX_SCRIPT, bad.path("script.ndjson"))
        .env(FAKE_CODEX_LOG, bad.path("fake.log"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        writeln!(
            child.stdin.as_mut().unwrap(),
            "{}",
            json!({"id": 99, "method": "wrong/method"})
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(!bad.mismatches().is_empty());
}

#[tokio::test]
async fn retracting_steer_while_turn_start_is_pending_cancels_dispatch_before_codex_sees_it() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend([
        expect(json!({"method": "turn/start", "params": {
            "threadId": THREAD, "input": [{"type": "text", "text": "first"}]}})),
        json!({"sleep_ms": 250}),
        answer(json!({"turn": {"id": TURN, "items": [], "status": "inProgress"}})),
        notify(
            "turn/started",
            json!({"threadId": THREAD, "turn": {"id": TURN, "items": [], "status": "inProgress"}}),
        ),
    ]);
    steps.extend(agent_text("msg-1", TURN, &["only first"]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();

    submit(&mut client, &thread, "first", "follow_up").await;
    until_turn_started(&mut client).await;

    let steer_res = client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "steer",
                    "content": [{"kind": "text", "text": "never send me"}]
                }
            }),
        )
        .await;
    let steer_sub = steer_res["submission_id"].as_str().unwrap().to_owned();
    let queued = client
        .until(|kind| {
            matches!(kind, EventKind::QueueUpdated { steering, .. }
        if steering.iter().any(|input| input.submission_id.0 == steer_sub))
        })
        .await;
    let EventKind::QueueUpdated { steering, .. } = &queued.last().unwrap().event.event else {
        unreachable!()
    };
    let input = steering
        .iter()
        .find(|input| input.submission_id.0 == steer_sub)
        .unwrap();
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "retract",
                    "message_ids": [input.message_id]
                }
            }),
        )
        .await;

    let done = client.until(is_completed).await;
    assert_eq!(completed_status(&done), TurnStatus::Completed);
    assert!(
        !fixture
            .received()
            .iter()
            .any(|frame| frame["method"] == "turn/steer"),
        "cancelled pending steer must never be sent to codex: {:?}",
        fixture.received()
    );
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn expired_interrupt_and_hung_turn_start_isolate_codex_group_and_resume_cleanly() {
    let fixture = Fixture::new();
    let (pid0, child0) = (fixture.path("codex0.pid"), fixture.path("child0.pid"));
    let (pid1, child1) = (fixture.path("codex1.pid"), fixture.path("child1.pid"));

    let mut launch0 = vec![json!({"self_pid": pid0}), json!({"grandchild": child0})];
    launch0.extend(handshake(("untrusted", "read-only")));
    launch0.extend(turn_start("hang interrupt", TURN));
    launch0.extend([
        expect(
            json!({"method":"turn/steer","params":{"expectedTurnId":TURN,
            "input":[{"type":"text","text":"in flight"}]}}),
        ),
        command_approval(7),
        expect(json!({"method": "turn/interrupt", "params": {
            "threadId": THREAD, "turnId": TURN}})),
        json!({"hang": true}),
    ]);
    fixture.script_for_launch(0, launch0);

    let respawn_handshake = || {
        vec![
            expect(json!({"method": "initialize"})),
            answer(json!({"userAgent": "fake/0.171.0 (test)"})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": "thread/resume", "params": {"threadId": THREAD}})),
            answer(thread_response()),
            expect(json!({"method":"thread/goal/get","params":{"threadId":THREAD}})),
            answer(json!({"goal":null})),
        ]
    };

    let mut launch1 = vec![json!({"self_pid": pid1}), json!({"grandchild": child1})];
    launch1.extend(respawn_handshake());
    launch1.extend([
        expect(json!({"method": "turn/start", "params": {
            "threadId": THREAD, "input": [{"type": "text", "text": "hang start"}]}})),
        json!({"hang": true}),
    ]);
    fixture.script_for_launch(1, launch1);

    let mut launch2 = respawn_handshake();
    launch2.extend(turn_start("recovered", "turn-3"));
    launch2.extend(agent_text("msg-3", "turn-3", &["fresh codex ok"]));
    launch2.push(turn_done("turn-3", "completed"));
    fixture.script_for_launch(2, launch2);
    fixture.script(vec![]);

    let mut client = fixture.client_with(&[
        ("CHUI_EXTERNAL_INTERRUPT_WINDOW_MS", "300"),
        ("CHUI_CODEX_REQUEST_TIMEOUT_MS", "450"),
    ]);
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();

    submit(&mut client, &thread, "hang interrupt", "follow_up").await;
    let turn1_events = client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn: t1 } = &turn1_events.last().unwrap().event.event else {
        unreachable!()
    };
    let (p0, g0) = (pid_in(&pid0), pid_in(&child0));
    assert!(alive(p0) && alive(g0));

    submit(&mut client, &thread, "in flight", "follow_up").await;
    let queued = runtime_e2e::follow_ups(&mut client, 1).await;
    let send = json!({"thread_id":thread,"op":{"kind":"send_queued_now","message_id":queued[0].message_id}});
    client.ok("session/submit", send.clone()).await;
    wait_for_approval(&mut client).await;
    client
        .ok("session/submit", interrupt(&thread, &t1.id))
        .await;
    let interrupted = client.until(is_completed).await;
    assert_eq!(completed_status(&interrupted), TurnStatus::Interrupted);
    assert!(gone(p0).await, "hung codex 0 reaped after interrupt expiry");
    assert!(gone(g0).await, "hung codex 0 grandchild reaped");
    assert_eq!(
        client.call("session/submit", send).await.unwrap_err()["data"]["kind"],
        "in_flight"
    );

    submit(&mut client, &thread, "hang start", "follow_up").await;
    let failed = client.until(is_completed).await;
    assert_eq!(completed_status(&failed), TurnStatus::Failed);
    let (p1, g1) = (pid_in(&pid1), pid_in(&child1));
    assert!(
        gone(p1).await,
        "hung codex 1 reaped after turn/start timeout"
    );
    assert!(gone(g1).await, "hung codex 1 grandchild reaped");

    submit(&mut client, &thread, "recovered", "follow_up").await;
    let recovered = client.until(is_completed).await;
    assert_eq!(completed_status(&recovered), TurnStatus::Completed);
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|frame| frame["method"] == "turn/steer")
            .count(),
        1
    );
    assert!(
        known(&recovered).iter().any(|item| matches!(
            item,
            KnownItem::AssistantMessage { text, .. } if text == "fresh codex ok"
        )),
        "expected clean turn after respawn: {:?}",
        known(&recovered)
    );
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

#[tokio::test]
async fn codex_open_snapshot_and_session_list_carry_codex_runtime_and_capabilities() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(successful_turn("hello"));
    fixture.script(steps);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    let expected = RuntimeCapabilities {
        branch: true,
        fork: true,
        rewind: true,
        retry: true,
        model: true,
        runtime_options: true,
        commands: true,
        permissions: true,
        handoff: true,
        ..RuntimeCapabilities::minimal()
    };
    assert_eq!(opened.runtime.as_deref(), Some("codex"));
    assert_eq!(opened.capabilities, Some(expected));

    complete_turn(&mut client, &opened.thread_id.0, "hello").await;

    let sessions: Vec<SessionSummary> = serde_json::from_value(
        client
            .ok("session/list", json!({ "cwd": fixture.cwd }))
            .await,
    )
    .unwrap();
    let row = sessions
        .iter()
        .find(|s| s.thread_id == opened.thread_id)
        .expect("codex session in session/list");
    assert_eq!(row.runtime.as_deref(), Some("codex"));
    assert_eq!(row.capabilities, Some(expected));
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn codex_session_does_not_emit_resources_updated() {
    let fixture = Fixture::new();
    let mut steps = handshake(("untrusted", "read-only"));
    steps.extend(turn_start("hello", TURN));
    steps.extend(agent_text("msg-1", TURN, &["world"]));
    steps.push(turn_done(TURN, "completed"));
    fixture.script(steps);

    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    assert!(
        !opened
            .events
            .iter()
            .any(|e| matches!(e.event, EventKind::ResourcesUpdated { .. })),
        "codex session/open must not include ResourcesUpdated: {:?}",
        opened.events
    );

    submit(&mut client, &opened.thread_id.0, "hello", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event.event, EventKind::ResourcesUpdated { .. })),
        "codex turn must not emit ResourcesUpdated: {events:?}"
    );

    let snap = current_snapshot(&mut client, &opened.thread_id.0).await;
    assert!(
        !snap
            .events
            .iter()
            .any(|e| matches!(e.event, EventKind::ResourcesUpdated { .. })),
        "codex snapshot must not include ResourcesUpdated: {:?}",
        snap.events
    );
    assert_script_followed(&fixture);
}
