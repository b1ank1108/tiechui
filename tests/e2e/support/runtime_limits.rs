#![allow(dead_code, clippy::unwrap_used)]

#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_protocol::app::{SessionEvent, Snapshot};
use tiechui_protocol::{
    CompactionReason, EventKind, InputContent, Item, KnownItem, QueuePauseReason, QueuedInput,
    RuntimeLimitWindow, RuntimeLimits, Turn, TurnFailure, TurnFailureKind, TurnStatus,
};

use crate::client::Client;
use crate::runtime_e2e::{
    RuntimeFixture, is_completed, next_approval, open, snapshot, submit, submit_op,
};

pub const TEST_PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[derive(Debug, PartialEq, Eq)]
pub struct RetryInfo {
    pub attempt: u32,
    pub max_retries: Option<u32>,
    pub delay_ms: Option<u64>,
    pub message: String,
    pub failure: Option<TurnFailure>,
}

pub fn retries_in(events: &[SessionEvent]) -> Vec<RetryInfo> {
    events
        .iter()
        .filter_map(|ev| match &ev.event.event {
            EventKind::RequestRetry {
                attempt,
                max_retries,
                delay_ms,
                message,
                failure,
                ..
            } => Some(RetryInfo {
                attempt: *attempt,
                max_retries: *max_retries,
                delay_ms: *delay_ms,
                message: message.clone(),
                failure: failure.clone(),
            }),
            _ => None,
        })
        .collect()
}

pub fn completed_turn(events: &[SessionEvent]) -> &Turn {
    events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event.event {
            EventKind::TurnCompleted { turn } => Some(turn),
            _ => None,
        })
        .expect("TurnCompleted event")
}

pub fn simple_failure(kind: TurnFailureKind) -> TurnFailure {
    TurnFailure {
        kind,
        window_minutes: None,
        resets_at: None,
        login_command: None,
    }
}

pub fn login_failure(command: &str) -> TurnFailure {
    TurnFailure {
        login_command: Some(command.into()),
        ..simple_failure(TurnFailureKind::LoginRequired)
    }
}

pub async fn run_single_turn(fixture: &RuntimeFixture) -> (Client, Snapshot, Vec<SessionEvent>) {
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    (client, opened, events)
}

pub async fn assert_reopened_failure(
    client: &mut Client,
    opened: &Snapshot,
    name: &str,
    expected: &Option<TurnFailure>,
) {
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
        panic!("missing ThreadStarted for {name}");
    };
    assert_eq!(thread.turns.len(), 1, "{name}");
    assert_eq!(thread.turns[0].status, TurnStatus::Failed, "{name}");
    assert_eq!(&thread.turns[0].failure, expected, "reopened {name}");
}

pub async fn run_compaction_turn(
    fixture: &RuntimeFixture,
    prompt: &str,
    interrupt_after_start: bool,
) -> (Client, Vec<SessionEvent>) {
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, prompt, "follow_up").await;
    let events = if interrupt_after_start {
        let mut all = client
            .until(|e| matches!(e, EventKind::CompactionStarted { .. }))
            .await;
        let turn_id = all
            .iter()
            .find_map(|e| match &e.event.event {
                EventKind::TurnStarted { turn } => Some(turn.id.0.clone()),
                _ => None,
            })
            .expect("TurnStarted id");
        submit_op(
            &mut client,
            thread,
            json!({"kind": "interrupt", "turn_id": turn_id}),
        )
        .await;
        all.extend(client.until(is_completed).await);
        all
    } else {
        client.until(is_completed).await
    };
    (client, events)
}

