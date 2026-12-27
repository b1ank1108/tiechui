use std::path::Path;

use serde_json::json;
use tiechui_protocol::app::Snapshot;
use tiechui_protocol::{
    EventKind, InputContent, Item, KnownItem, SessionSearchResult, SessionSearchRole, Turn,
    TurnStatus,
};
use wiremock::Mock;
use wiremock::matchers::{method, path};

use super::models::sse_reply;
use super::plans::{agy_session, claude_fixture, codex_fixture};
use super::visuals::native_server;
use super::{Client, Fixture};
use crate::runtime_e2e::{
    assert_script_followed, completed_status, emit, is_completed, open, snapshot, submit,
};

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

async fn verify_locates(
    client: &mut Client,
    cwd: &Path,
    opened: Snapshot,
    user_marker: &str,
    assistant_marker: &str,
) {
    let thread_id = opened.thread_id.0;
    let session_path = opened.path;

    submit(client, &thread_id, user_marker, "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);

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
        let res: SessionSearchResult = serde_json::from_value(
            client
                .ok(
                    "session/search",
                    json!({ "query": needle, "cwds": [cwd], "limit": 10 }),
                )
                .await,
        )
        .unwrap();
        assert_eq!(res.hits.len(), 1, "needle={needle}: {:?}", res.hits);
        let hit = res.hits.into_iter().next().unwrap();
        assert_eq!(hit.path, session_path);
        assert_eq!(hit.role, expected_role);
        let msg_id = hit
            .message_id
            .as_ref()
            .unwrap_or_else(|| panic!("missing message_id for {needle}"));
        let live_turn = live_turns
            .iter()
            .find(|t| turn_has_user_message_id(t, &msg_id.0))
            .unwrap_or_else(|| panic!("no live turn with message_id={}", msg_id.0));
        assert!(
            turn_contains_text(live_turn, needle),
            "live turn {} did not contain {needle:?}",
            live_turn.id.0
        );
        hits.push((needle, hit));
    }

    client
        .ok("session/close", json!({ "thread_id": thread_id }))
        .await;

    let reopened = snapshot(
        client
            .ok("session/open", json!({ "path": session_path }))
            .await,
    );
    let reopened_turns = turns_from_snapshot(&reopened);
    for (needle, hit) in hits {
        let reopened_turn = reopened_turns
            .iter()
            .find(|t| t.id == hit.turn_id)
            .unwrap_or_else(|| panic!("no reopened turn {} for {needle}", hit.turn_id.0));
        assert!(
            turn_contains_text(reopened_turn, needle),
            "reopened turn {} did not contain {needle:?}",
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
async fn session_search_locates_native() {
    let fixture = Fixture::new();
    let server = native_server(&fixture).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_reply("native_assistant_loc_needle"))
        .mount(&server)
        .await;
    let mut client = fixture.client().await;
    let opened = snapshot(
        client
            .ok("session/open", json!({ "cwd": fixture.cwd }))
            .await,
    );
    verify_locates(
        &mut client,
        &fixture.cwd,
        opened,
        "native_user_loc_needle",
        "native_assistant_loc_needle",
    )
    .await;
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn session_search_locates_claude() {
    let stream = |event| emit(json!({ "type": "stream_event", "event": event }));
    let fixture = claude_fixture(vec![
        stream(json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        })),
        stream(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "claude_assistant_loc_needle" }
        })),
        stream(json!({ "type": "content_block_stop", "index": 0 })),
    ]);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    verify_locates(
        &mut client,
        &fixture.cwd,
        opened,
        "claude_user_loc_needle",
        "claude_assistant_loc_needle",
    )
    .await;
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn session_search_locates_codex() {
    let fixture = codex_fixture(vec![emit(json!({
        "method": "item/completed",
        "params": {
            "threadId": "root",
            "turnId": "active",
            "item": {
                "type": "agentMessage",
                "id": "cx-m1",
                "text": "codex_assistant_loc_needle"
            }
        }
    }))]);
    let mut client = fixture.client();
    let opened = open(&mut client, &fixture, None).await;
    verify_locates(
        &mut client,
        &fixture.cwd,
        opened,
        "codex_user_loc_needle",
        "codex_assistant_loc_needle",
    )
    .await;
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn session_search_locates_agy() {
    let (fixture, mut client, opened) = agy_session(vec![json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": "agy_assistant_loc_needle" }
    })])
    .await;
    verify_locates(
        &mut client,
        &fixture.cwd,
        opened,
        "agy_user_loc_needle",
        "agy_assistant_loc_needle",
    )
    .await;
    assert!(client.finish().await.success());
}
