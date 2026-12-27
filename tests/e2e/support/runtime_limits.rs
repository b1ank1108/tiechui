#![allow(dead_code, clippy::unwrap_used)]

#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_protocol::app::{SessionEvent, Snapshot};
use tiechui_protocol::{
    CompactionReason, EventKind, RuntimeLimitWindow, RuntimeLimits, Turn, TurnFailure,
    TurnFailureKind, TurnStatus,
};

use crate::client::Client;
use crate::runtime_e2e::{RuntimeFixture, is_completed, open, snapshot, submit, submit_op};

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