pub fn assert_compaction_pair(
    name: &str,
    events: &[SessionEvent],
    expected_aborted: bool,
    expected_error: Option<&str>,
    expected_turn_status: TurnStatus,
) {
    let starts: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| match &ev.event.event {
            EventKind::CompactionStarted { reason } => Some((i, *reason)),
            _ => None,
        })
        .collect();
    let ends: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| match &ev.event.event {
            EventKind::CompactionEnded {
                reason,
                aborted,
                error,
                ..
            } => Some((i, *reason, *aborted, error.clone())),
            _ => None,
        })
        .collect();
    let completed_idx = events
        .iter()
        .position(|ev| is_completed(&ev.event.event))
        .expect("TurnCompleted index");

    assert_eq!(starts.len(), 1, "{name}: starts={starts:?}");
    assert_eq!(starts[0].1, CompactionReason::Threshold, "{name}");
    assert_eq!(ends.len(), 1, "{name}: ends={ends:?}");
    assert_eq!(ends[0].1, CompactionReason::Threshold, "{name}");
    assert_eq!(ends[0].2, expected_aborted, "{name}");
    assert_eq!(ends[0].3.as_deref(), expected_error, "{name}");
    assert!(
        starts[0].0 < ends[0].0 && ends[0].0 < completed_idx,
        "{name}: order start={} end={} completed={completed_idx}",
        starts[0].0,
        ends[0].0
    );
    assert_eq!(
        completed_turn(events).status,
        expected_turn_status,
        "{name}"
    );
}

pub fn parse_limits(value: Value) -> RuntimeLimits {
    serde_json::from_value(value).unwrap()
}

pub fn limits_notifications(client: &Client) -> Vec<RuntimeLimits> {
    client
        .notifications
        .iter()
        .filter(|(method, _)| method == "runtimes/limits_changed")
        .map(|(_, params)| parse_limits(params.clone()))
        .collect()
}

pub async fn expect_limits_broadcast(
    first: &mut Client,
    second: &mut Client,
    runtime: &str,
    expected: &[RuntimeLimitWindow],
) -> RuntimeLimits {
    let first_note = parse_limits(first.until_notification("runtimes/limits_changed").await);
    let second_note = parse_limits(second.until_notification("runtimes/limits_changed").await);
    assert_eq!(first_note.runtime, runtime);
    assert_eq!(first_note.windows, expected);
    assert!(first_note.updated_at.is_some());
    assert_eq!(second_note, first_note);
    first_note
}

pub async fn assert_no_limits_broadcast(first: &mut Client, second: &mut Client) {
    first.ok("daemon/status", json!({})).await;
    second.ok("daemon/status", json!({})).await;
    assert!(
        limits_notifications(first).is_empty(),
        "unexpected broadcast to first client"
    );
    assert!(
        limits_notifications(second).is_empty(),
        "unexpected broadcast to second client"
    );
}

#[cfg(unix)]
pub async fn start_daemon(
    fixture: &RuntimeFixture,
) -> (tempfile::TempDir, PathBuf, tokio::process::Child) {
    let dir = tempfile::Builder::new()
        .prefix("tc-limits-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("app.sock");
    let daemon = fixture.daemon(&socket);
    tokio::time::timeout(Duration::from_secs(10), async {
        while tokio::net::UnixStream::connect(&socket).await.is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("daemon socket");
    (dir, socket, daemon)
}

pub fn retry_available_of(view: &Snapshot) -> bool {
    view.events
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            EventKind::RetryAvailable { available } => Some(*available),
            _ => None,
        })
        .expect("missing retry_available in snapshot")
}

pub fn retry_events_in(events: &[SessionEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match &event.event.event {
            EventKind::RetryAvailable { available } => Some(*available),
            _ => None,
        })
        .collect()
}

pub fn user_messages_in_snapshot(view: &Snapshot) -> Vec<(Vec<InputContent>, Option<String>)> {
    let EventKind::ThreadStarted { thread, .. } = &view.events[0].event else {
        panic!("missing ThreadStarted in snapshot");
    };
    thread
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage {
                content, client_id, ..
            }) => Some((content.clone(), client_id.clone())),
            _ => None,
        })
        .collect()
}

pub fn queue_snapshot_of(view: &Snapshot) -> (Vec<QueuedInput>, bool, Option<QueuePauseReason>) {
    view.events
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            EventKind::QueueUpdated {
                follow_up,
                paused,
                pause_reason,
                ..
            } => Some((follow_up.clone(), *paused, *pause_reason)),
            _ => None,
        })
        .expect("missing queue_updated in snapshot")
}

pub fn image_text_content(text: &str) -> Vec<InputContent> {
    vec![
        InputContent::Image {
            mime_type: "image/png".into(),
            data: TEST_PNG_1X1.into(),
        },
        InputContent::Text {
            text: text.to_owned(),
        },
    ]
}

pub fn image_text_json(text: &str) -> Value {
    json!([
        {"kind": "image", "mime_type": "image/png", "data": TEST_PNG_1X1},
        {"kind": "text", "text": text},
    ])
}

pub fn configure_native_provider_for_switch(fixture: &RuntimeFixture) {
    std::fs::write(
        fixture.path("home/config.toml"),
        "model = \"fixture/model\"\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path("home/providers.toml"),
        "[fixture]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:1\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{ id = \"model\", context_window = 200000, max_output = 4096 }]\n",
    )
    .unwrap();
}

pub async fn current_snapshot_of(client: &mut Client, thread: &str) -> Snapshot {
    snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    )
}

pub async fn close_and_reopen_session(client: &mut Client, opened: &Snapshot) -> Snapshot {
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    )
}

pub async fn assert_retry_refused_no_failed(client: &mut Client, thread: &str, name: &str) {
    submit_op(client, thread, json!({"kind": "retry"})).await;
    let events = client
        .until(|kind| matches!(kind, EventKind::Error { .. }))
        .await;
    let message = events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event.event {
            EventKind::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .expect("missing Error event");
    assert_eq!(message, "No failed request to retry.", "{name}");
}

async fn allow_once(client: &mut Client, thread: &str, approval_id: &str) {
    submit_op(
        client,
        thread,
        json!({
            "kind": "approval_response",
            "approval_id": approval_id,
            "decision": {"kind": "allow_once"},
        }),
    )
    .await;
}

pub async fn run_manual_retry_image_case(
    fixture: &RuntimeFixture,
    name: &str,
    mode: Option<&str>,
    reopen_before_retry: bool,
) -> Client {
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, mode).await;
    let mut thread = opened.thread_id.0.clone();
    submit_op(
        &mut client,
        &thread,
        json!({
            "kind": "user_input",
            "delivery": "follow_up",
            "client_id": "cid-1",
            "content": image_text_json("retry me"),
        }),
    )
    .await;
    let failed = client.until(is_completed).await;
    assert_eq!(completed_turn(&failed).status, TurnStatus::Failed, "{name}");
    assert_eq!(retry_events_in(&failed).last(), Some(&true), "{name}");
    let after_fail = current_snapshot_of(&mut client, &thread).await;
    assert!(retry_available_of(&after_fail), "{name}");

    if reopen_before_retry {
        let reopened = close_and_reopen_session(&mut client, &opened).await;
        assert!(retry_available_of(&reopened), "{name}: after reopen");
        thread = reopened.thread_id.0.clone();
    }

    submit_op(&mut client, &thread, json!({"kind": "retry"})).await;
    let (_, approval_id, _) = next_approval(&mut client).await;
    let running = current_snapshot_of(&mut client, &thread).await;
    assert!(
        !retry_available_of(&running),
        "{name}: retry_available must be false while running"
    );

    allow_once(&mut client, &thread, &approval_id).await;
    let retried = client.until(is_completed).await;
    assert_eq!(
        completed_turn(&retried).status,
        TurnStatus::Completed,
        "{name}"
    );
    assert_eq!(retry_events_in(&retried).last(), Some(&false), "{name}");

    let expected_content = image_text_content("retry me");
    let expected_users = vec![
        (expected_content.clone(), Some("cid-1".to_owned())),
        (expected_content, None),
    ];
    let after_retry = current_snapshot_of(&mut client, &thread).await;
    assert!(!retry_available_of(&after_retry), "{name}");
    assert_eq!(
        user_messages_in_snapshot(&after_retry),
        expected_users,
        "{name}"
    );

    let reopened_after = close_and_reopen_session(&mut client, &opened).await;
    assert!(!retry_available_of(&reopened_after), "{name}: final reopen");
    assert_eq!(
        user_messages_in_snapshot(&reopened_after),
        expected_users,
        "{name}: reopened history"
    );
    client
}

#[derive(Clone, Copy)]
pub enum UnavailableRetryKind {
    Completed,
    Interrupted,
    RuntimeSwitch,
}

pub async fn run_retry_unavailable_case(
    fixture: &RuntimeFixture,
    name: &str,
    runtime: &str,
    mode: Option<&str>,
    kind: UnavailableRetryKind,
) -> Client {
    let mut client = if matches!(kind, UnavailableRetryKind::RuntimeSwitch) {
        configure_native_provider_for_switch(fixture);
        fixture.client_with(&[("TC_E2E_FAKE_KEY", "fixture")])
    } else {
        fixture.client()
    };
    let opened = open(&mut client, fixture, mode).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    match kind {
        UnavailableRetryKind::Completed => {
            let events = client.until(is_completed).await;
            assert_eq!(
                completed_turn(&events).status,
                TurnStatus::Completed,
                "{name}"
            );
        }
        UnavailableRetryKind::Interrupted => {
            let (seen, _, _) = next_approval(&mut client).await;
            let EventKind::ApprovalRequested { turn_id, .. } = &seen.last().unwrap().event.event
            else {
                unreachable!()
            };
            let turn_id = turn_id.as_ref().expect("approval turn_id");
            submit_op(
                &mut client,
                &thread,
                json!({"kind": "interrupt", "turn_id": turn_id}),
            )
            .await;
            let events = client.until(is_completed).await;
            assert_eq!(
                completed_turn(&events).status,
                TurnStatus::Interrupted,
                "{name}"
            );
        }
        UnavailableRetryKind::RuntimeSwitch => {
            let events = client.until(is_completed).await;
            assert_eq!(completed_turn(&events).status, TurnStatus::Failed, "{name}");
            let before = current_snapshot_of(&mut client, &thread).await;
            assert!(retry_available_of(&before), "{name}: before switch");
            for target in ["chui", runtime] {
                submit_op(
                    &mut client,
                    &thread,
                    json!({"kind": "switch_runtime", "runtime": target}),
                )
                .await;
            }
        }
    }
    let snap = current_snapshot_of(&mut client, &thread).await;
    assert!(!retry_available_of(&snap), "{name}: live snapshot");
    assert_retry_refused_no_failed(&mut client, &thread, name).await;
    let reopened = close_and_reopen_session(&mut client, &opened).await;
    assert!(!retry_available_of(&reopened), "{name}: reopened snapshot");
    client
}

async fn assert_failed_with_paused_queue(
    client: &mut Client,
    thread: &str,
    expected_waiting: usize,
) {
    let failed = client.until(is_completed).await;
    assert_eq!(completed_turn(&failed).status, TurnStatus::Failed);
    let snap = current_snapshot_of(client, thread).await;
    assert!(retry_available_of(&snap));
    let (follow_up, paused, reason) = queue_snapshot_of(&snap);
    assert_eq!(follow_up.len(), expected_waiting);
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
}

pub async fn run_retry_waiting_queue_case(fixture: &RuntimeFixture, mode: Option<&str>) -> Client {
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, mode).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "first", "follow_up").await;
    let (_, approval_id, _) = next_approval(&mut client).await;
    for msg in ["wait-1", "wait-2"] {
        submit(&mut client, &thread, msg, "follow_up").await;
    }
    client
        .until(|kind| matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 2))
        .await;
    allow_once(&mut client, &thread, &approval_id).await;

    assert_failed_with_paused_queue(&mut client, &thread, 2).await;

    submit_op(&mut client, &thread, json!({"kind": "retry"})).await;
    assert_failed_with_paused_queue(&mut client, &thread, 2).await;

    submit_op(&mut client, &thread, json!({"kind": "retry"})).await;
    for _ in 0..3 {
        let done = client.until(is_completed).await;
        assert_eq!(completed_turn(&done).status, TurnStatus::Completed);
    }
    let final_snap = current_snapshot_of(&mut client, &thread).await;
    assert!(!retry_available_of(&final_snap));
    let (follow_up, paused, reason) = queue_snapshot_of(&final_snap);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    client
}
